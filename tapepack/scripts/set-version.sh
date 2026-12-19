#!/usr/bin/env bash
# Sets the package version everywhere. Usage: scripts/set-version.sh 1.2.3
# CI uses this so release packages always match the pushed tag.
set -euo pipefail
cd "$(dirname "$0")/.."
V="${1:?usage: $0 VERSION}"
V="${V#v}"
sed -i '0,/^version = ".*"/s//version = "'"$V"'"/' Cargo.toml
sed -i 's/^pkgver=.*/pkgver='"$V"'/' packaging/arch/PKGBUILD
# keep Cargo.lock's own entry in sync
sed -i '/^name = "tapepack"$/{n;s/^version = ".*"/version = "'"$V"'"/}' Cargo.lock
echo "version set to $V"
