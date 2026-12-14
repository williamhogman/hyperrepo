#!/usr/bin/env bash
# The checks of hr-fetch on the Linux test VM: format, lints and tests,
# with cargo's output and the tests' temporary files off the shared
# repository mount. Run from the repository root inside the VM:
#
#   crates/hr-fetch/scripts/vm-check.sh
#
# Nothing here needs root: the crate has no platform-dependent code.
set -euo pipefail

export CARGO_TARGET_DIR=/var/tmp/hyperrepo-target/shared
export TMPDIR=/var/lib/hyperrepo/p2-fetch/tmp
mkdir -p "$TMPDIR"
# A test that fails keeps nothing either: each run starts clean.
trap 'rm -rf "$TMPDIR"' EXIT

echo "== uname: $(uname -srm); load: $(cut -d' ' -f1-3 /proc/loadavg)"
echo "== cargo fmt -p hr-fetch --check"
cargo fmt -p hr-fetch --check
echo "== cargo clippy -p hr-fetch --all-targets -- -D warnings"
cargo clippy -p hr-fetch --all-targets -- -D warnings
echo "== cargo test -p hr-fetch"
cargo test -p hr-fetch -- --nocapture
echo "== left in TMPDIR: $(find "$TMPDIR" -mindepth 1 -maxdepth 1 | wc -l) entries"
