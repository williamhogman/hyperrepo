//! Typed errors of the store.
//!
//! Three outcomes must never be confused by a caller, so each has its own
//! variant: an id the store does not hold ([`StoreError::Missing`]: fetch
//! it), bytes on disk that are damaged ([`StoreError::CorruptRecord`],
//! [`StoreError::CorruptFrame`]: the id is present and unreadable), and
//! input that the store refused to take ([`StoreError::HashMismatch`],
//! [`StoreError::InvalidRecord`], [`StoreError::InvalidFrame`]).

use std::fmt;
use std::io;
use std::path::PathBuf;

use hr_core::{ContentId, EntryError, Oid, Sha256};

/// The id of anything the store holds, for error messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectId {
    /// A tree record, by git tree oid.
    Tree(Oid),
    /// Blob content, by git blob oid.
    Blob(Oid),
    /// LFS content, by the SHA-256 its pointer names.
    Lfs(Sha256),
}

impl From<ContentId> for ObjectId {
    fn from(id: ContentId) -> ObjectId {
        match id {
            ContentId::Blob(oid) => ObjectId::Blob(oid),
            ContentId::Lfs(sha256) => ObjectId::Lfs(sha256),
        }
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ObjectId::Tree(oid) => write!(f, "tree {oid}"),
            ObjectId::Blob(oid) => write!(f, "blob {oid}"),
            ObjectId::Lfs(sha256) => write!(f, "lfs object {sha256}"),
        }
    }
}

/// Why bytes are not a valid encoded tree record (FORMAT.md, "Tree record").
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RecordError {
    /// Shorter than a record header, not a multiple of 8, or over 4 GiB.
    #[error("record length {len} is not a valid record length")]
    Length {
        /// Length of the bytes given.
        len: usize,
    },
    /// The stored checksum does not match the bytes.
    #[error("record checksum mismatch")]
    Checksum,
    /// The counts in the header do not add up to the record length, or the
    /// padding is not zero.
    #[error("record header counts do not match the record length")]
    Layout,
    /// An entry's mode is not one git can store.
    #[error("entry {index} has mode {raw:#o}, which git cannot store")]
    Mode {
        /// Position of the entry.
        index: usize,
        /// The stored raw mode.
        raw: u32,
    },
    /// An entry's name, size or LFS id breaks the rules of a tree entry.
    #[error("entry {index} is not a valid tree entry: {error}")]
    Entry {
        /// Position of the entry.
        index: usize,
        /// The rule that was broken.
        error: EntryError,
    },
    /// An entry's name or LFS slot does not sit where the canonical
    /// encoding puts it.
    #[error("entry {index} points outside its record or is not canonically encoded")]
    Reference {
        /// Position of the entry.
        index: usize,
    },
    /// Entries are not strictly increasing in git's tree order.
    #[error("entry {index} is not after its predecessor in git tree order")]
    Order {
        /// Position of the entry that is out of order.
        index: usize,
    },
    /// A file (or gitlink) and a directory share one name.
    #[error("entry {index} has the same name as another entry")]
    DuplicateName {
        /// Position of the directory entry of the pair.
        index: usize,
    },
    /// A name longer than the format can hold (65,535 bytes).
    #[error("entry name of {len} bytes is longer than a record can hold")]
    NameTooLong {
        /// Length of the name.
        len: usize,
    },
    /// The raw mode given for an entry does not canonicalize to its mode,
    /// or does not fit the 16 bits git modes use.
    #[error("raw mode {raw:#o} does not canonicalize to the entry's mode")]
    RawMode {
        /// The raw mode given.
        raw: u32,
    },
    /// More entries, LFS ids or name bytes than a record can hold.
    #[error("tree is too large for one record")]
    TooLarge,
    /// The record names another tree oid than the one it is stored under.
    #[error("record belongs to another tree")]
    Key,
    /// The git tree object rebuilt from the entries does not hash to the
    /// record's key.
    #[error("entries hash to tree {actual}, not to the record key {expected}")]
    GitHash {
        /// The tree oid the record is stored under.
        expected: Oid,
        /// The oid of the tree object the entries encode.
        actual: Oid,
    },
}

/// Why bytes are not a valid blob frame (FORMAT.md, "Frame").
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    /// Fewer bytes than the frame header and the stored length need, or
    /// more where exactly one frame was expected.
    #[error("frame is truncated or has trailing bytes")]
    Length,
    /// The header does not start with the frame magic.
    #[error("frame magic mismatch")]
    Magic,
    /// An id kind, flag or reserved field this version does not define.
    #[error("frame header has a field this format version does not define")]
    Header,
    /// The stored checksum does not match header and stored bytes.
    #[error("frame checksum mismatch")]
    Checksum,
    /// The stored bytes are not exactly one zstd frame that decodes to the
    /// declared length, or a raw frame whose lengths differ.
    #[error("stored bytes do not decode to the declared length")]
    Encoding,
    /// The frame is not the one the index promised: another id, length or
    /// flag set.
    #[error("frame does not match its index entry")]
    Mismatch,
    /// The decoded content does not hash to the frame's id.
    #[error("content hashes to {actual}, not to the frame's id")]
    Hash {
        /// What the content hashes to.
        actual: ObjectId,
    },
    /// The content is larger than this process can hold in memory.
    #[error("content of {len} bytes does not fit in memory")]
    TooLarge {
        /// The declared content length.
        len: u64,
    },
}

/// An error of the tree store or the blob store.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The store does not hold this id. Not damage: the caller fetches it.
    #[error("{id} is not in the store")]
    Missing {
        /// The id that was asked for.
        id: ObjectId,
    },
    /// The store holds a tree record under this id and its bytes are
    /// damaged.
    #[error("{id} is corrupt in {path}: {error}", id = ObjectId::Tree(*tree), path = path.display())]
    CorruptRecord {
        /// The tree oid that was asked for.
        tree: Oid,
        /// The run file that holds the record.
        path: PathBuf,
        /// What is wrong with the bytes.
        error: RecordError,
    },
    /// The store holds a frame under this id and its bytes are damaged.
    #[error("{id} is corrupt in {path}: {error}", path = path.display())]
    CorruptFrame {
        /// The id that was asked for.
        id: ObjectId,
        /// The segment file that holds the frame.
        path: PathBuf,
        /// What is wrong with the bytes.
        error: FrameError,
    },
    /// Content offered for insertion does not hash to the id it was
    /// offered under. Nothing was stored.
    #[error("content offered as {expected} hashes to {actual}")]
    HashMismatch {
        /// The id the caller named.
        expected: ObjectId,
        /// What the content hashes to.
        actual: ObjectId,
    },
    /// A tree record offered for insertion is not valid. Nothing was
    /// stored.
    #[error("invalid tree record: {0}")]
    InvalidRecord(#[from] RecordError),
    /// A frame offered for insertion is not valid. Nothing was stored.
    #[error("invalid blob frame: {0}")]
    InvalidFrame(#[from] FrameError),
    /// A tree record offered for insertion differs from the record the
    /// store already holds under the same tree oid. Sizes and LFS ids are
    /// a function of the tree, so two ingests disagree; the store keeps
    /// what it has and refuses the batch entry.
    #[error("{id} is already stored with different sizes or LFS ids", id = ObjectId::Tree(*tree))]
    Conflict {
        /// The tree oid both records claim.
        tree: Oid,
    },
    /// A file is not a complete, valid store file: a segment offered for
    /// import, or a file that does not read back after it was written.
    #[error("{path} is not a valid store file: {reason}", path = path.display())]
    InvalidFile {
        /// The file that was offered.
        path: PathBuf,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// A store file was written by a format version this code does not
    /// know. The store refuses to open rather than guess.
    #[error("{path} has format version {found}; this build reads version {supported}", path = path.display())]
    UnsupportedVersion {
        /// The file with the unknown version.
        path: PathBuf,
        /// The version found in its header.
        found: u32,
        /// The version this build reads and writes.
        supported: u32,
    },
    /// Another process holds the store open for writing.
    #[error("{path} is open for writing in another process", path = path.display())]
    Locked {
        /// The store directory.
        path: PathBuf,
    },
    /// A write was attempted on a store opened read-only.
    #[error("{path} was opened read-only", path = path.display())]
    ReadOnly {
        /// The store directory.
        path: PathBuf,
    },
    /// The directory changed under a read-only open faster than it could
    /// be read. Retry.
    #[error("{path} kept changing while it was being opened", path = path.display())]
    Busy {
        /// The store directory.
        path: PathBuf,
    },
    /// A directory sync failed after a file was renamed into place. The
    /// batch or compaction that met the failure returned the system's
    /// error; this is what every later write through the same handle
    /// gets. The handle cannot know whether the directory holds that file
    /// after a crash, so it writes nothing more. Reads go on. Opening the
    /// store again reads the directory and lifts this.
    #[error("{path} could not be synced after a rename; open the store again to write to it", path = path.display())]
    Unsynced {
        /// The store directory.
        path: PathBuf,
    },
    /// The store has used every file number.
    #[error("{path} has run out of file numbers", path = path.display())]
    NumbersExhausted {
        /// The store directory.
        path: PathBuf,
    },
    /// The compressor failed. Not damage: nothing was stored.
    #[error("zstd failed to {op}: {detail}")]
    Zstd {
        /// What was being done.
        op: &'static str,
        /// zstd's name for the error.
        detail: &'static str,
    },
    /// A file system call failed.
    #[error("cannot {op} {path}: {source}", path = path.display())]
    Io {
        /// What was being done.
        op: &'static str,
        /// The file or directory it was done to.
        path: PathBuf,
        /// The system's error.
        source: io::Error,
    },
}

impl StoreError {
    /// Builds a closure that wraps an I/O error with what was being done
    /// to which path, for `map_err`.
    pub(crate) fn io<'a>(
        op: &'static str,
        path: &'a std::path::Path,
    ) -> impl FnOnce(io::Error) -> StoreError + 'a {
        move |source| StoreError::Io { op, path: path.to_owned(), source }
    }

    /// True for [`StoreError::Missing`].
    #[must_use]
    pub fn is_missing(&self) -> bool {
        matches!(self, StoreError::Missing { .. })
    }

    /// True when the store holds the id and its bytes are damaged.
    #[must_use]
    pub fn is_corrupt(&self) -> bool {
        matches!(self, StoreError::CorruptRecord { .. } | StoreError::CorruptFrame { .. })
    }
}
