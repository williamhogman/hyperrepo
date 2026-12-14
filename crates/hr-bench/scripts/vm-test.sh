#!/usr/bin/env bash
# The checks and tests of hr-bench on the Linux rig: format, lints, the
# tests as the calling user, then the same test binaries as root, so
# that the tests that need root (the btrfs snapshot arm on a loop
# volume) run too.
#
#   bash crates/hr-bench/scripts/vm-test.sh
#
# Run inside the VM from the repository root, as a user with
# passwordless sudo. Cargo never runs as root: the binaries are built
# once and run twice.
set -euo pipefail
export CARGO_TARGET_DIR=/var/tmp/hyperrepo-target/shared

cargo fmt -p hr-bench --check
cargo clippy -p hr-bench --all-targets -- -D warnings
cargo test -p hr-bench

echo "== as root =="
# The test binaries cargo just built, from its own report.
mapfile -t binaries < <(
    cargo test -p hr-bench --no-run --message-format=json 2>/dev/null |
        grep -o '"executable":"[^"]*"' | cut -d'"' -f4 | grep -v '/hr-bench$' | sort -u
)
[ ${#binaries[@]} -gt 0 ]
for binary in "${binaries[@]}"; do
    echo "-- $(basename "$binary")"
    sudo env PATH="$PATH" "$binary" --nocapture
done
