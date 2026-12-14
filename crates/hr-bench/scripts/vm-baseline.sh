#!/usr/bin/env bash
# The control arms of the benchmark workloads on the Linux rig: a stock
# git worktree on ext4 and a btrfs snapshot worktree, on the monorepo
# scratch clone. This is the baseline hyperrepo is measured against, and
# the run that shows `hr-bench run` and `hr-bench gate` working on the
# real tree before the product exists.
#
#   bash crates/hr-bench/scripts/vm-baseline.sh [workload id...]     (default: all)
#
# Run inside the VM from the repository root, as a user with
# passwordless sudo. Root is needed for: the loop device and the mount of
# the btrfs volume, strace of root-owned processes, and removing what the
# harness made as root. The harness itself runs as root, as it will
# against a hyperrepo stack.
#
# Environment:
#   HR_BENCH_ARGS   extra options for `hr-bench run` (sizes, --drop-caches)
#   QUIET_WAIT      seconds to wait for a quiet machine before each
#                   workload (default 120)
#   OUT             where results go (default /var/lib/hyperrepo/p8-bench/out)
#
# Everything it makes is below /var/lib/hyperrepo/p8-bench (data, about
# 4 GiB at the peak) and /tmp/hr-p8-bench-btrfs (the mount point), and is
# removed at exit; only OUT is kept. The source clone is never written:
# the arms borrow its objects through alternates.
set -euo pipefail

label=p8-bench
data=/var/lib/hyperrepo/$label
out=${OUT:-$data/out}
mount=/tmp/hr-$label-btrfs
image=$data/btrfs.img
source_repo=/var/lib/hyperrepo/mono.git
commit=deadbeef00000000000000000000000000000001
export CARGO_TARGET_DIR=/var/tmp/hyperrepo-target/shared

cleanup() {
    status=$?
    set +e
    if mountpoint -q "$mount"; then
        device=$(findmnt -no SOURCE "$mount")
        sudo umount "$mount" || sudo umount -l "$mount"
        case "$device" in /dev/loop*) sudo losetup -d "$device" ;; esac
    fi
    sudo rm -rf "$data/control" "$image" "$mount"
    exit "$status"
}
trap cleanup EXIT

mkdir -p "$data" "$out"
cargo build --release --quiet -p hr-bench
bench=$CARGO_TARGET_DIR/release/hr-bench

# The btrfs volume: a sparse image on a loop device with direct I/O, so
# that the image is not cached twice. The mount point is under /tmp,
# where the rig keeps every mount point.
sudo modprobe -a btrfs loop
truncate -s 12G "$image"
mkfs.btrfs -q -f "$image"
device=$(sudo losetup --find --show --direct-io=on "$image")
sudo mkdir -p "$mount"
# discard=async gives freed extents back to the sparse image, so the
# image holds what is live, not everything ever written.
sudo mount -o noatime,user_subvol_rm_allowed,discard=async "$device" "$mount"

workloads=("$@")
[ ${#workloads[@]} -gt 0 ] || workloads=(all)

{
    echo "# hr-bench control arms: $(date -u +%FT%TZ)"
    echo "# kernel: $(uname -srm); cpus: $(nproc); git: $(git --version)"
    echo "# rg: $(rg --version | head -1); strace: $(strace -V | head -1)"
    echo "# loadavg before: $(cat /proc/loadavg)"
    echo "# build: $(git rev-parse --short=12 HEAD)$(git diff --quiet HEAD -- crates/hr-bench || echo ' plus uncommitted changes to crates/hr-bench')"
} | tee "$out/facts.txt"

# Three trees of different sizes from the first-parent history, for the
# system calls of a creation: 15,666, 37,222 and 100,000 files.
# shellcheck disable=SC2086
sudo env PATH="$PATH" "$bench" run \
    --source "$source_repo" --commit "$commit" \
    --control-dir "$data/control" --btrfs-dir "$mount" \
    --build-commit "$(git rev-parse --short=12 HEAD)" \
    --size-commit 16k=461773b3538a335fd7cd09416fd750ec99bb2774 \
    --size-commit 37k=19764daf2c1ba98c8fa959a9c4cee2bf4d60246c \
    --size-commit 100k=$commit \
    --indicative --quiet-wait "${QUIET_WAIT:-120}" \
    --json "$out/results.json" \
    ${HR_BENCH_ARGS:-} "${workloads[@]}" \
    > >(tee "$out/results.txt") 2> >(tee "$out/notes.txt" >&2) || echo "# hr-bench run exited $?" | tee -a "$out/facts.txt"

echo "# loadavg after: $(cat /proc/loadavg)" | tee -a "$out/facts.txt"
sudo chown -R "$(id -u):$(id -g)" "$out"

# The gate reads the run. The contract has no machine-readable check
# yet, so every budget is Unchecked and nothing can fail.
"$bench" gate --budgets bench/budgets.toml --results "$out/results.json" | tee "$out/gate.txt"
echo "RESULT lines: $(grep -c '^RESULT' "$out/results.txt")"
