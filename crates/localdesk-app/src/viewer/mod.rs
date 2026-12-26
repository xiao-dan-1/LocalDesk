//! Viewer entry points and contracts shared by the session, UI and benchmark.

use crate::decode_profile::FrameProfile;
use localdesk_media::DecodedFrame;
use localdesk_proto::FrameTimestamps;
use localdesk_transport::{ConnectFailure, PairingRejectedError};
use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex};

mod bench;
mod clipboard;
mod display;
mod input;
mod publication;
mod reads;
mod reorder;
mod sdl_loop;
mod session;
mod shared;
mod telemetry;
mod ui_state;
mod unlock;
mod window;

#[cfg(test)]
mod resolution_tests;
#[cfg(test)]
mod tests;

pub use bench::{run_bench_remote, BenchRemoteOptions};
pub use session::run_viewer;
pub use unlock::{run_unlock, UnlockOptions};

#[cfg(test)]
pub(crate) use bench::SmoothnessSummary;
pub(crate) use bench::{BenchRemoteReport, LatencyPercentiles};
use display::SdlCreator;
pub(crate) use display::{
    fit_window_size, present_frame, should_hide_local_cursor, SdlTexTarget, ViewCursorOverlay,
    ViewOsdOverlay, ViewerDisplay,
};
pub(crate) use crate::viewport::{compute_viewport_rect, OverlayPosition};
pub(crate) use input::{window_pos_to_normalized, MouseCoalescer};
use publication::FrameSlot;
pub(crate) use reorder::VideoReorderBuffer;
pub(crate) use session::*;
pub(crate) use shared::{push_recycled_frame_buf, RemoteCursorState, ViewerUiShared};
pub(crate) use telemetry::*;
pub(crate) use unlock::connect_client_session;
pub(crate) use window::*;

// Preserve the original tracing target for viewer log filters.
const LOG_TARGET: &str = module_path!();

#[derive(Debug)]
pub(crate) enum ViewerConfigError {
    MissingToken(SocketAddr),
    UnknownHost(String),
    FingerprintConflict(SocketAddr),
    InvalidAlias,
    InvalidTarget,
}

impl std::fmt::Display for ViewerConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingToken(addr) => write!(f, "missing --token for {addr}"),
            Self::UnknownHost(name) => write!(f, "unknown host {name}"),
            Self::FingerprintConflict(addr) => write!(f, "fingerprint mismatch for {addr}"),
            Self::InvalidAlias => f.write_str("invalid host alias"),
            Self::InvalidTarget => f.write_str("invalid host target"),
        }
    }
}

impl std::error::Error for ViewerConfigError {}

pub(crate) fn is_non_retryable_connect_error(err: &anyhow::Error) -> bool {
    err.is::<ViewerConfigError>()
        || err.is::<PairingRejectedError>()
        || err
            .downcast_ref::<ConnectFailure>()
            .is_some_and(|kind| !kind.is_retryable())
}

#[derive(Clone)]
pub struct ViewerOptions {
    pub match_resolution: bool,
    pub addr: SocketAddr,
    pub fingerprint: Option<String>,
    pub token: Option<String>,
    pub alias: Option<String>,
    pub tofu: bool,
    pub persist_known_host: bool,
    pub headless_frames: Option<usize>,
    pub encoder_label: String,
    pub enable_input: bool,
    pub auto_reconnect: bool,
    pub fullscreen: bool,
    pub osd: bool,
}

impl std::fmt::Debug for ViewerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewerOptions")
            .field("addr", &self.addr)
            .field("fingerprint", &self.fingerprint)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("alias", &self.alias)
            .field("tofu", &self.tofu)
            .field("persist_known_host", &self.persist_known_host)
            .field("headless_frames", &self.headless_frames)
            .field("encoder_label", &self.encoder_label)
            .field("enable_input", &self.enable_input)
            .field("auto_reconnect", &self.auto_reconnect)
            .field("match_resolution", &self.match_resolution)
            .field("fullscreen", &self.fullscreen)
            .field("osd", &self.osd)
            .finish()
    }
}

// Shared frame contract. The wake and queue operations live in shared.rs.
type ViewerFrame = (DecodedFrame, FrameTimestamps, u64, Option<Box<FrameProfile>>);

pub(super) struct ViewerLatest {
    slot: Mutex<FrameSlot>,
    cvar: Condvar,
    dirty: AtomicBool,
    sdl_wake_pending: AtomicBool,
    sdl_sender: Mutex<Option<sdl2::event::EventSender>>,
}

pub(super) type LatestFrameSlot = Arc<ViewerLatest>;
