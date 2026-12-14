#!/usr/bin/env bash
# Build hr-holder, snapfs and the tests of hr-snapfs as the calling
# user, and run as root the ones that need the holder and a mount
# (tests/session.rs), on the Linux VM:
#
#   limactl shell --workdir <repo> hyperrepo -- bash -lc 'crates/hr-snapfs/scripts/vm-daemon-tests.sh [test filter]'
#
# The build stays the user's, so that root owns nothing in the target
# directory. Everything a test makes is under /tmp/hr-p4b-snapfsd-*;
# whatever a failed run left there is killed, unmounted and removed on
# exit.
set -euo pipefail

# The VM's login shell names a target directory all sessions share; the
# daemon's builds have their own, so that no other build changes a binary
# under a running test.
export CARGO_TARGET_DIR=/var/tmp/hyperrepo-target/shared

cleanup() {
    for dir in /tmp/hr-p4b-snapfsd-*; do
        [ -d "$dir" ] || continue
        # The processes of a failed run: they hold the session.
        sudo pkill -KILL -f "$dir/" 2>/dev/null || true
        # -f aborts the session first: a reader blocked in a request
        # nobody answers keeps the mount busy and cannot be killed.
        sudo umount -f "$dir/run/snap" 2>/dev/null || true
        sudo umount -l "$dir/run/snap" 2>/dev/null || true
        sudo rm -rf "$dir"
    done
}
trap cleanup EXIT

cargo build -p hr-fuse --bin hr-holder
binary="$(cargo test -p hr-snapfs --test session --no-run --message-format=json 2>/dev/null |
    python3 -c 'import json, sys
for line in sys.stdin:
    try:
        message = json.loads(line)
    except ValueError:
        continue
    if message.get("reason") == "compiler-artifact" and message.get("executable") \
            and message["target"]["name"] == "session":
        print(message["executable"])')"
[ -x "$binary" ] || { echo "the session test binary was not built" >&2; exit 1; }

echo "kernel $(uname -r), load $(cut -d' ' -f1-3 /proc/loadavg)"
sudo HR_HOLDER_BIN="$CARGO_TARGET_DIR/debug/hr-holder" "$binary" --nocapture --test-threads=1 "$@"
