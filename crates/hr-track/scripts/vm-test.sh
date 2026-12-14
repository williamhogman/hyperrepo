#!/bin/bash
# Run hr-track's tests in the Linux VM, as root when asked.
#
#   limactl shell --workdir <repo> hyperrepo -- bash -lc 'crates/hr-track/scripts/vm-test.sh [--root] [--release] [cargo test args]'
#
# Cargo's output stays off the shared mount, under
# /var/tmp/hyperrepo-target/shared. Data of the tests is under
# /var/lib/hyperrepo/p5-track and mount points under /tmp/hr-p5-track-*;
# the tests remove both, and this script removes what a killed test left.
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
    # Only what this package made: its mount points and its data.
    for point in $(awk '$5 ~ "^/tmp/hr-p5-track-" {print $5}' /proc/self/mountinfo | sort -r); do
        sudo umount "$point" 2>/dev/null || sudo umount -l "$point" 2>/dev/null || true
    done
    sudo rm -rf /tmp/hr-p5-track-* /var/lib/hyperrepo/p5-track
}
trap cleanup EXIT

cargo build -q "${profile[@]}" -p hr-fsmonitor
if [ "$root" = 1 ]; then
    sudo mkdir -p /var/lib/hyperrepo/p5-track
    # Build as the user, run the test binaries as root.
    cargo test "${profile[@]}" -p hr-track --no-run "$@" 2>&1 | tail -3
    sudo --preserve-env=CARGO_TARGET_DIR,HR_TRACK_MODEL_CASES,HR_TRACK_KERNEL_STEPS,HR_TRACK_GIT_STEPS,HR_TRACK_BIG_STEPS,PROPTEST_RNG_SEED \
        env "PATH=$PATH" "HOME=$HOME" cargo test "${profile[@]}" -p hr-track "$@"
else
    cargo test "${profile[@]}" -p hr-track "$@"
fi
