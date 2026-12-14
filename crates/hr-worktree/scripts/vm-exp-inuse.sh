#!/bin/bash
# Experiment: what a second overlay over a used upper is told.
set -u
D=/var/lib/hyperrepo/p6-worktree/exp-inuse
M=/tmp/hr-p6-worktree-exp-inuse
cleanup() {
    for point in $(awk '$5 ~ "^/tmp/hr-p6-worktree-exp-inuse" {print $5}' /proc/self/mountinfo | sort -r); do
        sudo umount "$point" 2>/dev/null || sudo umount -l "$point" 2>/dev/null
    done
    sudo rm -rf "$D" "$M"
}
trap cleanup EXIT
cleanup
sudo mkdir -p "$D/lower/a" "$D/upper/a" "$D/work" "$D/scratch/lower" "$D/scratch/work" "$M/wt" "$M/probe" "$M/other"
echo f | sudo tee "$D/lower/a/f" >/dev/null
opts="lowerdir=$D/lower,upperdir=$D/upper,workdir=$D/work,redirect_dir=on,index=off,metacopy=off,xino=auto"
probe() { # probe <what> <workdir>
    sudo dmesg -C
    if out=$(sudo mount -t overlay overlay -o "lowerdir=$D/scratch/lower,upperdir=$D/upper,workdir=$2,index=on" "$M/probe" 2>&1); then
        echo "$1: mounted"; sudo umount "$M/probe"
    else
        echo "$1: $out"
    fi
    sudo dmesg | sed 's/^\[[^]]*\] /    kernel: /' | head -3
    sudo getfattr -d -m - -e hex "$D/upper" 2>/dev/null | grep -c overlay | sed 's/^/    overlay attributes on the upper root: /'
}
sudo mount -t overlay overlay -o "$opts" "$M/wt"
sudo stat "$M/wt/a" >/dev/null; echo x | sudo tee "$M/wt/a/new" >/dev/null
probe "while mounted, scratch work on the same file system" "$D/scratch/work"
probe "while mounted, work on another file system" "$M/other"
sudo umount "$M/wt"
probe "after the unmount, work on another file system" "$M/other"
probe "after the unmount, scratch work on the same file system" "$D/scratch/work"
probe "again" "$D/scratch/work"
sudo mount -t overlay overlay -o "$opts" "$M/wt" && echo "the worktree mounts again with its options" && sudo cat "$M/wt/a/new" && sudo umount "$M/wt"
