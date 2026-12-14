#!/bin/bash
# Run one test of hr-track's VM suite repeatedly, as root, and stop at
# the first failure: for finding a test that fails sometimes.
#   vm-loop.sh <count> <test binary name> <test name filter>
set -eu
cd "$(dirname "$0")/../../.."
export CARGO_TARGET_DIR=/var/tmp/hyperrepo-target/shared
count=$1; bin=$2; filter=$3
cargo build -q -p hr-fsmonitor
cargo test -q -p hr-track --test "$bin" --no-run 2>/dev/null
exe=$(cargo test -p hr-track --test "$bin" --no-run 2>&1 | sed -n 's/.*Executable.*(\(.*\))/\1/p' | tail -1)
sudo mkdir -p /var/lib/hyperrepo/p5-track
for i in $(seq 1 "$count"); do
    if ! sudo "$exe" --nocapture --test-threads=1 "$filter" > /tmp/hr-p5-track-loop.log 2>&1; then
        echo "run $i failed:"; cut -c1-3000 /tmp/hr-p5-track-loop.log | tail -40; exit 1
    fi
done
echo "$count runs passed"; grep -E '^[A-Z-]+[ :]' /tmp/hr-p5-track-loop.log | tail -3
rm -f /tmp/hr-p5-track-loop.log
