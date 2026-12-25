use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use localdesk_proto::{
    ControlMsg, InputEvent, InputStateTracker, MouseButton, PointerAction, PointerCommand,
};
use sdl2::mouse::MouseButton as SdlMouseButton;
use tokio::sync::mpsc;

pub(super) const MOUSE_COALESCE_INTERVAL: Duration = Duration::from_millis(4);

pub(crate) type ControlTxSlot = Arc<Mutex<Option<ControlTx>>>;

#[derive(Clone)]
pub(crate) struct ControlTx(mpsc::UnboundedSender<QueuedControl>);

#[derive(Debug, PartialEq)]
pub(super) enum QueuedControl {
    Single(ControlMsg),
    Motion {
        x: f32,
        y: f32,
        drag: bool,
    },
    Action {
        action: PointerAction,
        position: Option<(f32, f32)>,
        pending_drag: Option<(f32, f32)>,
    },
    ReleaseAll,
}

impl ControlTx {
    pub(super) fn channel() -> (Self, mpsc::UnboundedReceiver<QueuedControl>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self(tx), rx)
    }

    pub(super) fn send(
        &self,
        msg: ControlMsg,
    ) -> Result<(), mpsc::error::SendError<QueuedControl>> {
        self.0.send(QueuedControl::Single(msg))
    }

    pub(super) fn send_motion(
        &self,
        x: f32,
        y: f32,
    ) -> Result<(), mpsc::error::SendError<QueuedControl>> {
        self.0.send(QueuedControl::Motion { x, y, drag: false })
    }
}

enum Echo {
    Arm,
    Clear,
    Preserve,
}

trait ControlSink {
    async fn write(&mut self, item: QueuedControl) -> anyhow::Result<Echo>;
    fn echo(&mut self);
}

impl ControlSink for localdesk_transport::ClientControlSender {
    async fn write(&mut self, item: QueuedControl) -> anyhow::Result<Echo> {
        match item {
            QueuedControl::Motion { x, y, .. } => {
                let sent = self.send_mouse_move(x, y).await?;
                Ok(if sent.is_some() {
                    Echo::Arm
                } else {
                    Echo::Clear
                })
            }
            QueuedControl::Action {
                action,
                position,
                pending_drag,
            } => {
                self.send_pointer_action(action, position, pending_drag)
                    .await?;
                Ok(Echo::Clear)
            }
            QueuedControl::ReleaseAll => {
                self.send_pointer(PointerCommand::ReleaseAll).await?;
                Ok(Echo::Clear)
            }
            QueuedControl::Single(msg) => {
                self.send_control(&msg).await?;
                Ok(Echo::Preserve)
            }
        }
    }

    fn echo(&mut self) {
        let _ = self.resend_mouse_move();
    }
}

pub(super) async fn run_control_writer(
    sender: localdesk_transport::ClientControlSender,
    rx: mpsc::UnboundedReceiver<QueuedControl>,
    stop: Arc<AtomicBool>,
    counters: Arc<super::ViewerTelemetryCounters>,
) {
    write_controls(sender, rx, stop, counters).await;
}

async fn write_controls(
    mut sender: impl ControlSink,
    mut rx: mpsc::UnboundedReceiver<QueuedControl>,
    stop: Arc<AtomicBool>,
    counters: Arc<super::ViewerTelemetryCounters>,
) {
    let mut settle = None;
    let mut barrier = None;
    while !stop.load(Ordering::Acquire) {
        let mut item = if let Some(next) = barrier.take() {
            next
        } else {
            tokio::select! {
                biased;
                item = rx.recv() => match item {
                    Some(item) => item,
                    None => break,
                },
                _ = crate::deadline::wait_until(settle) => {
                    settle = None;
                    sender.echo();
                    continue;
                }
            }
        };
        // A blocked reliable write can leave many superseded positions ahead
        // of a key or button. Never wait to form a batch or cross an action.
        // Bound the work even when the producer continuously enqueues motion.
        if matches!(item, QueuedControl::Motion { drag: false, .. }) {
            for _ in 1..64 {
                match rx.try_recv() {
                    Ok(next @ QueuedControl::Motion { drag: false, .. }) => item = next,
                    Ok(next) => {
                        barrier = Some(next);
                        break;
                    }
                    Err(_) => break,
                }
            }
        }
        if matches!(
            item,
            QueuedControl::Single(ControlMsg::RequestKeyframe { .. })
        ) {
            counters.pli_requests.fetch_add(1, Ordering::Relaxed);
        }
        // The timer only races dequeue, never a partially written reliable frame.
        match sender.write(item).await {
            Ok(Echo::Arm) => {
                settle = Some(tokio::time::Instant::now() + crate::deadline::SETTLE_ECHO_DELAY)
            }
            Ok(Echo::Clear) => settle = None,
            Ok(Echo::Preserve) => {}
            Err(_) => {
                stop.store(true, Ordering::Release);
                break;
            }
        }
    }
}

pub(super) fn send_control_msg(ctrl_slot: &ControlTxSlot, msg: ControlMsg) {
    enqueue_control(ctrl_slot, QueuedControl::Single(msg));
}

fn enqueue_control(ctrl_slot: &ControlTxSlot, item: QueuedControl) {
    if let Ok(guard) = ctrl_slot.lock() {
        if let Some(ref tx) = *guard {
            let _ = tx.0.send(item);
        }
    }
}

pub(super) fn emit_key(
    ctrl_slot: &ControlTxSlot,
    tracker: &mut InputStateTracker,
    scancode: u32,
    pressed: bool,
) {
    let event = InputEvent::Key { scancode, pressed };
    tracker.apply(&event);
    send_control_msg(ctrl_slot, ControlMsg::Input(event));
}

pub(super) fn emit_ephemeral_mouse_move(
    ctrl_slot: &ControlTxSlot,
    tracker: &InputStateTracker,
    x: f32,
    y: f32,
) {
    enqueue_control(
        ctrl_slot,
        QueuedControl::Motion {
            x,
            y,
            drag: tracker.has_pressed_buttons(),
        },
    );
}

pub(super) fn sdl_mouse_button(btn: SdlMouseButton) -> Option<MouseButton> {
    match btn {
        SdlMouseButton::Left => Some(MouseButton::Left),
        SdlMouseButton::Right => Some(MouseButton::Right),
        SdlMouseButton::Middle => Some(MouseButton::Middle),
        SdlMouseButton::X1 => Some(MouseButton::X1),
        SdlMouseButton::X2 => Some(MouseButton::X2),
        SdlMouseButton::Unknown => None,
    }
}

/// Computes the aspect-ratio-preserving centered viewport `(x, y, w, h)` inside a window.
pub(crate) fn compute_viewport_rect(
    win_w: u32,
    win_h: u32,
    stream_w: u32,
    stream_h: u32,
) -> (i32, i32, u32, u32) {
    if win_w == 0 || win_h == 0 || stream_w == 0 || stream_h == 0 {
        return (0, 0, win_w.max(1), win_h.max(1));
    }
    let scale = (win_w as f64 / stream_w as f64).min(win_h as f64 / stream_h as f64);
    let vp_w = ((stream_w as f64 * scale).round() as u32).clamp(1, win_w);
    let vp_h = ((stream_h as f64 * scale).round() as u32).clamp(1, win_h);
    let vp_x = ((win_w - vp_w) / 2) as i32;
    let vp_y = ((win_h - vp_h) / 2) as i32;
    (vp_x, vp_y, vp_w, vp_h)
}

/// Maps window mouse coordinates `(mx, my)` into normalized `[0.0, 1.0]` stream
/// coordinates relative to the letterboxed viewport, returning `None` inside bars.
pub(crate) fn window_pos_to_normalized(
    mx: i32,
    my: i32,
    vp: (i32, i32, u32, u32),
) -> Option<(f32, f32)> {
    let (vx, vy, vw, vh) = vp;
    if vw == 0 || vh == 0 {
        return None;
    }
    if mx < vx || my < vy || mx >= vx + vw as i32 || my >= vy + vh as i32 {
        return None;
    }
    let nx = ((mx - vx) as f32 / vw as f32).clamp(0.0, 1.0);
    let ny = ((my - vy) as f32 / vh as f32).clamp(0.0, 1.0);
    Some((nx, ny))
}

/// Rate-limits absolute mouse motion events while preserving latest coordinates
/// so rapid movement bursts do not saturate the QUIC control stream.
#[derive(Debug)]
pub(crate) struct MouseCoalescer {
    min_interval: Duration,
    last_sent: Option<Instant>,
    pending: Option<(f32, f32)>,
}

impl MouseCoalescer {
    pub(crate) fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_sent: None,
            pending: None,
        }
    }

    pub(crate) fn push_move(&mut self, x: f32, y: f32, now: Instant) -> Option<InputEvent> {
        let ready = self
            .last_sent
            .is_none_or(|t| now.duration_since(t) >= self.min_interval);
        if ready {
            self.pending = None;
            self.last_sent = Some(now);
            Some(InputEvent::MouseMoveAbs { x, y })
        } else {
            self.pending = Some((x, y));
            None
        }
    }

    fn take_pending(&mut self, now: Instant) -> Option<(f32, f32)> {
        let position = self.pending.take()?;
        self.last_sent = Some(now);
        Some(position)
    }

    pub(crate) fn flush_pending(&mut self, now: Instant) -> Option<InputEvent> {
        self.take_pending(now)
            .map(|(x, y)| InputEvent::MouseMoveAbs { x, y })
    }

    pub(super) fn emit_release_all(
        &mut self,
        ctrl: &ControlTxSlot,
        tracker: &mut InputStateTracker,
    ) {
        self.pending = None;
        tracker.apply(&InputEvent::ReleaseAll);
        enqueue_control(ctrl, QueuedControl::ReleaseAll);
    }

    pub(super) fn emit_pointer_action(
        &mut self,
        ctrl: &ControlTxSlot,
        tracker: &mut InputStateTracker,
        now: Instant,
        position: Option<(f32, f32)>,
        action: PointerAction,
    ) {
        let pending = self.take_pending(now);
        let position = match action {
            PointerAction::Wheel { .. } => position.or(pending),
            PointerAction::Button { .. } => position,
        };
        let pending_drag =
            pending.filter(|p| tracker.has_pressed_buttons() && Some(*p) != position);
        tracker.apply(&action.into());
        enqueue_control(
            ctrl,
            QueuedControl::Action {
                action,
                position,
                pending_drag,
            },
        );
    }

    pub(crate) fn poll_due(&mut self, now: Instant) -> Option<InputEvent> {
        if self.pending.is_some()
            && self
                .last_sent
                .is_none_or(|t| now.duration_since(t) >= self.min_interval)
        {
            self.flush_pending(now)
        } else {
            None
        }
    }

    pub(crate) fn next_due_in(&self, now: Instant) -> Option<Duration> {
        self.pending?;
        match self.last_sent {
            Some(last) => Some(self.min_interval.saturating_sub(now.duration_since(last))),
            None => Some(Duration::ZERO),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_proto::{ChromaFormat, DatagramMsg, PointerMove, VideoCodec};
    use localdesk_transport::QuicClient;

    #[tokio::test]
    async fn writer_keeps_the_last_motion_before_each_control_barrier() {
        struct Sink(mpsc::UnboundedSender<QueuedControl>);
        impl ControlSink for Sink {
            async fn write(&mut self, item: QueuedControl) -> anyhow::Result<Echo> {
                self.0.send(item)?;
                Ok(Echo::Clear)
            }
            fn echo(&mut self) {
                panic!("unexpected echo");
            }
        }

        let (tx, rx) = ControlTx::channel();
        let (out, mut received) = mpsc::unbounded_channel();
        let key = ControlMsg::Input(InputEvent::Key {
            scancode: 4,
            pressed: true,
        });
        for i in 0..32 {
            tx.send_motion(i as f32 / 32.0, 0.5).unwrap();
        }
        tx.send(key.clone()).unwrap();
        tx.send_motion(0.1, 0.2).unwrap();
        tx.send_motion(0.2, 0.3).unwrap();
        for x in [0.6, 0.7] {
            tx.0.send(QueuedControl::Motion {
                x,
                y: 0.5,
                drag: true,
            })
            .unwrap();
        }
        tx.0.send(QueuedControl::ReleaseAll).unwrap();
        tx.send_motion(0.4, 0.6).unwrap();
        drop(tx);
        write_controls(Sink(out), rx, Arc::default(), Arc::default()).await;
        for item in [
            QueuedControl::Motion {
                x: 31.0 / 32.0,
                y: 0.5,
                drag: false,
            },
            QueuedControl::Single(key),
            QueuedControl::Motion {
                x: 0.2,
                y: 0.3,
                drag: false,
            },
            QueuedControl::Motion {
                x: 0.6,
                y: 0.5,
                drag: true,
            },
            QueuedControl::Motion {
                x: 0.7,
                y: 0.5,
                drag: true,
            },
            QueuedControl::ReleaseAll,
            QueuedControl::Motion {
                x: 0.4,
                y: 0.6,
                drag: false,
            },
        ] {
            assert_eq!(received.try_recv().unwrap(), item);
        }
        assert!(received.try_recv().is_err());
    }

    #[tokio::test]
    async fn settle_deadline_cannot_cancel_a_partial_control_write() {
        use localdesk_proto::{encode_framed, MAX_CONTROL_MSG_LEN};
        use tokio::sync::oneshot;

        enum Event {
            Bytes(Vec<u8>),
            Echo,
        }
        struct BlockedSink {
            events: mpsc::UnboundedSender<Event>,
            resume: Option<oneshot::Receiver<()>>,
        }
        impl ControlSink for BlockedSink {
            async fn write(&mut self, item: QueuedControl) -> anyhow::Result<Echo> {
                match item {
                    QueuedControl::Motion { .. } => Ok(Echo::Arm),
                    QueuedControl::Single(msg) => {
                        let bytes = encode_framed(&msg, MAX_CONTROL_MSG_LEN)?;
                        self.events.send(Event::Bytes(bytes[..2].to_vec())).unwrap();
                        self.resume.take().unwrap().await?;
                        self.events.send(Event::Bytes(bytes[2..].to_vec())).unwrap();
                        Ok(Echo::Preserve)
                    }
                    _ => panic!("unexpected command"),
                }
            }
            fn echo(&mut self) {
                self.events.send(Event::Echo).unwrap();
            }
        }

        let (tx, rx) = ControlTx::channel();
        let (events, mut output) = mpsc::unbounded_channel();
        let (resume, blocked) = oneshot::channel();
        let sink = BlockedSink {
            events,
            resume: Some(blocked),
        };
        let msg = ControlMsg::Ping { client_us: 42 };
        let expected = encode_framed(&msg, MAX_CONTROL_MSG_LEN).unwrap();
        tx.send_motion(0.2, 0.3).unwrap();
        tx.send(msg).unwrap();
        let writer = tokio::spawn(write_controls(sink, rx, Arc::default(), Arc::default()));
        tokio::time::timeout(Duration::from_secs(2), async {
            let Some(Event::Bytes(mut sent)) = output.recv().await else {
                panic!("missing prefix")
            };
            assert_eq!(sent, expected[..2]);
            tokio::time::sleep(crate::deadline::SETTLE_ECHO_DELAY).await;
            assert!(matches!(
                output.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            resume.send(()).expect("partial write was cancelled");
            let Some(Event::Bytes(tail)) = output.recv().await else {
                panic!("echo overtook tail")
            };
            sent.extend(tail);
            assert_eq!(sent, expected);
            assert!(matches!(output.recv().await, Some(Event::Echo)));
            drop(tx);
            writer.await.unwrap();
            assert!(output.recv().await.is_none());
        })
        .await
        .expect("single writer stalled");
    }

    #[test]
    fn pointer_action_queues_one_item_and_releases_outside_the_viewport() {
        let (tx, mut rx) = ControlTx::channel();
        let ctrl = Arc::new(Mutex::new(Some(tx.clone())));
        let mut tracker = InputStateTracker::new();
        let mut mouse = MouseCoalescer::new(MOUSE_COALESCE_INTERVAL);
        let now = Instant::now();
        let button = |pressed| PointerAction::Button {
            button: MouseButton::Left,
            pressed,
        };
        assert!(mouse.push_move(0.0, 0.0, now).is_some());
        assert!(mouse.push_move(0.1, 0.2, now).is_none());
        mouse.emit_pointer_action(
            &ctrl,
            &mut tracker,
            now,
            Some((0.75, 0.5)),
            button(true),
        );
        tx.send_motion(0.2, 0.3).unwrap();
        assert_eq!(tracker.active_count(), 1);
        assert_eq!(mouse.next_due_in(now), None);
        assert_eq!(
            rx.try_recv().unwrap(),
            QueuedControl::Action {
                position: Some((0.75, 0.5)),
                action: button(true),
                pending_drag: None,
            }
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            QueuedControl::Motion {
                x: 0.2,
                y: 0.3,
                drag: false
            }
        );

        assert!(mouse.push_move(0.45, 0.65, now).is_none());
        mouse.emit_pointer_action(&ctrl, &mut tracker, now, None, button(false));
        assert_eq!(tracker.active_count(), 0);
        assert_eq!(mouse.poll_due(now + MOUSE_COALESCE_INTERVAL), None);
        assert_eq!(
            rx.try_recv().unwrap(),
            QueuedControl::Action {
                position: None,
                action: button(false),
                pending_drag: Some((0.45, 0.65)),
            }
        );
        assert!(rx.is_empty());
    }

    #[test]
    fn wheel_prefers_event_position_and_falls_back_to_pending_motion() {
        let (tx, mut rx) = ControlTx::channel();
        let ctrl = Arc::new(Mutex::new(Some(tx)));
        let mut tracker = InputStateTracker::new();
        let mut mouse = MouseCoalescer::new(MOUSE_COALESCE_INTERVAL);
        let now = Instant::now();
        let wheel = PointerAction::Wheel { dx: 0, dy: 1 };
        let event_pos = (0.75, 0.5);
        let pending_pos = (0.25, 0.5);
        assert!(mouse.push_move(0.0, 0.0, now).is_some());
        for (position, (x, y)) in [(Some(event_pos), event_pos), (None, pending_pos)] {
            assert!(mouse.push_move(pending_pos.0, pending_pos.1, now).is_none());
            mouse.emit_pointer_action(&ctrl, &mut tracker, now, position, wheel);
            assert_eq!(
                rx.try_recv().unwrap(),
                QueuedControl::Action {
                    position: Some((x, y)),
                    action: wheel,
                    pending_drag: None,
                }
            );
            assert!(rx.is_empty());
            assert_eq!(mouse.poll_due(now + MOUSE_COALESCE_INTERVAL), None);
        }
    }

    #[test]
    fn only_a_distinct_move_while_dragging_precedes_an_action() {
        let (tx, mut rx) = ControlTx::channel();
        let ctrl = Arc::new(Mutex::new(Some(tx)));
        let mut tracker = InputStateTracker::new();
        let mut mouse = MouseCoalescer::new(MOUSE_COALESCE_INTERVAL);
        let now = Instant::now();
        let button = |button, pressed| PointerAction::Button { button, pressed };
        let wheel = PointerAction::Wheel { dx: 0, dy: 1 };
        let target = Some((0.75, 0.5));
        let sample = Some((0.625, 0.5));
        tracker.apply(&InputEvent::Key {
            scancode: 4,
            pressed: true,
        });
        assert!(mouse.push_move(0.25, 0.5, now).is_some());
        for (action, position, pending_drag) in [
            (button(MouseButton::Left, true), target, None),
            (button(MouseButton::Right, true), target, sample),
            (button(MouseButton::Left, false), sample, None),
            (wheel, target, sample),
            (button(MouseButton::Right, false), None, sample),
            (wheel, target, None),
        ] {
            assert!(mouse.push_move(0.625, 0.5, now).is_none());
            mouse.emit_pointer_action(&ctrl, &mut tracker, now, position, action);
            assert_eq!(
                rx.try_recv().unwrap(),
                QueuedControl::Action {
                    action,
                    position,
                    pending_drag,
                }
            );
            assert!(rx.is_empty());
            assert_eq!(mouse.next_due_in(now), None);
        }
        assert!(!tracker.has_pressed_buttons());
    }

    #[test]
    fn release_all_clears_pending_motion_and_queues_a_barrier() {
        let (tx, mut rx) = ControlTx::channel();
        let ctrl = Arc::new(Mutex::new(Some(tx)));
        let mut tracker = InputStateTracker::new();
        let mut mouse = MouseCoalescer::new(MOUSE_COALESCE_INTERVAL);
        let now = Instant::now();
        assert!(mouse.push_move(0.1, 0.1, now).is_some());
        assert!(mouse.push_move(0.2, 0.2, now).is_none());
        tracker.apply(&InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        });
        mouse.emit_release_all(&ctrl, &mut tracker);
        assert_eq!(tracker.active_count(), 0);
        assert_eq!(rx.try_recv().unwrap(), QueuedControl::ReleaseAll);
        assert_eq!(mouse.poll_due(now + MOUSE_COALESCE_INTERVAL), None);
    }

    #[test]
    fn letterbox_viewport_centers_and_rejects_black_bars() {
        let vp = compute_viewport_rect(1000, 1000, 1920, 1080);
        assert_eq!(vp, (0, 218, 1000, 563));

        assert_eq!(window_pos_to_normalized(500, 100, vp), None);
        assert_eq!(window_pos_to_normalized(500, 900, vp), None);

        let tl = window_pos_to_normalized(0, 218, vp).unwrap();
        assert!((tl.0 - 0.0).abs() < 1e-4);
        assert!((tl.1 - 0.0).abs() < 1e-4);

        let mid = window_pos_to_normalized(500, 218 + 281, vp).unwrap();
        assert!((mid.0 - 0.5).abs() < 0.01);
        assert!((mid.1 - 0.5).abs() < 0.01);
    }

    #[test]
    fn mouse_coalescer_caps_rate_and_flushes_latest_on_click() {
        let mut coalescer = MouseCoalescer::new(Duration::from_millis(8));
        let t0 = Instant::now();

        assert_eq!(
            coalescer.push_move(0.1, 0.1, t0),
            Some(InputEvent::MouseMoveAbs { x: 0.1, y: 0.1 })
        );
        assert_eq!(coalescer.push_move(0.2, 0.2, t0 + Duration::from_millis(2)), None);
        assert_eq!(coalescer.push_move(0.3, 0.4, t0 + Duration::from_millis(5)), None);
        assert_eq!(coalescer.poll_due(t0 + Duration::from_millis(6)), None);

        assert_eq!(
            coalescer.flush_pending(t0 + Duration::from_millis(6)),
            Some(InputEvent::MouseMoveAbs { x: 0.3, y: 0.4 })
        );
        assert_eq!(coalescer.flush_pending(t0 + Duration::from_millis(6)), None);

        assert_eq!(coalescer.push_move(0.8, 0.9, t0 + Duration::from_millis(9)), None);
        assert_eq!(
            coalescer.poll_due(t0 + Duration::from_millis(15)),
            Some(InputEvent::MouseMoveAbs { x: 0.8, y: 0.9 })
        );
    }

    async fn loopback_writer() -> (
        ControlTx,
        tokio::task::JoinHandle<()>,
        localdesk_transport::HostSession,
    ) {
        use localdesk_transport::{HostIdentity, HostInfo, QuicHost};

        let identity = HostIdentity::generate()
            .unwrap()
            .with_token("135790".to_string());
        let host_info = HostInfo {
            host_name: "dgram-cancel-host".to_string(),
            width: 1280,
            height: 720,
            codec: VideoCodec::H264,
            encoder_name: "libx264".to_string(),
            chroma: ChromaFormat::Yuv420,
        };
        let quic_host = QuicHost::bind("127.0.0.1:0".parse().unwrap(), identity.clone(), host_info)
            .expect("bind QuicHost");
        let addr = quic_host.local_addr().unwrap();

        let accept_task = tokio::spawn(async move { quic_host.accept().await.unwrap() });
        let (client, _) =
            QuicClient::connect(addr, &identity.fingerprint_sha256, "135790", "cancel-test")
                .await
                .unwrap();
        let host_sess = accept_task.await.unwrap();
        let (tx, rx) = ControlTx::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let loop_handle = tokio::spawn(run_control_writer(
            client.control_tx,
            rx,
            Arc::clone(&stop),
            Arc::default(),
        ));
        (tx, loop_handle, host_sess)
    }

    #[tokio::test]
    async fn pending_drag_ends_at_the_last_sample_before_the_release_target() {
        let (tx, writer, mut host) = loopback_writer().await;
        let datagrams = host.datagram_receiver().unwrap();
        let ctrl = Arc::new(Mutex::new(Some(tx)));
        let mut tracker = InputStateTracker::new();
        let button = |pressed| PointerAction::Button {
            button: MouseButton::Left,
            pressed,
        };
        for (i, target) in [Some((0.75, 0.5)), None].into_iter().enumerate() {
            let mut mouse = MouseCoalescer::new(MOUSE_COALESCE_INTERVAL);
            let now = Instant::now();
            let start = Some((0.25, 0.5));
            mouse.emit_pointer_action(&ctrl, &mut tracker, now, start, button(true));
            assert!(mouse.push_move(0.375, 0.5, now).is_some());
            emit_ephemeral_mouse_move(&ctrl, &tracker, 0.375, 0.5);
            assert!(mouse.push_move(0.5, 0.5, now).is_none());
            assert!(mouse.push_move(0.625, 0.5, now).is_none());
            mouse.emit_pointer_action(&ctrl, &mut tracker, now, target, button(false));
            assert!(mouse.poll_due(now + MOUSE_COALESCE_INTERVAL).is_none());
            let epoch = 2 * i as u32 + 1;
            let last = PointerMove {
                epoch,
                seq: 1,
                x: 0.625,
                y: 0.5,
            };
            for (epoch, position, pressed, previous) in [
                (epoch, start, true, None),
                (epoch + 1, target, false, Some(last)),
            ] {
                let msg =
                    tokio::time::timeout(Duration::from_secs(2), host.control_rx.recv_control())
                        .await
                        .unwrap()
                        .unwrap();
                assert_eq!(
                    msg,
                    ControlMsg::Pointer {
                        epoch,
                        command: PointerCommand::Action {
                            position,
                            action: button(pressed),
                        },
                        previous,
                    }
                );
            }
            let sent = tokio::time::timeout(Duration::from_secs(2), datagrams.recv_datagram())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                sent,
                DatagramMsg::MouseMoveAbs(PointerMove {
                    seq: 0,
                    x: 0.375,
                    ..last
                })
            );
        }
        let extra =
            tokio::time::timeout(Duration::from_millis(45), datagrams.recv_datagram()).await;
        assert!(extra.is_err(), "extra motion or settle echo: {extra:?}");
        drop(ctrl);
        writer.await.unwrap();
        host.close("done");
    }

    #[tokio::test]
    async fn datagram_cancel_settle_suppresses_18ms_echo_retransmit() {
        let (tx, loop_handle, mut host_sess) = loopback_writer().await;
        let h_rx = host_sess.datagram_receiver().expect("v3 datagram receiver");
        let ctrl = Arc::new(Mutex::new(Some(tx)));
        let mut tracker = InputStateTracker::new();
        let mut mouse = MouseCoalescer::new(MOUSE_COALESCE_INTERVAL);

        let recv = || tokio::time::timeout(Duration::from_secs(2), h_rx.recv_datagram());
        emit_ephemeral_mouse_move(&ctrl, &tracker, 0.20, 0.30);
        let first = recv().await.unwrap().unwrap();
        assert_eq!(
            first,
            DatagramMsg::MouseMoveAbs(PointerMove {
                epoch: 0,
                seq: 0,
                x: 0.20,
                y: 0.30,
            })
        );
        assert_eq!(recv().await.unwrap().unwrap(), first);

        for (i, command) in [
            PointerCommand::Action {
                position: Some((0.75, 0.5)),
                action: PointerAction::Button {
                    button: MouseButton::Left,
                    pressed: true,
                },
            },
            PointerCommand::Action {
                position: None,
                action: PointerAction::Button {
                    button: MouseButton::Left,
                    pressed: false,
                },
            },
            PointerCommand::Action {
                position: Some((0.25, 0.5)),
                action: PointerAction::Wheel { dx: -1, dy: 3 },
            },
            PointerCommand::ReleaseAll,
        ]
        .into_iter()
        .enumerate()
        {
            emit_ephemeral_mouse_move(&ctrl, &tracker, 0.80, 0.90);
            match command {
                PointerCommand::Action { position, action } => {
                    mouse.emit_pointer_action(
                        &ctrl,
                        &mut tracker,
                        Instant::now(),
                        position,
                        action,
                    );
                }
                PointerCommand::ReleaseAll => mouse.emit_release_all(&ctrl, &mut tracker),
                PointerCommand::Move { .. } => panic!("expected a pointer action or release"),
            }
            let movement = PointerMove {
                epoch: i as u32,
                seq: u32::from(i == 0),
                x: 0.80,
                y: 0.90,
            };
            assert_eq!(
                recv().await.unwrap().unwrap(),
                DatagramMsg::MouseMoveAbs(movement)
            );
            let msg =
                tokio::time::timeout(Duration::from_secs(2), host_sess.control_rx.recv_control())
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(
                msg,
                ControlMsg::Pointer {
                    epoch: i as u32 + 1,
                    command,
                    previous: matches!(command, PointerCommand::Action { .. }).then_some(movement),
                }
            );
            let extra = tokio::time::timeout(Duration::from_millis(45), h_rx.recv_datagram()).await;
            assert!(
                extra.is_err(),
                "unexpected settle echo after {command:?}: {extra:?}"
            );
        }

        drop(ctrl);
        loop_handle.await.unwrap();
        host_sess.close("done");
    }
}
