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

/// A drag endpoint and the button release target can be distinct consecutive
/// moves. Keep button state across batches and only combine free motion.
fn collect_input_batch(
    held: &mut InputStateTracker,
    batch: &mut Vec<InputEvent>,
    events: impl Iterator<Item = InputEvent>,
) {
    batch.clear();
    // Bound raw dequeues, including motions that replace an earlier sample.
    for event in events.take(MAX_INPUT_BATCH) {
        if matches!(
            event,
            InputEvent::MouseButton { .. } | InputEvent::ReleaseAll
        ) {
            held.apply(&event);
        }
        if matches!(event, InputEvent::MouseMoveAbs { .. }) && !held.has_pressed_buttons() {
            if let Some(last @ InputEvent::MouseMoveAbs { .. }) = batch.last_mut() {
                *last = event;
                continue;
            }
        }
        batch.push(event);
    }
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
        let mut held = InputStateTracker::new();
        let mut batch = Vec::with_capacity(8);
        'worker: while let Some(first) = cmd_rx.recv().await {
            let events =
                std::iter::once(first).chain(std::iter::from_fn(|| cmd_rx.try_recv().ok()));
            collect_input_batch(&mut held, &mut batch, events);
            for ev in batch.drain(..) {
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
    fn motion_flood_keeps_batch_bound_and_reuses_storage() {
        let mut held = InputStateTracker::new();
        let mut batch = Vec::with_capacity(8);
        let storage = batch.as_ptr();
        let mut events = (0..=MAX_INPUT_BATCH).map(|i| InputEvent::MouseMoveAbs {
            x: i as f32 / MAX_INPUT_BATCH as f32,
            y: 0.5,
        });
        collect_input_batch(&mut held, &mut batch, events.by_ref());
        assert_eq!(batch.len(), 1);
        assert_eq!(events.size_hint(), (1, Some(1)));
        collect_input_batch(&mut held, &mut batch, events);
        assert!(matches!(
            batch.as_slice(),
            [InputEvent::MouseMoveAbs { x: 1.0, .. }]
        ));
        assert_eq!(batch.as_ptr(), storage);
    }

    fn coalesce_input_batch(
        held: &mut InputStateTracker,
        events: Vec<InputEvent>,
    ) -> Vec<InputEvent> {
        let mut batch = Vec::new();
        collect_input_batch(held, &mut batch, events.into_iter());
        batch
    }

    fn motion(x: f32) -> InputEvent {
        InputEvent::MouseMoveAbs { x, y: 0.5 }
    }

    fn button(button: MouseButton, pressed: bool) -> InputEvent {
        InputEvent::MouseButton { button, pressed }
    }

    #[test]
    fn drag_endpoint_precedes_release_target_for_every_batch_split() {
        let events = [
            motion(0.25),
            button(MouseButton::Left, true),
            motion(0.625),
            motion(0.75),
            button(MouseButton::Left, false),
        ];
        for cuts in 0..1 << (events.len() - 1) {
            let mut held = InputStateTracker::new();
            let mut out = Vec::new();
            let mut start = 0;
            for end in 1..=events.len() {
                if end == events.len() || cuts & (1 << (end - 1)) != 0 {
                    out.extend(coalesce_input_batch(&mut held, events[start..end].to_vec()));
                    start = end;
                }
            }
            assert_eq!(out, events, "batch boundaries {cuts:04b}");
        }
    }

    #[test]
    fn drag_across_full_batch_tracks_multiple_buttons_and_resets() {
        let mut full = vec![motion(0.1); MAX_INPUT_BATCH - 2];
        full.push(button(MouseButton::Left, true));
        full.push(button(MouseButton::Right, true));
        let mut held = InputStateTracker::new();
        let first = coalesce_input_batch(&mut held, full);
        assert_eq!(first.len(), 3);
        let next = coalesce_input_batch(
            &mut held,
            vec![
                button(MouseButton::Left, false),
                motion(0.2),
                motion(0.3),
                InputEvent::MouseWheel { dx: 1, dy: 0 },
                InputEvent::ReleaseAll,
                motion(0.4),
                motion(0.5),
            ],
        );
        assert_eq!(
            next,
            [
                button(MouseButton::Left, false),
                motion(0.2),
                motion(0.3),
                InputEvent::MouseWheel { dx: 1, dy: 0 },
                InputEvent::ReleaseAll,
                motion(0.5),
            ]
        );
    }

    #[test]
    fn input_batch_coalesces_latest_motion_without_reordering_actions() {
        let mut held = InputStateTracker::new();
        let batch = coalesce_input_batch(&mut held, vec![
            motion(0.1),
            motion(0.2),
            InputEvent::Key { scancode: 4, pressed: true },
            button(MouseButton::Left, true),
            motion(0.3),
            motion(0.4),
            button(MouseButton::Left, false),
            motion(0.5),
            motion(0.6),
            InputEvent::ReleaseAll,
        ]);
        assert_eq!(batch, [
            motion(0.2),
            InputEvent::Key { scancode: 4, pressed: true },
            button(MouseButton::Left, true),
            motion(0.3),
            motion(0.4),
            button(MouseButton::Left, false),
            motion(0.6),
            InputEvent::ReleaseAll,
        ]);
    }
}
