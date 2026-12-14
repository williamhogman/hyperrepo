//! hr-server: hyperrepo-server.
//!
//! The server stands between upstream and the nodes (architecture,
//! section 9). Only the server reads upstream; a node reads only the
//! server.
//!
//! - [`mirror`]: the bare mirror, kept fresh by stock `git fetch`;
//! - [`ingest`]: commits into the server store, through `hr-ingest`,
//!   watched refs first, and the attribute check;
//! - [`refs`]: the ref event log and the watch hub;
//! - [`lease`]: leases, and the lease refs that pin a leased commit;
//! - [`upkeep`]: the loop that joins them: fetch, ingest the watched
//!   refs that moved, publish their events;
//! - [`closure`]: closure deltas over the tree store;
//! - [`service`]: the gRPC service and its version check;
//! - [`server`]: one server assembled from a state directory.
//!
//! Everything in the store can be rebuilt from the mirror, the source of
//! truth; the ref log and the lease table cannot and are durable.
//!
//! The design is `docs/design/02-crates-and-interfaces.md`, section 7.1.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod closure;
pub mod ingest;
pub mod lease;
mod log;
pub mod mirror;
pub mod refs;
pub mod server;
pub mod service;
pub mod upkeep;

pub use error::ServerError;

/// The `process` field of every event this server emits.
pub const PROCESS: &str = "hyperrepo-server";

/// The time since the Unix epoch, zero for a clock set before it.
pub(crate) fn unix_now() -> std::time::Duration {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default()
}

/// Nanoseconds of a duration for an event, saturating.
pub(crate) fn nanos(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

mod error {
    use hr_common::durable::DurableError;
    use hr_common::error::{Classify, ErrorKind};

    /// A failure inside the server. The service maps the kind to a gRPC
    /// status: `Missing` to `NOT_FOUND`, `Refused` to
    /// `FAILED_PRECONDITION`, `Invalid` to `INVALID_ARGUMENT`,
    /// `Unavailable` to `UNAVAILABLE`, `Corrupt` and `Internal` to
    /// `INTERNAL`.
    #[derive(Debug, thiserror::Error)]
    pub enum ServerError {
        /// The repository, ref or commit is not known.
        #[error("unknown {what}: {name}")]
        Unknown {
            /// What kind of thing.
            what: &'static str,
            /// Its name.
            name: String,
        },
        /// The commit is refused for lazy mounting.
        #[error("commit {commit} is refused for lazy mounting: {reason}")]
        Refused {
            /// The commit.
            commit: String,
            /// Why.
            reason: String,
        },
        /// A request field is malformed.
        #[error(transparent)]
        Request(#[from] hr_proto::ProtoError),
        /// Ingest failed.
        #[error(transparent)]
        Ingest(#[from] hr_ingest::IngestError),
        /// The store failed.
        #[error(transparent)]
        Store(#[from] hr_store::StoreError),
        /// The ref log or lease table is damaged.
        #[error(transparent)]
        Durable(#[from] DurableError),
        /// Stock git failed on the mirror.
        #[error("git {args}: {detail}")]
        Git {
            /// The arguments.
            args: String,
            /// What failed.
            detail: String,
        },
        /// A git process did not end within its limit and was stopped.
        #[error("git {args}: no end within {} s; git was stopped", limit.as_secs_f32())]
        GitLate {
            /// The arguments.
            args: String,
            /// How long it was given.
            limit: std::time::Duration,
        },
        /// A request field holds a value the call cannot act on.
        #[error("{field}: {reason}")]
        Invalid {
            /// The field.
            field: &'static str,
            /// What is wrong with it.
            reason: String,
        },
        /// A `GetSegments` resume named a byte stream the server would
        /// not produce now.
        #[error("the segment stream of this resume is no longer produced: {reason}")]
        StreamGone {
            /// What changed.
            reason: &'static str,
        },
        /// An ingest that this caller waited for failed. The original
        /// error went to the event log; its kind, code and message are
        /// kept, so that every waiter reports the same failure.
        #[error("ingest of {commit} failed: {detail}")]
        IngestFailed {
            /// The commit.
            commit: String,
            /// The original message.
            detail: String,
            /// The original kind.
            kind: ErrorKind,
            /// The original code.
            code: &'static str,
        },
        /// The fetch from upstream that this caller took as its own
        /// failed. The original error went to the event log; its kind,
        /// code and message are kept, so that every caller behind one
        /// fetch reports the same failure.
        #[error("the fetch from upstream this call waited for failed: {detail}")]
        FetchFailed {
            /// The original message.
            detail: String,
            /// The original kind.
            kind: ErrorKind,
            /// The original code.
            code: &'static str,
        },
        /// The server is stopping and takes no more work.
        #[error("the server is stopping")]
        Stopping,
        /// The node closed a stream before its last message.
        #[error("the node closed the stream")]
        Cancelled,
        /// The node's half of a stream failed: a message the decoder
        /// refused, or a connection that broke. What it sent after that
        /// was not read.
        #[error("the request stream failed: {detail}")]
        Inbound {
            /// The gRPC code the failure arrived with.
            code: tonic::Code,
            /// Its message.
            detail: String,
        },
        /// The node took no message of a stream for this long, and the
        /// stream's producer gave its thread up.
        #[error("the node read nothing of the stream for {} s", waited.as_secs())]
        Stalled {
            /// How long the producer waited.
            waited: std::time::Duration,
        },
        /// A thread or a blocking task could not be started, or ended
        /// without a result.
        #[error("{what}: {detail}")]
        Task {
            /// What was being run.
            what: &'static str,
            /// What happened.
            detail: String,
        },
    }

    impl Classify for ServerError {
        fn kind(&self) -> ErrorKind {
            match self {
                ServerError::Unknown { .. } => ErrorKind::Missing,
                ServerError::Refused { .. } | ServerError::StreamGone { .. } => ErrorKind::Refused,
                ServerError::Request(_) | ServerError::Invalid { .. } => ErrorKind::Invalid,
                ServerError::Store(error) if error.is_corrupt() => ErrorKind::Corrupt,
                ServerError::Ingest(_) | ServerError::Store(_) | ServerError::Task { .. } => {
                    ErrorKind::Internal
                }
                ServerError::Durable(error) => error.kind(),
                ServerError::Git { .. }
                | ServerError::GitLate { .. }
                | ServerError::Stopping
                | ServerError::Cancelled
                | ServerError::Stalled { .. } => ErrorKind::Unavailable,
                // A message the node should not have sent is the node's
                // error; anything else is a stream that broke.
                ServerError::Inbound { code, .. } => match code {
                    tonic::Code::OutOfRange
                    | tonic::Code::InvalidArgument
                    | tonic::Code::ResourceExhausted => ErrorKind::Invalid,
                    _ => ErrorKind::Unavailable,
                },
                ServerError::IngestFailed { kind, .. } | ServerError::FetchFailed { kind, .. } => {
                    *kind
                }
            }
        }

        fn code(&self) -> &'static str {
            match self {
                ServerError::Unknown { .. } => "server.unknown",
                ServerError::Refused { .. } => "server.refused",
                ServerError::Request(_) => "server.request",
                ServerError::Ingest(_) => "server.ingest",
                ServerError::Store(_) => "server.store",
                ServerError::Durable(_) => "server.durable",
                ServerError::Git { .. } => "server.git",
                ServerError::GitLate { .. } => "server.git_late",
                ServerError::Invalid { .. } => "server.invalid",
                ServerError::StreamGone { .. } => "server.stream_gone",
                ServerError::IngestFailed { code, .. } | ServerError::FetchFailed { code, .. } => {
                    code
                }
                ServerError::Stopping => "server.stopping",
                ServerError::Cancelled => "server.cancelled",
                ServerError::Inbound { .. } => "server.inbound",
                ServerError::Stalled { .. } => "server.stalled",
                ServerError::Task { .. } => "server.task",
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use hr_common::error::{Classify, ErrorKind};

    use super::ServerError;

    #[test]
    fn errors_map_to_the_kinds_the_service_turns_into_statuses() {
        let unknown = ServerError::Unknown { what: "commit", name: "abc".into() };
        assert_eq!((unknown.kind(), unknown.code()), (ErrorKind::Missing, "server.unknown"));
        let refused = ServerError::Refused { commit: "abc".into(), reason: "eol=crlf".into() };
        assert_eq!(refused.kind(), ErrorKind::Refused);
        let request = ServerError::Request(hr_proto::oid("root_tree", &[0; 3]).unwrap_err());
        assert_eq!(request.kind(), ErrorKind::Invalid);
        let gone = ServerError::StreamGone { reason: "segments were rewritten" };
        assert_eq!((gone.kind(), gone.code()), (ErrorKind::Refused, "server.stream_gone"));
        let invalid = ServerError::Invalid { field: "offset", reason: "past the end".into() };
        assert_eq!(invalid.kind(), ErrorKind::Invalid);
        let waited = ServerError::IngestFailed {
            commit: "abc".into(),
            detail: "no such object".into(),
            kind: ErrorKind::Corrupt,
            code: "server.ingest",
        };
        assert_eq!((waited.kind(), waited.code()), (ErrorKind::Corrupt, "server.ingest"));
        let behind = ServerError::FetchFailed {
            detail: "git fetch: no end within 2 s; git was stopped".into(),
            kind: ErrorKind::Unavailable,
            code: "server.git_late",
        };
        assert_eq!((behind.kind(), behind.code()), (ErrorKind::Unavailable, "server.git_late"));
        assert_eq!(ServerError::Stopping.kind(), ErrorKind::Unavailable);
        let late = ServerError::GitLate {
            args: "fetch".into(),
            limit: std::time::Duration::from_secs(1800),
        };
        assert_eq!((late.kind(), late.code()), (ErrorKind::Unavailable, "server.git_late"));
        assert_eq!(late.to_string(), "git fetch: no end within 1800 s; git was stopped");
    }
}
