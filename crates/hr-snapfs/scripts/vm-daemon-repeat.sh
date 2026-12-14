#!/usr/bin/env bash
# Run the daemon's root tests N times in a row and count the runs that
# failed: the flake check of tests/session.rs. On the Linux VM:
#
#   limactl shell --workdir <repo> hyperrepo -- bash -lc 'crates/hr-snapfs/scripts/vm-daemon-repeat.sh 10'
set -uo pipefail

runs="${1:-10}"
here="$(dirname "$0")"
failed=0
for run in $(seq 1 "$runs"); do
    if ! "$here/vm-daemon-tests.sh" > "/tmp/hr-p4b-repeat-$$.log" 2>&1; then
        failed=$((failed + 1))
        echo "run $run failed:"
        tail -n 60 "/tmp/hr-p4b-repeat-$$.log"
    fi
    grep -E '^test result' "/tmp/hr-p4b-repeat-$$.log" | sed "s/^/run $run: /"
done
rm -f "/tmp/hr-p4b-repeat-$$.log"
echo "$runs runs, $failed failed, load $(cut -d' ' -f1-3 /proc/loadavg)"
[ "$failed" -eq 0 ]
