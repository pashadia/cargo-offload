# cargo-offload

`cargo offload` runs Cargo on a remote host over SSH and can sync the build state back, so local Cargo can continue without a rebuild. By default it copies back only what the command is for: the programs of `build`, the pages of `doc`, and the one program of `run`. `--sync-target` asks for the whole target.

## Why cargo-offload?

Use a remote host when Rust builds load your laptop or when the host is faster. Build scripts, proc macros, linking, and tests run there. After a call with `--sync-target`, a local `cargo build` or `cargo run` finds the remote units `Fresh` and compiles nothing. After any other call, the next local Cargo command can build again.

The tool works in a terminal and in an agent or script. `cargo offload skill` prints a usage guide for coding agents. Non-terminal output has no color codes or progress lines.

![Dashboard with two running builds, phase steppers, and live Cargo output](docs/images/dashboard.png)

## Quick start

### Install

Install the flake package with Nix:

```sh
nix profile install github:pashadia/cargo-offload
```

The package wraps the binary so that it finds `git`, `rsync`, and `ssh`. On macOS it uses the `ssh` of the system.

In a NixOS or Home Manager configuration, add the flake as an input and install its default package:

```nix
# flake.nix
inputs.cargo-offload.url = "github:pashadia/cargo-offload";

# configuration
environment.systemPackages = [
  inputs.cargo-offload.packages.${pkgs.stdenv.hostPlatform.system}.default
];
```

Or install with Cargo:

```sh
cargo install --locked --git https://github.com/pashadia/cargo-offload cargo-offload
```

Cargo finds the binary `cargo-offload` on your `PATH` and runs it as `cargo offload`.

### Build and check the setup

Run the command where you would run local Cargo. Give the host before the Cargo subcommand:

```sh
cargo offload --host buildbox build --release
cargo offload --host buildbox doctor
```

`doctor` checks this machine, the SSH connection, and the remote host. It prints one line per check and a fix for each problem.

## How it works

```mermaid
flowchart LR
    A["Take a git snapshot"] --> B["Upload missing objects"]
    B --> C["Run remote Cargo<br/>in the dev shell or rustup"]
    C --> D["Stream Cargo output back"]
    D --> E{"Sync the target state?"}
    E -- "--sync-target" --> F["Sync the target state"]
    E -- "build, doc, run" --> I["Copy back the programs or doc/"]
    F --> G["Local Cargo reports Fresh"]
    E -- "check, clippy, test, nextest, bench" --> H["Target stays on the host"]
```

The snapshot includes tracked files, even those that an ignore rule matches, and untracked files that git does not ignore, with uncommitted changes. It does not change your git index or refs. The host receives only the git objects that it does not have yet.

`CARGO_OFFLOAD_FLAKE=<flake ref>[#<shell name>]` runs Cargo in that dev shell instead, for example of a team flake outside the repository. Otherwise, a project with a top-level `flake.nix` runs Cargo in the default dev shell of the flake. A project without a flake uses rustup and the toolchain of `rust-toolchain.toml` or `rust-toolchain`.

Remote Cargo receives the local values of `CI`, `CARGO_INCREMENTAL`, and every `CARGO_PROFILE_*` variable. Names that are unset locally are cleared from the remote login environment, so Cargo computes the same build settings on both sides.

Cargo and the tests also get the local `RUST_LOG`, `RUST_BACKTRACE`, `JJ_*`, `NEXTEST_*`, and `INSTA_*` variables. `CARGO_OFFLOAD_FORWARD_ENV` adds names and `PREFIX*` patterns, such as `SPANNER_EMULATOR_HOST,MY_*`. A variable that is unset locally keeps the value of the host.

On Linux hosts, a mount namespace gives remote Cargo the local worktree path and local `CARGO_HOME` path. The local fingerprints of Cargo then agree with the remote build. For `run`, the tool fetches the program that remote `cargo run` selects and starts it locally.

## Requirements

The client runs on Linux or macOS. The host runs Linux. A macOS client gets the output of Cargo, but the target stays on the host and `run` is refused.

This machine needs:

- `git`.
- `rsync` 3.1.3 or later. A synced call checks the local version before the target sync. An older version stops the sync with exit 74 and an error that names the found and required versions.
- The OpenSSH client and access to the host without a password prompt, through an SSH key or an agent.
- Cargo for local builds, and for `run` when a runner or a build target decides how a program starts.
- Nix with flakes for a project with a `flake.nix`. This machine evaluates the dev shell for the host.

The remote host needs no service and no agent from cargo-offload. Both modes need an SSH server, `git`, `rsync`, `flock` from util-linux, and GNU `find`.

| Mode | Project | The remote host also needs |
|---|---|---|
| Nix mode | `flake.nix` at the top of the worktree | Nix with flakes. The flake supplies the toolchain and native libraries. |
| Plain mode | No top-level `flake.nix` | A C compiler and `rustup`. Without `rustup`, the tool asks `[y/N]` and can install it. The installation needs `curl` or `wget`. |

For the same paths on the host, the host needs `unshare` from util-linux and unprivileged user namespaces. Without them, the remote build still runs, but local Cargo can build again. Path dependencies outside the worktree also need the mount namespace. In plain mode, the namespace also mirrors `RUSTUP_HOME` when local Cargo comes from rustup; with the direct method or no method, `clippy` warns once per host that a local `cargo clippy` rebuilds the workspace crates because its absolute `clippy-driver` path differs. A local Nix or distribution Cargo has no rustup mirror and gets the same `clippy` warning. `cargo offload doctor` reports the path method and mirrors.

SHA-1 and SHA-256 repositories are supported. The remote git folders use the object format of the local repository. A SHA-256 repository needs git 2.29 or later on both machines and currently works in plain mode only. See [Limits](#limits).

## Usage

Set the host with `--host` before the Cargo subcommand or with `CARGO_OFFLOAD_HOST`:

```sh
cargo offload --host buildbox clippy --all-targets -- -D warnings
CARGO_OFFLOAD_HOST=buildbox cargo offload test
```

The value goes directly to `ssh`. Host names, `user@host`, and aliases from `~/.ssh/config` work. `ssh://user@host:port` works in both modes; an SSH alias with `Port` works too. Nix mode changes the scheme to `ssh-ng://` when it uses the value in the URL for `nix copy`. Remote Cargo starts in the same folder relative to the worktree as the local command.

Examples:

```sh
cargo offload --host buildbox build --release
cargo offload --host buildbox nextest run --workspace
cargo offload --host buildbox run -- --config app.toml
cargo offload --host buildbox check --sync-target
```

### Commands

| Command | Effect |
|---|---|
| `cargo offload <cargo subcommand> [args]` | Runs the Cargo subcommand on the host with its arguments. `build` and `b` copy the programs without debug information (`CARGO_OFFLOAD_STRIP=0` keeps it), `doc` and `d` copy `doc/`, and other commands sync the target state into the local Cargo target folder. `check` and `c`, `clippy`, `test` and `t`, `nextest`, and `bench` leave the target on the host; `--sync-target`, before or after the subcommand but before Cargo's first `--`, syncs it. |
| `cargo offload run [args] [-- program args]` | Builds on the host, fetches the program that `cargo run` selects, checks that this machine can start it, and starts it. |
| `cargo offload tui` | Shows running and recently finished calls of this machine in a full-screen dashboard. It needs a terminal and no host. |
| `cargo offload gc [--dry-run]` | Deletes remote workspaces and dev shells that no call used for 30 days, prunes remote repositories, and applies the free-space floor. `--dry-run` only lists the deletions. |
| `cargo offload doctor` | Checks this machine, the SSH connection, and the host. It prints one line per check, with a fix. |
| `cargo offload skill` | Prints a usage guide for coding agents. It needs no host. |

`gc`, `doctor`, `skill`, and `tui` are reserved names. Every other subcommand goes to Cargo. A `+toolchain` argument is refused: the project selects the toolchain.

### Exit codes

| Code | Meaning |
|---|---|
| The exit code of Cargo | Cargo ran on the host. For `run`, the local program supplies the exit code. |
| 255 | `gc`: the SSH connection failed or broke. A Cargo call then runs on this machine instead and returns the local exit code. |
| 74 | Cargo finished, but target finalization failed: the target sync of a synced call, or the target metadata of a lightweight call. The error follows the Cargo output. |
| 1 | The tool failed before or around Cargo. |

`cargo offload doctor` exits with 1 when a check has an error and with 0 otherwise. Warnings keep 0.

## What syncs

To the host:

- Tracked files, including those that an ignore rule matches, and untracked files that git does not ignore, with uncommitted changes.
- Initialized submodules and other nested repositories.
- Path dependencies outside the worktree, including `[patch]` entries with a `path`.

Untracked files that git ignores, such as an untracked `.env`, do not sync. Cargo target folders and submodules without a checkout do not sync either. A file that the build needs must be tracked or not ignored.

`build` brings back the programs and libraries in the profile folders and the uplifted examples, without debug information; `doc` brings back `doc/`; `run` brings back one program. With `--sync-target`, and for other commands that sync, back from the host:

- The profile folders of the remote target, such as `debug/` and `release/`, with their build state.
- `doc/` and the outputs.

`incremental/` stays on the host. A target folder outside the worktree stays on the host. When sibling worktrees have identical output files, the target sync copies their content locally before rsync transfers the remaining files.

A lightweight call downloads none of this and leaves the local target untouched, so the next local Cargo command can rebuild. Its units still track for a later sync, which then includes them with their original call times.

## Dashboard

Run `cargo offload tui` in a second terminal. Every Cargo call publishes its state without a switch.

The dashboard shows running calls with their phase stepper, transfer progress, current Cargo line, and crate count. Finished calls show their exit codes. The selected call shows its live Cargo output. Use `↑` and `↓` to select a call, `PgUp` and `PgDn` to scroll, and `End` to follow the latest output. Press `q`, `Esc`, or Ctrl-C to quit.

## Use with coding agents

Run `cargo offload skill` and give the output to the agent. It describes the commands, output, environment, limits, and fixes.

Cargo standard output and standard error keep their usual streams. The tool writes its own lines to standard error with the prefix `cargo-offload: `. When a stream is not a terminal, that stream gets plain output: no color codes and no progress lines. The text matches Cargo output without colors. A terminal gets colors and progress output.

## Remote state and disk space

The host keeps the state of cargo-offload in `~/.cache/cargo-offload/`. Each worktree has its own remote workspace. Worktrees of the same repository share git objects. Nix dev shells with the same derivation also share one remote profile.

- `cargo offload gc` deletes remote workspaces and dev shell profiles that no call used for 30 days. It also prunes the remote repositories. Use `--dry-run` to inspect the deletions first.
- Each call and `gc` keep 10 % of the host disk free, with a floor of at least 5 GiB and at most 50 GiB. Below the floor, the tool deletes target folders of other remote workspaces of the same user, least recently used first. The next call in such a workspace builds its target again. A warning reports a floor that the tool cannot reach.

## Limits

- Only a Linux client with a Linux host gets files back. With another system or architecture on the host, a macOS client included, Cargo runs there, but the target stays on the host and `run` is refused. The dashboard needs `/proc`, so a macOS client publishes no call state and warns about it.
- The program of `run` does not get the files of `OUT_DIR` or other files of the target that it reads at run time. Pass `--sync-target` for those.
- Nix cannot evaluate a flake in a SHA-256 git repository because libgit2 reports `unknown object format 'sha256'`. A SHA-256 repository therefore works in plain mode only until Nix supports it.
- One call runs at a time in one worktree. A second call waits for the first.
- A new SSH connection gives up after 30 seconds. A connection that stops answering ends the call after 60 seconds, and Cargo then runs on this machine. The host stops the remote build 60 seconds after the last heartbeat.
- No remote run, port forwarding, or generic `exec` command is available yet.
- Untracked ignored files never reach the host, `include =` in a Cargo configuration file is not followed, and a worktree path with `,` or `:` falls back to the direct path method.

Planned after version 1, among others: `cargo offload run-remote` with port forwarding, named hosts in a configuration file, a remote Mac for a macOS client (for local binaries), and rust-analyzer integration. The full list is in [plans/002-after-version-1.md](plans/002-after-version-1.md).

## Troubleshooting

Start with `cargo offload --host <host> doctor` and fix its errors first.

### The host is stopped or unreachable

Cargo then runs on this machine, and one line on standard error says why. To start a stopped host first, set `CARGO_OFFLOAD_PRE_CONNECT` to a command that starts it and waits until it accepts SSH connections.

### Private git dependencies cannot use the local SSH keys

The tool forwards no SSH agent by default. Set `CARGO_OFFLOAD_FORWARD_AGENT=1` for the dependencies that need your keys; the root user of the host can then use your agent while a call runs.

A login shell on the host can replace the forwarded `SSH_AUTH_SOCK`. This happens with start-up files of a fish login shell that start or select another agent. Remote Cargo then sees the agent of the host instead of the forwarded agent. `doctor` compares the key fingerprints and warns when they differ or when remote Cargo sees no keys.

Keep the `SSH_AUTH_SOCK` of the SSH session in the start-up files of the login shell on the host. Do not replace it with the socket of a host agent.

### FUSE tests of an unmount fail on the host only

A command on the host has `CAP_SYS_ADMIN` in its namespaces, so that `fusermount3` can mount. Its own `umount2` calls then succeed where a local program gets `EPERM`. Give `fusermount3` of the host the capability instead, and again after each upgrade of its package:

```sh
sudo setcap cap_sys_admin+ep /usr/bin/fusermount3
```

### Local Cargo rebuilds on Ubuntu 24.04 or later

Ubuntu 24.04 and later restrict unprivileged user namespaces by default. `unshare` can succeed while the mount steps fail. The remote build still runs, but local Cargo can rebuild. `doctor` reports the `path method` warning and its reason.

Allow unprivileged user namespaces on the host. On Ubuntu, follow the `doctor` fix for `kernel.apparmor_restrict_unprivileged_userns`. The host also needs `unshare` from util-linux.

### The target sync reports an old rsync

The receiving side needs rsync 3.1.3 or later for `--modify-window=-1`. Install a newer rsync on this machine. Until then, the target sync stops with exit 74.

### `run` cannot find the program loader on NixOS

A program built in plain mode can need a dynamic loader that NixOS does not provide. `cargo offload run` checks the loader and stops with exit 1 instead of starting the program.

Enable `programs.nix-ld` on the NixOS client, or give the project a flake so that the host builds in Nix mode.

## Coming from the old `offload`

The binary is now `cargo-offload`, and Cargo runs it as `cargo offload`. Aliases and scripts that call `offload` break until you change them.

| Old command | New command |
|---|---|
| `offload build [args]` | `cargo offload --host <host> build [args]` |
| `offload run [args]` | `cargo offload --host <host> run [args]` |
| `offload run-local [args]` | `cargo offload --host <host> run [args]` |
| `offload test [args]` | `cargo offload --host <host> test [args]` |
| `offload clippy [args]` | `cargo offload --host <host> clippy [args]` |

`run-remote`, `-L` and `--forward` port forwarding, `toolchain`, and `clean` are gone. The separate `target/offload/` artifact folder is also gone. A synced command now writes into the target folder that Cargo selects. `gc` removes old remote state; it is not a replacement for `clean`.

The host now comes from `--host` before the Cargo subcommand or from `CARGO_OFFLOAD_HOST`. The new code passes the value to `ssh`. Use `host`, `user@host`, or an SSH alias. The old `user@host:port` form is not an SSH destination. Put a non-default port in `~/.ssh/config` and use its alias, or use `ssh://user@host:port`, which works in both modes. Nix mode changes its scheme to `ssh-ng://` for `nix copy`.

The old global `--port`, `--target`, `--env`, `--sync-git`, and `--copy-all-artifacts` flags are gone. Pass Cargo options after the Cargo subcommand. The project selects the toolchain, and `+toolchain` is refused.

## Documentation

- [Architecture](docs/architecture.md): commands, doctor, dashboard, and remote and local layout.
- [Source sync](docs/sync.md): git snapshots, submodules, and outside path dependencies.
- [Environment](docs/environment.md): Nix mode, plain mode, and program loaders.
- [Transport](docs/transport.md): SSH sessions, agent forwarding, and the call protocol.
- [Target sync](docs/target-sync.md): target state, matching paths, timestamps, and local runs.
- [Decision ledger](docs/decisions.md): design decisions and their reasons.
- [Changelog](CHANGELOG.md): user-facing changes.

## Development

The flake has a dev shell with the pinned toolchain, cargo-nextest, and the mbx build cache. Run Cargo through it:

```sh
nix develop -c cargo nextest run --workspace
nix develop -c cargo test --doc --workspace
nix develop -c cargo clippy --workspace --all-targets --all-features -- -D warnings -D clippy::all
nix develop -c cargo fmt --all --check
nix build
```

The workspace has two crates in `crates/`: `offload-core`, the pure core without I/O, and `cargo-offload`, the binary. [AGENTS.md](AGENTS.md) has the rules for changes.

## License

[MIT](LICENSE)
