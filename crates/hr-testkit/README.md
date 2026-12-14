# hr-testkit

Shared test support: the hermetic git environment and fixture generator of the oracle, privilege detection, mount helpers with cleanup, the oracle's provider for hyperrepo worktrees, and the workspace gates for dependency walls and git write sites. A dev-dependency only.

Status: Proposed. Design: [crates and interfaces](../../docs/design/02-crates-and-interfaces.md), section 13; [architecture](../../docs/design/01-architecture.md).

## Responsibility

- Re-exports of the oracle's `GitEnv`, fixture generator and `TempDir`: one hermetic git environment in the workspace.
- `privilege`: `Privileges::detect` and `skip_unless`; `Namespace`, read from `/proc/self/uid_map` and `gid_map`, which tells real root (the rig) from the root of a user namespace of one identity (an unprivileged user namespace); `owner_here`, the owner a test uses in either; `skip_in_one_identity` and `skip_unless_one_identity` for what is true in only one of them.
- `mounts`: `MountTable` for leak checks, `MountGuard` for cleanup.
- `oracle/hyperrepo.toml` and `oracle/hr-oracle-stack`: the command provider that lets the differential oracle drive a real hyperrepo worktree, with its events.
- `walls.toml` and `tests/walls.rs`: the dependency walls of the workspace as data, checked against `cargo metadata` for Linux on arm64 and x86_64 and for the host (R-ENG-DEPENDENCY-WALLS).
- `tests/write_sites.rs`: the lint over write sites to gitdir files (INV-GIT-OWNS-STATE).

Test support that needs a product crate lives in that crate's `tests/support`: the fixture server is in `hr-fetch`.

## Dependency wall

May depend on: `hr-oracle`, and nothing else. Must not be a normal dependency of any crate: `[dev-dependencies]` only. A crate that uses it for a mount guard gets no gix, tonic or tokio with it.

## Threading

None of its own.

## Failure behaviour

`MountGuard` unmounts on drop, also when a test panics, and detaches what is busy. A test that needs a privilege the machine lacks prints `SKIPPED` with the reason and returns; the gate counts platform-tagged tests as run only when they ran on the VM.

## Tests

macOS and Linux, no root: privilege detection, the mount table parser, the leak check; the provider spec loads with the oracle's own reader, every event leaves the worktree first and is one `&&` chain, and the stack script waits for answers, shares no global path and looks for a process that died before it starts or kills one; the walls; the write sites.

Linux, no root (`tests/oracle_spec.rs`, `mod stubbed`): the provider's snippets and the stack script, run as the oracle runs them against stand-ins for the product's binaries. A process that died on its own fails every later event that asks the agent (all but `drop-caches`) with exit 3 and is not started again, and the end of the run still stops everything, removes the mount root and exits 3; an agent that dies inside an event, while `start` starts snapfs again or waits for the node's answer, fails that event with exit 3 too and is not started again or waited for; what an event stopped is started again by the next event, and nothing else is (the agent after `agent-stop`, snapfs after `snapfs-kill`, the holder and the snapfs that ended with its session after `session-loss`); a `hr detach` that exits 1 (a worktree stayed mounted) or with an error's code fails `remount` and `session-loss` with that code and with what `hr` said, before any attach and before the holder is killed; a clean start and stop print nothing on stderr.

Linux with root (wave 2): each event of the provider run once with its effect asserted: `remount` changes the mount id, `agent-stop` and `agent-start` change the agent's pid with a hook failure in between, `snapfs-kill` changes the snapfs pid with no error on cached paths, `session-loss` changes the session generation.

## Performance obligations

None.

## Stored replays

`oracle/replays/` holds what runs of the oracle against real worktrees left. `tests/oracle_spec.rs` reads the files for what the table below says of them, and `dev/rig/check/oracle-replay.sh` reads `recorded/`; nothing takes a stored divergence for an expected failure. A replay file stores the provider as it was when the file was written and the path of a fixture that is gone, so replay one with the provider under test and a fixture made again: `hr-oracle fixture <dir> --seed <seed> --files 60 --commits 8`, then `hr-oracle replay <file> --source <dir> --subject command:crates/hr-testkit/oracle/hyperrepo.toml`, as root with the binaries and `oracle/` first in `PATH`. `dev/rig/check/oracle.sh` writes `seed-<N>.replay.json` and `seed-<N>.shrunk.json` here for whatever seed N diverges on, over a file of that name. No file of the rootless tier is here or elsewhere in this tree: the one campaign run in an unprivileged user namespace went through a copy of this provider that counted an event as done when it had failed, so its files are no evidence, and the copy and the files stayed at commit `dc66ac5` of the branch `rootless-tier` ("Known open" in [dev/rootless user namespace](../../rootless test harness)). The table below and the test that reads it are about replays through this crate's provider.

| Files | Kept for | A replay returns |
| --- | --- | --- |
| `seed-2`, `seed-4`, `seed-5`, `seed-6`: `.shrunk.json` (the one operation) | A hard link to a base file reports another device and inode than its source name: open, a design issue of ADR 0008 (independent check of the full stack, finding 1) | Exit 1, `DIVERGENCE` at step 1 on the `hard_link` operation, `only in reference: hardlinks <new name> <source name>` |
| `seed-4.replay.json`, `seed-5.replay.json`, `seed-6.replay.json` (the run each shrunk file was cut from: the first 47, 1 and 107 operations of the seed's recorded list) | The same | Exit 1, the same `DIVERGENCE` at the file's `divergence.step` (47, 1, 107) |
| `seed-2.replay.json` (the first 102 operations of seed 2; written with the checker's provider, whose `remount` passed over a failed `hr detach`) | The same; through this provider the file no longer reaches it | Exit 2 at step 75, an environment error and no divergence: operation 75 is a `remount` drawn while the handle that operation 64 opened is held, and this provider's `remount` fails on a busy worktree (below). The hard link at step 102 is not reached. `seed-2.shrunk.json` is the reproduction for seed 2 |
| `eintr-under-load/seed-11.replay.json` (no operation: a replay does what `hr-oracle run --seed 11 --steps 0` does. Written again through the provider as it stands, by that command, on 2026-11-22. The directory is named after the first sighting and the name is wrong, the defect needs no load; the path stays because verdict files link it) | A read or readlink of a blob that is not on the node yet fails with `EINTR` when its caller has a signal pending: open | Exit 1 with `unreadable symlink apps-link os error 4 (Interrupted)` at step 0 when the defect strikes, exit 0 when it does not. It strikes in some runs and not in others, on a quiet VM too, and most often in `hr-oracle shrink`, which makes many twins in a row and returns a list of 0 operations when it is hit (the verdicts of T128 hold the counts). The same line at step 0 of any other replay is this defect and not what that file is kept for |
| `provider-as-committed/seed-1.*` | The provider's first form, which made the worktree detached (it asked the non-bare fixture with `--git-dir`): the divergence stored is `HEAD` at step 0 | With the provider under test, exit 0: the defect is corrected |
| `recorded/seed-<N>.recorded.json`, `.filtered.json` | The 300 operations of a seed as the generator drew them, and the same without `hard_link` (`dev/rig/check/oracle-record.sh`, `oracle-replay.sh`) | No divergence is stored in them |

## Skeleton status

Implemented: everything. The provider ran against the real stack on the rig on 2026-11-22 (`dev/rig/check/oracle.sh` with `ORACLE_STACK_DIR` naming this crate's `oracle/` and `ORACLE_PROVIDER` naming `oracle/hyperrepo.toml`; as root, the oracle's own fixture). Three defects of its first form are corrected: the stack script starts each process when the one before it is ready; `create` asks the oracle's non-bare fixture with `git -C`; every event that asks the agent first starts what an earlier event stopped. The stack script removes its mount root under `/tmp` on `stop`, when nothing is mounted below it.

Two things the provider does not pass over. A process of the stack that died on its own ends the run (exit 3 from the stack script): a dead agent is invisible to the comparison, so nothing else would show it. And `remount` and `session-loss` fail when `hr detach` fails. That includes the busy worktree: the oracle's `handle_open` keeps a file open across events, the product never detaches a busy mount lazily, and so a run that draws one of the two events while a handle is open ends there with an environment error. In the 14 recorded lists that is 37 of 85 such events, in 7 lists (seeds 2, 4, 14, 15, 17, 18, 19); those seeds do not run to their end through this provider.

The cost is larger than those lists. The oracle's shrinker makes such a list itself: a candidate that drops a `handle_close` and keeps its `handle_open` and a later `remount` or `session-loss` holds the file open at the event, the event fails, and `hr-oracle` passes the error on. A run that had found a divergence then ends with exit 2: its `seed-<N>.replay.json` is written before the shrink begins, its `DIVERGENCE` summary and its shrunk file are not (`run_session` in `crates/hr-oracle/src/report.rs`; `hr-oracle shrink` of a list of seven operations ended so in 3 of 8 tries on the rig, and in the other 5 the `EINTR` defect cut it short). In the recorded lists 19 of the 48 such events drawn with no handle open come after an earlier open and close of a handle, in 7 lists. So exit 2 with `is in use` in what `hr` said is not proof that no divergence was found: look for the replay file.

Both are open, and neither is the provider's to settle by passing: whether the generator may draw the two events while a handle is open, and what the shrinker does with a candidate that ends in an environment error, belong to `hr-oracle`, which is in the protected set and changes in a change of its own.

Not yet: a run as an ordinary user (the provider needs root), a source served through git alternates (the monorepo as the oracle's source would be copied), the wave 2 tests of each event's effect listed above.
