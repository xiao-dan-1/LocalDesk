//! Host-facing capture, monitor switching and shutdown of background workers.

use super::clipboard::WaylandClipboard;
use super::input::WaylandInputInjector;
use super::portal::connect_portal_bundle;
use super::recovery::{
    enter_standby, handle_startup_portal_error, run_recovery_loop, spawn_logind_sleep_watcher,
};
use super::runtime::{PwCommand, WaylandConnectOptions, WaylandIdleInhibitor, WaylandRuntime};
use super::unlock::is_gnome_screen_locked;
use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::{
    push_recycled_frame_buffer, CaptureAvailabilityState, CaptureMonitor, CursorUpdate, RawFrame,
    CapturedFrame, CaptureWake, PinnedFramePool, ScreenCapturer,
};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::info;

/// Wayland desktop screen capturer backed by `xdg-desktop-portal` + PipeWire
/// with host-lifetime idle inhibition and event-driven lock-screen self-healing.
pub struct WaylandPipeWireCapturer {
    pub(super) runtime: Arc<WaylandRuntime>,
    pub(super) recovery_task: Option<tokio::task::JoinHandle<()>>,
    pub(super) sleep_watcher_task: Option<tokio::task::JoinHandle<()>>,
}

impl WaylandPipeWireCapturer {
    /// Connects a screen-only Wayland ScreenCast + PipeWire session capped at `max_fps`.
    pub async fn connect_with_fps_async(max_fps: u32) -> Result<Self> {
        Self::connect_with_options_async(WaylandConnectOptions::new(max_fps)).await
    }

    /// Connects a screen-only Wayland ScreenCast + PipeWire session with explicit options.
    pub async fn connect_with_options_async(opts: WaylandConnectOptions) -> Result<Self> {
        let inhibitor = WaylandIdleInhibitor::acquire().await;
        let (clip_local_tx, _clip_local_rx) = mpsc::unbounded_channel();
        let (clip_local_img_tx, _clip_local_img_rx) = mpsc::unbounded_channel();
        let runtime =
            WaylandRuntime::new(false, opts, inhibitor, clip_local_tx, clip_local_img_tx);

        if is_gnome_screen_locked().await {
            enter_standby(
                &runtime,
                CaptureAvailabilityState::Locked,
                "GNOME screen is locked at startup; skipping portal prompt until unlocked",
            );
        } else {
            match connect_portal_bundle(false, 1, &runtime, !opts.unattended).await {
                Ok(bundle) => runtime.install_bundle(1, bundle),
                Err(err) => handle_startup_portal_error(&runtime, opts.unattended, err).await?,
            }
        }

        let recovery_task = tokio::spawn(run_recovery_loop(Arc::clone(&runtime)));
        let sleep_watcher_task = spawn_logind_sleep_watcher(Arc::clone(&runtime));
        Ok(Self {
            runtime,
            recovery_task: Some(recovery_task),
            sleep_watcher_task: Some(sleep_watcher_task),
        })
    }

    /// Connects a merged `RemoteDesktop + ScreenCast + Clipboard` portal session capped at `max_fps`.
    pub async fn connect_remote_desktop_with_clipboard_and_fps_async(
        max_fps: u32,
    ) -> Result<(Self, WaylandInputInjector, Option<WaylandClipboard>)> {
        Self::connect_remote_desktop_with_clipboard_with_options_async(WaylandConnectOptions::new(
            max_fps,
        ))
        .await
    }

    /// Connects a merged `RemoteDesktop + ScreenCast + Clipboard` portal session with explicit options.
    pub async fn connect_remote_desktop_with_clipboard_with_options_async(
        opts: WaylandConnectOptions,
    ) -> Result<(Self, WaylandInputInjector, Option<WaylandClipboard>)> {
        let inhibitor = WaylandIdleInhibitor::acquire().await;
        let (clip_local_tx, clip_local_rx) = mpsc::unbounded_channel();
        let (clip_local_img_tx, clip_local_img_rx) = mpsc::unbounded_channel();
        let runtime =
            WaylandRuntime::new(true, opts, inhibitor, clip_local_tx, clip_local_img_tx);

        let has_clip = if is_gnome_screen_locked().await {
            enter_standby(
                &runtime,
                CaptureAvailabilityState::Locked,
                "GNOME screen is locked at startup; skipping portal prompt until unlocked",
            );
            true
        } else {
            match connect_portal_bundle(true, 1, &runtime, !opts.unattended).await {
                Ok(bundle) => {
                    let clip_active = bundle.clip_set_tx.is_some();
                    runtime.install_bundle(1, bundle);
                    clip_active
                }
                Err(err) => {
                    handle_startup_portal_error(&runtime, opts.unattended, err).await?;
                    true
                }
            }
        };

        let recovery_task = tokio::spawn(run_recovery_loop(Arc::clone(&runtime)));
        let sleep_watcher_task = spawn_logind_sleep_watcher(Arc::clone(&runtime));
        let capturer = Self {
            runtime: Arc::clone(&runtime),
            recovery_task: Some(recovery_task),
            sleep_watcher_task: Some(sleep_watcher_task),
        };
        let injector = WaylandInputInjector::new(Arc::clone(&runtime));
        let clipboard = if has_clip {
            Some(WaylandClipboard {
                runtime,
                local_rx: clip_local_rx,
                local_img_rx: clip_local_img_rx,
            })
        } else {
            None
        };
        Ok((capturer, injector, clipboard))
    }
}

impl CaptureWake for WaylandRuntime {
    fn wake(&self) {
        // Serialize with the empty-slot check and wait. The flag is protected
        // by the slot mutex, including when the notification precedes capture.
        let _guard = self.latest.0.lock();
        self.control_pending.store(true, Ordering::Relaxed);
        self.latest.1.notify_one();
    }
}

impl ScreenCapturer for WaylandPipeWireCapturer {
    fn capture_waker(&self) -> Option<Arc<dyn CaptureWake>> {
        Some(self.runtime.clone())
    }

    fn resolution(&self) -> (u32, u32) {
        (
            self.runtime.width.load(Ordering::Acquire),
            self.runtime.height.load(Ordering::Acquire),
        )
    }

    fn monitors(&self) -> (Vec<CaptureMonitor>, usize) {
        let streams = self
            .runtime
            .portal_streams
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        if streams.is_empty() {
            let (width, height) = self.resolution();
            return (
                vec![CaptureMonitor {
                    index: 0,
                    name: "Wayland Display".to_string(),
                    width: width.max(1),
                    height: height.max(1),
                    is_primary: true,
                }],
                0,
            );
        }
        let active = self
            .runtime
            .active_monitor_index
            .load(Ordering::Acquire)
            .min(streams.len() - 1);
        let list = streams
            .into_iter()
            .enumerate()
            .map(|(index, s)| CaptureMonitor {
                index,
                name: s.name,
                width: s.width.max(1),
                height: s.height.max(1),
                is_primary: s.is_primary,
            })
            .collect();
        (list, active)
    }

    fn switch_monitor(&mut self, index: usize) -> Result<bool> {
        if !self.is_available() {
            bail!("Wayland capture session unavailable during monitor switch");
        }
        let (target, prev_idx, prev_stream) = {
            let streams = self
                .runtime
                .portal_streams
                .lock()
                .map_err(|_| anyhow!("portal_streams lock poisoned"))?;
            if index >= streams.len() {
                bail!(
                    "Wayland monitor index {index} out of range (authorized streams={})",
                    streams.len()
                );
            }
            let cur_idx = self.runtime.active_monitor_index.load(Ordering::Acquire);
            if index == cur_idx {
                return Ok(false);
            }
            (streams[index].clone(), cur_idx, streams.get(cur_idx).cloned())
        };

        let cmd_tx = self
            .runtime
            .active_pw
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|pw| pw.cmd_tx.clone()))
            .ok_or_else(|| anyhow!("PipeWire capture session not active"))?;

        let portal_size = (target.width > 0 && target.height > 0)
            .then_some((target.width, target.height));
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        cmd_tx
            .send(PwCommand::SwitchNode {
                node_id: target.node_id,
                portal_size,
                reply_tx,
            })
            .map_err(|_| anyhow!("failed to send SwitchNode command to PipeWire loop"))?;

        match reply_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok((w, h))) => {
                self.runtime
                    .active_node_id
                    .store(target.node_id, Ordering::Release);
                self.runtime
                    .active_monitor_index
                    .store(index, Ordering::Release);
                self.runtime.width.store(w, Ordering::Release);
                self.runtime.height.store(h, Ordering::Release);
                if let Ok(mut streams) = self.runtime.portal_streams.lock() {
                    if let Some(slot) = streams.get_mut(index) {
                        slot.width = w;
                        slot.height = h;
                    }
                }
                info!(target: crate::LOG_TARGET,
                    monitor_index = index,
                    monitor = %target.name,
                    node_id = target.node_id,
                    width = w,
                    height = h,
                    "switched active Wayland PipeWire monitor node"
                );
                Ok(true)
            }
            Ok(Err(err)) => {
                if let Some(prev) = prev_stream {
                    let prev_size =
                        (prev.width > 0 && prev.height > 0).then_some((prev.width, prev.height));
                    let (rb_tx, rb_rx) = std::sync::mpsc::sync_channel(1);
                    if cmd_tx
                        .send(PwCommand::SwitchNode {
                            node_id: prev.node_id,
                            portal_size: prev_size,
                            reply_tx: rb_tx,
                        })
                        .is_ok()
                    {
                        let _ = rb_rx.recv_timeout(Duration::from_secs(2));
                    }
                    self.runtime
                        .active_monitor_index
                        .store(prev_idx, Ordering::Release);
                    self.runtime
                        .active_node_id
                        .store(prev.node_id, Ordering::Release);
                }
                Err(err).context("PipeWire SwitchNode failed")
            }
            Err(err) => {
                if let Some(prev) = prev_stream {
                    let prev_size =
                        (prev.width > 0 && prev.height > 0).then_some((prev.width, prev.height));
                    let (rb_tx, _rb_rx) = std::sync::mpsc::sync_channel(1);
                    let _ = cmd_tx.send(PwCommand::SwitchNode {
                        node_id: prev.node_id,
                        portal_size: prev_size,
                        reply_tx: rb_tx,
                    });
                    self.runtime
                        .active_monitor_index
                        .store(prev_idx, Ordering::Release);
                    self.runtime
                        .active_node_id
                        .store(prev.node_id, Ordering::Release);
                }
                bail!("timed out waiting for PipeWire SwitchNode to index {index}: {err}")
            }
        }
    }

    fn is_available(&self) -> bool {
        self.runtime.available.load(Ordering::Acquire)
    }

    fn availability_state(&self) -> CaptureAvailabilityState {
        self.runtime.availability_state()
    }

    fn take_cursor_update(&mut self) -> Option<CursorUpdate> {
        if !self.is_available() || !self.runtime.cursor_metadata_active.load(Ordering::Acquire) {
            return None;
        }
        self.runtime
            .cursor_state
            .lock()
            .ok()
            .and_then(|mut g| {
                self.runtime.cursor_pending.store(false, Ordering::Release);
                g.pending.take()
            })
    }

    fn current_cursor_state(&self) -> Option<CursorUpdate> {
        if !self.is_available() || !self.runtime.cursor_metadata_active.load(Ordering::Acquire) {
            return None;
        }
        self.runtime
            .cursor_state
            .lock()
            .ok()
            .and_then(|g| g.current.clone())
    }

    fn set_pinned_frame_pool(&mut self, pool: Option<Arc<dyn PinnedFramePool>>) {
        if let Ok(mut current) = self.runtime.pinned_pool.lock() {
            if let (Some(old), Some(new)) = (&*current, &pool) {
                if Arc::ptr_eq(old, new) {
                    return;
                }
            }
            *current = pool;
            if let Ok(mut latest) = self.runtime.latest.0.lock() {
                if matches!(*latest, Some(CapturedFrame::Gpu(_))) {
                    *latest = None;
                }
            }
        }
    }

    fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        match self.next_captured_frame()? {
            Some(CapturedFrame::Gpu(gpu)) => gpu.to_cpu_raw_frame().map(Some),
            Some(CapturedFrame::Cpu(raw)) => Ok(Some(raw)),
            None => Ok(None),
        }
    }

    fn next_captured_frame(&mut self) -> Result<Option<CapturedFrame>> {
        if !self.is_available() {
            return Ok(None);
        }
        let (lock, cvar) = &*self.runtime.latest;
        let mut guard = lock
            .lock()
            .map_err(|_| anyhow!("PipeWire frame mutex poisoned"))?;
        if self.runtime.control_pending.load(Ordering::Relaxed) {
            self.runtime.control_pending.store(false, Ordering::Relaxed);
            return Ok(guard.take());
        }
        if let Some(frame) = guard.take() {
            return Ok(Some(frame));
        }
        if self.runtime.cursor_pending.load(Ordering::Acquire) {
            return Ok(None);
        }

        let (mut guard, _) = cvar
            .wait_timeout(guard, Duration::from_millis(50))
            .map_err(|_| anyhow!("PipeWire frame mutex poisoned"))?;
        self.runtime.control_pending.store(false, Ordering::Relaxed);
        if !self.is_available() {
            *guard = None;
            return Ok(None);
        }
        Ok(guard.take())
    }

    fn recycle_frame_buffer(&mut self, buf: Vec<u8>) {
        if buf.capacity() == 0 {
            return;
        }
        if let Ok(mut pool) = self.runtime.recycled_bufs.lock() {
            push_recycled_frame_buffer(&mut pool, buf, 2);
        }
    }

    fn set_capture_active(&mut self, active: bool) -> Result<()> {
        let prev = self.runtime.capture_active.swap(active, Ordering::AcqRel);
        if prev == active {
            return Ok(());
        }
        if !active {
            let (lock, cvar) = &*self.runtime.latest;
            if let Ok(mut guard) = lock.lock() {
                *guard = None;
                cvar.notify_all();
            }
        }
        if let Some(cmd_tx) = self
            .runtime
            .active_pw
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|pw| pw.cmd_tx.clone()))
        {
            let _ = cmd_tx.send(PwCommand::SetActive(active));
        }
        Ok(())
    }
}

impl Drop for WaylandPipeWireCapturer {
    fn drop(&mut self) {
        self.runtime.shutdown.store(true, Ordering::Release);
        if let Ok(mut guard) = self.runtime.idle_inhibitor.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self.runtime.active_input_tx.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self.runtime.active_clip_set_tx.lock() {
            *guard = None;
        }
        if let Some(task) = self.recovery_task.take() {
            task.abort();
        }
        if let Some(task) = self.sleep_watcher_task.take() {
            task.abort();
        }
        self.runtime.recovery_notify.notify_one();
        let (_, cvar) = &*self.runtime.latest;
        cvar.notify_all();
        let thread = self.runtime.active_pw.lock().ok().and_then(|mut g| {
            if let Some(pw) = g.as_mut() {
                pw.trigger_stop();
                pw.take_thread()
            } else {
                None
            }
        });
        if let Some(handle) = thread {
            let _ = handle.join();
        }
    }
}
