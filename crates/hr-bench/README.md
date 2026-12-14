# hr-bench

The benchmark harness: results with control arms, the `RESULT` line and JSON forms, the `budgets.toml` reader and the gate, the subjects a workload runs against, and the reference workloads.

Status: Proposed. Design: [crates and interfaces](../../docs/design/02-crates-and-interfaces.md), sections 13 and 17.13; [architecture](../../docs/design/01-architecture.md), section 14; [rules for performance](../../docs/rules/performance.md).

## Responsibility

- `result`: `BenchResult`, its `RESULT` line and JSON, and the rules a result must meet to be recorded.
- `budget`: `Budgets::parse` (the schema of `bench/budgets.toml`, plus machine-readable `check` tables), `Budget::judge`, `Budgets::gate`.
- `subject`: the `Subject` seam. `CommandSubject` is a substrate described by shell snippets in a TOML file; the two control arms are such files, built in: [`subjects/plain.toml`](subjects/plain.toml) (stock `git worktree add` on a local file system) and [`subjects/btrfs.toml`](subjects/btrfs.toml) (a btrfs snapshot worktree). `AgentSubject` is hyperrepo through the agent socket.
- `workload`: the workload ids, the `Rig` (the subjects, set up, the plain control first), the `Workload` seam and one body per id.
- `measure`: percentiles, machine facts, the hermetic git environment, timed commands.
- `syscalls`: system call counts and opened directories from `strace`.
- `cli`: the options of `hr-bench run`.
- `hr-bench`: `run`, `gate`, `list`.

## Running

```text
hr-bench list
hr-bench run --source <bare repo> --control-dir <dir> [options] <workload id>... | all
hr-bench gate --budgets bench/budgets.toml --results <results.json> [--tier every-change]
```

`run` always has the plain control arm. `--btrfs-dir <dir on a btrfs volume>` adds the btrfs snapshot arm, `--agent-socket <path>` adds hyperrepo, `--subject <spec.toml>` adds a substrate described by commands. It prints one `RESULT` line per result; `--json <file>` writes the array `gate` reads. On stderr: `REFUSED` for a result that broke a rule, `NOTE` for a subject a workload does not apply to and for a process whose counters are absent, `FAILED` for a workload that could not run (the others still run; the exit status is 2). The options are listed in [`src/cli.rs`](src/cli.rs).

On the rig, [`scripts/vm-baseline.sh`](scripts/vm-baseline.sh) runs the control arms on the monorepo scratch clone, with a btrfs volume it makes and removes, and [`scripts/vm-test.sh`](scripts/vm-test.sh) runs the checks and the tests, the root-only ones included.

## Workloads

Each runs on every subject of the rig. "Daemon only" means a subject without counters is skipped, with a note.

| Id | What runs | Results |
| --- | --- | --- |
| `snap-rg-warm`, `snap-find-warm` | `rg -j1 -l TODO` or `find . -type f` on the snapshot directory (the worktree where a subject has none), repeated until two passes send equal counts; then timed passes | `snapfs.roundtrips` (only at the fixed point; else `snapfs.roundtrips.not_at_fixed_point`), `crawl.wall_ms`, `crawl.warm.ratio` |
| `rg-warm`, `find-warm` | The same in a worktree | the same |
| `second-worktree` | First `rg -l TODO` in a new worktree after another at the same commit was crawled | `snapfs.roundtrips`, `crawl.first.wall_ms` |
| `first-crawl` | First `rg -l TODO` in new worktrees at a crawled commit, at each thread count and several at once, against the warm plain crawl | `first_crawl.wall_ms`, `first_crawl.ratio`; plain: `crawl.wall_ms` |
| `fresh-crawl` | First `rg -l TODO` at another commit, blobs present; the plain arm again after `--drop-caches` | `fresh_crawl.wall_ms`, `snapfs.roundtrips` |
| `prewarmed-crawl` | First `rg -l TODO` after prefetch with pre-warm. Daemon only | `snapfs.roundtrips` |
| `miss-crawl` | `rg -l TODO` with trees present and blobs absent. Daemon only | `fetch.requests` and its parts |
| `cold-fetch` | Prefetch of the reference commit with blobs. Daemon only | `fetch.requests`, `prefetch.net_requests` |
| `create-warm` | Creation, detached, alone and 15 and 50 at once | `create.wall_ms`, `create.net_requests`, `create.stamp_waits` |
| `create-syscalls` | One creation under `strace` per `--size-commit` | `create.syscalls` (all), `create.syscalls.fs` (those that act on files, directories, descriptors and mounts), `create.syscalls.spread` (largest minus smallest `fs` count) |
| `r0` | Create until `git status --porcelain` prints nothing | `r0.wall_ms`, `r0.status_runs` |
| `density` | 50 creations at once with 150 worktrees live | `create.wall_ms` |
| `status-clean` | `git status --porcelain`, first and settled, counted and timed | `git.status.lstat`, `.content_reads`, `.index_writes`, `.opendir`, `status.wall_ms` |
| `status-forms` | Porcelain, `-uno`, `--porcelain=v2 --branch`, with the untracked cache, `git diff --quiet` | the same counters per form, `status.form.wall_ms` |
| `status-aged` | Status after a checkout 1,000 first-parent commits back | the same counters, `status.wall_ms` |
| `checkout-distance` | Stock `git checkout --detach` 100 and 1,000 commits back; fails unless the tree is clean after | `checkout.wall_ms` |
| `attach-status` | Edit files in place, add them, remount, first status | `git.status.content_reads`, `attach.content_reads.excess` |
| `git-opendir` | `git switch -c` under `strace` | `git.switch.opendir` |
| `write-path` | Appends, re-reads, exclusive creates, new names, atomic saves and `mkdir -p` on cached paths. Daemon only | `write.<class>.roundtrips`, `write.excess_roundtrips` |
| `slash-share` | A scripted session with a status after every step. Daemon only | `hook.slash_share_pct`, `hook.queries`, `hook.answers.*` |
| `remove-forced` | Removal of a worktree with 512 MiB of unsynced data | `remove.wall_ms`, `remove.*` |
| `pagecache-share` | Page-cache growth while a second worktree is made and read | `pagecache.growth_pct` |

Three ids are not in the skeleton's list and were added: `status-forms`, `checkout-distance` and `density`.

Where the numbers come from: daemon counters are differences of two `hr stats` readings around the measured step, and a counter a reading lacks is absent, never zero. `lstat`, content reads and index writes are git's own, from trace2 through `hr_oracle::trace2`. Opened directories and the system calls of a creation are from `strace`: git reports directory reads only with an untracked cache, and hooks and the agent are not git. Times are spawn until reaped for a command and request until reply for the agent.

## Rules a result must meet

- A wall-clock result of any arm but the plain control carries the plain median of the same run (R-PERF-ALWAYS-A-CONTROL-ARM).
- A latency carries its sample count, p50 and p99 and names the caches that were cold (R-PERF-PERCENTILES-AND-COLD-WARM).
- A wall-clock result taken above the load ceiling (one-minute load 0.5, the ceiling of [03-performance](../../docs/north-star/03-performance.md)) is refused. With `--indicative` it is kept and labelled `indication=loaded`; the gate never reads a labelled result (R-PERF-QUIET-MACHINE-FOR-TIME). `--quiet-wait <seconds>` waits for a quiet machine before each workload.
- Every result names the commit under test, the machine, the workload and the command (R-PERF-MEASURE-BEFORE-CLAIM).

## Dependency wall

May depend on: `hr-common`, `hr-api`, and `hr-oracle` for its trace2 reducer only. Must not depend on: any other product crate. The harness reads the product's own telemetry and drives it with the requests `hr` sends; it never links product internals, so a counter the product does not export fails its budget. Outside: `serde`, `serde_json`, `toml`, `thiserror`, `anyhow`. Tests use `hr-testkit`.

## Threading

Workloads start the concurrency they measure: creations at once leave together from one barrier, each on its own connection; crawls of several worktrees run one thread each. The gate is one thread.

## Failure behaviour

A result that breaks a rule is refused, not recorded. A subject's command that fails ends its workload with the command's exit status and the end of its stderr. Every worktree a workload made is removed when it ends, also when it failed, and `Rig` tears every subject down, also when a setup failed half way. An enforced budget with no result fails the gate. A budget in state `target` is reported and never gates. A budget without a machine-readable check is `Unchecked` and cannot be enforced: `bench/budgets.toml` states thresholds in words today (design document, section 15.2). The checks this crate proposes for it are in [`tests/data/proposed-checks.toml`](tests/data/proposed-checks.toml), and a test holds them against the contract and against a run.

## Tests

- macOS and Linux, no root: the budgets reader on a sample file, on the real `bench/budgets.toml` and on seven files that break a rule; the gate on passing, failing and missing results; result validation; percentiles, dates and the `strace` parsers on recorded output; the command line; every workload end to end on a seeded repository against the plain arm and a scripted agent socket (`hr_api::control::serve_connection`), with stand-ins for `rg` and `strace` and real git; a loaded machine; a subject from a spec file, and its failures; the binary's `run`, `gate` and `list`.
- Linux VM, any user: the workloads with real `rg`, `strace` and `/proc/meminfo` on the plain arm; git's counts against the tree.
- Linux VM, root: the btrfs snapshot arm on a loop volume the test makes and removes.
- `AgentSubject` against the real agent: `dev/rig/bench.sh` runs the workloads against the rig stack (ten of them ran on the monorepo on 2026-11-21; `attach-status`, `create-syscalls`, the snapshot crawls and the fetch workloads did not).
- Not tested: the btrfs arm as a normal user (the test makes its own loop volume, which needs root).

## Performance obligations

It measures all of them. Its own obligation: counters are read as differences of `hr stats` readings around a workload, so a result is exact; and a counted run of a git command (under `strace`) is never one of its timed runs.

## Skeleton status

Implemented: results and their rules, the budgets reader, the gate, the subjects (plain and btrfs control arms by commands, hyperrepo by the agent socket), all 24 workloads, `hr-bench run`, `gate` and `list`. Stubbed: nothing. The hyperrepo arm has run only against the scripted agent of the tests.
