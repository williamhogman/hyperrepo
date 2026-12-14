# hyperrepo

Fast, lazily mounted Git worktrees for coding agents and large repositories.

A worktree is a mount, not a copy: creating one performs no per-file checkout work, and stock `git` works directly inside it.

## Architecture

1. **Overlay worktree (`hr-worktree`, `hyperrepod`)**: Each worktree is a Linux kernel overlay mount with a real `.git` directory beside it.
2. **Lazy snapshot FUSE mount (`hr-snapfs`, `hr-fuse`)**: A single read-only FUSE mount per node exposes every ingested commit as a directory tree on demand.
3. **Direct kernel write path**: Writes land in a private overlay upper directory without passing through `hyperrepo` FUSE code; warm kernel-cached reads bypass the daemon completely.
4. **Stock Git compatibility (`hr-index`, `hr-track`, `hr-fsmonitor`)**: Stock `git` owns Git state. `hyperrepo` writes the initial Git index natively and answers `fsmonitor` queries from the overlay upper layer so `git status` never scans untouched files.
5. **Batching object server (`hr-server`, `hr-ingest`, `hr-fetch`, `hr-store`, `hr-proto`)**: Ingests Git repositories and serves tree closures and blob segments in batches over gRPC, failing closed on missing data.
6. **CLI (`hr-cli` -> `hr`)**: `init`, `create`, `remove`, `list`, `status`, `fork`, `attach`, `detach`, `eject`, `salvage`, `doctor`, `prefetch`, `stats`, `hello`, `shutdown`, `holder-args`, and `help`.

## Installation

### Nix Flake

Install all runtime binaries (`hr`, `hyperrepod`, `hyperrepo-server`, `snapfs` / `hr-snapfs`, `hr-holder`, `hr-fsmonitor`):

```bash
# Install into your user profile
nix profile add github:williamhogman/hyperrepo

# Or build locally from a checkout
nix build .#default

# Enter the development shell (Rust, Cargo, Clippy, Rustfmt, Git, util-linux, fuse3)
nix develop
```

### NixOS Module

The flake exports `nixosModules.default` (`services.hyperrepo`) for running the per-node daemon stack and optional `hyperrepo-server`:

```nix
{
  inputs.hyperrepo.url = "github:williamhogman/hyperrepo";

  outputs = { nixpkgs, hyperrepo, ... }: {
    nixosConfigurations.example = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        hyperrepo.nixosModules.default
        {
          services.hyperrepo = {
            enable = true;
            repo = {
              name = "my-repo";
              pinnedRefs = [ "refs/heads/main" ];
              ownerUid = 1000;
              ownerGid = 1000;
            };
            server = {
              enable = true;
              upstream = "/var/lib/git/my-repo.git";
              watchedRefs = [ "refs/heads/main" ];
            };
          };
        }
      ];
    };
  };
}
```

## Quickstart (Single-Node Rootless Linux)

On Linux with `/dev/fuse` and unprivileged user namespaces (`unshare -Urm`), a single developer can run the full stack without root privileges:

```bash
# 1. Generate a validated single-node config.toml for a local repository
hr init --rootless --repo /path/to/repo --root /var/tmp/hr-demo

export HR_CONFIG=/var/tmp/hr-demo/config.toml

# 2. Start the 4-process stack inside a rootless user + mount namespace
#    (`mount --make-rshared /` allows child namespaces to see worktree mounts)
unshare -Urm sh -c '
  mount --make-rshared /
  hyperrepo-server --config "$HR_CONFIG" &
  hr-holder $(hr --config "$HR_CONFIG" holder-args) &
  sleep 0.5 && snapfs --config "$HR_CONFIG" &
  sleep 0.5 && hyperrepod --config "$HR_CONFIG" &
  exec "${SHELL:-sh}"
'

# 3. Verify readiness and create/fork/inspect/remove worktrees
hr hello
hr doctor
WT=$(hr create --base refs/heads/main worker-1)
cd "$WT"
git status
hr status worker-1
hr fork worker-1 worker-2
hr list
hr remove worker-1
hr remove worker-2
hr shutdown
```

**Mount layout requirement**: `volume.path` (overlay upper layers) must reside on a local filesystem supporting extended attributes (`ext4`, `xfs`, `btrfs`), while `node.run_dir` must reside on a different mount (such as `tmpfs` under `/run`, `$XDG_RUNTIME_DIR`, or `/dev/shm`). `hr init` selects a separate `tmpfs` `run_dir` automatically.

## Coding-Agent & Harness Integration Guide

Coding harnesses and orchestration tools should drive `hr` using `--json` (passed **before** the subcommand):

```text
hr [--config <file>] [--json] <command> [args...]
```

Configuration is resolved from `--config <file>`, then `$HR_CONFIG`, then `/etc/hyperrepo/config.toml`.

### Exit Codes

| Exit Code | Meaning |
| --- | --- |
| `0` | Success (`status`: clean and trusted; `doctor`: no failures) |
| `1` | Command ran and answered "no" (`status`: dirty or untrusted; `doctor`: failure finding; `attach`: refusal; `detach`: busy worktree) |
| `2` | `invalid` (bad CLI usage, invalid config, invalid argument) |
| `3` | `refused` (dirty worktree on `remove` without `--force`, branch in use, busy mount, `init` target exists without `--force`) |
| `4` | `missing` (unknown worktree, commit, or ref) |
| `5` | `corrupt` (damaged store or metadata record) |
| `6` | `unavailable` (daemon, `snapfs`, or server did not answer; retryable) |
| `7` | `unsupported` (no usable kernel tier or caller outside rootless mount namespace) |
| `70` | `internal` |
| `71` | `not_implemented` |

On error with `--json`, `hr` writes a single JSON object to `stdout` and exits with the error kind's code:

```json
{"error":{"kind":"refused","code":"worktree.work_exists","message":"..."}}
```

### Verified `--json` Command Contract

#### 1. Detect & Probe Readiness (`hello`, `doctor`)

Do **not** use `hr status` in a repository root to detect whether `hyperrepo` is running (`hr status` checks a specific worktree and exits `1` when dirty or outside a worktree). Use `hr --json hello` (fast probe) or `hr --json doctor` (full check):

```bash
hr --json hello
```

```json
{
  "reply": "hello",
  "api_version": 1,
  "agent_version": "0.0.0",
  "tier": "rootless",
  "session": 3566110996793791902,
  "snapfs_up": true,
  "server_up": true
}
```

A node is ready to create worktrees when `tier != null`, `snapfs_up == true`, and `server_up == true`.

#### 2. Create a Worktree (`create`)

`--base <ref|commit>` is **required** (for example `refs/heads/main`, `main`, or a full commit SHA):

```bash
hr --json create --base <ref|commit> [--branch <branch>] [--link <path>] [<name>]
```

```json
{
  "reply": "created",
  "worktree": {
    "id": "01M9V1Q2S0VXZTTWETHCDFETYW",
    "name": "worker-1",
    "state": "live",
    "slot": "s000",
    "path": "/run/user/1000/hr/repo/wt/s000",
    "base": "a282d8d15366482009094d24d418b07a7a5f149a",
    "view": "v1-0-0",
    "tier": "rootless",
    "created_unix_ms": 1797277846304
  },
  "template_hit": true,
  "net_requests": 0,
  "steps": [ ... ]
}
```

Without `--json`, `hr create` prints only `worktree.path` on stdout (`cd "$(hr create --base refs/heads/main)"`).

#### 3. Fork a Worktree (`fork`)

Copies a worktree's upper-layer modifications and Git state into a new isolated worktree:

```bash
hr --json fork [--branch <branch>] [--link <path>] <worktree> [<new-name>]
```

Returns the same `"reply": "created"` JSON schema as `create`.

#### 4. Fail-Closed Dirty Check (`status`)

Wraps stock `git status --porcelain=v2` and combines it with the daemon's session health check. Fails closed (`trusted: false`, `clean: false`, `dirty: true`, non-zero exit) if `git` writes to stderr, exits non-zero, the snapshot session is stale, or `hyperrepod` does not answer:

```bash
hr --json status [<worktree>]
```

```json
{
  "status": {
    "clean": false,
    "dirty": true,
    "trusted": true,
    "doubts": [],
    "dir": "/run/user/1000/hr/repo/wt/s000",
    "entries": [
      "1 .M N... 100644 100644 100644 ... README.md",
      "? notes.txt"
    ],
    "stderr": "",
    "git_code": 0,
    "health": {
      "mounted": true,
      "session_current": true,
      "snapfs_up": true,
      "worktree": { ... }
    }
  }
}
```

- Exit `0`: `clean == true && trusted == true`.
- Exit `1`: worktree is dirty (`entries` non-empty) or `trusted == false` (`doubts` explains why).
- Exit `6` (`unavailable`): agent did not answer (JSON is still emitted with `trusted: false`).

#### 5. Remove a Worktree (`remove`)

Guarded by default: refuses with exit code `3` (`worktree.work_exists`) if uncommitted files, untracked files, or unpushed commits exist. Pass `--force` only after salvaging or explicitly discarding work:

```bash
hr --json remove [--force] <worktree>
```

```json
{
  "reply": "removed",
  "id": "01M9V1Q2S0VXZTTWETHCDFETYW",
  "condemned": false,
  "steps": [ ... ]
}
```

#### 6. Offline Salvage & Eject (`salvage`, `eject`)

Both run in the caller's process with no daemon required. `<worktree>` may be a 26-character ULID worktree ID, a worktree name, or a worktree path (passing a ULID to `salvage` works even if volume metadata is damaged). POSIX `--` is supported before positional arguments:

```bash
hr --json salvage -- <worktree> <dest-dir>
```

```json
{
  "salvaged": {
    "worktree_id": "01M9V1Q2S0VXZTTWETHCDFETYW",
    "files": 2,
    "dest": "/path/to/salvage-dir"
  }
}
```

```bash
hr --json eject <worktree> <dest-dir>
```

```json
{
  "ejected": {
    "dest": "/path/to/plain-checkout"
  }
}
```

#### 7. Namespace Visibility (Rootless Tier)

In the `rootless` tier, `hyperrepod` verifies via `/proc/<caller_pid>/root` that the calling process actually sees the newly mounted worktree overlay. Harnesses running in the rootless tier must invoke `hr create`/`hr fork` and run worker commands inside the same mount namespace as `hyperrepod` (or a child namespace receiving mount propagation from it). Callers outside that namespace receive `unsupported` (`agent.caller_outside` or `worktree.unseen`, exit `7`).

## Workspace Crates

| Crate | Purpose |
| --- | --- |
| `hr-cli` | `hr` command-line client |
| `hyperrepod` | Per-node worktree daemon and lifecycle supervisor |
| `hr-server` | Git ingestion and gRPC tree/blob batch server |
| `hr-snapfs` | Lazy read-only FUSE snapshot filesystem (`snapfs`) |
| `hr-fuse` | Low-level FUSE session, mount lifecycle, and `hr-holder` |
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

# Format, lint, and Nix flake checks
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
nix flake check
```

### Linux Rootless FUSE3 + OverlayFS Integration Suites

Kernel mount integration suites require Linux with `/dev/fuse` and automatically print `SKIPPED` on non-Linux hosts or without mount privileges. To run them unprivileged inside a rootless user namespace:

```bash
cargo build --bins
unshare -Urm sh -c '
  set -e
  mount --make-rshared /
  cargo test -p hr-fuse --tests -- --test-threads=1
  cargo test -p hr-snapfs --test mount --test session -- --test-threads=1
  cargo test -p hr-track --test vm_overlay --test vm_git -- --test-threads=1
  cargo test -p hr-worktree --test vm -- --test-threads=1
  cargo test -p hyperrepod --test vm --test background -- --test-threads=1
'
```

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
