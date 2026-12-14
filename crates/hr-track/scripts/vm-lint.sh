#!/bin/bash
# Format check and lints of hr-track in the Linux VM, where the
# Linux-only code compiles.
set -eu
cd "$(dirname "$0")/../../.."
export CARGO_TARGET_DIR=/var/tmp/hyperrepo-target/shared
cargo fmt -p hr-track --check
cargo clippy -p hr-track --all-targets -- -D warnings
