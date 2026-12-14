#!/usr/bin/env bash
# Run the root tests of hr-fuse N times in the VM and count the failures:
#   crates/hr-fuse/scripts/vm-repeat.sh 10
# A flaky test is a defect (R-TEST-FLAKY-IS-A-DEFECT).
set -uo pipefail
runs=${1:-5}
failed=0
for run in $(seq "$runs"); do
  if ! "$(dirname "$0")/vm.sh" root-test >"/tmp/hr-p4a-fuse-repeat.$run.log" 2>&1; then
    failed=$((failed + 1))
    echo "run $run failed:"
    grep -E "panicked|FAILED|assertion|left|right" "/tmp/hr-p4a-fuse-repeat.$run.log" | head -20
  fi
  rm -f "/tmp/hr-p4a-fuse-repeat.$run.log"
done
echo "runs $runs failed $failed"
left=$(grep -c hr-p4a-fuse /proc/self/mountinfo)
echo "mounts left: $left; processes left: $(pgrep -fc 'hr-holder|stand_in_snapfs')"
ls -d /tmp/hr-p4a-fuse-* 2>/dev/null
exit "$failed"
