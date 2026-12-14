//! The layout of an index file, shared by the reader and the writer.
//!
//! Source: `Documentation/gitformat-index.adoc` and `read-cache.c` of git
//! 2.53. All integers are big-endian.
//!
//! ```text
//! header      "DIRC", version (u32), entry count (u32)
//! entries     62 fixed bytes each, then the path (see below)
//! extensions  4-byte signature, size (u32), payload; any number
//! trailer     SHA-1 of everything before it, or 20 zero bytes
//! ```
//!
//! The fixed part of an entry is ten 32-bit words (ctime seconds and
//! nanoseconds, mtime seconds and nanoseconds, dev, ino, mode, uid, gid,
//! size), the 20-byte object id and a 16-bit flags word. Versions 2 and 3
//! append the path and one to eight NUL bytes, so that the entry length
//! is a multiple of eight. Version 4 appends a varint (how many bytes to
//! cut from the end of the previous path), the bytes to add, and one NUL.

use std::fmt;

/// The four bytes every index file starts with.
pub(crate) const SIGNATURE: [u8; 4] = *b"DIRC";
/// Signature, version and entry count.
pub(crate) const HEADER_LEN: usize = 12;
/// Offset of the entry count in the header.
pub(crate) const COUNT_OFFSET: usize = 8;
/// A SHA-1: the trailer, and the object id of every entry.
pub(crate) const HASH_LEN: usize = 20;
/// The fixed part of an entry, up to and including the flags word.
pub(crate) const ENTRY_FIXED_LEN: usize = 62;
/// Signature and size in front of every extension payload.
pub(crate) const EXTENSION_HEADER_LEN: usize = 8;

/// Flags word: the entry is assumed unchanged (`git update-index
/// --assume-unchanged`).
pub(crate) const FLAG_ASSUME_VALID: u16 = 0x8000;
/// Flags word: a second, extended flags word follows (version 3 and 4).
pub(crate) const FLAG_EXTENDED: u16 = 0x4000;
/// Flags word: the merge stage, two bits.
pub(crate) const FLAG_STAGE_MASK: u16 = 0x3000;
pub(crate) const FLAG_STAGE_SHIFT: u32 = 12;
/// Flags word: the path length, or this value when the path is longer.
pub(crate) const FLAG_NAME_MASK: u16 = 0x0fff;

/// Extended flags word: skip-worktree (sparse checkout).
pub(crate) const XFLAG_SKIP_WORKTREE: u16 = 0x4000;
/// Extended flags word: intent to add (`git add -N`).
pub(crate) const XFLAG_INTENT_TO_ADD: u16 = 0x2000;

/// Signature of the cache-tree extension.
pub const EXT_CACHE_TREE: [u8; 4] = *b"TREE";
/// Signature of the fsmonitor extension.
pub const EXT_FSMONITOR: [u8; 4] = *b"FSMN";
/// Signature of the end-of-index-entries extension.
pub const EXT_END_OF_INDEX_ENTRIES: [u8; 4] = *b"EOIE";

/// Signature of the entry offset table, which git writes with
/// `index.threads`.
pub(crate) const EXT_OFFSET_TABLE: [u8; 4] = *b"IEOT";
/// The entry offset table version git writes.
pub(crate) const OFFSET_TABLE_VERSION: u32 = 1;

/// Payload length of the end-of-index-entries extension: the offset of
/// the first extension and a SHA-1 over the headers before it.
pub(crate) const EOIE_LEN: usize = 4 + HASH_LEN;
/// The fsmonitor extension version git 2.53 writes: the token is a string.
pub(crate) const FSMONITOR_VERSION: u32 = 2;

/// An index format version this crate reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Version {
    /// Version 2: full paths, entries padded to eight bytes.
    V2,
    /// Version 3: version 2 plus the extended flags word. Git writes it
    /// only when an entry has an extended flag.
    V3,
    /// Version 4: paths are prefix-compressed against the previous path.
    V4,
}

impl Version {
    /// The number in the file header.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        match self {
            Version::V2 => 2,
            Version::V3 => 3,
            Version::V4 => 4,
        }
    }

    pub(crate) const fn from_u32(raw: u32) -> Option<Version> {
        match raw {
            2 => Some(Version::V2),
            3 => Some(Version::V3),
            4 => Some(Version::V4),
            _ => None,
        }
    }
}

/// The flags of an index entry, decoded from the flags word and, when
/// present, the extended flags word. The path length bits are not here:
/// they repeat the length of the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct EntryFlags {
    /// `git update-index --assume-unchanged`. Hyperrepo never sets it
    /// (R-ENG-NO-HIDDEN-GIT-MODES).
    pub assume_valid: bool,
    /// Merge stage: 0 for a normal entry, 1 to 3 for the sides of a
    /// conflict.
    pub stage: u8,
    /// Sparse checkout's skip-worktree bit. Hyperrepo never sets it.
    pub skip_worktree: bool,
    /// `git add -N`: the path is tracked, its content is not staged yet.
    pub intent_to_add: bool,
}

/// Shows path or token bytes in messages: printable ASCII as is, every
/// other byte as `\xNN`, so that a message is one line of valid text
/// whatever the bytes are.
#[derive(Debug, Clone, Copy)]
pub struct Escaped<'a>(pub &'a [u8]);

impl fmt::Display for Escaped<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for &byte in self.0 {
            if byte == b'\\' {
                f.write_str("\\\\")?;
            } else if byte.is_ascii_graphic() || byte == b' ' {
                write!(f, "{}", char::from(byte))?;
            } else {
                write!(f, "\\x{byte:02x}")?;
            }
        }
        Ok(())
    }
}

/// An extension signature in a message.
pub(crate) fn signature_text(signature: &[u8; 4]) -> String {
    Escaped(signature).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_round_trip() {
        for version in [Version::V2, Version::V3, Version::V4] {
            assert_eq!(Version::from_u32(version.as_u32()), Some(version));
        }
        assert_eq!(Version::from_u32(1), None);
        assert_eq!(Version::from_u32(5), None);
    }

    #[test]
    fn escaping_keeps_messages_on_one_line() {
        assert_eq!(Escaped(b"src/a b.rs").to_string(), "src/a b.rs");
        assert_eq!(Escaped(b"a\nb\\c\xff").to_string(), "a\\x0ab\\\\c\\xff");
        assert_eq!(signature_text(b"TREE"), "TREE");
    }
}
