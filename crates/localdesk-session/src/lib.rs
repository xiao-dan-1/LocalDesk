#![forbid(unsafe_code)]

//! Shared client engine. UI and decoding are supplied by the consumer.
pub mod auth;
mod engine;
pub mod input;
pub mod mailbox;
mod reads;
pub mod receive;
pub mod reorder;
pub mod state;
pub mod stats;

pub use auth::*;
pub use engine::*;
pub use stats::*;
pub use state::{SessionPhase, SessionPhaseSnapshot};
use localdesk_transport::{deadline, pli};
const LOG_TARGET: &str = "localdesk_session";

#[cfg(test)]
#[path = "../../pbt.rs"]
pub mod pbt;
