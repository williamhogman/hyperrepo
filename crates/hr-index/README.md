# hr-index

A native reader and writer for the git index file. A new worktree gets its
index from this crate in milliseconds, without running git.
The crate depends on `hr-core` (object ids, modes, path rules, the stat words)
and on two outside crates: `thiserror` and `sha1`.

Status: Proposed, in the sense of [the docs rules](../../docs/rules/docs.md).
The design basis is [the reconciled architecture](../../docs/design/01-architecture.md),
section 7.3, and the two spikes
[store-formats](../../spikes/store-formats/SUMMARY.md) and
[git-index-contract](../../spikes/git-index-contract/SUMMARY.md).

## Why this crate may write a file that git owns

R-ENG-GIT-OWNS-GIT-STATE allows code to produce a format git reads only if its
output is compared with stock git's, byte for byte or field for field, on every
change. That comparison is this crate's test suite. Nothing here is trusted
because it was read in git's source: every line of the tables on what is
produced and what is parsed names the test that asks the `git` binary. The
table of what the reader refuses names unit tests where no git command writes
the case; a refusal fails closed.

The writer is used once per worktree, before the worktree is live. After that
only stock git changes the index.

## Qualified git version

git 2.56.0 on Linux 6.12 (x86_64), Linux 6.12, 2026-11-22: the suite as it
stands, 107 tests passed and 7 benchmarks ignored, twice. The
repositories of the git tests were on tmpfs (the box's `/tmp`). Before that
the suite of 2026-11-19 ran on git 2.53.0 on macOS 26.5 (arm64); the tests
added since have not run there. The byte strings quoted in unit tests were
taken from git 2.53.
[measured: `cargo test --locked -p hr-index`, 2026-11-22, Linux 6.12]

**A git upgrade must be requalified before it reaches a node.** Rerun the
equality suite with the new binary first in `PATH`:

```sh
cargo test -p hr-index
```

Every test that starts with `git_` runs the stock binary. If one fails, git
changed what it writes or accepts, and the tables below and the writer must
follow before the upgrade ships. `default_extensions_of_stock_git` fails first
when git starts to write an extension by default.

## What the writer produces

The caller walks a commit depth first, each tree in git's tree order, and calls
`enter_tree`, `entry` and `leave_tree`. That walk visits files in index order,
so the writer sorts nothing and builds no path map. It counts the entries below
each directory itself: tree records in the store do not carry such counts, and
a count the writer derives cannot disagree with the entries it wrote.

Feature | Produced | Checked against git by
---|---|---
Format version 4 (prefix-compressed paths) | yes, the only version written | `git_equality`: every fixture
Format versions 2 and 3 | no | not applicable
Entry stat words | any nine words the caller gives; `ZERO_STAT` is what `git read-tree` stores | `git_stat`: all ten words of every entry
Entry modes 100644, 100755, 120000, 160000 | yes | `executables_symlinks_and_gitlinks`
Entry flags | none: stage 0, no assume-valid, no extended flags | `git_equality`
Paths of 4095 bytes and more | yes: the length bits saturate at 0xfff | `long_shared_prefixes_and_long_paths`
Cache-tree (`TREE`) | always, every record valid, subtrees in git's order (name length, then bytes) | `git_equality`: the bytes, tree ids included. `git write-tree` in `git_fsmonitor` shows that git trusts the tree; it would not notice a wrong id
Fsmonitor (`FSMN`) version 2 | optional: a caller token; every entry valid except the gitlinks, which stock git never marks valid. The bitmap is built the way git's `ewah_set` builds it | `git_fsmonitor`: byte equality after `git update-index --force-write`, without gitlinks and with them in ten patterns (`gitlinks_are_entries_git_checks_itself`)
Any other extension | no | not applicable
Trailer | SHA-1 of the content, or 20 zero bytes (`index.skipHash=true`) | `git_equality`, `git_stat`: both

So a written file is the header, the entries, `TREE`, `FSMN` if a token was
given, and the trailer. That is what stock git writes for a worktree until it
adds an untracked cache: a worktree sets neither
`index.recordEndOfIndexEntries` nor `index.threads`, the two settings that
make git write `EOIE` and `IEOT`.

Both trailers are written because the decision between them is not made:
[ADR 0019](../../docs/adr/0019-hyperrepo-writes-the-first-index-natively.md)
pins `index.skipHash=true`, and the product passes `Trailer::Zero`. The
change that removes that pin decides whether `Trailer::Sha1` gets a caller or
goes.

Three names of the write interface choose nothing: `WriteVersion` has one
value, `Tail::raw` is a list that can only be empty, and
`Tail::end_of_index_entries` must be `false` (`true` is refused with
`WriteError::EndOfIndexEntries`). They are there because
`crates/hr-worktree/src/template.rs` names them in its two calls
(`writer.begin(WriteVersion::V4, ..)` and a `Tail` literal), and a change to
this crate alone may not break that file. When those two calls drop them, the
three names go.

The writer refuses, with a typed error: an invalid name, a path stock git
would not put in an index (next section), an entry with the all-zero object
id (the section after it), a tree passed as an entry, an entry that does not
sort after the previous one (a walk in the wrong order, or a path twice), a
directory entered twice, unbalanced enter and leave, an empty fsmonitor token
or one with a NUL byte, more entries than the 32-bit count states, and any
part that does not fit its 32-bit size field.

The 32-bit limits are tested without 4 GiB of data. The entry counter is set
by hand (`the_entry_count_stops_at_32_bits`). Every size field is made by one
conversion, which is tested on lengths (`a_size_field_does_not_wrap`), and
the code that fills a size in is run on a part one byte too large
(`a_part_one_byte_too_large_is_refused_where_its_size_is_filled_in`): 4 GiB
of zero pages that are never touched, so the test costs address space and no
memory. On a host that does not hand out that much address space the test
prints that it did not run and passes; no such part can exist there.

It does not detect a file and a directory of the same name in one tree (`a`
and `a/b`) unless that also breaks the order. Git's own index reader does not
either. Trees that come out of ingest are valid git trees, where it cannot
happen.

## Names stock git refuses in an index

A tree object can hold any name without a `/`. Git checks a path when an
entry enters an index (`verify_path` in `read-cache.c`) and never again: a
checkout trusts the index it reads. For a writer that is not git this means:
a native index with `.git/hooks/pre-commit` in it is checked out by
`git restore` into the git directory. For such a commit `git read-tree`
fails, so there is no index of stock git to be equal to (INV-INDEX-EQUIV) and
no plain checkout. The writer refuses what git refuses, with
`WriteError::GitRefuses` and the rule (`NameRule`), or with
`WriteError::Name` for the names `hr_core::path::validate_name` refuses.

Refused | For | Where the rule is
---|---|---
A component `.git` in any letter case | every entry at or below it, and the directory itself | `hr_core::path::validate_name`
A component Windows would resolve to `.git`: `.git` or `git~1`, then spaces and dots, then the end of the component, a `:` or a `\`; at the start of the component or after a `\` in it | every entry at or below it | `hr_core::path::judge`, `NameRule::DotGit`
A name Windows would resolve to `.gitmodules`: that name, `gitmod~1` to `gitmod~4` or a short name made from `gi7eba`, then spaces and dots, then the end of the path or a `:` | a symbolic link of that name; a symbolic link below a directory of that name when the name goes on with a `:` | `hr_core::path::judge`, `NameRule::GitmodulesLink`
A directory `.gitmodules` in any letter case | every symbolic link below it | `hr_core::path::judge`, `NameRule::GitmodulesLink`

The rules have one home, `hr-core`. This crate applies them to the walk: it
keeps what the open directories mean for the entries below them, and names
the rule an entry breaks in its error (`src/name.rs`).

A `\` that is the first byte of a component separates nothing for git, so
`\.git` is an ordinary name and `x\.git` is not. A directory is judged by
the entries below it, as in git: an empty tree named `git~1` is entered and
left without an error. The one exception is `.git`, which `hr-core` refuses
for every tree entry, also for an empty tree, where git would not look.

These are git's rules with its default settings on Linux: `core.protectNTFS`
on, `core.protectHFS` off. `tests/git_names.rs` puts 77 names in eight places
of a tree (file, link, gitlink, in a directory, as a directory above a file
or a link) and requires, case by case, that the writer refuses where
`git read-tree` fails and writes git's bytes where it succeeds; on Linux it
also checks that git without any setting answers the same.

Which settings a worktree runs with is not decided by any document, and
`docs/open-questions.md` has no entry for it yet: an entry is needed, and a
change to this crate alone may not add it. A worktree's git configuration
pins neither setting (`crates/hr-worktree/src/gitdir.rs`, read and not run),
so today the defaults are what stock git applies there, and the writer
following them is an agent default (Proposed). If a repository sets
`core.protectNTFS=false`, stock git indexes `git~1` and the writer still
refuses it. If one sets `core.protectHFS=true`, stock git refuses
`.g\u{200c}it` and its kin and the writer indexes them. The entry has to
ask which settings the product pins, and whether ingest should refuse such a
commit before it reaches a worktree. `hr-core` records the same point from
its side.

## The all-zero object id

Stock git does not write an index that holds an entry with the all-zero
object id ("cache entry has null sha1"). A tree can hold one (`git mktree
--missing` makes it), and for a gitlink nothing ever reads the commit it
names. For such a commit `git read-tree` fails, so there is no index of
stock git to be equal to (INV-INDEX-EQUIV). Stock git reads an index with
such an entry and, unless `GIT_ALLOW_NULL_SHA1` is set, writes no index
that still holds it among the file's own entries: `git add` of another path
fails and leaves the file as it was, in a worktree whose creation would
have reported success, and a command that drops or replaces the entry
(`git rm --cached`) writes the index
[measured: stock git 2.56.0, each command on a copy of such an index, 2026-11-24, Linux 6.12].
So does one that folds the directory of a regular file with that id into a
sparse directory (`git sparse-checkout set --cone --sparse-index`): the
file then names only the tree, git still lists the entry, and `git add` and
`git commit` succeed
[measured: stock git 2.56.0 on an index of the writer with the check taken out, 2026-11-24, Linux 6.12].
So the writer refuses the entry, whatever its mode, with
`WriteError::NullId`.
`an_entry_with_the_all_zero_id_is_refused_where_git_refuses_it` asks the
binary for four modes in two places and requires git's bytes for the id
next to it; `stock_git_reads_an_index_with_the_all_zero_id_and_does_not_write_it`
shows what git does with such an index.

The id of a tree is not judged that way. The caller reports what a tree
holds, so it had the object; a gitlink is the one entry whose object nothing
reads. The reader accepts an entry with the all-zero id: stock git reads
one, and writes one when `GIT_ALLOW_NULL_SHA1` is set (the same test).

The refusal is in the writer, the last place before the file exists.
Whether `hr_core::TreeEntryRef::new` or ingest should refuse such a tree
entry earlier is not decided here.

## What the reader parses

`Index::parse` validates a whole file once and returns borrowed views. The
reader is strict: it accepts what stock git writes and refuses encodings git
would tolerate.

A file the reader accepts is one whose entries stock git reads as the reader
does. Git has two ways to the entries: one after the other, as the reader
goes, and, with `index.threads` of 3 or more, in blocks that start at the
offsets the entry offset table (`IEOT`) gives. Git does not compare the two.
So the reader checks the table against the entries it read: every block
starts where its first entry starts, that entry takes no bytes from the path
before it, and the blocks hold all the entries. For a table that does not
fit, stock git lists other entries with exit 0, or fails
(`an_offset_table_that_does_not_fit_the_entries_is_refused` shows both and
requires the reader's refusal).

One part of a file is not judged by the rule for entries: the name of a
cache-tree record. Git checks the path of an entry and never
the name of a directory without entries, so for a commit that holds an empty
tree named `.git`, `.` or `..`, `git read-tree` and `git reset --hard` write
a record of that name and stock git reads it back
(`a_cache_tree_record_of_an_empty_tree_is_read_whatever_its_name`). The
path of every entry is still checked in full, so no entry can lie below such
a name. For a tree entry named `a/b`, which `git hash-object -t tree
--literally` writes, git writes a record named `a/b` and reads it back, so
the reader reads a name that holds a `/`
(`a_cache_tree_record_whose_name_holds_a_slash_is_read`).
`check_cache_tree` can compare such a record with the wrong directory (its
doc comment). The reader's own rule for a name is that it is not empty; git
refuses a tree entry with an empty name (the same test).

The reader accounts for every byte of an accepted file except the payloads
of the extensions it keeps as opaque bytes: `UNTR`, `REUC` and any other
optional extension it does not know. None of those says where an entry is.
For a file the writer can write, writing again what the reader found gives
back the same file (`rewrite` in the tests).

Feature | Parsed | Checked against git by
---|---|---
Versions 2, 3 and 4 | yes | `git_equality`, `extended_flags_in_version_3_and_4`
Trailer | verified when it is a SHA-1; reported as `Checksum::Skipped` when all zero | `git_equality`
Entries | all ten words, object id, path; strict order by path then stage; path validity; padding | `git_equality`, `git_stat`
Flags: assume-valid, stage, skip-worktree, intent-to-add | yes, exposed for a doctor command | `extended_flags_in_version_3_and_4`, `conflict_stages_and_resolve_undo`
Cache-tree (`TREE`) | yes, including invalidated records and records of empty trees of any name; `check_cache_tree` compares counts with the entries | `conflict_stages_and_resolve_undo`, `the_reader_understands_what_git_writes_next`, `a_cache_tree_record_of_an_empty_tree_is_read_whatever_its_name`, `a_cache_tree_record_whose_name_holds_a_slash_is_read`
Entries in blocks and their offset table (`index.threads`, `IEOT`) | yes: one run of entries, and the table checked against it | `index_threads_move_the_end_of_the_entries`, `an_offset_table_that_does_not_fit_the_entries_is_refused`, `accepted_mutants_list_the_same_entries_as_git_with_threads`
Fsmonitor (`FSMN`) version 2 | yes: token and the EWAH bitmap of entries git will check itself | `dirty_bits_written_by_git_are_read_back` against `git ls-files -f`
End of index entries (`EOIE`) | yes: offset and header hash verified, must be last | `git_equality`
`UNTR`, `REUC`, any other signature that starts with an upper-case letter | kept as opaque bytes, in file order | `untracked_cache_is_kept_as_opaque_bytes`, `conflict_stages_and_resolve_undo`, `default_extensions_of_stock_git`

The reader reads more than the writer writes, because stock git writes more
into a live worktree: version 2 and 3, flags, stages, `EOIE`, `IEOT`, `UNTR`,
`REUC`. Every commit of `git_equality` is read back from git's own file in
eight configurations (both versions, both trailers, with and without
`EOIE`); the writer's bytes are compared in the two it writes. The reader
keeps its full EWAH decoder for the same reason it checks everything else:
an fsmonitor extension that git wrote with entries to re-check must be read
or refused, not skipped.

**Cost.** `Index::parse` takes time in proportion to the length of the file,
whatever the paths are. A version 4 entry stores only what its path adds to
the path before it, so a small file can hold long paths: 200,000 entries
that each add one byte are 13 MB of file and 20 GB of paths. The reader
checks each path from its first new byte on, looking back five bytes (no
name it refuses for its spelling is longer than four), and reads that file in
11 ms. With a check of every path from its first byte the same parse took
25 s (the test run on the crate with that one function changed back, in fix
round 2).

The five bytes are held by two tests. A path the check of the whole path
accepts passes the short check, so it is never read from its first byte
(`a_path_is_checked_from_its_kept_prefix_on`, and the property next to it).
And 100,000 paths of 100,000 bytes each that keep a start ending in `x.git`,
`/.git`, `/..` or `/` are read in 6.4 to 6.6 ms
(`paths_that_keep_a_long_start_are_read_in_time_proportional_to_the_file`).
With a look back of four bytes the first of those shapes took 7.1 s and
both tests failed (run in fix round 3, on the crate with that one constant
changed).

What pays for the length of the paths is what reads them. On the file of
200,000 growing paths, with a cache-tree (`read_growing_paths` in
`tests/bench.rs`, one round each): the parse 11 ms, the cursor without a
look at the paths 12 ms, the cursor with every path read 6.0 s,
`check_cache_tree` 12.1 s. With half the entries the last two take 1.5 s
and 3.0 s: a quarter. So `check_cache_tree` is not for a file from an
untrusted writer as it stands; it has no caller outside the tests.
[measured: the two tests named above and `read_growing_paths`, 2026-11-22, Linux 6.12, test profile, load 7]

`check_cache_tree` does not check tree ids. That needs the object store and
belongs to the caller. No git command of the suite checks them either: with
two ids swapped, `git write-tree`, `diff-index --cached`, `status` and `fsck`
all accept the index. The byte comparison with `git read-tree` is the check
of the ids the writer was given.

`check_cache_tree` keeps each directory that holds an entry once, with its
own name and its parent, and no full paths: 109 bytes for each directory of a
chain 2,000 and 8,000 deep (`tests/cache_tree_memory.rs`, counted by the
test's own allocator). A simpler version, two maps keyed by full paths, is
the model of a property test (`check_cache_tree_matches_the_model`): right
trees and trees damaged in one or two places get the same verdict from both.
[measured: `tests/cache_tree_memory.rs`, 2026-11-22, Linux 6.12, test profile]

## What the reader refuses

Refused | Error | Why
---|---|---
Split index (`link` extension) | `ExtensionError::Mandatory` | Never used: a split index with `index.skipHash` empties the index in git 2.53. Test: `a_split_index_is_refused`
Sparse index (`sdir` extension, entries with mode 40000) | `EntryError::Mode` at the first directory entry | R-ENG-NO-HIDDEN-GIT-MODES. Test: `a_sparse_index_is_refused`
Any other extension whose signature does not start with `A` to `Z` | `ExtensionError::Mandatory` | Git's own rule for extensions a reader must understand. Test: `extension_errors`, without git
Fsmonitor extension version 1 | `FsmonitorError::Version` | Git reads it and does not write it. Test: `extension_errors`, without git
Format versions other than 2, 3, 4 | `ReadError::Version` | Git's own rule. Test: `header_and_trailer_errors`, without git
A wrong checksum | `ReadError::Checksum` | R-ENG-FAIL-CLOSED
A SHA-256 repository's index | `ReadError::Checksum` | The file does not say which hash it uses. Test: `a_sha256_index_is_refused`. With `index.skipHash` there is no checksum to fail on, so never hand this reader such a file
Entries out of order, invalid paths, unknown extended flag bits, non-zero padding, length bits that disagree with the path, extended flags in version 2 | `ReadError::Entry` | Git does not write them. Test: `entry_errors`, without git
A fsmonitor bitmap that covers more entries than the index has | `FsmonitorError::BeyondEntries` | Git aborts on such a file (`BUG: fsmonitor.c:27` with git 2.56, run by a review, not by this suite). Test: `fsmonitor_must_fit_the_entries`
A fsmonitor bitmap whose words stand for more than 2^64 bits | `EwahError::TooManyBits` | The position of a bit after them has no value. Test: `runs_past_the_last_bit_position_are_refused`, on 512 MiB of bitmap, the smallest that can do it
An entry offset table (`IEOT`) that does not fit the entries: a block that starts elsewhere than its first entry, a first entry of a block that continues the path before it, a sum of counts that is not the entry count, another table version, a payload that is not whole blocks | `OffsetTableError` | Git with `index.threads` of 3 or more reads other entries from it. Tests: `the_offset_table_must_fit_the_entries`, `an_offset_table_that_does_not_fit_the_entries_is_refused` (with git)
A second `TREE`, `FSMN` or `IEOT` | `ExtensionError::Duplicate` | Git does not write them. Tests: `extension_errors`, `the_offset_table_must_fit_the_entries`
Anything after an `EOIE`, a second `EOIE` included | `EoieError::NotLast` | Git writes it last and looks for it only there. Test: `end_of_index_entries_is_verified`
Cache-tree subtrees out of order; a subtree name that is empty; bytes after the last cache-tree record | `ReadError::Extension` | Git does not write them. Test: `malformed_payloads_are_refused`, without git

## Stat data: what git stores on macOS and on Linux

Git fills the ten words the same way on both (`fill_stat_data`): ctime and
mtime seconds, ctime and mtime nanoseconds, `st_dev`, `st_ino`, the mode, uid,
gid and size, each cut to 32 bits (a size that is not zero and whose low 32
bits are zero is stored as 0x80000000, `hr_core::index_size`). Nanoseconds and `st_dev` are stored but not
compared by the packaged builds of either platform (no `USE_NSEC`, no
`USE_STDEV`); the spike measured that on Linux.

`hr_core::StatFields::index_stat` gives the words of the stat contract:
nanoseconds zero and dev zero. A real file system reports other values for
those three words, so `git_stat` takes them from `lstat` and everything else
through `index_stat`. With that the native index for a stock checkout is the
same file, byte for byte, as the one git wrote after `git update-index
--refresh`, and stock git then reports the work tree clean after one `lstat`
per entry and no content read (trace2 counters `refresh/sum_lstat` and
`refresh/sum_scan`). The test also shifts one inode number by one and requires
git to read exactly that file: the counters can fail. For git's default
format, version 2, the same words are compared with what the reader finds in
git's file.

On a snapshot mount the same comparison has to be made with `dev` left out,
because the mount's device number is not part of the contract. That run needs
a mount and Linux, and is not in this crate.

## Where things are in a written file

A template is delivered by copying an index and overwriting two places of
fixed length in the copy: the fsmonitor token, and a path inside the
untracked cache stock git added. The caller finds both once, when it stores
the template, with the full parse: `Index::parse`, then `Index::extensions`,
`Extension::offset` (where a payload starts in the file) and
`Fsmonitor::TOKEN_OFFSET` (where the token starts in the `FSMN` payload).
`hr-worktree` does exactly that and keeps the offsets in the template's
header.

Overwriting in place is only right in a file with a zero trailer. The round
trip property patches a token of the same length into such a file and reads
it back; with a SHA-1 trailer the same patch is refused as
`ReadError::Checksum`. The crate has no call that seals a patched file again.

An index stock git rewrote need not have its extensions where the native one
had them: with `index.threads` git writes the entries in blocks and starts
the path compression of version 4 again at each block, 18 bytes more for 150
entries in two blocks (`index_threads_move_the_end_of_the_entries`). So the
offsets are found by a parse of the file at hand, never carried over.

## Tests

File | What it checks
---|---
`tests/git_equality.rs` | Native bytes equal `git read-tree` for nine commit shapes and random trees with both trailers; the reader on git's own file in eight configurations; git's defaults pinned
`tests/git_stat.rs` | Real stat data: fields and bytes equal git's index after a checkout, with both trailers; git reads no content with the native index; the reader on git's version 2 file
`tests/git_fsmonitor.rs` | Git trusts a native index with a token: one hook call, zero `lstat`; byte equality after git rewrites it, with and without gitlinks; the reader on git's next index
`tests/git_names.rs` | The names stock git refuses in an index: the writer refuses the same ones and writes git's bytes for the rest. The all-zero object id, which git refuses in an entry
`tests/git_reader.rs` | The reader on states the writer never produces (flags, stages, blocks of entries and their offset table, opaque extensions, cache-tree records of empty trees named `.git`, `.`, `..` and `a/b`), and on the formats it refuses
`tests/roundtrip.rs` | Property tests against a nested-map model: reader of writer, writer of reader, damage detection, the reader's offsets, a token patched in place with and without a checksum, version 2 written from the model
`tests/review_adversarial.rs` | The correctness review's harness: adversarial trees against `git mktree`, `git fsck` of the native SHA-1 trailer (with a test that the step fails on a wrong trailer), a mutational fuzz loop over the reader, accepted mutants against git's own listing with and without threads, and the time of a parse of growing paths and of paths that keep a long start
`tests/cache_tree_memory.rs` | `check_cache_tree` needs memory in proportion to the directories, counted by an allocator
unit tests in `src/` | Every error kind of reader and writer; the code that fills a size in, on a part one byte too large; varint against a model; the EWAH reader and the bitmap builder against a model; `check_cache_tree` against a simpler version; the path check from a kept prefix against the check of the whole path

Property tests run from a fixed seed (`PROPTEST_RNG_SEED` and `PROPTEST_CASES`
override it). Every git test builds its own repository in a temporary directory
with an emptied environment and removes it afterwards.

## Benchmarks

```sh
cargo test -p hr-index --release --test bench -- --ignored --nocapture --test-threads 1
```

prints `RESULT` lines for a synthetic tree of 100,000 files in 13,010
directories: the writer with each trailer with stock `git read-tree` of the
same commit as the control arm (and a byte comparison in the same run), the
writer at 10,000, 100,000 and 1,000,000 entries, the reader, the name rules
alone on the names of that tree (`name_rules_100k`), and the parts of the
reader on a file of growing paths (`read_growing_paths`).

Taken on the macOS development host (Apple M5 Max, arm64, release build, one
thread, load average 5, so indications and no threshold may be set from
them), 2026-11-19, before the writer applied the name rules:

Measure | Value
---|---
Write, version 4, no hash, zero stat words, 100,000 entries | 2.8 to 3.6 ms (29 to 36 ns per entry, linear to 1,000,000)
The same with the stat contract computed per entry | 10.1 ms (100 ns per entry); 101 ms at 1,000,000
Write with the SHA-1 trailer | 5.2 ms
Parse with full validation | 4.2 ms (6.7 ms with a SHA-1 trailer)
Stock `git read-tree` of the same commit, same run | 285 ms; the native write is 0.010 of it
Token offset by full parse, once when a template is stored | 3.7 ms at 100,000 entries, 37 ms at 1,000,000

The stat words are the larger part of a write that computes them (one
BLAKE3 path hash and one XXH3 per file in `hr-core`): 6.5 ms of 10.1 ms. A
per-commit template pays it once. `tests/review_perf.rs` is the performance
review's harness and prints the lines above together.
[measured: `tests/bench.rs`, `tests/review_perf.rs`, 2026-11-19, macOS arm64]

On Linux only the test profile was built (the workspace's `opt-level = 1`),
on Linux 6.12, a shared machine: indications, and not comparable with the
table above. 2026-11-22, same command without `--release`, load 7 to 8,
after fix round 3:

Measure, 100,000 entries, test profile | Value
---|---
Write, no hash, zero stat words | 14.1 ms; stock `git read-tree` of the same commit in the same run 239 ms, ratio 0.059
Write with the SHA-1 trailer | 18.3 ms; `git read-tree` 257 ms
Write with a token, no hash | 14.1 to 15.4 ms; 153, 154 and 156 ns per entry at 10,000, 100,000 and 1,000,000 entries
The same with the stat contract computed per entry | 30.1 ms
Parse with full validation | 8.0 ms (12.1 ms with a SHA-1 trailer)
Walk of a parsed index | 5.9 ms
`check_cache_tree` | 16.2 ms
The name rules alone, 113,010 names | 1.26 ms, 11.1 ns per name

The write pays for the name rules: one call of `hr_core::path::judge` for
each directory and each entry, which is one more pass over the name to look
for a `\`. Timed alone on the names of this tree it is 11.1 ns for each name
in the test profile (`name_rules_100k`): 1.3 ms for the tree, beside the
14 ms of a write. No release build has measured it.
[measured: `tests/bench.rs`, 2026-11-22, Linux 6.12 x86_64, test profile]

## Not in this crate

- Writing an index to disk, or deciding where it goes. The writer returns
  bytes.
- A command-line tool.
- Walking the store. The caller reports the walk.
- The untracked cache. Stock git bakes it, and a template is the file git
  wrote, taken whole.
- Index format version 2, the end-of-index-entries extension and the entry
  offset table on the write side. Stock git writes them when its settings
  ask; the reader reads them.
- The names git refuses only with `core.protectHFS` on.
- Entry flags, conflict stages and invalidated cache-tree records on the write
  side. Only git creates those states.
- SHA-256 object ids.
