//! The index reader.
//!
//! [`Index::parse`] checks a whole index file once: the checksum, every
//! entry, and every extension it knows. After that all access is through
//! borrowed views that cannot fail. The reader is strict: it accepts what
//! git writes and refuses anything else, including encodings git would
//! tolerate when reading.
//!
//! A file this reader accepts is one whose entries stock git reads as the
//! reader does. Git has two ways to the entries: one after the other, as
//! the reader goes, and, with `index.threads`, in blocks that start where
//! the entry offset table (`IEOT`) says. So the reader checks that table
//! against the entries ([`OffsetTableError`]). The extensions it keeps as
//! opaque bytes (`UNTR`, `REUC` and any other optional one) are the only
//! bytes it does not account for, and none of them says where an entry is.

use std::cmp::Ordering;
use std::ops::Range;

use hr_core::path::{self, PathError, SEPARATOR};
use hr_core::{IndexStat, Mode, Oid};

use crate::cache_tree::{CacheTree, CacheTreeError};
use crate::format::{
    ENTRY_FIXED_LEN, EOIE_LEN, EXT_CACHE_TREE, EXT_END_OF_INDEX_ENTRIES, EXT_FSMONITOR,
    EXT_OFFSET_TABLE, EXTENSION_HEADER_LEN, EntryFlags, Escaped, FLAG_ASSUME_VALID, FLAG_EXTENDED,
    FLAG_NAME_MASK, FLAG_STAGE_MASK, FLAG_STAGE_SHIFT, HASH_LEN, HEADER_LEN, OFFSET_TABLE_VERSION,
    SIGNATURE, Version, XFLAG_INTENT_TO_ADD, XFLAG_SKIP_WORKTREE, signature_text,
};
use crate::fsmonitor::{Fsmonitor, FsmonitorError};
use crate::hash::{ExtensionHeaderHash, sha1};
use crate::varint;

/// What the last 20 bytes of a parsed index were.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Checksum {
    /// The SHA-1 of everything before them, and it matched.
    Sha1,
    /// Twenty zero bytes: the file was written with `index.skipHash=true`
    /// and carries no checksum. Git accepts such a file as it is.
    Skipped,
}

/// Why an entry was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EntryError {
    /// The file ends inside the entry.
    #[error("the entry is cut short")]
    Truncated,
    /// The mode is not one git stores in an index: 100644, 100755, 120000
    /// or 160000. A tree mode (40000) marks a sparse index, which this
    /// crate refuses.
    #[error("mode {raw:o} is not an index entry mode")]
    Mode {
        /// The mode word found.
        raw: u32,
    },
    /// The extended-flags bit in a version 2 file. Git writes version 3
    /// when an entry needs the second flags word.
    #[error("extended flags in a version 2 index")]
    ExtendedFlagsInV2,
    /// A bit in the extended flags word that git 2.53 does not define.
    #[error("unknown extended flags {raw:#06x}")]
    UnknownExtendedFlags {
        /// The extended flags word found.
        raw: u16,
    },
    /// A version 4 entry cuts more bytes than the previous path has.
    #[error("cuts {cut} bytes from a previous path of {previous} bytes")]
    Prefix {
        /// Bytes the entry wants removed.
        cut: usize,
        /// Length of the previous path.
        previous: usize,
    },
    /// The length bits of the flags word disagree with the path.
    #[error("the length bits of the flags word do not match the path")]
    NameLength,
    /// Padding bytes that are not NUL.
    #[error("padding is not NUL bytes")]
    Padding,
    /// The path is not a valid repository path.
    #[error("invalid path: {0}")]
    Path(#[from] PathError),
    /// The entry does not sort after the one before it (by path, then by
    /// stage). Git refuses such an index.
    #[error("the entry does not sort after the previous entry")]
    Order,
}

/// Why the end-of-index-entries extension was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EoieError {
    /// The payload is not an offset and a SHA-1.
    #[error("payload is {actual} bytes, not 24")]
    Length {
        /// Bytes present.
        actual: usize,
    },
    /// The recorded offset is not where the entries end.
    #[error("records offset {recorded}, the entries end at {actual}")]
    Offset {
        /// Offset stored in the extension.
        recorded: u32,
        /// Offset at which the entries end.
        actual: usize,
    },
    /// The hash over the preceding extension headers does not match.
    #[error("the hash over the extension headers does not match")]
    Hash,
    /// Another extension follows. Git writes this extension last and only
    /// looks for it there.
    #[error("is not the last extension")]
    NotLast,
}

/// Why the entry offset table (`IEOT`) was refused.
///
/// Git writes the table when `index.threads` is set to something other
/// than 1: the entries then lie in blocks, and the table gives the offset
/// and the entry count of each. A reader with `index.threads` of 3 or more
/// starts at those offsets, each block with no path before it, and never
/// compares the result with the entries read one after the other. A table
/// that does not fit the entries makes it list other entries, with no
/// error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OffsetTableError {
    /// The payload is not a version and one or more blocks of eight bytes.
    #[error("payload of {actual} bytes is not a version and blocks of 8 bytes")]
    Length {
        /// Bytes present.
        actual: usize,
    },
    /// A table version other than 1, the only one git writes.
    #[error("table version {version} is not supported, only version 1 is")]
    Version {
        /// The version found.
        version: u32,
    },
    /// A block does not start where the first entry after the blocks
    /// before it starts.
    #[error("block {block} is recorded at offset {recorded}, its first entry is at {actual}")]
    Offset {
        /// The block, counted from zero.
        block: usize,
        /// Offset stored in the table.
        recorded: u32,
        /// Offset of the entry the block has to start with.
        actual: usize,
    },
    /// The first entry of a block takes bytes from the path of the entry
    /// before it (version 4). Git reads that entry with no path before it.
    #[error("the first entry of block {block} continues the path of the entry before it")]
    Prefix {
        /// The block, counted from zero.
        block: usize,
    },
    /// The blocks together hold another number of entries than the index.
    #[error("the blocks hold {recorded} entries, the index has {actual}")]
    Count {
        /// Sum of the entry counts in the table.
        recorded: u64,
        /// Number of entries in the index.
        actual: u32,
    },
}

/// Why an extension was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ExtensionError {
    /// The payload runs past the end of the file.
    #[error("the payload runs past the end of the file")]
    Truncated,
    /// The signature does not start with an upper-case letter, so git
    /// must understand the extension to use the index, and this crate
    /// does not: `link` (split index) and `sdir` (sparse index) are the
    /// two git 2.53 knows, and hyperrepo uses neither.
    #[error("mandatory extension that this reader does not support")]
    Mandatory,
    /// The extension occurs twice.
    #[error("occurs twice")]
    Duplicate,
    /// A malformed cache-tree.
    #[error("{0}")]
    CacheTree(#[from] CacheTreeError),
    /// A malformed fsmonitor extension.
    #[error("{0}")]
    Fsmonitor(#[from] FsmonitorError),
    /// A malformed end-of-index-entries extension.
    #[error("{0}")]
    EndOfIndexEntries(#[from] EoieError),
    /// An entry offset table that does not describe the entries.
    #[error("{0}")]
    OffsetTable(#[from] OffsetTableError),
}

/// Why bytes are not an index file this crate reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    /// Shorter than a header and a trailer.
    #[error("{len} bytes is too short for an index file")]
    TooShort {
        /// Length of the input.
        len: usize,
    },
    /// The file does not start with `DIRC`.
    #[error("not an index file: the signature is not DIRC")]
    Signature,
    /// A format version other than 2, 3 or 4.
    #[error("index format version {version} is not supported, only 2, 3 and 4 are")]
    Version {
        /// The version in the header.
        version: u32,
    },
    /// The trailer is neither the SHA-1 of the content nor all zero.
    #[error("the checksum does not match the content")]
    Checksum,
    /// An entry is malformed.
    #[error("entry {index}: {source}")]
    Entry {
        /// Position of the entry, counted from zero.
        index: u32,
        /// What is wrong with it.
        source: EntryError,
    },
    /// The file ends inside an extension header.
    #[error("extension header at offset {offset} is cut short")]
    ExtensionHeader {
        /// Offset of the header in the file.
        offset: usize,
    },
    /// An extension is malformed or unsupported.
    #[error("extension {}: {source}", signature_text(.signature))]
    Extension {
        /// The extension's signature.
        signature: [u8; 4],
        /// What is wrong with it.
        source: ExtensionError,
    },
}

/// One index entry. `path` borrows from the cursor that produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry<'e> {
    /// The full path.
    pub path: &'e [u8],
    /// The nine stat words, as stored.
    pub stat: IndexStat,
    /// The mode: never [`Mode::Tree`].
    pub mode: Mode,
    /// The blob, or for a gitlink the commit.
    pub oid: Oid,
    /// Stage and flag bits.
    pub flags: EntryFlags,
}

/// One extension as it lies in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extension<'a> {
    /// The four signature bytes, for example `TREE`.
    pub signature: [u8; 4],
    /// The payload.
    pub data: &'a [u8],
    /// Offset of the payload's first byte in the file. A caller that
    /// patches a copy of the file (a template) adds to it the position it
    /// found inside `data`.
    pub offset: usize,
}

/// A validated index file, borrowed from the bytes it was parsed from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index<'a> {
    data: &'a [u8],
    version: Version,
    entry_count: u32,
    /// Offset of the first byte after the entries.
    entries_end: usize,
    checksum: Checksum,
    cache_tree: Option<Range<usize>>,
    fsmonitor: Option<Range<usize>>,
    end_of_index_entries: bool,
}

fn be32(data: &[u8], at: usize) -> Option<u32> {
    let bytes = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

fn be16(data: &[u8], at: usize) -> Option<u16> {
    let bytes = data.get(at..at.checked_add(2)?)?;
    Some(u16::from_be_bytes(bytes.try_into().ok()?))
}

/// An entry without its path, which the decoder leaves in a buffer.
struct Decoded {
    stat: IndexStat,
    mode: Mode,
    oid: Oid,
    flags: EntryFlags,
    /// Offset of the next entry.
    end: usize,
    /// How this entry's path compares with the previous entry's.
    order: Ordering,
    /// How many bytes at the start of the path come from the previous
    /// entry's path. Zero in versions 2 and 3, which store each path whole.
    keep: usize,
}

/// Decodes the entry at `at`. On entry `path` holds the previous entry's
/// path (empty before the first); on return it holds this entry's.
fn decode(
    body: &[u8],
    version: Version,
    at: usize,
    path: &mut Vec<u8>,
) -> Result<Decoded, EntryError> {
    let truncated = EntryError::Truncated;
    let word = |index: usize| be32(body, at + 4 * index).ok_or(truncated);
    let stat = IndexStat {
        ctime_sec: word(0)?,
        ctime_nsec: word(1)?,
        mtime_sec: word(2)?,
        mtime_nsec: word(3)?,
        dev: word(4)?,
        ino: word(5)?,
        uid: word(7)?,
        gid: word(8)?,
        size: word(9)?,
    };
    let raw_mode = word(6)?;
    let mode = match Mode::from_u32(raw_mode) {
        Ok(mode) if !mode.is_tree() => mode,
        _ => return Err(EntryError::Mode { raw: raw_mode }),
    };
    let oid = body
        .get(at + 40..at + 60)
        .and_then(|bytes| Oid::from_slice(bytes).ok())
        .ok_or(truncated)?;
    let flags_word = be16(body, at + 60).ok_or(truncated)?;
    let mut flags = EntryFlags {
        assume_valid: flags_word & FLAG_ASSUME_VALID != 0,
        stage: u8::try_from((flags_word & FLAG_STAGE_MASK) >> FLAG_STAGE_SHIFT).unwrap_or(0),
        skip_worktree: false,
        intent_to_add: false,
    };
    let mut name_at = at + ENTRY_FIXED_LEN;
    if flags_word & FLAG_EXTENDED != 0 {
        if version == Version::V2 {
            return Err(EntryError::ExtendedFlagsInV2);
        }
        let extended = be16(body, name_at).ok_or(truncated)?;
        if extended & !(XFLAG_SKIP_WORKTREE | XFLAG_INTENT_TO_ADD) != 0 {
            return Err(EntryError::UnknownExtendedFlags { raw: extended });
        }
        flags.skip_worktree = extended & XFLAG_SKIP_WORKTREE != 0;
        flags.intent_to_add = extended & XFLAG_INTENT_TO_ADD != 0;
        name_at += 2;
    }
    let name_bits = usize::from(flags_word & FLAG_NAME_MASK);
    let longest = usize::from(FLAG_NAME_MASK);
    let rest = body.get(name_at..).ok_or(truncated)?;

    let (end, order, keep) = match version {
        Version::V2 | Version::V3 => {
            // The length bits state the length, unless the path is too
            // long for them; then the path runs to the first NUL.
            let len = if name_bits < longest {
                name_bits
            } else {
                rest.iter().position(|&byte| byte == 0).ok_or(truncated)?
            };
            if len < name_bits {
                return Err(EntryError::NameLength);
            }
            let name = rest.get(..len).ok_or(truncated)?;
            // One to eight NUL bytes bring the entry to a multiple of eight.
            let entry_len = (name_at - at + len + 8) & !7;
            let padding = body.get(name_at + len..at + entry_len).ok_or(truncated)?;
            if padding.iter().any(|&byte| byte != 0) {
                return Err(EntryError::Padding);
            }
            let order = name.cmp(path.as_slice());
            path.clear();
            path.extend_from_slice(name);
            (at + entry_len, order, 0)
        }
        Version::V4 => {
            let (cut, used) = varint::decode(rest).ok_or(truncated)?;
            let keep = path
                .len()
                .checked_sub(cut)
                .ok_or(EntryError::Prefix { cut, previous: path.len() })?;
            let rest = &rest[used..];
            let added = rest.iter().position(|&byte| byte == 0).ok_or(truncated)?;
            let order = rest[..added].cmp(&path[keep..]);
            path.truncate(keep);
            path.extend_from_slice(&rest[..added]);
            if name_bits != path.len().min(longest) {
                return Err(EntryError::NameLength);
            }
            (name_at + used + added + 1, order, keep)
        }
    };
    Ok(Decoded { stat, mode, oid, flags, end, order, keep })
}

/// How far before the first new byte of a version 4 path its check starts
/// again: one byte more than the longest name `path::validate_path`
/// refuses for its spelling, `.git`.
const LOOK_BACK: usize = 5;

/// `path::validate_path` for the path of an entry whose first `keep` bytes
/// are the start of the previous entry's path, which passed this check.
///
/// A version 4 entry stores only the end of its path, so a small file can
/// hold long paths, and a check of every path from its first byte costs
/// the square of the file's size. Only the components with a new byte
/// need the check. It starts after the last separator among the last five
/// kept bytes. When there is none, the component with the first new byte
/// has five bytes or more before it: it is not empty, it is longer than
/// every name the check refuses for its spelling (`.`, `..`, `.git`), and
/// its kept bytes held no NUL in the previous path. So a check that starts
/// five bytes back gives the same answer.
fn validate_from(path: &[u8], keep: usize) -> Result<(), PathError> {
    match validate_tail(path, keep) {
        Ok(()) => Ok(()),
        // Refused: the whole path once, for an error that says where in
        // the path, and the parse ends here.
        Err(_) => path::validate_path(path),
    }
}

/// The short check of [`validate_from`]: the path from [`check_start`]
/// on. It accepts exactly the paths the check of the whole path accepts.
/// That it refuses none of them is what keeps the time of a parse in
/// proportion to the file: only a path that ends the parse is read from
/// its first byte.
fn validate_tail(path: &[u8], keep: usize) -> Result<(), PathError> {
    path::validate_path(&path[check_start(path, keep)..])
}

/// Where [`validate_from`] starts: at most [`LOOK_BACK`] bytes before the
/// first new byte.
fn check_start(path: &[u8], keep: usize) -> usize {
    let window = keep.saturating_sub(LOOK_BACK);
    path[window..keep]
        .iter()
        .rposition(|&byte| byte == SEPARATOR)
        .map_or(window, |at| window + at + 1)
}

/// Checks the entry offset table against the entries, which `Index::parse`
/// has read one after the other: every block starts where its first entry
/// starts, that entry takes nothing from the path before it, and the
/// blocks hold all the entries. Stock git then reads the same entries from
/// the blocks as from the start of the file.
fn check_offset_table(
    payload: &[u8],
    body: &[u8],
    version: Version,
    entry_count: u32,
) -> Result<(), OffsetTableError> {
    let length = OffsetTableError::Length { actual: payload.len() };
    let table_version = be32(payload, 0).ok_or(length)?;
    if table_version != OFFSET_TABLE_VERSION {
        return Err(OffsetTableError::Version { version: table_version });
    }
    let (blocks, rest) = payload[4..].as_chunks::<8>();
    if blocks.is_empty() || !rest.is_empty() {
        return Err(length);
    }
    let mut at = HEADER_LEN;
    let mut path = Vec::new();
    // Entries of the index not yet in a block, and entries the table states.
    let mut left = entry_count;
    let mut recorded = 0u64;
    for (block, record) in blocks.iter().enumerate() {
        let &[a, b, c, d, e, f, g, h] = record;
        let (offset, count) = (u32::from_be_bytes([a, b, c, d]), u32::from_be_bytes([e, f, g, h]));
        recorded += u64::from(count);
        if usize::try_from(offset) != Ok(at) {
            return Err(OffsetTableError::Offset { block, recorded: offset, actual: at });
        }
        for entry in 0..count.min(left) {
            // `Index::parse` decoded these entries, so this cannot fail.
            let Ok(decoded) = decode(body, version, at, &mut path) else {
                return Err(OffsetTableError::Offset { block, recorded: offset, actual: at });
            };
            if entry == 0 && decoded.keep != 0 {
                return Err(OffsetTableError::Prefix { block });
            }
            at = decoded.end;
        }
        left -= count.min(left);
    }
    if recorded != u64::from(entry_count) {
        return Err(OffsetTableError::Count { recorded, actual: entry_count });
    }
    Ok(())
}

impl<'a> Index<'a> {
    /// Parses and fully validates an index file.
    ///
    /// Checked: the header; the trailer (a matching SHA-1, or all zero);
    /// every entry (bounds, mode, flags, path validity, strict order);
    /// every extension header; the cache-tree, fsmonitor and
    /// end-of-index-entries extensions in full; the entry offset table
    /// against the entries. An extension with another signature is kept
    /// as opaque bytes when its signature starts with an upper-case letter
    /// and is an error otherwise.
    ///
    /// The time is in proportion to the length of `data`, whatever the
    /// paths are. The paths of a version 4 file can be much longer
    /// together than the file: a caller that reads every path from
    /// [`Index::entries`], and [`Index::check_cache_tree`], pay for their
    /// length.
    pub fn parse(data: &'a [u8]) -> Result<Index<'a>, ReadError> {
        if data.len() < HEADER_LEN + HASH_LEN {
            return Err(ReadError::TooShort { len: data.len() });
        }
        if data[..4] != SIGNATURE {
            return Err(ReadError::Signature);
        }
        let raw_version = be32(data, 4).ok_or(ReadError::Signature)?;
        let version =
            Version::from_u32(raw_version).ok_or(ReadError::Version { version: raw_version })?;
        let entry_count = be32(data, 8).ok_or(ReadError::Signature)?;

        let (body, trailer) = data.split_at(data.len() - HASH_LEN);
        let checksum = if trailer.iter().all(|&byte| byte == 0) {
            Checksum::Skipped
        } else if sha1(body) == trailer {
            Checksum::Sha1
        } else {
            return Err(ReadError::Checksum);
        };

        let mut at = HEADER_LEN;
        let mut path = Vec::new();
        let mut previous_stage = 0;
        for index in 0..entry_count {
            let entry = |source| ReadError::Entry { index, source };
            let decoded = decode(body, version, at, &mut path).map_err(entry)?;
            validate_from(&path, decoded.keep).map_err(|source| entry(source.into()))?;
            let ordered = match decoded.order {
                Ordering::Greater => true,
                Ordering::Equal => decoded.flags.stage > previous_stage,
                Ordering::Less => false,
            };
            if !ordered {
                return Err(entry(EntryError::Order));
            }
            previous_stage = decoded.flags.stage;
            at = decoded.end;
        }
        let entries_end = at;

        let mut cache_tree = None;
        let mut fsmonitor = None;
        let mut offset_table = false;
        let mut end_of_index_entries = false;
        let mut headers = ExtensionHeaderHash::default();
        while at < body.len() {
            let header = body
                .get(at..at + EXTENSION_HEADER_LEN)
                .ok_or(ReadError::ExtensionHeader { offset: at })?;
            let mut signature = [0; 4];
            signature.copy_from_slice(&header[..4]);
            let extension = |source| ReadError::Extension { signature, source };
            let size = be32(header, 4).ok_or(ReadError::ExtensionHeader { offset: at })?;
            let start = at + EXTENSION_HEADER_LEN;
            let range = usize::try_from(size)
                .ok()
                .and_then(|size| start.checked_add(size))
                .filter(|&end| end <= body.len())
                .map(|end| start..end)
                .ok_or(extension(ExtensionError::Truncated))?;
            let payload = &body[range.clone()];
            if end_of_index_entries {
                return Err(ReadError::Extension {
                    signature: EXT_END_OF_INDEX_ENTRIES,
                    source: EoieError::NotLast.into(),
                });
            }

            if signature == EXT_CACHE_TREE {
                if cache_tree.is_some() {
                    return Err(extension(ExtensionError::Duplicate));
                }
                CacheTree::parse(payload).map_err(|source| extension(source.into()))?;
                cache_tree = Some(range.clone());
            } else if signature == EXT_FSMONITOR {
                if fsmonitor.is_some() {
                    return Err(extension(ExtensionError::Duplicate));
                }
                Fsmonitor::parse(payload, entry_count)
                    .map_err(|source| extension(source.into()))?;
                fsmonitor = Some(range.clone());
            } else if signature == EXT_END_OF_INDEX_ENTRIES {
                let (Some(recorded), EOIE_LEN) = (be32(payload, 0), payload.len()) else {
                    let source = EoieError::Length { actual: payload.len() };
                    return Err(extension(source.into()));
                };
                if usize::try_from(recorded) != Ok(entries_end) {
                    let source = EoieError::Offset { recorded, actual: entries_end };
                    return Err(extension(source.into()));
                }
                if payload[4..] != headers.clone().finish() {
                    return Err(extension(EoieError::Hash.into()));
                }
                end_of_index_entries = true;
            } else if signature == EXT_OFFSET_TABLE {
                if offset_table {
                    return Err(extension(ExtensionError::Duplicate));
                }
                check_offset_table(payload, body, version, entry_count)
                    .map_err(|source| extension(source.into()))?;
                offset_table = true;
            } else if !signature[0].is_ascii_uppercase() {
                return Err(extension(ExtensionError::Mandatory));
            }
            headers.add(signature, size);
            at = range.end;
        }

        Ok(Index {
            data,
            version,
            entry_count,
            entries_end,
            checksum,
            cache_tree,
            fsmonitor,
            end_of_index_entries,
        })
    }

    /// The format version in the header.
    #[must_use]
    pub fn version(&self) -> Version {
        self.version
    }

    /// The number of entries.
    #[must_use]
    pub fn entry_count(&self) -> u32 {
        self.entry_count
    }

    /// What the trailer was.
    #[must_use]
    pub fn checksum(&self) -> Checksum {
        self.checksum
    }

    /// The file without its trailer.
    fn body(&self) -> &'a [u8] {
        &self.data[..self.data.len() - HASH_LEN]
    }

    /// A cursor over the entries, in index order.
    #[must_use]
    pub fn entries(&self) -> Entries<'a> {
        Entries {
            body: &self.data[..self.entries_end],
            version: self.version,
            at: HEADER_LEN,
            remaining: self.entry_count,
            path: Vec::new(),
        }
    }

    /// Every extension, in file order, known or not.
    #[must_use]
    pub fn extensions(&self) -> Extensions<'a> {
        Extensions { body: self.body(), at: self.entries_end }
    }

    /// The cache-tree extension, if the file has one.
    #[must_use]
    pub fn cache_tree(&self) -> Option<CacheTree<'a>> {
        let payload = &self.data[self.cache_tree.clone()?];
        // Validated by `parse`, so this cannot fail.
        CacheTree::parse(payload).ok()
    }

    /// The fsmonitor extension, if the file has one.
    #[must_use]
    pub fn fsmonitor(&self) -> Option<Fsmonitor<'a>> {
        let payload = &self.data[self.fsmonitor.clone()?];
        // Validated by `parse`, so this cannot fail.
        Fsmonitor::parse(payload, self.entry_count).ok()
    }

    /// True when the file ends with a (verified) end-of-index-entries
    /// extension.
    #[must_use]
    pub fn has_end_of_index_entries(&self) -> bool {
        self.end_of_index_entries
    }

    /// Checks the cache-tree against the entries: what a doctor command
    /// needs to know before it trusts the tree. `Ok` when the file has no
    /// cache-tree.
    ///
    /// For every directory whose record is valid: its entry count equals
    /// the number of entries below it; every subdirectory that holds an
    /// entry has a record; and no record below it is invalidated. Tree
    /// ids are not checked: that needs the object store.
    ///
    /// A record whose name holds a `/` (git writes one for a tree entry
    /// of such a name) can be compared with the wrong directory: the
    /// bytes after the last `/` of its path are looked up as a name in
    /// the directory of the record above it. For a cache-tree with such
    /// a record the answer can be wrong either way.
    ///
    /// When several things are wrong, a wrong entry count is reported
    /// before an invalidated record, and that before a missing one.
    ///
    /// Unlike the cursors this allocates: a few words and the name for
    /// each directory that holds an entry, however deep the directories
    /// nest (`tests/cache_tree_memory.rs`).
    pub fn check_cache_tree(&self) -> Result<(), CacheTreeMismatch> {
        let Some(tree) = self.cache_tree() else {
            return Ok(());
        };
        let mut directories = Directories::of(self);

        // A record whose subtree records are being read.
        struct Frame {
            /// The directory the record is about, if it holds an entry.
            directory: Option<usize>,
            valid: bool,
            /// Subtree records not yet read.
            remaining: u32,
        }
        let mut frames: Vec<Frame> = Vec::new();
        let mut invalidated = None;
        let mut nodes = tree.nodes();
        while let Some(node) = nodes.next() {
            while frames.last().is_some_and(|frame| frame.remaining == 0) {
                frames.pop();
            }
            let (directory, parent_valid) = match frames.last_mut() {
                // The first record is the root's.
                None => (Some(0), false),
                Some(parent) => {
                    parent.remaining -= 1;
                    let name = path::split_parent(node.path).1;
                    let directory =
                        parent.directory.and_then(|parent| directories.child(parent, name));
                    (directory, parent.valid)
                }
            };
            let below = directory.map_or(0, |index| directories.all[index].below);
            let count = node.tree.map(|tree| tree.entry_count);
            if let Some(count) = count.filter(|&count| count != below) {
                return Err(CacheTreeMismatch::EntryCount {
                    path: node.path.to_vec(),
                    recorded: count,
                    actual: below,
                });
            }
            if count.is_none() && parent_valid && invalidated.is_none() {
                invalidated = Some(node.path.to_vec());
            }
            if let Some(index) = directory {
                directories.all[index].recorded =
                    if count.is_some() { Recorded::Valid } else { Recorded::Invalidated };
            }
            frames.push(Frame { directory, valid: count.is_some(), remaining: node.subtrees });
        }
        if let Some(path) = invalidated {
            return Err(CacheTreeMismatch::InvalidatedBelowValid { path });
        }
        for (index, directory) in directories.all.iter().enumerate().skip(1) {
            if directory.recorded == Recorded::Missing
                && directories.all[directory.parent].recorded == Recorded::Valid
            {
                return Err(CacheTreeMismatch::MissingSubtree { path: directories.path(index) });
            }
        }
        Ok(())
    }
}

/// What the cache-tree says about a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recorded {
    /// It has no record.
    Missing,
    /// Its record is invalidated.
    Invalidated,
    /// Its record is valid.
    Valid,
}

/// A directory that holds an index entry, at any depth.
#[derive(Debug)]
struct Directory {
    /// Index of the parent directory. The root, at index 0, is its own.
    parent: usize,
    /// The name within the parent, as a range of `Directories::names`.
    name: Range<usize>,
    /// Entries below the directory, at any depth.
    below: u32,
    recorded: Recorded,
}

/// The directories of an index, for [`Index::check_cache_tree`]. Each is
/// kept once, with its own name and the index of its parent, not with its
/// full path: a chain of directories is as long as it is deep, and the
/// paths of all its links together would be the square of that.
#[derive(Debug)]
struct Directories {
    /// The root first, and every directory after its parent.
    all: Vec<Directory>,
    /// The names of all directories, concatenated.
    names: Vec<u8>,
    /// Every directory but the root, ordered by parent and then by name.
    by_name: Vec<usize>,
}

impl Directories {
    fn of(index: &Index<'_>) -> Directories {
        let mut entries = index.entries();
        let root = Directory { parent: 0, name: 0..0, below: 0, recorded: Recorded::Missing };
        let mut all = vec![root];
        let mut names = Vec::new();
        // The directories above the previous entry, outermost first: the
        // index of each and the length of its path. The entries of an
        // index are in the byte order of their paths, so the entries of
        // one directory follow each other, and a directory that is closed
        // here does not come back.
        let mut open: Vec<(usize, usize)> = Vec::new();
        // The path of the directory of the previous entry.
        let mut previous: Vec<u8> = Vec::new();
        while let Some(entry) = entries.next() {
            let dir = path::split_parent(entry.path).0;
            let shared = dir.iter().zip(&previous).take_while(|(a, b)| a == b).count();
            while let Some(&(_, len)) = open.last() {
                if len <= shared && (len == dir.len() || dir[len] == SEPARATOR) {
                    break;
                }
                open.pop();
            }
            let mut at = open.last().map_or(0, |&(_, len)| len + 1);
            while at < dir.len() {
                let end = dir[at..]
                    .iter()
                    .position(|&byte| byte == SEPARATOR)
                    .map_or(dir.len(), |len| at + len);
                let parent = open.last().map_or(0, |&(index, _)| index);
                let start = names.len();
                names.extend_from_slice(&dir[at..end]);
                open.push((all.len(), end));
                all.push(Directory {
                    parent,
                    name: start..names.len(),
                    below: 0,
                    recorded: Recorded::Missing,
                });
                at = end + 1;
            }
            // So far `below` counts the entries of the directory itself.
            all[open.last().map_or(0, |&(index, _)| index)].below += 1;
            previous.clear();
            previous.extend_from_slice(dir);
        }
        // A directory has a higher index than its parent, so from the end
        // every count is complete before it is added to the parent's.
        for index in (1..all.len()).rev() {
            let parent = all[index].parent;
            all[parent].below += all[index].below;
        }
        let key = |index: usize| (all[index].parent, &names[all[index].name.clone()]);
        let mut by_name: Vec<usize> = (1..all.len()).collect();
        by_name.sort_unstable_by(|&a, &b| key(a).cmp(&key(b)));
        Directories { all, names, by_name }
    }

    /// The directory `name` of the directory `parent`, if it holds an entry.
    fn child(&self, parent: usize, name: &[u8]) -> Option<usize> {
        let found = self.by_name.binary_search_by(|&index| {
            let directory = &self.all[index];
            directory.parent.cmp(&parent).then_with(|| self.names[directory.name.clone()].cmp(name))
        });
        found.ok().map(|at| self.by_name[at])
    }

    /// The full path of a directory, for an error.
    fn path(&self, mut index: usize) -> Vec<u8> {
        let mut chain = Vec::new();
        while index != 0 {
            chain.push(index);
            index = self.all[index].parent;
        }
        let mut path = Vec::new();
        for &index in chain.iter().rev() {
            if !path.is_empty() {
                path.push(SEPARATOR);
            }
            path.extend_from_slice(&self.names[self.all[index].name.clone()]);
        }
        path
    }
}

/// A cache-tree that does not describe the entries of its index.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CacheTreeMismatch {
    /// A valid record states another number of entries than the index
    /// holds below that directory.
    #[error("tree '{}' records {recorded} entries, the index has {actual}", Escaped(.path))]
    EntryCount {
        /// Path of the directory; empty for the root.
        path: Vec<u8>,
        /// Count in the cache-tree.
        recorded: u32,
        /// Entries below the directory.
        actual: u32,
    },
    /// A directory with entries has no record although its parent's record
    /// is valid. Git aborts when it uses such a tree.
    #[error("tree '{}' has entries and no record below a valid parent", Escaped(.path))]
    MissingSubtree {
        /// Path of the directory.
        path: Vec<u8>,
    },
    /// An invalidated record below a valid one. Git invalidates every
    /// ancestor of a changed path, so this cannot come from git.
    #[error("tree '{}' is invalidated below a valid parent", Escaped(.path))]
    InvalidatedBelowValid {
        /// Path of the directory.
        path: Vec<u8>,
    },
}

/// Cursor over the entries of an [`Index`]. It is not an [`Iterator`]
/// because each entry's path borrows the cursor's buffer (version 4
/// stores paths as differences, so a path exists only once it is put
/// together):
///
/// ```
/// # fn show(index: &hr_index::Index<'_>) {
/// let mut entries = index.entries();
/// while let Some(entry) = entries.next() {
///     println!("{:?} {}", entry.path, entry.oid);
/// }
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct Entries<'a> {
    body: &'a [u8],
    version: Version,
    at: usize,
    remaining: u32,
    path: Vec<u8>,
}

impl Entries<'_> {
    /// The next entry, or `None` after the last.
    // Not `Iterator::next`: the entry borrows from the cursor.
    #[allow(clippy::should_implement_trait, reason = "a lending cursor cannot be an Iterator")]
    pub fn next(&mut self) -> Option<Entry<'_>> {
        if self.remaining == 0 {
            return None;
        }
        // `Index::parse` ran this same decoder over the same bytes without
        // an error, so none can occur here.
        let decoded = decode(self.body, self.version, self.at, &mut self.path).ok()?;
        self.remaining -= 1;
        self.at = decoded.end;
        Some(Entry {
            path: &self.path,
            stat: decoded.stat,
            mode: decoded.mode,
            oid: decoded.oid,
            flags: decoded.flags,
        })
    }
}

/// Iterator over the extensions of an [`Index`], in file order.
#[derive(Debug, Clone)]
pub struct Extensions<'a> {
    body: &'a [u8],
    at: usize,
}

impl<'a> Iterator for Extensions<'a> {
    type Item = Extension<'a>;

    fn next(&mut self) -> Option<Extension<'a>> {
        // `Index::parse` checked every header and bound.
        let header = self.body.get(self.at..self.at + EXTENSION_HEADER_LEN)?;
        let mut signature = [0; 4];
        signature.copy_from_slice(&header[..4]);
        let size = usize::try_from(be32(header, 4)?).ok()?;
        let start = self.at + EXTENSION_HEADER_LEN;
        let data = self.body.get(start..start.checked_add(size)?)?;
        self.at = start + size;
        Some(Extension { signature, data, offset: start })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;

    use super::*;
    use crate::testing::config;
    use crate::write::{IndexWriter, Tail, Trailer, WriteVersion, ZERO_STAT};

    const BLOB: Oid = Oid::from_bytes([0xbb; 20]);
    const TREE: Oid = Oid::from_bytes([0x77; 20]);

    /// The fixed part and path of one entry, without padding.
    fn raw_entry(path: &[u8], mode: u32, flags: u16, extended: Option<u16>) -> Vec<u8> {
        let mut out = vec![0; 24];
        out.extend_from_slice(&mode.to_be_bytes());
        out.extend_from_slice(&[0; 12]);
        out.extend_from_slice(BLOB.as_bytes());
        out.extend_from_slice(&flags.to_be_bytes());
        if let Some(extended) = extended {
            out.extend_from_slice(&extended.to_be_bytes());
        }
        out.extend_from_slice(path);
        out
    }

    /// A version 2 or 3 entry: padded to a multiple of eight.
    fn padded(path: &[u8], mode: u32, flags: u16, extended: Option<u16>) -> Vec<u8> {
        let mut out = raw_entry(path, mode, flags, extended);
        let padding = 8 - out.len() % 8;
        out.extend(std::iter::repeat_n(0, padding));
        out
    }

    /// A version 4 entry: `cut` bytes off the previous path, then `add`.
    fn compressed(cut: u8, add: &[u8], flags: u16) -> Vec<u8> {
        let mut out = raw_entry(&[cut], 0o100_644, flags, None);
        out.extend_from_slice(add);
        out.push(0);
        out
    }

    /// An index file from raw parts, with a SHA-1 trailer.
    fn file(version: u32, entries: &[Vec<u8>], extensions: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut out = b"DIRC".to_vec();
        out.extend_from_slice(&version.to_be_bytes());
        out.extend_from_slice(&u32::try_from(entries.len()).unwrap().to_be_bytes());
        for entry in entries {
            out.extend_from_slice(entry);
        }
        for (signature, payload) in extensions {
            out.extend_from_slice(*signature);
            out.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
            out.extend_from_slice(payload);
        }
        let trailer = sha1(&out);
        out.extend_from_slice(&trailer);
        out
    }

    fn entry_error(bytes: &[u8]) -> (u32, EntryError) {
        match Index::parse(bytes) {
            Err(ReadError::Entry { index, source }) => (index, source),
            other => panic!("expected an entry error, got {other:?}"),
        }
    }

    fn extension_error(bytes: &[u8]) -> ([u8; 4], ExtensionError) {
        match Index::parse(bytes) {
            Err(ReadError::Extension { signature, source }) => (signature, source),
            other => panic!("expected an extension error, got {other:?}"),
        }
    }

    fn paths(index: &Index<'_>) -> Vec<(Vec<u8>, EntryFlags)> {
        let mut entries = index.entries();
        let mut out = Vec::new();
        while let Some(entry) = entries.next() {
            out.push((entry.path.to_vec(), entry.flags));
        }
        out
    }

    #[test]
    fn header_and_trailer_errors() {
        assert_eq!(Index::parse(&[0; 31]), Err(ReadError::TooShort { len: 31 }));
        let good = file(2, &[], &[]);
        assert_eq!(good.len(), 32);
        assert_eq!(Index::parse(&good).map(|index| index.checksum()), Ok(Checksum::Sha1));

        let mut bad = good.clone();
        bad[0] = b'X';
        assert_eq!(Index::parse(&bad), Err(ReadError::Signature));
        for version in [0, 1, 5, 0x0200_0000] {
            assert_eq!(Index::parse(&file(version, &[], &[])), Err(ReadError::Version { version }));
        }
        let mut bad = good.clone();
        bad[31] ^= 1;
        assert_eq!(Index::parse(&bad), Err(ReadError::Checksum));

        // All zero is "no checksum", whatever the content.
        let mut skipped = good;
        skipped[12..].fill(0);
        assert_eq!(Index::parse(&skipped).map(|index| index.checksum()), Ok(Checksum::Skipped));
    }

    #[test]
    fn version_2_and_3_entries() {
        let index_bytes = file(
            3,
            &[
                padded(b"a", 0o100_644, 0x8001, None),
                padded(b"b", 0o100_755, 0x4001, Some(0x2000)),
                padded(b"c", 0o120_000, 0x4001, Some(0x4000)),
                padded(b"d", 0o160_000, 0x1001, None),
                padded(b"d", 0o100_644, 0x2001, None),
                padded(b"d", 0o100_644, 0x3001, None),
            ],
            &[],
        );
        let index = Index::parse(&index_bytes).unwrap();
        assert_eq!(index.version(), Version::V3);
        let flag = |assume_valid, stage, skip_worktree, intent_to_add| EntryFlags {
            assume_valid,
            stage,
            skip_worktree,
            intent_to_add,
        };
        assert_eq!(
            paths(&index),
            [
                (b"a".to_vec(), flag(true, 0, false, false)),
                (b"b".to_vec(), flag(false, 0, false, true)),
                (b"c".to_vec(), flag(false, 0, true, false)),
                (b"d".to_vec(), flag(false, 1, false, false)),
                (b"d".to_vec(), flag(false, 2, false, false)),
                (b"d".to_vec(), flag(false, 3, false, false)),
            ]
        );
        let mut entries = index.entries();
        let first = entries.next().unwrap();
        assert_eq!((first.mode, first.oid, first.stat), (Mode::Regular, BLOB, ZERO_STAT));
        assert!(entries.next().is_some());
    }

    #[test]
    fn entry_errors() {
        let ok = |path: &[u8]| padded(path, 0o100_644, u16::try_from(path.len()).unwrap(), None);

        // Not an index mode: a group-writable file, a tree, garbage.
        for raw in [0o100_664, 0o040_000, 0, 0xffff_ffff] {
            let bytes = file(2, &[padded(b"a", raw, 1, None)], &[]);
            assert_eq!(entry_error(&bytes), (0, EntryError::Mode { raw }));
        }
        let bytes = file(2, &[ok(b"a"), padded(b"b", 0o100_644, 0x4001, Some(0))], &[]);
        assert_eq!(entry_error(&bytes), (1, EntryError::ExtendedFlagsInV2));
        let bytes = file(3, &[padded(b"b", 0o100_644, 0x4001, Some(0x8000))], &[]);
        assert_eq!(entry_error(&bytes), (0, EntryError::UnknownExtendedFlags { raw: 0x8000 }));

        // Length bits that disagree with the path.
        let bytes = file(2, &[padded(b"abc", 0o100_644, 2, None)], &[]);
        assert_eq!(entry_error(&bytes), (0, EntryError::Padding));
        let bytes = file(2, &[padded(b"abc", 0o100_644, 0x0fff, None)], &[]);
        assert_eq!(entry_error(&bytes), (0, EntryError::NameLength));
        let bytes = file(4, &[compressed(0, b"abc", 2)], &[]);
        assert_eq!(entry_error(&bytes), (0, EntryError::NameLength));

        let mut entry = ok(b"a");
        let last = entry.len() - 1;
        entry[last] = 1;
        assert_eq!(entry_error(&file(2, &[entry], &[])), (0, EntryError::Padding));

        for path in [&b"a//b"[..], b"/a", b"a/", b"a/../b", b"."] {
            let bytes = file(2, &[ok(path)], &[]);
            assert!(matches!(entry_error(&bytes), (0, EntryError::Path(_))), "{path:?}");
        }
        // A NUL inside the stated length.
        let bytes = file(2, &[padded(b"a\0b", 0o100_644, 3, None)], &[]);
        assert!(matches!(entry_error(&bytes), (0, EntryError::Path(PathError::Nul { offset: 1 }))));
        // An empty path.
        let bytes = file(2, &[padded(b"", 0o100_644, 0, None)], &[]);
        assert_eq!(entry_error(&bytes), (0, EntryError::Path(PathError::Empty)));

        // Order: descending, equal at the same stage, descending stages.
        assert_eq!(entry_error(&file(2, &[ok(b"b"), ok(b"a")], &[])), (1, EntryError::Order));
        assert_eq!(entry_error(&file(2, &[ok(b"a"), ok(b"a")], &[])), (1, EntryError::Order));
        let staged = |stage: u16| padded(b"a", 0o100_644, (stage << 12) | 1, None);
        assert_eq!(entry_error(&file(2, &[staged(2), staged(1)], &[])), (1, EntryError::Order));
        assert_eq!(
            entry_error(&file(4, &[compressed(0, b"b", 1), compressed(1, b"a", 1)], &[])),
            (1, EntryError::Order)
        );

        // Version 4: cutting more than the previous path has.
        let bytes = file(4, &[compressed(0, b"ab", 2), compressed(3, b"c", 1)], &[]);
        assert_eq!(entry_error(&bytes), (1, EntryError::Prefix { cut: 3, previous: 2 }));
        let bytes = file(4, &[compressed(1, b"ab", 2)], &[]);
        assert_eq!(entry_error(&bytes), (0, EntryError::Prefix { cut: 1, previous: 0 }));

        // The count says two, the file holds one.
        let mut bytes = file(2, &[ok(b"a")], &[]);
        bytes[11] = 2;
        let end = bytes.len() - HASH_LEN;
        let trailer = sha1(&bytes[..end]);
        bytes[end..].copy_from_slice(&trailer);
        assert_eq!(entry_error(&bytes), (1, EntryError::Truncated));
    }

    #[test]
    fn version_4_paths_are_put_together() {
        let bytes = file(
            4,
            &[compressed(0, b"dir/a", 5), compressed(1, b"b", 5), compressed(5, b"e", 1)],
            &[],
        );
        let index = Index::parse(&bytes).unwrap();
        let listed: Vec<Vec<u8>> = paths(&index).into_iter().map(|(path, _)| path).collect();
        assert_eq!(listed, [b"dir/a".to_vec(), b"dir/b".to_vec(), b"e".to_vec()]);
    }

    #[test]
    fn extension_errors() {
        let root = [&b"\x000 0\n"[..], TREE.as_bytes()].concat();

        // Unknown extensions: kept when optional, refused when mandatory.
        let bytes = file(2, &[], &[(b"TREE", &root), (b"UNTR", b"opaque"), (b"Zzzz", b"")]);
        let index = Index::parse(&bytes).unwrap();
        let listed: Vec<([u8; 4], Vec<u8>)> =
            index.extensions().map(|ext| (ext.signature, ext.data.to_vec())).collect();
        assert_eq!(
            listed,
            [(*b"TREE", root.clone()), (*b"UNTR", b"opaque".to_vec()), (*b"Zzzz", Vec::new())]
        );
        assert!(index.cache_tree().is_some());
        assert!(index.fsmonitor().is_none());
        assert!(!index.has_end_of_index_entries());
        for signature in [b"link", b"sdir", b"zzzz", b"1ABC", b"\0\0\0\0"] {
            let bytes = file(2, &[], &[(signature, b"")]);
            assert_eq!(extension_error(&bytes), (*signature, ExtensionError::Mandatory));
        }

        let bytes = file(2, &[], &[(b"TREE", &root), (b"TREE", &root)]);
        assert_eq!(extension_error(&bytes), (*b"TREE", ExtensionError::Duplicate));
        let fsmonitor =
            [&b"\0\0\0\x02token\0\0\0\0\x14"[..], &crate::ewah::testing::encode(&[])].concat();
        assert!(Index::parse(&file(2, &[], &[(b"FSMN", &fsmonitor)])).is_ok());
        let bytes = file(2, &[], &[(b"FSMN", &fsmonitor), (b"TREE", &root), (b"FSMN", &fsmonitor)]);
        assert_eq!(extension_error(&bytes), (*b"FSMN", ExtensionError::Duplicate));
        let bytes = file(2, &[], &[(b"TREE", b"x")]);
        assert!(matches!(extension_error(&bytes), (_, ExtensionError::CacheTree(_))));
        let bytes = file(2, &[], &[(b"FSMN", b"\0\0\0\x01")]);
        assert_eq!(
            extension_error(&bytes),
            (*b"FSMN", ExtensionError::Fsmonitor(FsmonitorError::Version { version: 1 }))
        );

        // A size that runs past the end, and a header cut short.
        let mut bytes = file(2, &[], &[(b"UNTR", b"opaque")]);
        bytes[19] = 200;
        let end = bytes.len() - HASH_LEN;
        let trailer = sha1(&bytes[..end]);
        bytes[end..].copy_from_slice(&trailer);
        assert_eq!(extension_error(&bytes), (*b"UNTR", ExtensionError::Truncated));
        let mut bytes = b"DIRC\0\0\0\x02\0\0\0\0TRE".to_vec();
        let trailer = sha1(&bytes);
        bytes.extend_from_slice(&trailer);
        assert_eq!(Index::parse(&bytes), Err(ReadError::ExtensionHeader { offset: 12 }));
    }

    #[test]
    fn end_of_index_entries_is_verified() {
        let root = [&b"\x000 0\n"[..], TREE.as_bytes()].concat();
        let eoie =
            |offset: u32, headers: &[u8]| [&offset.to_be_bytes()[..], &sha1(headers)].concat();
        let headers = b"TREE\0\0\0\x19";

        let good = file(2, &[], &[(b"TREE", &root), (b"EOIE", &eoie(12, headers))]);
        assert!(Index::parse(&good).unwrap().has_end_of_index_entries());

        let eoie_error =
            |extensions: &[(&[u8; 4], &[u8])]| match extension_error(&file(2, &[], extensions)) {
                (signature, ExtensionError::EndOfIndexEntries(error)) if signature == *b"EOIE" => {
                    error
                }
                other => panic!("expected an EOIE error, got {other:?}"),
            };
        assert_eq!(
            eoie_error(&[(b"TREE", &root), (b"EOIE", &eoie(13, headers))]),
            EoieError::Offset { recorded: 13, actual: 12 }
        );
        assert_eq!(eoie_error(&[(b"TREE", &root), (b"EOIE", &eoie(12, b""))]), EoieError::Hash);
        assert_eq!(
            eoie_error(&[(b"EOIE", &eoie(12, b"")[..23])]),
            EoieError::Length { actual: 23 }
        );
        assert_eq!(eoie_error(&[(b"EOIE", b"")]), EoieError::Length { actual: 0 });
        assert_eq!(eoie_error(&[(b"EOIE", &eoie(12, b"")), (b"TREE", &root)]), EoieError::NotLast);
        // Twice: the first is then not the last. The second would be
        // right in itself, its hash covers the header of the first.
        let first = eoie(12, b"");
        let second = eoie(12, b"EOIE\0\0\0\x18");
        assert_eq!(eoie_error(&[(b"EOIE", &first), (b"EOIE", &second)]), EoieError::NotLast);
    }

    /// An entry offset table: the version and (offset, entry count) of
    /// each block.
    fn offset_table(version: u32, blocks: &[(u32, u32)]) -> Vec<u8> {
        let mut out = version.to_be_bytes().to_vec();
        for (offset, count) in blocks {
            out.extend_from_slice(&offset.to_be_bytes());
            out.extend_from_slice(&count.to_be_bytes());
        }
        out
    }

    /// Stock git reads the entries from the offsets of the table when
    /// `index.threads` is 3 or more, so a table the reader accepts must
    /// lead to the entries the reader lists. `tests/git_reader.rs` shows
    /// what git does with the tables refused here.
    #[test]
    fn the_offset_table_must_fit_the_entries() {
        // Four entries as git writes them in two blocks: the third cuts
        // the whole path before it. They start at 12, 81, 146 and 215.
        let entries = [
            compressed(0, b"dir/a", 5),
            compressed(1, b"b", 5),
            compressed(5, b"dir/c", 5),
            compressed(1, b"d", 5),
        ];
        let check = |payload: &[u8]| match Index::parse(&file(4, &entries, &[(b"IEOT", payload)])) {
            Ok(index) => {
                let listed: Vec<Vec<u8>> =
                    paths(&index).into_iter().map(|(path, _)| path).collect();
                assert_eq!(listed, [&b"dir/a"[..], b"dir/b", b"dir/c", b"dir/d"]);
                Ok(())
            }
            Err(ReadError::Extension {
                signature: EXT_OFFSET_TABLE,
                source: ExtensionError::OffsetTable(error),
            }) => Err(error),
            Err(other) => panic!("expected an offset table error, got {other:?}"),
        };
        let blocks = |blocks: &[(u32, u32)]| check(&offset_table(1, blocks));

        assert_eq!(blocks(&[(12, 2), (146, 2)]), Ok(()));
        assert_eq!(blocks(&[(12, 4)]), Ok(()));
        // Git records a block without entries when the entries it was
        // made for were all removed.
        assert_eq!(blocks(&[(12, 2), (146, 0), (146, 2), (280, 0)]), Ok(()));

        assert_eq!(check(b""), Err(OffsetTableError::Length { actual: 0 }));
        assert_eq!(check(&offset_table(1, &[])), Err(OffsetTableError::Length { actual: 4 }));
        let cut = offset_table(1, &[(12, 4)]);
        assert_eq!(check(&cut[..11]), Err(OffsetTableError::Length { actual: 11 }));
        for version in [0, 2] {
            assert_eq!(
                check(&offset_table(version, &[(12, 4)])),
                Err(OffsetTableError::Version { version })
            );
        }

        // A block that starts somewhere else: one byte off, inside the
        // header, and where another block starts.
        assert_eq!(
            blocks(&[(12, 2), (145, 2)]),
            Err(OffsetTableError::Offset { block: 1, recorded: 145, actual: 146 })
        );
        assert_eq!(
            blocks(&[(8, 4)]),
            Err(OffsetTableError::Offset { block: 0, recorded: 8, actual: 12 })
        );
        assert_eq!(
            blocks(&[(12, 2), (12, 2)]),
            Err(OffsetTableError::Offset { block: 1, recorded: 12, actual: 146 })
        );
        // A block that starts at an entry which keeps four bytes of the
        // path before it: read with no path before it, it is `b`.
        assert_eq!(blocks(&[(12, 1), (81, 3)]), Err(OffsetTableError::Prefix { block: 1 }));
        assert_eq!(blocks(&[(12, 3), (215, 1)]), Err(OffsetTableError::Prefix { block: 1 }));
        // Too few entries, too many, and more than a 32-bit sum holds.
        assert_eq!(
            blocks(&[(12, 2), (146, 1)]),
            Err(OffsetTableError::Count { recorded: 3, actual: 4 })
        );
        assert_eq!(
            blocks(&[(12, 2), (146, 3)]),
            Err(OffsetTableError::Count { recorded: 5, actual: 4 })
        );
        assert_eq!(
            blocks(&[(12, u32::MAX), (280, u32::MAX)]),
            Err(OffsetTableError::Count { recorded: 2 * u64::from(u32::MAX), actual: 4 })
        );

        // Twice, each right in itself.
        let table = offset_table(1, &[(12, 4)]);
        let bytes = file(4, &entries, &[(b"IEOT", &table), (b"IEOT", &table)]);
        assert_eq!(extension_error(&bytes), (*b"IEOT", ExtensionError::Duplicate));

        // Versions 2 and 3 store every path whole: a block starts at any
        // entry. These two are 64 bytes each.
        let whole = [padded(b"a", 0o100_644, 1, None), padded(b"b", 0o100_644, 1, None)];
        let parse = |blocks: &[(u32, u32)]| {
            let bytes = file(2, &whole, &[(b"IEOT", &offset_table(1, blocks))]);
            Index::parse(&bytes).map(|index| index.entry_count())
        };
        assert_eq!(parse(&[(12, 1), (76, 1)]), Ok(2));
        assert_eq!(
            parse(&[(12, 1), (72, 1)]),
            Err(ReadError::Extension {
                signature: *b"IEOT",
                source: OffsetTableError::Offset { block: 1, recorded: 72, actual: 76 }.into(),
            })
        );
    }

    /// The check of a path starts where it can still change the answer:
    /// cases around the five bytes it looks back, each with the answer of
    /// the check of the whole path.
    #[test]
    fn a_path_is_checked_from_its_kept_prefix_on() {
        let cases: [(&[u8], usize, &[u8], bool); 16] = [
            (&b""[..], 0, &b"a"[..], true),
            (b"", 0, b"", false),
            (b"", 0, b".git/x", false),
            // What is kept becomes a name the check refuses.
            (b".gitx", 4, b"", false),
            (b"a/.gitx", 6, b"", false),
            (b"a/.gitx", 6, b"/b", false),
            (b"abcdef/.gitmodules", 11, b"", false),
            (b"a/..b", 4, b"", false),
            (b"a/b", 2, b"", false),
            // What is added completes one.
            (b"dir/.gi", 7, b"t", false),
            (b"dir/.gi", 7, b"T/x", false),
            (b"a/b", 2, b"/c", false),
            (b"abcdefgh", 8, b"/.git", false),
            // Near misses.
            (b"x.gi", 4, b"t", true),
            (b"abcdefgh/.gi", 12, b"tx", true),
            (b"a/.gitx", 6, b"y/.gitz", true),
        ];
        for (previous, keep, added, valid) in cases {
            let path = [&previous[..keep], added].concat();
            let whole = path::validate_path(&path);
            assert_eq!(whole.is_ok(), valid, "{path:?}");
            assert_eq!(validate_from(&path, keep), whole, "{path:?}");
        }
        // A path the whole check accepts passes the short check, so it is
        // not read a second time. The first five keep a name that ends
        // with `.git` or `.GIT`: with a look back of four bytes the short
        // check starts at those four bytes and refuses the path, so this
        // loop fails at `x.git/a`. The last four pass with four as well.
        let kept_names: [(&[u8], &[u8]); 9] = [
            (b"x.git", b"/a"),
            (b"x.GIT", b"/a"),
            (b"dir/x.git", b"/a"),
            (b"abcdefgh/x.git", b"/.gitx"),
            (b"x.git", b""),
            (b"ab..", b"/a"),
            (b"a/bc..", b""),
            (b"abcd.", b"/a"),
            (b"abcde", b"/a"),
        ];
        for (kept, added) in kept_names {
            let path = [kept, added].concat();
            assert_eq!(path::validate_path(&path), Ok(()), "{path:?}");
            assert_eq!(validate_tail(&path, kept.len()), Ok(()), "{path:?}");
        }
        // The cost: never more than five kept bytes are read again,
        // however long the path is.
        for keep in [0, 1, 4, 5, 6, 100, 100_000] {
            let path = vec![b'a'; keep + 1];
            assert_eq!(check_start(&path, keep), keep.saturating_sub(LOOK_BACK));
            let nested: Vec<u8> = b"a/".repeat(keep / 2 + 1);
            let keep = nested.len() - 1;
            assert_eq!(check_start(&nested, keep), keep - 1);
        }
    }

    #[test]
    fn fsmonitor_must_fit_the_entries() {
        // One entry, and a bitmap that marks position 1.
        let mut payload = b"\0\0\0\x02token\0".to_vec();
        let bitmap = crate::ewah::testing::encode(&[1]);
        payload.extend_from_slice(&u32::try_from(bitmap.len()).unwrap().to_be_bytes());
        payload.extend_from_slice(&bitmap);
        let entry = padded(b"a", 0o100_644, 1, None);
        let bytes = file(2, std::slice::from_ref(&entry), &[(b"FSMN", &payload)]);
        assert_eq!(
            extension_error(&bytes),
            (
                *b"FSMN",
                ExtensionError::Fsmonitor(FsmonitorError::BeyondEntries {
                    position: 1,
                    entries: 1
                })
            )
        );
        let bytes = file(2, &[entry, padded(b"b", 0o100_644, 1, None)], &[(b"FSMN", &payload)]);
        let index = Index::parse(&bytes).unwrap();
        let fsmonitor = index.fsmonitor().unwrap();
        assert_eq!(fsmonitor.token, b"token");
        assert_eq!(fsmonitor.dirty.iter().collect::<Vec<_>>(), [1]);
    }

    /// An index of two directories, written by the writer.
    fn written(tail: &Tail<'_>) -> Vec<u8> {
        let mut writer = IndexWriter::new();
        let mut session = writer.begin(WriteVersion::V4, &TREE);
        session.entry(b"a", Mode::Regular, &BLOB, &ZERO_STAT).unwrap();
        session.enter_tree(b"d", &TREE).unwrap();
        session.entry(b"b", Mode::Regular, &BLOB, &ZERO_STAT).unwrap();
        session.enter_tree(b"e", &TREE).unwrap();
        session.entry(b"c", Mode::Executable, &BLOB, &ZERO_STAT).unwrap();
        session.leave_tree().unwrap();
        session.leave_tree().unwrap();
        session.finish(tail).unwrap().to_vec()
    }

    #[test]
    fn a_written_index_is_coherent() {
        let tail = Tail { fsmonitor_token: Some(b"tok"), ..Tail::plain(Trailer::Sha1) };
        let bytes = written(&tail);
        let index = Index::parse(&bytes).unwrap();
        assert_eq!((index.version(), index.entry_count()), (Version::V4, 3));
        assert_eq!(index.checksum(), Checksum::Sha1);
        assert_eq!(index.check_cache_tree(), Ok(()));
        let signatures: Vec<[u8; 4]> = index.extensions().map(|ext| ext.signature).collect();
        assert_eq!(signatures, [*b"TREE", *b"FSMN"]);
        assert!(index.fsmonitor().unwrap().all_valid());
        assert!(!index.has_end_of_index_entries());
    }

    /// The cache-tree check must fail for a tree that does not describe
    /// the entries (R-TEST-CHECK-THE-CHECKER).
    #[test]
    fn incoherent_cache_trees_are_reported() {
        let oid = TREE.as_bytes();
        let node = |name: &[u8], counts: &[u8], valid: bool| {
            let mut out = [name, b"\0", counts, b"\n"].concat();
            if valid {
                out.extend_from_slice(oid);
            }
            out
        };
        let entries = [compressed(0, b"a", 1), compressed(1, b"d/b", 3), compressed(1, b"e/c", 5)];
        let check = |nodes: &[Vec<u8>]| {
            let bytes = file(4, &entries, &[(b"TREE", &nodes.concat())]);
            Index::parse(&bytes).unwrap().check_cache_tree()
        };
        let root = node(b"", b"3 1", true);
        let d = node(b"d", b"2 1", true);
        let e = node(b"e", b"1 0", true);

        assert_eq!(check(&[root.clone(), d.clone(), e.clone()]), Ok(()));
        // What git leaves after a change below d/e: the path up is invalid.
        let invalid = [node(b"", b"-1 1", false), node(b"d", b"-1 1", false), e.clone()];
        assert_eq!(check(&invalid), Ok(()));
        // An invalid root with no records below it at all.
        assert_eq!(check(&[node(b"", b"-1 0", false)]), Ok(()));

        assert_eq!(
            check(&[node(b"", b"4 1", true), d.clone(), e.clone()]),
            Err(CacheTreeMismatch::EntryCount { path: Vec::new(), recorded: 4, actual: 3 })
        );
        assert_eq!(
            check(&[root.clone(), d.clone(), node(b"e", b"2 0", true)]),
            Err(CacheTreeMismatch::EntryCount { path: b"d/e".to_vec(), recorded: 2, actual: 1 })
        );
        assert_eq!(
            check(&[root.clone(), node(b"d", b"2 0", true)]),
            Err(CacheTreeMismatch::MissingSubtree { path: b"d/e".to_vec() })
        );
        assert_eq!(
            check(&[root.clone(), node(b"d", b"-1 1", false), e.clone()]),
            Err(CacheTreeMismatch::InvalidatedBelowValid { path: b"d".to_vec() })
        );
        // A record for a directory that holds nothing, whatever its name:
        // git writes one for an empty tree named `.git`.
        let empty = node(b".git", b"0 0", true);
        assert_eq!(check(&[node(b"", b"3 2", true), d.clone(), e.clone(), empty]), Ok(()));
        // A record for a directory that holds nothing must say zero.
        let ghost = node(b"x", b"1 0", true);
        assert_eq!(
            check(&[node(b"", b"3 2", true), d, e, ghost]),
            Err(CacheTreeMismatch::EntryCount { path: b"x".to_vec(), recorded: 1, actual: 0 })
        );
        // No cache-tree: nothing to be wrong.
        assert_eq!(Index::parse(&file(4, &entries, &[])).unwrap().check_cache_tree(), Ok(()));
    }

    /// The check as it was before fix round 1 of the crate review: two
    /// maps keyed by full directory paths. Simple enough to be right by
    /// inspection, and quadratic in the depth, which is why it is the
    /// model here and no longer the product.
    fn check_cache_tree_model(index: &Index<'_>) -> Result<(), CacheTreeMismatch> {
        let Some(tree) = index.cache_tree() else {
            return Ok(());
        };
        let mut actual: BTreeMap<Vec<u8>, u32> = BTreeMap::new();
        let mut entries = index.entries();
        while let Some(entry) = entries.next() {
            let mut dir = path::split_parent(entry.path).0;
            loop {
                *actual.entry(dir.to_vec()).or_insert(0) += 1;
                if dir.is_empty() {
                    break;
                }
                dir = path::split_parent(dir).0;
            }
        }
        let mut recorded: BTreeMap<Vec<u8>, Option<u32>> = BTreeMap::new();
        let mut nodes = tree.nodes();
        while let Some(node) = nodes.next() {
            let count = node.tree.map(|tree| tree.entry_count);
            let below = actual.get(node.path).copied().unwrap_or(0);
            if let Some(count) = count.filter(|&count| count != below) {
                return Err(CacheTreeMismatch::EntryCount {
                    path: node.path.to_vec(),
                    recorded: count,
                    actual: below,
                });
            }
            recorded.insert(node.path.to_vec(), count);
        }
        let parent_is_valid = |dir: &[u8]| {
            let parent = path::split_parent(dir).0;
            !dir.is_empty() && matches!(recorded.get(parent), Some(Some(_)))
        };
        for (dir, count) in &recorded {
            if count.is_none() && parent_is_valid(dir) {
                return Err(CacheTreeMismatch::InvalidatedBelowValid { path: dir.clone() });
            }
        }
        for dir in actual.keys() {
            if !recorded.contains_key(dir) && parent_is_valid(dir) {
                return Err(CacheTreeMismatch::MissingSubtree { path: dir.clone() });
            }
        }
        Ok(())
    }

    /// A cache-tree record and the records of its subdirectories.
    #[derive(Debug, Clone)]
    struct Record {
        name: Vec<u8>,
        /// The entry count, or `None` for an invalidated record.
        count: Option<u32>,
        children: Vec<Record>,
    }

    /// The right cache-tree for a set of paths.
    fn records(name: &[u8], paths: &[&[u8]]) -> Record {
        let mut below: BTreeMap<&[u8], Vec<&[u8]>> = BTreeMap::new();
        for path in paths {
            if let Some(slash) = path.iter().position(|&byte| byte == b'/') {
                below.entry(&path[..slash]).or_default().push(&path[slash + 1..]);
            }
        }
        Record {
            name: name.to_vec(),
            count: Some(u32::try_from(paths.len()).unwrap()),
            children: below.iter().map(|(name, paths)| records(name, paths)).collect(),
        }
    }

    /// The record `target` steps into a walk that visits a record before
    /// its children, wrapping around.
    fn record_at<'r>(record: &'r mut Record, target: &mut usize) -> Option<&'r mut Record> {
        if *target == 0 {
            return Some(record);
        }
        *target -= 1;
        record.children.iter_mut().find_map(|child| record_at(child, target))
    }

    fn count_records(record: &Record) -> usize {
        1 + record.children.iter().map(count_records).sum::<usize>()
    }

    /// The payload git would write: children in subtree order.
    fn payload(record: &Record, out: &mut Vec<u8>) {
        out.extend_from_slice(&record.name);
        out.push(0);
        match record.count {
            Some(count) => out.extend_from_slice(count.to_string().as_bytes()),
            None => out.extend_from_slice(b"-1"),
        }
        out.extend_from_slice(format!(" {}\n", record.children.len()).as_bytes());
        if record.count.is_some() {
            out.extend_from_slice(TREE.as_bytes());
        }
        let mut children: Vec<&Record> = record.children.iter().collect();
        children.sort_by(|a, b| a.name.len().cmp(&b.name.len()).then_with(|| a.name.cmp(&b.name)));
        for child in children {
            payload(child, out);
        }
    }

    /// One way to make a cache-tree wrong, or to leave it right.
    #[derive(Debug, Clone)]
    enum Damage {
        /// Another entry count in the record.
        Count(u32),
        /// The record invalidated.
        Invalidate,
        /// The last subtree record of the record removed, with everything
        /// below it.
        DropChild,
        /// A record added for a directory that holds no entry, stating
        /// this many.
        Ghost(u32),
    }

    fn any_damage() -> impl Strategy<Value = (usize, Damage)> {
        let damage = prop_oneof![
            (0u32..4).prop_map(Damage::Count),
            Just(Damage::Invalidate),
            Just(Damage::DropChild),
            (0u32..2).prop_map(Damage::Ghost),
        ];
        (0usize..64, damage)
    }

    /// Paths of files below directories that nest up to four deep, with
    /// names next to each other in byte order and in subtree order.
    fn any_paths() -> impl Strategy<Value = Vec<Vec<u8>>> {
        let dir = proptest::sample::select(vec![&b"a"[..], b"b", b"ab", b"a-", b"a.b"]);
        let file = proptest::sample::select(vec![&b"f"[..], b"g", b"f-", b"f.x"]);
        let path = (proptest::collection::vec(dir, 0..5), file).prop_map(|(dirs, file)| {
            let mut parts = dirs;
            parts.push(file);
            parts.join(&b'/')
        });
        proptest::collection::btree_set(path, 0..24).prop_map(|paths| paths.into_iter().collect())
    }

    /// Valid paths made of the names the path check is about and their
    /// neighbours.
    fn any_valid_path() -> impl Strategy<Value = Vec<u8>> {
        let name = proptest::sample::select(vec![
            &b"a"[..],
            b"ab",
            b".g",
            b".gi",
            b".gitx",
            b"git",
            b"...",
            b".a",
            b"x.git",
            b"abcdef",
        ]);
        proptest::collection::vec(name, 1..5).prop_map(|names| names.join(&b'/'))
    }

    proptest! {
        #![proptest_config(config())]

        /// The check of a path from its kept prefix on gives the answer,
        /// and the error, of the check of the whole path: for any valid
        /// previous path, any number of bytes kept and any bytes added.
        #[test]
        fn a_path_checked_from_its_kept_prefix_gets_the_same_answer(
            previous in any_valid_path(),
            keep in any::<proptest::sample::Index>(),
            added in proptest::collection::vec(
                proptest::sample::select(b"./gitGITa\0".to_vec()),
                0..8,
            ),
        ) {
            prop_assert_eq!(path::validate_path(&previous), Ok(()));
            let keep = keep.index(previous.len() + 1);
            let path = [&previous[..keep], &added[..]].concat();
            let whole = path::validate_path(&path);
            prop_assert_eq!(validate_from(&path, keep), whole);
            // The short check alone has the same verdict: a path that is
            // accepted is never read from its first byte.
            prop_assert_eq!(validate_tail(&path, keep).is_ok(), whole.is_ok());
        }

        /// The check against the model, for right cache-trees and for
        /// cache-trees damaged in one or two places. With one place there
        /// is one thing to report and both report it; with two, both
        /// agree that something is wrong.
        #[test]
        fn check_cache_tree_matches_the_model(
            paths in any_paths(),
            damage in proptest::collection::vec(any_damage(), 0..3),
        ) {
            let entries: Vec<Vec<u8>> = paths
                .iter()
                .map(|path| padded(path, 0o100_644, u16::try_from(path.len()).unwrap(), None))
                .collect();
            let borrowed: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
            let mut root = records(b"", &borrowed);
            for (at, damage) in &damage {
                let mut target = at % count_records(&root);
                let record = record_at(&mut root, &mut target).unwrap();
                match damage {
                    Damage::Count(count) => record.count = record.count.map(|_| *count),
                    Damage::Invalidate => record.count = None,
                    Damage::DropChild => drop(record.children.pop()),
                    Damage::Ghost(count) => {
                        if record.children.iter().all(|child| child.name != b"zz") {
                            record.children.push(Record {
                                name: b"zz".to_vec(),
                                count: Some(*count),
                                children: Vec::new(),
                            });
                        }
                    }
                }
            }
            let mut tree = Vec::new();
            payload(&root, &mut tree);
            let bytes = file(2, &entries, &[(b"TREE", &tree)]);
            let index = Index::parse(&bytes).map_err(|e| TestCaseError::fail(e.to_string()))?;
            let (found, model) = (index.check_cache_tree(), check_cache_tree_model(&index));
            if damage.len() < 2 {
                prop_assert_eq!(found, model);
            } else {
                prop_assert_eq!(found.is_ok(), model.is_ok(), "{:?} and {:?}", found, model);
            }
        }
    }
}
