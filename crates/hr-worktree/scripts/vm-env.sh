#!/bin/bash
# What the VM is, for the report of a run.
uname -r
git --version
findmnt -n -o TARGET,FSTYPE,PROPAGATION /tmp / /var/lib/hyperrepo 2>/dev/null
df -h /var/lib/hyperrepo /tmp | tail -2
cat /proc/loadavg
ls /var/lib/hyperrepo
getconf CLK_TCK
grep -E 'CONFIG_HZ=|CONFIG_HZ_[0-9]+=y' /boot/config-"$(uname -r)" 2>/dev/null
stat -f -c %T /var/lib/hyperrepo
id -u
