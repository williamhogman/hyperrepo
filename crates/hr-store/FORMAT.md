# hr-store on-disk formats

Status: Proposed, in the sense of [the docs rules](../../docs/rules/docs.md).
Format version: 1. This file is the specification; the code in `src/` is its
only implementation. `tests/corrupt.rs`, `tests/live_damage.rs` and
`tests/crash.rs` hold it to the layouts and checks written here,
`tests/sync_order.rs` to the order of the system calls of "How files appear
and disappear", and `tests/review_r3.rs` to what is said of a blob held in
two segments.

The store has three kinds of file: the tree run, the blob segment and the
blob index run. All three are written once, in full, and never changed.

Version 1 is not final until it is accepted. It was changed on 2026-11-19,
before any store outside a test existed: frames gained the chunked form,
and a blob store may now use several index runs. A build from before that
date reads a newer store except for chunked frames, which it reports as
corrupt (an unknown flag), and uses only the newest index run.

It was narrowed on 2026-11-22, again before any store outside a test
existed. A reader no longer takes more than 262,144 bytes of content in one
piece: a frame that is not chunked and states more, and a chunk length above
262,144, are refused. No writer of this crate made either since the chunked
form exists; a build from before 2026-11-19 wrote long content as one zstd
frame, and this build reports such a frame as corrupt. A reader now also
checks the two sums of a segment trailer against the slots. And `LOCK`,
which was empty, can hold a file number that a writer honours ("Directories
and file names"). Whether changes like these need a new version number is
not decided here (ADR 0026 says a format change needs one; see the README,
"Differences from ADR 0026").

## Conventions

- All integers are little-endian and unsigned. `u16`, `u32`, `u64` are 2, 4
  and 8 bytes. Offsets are in bytes from the start of the thing described.
- A git object id (oid) is 20 raw bytes. An LFS id is the 32 raw bytes of a
  SHA-256.
- **Checksum** means xxh3-64 with seed 0 (`XXH3_64bits`) of the stated
  bytes, stored as a `u64`.
- **Pair checksum** of two byte strings A and B means xxh3-64 of B with seed
  `xxh3-64(A)` (`XXH3_64bits_withSeed`). It covers both strings without
  joining them.
- Reserved bytes are zero when written. Every reserved byte lies inside a
  checksum, so a reader need not check it separately.
- No byte of a tree run, a blob segment or a blob index run is outside a
  checksum. The number in `LOCK` has none (README, "Open after fix round
  3").

xxh3-64 is used because it only has to detect damaged bytes, and it does so
at memory speed, so that checking a frame on every read costs little next to
decoding it. It is not a content address: what a tree record or a blob is
gets proven with SHA-1 and SHA-256 when it is inserted (see "What is
verified, and when").

## Directories and file names

A tree store and a blob store are each one directory. They are separate
directories.

```
<tree store>/LOCK                      held (flock, exclusive) by the writer; empty, or a file number
             NNNNNNNNNN.run            a tree run
<blob store>/LOCK
             NNNNNNNNNN.seg            a blob segment
             NNNNNNNNNN.idx            a blob index run
either:      tmp-<anything>            a file being written, or a leftover
             NNNNNNNNNN.<ext>.damaged  a file set aside by a writer
```

`NNNNNNNNNN` is the file's number in decimal, zero-padded to 10 digits, from
1 to 4,294,967,294. Numbers are handed out in increasing order per
directory and never reused, whatever the extension, so a higher number was
published later. Every name that starts with ten digits and a dot keeps its
number taken, whatever follows: a file set aside as
`NNNNNNNNNN.<ext>.damaged` still counts, so that a writer that restarts
does not give its number to a new file. A writer that finds an index run of
no use at open (see "Blob index run") removes it, and the name goes with
it. If that run carries the highest number of the directory, the writer
first writes the number into `LOCK`, as ten decimal digits and a newline at
offset 0, and calls `fsync` on `LOCK`; a writer that opens the store counts
from above the number in `LOCK` as well as from above every name. `LOCK` is
empty until that happens, and anything in it that is not ten digits is no
number. A reader ignores every name that is not exactly ten digits, a dot
and a known extension, and never reads `LOCK`.

## File prelude

Every file starts with these 24 bytes. This layout is the same in every
format version, so that any version can tell a damaged file from a file of
another version.

Offset | Size | Field
---|---|---
0 | 8 | magic: `HRSTTRUN` (tree run), `HRSTBSEG` (blob segment) or `HRSTBIDX` (blob index run)
8 | 4 | format version, `u32`: 1
12 | 4 | reserved
16 | 8 | checksum of bytes 0 to 15

A reader checks, in this order: at least 24 bytes; the magic; the checksum;
the version. A failure of the first three means the file is damaged. An
intact prelude with a version the reader does not know means the file was
written by other code: **the reader refuses to open the store**
(`StoreError::UnsupportedVersion`) and changes nothing on disk. It does not
skip the file, because skipping would hide data, and it does not set it
aside, because the file is not damaged.

## Fanout

Every sorted index in the store is preceded by a fanout over the first byte
of the key: 257 `u32` values followed by 4 reserved bytes, 1,032 bytes in
all. Value `b` (0 to 255) is the number of index entries whose key's first
byte is less than `b`; value 256 is the number of entries. The entries whose
key starts with byte `b` are therefore those at positions `fanout[b]` up to
but not including `fanout[b + 1]`, and a lookup binary-searches only those.

## Tree run

One file of tree records with an index sorted by tree oid.

```
header     64 bytes
fanout     1,032 bytes
index      32 bytes per record, sorted by oid, each oid once
records    one after another, each a multiple of 8 bytes
```

### Tree run header

Offset | Size | Field
---|---|---
0 | 24 | prelude, magic `HRSTTRUN`
24 | 8 | record count, `u64`, at most 2^32 - 1
32 | 8 | length of the whole file in bytes, `u64`
40 | 8 | checksum of fanout and index together
48 | 8 | reserved
56 | 8 | checksum of bytes 24 to 55

The records start at offset 64 + 1,032 + 32 x record count and end at the
end of the file.

### Tree run index entry

Offset | Size | Field
---|---|---
0 | 20 | tree oid (the key)
20 | 4 | length of the record in bytes, `u32`
24 | 8 | offset of the record from the start of the file, `u64`

Records are stored in the order they were inserted, not in oid order: trees
inserted together are read together.

### Tree record

One git tree: its entries in git tree order, each with what a mount needs
beside what git stores. The record is also the unit a server sends to a
node. Its length is a multiple of 8 and at most 2^32 - 8.

```
record header   40 bytes
entry headers   40 bytes per entry, in git tree order
LFS table       32 bytes per entry that has LFS content, in entry order
names           the entry names, back to back, in entry order
padding         0 to 7 zero bytes, to a multiple of 8
```

Record header:

Offset | Size | Field
---|---|---
0 | 8 | checksum of the record from offset 8 to its end, padding included
8 | 20 | the git tree oid this record is the record of
28 | 4 | entry count, `u32`
32 | 4 | LFS table row count, `u32`
36 | 4 | length of the names area in bytes, `u32`

Entry header:

Offset | Size | Field
---|---|---
0 | 8 | size, `u64`: what the mount reports as the file size
8 | 4 | offset of the name in the names area, `u32`
12 | 2 | length of the name in bytes, `u16`
14 | 2 | mode, `u16`: the mode exactly as the git tree object states it
16 | 20 | oid: the blob, tree or (for a gitlink) commit the git tree names
36 | 4 | LFS table row, `u32`, or `0xFFFFFFFF` for an entry with no LFS content

The **size** is the blob's size for a file or symbolic link, the size of the
real content for a file with LFS content, and 0 for a tree or gitlink. The
**mode** is the raw mode (`100644`, `100755`, `120000`, `40000`, `160000`,
and for old trees values such as `100664`); a reader maps it to one of git's
five canonical modes the way git does (`Mode::canonicalize` in hr-core). The
raw mode is kept so that the record can reproduce the git tree object.

An entry has **LFS content** when its blob is a git-lfs pointer that the
mount shows as the content it names. Its row in the LFS table is the 32-byte
SHA-256 of that content; its oid stays the oid of the pointer blob.

A record is valid when all of these hold (`TreeView::parse`):

1. Its length is at least 40, a multiple of 8, and the three counts add up:
   40 + 40 x entries + 32 x LFS rows + names length, plus fewer than 8
   padding bytes that are all zero, is the record length.
2. The checksum matches.
3. Every mode has one of git's four type bits patterns (regular file,
   symbolic link, directory, gitlink).
4. Every entry is a valid tree entry in the sense of hr-core's
   `TreeEntryRef::new`: the name is not empty, is not `.` or `..`, and holds
   no `/` and no NUL; a tree or gitlink has size 0; only a regular file has
   LFS content; the size is at most 2^63 - 1.
5. The encoding is canonical: the names lie back to back in entry order and
   fill the names area exactly; the entries with LFS content use the LFS
   rows 0, 1, 2 and so on in entry order, and every row is used.
6. The entries are strictly increasing in git's tree order: byte order of
   the names, where a tree's name counts as if it ended in `/`.
7. No two entries have the same name. (Rule 6 alone would allow a file `a`
   and a tree `a`, which sort apart.)

Rule 5 means one tree with given sizes has exactly one encoding. A record
that is valid in this sense reproduces its git tree object exactly: for each
entry the mode in octal without leading zeros, a space, the name, a NUL and
the 20 oid bytes. A git tree object that this cannot reproduce (entries out
of order, a zero-padded mode such as `040000`, a name of more than 65,535
bytes) cannot be stored; stock `git fsck` reports the first two as errors.

A lookup by name is a binary search over the entry headers. Because a tree
sorts as if its name ended in `/`, the search first looks for the name as a
file; if that misses, a tree of that name can only sit at or after the
insertion point, so a second search over that tail finds it.

## Blob segment

One file of frames, one frame per blob, with an index sorted by key in its
footer. A segment is complete in itself. A batch insert writes one and a
compaction writes one; a store takes no segment file from anywhere else.

```
prelude    24 bytes, magic HRSTBSEG
frames     one after another, no padding, no gaps
fanout     1,032 bytes
index      64 bytes per frame (a slot), sorted by key, each key once
trailer    64 bytes
```

### Frame

A frame is a 64-byte header followed by the stored bytes. It names its own
id, so it can be checked against its content address without any index, and
it is the unit a server sends for a batch read.

Offset | Size | Field
---|---|---
0 | 4 | magic `HRFR`
4 | 1 | id kind: 0 = git blob oid, 1 = LFS SHA-256
5 | 1 | flags: bit 0 set = the stored bytes are one zstd frame; bit 1 set = they are a chunk table and chunks ("Chunked frame"); both clear = they are the content. At most one of the two is set. Other bits are zero.
6 | 2 | reserved
8 | 32 | id: a SHA-256, or a 20-byte oid followed by 12 zero bytes
40 | 8 | stored length in bytes, `u64`
48 | 8 | content length in bytes, `u64`, at most 2^63 - 1
56 | 8 | pair checksum of header bytes 0 to 55 and the stored bytes (for a chunked frame: and the chunk table, see below)
64 | stored length | the stored bytes

A zstd frame is a single standard zstd frame with the content size in its
frame header, no dictionary and no zstd checksum; that content size equals
the content length field, and nothing follows the frame. With neither flag
the stored length equals the content length. A writer stores content of
64 bytes or less raw, and stores content of up to 262,144 bytes raw when
zstd level 3 does not make it smaller.

A frame that is not chunked holds at most 262,144 bytes of content. A
reader refuses one whose content length field states more, whatever its
stored bytes: such a frame would be decoded whole for every read of a part
of it.

A frame with an unknown kind, an unknown flag bit, both encoding flags set
or non-zero reserved bytes is not a frame of this version and is refused.

### Chunked frame

Flags bit 1 set: the stored bytes are a chunk table followed by chunks. A
writer chunks content longer than 262,144 bytes (256 KiB) and nothing
shorter, so that a read of a range decodes the chunks of the range and not
the blob. Bit 0 is clear in a chunked frame.

```
chunk table   8 bytes, then 16 bytes per chunk
chunks        the stored bytes of each chunk, back to back, no padding
```

Offset | Size | Field
---|---|---
0 | 4 | chunk length, `u32`: bytes of content in every chunk but the last, from 4,096 to 262,144. A writer uses 262,144; shorter chunks exist in tests
4 | 4 | reserved
8 | 16 x n | one entry per chunk; n is the content length divided by the chunk length, rounded up

Chunk entry:

Offset | Size | Field
---|---|---
0 | 8 | bits 0 to 62: offset where the chunk's stored bytes end, from the start of the chunks; bit 63 set = the stored bytes are one zstd frame, clear = they are the chunk's content
8 | 8 | checksum of the chunk's stored bytes

Chunk `i` holds the content from `i` x chunk length on: chunk length bytes,
or what is left for the last chunk. Its stored bytes start where chunk
`i - 1` ends (at 0 for the first). The end offsets do not decrease and the
last equals the length of the chunks area. A raw chunk is exactly as long
as its content; a zstd chunk is one standard zstd frame that declares the
chunk's content length, with no dictionary and no zstd checksum. A writer
stores a chunk raw when zstd level 3 does not make it smaller. The content
length of a chunked frame is at least 1.

**The frame checksum of a chunked frame** (header offset 56) is the pair
checksum of header bytes 0 to 55 and the chunk table, not of all stored
bytes: each chunk is covered by its own checksum in the table, and the
table by the frame checksum. No byte is outside a checksum, and a reader
can check one chunk without reading the others. Every read of a chunked
frame checks the table as a whole (its checksum and its structure): 16
bytes per chunk, the one part of a read's cost that grows with the blob.

### Slot

A slot is one index entry: where the frame of one blob is. The same 64-byte
layout is used in a segment's footer and in an index run.

Offset | Size | Field
---|---|---
0 | 32 | id, as in the frame header
32 | 1 | id kind, as in the frame header
33 | 1 | flags, as in the frame header
34 | 2 | reserved
36 | 4 | segment number, `u32`: 0 in a segment's own footer, the number of the segment that holds the frame in an index run
40 | 8 | offset of the frame header in that segment, `u64`
48 | 8 | stored length, `u64`
56 | 8 | content length, `u64`

The **key** is bytes 0 to 32: the 32 id bytes, then the kind. Slots are
sorted by key as bytes. Putting the id first spreads both kinds evenly over
the fanout.

### Segment trailer

The last 64 bytes of the file.

Offset | Size | Field
---|---|---
0 | 8 | offset where the frames end and the fanout starts, `u64`
8 | 8 | frame count, `u64`, at most 2^32 - 1
16 | 8 | sum of the stored lengths of the slots, `u64`
24 | 8 | sum of the content lengths of the slots, `u64`
32 | 8 | length of the whole file in bytes, `u64`
40 | 8 | checksum of fanout and index together
48 | 8 | checksum of trailer bytes 0 to 47
56 | 8 | end magic `HRSTBEND`

The frames lie from offset 24 to the frames end and tile that range exactly:
sorted by offset, each frame starts where the previous one ends. The two
sums repeat what the slots state. A reader adds up the slots when it opens
the segment and refuses a segment whose trailer states other sums, or whose
slot lengths do not add up in 64 bits.

## Blob index run

The merged index of several segments. It holds nothing that the segments'
own footers do not hold; it exists so that a lookup searches a few tables
instead of one per segment.

```
header     64 bytes
segments   4 bytes per covered segment, ascending, then zero padding to a multiple of 8
fanout     1,032 bytes
index      64 bytes per blob (a slot), sorted by key, each key once
```

Offset | Size | Field
---|---|---
0 | 24 | prelude, magic `HRSTBIDX`
24 | 8 | slot count, `u64`, at most 2^32 - 1
32 | 8 | covered segment count, `u64`
40 | 8 | length of the whole file in bytes, `u64`
48 | 8 | checksum of everything after the header
56 | 8 | checksum of bytes 24 to 55

The index run **covers** the segments whose numbers it lists: it has a slot
for every key in them, and one slot per key. When two covered segments hold
the same key, the slot points into the highest-numbered one, whether or
not its frame there passes its checks. The other copy has no slot
in any index run. A reader that finds the frame a slot names damaged
therefore searches the footers of the other segments, newest first, before
it reports the blob as corrupt (see "What is verified, and when").

**Which index runs are in use.** A store has zero or more index runs in
use, and no two of them cover the same segment. Taken from the highest
number down, an intact index run is in use when every segment it covers
exists and none of them is covered by a run already taken. Every other
index run is a leftover and is not used at all: a run that a newer one
replaced covers segments the newer one covers, and a run that lists a
segment that no longer exists cannot answer for it. A segment no run in use
covers is searched through its own footer.

**Tiers.** A lookup searches the index runs in use, the one with the most
slots first, then the uncovered segments. A tiered compaction keeps the
runs geometric in size: its new run takes in the existing runs from the
smallest up for as long as the next one has fewer than twice the slots
taken so far (the frames of the uncovered segments count as taken from the
start). The number of runs is then logarithmic in the number of blobs, and
a slot is rewritten a logarithmic number of times.

## How files appear and disappear

**Publishing a file.** The writer creates `tmp-<pid>-<n>.<ext>`, writes the
whole file, calls `fsync` on it, opens and maps it, renames it to its final
name, and calls `fsync` on the directory. A batch is acknowledged only after
the last step. So a file with a final name is complete, and a crash leaves
either the complete file or a `tmp-` file with a prefix of it.

**When a step fails.** Every step before the rename can fail for a reason
of the writing process: the disk is full, the process is out of descriptors
or of mappings. The writer then removes its temporary file, and the store is
as it was: nothing has a final name, nothing is visible. That is why the
file is mapped before it is renamed and not after. A rename that fails
leaves the same. After the rename one step is left, the `fsync` of the
directory. If it fails, the file has its final name, is not known to be
durable, and is not in the writer's set of files. The writer returns the
error and writes nothing more through that handle (`StoreError::Unsynced`);
it keeps reading. The next open reads the directory and takes what is
there. So a run with a final name is always known to the writer that goes
on writing, which the comparison behind "one tree has one record" needs.
For segments there is the exception stated under "Blob compaction". The
directory `fsync` is made on a descriptor that the writer opened when it
opened the store and keeps: nothing is opened after a rename, so a process
that is out of descriptors can still make the sync.

**Who sees a file when.** A reader that shares the writer's handle sees a
file when the writer has swapped it into its set, after the directory
`fsync`. A reader that opened the directory itself sees a file from its
rename on, which is before that `fsync`: what such a reader read can be
gone after a power loss, and then reads as missing.

**A tree batch** is one run. **A blob batch** is one segment.

**A new store directory.** A writer that creates the store directory, or
directories above it, syncs the parent of each directory it created before
it publishes anything, and syncs the store directory after creating `LOCK`.
A batch acknowledged in a new store therefore does not sit in a directory
that a power loss can remove.

**Tree compaction** writes one run that holds a record for every tree of
the runs it merges, publishes it, and then removes the merged runs. Every
record is checked before it is copied (its checksum, and that it is the
record of the tree its index entry names). For a tree in several of the
merged runs, the copy from the highest-numbered run that passes is the one
kept. A tree whose every copy fails is left out of the new run: it then
reads as missing, not as corrupt, and inserting it again repairs it. The
compaction reports how many copies it dropped as damaged and how many trees
it lost that way.

**Blob compaction** works on the segments **in play**: those no index run
covers, and those covered by the index runs it replaces (every index run
for a full compaction; the young ones chosen by the tier rule for a tiered
one). It writes zero or more new segments holding the frames of the small
segments in play, leaving out a frame whose blob another segment keeps
intact and a frame that fails its checksum, then one index run covering the
segments in play that remain and the new ones. The slots of that index run
come from the footers of those segments, not from the index runs it
replaces. It publishes the segments first and the index run second, with
one directory `fsync` after both, then removes the replaced index runs,
then the merged segments. Every frame of a merged segment is read, also
one that is not copied, and the compaction counts each damaged one as
dropped for damage, never as a duplicate. A blob whose every copy was
damaged is then missing and not corrupt. Segments and
index runs outside its play are not written or removed, and are read only
to look for an intact copy of a frame that is about to be left out. A
compaction whose rename fails after it renamed some of its new segments
leaves those under their final names: they hold copies of frames whose
segments stay, the duplicates of the list below.

**After a crash** the directory can therefore hold, beside the files of
every acknowledged batch:

- `tmp-` files: removed by the next writer, ignored by readers;
- a merged run next to the runs it replaced, or new segments next to the
  segments they replaced: harmless duplicates, since equal keys have equal
  content; a later compaction that has them in play removes them;
- a new index run next to the runs it replaced: each replaced run covers a
  segment the new one covers, or a segment that is gone, so it is not in
  use, and the next writer removes it (its number stays taken; see
  "Directories and file names"). One case differs: a replaced run
  whose segments were ALL merged away, when those segments are still there.
  It covers nothing the new run covers, so it stays in use over duplicate
  frames until a later compaction takes it in.

A final name over a file that fails its checks cannot come from a crash
under the rules above (it would need a file system that makes a rename
durable before the data it was told to sync). It is treated as damage: a
writer renames the file to `<name>.damaged`, a reader ignores it, and both
report it (`Recovery`). The ids that were only in that file are then
missing, not wrong.

**Immutability.** No code writes to a file after it has its final name.
Readers map files and rely on this. A reader that has a file mapped keeps
reading it after the writer has removed it.

**One writer.** A writer holds an exclusive `flock` on `LOCK` for as long as
it has the store open. A writer that finds the lock held tries again for up
to 200 ms before it reports the store as locked: a child process holds a
copy of its parent's open files from its creation until it has started its
program, so a store that was just closed can look locked for a moment.
Readers take no lock. A reader in another process lists the directory; if a
file vanishes between the listing and the open (a compaction removed it),
the reader lists again. A reader that refreshes keeps a file it has open
only while its name still leads to the same file (device and inode number):
a store directory that was removed and made again starts its numbers anew.

**A listing is the directory at one moment.** A compaction gives a new
file its name and then removes the files it replaces. A listing made with
several `getdents64` calls can miss the new file, renamed in behind its
position, and also the replaced files, removed ahead of it; nothing fails
then, and the reader would hold neither. So the directory is listed with
one call into a buffer that holds all of it: the kernel holds the
directory's lock for the length of a `getdents64` call, and every create,
rename and unlink in the directory takes that lock exclusively. A second
call that returns nothing confirms that the first reached the end. This
holds on Linux for file systems that fill the caller's buffer in one call
(ext4, XFS, Btrfs, tmpfs). A file system that hands a directory out in
pieces whatever the buffer is listed in pieces, after three attempts, and
the guarantee is not given there; on other systems the standard library
lists, in pieces.

## What is verified, and when

What | When | On failure
---|---|---
Prelude, header or trailer, fanout and index of every file | When the file is opened | The file is damaged (see above), or the open is refused for an unknown version
A tree record: its length fields and its checksum | On every read | `CorruptRecord` naming the tree oid and the run
A tree record: all seven validity rules | Before it is inserted, and on its first read in a process | The insert is refused; `CorruptRecord`
A tree record names the oid the index entry has | On every read | `CorruptRecord`
A frame: magic, fields, frame checksum, and that id, flags and lengths equal the slot's | On every read, and before a length is handed out (`info`) | `CorruptFrame` naming the id and the segment; `info` answers `None`
The structure of a chunk table (counts, offsets in order, raw chunk lengths) | On every read of a chunked frame | `CorruptFrame`
A chunk's checksum | On every read that decodes the chunk; for every chunk when the frame is handed out whole (`frame`), copied by a compaction or received (`add_frame`) | `CorruptFrame`
A zstd frame or chunk decodes to exactly its content length | On every read that decodes it | `CorruptFrame`
A tree record a compaction copies: checksum and key | At every compaction | The copy is dropped; see "Tree compaction"
Every frame of a segment a blob compaction merges: every stored byte | At every compaction that has it in play | The frame is not copied; see "Blob compaction"
A tree record's entries hash (SHA-1, as a git tree object) to its oid | Before it is inserted; on request (`verify`) | The insert is refused: `HashMismatch`
Blob content hashes to its id (SHA-1 as a git blob, `blob <length>\0` + content; SHA-256 for LFS) | Before it is inserted, for content and for frames received; on request (`verify`) | The insert is refused
The sums of a segment trailer equal the sums over its slots | When the segment is opened | The file is damaged

An id that no index names is `Missing`. An id that an index names and whose
bytes fail a check is corrupt. The two are never confused, with two stated
exceptions. When a whole file is damaged, the ids that were only in it are
missing, and the damage is reported once, at open. And an index is checked
when its file is opened: a key that changes in a mapped index afterwards
no longer names its id, which then reads as missing. No change in an index
after open makes a read return other bytes or another length: a slot's
offset, lengths and flags are compared with the frame on every read.

A record or frame is checked every time it is read, not once. Bytes that
change under an open store (a bad block read back into the page cache) are
therefore an error on the next read, the same as bytes found damaged at the
first.

Sizes and LFS ids in a tree record are not covered by the git tree hash.
They are the supplier's word, protected in the store by the record checksum.
If a record offered for a tree differs from the record already held for it,
the insert is refused (`Conflict`). The comparison is made when the record
is added to a batch and again, under the lock that publishes, when the
batch is committed and anything was published since the batch was started;
a commit that finds a difference publishes nothing. Two batches that hold
the same record for a tree both commit; a compaction merges the copies.

A damaged record or frame is repaired by inserting it again: the insert does
not treat a damaged copy as present (the record's checksum is checked, and
for a frame every stored byte), the new copy lands in a newer file, and
readers fall through from the damaged copy to the intact one. A compaction
that merges both keeps the intact copy and reports the other as dropped.
For blobs an index run names one copy; which one, and how a reader reaches
the other, is stated under "Blob index run".

## Limits

- 2^32 - 1 records per run, frames per segment, slots per index run, and
  files per store directory over its lifetime.
- A tree record is at most 2^32 - 8 bytes; a name at most 65,535 bytes.
- Content and stored lengths are 64-bit; content is at most 2^63 - 1 bytes.
- A frame that is not chunked, and a chunk, hold at most 2^18 bytes of
  content.
- A file must fit the address space: it is mapped whole.
