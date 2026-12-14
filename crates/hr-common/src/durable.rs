//! Rules shared by the durable formats outside hr-store.
//!
//! Each file kind (worktree record, seen set, roots, collisions, template,
//! volume file) starts with the same 32-byte header:
//!
//! ```text
//! 0   magic      8 bytes, names the file kind
//! 8   version    u32le, format version of that kind
//! 12  header_len u32le, bytes before the first record (at least 32)
//! 16  reserved   8 bytes, zero
//! 24  checksum   u64le, checksum64 of bytes 0..24
//! ```
//!
//! A reader refuses a wrong magic, an unknown version and a wrong
//! checksum, each with its own error; it never guesses.
//!
//! Visibility is by rename: a file under its final name is complete, or
//! it is an append-only log whose torn tail the reader drops. Durability
//! is a choice per call site, because the creation path must not sync
//! (architecture, section 7.2).

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

use crate::error::{Classify, ErrorKind};

/// Length of the common file header.
pub const HEADER_LEN: usize = 32;

/// The 64-bit checksum of durable records outside the store: the first 8
/// bytes of BLAKE3, little-endian. It detects damage; it is not a content
/// address.
#[must_use]
pub fn checksum64(bytes: &[u8]) -> u64 {
    let hash = blake3::hash(bytes);
    let mut first = [0u8; 8];
    first.copy_from_slice(&hash.as_bytes()[..8]);
    u64::from_le_bytes(first)
}

/// Why a durable file was refused.
#[derive(Debug, thiserror::Error)]
pub enum DurableError {
    /// The file could not be read or written.
    #[error("{op} {path}: {source}", path = path.display())]
    Io {
        /// What was attempted.
        op: &'static str,
        /// On which file.
        path: std::path::PathBuf,
        /// The system error.
        source: io::Error,
    },
    /// Shorter than a header, or the magic is another file kind's.
    #[error("not a {expected} file")]
    Magic {
        /// The kind that was expected, for the message.
        expected: &'static str,
    },
    /// A format version this build does not read.
    #[error("{kind} format version {found} is not supported (this build reads {supported})")]
    Version {
        /// The file kind.
        kind: &'static str,
        /// The version in the file.
        found: u32,
        /// The version this build reads.
        supported: u32,
    },
    /// The header or a record fails its checksum, or a record is cut short
    /// in a file that is not an append-only log.
    #[error("{kind} is damaged: {what}")]
    Damaged {
        /// The file kind.
        kind: &'static str,
        /// What failed.
        what: &'static str,
    },
}

impl Classify for DurableError {
    fn kind(&self) -> ErrorKind {
        match self {
            DurableError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound => {
                ErrorKind::Missing
            }
            DurableError::Io { .. } => ErrorKind::Unavailable,
            DurableError::Magic { .. } | DurableError::Damaged { .. } => ErrorKind::Corrupt,
            DurableError::Version { .. } => ErrorKind::Unsupported,
        }
    }

    fn code(&self) -> &'static str {
        match self {
            DurableError::Io { .. } => "durable.io",
            DurableError::Magic { .. } => "durable.magic",
            DurableError::Version { .. } => "durable.version",
            DurableError::Damaged { .. } => "durable.damaged",
        }
    }
}

/// One file kind: its magic, its name for messages and the version this
/// build writes and reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileKind {
    /// The 8 magic bytes.
    pub magic: [u8; 8],
    /// The name used in error messages.
    pub name: &'static str,
    /// The format version.
    pub version: u32,
}

impl FileKind {
    /// The header of a file of this kind whose records start at
    /// `header_len`.
    #[must_use]
    pub fn header(&self, header_len: u32) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[..8].copy_from_slice(&self.magic);
        out[8..12].copy_from_slice(&self.version.to_le_bytes());
        out[12..16].copy_from_slice(&header_len.to_le_bytes());
        let sum = checksum64(&out[..24]);
        out[24..].copy_from_slice(&sum.to_le_bytes());
        out
    }

    /// Check the header at the start of `bytes` and return the offset of
    /// the first record.
    pub fn check(&self, bytes: &[u8]) -> Result<usize, DurableError> {
        let header = bytes.get(..HEADER_LEN).ok_or(DurableError::Magic { expected: self.name })?;
        if header[..8] != self.magic {
            return Err(DurableError::Magic { expected: self.name });
        }
        let word = |at: usize| {
            u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
        };
        let mut sum = [0u8; 8];
        sum.copy_from_slice(&header[24..]);
        if u64::from_le_bytes(sum) != checksum64(&header[..24]) {
            return Err(DurableError::Damaged { kind: self.name, what: "header checksum" });
        }
        if word(8) != self.version {
            return Err(DurableError::Version {
                kind: self.name,
                found: word(8),
                supported: self.version,
            });
        }
        let header_len = word(12) as usize;
        if header_len < HEADER_LEN || header_len > bytes.len() {
            return Err(DurableError::Damaged { kind: self.name, what: "header length" });
        }
        Ok(header_len)
    }
}

/// Whether a publish waits for the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// Rename only. For the creation path, where a sync is forbidden: a
    /// power loss may leave the file absent, short or empty, and attach
    /// handles each (architecture, section 7.2).
    None,
    /// Sync the file before the rename and the directory after it. For
    /// state changes that precede a deletion of user data.
    FileAndDirectory,
}

/// Publish `bytes` as `path`: write a temporary file beside it, then
/// rename over it. A reader sees the old file or the new one, never a
/// mix.
pub fn write_atomic(path: &Path, bytes: &[u8], durability: Durability) -> Result<(), DurableError> {
    let io_error = |op: &'static str| {
        let path = path.to_path_buf();
        move |source: io::Error| DurableError::Io { op, path, source }
    };
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp.{}", std::process::id()));
    let temporary = parent.join(name);
    let mut file = File::create(&temporary).map_err(io_error("create"))?;
    file.write_all(bytes).map_err(io_error("write"))?;
    if durability == Durability::FileAndDirectory {
        file.sync_all().map_err(io_error("sync"))?;
    }
    drop(file);
    fs::rename(&temporary, path).map_err(io_error("rename"))?;
    if durability == Durability::FileAndDirectory {
        File::open(parent).and_then(|dir| dir.sync_all()).map_err(io_error("sync directory of"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIND: FileKind = FileKind { magic: *b"HRTEST\0\0", name: "test", version: 3 };

    #[test]
    fn a_header_checks_and_each_defect_has_its_error() {
        let mut bytes = KIND.header(40).to_vec();
        bytes.extend_from_slice(&[0; 16]);
        assert_eq!(KIND.check(&bytes).unwrap(), 40);

        assert!(matches!(KIND.check(&bytes[..10]), Err(DurableError::Magic { .. })));
        let other = FileKind { magic: *b"HROTHER\0", ..KIND };
        assert!(matches!(other.check(&bytes), Err(DurableError::Magic { .. })));
        let newer = FileKind { version: 4, ..KIND };
        assert!(matches!(
            newer.check(&bytes),
            Err(DurableError::Version { found: 3, supported: 4, .. })
        ));
        for flip in 8..HEADER_LEN {
            let mut damaged = bytes.clone();
            damaged[flip] ^= 1;
            assert!(
                matches!(KIND.check(&damaged), Err(DurableError::Damaged { .. })),
                "byte {flip}"
            );
        }
        assert!(matches!(KIND.check(&KIND.header(4096)), Err(DurableError::Damaged { .. })));
    }

    #[test]
    fn atomic_write_replaces_and_leaves_no_temporary() {
        let dir = std::env::temp_dir().join(format!("hr-common-durable-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("record");
        write_atomic(&path, b"one", Durability::None).unwrap();
        write_atomic(&path, b"two", Durability::FileAndDirectory).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        let missing = write_atomic(&dir.join("no/such/dir/x"), b"", Durability::None).unwrap_err();
        assert_eq!(missing.kind(), ErrorKind::Missing);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn checksum_is_stable() {
        // BLAKE3 of the empty input starts af 13 49 b9 f5 f9 a1 a6.
        assert_eq!(
            checksum64(b""),
            u64::from_le_bytes([0xaf, 0x13, 0x49, 0xb9, 0xf5, 0xf9, 0xa1, 0xa6])
        );
        assert_ne!(checksum64(b"a"), checksum64(b"b"));
    }
}
