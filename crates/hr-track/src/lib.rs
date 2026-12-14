//! hr-track: change tracking.
//!
//! Git trusts the fsmonitor hook absolutely: an unreported edit is
//! invisible to status, diff and add, and a checkout overwrites it. This
//! crate is the code that decides what the hook says
//! (R-ENG-NEVER-UNDER-REPORT; architecture, section 7.5).
//!
//! It is pure logic over three seams, so that it can be model-checked and
//! property-tested on any OS:
//!
//! - [`upper`]: [`UpperView`], an abstract overlay upper, with a reader
//!   for real directories ([`upper::DirUpper`]) and one in memory
//!   ([`upper::MemUpper`]);
//! - [`seen`]: [`SeenSet`], every path a hook answer has reported, with
//!   its durable file ([`seen::SeenFile`]);
//! - `hr_common::Clock`: realtime clock, boot clock and boot id.
//!
//! On top of them:
//!
//! - [`mod@judge`]: whether a token is honoured;
//! - [`rules`]: the six answer rules and [`rules::answer`];
//! - [`answer`]: the answer and its encoding for git;
//! - [`unvouched`]: ignored build directories that walks skip while git
//!   confirms they are ignored.
//!
//! The crate links no FUSE code, no network client, no runtime and does
//! not run git: the one git question it has (is this directory ignored)
//! it hands back to its caller as data ([`rules::Outcome::NeedVerdicts`]),
//! so that the caller can ask git once for all of them with no lock
//! held.
//!
//! The design is `docs/design/02-crates-and-interfaces.md`, section 7.5.

#![warn(missing_docs)]

pub mod answer;
pub mod judge;
pub mod rules;
pub mod seen;
pub mod unvouched;
pub mod upper;

pub use answer::{Answer, PathList, Paths};
pub use error::TrackError;
pub use judge::{Judgement, NotHonoured, TrackState, judge};
pub use seen::SeenSet;
pub use upper::{UpperEntry, UpperKind, UpperView};

/// The reserved child name that makes git re-read its parent directory
/// (architecture, section 19, "Probe path"). It never exists on disk; no
/// tracked file may have this name, which ingest checks.
pub const PROBE_NAME: &[u8] = b".hr-probe";

mod error {
    use hr_common::durable::DurableError;
    use hr_common::error::{Classify, ErrorKind};

    /// A failure of change tracking. Every one of them makes the hook
    /// exit non-zero, after which git scans without it: an error here is
    /// always safe and never an under-report.
    #[derive(Debug, thiserror::Error)]
    pub enum TrackError {
        /// The upper could not be read.
        #[error("read the upper at {path}: {source}")]
        Upper {
            /// The path below the upper root, lossily decoded.
            path: String,
            /// The system error.
            source: std::io::Error,
        },
        /// The seen set could not be read or written.
        #[error(transparent)]
        Seen(#[from] DurableError),
        /// The ignore oracle (stock `git check-ignore`) failed.
        #[error("ignore check for {path}: {detail}")]
        Ignore {
            /// The unvouched root asked about.
            path: String,
            /// What failed.
            detail: String,
        },
        /// The upper holds something the rules do not cover: an overlay
        /// attribute of a kind this release does not know.
        #[error("unsupported upper entry at {path}: {detail}")]
        Unsupported {
            /// The path.
            path: String,
            /// What was found.
            detail: String,
        },
        /// A skeleton stub. Nothing in this crate returns it any more;
        /// the variant stays while other crates of the workspace are
        /// being written against this enum.
        #[error("{0} is not implemented")]
        NotImplemented(&'static str),
    }

    impl Classify for TrackError {
        fn kind(&self) -> ErrorKind {
            match self {
                TrackError::Upper { .. } | TrackError::Ignore { .. } => ErrorKind::Unavailable,
                TrackError::Seen(error) => error.kind(),
                TrackError::Unsupported { .. } => ErrorKind::Unsupported,
                TrackError::NotImplemented(_) => ErrorKind::NotImplemented,
            }
        }

        fn code(&self) -> &'static str {
            match self {
                TrackError::Upper { .. } => "track.upper",
                TrackError::Seen(_) => "track.seen",
                TrackError::Ignore { .. } => "track.ignore",
                TrackError::Unsupported { .. } => "track.unsupported",
                TrackError::NotImplemented(_) => "track.not_implemented",
            }
        }
    }
}
