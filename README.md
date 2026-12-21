# tapepack

Package builder for the [tape](https://github.com/) package manager. Reads `build.me`
in the current directory, builds, bundles shared libraries, and produces
`<dirname>.tar.zst` (a BoxD package).

## Usage

```
tapepack                       # build locally
tapepack --deploy user@host -p 2222   # build on a remote host over ssh/rsync
tapepack --skip-deps           # don't verify dependencies
tapepack -t                    # remote build with a terminal, so sudo on the builder can prompt
# detached `-d` builds ask for sudo passwords inside the TUI; P = auto-pass (see "sudo on the builder")
tapepack -y                    # auto-install missing apt/pacman packages
tapepack -f other.me           # alternate build file
```

## build.me

```
name=mypkg             # optional; defaults to the directory name
exec=inline            # or a shell command
final=dist             # directory that becomes the package root
dep-on-pkg-apt=libssl-dev zlib1g-dev
dep-on-pkg-pacman=openssl zlib
dep-on-command=cargo make

inscript {
  make DESTDIR=dist install
}
```

- `dep-on-pkg-apt` is checked (via `dpkg-query`) only on hosts that have dpkg.
- `dep-on-pkg-pacman` is checked (via `pacman -Qi`) only on hosts that have pacman.
- `dep-on-command` is checked everywhere (`command -v`).
- All three accept space- or comma-separated lists and may be repeated.
- With `--deploy`, checks run on the remote build host.
- If apt/pacman packages are missing, tapepack offers to install them (`sudo apt-get install` / `sudo pacman -S`),
  on the build host when using `--deploy`, then re-checks. `-y/--yes` installs without asking, `--no-install` never offers.
  Missing *commands* can't be installed directly, so list the package that provides them in `dep-on-pkg-*`.
- Anything still missing aborts the build before it runs.

## Windows

tapepack produces Linux packages and shells out to `sh`, `tar --zstd`, `ldd` (and `rsync`/`ssh` for
`--deploy`), so it has to run on Linux. CI does not build for Windows. Windows builders should use WSL2:

1. In an admin PowerShell: `wsl --install -d Ubuntu`, then reboot and open the Ubuntu shell.
2. Install the toolchain inside WSL:
   ```
   sudo apt update && sudo apt install -y build-essential curl zstd tar rsync openssh-client
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   source ~/.cargo/env
   ```
3. Clone the repo **inside the WSL filesystem** (e.g. `~/tapepack`, not `/mnt/c/...`; it is much faster
   and keeps Unix permissions intact).
4. `cargo build --release`, then use `target/release/tapepack`, or run `scripts/package.sh deb|boxd`.

A native Windows `cargo build` of the binary itself may compile, but it can't run builds
(no `ldd`, `tar --zstd`, or POSIX `sh`), so it isn't supported. Alternatively, use `tapepack --deploy user@linuxhost`
from any environment that has `ssh` and `rsync`, which builds on a remote Linux machine.

## CI/CD

`.github/workflows/build.yml` runs on pushes to `main`, pull requests, and `v*` tags:

- `test`: `cargo test`
- `ubuntu-deb`: `.deb` via `scripts/package.sh deb`
- `arch`: Arch package via `makepkg` in an `archlinux:base-devel` container
- `boxd`: BoxD `.tar.zst`, built by tapepack itself from `build.me`
- `release` (tags only): creates the GitHub Release for the tag and uploads the three packages plus `SHA256SUMS`

To cut a release, just tag and push: `git tag v0.2.1 && git push --tags`. CI stamps the tag's version
into `Cargo.toml` and the PKGBUILD (`scripts/set-version.sh`) before building, so package versions always match the tag.

## Building tapepack's own packages

```
scripts/package.sh boxd   # BoxD .tar.zst, built by tapepack itself via build.me
scripts/package.sh deb    # Debian .deb
scripts/package.sh arch   # Arch package (needs makepkg)
scripts/package.sh all
```

Output lands in `out/`. Install the BoxD package with `tape -l out/tapepack-*-boxd.tar.zst`.

## sudo on the builder

A detached `--deploy` build has no terminal, so tapepack runs it with `SUDO_ASKPASS` and puts a tiny
`sudo` shim (adds `-A`) first in `PATH`. When a build script calls `sudo`, the TUI opens a password
box (masked; Enter sends, Esc refuses). The password travels over your ssh connection on stdin, lands
in a `0600` file that sudo's helper reads and deletes immediately.

- **P** (any time, outside the box) turns auto-pass on/off. While on, `tapepack-daemon` on the host
  keeps the password **in memory only** (never on disk) and answers later prompts itself. In the box,
  **Tab** ("remember") does the same after you type it once.
- A refused password is forgotten and asked again, so a wrong one never loops.
- The memory copy is dropped after 30 idle minutes, on `--clear-remote-daemon`, or when you press P off.
- Auto-pass needs the daemon (don't use `--no-daemon`). `build.me` scripts can check `TAPEPACK_ASKPASS=1`.
- Without the TUI (`--no-tui`), the prompt appears on your terminal instead.
