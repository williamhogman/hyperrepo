#!/usr/bin/env bash
# Build the tests of hr-snapfs as the calling user and run the ones that
# mount (tests/mount.rs) as root, on the Linux VM:
#
#   limactl shell --workdir <repo> hyperrepo -- bash -lc 'crates/hr-snapfs/scripts/vm-root-tests.sh'
#
# The build stays the user's, so that root owns nothing in the target
# directory. Mount points are under /tmp/hr-p3-snapfs-core-*; whatever a
# failed run left there is unmounted and removed on exit.
set -euo pipefail

export CARGO_TARGET_DIR=/var/tmp/hyperrepo-target/shared

cleanup() {
    for mount in /tmp/hr-p3-snapfs-core-*/mnt; do
        [ -d "$mount" ] || continue
        # -f aborts the session first: a reader blocked in a request
        # nobody answers keeps the mount busy and cannot be killed.
        sudo umount -f "$mount" 2>/dev/null || true
        sudo umount -l "$mount" 2>/dev/null || true
    done
    sudo rm -rf /tmp/hr-p3-snapfs-core-* /tmp/hr-snapfs-test-*
}
trap cleanup EXIT

binary="$(cargo test -p hr-snapfs --test mount --no-run --message-format=json 2>/dev/null |
    python3 -c 'import json, sys
for line in sys.stdin:
    try:
        message = json.loads(line)
    except ValueError:
        continue
    if message.get("reason") == "compiler-artifact" and message.get("executable") \
            and message["target"]["name"] == "mount":
        print(message["executable"])')"
[ -x "$binary" ] || { echo "the mount test binary was not built" >&2; exit 1; }

echo "kernel $(uname -r), load $(cut -d' ' -f1-3 /proc/loadavg)"
sudo "$binary" --nocapture --test-threads=1 "$@"
