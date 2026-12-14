# hr-core

The types and rules every hyperrepo crate must agree on. The crate does no
I/O, depends on nothing in the workspace (R-ENG-DEPENDENCY-WALLS) and has
three runtime dependencies: `thiserror`, `blake3` (path hashes) and
`xxhash-rust` (the hash of an inode number).

Status: Proposed, in the sense of [the docs rules](../../docs/rules/docs.md).
Everything here was chosen by an agent and holds until an accepted ADR
changes it. The design basis is
[the reconciled architecture](../../docs/design/01-architecture.md),
sections 5.2, 7.3, 7.4 and 8.1. Where this crate differs from that document,
the section "Differences from the architecture document" below says so.

## Why the crate exists

The snapshot mount answers `lstat`. The index writer fills git index entries.
Stock git compares the two, and a single differing field makes git read and
hash the file, which on a lazy mount means fetching it. If the two sides each
had their own idea of an inode number or a timestamp, the defect would be
silent and would look like slowness. Both sides therefore compute every field
with the functions in this crate, from the same `TreeEntryRef`. That is the
stat contract as code.

## Modules

Module | Holds
---|---
`id` | `Oid` (git SHA-1, 20 bytes), `Sha256` (LFS content id, 32 bytes)
`mode` | `Mode` (the five git tree entry modes), `EntryKind`
`path` | names and paths as bytes: validation, split, join, components; the paths git refuses (`judge`); link targets
`order` | git's tree order, and how git's index order follows from it
`entry` | `TreeEntryRef` (borrowed view), `TreeEntry` (owned)
`lfs` | `LfsPointer`: what git-lfs writes (`parse`, `encode`) and what it reads (`recognize`)
`ino` | inode numbers: `PathHash`, `InoKey`, `file_ino`, `dir_ino`, `replacement_ino`
`stat` | `clean_mtime`, `StatFields`, `IndexStat`, index truncation helpers (the clean time of an entry is `TreeEntryRef::clean_mtime`)
`tree_object` | the bytes of a git tree object: entries read and written, the object header

## The rules

Each rule states what holds, why, and which test checks it. "git test" means
a test in `tests/git.rs`, which asks the stock `git` binary.

### 1. Object ids order as their bytes

`Oid` and `Sha256` are `repr(transparent)` byte arrays. Their `Ord` is the
byte order, which is also the order of the lowercase hex form. `from_hex`
accepts upper and lower case, as git does; formatting is always lower case.

Why: stores keep sorted tables of raw ids and search them with `as_bytes`,
with no parsing and no conversion on a lookup.

Checked by: `id::tests::order_is_byte_order_and_hex_order`,
`id::tests::hex_round_trips`.

### 2. A mode is one of five values, and it is not `st_mode`

`Mode` is exactly `100644`, `100755`, `120000`, `040000`, `160000`.
`Mode::from_u32` accepts those and nothing else. `Mode::canonicalize` maps a
raw mode from an old tree object (`100664`, `100775`) to what stock git uses
for it. `Mode::lstat_mode` is the `st_mode` the mount reports: `0100644`,
`0100755`, `0120777`, `040755`.

Why: old repositories hold non-canonical modes, and git normalises them when
it reads a tree (`canon_mode` in `object.h`). Ingest must do the same or the
index would disagree with `git ls-tree`. The lstat mode of a symlink is
`0120777`, not `0120000`: Linux reports permission `0777` for every symbolic
link (symlink(7)), and a plain checkout is the reference. A gitlink shows as
a directory.

Checked by: `mode::tests::canonicalize_matches_git` (model from git's
source), git test `canonical_modes_match_stock_git`, git test
`index_stat_data_matches_stock_git` (the index mode of a path is the
canonical form of its lstat mode).

### 3. Names and paths are bytes, and git refuses some paths

A name is one component: not empty, no `/`, no NUL, not `.` or `..`, and
not `.git` in any letter case. A path is one or more names joined by single
`/`. The root is the empty path. No function goes through `str`.

Why bytes: git paths are arbitrary bytes, and a mount that assumed UTF-8
would show a different tree than a plain checkout.

Stock git refuses more than a malformed name. When an entry enters an index
it judges the entry's whole path together with the entry's mode
(`verify_path` in git's `read-cache.c`), and a commit with a path it
refuses has no plain checkout: `git read-tree` fails with `invalid path`.
`path::judge(name, last)` is that judgment for one component, and
`path::judge_path(path).refuses(mode)` for a whole path:

- every entry at or below a component Windows would resolve to `.git`
  (`.git`, `git~1`, then spaces and dots, then the end of the component, a
  `:` or a `\`);
- a symbolic link at or below a directory `.gitmodules`, in any letter
  case;
- a symbolic link whose own name Windows would resolve to `.gitmodules`
  (`gitmod~1`, `.gitmodules .` and the like).

The first and the last rule depend on git's settings, apart from plain
`.git`. `judge` gives what git does with the settings it has on Linux when
nothing is configured: `core.protectNTFS` on, `core.protectHFS` off. That
is how a worktree runs git, and it is the rule `crates/hr-index` applies
when it writes an index.

No check of one tree entry can hold these rules. The second needs the
directories above the entry, and a tree record is built once, whatever
paths lead to it. So there are two layers, and only the second is
complete:

1. `TreeEntryRef::new` refuses what one name and one mode show: the
   malformed names, `.git` as any entry, and a symbolic link named
   `.gitmodules`. Every entry it refuses is on no path git accepts.
2. A walk that knows the path calls `judge` for each component and keeps
   the `or` of the directories it is in. The index writer of `hr-index`
   does that: its `src/write.rs` calls `path::judge` for each directory
   and each entry, and the crate holds no copy of the rules (read on
   2026-11-22; no check of this crate ties the sentence to that crate).

What follows from that, and is not repaired by this crate:

- Ingest builds entries with `TreeEntryRef::new` and has no walk of paths.
  It stores a commit with a link below `.gitmodules`, or with `git~1`,
  and the failure comes when the index for it is written: late, but
  closed.
- `TreeEntryRef::new` refuses a tree without files that is called `.git`.
  Git reads a commit with one, because it has no entry to judge. Git
  never writes an empty tree, so this is a hand-made object; the refusal
  fails closed. Moving `.git` out of `validate_name` and into `judge`
  alone would end the difference and break two tests of `hr-index` that
  rely on the refusal.

Open, and not decided here: which settings the reference checkout runs
with. `judge` and `hr-index` both follow git's defaults on Linux, as agent
defaults. The question belongs in `docs/open-questions.md`; no entry
exists.

Checked by: `path::tests::validate_*_matches_the_model`,
`path::tests::validation_matches_the_model_around_dot_git`,
`path::tests::judge_examples`, `path::tests::judge_path_examples`,
`path::tests::judge_matches_git_s_verify_path` (against git's
`verify_path`, `verify_dotfile`, `is_ntfs_dotgit` and
`is_ntfs_dot_generic`, transcribed from git's source into the test
module), `entry::tests::names_git_refuses_everywhere_are_rejected`, the
split and join round-trip properties, and two git tests.
`paths_git_refuses_are_refused` puts 5,544 paths into an index with stock
git, each as a file, a symbolic link and a gitlink (16,632 cases: every
path of one and of two components over 44 names, and 3,564 of three), and
requires `validate_path` and `judge_path` to refuse exactly those git
refused (10,000 of them in the run of 2026-11-22 on Linux 6.12); on
Linux it also requires the pinned settings to equal the binary's own
defaults. `trees_git_cannot_read_into_an_index_are_refused` asks
`git read-tree` about tree objects, and pins the empty tree called `.git`.

### 4. Git has two orders, and they differ

`tree_order_cmp` orders the entries of ONE tree: names as bytes, where a
tree compares as if its name ended in `/`. A gitlink does not; it sorts like
a file. Full paths in the index are in plain byte order, which needs no
function of this crate: it is the order of byte slices.

With a file `a.b` and a directory `a`, tree order puts `a.b` first and a
plain byte sort of the names puts `a` first. The two orders fit together: a
depth-first walk that visits each tree in tree order yields files in index
order. An index writer can emit entries during the walk and never sort.

Why: tree records are stored in git order (architecture, section 8.1) and
the index must be in index order. A writer that confused them would produce
an index stock git rejects or, worse, misreads.

Checked by: `order::tests::tree_order_matches_the_model`,
`order::tests::depth_first_tree_order_is_index_order`, and the git tests
`tricky_names_sort_like_stock_git` and `random_trees_sort_like_stock_git`,
which compare with `git ls-tree -r -t` and `git ls-files`.

### 5. A tree entry carries the size the mount reports

`TreeEntryRef` holds name, mode, oid, size and an optional LFS SHA-256.
`size` is `st_size` as the MOUNT shows it: the blob size for a file or
symlink, the real content size for a resolved LFS file, 0 for a tree or
gitlink. `oid` is always what the git tree stores, so for LFS content it is
the pointer blob. LFS is allowed only on regular and executable files.
`content_id()` says what bytes the mount serves: `Blob(oid)` or
`Lfs(sha256)`.

Why: git records the working-tree size in the index. For an LFS file that is
the content size, not the pointer size, and a wrong size is a guaranteed
"modified".

The blob size is the size of a symbolic link only when a plain checkout
can create a link to exactly the blob's bytes. It cannot for an empty blob
(no link; git reports the path as deleted), for a blob with a NUL byte (a
link to the bytes before it, shorter than the blob), or for a blob longer
than 4,095 bytes (no link on Linux). `path::validate_link_target(blob)`
says which, and a commit with such a link has no clean plain checkout.
`TreeEntryRef::new` takes a size and sees no bytes, so it cannot see a NUL:
the reader of the blob must call the check. Nothing calls it yet. Ingest
stores the blob size, so for such a commit the store holds a link and the
mount reports one where the twin has none, or a shorter one. `new` also
accepts a link of size 0 and of any size above 4,095, though the size
alone shows that no checkout has it.

Open, and not decided here: what hyperrepo does with a commit that holds
such a link. Stock git checks the commit out, fails on that one path and
then reports it as deleted (or as modified, for a NUL). Two answers exist
and no document picks one: refuse the commit at ingest (closed, but a
commit git checks out in part is refused), or store it and show what the
twin shows (`hr-snapfs` leaves a name above 255 bytes out of a listing in
that way; read on 2026-11-22). A refusal in `new` would pick the first
answer for every reader of a commit, and it breaks two generators of
`crates/hr-store/tests/common/mod.rs`, which build links of size 0 and of
size 2^63 - 1 and unwrap. Until the choice is made,
`validate_link_target` is a rule with a test against stock git and no
caller.

Two entries with one LFS object and two sizes would be one inode key with
two sizes (the key holds the object, not the size). The crate relies on
its caller here: ingest refuses a pointer whose size is not the size of
the object it names.

Checked by: `entry::tests::new_matches_the_rules` (the constructor keeps
what it is given), `path::tests::link_target_examples`, and the git test
`link_blobs_match_a_plain_checkout`, which checks out seven link blobs
with stock git and requires `validate_link_target` to accept exactly those
whose link has the blob's size, and git's index to record that size.

`TreeEntryRef::new` validates. `TreeEntryRef::from_validated` does not: it
is for store readers whose records were validated when written, so that a
lookup does not scan the name again.

### 6. An LFS pointer is what git-lfs decodes as one

Two questions, two functions.

**What does git-lfs write?** One encoding:

```text
version https://git-lfs.github.com/spec/v1
oid sha256:<64 lowercase hex digits>
size <decimal, no leading zeros, at most 2^63 - 1>
```

with each line ended by one `\n` and nothing after. `LfsPointer::parse(data)`
succeeds if and only if `data == pointer.encode()`.

**What does git-lfs read?** More. Its smudge filter replaces every blob its
decoder accepts by the object the pointer names, and passes every other blob
through unchanged. `LfsPointer::recognize(blob)` is a transcription of that
decoder (`DecodeFrom` and `decodeKV` in git-lfs's `lfs/pointer.go`):

- only the first 1,024 bytes of the blob count, whatever its length;
- white space around them is dropped, the Unicode spaces included;
- lines end in `\n`, one `\r` before it is dropped, empty lines are skipped;
- the keys `version`, `oid`, `size` appear once each in that order, with
  `ext-<digit>-<word>` lines between them and nothing after `size`;
- `version` is one of three URLs (`LFS_VERSION_URLS`), `oid` is `sha256:` and
  64 lowercase hex digits, `size` is a non-negative 64-bit decimal with an
  optional sign and any leading zeros.

It returns `Ok(Some(pointer))` (git-lfs writes the object; an empty file for
size 0, whatever object and whatever extensions are named), `Ok(None)` (an
ordinary blob) or `Err(Extension)` (the pointer has extension lines and a
size other than 0: a checkout would run extension programs, which hyperrepo
does not, and a checkout without them fails on the file). For size 0
git-lfs writes the empty file before it looks at the extensions, so a
size 0 pointer is never `Err(Extension)`. An earlier version of this rule
refused it; the review of round 1 found a checkout that stock git makes
and hyperrepo would have refused.

`parse` reports the same line through its errors: `NotAPointer` exactly
when git-lfs passes the blob through, `NotCanonical { pointer }` when
git-lfs smudges it and the bytes are not the one encoding.
`LfsPointer::possible_at_len` says which blobs are too short (under 114
bytes) to be worth reading; there is no upper bound.

Why: a mount that shows LFS content must draw the line where git-lfs draws
it. The first version of this rule called every blob that does not start
with the canonical version line an ordinary blob; a review ran git-lfs 3.8.1
on thirteen encodings and found five that git-lfs smudges among them (the
two old version URLs, CRLF line ends, a leading space, a leading newline).

Checked by: `lfs::tests::encodings_are_classified_as_git_lfs_smudges_them`
(45 encodings with the verdicts recorded from git-lfs 3.8.1),
`lfs::tests::only_the_first_1024_bytes_count`, `lfs::tests::sizes`,
`lfs::tests::extensions_are_refused`,
`lfs::tests::an_extension_pointer_of_size_zero_is_an_empty_file`,
`lfs::tests::trim_matches_a_code_point_model`, and against the installed
git-lfs in `tests/lfs.rs`: the review's thirteen encodings,
`extension_pointers_are_predicted` (six pointers with and without
extension lines, of the object's size and of size 0), and
`recognize_predicts_git_lfs_smudge_on_edited_pointers`, which edits a
canonical pointer one to three times and compares the prediction with
`git lfs smudge`. That last test takes 40 cases by default, which is thin
(a few cases per outcome); the wider runs are in "Tests and benchmarks".

### 7. Inode numbers are computed from a key

The FUSE node id and `st_ino` are one value below 2^62, because an overlay
with `xino` uses the two top bits.

- A file or symlink is keyed by view, path, content and type. Its number
  does not depend on the commit, so an unchanged file is one kernel inode
  and one page-cache copy across all commits and worktrees.
- A directory is keyed by view, commit and path, because a directory inode
  cannot have two parents.
- The view is the stat contract version and the owner (uid, gid). One mount
  serves every view and an inode has one owner, so the same file in two
  views is two inodes (architecture, sections 4.1 and 5.2).

```text
ph(root)  = 16 zero bytes
ph(child) = BLAKE3(ph(parent) + name)[0..16]
view      = contract version (u32 LE) + uid (u32 LE) + gid (u32 LE)
file ino  = 2^60 + (h mod 2^60),  h = XXH3-64, seed 0, of
            "f" + view + ph(path) + content id + type
            content id: 20-byte blob oid or 32-byte LFS SHA-256
            type: "r" regular, "x" executable, "l" symlink
dir ino   = 2^61 + (h mod 2^61),  h likewise of
            "d" + view + 20-byte commit oid + ph(path)
```

Range | Use
---|---
`0 .. 2^59` | static: the mount's own nodes; the FUSE root is 1
`2^59 .. 2^60` | replacements for collisions
`2^60 .. 2^61` | files and symlinks
`2^61 .. 2^62` | directories

Why the path is in the file key: with content alone, two files of equal
content in one commit share an inode, and under an overlay a write through
one name shows through the other (architecture, section 5.2, experiment E1;
3,000 of 100,000 files in the monorepo have a twin).

Why two hash functions: the path hash is the path in every key and node
table, so two paths must never share one, and it is 128 bits of a
cryptographic hash. The number is 60 bits whatever produces it; a collision
is expected and handled (rule 8), and the key is made of hash outputs
already. XXH3 only has to spread them, at a fraction of the cost of a
second BLAKE3 call. The measured figures, with the command that takes
them, are in "Tests and benchmarks" and nowhere else.

Checked by: `ino::tests::golden_values` (fixed inputs and outputs),
`ino::tests::path_hashes_chain` (against a BLAKE3 written from its
specification in the test module, which
`the_reference_blake3_agrees_with_the_dependency` holds to two published
values and to the dependency),
`ino::tests::inos_match_the_written_construction` (against an XXH3 written
from its specification, which `the_reference_xxh3_agrees_with_the_dependency`
holds to the dependency), `ino::tests::every_part_of_a_file_key_counts`,
`stat::tests::equal_content_at_two_paths_is_two_inodes`.

### 8. Collisions are detected, and git never sees them

Two keys can hash to one number: for `n` keys the chance of any collision is
about `n^2 / 2^61` for files (4.3e-7 at 10^6 keys, 4.3e-3 at 10^8) and
`n^2 / 2^62` for directories (2.2e-7 and 2.2e-3). Directory keys are per
commit, so their count grows with the commits a node has served. Whoever can
add files to the repository can also search for a colliding pair (2^30
tries, with any hash of 60 bits).

A mount MUST detect collisions: its node table maps every number it has
issued to the `InoKey` that holds it. A key that finds its natural number
held by another key gets a replacement:
`replacement_ino(serial, natural) = 2^59 + serial * 2^32 + (low 32 bits of
the natural number)`.

Why: two files behind one inode number would make the kernel serve one
file's cached pages for the other. Why the low 32 bits are kept: git stores
and compares only those (`statinfo.c`), and the overlay keeps them. So an
index entry written from the natural number matches the mount whether or not
the mount replaced the number, and the index writer needs no collision
table.

This crate has no table of its own. It had one (`InoTable`), a `HashMap`
behind `&mut self` that no mount could share between request threads; the
node table of `hr-snapfs` is the one implementation of the rule.

The Decision of ADR 0006 states the same mechanism and layout.

Checked by: `ino::tests::replacements_keep_the_low_bits`,
`ino::tests::replacement_ino_bounds`,
`stat::tests::mount_and_index_writer_agree`.

### 9. Clean times are in the past and derived from content

The mtime of an unmodified entry is `TreeEntryRef::clean_mtime()`:
`1_000_000_000` (2001-09-09T01:46:40Z, the `T0` of the architecture
document) plus the last four bytes of the id of the entry's CONTENT modulo
2^25 seconds (about 388 days). ctime equals mtime. Nanoseconds are zero.
The content id is the one the inode key holds (rule 7): the LFS object's
SHA-256 for a file whose pointer the mount resolves, and the object id in
the tree (blob, tree or gitlink commit) for everything else.
`clean_mtime(oid)` is the function for a git object; the root directory of
a snapshot gets `clean_mtime` of its tree. It is not the time of an entry:
for an entry with an LFS object, `clean_mtime(entry.oid())` is the time of
the pointer blob, which is no value of the contract. A caller that has an
entry calls the method.

Why in the past: git treats an entry as possibly modified when its mtime
second is not strictly older than the index file's (`is_racy_stat` in
`read-cache.c`) and then reads the file. Every clean time is before
2002-10-03, decades older than any index file.

Why derived from content: one content id has one time on every node, in
every commit and in every worktree, so one index serves every worktree of
a commit. Different contents at one path share a time with probability
2^-25, so a tool that caches on path, size and mtime sees the change. One
constant for all files would hide every same-size change from such tools.

"Equal content" means an equal content id here, not equal bytes. The same
bytes as a plain blob in one commit and as the LFS object of a pointer in
another (a file moved into LFS) are two content ids: two inode keys
(rule 7) and two times. `stat::tests::golden_times` holds both values for
the empty content: 1009196433 as the blob `e69de29b`, 1005421141 as the
LFS object. Each equals its own index entry, so git reads nothing in
either commit, and a tool that caches on path, size and mtime sees a
change where the bytes are equal, which is the safe side. INV-CLEAN-TIME
and ADR 0007 say "equal content has equal time" without that limit. The
crate cannot give equal bytes one time, because the SHA-256 of a blob is
not known without reading it; the two documents are not this crate's to
change.

Why the LFS object and not the pointer blob: two pointer blobs that
git-lfs smudges to the same object (a pointer and the same pointer with
CRLF line ends, or any two pointers of size 0) are one inode key, and a
kernel inode has one mtime. Until review round 2 the time came from the
pointer blob, as the Decision of ADR 0007 says, and one key had two times:
in one of two such commits `lstat` differed from the index entry
(INV-STAT-CONTRACT), and "equal content has equal time" (INV-CLEAN-TIME)
did not hold. The invariants are the higher documents, so the crate
follows them. ADR 0007 still says "the pointer blob for an LFS file"; it
is Proposed, and its text is not this crate's to change
(R-DOC-NO-SILENT-RECONCILE; the fix report lists it).

Checked by: `stat::tests::golden_times` (with the empty LFS object),
`stat::tests::clean_times_are_in_the_window`,
`stat::tests::lfs_times_are_in_the_window`,
`entry::tests::clean_time_is_the_time_of_the_content`,
`stat::tests::one_inode_key_has_one_set_of_fields` and the property
`stat::tests::one_key_has_one_set_of_fields`: two entries that store
different objects for one content id are one key with one set of lstat
fields and index words. No test asks for one time for equal bytes under
two content ids.

### 10. The other lstat fields

Field | Value | Why
---|---|---
`st_mode` | `Mode::lstat_mode` | rule 2
`st_size` | the entry's size | rule 5
`st_nlink` | 1 for files and symlinks, 2 for directories | every path of a snapshot has its own inode; git does not compare it
`st_uid`, `st_gid` | the `Owner` the caller passes: the worktree owner | git compares both; copy-up fails otherwise
`st_dev` | free | git does not compare it; an index writer stores 0

`StatFields::for_entry(entry, ino, owner)` is the one function the mount
calls. It refuses an inode number from the wrong range.

### 11. The index stores 32-bit stat data

`index_time`, `index_ino` and `index_size` are the truncations git applies
in `fill_stat_data`. `index_size` has one special case, git's
`munge_st_size`: a non-empty file whose size is a multiple of 4 GiB is
stored as `0x80000000`, because a stored zero means "re-read me" to git.
`IndexStat::for_entry(entry, dir_hash, owner)` gives the nine stat words of
an index entry. Gitlink entries get zeros, as `git read-tree` writes them.

Checked by: `stat::tests::truncations_match_git`, git test
`index_stat_data_matches_stock_git` (a file with an mtime beyond 32 bits),
and the ignored git test `four_gib_file_size_matches_stock_git`.

## How the two sides use it

```rust
use hr_core::{IndexStat, Mode, Oid, Owner, PathHash, StatFields, TreeEntryRef};

let owner = Owner { uid: 1000, gid: 1000 };
let commit = Oid::from_bytes([0x11; 20]);
let blob: Oid = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391".parse()?;
let entry = TreeEntryRef::new(b"main.rs", Mode::Regular, blob, 0, None)?;
// A walk keeps the hash of the directory it is in.
let dir = PathHash::ROOT.child(b"src");

// The mount, on the first lookup of the entry: the key goes into its node
// table, which issues the natural number unless another key holds it
// (then a `replacement_ino`, with the same low 32 bits).
let key = entry.ino_key(owner, &commit, &dir);
let lstat = StatFields::for_entry(&entry, key.natural_ino(), owner)?;

// The index writer, for the same entry, with no table:
let index = IndexStat::for_entry(&entry, &dir, owner).ok_or("not a file")?;

// Git compares the two and finds nothing to read.
assert_eq!(index, lstat.index_stat());
```

The same example is compiled and run as a doc test of the crate root.

A walk keeps the `PathHash` of the directory it is in
(`dir.child(name)` on the way down), so each entry costs one BLAKE3 call
for its path and one XXH3 call for its number.

## The git tree object

`tree_object` is the one place that knows how a tree object is encoded:
`entries(data)` reads a tree's body (an octal mode, a name that is not
empty, a complete id), `write_entry` writes an entry as stock git writes
it (the mode without leading zeros), and `object_header` writes the
`tree <length>\0` that is hashed in front. Ingest reads with it,
the store rebuilds tree objects with it to prove a record against its id,
and neither keeps a copy of the rules. The crate hashes nothing itself.
`Mode::raw_is_tree` is the test git's tree order uses, for readers that
order entries on a lookup path.

Every tree stock git writes rebuilds to its bytes, old modes such as
`100664` included, because the reader keeps the mode's value. One kind of
tree that stock git reads does not: a mode spelled with leading zeros
(`040000`). A mode is read as a number, so the rebuilt tree has other
bytes and another id. `git fsck` reports such a tree
(`zeroPaddedFilemode`) and git never writes one, but it lists it and
checks it out. A caller finds out by comparing ids, as the store does, and
ingest then refuses the commit (`UnsupportedTree::Encoding`): fail closed,
but a commit stock git checks out is refused. Keeping the spelling would
need a field in the store's tree record, so whether to do that is a
decision outside this crate.

The reader is stricter than stock git about the value of a mode. Git
reads any octal number and treats a file type it has no kind for as a
gitlink: a tree with the mode `10644`, `0`, `140000` or `77777777777`
lists as `160000 commit` and is read into an index. No git writes such a
tree. `entries` refuses it (`UnknownMode`, or `Mode` beyond 21 bits), so
ingest refuses the commit: fail closed, and again a commit stock git reads
is refused.

Checked by: the git tests `tricky_names_sort_like_stock_git` and
`random_trees_sort_like_stock_git` (for each tree, `entries` against
`git ls-tree` and the rebuilt body against `git cat-file tree`), and
`trees_git_reads_but_does_not_write` (old modes rebuild; the zero-padded
tree reads as git lists it, rebuilds to another id, and `git fsck` names
it), and `modes_git_reads_as_gitlinks_are_refused` (eight modes git lists
as gitlinks and `entries` refuses, one that both refuse).

## Differences from the architecture document

The crate follows `docs/design/01-architecture.md`, section 5.2. Where it
says more than the document, or other than it:

1. **The hash of the number.** The document writes the id as `H("f", view,
   ph(path), content id, type)` and names BLAKE3 for `ph` only. Here `H` is
   XXH3-64 (rule 7). Reported as a choice the document leaves open.
2. **The contract version in the key.** The view of the document is
   contract version, uid and gid; the hashed key holds all three. A
   function takes the owner and uses this crate's own
   `STAT_CONTRACT_VERSION`: the crate implements one version, so it cannot
   compute the numbers of another. Serving an old view after a contract
   change needs the old crate version beside the new one, which the
   document's "an old view is served while a record names it" implies and
   nothing implements yet.
3. **Collision table.** No difference: the document and the Decision of
   ADR 0006 state rule 8. The index writer needs no table, because a
   replacement keeps the 32 bits git compares.
4. **Contract version number.** Adding the view and changing the hash
   changes every number. The version stays 1: no mount, index template or
   store was ever made with the earlier construction, and the document's
   version 1 is the construction with the view. The golden-value test
   pins the new numbers.
5. **The clean time of an LFS file.** The document and the Decision of
   ADR 0007 take it from the pointer blob. Here it comes from the LFS
   object (rule 9). ADR 0007 also says that changing the function is a
   new contract version. The version stays 1 all the same, as an agent
   default that needs a decision: a bump changes every inode number and
   the name of every view, and tests of other crates state the version as
   a literal (`View { contract: 1, .. }` and `v1-1000-1000` in
   `hr-worktree`, `hyperrepod`, `hr-bench`, `hr-api`, `hr-cli` and
   `hr-common`), which this crate's change could not edit. The cost of
   not bumping: an index template written before the change for a commit
   with resolved LFS files holds the old times, so git reads those files
   once. Nothing is deployed; such state exists only on test rigs and can
   be dropped.

## Removed in the repair of 2026-11-19

`InoTable`, `Assigned`, `Collision` and the two error variants only they
used (no consumer; see rule 8), `InoClass::first` and `last`,
`LFS_POINTER_MAX_LEN` and the public `StatFields::for_file` (the index
writer's path is `IndexStat::for_entry`). `LFS_POINTER_MIN_LEN` changed
meaning and value: it is now the length of the shortest blob git-lfs
decodes (114), not of the shortest canonical pointer (126).
`LfsPointerError` lost `TooLarge`, `OidLine`, `SizeLine` and `TrailingData`
and gained `NotCanonical`: a blob is an ordinary blob, a pointer, a pointer
in another spelling, or a pointer with extensions, and nothing else.

`StatFields::for_root_tree` was kept then without a caller; `hr-snapfs`
calls it now.

## Changed in the review of 2026-11-22

Round 1 removed, each without a caller outside this crate's own tests:
`index_order_cmp` (index order is the order of byte slices, and the one
product check of it, in `hr-index`, compares slices), `Mode::is_executable`,
`Components::as_bytes` and the public `FileType::ALL` (now a constant of the
test module). It added `PathError::DotGit` and
`EntryError::GitmodulesSymlink` (rule 3) and made `LfsPointer::recognize`
return the pointer for a pointer of size 0 with extension lines (rule 6).

Round 2 added `path::Refusal`, `path::judge` and `path::judge_path`
(rule 3), `path::validate_link_target`, `path::LinkTargetError` and
`path::LINK_TARGET_MAX_LEN` (rule 5) and `TreeEntryRef::clean_mtime`
(rule 9). `StatFields::for_entry` and `IndexStat::for_entry` report the
time of the LFS object for a resolved LFS file. `path::split_first` is
private: nothing outside the crate called it.

Kept, with what deleting them would break:

- `LfsPointer::parse` and the variants `NotAPointer` and `NotCanonical`
  that only it returns. `parse` is `recognize` and one comparison with
  `encode`, not a second decoder. No product code calls it; ingest asks
  `recognize`. `crates/hr-store/tests/git.rs` line 123 calls it, so
  deleting it breaks the build of another crate's test. It goes when that
  line asks `recognize`.
- `PathError::DotGit`, `EntryError::GitmodulesSymlink` and the checks
  behind them, which `path::judge` covers for a caller that walks paths.
  Ingest has no such walk, so deleting them would let it store a link
  named `.gitmodules` again; and two tests of `hr-index`
  (`write::tests::names_git_refuses_are_refused`,
  `a_directory_without_entries_is_not_judged_by_its_name`) expect the
  `.git` refusal from `validate_name`.
- `path::strip_dir` (three test files of `hr-index`), `path::join` (a test
  of `hr-index`, and this crate's git test) and `path::push` (`join` and
  this crate's tests).

## Tests and benchmarks

```sh
cargo test -p hr-core                       # unit, property, stock git and git-lfs tests
cargo test -p hr-core -- --ignored four_gib # the slow 4 GiB size check
PROPTEST_CASES=20000 cargo test -p hr-core --lib   # more cases
HR_LFS_FUZZ_CASES=16000 HR_LFS_FUZZ_SEED=7 cargo test -p hr-core --test lfs
cargo test -p hr-core --release --test bench -- --ignored --nocapture --test-threads=1
```

Cargo output goes to the machine's one target directory; this crate sets
none of its own.

Property tests start from a fixed seed, so a run is repeatable. Set
`PROPTEST_RNG_SEED` to explore other cases. The git tests need only the
stock `git` binary and run in temporary repositories with a hermetic
environment. They run with `core.protectHFS` and `core.protectNTFS` off,
except the two name tests of rule 3, which pin git's defaults on Linux
(`core.protectNTFS` on) and say so.

No test is ignored for failing. The ignored tests are the 4 GiB size
check and the benchmarks.

`tests/lfs.rs` needs `git-lfs` on the PATH and prints `SKIPPED` without it,
so on a machine without git-lfs a green run has compared nothing with
git-lfs. `HR_LFS_FUZZ_CASES` and `HR_LFS_FUZZ_SEED` widen the comparison
of `recognize` with `git lfs smudge` (each case is one git-lfs process).
The default of 40 cases reaches each outcome only two or three times.
Runs on record, all with git-lfs 3.8.1:

Date | Machine | Cases, seed | Result
---|---|---|---
2026-11-19 | macOS development host | 300, default; 1,500, 20261119 | no difference, as the repair of that day recorded it; not run again there
2026-11-22 | Linux 6.12, before the repair of rule 6 | 16,000, 7 | a difference at case 9977: extension lines with size 0 (the review's run)
2026-11-22 | Linux 6.12, after it | 300, default | no difference; Empty 5, Failed 10, Object 54, PassedThrough 231
2026-11-22 | Linux 6.12, after it | 1,500, 20261119 | no difference; Empty 24, Failed 60, Object 310, PassedThrough 1106
2026-11-22 | Linux 6.12, after it | 16,000, 7 | no difference; Empty 226, Failed 490, Object 3205, PassedThrough 12079

The benchmark prints `RESULT <metric> <value> <unit> <conditions>` lines.
The figures below are one run of the last command above on 2026-11-22, on
an x86_64 Linux 6.12 host, on
the tree of commit 63197c2 with the changes of review rounds 1 and 2 to
this crate: release build, one thread, the best of 7 rounds over 50,000 or
100,000 inputs. The machine is shared and its load average was 2.6, so
these are indications and no threshold (R-PERF-QUIET-MACHINE-FOR-TIME).

Metric | What it measures | ns per call
---|---|---
`ino.path_hash_child` | one BLAKE3 call: a parent hash and a 12-byte name | 108
`ino.path_hash_of_path` | a path of 5 components, 5 BLAKE3 calls | 542
`ino.file_ino` | one XXH3 call over 50 bytes | 19
`ino.dir_ino` | one XXH3 call over 49 bytes | 12
`stat.lookup` | key, number and lstat fields on a first lookup | 131
`stat.index_stat` | the stat words of one index entry | 125
`stat.for_entry` | lstat fields when the number is known | 3.9
`order.tree_cmp` | one comparison in tree order | 5.2
`entry.new` | a validated entry with a 12-byte name | 8.3
`lfs.recognize.pointer` | a canonical pointer | 138
`lfs.parse.pointer` | the same through `parse` | 181
`lfs.parse.not_a_pointer` | an ordinary small blob turned away | 24

`stat.for_entry` was 0.9 ns in the run after round 1. Round 2 made the
time depend on whether the entry has an LFS object (rule 9), and three
runs after it gave 3.9, 3.9 and 5.1 ns with two spellings of that choice.
The benchmark reads only the size of the result, so the earlier figure
may have been a load of the size with the time never computed; that is a
guess, not a measurement. The first lookup and the index entry, which
hash, did not move.

On this machine XXH3 costs about a sixth of a BLAKE3 call (19 ns against
108 ns), and a first lookup or an index entry costs one of each. Earlier
text of this README and of the source said "a tenth" and quoted figures
from the macOS development host with no command and no commit; they are
withdrawn. What the number would cost with a second BLAKE3 call is not
measured by anything in this tree. The necessity review of round 1
measured it with a test file of its own on the same machine: 95 ns for a
file number hashed with BLAKE3 against 19 ns with XXH3
([verdict](../../docs/adr/verdicts/T24-r1-necessity.md)).

## Not in this crate

- Any I/O, and any hashing of git objects (SHA-1 lives in the store and
  in ingest).
- A length limit on names. A store with a 16-bit name length must check it.
- The path rules git applies under `core.protectHFS`, which is off on
  Linux. Those of `core.protectNTFS` are in `path::judge` (rule 3 says
  what is open).
- A walk that applies `path::judge` to the paths of a commit, and a
  reader of link blobs that applies `path::validate_link_target`: both
  belong to ingest or to the index writer (rules 3 and 5).
- Link counts and sizes of directories beyond the constants above; the
  conformance suite on Linux has to confirm them (architecture, section
  15.1, the toolchain spike).
