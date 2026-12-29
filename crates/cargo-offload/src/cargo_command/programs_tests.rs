//! D-070: what comes back from the host, with a real `cargo` in place of
//! the fake one, so the layout of the target, the uplifted programs, the
//! selection of `cargo run`, and the freshness rules are Cargo's own.

use std::{os::unix::fs::PermissionsExt, process::Output};

use super::*;

impl CargoCommand {
    fn take_program(&self) -> Option<Command> {
        self.take_launch()
            .map(|launch| launch.command().expect("the loader is here"))
    }
}

/// The `cargo` of the toolchain that runs the tests.
const CARGO: &str = env!("CARGO");

/// Variables of the test process that would change a build of the fixture.
const BUILD_ENV: [&str; 8] = [
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_INCREMENTAL",
    "CI",
    "RUSTDOC",
];

const MANIFEST: &str = "[package]\nname = \"app\"\nversion = \"1.2.3\"\nedition = \"2024\"\n\
                        [workspace]\n[profile.dev]\ndebug = 2\n";

/// Prints what a program of `cargo run` can see.
fn main_rs(version: &str) -> String {
    format!(
        r#"fn main() {{
    println!("version {version}");
    println!("args {{:?}}", std::env::args().skip(1).collect::<Vec<_>>());
    println!("cwd {{}}", std::env::current_dir().unwrap().display());
    for name in ["CARGO_MANIFEST_DIR", "CARGO_PKG_NAME", "CARGO_PKG_VERSION", "FROM_BUILD", "OUT_DIR"] {{
        println!("{{name}}={{:?}}", std::env::var(name).ok());
    }}
}}
"#
    )
}

struct Project {
    fixture: Fixture,
    _fifos: Fifos,
}

impl Project {
    fn new() -> Self {
        let (fixture, fifos) = Fixture::new();
        fixture.in_remote_store(DRV_A);
        let unset = BUILD_ENV.join(" ");
        executable(
            &fixture.path("rbin/cargo"),
            &format!("unset {unset}\nexec '{CARGO}' \"$@\"\n"),
        );
        // The real mount namespace, so remote Cargo builds at the local
        // paths and the local Cargo can find its units `Fresh` (D-026).
        fs::remove_file(fixture.path("rbin/unshare")).expect("remove the fake");
        let user = fixture.user();
        write(&user.join("Cargo.toml"), MANIFEST);
        write(&user.join("src/main.rs"), &main_rs("v1"));
        write(
            &user.join("build.rs"),
            "fn main() {\n    println!(\"cargo:rerun-if-changed=build.rs\");\n    \
             println!(\"cargo:rustc-env=FROM_BUILD=yes\");\n}\n",
        );
        Self {
            fixture,
            _fifos: fifos,
        }
    }

    fn user(&self) -> PathBuf {
        self.fixture.user()
    }

    fn local(&self, path: &str) -> PathBuf {
        self.user().join("target").join(path)
    }

    fn remote(&self, path: &str) -> PathBuf {
        self.fixture.remote_src().join("target").join(path)
    }

    fn offload(&self, args: &[&str]) -> CargoCommand {
        self.fixture.command(&self.user(), args).expect("command")
    }

    fn succeed(&self, command: &CargoCommand) {
        let (result, output) = self.fixture.run_command(command);
        assert_eq!(result.expect("call"), 0, "{output}");
    }

    fn call(&self, args: &[&str]) {
        self.succeed(&self.offload(args));
    }

    /// A Cargo of this machine in the worktree.
    fn local_cargo(&self, args: &[&str]) -> Output {
        let mut command = Command::new(CARGO);
        command
            .args(args)
            .current_dir(self.user())
            .env("CARGO_HOME", self.fixture.cargo_home());
        for name in BUILD_ENV {
            command.env_remove(name);
        }
        let output = command.output().expect("local cargo");
        assert!(
            output.status.success(),
            "cargo {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn synced(&self) -> bool {
        self.fixture.path("state/target-sync").exists()
    }
}

fn stdout_of(program: &mut Command) -> String {
    let output = program.output().expect("the program starts");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).expect("UTF-8")
}

/// The section names of the ELF file at `path`.
fn sections(path: &Path) -> String {
    stdout_of(Command::new("readelf").arg("-SW").arg(path))
}

/// The files below `dir`, relative to it, sorted.
fn files_below(dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(folder) = pending.pop() {
        for entry in fs::read_dir(&folder).into_iter().flatten() {
            let entry = entry.expect("entry");
            if entry.file_type().expect("type").is_dir() {
                pending.push(entry.path());
            } else {
                let path = entry.path();
                let relative = path.strip_prefix(dir).expect("below").to_owned();
                files.push(relative.to_str().expect("UTF-8").to_owned());
            }
        }
    }
    files.sort_unstable();
    files
}

#[test]
fn a_default_build_copies_only_stripped_programs_and_libraries() {
    let project = Project::new();
    write(
        &project.user().join("src/lib.rs"),
        "pub fn answer() -> u8 { 42 }\n",
    );
    write(&project.user().join("examples/demo.rs"), "fn main() {}\n");

    project.call(&["build", "--all-targets"]);

    let files = files_below(&project.local(""));
    assert_eq!(
        files,
        [
            "CACHEDIR.TAG",
            "debug/.cargo-artifact-lock",
            "debug/.cargo-build-lock",
            "debug/.cargo-lock",
            "debug/app",
            "debug/app.d",
            "debug/examples/demo",
            "debug/examples/demo.d",
            "debug/libapp.d",
            "debug/libapp.rlib",
        ],
        "no fingerprint, no dependency output, no test binary"
    );
    for program in ["debug/app", "debug/examples/demo"] {
        let local = sections(&project.local(program));
        assert!(!local.contains(".debug_info"), "{program}: {local}");
        assert!(local.contains(".symtab"), "{program} keeps its symbols");
        assert!(
            sections(&project.remote(program)).contains(".debug_info"),
            "the remote {program} stays as Cargo wrote it"
        );
        let mode = fs::metadata(project.local(program))
            .expect("program")
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "{program} stays executable");
        assert_eq!(
            mtime(&project.local(program)),
            mtime(&project.remote(program))
        );
    }
    assert_eq!(
        fs::read(project.local("debug/libapp.rlib")).expect("local"),
        fs::read(project.remote("debug/libapp.rlib")).expect("remote"),
        "a library is no program, so it stays whole"
    );
    assert!(stdout_of(&mut Command::new(project.local("debug/app"))).starts_with("version v1\n"));
    assert!(!project.synced(), "the units did not come back");

    println!("step: an edit, and the next build brings the new program");
    write(&project.user().join("src/main.rs"), &main_rs("v2"));
    project.call(&["build"]);
    assert!(stdout_of(&mut Command::new(project.local("debug/app"))).starts_with("version v2\n"));
}

#[test]
fn a_build_without_stripping_copies_the_program_as_it_is() {
    let project = Project::new();
    let mut command = project.offload(&["build"]);
    command.strip_programs = false;

    project.succeed(&command);

    assert_eq!(
        fs::read(project.local("debug/app")).expect("local"),
        fs::read(project.remote("debug/app")).expect("remote")
    );
}

#[test]
fn a_host_without_strip_sends_the_program_whole() {
    let project = Project::new();
    executable(&project.fixture.path("rbin/strip"), "exit 127\n");

    project.call(&["build"]);

    assert_eq!(
        fs::read(project.local("debug/app")).expect("local"),
        fs::read(project.remote("debug/app")).expect("remote")
    );
}

#[test]
fn a_full_sync_after_default_builds_gives_each_unit_the_time_of_its_call() {
    let project = Project::new();
    let before = SystemTime::now();
    project.call(&["build"]);
    let after = SystemTime::now();

    project.call(&["build", "--sync-target"]);

    // In either layout of Cargo, the fingerprint of the program.
    let fingerprint = files_below(&project.local("debug"))
        .into_iter()
        .find(|file| file.ends_with("/dep-bin-app"))
        .expect("the fingerprint of the program");
    let time = mtime(&project.local("debug").join(fingerprint));
    assert!(
        before <= time && time <= after,
        "the time of the first call"
    );
    assert!(sections(&project.local("debug/app")).contains(".debug_info"));
    assert!(project.synced());
    let output = project.local_cargo(&["build", "-v"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Fresh app"), "{stderr}");
}

#[test]
fn doc_copies_the_pages_only() {
    let project = Project::new();
    project.call(&["test", "--no-run"]);

    project.call(&["doc"]);

    let files = files_below(&project.local(""));
    assert!(
        files.contains(&"doc/app/index.html".to_owned()),
        "{files:?}"
    );
    assert!(
        files.iter().all(|file| file.starts_with("doc/")
            || file == "CACHEDIR.TAG"
            || file.contains("/.cargo")),
        "{files:?}"
    );
    assert!(!project.synced());
}

/// A local build, then an edit, then a default remote build: local Cargo
/// must not report `Fresh` for a program that does not match the sources.
#[test]
fn a_local_target_with_older_fingerprints_is_built_again_after_a_default_build() {
    for full_sync_first in [false, true] {
        println!("step: full sync first: {full_sync_first}");
        let project = Project::new();
        if full_sync_first {
            project.call(&["build", "--sync-target"]);
            let output = project.local_cargo(&["build", "-v"]);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("Fresh app"), "{stderr}");
        }
        project.local_cargo(&["build"]);
        let run = || stdout_of(&mut Command::new(project.local("debug/app")));

        write(&project.user().join("src/main.rs"), &main_rs("v2"));
        project.call(&["build"]);
        assert!(run().starts_with("version v2\n"), "the remote program");

        let output = project.local_cargo(&["build", "-v"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("Fresh app"), "{stderr}");
        assert!(run().starts_with("version v2\n"), "built from the sources");

        println!("step: a local build between the edit and the copy");
        write(&project.user().join("src/main.rs"), &main_rs("v3"));
        project.call(&["build"]);
        write(&project.user().join("src/main.rs"), &main_rs("v4"));
        project.local_cargo(&["build"]);
        write(&project.user().join("src/main.rs"), &main_rs("v3"));
        project.call(&["build"]);
        write(&project.user().join("src/main.rs"), &main_rs("v4"));
        project.local_cargo(&["build"]);
        assert!(run().starts_with("version v4\n"));
    }
}

/// The program that `cargo offload run` starts sees what `cargo run` gives
/// it, and only that program comes back.
#[test]
fn run_fetches_one_program_and_starts_it_as_cargo_run_does() {
    let project = Project::new();
    write(&project.user().join("examples/demo.rs"), "fn main() {}\n");
    let command = project.offload(&["run", "--", "a b", "--sync-target", ""]);

    project.succeed(&command);
    let mut program = command.take_program().expect("a program to start");
    let remote_run = stdout_of(&mut program);

    assert_eq!(
        files_below(&project.local("")),
        [
            "CACHEDIR.TAG",
            "debug/.cargo-artifact-lock",
            "debug/.cargo-build-lock",
            "debug/.cargo-lock",
            "debug/app",
        ]
    );
    assert!(!sections(&project.local("debug/app")).contains(".debug_info"));
    assert!(
        remote_run.contains("args [\"a b\", \"--sync-target\", \"\"]"),
        "{remote_run}"
    );
    let local_run = project.local_cargo(&["run", "--", "a b", "--sync-target", ""]);
    assert_eq!(remote_run, String::from_utf8_lossy(&local_run.stdout));
}

#[test]
fn run_selects_the_program_as_cargo_run_does() {
    let project = Project::new();
    write(
        &project.user().join("src/bin/other.rs"),
        "fn main() { println!(\"other\") }\n",
    );
    write(
        &project.user().join("examples/demo.rs"),
        "fn main() { println!(\"demo\") }\n",
    );
    let start = |args: &[&str]| {
        let command = project.offload(args);
        let (result, _) = project.fixture.run_command(&command);
        (
            result.expect("call"),
            command
                .take_program()
                .map(|mut program| stdout_of(&mut program)),
        )
    };

    println!("step: two programs and no choice");
    assert_eq!(start(&["run"]), (101, None));

    println!("step: a choice by name");
    assert_eq!(
        start(&["run", "--bin", "other"]),
        (0, Some("other\n".to_owned()))
    );
    assert_eq!(
        start(&["r", "--release", "--example", "demo"]),
        (0, Some("demo\n".to_owned()))
    );
    assert!(project.local("release/examples/demo").exists());

    println!("step: default-run, and an argument without `--`");
    write(
        &project.user().join("Cargo.toml"),
        &MANIFEST.replace("[workspace]", "default-run = \"app\"\n[workspace]"),
    );
    let (code, output) = start(&["run", "word"]);
    assert_eq!(code, 0);
    assert!(output.expect("output").contains("args [\"word\"]"));
}

/// A program that links a dylib of the workspace needs it beside itself.
#[test]
fn run_brings_the_dynamic_libraries_that_the_program_links() {
    let project = Project::new();
    write(
        &project.user().join("Cargo.toml"),
        &MANIFEST.replace(
            "[workspace]",
            "[dependencies]\ndy = { path = \"dy\" }\n[workspace]",
        ),
    );
    write(
        &project.user().join("dy/Cargo.toml"),
        "[package]\nname = \"dy\"\nversion = \"0.0.0\"\n[lib]\ncrate-type = [\"dylib\"]\n",
    );
    write(
        &project.user().join("dy/src/lib.rs"),
        "pub fn answer() -> u8 { 42 }\n",
    );
    write(
        &project.user().join("src/main.rs"),
        "fn main() { println!(\"answer {}\", dy::answer()) }\n",
    );
    let command = project.offload(&["run"]);

    project.succeed(&command);

    let mut program = command.take_program().expect("a program to start");
    assert_eq!(stdout_of(&mut program), "answer 42\n");
}

/// Without the namespace, remote Cargo works at its own paths, so the
/// variables of the program are mapped to the local worktree.
#[test]
fn run_without_the_namespace_gives_the_program_local_paths() {
    let project = Project::new();
    executable(&project.fixture.path("rbin/unshare"), "exit 1\n");
    let command = project.offload(&["run"]);

    project.succeed(&command);

    let mut program = command.take_program().expect("a program to start");
    let output = stdout_of(&mut program);
    let user = project.user();
    assert!(
        output.contains(&format!("CARGO_MANIFEST_DIR=Some(\"{}\")", path_str(&user))),
        "{output}"
    );
    assert!(
        output.contains(&format!("OUT_DIR=Some(\"{}/target/", path_str(&user))),
        "{output}"
    );
}

/// A runner of the project decides how the program starts, so the whole
/// target comes back and the local `cargo run` starts it.
#[test]
fn run_with_a_runner_of_the_project_uses_the_local_cargo() {
    let project = Project::new();
    write(
        &project.user().join(".cargo/config.toml"),
        "[target.'cfg(unix)']\nrunner = \"env\"\n",
    );
    let command = project.offload(&["run", "--", "x"]);

    project.succeed(&command);

    assert!(
        files_below(&project.local("debug"))
            .iter()
            .any(|file| file.ends_with("/dep-bin-app")),
        "the whole target came back"
    );
    let launch = command.take_launch().expect("a launch");
    let Launch::Cargo(run) = launch else {
        panic!("expected the local Cargo: {launch:?}");
    };
    assert_eq!(
        run,
        LocalRun::split(&[
            OsString::from("run"),
            OsString::from("--"),
            OsString::from("x"),
        ])
        .expect("a run")
    );
}

/// Before Cargo 1.100, an unhashed example lies beside its hashed outputs
/// and dep-info. Only the unhashed files are uplifted.
#[test]
fn a_default_build_leaves_the_hashed_example_outputs_on_the_host() {
    let project = Project::new();
    write(&project.user().join("examples/demo.rs"), "fn main() {}\n");
    project.call(&["build", "--all-targets"]);
    let hashed = "debug/examples/demo-0123456789abcdef";
    write(&project.remote(hashed), "unit output");
    write(&project.remote(&format!("{hashed}.d")), "dep-info");

    project.call(&["build", "--all-targets"]);

    assert!(!project.local(hashed).exists());
    assert!(!project.local(&format!("{hashed}.d")).exists());
    assert!(project.local("debug/examples/demo").exists());
}

/// Cargo prints its help and starts no program.
#[test]
fn run_help_starts_nothing() {
    let project = Project::new();
    for help in ["--help", "-h"] {
        let command = project.offload(&["run", help]);

        project.succeed(&command);

        assert!(command.take_launch().is_none(), "{help}");
    }
}

#[path = "source_state_tests.rs"]
mod source_state;
