//! hr-api: the typed, serialized contracts of a node.
//!
//! - [`config`]: the one configuration struct, its file and environment
//!   loading, and the defaults for production and for the rig;
//! - [`control`]: the JSON requests and replies of the agent socket, and a
//!   blocking client;
//! - [`snapfs`]: the JSON requests and replies of the snapfs socket;
//! - [`event`]: the structured event schema and its sinks.
//!
//! Everything here is carried by the frames of `hr_common::frame`. The
//! fsmonitor hook does not link this crate: its one message is raw bytes.
//!
//! The design is `docs/design/02-crates-and-interfaces.md`, sections 4, 5
//! and 9.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod config;
pub mod control;
pub mod event;
#[cfg(test)]
mod pinned;
pub mod snapfs;
mod text;

pub use config::{Config, ConfigError};
pub use control::{AgentClient, ClientError, Reply, Request};
pub use event::{Event, EventSink, Outcome};
