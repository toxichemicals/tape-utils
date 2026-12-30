#!/usr/bin/env bash
# Sets the package version everywhere. Usage: scripts/set-version.sh 1.2.3
# CI uses this so release packages always match the pushed tag.
set -euo pipefail
cd "$(dirname "$0")/.."
V="${1:?usage: $0 VERSION}"
V="${V#v}"
# Cargo needs MAJOR.MINOR.PATCH: pad "1" -> 1.0.0, "1.0" -> 1.0.0
while [ "$(grep -o '\.' <<<"$V" | wc -l)" -lt 2 ]; do V="$V.0"; done
sed -i '0,/^version = ".*"/s//version = "'"$V"'"/' tapepack/Cargo.toml
sed -i 's/^pkgver=.*/pkgver='"$V"'/' packaging/arch/PKGBUILD
# keep Cargo.lock's own entry in sync
sed -i '/^name = "tapepack"$/{n;s/^version = ".*"/version = "'"$V"'"/}' tapepack/Cargo.lock
echo "version set to $V"
