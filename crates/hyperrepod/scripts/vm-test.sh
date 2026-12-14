#!/bin/bash
# Run the tests of hyperrepod and hr-cli in the Linux VM, as root when
# asked.
#
#   limactl shell --workdir <repo> hyperrepo -- bash -lc 'crates/hyperrepod/scripts/vm-test.sh [--root] [--release] [cargo test args]'
#
# Cargo's output stays off the shared mount, in the one target directory
# of the VM, /var/tmp/hyperrepo-target/shared. Data of the tests is under
# /var/lib/hyperrepo/p7-agent-cli (tests/vm.rs) and
# /var/lib/hyperrepo/p9-background (tests/background.rs, which this
# script runs too unless a test target is named), mount points under
# /tmp/hr-p7-agent-cli-* and /tmp/hr-p9-background-*; the tests remove
# them, and this script removes what a killed test left. Size knobs:
# HR_P7_CREATES, HR_P7_HOOK_QUERIES, HR_P7_CLOCK_CHECKS,
# HR_P9_MIRROR_ROUNDS, HR_P9_EVENTS.
set -eu
cd "$(dirname "$0")/../../.."
export CARGO_TARGET_DIR=/var/tmp/hyperrepo-target/shared
root=0
profile=()
while [ $# -gt 0 ]; do
    case "$1" in
        --root) root=1; shift ;;
        --release) profile=(--release); shift ;;
        *) break ;;
    esac
done

cleanup() {
    # Only what this crate's suites made: their agents, mount points, data.
    for label in p7-agent-cli p9-background; do
        sudo pkill -f "$CARGO_TARGET_DIR/.*/hyperrepod --config /var/lib/hyperrepo/$label" 2>/dev/null || true
        for point in $(awk -v prefix="/tmp/hr-$label-" 'index($5, prefix) == 1 {print $5}' /proc/self/mountinfo | sort -r); do
            sudo umount "$point" 2>/dev/null || sudo umount -l "$point" 2>/dev/null || true
        done
        sudo rm -rf /tmp/hr-$label-* "/var/lib/hyperrepo/$label"
    done
}
trap cleanup EXIT

# The VM suite runs the built binaries: the agent, `hr` and the hook.
cargo build "${profile[@]}" -p hyperrepod -p hr-cli -p hr-fsmonitor 2>&1 | tail -3
if [ "$root" = 1 ]; then
    sudo mkdir -p /var/lib/hyperrepo/p7-agent-cli
    # Build as the user, run the test binaries as root, one test at a
    # time: a test holds real mounts, and a child another test forks
    # inherits its open files until it calls exec.
    cargo test "${profile[@]}" -p hyperrepod -p hr-cli --no-run "$@" 2>&1 | tail -3
    sudo --preserve-env=CARGO_TARGET_DIR,HR_P7_CREATES,HR_P7_HOOK_QUERIES,HR_P7_CLOCK_CHECKS,HR_P9_MIRROR_ROUNDS,HR_P9_EVENTS \
        env "PATH=$PATH" "HOME=$HOME" "RUST_TEST_THREADS=${RUST_TEST_THREADS:-1}" \
        cargo test "${profile[@]}" -p hyperrepod -p hr-cli "$@"
else
    cargo test "${profile[@]}" -p hyperrepod -p hr-cli "$@"
fi
