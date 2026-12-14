# hr-ingest

Reads a git repository in process and fills an [hr-store](../hr-store/README.md)
with what a mount needs: the record of every tree of a commit and the content
of every file. A library (`hr_ingest`) and a binary (`hr-ingest`) that no
product code starts. It depends on `hr-core`, `hr-store`, `thiserror` and
`gix`, and it runs the stock `git` binary for one question: which paths of a
commit git-lfs filters.

Status: Proposed, in the sense of [the docs rules](../../docs/rules/docs.md).
The design basis is [the reconciled architecture](../../docs/design/01-architecture.md),
sections 8 and 9.1, and the
[store-formats spike](../../spikes/store-formats/SUMMARY.md). Where this crate
differs from those, the last section says so.

## Where things are

File | Holds
---|---
`src/lib.rs` | the crate overview, what a caller can rely on, an example
`src/repo.rs` | `SourceRepo`: the git repository through gix, read-only; commits, first-parent ranges, the built-in empty tree
`src/git.rs` | stock git, with an emptied environment and a time limit: `check-attr --source`
`src/store.rs` | `IngestStore`, `LfsPolicy`, `Maintenance`: a tree store and a blob store bound to one policy; the closure rule, the damage check, the repair marker, `maintain`
`src/ingest.rs` | `Ingester`, `IngestOptions`, `IngestStats`: the five steps of a batch, the places of a tree and their limit, and the repair walk
`src/tree.rs` | the bytes of a tree object, read with `hr_core::tree_object`
`src/pool.rs` | worker contexts and the ordered parallel map
`src/error.rs` | `IngestError` and what it carries
`src/main.rs` | the `hr-ingest` binary

## How it is used

```sh
hr-ingest --repo <path> --store <dir> [--rev <commit>] [--range [<from>]..<to>]
          [--lfs pointer|resolve:<dir>] [--git <program>] [--threads <n>]
          [--json] [--mark-repaired]
```

The binary is for a person (a backfill, a measurement, a look at what an
ingest does) and for the drills of this crate's tests, which need a process
to kill, to limit and to give a hostile environment (`tests/drills.rs`). No
product code starts it; the server uses the library.
`--rev` makes one commit complete in the store. `--range` does the same for
every commit from `<to>` back along first parents, down to and not including
`<from>` (the root commit, with nothing before the dots), oldest first.
Commits are given by their full ids. When the commits are in, the binary
compacts the stores (`IngestStore::maintain`). It prints the counters of
`IngestStats`, the wall time and objects per second, and exits with 2 on any
error. `--git` names the git program that judges attributes under
`resolve`.

From code:

```rust,ignore
let repo = SourceRepo::open_with_git(mirror_path, git_binary)?;
let store = IngestStore::open(store_dir, LfsPolicy::Pointer)?;
if store.needs_repair() {
    log(store.damage());                                 // what was lost, if this open found it
}
let mut ingester = Ingester::new(&repo, &store, IngestOptions::default());
let stats = ingester.ingest_commit(&commit)?;            // one push to main
let stats = ingester.ingest_range(Some(&old), &new)?;    // a backfill
store.maintain()?;                                       // between ingests, off the request path
```

Ingest takes commit ids. What a ref or a revision names is the caller's to
resolve. `SourceRepo::open(path)` is `open_with_git(path, "git")`: the git of
the search path.

**Who calls what.** The owner of the store (the server) has these duties
that ingest cannot have for it:

- `maintain()` between ingests, after a bulk ingest and when idle. Ingest
  never compacts: a merge that crosses a tier rewrites a large part of a
  store while its caller waits. Without `maintain`, every batch stays a run
  and a segment of its own, and every lookup searches each.
- After a damage report: ingest (or `repair_commit`) every commit the store
  must serve, then `mark_repaired()`. Only the owner knows that set. Until
  then every ingest walks its whole commit (cost by tree, not by
  difference). The one owner in the product, hr-server, does not call
  `mark_repaired` today (see "Open points").
- Under `Resolve`: name the git binary (`open_with_git`), so that one process
  runs one git.

Who uses what today: hr-server calls `SourceRepo::open` and `commit`,
`IngestStore::open`, `needs_repair`, `damage`, `maintain`, `trees`, `blobs`,
`Ingester::new` with the default options, and `ingest_commit`. `ingest_range`
and `first_parent_range` are called by the test fixtures of hr-fetch and
hr-server and by the binary. `repair_commit`, `mark_repaired`,
`open_with_git`, `IngestOptions::threads` and the two batch options of
`IngestOptions` have no caller outside this crate: the binary uses
`mark_repaired`, `open_with_git` and `threads`, the tests the rest.

## Rules a caller can rely on

1. **The store equals git.** After an ingest, every path `git ls-tree -r -t`
   lists for the commit resolves through the tree store to git's mode and
   object id and to the size of its content, and the blob store returns the
   bytes `git cat-file blob` prints. A commit with an entry stock git refuses
   to check out is refused: an empty name, a name with a `/`, `.`, `..`,
   `.git` in any case, a symbolic link named `.gitmodules`
   (`hr_core::EntryError`).
   The other names `git read-tree` refuses (`git~1`, a link below a directory
   `.gitmodules`) are not judged here; see "Open points".
2. **The closure rule.** A tree record is in the tree store only if every
   tree record below it and the content of every file below it are in the
   stores too. Ingest writes blobs first and then all tree records of a batch
   as one atomic run, so the rule holds after a failure, after a failed write
   to the store and after a kill.
   A store directory carries a marker file, `INGEST`; a directory that holds
   data without it is refused, because nothing vouches for the rule there.
   Damage breaks the rule from below, so it is not taken on trust: rule 8.
3. **Cost follows the difference under `Pointer`, and the trees of the
   commit under `Resolve`.** Under `Pointer` the walk stops at every tree the
   store holds and can read. Under both policies a blob the store holds is
   not read from the source again: not its content, and not its header
   either. Its size comes from the blob store, which reads it from the stored
   frame and checks that frame (hr-store, `BlobSnapshot::info`).
   `IngestStats` counts every object read from the source. Under the pointer
   policy, ingesting a commit reads exactly the trees and blobs that the
   store did not hold. Under `Resolve` every ingest reads every tree of its
   commits and asks git about every file that could be a pointer: rule 11
   says why, "What `Resolve` costs" says how much.
4. **Idempotent and resumable.** A second ingest of a commit writes nothing;
   under `Pointer` it reads the commit object and nothing else. After an
   error the store holds no tree record of the failed commit that it did not
   hold before, and a range has every older commit complete.
5. **Nothing unverified.** Commits and trees are hashed with gix's
   collision-detecting SHA-1 when they are read. Blob content is hashed when
   it is encoded for the blob store, and LFS content against its SHA-256. The
   stores check every record against the git tree id again.
6. **The source is never written.** No object, ref, lock or temporary file is
   created in the repository, under either policy.
7. **One writer.** Reading, hashing and compressing run on up to
   `IngestOptions::threads` threads; every store write is made by the calling
   thread, in the order of the walk, so a store's content does not depend on
   the number of threads.
8. **Damage is found, said and repaired.** Every `IngestStore::open` looks
   for files a writer would set aside and for trees that no longer read
   (`IngestStore::damage`). What it finds puts the store into repair: a
   `REPAIR` marker is written, survives restarts, `needs_repair()` is true,
   and every ingest walks its commits in full, storing again whatever is
   missing or does not pass its checksum, until the owner calls
   `mark_repaired()`.
   **The loss is recorded first, the damaged data dropped second.** An open
   first looks at the stores without changing them, writes the marker for
   what it sees, and only then opens them for writing, which sets the damaged
   files aside. An open that cannot write the marker fails and sets nothing
   aside; an open that is refused for another reason (the other LFS policy)
   touches nothing. Either the marker or the damaged files are there for the
   next open.
   A compaction (`maintain`) learns of damage by dropping it, so there the
   order is the other way round: `Maintenance::lost_data` is true, the
   process is in repair at once, and the marker is written next. If it
   cannot be written, `maintain` fails, and every later ingest and
   maintenance of this process first tries the marker again and fails while
   it cannot be written. One window is left: a process that is killed
   between the compaction and the marker takes the knowledge with it (see
   "Open points").
   `repair_commit` is the full walk for one commit at any time; it also
   finds damage no open can see. There are two kinds of it, and for both an
   ingest under `Pointer` returns success for a commit it was asked for and
   cannot serve in full:
   - a frame that fails inside a segment that is otherwise whole, where only
     a read, a compaction or a repair walk can know;
   - a store file that is gone. Nothing in a store lists the files it should
     have, so an open sees a smaller store, not a damaged one. A crash of
     the stores does not remove a published file; this is damage from
     outside (a deleted or lost file).

   In both cases a read of the lost content fails closed (the store says it
   does not hold the blob; it never returns other bytes), and `repair_commit`
   puts the content back. Apart from these two, no ingest returns success
   for a commit it cannot serve.
9. **The empty tree is a tree.** A commit of nothing and an empty directory
   entry are read as stock git reads them, with or without an object file
   for `4b825dc642cb6eb9a060e54bf8d69288fbee4904`.
10. **No git process is waited for without an end.** A `git check-attr` that
    has not answered within ten minutes is stopped and the ingest fails
    (`IngestError::StockGit`). Its warnings are read while its answer is,
    however many there are. The limit is a constant of `src/git.rs`
    (Proposed; no budget names it yet).
11. **Under `Resolve` the store never shows a commit with the LFS answers of
    another.** No stored tree record is taken on trust: every ingest derives
    the record of every tree of its commits from what stock git says at the
    place the tree stands at, and compares it with the record the store
    holds. A commit that needs another record than the store holds for a
    tree, or two records for one tree, is refused with `LfsAnswersDiffer`,
    and no tree record of it is stored. This holds for `ingest_commit`, for
    `ingest_range` with batches of any size, and for `repair_commit`.
12. **What is asked of git is bounded.** A batch with more than 1,048,576
    directories to ask about fails with `TooManyPlaces` before git is
    started. A tree with no file of pointer length in it or below it is not
    counted, however many paths lead to it.

Rule | Tests
---|---
1 | `tests/ingest.rs`, `tests/model.rs` (property test), `tests/lfs.rs`; the refused names in `trees_that_cannot_be_stored_are_refused_by_name` (`tests/corrupt.rs`), each against `git read-tree`
2 | every `!store.trees().contains(..)` after a failure in `tests/corrupt.rs`, `tests/lfs.rs`, `tests/range.rs`; a killed ingest and a store that cannot grow in `tests/drills.rs`; the marker in `tests/ingest.rs`
3 | `a_child_after_its_parent_reads_only_the_diff`, `tests/model.rs`, `tests/range.rs` (the crate's counters against git's listings); `a_child_is_ingested_from_a_source_that_holds_only_what_is_new` (no counters: the source holds nothing else)
4 | `ingesting_twice_is_a_no_op`, `tests/range.rs`, the resume steps of `tests/corrupt.rs`, `tests/lfs.rs` and `tests/drills.rs`
5 | `tests/corrupt.rs`
6 | the fingerprint of the git directory in `every_path_of_a_commit_resolves_as_git_has_it` (`Pointer`) and `the_resolve_policy_stores_the_content_pointers_name` (`Resolve`)
7 | the equal counters and equal content across thread counts in `tests/ingest.rs` and `tests/range.rs`
8 | `tests/repair.rs` (the order at an open for a blob segment and for a tree run, a refused open, a loss found by `maintain` with and without a writable marker, the marker tried again by `ingest_range`, `repair_commit`, `ingest_commit`, `maintain` and when the store is closed, a range in repair, a segment file that is gone); `lost_lfs_content_is_put_back` in `tests/lfs.rs`; `ingest_repairs_a_damaged_store_instead_of_reporting_success_over_it` in `tests/review_git.rs`
9 | `the_empty_tree_is_ingested_without_an_object_file` in `tests/review_git.rs`; the empty-tree commits of `tests/model.rs`
10 | the unit tests of `src/git.rs`; `an_ingest_returns_when_git_warns_more_than_a_pipe_holds` and `a_git_that_fails_or_answers_badly_fails_the_ingest` in `tests/lfs.rs`
11 | in `tests/lfs.rs`: `a_held_tree_under_other_attributes_is_refused_by_the_calls_a_server_makes` (one `ingest_commit` per commit, a rule added and a rule removed), `a_range_refuses_the_same_commit_wherever_its_batches_end` (batches of 1, 2, 3 and 64), `a_held_tree_is_not_shown_with_the_answers_of_another_commit`, `one_tree_at_two_places_with_different_answers_is_refused`, `the_path_of_a_tree_is_part_of_its_place`
12 | `more_places_than_can_be_asked_about_are_refused` and `many_places_without_a_possible_pointer_cost_by_objects` in `tests/lfs.rs`; the unit tests of `places` in `src/ingest.rs`

What the tests expect always comes from stock git (`ls-tree`, `cat-file`,
`rev-list`, `check-attr`, `read-tree`, and for LFS `git-lfs smudge` and the
files of a checkout made with git-lfs), in repositories built by stock git
with a hermetic environment. Two tests need git-lfs and fail without it
(`the_resolve_policy_shows_what_a_stock_git_lfs_checkout_has`,
`pointers_are_resolved_where_git_lfs_smudges_them`): a test that returned
early would be reported as passed. `tests/review_git.rs` is the correctness
review's harness, which shares no helper with the other tests.
`the_comparison_with_git_finds_differences` feeds the comparison a store that
does not match and requires it to say so. `tests/drills.rs` runs the binary
for the drills that need a process to kill, to limit, or to give a hostile
environment; `tests/cli.rs` holds what the binary prints and exits with,
that it compacts the stores, that it starts the git it is told to, and what
`--mark-repaired` does.

The byte counters `stored_bytes` and `tree_record_bytes` are held to what the
stores hold by `the_byte_counters_are_the_bytes_the_stores_hold`.

## The steps of a batch

A batch is one commit (`ingest_commit`) or up to
`IngestOptions::commits_per_batch` commits of a range.

1. **New trees.** From each root tree down, level by level; a tree the store
   holds and can read ends the walk there. Each new tree is read once,
   checked against its id and parsed. In a repair, and always under
   `Resolve`, no tree ends the walk: every tree of the commits is read.
2. **Sizes.** For every file and symlink of the walked trees: from the blob
   store if it holds the blob, from the object header (no inflation)
   if not. The blobs it does not hold are the new blobs. In a repair a blob
   counts as held only if its stored bytes pass their checksums.
3. **New blobs.** Read, hashed and compressed on worker threads in batches of
   `blob_batch_bytes` of content, appended by the calling thread, one segment
   per batch.
4. **LFS** (policy `Resolve` only). Stock `git check-attr --source=<commit>`
   is asked about every regular file of the walked trees that is long enough
   to be a pointer (114 bytes), at every place its tree stands at in the
   batch.
   Ingest never decides itself that a path has no attributes. For the paths
   git answers `filter=lfs`, the first 1,024 bytes of the blob are read back
   from the blob store and given to `hr_core::LfsPointer::recognize`,
   git-lfs's decoder. A pointer is resolved: its object must be in the LFS
   directory with exactly the size the pointer states (size 0 is an empty
   file and needs no object, whatever id and extension lines it has). If an
   object is missing, or a pointer has extension lines and a size other than
   0, the ingest fails here with the full list, before any LFS object or tree
   record is stored. If a pointer is filtered at one place of its tree and
   not at another, the ingest fails with `LfsAnswersDiffer`. A batch without
   a file of pointer length starts no git process.
5. **Tree records.** One record per walked tree, inserted as one run. A
   record equal to the one the store holds is not written again; one that
   differs from it fails the batch (`LfsAnswersDiffer`).

A range that fails in a batch is tried again one commit at a time, which
finds the commit the failure belongs to and keeps everything older.

## LFS policies

Policy | The mount shows | Entry size | Stored
---|---|---|---
`Pointer` | the pointer text, as a checkout with `GIT_LFS_SKIP_SMUDGE=1` | the pointer's size | the git blob
`Resolve { lfs_dir }` | for a file git-lfs filters and decodes as a pointer, the content it names; every other file as its blob | the content's size | the git blob and, under its SHA-256, the content

`LfsPolicy::default()` is `Pointer`. The product's one caller, hr-server,
takes the policy from the configuration key `service.resolve_lfs`, whose
default is `true`: a server with the default configuration runs `Resolve`.
The two defaults are stated here as they are; which one is meant is an open
point (below).

`lfs_dir` is git-lfs's storage directory (`<git dir>/lfs`); the object
`aabbcc...` is `objects/aa/bb/aabbcc...` below it. A store is bound to the
policy it was first opened with (`PolicyMismatch` otherwise): a tree record
is keyed by tree id alone, so one store cannot hold both forms.

**What `Resolve` matches.** A file is shown as LFS content exactly when a
plain checkout with git-lfs would write that content: the commit's
attributes give the path `filter=lfs`, and git-lfs's decoder accepts the
blob. Attributes are stock git's to judge, from every source the git that
ingest starts reads: the commit's own `.gitattributes` files, the
repository's `info/attributes`, and the file the repository's own
configuration names as `core.attributesFile`. The user's and the system's
configuration and attribute files are left out. So pointer text in
documentation stays text, a pointer in an old spelling (the `hawser` version
URL, CRLF line ends) is resolved, and a file at an LFS path that is no
pointer is the blob it is. `the_resolve_policy_shows_what_a_stock_git_lfs_checkout_has`
compares the store with the files of a real git-lfs checkout.

**One tree, one record.** A tree record holds one answer per entry and is
keyed by the tree alone, and under `Resolve` the answer depends on where the
tree stands: its path, and the `.gitattributes` files above it. A record
the store holds was made for one place, and the store does not say which.
So under `Resolve` an ingest takes no tree record on trust (rule 11). It
reads every tree of its commits, looks at every place a tree stands at in
the batch (one tree object at two paths of a commit; one tree below two
commits of a range) and asks git about each. Places whose path and whose
`.gitattributes` entries from the root down are the same are one place to
git (gitattributes(5)) and are asked about once in a batch. Then:

- when a pointer is filtered at one place of a batch and not at another, no
  record is right for both, and the ingest fails with `LfsAnswersDiffer`,
  naming the tree and the later place;
- when the record derived for a tree differs from the one the store holds,
  the ingest fails with the same error, naming the tree and its path in the
  commit being ingested.

No tree record of the refused commit is stored, and a range has every older
commit complete, wherever its batches end.

**What `Resolve` cannot store.** Two commits that have the same tree under
attributes that give a pointer in it different answers (a directory moved
to a path with other rules; a `.gitattributes` file above it changed and
the tree did not) cannot be in one store: the one ingested second is
refused. This is fail closed, not a solution: a history in which the rules
for LFS files change above an unchanged directory stops being ingestable at
that commit. Storing both needs the answers to move out of the tree record
or the record's key to carry its place: a decision for the architecture
(spike S15, ADR 0030), not made here.

The attributes of the repository itself (`info/attributes`, the file
`core.attributesFile` names) are read at every ingest. If they change, the
records made before are compared with the new answers like any others, and
a commit they no longer fit is refused.

**What `Resolve` costs.** Every ingest reads every tree of its commits and
starts one `git check-attr` process per commit that brings a place, asked
about every regular file of pointer length at every place: the cost follows
the trees and files of the commit, not what changed (the rule
R-PERF-O-DIFF-NOT-O-TREE is not met under this policy). File content is
read once, as under `Pointer`. Indications from the Linux test box (a
shared machine, load average 3, the binary in the test profile on 12
threads, 2026-11-22) on one monorepo commit (13,000 trees, 100,000 blobs,
1.18 GB, five paths changed against its parent):

Measure | Value | Source
---|---|---
`git check-attr` for the 100,000 files of pointer length | 1.2 s | [round 3 evidence verdict](../../docs/adr/verdicts/T27-r3-evidence.md)
A full walk of the commit's trees with every blob held (`Pointer`, store in repair) | 0.41 s | [round 3 necessity verdict](../../docs/adr/verdicts/T27-r3-necessity.md)
`Resolve`, the commit, with its blobs in the store: trees read, git asked, pointers read back, up to the list of the LFS objects the copy does not have | 2.29 s and 2.28 s (3.60 s into an empty store) | fix round 3, with the text of this round
`Pointer`, the same commit after its parent | 2.4 ms (the whole process: 25 ms) | fix round 3

So an ingest of one commit of that repository under `Resolve` costs a
little over two seconds, whatever the commit changed, where the same commit
after its parent costs milliseconds under `Pointer`. No successful `Resolve`
ingest of the monorepo was measured: the copy has no LFS objects, so the
writing of the tree records is not in the number. The budget B-INGEST is
not measured against this; its p50 is about what the walk alone takes.

Getting the cost back to the difference needs something that says for which
place a stored record was made. Four ways are known, none built: the caller
names a commit it knows to be stored in full and ingest walks the
difference against it (hr-server keeps such a table); the ingester
remembers, while its process lives, the places it has compared; the place
is stored with the record (a format change); or the answers leave the tree
record (ADR 0030). See "Open points".

## Benchmarks

```sh
cargo test -p hr-ingest --release --test bench -- --ignored --nocapture --test-threads=1
```

prints `RESULT <metric> <value> <unit> <conditions>` lines for a synthetic
repository built by stock git (`HR_INGEST_BENCH_FILES`, default 20,000 files;
`HR_INGEST_BENCH_COMMITS`, default 200 commits of six changed files and one
new one): a whole commit into an empty store on one thread and on many, a
commit after its parent, a range in batches of 1 and of 64, and stock git
reading the same objects as the control arm.

Measured on the Linux test box (x86_64, 90 cores, Linux 6.12, a shared
machine, load average 5.6 to 6.5), 2026-11-22, with the default workload
(20,009 blobs, 441 trees, 132 MB of content; 200 commits) and the command
above without `--release`: the test profile of this workspace, optimized
with debug information. The text measured is the review worktree at commit
`63197c2` with the round 2 repairs of hr-core, hr-store and this crate,
which had no commit of their own yet. Times from a shared machine are
indications, not thresholds (R-PERF-QUIET-MACHINE-FOR-TIME); the two counts
are exact.

Measure | Value
---|---
Whole commit, 1 thread | 523 ms (39,105 objects/s, 251 MB/s)
Whole commit, 12 threads | 109 ms (187,259 objects/s, 1,200 MB/s)
Control: `git cat-file --batch` of the same blobs | 343 ms
Control: `git ls-tree -r -t -l` of the same commit | 37 ms
One commit after its parent, p50 | 1.4 ms
One commit after its parent, p99 | 2.6 ms
A commit the store holds | 0.004 ms
200 commits as a range, batches of 64 | 111 ms
200 commits as a range, batches of 1 | 298 ms
Objects read for the 200 commits | 4,167 (exact, equals the tree diffs)
Bytes stored for the whole commit | 54,586,475 in blob frames, 1,109,680 in tree records (exact)

Nothing here counts file syncs; the table this section had before named a
number of them that nothing measured, and it is gone. The policy measured is
`Pointer`; `Resolve` has no benchmark. On the monorepo copy of the same box
the reviews of this text measured one commit (13,000 trees, 100,000 blobs,
1.18 GB) into an empty store in 2.1 to 2.4 s on 12 threads and 10 to 11 s on
one, and a commit of five changed paths after its parent in about 10 ms
([correctness](../../docs/adr/verdicts/T27-r2-correctness.md),
[necessity](../../docs/adr/verdicts/T27-r2-necessity.md)), before the
repairs of this round.

## Open points

Each needs a decision outside this crate; none is made here.

- **`Resolve` costs by the trees of the commit, and refuses a commit that
  needs a second record for a tree** ("LFS policies"). Both follow from one
  record per tree, keyed by the tree alone. Until that is decided, a server
  that must ingest a commit within B-INGEST on a repository of the
  monorepo's size is better served by `Pointer`; which policy the
  configuration defaults to is a decision outside this crate.
- **A store file that is gone is not noticed** (rule 8). Noticing it needs
  hr-store to keep a list of the files a store should have.
- **The repair mode has no ADR and no end in the product.** The `REPAIR`
  marker, the full walk and `mark_repaired` are a second way to make a store
  whole beside "rebuild from the mirror" (ADR 0028). hr-server reads
  `needs_repair` and never calls `mark_repaired`, so one damaged file leaves
  its store in full walks for good.
- **A loss found by a compaction and a kill.** hr-store reports what a
  compaction dropped after it dropped it. Closing the window of rule 8 needs
  hr-store to say so before (or to set the input file aside instead of
  removing it).
- **Names `git read-tree` refuses beyond rule 1.** `hr_core::path::judge`
  knows them; calling it needs the path of an entry, and a tree record is
  stored without one.
- **Replace refs.** gix applies a replace ref, the blob store then refuses
  content that does not hash to the id it is stored under, and the ingest
  fails with `ObjectCorrupt`, whose message calls the repository corrupt. It
  fails closed; whether to refuse replace refs by name or to read through
  them is not ruled anywhere.
- **Other conversions.** Line endings, `ident` and other filters are not
  judged by this crate (Q-GIT-3); hr-server judges them with a git run of
  its own, so under `Resolve` one commit is judged by two git processes.
- **The default LFS policy** of the crate and of the configuration differ:
  above.

## Differences from the architecture document and the ADRs

- **The default LFS policy is `Pointer`.** Architecture section 7.6 and
  ADR 0030 (deferred, pending spike S15) make resolved content the
  provisional default; the task brief for this crate asked for `Pointer` as
  the default and `Resolve` as the explicit choice. Both are built and
  tested; which one a server uses is one argument.
- **`Resolve` judges attributes per ingested batch, with stock
  `git check-attr`**, as ADR 0030 wants, and resolves per file. It does not
  refuse a commit whose attributes ask for another conversion (line
  endings, `ident`, other filters), which section 7.6 also puts at ingest
  (Q-GIT-3): that check is not in this crate. What it refuses and what it
  costs is under "LFS policies".
- **New objects are found by asking the store, not by a diff against the
  first parent** (section 9.1, and the sentence of ADR 0028 that says "tree
  diff against the first parent"). Under `Pointer` the result is the same
  for a commit whose parent is in the store, and it also covers a commit
  whose nearest ingested ancestor is far away or does not exist. Under
  `Resolve` asking the store is not enough (rule 11), and a diff against a
  commit known to be stored is one of the ways back to a cost by
  difference.
- **There is no `roots` file** (section 8.1). In a store that keeps the
  closure rule, the presence of a root tree's record is the statement that
  its closure is complete.
- **The store directory has an `INGEST` marker**, which section 8.1 does not
  list: the LFS policy and the closure rule are properties of how a store
  was filled, and a store filled lazily by a node keeps neither. Its text is
  `hr-ingest store 1`, a line `lfs pointer` or `lfs resolve`, nothing else.
- **The store directory can hold a `REPAIR` marker**, which section 8.1
  does not list either: see rule 8. That it exists is what counts; its text
  is for a person. Both markers are an on-disk format that only this file
  and `src/store.rs` describe.
- **Stores are not compacted by ingest.** Section 9.1 does not say who
  compacts; here it is the caller of `IngestStore::maintain`.
- **Ingest takes commit ids**, the library and the binary. ADR 0041 says
  gix is used only to read objects at ingest; revisions are the caller's to
  resolve.
