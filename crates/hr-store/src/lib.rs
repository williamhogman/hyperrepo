//! hr-store: the persistent store of a hyperrepo node and of the server.
//!
//! Two stores with one design:
//!
//! - [`TreeStore`]: augmented tree records keyed by git tree oid. A record
//!   is one git tree's entries with what a mount needs beside them: the
//!   size each file reports and, for a resolved git-lfs pointer, the id of
//!   the real content. [`TreeSnapshot::lookup`] is the mount's lookup: an
//!   index search and a binary search over fixed-width headers in mapped
//!   memory, with no allocation and no parsing.
//! - [`BlobStore`]: content by id, a git blob oid or the SHA-256 of an LFS
//!   object, as one frame per blob in segment files. Content up to 256 KiB
//!   is one piece (a zstd frame, or the bytes themselves where zstd does
//!   not shrink them); longer content is stored in chunks of that size,
//!   and [`BlobSnapshot::read_range`], the mount's read, checks and decodes
//!   only the chunks a request touches.
//!
//! What both share:
//!
//! - **Immutable files.** A batch insert writes one new file under a
//!   temporary name, syncs it, maps it, renames it and syncs the
//!   directory. A file with a final name is complete and never changes.
//! - **Readers never wait.** A reader takes a [`Snapshot`], the set of
//!   files at one moment, with one lock-free load, and reads mapped memory
//!   through it. A writer publishes a new set with one pointer swap. A
//!   file that a compaction removed stays mapped for whoever still holds
//!   it.
//! - **One writer.** [`TreeStore::open`] and [`BlobStore::open`] take an
//!   exclusive lock on the directory. Any number of processes can open the
//!   same store read-only beside the writer.
//! - **Nothing unverified is stored.** A tree record must hash to the git
//!   tree oid it names; blob content must hash to its id. What does not is
//!   refused with a typed error and nothing is written.
//! - **Damage is an error, never data.** Every header, index, record and
//!   frame carries a checksum. Structure is checked when a file is opened,
//!   and a record and a frame on every read, however often they were read
//!   before. A length is handed out only from a frame that passed its
//!   checksum ([`BlobSnapshot::info`]). A damaged id gives
//!   [`StoreError::CorruptRecord`] or [`StoreError::CorruptFrame`], an
//!   absent one [`StoreError::Missing`]; the two are never confused.
//! - **A crash loses nothing that was acknowledged.** After a crash at any
//!   point, the next open finds every committed batch, removes what was
//!   left half-written, and reports what it did in [`Recovery`].
//! - **A failed write changes nothing, or stops the writer.** A batch or
//!   compaction that returns an error has left the store as it was and
//!   removed its temporary file. The one exception is a directory sync
//!   that fails after the rename: the file may then be there after a
//!   restart, and the handle refuses every further write
//!   ([`StoreError::Unsynced`]) until the store is opened again.
//! - **Maintenance costs what was added.** Batches leave one file each;
//!   [`TreeStore::compact_tiered`] and [`BlobStore::compact_tiered`] merge
//!   the young, small index files and leave the large ones alone. They are
//!   for the owner of the store to call between batches, not for a
//!   request. A compaction never keeps a damaged copy where an intact one
//!   exists, and reports what it dropped.
//!
//! `FORMAT.md` in this crate specifies every file byte by byte.
//!
//! # Example
//!
//! ```
//! use hr_core::{ContentId, Mode, Oid, TreeEntryRef};
//! use hr_store::{BlobStore, TreeStore};
//!
//! # let root = std::env::temp_dir().join(format!("hr-store-doc-{}", std::process::id()));
//! # let _ = std::fs::remove_dir_all(&root);
//! // A blob: `printf 'hello\n' | git hash-object --stdin`.
//! let blob: Oid = "ce013625030ba8dba906f756967f9e9ca394464a".parse()?;
//! let blobs = BlobStore::open(&root.join("blobs"))?;
//! let mut batch = blobs.batch()?;
//! batch.add(&ContentId::Blob(blob), b"hello\n")?;
//! batch.commit()?;
//!
//! // The tree that holds it as `hello.txt`: `git mktree` prints this oid.
//! let tree: Oid = "aaa96ced2d9a1c8e72c56b253a0e2fe78393feb7".parse()?;
//! let trees = TreeStore::open(&root.join("trees"))?;
//! let mut batch = trees.batch()?;
//! batch.add_entries(&tree, [TreeEntryRef::new(b"hello.txt", Mode::Regular, blob, 6, None)?])?;
//! batch.commit()?;
//!
//! // A mount resolves a name and reads the content.
//! let snapshot = trees.snapshot();
//! let entry = snapshot.lookup(&tree, b"hello.txt")?.ok_or("no such entry")?;
//! let mut content = Vec::new();
//! blobs.get(&ContentId::Blob(*entry.oid()), &mut content)?;
//! assert_eq!(content, b"hello\n");
//! # drop(snapshot);
//! # std::fs::remove_dir_all(&root)?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

#![warn(missing_docs)]

mod blob;
mod dir;
mod error;
mod hash;
mod listing;
mod mmap;
mod snapshot;
mod table;
mod tree;

pub use blob::{
    BlobBatch, BlobBatchReport, BlobCompaction, BlobEncoder, BlobInfo, BlobSnapshot, BlobStats,
    BlobStore, CompactOptions, EncodedBlob, Frame, SegmentInfo,
};
pub use dir::Recovery;
pub use error::{FrameError, ObjectId, RecordError, StoreError};
pub use hash::content_id_of;
pub use snapshot::Snapshot;
pub use tree::{
    RecordBuilder, TreeBatch, TreeBatchReport, TreeCompaction, TreeSnapshot, TreeStats, TreeStore,
    TreeView,
};

/// The version of the on-disk formats this build reads and writes. A store
/// that holds a file of another version is refused, never guessed at.
pub const FORMAT_VERSION: u32 = table::FORMAT_VERSION;
