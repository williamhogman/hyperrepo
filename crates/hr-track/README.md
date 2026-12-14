# hr-track

Change tracking: the answer rules git's fsmonitor hook is served by, as pure logic over an abstract overlay upper, with the seen set, tokens, epochs and unvouched roots.

Status: Proposed. Design: [crates and interfaces](../../docs/design/02-crates-and-interfaces.md), section 7.5; [architecture](../../docs/design/01-architecture.md).

## Responsibility

- `judge`: whether a token is honoured; `EpochBinding`: when an epoch ends (a new boot, a new attach of the volume, a backward clock step beyond the tolerance); the tolerance and the stamp slack.
- `rules`: the six answer rules, `answer` and its two outcomes (the answer, or the roots that need a verdict first); `changed_since`, `holds_work`.
- `answer`: `Answer`, `PathList`, the encoding git reads.
- `upper`: `UpperView`, `DirUpper` over real directories, `MemUpper`, the `OverlayXattrs` seam and its Linux reader, `BaseDirs` and `MemBase`.
- `seen`: `SeenSet`, `MemSeen`, `SeenFile` and its durable format.
- `unvouched`: `UnvouchedNames`, `UnvouchedCache`, `VerdictRequest`. There is no ignore oracle in this crate: the caller gets every verdict in one git subprocess, with no lock held.

This is the correctness core: an omitted path is an edit git never sees (R-ENG-NEVER-UNDER-REPORT).

## Dependency wall

May depend on: `hr-core`, `hr-common`. Must not depend on: any other workspace crate, serde, tokio, tonic, any FUSE code. It never runs git. Outside: `thiserror`, `libc` (Linux only, for `lgetxattr`).

## Threading

None. Every function is synchronous and takes its state by reference. The agent serialises the queries of one worktree.

## Failure behaviour

Every error makes the hook exit non-zero, after which git scans without it: an error is always safe. On any doubt about a token the answer is `/` with a repair token. A damaged seen set starts a new incarnation, which ends the epoch. Overlay attributes that cannot be read are an error, never "absent".

## Tests

On macOS and Linux, with no root (`cargo test -p hr-track`):

- Unit tests of `judge` and `EpochBinding`, including 10,000 checks under read jitter that end no epoch.
- Unit tests of `rules`: each rule by itself, the slack, `/` with its repair token, every reason a token is not honoured, the S2 switch, `NeedVerdicts` records nothing, a verdict expires with the ignore files above its root and is not reused when one of them changed in the clock tick of the walk, failures are errors, `changed_since`, `holds_work`, and the union of the rules for every subset of a small upper.
- Unit tests of `seen`: the file with a cut at every byte and a flipped bit at every byte, a changed boot id, attach instance and clock offset, another format version, a fork, an answer that adds nothing appends nothing.
- Unit tests of `upper`: the walk order, `DirUpper` over plain directories with attributes from a table, symlinks, a failing attribute reader.
- `tests/model`: the executable model (R-TEST-MODEL-THE-RISKY-PROTOCOLS). `world` is a snapshot, a plain twin and an overlay upper kept in step by the rules of overlayfs, with fine and coarse time stamps and a clock that can step; `git` is what stock git 2.53 trusts and invalidates for a hook answer, with the untracked cache in both modes, beside a twin with no monitor and no cache; `agent` is the hook's side and calls `rules::answer`. `directed` holds the 18 sequences of the git refutation, each run in 32 configurations. `random` draws sequences of tree changes, git commands, clock steps, reboots, restarts and forks from a fixed seed and compares status and the index with the twin after every command. `mutants` breaks one rule at a time and shows the sequence that catches it (R-TEST-CHECK-THE-CHECKER).

On the Linux VM (`scripts/vm-all.sh` runs all of it; `scripts/vm-test.sh [--root]` the tests alone):

- Without root: the same tests, and the trusted attribute namespace is refused without `CAP_SYS_ADMIN`.
- With root, `tests/vm_overlay.rs`: `DirUpper` with `trusted.overlay.*` on overlays the kernel wrote (whiteouts, opaque directories, relative and absolute redirects made by real renames) and with `user.overlay.*` on a `userxattr` overlay; the model's rules for the upper against the kernel, operation by operation (entries, attributes, the merged tree, which directories get a new change time); the order of change times and cookie stamps on the upper's file system; what the first lookup of a hand-made upper directory changes; walk times.
- With root, `tests/vm_git.rs`: stock git over real overlays with the pinned configuration, the hook `hr-fsmonitor` and a responder thread built from this library (`tests/support`), against a plain twin, five git commands compared after a step: the 18 directed sequences in the default mode, with `status.showUntrackedFiles=all`, and with rule 2 on every query; random steps; random steps with the read-only monorepo checkout as the lower; a scripted agent session that counts `/` answers; the first status of a new worktree gets an empty answer; stock git's two stale listings after `/`, each pinned.
- With root, `scripts/vm-oracle.sh <seed> <steps>`: the differential oracle (`hr-oracle`) with `scripts/oracle-provider.toml`, which makes the subject an overlay worktree answered by `examples/hr-track-responder.rs`.

In an unprivileged user namespace of one identity (unprivileged user namespace, Linux 6.12, whose time stamps are coarse): the same two files with the rootless options and `user.overlay.*`. The model of the upper has a switch for an overlay without redirects (`World::redirects`): a rename of a directory that merges with the snapshot is refused with `EXDEV`, and a new directory is opaque only where it replaces a whiteout. The kernel agrees operation by operation. The directed sequence that renames a snapshot directory with `git mv` prints `SKIPPED` there, and `git_mv_of_a_snapshot_directory_fails_whole_without_redirects` asserts what happens instead: exit 128, nothing changed, and `mv` with `git add -A` equal to the twin. The reader test of redirects prints `SKIPPED` there.

Not tested: a new boot; LFS content; the monorepo checkout as the lower in an unprivileged user namespace (the reference inputs are not there).

## What the tests found

Each is pinned by a test. None is a defect of this crate's code; the second and the third are limits of the rules as the architecture states them.

- **What the seen set is for.** While the clock behaves, a path that leaves the upper changes a directory of the upper, and rules 2 and 5 report that directory for every token issued before the change: 100,000 random sequences needed rule 4 once. That once is a backward clock step that is undone before the next answer. `EpochBinding::check` reads the offset when an answer is made, so the excursion is invisible and what changed during it is older than the stamps already issued. Rule 4 reads state, not time, and still names every path a walk has seen (`mutants`, `without_the_seen_set_a_deletion_during_an_undone_clock_step_is_invisible`).
- **A limit of the design: an undone backward step and a path no walk saw.** A file made after a walk, cached by the git process that asked (a status that was reading that directory), and deleted while the clock was stepped back, stays listed: no rule of section 7.5 reports it (`mutants`, `a_backward_clock_step_undone_before_the_next_answer_is_a_limit_of_the_design`). Rule 2 on every query (the S2 switch) closes it for untracked files. Closing it needs the agent to end the epoch when a step happens, not when it is next looked for. The agent's clock does that while the agent runs: a timer armed with `TFD_TIMER_CANCEL_ON_SET` reports every set of the realtime clock, and the clock then reports an offset that fell, so `EpochBinding::check` ends the epoch with no change here (`hyperrepod::clock`, shown on the rig by stepping the real clock back and forth). A step that is undone while no agent runs stays unseen. The rules, and the model test that pins the limit over `ManualClock`, are unchanged.
- **`/` is not safe for untracked files in the default mode, also when `git status` itself receives it.** Stock git 2.53 then validates the untracked cache by the stat data of each directory, and lists an untracked directory that was emptied since the cache was filled when its parent is unchanged and at least a second older than the index (`vm_git`, `stock_git_lists_an_emptied_directory_after_everything`; stock git with `core.untrackedCache=true` and no hook does the same). The plain twin does not list it. The next status, with the repair token, is right again. The same happens for as long as the hook fails. No answer can prevent it: `/` is what turns the monitor's word off. The model counts these apart (`tests/model/git.rs`).
- **`/` is not safe for untracked files in a second way, wider than the emptied directory.** Git compares the modification time of a directory with its untracked cache in whole seconds, and distrusts only a directory that is not older than the index file. A directory that changes again in the second in which a status read it, followed by an index write in a later second, is trusted with its old listing by a git that is not using the monitor's word: status lists an untracked file that is gone and misses one that exists, in tracked directories too. Stock git with `core.untrackedCache=true` and no hook does it and never heals (`dev/rig/experiments/slash-stale.sh`, part A); through the product's hook path it lasts for the one status that receives `/` after such a sequence, with one git process at a time (`vm_git`, `stock_git_trusts_a_directory_changed_again_in_the_second_it_was_read`). A long status that crosses a second boundary while files change sets it up by itself, which is how the independent check of the bring-up found it under bursts (`dev/rig/check/race.sh`). An explicit answer that names every top-level name of the index and probes the upper's directories is right in the same sequences and costs no more than `/` (`slash-stale.sh`, parts B and C). The model does not have git's whole-second comparison and so cannot show this; it is a design question for the answer after a root-level change, not a defect of this crate's code.
- **The first lookup of a directory creation made in the upper changes the upper.** The kernel stores `overlay.origin` on it and `overlay.impure` on the upper root, so both change times move (`vm_overlay`, `the_first_lookup_of_a_made_directory_changes_the_upper`). A creation stamp taken before every pre-created directory was looked up once through the mount is older than the root, and the first answer is `/`.
- **A walk in the clock tick of a change reports the change twice.** On the rig a change made after a cookie touch carries the cookie's change time in 2,999 of 3,000 rounds, never an older one (`vm_overlay`, `change_times_and_cookie_stamps_are_ordered`). "Not older than the stamp" therefore reports a root-level change with `/` once, and once more when the first walk fell in the tick of the change.

## Performance obligations

B-STATUS-LSTAT, B-STATUS-CLEAN-WRITES (a clean worktree gets an empty answer and the seen set is not written), B-SLASH-SHARE, B-STATUS-AGED; the thresholds are in `bench/budgets.toml`. Counters: `hook.*`, from `rules::AnswerStats`. Walk times on the rig are printed by `vm_overlay`'s `walk_times` as `WALK` lines, the share of `/` in the scripted session by `vm_git` as a `SLASH-SHARE` line.

## Skeleton status

Implemented: everything. `rules::{answer, changed_since, holds_work}`, `DirUpper`, `MemUpper::walk`, `upper::linux::KernelXattrs`, `SeenFile::{create, open, fork_to, record_answer}`, beside what was complete (`judge`, `EpochBinding`, `Answer` and its encoding, `MemSeen`, `MemBase`, `UnvouchedCache`). Nothing in this crate is stubbed.

Choices the brief left open, and additions, all additive:

- `rules::answer` walks the upper for every query, also when the answer is `/`: the seen set then holds every rule 1 path that was in the upper at any walk of the epoch.
- `UpperView::walk` visits an entry named `.gitignore` before its siblings, so that the inputs of a verdict are known before a candidate root below is decided. Both readers do; another implementation must.
- The inputs of a verdict include the walk stamp when an ignore file above the root changed in the clock tick of the walk or later: such a file can change again with the same change time.
- A seen path below a root that rule 6 reports is left to the root's prefix.
- The seen set's header stores the clock offset where the skeleton had `created_unix_ns`: an answer that adds nothing appends nothing, so a set with no record needs the offset in its header to notice a backward step across an agent restart. A record that could not be written whole poisons the open set.
- `KernelXattrs::check_readable`: the capability check the agent makes at start for the trusted namespace.
- `holds_work` counts an opaque or redirected top-level directory as work.

Kept although nothing returns it any more: the variant `TrackError::NotImplemented`, while other crates are written against the enum.
