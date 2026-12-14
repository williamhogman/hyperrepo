# hr-oracle

The differential oracle for hyperrepo. It is the executable form of the
correctness bar: every git result in a hyperrepo worktree must equal what
stock git gives on a plain checkout that received the same operations
(the status, tree and content equivalence invariants in section 9 of
[the architecture synthesis](../../docs/design/00-architecture-synthesis.md);
they are named there and not yet defined in the north star, so this file
does not cite their ids). Which of the forms and records those invariants
name the oracle runs is listed under "What is compared";
what it does not do yet is under "Known gaps".

Status: Proposed, in the sense of [the docs rules](../../docs/rules/docs.md):
everything stated here was chosen by an agent and holds until an accepted
ADR changes it. The oracle is in the protected set named in
[change-control](../../docs/policy/change-control.md): a change to it is
its own change and is reviewed by quorum.

## What it does

The oracle makes two worktrees of the same commit, each in its own
repository:

- the **reference** twin, always a plain stock checkout made by stock git;
- the **subject** twin, made by the provider under test.

It then applies one operation at a time to both twins, by relative path, and
after each step compares what stock git and plain system calls report in
each. The first difference stops the run. The oracle prints the seed, the
step, the operation and a diff of the first differing observation, names
the other observations that differ as well, writes a replay file, shrinks
the operation list to a short one that still diverges, and writes that too.

Operations come from a seeded generator. The generator only ever looks at
the reference twin. If it looked at the subject, a defect in the subject
could steer the run away from the operations that expose it.

Anything with git semantics is done by the stock `git` binary. The oracle
never reimplements git behaviour: it compares git with git.

## Quick start

```sh
export CARGO_TARGET_DIR=/tmp/hyperrepo-target-host
cargo build -p hr-oracle
B=$CARGO_TARGET_DIR/debug/hr-oracle

# A deterministic repository to test against.
$B fixture /tmp/fx --seed 1 --files 60 --commits 8

# Plain against plain: must always exit 0.
$B run --source /tmp/fx --commit main --seed 1 --steps 300 --progress 50

# A deliberately broken subject: exits 1 and writes two replay files.
$B run --source /tmp/fx --commit main --seed 1 --steps 300 \
    --subject faulty:stale-content --report-dir /tmp/reports

$B replay /tmp/reports/seed-1.replay.json
$B shrink /tmp/reports/seed-1.replay.json

# Look at the diverged twins yourself.
$B replay /tmp/reports/seed-1.shrunk.json --keep-twins --workdir /tmp/kept
```

## Commands

| Command | Purpose |
| --- | --- |
| `run --source <repo> [--commit <rev>] [--seed N] [--steps K] [--subject S]` | Generate K operations from the seed and apply them. |
| `replay <file>` | Apply the operations of a replay file to fresh twins. |
| `shrink <file> [--out FILE]` | Delta-debug a replay file to a shorter one that still diverges. |
| `fixture <dir> [--seed N] [--files F] [--commits C]` | Generate the synthetic repository. |

Options of `run`. All of them except `--seed`, `--steps`, `--ops-profile`,
`--report-dir`, `--record` and `--shrink-runs` also work for `replay` and
`shrink`, where they override what the file recorded; `shrink` takes
`--shrink-runs` as well.

| Option | Meaning | Default |
| --- | --- | --- |
| `--subject plain` | Subject is a stock checkout. | yes |
| `--subject command:<file.toml>` | Subject made by external commands, see below. | |
| `--subject command --subject-create CMD --subject-remove CMD [--subject-settle CMD] [--subject-env KEY=VALUE]... [--subject-event NAME=CMD]...` | The same, inline. | |
| `--subject faulty:<name>` | A broken subject, for self-tests only. | |
| `--workdir D` | Where the twins live. Must not hold an earlier run. | a fresh temp dir |
| `--observe-every N` | Compare full observations every N steps. | 1 |
| `--content full\|cold` | Which files an observation reads in full, see "Content policy". | full |
| `--index-stat every\|initial\|never` | When the `index-stat` record is compared: at every observation, before the first operation only, or not at all. See "Subjects that run a monitor". | every |
| `--no-settle` | Do not call the provider's settle hook. | hook is called |
| `--exclude-root P` | Leave path P out of the manifest and out of the untracked and ignored entries of status. Repeatable. | none |
| `--ignore-ref-prefix P` | Leave refs whose name starts with P out of the refs record. Repeatable. | none |
| `--keep-twins` | On a divergence leave both twins in the work directory and print their paths. Nothing is shrunk then. | twins are removed |
| `--progress N` | Print `step S of K` to stderr every N steps. | off |
| `--stats` | After the text report, print how often each operation kind was applied, how often it failed, the most frequent reason, and how history operations ended. | off |
| `--trace2` | Capture the subject's trace2 counters per step. | off |
| `--git PROGRAM` | The git program both twins run. The environment variable `HR_ORACLE_GIT` does the same. | `git` from `PATH` |
| `--commit <rev>` | Branch name or commit id both twins start at. | the source's HEAD |
| `--seed N`, `--steps K` | Generator seed and number of operations. | 0, 200 |
| `--ops-profile files\|git\|all` | Which operation families to draw from. | all |
| `--shrink-runs N` | Shrink budget in twin pairs created. 0 disables. | 200 |
| `--report-dir D` | Where replay files go. | the work directory |
| `--record FILE` | Write the run's operations as a replay file even when it passes. | off |
| `--json` | Print one JSON document instead of text. | off |

Exit codes: 0 no divergence, 1 divergence, 2 usage or environment error.

With `--json`, stdout is a single object: `status`, `subject`, `seed`,
`profile`, `steps_run`, `full_observations`, `outcome_comparisons`,
`divergence` (`step`, `op`, `record`, `detail`, `also`), `replay_file`,
`shrunk_file`, `shrunk`, `kept_twins`, `coverage` (`kinds`: per operation
kind, times applied, times it failed in the reference, and the reasons;
`outcomes`: how history operations ended, for example `merge:conflict`),
and `trace2_total` and `trace2_steps` when captured. Progress goes to
stderr.

`full_observations` and `outcome_comparisons` are two numbers on purpose.
The outcome of every operation is compared; a full observation happens
every `--observe-every` steps and at the last step. A run of 20 steps at
`--observe-every 10` reports 3 and 20.

On a divergence with no `--workdir` and no `--report-dir`, the temporary
work directory is kept, because the replay files are in it. Their paths are
printed.

## How to plug in a provider

A provider decides how the subject worktree comes to exist and how it is
torn down. The oracle does everything else: it applies the operations and
runs every git command itself, with the same hermetic environment in both
twins.

### The contract

After `create`, the path in `HR_ORACLE_WORKTREE` must be the top level of a
git worktree whose state equals what the plain provider produces:

```sh
git init -q "$HR_ORACLE_WORKTREE"
cd "$HR_ORACLE_WORKTREE"
git fetch -q --update-head-ok "$HR_ORACLE_SOURCE" \
    '+refs/heads/*:refs/heads/*' '+refs/tags/*:refs/tags/*'
git checkout -q "$HR_ORACLE_COMMIT" --
```

That is: every branch and tag of the source as a local ref, no remote, no
other ref of any kind, HEAD at the commit (on the branch if a branch name
was given), a clean index whose stat data matches the files, and a clean
working tree. The first comparison happens before any operation, so a
provider that misses the contract is reported at step 0.

Points that are easy to miss:

- **Pseudo refs count.** `ORIG_HEAD`, `FETCH_HEAD` and the like are in the
  refs record. `git worktree add` leaves `ORIG_HEAD` behind; a provider
  built on it has to delete that (`git update-ref -d ORIG_HEAD`).
- **Refs of the provider's own** have to be named with
  `--ignore-ref-prefix`, or they are a divergence.
- **The git directory may live anywhere**, as it does for a linked worktree
  or `git init --separate-git-dir`. The oracle asks git where it is and
  normalizes the paths git prints (see
  "Pins and normalizations"). Both layouts are
  self-tested with stock git.
- **Link counts count.** A file that is a hard link to something outside
  the worktree has a link count a plain checkout does not have, and a write
  in place would change the other file.
- **A subject that runs an fsmonitor** diverges in `index-stat` at the
  first `git mv` unless the run passes `--index-stat initial`. That option
  is for rig runs; a gate run does not pass it
  ([ADR 0040](../../docs/adr/0040-differential-oracle-gates-every-merge.md)).
  See "Subjects that run a monitor".
- **Provider state inside the working tree** has to be hidden from git
  through the repository's `info/exclude` and named with `--exclude-root`.
  The oracle then skips it in the manifest and drops its untracked and
  ignored entries from the status records. It cannot hide the state from
  git commands that are operations: `git status` as an operation prints
  what git sees, and `git clean -fdx` removes ignored paths, the
  provider's included. A provider whose state does not survive that is
  better off keeping it outside the working tree.

### The command provider

A TOML file with shell snippets, each run by `sh -c`. The `hr` commands
below are an illustration; `hr` does not exist yet.

```toml
create = '''
hr create --from "$HR_ORACLE_SOURCE" --rev "$HR_ORACLE_COMMIT" "$HR_ORACLE_WORKTREE"
'''
remove = 'hr remove --force "$HR_ORACLE_WORKTREE"'
# Optional. Runs in the worktree before every observation of the subject.
settle = 'hr sync "$HR_ORACLE_WORKTREE"'

# Optional. Added to the snippets' environment and to every git command the
# oracle runs in the subject twin. This is how hyperrepo's own keys get in.
# ${HR_ORACLE_SOURCE}, ${HR_ORACLE_COMMIT}, ${HR_ORACLE_WORKTREE} and
# ${HR_ORACLE_SCRATCH} are replaced by the run's values.
[env]
HR_LOG = "warn"
HR_CTL_SOCKET = "${HR_ORACLE_SCRATCH}/ctl.sock"

# Optional. Named events the generator may run on the subject between
# operations. They run in the worktree, on the subject only.
[events]
remount = 'hr remount "$HR_ORACLE_WORKTREE"'
agent-kill = 'hr agent restart --kill'
```

The snippets get the hermetic git environment (see below) plus:

| Variable | Value |
| --- | --- |
| `HR_ORACLE_SOURCE` | Absolute path of the source repository. |
| `HR_ORACLE_COMMIT` | The revision to check out. |
| `HR_ORACLE_WORKTREE` | Where the worktree must appear. Does not exist yet. |
| `HR_ORACLE_SCRATCH` | A private directory for the provider's files. |

`create` and `remove` run in the scratch directory, `settle` and events in
the worktree. A snippet that exits non-zero is an environment error (exit
2), not a divergence. `remove` runs on every exit path the oracle controls,
including errors and a failed `create`, so it must tolerate a worktree that
is half made. It does not run if the oracle process is killed. When
`remove` itself fails, the oracle reports that (exit 2) and leaves the
subject's directory alone, in a temporary work directory too: something of
the provider may still be mounted there, and removing the tree would delete
through it.

The caller's environment does not reach the snippets: apart from `PATH`,
anything a provider needs (a socket path, a config location) has to be named
in `[env]`.

Subject-specific git configuration belongs in the subject repository's own
config, set by `create`. Repository config overrides the pinned global
config, so a provider can, for example, turn on `core.fsmonitor` for its
twin only.

**Settle.** The hook is a convenience, not part of correctness. Git
operations between observations run on whatever state the last operation
left, settled or not, so a provider that is only right after `settle` is
defective. `--no-settle` runs without the hook to prove a provider does not
lean on it.

**Events.** An event is an operation (`subject_event`) like any other: it is
recorded in replay files and shrunk with the rest. The reference twin does
nothing for it, and afterwards the twins must still be equal. An event
that fails is an environment error. This is the extension point for the
remounts, agent kills and cache drops the architecture names for the
oracle; adding one needs a line in the provider spec, not a change here.

### In Rust

`provider::Provider` is the trait behind all of this: `create`, `settle`,
`remove`, `env`, `events` and `event`. It has no hook into how operations
are applied. The faults of the faulty providers that tamper with operations
live in a private injector the twin consults; a real provider cannot reach
it.

### Faulty providers

`faulty:<name>` subjects are stock checkouts with exactly one injected
defect each. They exist to prove the oracle catches that class of defect.

| Name | Defect | Caught by |
| --- | --- | --- |
| `drop-write` | The first content write is acknowledged and dropped. | manifest or status |
| `lose-exec` | `chmod +x` is acknowledged, the bit never appears. | status, or manifest for an untracked file |
| `stale-content` | After an overwrite one path keeps its old content, with a fresh mtime. | status, or manifest for an untracked file |
| `blind-fsmonitor` | `core.fsmonitor` is a hook that always answers "nothing changed". | `index-stat` and every status form |
| `stale-untracked-cache` | The hook is honest about tracked paths and never names a directory, with the untracked cache on. | `status-default` or `status-config-all`; with git operations in the mix, run it with `--index-stat initial` |
| `skipped-path` | The checkout left one tracked file out and marked it skip-worktree. | `ls-files-stage` and manifest, at step 0 |
| `minimal-stat` | `core.checkStat=minimal`, `core.trustctime=false`, base files dated in the past. A change that only ctime gives away looks clean. | `index-stat`, and every status form for a same-size rewrite that restores mtime |
| `wrong-content` | One tracked file holds other bytes of the right size, with stat data git accepts. | manifest only: at step 0, or under `--content cold` when the file is touched or at the last step |

## Operations

Every operation is data (`ops::Op`), serialized as JSON in replay files.
Paths are relative to the worktree root.

**The path fence.** A replay file is data from outside, so a path must not
be able to leave the worktree. A path that is absolute, contains `.` or
`..`, or whose first component is `.git` in any letter case is rejected.
So is a path that gets out through a symlink: every symlink in the parent
chain is followed, and the path is refused when that leads above the root,
to an absolute target or into `.git`. A symlink that stays inside the tree
is followed, so an operation can go through the symlinked directories a
repository commits. The last component is never followed: operations act
on the name. Symlink targets an operation creates must be relative and must
not climb above the root. A refused operation fails the same way in both
twins, which is not a divergence.

File operations, applied with plain system calls: `create`, `write_text`
(literal text, used for `.gitignore` and `.gitattributes` edits),
`overwrite`, `append`, `truncate`, `rewrite_same_size` (optionally
restoring the previous mtime), `copy_preserve` (what `cp -p` does: content,
executable bit and mtime of another file, onto a new path or over an
existing file in place), `delete`, `rename_file`, `rename_over` (onto an
existing file or symlink), `rename_dir` (to a new name or onto an empty
directory), `mkdir`, `rmdir`, `chmod`, `symlink`, `retarget_symlink`,
`replace_with_symlink` and `replace_with_file` (a file becomes a symlink
at the same path and back, which git reports as a type change),
`file_to_dir`, `dir_to_file`, `hard_link`, `mmap_write` (through
`MAP_SHARED`, then `msync`), `handle_open` / `handle_write` /
`handle_close` (a write through a handle opened before earlier
observations; `handle_open` alone is an open for write without a change),
`touch`. `subject_event` runs a provider event.

Git operations, run with the stock binary: `status`, `add <path>`,
`add -A`, `add -u`, `rm` (with `--cached`, `-f`, and `-r` for a
directory), `mv` (a file or a directory), `commit`, `commit -a`,
`commit --amend`, `commit --allow-empty`, `checkout -b`, `switch`,
`checkout <commit or tag>`, `checkout -- <path>`, `restore --staged`,
`reset --soft/--mixed/--hard`, `stash push` (with and without `-u`),
`stash pop`, `stash apply`, `stash drop`, `clean -fd`, `clean -fdx`,
`merge` and `merge --abort`, `rebase` with `--continue`, `--abort` and
`--skip`, `cherry-pick` and `revert` with `--continue`, `--abort` and
`--skip`, `tag` (lightweight and annotated), `write-tree`,
`update-index --refresh`.

Two things an operation does besides what its name says, in both twins
alike. Both are explained under
"Stock-git nondeterminism":

- A file operation that changes an existing inode first waits until the
  clock has left the second of that inode's newest timestamp. A git
  operation waits the same way for inodes the run gave a second name, and
  `git mv` for the file it moves.
- `rewrite_same_size` with the mtime restored, and `copy_preserve` or
  `rename_over` between two files of equal size and mtime, first run
  `git update-index --force-write-index`.

### The generator

The generator draws from a weighted table. Each recipe first checks that it
applies to the reference twin's current state (there is something staged to
commit, a stash to pop, an empty directory to remove, and so on) and picks
its targets from that state. Now and then a file operation goes through a
symlinked directory, and a rename moves a symlink or lands on one.

While a merge, rebase, cherry-pick or revert is unfinished, the weights
shift towards resolving conflicts and concluding, with some weight left for
aborting, skipping and unrelated operations; operations that git refuses in
that state (starting another merge-like operation, switching branches,
amending) are not drawn. The steering follows what git accepts:

- A rebase with everything resolved but unstaged changes left is not
  continued, because git refuses; the changes are staged or discarded
  first.
- A cherry-pick or revert whose resolution left nothing staged is skipped
  or concluded with an empty commit, because `--continue` is refused.
- Unmerged paths with nothing in progress (a stash that did not apply
  cleanly) are resolved, because almost every other git command refuses.
- Merges and rebases mostly pick a branch that has commits HEAD lacks.
  The generator asks the reference twin for that
  (`git branch --no-merged`).

On a tree without local changes, history operations get more weight,
because on a dirty tree they mostly refuse to start. Whether a merge
fast-forwards, makes a merge commit or conflicts is not chosen: it follows
from the branches, and the `outcomes` counters report which happened.

Two sequences are generated in one piece, with nothing drawn in between:

- **The untracked probe** from the architecture's description of the
  oracle: create an untracked file (in a directory git has a cached listing
  of, or in a new one), `git status`, delete the file, sometimes
  `git update-index --refresh` (a command other than status that consumes
  the fsmonitor answer and writes the index), `git status`.
- **The conflicting revert**: rewrite one tracked file and commit, twice,
  then revert the first of the two commits. Random edits almost never give
  a revert that conflicts; this does every time.

Events a subject declares are drawn with a small weight in the `git` and
`all` profiles.

The generator never rewrites the root `.gitattributes`, never removes or
renames a `.gitattributes` or `.gitignore`, and writes only attribute lines
that do not change how content is converted (see item 9 of the
nondeterminism list).

In a replay or a shrunk sequence an operation may no longer apply, for
example because the operation that created its target was removed. It then
fails the same way in both twins, which is not a divergence.

## What is compared

After every step, the result of the operation itself:

| Record | Content |
| --- | --- |
| `operation` | For a git operation: exit code, stdout and stderr. For a file operation: success, or the error number of the system call with its portable kind. |

After every observed step (`--observe-every`), in this order:

| Record | Source |
| --- | --- |
| `index-stat` | `git diff-files --raw -z --no-abbrev`: the entries whose stat data in the index differs from the file, without refreshing. Compared when `--index-stat` says so. |
| `status-default` | `git status --porcelain=v2 -z`, the default untracked mode |
| `status-config-all` | `git -c status.showUntrackedFiles=all status --porcelain=v2 -z` |
| `status` | `git status --porcelain=v2 -z --untracked-files=all` |
| `status-ignored` | the same with `--ignored` |
| `diff` | `git diff --raw -z --no-abbrev` |
| `diff-cached` | `git diff --cached --raw -z --no-abbrev` |
| `ls-files-stage` | `git ls-files -s -v -z`: mode, object id, stage, and a tag that shows the assume-unchanged and skip-worktree bits |
| `refs` | `git for-each-ref --include-root-refs --format='%(refname) %(objectname) %(objecttype) %(symref)'`: HEAD symbolic and resolved, every branch, tag and other ref, `refs/stash`, and pseudo refs such as `ORIG_HEAD` and `AUTO_MERGE` |
| `ls-files-unmerged` | the entries of `ls-files-stage` with a conflict stage, without the tag: what `git ls-files -u -z` prints |
| `write-tree` | `git write-tree`, skipped while the index has unmerged entries |
| `stash` | `git stash list --format='%gd %H %gs'`, asked only when `refs/stash` exists |
| `in-progress` | `MERGE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `BISECT_LOG` with their content; `rebase-merge`, `rebase-apply`, `sequencer` with the rebase position |
| `manifest` | every path in the working tree except the root `.git` entry and excluded roots: type, executable bit, size, link count, SHA-256 of the content, symlink target, and the groups of paths that share an inode |

For every git command the exit code and stderr are compared as well as the
output. The manifest is read with `lstat`, `readlink` and `read`, not
through git, so it does not depend on git being right. Twins are also
compared as manifest values, and the rendering is unambiguous: a path or
link target is one token in which the space, `%` and every byte outside
printable ASCII are written `%XX`; fifo, socket and device nodes are named
as what they are; a directory or file that cannot be read is recorded as
unreadable with the error, not as an empty directory.

**An observation command that fails in the reference twin is an
environment error (exit 2), not a result.** Two equal failures would
compare equal and say nothing. For the same reason the oracle refuses a git
older than 2.45, the release that added `for-each-ref --include-root-refs`
[M: from the git release notes as remembered, not checked against a git
that old; the self-test uses a wrapper that rejects the option].

### The order of the queries

Looking can change what is looked at: `git status` refreshes the index and
rewrites it, with a new untracked cache and a new fsmonitor token. So an
observation has three phases.

1. **Before anything is refreshed**, without any lock: `index-stat` and
   three of the four status forms, side by side. They see the index exactly
   as the last operation left it. A subject whose index stat data does not
   match its files is seen here, before a status repairs it. A stale
   untracked cache is seen by the form whose mode the cache was written in:
   `status-default`, or `status-config-all` (and `status`) after a status
   in "all" mode rewrote it.
2. **The fourth status form, alone and with locks on**, exactly as a user
   would run it. Which form this is rotates with the step number, because
   the form that rewrites the index decides what the untracked cache and
   the fsmonitor token hold afterwards; a subject must cope with each. The
   rotation is a function of the step, so a replay repeats it.
3. **Everything else**, read-only with `GIT_OPTIONAL_LOCKS=0`, side by
   side, together with the manifest walk; `write-tree` and the stash list
   last.

Two things keep the number of git processes down, because process creation
dominates the run time (about 10 ms of CPU per git process on the macOS
host [measured: `hr-oracle run --steps 100 --ops-profile files`,
2026-11-18]):

- `ls-files -u` is derived from `ls-files -s` instead of asked for. Both
  print the same index entries; `-u` is the subset with a non-zero stage.
- HEAD, branches, tags and pseudo refs come from one `for-each-ref`.

### Subjects that run a monitor

The `index-stat` record compares, at every observation, which index entries
have stat data that differs from the file, before anything refreshes the
index. Stock git with `core.fsmonitor` on differs there from stock git
without, whatever the monitor: git does not re-read the stat data of an
entry the monitor has not named, so after `git mv` the moved entry keeps
the ctime it had before the rename, and `git diff-files` lists it until the
next command that refreshes the index. A git without monitor refreshes the
entry at once and lists nothing [measured: `git mv a b; git diff-files`
with a hook that names exactly the tracked paths whose stat data changed,
against the same without hook; git 2.53.0, 2026-11-19]. Every status form
and every other record agree.

The oracle reports that difference: it is a git result that differs from a
plain checkout. For a subject that is meant to run a monitor, which
hyperrepo is, `--index-stat initial` compares the unrefreshed index before
the first operation only. That still catches an index that was provisioned
with stat data that does not match the files, which is what the record is
for. The choice is explicit and recorded in the replay file. Whether the
difference itself is acceptable is not for the oracle to decide; it is
listed under "Known gaps".

Self-tested with stock git and such a hook: reported at the first `git mv`
with the default, and no divergence over generated mixed operations with
`--index-stat initial`.

### Content policy

Reading a file makes a lazy subject fetch it. With the default policy,
`full`, every observation reads every file, the one before the first
operation included, so no operation ever meets a file that nobody has read.

`--content cold` is for subjects where data arrives on first read. Until
the last step an observation reads only files at paths a file operation
named (or below a directory one named); for every other file it compares
type, executable bit, size and link count. The last observation of the run
reads everything. So an operation can meet a file nobody has read, and a
file with wrong content is still found: when an operation that changes part
of it names it, or at the end (self-test with `faulty:wrong-content`).
Files that git operations write are read at the end, not before. An
operation that replaces a file whole erases the evidence that its old
content was wrong; nothing observable depended on it.

## Pins and normalizations

Both twins get the same emptied environment and the same pinned global git
config. A pin removes an input other than the operation list. A
normalization rewrites output that must differ between twins. There are
two, and the second only acts when the caller asks for it.

### The normalizations

| What | Why |
| --- | --- |
| In the stdout and stderr of git operations and the stderr of observation commands, the absolute path of the twin's git directory (and, in a linked worktree, of its common directory) becomes `.git`, then the absolute path of its worktree becomes `<WT>`. | The twins live at different paths by construction. Stock git prints a path inside the git directory relative to the worktree (`.git/rebase-merge`) when the git directory is the plain `<worktree>/.git` and absolute when it is anywhere else; both forms have to come out the same. |
| With `--exclude-root`, untracked (`?`) and ignored (`!`) entries at or below an excluded root are dropped from the four status records, in both twins. With `--ignore-ref-prefix`, matching lines are dropped from the refs record. | State and refs a provider declares as its own have no counterpart in a plain checkout. Entries of tracked paths are never dropped. |

Nothing else is rewritten. Observation output (status, diff, ls-files and
so on) is otherwise compared byte for byte.

### Environment

| Variable | Value | Why |
| --- | --- | --- |
| everything | cleared | No leak from the caller: `GIT_DIR`, `GIT_INDEX_FILE`, credentials, locale. |
| `PATH` | inherited | git must be found and needs `sh` and its helpers. git is resolved once to an absolute path, so both twins run the same binary. |
| `HOME`, `XDG_CONFIG_HOME` | an empty directory in the work directory | No user config, no user hooks, no credential helpers. |
| `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_SYSTEM=/dev/null`, `GIT_ATTR_NOSYSTEM=1` | | No system config or attributes. |
| `GIT_CONFIG_GLOBAL` | the pinned file below | The only config besides each repository's own. |
| `GIT_CEILING_DIRECTORIES` | the work directory | If a provider fails to deliver a worktree, git must fail there, not walk up into whatever repository contains the work directory. |
| `GIT_AUTHOR_*`, `GIT_COMMITTER_*` name and email | fixed | Identical commit ids in both twins. |
| `GIT_AUTHOR_DATE`, `GIT_COMMITTER_DATE` | `@(1750000000 + step) +0000` | Identical commit, tag and stash ids in both twins and across replays; distinct commits at distinct steps. The fixture dates its commits from 1700000000, a minute apart, so a run's commits are newer than their fixture parents. With another source nothing guarantees that order. |
| `GIT_EDITOR=true`, `GIT_SEQUENCE_EDITOR=true`, `GIT_PAGER=cat`, `GIT_TERMINAL_PROMPT=0` | | No command may wait for a human. |
| `GIT_PROGRESS_DELAY` | `1000000` | Git prints progress such as "Updating files: 42%" to stderr once a command has run for this many seconds, terminal or not. Whether and with which percentages depends on machine load. A delay no run reaches turns it off. |
| `LC_ALL=C`, `LANG=C`, `TZ=UTC` | | Messages and dates do not depend on the host. |

The library reads no environment variable of its own. `HR_ORACLE_GIT` is
read by the command line and handed down as a parameter.

### Global git config

| Key | Value | Why |
| --- | --- | --- |
| `user.name`, `user.email` | fixed | As the environment variables. |
| `init.defaultBranch` | `main` | Not the host's default. |
| `init.templateDir` | an empty directory | No sample hooks, no `info/exclude`. |
| `core.autocrlf` | `false` | No line-ending conversion from a host default. |
| `core.fsmonitor` | `false` | No daemon in the reference. A subject may override it in its repository config. |
| `core.untrackedCache` | `false` | The reference always walks. A subject may override it. |
| `core.abbrev` | `12` | Automatic abbreviation length depends on how many objects are packed, which depends on the object store layout. Short ids appear in stdout and in stash and conflict labels. |
| `core.editor`, `sequence.editor` | `true` | As `GIT_EDITOR`. |
| `core.pager` | `cat` | As `GIT_PAGER`. |
| `gc.auto` | `0` | No background repack in the middle of a run. |
| `maintenance.auto` | `false` | The same. |
| `commit.gpgSign`, `tag.gpgSign` | `false` | No signing key needed. |
| `advice.statusUoption` | `false` | The hint appears only when enumerating untracked files took more than 2 seconds: a timing-dependent line in `git status` output. |
| `advice.resetNoRefresh` | `false` | The same for `git reset` when refreshing the index took more than 2 seconds. |
| `advice.statusAheadBehind` | `false` | The same for a slow ahead/behind computation. The twins have no upstreams today; pinned so that it stays true. |
| `color.ui` | `false` | Plain output. |
| `rerere.enabled` | `false` | No recorded resolutions carried between conflicts. |

## Stock-git nondeterminism removed at the root

The self-test "plain against plain" has to be green every time, a replay
has to show the same in the reference twin every time, and a stock checkout
made a second later than the reference has to pass. These are the places
where stock git, or the file system under it, could make the answer follow
the clock, and what was done about each.

1. **Whole-second timestamps.** Stock git records mtime and ctime in the
   index and compares them in whole seconds in default builds. Whether an
   index entry still matches its file after a change therefore depends on
   whether the change landed in the second git recorded, unless size, mode
   or inode changed too. Git acts on a mismatch without reading content:
   `git diff-files` (the `index-stat` record) lists the path, `git reset
   --hard` and `git checkout -- <path>` replace the inode (visible through
   a handle opened earlier and through hard links), `git reset --merge`,
   behind every `--abort`, refuses. Two plain twins, or two runs of one
   replay, could differ by the clock alone [measured: after `sleep 1.2;
   chmod +x a; chmod -x a`, `git diff-files` lists `a` and `git reset
   --hard` gives it a new inode; without the sleep neither happens; git
   2.53.0 on APFS, review of 2026-11-18].

   The rule that removes it: **every file operation that changes an inode
   which stays visible afterwards first waits until the clock has left the
   second of that inode's newest timestamp.** That covers content, mode,
   name and link count (`overwrite`, `append`, `truncate`, the writes
   through mappings and handles, `chmod`, `touch`, renames of files and
   symlinks, a hard link, the removal of one name of a file that has
   another, by `delete`, `rename_over`, `file_to_dir` or `dir_to_file`),
   and a name that gets a new inode behind it (`retarget_symlink`, the
   `replace_with_` operations, `dir_to_file`). The timestamps of every
   inode then grow by at least a second with each change, so an index entry
   matches exactly when nothing changed the inode since git recorded it: a
   function of the operation list, not of the clock. Sequences that end
   where they started (chmod +x then chmod -x, rename away and back, link
   then unlink) are covered because each step waits. The wait is at most a
   second, plus a margin for file systems that stamp from a coarse clock,
   and is paid only when one inode is changed twice within a second.

   An earlier version of this rule made only operations wait that change
   timestamps and nothing else. It missed the round trips, and with
   `--observe-every` above 1 a replay gave different reference observations
   by the clock [measured: 2 different final digests over 14 runs of one
   5-operation replay; 3 of 6 runs of a stock checkout made a second later
   reported as diverging; review of 2026-11-18]. Both demonstrations are
   now regression tests.
2. **Inodes with a second name, changed by git.** When git removes or
   replaces one name of a file that has another name (git rewrites a file
   by unlinking it), the ctime of the inode changes, and with it the stat
   data of the other name, which git does not record [measured: `ln c d;
   git add d; git commit; sleep 2; git rm --cached d; rm d` leaves `c`
   listed by `git diff-files`; git 2.53.0, 2026-11-19]. Fix: each twin
   remembers the paths its `hard_link` operations linked, follows them
   through its own renames, and before every git operation waits until the
   clock has left the second of the newest change to any of those inodes
   that still has two names.

   `git mv` of a file is the other case: the rename changes the ctime of
   the inode. A git without monitor records the new stat data, a git with
   a monitor keeps the old (see "Subjects that run a monitor"), so whether
   the moved entry is stale afterwards followed the second the command ran
   in [measured: the self-test of a stock subject with a monitor reported
   the stale entry on the macOS host and passed in the Linux VM, where the
   rename landed in the second of the checkout; 2026-11-19]. Fix: before
   `git mv` of a file the twin waits out the second of that file's newest
   timestamp, as it does before a rename of its own.
3. **Git's racy window, for subjects that trust less than ctime.** Git
   verifies an entry by content when the entry's mtime is not older than
   the index file. A change that keeps size and mtime is then seen through
   content even by a git told to trust nothing else
   (`core.checkStat=minimal`, `core.trustctime=false`), and missed by that
   git as soon as the index is a second newer. The oracle's verdict on such
   a subject followed the second of the last index write [measured: one
   operation list passed 3 of 3 and the same list with an unrelated touch
   before its `git status` diverged 3 of 3, on APFS and ext4; review of
   2026-11-18]. Fix: before the operations whose visibility can hang on
   this alone (`rewrite_same_size` with the mtime restored; `copy_preserve`
   and `rename_over` between two files of equal size and mtime), each twin
   waits out the second of the file's mtime and has stock git write the
   index (`git update-index --force-write-index`), so that no entry is
   racy when the operation runs. The defect is then reported every time.
   The stock reference is unaffected: it sees these changes through ctime.
4. **Automatic abbreviation.** See `core.abbrev` above.
5. **Background maintenance.** See `gc.auto` and `maintenance.auto`.
6. **Timing-dependent advice.** See `advice.statusUoption`,
   `advice.resetNoRefresh` and `advice.statusAheadBehind`.
7. **Delayed progress output.** `git revert --abort` runs
   `git reset --merge`, which prints "Updating files: NN%" to stderr when
   it has run for more than a second, even into a pipe. Under load one
   twin crossed the second and the other did not, or both did with
   different percentages [measured: 1 divergence in 149 replays of a
   15-operation sequence under parallel load, plain against plain,
   2026-11-18]. Fix: `GIT_PROGRESS_DELAY` above.
8. **Mapped writes on file systems that do not update mtime.** If a write
   through `MAP_SHARED` does not move mtime, git's answer depends on
   whether the entry sits in its racy window, which is timing. The oracle
   probes the work directory's file system once per run and refuses to run
   there (exit 2) if a mapped write leaves mtime unchanged. APFS, ext4
   and tmpfs on Linux 7.0 pass the probe [measured: unit test
   `the_test_file_system_is_fit_for_a_reference_twin`, 2026-11-18].
9. **Attribute changes that alter content conversion.** After a
   `.gitattributes` change that makes git convert a path differently
   (`text`, `eol`, `binary`, a filter), git only notices that the path
   now differs from the index when it happens to re-read it, which again
   depends on the racy window. This is reasoned from git's behaviour, not
   observed in a run. The generator stays clear of it: it writes only
   attribute lines without an effect on conversion (`merge=`, `diff`),
   only into nested directories, and never removes, renames or rewrites
   the attribute files a repository commits.
10. **Racy git itself.** Not a source of differing answers under default
    stat settings: an entry whose mtime is not older than the index is
    verified by content, and with item 1 every other change moves a
    timestamp into a later second. No sleeps were added for it.
11. **Asymmetric treatment.** The generator needs the reference twin's
    state after every step. When full observations are sparse
    (`--observe-every`), it probes the reference with one status, the
    index listing and the refs, all with `GIT_OPTIONAL_LOCKS=0`, so the
    probe cannot change the reference's index. The read-only commands it
    runs on the reference only are `git rev-list --max-count=16 HEAD` and
    `git branch --no-merged HEAD`, when a ref moved. The same operations
    are generated at every cadence (self-test).

What the waits cost: nothing on a loaded machine, where a step takes longer
than a second anyway, and up to a second per step where the same file is
changed twice in quick succession.

## Replay and shrink

A replay file is JSON: source, commit, subject (in full, so a command
provider's snippets and events travel with the file), the observation
cadence, the content policy, when the index stat state was compared,
whether the settle hook ran, excluded roots
and ignored ref prefixes, the operations and the divergence seen when it
was written. `replay` applies the operations to fresh twins. `--source`,
`--commit` and `--subject` override the recorded values, which is how a
recorded failure is re-run against a fixed subject or against `plain`.
The current format is 2; format 1 files still load.

`shrink` runs delta debugging (ddmin over complements). It first tries the
empty sequence and the last operation alone, then removes chunks of
operations and keeps a removal whenever fresh twins still diverge. A
candidate counts as failing on any divergence, because every difference
between twins that received the same operations is a defect in the subject.
After each success the sequence is cut at its diverging step. While
shrinking, every step is observed, so a candidate stops at its first
difference; if the divergence only shows at the recorded cadence, that
cadence is kept. The budget
(`--shrink-runs`) bounds the number of twin pairs created; when it runs out
the result is still a diverging sequence, flagged as possibly not minimal.

## Trace2 counters

`--trace2` sets `GIT_TRACE2_EVENT` for the subject's git processes and
reduces the event stream after each step to `trace2::Trace2Summary`: one
entry per git command with its command line, the git processes and child
processes it started, region entries by `category/label`, and the sums of
a named list of counters by `category/key`. Integers that are identifiers
(the index version) are not summed. Each step reports the operation and
the observation separately, so a budget can be put on one command: "the
`lstat` calls of a `git status`" is `summary.of("status")` and the counter
`index/refresh/sum_lstat`.

Typed accessors name the counts the cost invariants care about:
`refresh_passes`, `refresh_lstats`, `refresh_content_scans`,
`fsmonitor_queries` (the `fsm_hook/query` and `fsm_client/query` regions),
`fsmonitor_applied`, `directory_walks`, `index_writes`. Every accessor is
unit-tested against an event stream recorded from git 2.53.0
(`tests/data/trace2-git-2.53.jsonl`), so that none can silently read a name
git does not emit.

**The counts are not a function of the operation list.** Stock git reads
content, and rewrites the index, for as long as an entry is not older than
the index file, so the number of content reads and index writes of one
replay depends on where second boundaries fall [measured: index writes 6 to
9 and content scans 2 or 3 over 9 runs of one 3-operation replay, 29 git
processes each time; review of 2026-11-18]. Only the number of git
processes is the same in every run. A budget on any other counter has to
be an upper bound with room for that effect. Closing the racy window
before every counted command would make them exact, at the price of a
second per step; that mode does not exist.

This is capture only: no budget consumes the counters yet. The invariant
"git reads no content of an unchanged file" in the architecture synthesis
is the first intended consumer.

## Self-tests

`cargo test -p hr-oracle` runs:

- unit tests of every module;
- `tests/plain.rs`: plain against plain for four seeds of 250 mixed steps,
  one run of file operations only and one of git operations only, all
  required to pass; the mixed runs together must apply each operation kind
  successfully a minimum number of times and see history operations end
  in each way a minimum number of times; a hand-written sequence that
  concludes every history operation in every way (continue, skip, abort,
  empty commit, amend); replay determinism (a recording replayed twice
  gives the same digest at every step); generation determinism, across
  runs and across cadences; the cold policy and `--no-settle`; the command
  provider through a TOML file with its settle hook, events, environment
  expansion and remove command; stock subjects whose git directory is
  elsewhere (`--separate-git-dir` and a linked worktree); stock git with a
  correct fsmonitor hook; excluded roots end to end; trace2 capture, with and without an fsmonitor hook;
- `tests/soundness.rs`: subjects that differ from a plain checkout in one
  way each, with the difference first proven by stock git or plain system
  calls, all required to be reported: extra empty directory, retargeted
  symlink, changes inside an ignored directory, stale stash, wrong refs and
  pseudo refs, a stat-dirty index, index entry flags, a stale untracked
  cache (two hooks), a hard link to a file outside the worktree;
- `tests/determinism.rs`: one replay started at eight points of the second,
  sparse and dense; a stock checkout made a second later than the
  reference; `git mv` leaving the second of the file it moves; the `minimal-stat` verdict on two operation lists that differ
  only in when the index was written; what trace2 counts are stable; what
  a failed run, a failed provider teardown and a replay with escaping paths
  leave behind;
- `tests/faulty.rs`: each faulty provider must be detected within 400
  steps, must produce a divergence report and a replay file that reproduces
  it exactly, and a shrunk sequence that still fails and that passes on a
  healthy subject;
- `tests/cli.rs`: exit codes, JSON output, the files written, kept twins,
  progress and statistics, a git whose observation commands fail, a git
  that is too old, and a hostile user configuration that must not reach
  the twins.

Tests are hermetic: each builds its own fixture and work directory under the
system temp directory and removes them, and every test that makes twins
checks that its work directory is empty afterwards. The suite starts many
git processes, so its run time is mostly process creation. Measured run
times are in the review record of the change that last touched this file,
not here: they depend on what else the machine is doing.

## Known gaps

- **Not generated yet:** killed git processes, forks, node moves and
  compactions, LFS edits, merge drivers, hooks and hook failures,
  submodules, sparse checkout, concurrent operations in one worktree, and
  operations on a second linked worktree. Remounts, agent kills and cache
  drops are generated only for a provider that declares them as events;
  no provider does yet.
- **Not compared:** file timestamps, inode numbers, ownership, permission
  bits other than the executable bit, extended attributes, directory entry
  order, reflogs (other than the stash), object store layout, `git fsck`,
  file-watcher events (the watch parity invariant), the fsmonitor-valid
  bit of index entries, and the content of the git directory beyond refs,
  index and in-progress markers.
- **Cost invariants are not checked.** "No content reads on a clean tree"
  needs trace2 budgets, which do not exist, and exact budgets are not
  possible without closing the racy window (see Trace2 counters). A
  subject whose index stat data is wrong but hidden behind fsmonitor-valid
  bits passes `index-stat`; only a cost budget would catch it.
- **Unrefreshed stat data differs by design in two known ways**, and with
  `--index-stat initial` neither is compared after step 0. With a monitor
  on, stock git leaves a moved entry stale until the next refresh (see
  Subjects that run a monitor). And the architecture accepts that a file
  opened for write and left unchanged gets a new ctime on a copy-up, so
  `git diff-files` lists it after `handle_open` where a plain checkout
  lists nothing. Both are git results that differ from a plain checkout.
  Neither is accepted: a gate run does not pass the option, and a
  difference is accepted only as a named rule in `hr-oracle`, which waits
  for Q-GOV-3
  ([ADR 0040](../../docs/adr/0040-differential-oracle-gates-every-merge.md)).
  No rule exists. Commands that act on a stale entry without
  refreshing (`reset --hard` replaces the inode, `reset --merge` refuses)
  can turn such a difference into one the other records show; the oracle
  does not hide that.
- **Cold runs do not read what git writes** before the last step, and a
  full overwrite hides wrong base content (see Content policy). Step 0 of
  a cold run still runs git's own status, which reads whatever git decides
  to read.
- **Paths:** generated names are lower-case ASCII, some with a space. No
  case-only collisions, no non-UTF-8 names, no Unicode normalization
  cases. Tracked paths that are not UTF-8 are observed but never chosen as
  operation targets.
- **`.gitattributes`** edits by the generator are limited to lines without
  an effect on content conversion, in nested directories. Filter and
  end-of-line changes are not exercised beyond what the fixture commits.
- **Coverage of rare states** is by weight. The conclusions of history
  operations are each exercised once for certain by a hand-written
  sequence; how often generation reaches them varies with the seed, and
  the minimum counts the coverage test enforces are tied to its four
  seeds.
- **Merge class is emergent.** The generator does not choose between
  fast-forward, true merge and conflict; the fixture's branches make all
  three reachable and the coverage test checks they occurred.
- **`ls-files -u` is derived**, not run, as described above.
- **Linked inodes are tracked by path.** If git renames both names of a
  hard-linked file, the twin loses track of the inode and item 2 of the
  nondeterminism list is not enforced for it.
- **Shrinking is bounded and greedy.** The result is 1-minimal only when
  the budget was not exhausted. Timing-dependent defects may shrink to
  different sequences on different runs.
- **Symlink targets are relative** and stay inside the tree. An absolute
  target would name the twin's own root and differ between twins by
  construction.
- **No signal handling.** If the oracle is killed, the provider's `remove`
  does not run and the work directory stays.
- **No timeouts.** A subject that hangs a system call or a git command
  hangs the oracle. A hang is a defect the oracle should report, and does
  not yet.
- **One process pair per run.** Seeds are not run in parallel by the
  binary; run several processes for that.
- **Unix only.** The crate uses `std::os::unix` throughout.
- **`rust-toolchain.toml` and `.cargo/config.toml` are absent on purpose.**
  Both are discovered from the working directory upwards and would change
  how the spikes build. The minimum Rust version is in the workspace
  `Cargo.toml`.

## Module map

| Module | Role |
| --- | --- |
| `ops` | The operation vocabulary and deterministic content. |
| `rng` | The pinned pseudo random generator. |
| `generator`, `state` | Seeded generation from a model of the reference twin. |
| `exec`, `mmap` | Applying file operations, the path fence, the waits; the file system probe. |
| `gitenv` | The hermetic environment and running git. |
| `tmp` | Scratch directories. |
| `provider`, `faulty` | Providers: plain, command, and the broken ones. |
| `twin` | One twin: worktree, handles, provider, normalization. |
| `observe` | Observations and the working-tree manifest. |
| `compare` | First difference and its diff. |
| `coverage` | What a run exercised: kinds, failure reasons, outcomes. |
| `runner` | The run loop. |
| `replay` | Replay files. |
| `shrink` | Delta debugging. |
| `report` | Summaries, writing replay and shrunk files. |
| `trace2` | Trace2 counters. |
| `fixture` | The synthetic repository. |
| `cli` (binary) | Argument parsing and exit codes. |
