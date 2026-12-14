#!/bin/bash
# Format check and lints of hyperrepod and hr-cli in the Linux VM.
#
#   limactl shell --workdir <repo> hyperrepo -- bash -lc 'crates/hyperrepod/scripts/vm-lint.sh'
set -eu
cd "$(dirname "$0")/../../.."
export CARGO_TARGET_DIR=/var/tmp/hyperrepo-target/shared
cargo fmt -p hyperrepod -p hr-cli --check
cargo clippy -p hyperrepod -p hr-cli --all-targets -- -D warnings
