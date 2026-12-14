//! The git tree object: its bytes, read and written.
//!
//! A tree object's body is a sequence of entries, each
//! `<octal mode> <name>\0<20 byte id>`. The object's id is the SHA-1 of
//! the header `tree <decimal body length>\0` and the body. This module is
//! the one place that knows that encoding: ingest reads tree objects with
//! [`entries`], the store rebuilds them with [`write_entry`] to prove a
//! tree record against its id, and both get the header from
//! [`object_header`]. It hashes nothing, so the crate needs no SHA-1.
//!
//! Reading follows stock git (`decode_tree_entry` in git's `tree-walk.c`)
//! for the shape of an entry: an octal mode, a space, a name that is not
//! empty, a NUL and a complete id. It is stricter than git about the
//! mode's value, and fails closed: git reads any octal number and treats
//! a file type it has no kind for (`10644`, `0`, `140000`) as a gitlink,
//! which no git ever wrote; [`entries`] refuses such a tree
//! ([`TreeParseError::UnknownMode`]), and a mode beyond 21 bits
//! ([`TreeParseError::Mode`]). Writing is what stock git writes: the mode
//! without leading zeros.
//!
//! The two are not inverse on every tree git reads. A mode is read as a
//! number, so a tree that spells a mode with leading zeros (`040000`,
//! which `git fsck` reports as `zeroPaddedFilemode` and git itself never
//! writes) reads like its canonical twin and is written back as other
//! bytes with another id. A caller that must stand behind a tree's id
//! compares the id of what it rebuilt, as the store does, and refuses the
//! tree when they differ. Every tree stock git writes rebuilds to its
//! bytes; `tests/git.rs` checks these statements against stock git.

use std::ops::Range;

use crate::id::Oid;
use crate::mode::Mode;

/// Why the bytes of a git tree object could not be read as entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TreeParseError {
    /// The mode is empty, has a digit that is not octal, or does not end
    /// in a space.
    #[error("an entry mode is not an octal number followed by a space")]
    Mode,
    /// The mode is a number git does not use for any kind of entry. Stock
    /// git reads such an entry as a gitlink; this crate refuses the tree.
    #[error("entry mode {raw:o} is not a file, link, directory or submodule")]
    UnknownMode {
        /// The mode as the tree states it.
        raw: u32,
    },
    /// The name is empty or has no NUL after it.
    #[error("an entry name is empty or not terminated")]
    Name,
    /// Fewer than 20 bytes follow the name.
    #[error("an entry ends before its object id is complete")]
    ObjectId,
}

/// One entry of a git tree object, borrowed from its bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawTreeEntry<'a> {
    /// The value of the mode as the tree states it (`100664` in old
    /// trees), before [`Mode::canonicalize`]. It is a number: leading
    /// zeros of the octal text are not kept (see the module text).
    pub raw_mode: u32,
    /// The mode git treats the entry as ([`Mode::canonicalize`]).
    pub mode: Mode,
    /// The name: any bytes but NUL. Whether it is a valid path component
    /// is for [`crate::TreeEntryRef::new`] to say.
    pub name: &'a [u8],
    /// The id of the blob, tree or submodule commit.
    pub oid: Oid,
    /// Offset of the name in the tree's bytes, so that a name can be
    /// found again from the bytes without keeping a borrow.
    pub name_offset: usize,
}

impl RawTreeEntry<'_> {
    /// Where the name is in the tree's bytes.
    #[must_use]
    pub fn name_range(&self) -> Range<usize> {
        self.name_offset..self.name_offset + self.name.len()
    }
}

/// A raw mode larger than any entry of a real tree has; larger values
/// are refused before they can overflow.
const MODE_LIMIT: u32 = 0o7_777_777;

/// The entries of the tree object body `data`, in the order they are
/// stored. Yields an error, with the offset of the entry it is about, at
/// the first entry that cannot be read, and nothing after it. Does not
/// allocate.
#[must_use]
pub fn entries(data: &[u8]) -> RawTreeEntries<'_> {
    RawTreeEntries { data, offset: 0 }
}

/// See [`entries`].
#[derive(Debug, Clone)]
pub struct RawTreeEntries<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> RawTreeEntries<'a> {
    fn parse_next(&mut self) -> Result<RawTreeEntry<'a>, TreeParseError> {
        let rest = self.data.get(self.offset..).unwrap_or_default();
        let mut raw_mode = 0u32;
        let mut digits = 0usize;
        for &byte in rest {
            if !(b'0'..=b'7').contains(&byte) {
                break;
            }
            raw_mode = (raw_mode << 3) | u32::from(byte - b'0');
            if raw_mode > MODE_LIMIT {
                return Err(TreeParseError::Mode);
            }
            digits += 1;
        }
        if digits == 0 || rest.get(digits) != Some(&b' ') {
            return Err(TreeParseError::Mode);
        }
        let after_mode = &rest[digits + 1..];
        let name_len = after_mode.iter().position(|&byte| byte == 0).ok_or(TreeParseError::Name)?;
        if name_len == 0 {
            return Err(TreeParseError::Name);
        }
        let (name, after_name) = after_mode.split_at(name_len);
        let oid = after_name
            .get(1..=Oid::LEN)
            .and_then(|bytes| Oid::from_slice(bytes).ok())
            .ok_or(TreeParseError::ObjectId)?;
        let mode = Mode::canonicalize(raw_mode)
            .map_err(|_| TreeParseError::UnknownMode { raw: raw_mode })?;
        let name_offset = self.offset + digits + 1;
        self.offset = name_offset + name_len + 1 + Oid::LEN;
        Ok(RawTreeEntry { raw_mode, mode, name, oid, name_offset })
    }
}

impl<'a> Iterator for RawTreeEntries<'a> {
    type Item = Result<RawTreeEntry<'a>, (usize, TreeParseError)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.offset >= self.data.len() {
            return None;
        }
        let at = self.offset;
        let entry = self.parse_next();
        if entry.is_err() {
            // Nothing after a bad entry can be trusted to be an entry.
            self.offset = self.data.len();
        }
        Some(entry.map_err(|error| (at, error)))
    }
}

/// Feeds one entry of a tree object body to `sink`, piece by piece, as
/// stock git writes it: the mode in octal without leading zeros, a space,
/// the name, a NUL and the 20 id bytes. Nothing is checked: the caller
/// states the raw mode and name it wants in the object.
pub fn write_entry(raw_mode: u32, name: &[u8], oid: &Oid, mut sink: impl FnMut(&[u8])) {
    let mut digits = [0u8; 11];
    let mut at = digits.len();
    let mut rest = raw_mode;
    loop {
        at -= 1;
        // `rest & 7` is below 8, so it fits a digit.
        digits[at] = b'0' + u8::try_from(rest & 7).unwrap_or(0);
        rest >>= 3;
        if rest == 0 {
            break;
        }
    }
    sink(&digits[at..]);
    sink(b" ");
    sink(name);
    sink(&[0]);
    sink(oid.as_bytes());
}

/// The longest header [`object_header`] writes: a four-letter kind, a
/// space, twenty digits and a NUL fit with room to spare.
pub const OBJECT_HEADER_MAX: usize = 32;

/// The header git hashes in front of an object's content:
/// `<kind> <decimal length>\0`, for example `tree 123\0` or `blob 6\0`.
/// Written into `buf`; the header is the returned slice. `kind` is at
/// most six bytes (`commit`); a longer one is cut.
pub fn object_header<'b>(kind: &[u8], len: u64, buf: &'b mut [u8; OBJECT_HEADER_MAX]) -> &'b [u8] {
    let kind = kind.get(..6).unwrap_or(kind);
    let mut digits = [0u8; 20];
    let mut at = digits.len();
    let mut rest = len;
    loop {
        at -= 1;
        // `rest % 10` is below 10, so it fits a digit.
        digits[at] = b'0' + u8::try_from(rest % 10).unwrap_or(0);
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    let digits = &digits[at..];
    let end = kind.len() + 1 + digits.len() + 1;
    buf[..kind.len()].copy_from_slice(kind);
    buf[kind.len()] = b' ';
    buf[kind.len() + 1..end - 1].copy_from_slice(digits);
    buf[end - 1] = 0;
    &buf[..end]
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::testing::config;

    fn encode(entries: &[(u32, Vec<u8>, [u8; 20])]) -> Vec<u8> {
        let mut data = Vec::new();
        for (mode, name, oid) in entries {
            data.extend_from_slice(format!("{mode:o} ").as_bytes());
            data.extend_from_slice(name);
            data.push(0);
            data.extend_from_slice(oid);
        }
        data
    }

    #[test]
    fn reads_modes_names_and_ids() {
        let data = encode(&[
            (0o100_644, b"a".to_vec(), [1; 20]),
            (0o100_664, b"old mode".to_vec(), [2; 20]),
            (0o40_000, b"dir\xff".to_vec(), [3; 20]),
            (0o160_000, b"sub".to_vec(), [4; 20]),
            (0o120_000, b"link".to_vec(), [5; 20]),
            (0o100_755, b"run".to_vec(), [6; 20]),
        ]);
        let parsed: Vec<RawTreeEntry<'_>> = entries(&data).map(Result::unwrap).collect();
        let modes: Vec<(u32, Mode)> = parsed.iter().map(|e| (e.raw_mode, e.mode)).collect();
        assert_eq!(
            modes,
            [
                (0o100_644, Mode::Regular),
                (0o100_664, Mode::Regular),
                (0o40_000, Mode::Tree),
                (0o160_000, Mode::Gitlink),
                (0o120_000, Mode::Symlink),
                (0o100_755, Mode::Executable),
            ]
        );
        assert_eq!(parsed[2].name, b"dir\xff");
        assert_eq!(parsed[2].oid, Oid::from_bytes([3; 20]));
        for entry in &parsed {
            assert_eq!(&data[entry.name_range()], entry.name);
        }
        assert_eq!(entries(b"").count(), 0);
    }

    /// Entries that cannot be read. Stock git refuses them too, except
    /// the two marked: those it reads as gitlinks, and this crate refuses
    /// (`modes_git_reads_as_gitlinks_are_refused` in `tests/git.rs` asks
    /// git). The test was named `refuses_what_git_refuses` until review
    /// round 2 showed that the name was false for them.
    #[test]
    fn refuses_malformed_entries() {
        let good = encode(&[(0o100_644, b"a".to_vec(), [1; 20])]);
        let second = good.len();
        let cases: Vec<(Vec<u8>, usize, TreeParseError)> = vec![
            // No mode, a digit that is not octal, no space.
            (b" a\0".to_vec(), 0, TreeParseError::Mode),
            (b"100648 a\0".to_vec(), 0, TreeParseError::Mode),
            (b"100644".to_vec(), 0, TreeParseError::Mode),
            // A huge mode. Git reads it as a gitlink.
            ([&b"77777777777 a\0"[..], &[1; 20]].concat(), 0, TreeParseError::Mode),
            // A mode git has no entry kind for. Git reads it as a gitlink.
            (
                encode(&[(0o10_644, b"a".to_vec(), [1; 20])]),
                0,
                TreeParseError::UnknownMode { raw: 0o10_644 },
            ),
            // An empty name, a name without its NUL.
            (b"100644 \0aaaaaaaaaaaaaaaaaaaa".to_vec(), 0, TreeParseError::Name),
            (b"100644 name".to_vec(), 0, TreeParseError::Name),
            // An id cut short, in the first and in the second entry.
            (good[..good.len() - 1].to_vec(), 0, TreeParseError::ObjectId),
            ([&good[..], &good[..good.len() - 5]].concat(), second, TreeParseError::ObjectId),
            ([&good[..], b"x"].concat(), second, TreeParseError::Mode),
        ];
        for (data, offset, error) in cases {
            let results: Vec<_> = entries(&data).collect();
            assert_eq!(results.last(), Some(&Err((offset, error))), "{data:?}");
            assert_eq!(results.iter().filter(|r| r.is_err()).count(), 1, "{data:?}");
        }
    }

    #[test]
    fn modes_are_written_without_leading_zeros() {
        let written = |raw_mode| {
            let mut out = Vec::new();
            write_entry(raw_mode, b"n", &Oid::from_bytes([9; 20]), |piece| {
                out.extend_from_slice(piece);
            });
            out
        };
        assert_eq!(written(0o040_000), [&b"40000 n\0"[..], &[9; 20]].concat());
        assert_eq!(written(0o100_644), [&b"100644 n\0"[..], &[9; 20]].concat());
        assert_eq!(written(0o160_000), [&b"160000 n\0"[..], &[9; 20]].concat());
        assert_eq!(written(0), [&b"0 n\0"[..], &[9; 20]].concat());
        assert_eq!(written(u32::MAX), [&b"37777777777 n\0"[..], &[9; 20]].concat());
    }

    #[test]
    fn object_headers() {
        let mut buf = [0u8; OBJECT_HEADER_MAX];
        assert_eq!(object_header(b"tree", 0, &mut buf), b"tree 0\0");
        assert_eq!(object_header(b"blob", 6, &mut buf), b"blob 6\0");
        assert_eq!(object_header(b"commit", 1234, &mut buf), b"commit 1234\0");
        assert_eq!(object_header(b"blob", u64::MAX, &mut buf), b"blob 18446744073709551615\0");
        assert_eq!(object_header(b"too long a kind", 1, &mut buf), b"too lo 1\0");
    }

    proptest! {
        #![proptest_config(config())]

        /// Whatever is written the way git encodes a tree reads back, and
        /// no input, however cut or damaged, makes the parser panic or
        /// yield anything after an error.
        #[test]
        fn round_trips_and_never_panics(
            listed in proptest::collection::vec(
                (
                    proptest::sample::select(vec![
                        0o100_644u32, 0o100_755, 0o100_664, 0o120_000, 0o40_000, 0o160_000,
                    ]),
                    proptest::collection::vec(1u8..=255, 1..12),
                    any::<[u8; 20]>(),
                ),
                0..12,
            ),
            cut in any::<proptest::sample::Index>(),
            flip in any::<proptest::sample::Index>(),
        ) {
            let data = encode(&listed);
            let mut written = Vec::new();
            for (mode, name, oid) in &listed {
                write_entry(*mode, name, &Oid::from_bytes(*oid), |piece| {
                    written.extend_from_slice(piece);
                });
            }
            prop_assert_eq!(&written, &data);
            let parsed: Vec<_> = entries(&data).collect::<Result<_, _>>().unwrap();
            prop_assert_eq!(parsed.len(), listed.len());
            for (entry, (mode, name, oid)) in parsed.iter().zip(&listed) {
                prop_assert_eq!(entry.raw_mode, *mode);
                prop_assert_eq!(entry.name, &name[..]);
                prop_assert_eq!(entry.oid, Oid::from_bytes(*oid));
            }
            if !data.is_empty() {
                let mut damaged = data[..cut.index(data.len())].to_vec();
                if !damaged.is_empty() {
                    let at = flip.index(damaged.len());
                    damaged[at] ^= 0x20;
                }
                let results: Vec<_> = entries(&damaged).collect();
                let first_error = results.iter().position(Result::is_err);
                prop_assert!(first_error.is_none_or(|at| at + 1 == results.len()));
            }
        }
    }
}
