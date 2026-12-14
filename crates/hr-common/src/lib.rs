//! hr-common: what two hyperrepo processes on one node must agree on.
//!
//! The crate has no serialization framework and no async runtime, so the
//! fsmonitor hook can link it and stay tiny (R-ENG-DEPENDENCY-WALLS). It
//! holds:
//!
//! - [`id`]: [`View`], [`SnapshotId`], [`WorktreeId`], [`Slot`], [`Tier`],
//!   [`WorktreeState`];
//! - [`token`]: the fsmonitor [`Token`], its [`Epoch`] and [`Stamp`];
//! - [`error`]: the error taxonomy every crate maps its errors to;
//! - [`frame`]: the control frame spoken on the agent and snapfs sockets,
//!   and the whole of the hook's side of that protocol;
//! - [`counter`]: the counter registry budgets and the oracle read;
//! - [`layout`]: where every durable and run-time path lives;
//! - [`durable`]: the file header, checksum and publish rules shared by
//!   the durable formats outside hr-store;
//! - [`clock`]: the clock seam and a manual clock for tests;
//! - [`identity`]: [`IdMap`], the owners the user namespace of a process
//!   can name.
//!
//! The design is `docs/design/02-crates-and-interfaces.md`, sections 3 to 5.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod clock;
pub mod counter;
pub mod durable;
pub mod error;
pub mod frame;
pub mod id;
pub mod identity;
pub mod layout;
pub mod token;

pub use clock::{BootId, Clock, ClockOffset, ManualClock};
pub use counter::{Counter, Counters};
pub use error::{Classify, ErrorInfo, ErrorKind};
pub use id::{
    IdParseError, Slot, SnapshotId, Tier, UlidGenerator, View, WorktreeId, WorktreeState,
};
pub use identity::IdMap;
pub use layout::{NodeLayout, RunLayout, VolumeLayout};
pub use token::{Epoch, Stamp, Token, TokenError};
