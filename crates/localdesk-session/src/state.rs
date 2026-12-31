use crate::input::{ControlTx, QueuedControl};
use localdesk_core::CursorBitmap;
use localdesk_proto::ControlMsg;
use localdesk_transport::bulk::OutgoingPng;
use std::sync::{
    atomic::{AtomicBool, AtomicI64, Ordering},
    Arc, Mutex,
};
#[derive(Default)]
pub struct RemoteCursorState {
    pub active: bool,
    pub visible: bool,
    pub pos: Option<(f32, f32)>,
    pub pos_version: u64,
    pub shape: Option<Arc<CursorBitmap>>,
    pub shape_version: u64,
    pub dirty: bool,
}

#[derive(Clone)]
pub struct CursorSnapshot {
    pub active: bool,
    pub visible: bool,
    pub pos: Option<(f32, f32)>,
    pub shape: Option<Arc<CursorBitmap>>,
    pub shape_version: u64,
}

impl RemoteCursorState {
    pub fn hide(&mut self) {
        self.visible = false;
        self.dirty = true;
        self.pos_version = self.pos_version.wrapping_add(1);
    }

    pub fn snapshot_and_clear_dirty(&mut self) -> (CursorSnapshot, bool) {
        let was_dirty = self.dirty;
        self.dirty = false;
        let snap = CursorSnapshot {
            active: self.active,
            visible: self.visible,
            pos: self.pos,
            shape: self.shape.clone(),
            shape_version: self.shape_version,
        };
        (snap, was_dirty)
    }
}

// Either the SDL window or the authenticated session can become ready first.
// A pending sender belongs to exactly one connection and is consumed once.
#[derive(Default)]
pub struct ResolutionRequest {
    // During takeover Welcome can still describe the departing session's override.
    initial_mode: Option<(u32, u32)>,
    target: Option<(u32, u32)>,
    pending: Option<((u32, u32), super::input::ControlTx)>,
}

impl ResolutionRequest {
    pub fn display_ready(&mut self, target: (u32, u32)) {
        self.target = Some(target);
        self.try_send();
    }

    pub fn connected(
        &mut self,
        enabled: bool,
        v4: bool,
        stream: (u32, u32),
        tx: &super::input::ControlTx,
    ) {
        self.pending = None;
        if enabled && !v4 {
            tracing::warn!("host lacks localdesk-v4, keeping current resolution");
        } else if enabled {
            self.pending = Some((stream, tx.clone()));
            self.try_send();
        }
    }

    pub fn initial_monitor(&mut self, mode: (u32, u32)) {
        if self.initial_mode.is_none() {
            self.initial_mode = Some(mode);
            self.try_send();
        }
    }

    pub fn disconnected(&mut self) {
        self.initial_mode = None;
        self.pending = None;
    }

    fn try_send(&mut self) {
        let Some((width, height)) = self.target else {
            return;
        };
        if let Some((stream, tx)) = self.pending.take() {
            if self.initial_mode.unwrap_or(stream) != (width, height) {
                let _ = tx.send(localdesk_proto::ControlMsg::MatchResolution { width, height });
            } else if self.initial_mode.is_none() {
                self.pending = Some((stream, tx));
            }
        }
    }
}

pub fn lock_unpoison<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
pub struct ClipboardSlots {
    pub incoming_clip: Arc<Mutex<Option<String>>>,
    pub incoming_clip_png: Arc<Mutex<Option<Vec<u8>>>>,
    pub outgoing_clip_png_slot: Arc<OutgoingPng>,
}

pub struct ConnectedSession {
    pub ctrl_tx: ControlTx,
    pub host_locked: bool,
    pub input_block_reason: Option<String>,
}

pub enum SessionPhase {
    Connecting,
    Connected(ConnectedSession),
    Reconnecting { banner: String },
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionPhaseSnapshot {
    Connecting,
    Connected {
        host_locked: bool,
        input_block_reason: Option<String>,
    },
    Reconnecting {
        banner: String,
    },
    Closed,
}

pub struct SessionState {
    pub session_phase: Mutex<SessionPhase>,
    pub closed_flag: Arc<AtomicBool>,
    pub resolution: Arc<Mutex<ResolutionRequest>>,
    pub stream_paused: Arc<AtomicBool>,
    pub clock_offset_us: Arc<AtomicI64>,
    pub clipboard: ClipboardSlots,
    pub remote_cursor: Arc<Mutex<RemoteCursorState>>,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            session_phase: Mutex::new(SessionPhase::Connecting),
            closed_flag: Arc::default(),
            resolution: Arc::default(),
            stream_paused: Arc::default(),
            clock_offset_us: Arc::default(),
            clipboard: ClipboardSlots::default(),
            remote_cursor: Arc::default(),
        }
    }
}
impl SessionState {
    pub fn close_flag(&self) -> &AtomicBool {
        &self.closed_flag
    }

    pub fn is_closed(&self) -> bool {
        self.closed_flag.load(Ordering::Acquire)
    }

    pub fn session_snapshot(&self) -> SessionPhaseSnapshot {
        match &*lock_unpoison(&self.session_phase) {
            SessionPhase::Connecting => SessionPhaseSnapshot::Connecting,
            SessionPhase::Connected(c) => SessionPhaseSnapshot::Connected {
                host_locked: c.host_locked,
                input_block_reason: c.input_block_reason.clone(),
            },
            SessionPhase::Reconnecting { banner } => SessionPhaseSnapshot::Reconnecting {
                banner: banner.clone(),
            },
            SessionPhase::Closed => SessionPhaseSnapshot::Closed,
        }
    }

    pub fn set_host_locked(&self, locked: bool) -> Option<bool> {
        let mut phase = lock_unpoison(&self.session_phase);
        let SessionPhase::Connected(c) = &mut *phase else {
            return None;
        };
        Some(std::mem::replace(&mut c.host_locked, locked) != locked)
    }

    pub fn set_input_block_reason(&self, next: Option<String>) -> bool {
        let mut phase = lock_unpoison(&self.session_phase);
        let SessionPhase::Connected(c) = &mut *phase else {
            return false;
        };
        let changed = c.input_block_reason != next;
        c.input_block_reason = next;
        changed
    }

    pub fn send_control(&self, item: QueuedControl) -> bool {
        match &*lock_unpoison(&self.session_phase) {
            SessionPhase::Connected(c) => c.ctrl_tx.enqueue(item),
            _ => false,
        }
    }

    pub fn send_control_msg(&self, msg: ControlMsg) -> bool {
        self.send_control(QueuedControl::Single(msg))
    }
}
