//! The index writer.
//!
//! The caller walks a commit depth first, each tree in git's tree order,
//! and reports what it sees: [`Session::enter_tree`], [`Session::entry`],
//! [`Session::leave_tree`]. That walk visits files in index order
//! (`hr_core::order`), so nothing is sorted and no path map is built: the
//! writer keeps the current directory path, appends each entry to one
//! buffer, and counts the entries below every directory for the
//! cache-tree extension.
//!
//! Output is byte-identical to what stock git writes for the same input
//! (`tests/git_equality.rs`).

use std::ops::Range;

use hr_core::path::{self, PathError, Refusal, SEPARATOR};
use hr_core::{IndexStat, Mode, Oid};

use crate::ewah::EwahBuilder;
use crate::format::{
    COUNT_OFFSET, ENTRY_FIXED_LEN, EXT_CACHE_TREE, EXT_FSMONITOR, Escaped, FLAG_NAME_MASK,
    FSMONITOR_VERSION, HASH_LEN, HEADER_LEN, SIGNATURE, Version, signature_text,
};
use crate::hash::sha1;
use crate::name::{self, NameRule};
use crate::varint;

/// The stat data `git read-tree` stores: all zero. Git treats such an
/// entry as never checked and compares content on first use.
pub const ZERO_STAT: IndexStat = IndexStat {
    ctime_sec: 0,
    ctime_nsec: 0,
    mtime_sec: 0,
    mtime_nsec: 0,
    dev: 0,
    ino: 0,
    uid: 0,
    gid: 0,
    size: 0,
};

/// The index format version the writer produces. There is one, so this
/// chooses nothing: the type is here because the one caller outside this
/// crate names it (`writer.begin(WriteVersion::V4, ..)` in `hr-worktree`),
/// and it goes with that argument when the caller drops it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WriteVersion {
    /// Version 4, prefix-compressed paths. What hyperrepo worktrees use.
    V4,
}

/// What the last 20 bytes of the file hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Trailer {
    /// SHA-1 of everything before it: git's default.
    Sha1,
    /// Twenty zero bytes: what git writes with `index.skipHash=true`.
    Zero,
}

/// Everything that follows the entries and the cache-tree extension: the
/// fsmonitor extension, if a token is given, and the trailer.
///
/// Two fields choose nothing. The writer copies no extension it did not
/// make and writes no end-of-index-entries extension. The fields are here
/// because the one caller outside this crate names them in a `Tail`
/// literal (`hr-worktree`), and they go when that literal drops them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tail<'a> {
    /// Always `&[]`: the type has no other value.
    pub raw: &'a [(); 0],
    /// When set, the fsmonitor extension (version 2) is written with this
    /// token and with every entry marked valid except the gitlinks: git
    /// will ask the hook what changed since the token and will not look
    /// at any other path. Stock git never trusts the hook for a gitlink,
    /// so its bitmap of entries to check itself holds every gitlink, and
    /// the writer's does too. The token must not be empty and must not
    /// contain a NUL byte.
    pub fsmonitor_token: Option<&'a [u8]>,
    /// Always `false`: [`Session::finish`] refuses `true` with
    /// [`WriteError::EndOfIndexEntries`]. Stock git writes that extension
    /// only when `index.recordEndOfIndexEntries` is true or `index.threads`
    /// is set to something other than 1, and a worktree sets neither.
    pub end_of_index_entries: bool,
    /// The last 20 bytes.
    pub trailer: Trailer,
}

impl Tail<'_> {
    /// No extensions beyond the cache-tree, and the given trailer: what
    /// `git read-tree` writes.
    #[must_use]
    pub const fn plain(trailer: Trailer) -> Tail<'static> {
        Tail { raw: &[], fsmonitor_token: None, end_of_index_entries: false, trailer }
    }
}

/// Why an index could not be written.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WriteError {
    /// A tree or entry name is not a valid path component.
    #[error("invalid name {}: {source}", Escaped(.name))]
    Name {
        /// The rejected name.
        name: Vec<u8>,
        /// What is wrong with it.
        source: PathError,
    },
    /// Stock git refuses to put this path in an index, so there is no
    /// index of stock git for the commit to be equal to, and no plain
    /// checkout of it. `hr_core` refuses `.git` itself
    /// ([`WriteError::Name`]); these are the other names.
    #[error("stock git does not index {}: {rule}", Escaped(.path))]
    GitRefuses {
        /// Path of the entry.
        path: Vec<u8>,
        /// The rule the path breaks.
        rule: NameRule,
    },
    /// An entry with the all-zero object id. Stock git refuses to write an
    /// index that holds one ("cache entry has null sha1"): `git read-tree`
    /// fails for such a commit, so there is no index of stock git to be
    /// equal to. With a native one, git writes no index that still holds the
    /// entry among the file's own entries unless `GIT_ALLOW_NULL_SHA1` is
    /// set: `git add` of another path fails, and a command that drops or
    /// replaces the entry writes the index (`git rm --cached`). So does one
    /// that folds the directory of a regular file with that id into a
    /// sparse directory (`git sparse-checkout set --cone --sparse-index`):
    /// the file then names only the tree, git still lists the entry, and
    /// `git add` and `git commit` succeed.
    #[error("{} has the all-zero object id, which git refuses in an index", Escaped(.path))]
    NullId {
        /// Path of the entry.
        path: Vec<u8>,
    },
    /// [`Session::entry`] was given a tree. Trees have no index entry;
    /// report them with [`Session::enter_tree`].
    #[error("{} is a tree, and a tree has no index entry", Escaped(.path))]
    TreeAsEntry {
        /// Path of the entry.
        path: Vec<u8>,
    },
    /// An entry does not sort after the entry before it. The walk is not
    /// depth first in tree order, or a path occurs twice.
    #[error("{} does not sort after the previous entry {}", Escaped(.path), Escaped(.previous))]
    Order {
        /// Path of the rejected entry.
        path: Vec<u8>,
        /// Path of the entry written before it.
        previous: Vec<u8>,
    },
    /// [`Session::leave_tree`] without a matching [`Session::enter_tree`].
    #[error("leave_tree called at the root")]
    LeaveAtRoot,
    /// [`Session::finish`] while trees are still open.
    #[error("finish called with {open} trees still open")]
    OpenTrees {
        /// Trees entered and not left.
        open: usize,
    },
    /// One directory was reported twice.
    #[error("tree {} was entered twice", Escaped(.path))]
    DuplicateTree {
        /// Name of the tree within its parent.
        path: Vec<u8>,
    },
    /// More entries than the 32-bit count in the header can state.
    #[error("more than {} entries", u32::MAX)]
    TooManyEntries,
    /// A part of the file is larger than its 32-bit size field can state.
    #[error("{what} does not fit a 32-bit size field")]
    TooLarge {
        /// The part: an extension signature or a field name.
        what: String,
    },
    /// The fsmonitor token is empty or contains a NUL byte. Git stores it
    /// as a NUL-terminated string.
    #[error("fsmonitor token {} is empty or contains a NUL byte", Escaped(.token))]
    Token {
        /// The rejected token.
        token: Vec<u8>,
    },
    /// [`Tail::end_of_index_entries`] was set. The writer does not write
    /// that extension.
    #[error("the writer does not write the end-of-index-entries extension")]
    EndOfIndexEntries,
}

/// One directory of the walk, for the cache-tree extension.
#[derive(Debug, Clone)]
struct Node {
    /// The name within the parent, as a range of `IndexWriter::names`.
    name: Range<usize>,
    oid: Oid,
    /// Entries written before this directory was entered.
    first_entry: u32,
    /// Entries below this directory, at any depth. Set on leave.
    entries: u32,
    /// Direct child directories.
    children: u32,
    /// Index of the first node after this directory's subtree. Set on
    /// leave. The nodes of a subtree are contiguous because the walk is
    /// depth first.
    end: usize,
    /// What the directory's name means for the entries below it.
    refusal: Refusal,
}

/// A position in the emission of the cache-tree: the sorted children of
/// one node, as a range of `IndexWriter::order`, and the next to emit.
#[derive(Debug, Clone, Copy)]
struct Frame {
    start: usize,
    next: usize,
}

/// Writes index files. Holds the output buffer and every scratch buffer,
/// so that writing many indexes with one writer allocates only while the
/// buffers grow to the size of the largest index.
#[derive(Debug, Default)]
pub struct IndexWriter {
    out: Vec<u8>,
    /// Path of the directory being walked, with a trailing `/`; empty at
    /// the root.
    dir: Vec<u8>,
    /// Full path of the entry written last.
    previous: Vec<u8>,
    nodes: Vec<Node>,
    /// The names of all nodes, concatenated.
    names: Vec<u8>,
    /// Indexes of the nodes that are entered and not left; the root first.
    open: Vec<usize>,
    /// Scratch for emitting the cache-tree: child lists and positions.
    order: Vec<usize>,
    frames: Vec<Frame>,
    /// The fsmonitor bitmap: the positions of the gitlinks written.
    not_valid: EwahBuilder,
}

impl IndexWriter {
    /// A writer with empty buffers.
    #[must_use]
    pub fn new() -> IndexWriter {
        IndexWriter::default()
    }

    /// Starts an index for the commit whose root tree is `root_tree`.
    /// Anything a previous session left in the buffers is discarded. The
    /// first argument chooses nothing ([`WriteVersion`]).
    pub fn begin(&mut self, _version: WriteVersion, root_tree: &Oid) -> Session<'_> {
        self.out.clear();
        self.dir.clear();
        self.previous.clear();
        self.nodes.clear();
        self.names.clear();
        self.open.clear();
        self.not_valid.clear();

        self.out.extend_from_slice(&SIGNATURE);
        self.out.extend_from_slice(&Version::V4.as_u32().to_be_bytes());
        // The entry count is known only at the end; `finish` fills it in.
        self.out.extend_from_slice(&[0; 4]);

        self.nodes.push(Node {
            name: 0..0,
            oid: *root_tree,
            first_entry: 0,
            entries: 0,
            children: 0,
            end: 0,
            refusal: Refusal::default(),
        });
        self.open.push(0);
        Session { writer: self, entries: 0, no_entries: 0, no_symlinks: 0 }
    }
}

/// One index being written. Created by [`IndexWriter::begin`].
#[derive(Debug)]
pub struct Session<'w> {
    writer: &'w mut IndexWriter,
    entries: u32,
    /// Open directories below which git refuses every entry.
    no_entries: usize,
    /// Open directories below which git refuses a symbolic link.
    no_symlinks: usize,
}

fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

fn invalid_name(name: &[u8]) -> impl FnOnce(PathError) -> WriteError {
    move |source| WriteError::Name { name: name.to_vec(), source }
}

impl<'w> Session<'w> {
    /// Enters the directory `name` of the current directory, whose tree
    /// object is `oid`. Everything reported until the matching
    /// [`Session::leave_tree`] is inside it.
    ///
    /// A name git would refuse in the path of an entry is not an error
    /// here: git judges the paths of entries, and a directory without
    /// entries has none. The first entry below it is refused.
    pub fn enter_tree(&mut self, name: &[u8], oid: &Oid) -> Result<(), WriteError> {
        path::validate_name(name).map_err(invalid_name(name))?;
        let refusal = path::judge(name, false);
        self.no_entries += usize::from(refusal.every_entry);
        self.no_symlinks += usize::from(refusal.symlinks);
        let writer = &mut *self.writer;
        let index = writer.nodes.len();
        if let Some(&parent) = writer.open.last() {
            writer.nodes[parent].children += 1;
        }
        let start = writer.names.len();
        writer.names.extend_from_slice(name);
        writer.nodes.push(Node {
            name: start..writer.names.len(),
            oid: *oid,
            first_entry: self.entries,
            entries: 0,
            children: 0,
            end: 0,
            refusal,
        });
        writer.open.push(index);
        writer.dir.extend_from_slice(name);
        writer.dir.push(SEPARATOR);
        Ok(())
    }

    /// Leaves the directory entered last.
    pub fn leave_tree(&mut self) -> Result<(), WriteError> {
        let writer = &mut *self.writer;
        if writer.open.len() <= 1 {
            return Err(WriteError::LeaveAtRoot);
        }
        let Some(index) = writer.open.pop() else {
            return Err(WriteError::LeaveAtRoot);
        };
        let end = writer.nodes.len();
        let node = &mut writer.nodes[index];
        node.entries = self.entries - node.first_entry;
        node.end = end;
        self.no_entries -= usize::from(node.refusal.every_entry);
        self.no_symlinks -= usize::from(node.refusal.symlinks);
        let shorter = writer.dir.len().saturating_sub(node.name.len() + 1);
        writer.dir.truncate(shorter);
        Ok(())
    }

    /// Writes the index entry of the file, symlink or gitlink `name` of
    /// the current directory, at stage 0 and with no flags.
    ///
    /// `stat` is what `lstat` will report for the path, as git records it
    /// (`hr_core::IndexStat::for_entry`), or [`ZERO_STAT`].
    ///
    /// `oid` must not be the all-zero id ([`WriteError::NullId`]). The id
    /// of a tree is not judged that way in [`Session::enter_tree`]: the
    /// caller reports what the tree holds, so it had the object, and a
    /// gitlink is the one entry whose object nothing reads.
    pub fn entry(
        &mut self,
        name: &[u8],
        mode: Mode,
        oid: &Oid,
        stat: &IndexStat,
    ) -> Result<(), WriteError> {
        path::validate_name(name).map_err(invalid_name(name))?;
        let IndexWriter { out, dir, previous, not_valid, .. } = &mut *self.writer;
        if mode.is_tree() {
            return Err(WriteError::TreeAsEntry { path: [dir.as_slice(), name].concat() });
        }
        // What the directories above the entry mean for it, and its own
        // name.
        let above = Refusal { every_entry: self.no_entries > 0, symlinks: self.no_symlinks > 0 };
        let refusal = above.or(path::judge(name, true));
        if let Some(rule) = name::broken_rule(refusal, mode) {
            return Err(WriteError::GitRefuses { path: [dir.as_slice(), name].concat(), rule });
        }
        if oid.is_zero() {
            return Err(WriteError::NullId { path: [dir.as_slice(), name].concat() });
        }
        if self.entries == u32::MAX {
            return Err(WriteError::TooManyEntries);
        }

        // How much of the previous path the new one shares, and whether the
        // new one sorts after it, without building the new path.
        let in_dir = common_prefix(previous, dir);
        let (common, ordered) = if in_dir == dir.len() {
            let rest = &previous[in_dir..];
            let shared = common_prefix(rest, name);
            let after =
                shared < name.len() && (shared == rest.len() || name[shared] > rest[shared]);
            (in_dir + shared, after)
        } else {
            (in_dir, in_dir == previous.len() || dir[in_dir] > previous[in_dir])
        };
        if !ordered {
            return Err(WriteError::Order {
                path: [dir.as_slice(), name].concat(),
                previous: previous.clone(),
            });
        }
        // The part of the new path that the previous path does not have.
        let (dir_tail, name_tail) = if common < dir.len() {
            (&dir[common..], name)
        } else {
            (&[][..], &name[common - dir.len()..])
        };

        let path_len = dir.len() + name.len();
        let name_bits =
            u16::try_from(path_len).map_or(FLAG_NAME_MASK, |len| len.min(FLAG_NAME_MASK));
        out.reserve(ENTRY_FIXED_LEN + path_len + varint::MAX_LEN + 1);
        out.extend_from_slice(&fixed_part(stat, mode, oid, name_bits));
        // Version 4: how many bytes to cut from the previous path, the
        // bytes to add, a NUL.
        let mut buf = [0; varint::MAX_LEN];
        out.extend_from_slice(varint::encode(previous.len() - common, &mut buf));
        out.extend_from_slice(dir_tail);
        out.extend_from_slice(name_tail);
        out.push(0);
        previous.truncate(common);
        previous.extend_from_slice(dir_tail);
        previous.extend_from_slice(name_tail);
        if mode == Mode::Gitlink {
            // Git never marks a gitlink "fsmonitor valid".
            not_valid.set(self.entries);
        }
        self.entries += 1;
        Ok(())
    }

    /// Completes the file: entry count, cache-tree, the fsmonitor
    /// extension if `tail` has a token, and the trailer. Returns the bytes
    /// of the index file, which stay in the writer's buffer until the next
    /// [`IndexWriter::begin`].
    pub fn finish(self, tail: &Tail<'_>) -> Result<&'w [u8], WriteError> {
        let Session { writer, entries, .. } = self;
        if writer.open.len() != 1 {
            return Err(WriteError::OpenTrees { open: writer.open.len().saturating_sub(1) });
        }
        if let Some(token) = tail.fsmonitor_token
            && (token.is_empty() || token.contains(&0))
        {
            return Err(WriteError::Token { token: token.to_vec() });
        }
        if tail.end_of_index_entries {
            return Err(WriteError::EndOfIndexEntries);
        }

        let end = writer.nodes.len();
        let root = &mut writer.nodes[0];
        root.entries = entries;
        root.end = end;
        writer.out[COUNT_OFFSET..HEADER_LEN].copy_from_slice(&entries.to_be_bytes());

        let start = begin_extension(&mut writer.out, EXT_CACHE_TREE);
        writer.emit_cache_tree()?;
        end_extension(&mut writer.out, start)?;

        if let Some(token) = tail.fsmonitor_token {
            let start = begin_extension(&mut writer.out, EXT_FSMONITOR);
            writer.out.extend_from_slice(&FSMONITOR_VERSION.to_be_bytes());
            writer.out.extend_from_slice(token);
            writer.out.push(0);
            // The byte length of the bitmap, then the bitmap of the
            // entries git must check itself: the gitlinks. Without one it
            // is git's empty bitmap, 20 bytes.
            let size_at = writer.out.len();
            writer.out.extend_from_slice(&[0; 4]);
            writer.not_valid.write(&mut writer.out);
            fill_size(&mut writer.out, size_at, || "the fsmonitor bitmap".to_owned())?;
            end_extension(&mut writer.out, start)?;
        }

        let trailer = match tail.trailer {
            Trailer::Sha1 => sha1(&writer.out),
            Trailer::Zero => [0; HASH_LEN],
        };
        writer.out.extend_from_slice(&trailer);
        Ok(&writer.out)
    }
}

/// The 62 bytes in front of an entry's path.
fn fixed_part(stat: &IndexStat, mode: Mode, oid: &Oid, flags: u16) -> [u8; ENTRY_FIXED_LEN] {
    let words = [
        stat.ctime_sec,
        stat.ctime_nsec,
        stat.mtime_sec,
        stat.mtime_nsec,
        stat.dev,
        stat.ino,
        mode.as_u32(),
        stat.uid,
        stat.gid,
        stat.size,
    ];
    let mut fixed = [0; ENTRY_FIXED_LEN];
    for (bytes, word) in fixed.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *bytes = word.to_be_bytes();
    }
    fixed[40..60].copy_from_slice(oid.as_bytes());
    fixed[60..].copy_from_slice(&flags.to_be_bytes());
    fixed
}

/// Writes an extension header with a size of zero and returns its offset.
fn begin_extension(out: &mut Vec<u8>, signature: [u8; 4]) -> usize {
    let start = out.len();
    out.extend_from_slice(&signature);
    out.extend_from_slice(&[0; 4]);
    start
}

/// A length as a 32-bit size field states it. Every size field of the
/// file goes through this: the extension sizes and the length of the
/// fsmonitor bitmap. `what` names the part for the error when the length
/// does not fit.
fn size_field(len: usize, what: impl FnOnce() -> String) -> Result<[u8; 4], WriteError> {
    let size = u32::try_from(len).map_err(|_| WriteError::TooLarge { what: what() })?;
    Ok(size.to_be_bytes())
}

/// Writes into the four bytes at `at` the number of bytes that follow
/// them up to the end of `out`.
fn fill_size(out: &mut [u8], at: usize, what: impl FnOnce() -> String) -> Result<(), WriteError> {
    let size = size_field(out.len() - at - 4, what)?;
    out[at..at + 4].copy_from_slice(&size);
    Ok(())
}

/// Fills in the size of the extension that starts at `start` and ends at
/// the end of `out`.
fn end_extension(out: &mut [u8], start: usize) -> Result<(), WriteError> {
    let mut signature = [0; 4];
    signature.copy_from_slice(&out[start..start + 4]);
    fill_size(out, start + 4, || signature_text(&signature))
}

/// Appends `value` in decimal.
fn push_decimal(out: &mut Vec<u8>, mut value: u32) {
    let mut digits = [0u8; 10];
    let mut at = digits.len();
    loop {
        at -= 1;
        // A remainder of ten is a single digit.
        digits[at] = b'0' + u8::try_from(value % 10).unwrap_or(0);
        value /= 10;
        if value == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[at..]);
}

impl IndexWriter {
    /// Appends one cache-tree record: name, NUL, entry count, space,
    /// subtree count, newline, tree id (`write_one` in `cache-tree.c`).
    fn push_node(&mut self, index: usize) {
        let node = &self.nodes[index];
        self.out.extend_from_slice(&self.names[node.name.clone()]);
        self.out.push(0);
        push_decimal(&mut self.out, node.entries);
        self.out.push(b' ');
        push_decimal(&mut self.out, node.children);
        self.out.push(b'\n');
        self.out.extend_from_slice(node.oid.as_bytes());
    }

    /// Collects the direct children of node `index` at the end of `order`,
    /// in the order git keeps subtrees: shorter names first, equal lengths
    /// by bytes (`subtree_name_cmp` in `cache-tree.c`). Returns where the
    /// list starts.
    fn push_children(&mut self, index: usize) -> Result<usize, WriteError> {
        let IndexWriter { nodes, names, order, .. } = self;
        let start = order.len();
        let mut child = index + 1;
        while child < nodes[index].end {
            order.push(child);
            child = nodes[child].end;
        }
        let name = |node: usize| &names[nodes[node].name.clone()];
        let children = &mut order[start..];
        children.sort_unstable_by(|&a, &b| {
            let (a, b) = (name(a), name(b));
            a.len().cmp(&b.len()).then_with(|| a.cmp(b))
        });
        if let Some(pair) = children.windows(2).find(|pair| name(pair[0]) == name(pair[1])) {
            return Err(WriteError::DuplicateTree { path: name(pair[0]).to_vec() });
        }
        Ok(start)
    }

    /// Appends the cache-tree payload: every node before its children,
    /// children in git's subtree order. The walk order (tree order) is not
    /// that order, so each child list is sorted. Iterative, because a
    /// directory chain can be deeper than a call stack should go.
    fn emit_cache_tree(&mut self) -> Result<(), WriteError> {
        self.order.clear();
        self.frames.clear();
        self.push_node(0);
        let start = self.push_children(0)?;
        self.frames.push(Frame { start, next: start });
        while let Some(frame) = self.frames.last_mut() {
            // Lists of deeper nodes are dropped before control returns
            // here, so this node's list ends where `order` ends.
            let Some(&child) = self.order.get(frame.next) else {
                self.order.truncate(frame.start);
                self.frames.pop();
                continue;
            };
            frame.next += 1;
            self.push_node(child);
            let start = self.push_children(child)?;
            self.frames.push(Frame { start, next: start });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::EXTENSION_HEADER_LEN;

    const BLOB: Oid = Oid::from_bytes([0xbb; 20]);
    const TREE: Oid = Oid::from_bytes([0x77; 20]);
    const ROOT: Oid = Oid::from_bytes([0x11; 20]);

    fn file(session: &mut Session<'_>, name: &[u8]) -> Result<(), WriteError> {
        session.entry(name, Mode::Regular, &BLOB, &ZERO_STAT)
    }

    /// The smallest index: no entries, a cache-tree with the root alone.
    /// The bytes are those of `git read-tree` of an empty tree with
    /// `index.version=4` and `index.skipHash=true` (git 2.53).
    #[test]
    fn the_empty_index() {
        let empty_tree: Oid = "4b825dc642cb6eb9a060e54bf8d69288fbee4904".parse().unwrap();
        let mut writer = IndexWriter::new();
        let bytes = writer
            .begin(WriteVersion::V4, &empty_tree)
            .finish(&Tail::plain(Trailer::Zero))
            .unwrap();
        let mut expected = Vec::new();
        expected.extend_from_slice(b"DIRC\0\0\0\x04\0\0\0\0TREE\0\0\0\x19\x000 0\n");
        expected.extend_from_slice(empty_tree.as_bytes());
        expected.extend_from_slice(&[0; 20]);
        assert_eq!(bytes, expected);
    }

    #[test]
    fn version_4_cuts_and_appends() {
        let mut writer = IndexWriter::new();
        let mut session = writer.begin(WriteVersion::V4, &ROOT);
        file(&mut session, b"a.txt").unwrap();
        session.enter_tree(b"a", &TREE).unwrap();
        file(&mut session, b"b").unwrap();
        session.leave_tree().unwrap();
        let bytes = session.finish(&Tail::plain(Trailer::Zero)).unwrap();

        // First entry: cut 0 bytes of nothing, add "a.txt".
        let first = HEADER_LEN + ENTRY_FIXED_LEN;
        assert_eq!(&bytes[first..first + 7], b"\x00a.txt\0");
        // Second entry "a/b": keep "a", cut ".txt", add "/b".
        let second = first + 7 + ENTRY_FIXED_LEN;
        assert_eq!(&bytes[second..second + 4], b"\x04/b\0");
        assert_eq!(&bytes[8..12], &2u32.to_be_bytes());
        // Flags word of the second entry: the path length, 3.
        assert_eq!(&bytes[second - 2..second], &[0, 3]);
    }

    #[test]
    fn cache_tree_orders_subtrees_by_length_then_bytes() {
        let mut writer = IndexWriter::new();
        let mut session = writer.begin(WriteVersion::V4, &ROOT);
        // Tree order: "a-long" < "b" < "c". Subtree order: "b", "c", "a-long".
        for name in [&b"a-long"[..], b"b", b"c"] {
            session.enter_tree(name, &TREE).unwrap();
            file(&mut session, b"f").unwrap();
            session.leave_tree().unwrap();
        }
        let bytes = session.finish(&Tail::plain(Trailer::Zero)).unwrap();
        let at = bytes.windows(4).position(|w| w == b"TREE").unwrap() + EXTENSION_HEADER_LEN;
        let mut expected = Vec::new();
        expected.extend_from_slice(b"\x003 3\n");
        expected.extend_from_slice(ROOT.as_bytes());
        for name in [&b"b"[..], b"c", b"a-long"] {
            expected.extend_from_slice(name);
            expected.extend_from_slice(b"\x001 0\n");
            expected.extend_from_slice(TREE.as_bytes());
        }
        assert_eq!(&bytes[at..bytes.len() - HASH_LEN], expected);
    }

    #[test]
    fn fsmonitor_follows_git_layout() {
        let mut writer = IndexWriter::new();
        let session = writer.begin(WriteVersion::V4, &ROOT);
        let tail = Tail { fsmonitor_token: Some(b"tok-123"), ..Tail::plain(Trailer::Sha1) };
        let bytes = session.finish(&tail).unwrap().to_vec();

        let mut expected = Vec::new();
        expected.extend_from_slice(b"DIRC\0\0\0\x04\0\0\0\0TREE\0\0\0\x19\x000 0\n");
        expected.extend_from_slice(ROOT.as_bytes());
        // Bytes of the extension as git 2.53 wrote it for the token
        // "tok-123": the bitmap is the empty one, every entry valid.
        expected.extend_from_slice(b"FSMN\0\0\0\x24\0\0\0\x02tok-123\0\0\0\0\x14");
        expected.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let trailer = sha1(&expected);
        expected.extend_from_slice(&trailer);
        assert_eq!(bytes, expected);
    }

    #[test]
    fn long_paths_saturate_the_length_bits() {
        let mut writer = IndexWriter::new();
        let mut session = writer.begin(WriteVersion::V4, &ROOT);
        let name = vec![b'n'; 5000];
        file(&mut session, &name).unwrap();
        let bytes = session.finish(&Tail::plain(Trailer::Zero)).unwrap();
        let flags = HEADER_LEN + ENTRY_FIXED_LEN - 2;
        assert_eq!(&bytes[flags..flags + 2], &[0x0f, 0xff]);
    }

    #[test]
    fn misuse_is_an_error() {
        let mut writer = IndexWriter::new();

        let mut session = writer.begin(WriteVersion::V4, &ROOT);
        assert_eq!(session.leave_tree(), Err(WriteError::LeaveAtRoot));
        assert!(matches!(file(&mut session, b"a/b"), Err(WriteError::Name { .. })));
        assert!(matches!(session.enter_tree(b"", &TREE), Err(WriteError::Name { .. })));
        assert!(matches!(
            session.entry(b"d", Mode::Tree, &TREE, &ZERO_STAT),
            Err(WriteError::TreeAsEntry { .. })
        ));

        // Out of order, and twice the same path.
        file(&mut session, b"b").unwrap();
        assert!(matches!(file(&mut session, b"a"), Err(WriteError::Order { .. })));
        assert!(matches!(file(&mut session, b"b"), Err(WriteError::Order { .. })));
        // A directory that sorts before the previous entry.
        session.enter_tree(b"a", &TREE).unwrap();
        assert_eq!(
            file(&mut session, b"z"),
            Err(WriteError::Order { path: b"a/z".to_vec(), previous: b"b".to_vec() })
        );
        assert_eq!(
            session.finish(&Tail::plain(Trailer::Zero)).err(),
            Some(WriteError::OpenTrees { open: 1 })
        );

        let mut session = writer.begin(WriteVersion::V4, &ROOT);
        for _ in 0..2 {
            session.enter_tree(b"dup", &TREE).unwrap();
            session.leave_tree().unwrap();
        }
        assert_eq!(
            session.finish(&Tail::plain(Trailer::Zero)).err(),
            Some(WriteError::DuplicateTree { path: b"dup".to_vec() })
        );

        for token in [&b""[..], b"a\0b"] {
            let tail = Tail { fsmonitor_token: Some(token), ..Tail::plain(Trailer::Zero) };
            let session = writer.begin(WriteVersion::V4, &ROOT);
            assert!(matches!(session.finish(&tail), Err(WriteError::Token { .. })));
        }
        // An extension the writer does not write is refused, not left out.
        let tail = Tail { end_of_index_entries: true, ..Tail::plain(Trailer::Zero) };
        let session = writer.begin(WriteVersion::V4, &ROOT);
        assert_eq!(session.finish(&tail).err(), Some(WriteError::EndOfIndexEntries));
    }

    /// The names git refuses in an index beyond `.git` itself. The rules
    /// are `hr_core::path::judge`, and `tests/git_names.rs` compares
    /// every shape with stock git; this is how the session applies it.
    #[test]
    fn names_git_refuses_are_refused() {
        let link = |session: &mut Session<'_>, name: &[u8]| {
            session.entry(name, Mode::Symlink, &BLOB, &ZERO_STAT)
        };
        let refused = |path: &[u8], rule| Err(WriteError::GitRefuses { path: path.to_vec(), rule });
        let mut writer = IndexWriter::new();
        let mut session = writer.begin(WriteVersion::V4, &ROOT);

        // `.git` itself is hr-core's rule.
        assert!(matches!(file(&mut session, b".GIT"), Err(WriteError::Name { .. })));
        assert!(matches!(session.enter_tree(b".git", &TREE), Err(WriteError::Name { .. })));

        // An entry, whatever its mode.
        assert_eq!(file(&mut session, b"GIT~1"), refused(b"GIT~1", NameRule::DotGit));
        assert_eq!(link(&mut session, b".git."), refused(b".git.", NameRule::DotGit));
        assert_eq!(
            session.entry(b"x\\.git", Mode::Gitlink, &BLOB, &ZERO_STAT),
            refused(b"x\\.git", NameRule::DotGit)
        );
        // A symbolic link only.
        assert_eq!(
            link(&mut session, b".GitModules"),
            refused(b".GitModules", NameRule::GitmodulesLink)
        );
        file(&mut session, b".gitmodules").unwrap();
        session.entry(b".gitmodules~", Mode::Gitlink, &BLOB, &ZERO_STAT).unwrap();

        // Below a directory: refused at the entry, at any depth, and no
        // longer once the directory is left.
        session.enter_tree(b"a", &TREE).unwrap();
        session.enter_tree(b"git~1", &TREE).unwrap();
        session.enter_tree(b"deep", &TREE).unwrap();
        assert_eq!(file(&mut session, b"f"), refused(b"a/git~1/deep/f", NameRule::DotGit));
        session.leave_tree().unwrap();
        session.leave_tree().unwrap();
        session.enter_tree(b"sub", &TREE).unwrap();
        file(&mut session, b"f").unwrap();
        session.leave_tree().unwrap();
        session.leave_tree().unwrap();
        session.enter_tree(b"b", &TREE).unwrap();
        session.enter_tree(b".gitmodules", &TREE).unwrap();
        session.enter_tree(b"deep", &TREE).unwrap();
        file(&mut session, b"f").unwrap();
        assert_eq!(
            link(&mut session, b"l"),
            refused(b"b/.gitmodules/deep/l", NameRule::GitmodulesLink)
        );
        session.leave_tree().unwrap();
        session.leave_tree().unwrap();
        link(&mut session, b"l").unwrap();
        session.leave_tree().unwrap();

        // Nothing of a refused entry reached the file.
        let bytes = session.finish(&Tail::plain(Trailer::Zero)).unwrap();
        assert_eq!(&bytes[8..12], &5u32.to_be_bytes());
    }

    /// Stock git does not write an index that holds an entry with the
    /// all-zero id, whatever the mode, so the writer refuses the entry.
    /// `tests/git_names.rs` asks the binary.
    #[test]
    fn an_entry_with_the_all_zero_id_is_refused() {
        let mut writer = IndexWriter::new();
        let mut session = writer.begin(WriteVersion::V4, &ROOT);
        file(&mut session, b"a").unwrap();
        session.enter_tree(b"d", &TREE).unwrap();
        for mode in [Mode::Regular, Mode::Executable, Mode::Symlink, Mode::Gitlink] {
            assert_eq!(
                session.entry(b"broken", mode, &Oid::ZERO, &ZERO_STAT),
                Err(WriteError::NullId { path: b"d/broken".to_vec() })
            );
        }
        // The id next to it is an id.
        let mut one = [0; 20];
        one[19] = 1;
        session.entry(b"broken", Mode::Gitlink, &Oid::from_bytes(one), &ZERO_STAT).unwrap();
        session.leave_tree().unwrap();

        // Nothing of a refused entry reached the file.
        let bytes = session.finish(&Tail::plain(Trailer::Zero)).unwrap();
        assert_eq!(&bytes[8..12], &2u32.to_be_bytes());
        // The file is the one of the same calls without the refused ones.
        let mut plain = IndexWriter::new();
        let mut session = plain.begin(WriteVersion::V4, &ROOT);
        file(&mut session, b"a").unwrap();
        session.enter_tree(b"d", &TREE).unwrap();
        session.entry(b"broken", Mode::Gitlink, &Oid::from_bytes(one), &ZERO_STAT).unwrap();
        session.leave_tree().unwrap();
        assert_eq!(bytes, session.finish(&Tail::plain(Trailer::Zero)).unwrap());
    }

    /// A gitlink is an entry git checks itself: its position is in the
    /// fsmonitor bitmap. The bitmap is the one git 2.53 wrote for bits 1
    /// and 3 (`ewah::tests::a_literal_word_of_git`); whole files are
    /// compared with stock git in `tests/git_fsmonitor.rs`.
    #[test]
    fn gitlinks_are_in_the_fsmonitor_bitmap() {
        let mut writer = IndexWriter::new();
        let mut session = writer.begin(WriteVersion::V4, &ROOT);
        file(&mut session, b"a").unwrap();
        session.entry(b"b", Mode::Gitlink, &BLOB, &ZERO_STAT).unwrap();
        file(&mut session, b"c").unwrap();
        session.entry(b"d", Mode::Gitlink, &BLOB, &ZERO_STAT).unwrap();
        let tail = Tail { fsmonitor_token: Some(b"t"), ..Tail::plain(Trailer::Zero) };
        let bytes = session.finish(&tail).unwrap();
        let at = bytes.windows(4).position(|w| w == b"FSMN").unwrap();
        let mut expected = b"FSMN\0\0\0\x26\0\0\0\x02t\0\0\0\0\x1c".to_vec();
        // Four bits, two words, the second a literal with bits 1 and 3.
        expected.extend_from_slice(&[0, 0, 0, 4, 0, 0, 0, 2]);
        expected.extend_from_slice(&[0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x0a]);
        expected.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(&bytes[at..bytes.len() - HASH_LEN], expected);

        // The next index of the same writer starts with no gitlink.
        let session = writer.begin(WriteVersion::V4, &ROOT);
        let bytes = session.finish(&tail).unwrap();
        let at = bytes.windows(4).position(|w| w == b"FSMN").unwrap();
        assert_eq!(bytes[at + 4..at + 8], [0, 0, 0, 0x1e]);
    }

    /// The header states the entry count in 32 bits. The counter is set
    /// by hand: 2^32 entries would be 250 GiB of index.
    #[test]
    fn the_entry_count_stops_at_32_bits() {
        let mut writer = IndexWriter::new();
        let mut session = writer.begin(WriteVersion::V4, &ROOT);
        session.entries = u32::MAX - 1;
        file(&mut session, b"a").unwrap();
        assert_eq!(file(&mut session, b"b"), Err(WriteError::TooManyEntries));
        let bytes = session.finish(&Tail::plain(Trailer::Zero)).unwrap();
        assert_eq!(&bytes[8..12], &u32::MAX.to_be_bytes());
    }

    /// Every size field of the file is 32 bits wide, and every one is
    /// made by the same conversion. It is tested on lengths, not on
    /// buffers of that length.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn a_size_field_does_not_wrap() {
        let limit = usize::try_from(u32::MAX).unwrap();
        let what = || "a part".to_owned();
        assert_eq!(size_field(0, what), Ok([0; 4]));
        assert_eq!(size_field(0x0102_0304, what), Ok([1, 2, 3, 4]));
        assert_eq!(size_field(limit, what), Ok([0xff; 4]));
        let too_large = Err(WriteError::TooLarge { what: "a part".to_owned() });
        assert_eq!(size_field(limit + 1, what), too_large);
        assert_eq!(size_field(usize::MAX, what), too_large);
    }

    /// The size of an extension is the number of bytes after its header,
    /// and the error for one that does not fit names its signature.
    #[test]
    fn an_extension_states_its_size() {
        let mut out = b"DIRC....".to_vec();
        let start = begin_extension(&mut out, *b"UNTR");
        out.extend_from_slice(b"opaque");
        assert_eq!(end_extension(&mut out, start), Ok(()));
        assert_eq!(out, b"DIRC....UNTR\0\0\0\x06opaque");
        assert_eq!(
            size_field(usize::MAX, || signature_text(b"UNTR")),
            Err(WriteError::TooLarge { what: "UNTR".to_owned() })
        );
    }

    /// The refusal is reached through the code that fills a size in, not
    /// only through the conversion: an extension and a bitmap of one byte
    /// more than 32 bits state. The buffer is 4 GiB of zero pages the
    /// allocator has not touched and this test does not touch: it costs
    /// address space, not memory. A host that does not hand out that much
    /// address space cannot hold such a part either, so there the test has
    /// nothing to reach and says so.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn a_part_one_byte_too_large_is_refused_where_its_size_is_filled_in() {
        let limit = usize::try_from(u32::MAX).unwrap();
        let header = EXTENSION_HEADER_LEN;
        if Vec::<u8>::new().try_reserve_exact(header + limit + 1).is_err() {
            println!("this host does not hand out 4 GiB of address space: not run");
            return;
        }
        let mut out = vec![0u8; header + limit + 1];
        out[..4].copy_from_slice(b"UNTR");
        let too_large = |what: &str| Err(WriteError::TooLarge { what: what.to_owned() });
        assert_eq!(end_extension(&mut out, 0), too_large("UNTR"));
        assert_eq!(fill_size(&mut out, 4, || "a bitmap".to_owned()), too_large("a bitmap"));
        // Nothing was written into the size field.
        assert_eq!(out[..header], *b"UNTR\0\0\0\0");
        // One byte fewer fits.
        out.truncate(header + limit);
        assert_eq!(end_extension(&mut out, 0), Ok(()));
        assert_eq!(out[..header], *b"UNTR\xff\xff\xff\xff");
    }

    #[test]
    fn a_writer_is_reusable() {
        let mut writer = IndexWriter::new();
        let build = |writer: &mut IndexWriter| {
            let mut session = writer.begin(WriteVersion::V4, &ROOT);
            session.enter_tree(b"d", &TREE).unwrap();
            file(&mut session, b"f").unwrap();
            session.leave_tree().unwrap();
            session.finish(&Tail::plain(Trailer::Sha1)).unwrap().to_vec()
        };
        let first = build(&mut writer);
        // A session abandoned half way must leave nothing behind.
        let mut abandoned = writer.begin(WriteVersion::V4, &TREE);
        abandoned.enter_tree(b"x", &TREE).unwrap();
        file(&mut abandoned, b"y").unwrap();
        assert_eq!(build(&mut writer), first);
    }

    #[test]
    fn decimal_digits() {
        for (value, text) in
            [(0, "0"), (7, "7"), (10, "10"), (100_000, "100000"), (u32::MAX, "4294967295")]
        {
            let mut out = Vec::new();
            push_decimal(&mut out, value);
            assert_eq!(out, text.as_bytes());
        }
    }
}
