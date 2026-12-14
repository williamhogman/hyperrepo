//! hr-snapfs: the snapshot file system and its daemon.
//!
//! One read-only FUSE file system per node that shows every commit as a
//! directory, `<view>/<commit oid>/` (architecture, section 5). The
//! kernel end (wire format, transport, node table memory, the holder) is
//! `hr-fuse`; this crate is what answers:
//!
//! - [`core`]: [`Snapfs`], which turns one request into one reply from
//!   hr-store, with no allocation on the hot path, and the request loop;
//! - [`node`]: the node table, in memory the holder owns;
//! - [`adapters`]: the two seams of the core over `hr-fetch`;
//! - [`control`]: the snapfs control socket (`hr_api::snapfs`) and the
//!   pins;
//! - [`daemon`]: start (take over the holder's session), serve, drain.
//!
//! Inside the crate the core keeps a wall of its own: [`core`] and
//! [`node`] name nothing of `hr-fetch`. Fetching is behind
//! [`core::MissHandler`], completeness behind [`core::SnapshotCatalog`];
//! only [`adapters`], [`control`] and [`daemon`] know the fetcher. The
//! core's tests therefore run over `hr_fuse::fake::FakeKernel` and two
//! closures.
//!
//! The design is `docs/design/02-crates-and-interfaces.md`, section 7.3.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod adapters;
pub mod control;
pub mod core;
pub mod daemon;
pub mod node;

pub use crate::core::{MissHandler, Snapfs, SnapfsDeps, SnapshotCatalog};
pub use error::SnapfsError;

mod error {
    use hr_common::durable::DurableError;
    use hr_common::error::{Classify, ErrorKind};
    use hr_fuse::FuseError;
    use hr_store::StoreError;

    /// A failure of snapfs outside the reply path. A request never fails
    /// with this type: it gets an errno (`hr_fuse::Errno`).
    #[derive(Debug, thiserror::Error)]
    pub enum SnapfsError {
        /// The node table memory is damaged, or of another major layout
        /// version: the session cannot be taken over.
        #[error("node table: {0}")]
        NodeTable(String),
        /// The node table has no room: its reservation is used up and no
        /// dead slot is left, or the snapshot area is full.
        #[error("node table is full: {0}")]
        NodeTableFull(&'static str),
        /// The session layer failed.
        #[error(transparent)]
        Fuse(#[from] FuseError),
        /// The store failed outside a request.
        #[error(transparent)]
        Store(#[from] StoreError),
        /// The collisions table failed.
        #[error(transparent)]
        Durable(#[from] DurableError),
    }

    impl Classify for SnapfsError {
        fn kind(&self) -> ErrorKind {
            match self {
                SnapfsError::NodeTable(_) => ErrorKind::Corrupt,
                SnapfsError::NodeTableFull(_) => ErrorKind::Refused,
                SnapfsError::Fuse(error) => error.kind(),
                SnapfsError::Store(error) if error.is_corrupt() => ErrorKind::Corrupt,
                SnapfsError::Store(_) => ErrorKind::Internal,
                SnapfsError::Durable(error) => error.kind(),
            }
        }

        fn code(&self) -> &'static str {
            match self {
                SnapfsError::NodeTable(_) => "snapfs.node_table",
                SnapfsError::NodeTableFull(_) => "snapfs.node_table_full",
                SnapfsError::Fuse(error) => error.code(),
                SnapfsError::Store(_) => "snapfs.store",
                SnapfsError::Durable(_) => "snapfs.durable",
            }
        }
    }
}
