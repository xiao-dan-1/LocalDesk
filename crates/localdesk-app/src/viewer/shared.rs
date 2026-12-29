//! State exchanged between session workers and the UI, including frame wakeups.

use super::{
    input::{ControlTx},
    LatestFrameSlot, ViewerFrame, ViewerLatest, ViewerTelemetryRecorder,
};

use crate::decode_profile::Profile;
use anyhow::{anyhow, Result};
use localdesk_core::push_recycled_frame_buffer;
use localdesk_proto::{MonitorInfoMsg};
use std::sync::atomic::{AtomicBool, Ordering};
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
        *lock_unpoison(&self.latest.sdl_sender) = None;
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
            let pushed = lock_unpoison(&self.sdl_sender)
                .as_ref()
                .is_some_and(|s| s.push_custom_event(ViewerWakeEvent).is_ok());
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
        let mut guard = self
            .slot
            .lock()
            .map_err(|_| anyhow!("viewer frame mutex poisoned"))?;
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
        !(closed.load(Ordering::Acquire) || self.has_frame() || self.dirty.load(Ordering::SeqCst))
    }

    pub(super) fn install_sdl_wake(&self, sender: sdl2::event::EventSender) -> SdlWakeGuard<'_> {
        *lock_unpoison(&self.sdl_sender) = Some(sender);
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

pub(crate) use localdesk_session::state::{lock_unpoison, CursorSnapshot, RemoteCursorState, SessionPhaseSnapshot as SessionUiSnapshot};
#[cfg(test)]
pub(super) use localdesk_session::state::ResolutionRequest;
use localdesk_session::state::{SessionState,SessionPhase,ConnectedSession};
pub(super) struct DisplayState {
    pub(super) focus_requested: AtomicBool,
    pub(super) viewer_state: Option<Mutex<localdesk_control::protocol::ViewerControlState>>,
    pub(super) display_meta: Mutex<ViewerDisplayMeta>,
    pub(super) monitor_meta_dirty: AtomicBool,
}

pub(crate) struct ViewerUiShared {
    pub(super) state: Arc<SessionState>,
    pub(super) profile: Profile,
    pub(crate) latest: LatestFrameSlot,
    pub(crate) recycle_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    pub(crate) prefer_cuda_zero_copy: Arc<AtomicBool>,
    pub(super) display: DisplayState,
    recorder_slot: Mutex<Option<ViewerTelemetryRecorder>>,
}

impl std::ops::Deref for ViewerUiShared {
    type Target = SessionState;
    fn deref(&self) -> &SessionState { &self.state }
}
impl ViewerUiShared {
    pub(crate) fn new(host_name: String, encoder_label: String) -> Self {
        Self {
            state:Arc::default(),
            profile: Profile::default(),
            latest: Arc::new(ViewerLatest::new()),
            recycle_pool: Arc::new(Mutex::new(Vec::with_capacity(2))),
            prefer_cuda_zero_copy: Arc::default(),
            display: DisplayState {
                focus_requested: AtomicBool::new(false),
                viewer_state: None,
                display_meta: Mutex::new(ViewerDisplayMeta {
                    host_name,
                    encoder_label,
                    monitors: Vec::new(),
                    active_monitor: 0,
                }),
                monitor_meta_dirty: AtomicBool::new(false),
            },
            recorder_slot: Mutex::new(None),
        }
    }

    pub(super) fn enter_connected(
        &self,
        ctrl_tx: ControlTx,
        host_name: String,
        encoder_label: String,
        recorder: Option<ViewerTelemetryRecorder>,
    ) -> bool {
        {
            let mut phase = lock_unpoison(&self.session_phase);
            if !matches!(
                *phase,
                SessionPhase::Connecting | SessionPhase::Reconnecting { .. }
            ) {
                return false;
            }
            *lock_unpoison(&self.remote_cursor) = RemoteCursorState::default();
            *lock_unpoison(&self.display.display_meta) = ViewerDisplayMeta {
                host_name,
                encoder_label,
                monitors: Vec::new(),
                active_monitor: 0,
            };
            *lock_unpoison(&self.recorder_slot) = recorder;
            *phase = SessionPhase::Connected(ConnectedSession {
                ctrl_tx,
                host_locked: false,
                input_block_reason: None,
            });
        }
        self.latest.notify(true);
        true
    }

    pub(super) fn enter_reconnecting(&self, banner: impl Into<String>) {
        let recorder = {
            let mut phase = lock_unpoison(&self.session_phase);
            if matches!(*phase, SessionPhase::Closed) {
                return;
            }
            *phase = SessionPhase::Reconnecting {
                banner: banner.into(),
            };
            lock_unpoison(&self.resolution).disconnected();
            *lock_unpoison(&self.remote_cursor) = RemoteCursorState::default();
            lock_unpoison(&self.recorder_slot).take()
        };
        if let Some(r) = recorder {
            r.emit_session_end();
        }
        self.latest.notify(true);
    }

    pub(super) fn update_reconnect_banner(&self, next: impl Into<String>) {
        {
            let mut phase = lock_unpoison(&self.session_phase);
            let SessionPhase::Reconnecting { banner } = &mut *phase else {
                return;
            };
            *banner = next.into();
        }
        self.latest.notify(false);
    }

    pub(super) fn take_focus_request(&self) -> bool {
        self.display.focus_requested.swap(false, Ordering::AcqRel)
    }

    pub(super) fn mark_closed(&self) {
        self.mark_closed_if_current(None);
    }

    // Lock order is phase -> recorder -> frame slot, matching UI frame accounting.
    // Validate a late decoder and publish its close under the same generation lock.
    pub(super) fn mark_closed_if_current(&self, generation: Option<u64>) {
        let recorder = {
            let mut phase = lock_unpoison(&self.session_phase);
            if matches!(*phase, SessionPhase::Closed) {
                return;
            }
            let mut recorder = lock_unpoison(&self.recorder_slot);
            let slot = lock_unpoison(&self.latest.slot);
            if generation.is_some_and(|g| g != slot.generation) {
                return;
            }
            *phase = SessionPhase::Closed;
            let retired = recorder.take();
            self.closed_flag.store(true, Ordering::Release);
            drop(slot);
            lock_unpoison(&self.resolution).disconnected();
            retired
        };
        if let Some(r) = recorder {
            r.emit_session_end();
        }
        self.latest.notify(true);
    }

    pub(super) fn with_recorder<T>(
        &self,
        update: impl FnOnce(&mut ViewerTelemetryRecorder) -> T,
    ) -> Option<T> {
        lock_unpoison(&self.recorder_slot).as_mut().map(update)
    }
}
