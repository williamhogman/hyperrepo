//! hr-ingest: reads a git repository in process and fills an hr-store
//! with what a mount needs.
//!
//! For every commit it is asked for, ingest makes the store hold the
//! record of every tree of the commit (names, modes, object ids and the
//! size each file reports) and the content of every file. It reads git's
//! object database through gix, and it never writes to the source
//! repository or takes a lock in it. One question goes to the stock
//! `git` binary: which paths git-lfs filters.
//!
//! - [`SourceRepo`]: the repository, and the git binary to ask.
//! - [`IngestStore`]: a tree store and a blob store under one directory,
//!   bound to one [`LfsPolicy`]. It looks for damage at every open
//!   ([`IngestStore::damage`]) and owns the stores' maintenance
//!   ([`IngestStore::maintain`]).
//! - [`Ingester`]: [`Ingester::ingest_commit`], [`Ingester::ingest_range`]
//!   and [`Ingester::repair_commit`], which return [`IngestStats`].
//!
//! What a caller can rely on:
//!
//! - **The store equals git.** After an ingest, every path of the commit
//!   resolves through the tree store to the mode and object id git has
//!   for it and to the size of its content, and the blob store returns
//!   the bytes `git cat-file blob` prints. Tree and commit objects are
//!   hashed when they are read, blob content when it is encoded, and the
//!   stores check every record and blob again against its id. The empty
//!   tree is read as git reads it, with or without an object file.
//! - **Cost follows the difference** under [`LfsPolicy::Pointer`]. A
//!   tree the store holds is not read again, nor anything below it; a
//!   blob the store holds is not read again. Ingesting a commit after
//!   its parent reads exactly the objects the commit added, and
//!   [`IngestStats`] counts them. Under [`LfsPolicy::Resolve`] every
//!   tree of a commit is read at every ingest (see below); a blob the
//!   store holds is still not read again. Ingest does not compact the
//!   stores; their owner calls [`IngestStore::maintain`].
//! - **Idempotent and resumable.** Ingesting a commit twice writes
//!   nothing the second time. An ingest that fails or is killed leaves
//!   no tree record without its content, and the next one continues.
//! - **Damage is found, said and repaired.** A store that lost data says
//!   so ([`IngestStore::needs_repair`]) and walks every commit in full
//!   until its owner declares it whole; [`Ingester::repair_commit`] does
//!   the same for one commit at any time. The loss is recorded before
//!   the damaged data is set aside; `README.md`, rule 8, names the one
//!   case in which a process that ends at the wrong moment takes the
//!   knowledge with it.
//! - **Errors are typed and name the object**, with a path in the commit
//!   where one is known: [`IngestError`].
//! - **LFS is a stated policy.** [`LfsPolicy::Pointer`] (the default)
//!   stores pointer files as the blobs they are. [`LfsPolicy::Resolve`]
//!   stores the content they name for the files git-lfs filters, taken
//!   from a local LFS object directory and checked against its SHA-256,
//!   and fails with the list of what is missing instead of falling back.
//!   What a file is shown as depends on the attributes of the place
//!   its tree stands at, and a tree has one record. So no stored record
//!   is taken on trust: every ingest derives the record of every tree
//!   of its commits again, and a commit that needs another record for a
//!   tree than the store holds, or two records in one batch, is refused
//!   ([`IngestError::LfsAnswersDiffer`]). The store never shows a
//!   commit with the answers of another. The price is a cost by the
//!   trees of the commit; `README.md`, "LFS policies".
//!
//! # Example
//!
//! ```no_run
//! use std::path::Path;
//!
//! use hr_core::Oid;
//! use hr_ingest::{IngestOptions, IngestStore, Ingester, LfsPolicy, SourceRepo};
//!
//! let repo = SourceRepo::open(Path::new("/srv/mirror.git"))?;
//! let store = IngestStore::open(Path::new("/srv/hyperrepo-store"), LfsPolicy::Pointer)?;
//! if store.needs_repair() {
//!     eprintln!("the store lost data: {:?}", store.damage());
//! }
//! let mut ingester = Ingester::new(&repo, &store, IngestOptions::default());
//!
//! // The caller resolves refs; ingest takes commit ids.
//! let head: Oid = "0123456789abcdef0123456789abcdef01234567".parse()?;
//! let head = repo.commit(&head)?;
//! let stats = ingester.ingest_commit(&head.commit)?;
//! println!("{} trees and {} blobs were new", stats.trees_inserted, stats.blobs_inserted);
//! // Between ingests, off the request path:
//! store.maintain()?;
//!
//! // A mount can now resolve every path of the commit.
//! let trees = store.trees().snapshot();
//! let entry = trees.lookup(&head.tree, b"README.md")?;
//! # let _ = entry;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

#![warn(missing_docs)]

mod error;
mod git;
mod ingest;
mod pool;
mod repo;
mod store;
mod tree;

pub use error::{
    IngestError, LfsObjectState, LfsUnresolved, Location, MissingLfsObject, ObjectKind,
    SourceError, StoreDamage, UnsupportedPointer, UnsupportedTree,
};
pub use hr_core::TreeParseError;
pub use ingest::{IngestOptions, IngestStats, Ingester};
pub use repo::{CommitInfo, SourceRepo};
pub use store::{IngestStore, LfsPolicy, Maintenance};
