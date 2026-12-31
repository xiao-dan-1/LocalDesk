//! Shared desktop control plane. No UI or media dependencies.
pub mod hosts;
pub mod icon;
pub mod identity;
pub mod protocol;
pub mod ipc;
pub mod doctor;
pub mod monitors;
pub mod supervisor;
pub mod shortcuts;
pub mod qr;

#[cfg(test)]
#[path = "../../pbt.rs"]
pub mod pbt;
