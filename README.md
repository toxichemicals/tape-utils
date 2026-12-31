# tape-utils

`tape-utils` contains the BoxD package manager, `tape`, and its package builder, `tapepack`.

- `tape` installs local `.tar.zst` packages, syncs the package index, removes installed packages, and supports alternate target roots.
- `tapepack` reads `build.me`, runs a package build, bundles shared libraries, and creates a BoxD `.tar.zst` package. It can also run builds over SSH.

## Build both tools

You need Rust/Cargo, Crystal, Shards, and the usual package utilities (`tar` and `zstd`). Run:

```sh
./build.sh
```

The script does not need `tapepack` installed. It builds the Rust `tapepack` from `tapepack/`, builds the Crystal `tape` from `tape/`, and places both executables in the gitignored `builds/` directory. CI publishes the Linux x86_64 `tape` executable as a separate release asset.

## Package tapepack

The root `build.me` packages the `tapepack` builder only. If `tapepack` is already installed:

```sh
tapepack
```

For a BoxD package, install the resulting `tape-utils.tar.zst` with `tape -l tape-utils.tar.zst`. Build and install the separate `tape` package manager manually with `./build.sh` and `./builds/tape`.

## Use the tools

Run `tape --help` for package manager options. Typical actions include `tape -l package.tar.zst`, `tape -S [package]`, `tape -r name`, and `tape -D root`.

Run `tapepack --help` for builder options. It reads `build.me` in the current package directory. A minimal example:

```text
name=mypkg
final=dist
dep-on-command=make

inscript {
  make DESTDIR=dist install
}
```

`dep-on-pkg-apt`, `dep-on-pkg-pacman`, and `dep-on-command` declare dependencies to check before the build. `tapepack --deploy user@host` runs a build on a remote Linux host; `-f other.me` selects another build file. `additional-files-to-transfer` in `build.me` sends extra local files with an SSH deploy.

More details about build files, deploy mode, and the remote sudo prompt are in [DOCS.md](DOCS.md).
