//! State exchanged between session workers and the UI, including frame wakeups.

use super::{
    telemetry::{AtomicConnState, ConnState},
    ControlTxSlot, LatestFrameSlot, ViewerFrame, ViewerLatest, ViewerTelemetryRecorder,
};
use crate::bulk::OutgoingPng;
use crate::decode_profile::Profile;
use anyhow::{anyhow, Result};
use localdesk_core::{push_recycled_frame_buffer, CursorBitmap};
use localdesk_proto::MonitorInfoMsg;
use sdl2::rect::Rect;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Clone)]
pub(super) struct ViewerDisplayMeta {
    pub(super) host_name: String,
    pub(super) encoder_label: String,
    pub(super) monitors: Vec<MonitorInfoMsg>,
    pub(super) active_monitor: u32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ViewerWakeEvent;

pub(super) struct SdlWakeGuard<'a> {
    latest: &'a ViewerLatest,
}

impl Drop for SdlWakeGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.latest.sdl_sender.lock() {
            *guard = None;
        }
        self.latest.sdl_wake_pending.store(false, Ordering::Release);
    }
}

impl ViewerLatest {
    pub(super) fn new() -> Self {
        Self {
            slot: Mutex::default(),
            cvar: Condvar::new(),
            dirty: AtomicBool::new(false),
            sdl_wake_pending: AtomicBool::new(false),
            sdl_sender: Mutex::new(None),
        }
    }

    pub(super) fn notify_sdl_only(&self) {
        self.dirty.store(true, Ordering::SeqCst);
        if !self.sdl_wake_pending.swap(true, Ordering::SeqCst) {
            let pushed = self
                .sdl_sender
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|s| s.push_custom_event(ViewerWakeEvent).is_ok()))
                .unwrap_or(false);
            if !pushed {
                self.sdl_wake_pending.store(false, Ordering::Release);
            }
        }
    }

    fn notify(&self, all: bool) {
        {
            let _guard = self.slot.lock();
            if all {
                self.cvar.notify_all();
            } else {
                self.cvar.notify_one();
            }
        }
        self.notify_sdl_only();
    }

    #[cfg(test)]
    pub(super) fn push(&self, item: ViewerFrame) -> Option<ViewerFrame> {
        let mut prev = if let Ok(mut guard) = self.slot.lock() {
            let prev = guard.frame.replace(item);
            self.cvar.notify_one();
            prev
        } else {
            None
        };
        self.notify_sdl_only();
        if let Some((_, _, _, Some(p))) = &mut prev {
            p.overwritten();
        }
        prev
    }

    pub(super) fn clear_dirty(&self) {
        self.dirty.store(false, Ordering::SeqCst);
    }

    pub(super) fn has_frame(&self) -> bool {
        self.slot.lock().map(|g| g.frame.is_some()).unwrap_or(false)
    }

    // Requeue only if the decoder has not already supplied something newer.
    // Leave the newest frame pending even on a completely static desktop.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub(super) fn defer_if_latest(&self, generation: u64, mut frame: ViewerFrame) -> Result<bool> {
        let mut guard = self.slot.lock().map_err(|_| anyhow!("viewer frame mutex poisoned"))?;
        if guard.generation != generation || guard.frame.is_some() {
            drop(guard);
            if let Some(p) = &mut frame.3 {
                p.overwritten();
            }
            return Ok(false);
        }
        guard.frame = Some(frame);
        Ok(true)
    }

    pub(super) fn take_for_ui(&self) -> Result<(u64, Option<ViewerFrame>)> {
        let mut slot = self
            .slot
            .lock()
            .map_err(|_| anyhow!("viewer frame mutex poisoned"))?;
        Ok((slot.generation, slot.frame.take()))
    }

    pub(super) fn is_current(&self, generation: u64) -> bool {
        self.slot
            .lock()
            .is_ok_and(|slot| slot.generation == generation)
    }

    #[cfg(test)]
    pub(super) fn take_frame(&self) -> Result<Option<ViewerFrame>> {
        self.take_for_ui().map(|(_, frame)| frame)
    }

    pub(crate) fn wait_and_take_frame(
        &self,
        closed: &AtomicBool,
        wait: Duration,
    ) -> Result<Option<ViewerFrame>> {
        let mut guard = self
            .slot
            .lock()
            .map_err(|_| anyhow!("viewer frame mutex poisoned"))?;
        if guard.frame.is_none() && !closed.load(Ordering::Acquire) && !wait.is_zero() {
            let (next_guard, _) = self
                .cvar
                .wait_timeout(guard, wait)
                .map_err(|_| anyhow!("viewer frame mutex poisoned"))?;
            guard = next_guard;
        }
        Ok(guard.frame.take())
    }

    pub(super) fn prepare_sdl_wait(&self, closed: &AtomicBool, redraw_needed: bool) -> bool {
        if closed.load(Ordering::Acquire)
            || redraw_needed
            || self.has_frame()
            || self.dirty.load(Ordering::SeqCst)
        {
            return false;
        }
        self.sdl_wake_pending.store(false, Ordering::SeqCst);
        !(closed.load(Ordering::Acquire)
            || self.has_frame()
            || self.dirty.load(Ordering::SeqCst))
    }

    pub(super) fn install_sdl_wake(&self, sender: sdl2::event::EventSender) -> SdlWakeGuard<'_> {
        if let Ok(mut guard) = self.sdl_sender.lock() {
            *guard = Some(sender);
        }
        SdlWakeGuard { latest: self }
    }
}

pub(super) fn wake_viewer_latest(latest: &ViewerLatest, all: bool) {
    latest.notify(all);
}

pub(crate) fn push_recycled_frame_buf(pool: &Mutex<Vec<Vec<u8>>>, buf: Vec<u8>) {
    if buf.capacity() == 0 {
        return;
    }
    if let Ok(mut guard) = pool.lock() {
        push_recycled_frame_buffer(&mut guard, buf, 2);
    }
}

#[derive(Default)]
pub(crate) struct RemoteCursorState {
    pub(super) active: bool,
    pub(super) visible: bool,
    pub(crate) pos: Option<(f32, f32)>,
    pub(crate) pos_version: u64,
    pub(super) shape: Option<Arc<CursorBitmap>>,
    pub(super) shape_version: u64,
    pub(super) dirty: bool,
}

#[derive(Clone)]
pub(super) struct CursorSnapshot {
    pub(super) active: bool,
    pub(super) visible: bool,
    pub(super) pos: Option<(f32, f32)>,
    pub(super) shape: Option<Arc<CursorBitmap>>,
    pub(super) shape_version: u64,
}

impl RemoteCursorState {
    pub(super) fn snapshot_and_clear_dirty(&mut self) -> (CursorSnapshot, bool) {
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

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum OverlayPosition {
    Predicted(f32, f32),
    Reported(f32, f32),
}

impl OverlayPosition {
    pub(super) fn resolve(
        use_local_prediction: bool,
        local_pos: Option<(f32, f32)>,
        remote_pos: Option<(f32, f32)>,
    ) -> Option<Self> {
        if let Some((x, y)) = local_pos.filter(|_| use_local_prediction) {
            return Some(Self::Predicted(x, y));
        }
        remote_pos.map(|(x, y)| Self::Reported(x, y))
    }

    pub(super) fn in_viewport(self, frame: (u32, u32), viewport: (i32, i32, u32, u32)) -> (i32, i32) {
        // Cursor reports use pixel / (extent - 1), input uses pixel / extent.
        // Recover the source pixel before scaling into the output viewport.
        let reported = |n: f32, extent: u32| {
            (n * extent.saturating_sub(1) as f32).round() / extent.max(1) as f32
        };
        let (x, y) = match self {
            Self::Predicted(x, y) => (x, y),
            Self::Reported(x, y) => (reported(x, frame.0), reported(y, frame.1)),
        };
        let (vx, vy, vw, vh) = viewport;
        (
            vx + localdesk_core::input_pixel(x, vw) as i32,
            vy + localdesk_core::input_pixel(y, vh) as i32,
        )
    }

    pub(crate) fn cursor_rect(
        self,
        frame: (u32, u32),
        viewport: (i32, i32, u32, u32),
        shape: (u32, u32),
        hotspot: (i32, i32),
    ) -> Rect {
        let (cx, cy) = self.in_viewport(frame, viewport);
        let scale_x = |px: f64| (px * f64::from(viewport.2) / f64::from(frame.0.max(1))).round();
        let scale_y = |px: f64| (px * f64::from(viewport.3) / f64::from(frame.1.max(1))).round();
        Rect::new(
            cx.saturating_sub(scale_x(f64::from(hotspot.0)) as i32),
            cy.saturating_sub(scale_y(f64::from(hotspot.1)) as i32),
            scale_x(f64::from(shape.0)) as u32,
            scale_y(f64::from(shape.1)) as u32,
        )
    }
}

// Either the SDL window or the authenticated session can become ready first.
// A pending sender belongs to exactly one connection and is consumed once.
#[derive(Default)]
pub(super) struct ResolutionRequest {
    // During takeover Welcome can still describe the departing session's override.
    initial_mode: Option<(u32, u32)>,
    target: Option<(u32, u32)>,
    pending: Option<((u32, u32), super::input::ControlTx)>,
}

impl ResolutionRequest {
    pub(super) fn display_ready(&mut self, target: (u32, u32)) {
        self.target = Some(target);
        self.try_send();
    }

    pub(super) fn connected(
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

    pub(super) fn initial_monitor(&mut self, mode: (u32, u32)) {
        if self.initial_mode.is_none() {
            self.initial_mode = Some(mode);
            self.try_send();
        }
    }

    pub(super) fn disconnected(&mut self) {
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

pub(crate) struct ViewerUiShared {
    pub(super) resolution: Arc<Mutex<ResolutionRequest>>,
    pub(super) profile: Profile,
    pub(crate) latest: LatestFrameSlot,
    pub(crate) recycle_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    pub(crate) prefer_cuda_zero_copy: Arc<AtomicBool>,
    pub(crate) ui_closed: Arc<AtomicBool>,
    pub(super) host_locked: Arc<AtomicBool>,
    pub(super) input_block_reason: Arc<Mutex<Option<String>>>,
    pub(super) stream_paused: Arc<AtomicBool>,
    pub(crate) clock_offset_us: Arc<AtomicI64>,
    pub(super) incoming_clip: Arc<Mutex<Option<String>>>,
    pub(super) incoming_clip_png: Arc<Mutex<Option<Vec<u8>>>>,
    pub(super) outgoing_clip_png_slot: Arc<OutgoingPng>,
    pub(crate) remote_cursor: Arc<Mutex<RemoteCursorState>>,
    pub(super) ctrl_slot: ControlTxSlot,
    pub(super) conn_state: Arc<AtomicConnState>,
    pub(super) reconnect_banner: Arc<Mutex<Option<String>>>,
    pub(super) display_meta: Arc<Mutex<ViewerDisplayMeta>>,
    pub(super) monitor_meta_dirty: Arc<AtomicBool>,
    pub(super) recorder_slot: Arc<Mutex<Option<ViewerTelemetryRecorder>>>,
}

impl ViewerUiShared {
    pub(crate) fn new(host_name: String, encoder_label: String) -> Self {
        Self {
            resolution: Arc::default(),
            profile: Profile::default(),
            latest: Arc::new(ViewerLatest::new()),
            recycle_pool: Arc::new(Mutex::new(Vec::with_capacity(2))),
            prefer_cuda_zero_copy: Arc::new(AtomicBool::new(false)),
            ui_closed: Arc::new(AtomicBool::new(false)),
            host_locked: Arc::new(AtomicBool::new(false)),
            input_block_reason: Arc::new(Mutex::new(None)),
            stream_paused: Arc::new(AtomicBool::new(false)),
            clock_offset_us: Arc::new(AtomicI64::new(0)),
            incoming_clip: Arc::new(Mutex::new(None)),
            incoming_clip_png: Arc::new(Mutex::new(None)),
            outgoing_clip_png_slot: Arc::new(OutgoingPng::default()),
            remote_cursor: Arc::new(Mutex::new(RemoteCursorState::default())),
            ctrl_slot: Arc::new(Mutex::new(None)),
            conn_state: Arc::new(AtomicConnState::new(ConnState::Connected)),
            reconnect_banner: Arc::new(Mutex::new(None)),
            display_meta: Arc::new(Mutex::new(ViewerDisplayMeta {
                host_name,
                encoder_label,
                monitors: Vec::new(),
                active_monitor: 0,
            })),
            monitor_meta_dirty: Arc::new(AtomicBool::new(false)),
            recorder_slot: Arc::new(Mutex::new(None)),
        }
    }
}
