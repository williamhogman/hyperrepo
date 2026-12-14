//! Read access to the fsmonitor extension (`FSMN`), version 2.
//!
//! The payload is (`write_fsmonitor_extension` in `fsmonitor.c`): the
//! extension version (`u32`, 2), the token as a NUL-terminated string,
//! the byte length of the bitmap (`u32`), and an EWAH bitmap.
//!
//! The token is what git hands to the `core.fsmonitor` hook: "tell me what
//! changed since this". The bitmap holds the positions of the entries git
//! does NOT trust the hook for and will check itself (git calls it
//! `fsmonitor_dirty`). An empty bitmap means every entry is valid.

use crate::ewah::{Ewah, EwahError};
use crate::format::FSMONITOR_VERSION;

/// Why bytes are not a fsmonitor extension this crate reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FsmonitorError {
    /// The payload ends inside a fixed field.
    #[error("payload is cut short")]
    Truncated,
    /// Not version 2. Version 1 stored a timestamp; git 2.53 reads it and
    /// never writes it.
    #[error("extension version {version} is not supported, only version 2 is")]
    Version {
        /// The version found.
        version: u32,
    },
    /// The token has no terminating NUL byte.
    #[error("token is not NUL-terminated")]
    Token,
    /// The bitmap length field disagrees with the bytes present.
    #[error("bitmap length field says {recorded} bytes, {actual} are present")]
    BitmapLength {
        /// Length stored in the extension.
        recorded: u32,
        /// Bytes after the length field.
        actual: usize,
    },
    /// The bitmap is malformed.
    #[error("bitmap: {0}")]
    Bitmap(#[from] EwahError),
    /// The bitmap refers to an entry the index does not have. Git aborts
    /// on such an index.
    #[error("bitmap covers position {position}, the index has {entries} entries")]
    BeyondEntries {
        /// A position at or past the entry count.
        position: u64,
        /// Number of entries in the index.
        entries: u32,
    },
}

/// A validated fsmonitor extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fsmonitor<'a> {
    /// The token git passes to the hook, without the terminating NUL.
    /// It starts 4 bytes into the extension's payload
    /// ([`Fsmonitor::TOKEN_OFFSET`]).
    pub token: &'a [u8],
    /// Positions of the entries git will check itself. Empty when every
    /// entry is valid.
    pub dirty: Ewah<'a>,
}

impl<'a> Fsmonitor<'a> {
    /// Where the token starts in the extension's payload: right after the
    /// 4-byte extension version. With [`crate::Extension::offset`] this
    /// gives the token's place in the file.
    pub const TOKEN_OFFSET: usize = 4;

    /// Parses the payload of an index with `entries` entries.
    pub(crate) fn parse(data: &'a [u8], entries: u32) -> Result<Fsmonitor<'a>, FsmonitorError> {
        let be32 = |at: usize| {
            let bytes = data.get(at..at.checked_add(4)?)?;
            Some(u32::from_be_bytes(bytes.try_into().ok()?))
        };
        let version = be32(0).ok_or(FsmonitorError::Truncated)?;
        if version != FSMONITOR_VERSION {
            return Err(FsmonitorError::Version { version });
        }
        let rest = &data[4..];
        let token_len = rest.iter().position(|&byte| byte == 0).ok_or(FsmonitorError::Token)?;
        let token = &rest[..token_len];
        let length_at = 4 + token_len + 1;
        let recorded = be32(length_at).ok_or(FsmonitorError::Truncated)?;
        let bitmap = &data[length_at + 4..];
        if usize::try_from(recorded) != Ok(bitmap.len()) {
            return Err(FsmonitorError::BitmapLength { recorded, actual: bitmap.len() });
        }
        let dirty = Ewah::parse(bitmap)?;

        // Positions come in increasing order, so the search stops at the
        // first one out of range, however long a run the bitmap claims.
        let out_of_range = dirty.iter().find(|&position| position >= u64::from(entries));
        let position = match out_of_range {
            Some(position) => Some(position),
            None if dirty.bit_size() > entries => Some(u64::from(dirty.bit_size()) - 1),
            None => None,
        };
        if let Some(position) = position {
            return Err(FsmonitorError::BeyondEntries { position, entries });
        }
        Ok(Fsmonitor { token, dirty })
    }

    /// True when git will trust the hook for every entry.
    #[must_use]
    pub fn all_valid(&self) -> bool {
        self.dirty.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ewah::testing::encode;

    fn payload(version: u32, token: &[u8], bitmap: &[u8]) -> Vec<u8> {
        let mut out = version.to_be_bytes().to_vec();
        out.extend_from_slice(token);
        out.push(0);
        out.extend_from_slice(&u32::try_from(bitmap.len()).unwrap().to_be_bytes());
        out.extend_from_slice(bitmap);
        out
    }

    #[test]
    fn token_and_dirty_positions() {
        let data = payload(2, b"hr1:wt:0:0", &encode(&[1, 3]));
        let fsmonitor = Fsmonitor::parse(&data, 4).unwrap();
        assert_eq!(fsmonitor.token, b"hr1:wt:0:0");
        assert_eq!(fsmonitor.dirty.iter().collect::<Vec<_>>(), [1, 3]);
        assert!(!fsmonitor.all_valid());

        let data = payload(2, b"t", &encode(&[]));
        assert!(Fsmonitor::parse(&data, 0).unwrap().all_valid());
    }

    #[test]
    fn malformed_payloads_are_refused() {
        let bitmap = encode(&[1, 3]);
        let good = payload(2, b"tok", &bitmap);
        assert_eq!(Fsmonitor::parse(&good[..3], 4), Err(FsmonitorError::Truncated));
        assert_eq!(Fsmonitor::parse(&good[..7], 4), Err(FsmonitorError::Token));
        assert_eq!(Fsmonitor::parse(&good[..10], 4), Err(FsmonitorError::Truncated));
        assert!(matches!(
            Fsmonitor::parse(&good[..good.len() - 1], 4),
            Err(FsmonitorError::BitmapLength { recorded: 28, actual: 27 })
        ));
        assert_eq!(
            Fsmonitor::parse(&payload(1, b"tok", &bitmap), 4),
            Err(FsmonitorError::Version { version: 1 })
        );
        assert!(matches!(
            Fsmonitor::parse(&payload(2, b"tok", &bitmap[..11]), 4),
            Err(FsmonitorError::Bitmap(_))
        ));
        // Position 3 needs four entries.
        assert_eq!(
            Fsmonitor::parse(&good, 3),
            Err(FsmonitorError::BeyondEntries { position: 3, entries: 3 })
        );
    }

    /// A bitmap that claims a run of 2^32 - 1 all-ones words must be
    /// refused without walking the run.
    #[test]
    fn a_huge_run_is_refused_quickly() {
        let rlw: u64 = 1 | (0xffff_ffff << 1);
        let mut bitmap = Vec::new();
        bitmap.extend_from_slice(&0u32.to_be_bytes());
        bitmap.extend_from_slice(&1u32.to_be_bytes());
        bitmap.extend_from_slice(&rlw.to_be_bytes());
        bitmap.extend_from_slice(&0u32.to_be_bytes());
        assert_eq!(
            Fsmonitor::parse(&payload(2, b"t", &bitmap), 10),
            Err(FsmonitorError::BeyondEntries { position: 10, entries: 10 })
        );
    }
}
