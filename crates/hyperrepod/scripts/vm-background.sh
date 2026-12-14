#!/bin/bash
# The background half of hyperrepod in the Linux VM: lints, the tests
# that need no root, and the root suite of tests/background.rs.
#
#   limactl shell --workdir <repo> hyperrepo -- bash -lc 'crates/hyperrepod/scripts/vm-background.sh lint'
#   limactl shell --workdir <repo> hyperrepo -- bash -lc 'crates/hyperrepod/scripts/vm-background.sh test [cargo test args]'
#   limactl shell --workdir <repo> hyperrepo -- bash -lc 'crates/hyperrepod/scripts/vm-background.sh root [--release] [cargo test args]'
#
# Cargo's output stays off the shared mount, in the one target directory
# of the VM, /var/tmp/hyperrepo-target/shared. Data of the root suite is
# under /var/lib/hyperrepo/p9-background and mount points under
# /tmp/hr-p9-background-*; the tests remove both, and this script removes
# what a killed test left. Size knobs: HR_P9_MIRROR_ROUNDS, HR_P9_EVENTS.
set -eu
cd "$(dirname "$0")/../../.."
export CARGO_TARGET_DIR=/var/tmp/hyperrepo-target/shared
label=p9-background
mode="${1:-test}"
[ $# -gt 0 ] && shift

cleanup() {
    # Only what this suite made: its agent, its mount points, its data.
    sudo pkill -f "$CARGO_TARGET_DIR/.*/hyperrepod --config /var/lib/hyperrepo/$label" 2>/dev/null || true
    for point in $(awk -v prefix="/tmp/hr-$label-" 'index($5, prefix) == 1 {print $5}' /proc/self/mountinfo | sort -r); do
        sudo umount "$point" 2>/dev/null || sudo umount -l "$point" 2>/dev/null || true
    done
    sudo rm -rf /tmp/hr-$label-* "/var/lib/hyperrepo/$label"
}

case "$mode" in
    lint)
        cargo fmt -p hyperrepod --check
        cargo clippy -p hyperrepod --all-targets -- -D warnings
        ;;
    test)
        cargo test -p hyperrepod "$@"
        ;;
    root)
        profile=()
        if [ "${1:-}" = "--release" ]; then
            profile=(--release)
            shift
        fi
        trap cleanup EXIT
        cleanup
        # The suite runs the built binaries: `hr` and the hook.
        cargo build "${profile[@]}" -p hyperrepod -p hr-cli -p hr-fsmonitor 2>&1 | tail -3
        sudo mkdir -p "/var/lib/hyperrepo/$label"
        # Build as the user, run the test binary as root, one test at a
        # time: a test holds real mounts, and a child another test forks
        # inherits its open files until it calls exec.
        cargo test "${profile[@]}" -p hyperrepod --test background --no-run 2>&1 | tail -3
        sudo --preserve-env=CARGO_TARGET_DIR,HR_P9_MIRROR_ROUNDS,HR_P9_EVENTS \
            env "PATH=$PATH" "HOME=$HOME" "RUST_TEST_THREADS=${RUST_TEST_THREADS:-1}" \
            cargo test "${profile[@]}" -p hyperrepod --test background "$@"
        ;;
    *)
        echo "usage: vm-background.sh lint | test [args] | root [--release] [args]" >&2
        exit 2
        ;;
esac
