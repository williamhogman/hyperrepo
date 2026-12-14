#!/bin/bash
# Experiment: what the first lookup of a pre-made upper directory writes.
set -eu
D=/var/lib/hyperrepo/p6-worktree/exp-lookup
M=/tmp/hr-p6-worktree-exp-lookup
cleanup() { sudo umount "$M" 2>/dev/null || true; sudo rm -rf "$D" "$M"; }
trap cleanup EXIT
cleanup
sudo mkdir -p "$D/lower/a/x" "$D/lower/b" "$D/upper/a" "$D/upper/b" "$D/work" "$M"
echo f | sudo tee "$D/lower/a/f" >/dev/null
show() { sudo stat -c '%n ctime=%z' "$D/upper" "$D/upper/a" "$D/upper/b"; sudo getfattr -d -m - -e hex "$D/upper" "$D/upper/a" "$D/upper/b" 2>/dev/null | grep -v '^$' || true; }
echo "== before mount"; show
sleep 0.05
sudo mount -t overlay overlay -o "lowerdir=$D/lower,upperdir=$D/upper,workdir=$D/work,redirect_dir=on,index=off,metacopy=off,xino=auto" "$M"
echo "== after mount"; show
sleep 0.05
sudo stat "$M/a" >/dev/null
echo "== after lstat a"; show
sleep 0.05
sudo stat "$M/a" "$M/b" >/dev/null
echo "== after lstat a b again"; show
sleep 0.05
sudo touch "$M/a/new"
echo "== after create a/new"; show
