//! A call reports the result of the sources that it sent, whatever the
//! calls before it built (`docs/target-sync.md`, section "Local file times
//! on the remote host"). The real `cargo` decides what is fresh.

use std::cell::RefCell;

use super::*;

/// A library whose one test passes or fails.
fn lib_rs(passes: bool) -> String {
    format!("#[test]\nfn verdict() {{\n    assert!({passes:5});\n}}\n")
}

const PASSED: u8 = 0;
const FAILED: u8 = 101;

/// The exit code of `cargo test` for a library of [`lib_rs`].
const fn verdict(passes: bool) -> u8 {
    if passes { PASSED } else { FAILED }
}

/// A host whose first connection comes only after `overtake` ran: the
/// client has its snapshot then, so a call in `overtake` is newer and still
/// reaches the host first.
struct Overtaken<'a, F> {
    fixture: &'a Fixture,
    overtake: RefCell<Option<F>>,
}

impl<F: FnOnce()> RemoteHost for Overtaken<'_, F> {
    fn script_command(&self) -> Command {
        if let Some(overtake) = self.overtake.take() {
            overtake();
        }
        self.fixture.script_command()
    }

    fn copy_derivation(&self, drv: &StoreDerivation) -> Result<(), NixError> {
        self.fixture.copy_derivation(drv)
    }

    fn target_transfer(&self, remote_dir: &str) -> TargetTransfer {
        self.fixture.target_transfer(remote_dir)
    }
}

struct Library {
    project: Project,
    local_system: NixSystem,
}

impl Library {
    /// A library for calls from a machine of `local_system`.
    fn new(local_system: &str) -> Self {
        let project = Project::new();
        fs::remove_file(project.user().join("src/main.rs")).expect("remove the program");
        Self {
            project,
            local_system: NixSystem::parse(local_system).expect("system"),
        }
    }

    fn file(&self) -> PathBuf {
        self.project.user().join("src/lib.rs")
    }

    fn edit(&self, passes: bool) {
        write(&self.file(), &lib_rs(passes));
    }

    fn command(&self) -> CargoCommand {
        let args = ["test", "--lib"].map(OsString::from);
        self.project
            .fixture
            .command_on(&self.project.user(), &args, self.local_system.clone())
            .expect("command")
    }

    /// The exit code of one call.
    fn test(&self) -> u8 {
        let (result, _) = self.project.fixture.run_command(&self.command());
        result.expect("call")
    }

    /// The exit code of one call that `overtake` overtakes.
    fn test_overtaken_by(&self, overtake: impl FnOnce()) -> u8 {
        let fixture = &self.project.fixture;
        let remote = Overtaken {
            fixture,
            overtake: RefCell::new(Some(overtake)),
        };
        let nix = NixCli::with_program(fixture.path("lnix").into_os_string());
        let mut prompt = RustupPrompt::new(Terminal::Absent, io::empty(), io::sink());
        self.command()
            .run(
                &remote,
                &CallContext {
                    nix: &nix,
                    state: &fixture.state(),
                    methods: &PathMethods::new(&fixture.path("state")),
                    system: &system(),
                },
                &mut CallOutput {
                    output: &mut Vec::new(),
                    publisher: &Publisher::disabled(),
                    streams: LocalStreams::TERMINALS,
                },
                &mut prompt,
            )
            .expect("call")
    }
}

/// The local systems of the calls: one that shares its target with the
/// host, and one whose target stays there.
const LOCAL_SYSTEMS: [&str; 2] = ["x86_64-linux", "aarch64-darwin"];

/// Two calls start almost together, with an edit in between, and the second
/// one reaches the host first.
#[test]
fn an_overtaken_call_reports_its_own_sources() {
    let mut wrong = Vec::new();
    for local_system in LOCAL_SYSTEMS {
        for first in [true, false] {
            let library = Library::new(local_system);
            library.edit(first);
            let second = !first;
            let mut codes = Vec::new();
            let overtaken = library.test_overtaken_by(|| {
                library.edit(second);
                codes.push(library.test());
            });
            codes.push(overtaken);
            codes.push(library.test());
            let expected = [verdict(second), verdict(first), verdict(second)];
            if codes != expected {
                wrong.push(format!(
                    "{local_system} first={first}: {codes:?} not {expected:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// An edit while an earlier call builds is newer than what it builds.
#[test]
fn an_edit_during_a_remote_build_is_built_by_the_next_call() {
    let mut wrong = Vec::new();
    for local_system in LOCAL_SYSTEMS {
        let library = Library::new(local_system);
        library.edit(true);
        let fixture = &library.project.fixture;
        let edited = fixture.path("edited.rs");
        write(&edited, &lib_rs(false));
        let unshare = env::split_paths(&env::var_os("PATH").expect("PATH"))
            .map(|dir| dir.join("unshare"))
            .find(|program| program.is_file())
            .expect("unshare on PATH");
        // The host opens the namespace of Cargo after the checkout. The
        // namespace hides the local file, so the edit comes from here.
        executable(
            &fixture.path("rbin/unshare"),
            &format!(
                "if [ -e '{edited}' ] && [ -e '{checked_out}' ]; then\n  \
                 cat '{edited}' >'{file}'\n  rm '{edited}'\n  sleep 0.05\nfi\n\
                 exec '{unshare}' \"$@\"\n",
                edited = path_str(&edited),
                checked_out = path_str(&fixture.remote_src().join("src/lib.rs")),
                file = path_str(&library.file()),
                unshare = path_str(&unshare),
            ),
        );
        let codes = [library.test(), library.test()];
        assert!(!edited.exists(), "the edit happened");
        if codes != [PASSED, FAILED] {
            wrong.push(format!("{local_system}: {codes:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// New content with the size and the time of the old content.
#[test]
fn an_edit_that_keeps_the_size_and_the_time_is_built() {
    let mut wrong = Vec::new();
    for local_system in LOCAL_SYSTEMS {
        let library = Library::new(local_system);
        library.edit(true);
        let time = mtime(&library.file());
        // A new file in its place, as from `mv` after `cp -p`: git sees
        // another inode. git compares whole seconds only, so it can miss
        // such an edit in place within the second of the last one.
        let replace = |passes| {
            let new = library.project.fixture.path("new.rs");
            write(&new, &lib_rs(passes));
            set_mtime(&new, time);
            fs::rename(&new, library.file()).expect("replace the file");
            library.test()
        };
        let codes = [library.test(), replace(false), replace(true)];
        if codes != [PASSED, FAILED, PASSED] {
            wrong.push(format!("{local_system}: {codes:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A call without a target folder in its report, as after a lost
/// connection, leaves units with the time of the host clock.
#[test]
fn an_edit_after_a_call_that_did_not_settle_its_units_is_built() {
    let library = Library::new("x86_64-linux");
    let fixture = &library.project.fixture;
    let cargo = fixture.path("rbin/cargo");
    let real = fs::read_to_string(&cargo).expect("the script of the real cargo");
    library.edit(true);
    executable(&cargo, &format!("[ \"$1\" != metadata ] || exit 1\n{real}"));
    let (result, _) = fixture.run_command(&library.command());
    assert!(
        matches!(result, Err(CargoError::TargetSync(_))),
        "{result:?}"
    );
    library.edit(false);
    // After the start of that call, and before Cargo wrote its units.
    let start = library
        .project
        .fixture
        .remote_src()
        .with_file_name("last-build");
    let start = fs::read_to_string(start).expect("the time of the call");
    let start = Duration::from_nanos(start.trim().parse().expect("nanoseconds"));
    set_mtime(
        &library.file(),
        UNIX_EPOCH + start + Duration::from_millis(1),
    );

    executable(&cargo, &real);

    assert_eq!(library.test(), FAILED);
    assert_eq!(library.test(), FAILED);
}

/// An edited file is built once: the next call finds it fresh.
#[test]
fn an_edit_is_built_only_once() {
    let library = Library::new("x86_64-linux");
    let dep_info = || {
        let unit = files_below(&library.project.remote("debug"))
            .into_iter()
            .find(|file| file.ends_with("/dep-test-lib-app"))
            .expect("the fingerprint of the test");
        mtime(&library.project.remote("debug").join(unit))
    };
    library.edit(true);
    let old = mtime(&library.file());
    library.test();
    for keeps_time in [false, true] {
        write(
            &library.file(),
            &format!("{}// {keeps_time}\n", lib_rs(true)),
        );
        if keeps_time {
            set_mtime(&library.file(), old);
        }
        let before = dep_info();
        library.test();
        let built = dep_info();
        assert_ne!(before, built, "keeps_time={keeps_time}");
        library.test();
        assert_eq!(built, dep_info(), "keeps_time={keeps_time}");
    }
}
