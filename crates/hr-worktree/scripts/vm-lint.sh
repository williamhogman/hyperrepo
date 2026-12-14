#!/bin/bash
# Format check and lints of hr-worktree in the Linux VM.
#
#   limactl shell --workdir <repo> hyperrepo -- bash -lc 'crates/hr-worktree/scripts/vm-lint.sh'
set -eu
cd "$(dirname "$0")/../../.."
export CARGO_TARGET_DIR=/var/tmp/hyperrepo-target/shared
cargo fmt -p hr-worktree --check
cargo clippy -p hr-worktree --all-targets -- -D warnings
