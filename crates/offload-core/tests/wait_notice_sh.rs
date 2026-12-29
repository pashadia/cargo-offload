//! A step that waits for a lock of the remote host says so on standard
//! error (`docs/transport.md`, section "Waiting for a lock"). The generated
//! scripts run in a local `sh`, with one lock tool at a time on `PATH`.

use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::{fs::PermissionsExt, fs::symlink, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

use offload_core::{
    BOOTSTRAP_COMMAND, ClientId, GcRun, HostClock, Housekeeping, NixSteps, PlainSteps,
    RemoteScript, RustupInstall, ScriptBuilder, ScriptCommand, ScriptStep, ShellWord,
    StoreDerivation, ToolchainSource, WorktreeKey,
};
use tempfile::TempDir;

mod support;
use support::ProcessGroup;

const ROOT: &str = ".cache/cargo-offload";
const DRV: &str = "/nix/store/0c8k3gdsx5h4ac0pnbgk1f8w0rsckkxc-nix-shell.drv";
/// Far longer than a script needs, far shorter than the limit of a test.
const LINE_TIMEOUT: Duration = Duration::from_secs(20);

fn word(value: &str) -> ShellWord {
    ShellWord::quote(value).expect("test values have no NUL byte")
}

fn path_word(path: &Path) -> ShellWord {
    ShellWord::quote_os(path.as_os_str()).expect("temp paths are UTF-8")
}

/// Holds the lock of `path` as another call does.
fn hold(path: &Path) -> File {
    fs::create_dir_all(path.parent().expect("a folder")).expect("lock folder");
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("lock file");
    file.lock().expect("lock");
    file
}

/// The one lock tool of a host.
#[derive(Clone, Copy, Debug)]
enum Tool {
    Flock,
    Lockf,
    Perl,
}

/// macOS `lockf` in the two forms that the scripts use, on top of `flock`.
const FAKE_LOCKF: &str = r#"case "$*" in
  '-s '[0-9]) exec "$REAL_FLOCK" "$2" ;;
  '-s -t 0 '[0-9]) exec "$REAL_FLOCK" -n "$4" ;;
  *) echo "lockf: $*" >&2; exit 64 ;;
esac
"#;

struct Host {
    home: TempDir,
}

impl Host {
    /// A host whose `PATH` holds the programs of this machine without its
    /// lock tools and without rustup and Nix, then `tool`.
    fn new(tool: Tool) -> Self {
        let host = Self {
            home: TempDir::new().expect("temp dir"),
        };
        fs::create_dir_all(host.path("bin")).expect("bin");
        for name in [
            "sh", "dd", "env", "sort", "cut", "uniq", "true", "stat", "id", "uname", "xargs",
            "tee", "od", "setsid", "readlink", "cat", "mkdir", "rm", "rmdir", "mv", "ln", "date",
            "sleep", "touch", "wc", "tr", "head", "awk", "git", "df", "find", "sed", "grep", "ls",
            "dirname", "basename", "kill",
        ] {
            if let Some(program) = find(name) {
                symlink(program, host.path("bin").join(name)).expect("link");
            }
        }
        match tool {
            Tool::Flock => link(&host, "flock"),
            Tool::Perl => link(&host, "perl"),
            Tool::Lockf => host.program("lockf", FAKE_LOCKF),
        }
        host
    }

    fn path(&self, path: &str) -> PathBuf {
        self.home.path().join(path)
    }

    fn state(&self, path: &str) -> PathBuf {
        self.path(ROOT).join(path)
    }

    fn program(&self, name: &str, body: &str) {
        let path = self.path("bin").join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}")).expect("program");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    /// A call of the workspace `ws/w` that runs the shell text `body`.
    fn call(&self, body: &str) -> ScriptBuilder {
        let work_dir = self.path("src");
        fs::create_dir_all(&work_dir).expect("work folder");
        RemoteScript::builder(
            path_word(&self.state("ws/w")),
            path_word(&work_dir),
            ScriptCommand::new(word("sh"))
                .arg(word("-c"))
                .arg(word(body)),
        )
    }

    fn start(&self, script: &RemoteScript) -> Running {
        let mut child = Command::new(self.path("bin/sh"))
            .args(["-c", BOOTSTRAP_COMMAND])
            .env("PATH", self.path("bin"))
            .env("HOME", self.home.path())
            .env("REAL_FLOCK", find("flock").expect("flock"))
            .current_dir(self.home.path())
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("sh runs");
        let group = ProcessGroup::new(&child);
        child
            .stdin
            .as_mut()
            .expect("piped")
            .write_all(&script.stdin_prefix())
            .expect("write script");
        Running {
            errors: lines(child.stderr.take().expect("piped")),
            output: lines(child.stdout.take().expect("piped")),
            child,
            group,
        }
    }
}

fn find(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH").expect("PATH"))
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

fn link(host: &Host, name: &str) {
    let program = find(name).unwrap_or_else(|| panic!("{name} on PATH"));
    symlink(program, host.path("bin").join(name)).expect("link");
}

fn lines(stream: impl Read + Send + 'static) -> Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stream).lines() {
            if sender.send(line.expect("UTF-8")).is_err() {
                break;
            }
        }
    });
    receiver
}

struct Running {
    errors: Receiver<String>,
    output: Receiver<String>,
    child: Child,
    group: ProcessGroup,
}

impl Running {
    fn error_line(&self) -> String {
        self.errors
            .recv_timeout(LINE_TIMEOUT)
            .expect("a line on standard error")
    }

    fn output_line(&self) -> String {
        self.output
            .recv_timeout(LINE_TIMEOUT)
            .expect("a line on standard output")
    }

    /// The other lines of both streams, after the script succeeded.
    fn finish(mut self) -> (Vec<String>, Vec<String>) {
        let output = self.output.iter().collect();
        let errors = self.errors.iter().collect();
        let status = self.child.wait().expect("wait");
        self.group.disarm();
        assert!(status.success(), "{status}: {errors:?}");
        (output, errors)
    }
}

#[test]
fn a_waiting_call_names_the_command_that_it_waits_for() {
    for tool in [Tool::Flock, Tool::Lockf, Tool::Perl] {
        println!("step: {tool:?}");
        let host = Host::new(tool);
        let first = host.start(
            &host
                .call("echo started; while [ ! -e ../go ]; do sleep 0.05; done")
                .subcommand("nextest")
                .build(),
        );
        assert_eq!(first.output_line(), "cargo-offload ready");
        assert_eq!(first.output_line(), "started");

        let second = host.start(&host.call("echo ran").subcommand("check").build());
        let line = second.error_line();
        let age = line
            .strip_prefix(
                "cargo-offload: waiting for a running command of this worktree on the remote \
                 host: cargo nextest, started ",
            )
            .and_then(|rest| rest.strip_suffix("s ago"))
            .unwrap_or_else(|| panic!("{tool:?}: {line:?}"));
        assert!(age.parse::<u64>().is_ok_and(|age| age < 60), "{line:?}");
        assert!(second.output.try_recv().is_err(), "it still waits");

        fs::write(host.path("go"), "").expect("release");
        let (output, errors) = first.finish();
        assert_eq!((output, errors), (vec![], vec![]), "it did not wait");
        let (output, errors) = second.finish();
        assert_eq!(output, ["cargo-offload ready", "ran"]);
        assert_eq!(errors, [""; 0], "one line for one wait");
    }
}

/// The holder file of a killed call stays; its process is gone.
#[test]
fn a_waiting_call_never_names_a_command_that_is_gone() {
    let host = Host::new(Tool::Flock);
    let mut ended = Command::new("true").spawn().expect("true");
    let gone = ended.id();
    ended.wait().expect("wait");
    let lock = hold(&host.state("ws/w/lock"));
    for holder in [
        Some(format!("{gone} 1700000000 test\n")),
        Some("12".into()),
        None,
    ] {
        let file = host.state("ws/w").join(RemoteScript::HOLDER_FILE);
        match &holder {
            Some(text) => fs::write(&file, text).expect("holder"),
            None => fs::remove_file(&file).expect("holder"),
        }
        let call = host.start(&host.call("echo ran").build());
        assert_eq!(
            call.error_line(),
            "cargo-offload: waiting for a running command of this worktree on the remote host",
            "{holder:?}"
        );
    }
    drop(lock);
}

/// Arguments can hold a secret, and only a plain name fits on the line.
#[test]
fn the_holder_file_takes_only_a_plain_subcommand() {
    for (name, plain) in [("test", true), ("a b", false), ("x\ny", false), ("", false)] {
        let host = Host::new(Tool::Flock);
        host.start(&host.call("echo ran").subcommand(name).build())
            .finish();
        let file = host.state("ws/w").join(RemoteScript::HOLDER_FILE);
        assert_eq!(file.exists(), plain, "{name:?}");
    }
}

#[test]
fn a_call_says_that_it_waits_for_the_prune_of_its_repository() {
    for tool in [Tool::Flock, Tool::Perl] {
        let host = Host::new(tool);
        let repository = host.state("repos/v1/r");
        let lock = hold(&repository.join("lock"));
        let script = host
            .call("echo ran")
            .source_apply(
                path_word(&repository),
                ScriptStep::command(ScriptCommand::new(word("true"))),
            )
            .build();

        let call = host.start(&script);
        assert_eq!(
            call.error_line(),
            "cargo-offload: waiting for cargo offload gc, which prunes this repository on the \
             remote host",
            "{tool:?}"
        );
        drop(lock);
        assert_eq!(call.finish().0, ["cargo-offload ready", "ran"]);
    }
}

fn nix_host(tool: Tool) -> (Host, NixSteps) {
    let host = Host::new(tool);
    host.program("nix-store", "exit 0\n");
    host.program("nix", "exit 0\n");
    let worktree =
        WorktreeKey::new(ClientId::from_bytes([7; 16]), Path::new("/project")).expect("key");
    let drv = StoreDerivation::parse(DRV).expect("derivation");
    let steps = NixSteps::new(ROOT, &worktree, &drv).expect("steps");
    fs::create_dir_all(host.state(&format!("ws/{}", worktree.as_str()))).expect("workspace");
    (host, steps)
}

const DEV_SHELL_WAIT: &str =
    "cargo-offload: waiting for a call that builds this dev shell on the remote host";

#[test]
fn a_call_says_that_it_waits_for_the_dev_shell_build_of_another_one() {
    for tool in [Tool::Flock, Tool::Lockf, Tool::Perl] {
        let (host, nix) = nix_host(tool);
        let env = host.state("envs/v1/0c8k3gdsx5h4ac0pnbgk1f8w0rsckkxc");

        println!("step: {tool:?}, the build job of the guard");
        let lock = hold(&env.join("lock"));
        let script = host
            .call("echo ran")
            .guard(nix.guard())
            .after_pack(nix.realise())
            .build();
        let call = host.start(&script);
        assert!(call.error_line().contains("building the dev shell"));
        assert_eq!(call.error_line(), DEV_SHELL_WAIT);
        fs::write(env.join("profile"), "").expect("the other call built it");
        drop(lock);
        assert_eq!(call.finish().0, ["cargo-offload ready", "ran"]);

        println!("step: {tool:?}, the realisation after the pack");
        fs::remove_file(env.join("profile")).expect("remove the profile");
        let lock = hold(&env.join("lock"));
        let call = host.start(&host.call("echo ran").after_pack(nix.realise()).build());
        assert_eq!(call.error_line(), DEV_SHELL_WAIT);
        fs::write(env.join("profile"), "").expect("the other call built it");
        drop(lock);
        assert_eq!(call.finish().0, ["cargo-offload ready", "ran"]);
    }
}

#[test]
fn a_call_says_that_it_waits_for_the_rustup_installation_of_another_one() {
    let host = Host::new(Tool::Flock);
    let plain = PlainSteps::new(
        ROOT,
        path_word(&host.path("src")),
        ToolchainSource::Stable,
        RustupInstall::Approved,
    )
    .expect("steps");
    let lock = hold(&host.state("rustup/lock"));
    let call = host.start(
        &host
            .call("echo ran")
            .guard(plain.guard())
            .after_pack(plain.rustup())
            .build(),
    );
    assert_eq!(
        call.error_line(),
        "cargo-offload: waiting for a call that installs rustup on the remote host"
    );

    let rustup = host.state("rustup/cargo/bin/rustup");
    fs::create_dir_all(rustup.parent().expect("bin")).expect("bin");
    fs::copy(find("true").expect("true"), &rustup).expect("the other call installed it");
    drop(lock);
    assert_eq!(call.finish().0, ["cargo-offload ready", "ran"]);
}

#[test]
fn gc_says_what_it_waits_for() {
    let host = Host::new(Tool::Flock);
    let repository = host.state(&format!("repos/v1/{}", "1".repeat(64)));
    fs::create_dir_all(repository.join("repo.git")).expect("repository");
    let status = Command::new("git")
        .args(["init", "-q", "--bare"])
        .arg(repository.join("repo.git"))
        .status()
        .expect("git runs");
    assert!(status.success());
    let sync = hold(&repository.join("lock"));
    let floor = hold(&host.state("floor-lock"));

    let script =
        Housekeeping::new(path_word(&host.path(ROOT))).gc_script(GcRun::Delete, HostClock::Host);
    let gc = host.start(&script);
    assert_eq!(
        gc.error_line(),
        "cargo-offload: waiting for running commands that sync this repository"
    );
    drop(sync);
    assert_eq!(
        gc.error_line(),
        "cargo-offload: waiting for a running free space check"
    );
    drop(floor);
    assert_eq!(gc.finish().1, [""; 0]);
}
