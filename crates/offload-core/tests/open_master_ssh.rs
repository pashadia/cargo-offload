//! Calls that open the shared connection at the same moment
//! (`docs/transport.md`, section "SSH session"), with the real `ssh` and an
//! `sshd` that the `ProxyCommand` starts, so no port is open.

use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use offload_core::{ControlDir, OPEN_MASTER_COMMAND, SshCall, SshOptions};
use tempfile::TempDir;

const CALLS: usize = 4;
const HOST: &str = "box";

/// A host of its own for one test. `ssh` starts one `sshd` for each
/// connection. Each waits until all calls have come this far: they have
/// then all seen that no shared connection exists.
struct Lab {
    dir: TempDir,
    options: SshOptions,
}

impl Lab {
    fn new() -> Self {
        // A control socket path has room for about 100 bytes, less than the
        // temporary folder of macOS leaves.
        let dir = TempDir::new_in("/tmp").expect("temp dir");
        let root = dir.path();
        for key in ["host_key", "user_key"] {
            let status = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(root.join(key))
                .status()
                .expect("ssh-keygen");
            assert!(status.success());
        }
        let shown = root.display();
        fs::write(
            root.join("sshd_config"),
            format!(
                "HostKey {shown}/host_key\nAuthorizedKeysFile {shown}/user_key.pub\n\
                 StrictModes no\nUsePAM no\nPasswordAuthentication no\nPidFile none\n"
            ),
        )
        .expect("sshd_config");
        let proxy = root.join("proxy");
        fs::write(
            &proxy,
            format!(
                "#!/bin/sh\necho $$ >>{shown}/connections\ntries=0\n\
                 while [ $(wc -l <{shown}/connections) -lt {CALLS} ] && [ $tries -lt 200 ]; do\n\
                 sleep 0.05; tries=$((tries + 1)); done\n\
                 exec {} -i -f {shown}/sshd_config 2>/dev/null\n",
                sshd().display()
            ),
        )
        .expect("proxy");
        fs::set_permissions(&proxy, fs::Permissions::from_mode(0o755)).expect("chmod");
        fs::write(
            root.join("ssh_config"),
            format!(
                "Host {HOST}\n  ProxyCommand {}\n  IdentityFile {shown}/user_key\n  \
                 IdentitiesOnly yes\n  BatchMode yes\n  StrictHostKeyChecking no\n  \
                 UserKnownHostsFile /dev/null\n",
                proxy.display()
            ),
        )
        .expect("ssh_config");
        let options = SshOptions::new(ControlDir::new(root).expect("control dir"));
        Self { dir, options }
    }

    fn ssh(&self, call: SshCall) -> Command {
        let mut command = Command::new("ssh");
        command
            .arg("-F")
            .arg(self.dir.path().join("ssh_config"))
            .args(self.options.args(call, HOST))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    /// The process IDs of the `sshd` of each connection so far.
    fn connections(&self) -> Vec<String> {
        fs::read_to_string(self.dir.path().join("connections"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn open_connections(&self) -> usize {
        let runs = |pid: &String| signal("-0", pid);
        self.connections().iter().filter(|&pid| runs(pid)).count()
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        for pid in self.connections() {
            signal("-KILL", &pid);
        }
    }
}

fn signal(signal: &str, pid: &str) -> bool {
    Command::new("kill")
        .args([signal, pid])
        .stderr(Stdio::null())
        .status()
        .expect("kill")
        .success()
}

/// `sshd` starts itself again and needs its absolute path.
fn sshd() -> PathBuf {
    let path = env::var_os("PATH").expect("PATH");
    env::split_paths(&path)
        .chain([PathBuf::from("/usr/sbin")])
        .map(|dir| dir.join("sshd"))
        .find(|program| Path::is_file(program))
        .expect("sshd comes with the OpenSSH of the dev shell")
}

/// Only one call can listen on the control socket. The connections of the
/// other calls serve nobody, and `ControlPersist` does not end them.
#[test]
fn calls_that_connect_at_the_same_moment_leave_one_connection_open() {
    let lab = Lab::new();

    let calls: Vec<Child> = (0..CALLS)
        .map(|_| {
            lab.ssh(SshCall::OpenMaster)
                .arg(OPEN_MASTER_COMMAND)
                .spawn()
                .expect("ssh")
        })
        .collect();
    for mut call in calls {
        assert!(call.wait().expect("wait").success());
    }

    assert_eq!(lab.connections().len(), CALLS, "all calls met in the race");
    let deadline = Instant::now() + Duration::from_secs(10);
    while lab.open_connections() > 1 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(lab.open_connections(), 1);
    // The one that is left is the shared connection.
    let next = lab.ssh(SshCall::Transfer).arg("true").status();
    assert!(next.expect("ssh").success());
    assert_eq!(lab.connections().len(), CALLS, "no new connection");
}
