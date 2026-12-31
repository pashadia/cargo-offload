//! One Cargo command on the remote host: the snapshot and its pack, the
//! environment of the project (the dev shell derivation with the parallel
//! check of D-021 in Nix mode, rustup in plain mode), the same paths of
//! D-026, the remote call with its repairs, the exit code of Cargo, and the
//! target sync into the local `target/` (D-015).
//!
//! See `docs/architecture.md`, section "Execution model", the status lines
//! in `docs/transport.md`, section "Status line", and
//! `docs/target-sync.md`.

mod check_lane;
mod dev_shell;
mod error;
mod linker;
mod local_copy;
mod local_run;
mod paths;
mod remote;
mod repair;
mod target;

use std::{
    env,
    error::Error,
    ffi::OsString,
    io::{self, BufRead, Write},
    os::unix::process::ExitStatusExt,
    panic,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::Mutex,
    thread,
};

use offload_core::{
    CallTime, CargoBuildEnv, CargoTarget, ClientId, ConfigSettings, Housekeeping, MARKER_NONCE_LEN,
    ManifestScope, NixSteps, PathMethod, PlainSteps, ProgressWidth, RemoteScript, Repair,
    ReportListing, ReportMarker, RepositoryKey, ScriptCommand, ScriptStep, ShellWord, SourceSync,
    TargetArgs, TargetRecordStep, TargetReport, TargetReportStep, WorktreeKey,
    dashboard::{Phase, Transfer},
    record_cargo_run, subcommand_at, with_compiler_cache,
};

use self::{
    check_lane::with_check_lane,
    dev_shell::{CallEnv, ProjectEnv, Settled},
    error::cargo_exit,
    local_run::{Launch, LocalRun},
    remote::SshRemote,
    repair::{PreparedSync, Repairs},
    target::{
        Copying, SyncEvent, TargetSync, TargetSyncError, copy_target, parse_target_report,
        sync_target, tracked_env_differences, validate_target_metadata,
    },
};
pub use self::{
    error::CargoError,
    local_run::provides_loader,
    paths::{PathMethods, local_cargo_home, local_rustup_home},
    remote::RemoteHost,
    target::{LocalTarget, TargetCreation},
};
use crate::{
    cargo_config,
    cli::{CargoRequest, Host, TargetSyncPolicy},
    dashboard::{CallInfo, Publisher},
    local_state::{load_or_create_client_id, random_bytes, state_dir},
    nix::{EnvMode, FLAKE_VARIABLE, FlakeRef, NixCli, NixState, NixSystem},
    plain::{RustupPrompt, toolchain_source},
    runner::{self, CallOutput, LocalStreams, RunError, RunOutcome, local_progress_width},
    ssh_session::SshSession,
    sync::{confirmed::ConfirmedSnapshots, snapshot::Repository},
};

/// `0` keeps the debug information of the programs that come back (D-070).
pub const STRIP_VARIABLE: &str = "CARGO_OFFLOAD_STRIP";

/// The variable that holds a command to run before the connection (D-067).
pub const PRE_CONNECT_VARIABLE: &str = "CARGO_OFFLOAD_PRE_CONNECT";

/// The remote state folder, relative to the home folder of the remote user
/// (`docs/architecture.md`, section "Remote layout").
pub const REMOTE_ROOT: &str = ".cache/cargo-offload";

/// The housekeeping of the remote state folder: `cargo offload gc`, and the
/// free-space floor after each Cargo call (D-048).
pub fn remote_housekeeping() -> Housekeeping {
    Housekeeping::new(
        ShellWord::home_path(REMOTE_ROOT).expect("REMOTE_ROOT is a fixed relative path"),
    )
}

/// Runs the Cargo `request` on `host` in the folder that matches the current
/// folder, finalizes its target according to its policy, and returns the exit
/// code of Cargo. For `run` and its alias `r`, it builds remotely, starts the
/// program on this machine, and returns its exit code (D-007, D-070).
///
/// The call publishes its state for `cargo offload tui` from the moment it
/// knows its worktree. It finishes with the exit code of the remote part,
/// before the program of `run` starts (D-042).
pub fn run(host: Host, request: CargoRequest) -> Result<u8, CargoError> {
    let current_dir = env::current_dir().map_err(CargoError::CurrentDir)?;
    let home = env::var_os("HOME");
    // The Cargo that started this subcommand, as for the check lane.
    let cargo = env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let rustup_home = local_rustup_home(
        env::var_os("RUSTUP_HOME"),
        home.clone(),
        &cargo,
        env::var_os("PATH"),
        &current_dir,
    );
    let local = LocalContext {
        home: home.as_deref().map(PathBuf::from),
        cargo_home: local_cargo_home(env::var_os("CARGO_HOME"), home.clone(), &current_dir)
            .ok_or(CargoError::NoCargoHome)?,
        rustup_home,
        state_dir: state_dir(env::var_os("XDG_STATE_HOME"), home)?,
        system: NixSystem::local(),
        target_creation: TargetCreation::from_mbx_target_dir(env::var_os("MBX_TARGET_DIR")),
        build_env: CargoBuildEnv::from_env(env::vars_os())?,
        strip_programs: env::var_os(STRIP_VARIABLE).is_none_or(|value| value != "0"),
        runner_env: env::vars_os().any(|(name, _)| {
            name.to_str()
                .is_some_and(local_run::names_another_way_to_run)
        }),
        flake: FlakeRef::from_env(env::var_os(FLAKE_VARIABLE))?,
        cargo,
    };

    let local_args = request.args().to_vec();
    let fallback_host = host.clone();
    let repository = Repository::discover(&current_dir)?;
    let publisher = Publisher::start(CallInfo {
        project: repository.worktree().display().to_string(),
        host: host.as_str().to_owned(),
        command: request
            .args()
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect(),
    });
    let remote = run_remote(host, request, &current_dir, &local, repository, &publisher);
    publisher.finish(match &remote {
        Ok((code, _)) => *code,
        Err(error) => error.exit_code(),
    });

    let (code, launch) = match remote {
        Err(error) if error.is_remote_unavailable() => {
            return run_without_host(&fallback_host, &local, &local_args, &error);
        }
        remote => remote?,
    };
    match launch {
        Some(launch) if code == 0 => status_code(launch.command()?.status()),
        Some(_) | None => Ok(code),
    }
}

/// The remote part of [`run`]: the remote call and target finalization.
fn run_remote(
    host: Host,
    request: CargoRequest,
    current_dir: &Path,
    local: &LocalContext,
    repository: Repository,
    publisher: &Publisher,
) -> Result<(u8, Option<Launch>), CargoError> {
    let run = LocalRun::split(request.args()).is_some();
    let laned = with_check_lane(
        request.args(),
        &local.target_creation,
        repository.worktree(),
        current_dir,
    )?;
    let request = match laned {
        Some(args) => request.with_args(args),
        None => request,
    };
    let client = load_or_create_client_id(&local.state_dir)?;
    let config = cargo_config::discover(current_dir, &local.cargo_home, repository.worktree());
    let mut command = CargoCommand::new(
        repository,
        current_dir,
        local,
        &host,
        client,
        &request,
        local_progress_width(),
    )?;

    pre_connect(&host)?;
    let session = SshSession::open(host)?;
    let path_methods = PathMethods::new(&local.state_dir);
    let nix_state = NixState::new(local.state_dir.clone());
    let query = command.env.system_query();
    let system = nix_state
        .remote_system(session.host(), query, || {
            query.command(session.options(), session.host())
        })
        .map_err(CargoError::SystemQuery)?;
    if run && system != local.system {
        return Err(CargoError::RunCrossSystem {
            local: local.system.clone(),
            remote: system,
        });
    }

    let nix = NixCli::default();
    command.add_config(config, &session, &nix)?;
    let remote = SshRemote {
        session: &session,
        nix: &nix,
    };
    let code = command.run(
        &remote,
        &CallContext {
            nix: &nix,
            state: &nix_state,
            methods: &path_methods,
            system: &system,
        },
        &mut CallOutput {
            output: &mut io::stdout().lock(),
            publisher,
            streams: LocalStreams::detect(),
        },
        &mut RustupPrompt::stdio(),
    )?;
    Ok((code, command.take_launch()))
}

/// Runs the command of `CARGO_OFFLOAD_PRE_CONNECT` with `sh -c` before the
/// first connection, for example to start the host. Its output goes to
/// standard error, so it cannot mix with the output of Cargo.
fn pre_connect(host: &Host) -> Result<(), CargoError> {
    let Some(command) = env::var_os(PRE_CONNECT_VARIABLE).filter(|command| !command.is_empty())
    else {
        return Ok(());
    };
    let status = Command::new("sh")
        .arg("-c")
        .arg(command)
        .env("CARGO_OFFLOAD_HOST", host.as_str())
        .stdin(Stdio::null())
        .stdout(io::stderr())
        .status();
    match status {
        Ok(status) if status.success() => Ok(()),
        status => Err(CargoError::PreConnect(status)),
    }
}

/// Says why `host` cannot be used, and runs the local Cargo with the
/// arguments of the call.
fn run_without_host(
    host: &Host,
    local: &LocalContext,
    args: &[OsString],
    error: &CargoError,
) -> Result<u8, CargoError> {
    eprintln!(
        "cargo-offload: cannot use {}, running Cargo on this machine: {error}",
        host.as_str()
    );
    status_code(Command::new(&local.cargo).args(args).status())
}

/// The exit code of a local Cargo, or 128 plus the signal that ended it, as
/// a shell reports it.
fn status_code(status: io::Result<ExitStatus>) -> Result<u8, CargoError> {
    let status = status.map_err(CargoError::LocalRun)?;
    let code = match (status.code(), status.signal()) {
        (Some(code), _) => code,
        (None, Some(signal)) => 128 + signal,
        (None, None) => {
            debug_assert!(false, "a process on Unix ends with a code or a signal");
            1
        }
    };
    Ok(u8::try_from(code).unwrap_or(u8::MAX))
}

/// The facts of the local machine that a command uses.
#[derive(Clone, Debug)]
pub struct LocalContext {
    /// The local home folder, when `HOME` names one.
    pub home: Option<PathBuf>,
    /// The local `CARGO_HOME`, which remote Cargo sees (D-026).
    pub cargo_home: PathBuf,
    /// The local rustup home when local Cargo comes from rustup.
    pub rustup_home: Option<PathBuf>,
    /// The local state folder.
    pub state_dir: PathBuf,
    /// The Nix system of this machine.
    pub system: NixSystem,
    /// How a missing local `target/` is created.
    pub target_creation: TargetCreation,
    /// The local build settings that remote Cargo sees (D-059).
    pub build_env: CargoBuildEnv,
    /// Whether the programs that come back lose their debug information
    /// (D-070).
    pub strip_programs: bool,
    /// Whether an environment variable changes how `cargo run` starts a
    /// program.
    pub runner_env: bool,
    /// The flake and dev shell of `CARGO_OFFLOAD_FLAKE` (D-061).
    pub flake: Option<FlakeRef>,
    /// The local Cargo, which finds the path dependencies outside the
    /// worktree with `cargo metadata`.
    pub cargo: OsString,
}

/// The local tools and records that the calls of a command use, and the
/// system of the remote host.
#[derive(Clone, Copy, Debug)]
pub struct CallContext<'a> {
    /// The local `nix`, which evaluates the dev shell in Nix mode.
    pub nix: &'a NixCli,
    /// The last known dev shell derivations.
    pub state: &'a NixState,
    /// The path method of each host.
    pub methods: &'a PathMethods,
    /// The system of the remote host.
    pub system: &'a NixSystem,
}

/// A Cargo command, resolved from the local worktree.
#[derive(Debug)]
pub struct CargoCommand {
    repository: Repository,
    /// The remote host, named in the messages of the repairs.
    host: Host,
    confirmed: ConfirmedSnapshots,
    env: ProjectEnv,
    worktree: WorktreeKey,
    sync: SourceSync,
    /// `ws/<worktree key>/src/<current folder relative to the worktree>`
    /// as a home path, so Cargo starts in the same relative folder as it
    /// would locally.
    work_dir: ShellWord,
    /// The local home folder, for rejecting a whole-home outside snapshot.
    home: Option<PathBuf>,
    /// The local `CARGO_HOME`, for the same paths of the remote Cargo
    /// (D-026), and the local Cargo.
    cargo_home: PathBuf,
    /// The local `RUSTUP_HOME` to mirror in plain mode, when rustup
    /// provides local Cargo.
    rustup_home: Option<PathBuf>,
    /// Whether this is plain-mode `clippy`, whose driver path enters each
    /// unit hash.
    clippy: bool,
    local_cargo: OsString,
    /// The current folder, and its path relative to the worktree.
    current_dir: PathBuf,
    relative: String,
    cargo: ScriptCommand,
    /// The Cargo subcommand, which a call that waits for this one names.
    subcommand: String,
    /// The arguments of `cargo` that decide its target folder (D-040).
    target_args: TargetArgs,
    /// The width of Cargo's progress bar (D-052).
    progress: ProgressWidth,
    /// The local build settings that every remote Cargo call sees (D-059).
    build_env: CargoBuildEnv,
    /// `ws/<worktree key>/src`, the remote work tree, relative to the
    /// remote home. The target folder that Cargo names syncs from below it
    /// (D-040).
    remote_tree: String,
    local_target: LocalTarget,
    local_system: NixSystem,
    target_policy: TargetSyncPolicy,
    pub(crate) strip_programs: bool,
    /// The split arguments of `run` and its alias.
    local_run: Option<LocalRun>,
    /// What `run` starts on this machine after the call.
    launch: Mutex<Option<Launch>>,
}

/// Where the target of a call goes.
enum TargetPlan {
    /// The remote target syncs into the local target, after a report with
    /// `marker`. The remote script removes the call markers up to
    /// `synced_through`, the last call whose sync finished. `manifest`
    /// says which files the manifest of the report lists (D-019).
    Sync {
        marker: ReportMarker,
        synced_through: Option<CallTime>,
        manifest: ManifestScope,
    },
    /// A part of the target comes back, after a report with `listing`
    /// (D-070). The units stay, so their markers do too.
    Copy {
        marker: ReportMarker,
        synced_through: Option<CallTime>,
        listing: ReportListing,
    },
    /// The target stays remote, but its manifest-free report tracks the
    /// units and their original call times for a later full sync (D-060).
    Track {
        marker: ReportMarker,
        synced_through: Option<CallTime>,
    },
    /// The remote host has another system, so the target stays there
    /// (D-025). On a Linux host, the script still records the target
    /// folder in the workspace, so the cleanups of the host find it.
    StaysRemote { record: bool },
}

impl CargoCommand {
    /// The Cargo `request` from `current_dir`, inside the worktree of
    /// `repository`, for `host`. Remote Cargo sees the local `CARGO_HOME` and
    /// the local worktree path where the host allows it.
    ///
    /// The project selects Nix mode with a `flake.nix` at the top of the
    /// worktree, else plain mode (D-003). The request selects full sync or
    /// manifest-free tracking on a same-system call. Every argument goes into
    /// the remote script quoted, so it must be valid UTF-8.
    pub fn new(
        repository: Repository,
        current_dir: &Path,
        local: &LocalContext,
        host: &Host,
        client: ClientId,
        request: &CargoRequest,
        progress: ProgressWidth,
    ) -> Result<Self, CargoError> {
        EnvMode::check_cargo_args(request.args())?;
        // `run` fetches the program that Cargo selects on the host. With
        // `--sync-target`, or when something else than Cargo's own rules
        // decides how the program starts, it syncs the whole target and runs
        // the local `cargo run` instead.
        let local_run = LocalRun::split(request.args());
        let (args, target_policy) = match &local_run {
            Some(run)
                if request.target_policy() == TargetSyncPolicy::Run
                    && !local.runner_env
                    && !run.needs_local_cargo(current_dir, &local.cargo_home) =>
            {
                (run.fetch_args(), TargetSyncPolicy::Run)
            }
            Some(run) => (run.remote_args(), TargetSyncPolicy::Full),
            None => (request.args().to_vec(), request.target_policy()),
        };
        let args = args.as_slice();
        let mode = EnvMode::detect(repository.worktree(), local.flake.as_ref())?;

        let relative = current_dir
            .strip_prefix(repository.worktree())
            .map_err(|_| CargoError::OutsideWorktree {
                current_dir: current_dir.to_path_buf(),
                worktree: repository.worktree().to_path_buf(),
            })?;
        let relative = relative
            .to_str()
            .ok_or_else(|| CargoError::FolderNotUtf8(relative.to_path_buf()))?;
        let env = match mode {
            EnvMode::Nix(flake) => ProjectEnv::Nix(flake),
            EnvMode::Plain => {
                ProjectEnv::Plain(toolchain_source(repository.worktree(), current_dir)?)
            }
        };
        let repository_key = RepositoryKey::new(client, repository.common_git_dir())?;
        let worktree = WorktreeKey::new(client, repository.worktree())?;
        let sync = SourceSync::new(
            REMOTE_ROOT,
            &repository_key,
            &worktree,
            repository.object_format(),
        )
        .expect("REMOTE_ROOT holds no NUL byte");
        let remote_tree = format!("{REMOTE_ROOT}/ws/{}/src", worktree.as_str());
        let mut work_dir = remote_tree.clone();
        if !relative.is_empty() {
            work_dir.push('/');
            work_dir.push_str(relative);
        }
        let work_dir = ShellWord::home_path(&work_dir)
            .expect("a relative path under REMOTE_ROOT, and paths hold no NUL byte");

        let words = args
            .iter()
            .map(|arg| {
                ShellWord::quote_os(arg).map_err(|source| CargoError::Argument {
                    argument: arg.to_string_lossy().into_owned(),
                    source,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let target_args = TargetArgs::parse(
            relative,
            args.iter()
                .map(|arg| arg.to_str().expect("each argument quoted above is UTF-8")),
        )
        .expect("each argument quoted above, and the folder path, hold no NUL byte");
        let texts: Vec<&str> = args.iter().filter_map(|arg| arg.to_str()).collect();
        let subcommand = subcommand_at(&texts).map_or_else(String::new, |at| texts[at].to_owned());
        let plain = matches!(&env, ProjectEnv::Plain(_));
        let clippy = plain && args.first().is_some_and(|arg| arg == "clippy");
        let rustup_home = if plain {
            local.rustup_home.clone()
        } else {
            None
        };
        Ok(Self {
            confirmed: repository.confirmed(host),
            host: host.clone(),
            local_target: LocalTarget::new(
                repository.worktree(),
                &worktree,
                &repository_key,
                &local.state_dir,
                local.target_creation.clone(),
            ),
            repository,
            env,
            worktree,
            sync,
            work_dir,
            home: local.home.clone(),
            cargo_home: local.cargo_home.clone(),
            rustup_home,
            clippy,
            local_cargo: local.cargo.clone(),
            current_dir: current_dir.to_path_buf(),
            relative: relative.to_owned(),
            cargo: ScriptCommand::new(fixed_word("cargo")).args(words),
            subcommand,
            target_args,
            progress,
            build_env: local.build_env.clone(),
            remote_tree,
            local_system: local.system.clone(),
            target_policy,
            strip_programs: local.strip_programs,
            local_run,
            launch: Mutex::new(None),
        })
    }

    /// What `run` starts after a call that succeeded. It gives it once.
    pub(crate) fn take_launch(&self) -> Option<Launch> {
        self.launch
            .lock()
            .expect("nothing panics while it holds this lock")
            .take()
    }

    /// Adds the settings of the configuration files of this machine, after
    /// the linkers that they name are on the host (D-066).
    pub(super) fn add_config(
        &mut self,
        config: ConfigSettings,
        session: &SshSession,
        nix: &NixCli,
    ) -> Result<(), CargoError> {
        let (vars, missing) = cargo_config::available_linkers(
            config.vars,
            |path| linker::host_has(session, path),
            |path| linker::provide(session, nix, path),
        );
        for warning in config.warnings.iter().chain(&missing) {
            eprintln!("cargo-offload: {warning}");
        }
        self.build_env = self.build_env.clone().with_config(
            vars.iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        )?;
        Ok(())
    }

    /// Runs the command on `remote` in the environment of the project for
    /// the remote system of `context`, copies the output of Cargo to
    /// `output`, applies the target policy, and returns the exit code of Cargo. It
    /// records the path method that the host reported in the path methods
    /// of `context`, and prints its warning when it has one. In plain mode,
    /// `prompt` asks before the host gets rustup.
    ///
    /// The calls repair `stale tree`, `stale env`, `stale times`, and
    /// `missing rustup` once each. A call ends at most once with a restart
    /// for a changed dev shell, because the derivation is confirmed after
    /// it. The loop therefore ends.
    pub fn run(
        &self,
        remote: &impl RemoteHost,
        context: &CallContext<'_>,
        output: &mut CallOutput<'_, impl Write>,
        prompt: &mut RustupPrompt<impl BufRead, impl Write>,
    ) -> Result<u8, CargoError> {
        let CallContext {
            nix,
            state,
            methods,
            system,
        } = *context;
        let target = if *system == self.local_system {
            let nonce = random_bytes::<MARKER_NONCE_LEN>().map_err(CargoError::Random)?;
            let marker = ReportMarker::new(nonce);
            let synced_through = self.local_target.synced_through()?;
            match self.target_policy {
                TargetSyncPolicy::Full => TargetPlan::Sync {
                    marker,
                    synced_through,
                    manifest: self.local_target.manifest_scope(),
                },
                TargetSyncPolicy::Lightweight => TargetPlan::Track {
                    marker,
                    synced_through,
                },
                TargetSyncPolicy::Programs => TargetPlan::Copy {
                    marker,
                    synced_through,
                    listing: ReportListing::Programs {
                        strip: self.strip_programs,
                    },
                },
                TargetSyncPolicy::Docs => TargetPlan::Copy {
                    marker,
                    synced_through,
                    listing: ReportListing::Folders,
                },
                TargetSyncPolicy::Run => TargetPlan::Copy {
                    marker,
                    synced_through,
                    listing: ReportListing::Run {
                        strip: self.strip_programs,
                    },
                },
            }
        } else {
            // The record reads `cargo metadata` through `/proc`, as the
            // report of a Linux host does.
            TargetPlan::StaysRemote {
                record: system.as_str().ends_with("-linux"),
            }
        };
        // The snapshot runs while the dev shell is evaluated or looked up.
        let (mut sync, mut env) = thread::scope(|scope| {
            let sync = scope.spawn(|| self.prepare_sync(self.time_scope()?));
            let env = CallEnv::start(&self.env, nix, state, &self.worktree, system);
            let sync = sync
                .join()
                .unwrap_or_else(|payload| panic::resume_unwind(payload));
            Ok::<_, CargoError>((sync?, env?))
        })?;
        let mut repairs = Repairs::default();
        loop {
            let script = self.script(&sync, &env, &target);
            let outcome = runner::run(
                remote.script_command(),
                &script,
                sync.pack.as_deref(),
                output,
                env.stop(),
            )
            .map_err(CargoError::from_run);
            // A call that the host ended before Cargo can have failed to
            // build a dev shell that the project no longer has, so only the
            // evaluation says whether it counts. A lost connection does not
            // wait for it.
            let outcome = match outcome {
                Err(error) if !matches!(error, CargoError::Run(RunError::Status { .. })) => {
                    return Err(error);
                }
                outcome => outcome,
            };
            // D-021: no result counts before the evaluation confirmed the
            // derivation of the call.
            let (settled_env, settled) = env.settle(state, &self.worktree, system)?;
            env = settled_env;
            if let Settled::Changed(drv) = settled {
                eprintln!(
                    "cargo-offload: the dev shell changed; running the call again with {drv}"
                );
                continue;
            }
            match outcome? {
                RunOutcome::Finished {
                    exit,
                    paths,
                    report,
                } => {
                    // `ready` came, so the remote repository holds the
                    // snapshot, whatever the exit code of Cargo.
                    self.confirmed
                        .confirm(&self.worktree, sync.plan.snapshot())?;
                    let Some(method) = paths else {
                        debug_assert!(false, "the script of a Cargo command has same paths");
                        return Err(CargoError::NoPathMethod);
                    };
                    if let Some(warning) = methods.record(&self.host, method)? {
                        eprintln!("{warning}");
                    }
                    let clippy_reason =
                        clippy_warning_reason(self.clippy, self.rustup_home.is_some(), method);
                    if let Some(reason) = clippy_reason
                        && let Some(warning) = methods.record_clippy(&self.host, reason)?
                    {
                        eprintln!("{warning}");
                    }
                    warn_hidden_outside(&self.host, method, &sync.outside_folders);
                    // A lost connection ends here, before the sync.
                    let code = cargo_exit(exit)?;
                    self.finish_target(
                        remote,
                        &target,
                        system,
                        report,
                        (sync.call, code),
                        output.publisher,
                    )?;
                    return Ok(code);
                }
                RunOutcome::Repair(repair) => {
                    repairs.record(repair)?;
                    output.publisher.phase(match repair {
                        Repair::StaleEnv => Phase::DevShell,
                        Repair::MissingRustup => Phase::Rustup,
                        Repair::StaleTree | Repair::StaleTimes => Phase::Snapshot,
                    });
                    self.repair(repair, remote, &mut env, &mut sync, prompt)?;
                }
                RunOutcome::Stopped => {
                    debug_assert!(
                        false,
                        "only an evaluation that differs stops a call, and settle restarts then"
                    );
                    unreachable!("only an evaluation that differs stops a call");
                }
            }
        }
    }

    /// Syncs the remote target folder into the local worktree after Cargo
    /// exited (`docs/target-sync.md`), or says that it stays remote. The
    /// sync publishes its phase and its bytes to `publisher`.
    fn finish_target(
        &self,
        remote: &impl RemoteHost,
        target: &TargetPlan,
        system: &NixSystem,
        report: Option<Vec<u8>>,
        (call, code): (CallTime, u8),
        publisher: &Publisher,
    ) -> Result<(), CargoError> {
        let host = self.host.as_str();
        let on_event = |event: SyncEvent<'_>| match event {
            SyncEvent::LockWait(lock) => eprintln!(
                "cargo-offload: waiting for the local Cargo lock {}",
                lock.display()
            ),
            // Another sync holds it for one index update.
            SyncEvent::IndexWait(_) => {}
            SyncEvent::LocalCopy { bytes } => {
                publisher.phase(Phase::LocalCopy(Transfer::new(Some(bytes))));
            }
            SyncEvent::Copied(bytes) => publisher.transferred(bytes),
            SyncEvent::LocalCopyDone { bytes } => {
                publisher.copied_from_siblings(bytes);
                publisher.phase(Phase::TargetSync(Transfer::new(None)));
            }
            SyncEvent::Transferred(done) => publisher.transfer_done(done),
        };
        match target {
            TargetPlan::StaysRemote { .. } => {
                eprintln!(
                    "cargo-offload: {host} builds for {}, this machine is {}: the target stays \
                     on {host}",
                    system.as_str(),
                    self.local_system.as_str()
                );
                Ok(())
            }
            TargetPlan::Track { .. } => {
                let report = parse_target_report(report.as_deref())?;
                validate_target_metadata(&report)?;
                Ok(())
            }
            TargetPlan::Copy { listing, .. } => {
                publisher.phase(Phase::TargetSync(Transfer::new(None)));
                self.copy_part(remote, *listing, report, code, on_event)
            }
            TargetPlan::Sync { .. } => {
                publisher.phase(Phase::TargetSync(Transfer::new(None)));
                let report = parse_target_report(report.as_deref())?;
                let synced = sync_target(
                    &report,
                    &self.local_target,
                    call,
                    |folder| remote.target_transfer(&format!("{}/{folder}", self.remote_tree)),
                    on_event,
                )?;
                match synced {
                    TargetSync::Copied => warn_tracked_env(&report, &self.local_target),
                    TargetSync::Outside(path) => self.warn_outside(&path),
                }
                if code == 0 {
                    self.set_launch(self.local_run.clone().map(Launch::Cargo));
                }
                Ok(())
            }
        }
    }

    /// Copies `doc/`, the programs, or the program of `run` (D-070), as the
    /// report of `listing` names them.
    fn copy_part(
        &self,
        remote: &impl RemoteHost,
        listing: ReportListing,
        report: Option<Vec<u8>>,
        code: u8,
        on_event: impl FnMut(SyncEvent<'_>),
    ) -> Result<(), CargoError> {
        let report = parse_target_report(report.as_deref())?;
        if report.strip_missing() {
            eprintln!(
                "cargo-offload: {} has no `strip`, so the programs come back with their debug \
                 information",
                self.host.as_str()
            );
        }
        for program in report.strip_failed() {
            eprintln!("cargo-offload: `strip` failed for {program}, so it came back whole");
        }
        let copying = match listing {
            ReportListing::Folders => Copying::Docs,
            _ => Copying::Programs,
        };
        let copied = copy_target(
            &report,
            &self.local_target,
            copying,
            |folder| match copying {
                Copying::Docs => remote.target_transfer(&format!("{}/{folder}", self.remote_tree)),
                Copying::Programs => remote.target_transfer(&format!(
                    "{REMOTE_ROOT}/ws/{}/programs",
                    self.worktree.as_str()
                )),
            },
            on_event,
        )?;
        let run = matches!(listing, ReportListing::Run { .. })
            && code == 0
            && !self.local_run.as_ref().is_some_and(LocalRun::asks_help);
        match copied {
            TargetSync::Copied if run => {
                let info = report.run_info().ok_or(TargetSyncError::NoProgram)?;
                let CargoTarget::Worktree(folder) = report.target() else {
                    return Err(TargetSyncError::NoProgram.into());
                };
                self.set_launch(self.local_run.as_ref().map(|run| {
                    run.program(
                        info,
                        &self.repository.worktree().join(folder),
                        self.repository.worktree(),
                        &self.current_dir,
                        &self.local_cargo,
                    )
                }));
            }
            TargetSync::Copied => {}
            TargetSync::Outside(path) => {
                self.warn_outside(&path);
                // Nothing came back, so the local Cargo builds the program.
                if run {
                    self.set_launch(self.local_run.clone().map(Launch::Cargo));
                }
            }
        }
        Ok(())
    }

    fn set_launch(&self, launch: Option<Launch>) {
        *self
            .launch
            .lock()
            .expect("nothing panics while it holds this lock") = launch;
    }

    fn warn_outside(&self, path: &Path) {
        eprintln!(
            "cargo-offload: the target folder {} lies outside the worktree, so it stays on {}",
            path.display(),
            self.host.as_str()
        );
    }

    /// The script of one call: the sync of `sync` at its local time, the
    /// environment `env`, Cargo in the work folder, and the target report
    /// of `target`.
    fn script(&self, sync: &PreparedSync, env: &CallEnv, target: &TargetPlan) -> RemoteScript {
        // A local folder that holds no tracked file is not in the snapshot.
        // Cargo then starts in the same empty folder as locally.
        let make_work_dir = ScriptStep::command(
            ScriptCommand::new(fixed_word("mkdir"))
                .arg(fixed_word("-p"))
                .arg(fixed_word("--"))
                .arg(self.work_dir.clone()),
        );
        let mut command = with_compiler_cache(self.cargo.clone(), &self.build_env);
        if let TargetPlan::Copy {
            listing: ReportListing::Run { .. },
            ..
        } = target
        {
            let workspace = format!("{REMOTE_ROOT}/ws/{}", self.worktree.as_str());
            command = record_cargo_run(
                ShellWord::home_path(&workspace)
                    .expect("a relative path under REMOTE_ROOT holds no NUL byte"),
                &command,
            );
        }
        let builder = RemoteScript::builder(self.sync.workspace(), self.work_dir.clone(), command);
        let builder = self.sync.clone().at(sync.call).apply_to(
            builder,
            &sync.plan,
            &sync.times,
            sync.outside.as_ref(),
        );
        let builder = match env {
            CallEnv::Nix(dev_shell) => {
                let nix = NixSteps::new(REMOTE_ROOT, &self.worktree, dev_shell.drv())
                    .expect("REMOTE_ROOT is a fixed relative path");
                builder
                    .guard(nix.guard())
                    .after_pack(nix.realise())
                    .after_pack(make_work_dir)
                    .command_prefix(nix.command_prefix())
            }
            // The toolchain step runs in the work folder, so it comes after
            // the folder exists.
            CallEnv::Plain {
                toolchain, install, ..
            } => {
                let plain =
                    PlainSteps::new(REMOTE_ROOT, self.work_dir.clone(), *toolchain, *install)
                        .expect("REMOTE_ROOT is a fixed relative path");
                builder
                    .guard(plain.guard())
                    .after_pack(plain.rustup())
                    .after_pack(make_work_dir)
                    .after_pack(plain.toolchain())
            }
        };
        let builder = builder
            .same_paths(sync.same_paths.clone())
            .subcommand(&self.subcommand)
            .progress_width(self.progress)
            .cargo_build_env(self.build_env.clone())
            .after_command(remote_housekeeping().floor_step());
        let (marker, synced_through, manifest, listing) = match target {
            TargetPlan::Sync {
                marker,
                synced_through,
                manifest,
            } => (marker, *synced_through, *manifest, ReportListing::Units),
            TargetPlan::Copy {
                marker,
                synced_through,
                listing,
            } => (marker, *synced_through, ManifestScope::None, *listing),
            TargetPlan::Track {
                marker,
                synced_through,
            } => (
                marker,
                *synced_through,
                ManifestScope::None,
                ReportListing::Folders,
            ),
            TargetPlan::StaysRemote { record: false } => return builder.build(),
            TargetPlan::StaysRemote { record: true } => {
                return builder
                    .target_record(TargetRecordStep::new(
                        ShellWord::home_path(&self.remote_tree)
                            .expect("a relative path under REMOTE_ROOT holds no NUL byte"),
                        self.target_args.clone(),
                    ))
                    .build();
            }
        };
        builder
            .target_report(
                TargetReportStep::new(
                    marker.clone(),
                    ShellWord::home_path(&self.remote_tree)
                        .expect("a relative path under REMOTE_ROOT holds no NUL byte"),
                    sync.call,
                    synced_through,
                    self.target_args.clone(),
                    manifest,
                )
                .listing(listing),
            )
            .build()
    }
}

/// The rustup-mirror warning that plain-mode `clippy` needs, if any.
/// Cargo puts the absolute `clippy-driver` path in every unit hash.
fn clippy_warning_reason(
    clippy: bool,
    has_rustup_home: bool,
    method: PathMethod,
) -> Option<paths::ClippyWarningReason> {
    if !clippy {
        return None;
    }
    match (method, has_rustup_home) {
        (PathMethod::Namespace, true) => None,
        (_, false) => Some(paths::ClippyWarningReason::NoRustup),
        (PathMethod::Direct(_) | PathMethod::Unmirrored(_), true) => {
            Some(paths::ClippyWarningReason::NoNamespace(
                method
                    .refusal()
                    .expect("a method without a namespace has a refusal"),
            ))
        }
    }
}

/// Says that remote Cargo cannot see the outside path folders `outside`
/// when the host selected no namespace: only the namespace shows them at
/// their local paths (D-026), so remote Cargo does not find these path
/// dependencies. The line comes on each call, as the call fails then.
fn warn_hidden_outside(host: &Host, method: PathMethod, outside: &[PathBuf]) {
    let reason = match method {
        PathMethod::Namespace => return,
        PathMethod::Direct(reason) | PathMethod::Unmirrored(reason) => reason,
    };
    if outside.is_empty() {
        return;
    }
    let folders: Vec<String> = outside
        .iter()
        .map(|folder| folder.display().to_string())
        .collect();
    eprintln!(
        "cargo-offload: {} runs Cargo without the mount namespace ({}), so remote Cargo does \
         not find the path dependencies outside the worktree: {}",
        host.as_str(),
        reason.word(),
        folders.join(", ")
    );
}

/// Prints one line for each variable that a synced build script tracks
/// and whose value differs from this environment (D-046), or why the
/// comparison failed. The line names the variable, never its value.
fn warn_tracked_env(report: &TargetReport, local: &LocalTarget) {
    match tracked_env_differences(report, local, |var| env::var(var).ok()) {
        Ok(differences) => {
            for difference in differences {
                eprintln!("cargo-offload: {difference}");
            }
        }
        Err(error) => {
            let mut line = format!(
                "cargo-offload: cannot compare the environment that build scripts track: {error}"
            );
            let mut source = error.source();
            while let Some(cause) = source {
                line.push_str(&format!(": {cause}"));
                source = cause.source();
            }
            eprintln!("{line}");
        }
    }
}

fn fixed_word(text: &'static str) -> ShellWord {
    ShellWord::quote(text).expect("fixed words hold no NUL byte")
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
