#!/usr/bin/env bash
# Run a cargo step for hr-snapfs on the Linux VM, with the target
# directory of the daemon's implementer:
#
#   limactl shell --workdir <repo> hyperrepo -- bash -lc 'crates/hr-snapfs/scripts/vm.sh check|clippy|fmt|test [args]'
set -euo pipefail

# The VM's login shell names a target directory all sessions share; the
# daemon's builds have their own, so that no other build changes a binary
# under a running test.
export CARGO_TARGET_DIR=/var/tmp/hyperrepo-target/shared
step="${1:-test}"
shift || true
echo "kernel $(uname -r), load $(cut -d' ' -f1-3 /proc/loadavg)"
case "$step" in
    check) cargo check -p hr-snapfs --all-targets "$@" ;;
    clippy) cargo clippy -p hr-snapfs --all-targets "$@" -- -D warnings ;;
    fmt) cargo fmt -p hr-snapfs --check "$@" ;;
    test) cargo test -p hr-snapfs "$@" ;;
    *) echo "usage: vm.sh check|clippy|fmt|test [args]" >&2; exit 2 ;;
esac
