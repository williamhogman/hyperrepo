#!/bin/bash
# Run hr-worktree's tests in the Linux VM, as root when asked.
#
#   limactl shell --workdir <repo> hyperrepo -- bash -lc 'crates/hr-worktree/scripts/vm-test.sh [--root] [--release] [cargo test args]'
#
# Cargo's output stays off the shared mount, under
# /var/tmp/hyperrepo-target/shared. Data of the tests is under
# /var/lib/hyperrepo/p6-worktree and mount points under
# /tmp/hr-p6-worktree-*; the tests remove both, and this script removes
# what a killed test left. Size knobs: HR_WORKTREE_CREATES,
# HR_WORKTREE_DIRTY_MIB, HR_WORKTREE_DIRTY_ROUNDS,
# HR_WORKTREE_MONO_CREATES.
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
    for point in $(awk '$5 ~ "^/tmp/hr-p6-worktree-" {print $5}' /proc/self/mountinfo | sort -r); do
        sudo umount "$point" 2>/dev/null || sudo umount -l "$point" 2>/dev/null || true
    done
    sudo rm -rf /tmp/hr-p6-worktree-* /var/lib/hyperrepo/p6-worktree
}
trap cleanup EXIT

if [ "$root" = 1 ]; then
    sudo mkdir -p /var/lib/hyperrepo/p6-worktree
    # Build as the user, run the test binaries as root. One test at a
    # time unless the caller says otherwise: a test of this suite is the
    # agent and the user in one process, so a file it holds in a
    # worktree is inherited by every child another test forks, which
    # keeps a mount busy until that child calls exec, and on a loaded
    # machine that is longer than the unmount waits.
    cargo test "${profile[@]}" -p hr-worktree --no-run "$@" 2>&1 | tail -3
    sudo --preserve-env=CARGO_TARGET_DIR,HR_WORKTREE_CREATES,HR_WORKTREE_DIRTY_MIB,HR_WORKTREE_DIRTY_ROUNDS,HR_WORKTREE_MONO_CREATES \
        env "PATH=$PATH" "HOME=$HOME" "RUST_TEST_THREADS=${RUST_TEST_THREADS:-1}" \
        cargo test "${profile[@]}" -p hr-worktree "$@"
else
    cargo test "${profile[@]}" -p hr-worktree "$@"
fi
