#!/usr/bin/env bash
# Ingest and serve the monorepo scratch clone on the Linux test VM and
# print the numbers of the hr-server package report.
#
# Run it inside the VM, from the repository root:
#   bash crates/hr-server/scripts/vm-monorepo.sh [commits]
#
# It reads /var/lib/hyperrepo/mono.git and never writes to it. The
# server's state goes to /var/lib/hyperrepo/p1-server/, which is emptied
# first. The mirror there borrows the objects of mono.git through git's
# alternates file, so that making it costs no second copy of 4.5 GB of
# history: the server's own `git fetch` then only has refs to write.
# The state is left in place for the integration stage; remove it with
#   rm -rf /var/lib/hyperrepo/p1-server
set -euo pipefail

upstream=/var/lib/hyperrepo/mono.git
state=/var/lib/hyperrepo/p1-server
range="${1:-1000}"

export CARGO_TARGET_DIR=/var/tmp/hyperrepo-target/shared

if [ ! -d "$state" ]; then
  sudo mkdir -p "$state"
  sudo chown "$(id -u):$(id -g)" "$state"
fi
rm -rf "${state:?}"/*
git init --quiet --bare "$state/mirror.git"
echo "$upstream/objects" > "$state/mirror.git/objects/info/alternates"

echo "kernel $(uname -r), $(nproc) cpus, $(git --version), $(rustc --version)"
HR_SERVER_MONOREPO="$upstream" \
HR_SERVER_MONOREPO_STATE="$state" \
HR_SERVER_MONOREPO_RANGE="$range" \
  cargo test --release -p hr-server --test monorepo -- --ignored --nocapture

echo "state on disk:"
du -sh "$state"/* | sed 's/^/  /'
