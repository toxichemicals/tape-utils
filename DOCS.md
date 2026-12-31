# tape-utils documentation

This repository holds two separate programs used together by BoxD:

- `tape/`: Crystal package manager.
- `tapepack/`: Rust package builder.

## Requirements

For `tape`, install Crystal, Shards, and SQLite development libraries. For `tapepack`, install Rust and Cargo. Building packages also uses a POSIX shell, `tar`, `zstd`, and `ldd`; remote builds use `ssh` and `rsync`.

## Standalone build

`./build.sh` is for a machine that does not already have `tapepack` installed. It builds Rust tapepack directly with Cargo and builds tape with Crystal, then leaves both binaries in `builds/`:

```sh
./build.sh
./builds/tape --help
./builds/tapepack --help
```

`builds/` is ignored by Git. The script can be rerun; Cargo may reuse its build cache under `tapepack/target/`.

## Build a package with tapepack

The repository root `build.me` defines a package containing `tapepack` only. From the repository root, run the installed `tapepack` command. Its `inscript` compiles the Rust builder and stages it under `dist/usr/bin`. Build and install the separate Crystal `tape` package manager manually with `./build.sh` and `./builds/tape`.

The `build.me` keys are:

- `name`: package name (defaults to directory name).
- `exec`: `inline` to run the `inscript` block, or a shell command.
- `final`: output directory that becomes the package root.
- `dep-on-pkg-apt` and `dep-on-pkg-pacman`: host packages to verify on matching systems.
- `dep-on-command`: commands that must be available.
- `additional-files-to-transfer`: extra local files copied to the remote package directory before a `--deploy` build. Source paths are relative to the package directory or absolute. Repeat the key for each file. Use `source => destination` to pick a relative path the build script can read on the remote host. Without a destination, project-relative files keep their path; files outside the package directory go under `additional/` by basename.

Dependency lists accept spaces or commas, and keys may be repeated. Missing package dependencies can be offered for install by tapepack; missing commands must be installed by the user.

## tape package manager

Run `tape --help` for the complete option list. Main operations:

```sh
tape -l package.tar.zst          # install a local package
tape -S                          # sync index
tape -S package-name            # sync and install a package
tape -r package-name             # remove an installed package
tape -C                          # clean downloaded caches
tape -D /tmp/root -l package.tar.zst  # install into an alternate root
```

The package database and installed-file records are kept under `Tape/` in the selected root.

## tapepack package builder

Run tapepack from a package directory containing `build.me`. It verifies declared dependencies, runs the build, uses `final` as the package root, gathers required shared libraries, and produces a compressed BoxD package.

Common options include:

- `--skip-deps`: skip dependency checks.
- `-y` / `--yes`: install missing apt or pacman dependencies without asking.
- `--no-install`: do not offer package installation.
- `-f other.me`: use another build file.
- `--deploy user@host -p PORT`: run the build remotely through SSH/rsync.
- `-t`: use an attached terminal for remote builds.

On remote builds, apt/pacman/command checks happen on the build host. The detached TUI can prompt for sudo; `P` toggles automatic reuse of the password in memory, and `--clear-remote-daemon` clears the remote helper. Do not use auto-pass without the daemon.

For example, a local signing key outside the package directory can be sent explicitly:

```text
additional-files-to-transfer=/home/me/keys/signing.key => credentials/signing.key
```

The `inscript` block can then read `credentials/signing.key` on the remote build host. Additional destinations must stay inside the remote package directory and use letters, numbers, `.`, `_`, or `-` in each path component.

## Development and CI

Rust sources and manifest are in `tapepack/src` and `tapepack/Cargo.toml`; Crystal sources and Shards manifest are in `tape/`. Run Rust tests with:

```sh
cargo test --manifest-path tapepack/Cargo.toml
```

The GitHub workflow tests Rust and invokes `build.sh` to compile both binaries. Debian, Arch, and BoxD packages are produced by `scripts/package.sh`.
