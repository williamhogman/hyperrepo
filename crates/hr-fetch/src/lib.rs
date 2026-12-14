//! hr-fetch: the node-side client of hyperrepo-server.
//!
//! The crate has a transport-independent core and two transports:
//!
//! - [`upstream`]: the blocking [`Upstream`] trait, the six calls of the
//!   protocol in transport-free form;
//! - [`fetcher`]: [`Fetcher`], which decides what to ask for (closure
//!   deltas, neighbour sets, the bulk switch), verifies what arrives,
//!   inserts it into hr-store and wakes whoever waited;
//! - [`roots`]: [`Roots`], the durable set of commits whose tree closure
//!   is complete on the node;
//! - [`grpc`]: [`GrpcUpstream`], the tonic transport, with its runtime
//!   inside;
//! - [`fake`]: [`FakeUpstream`], an in-process server for tests, with a
//!   call log and fault injection.
//!
//! No caller is async. Calls that fetch trees or whole commits block the
//! calling thread and take a deadline; a missing blob is queued with a
//! completion ([`Fetcher::request_blob`]), so that a snapfs request
//! thread never waits for the network.
//!
//! The design is `docs/design/02-crates-and-interfaces.md`, section 7.2.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod closure;
pub mod fake;
pub mod fetcher;
mod frames;
pub mod grpc;
mod neighbours;
pub mod roots;
pub mod upstream;

pub use fake::FakeUpstream;
pub use fetcher::{
    BlobCallback, BlobOutcome, BlobWant, FetchError, FetchStores, Fetcher, Maintenance,
    PrefetchReport, SnapshotReady,
};
pub use grpc::GrpcUpstream;
pub use roots::Roots;
pub use upstream::{Upstream, UpstreamError};
