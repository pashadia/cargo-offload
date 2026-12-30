use super::*;

fn options() -> SshOptions {
    SshOptions::new(ControlDir::new(Path::new("/run/user/1000/cargo-offload")).expect("valid"))
}

const SHARED: [&str; 12] = [
    "-o",
    "ControlMaster=auto",
    "-o",
    "ControlPath=/run/user/1000/cargo-offload/%C",
    "-o",
    "ControlPersist=3600",
    "-o",
    "ConnectTimeout=30",
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=4",
];

fn expected<'a>(control_path: &'a str, own: &[&'a str]) -> Vec<&'a str> {
    SHARED
        .iter()
        .map(|&word| {
            if word.starts_with("ControlPath=") {
                control_path
            } else {
                word
            }
        })
        .chain(own.iter().copied())
        .chain(["--", "box"])
        .collect()
}

/// The agent stays on this machine unless the user asks (D-064), also when
/// the SSH configuration of the user forwards it.
#[test]
fn no_call_forwards_the_agent_by_default() {
    let cases: [(SshCall, &[&str]); 4] = [
        (SshCall::Cargo, &["-T", "-o", "ForwardAgent=no"]),
        (SshCall::Transfer, &["-o", "ForwardAgent=no"]),
        (SshCall::OpenMaster, &["-f", "-o", "ForwardAgent=no"]),
        (SshCall::CheckMaster, &["-O", "check"]),
    ];
    let path = "ControlPath=/run/user/1000/cargo-offload/%C";
    for (call, own) in cases {
        assert_eq!(options().args(call, "box"), expected(path, own), "{call:?}");
    }
}

/// A master that was opened without forwarding never forwards, so a
/// forwarding client has a master of its own.
#[test]
fn an_opted_in_client_forwards_on_its_own_connection() {
    let cases: [(SshCall, &[&str]); 4] = [
        (SshCall::Cargo, &["-T", "-A"]),
        (SshCall::Transfer, &["-o", "ForwardAgent=no"]),
        (SshCall::OpenMaster, &["-f", "-o", "ForwardAgent=yes"]),
        (SshCall::CheckMaster, &["-O", "check"]),
    ];
    let path = "ControlPath=/run/user/1000/cargo-offload/a%C";
    for (call, own) in cases {
        assert_eq!(
            options().forwarding_agent().args(call, "box"),
            expected(path, own),
            "{call:?}"
        );
    }
}

#[test]
fn host_that_looks_like_an_option_stays_after_the_separator() {
    let host = "-oProxyCommand=touch /tmp/pwned";
    let args = options().args(SshCall::Cargo, host);
    assert_eq!(args[args.len() - 2..], ["--", host]);
}

#[test]
fn control_dir_rejects_white_space() {
    for path in ["/tmp/a b", "/tmp/a\tb", "/tmp/a\nb", "/tmp/a\u{a0}b"] {
        let error = ControlDir::new(Path::new(path)).expect_err(path);
        assert_eq!(error.problem(), ControlDirProblem::WhiteSpace, "{path:?}");
    }
}

#[test]
fn control_dir_rejects_a_relative_path() {
    let error = ControlDir::new(Path::new("run/cargo-offload")).expect_err("relative");
    assert_eq!(error.problem(), ControlDirProblem::Relative);
}

#[test]
fn control_path_doubles_percent_signs() {
    let dir = ControlDir::new(Path::new("/tmp/100%")).expect("valid");
    assert_eq!(dir.control_path(""), "/tmp/100%%/%C");
}
