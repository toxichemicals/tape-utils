#!/usr/bin/env bash
# Builds tapepack packages. Usage: scripts/package.sh [deb|arch|boxd|all]
# Output goes to ./out/
set -euo pipefail

cd "$(dirname "$0")/.."
ROOT="$PWD"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' tapepack/Cargo.toml | head -n1)"
WHAT="${1:-all}"
mkdir -p out

build_release() {
  [ -x builds/tape ] && [ -x tapepack/target/release/tapepack ] || ./build.sh
}

pkg_deb() {
  command -v dpkg-deb >/dev/null || { echo "dpkg-deb not found, skipping .deb"; return 0; }
  build_release
  local arch; arch="$(dpkg --print-architecture 2>/dev/null || echo amd64)"
  local stage="$ROOT/out/deb-stage"
  rm -rf "$stage"
  mkdir -p "$stage/DEBIAN" "$stage/usr/bin" "$stage/usr/share/doc/tapepack"
  install -m755 tapepack/target/release/tapepack "$stage/usr/bin/tapepack"
  install -m755 builds/tape "$stage/usr/bin/tape"
  install -m644 README.md "$stage/usr/share/doc/tapepack/README.md"
  sed -e "s/@VERSION@/$VERSION/" -e "s/@ARCH@/$arch/" packaging/debian/control.in > "$stage/DEBIAN/control"
  dpkg-deb --root-owner-group --build "$stage" "out/tapepack_${VERSION}_${arch}.deb"
  rm -rf "$stage"
}

pkg_arch() {
  if command -v makepkg >/dev/null; then
    (cd packaging/arch && makepkg -f && mv -f ./*.pkg.tar.* "$ROOT/out/")
  else
    echo "makepkg not found, skipping Arch package (run on Arch: scripts/package.sh arch)"
  fi
}

pkg_boxd() {
  # Dogfood: tapepack builds tapepack. Uses the in-tree build if no installed tapepack exists.
  build_release
  local tp="tapepack"
  command -v tapepack >/dev/null || tp="$ROOT/tapepack/target/release/tapepack"
  "$tp"
  # build.me sets name=tapepack; fall back to the directory name if name= isn't honoured
  local produced="tapepack.tar.zst"
  [ -f "$produced" ] || produced="$(basename "$ROOT").tar.zst"
  mv -f "$produced" "out/tapepack-${VERSION}-boxd.tar.zst"
  rm -rf dist
}

case "$WHAT" in
  deb) pkg_deb ;;
  arch) pkg_arch ;;
  boxd) pkg_boxd ;;
  all) pkg_boxd; pkg_deb; pkg_arch ;;
  *) echo "usage: $0 [deb|arch|boxd|all]"; exit 2 ;;
esac
ls -la out
