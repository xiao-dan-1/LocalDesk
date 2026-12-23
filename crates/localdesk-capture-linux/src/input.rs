//! Generation-aware input injection and RemoteDesktop event dispatch.

use super::runtime::{PortalSessionGuard, WaylandRuntime};
use anyhow::{anyhow, bail, Context, Result};
use ashpd::desktop::remote_desktop::{Axis, KeyState, RemoteDesktop};
use ashpd::desktop::Session;
use localdesk_core::InputInjector;
use localdesk_proto::keymap::{hid_to_evdev, mouse_button_to_evdev};
use localdesk_proto::{InputEvent, InputStateTracker};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::warn;

/// Wayland input injector backed by the active `org.freedesktop.portal.RemoteDesktop`
/// session shared with [`WaylandPipeWireCapturer`](crate::WaylandPipeWireCapturer).
pub struct WaylandInputInjector {
    pub(super) runtime: Arc<WaylandRuntime>,
    generation: u64,
    pub(super) tracker: InputStateTracker,
}

impl WaylandInputInjector {
    pub(super) fn new(runtime: Arc<WaylandRuntime>) -> Self {
        Self {
            generation: runtime.generation.load(Ordering::Acquire),
            runtime,
            tracker: InputStateTracker::new(),
        }
    }
}

pub(super) fn normalize_pointer_coords(x: f32, y: f32, stream_width: u32, stream_height: u32) -> Option<(f64, f64)> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    let px = f64::from(x.clamp(0.0, 1.0)) * f64::from(stream_width.max(1));
    let py = f64::from(y.clamp(0.0, 1.0)) * f64::from(stream_height.max(1));
    Some((px, py))
}

const MAX_INPUT_BATCH: usize = 256;

/// Collapse consecutive absolute-pointer samples to their latest position.
/// Keys and pointer actions keep their exact order, but stale motion queued
/// while an earlier D-Bus round trip is in flight never delays them.
fn coalesce_input_batch(events: Vec<InputEvent>) -> Vec<InputEvent> {
    let mut out = Vec::with_capacity(events.len());
    for ev in events {
        match ev {
            InputEvent::MouseMoveAbs { x, y } => {
                if let Some(InputEvent::MouseMoveAbs { x: lx, y: ly }) = out.last_mut() {
                    *lx = x;
                    *ly = y;
                } else {
                    out.push(InputEvent::MouseMoveAbs { x, y });
                }
            }
            other => out.push(other),
        }
    }
    out
}

pub(super) fn spawn_input_worker(
    remote_desktop: RemoteDesktop,
    session: Arc<PortalSessionGuard>,
    runtime: Arc<WaylandRuntime>,
    gen: u64,
) -> mpsc::UnboundedSender<InputEvent> {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<InputEvent>();
    let worker_session = Arc::clone(&session);
    tokio::spawn(async move {
        let rd_session = match &*worker_session {
            PortalSessionGuard::RemoteDesktop(s) => s,
            PortalSessionGuard::ScreenCast(_) => return,
        };
        'worker: while let Some(first) = cmd_rx.recv().await {
            let mut batch = Vec::with_capacity(8);
            batch.push(first);
            while batch.len() < MAX_INPUT_BATCH {
                match cmd_rx.try_recv() {
                    Ok(ev) => batch.push(ev),
                    Err(_) => break,
                }
            }
            for ev in coalesce_input_batch(batch) {
                if runtime.generation.load(Ordering::Acquire) != gen
                    || !runtime.available.load(Ordering::Acquire)
                {
                    break 'worker;
                }
                // Read live stream node & dimensions so mid-session monitor switches stay aligned.
                let stream_node_id = runtime.active_node_id.load(Ordering::Acquire);
                let stream_width = runtime.width.load(Ordering::Acquire).max(1);
                let stream_height = runtime.height.load(Ordering::Acquire).max(1);
                if let Err(err) = dispatch_portal_input(
                    &remote_desktop,
                    rd_session,
                    stream_node_id,
                    stream_width,
                    stream_height,
                    &ev,
                )
                .await
                {
                    warn!(target: crate::LOG_TARGET,
                        generation = gen,
                        error = %err,
                        "Wayland RemoteDesktop input injection failed"
                    );
                    runtime.invalidate(gen, &format!("RemoteDesktop input failed: {err}"));
                    break 'worker;
                }
            }
        }
    });
    cmd_tx
}

async fn dispatch_portal_input(
    remote_desktop: &RemoteDesktop,
    session: &Session<RemoteDesktop>,
    stream_node_id: u32,
    stream_width: u32,
    stream_height: u32,
    event: &InputEvent,
) -> Result<()> {
    match event {
        InputEvent::Key { scancode, pressed } => {
            if let Some(evdev) = hid_to_evdev(*scancode) {
                let state = if *pressed {
                    KeyState::Pressed
                } else {
                    KeyState::Released
                };
                remote_desktop
                    .notify_keyboard_keycode(session, evdev as i32, state, Default::default())
                    .await
                    .context("notify_keyboard_keycode")?;
            }
        }
        InputEvent::MouseMoveAbs { x, y } => {
            if let Some((px, py)) = normalize_pointer_coords(*x, *y, stream_width, stream_height) {
                remote_desktop
                    .notify_pointer_motion_absolute(session, stream_node_id, px, py, Default::default())
                    .await
                    .context("notify_pointer_motion_absolute")?;
            }
        }
        InputEvent::MouseButton { button, pressed } => {
            let state = if *pressed {
                KeyState::Pressed
            } else {
                KeyState::Released
            };
            remote_desktop
                .notify_pointer_button(
                    session,
                    mouse_button_to_evdev(*button),
                    state,
                    Default::default(),
                )
                .await
                .context("notify_pointer_button")?;
        }
        InputEvent::MouseWheel { dx, dy } => {
            if *dy != 0 {
                // Portal vertical axis uses positive=down; InputEvent uses positive=up.
                remote_desktop
                    .notify_pointer_axis_discrete(
                        session,
                        Axis::Vertical,
                        dy.saturating_neg(),
                        Default::default(),
                    )
                    .await
                    .context("notify_pointer_axis_discrete(Vertical)")?;
            }
            if *dx != 0 {
                remote_desktop
                    .notify_pointer_axis_discrete(
                        session,
                        Axis::Horizontal,
                        *dx,
                        Default::default(),
                    )
                    .await
                    .context("notify_pointer_axis_discrete(Horizontal)")?;
            }
        }
        InputEvent::ReleaseAll => {}
    }
    Ok(())
}

impl InputInjector for WaylandInputInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<()> {
        if matches!(event, InputEvent::ReleaseAll) {
            return self.release_all();
        }
        let slot = self
            .runtime
            .active_input_tx
            .lock()
            .map_err(|_| anyhow!("Wayland input queue lock poisoned"))?;
        let generation = self.runtime.generation.load(Ordering::Acquire);
        if self.generation != generation {
            self.generation = generation;
            self.tracker = InputStateTracker::new();
        }
        // Host retries can outlive the Portal session that accepted the press.
        if self.tracker.is_unmatched_release(event) {
            return Ok(());
        }
        if self.runtime.shutdown.load(Ordering::Acquire)
            || !self.runtime.available.load(Ordering::Acquire)
        {
            bail!("Wayland input session unavailable");
        }
        let tx = slot.as_ref().context("Wayland input queue unavailable")?;
        tx.send(event.clone()).context("Wayland input queue closed")?;
        self.tracker.apply(event);
        Ok(())
    }

    fn release_all(&mut self) -> Result<()> {
        for release in self.tracker.pending_releases() {
            self.inject(&release)?;
        }
        Ok(())
    }
}

impl Drop for WaylandInputInjector {
    fn drop(&mut self) {
        if self.tracker.active_count() > 0 {
            let _ = self.release_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_proto::MouseButton;

    #[test]
    fn input_batch_coalesces_latest_motion_without_reordering_actions() {
        let key = InputEvent::Key { scancode: 4, pressed: true };
        let button = InputEvent::MouseButton { button: MouseButton::Left, pressed: true };
        let batch = coalesce_input_batch(vec![
            InputEvent::MouseMoveAbs { x: 0.1, y: 0.2 },
            InputEvent::MouseMoveAbs { x: 0.3, y: 0.4 },
            InputEvent::MouseMoveAbs { x: 0.5, y: 0.6 },
            key.clone(),
            button.clone(),
            InputEvent::MouseMoveAbs { x: 0.7, y: 0.8 },
            InputEvent::MouseMoveAbs { x: 0.9, y: 1.0 },
            InputEvent::ReleaseAll,
        ]);
        assert_eq!(batch.len(), 5);
        assert!(matches!(batch[0], InputEvent::MouseMoveAbs { x, y } if x == 0.5 && y == 0.6));
        assert!(matches!(batch[1], InputEvent::Key { scancode: 4, pressed: true }));
        assert!(matches!(batch[2], InputEvent::MouseButton { button: MouseButton::Left, pressed: true }));
        assert!(matches!(batch[3], InputEvent::MouseMoveAbs { x, y } if x == 0.9 && y == 1.0));
        assert!(matches!(batch[4], InputEvent::ReleaseAll));
        let _ = (key, button);
    }
}
