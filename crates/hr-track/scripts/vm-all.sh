#!/bin/bash
# The whole VM suite of hr-track, in order: lints, the tests without
# root, the tests as root at the sizes of the report, walk times in a
# release build, and the differential oracle over the overlay provider.
#
#   limactl shell --workdir <repo> hyperrepo -- bash -lc 'crates/hr-track/scripts/vm-all.sh'
set -u -o pipefail
cd "$(dirname "$0")"
step() { echo; echo "##### $*"; }
status=0
step lints; ./vm-lint.sh || status=1
step tests without root
./vm-test.sh 2>&1 | grep -E '^(test result|error|failures)|SKIPPED: needs Linux without|FAILED' || status=1
step tests as root
HR_TRACK_GIT_STEPS=${HR_TRACK_GIT_STEPS:-2500} HR_TRACK_BIG_STEPS=${HR_TRACK_BIG_STEPS:-300} \
HR_TRACK_KERNEL_STEPS=${HR_TRACK_KERNEL_STEPS:-2000} HR_TRACK_MODEL_CASES=${HR_TRACK_MODEL_CASES:-20000} \
    ./vm-test.sh --root -- --nocapture --test-threads=1 2>&1 \
    | grep -E '^(test result|error|failures|thread)|MODEL|DIRECTED|RANDOM-GIT|SLASH-SHARE|KERNEL-MODEL|STAMP-ORDER|WALK|SKIPPED|FAILED' \
    || status=1
step walk times, release build
./vm-test.sh --root --release --test vm_overlay -- --nocapture --test-threads=1 walk_times 2>&1 \
    | grep -E 'WALK|^test result' || status=1
for seed in ${HR_TRACK_ORACLE_SEEDS:-1 2 3 4}; do
    step oracle seed "$seed"
    ./vm-oracle.sh "$seed" "${HR_TRACK_ORACLE_STEPS:-400}" 2>&1 | grep -vE '^ |^kind|^outcomes|level=warning' || status=1
done
step done with status $status; uptime
exit $status
