//! Boundary tests of the housekeeping: the script of `cargo offload gc`, the
//! free-space floor after a call, and the repository lock between a sync and
//! the prune. The scripts run in a local `sh` through the same bootstrap
//! that SSH gives the login shell, against a state folder in a temporary
//! folder whose path holds a space and a single quote.
//!
//! Ages come from set file times and a fixed clock, and the disk is a fake
//! `df` on `PATH`. No test waits on time: each wait is for an event on a
//! FIFO, for a lock, or for a waiter in `/proc/locks`.

use std::{
    fs::{self, File, FileTimes, OpenOptions, Permissions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt, symlink},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Output, Stdio},
    slice,
    sync::mpsc,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use offload_core::{
    BOOTSTRAP_COMMAND, CallTime, GcRun, HostClock, Housekeeping, ManifestScope, RemoteScript,
    ReportMarker, ScriptCommand, ScriptStep, ShellWord, TargetArgs, TargetReportStep,
    limits::{GC_UNUSED_AGE, free_floor},
};
use tempfile::TempDir;

mod support;
use support::ProcessGroup;
#[path = "support/cargo_target.rs"]
mod cargo_target;
use cargo_target::{CARGO_TAG, build_with_a_missing_manifest};

/// The fixed clock of the remote host, in seconds since the Unix epoch.
const NOW: u64 = 2_000_000_000;
const DAY: u64 = 24 * 60 * 60;
const GIB_IN_KIB: u64 = 1 << 20;

fn word(value: &str) -> ShellWord {
    ShellWord::quote(value).expect("test values have no NUL byte")
}

fn path_word(path: &Path) -> ShellWord {
    ShellWord::quote_os(path.as_os_str()).expect("temp paths are UTF-8")
}

/// A workspace or repository key: 64 times `digit`, a hex digit.
fn key(digit: char) -> String {
    digit.to_string().repeat(64)
}

fn mkfifo(path: &Path) {
    let status = Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("mkfifo runs");
    assert!(status.success(), "mkfifo {}", path.display());
}

fn write_fifo(path: &Path, line: &str) {
    let mut fifo = OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open FIFO");
    writeln!(fifo, "{line}").expect("write FIFO");
}

fn read_fifo(path: &Path) -> String {
    let mut text = String::new();
    File::open(path)
        .and_then(|mut fifo| fifo.read_to_string(&mut text))
        .expect("read FIFO");
    text
}

/// Sets the modification time of `path`, a file or a folder, to `age`
/// seconds before [`NOW`].
fn set_age(path: &Path, age: u64) {
    let time = UNIX_EPOCH + Duration::from_secs(NOW - age);
    File::open(path)
        .and_then(|file| file.set_times(FileTimes::new().set_modified(time)))
        .expect("set file time");
}

/// A fake `df` that reports a disk of `total` KiB with `free` KiB free,
/// plus `step` KiB for each listed target folder that is gone. With the
/// file `gate`, it removes the file, writes `started` into the FIFO
/// `events`, and waits for a line on the FIFO `go`.
const FAKE_DF: &str = r#"#!/bin/sh
read -r total free step <"$FAKE_DF_DIR/disk"
while read -r t; do [ -d "$t" ] || free=$((free + step)); done <"$FAKE_DF_DIR/targets"
if [ -e "$FAKE_DF_DIR/gate" ]; then
  rm -f "$FAKE_DF_DIR/gate"
  echo started >"$FAKE_DF_DIR/events"
  read -r _ <"$FAKE_DF_DIR/go" || exit 1
fi
echo 'Filesystem 1024-blocks Used Available Capacity Mounted on'
echo "fake $total $((total - free)) $free 50% /"
"#;

/// The remote host of one test: the state folder `root`, a `bin` folder
/// first on `PATH` with the fake `df`, and the files of the fake disk.
struct Host {
    _dir: TempDir,
    root: PathBuf,
    df: PathBuf,
    bin: PathBuf,
}

impl Host {
    fn new() -> Self {
        Self::with_state_folder("state folder's")
    }

    /// A host whose state folder has the name `name`.
    fn with_state_folder(name: &str) -> Self {
        let dir = TempDir::new().expect("temp dir");
        let base = fs::canonicalize(dir.path()).expect("temp dir path");
        let root = base.join(name);
        let (df, bin) = (base.join("df"), base.join("bin"));
        for folder in [&root, &df, &bin] {
            fs::create_dir(folder).expect("create folder");
        }
        mkfifo(&df.join("events"));
        mkfifo(&df.join("go"));
        let host = Self {
            _dir: dir,
            root,
            df,
            bin,
        };
        host.fake_tool("df", FAKE_DF);
        host.disk(1000 * GIB_IN_KIB, 900 * GIB_IN_KIB, 0, &[]);
        host
    }

    /// Puts the script `text` before the tool `name` of the host.
    fn fake_tool(&self, name: &str, text: &str) {
        let path = self.bin.join(name);
        fs::write(&path, text).expect("write fake tool");
        fs::set_permissions(&path, Permissions::from_mode(0o755)).expect("make it executable");
    }

    /// The fake disk: `total` and `free` KiB, and `step` KiB more free
    /// space for each folder of `targets` that is gone.
    fn disk(&self, total: u64, free: u64, step: u64, targets: &[PathBuf]) {
        fs::write(self.df.join("disk"), format!("{total} {free} {step}\n")).expect("disk");
        let listed: String = targets
            .iter()
            .map(|target| format!("{}\n", target.display()))
            .collect();
        fs::write(self.df.join("targets"), listed).expect("targets");
    }

    fn housekeeping(&self) -> Housekeeping {
        Housekeeping::new(path_word(&self.root))
    }

    fn workspace_dir(&self, key: &str) -> PathBuf {
        self.root.join("ws").join(key)
    }

    /// A workspace whose `last-use` is `age` seconds old, with a target
    /// folder that its record names.
    fn workspace(&self, key: &str, age: u64) -> PathBuf {
        let ws = self.workspace_dir(key);
        let target = ws.join("src").join("target");
        fs::create_dir_all(target.join("debug")).expect("target");
        fs::write(target.join("debug").join("app"), b"binary").expect("artifact");
        fs::write(target.join("CACHEDIR.TAG"), CARGO_TAG).expect("tag");
        fs::write(ws.join("target"), format!("{}\n", target.display())).expect("record");
        fs::write(ws.join("layout-version"), "1\n").expect("current layout");
        fs::write(ws.join("last-use"), b"").expect("last-use");
        set_age(&ws.join("last-use"), age);
        target
    }

    /// [`workspace`](Self::workspace) as a call that was cut off leaves it:
    /// no record names the target folder that Cargo made.
    fn unrecorded_workspace(&self, key: &str) -> PathBuf {
        let target = self.workspace(key, 5 * DAY);
        fs::remove_file(self.workspace_dir(key).join("target")).expect("record");
        target
    }

    /// A dev shell profile folder whose `last-use` is `age` seconds old.
    fn profile(&self, hash: &str, age: u64) -> PathBuf {
        let env = self.root.join("envs/v1").join(hash);
        fs::create_dir_all(&env).expect("env");
        fs::write(env.join("last-use"), b"").expect("last-use");
        set_age(&env.join("last-use"), age);
        env
    }

    /// `sh -c <bootstrap>` in the state folder, in a process group of its
    /// own, with the fake `df` first on `PATH` and git without the
    /// configuration of the host.
    fn command(&self) -> Command {
        let path = std::env::var_os("PATH").expect("PATH names the shell tools");
        let mut search = self.bin.clone().into_os_string();
        search.push(":");
        search.push(path);
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(BOOTSTRAP_COMMAND)
            .env("PATH", search)
            .env("FAKE_DF_DIR", &self.df)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(&self.root)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// Starts `script`. Standard input stays open, as SSH keeps it, so the
    /// watcher of a call script does not stop the call.
    fn start(&self, script: &RemoteScript) -> Child {
        let mut child = self.command().spawn().expect("sh runs");
        child
            .stdin
            .as_mut()
            .expect("piped")
            .write_all(&script.stdin_prefix())
            .expect("write script");
        child
    }

    fn run(&self, script: &RemoteScript) -> Output {
        finish(self.start(script))
    }
}

/// Reads standard output and standard error of `child` to their end,
/// which comes when the script and every process that holds them have
/// ended, then closes standard input and returns the exit status.
fn finish(mut child: Child) -> Output {
    let group = ProcessGroup::new(&child);
    let mut stderr = child.stderr.take().expect("piped");
    let errors = thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).expect("read stderr");
        bytes
    });
    let mut stdout = Vec::new();
    child
        .stdout
        .take()
        .expect("piped")
        .read_to_end(&mut stdout)
        .expect("read stdout");
    let stderr = errors.join().expect("stderr reader");
    let status = child.wait().expect("wait");
    group.disarm();
    Output {
        status,
        stdout,
        stderr,
    }
}

impl Host {
    fn gc(&self, run: GcRun) -> String {
        let output = self.run(&self.housekeeping().gc_script(run, HostClock::At(NOW)));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{}: {stderr}", output.status);
        assert_eq!(stderr, "");
        String::from_utf8(output.stdout).expect("UTF-8 output")
    }
}

/// A bare repository `repos/v1/<repository>/repo.git` with one commit for each
/// of `refs`, named `refs/offload/<key>`, and one commit without a ref.
/// Returns the commit of each ref and the unreferenced commit.
fn repository(host: &Host, repository: &str, refs: &[&str]) -> (PathBuf, Vec<String>, String) {
    let repo = host.root.join("repos/v1").join(repository).join("repo.git");
    fs::create_dir_all(&repo).expect("repo folder");
    git(&repo, &["init", "-q", "--bare"]);
    let tree = git(&repo, &["hash-object", "-t", "tree", "-w", "/dev/null"]);
    let commit = |message: &str| git(&repo, &["commit-tree", &tree, "-m", message]);
    let commits = refs
        .iter()
        .map(|key| {
            let id = commit(key);
            git(&repo, &["update-ref", &format!("refs/offload/{key}"), &id]);
            id
        })
        .collect();
    let unreferenced = commit("unreferenced");
    (repo, commits, unreferenced)
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg(format!("--git-dir={}", repo.display()))
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .stdin(Stdio::null())
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout)
        .expect("UTF-8")
        .trim()
        .to_owned()
}

fn has_object(repo: &Path, id: &str) -> bool {
    Command::new("git")
        .arg(format!("--git-dir={}", repo.display()))
        .args(["cat-file", "-e", id])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .expect("git runs")
        .success()
}

/// Holds the lock of `path` as a call does, with `flock(2)`.
fn hold_lock(path: &Path) -> File {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("lock file");
    file.lock().expect("lock");
    file
}

/// The state folder of the gc tests: workspaces just past the age limit,
/// exactly at it, below it, without `last-use`, and one past it that a
/// call holds; dev shell profiles past and below the limit; a repository
/// with the refs of all of them and of a workspace that is gone; and a
/// repository whose only ref is of a deleted workspace.
struct GcFixture {
    host: Host,
    repo: PathBuf,
    commits: Vec<String>,
    unreferenced: String,
    lonely: PathBuf,
    _held: File,
}

const LIMIT: u64 = GC_UNUSED_AGE.as_secs();

impl GcFixture {
    fn new() -> Self {
        let host = Host::new();
        host.workspace(&key('a'), LIMIT + 1);
        host.workspace(&key('b'), LIMIT);
        host.workspace(&key('c'), LIMIT - DAY);
        let without_last_use = host.workspace_dir(&key('d'));
        fs::create_dir_all(&without_last_use).expect("workspace");
        set_age(&without_last_use, LIMIT + DAY);
        host.workspace(&key('e'), 40 * DAY);
        let held = hold_lock(&host.workspace_dir(&key('e')).join("lock"));

        host.profile(&"0".repeat(32), LIMIT + 1);
        host.profile(&"1".repeat(32), LIMIT);
        let not_a_profile = host.root.join("envs/v1").join("scratch");
        fs::create_dir_all(&not_a_profile).expect("other folder");
        set_age(&not_a_profile, 100 * DAY);

        let (repo, commits, unreferenced) = repository(
            &host,
            &key('1'),
            &[&key('a'), &key('b'), &key('c'), &key('e'), &key('f')],
        );
        let (lonely, _, _) = repository(&host, &key('2'), &[&key('a')]);
        Self {
            host,
            repo,
            commits,
            unreferenced,
            lonely,
            _held: held,
        }
    }
}

#[test]
fn gc_deletes_what_is_unused_for_more_than_30_days_and_prunes_the_repositories() {
    let fixture = GcFixture::new();
    let host = &fixture.host;

    let output = host.gc(GcRun::Delete);

    let (a, d, e) = (key('a'), key('d'), key('e'));
    let (lonely, repo) = (key('2'), key('1'));
    let old = "0".repeat(32);
    // The least recently used first: e (40 days), d (31 days, by its
    // folder), a (30 days and one second).
    let expected = [
        format!("kept workspace {e}, unused for 40 days: in use"),
        format!("deleted workspace {d}, unused for 31 days: "),
        format!("deleted workspace {a}, unused for 30 days: "),
        format!("deleted dev shell profile {old}, unused for 30 days: "),
        format!("removed the ref of workspace {a} from repository {repo}"),
        format!(
            "removed the ref of workspace {} from repository {repo}",
            key('f')
        ),
        format!("pruned repository {repo}: "),
        format!("removed the ref of workspace {a} from repository {lonely}"),
        format!("deleted repository {lonely}, no workspace left: "),
        "freed ".to_owned(),
        "the Nix garbage collection of the host frees the store paths of the deleted dev shell \
         profiles"
            .to_owned(),
    ];
    let lines: Vec<&str> = output.lines().collect();
    assert_eq!(lines.len(), expected.len(), "{output}");
    for (line, start) in lines.iter().zip(&expected) {
        assert!(line.starts_with(start.as_str()), "{line:?} after {output}");
    }

    let ws = |digit| host.workspace_dir(&key(digit)).exists();
    assert_eq!(
        ['a', 'b', 'c', 'd', 'e'].map(ws),
        [false, true, true, false, true]
    );
    let env = |digit: &str| host.root.join("envs/v1").join(digit.repeat(32)).exists();
    assert_eq!([env("0"), env("1")], [false, true]);
    assert!(host.root.join("envs/v1").join("scratch").exists());
    let refs = git(
        &fixture.repo,
        &["for-each-ref", "--format=%(refname)", "refs/offload/"],
    );
    let kept: Vec<String> = ['b', 'c', 'e']
        .map(|digit| format!("refs/offload/{}", key(digit)))
        .into();
    assert_eq!(refs.lines().collect::<Vec<_>>(), kept);
    let present = |id: &String| has_object(&fixture.repo, id);
    assert_eq!(
        fixture.commits.iter().map(present).collect::<Vec<_>>(),
        [false, true, true, true, false],
        "the prune keeps exactly the commits of the remaining refs"
    );
    assert!(!present(&fixture.unreferenced));
    assert!(!fixture.lonely.exists());
    assert!(fixture.lonely.with_file_name("lock").exists());
}

/// Every file and folder below `root` with its kind, size, and file time.
fn tree_state(root: &Path) -> Vec<(PathBuf, bool, u64, SystemTime)> {
    let mut state = Vec::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder).expect("read folder") {
            let path = entry.expect("entry").path();
            let meta = fs::symlink_metadata(&path).expect("metadata");
            if meta.is_dir() {
                folders.push(path.clone());
            }
            let modified = meta.modified().expect("file time");
            state.push((path, meta.is_dir(), meta.len(), modified));
        }
    }
    state.sort();
    state
}

#[test]
fn gc_dry_run_lists_and_deletes_nothing() {
    let fixture = GcFixture::new();
    let host = &fixture.host;
    // Below the floor, so the dry run also lists target folders.
    let c_target = host.workspace_dir(&key('c')).join("src").join("target");
    host.disk(100 * GIB_IN_KIB, 2 * GIB_IN_KIB, 0, &[]);
    let before = tree_state(&host.root);

    let output = host.gc(GcRun::DryRun);

    assert_eq!(tree_state(&host.root), before, "{output}");
    let (a, c, repo) = (key('a'), key('c'), key('1'));
    for line in [
        "dry run: nothing is deleted".to_owned(),
        format!("would delete workspace {a}, unused for 30 days: "),
        format!("kept workspace {}, unused for 40 days: in use", key('e')),
        format!("would remove the ref of workspace {a} from repository {repo}"),
        format!("would prune repository {repo}"),
        format!("would delete repository {}, no workspace left: ", key('2')),
        format!("would delete the target folder of workspace {c}: "),
        "would free ".to_owned(),
    ] {
        assert!(
            output.lines().any(|out| out.starts_with(&line)),
            "{line:?} in {output}"
        );
    }
    assert!(c_target.exists());
}

#[test]
fn gc_records_a_floor_that_it_cannot_reach() {
    let host = Host::new();
    let targets = [
        host.workspace(&key('a'), 2 * DAY),
        host.workspace(&key('b'), DAY),
    ];
    // 10 GiB floor of a 100 GiB disk; 1 GiB free plus 1 GiB for each target.
    host.disk(100 * GIB_IN_KIB, GIB_IN_KIB, GIB_IN_KIB, &targets);

    let output = host.gc(GcRun::Delete);

    assert!(targets.iter().all(|target| !target.exists()), "{output}");
    let floor = free_floor(100 << 30) >> 10;
    assert_eq!(floor, 10 * GIB_IN_KIB);
    let record = fs::read_to_string(host.root.join(Housekeeping::BELOW_FLOOR_FILE))
        .expect("the record of the unreached floor");
    assert_eq!(record, format!("{} {floor}\n", 3 * GIB_IN_KIB));
    assert!(
        output
            .lines()
            .any(|line| line == "free space 3.0 GiB stays below the floor 10.0 GiB"),
        "{output}"
    );
}

/// A call whose workspace is `current`, with the floor step after its
/// command, in a state folder whose disk is below the floor.
struct FloorCall {
    host: Host,
    current: String,
}

impl FloorCall {
    fn script(&self) -> RemoteScript {
        let ws = self.host.workspace_dir(&self.current);
        let never = self.host.df.join("never");
        if !never.exists() {
            mkfifo(&never);
        }
        // A watchdog tick that waits until the script stops it.
        let tick = ScriptCommand::new(word("sh"))
            .arg(word("-c"))
            .arg(word(r#"read -r _ <"$1" || exit 1"#))
            .arg(word("sh"))
            .arg(path_word(&never));
        RemoteScript::builder(
            path_word(&ws),
            path_word(&ws.join("src")),
            ScriptCommand::new(word("true")),
        )
        .after_command(self.host.housekeeping().floor_step())
        .watchdog_tick(tick)
        .build()
    }

    /// Runs the call while the floor check waits in its first `df`: the
    /// call ends with its standard output and error closed before the check
    /// goes on. Returns the standard error of the call after the check has
    /// ended. The check goes on before any assertion, so a failed test
    /// leaves no check behind.
    fn run(&self) -> String {
        fs::write(self.host.df.join("gate"), b"").expect("gate");
        println!("step: run the call");
        let output = self.host.run(&self.script());
        println!("step: wait for the detached check in df");
        let event = read_fifo(&self.host.df.join("events"));
        write_fifo(&self.host.df.join("go"), "go");
        println!("step: wait for the end of the check");
        drop(hold_lock(
            &self.host.root.join(Housekeeping::FLOOR_LOCK_FILE),
        ));

        assert_eq!(event, "started\n");
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"cargo-offload ready\n");
        String::from_utf8(output.stderr).expect("UTF-8")
    }
}

#[test]
fn the_floor_check_deletes_the_least_recently_used_targets_of_other_free_workspaces() {
    let host = Host::new();
    let current = key('c');
    // By last use, oldest first: the current workspace, a workspace in
    // use, then three free ones.
    let targets = [
        host.workspace(&current, 9 * DAY),
        host.workspace(&key('d'), 8 * DAY),
        host.workspace(&key('a'), 7 * DAY),
        host.workspace(&key('e'), 6 * DAY),
        host.workspace(&key('b'), 5 * DAY),
    ];
    let _in_use = hold_lock(&host.workspace_dir(&key('d')).join("lock"));
    // 10 GiB floor; 9 GiB free, and 0.6 GiB more for each deleted target:
    // two deletions reach the floor.
    host.disk(100 * GIB_IN_KIB, 9 * GIB_IN_KIB, 600 << 10, &targets);
    fs::write(host.root.join(Housekeeping::BELOW_FLOOR_FILE), b"1 2\n").expect("old record");
    let call = FloorCall { host, current };

    let stderr = call.run();

    assert_eq!(
        targets.each_ref().map(|target| target.exists()),
        [true, true, false, false, true]
    );
    assert!(
        !call.host.root.join(Housekeeping::BELOW_FLOOR_FILE).exists(),
        "a floor that holds removes the record"
    );
    assert!(stderr.starts_with("cargo-offload: the disk of the remote host has 1.0 KiB free"));
}

/// A call whose `--target-dir` names a source folder and whose Cargo
/// fails before it writes there, for example on a missing manifest, does
/// not make that folder the target of its workspace: a later floor check
/// deletes the recorded target folder and keeps the sources.
#[test]
fn the_floor_check_keeps_a_source_folder_that_a_failed_call_named() {
    let host = Host::new();
    let (current, other) = (key('c'), key('a'));
    let target = host.workspace(&other, 5 * DAY);
    let ws = host.workspace_dir(&other);
    let source = ws.join("src/crates/app/src/main.rs");
    fs::create_dir_all(source.parent().expect("a folder")).expect("sources");
    fs::write(&source, b"fn main() {}\n").expect("source");
    let (fails, args) = build_with_a_missing_manifest();
    let script = RemoteScript::builder(path_word(&ws), path_word(&ws.join("src")), fails)
        .target_report(TargetReportStep::new(
            ReportMarker::new([0x5a; 16]),
            path_word(&ws.join("src")),
            CallTime::from_nanos(30),
            None,
            args,
            ManifestScope::None,
        ))
        .build();
    let output = host.run(&script);
    assert_eq!(output.status.code(), Some(101), "{output:?}");
    host.disk(100 * GIB_IN_KIB, GIB_IN_KIB, 0, &[]);
    fs::create_dir_all(host.workspace_dir(&current).join("src")).expect("current");
    let call = FloorCall { host, current };

    call.run();

    assert!(source.exists(), "the sources stay");
    assert!(!target.exists(), "the recorded target folder goes");
}

/// A record that an older version wrote after a failed call can name a
/// source folder. The floor check deletes only a recorded folder with
/// Cargo's `CACHEDIR.TAG` and its signature, not as a link.
#[test]
fn the_floor_check_keeps_a_recorded_folder_without_the_tag_of_cargo() {
    let host = Host::new();
    let current = key('c');
    let [untagged, other_signature, linked_tag, tagged] = ['a', 'b', 'd', 'e'].map(|digit| {
        let ws = host.workspace_dir(&key(digit));
        host.workspace(&key(digit), 5 * DAY);
        let crates = ws.join("src/crates");
        fs::create_dir_all(crates.join("app/src")).expect("sources");
        fs::write(crates.join("app/src/main.rs"), b"fn main() {}\n").expect("source");
        fs::write(ws.join("target"), format!("{}\n", crates.display())).expect("record");
        crates
    });
    fs::write(other_signature.join("CACHEDIR.TAG"), "Signature: 0000\n").expect("tag");
    let tag = linked_tag.with_file_name("tag");
    fs::write(&tag, CARGO_TAG).expect("tag");
    symlink(&tag, linked_tag.join("CACHEDIR.TAG")).expect("link");
    fs::write(tagged.join("CACHEDIR.TAG"), CARGO_TAG).expect("tag");
    host.disk(100 * GIB_IN_KIB, GIB_IN_KIB, 0, &[]);
    fs::create_dir_all(host.workspace_dir(&current).join("src")).expect("current");
    let call = FloorCall { host, current };

    call.run();

    assert!(untagged.exists(), "no tag");
    assert!(other_signature.exists(), "another signature");
    assert!(linked_tag.exists(), "a tag that is a link");
    assert!(!tagged.exists(), "the tag of Cargo");
}

/// Runs a call of workspace `ws` with the target report: `command`, then
/// the report for the target arguments `args`, at the call time `call`.
fn run_call(host: &Host, ws: &Path, command: ScriptCommand, args: &[&str], call: u64) {
    let args = TargetArgs::parse("", args.iter().copied()).expect("no NUL byte");
    let script = RemoteScript::builder(path_word(ws), path_word(&ws.join("src")), command)
        .target_report(TargetReportStep::new(
            ReportMarker::new([0x5a; 16]),
            path_word(&ws.join("src")),
            CallTime::from_nanos(call),
            None,
            args,
            ManifestScope::None,
        ))
        .build();
    let output = host.run(&script);
    assert!(output.status.success(), "{output:?}");
}

/// A stand-in for a Cargo build in the target folder `$1` of the work tree
/// that writes the profile folder `$2` with one unit of the build-dir
/// layout and, when the target folder is new,
/// Cargo's `CACHEDIR.TAG` (`$3`) as Cargo does.
const CARGO_BUILD: &str = r#"[ -d "$1" ] || { mkdir -p "$1" && printf '%s' "$3" >"$1/CACHEDIR.TAG"; } || exit 1
mkdir -p "$1/$2/build/app/1111111111111111/fingerprint" && : >"$1/$2/.cargo-lock" \
  && echo binary >"$1/$2/app""#;

fn cargo_build(target: &Path, profile: &str) -> ScriptCommand {
    ScriptCommand::new(word("sh"))
        .arg(word("-c"))
        .arg(word(CARGO_BUILD))
        .arg(word("sh"))
        .arg(path_word(target))
        .arg(word(profile))
        .arg(word(CARGO_TAG))
}

/// After a first call with `--target-dir target/check`, `target/` is a
/// plain parent that Cargo did not create and never tags. A later plain
/// build puts `target/debug` there; the report records `target/`, and the
/// floor check frees `target/debug` only.
#[test]
fn the_floor_check_frees_a_profile_folder_in_a_folder_that_cargo_did_not_create() {
    let host = Host::new();
    let ws = host.workspace_dir(&key('a'));
    let target = host.workspace(&key('a'), 5 * DAY);
    fs::remove_dir_all(&target).expect("no target yet");
    fs::remove_file(ws.join("target")).expect("no record yet");

    println!("step: cargo check --target-dir target/check");
    let check = cargo_build(&target.join("check"), "debug");
    run_call(
        &host,
        &ws,
        check,
        &["check", "--target-dir", "target/check"],
        30,
    );
    assert!(
        !target.join("CACHEDIR.TAG").exists(),
        "Cargo made only check/"
    );

    println!("step: cargo build");
    host.fake_tool(
        "cargo",
        &format!(
            "#!/bin/sh\ncat <<'EOF'\n{{\"packages\":[],\"resolve\":null,\
             \"target_directory\":\"{}\",\"version\":1}}\nEOF\n",
            target.display()
        ),
    );
    run_call(&host, &ws, cargo_build(&target, "debug"), &["build"], 40);
    let record = fs::read_to_string(ws.join("target")).expect("record");
    assert_eq!(record, format!("{}\n", target.display()));

    println!("step: a dry run of gc measures the profile folder");
    host.disk(100 * GIB_IN_KIB, GIB_IN_KIB, 0, &[]);
    let listed = host.gc(GcRun::DryRun);
    let prefix = format!("would delete the target folder of workspace {}: ", key('a'));
    let size = listed
        .lines()
        .find_map(|line| line.strip_prefix(prefix.as_str()));
    assert!(size.is_some_and(|size| size != "0.0 KiB"), "{listed}");
    assert!(target.join("debug").exists(), "a dry run deletes nothing");

    let _host = check_a_full_disk(host);

    assert!(!target.join("debug").exists(), "the plain build is freed");
    assert!(target.join("check/CACHEDIR.TAG").exists(), "check/ stays");
}

/// Of a recorded folder without Cargo's tag, the floor check deletes only
/// the direct children that are profile folders without the tag, and only
/// when another direct child has the tag. A profile folder holds a regular
/// `.cargo-lock` and a unit folder (`.fingerprint/` or `deps/` here); none
/// of them may be a link. The folder, its sources, and its tagged children
/// stay.
#[test]
fn the_floor_check_deletes_only_the_profile_folders_of_a_folder_cargo_did_not_create() {
    let host = Host::new();
    let [
        profile_only,
        tagged_only,
        linked_tagged,
        linked_profile,
        one_child,
        lock_only,
        linked_lock,
        linked_units,
        linked_package,
        both,
    ] = ['a', 'b', 'd', 'e', '1', '2', '3', '4', '5', 'f'].map(|digit| {
        let ws = host.workspace_dir(&key(digit));
        host.workspace(&key(digit), 5 * DAY);
        let crates = ws.join("src/crates");
        fs::create_dir_all(crates.join("app/src")).expect("sources");
        fs::write(crates.join("app/src/main.rs"), b"fn main() {}\n").expect("source");
        fs::write(ws.join("target"), format!("{}\n", crates.display())).expect("record");
        crates
    });
    let lock = |folder: &Path| {
        fs::create_dir_all(folder).expect("profile");
        fs::write(folder.join(".cargo-lock"), b"").expect("lock");
    };
    let profile = |folder: &Path| {
        lock(folder);
        fs::create_dir(folder.join(".fingerprint")).expect("units");
    };
    let tagged = |folder: &Path| {
        fs::create_dir_all(folder).expect("target");
        fs::write(folder.join("CACHEDIR.TAG"), CARGO_TAG).expect("tag");
    };
    profile(&profile_only.join("debug"));
    tagged(&tagged_only.join("check"));
    profile(&linked_tagged.join("debug"));
    tagged(&linked_tagged.with_file_name("check"));
    symlink(
        linked_tagged.with_file_name("check"),
        linked_tagged.join("check"),
    )
    .expect("link");
    tagged(&linked_profile.join("check"));
    profile(&linked_profile.with_file_name("debug"));
    symlink(
        linked_profile.with_file_name("debug"),
        linked_profile.join("debug"),
    )
    .expect("link");
    tagged(&one_child.join("check"));
    profile(&one_child.join("check"));
    for crates in [&lock_only, &linked_lock, &linked_units, &linked_package] {
        tagged(&crates.join("check"));
    }
    lock(&lock_only.join("debug"));
    fs::create_dir_all(linked_lock.join("debug/.fingerprint")).expect("units");
    fs::write(linked_lock.join("lock"), b"").expect("lock");
    symlink(
        linked_lock.join("lock"),
        linked_lock.join("debug/.cargo-lock"),
    )
    .expect("link");
    lock(&linked_units.join("debug"));
    fs::create_dir(linked_units.join("units")).expect("units");
    symlink(
        linked_units.join("units"),
        linked_units.join("debug/.fingerprint"),
    )
    .expect("link");
    lock(&linked_package.join("debug"));
    fs::create_dir_all(linked_package.join("debug/build")).expect("build");
    fs::create_dir_all(linked_package.join("package/1111111111111111/fingerprint")).expect("unit");
    symlink(
        linked_package.join("package"),
        linked_package.join("debug/build/app"),
    )
    .expect("link");
    profile(&both.join("debug"));
    lock(&both.join("release"));
    fs::create_dir(both.join("release/deps")).expect("units");
    tagged(&both.join("check"));
    fs::write(both.join("README"), b"notes\n").expect("file");

    let _host = check_a_full_disk(host);

    for crates in [
        &profile_only,
        &tagged_only,
        &linked_tagged,
        &linked_profile,
        &one_child,
        &lock_only,
        &linked_lock,
        &linked_units,
        &linked_package,
        &both,
    ] {
        assert!(crates.join("app/src/main.rs").exists(), "{crates:?}");
    }
    assert!(
        profile_only.join("debug/.cargo-lock").exists(),
        "a profile folder without a tagged child"
    );
    assert!(
        linked_tagged.join("debug/.cargo-lock").exists(),
        "a tagged child that is a link"
    );
    assert!(
        linked_profile.join("debug").is_symlink(),
        "a profile folder that is a link"
    );
    assert!(
        linked_profile
            .with_file_name("debug")
            .join(".cargo-lock")
            .exists(),
        "the folder behind the link"
    );
    assert!(
        one_child.join("check/.cargo-lock").exists(),
        "one tagged child with a lock of its own"
    );
    assert!(
        lock_only.join("debug/.cargo-lock").exists(),
        "a lock without a unit folder"
    );
    assert!(
        linked_lock.join("debug/.fingerprint").exists(),
        "a lock that is a link"
    );
    assert!(
        linked_units.join("debug/.cargo-lock").exists(),
        "a unit folder that is a link"
    );
    assert!(
        linked_package.join("debug/.cargo-lock").exists(),
        "a package folder of build/ that is a link"
    );
    assert!(
        !both.join("debug").exists(),
        "a profile folder with .fingerprint/"
    );
    assert!(
        !both.join("release").exists(),
        "a profile folder with deps/"
    );
    assert!(both.join("check/CACHEDIR.TAG").exists(), "the tagged child");
    assert!(both.join("README").exists(), "other files");
}

/// Runs a floor check from another workspace on a disk that stays below
/// the floor, so it deletes each target folder that it may delete.
fn check_a_full_disk(host: Host) -> Host {
    let current = key('c');
    host.disk(100 * GIB_IN_KIB, GIB_IN_KIB, 0, &[]);
    fs::create_dir_all(host.workspace_dir(&current).join("src")).expect("current");
    let call = FloorCall { host, current };
    call.run();
    call.host
}

/// A call that was cut off before its report, such as the first one of a
/// workspace, leaves no record of its target folder, and a full disk could
/// leave an empty one. The check then takes `src/target` when it is a
/// folder that Cargo made, under the same rules as a recorded folder.
#[test]
fn the_floor_check_deletes_the_target_that_a_cut_off_call_did_not_record() {
    let host = Host::new();
    let [missing, empty, in_use, dead_link, linked_record, linked] =
        ['a', 'b', 'd', 'e', 'f', '1'].map(|digit| host.unrecorded_workspace(&key(digit)));
    fs::write(host.workspace_dir(&key('b')).join("target"), "").expect("empty record");
    let _in_use = hold_lock(&host.workspace_dir(&key('d')).join("lock"));
    symlink("gone", host.workspace_dir(&key('e')).join("target")).expect("link");
    let ws = host.workspace_dir(&key('f'));
    fs::write(ws.join("elsewhere"), linked_record.as_os_str().as_bytes()).expect("record");
    symlink("elsewhere", ws.join("target")).expect("link");
    let elsewhere = linked.with_file_name("elsewhere");
    fs::rename(&linked, &elsewhere).expect("move");
    symlink("elsewhere", &linked).expect("link");

    let _host = check_a_full_disk(host);

    assert!(!missing.exists(), "no record");
    assert!(!empty.exists(), "an empty record");
    assert!(in_use.exists(), "a workspace in use");
    assert!(dead_link.exists(), "a record that is a dead link");
    assert!(linked_record.exists(), "a record that is a link");
    assert!(
        elsewhere.exists(),
        "a link to a tagged folder of the worktree"
    );
}

/// Spaces and newlines in the path lead the check to no other folder: the
/// state folder has a name whose first line names a folder beside it, and
/// the work tree has tagged folders whose names start with `target`.
#[test]
fn the_floor_check_finds_an_unrecorded_target_below_spaces_and_newlines() {
    let host = Host::with_state_folder("state \n folder's");
    let target = host.unrecorded_workspace(&key('a'));
    let untagged = host.unrecorded_workspace(&key('b'));
    fs::remove_file(untagged.join("CACHEDIR.TAG")).expect("tag");
    let first_line = host.root.with_file_name("state ");
    let beside = [
        first_line,
        target.with_file_name("target\n"),
        target.with_file_name("target copy"),
        target.with_file_name("target\ncopy"),
    ];
    for folder in &beside {
        fs::create_dir(folder).expect("folder");
        fs::write(folder.join("CACHEDIR.TAG"), CARGO_TAG).expect("tag");
    }

    let _host = check_a_full_disk(host);

    assert!(!target.exists(), "the target folder");
    assert!(untagged.exists(), "a folder without the tag");
    for folder in &beside {
        assert!(folder.join("CACHEDIR.TAG").exists(), "{folder:?}");
    }
}

/// A fake `flock` for the moment between the open of a workspace lock and
/// the lock: another process deletes the workspace, and a new call makes
/// it again and holds its new lock. The state folder is the current folder
/// of the script.
const FLOCK_AFTER_A_NEW_CALL: &str = r#"#!/bin/sh
if [ "$*" = '-n 9' ] && [ -d "$FAKE_DF_DIR/new" ]; then
  for ws in "$FAKE_DF_DIR/../state folder's/ws"/*; do
    mv "$ws" "$FAKE_DF_DIR/old" && mv "$FAKE_DF_DIR/new" "$ws" || exit 9
  done
fi
PATH=${PATH#*:}
exec flock "$@"
"#;

/// The lock of a deleted workspace protects nothing: a new call of the
/// same worktree locks a new file.
#[test]
fn gc_keeps_the_target_of_a_call_that_made_the_workspace_again() {
    let host = Host::new();
    let target = host.unrecorded_workspace(&key('a'));
    let new = host.df.join("new");
    fs::create_dir_all(new.join("src/target")).expect("new target");
    fs::write(new.join("src/target").join("CACHEDIR.TAG"), CARGO_TAG).expect("tag");
    let _new_call = hold_lock(&new.join("lock"));
    host.fake_tool("flock", FLOCK_AFTER_A_NEW_CALL);
    host.disk(100 * GIB_IN_KIB, GIB_IN_KIB, 0, &[]);

    let output = host.gc(GcRun::Delete);

    assert!(host.df.join("old").exists(), "the fake flock ran: {output}");
    assert!(target.exists(), "{output}");
    let kept = format!("kept the target folder of workspace {}: in use", key('a'));
    assert!(output.lines().any(|line| line == kept), "{output}");
}

#[test]
fn a_call_after_an_unreached_floor_warns_once() {
    let host = Host::new();
    let current = key('c');
    let target = host.workspace(&current, DAY);
    host.disk(
        100 * GIB_IN_KIB,
        GIB_IN_KIB,
        GIB_IN_KIB,
        slice::from_ref(&target),
    );
    let call = FloorCall { host, current };

    let first = call.run();
    let second = call.run();

    assert_eq!(first, "", "no earlier check left a record");
    assert_eq!(
        second,
        "cargo-offload: the disk of the remote host has 1.0 GiB free, below the floor of 10.0 \
         GiB; deleting the target folders of the other workspaces did not free enough\n"
    );
    assert!(
        target.exists(),
        "the check never deletes the current target"
    );
}

/// Whether `/proc/locks` shows a process that waits for a lock on the file
/// with inode `inode`. A blocked `flock(2)` call shows as `->`.
fn lock_has_waiter(inode: u64) -> bool {
    let locks = fs::read_to_string("/proc/locks").expect("Linux has /proc/locks");
    let inode = format!(":{inode} ");
    locks
        .lines()
        .any(|line| line.contains("->") && line.contains(&inode))
}

/// A sync of workspace `key` into the repository folder `repository`: it
/// holds the repository lock from before its guards to its apply step. Its
/// pack reader reports `held` on the FIFO `held`, then waits for a line on
/// the FIFO `release`.
fn sync_script(
    host: &Host,
    key: &str,
    repository: &Path,
    held: &Path,
    release: &Path,
) -> RemoteScript {
    let ws = host.workspace_dir(key);
    let never = host.df.join("never");
    let wait = |body: &str, fifos: &[&Path]| {
        ScriptCommand::new(word("sh"))
            .arg(word("-c"))
            .arg(word(body))
            .arg(word("sh"))
            .args(fifos.iter().map(|fifo| path_word(fifo)))
    };
    RemoteScript::builder(
        path_word(&ws),
        path_word(&ws),
        ScriptCommand::new(word("true")),
    )
    .pack_reader(wait(
        r#"echo held >"$1"; read -r _ <"$2" || exit 1"#,
        &[held, release],
    ))
    .source_apply(
        path_word(repository),
        ScriptStep::command(ScriptCommand::new(word("true"))),
    )
    .watchdog_tick(wait(r#"read -r _ <"$1" || exit 1"#, &[&never]))
    .build()
}

/// Reads the lines of `stdout` in a thread and sends each one.
fn line_reader(stdout: ChildStdout) -> mpsc::Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    receiver
}

#[test]
fn syncs_share_the_repository_lock_and_the_prune_waits_for_them() {
    let host = Host::new();
    let (first, second) = (key('a'), key('b'));
    host.workspace(&first, 0);
    host.workspace(&second, 0);
    let (repo, _, unreferenced) = repository(&host, &key('1'), &[&first, &second]);
    let repository = repo.parent().expect("repository folder").to_path_buf();
    mkfifo(&host.df.join("never"));
    let fifos: Vec<(PathBuf, PathBuf)> = ["1", "2"]
        .iter()
        .map(|name| {
            let (held, release) = (
                host.df.join(format!("held-{name}")),
                host.df.join(format!("release-{name}")),
            );
            mkfifo(&held);
            mkfifo(&release);
            (held, release)
        })
        .collect();

    let syncs: Vec<Child> = [&first, &second]
        .iter()
        .zip(&fifos)
        .map(|(key, (held, release))| {
            host.start(&sync_script(&host, key, &repository, held, release))
        })
        .collect();
    let sync_groups: Vec<ProcessGroup> = syncs.iter().map(ProcessGroup::new).collect();
    println!("step: wait until both syncs hold the shared lock");
    for (held, _) in &fifos {
        assert_eq!(read_fifo(held), "held\n");
    }

    let mut gc = host.start(
        &host
            .housekeeping()
            .gc_script(GcRun::Delete, HostClock::At(NOW)),
    );
    let gc_group = ProcessGroup::new(&gc);
    let lines = line_reader(gc.stdout.take().expect("piped"));
    let inode = fs::metadata(repository.join("lock"))
        .expect("the syncs created the lock")
        .ino();
    println!("step: wait until the prune waits for the lock");
    while !lock_has_waiter(inode) {
        if let Ok(line) = lines.try_recv() {
            panic!("gc went on while the syncs held the lock: {line:?}");
        }
        thread::yield_now();
    }
    assert!(has_object(&repo, &unreferenced));

    for ((_, release), (sync, group)) in fifos.iter().zip(syncs.into_iter().zip(sync_groups)) {
        write_fifo(release, "go");
        let output = finish(sync);
        group.disarm();
        assert!(output.status.success(), "{output:?}");
    }
    println!("step: wait for the prune");
    let pruned = format!("pruned repository {}: ", key('1'));
    assert!(
        lines.iter().any(|line| line.starts_with(&pruned)),
        "gc prunes after the syncs"
    );
    assert!(gc.wait().expect("wait").success());
    gc_group.disarm();
    assert!(!has_object(&repo, &unreferenced));
}
