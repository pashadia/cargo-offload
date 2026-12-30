//! The shared SSH connection to one host (`docs/transport.md`, section
//! "SSH session").

use std::{
    env,
    error::Error,
    fmt::{self, Display, Formatter},
    io,
    process::{Command, ExitStatus, Stdio},
};

use offload_core::{
    BOOTSTRAP_COMMAND, OPEN_MASTER_COMMAND, RSYNC_SHELL, RSYNC_SHELL_HOST, RSYNC_SHELL_OPTIONS,
    SshCall, SshOptions,
};

use crate::{
    cli::Host,
    local_state::{LocalStateError, runtime_dir},
};

/// The variable that turns agent forwarding on (D-064).
pub const FORWARD_AGENT_VARIABLE: &str = "CARGO_OFFLOAD_FORWARD_AGENT";

/// Whether the user asked to forward the SSH agent to the host.
pub fn forwards_agent() -> bool {
    env::var(FORWARD_AGENT_VARIABLE).is_ok_and(|value| opts_in(&value))
}

/// Any other value than these leaves the agent on this machine.
fn opts_in(value: &str) -> bool {
    matches!(value, "1" | "true" | "yes")
}

/// A host with a running master connection.
#[derive(Debug)]
pub struct SshSession {
    host: Host,
    options: SshOptions,
}

impl SshSession {
    /// Prepares the control socket folder of this user and starts the
    /// master connection when none runs.
    ///
    /// The connection forwards the agent only when
    /// [`forwards_agent`] says so (D-064). Its master then opens with
    /// `ForwardAgent=yes` before any other call, because a master that a
    /// call with `ForwardAgent=no` opened never forwards the agent
    /// (`docs/transport.md`, section "Agent forwarding").
    pub fn open(host: Host) -> Result<Self, SessionError> {
        let (_, control_dir) = runtime_dir().map_err(SessionError::LocalState)?;
        let mut options = SshOptions::new(control_dir);
        if forwards_agent() {
            options = options.forwarding_agent();
        }
        let session = Self { host, options };
        if !session.master_runs()? {
            session.open_master()?;
        }
        Ok(session)
    }

    /// `ssh -O check` asks the local master socket only.
    fn master_runs(&self) -> Result<bool, SessionError> {
        let status = self
            .ssh(SshCall::CheckMaster)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(SessionError::Spawn)?;
        Ok(status.success())
    }

    /// `ssh -f` returns after the authentication; the master then runs in
    /// the background. Standard error stays the terminal, for prompts and
    /// errors of `ssh`. Standard output is that of Cargo, so nothing that the
    /// login shell of the host prints may go there.
    fn open_master(&self) -> Result<(), SessionError> {
        let status = self
            .ssh(SshCall::OpenMaster)
            .arg(OPEN_MASTER_COMMAND)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .map_err(SessionError::Spawn)?;
        if !status.success() {
            return Err(SessionError::OpenMaster(status));
        }
        Ok(())
    }

    fn ssh(&self, call: SshCall) -> Command {
        let mut command = Command::new("ssh");
        command.args(self.options.args(call, self.host.as_str()));
        command
    }

    /// The `ssh` command of a Cargo call: it runs the bootstrap, which reads
    /// the remote script from standard input. See `runner::run`.
    pub fn script_command(&self) -> Command {
        let mut command = self.ssh(SshCall::Cargo);
        command.arg(BOOTSTRAP_COMMAND);
        command
    }

    /// The `ssh` command of a housekeeping script such as `cargo offload
    /// gc`: the bootstrap as in [`Self::script_command`], as a transfer
    /// call that does not forward the agent (D-010).
    pub fn housekeeping_command(&self) -> Command {
        let mut command = self.ssh(SshCall::Transfer);
        command.arg(BOOTSTRAP_COMMAND);
        command
    }

    /// The host name that rsync sees in a remote path, for example
    /// `offload:dir/`. [`RSYNC_SHELL`] drops it and connects to the real
    /// host, so it holds no `@` and no `:`.
    pub const RSYNC_HOST: &str = "offload";

    /// `rsync` over the shared connection, as a transfer call without agent
    /// forwarding (D-010). The caller adds the options and the paths; a
    /// remote path starts with [`Self::RSYNC_HOST`].
    pub fn rsync_command(&self) -> Command {
        let mut command = Command::new("rsync");
        command
            .arg("-e")
            .arg(RSYNC_SHELL)
            .env(
                RSYNC_SHELL_OPTIONS,
                self.options.joined_options(SshCall::Transfer),
            )
            .env(RSYNC_SHELL_HOST, self.host.as_str());
        command
    }

    /// The host of the connection.
    #[inline]
    /// A call that runs `command_line` in the login shell of the host,
    /// without agent forwarding.
    pub fn remote_command(&self, command_line: &str) -> Command {
        let mut command = self.ssh(SshCall::Transfer);
        command.arg(command_line).stdin(Stdio::null());
        command
    }

    pub fn host(&self) -> &Host {
        &self.host
    }

    /// The options of every call over the connection, for `nix copy` and
    /// other transfer calls.
    #[inline]
    pub fn options(&self) -> &SshOptions {
        &self.options
    }
}

/// The shared connection cannot start.
#[derive(Debug)]
pub enum SessionError {
    /// The control socket folder is not usable. Displays as the inner
    /// error, so the source chain skips it.
    LocalState(LocalStateError),
    /// `ssh` did not start.
    Spawn(io::Error),
    /// `ssh -f` failed; `ssh` printed the reason on standard error.
    OpenMaster(ExitStatus),
}

impl Display for SessionError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalState(error) => error.fmt(f),
            Self::Spawn(_) => f.write_str("cannot run ssh"),
            Self::OpenMaster(status) => {
                write!(f, "cannot open the SSH connection: ssh {status}")
            }
        }
    }
}

impl Error for SessionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::LocalState(error) => error.source(),
            Self::Spawn(error) => Some(error),
            Self::OpenMaster(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::opts_in;

    #[test]
    fn only_a_clear_yes_forwards_the_agent() {
        for value in ["1", "true", "yes"] {
            assert!(opts_in(value), "{value}");
        }
        for value in ["", "0", "false", "no", "off", "maybe"] {
            assert!(!opts_in(value), "{value}");
        }
    }
}
