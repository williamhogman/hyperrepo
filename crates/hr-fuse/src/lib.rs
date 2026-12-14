//! hr-fuse: the FUSE session of a node.
//!
//! Everything about the kernel end of snapfs that does not need the
//! store: what `hr-holder` runs on, and what `hr-snapfs` builds its
//! request core over. The crate links `hr-common` and nothing else of
//! the workspace: no store, no network client, no serialization
//! framework. That is a wall, not a habit: `hr-holder` is the one
//! process whose death loses the session, so nothing it does not need
//! may be linked into it (`crates/hr-testkit/tests/walls.rs` checks).
//!
//! - [`abi`]: the FUSE kernel wire format: opcodes, headers, flags,
//!   errno values, the few fixed replies;
//! - [`session`]: INIT negotiation and the c5 configuration;
//! - [`transport`]: the [`Transport`] trait and per-thread buffers;
//! - [`mem`]: [`NodeMem`], the shared memory the node table lives in;
//! - [`holder`]: what the holder does while no snapfs is attached, and
//!   the handover protocol between the two;
//! - [`fake`]: a fake kernel that speaks real wire bytes and keeps the
//!   kernel's rule that a reply is accepted only on the descriptor its
//!   request was read from;
//! - `linux`: `/dev/fuse`, mount, descriptor cloning, memfd, descriptor
//!   passing and the snapfs side of a handover.
//!
//! The design is `docs/design/02-crates-and-interfaces.md`, section 7.3.

#![warn(missing_docs)]

pub mod abi;
pub mod fake;
pub mod holder;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod mem;
pub mod session;
pub mod transport;

pub use abi::{Errno, Opcode};
pub use error::FuseError;
pub use mem::{HeapMem, NodeMem};
pub use transport::{ThreadBuffers, Transport, TransportError};

mod error {
    use hr_common::error::{Classify, ErrorKind};

    use crate::transport::TransportError;

    /// A failure of the session outside the reply path. A request never
    /// fails with this type: it gets an errno ([`crate::Errno`]).
    #[derive(Debug, thiserror::Error)]
    pub enum FuseError {
        /// The kernel's INIT is older than the floor, or lacks a flag the
        /// c5 configuration needs; or the peer of a handover speaks
        /// another major version. Probed at start, never assumed.
        #[error("not supported: {0}")]
        Unsupported(String),
        /// A message from the kernel or the holder does not parse.
        #[error("malformed {what}: {detail}")]
        Malformed {
            /// Which message.
            what: &'static str,
            /// What is wrong with it.
            detail: String,
        },
        /// The node table memory cannot grow: its reservation is used up.
        #[error("node table memory: {0}")]
        Mem(String),
        /// The transport failed.
        #[error(transparent)]
        Transport(#[from] TransportError),
        /// A system call failed.
        #[error("{op}: {source}")]
        Os {
            /// What was attempted.
            op: &'static str,
            /// The system error.
            source: std::io::Error,
        },
    }

    impl Classify for FuseError {
        fn kind(&self) -> ErrorKind {
            match self {
                FuseError::Unsupported(_) => ErrorKind::Unsupported,
                FuseError::Malformed { .. } => ErrorKind::Invalid,
                FuseError::Mem(_) => ErrorKind::Refused,
                FuseError::Transport(_) | FuseError::Os { .. } => ErrorKind::Unavailable,
            }
        }

        fn code(&self) -> &'static str {
            match self {
                FuseError::Unsupported(_) => "fuse.unsupported",
                FuseError::Malformed { .. } => "fuse.malformed",
                FuseError::Mem(_) => "fuse.mem",
                FuseError::Transport(_) => "fuse.transport",
                FuseError::Os { .. } => "fuse.os",
            }
        }
    }
}
