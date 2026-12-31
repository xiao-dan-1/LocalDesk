#![cfg(target_os = "linux")]

mod capturer;
mod clipboard;
mod dmabuf_pod;
mod frames;
mod gdm;
mod gdm_state;
mod input;
mod monitors;
mod owned_stream;
mod pipewire_loop;
mod portal;
mod recovery;
mod runtime;
mod tokens;
mod unlock;

#[cfg(test)]
mod tests;

pub use capturer::WaylandPipeWireCapturer;
pub use clipboard::WaylandClipboard;
pub use input::WaylandInputInjector;
pub use monitors::{
    clear_wayland_restore_tokens, inspect_wayland_unattended_readiness, list_wayland_monitors,
    TokenFileStatus, WaylandDoctorReport, WaylandMonitorInfo,
};
pub use portal::authorize_wayland_monitors;
pub use runtime::WaylandConnectOptions;
pub use unlock::{
    can_unlock_via_gdm, is_gnome_screen_locked, needs_user_manager_hop, parse_gdm_autologin_conf,
    unlock_via_gdm, unlock_via_gdm_direct, GdmAutoLoginConfig,
};

use frames::StreamState;
use gdm_state::{
    confirm_screen_unlocked_with, GdmSignal, GdmStep, GdmVerifierState, GDM_PASSWORD_SERVICE,
    GDM_REAUTH_TIMEOUT,
};

// Keep the original tracing target when moving call sites into private modules.
const LOG_TARGET: &str = module_path!();

#[cfg(test)]
#[path = "../../pbt.rs"]
pub mod pbt;
