#!/bin/bash
# What hr-track's VM suite left behind: mounts, processes, data. Prints
# each and exits non-zero when there is any (R-TEST-HERMETIC-AND-CLEAN).
left=0
if grep -q ' /tmp/hr-p5-track-' /proc/self/mountinfo; then
    grep ' /tmp/hr-p5-track-' /proc/self/mountinfo | cut -d' ' -f5; left=1
fi
for path in /tmp/hr-p5-track-* /var/lib/hyperrepo/p5-track; do
    if sudo test -e "$path"; then echo "$path"; left=1; fi
done
if pgrep -fa 'hr-track-responder' ; then left=1; fi
[ "$left" = 0 ] && echo "nothing left behind"
exit "$left"
