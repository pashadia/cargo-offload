# Changelog

All notable user-facing changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - Unreleased

### Added

- Run Cargo commands for a whole Rust workspace on a remote host over SSH. Cargo output streams back, and tests run on the host.
- Copy back only what a command is for: the programs of `build`, without debug information (`CARGO_OFFLOAD_STRIP=0` keeps it), the pages of `doc`, and the one program that `cargo offload run` starts locally. `--sync-target` copies the whole remote target, and local Cargo then finds the remote units `Fresh`.
- Leave the target on the host for `check`, `clippy`, `test`, `nextest`, and `bench` by default. These calls still track their units for a later sync; pass `--sync-target` before Cargo's first `--` to download the target for a warm local cache.
- Run in the default dev shell of a project flake in Nix mode, or through rustup and the project toolchain in plain mode.
- Run in the flake and dev shell of `CARGO_OFFLOAD_FLAKE` (`<flake ref>[#<shell name>]`) instead, evaluated with `--impure`.
- Run Cargo on this machine when the host cannot be used, and run `CARGO_OFFLOAD_PRE_CONNECT` before the connection.
- Leave a dev shell that cannot be built on the host as soon as the project has another one; every later call started with it.
- Send the build settings of the local Cargo configuration to the host (compiler flags, linkers, profiles, never credentials), so local Cargo can use what the host built.
- Let commands in the same-paths namespace mount FUSE file systems; `fusermount3` failed with `Operation not permitted`.
- Give these commands no capability when `fusermount3` of the host has `cap_sys_admin` of its own, so an unmount is refused as it is locally.
- Send `RUST_LOG`, `RUST_BACKTRACE`, `JJ_*`, `NEXTEST_*`, `INSTA_*`, and the names of `CARGO_OFFLOAD_FORWARD_ENV` to remote Cargo and the tests.
- Forward the SSH agent only with `CARGO_OFFLOAD_FORWARD_AGENT=1`; it was forwarded by default.
- Share `sccache` entries between the client and the host: rustc on the host sees the `CARGO_*` variables of the client, and the client sends its `SCCACHE_BASEDIRS`.
- Use a Linux host from a macOS client, with the `ssh` of the system. The target stays on the host and `run` is refused.
- Run a separate `sccache` server for each call, so a server of an earlier call cannot fail a build.
- Start several commands at the same moment in one worktree: each waits for its turn to read the files. All but one could fail with `index.lock: File exists`.
- Start several commands at once when the host does not have the dev shell yet: their copies of its recipe could stop each other for good, and later copies of that dev shell too.
- Close the extra SSH connections when several commands connect to the host at the same moment. All but one stayed open without a use until the network or the host went away.
- Let go of a FUSE mount in the same-paths namespace once it is unmounted in a test beside a namespace that another test made, or on the host below a folder that the namespace binds, such as `/tmp`: its unmount waited until that namespace or the call ended.
- Share remote git objects and Nix dev shells across worktrees. Reuse identical target files from local sibling worktrees.
- Sync initialized submodules, other nested repositories, and path dependencies outside the worktree, including path patches.
- Show running and finished calls, phase steppers, transfer progress, and live Cargo output with `cargo offload tui`.
- Say on standard error when a command waits for another one on the host, and name the running command of the same worktree.
- Add `cargo offload gc` for old remote state, `cargo offload doctor` for setup checks, and `cargo offload skill` for coding agents.
- Keep 10 % of the remote disk free, with a floor of at least 5 GiB and at most 50 GiB.
- Support SHA-256 git repositories in plain mode, with git 2.29 or later on both machines.

### Changed

- Rename the binary to `cargo-offload` and run it as `cargo offload`.
- Replace the old subcommands with pass-through Cargo commands. For example, `offload build --release` becomes `cargo offload --host <host> build --release`.
- Take the host from `--host` before the Cargo subcommand or from `CARGO_OFFLOAD_HOST`. Pass host names, `user@host`, and aliases from `~/.ssh/config` directly to `ssh`.
- Sync build state into the target folder that Cargo selects instead of copying selected artifacts to `target/offload/`.
- Mirror `RUSTUP_HOME` in plain-mode mount namespaces when local Cargo comes from rustup, so a following local `cargo clippy` stays `Fresh`. Warn once per host when the direct method, no namespace, or a non-rustup Cargo prevents that mirror.
- Build the sources of the call on the host when a file is older than an earlier build there. A call that another one overtook, or an edit made during a build, could report the result of other sources.

### Removed

- Remove the `run-remote` and `run-local` commands. Use `run` to build remotely and run locally.
- Remove `-L` and `--forward` port forwarding.
- Remove the `toolchain` and `clean` commands.
- Remove the global `--port`, `--target`, `--env`, `--sync-git`, and `--copy-all-artifacts` flags. Cargo options belong after the Cargo subcommand, and the project selects the toolchain.
- Remove the separate `target/offload/` artifact folder and the old remote build directory.
