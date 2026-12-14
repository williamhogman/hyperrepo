# hr-store

The persistent store of a hyperrepo node and of the server: tree records by
git tree oid (`TreeStore`) and blob content by id (`BlobStore`). It depends
on `hr-core` and on nothing else in the workspace (R-ENG-DEPENDENCY-WALLS),
and knows nothing of FUSE, the network or git's object database.

Status: Proposed, in the sense of [the docs rules](../../docs/rules/docs.md).
The design basis is
[the reconciled architecture](../../docs/design/01-architecture.md), section
8. Where this crate differs from that document, the last section says so.

## Where things are

File | Holds
---|---
[FORMAT.md](FORMAT.md) | every file format byte by byte, the write protocol, what is verified and when
`src/lib.rs` | the crate overview and a complete example
`src/tree/` | `TreeStore`, `TreeSnapshot`, `TreeBatch`; `record.rs` is the record codec (`RecordBuilder`, `TreeView`), `run.rs` the run file
`src/blob/` | `BlobStore`, `BlobSnapshot`, `BlobBatch`; `frame.rs` is the frame codec (`Frame`), `segment.rs` the segment file, `index.rs` the index run
`src/table.rs` | the file prelude, the checksum and the sorted table with a fanout that every index uses
`src/dir.rs` | file names and numbers, the writer lock, publish by rename, `Recovery`, the state of a writer whose directory sync failed
`src/listing.rs` | the names in a store directory from one `getdents64` call, so that a reader sees the directory at one moment
`src/mmap.rs` | a read-only map of a whole file. This and `src/listing.rs` hold the only unsafe code

## How it is used

A mount, per request:

```rust,ignore
let trees = tree_store.snapshot();              // lock-free, no shared write
// LOOKUP: the entry and its position in the tree. The position goes into
// the node the mount creates for a file.
let (position, entry) = trees.lookup_position(&dir_tree, name)?.ok_or(ENOENT)?;
// GETATTR and READ of that node later: no search by name. Every `get`
// checks the record's checksum again.
let entry = trees.get(&dir_tree)?.entry(position)?;
// READ: only the chunks the request touches are checked and decoded.
let blobs = blob_store.snapshot();
let read = blobs.read_range(&content_id, offset, &mut reply_buffer)?;
// The whole content, for a caller that wants it: decoded into `buffer`.
blobs.get(&content_id, &mut buffer)?;
```

Ingest and fetch, per batch:

```rust,ignore
let mut batch = tree_store.batch()?;
batch.add(record_bytes)?;                       // checked against the git tree oid
batch.commit()?;                                // one file, one fsync of file and directory

let mut batch = blob_store.batch()?;
batch.add(&id, content)?;                       // hashed, then compressed
batch.add_frame(frame_bytes)?;                  // as received: verified, not recompressed
batch.add_encoded(&encoder.encode(&id, content)?)?; // hashed and compressed on another thread
batch.commit()?;
// The length of a blob the store holds, from a frame that passed its
// checksum; `None` when no intact frame of it is held.
let size = blob_store.snapshot().info(&id).map(|info| info.real_len);
```

There is no other way in: a store takes no segment file from outside.

Maintenance, by whoever owns the store, between batches and never inside a
request:

```rust,ignore
tree_store.compact_tiered()?;                   // keeps the run count logarithmic
blob_store.compact_tiered(&CompactOptions::default())?; // indexes what was added
// When idle: one run, one index run, every small segment merged.
tree_store.compact_all()?;
blob_store.compact(&CompactOptions::default())?;
```

A server answering a batch read takes one snapshot and calls
`BlobSnapshot::frame` per id, which hands out the stored frame without
decoding it; a tree record goes on the wire as `TreeView::as_bytes`.

## Rules a caller can rely on

1. A batch is durable when `commit` returns, and a reader of the writer's
   own handle cannot see it before. That includes the first batch of a
   new store: the store directory and every directory created above it
   are synced into their parents. A reader that opened the directory
   itself (`open_read_only`, also in another process) finds a file by its
   name, and the file has its final name from the rename on, which is
   before the directory sync and so before `commit` returns. Such a
   reader can read a batch that a power loss then takes back; the ids
   then read as `Missing`, which is an error and not other bytes.
2. Nothing is stored that was not verified against its content address.
3. One tree has one record. A record that differs from the one the store
   holds is refused with `Conflict`, when it is added and again when its
   batch is committed, so two batches filled side by side cannot both
   publish a record for the same tree unless the records are equal. A
   damaged copy does not count as held: the record that repairs it is
   taken. The rule holds across failed commits too, by rule 11.
4. A read returns the right bytes or a typed error: `Missing` for an id the
   store does not hold, `CorruptRecord` or `CorruptFrame` for one whose
   bytes are damaged. Every read checks the checksum of the record or
   frame it returns, however often it was read before, so damage that
   appears while the store is open is an error on the next read. A length
   (`BlobSnapshot::info`) comes from a frame that passed its checksum,
   never from an index alone. A whole file that fails its checks at open
   is reported in `Recovery`, and its ids are then missing.
5. Damage is never spread by maintenance, and a compaction never makes
   unreadable what was readable. A compaction checks what it copies: of a
   tree or blob held twice it keeps a copy that passes its checksum, and
   it reports every copy it dropped as damaged
   (`TreeCompaction::dropped_damaged`, `lost_trees`;
   `BlobCompaction::dropped_damaged`). A blob index run names one copy of
   a blob. Where two segments that stay both hold it, the compaction
   names the newer copy, damaged or not; a reader that finds the named
   copy damaged, then or later, searches the other segments, so an
   intact copy in another segment is read. `TreeSnapshot::unreadable`
   lists the trees no run can read.
6. Readers are never blocked, and what a snapshot can read it can always
   read, also after a compaction removed the files.
7. One process writes; any number read (`open_read_only`, `refresh`). A
   reader lists the directory with one call, which returns it as it was
   at one moment, so a refresh beside a compaction holds every blob and
   tree that was acknowledged before it began (Linux, on a file system
   that fills the caller's buffer: ext4, XFS, Btrfs, tmpfs). A
   file number is never given twice: not the number of a file that was
   set aside, and not the number of an index run that an open removed as
   of no use (when it was the highest of the directory, the lock file
   keeps it). A refresh keeps an open file only while its name still
   leads to the same file.
8. A store that holds a file of an unknown format version is not opened.
9. A read costs what it reads, plus two terms that are small and stated.
   Content over 256 KiB is stored in chunks, and `read_range` checks and
   decodes only the chunks of its range; no frame holds more than 256 KiB
   in one piece, and a frame offered with more (`add_frame`) is refused.
   Beside its range a read of a chunked blob checks the blob's chunk
   table, 16 bytes per chunk. A tree lookup checks the checksum of the
   record it reads, at memory speed over the record's length.
10. Maintenance costs what was added. `compact_tiered` of either store
    rewrites the young, small index files and leaves the large ones alone.
11. A write that fails changes nothing, or stops the writer. A `commit`
    that returns an error has left the handle reading what it read before
    and has removed its temporary file. Everything that can fail for a
    reason of the process (writing, syncing, opening and mapping the
    file) happens before the rename. After the rename only the directory
    sync is left, on a descriptor the writer has held since it opened the
    store, so a process that is out of descriptors can still make it; if
    it fails, the file may be there after a restart, and the handle
    refuses every further write with `Unsynced` until the store is opened
    again. A blob batch whose temporary file could not be written is lost
    as a whole: `add` returns the error and so does `commit`. (A file
    that cannot be created fails that `add` alone and leaves the batch as
    it was.) A compaction that returns an error has likewise changed
    nothing a reader can tell, with two stated cases in which files stay
    behind that hold only copies: a blob compaction whose later rename
    fails leaves the segments it renamed before (FORMAT.md, "Blob
    compaction"), and a compaction of either store that cannot remove a
    file it replaced returns that error after the handle has begun to
    read the new files. These cases and the file that cannot be created
    were read in the code; of them only the second rename has a test
    (`tests/review_r3.rs`).

### Open after fix round 3

- **The number in the lock file (rule 7).** It has no checksum: one
  flipped bit in it gives a file number twice (`T25-r3-evidence.md` 4,
  under [docs/adr/verdicts](../../docs/adr/verdicts)). The same review
  found that a number given twice harms no reader, because a reader keeps
  a file only by device and inode, and proposed to drop the number from
  the lock file and narrow the rule (`T25-r3-necessity.md` 3). The two
  findings pull in opposite directions; neither was acted on.
- **A reader on a file system that lists in pieces (rules 4 and 7).** The
  one-call listing needs a file system that fills the caller's buffer
  (FORMAT.md, "One writer"). Elsewhere a refresh beside a compaction can
  still miss files, as every refresh could before 2026-11-22.

Each rule has tests: `tests/model.rs` (property tests against in-memory
models), `tests/crash.rs` and `tests/review_durability.rs` (every state a
crash can leave, for both kinds of compaction, and the regression tests of
the durability review), `tests/sync_order.rs` (the `fsync`, `rename` and
`unlink` calls of every write path, in order, on Linux), `tests/corrupt.rs`
(every byte of every file flipped, then opened), `tests/live_damage.rs`
(bytes that change under an open store, an index that points at another
frame, `unreadable`), `tests/faults.rs` (writes the kernel refuses),
`tests/map_limit.rs` (a file that cannot be mapped, on Linux), the unit
tests of `src/tree/mod.rs` and `src/blob/mod.rs` (a rename and a directory
sync that fail, a batch committed while a compaction runs),
`tests/directory.rs` (file numbers, a file that vanishes under a reader),
`tests/review_r3.rs` (a blob held twice through compactions and later
damage, a commit that can open nothing, an index entry that points at
another record, a compaction whose second rename fails, two processes and
one lock; and, not run by default because it takes minutes and needs a
directory on ext4, readers that refresh beside a compacting writer), the
unit tests of `src/listing.rs` (a directory of 20,000 names from one
call), `tests/range.rs` (ranged reads and chunked blobs), `tests/tiered.rs`
(the cost and shape of the tiers of both stores), `tests/concurrent.rs`,
`tests/git.rs` (against stock git) and `tests/basic.rs`.

## What only tests use

Public items with no caller in a product crate today, kept because the
tests of this and other crates stand on them: `TreeSnapshot::verify` and
`BlobSnapshot::verify` (the full check, on request),
`TreeView::write_git_tree`, `TreeView::verify_git_hash`,
`Frame::decode_into`, of `Recovery` the fields `incomplete` and `obsolete`
and the method `is_clean` (product code reads `damaged`), of `BlobInfo`
the fields `stored_len`, `compressed` and `chunked` (product code reads
`real_len`), `BlobStats::unindexed_frames`, and the sums `stored_bytes`
and `real_bytes` of `SegmentInfo` and `BlobStats` (a segment open checks
them against the slots; no product code reads them).
`BlobStore::open_read_only` is not in this list: hr-ingest opens the blob
store that way to read `recovery().damaged` before a writer sets files
aside. `BlobStore::compact` has no caller outside this crate and
`TreeStore::compact_all` one, in a test of hr-ingest; `CompactOptions` is
passed as its default by both product callers. Whether these three stay is
not decided here: removing them changes hr-fetch and hr-ingest.

## Benchmarks

```sh
cargo test -p hr-store --release --test scale -- --ignored --nocapture --test-threads=1
cargo test -p hr-store --release --test review_perf -- --ignored --nocapture --test-threads=1
cargo test -p hr-store --release --test review_cost -- --ignored --nocapture --test-threads=1
```

print `RESULT <metric> <value> <unit> <conditions>` lines. `scale` covers
1,000,000 tree entries and 100,000 blobs: insert rates, lookup and read
times, open time, sizes and resident memory. `review_perf` is the
performance review's harness, extended with the repaired paths beside the
ones it measured; where a repair replaced a slow path, the slow path is
still measured in the same run as the control arm. `review_cost` prints
what the checks on every read cost: the two tables at the end of this
section.

Measured on Linux 6.12 (x86_64, ext4) on
2026-11-22: release profile, one thread, load average 3 to 7 on 90 CPUs.
The code is commit 63197c2 with the repair of 2026-11-22 applied, which is
not committed yet. A shared machine, so indications only
(R-PERF-QUIET-MACHINE-FOR-TIME).

What each number is: the mean time of one operation over the stated number
of operations, in the best of the stated rounds. The harness does not
print percentiles, so these are not latency results in the sense of
R-PERF-PERCENTILES-AND-COLD-WARM, and no budget cites them. All are warm:
the process wrote the files just before it read them. Nothing here was
measured on macOS; the table of 2026-11-19 from the macOS host is gone with
the code it measured.

Measure | Value | Operations
---|---|---
Tree lookup, hit, 256 trees of 50 entries (cache resident), one run | 346 ns | best of 5 rounds of 400,000
The same store, lookups over all 20,000 trees (56 MB of records) | 879 ns | best of 5 rounds of 400,000
Tree lookup, hit in a young tree: one run of 19,100 trees, then 9 runs of 100 | 422 ns | best of 5 rounds of 400,000
`contains` of a tree no run holds, one run | 27 ns | best of 5 rounds of 400,000
Sequential read of a 16 MiB blob in 128 KiB requests, `read_range` | 7.7 ms for the 128 requests | one pass
The same, each request a whole `get` (the path before `read_range`) | 511 ms | one pass
The same in 1 MiB requests, `read_range` | 3.7 ms for the 16 requests | one pass
One 128 KiB request at a random offset of that blob | 88 us | best of 5 rounds of 2,000
`get` of one of 100,000 blobs of 4 kB on average, one index run | 1.24 us | best of 5 rounds of 100,000
`contains`, hit, 1,000,000 blobs, one index run | 420 ns | one pass
The same with three index runs | 423 ns | one pass
Indexing 10 new blobs in a store of 1,000,000, `compact_tiered` | 2.6 ms (at most 40 slots written) | best of 5
The same with `compact` (1,000,010 slots written) | 590 ms | once
Blob batch insert, 100,000 blobs, one third of them incompressible | 295 MB/s | once
SHA-1 of a git blob of 64 MiB | 1,794 MB/s | best of 3

What the checks on every read cost, from `review_cost`, taken on the same
machine on 2026-11-22 at a load average of 5, after fix round 3. The
"before" columns are the run of the reviewer who proposed the checks, on
the code before the repair of that day; that code is gone, so they cannot
be taken again.

A tree lookup checksums its record on every read, so its time follows the
width of the directory (best of 7 rounds of 300,000 lookups). The last
column is the full check of a record, all its validity rules. A lookup
makes it on the first read of a record in a process, and the bit per
record of a run saves it on every read after that:

Entries in the directory | Record bytes | Lookup before | Lookup after | xxh3-64 of the record alone | Full check of the record alone
---|---|---|---|---|---
32 | 1,800 | 123 ns | 200 ns | 69 ns | 745 ns
256 | 14,120 | 158 ns | 666 ns | 498 ns | 5,902 ns
2,048 | 112,680 | 205 ns | 4,177 ns | 3,928 ns | 47,292 ns

A read of a chunked blob checks the blob's chunk table once where it
checked and walked it twice. A 4 KiB `read_range` in the last chunk of
content that does not compress, of which 9.1 us are the xxh3-64 of the one
256 KiB chunk it touches (best of 5 rounds of 400 reads):

Blob | Chunks | Before | After
---|---|---|---
16 MiB | 64 | 9.6 us | 9.4 us
256 MiB | 1,024 | 13.5 us | 12.1 us
2,048 MiB | 8,192 | 42.5 us | 28.3 us

## Differences from the architecture document

- Section 8.1 sketches `trees/NNNNNN.trl` append-only logs with a separate
  hash-table index, and a `blobs/index` of 40 bytes per blob. This crate
  writes immutable tree runs that carry their own sorted index, and index
  slots of 64 bytes (the id is kept in full for both id kinds, and lengths
  are 64-bit). The task brief asked for this form.
- Section 8.1 stores one zstd frame per blob. This crate does so up to
  256 KiB of content (raw where zstd does not shrink it) and stores
  longer content as independent chunks of that size (FORMAT.md, "Chunked
  frame"), so that a READ of a large file costs its range.
- Section 8.1 has checkpoint segments that a cold node takes whole. This
  crate takes frames only (`add_frame`): `import_segment` and the public
  `SegmentBuilder` had no caller and were removed on 2026-11-22.
- The directory holds only what this crate owns. `VERSION`, `roots`,
  `templates`, `collisions` and the node mirror belong to the daemon.
- The hard byte cap and the eviction by liveness of section 8.4 are not
  built: nothing here deletes a blob or a tree on purpose.
- A damaged file is set aside under `<name>.damaged`, not dropped, so that
  it can be examined.

## Differences from ADR 0026

[ADR 0026](../../docs/adr/0026-node-store-is-merkle-tree-records-plus-blob-segments.md)
is Proposed. This crate differs from its Decision in five places. None of
them is reconciled in the ADR or in an open question yet; that is a change
to `docs/`, which the repair of this crate did not make.

ADR 0026 says | This crate
---|---
Tree records live "in append-only logs" | Immutable runs, merged by tiered compaction
"Each blob is one zstd frame" | Raw, one zstd frame, or chunks of 256 KiB
Every record and frame is verified "against its content address before a reader can see it" | Against the content address when it is inserted; on every read against an xxh3-64 checksum
"The store has a hard byte cap" | Not built
A format change "needs a store format version" | The format was changed under version 1 on two days (2026-11-19, and three changes on 2026-11-22; FORMAT.md), before any store outside a test existed

## Known costs that were left

Found by the performance review, measured, and not changed in the repair
of 2026-11-19 because they are not on a lookup or read path (the times are
from the run of the benchmark section):

- **Open is linear in the index bytes.** Every file's index is checksummed
  when the file is opened: 13 to 22 ms for 1,000,000 blobs with a warm page
  cache, and with a cold one the index pages are read before the first
  request. A lazy check would move the cost, and the failure, to the first
  lookup.
- **192 bytes of framing per blob** (frame header, footer slot, index-run
  slot, 64 bytes each).
- **The publish lock is held across the directory sync.** Concurrent
  writers queue behind each other's `fsync`. Shortening it means letting
  the writer's own readers see a file before it is durable, or keeping a
  list of renamed files that are not installed yet for the conflict check
  of rule 3 to read.
- **Offering a blob the store holds costs a checksum over its stored
  bytes** (37 us for a 16 MiB blob that compresses to 1 MB). The check is
  what lets a damaged copy be repaired by inserting the blob again.

Left by the repair of 2026-11-22, which put the check before the cost:

- **A tree lookup checksums the record it reads, every time.** The cost
  grows with the directory: see the benchmark table.
- **`info` reads the frame.** It costs what offering the blob costs: a
  checksum over the stored bytes of a frame up to 256 KiB, or over the
  chunk table of a longer one.
- **A read of a chunked blob checksums and walks the blob's chunk table**,
  16 bytes per 256 KiB of content, once per read (twice before the
  repair).
- **A read that meets damage searches every other segment.** When the copy
  an index names fails its checks, the footers of the other segments are
  searched for another copy: one lookup per segment, on that read only.
- **A reader in another open sees a file before it is durable** (rule 1).
  Closing that needs a list of durable files that readers follow instead
  of the directory, which is a second mechanism.
