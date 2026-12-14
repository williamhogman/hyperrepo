#!/usr/bin/env bash
# Run cargo for hr-fuse in the Linux test VM, from the repository root:
#   crates/hr-fuse/scripts/vm.sh check | clippy | fmt | test [filter...] | root-test [filter...]
# The target directory is on the VM's own disk. `root-test` builds as the
# calling user and runs each test binary through sudo, so that nothing in
# the target directory is owned by root.
set -euo pipefail
export CARGO_TARGET_DIR=/var/tmp/hyperrepo-target/shared
action=${1:-test}
shift || true
case "$action" in
  check) cargo check -p hr-fuse --all-targets "$@" ;;
  clippy) cargo clippy -p hr-fuse --all-targets "$@" -- -D warnings ;;
  fmt) cargo fmt -p hr-fuse --check ;;
  test) cargo test -p hr-fuse "$@" ;;
  root-test)
    arch=$(uname -m | tr a-z A-Z)
    export "CARGO_TARGET_${arch}_UNKNOWN_LINUX_GNU_RUNNER=sudo"
    cargo test -p hr-fuse "$@"
    ;;
  *) echo "usage: vm.sh check|clippy|fmt|test|root-test [args]" >&2; exit 2 ;;
esac
