//! A Cargo target folder and a call that fails before it creates one, for
//! the tests of the target record and the housekeeping. Only those tests
//! include this file, so the other test binaries carry no unused items.

use offload_core::{ScriptCommand, ShellWord, TargetArgs};

/// The `CACHEDIR.TAG` that Cargo writes into a target folder it creates.
/// The tests spell the signature out instead of using the constant of the
/// crate, so a wrong constant fails them.
pub(crate) const CARGO_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# cargo\n";

/// `cargo build --target-dir crates --manifest-path missing.toml`: the
/// stand-in command fails as Cargo does on the missing manifest, before
/// it creates the target folder, and the arguments name the source folder
/// `crates` as the target.
pub(crate) fn build_with_a_missing_manifest() -> (ScriptCommand, TargetArgs) {
    let word = |text: &str| ShellWord::quote(text).expect("test values have no NUL byte");
    let command = ScriptCommand::new(word("sh")).arg(word("-c")).arg(word(
        "echo 'error: manifest path `missing.toml` does not exist' >&2; exit 101",
    ));
    let args = TargetArgs::parse(
        "",
        [
            "build",
            "--target-dir",
            "crates",
            "--manifest-path",
            "missing.toml",
        ],
    )
    .expect("the arguments hold no NUL byte");
    (command, args)
}
