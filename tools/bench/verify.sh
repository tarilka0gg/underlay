#!/bin/sh
# Byte-exactness check of the working tree against a baseline: every style,
# several pictures and option sets, the layer bytes, the text output, the
# YUV paths and the recipes must come out identical.
#
#   tools/bench/verify.sh [BASELINE]
#
# BASELINE is a git rev (archived out of this repository) or a directory
# holding a clean checkout; it defaults to HEAD. The comparison crate is
# built in /tmp/opencode, never in this repository.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
base_rev=${1:-HEAD}
work=/tmp/opencode/underlay-verify

# the baseline: an archived rev, or a copy of a directory (never patched in place)
rm -rf "$work"
if [ -d "$base_rev" ]; then
    cp -r "$base_rev" "$work/base"
else
    mkdir -p "$work/base"
    git -C "$root" archive "$base_rev" | tar -x -C "$work/base"
fi
# two path dependencies of one name and version cannot share a lockfile:
# the baseline goes in as `underlay-base`
sed -i 's/^name = "underlay"/name = "underlay-base"/; s/^version = ".*"/version = "0.3.1"/' "$work/base/Cargo.toml"

mkdir -p "$work/verify/src"
sed -e "s|@BASE@|$work/base|g" -e "s|@NEW@|$root|g" "$here/verify/Cargo.toml.in" > "$work/verify/Cargo.toml"
cp "$here/verify/main.rs" "$work/verify/src/main.rs"
cd "$work/verify"
exec cargo run --release
