//! Read access to the cache-tree extension (`TREE`).
//!
//! The payload is one record per directory, the root first and every
//! directory before its subdirectories (`write_one` in `cache-tree.c`):
//!
//! ```text
//! name NUL entry-count SP subtree-count LF [20-byte tree id]
//! ```
//!
//! The root's name is empty. The entry count is the number of index
//! entries below the directory at any depth, or `-1` for a directory git
//! has invalidated (something below it changed since the tree was last
//! written); an invalidated record has no tree id. The subtrees of one
//! directory are ordered by name length and then by bytes.
//!
//! The reader has one rule of its own for the name of a subtree: it is
//! not empty. Git refuses a tree entry with an empty name
//! (`tests/git_reader.rs`). The rules for the path of an entry
//! (`hr_core::path::validate_path`) do not apply to a name. Git checks a
//! path when an entry enters an index and never looks at the name of a
//! directory without entries, so for a commit that holds an empty tree
//! named `.git`, `.` or `..` stock git writes a record of that name and
//! reads it back (`tests/git_reader.rs`). An entry below such a name is
//! refused as an entry, so the record can only stand for a directory
//! without entries.
//!
//! A name can hold a `/`. For a tree entry named `a/b`, which `git
//! hash-object -t tree --literally` writes, stock git writes a record
//! named `a/b` and reads it back (`tests/git_reader.rs`). The path of a
//! node is the names from the root joined with `/`, so the record `a/b`
//! of the root has the same path as a record `b` below a record `a`.

use std::ops::Range;

use hr_core::Oid;
use hr_core::path::{PathError, SEPARATOR};

use crate::format::HASH_LEN;

/// Why bytes are not a cache-tree extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CacheTreeError {
    /// The payload ends inside a record.
    #[error("record at offset {offset} is cut short")]
    Truncated {
        /// Offset of the record in the payload.
        offset: usize,
    },
    /// The first record has a name. Git reads such a payload as "not the
    /// whole tree" and drops it.
    #[error("the root record has a name")]
    NamedRoot,
    /// A subtree name is empty.
    #[error("record at offset {offset} has an invalid name: {source}")]
    Name {
        /// Offset of the record in the payload.
        offset: usize,
        /// What is wrong with the name.
        source: PathError,
    },
    /// The counts are not the two canonical decimal numbers git writes.
    #[error("record at offset {offset} has malformed counts")]
    Counts {
        /// Offset of the record in the payload.
        offset: usize,
    },
    /// Subtrees are not in git's order, or a name occurs twice. Git
    /// refuses to write such a tree.
    #[error("record at offset {offset} is not after its previous sibling in subtree order")]
    Order {
        /// Offset of the record in the payload.
        offset: usize,
    },
    /// Bytes follow the last record.
    #[error("{extra} bytes follow the last record")]
    Trailing {
        /// Number of bytes left over.
        extra: usize,
    },
}

/// A validated cache-tree extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheTree<'a> {
    data: &'a [u8],
}

/// What git knows about a directory whose record is valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ValidTree {
    /// Index entries below the directory, at any depth.
    pub entry_count: u32,
    /// The tree object the directory's entries hash to.
    pub oid: Oid,
}

/// One directory of the cache-tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheTreeNode<'n> {
    /// The names from the root to the directory, joined with `/`; empty
    /// for the root. A name can hold a `/` itself (module docs).
    pub path: &'n [u8],
    /// Number of subtree records that belong to this directory.
    pub subtrees: u32,
    /// The directory's entry count and tree id, or `None` when git has
    /// invalidated the record.
    pub tree: Option<ValidTree>,
}

/// One record as it lies in the payload.
struct Record {
    name: Range<usize>,
    subtrees: u32,
    tree: Option<ValidTree>,
    end: usize,
}

/// Parses a canonical decimal number (no sign, no leading zero) at `at`.
fn decimal(data: &[u8], at: usize) -> Option<(u32, usize)> {
    let digits = data.get(at..)?.iter().take_while(|byte| byte.is_ascii_digit()).count();
    let text = data.get(at..at + digits)?;
    if digits == 0 || (digits > 1 && text[0] == b'0') {
        return None;
    }
    let mut value: u32 = 0;
    for &digit in text {
        value = value.checked_mul(10)?.checked_add(u32::from(digit - b'0'))?;
    }
    Some((value, at + digits))
}

fn record(data: &[u8], offset: usize) -> Result<Record, CacheTreeError> {
    let truncated = CacheTreeError::Truncated { offset };
    let counts = CacheTreeError::Counts { offset };
    let rest = data.get(offset..).ok_or(truncated)?;
    let name_len = rest.iter().position(|&byte| byte == 0).ok_or(truncated)?;
    let name = offset..offset + name_len;
    let mut at = name.end + 1;

    let invalidated = data.get(at..at + 2) == Some(&b"-1"[..]);
    let entry_count = if invalidated {
        at += 2;
        None
    } else {
        let (count, next) = decimal(data, at).ok_or(counts)?;
        at = next;
        Some(count)
    };
    if data.get(at) != Some(&b' ') {
        return Err(counts);
    }
    let (subtrees, next) = decimal(data, at + 1).ok_or(counts)?;
    if data.get(next) != Some(&b'\n') {
        return Err(counts);
    }
    at = next + 1;

    let tree = match entry_count {
        None => None,
        Some(entry_count) => {
            let bytes = data.get(at..at + HASH_LEN).ok_or(truncated)?;
            at += HASH_LEN;
            let oid = Oid::from_slice(bytes).map_err(|_| truncated)?;
            Some(ValidTree { entry_count, oid })
        }
    };
    Ok(Record { name, subtrees, tree, end: at })
}

/// Checks the name of a subtree record: not empty. A NUL cannot be in
/// it, because the name ends at the first one, and a `/` can: git writes
/// such a name.
fn subtree_name(name: &[u8]) -> Result<(), PathError> {
    if name.is_empty() {
        return Err(PathError::Empty);
    }
    Ok(())
}

/// git's `subtree_name_cmp`: shorter names first, equal lengths by bytes.
fn subtree_order(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

impl<'a> CacheTree<'a> {
    /// Checks every record of the payload.
    pub(crate) fn parse(data: &'a [u8]) -> Result<CacheTree<'a>, CacheTreeError> {
        let mut nodes = CacheTreeNodes::new(data);
        while nodes.step()?.is_some() {}
        if nodes.at != data.len() {
            return Err(CacheTreeError::Trailing { extra: data.len() - nodes.at });
        }
        Ok(CacheTree { data })
    }

    /// A cursor over the directories, the root first, each directory
    /// before its subdirectories.
    #[must_use]
    pub fn nodes(&self) -> CacheTreeNodes<'a> {
        CacheTreeNodes::new(self.data)
    }
}

/// A directory whose subtree records are being read.
#[derive(Debug, Clone)]
struct Open {
    /// Subtree records of this directory not yet read.
    remaining: u32,
    /// Length of this directory's path in the path buffer.
    path_len: usize,
    /// Name of the subtree read last, to check the order of the next.
    previous: Option<Range<usize>>,
}

/// Cursor over the directories of a [`CacheTree`]. It is not an
/// [`Iterator`] because each node borrows the cursor's path buffer:
///
/// ```
/// # fn show(tree: hr_index::CacheTree<'_>) {
/// let mut nodes = tree.nodes();
/// while let Some(node) = nodes.next() {
///     println!("{:?} {:?}", node.path, node.tree);
/// }
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct CacheTreeNodes<'a> {
    data: &'a [u8],
    at: usize,
    started: bool,
    path: Vec<u8>,
    open: Vec<Open>,
}

impl<'a> CacheTreeNodes<'a> {
    fn new(data: &'a [u8]) -> CacheTreeNodes<'a> {
        CacheTreeNodes { data, at: 0, started: false, path: Vec::new(), open: Vec::new() }
    }

    /// The next directory, or `None` after the last.
    // Not `Iterator::next`: the node borrows from the cursor.
    #[allow(clippy::should_implement_trait, reason = "a lending cursor cannot be an Iterator")]
    pub fn next(&mut self) -> Option<CacheTreeNode<'_>> {
        // `CacheTree::parse` ran this same code over the same bytes without
        // an error, so none can occur here.
        self.step().ok().flatten()
    }

    fn step(&mut self) -> Result<Option<CacheTreeNode<'_>>, CacheTreeError> {
        let offset = self.at;
        if self.started {
            while self.open.last().is_some_and(|open| open.remaining == 0) {
                self.open.pop();
            }
            if self.open.is_empty() {
                return Ok(None);
            }
        }
        // A copy of the reference, so that names borrow the payload and
        // not the cursor.
        let data = self.data;
        let record = record(data, offset)?;
        let name = &data[record.name.clone()];

        if let Some(parent) = self.open.last_mut() {
            subtree_name(name).map_err(|source| CacheTreeError::Name { offset, source })?;
            if let Some(previous) = &parent.previous
                && subtree_order(&data[previous.clone()], name).is_ge()
            {
                return Err(CacheTreeError::Order { offset });
            }
            parent.remaining -= 1;
            parent.previous = Some(record.name.clone());
            self.path.truncate(parent.path_len);
            if !self.path.is_empty() {
                self.path.push(SEPARATOR);
            }
            self.path.extend_from_slice(name);
        } else if !name.is_empty() {
            return Err(CacheTreeError::NamedRoot);
        }

        self.started = true;
        self.at = record.end;
        self.open.push(Open {
            remaining: record.subtrees,
            path_len: self.path.len(),
            previous: None,
        });
        Ok(Some(CacheTreeNode { path: &self.path, subtrees: record.subtrees, tree: record.tree }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OID: [u8; 20] = [0xab; 20];

    fn valid(name: &[u8], entries: u32, subtrees: u32) -> Vec<u8> {
        let mut out = name.to_vec();
        out.push(0);
        out.extend_from_slice(format!("{entries} {subtrees}\n").as_bytes());
        out.extend_from_slice(&OID);
        out
    }

    fn invalidated(name: &[u8], subtrees: u32) -> Vec<u8> {
        let mut out = name.to_vec();
        out.push(0);
        out.extend_from_slice(format!("-1 {subtrees}\n").as_bytes());
        out
    }

    fn listing(data: &[u8]) -> Vec<(Vec<u8>, Option<u32>)> {
        let tree = CacheTree::parse(data).unwrap();
        let mut nodes = tree.nodes();
        let mut out = Vec::new();
        while let Some(node) = nodes.next() {
            out.push((node.path.to_vec(), node.tree.map(|tree| tree.entry_count)));
        }
        out
    }

    #[test]
    fn paths_follow_the_nesting() {
        let data = [
            valid(b"", 5, 2),
            valid(b"b", 3, 1),
            invalidated(b"deep", 1),
            valid(b"x", 1, 0),
            valid(b"aa", 2, 0),
        ]
        .concat();
        assert_eq!(
            listing(&data),
            [
                (b"".to_vec(), Some(5)),
                (b"b".to_vec(), Some(3)),
                (b"b/deep".to_vec(), None),
                (b"b/deep/x".to_vec(), Some(1)),
                (b"aa".to_vec(), Some(2)),
            ]
        );
    }

    #[test]
    fn malformed_payloads_are_refused() {
        let parse = |data: &[u8]| CacheTree::parse(data).map(|_| ());
        let root = valid(b"", 1, 0);

        assert_eq!(parse(b""), Err(CacheTreeError::Truncated { offset: 0 }));
        assert_eq!(parse(&root[..root.len() - 1]), Err(CacheTreeError::Truncated { offset: 0 }));
        assert_eq!(parse(&valid(b"x", 1, 0)), Err(CacheTreeError::NamedRoot));
        assert_eq!(
            parse(&[root.clone(), vec![0]].concat()),
            Err(CacheTreeError::Trailing { extra: 1 })
        );
        // A subtree announced and missing.
        assert_eq!(parse(&valid(b"", 1, 1)), Err(CacheTreeError::Truncated { offset: 25 }));

        for counts in
            [&b"1  0\n"[..], b"01 0\n", b"+1 0\n", b"1 0 \n", b"-2 0\n", b"1 -1\n", b"1\n"]
        {
            let mut data = vec![0];
            data.extend_from_slice(counts);
            data.extend_from_slice(&OID);
            assert_eq!(parse(&data), Err(CacheTreeError::Counts { offset: 0 }), "{counts:?}");
        }
        assert_eq!(parse(b"\x0099999999999 0\n"), Err(CacheTreeError::Counts { offset: 0 }));

        let unordered = [valid(b"", 2, 2), valid(b"bb", 1, 0), valid(b"a", 1, 0)].concat();
        assert_eq!(parse(&unordered), Err(CacheTreeError::Order { offset: 52 }));
        let twice = [valid(b"", 2, 2), valid(b"a", 1, 0), valid(b"a", 1, 0)].concat();
        assert_eq!(parse(&twice), Err(CacheTreeError::Order { offset: 51 }));
        let name_error = |source| Err(CacheTreeError::Name { offset: 25, source });
        let no_name = [valid(b"", 1, 1), valid(b"", 1, 0)].concat();
        assert_eq!(parse(&no_name), name_error(PathError::Empty));
    }

    /// Git judges the paths of entries, never the name of a directory
    /// without entries: it writes and reads a record for an empty tree
    /// named `.git`, `.` or `..`. `tests/git_reader.rs` asks the binary.
    #[test]
    fn a_subtree_name_is_judged_as_git_judges_it() {
        for name in [&b".git"[..], b".GIT", b".", b"..", b"git~1", b"x\\.git"] {
            let data = [valid(b"", 1, 1), valid(name, 0, 0)].concat();
            assert_eq!(listing(&data), [(b"".to_vec(), Some(1)), (name.to_vec(), Some(0))]);
            let data = [valid(b"", 1, 1), valid(b"d", 0, 1), valid(name, 0, 0)].concat();
            let below = [&b"d/"[..], name].concat();
            assert_eq!(
                listing(&data),
                [(b"".to_vec(), Some(1)), (b"d".to_vec(), Some(0)), (below, Some(0))],
                "{name:?}"
            );
        }
    }

    #[test]
    fn the_cursor_ends_and_stays_ended() {
        let data = valid(b"", 0, 0);
        let tree = CacheTree::parse(&data).unwrap();
        let mut nodes = tree.nodes();
        assert!(nodes.next().is_some());
        assert!(nodes.next().is_none());
        assert!(nodes.next().is_none());
    }
}
