#!/bin/bash
# Run the differential oracle against hr-track's overlay provider, as
# root in the Linux VM.
#
#   vm-oracle.sh <seed> <steps> [more hr-oracle run options]
#
# The source is the oracle's own fixture repository, generated once per
# call. Exit code and report are the oracle's.
set -eu
cd "$(dirname "$0")/../../.."
export CARGO_TARGET_DIR=/var/tmp/hyperrepo-target/shared
seed=$1; steps=$2; shift 2
cargo build -q -p hr-oracle -p hr-fsmonitor
cargo build -q -p hr-track --example hr-track-responder
bin="$CARGO_TARGET_DIR/debug"
work="/tmp/hr-p5-track-oracle-$seed-$$"
fixture="/var/lib/hyperrepo/p5-track/fixture-$seed-$$"
cleanup() {
    # What the provider's own remove did not get to, of this run only.
    for point in $(awk -v w="$work" 'index($5, w) == 1 {print $5}' /proc/self/mountinfo | sort -r); do
        sudo umount "$point" 2>/dev/null || sudo umount -l "$point" 2>/dev/null || true
    done
    for marker in $(sudo find "$work" -name data-dir 2>/dev/null); do
        data=$(sudo cat "$marker")
        [ -f "$data/responder.pid" ] && sudo kill "$(sudo cat "$data/responder.pid")" 2>/dev/null
        case "$data" in /var/lib/hyperrepo/p5-track/oracle-*) sudo rm -rf "$data" ;; esac
    done
    sudo rm -rf "$work" "$fixture"
    # The data root goes with its last user.
    sudo rmdir /var/lib/hyperrepo/p5-track 2>/dev/null || true
}
trap cleanup EXIT
sudo mkdir -p /var/lib/hyperrepo/p5-track "$work"
sudo "$bin/hr-oracle" fixture "$fixture" --seed "$seed" --files 60 --commits 8 > /dev/null
sudo env "PATH=$bin:$bin/examples:$PWD/crates/hr-track/scripts:$PATH" \
    hr-oracle run --source "$fixture" --commit main --seed "$seed" --steps "$steps" \
    --subject "command:crates/hr-track/scripts/oracle-provider.toml" \
    --index-stat initial --workdir "$work/run" --report-dir "$work/reports" --stats "$@"
