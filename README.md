# hyperrepo

Fast, lazily mounted Git worktrees for coding agents and large repositories.

A worktree is a mount, not a copy: creating one performs no per-file checkout work, and stock `git` works directly inside it.

## Architecture

1. **Overlay worktree (`hr-worktree`, `hyperrepod`)**: Each worktree is a Linux kernel overlay mount with a real `.git` directory beside it.
2. **Lazy snapshot FUSE mount (`hr-snapfs`, `hr-fuse`)**: A single read-only FUSE mount per node exposes every ingested commit as a directory tree on demand.
3. **Direct kernel write path**: Writes land in a private overlay upper directory without passing through `hyperrepo` FUSE code; warm kernel-cached reads bypass the daemon completely.
4. **Stock Git compatibility (`hr-index`, `hr-track`, `hr-fsmonitor`)**: Stock `git` owns Git state. `hyperrepo` writes the initial Git index natively and answers `fsmonitor` queries from the overlay upper layer so `git status` never scans untouched files.
5. **Batching object server (`hr-server`, `hr-ingest`, `hr-fetch`, `hr-store`, `hr-proto`)**: Ingests Git repositories and serves tree closures and blob segments in batches over gRPC, failing closed on missing data.
6. **CLI (`hr-cli` -> `hr`)**: `create`, `remove`, `list`, `status`, `fork`, `attach`, `detach`, `eject`, `salvage`, `doctor`, `prefetch`, `stats`, `hello`, `shutdown`, and `help`.

## Workspace Crates

| Crate | Purpose |
| --- | --- |
| `hr-cli` | `hr` command-line client |
| `hyperrepod` | Per-node worktree daemon and lifecycle supervisor |
| `hr-server` | Git ingestion and gRPC tree/blob batch server |
| `hr-snapfs` | Lazy read-only FUSE snapshot filesystem |
| `hr-fuse` | Low-level FUSE session and mount lifecycle |
| `hr-worktree` | Overlay worktree mount, template bake, and salvage |
| `hr-index` | Native Git index reader/writer (`v2`/`v3`/`v4` + cache-tree) |
| `hr-track` | Upper-layer change tracking and `fsmonitor` state machine |
| `hr-fsmonitor` | Git `core.fsmonitor` hook binary |
| `hr-fetch` | gRPC upstream client and batch prefetch scheduler |
| `hr-ingest` | Commit tree/blob/LFS ingestion |
| `hr-store` | Node-local Merkle tree and blob segment store |
| `hr-api` | Control socket wire protocol and configuration |
| `hr-proto` | gRPC/protobuf wire definitions |
| `hr-core` | Shared Git, LFS, inode, and stat primitives |
| `hr-common` | Error taxonomy, identifiers, and namespace helpers |
| `hr-oracle` | Differential correctness oracle against plain stock `git` |
| `hr-testkit` | Privilege detection, replay specs, and architecture walls |
| `hr-bench` | Workload harness and performance budget evaluator (`bench/budgets.toml`) |

## Build & Test

```bash
# Run unit & portable integration tests (macOS and Linux)
cargo test --workspace

# Format and lint
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

Kernel mount integration tests (`FUSE3` + `overlayfs`, privileged and rootless user-namespace tiers) require Linux and automatically print `SKIPPED` on non-Linux hosts.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
