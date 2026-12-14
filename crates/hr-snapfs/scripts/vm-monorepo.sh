#!/usr/bin/env bash
# Serve the monorepo scratch clone with hyperrepo-server on loopback,
# mount its HEAD through hr-holder and the snapfs binary, compare the
# whole tree with the stock checkout and print the request counts of
# fresh and warm `find` and `rg -j1 -l TODO`. On the Linux VM:
#
#   limactl shell --workdir <repo> hyperrepo -- bash -lc 'crates/hr-snapfs/scripts/vm-monorepo.sh'
#
# It reads /var/lib/hyperrepo/mono.git and /var/lib/hyperrepo/plain and
# never writes to them: the server's mirror borrows the clone's objects
# through git's alternates file. Server and node state go to
# /var/lib/hyperrepo/p4b-snapfsd/, the mount to /tmp/hr-p4b-snapfsd-*;
# both are removed on exit, with every process and mount of the run.
set -euo pipefail

export CARGO_TARGET_DIR=/var/tmp/hyperrepo-target/shared
upstream=/var/lib/hyperrepo/mono.git
plain=/var/lib/hyperrepo/plain
data=/var/lib/hyperrepo/p4b-snapfsd
port="${HR_SNAPFS_MONOREPO_PORT:-17482}"
server=""

cleanup() {
    [ -z "$server" ] || kill "$server" 2>/dev/null || true
    for dir in /tmp/hr-p4b-snapfsd-*-mono; do
        [ -d "$dir" ] || continue
        sudo pkill -KILL -f "$dir/" 2>/dev/null || true
        sudo umount -l "$dir/commit" 2>/dev/null || true
        sudo umount -f "$dir/run/snap" 2>/dev/null || true
        sudo umount -l "$dir/run/snap" 2>/dev/null || true
        sudo rm -rf "$dir"
    done
    [ -z "$server" ] || wait "$server" 2>/dev/null || true
    sudo rm -rf "$data"
}
trap cleanup EXIT

sudo rm -rf "$data"
sudo mkdir -p "$data"
sudo chown "$(id -u):$(id -g)" "$data"
mkdir -p "$data/server" "$data/node"
git init --quiet --bare "$data/server/mirror.git"
echo "$upstream/objects" > "$data/server/mirror.git/objects/info/alternates"
cat > "$data/server.toml" <<TOML
[service]
listen = "127.0.0.1:$port"
state_dir = "$data/server"
upstream = "$upstream"
watched_refs = ["refs/heads/main"]
resolve_lfs = false

[repo]
name = "monorepo"
TOML

cargo build -p hr-fuse --bin hr-holder
cargo build -p hr-server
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

commit="$(git -C "$upstream" rev-parse refs/heads/main)"
echo "kernel $(uname -r), $(nproc) cpus, load $(cut -d' ' -f1-3 /proc/loadavg), commit $commit"
"$CARGO_TARGET_DIR/debug/hyperrepo-server" --config "$data/server.toml" 2> "$data/server.log" &
server=$!

status=0
sudo env \
    HR_HOLDER_BIN="$CARGO_TARGET_DIR/debug/hr-holder" \
    HR_SNAPFS_MONOREPO_PLAIN="$plain" \
    HR_SNAPFS_MONOREPO_ENDPOINT="http://127.0.0.1:$port" \
    HR_SNAPFS_MONOREPO_COMMIT="$commit" \
    HR_SNAPFS_MONOREPO_STATE="$data/node" \
    "$binary" --nocapture --test-threads=1 --exact \
    the_monorepo_equals_its_plain_checkout_and_is_silent_when_warm || status=$?

echo "server log (last lines):"
tail -n 5 "$data/server.log" | sed 's/^/  /'
echo "state on disk:"
sudo du -sh "$data"/server/store "$data"/node/store 2>/dev/null | sed 's/^/  /'
exit "$status"
