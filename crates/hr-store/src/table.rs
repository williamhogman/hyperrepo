//! Shared pieces of the file formats: little-endian field access, the
//! checksum, and the sorted table with a fanout that every index uses.
//!
//! Fields are read with `from_le_bytes` from byte slices. That needs no
//! alignment and no unsafe code, and compiles to a plain load.

use xxhash_rust::xxh3::{xxh3_64, xxh3_64_with_seed};

/// The checksum of every header, index, record and frame: xxh3-64.
pub(crate) fn checksum(bytes: &[u8]) -> u64 {
    xxh3_64(bytes)
}

/// The checksum of two parts as one value, without copying them together:
/// the second part is hashed with the first part's hash as its seed.
pub(crate) fn checksum2(first: &[u8], second: &[u8]) -> u64 {
    xxh3_64_with_seed(second, xxh3_64(first))
}

/// Reads a `u16` at `at`, or `None` past the end.
pub(crate) fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// Reads a `u32` at `at`, or `None` past the end.
pub(crate) fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// Reads a `u64` at `at`, or `None` past the end.
pub(crate) fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// Reads a `u64` at `at` as an in-memory size, or `None` past the end or
/// when it does not fit `usize`.
pub(crate) fn usize_at(bytes: &[u8], at: usize) -> Option<usize> {
    usize::try_from(u64_at(bytes, at)?).ok()
}

/// The format version this build reads and writes, in every file.
pub(crate) const FORMAT_VERSION: u32 = 1;

/// Bytes of the prelude every store file starts with, in every version:
/// an 8-byte magic, the format version, 4 reserved bytes and the checksum
/// of those 16 bytes.
pub(crate) const PRELUDE_LEN: usize = 24;

/// Why a file cannot be used.
#[derive(Debug)]
pub(crate) enum FileError {
    /// The bytes are not a complete, intact file of the expected kind.
    Damaged(&'static str),
    /// An intact file of a format version this build does not know.
    Version(u32),
    /// The file could not be read at all.
    Io(std::io::Error),
}

/// Appends the prelude of a file of the current version.
pub(crate) fn encode_prelude(magic: &[u8; 8], out: &mut Vec<u8>) {
    let start = out.len();
    out.extend_from_slice(magic);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    let sum = checksum(&out[start..]);
    out.extend_from_slice(&sum.to_le_bytes());
}

/// Checks the prelude of a file. The checksum is checked before the
/// version, so one flipped bit in the version field reads as damage, and
/// only an intact file of another version is refused as such.
pub(crate) fn check_prelude(bytes: &[u8], magic: &[u8; 8]) -> Result<(), FileError> {
    let Some(prelude) = bytes.first_chunk::<PRELUDE_LEN>() else {
        return Err(FileError::Damaged("shorter than a file prelude"));
    };
    if prelude[..8] != magic[..] {
        return Err(FileError::Damaged("wrong magic"));
    }
    if u64_at(prelude, 16) != Some(checksum(&prelude[..16])) {
        return Err(FileError::Damaged("prelude checksum mismatch"));
    }
    match u32_at(prelude, 8) {
        Some(FORMAT_VERSION) => {}
        Some(other) => return Err(FileError::Version(other)),
        None => return Err(FileError::Damaged("shorter than a file prelude")),
    }
    if prelude[12..16] != [0; 4] {
        return Err(FileError::Damaged("reserved prelude bytes are not zero"));
    }
    Ok(())
}

/// Number of fanout slots: one per first key byte, plus the total.
pub(crate) const FANOUT_SLOTS: usize = 257;

/// Bytes of a fanout on disk: 257 `u32` values and 4 bytes of padding, so
/// that what follows stays 8-byte aligned in the file.
pub(crate) const FANOUT_LEN: usize = FANOUT_SLOTS * 4 + 4;

/// Encodes the fanout of a sorted sequence of keys, given each key's first
/// byte in order. Slot `b` is the number of keys whose first byte is below
/// `b`; slot 256 is the number of keys.
pub(crate) fn encode_fanout(first_bytes: impl Iterator<Item = u8>, out: &mut Vec<u8>) {
    let mut counts = [0u32; 256];
    for byte in first_bytes {
        counts[usize::from(byte)] += 1;
    }
    let mut below = 0u32;
    for count in counts {
        out.extend_from_slice(&below.to_le_bytes());
        below += count;
    }
    out.extend_from_slice(&below.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
}

/// A sorted table of fixed-width entries, each starting with its key, with
/// a fanout over the first key byte. `E` is the entry width and `K` the key
/// width in bytes. A view over mapped bytes: `Copy`, nothing on the heap.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Table<'a, const E: usize, const K: usize> {
    fanout: &'a [u8],
    entries: &'a [u8],
}

impl<'a, const E: usize, const K: usize> Table<'a, E, K> {
    /// Views `bytes` as a fanout followed by exactly `count` entries, or
    /// `None` when the lengths do not agree.
    pub(crate) fn new(bytes: &'a [u8], count: usize) -> Option<Table<'a, E, K>> {
        let (fanout, entries) = bytes.split_at_checked(FANOUT_LEN)?;
        if entries.len() != count.checked_mul(E)? {
            return None;
        }
        // The last fanout slot must state the same count, or a lookup
        // could index past the entries.
        if usize::try_from(u32_at(fanout, 256 * 4)?).ok()? != count {
            return None;
        }
        Some(Table { fanout, entries })
    }

    /// Number of entries.
    pub(crate) fn len(&self) -> usize {
        self.entries.len() / E
    }

    /// The entry at `index`.
    pub(crate) fn entry(&self, index: usize) -> Option<&'a [u8; E]> {
        self.entries.get(index.checked_mul(E)?..)?.first_chunk()
    }

    /// All entries in key order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &'a [u8; E]> + use<'a, E, K> {
        self.entries.as_chunks::<E>().0.iter()
    }

    /// Finds the entry with this key: two fanout reads, then a binary
    /// search among the keys that share the first byte. No allocation.
    pub(crate) fn find(&self, key: &[u8; K]) -> Option<(usize, &'a [u8; E])> {
        let slot = usize::from(key[0]) * 4;
        let mut lo = usize::try_from(u32_at(self.fanout, slot)?).ok()?;
        let mut hi = usize::try_from(u32_at(self.fanout, slot + 4)?).ok()?;
        // A damaged fanout must not send the search outside the table.
        if hi > self.len() {
            return None;
        }
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let entry = self.entry(mid)?;
            match entry[..K].cmp(key.as_slice()) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some((mid, entry)),
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table_bytes(keys: &[[u8; 4]]) -> Vec<u8> {
        let mut out = Vec::new();
        encode_fanout(keys.iter().map(|k| k[0]), &mut out);
        for (i, key) in keys.iter().enumerate() {
            out.extend_from_slice(key);
            out.extend_from_slice(&u32::try_from(i).unwrap().to_le_bytes());
        }
        out
    }

    #[test]
    fn finds_every_key_and_nothing_else() {
        let mut keys: Vec<[u8; 4]> = Vec::new();
        for a in [0u8, 1, 7, 7, 7, 200, 255, 255] {
            keys.push([a, u8::try_from(keys.len()).unwrap(), 3, 4]);
        }
        keys.sort_unstable();
        let bytes = table_bytes(&keys);
        let table = Table::<8, 4>::new(&bytes, keys.len()).unwrap();
        assert_eq!(table.len(), keys.len());
        for (i, key) in keys.iter().enumerate() {
            let (at, entry) = table.find(key).unwrap();
            assert_eq!(at, i);
            assert_eq!(u32_at(entry, 4), Some(u32::try_from(i).unwrap()));
        }
        assert!(table.find(&[7, 99, 3, 4]).is_none());
        assert!(table.find(&[8, 0, 0, 0]).is_none());
        assert!(table.find(&[255, 255, 255, 255]).is_none());
        assert_eq!(table.iter().count(), keys.len());
    }

    #[test]
    fn rejects_lengths_that_do_not_agree() {
        let bytes = table_bytes(&[[1, 2, 3, 4]]);
        assert!(Table::<8, 4>::new(&bytes, 1).is_some());
        assert!(Table::<8, 4>::new(&bytes, 2).is_none());
        assert!(Table::<8, 4>::new(&bytes[..bytes.len() - 1], 1).is_none());
        assert!(Table::<8, 4>::new(&bytes[..10], 0).is_none());
        let empty = table_bytes(&[]);
        let table = Table::<8, 4>::new(&empty, 0).unwrap();
        assert!(table.find(&[0, 0, 0, 0]).is_none());
    }

    #[test]
    fn a_damaged_fanout_cannot_leave_the_table() {
        let mut bytes = table_bytes(&[[1, 2, 3, 4], [1, 2, 3, 5]]);
        // Slot 2 (keys below first byte 2) claims far more entries than exist.
        bytes[8..12].copy_from_slice(&1000u32.to_le_bytes());
        let table = Table::<8, 4>::new(&bytes, 2).unwrap();
        assert!(table.find(&[1, 2, 3, 4]).is_none());
    }

    #[test]
    fn prelude_distinguishes_damage_from_another_version() {
        let mut good = Vec::new();
        encode_prelude(b"HRSTTEST", &mut good);
        assert_eq!(good.len(), PRELUDE_LEN);
        assert!(check_prelude(&good, b"HRSTTEST").is_ok());
        assert!(matches!(check_prelude(&good, b"HRSTELSE"), Err(FileError::Damaged(_))));
        assert!(matches!(check_prelude(&good[..23], b"HRSTTEST"), Err(FileError::Damaged(_))));
        // Any single flipped bit is damage, also in the version field.
        for at in 0..good.len() {
            let mut bad = good.clone();
            bad[at] ^= 0x04;
            assert!(matches!(check_prelude(&bad, b"HRSTTEST"), Err(FileError::Damaged(_))), "{at}");
        }
        // An intact prelude of version 2 is refused as a version.
        let mut next = good.clone();
        next[8..12].copy_from_slice(&2u32.to_le_bytes());
        let sum = checksum(&next[..16]);
        next[16..24].copy_from_slice(&sum.to_le_bytes());
        assert!(matches!(check_prelude(&next, b"HRSTTEST"), Err(FileError::Version(2))));
    }

    #[test]
    fn field_readers_stop_at_the_end() {
        let bytes = [1u8, 2, 3, 4, 5, 6, 7, 8, 9];
        assert_eq!(u16_at(&bytes, 0), Some(0x0201));
        assert_eq!(u32_at(&bytes, 5), Some(0x0908_0706));
        assert_eq!(u32_at(&bytes, 6), None);
        assert_eq!(u64_at(&bytes, 1), Some(0x0908_0706_0504_0302));
        assert_eq!(u64_at(&bytes, 2), None);
        assert_eq!(usize_at(&bytes, 0), Some(0x0807_0605_0403_0201));
        assert_eq!(u16_at(&bytes, 100), None);
        assert_ne!(checksum2(b"ab", b"c"), checksum2(b"a", b"bc"));
    }
}
