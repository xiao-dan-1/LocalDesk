use super::state::SessionState;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(test)]
use localdesk_proto::MouseButton;
use localdesk_proto::{ControlMsg, InputEvent, InputStateTracker, PointerAction, PointerCommand};
use tokio::sync::mpsc;

pub const MOUSE_COALESCE_INTERVAL: Duration = Duration::from_millis(4);

#[derive(Clone)]
pub struct ControlTx(mpsc::UnboundedSender<QueuedControl>, Arc<VideoSignals>);

#[derive(Default)]
struct VideoSignals {
    pending: std::sync::Mutex<Pending>,
    ready: tokio::sync::Notify,
}

#[derive(Default)]
struct Pending {
    streaming: Option<bool>,
    // No pending report / unknown frame / greatest known failed capture seq.
    recovery: Option<Option<u64>>,
    paused: bool,
}

pub(super) enum VideoSignal {
    Streaming(bool),
    Recovery(Option<u64>),
}

#[derive(Debug, PartialEq)]
pub enum QueuedControl {
    Single(ControlMsg),
    Repair(crate::receive::Repair),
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
    pub fn enqueue(&self, item: QueuedControl) -> bool {
        self.queue(item).is_ok()
    }

    fn queue(&self, item: QueuedControl) -> Result<(), Box<mpsc::error::SendError<QueuedControl>>> {
        if let QueuedControl::Single(ControlMsg::SetStreaming { paused }) = item {
            let mut state = super::state::lock_unpoison(&self.1.pending);
            self.0.send(item).map_err(Box::new)?;
            state.paused = paused;
            state.streaming = Some(paused);
            state.recovery = None;
            self.1.ready.notify_one();
            return Ok(());
        }
        self.0.send(item).map_err(Box::new)
    }

    pub(super) fn repair(&self, request: crate::receive::Repair) {
        // Serialize with SetStreaming even when it originates in desktop UI.
        let state = super::state::lock_unpoison(&self.1.pending);
        if !state.paused && state.streaming.is_none() {
            let _ = self.0.send(QueuedControl::Repair(request));
        }
    }

    pub(super) fn recover(&self, seq: Option<u64>) -> bool {
        if self.0.is_closed() {
            return false;
        }
        let mut state = super::state::lock_unpoison(&self.1.pending);
        if !state.paused {
            state.recovery = Some(match state.recovery {
                Some(prior) => prior.zip(seq).map(|(a, b)| a.max(b)),
                None => seq,
            });
            self.1.ready.notify_one();
        }
        true
    }

    pub(super) async fn video_signal(&self) -> VideoSignal {
        loop {
            {
                let mut state = super::state::lock_unpoison(&self.1.pending);
                if let Some(paused) = state.streaming.take() {
                    return VideoSignal::Streaming(paused);
                }
                if let Some(seq) = state.recovery.take() {
                    return VideoSignal::Recovery(seq);
                }
            }
            self.1.ready.notified().await;
        }
    }

    pub fn channel() -> (Self, mpsc::UnboundedReceiver<QueuedControl>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self(tx, Arc::default()), rx)
    }

    pub fn send(&self, msg: ControlMsg) -> Result<(), Box<mpsc::error::SendError<QueuedControl>>> {
        self.queue(QueuedControl::Single(msg))
    }

    pub fn send_motion(
        &self,
        x: f32,
        y: f32,
    ) -> Result<(), Box<mpsc::error::SendError<QueuedControl>>> {
        self.0
            .send(QueuedControl::Motion { x, y, drag: false })
            .map_err(Box::new)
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
            QueuedControl::Repair(request) => {
                self.send_control(&request.message()).await?;
                Ok(Echo::Preserve)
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

pub async fn run_control_writer(
    sender: localdesk_transport::ClientControlSender,
    rx: mpsc::UnboundedReceiver<QueuedControl>,
    stop: Arc<AtomicBool>,
    counters: Arc<super::SessionTelemetryCounters>,
) {
    write_controls(sender, rx, stop, counters).await;
}

async fn write_controls(
    mut sender: impl ControlSink,
    mut rx: mpsc::UnboundedReceiver<QueuedControl>,
    stop: Arc<AtomicBool>,
    counters: Arc<super::SessionTelemetryCounters>,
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
        let origin = match &item {
            QueuedControl::Single(ControlMsg::RequestKeyframe { .. }) => Some(&counters.pli_user),
            QueuedControl::Repair(request) if request.consumer => Some(&counters.pli_consumer),
            QueuedControl::Repair(_) => Some(&counters.pli_network),
            _ => None,
        };
        if let Some(source) = origin {
            source.fetch_add(1, Ordering::Relaxed);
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

pub fn emit_key(
    shared: &SessionState,
    tracker: &mut InputStateTracker,
    scancode: u32,
    pressed: bool,
) {
    let event = InputEvent::Key { scancode, pressed };
    tracker.apply(&event);
    shared.send_control_msg(ControlMsg::Input(event));
}

pub fn emit_ephemeral_mouse_move(
    shared: &SessionState,
    tracker: &InputStateTracker,
    x: f32,
    y: f32,
) {
    shared.send_control(QueuedControl::Motion {
        x,
        y,
        drag: tracker.has_pressed_buttons(),
    });
}

/// Maps window mouse coordinates `(mx, my)` into normalized `[0.0, 1.0]` stream
/// coordinates relative to the letterboxed viewport, returning `None` inside bars.
pub fn window_pos_to_normalized(mx: i32, my: i32, vp: (i32, i32, u32, u32)) -> Option<(f32, f32)> {
    let (vx, vy, vw, vh) = vp;
    if vw == 0 || vh == 0 {
        return None;
    }
    let dx = i64::from(mx) - i64::from(vx);
    let dy = i64::from(my) - i64::from(vy);
    if dx < 0 || dy < 0 || dx >= i64::from(vw) || dy >= i64::from(vh) {
        return None;
    }
    let nx = (dx as f32 / vw as f32).clamp(0.0, 1.0);
    let ny = (dy as f32 / vh as f32).clamp(0.0, 1.0);
    Some((nx, ny))
}

/// Rate-limits absolute mouse motion events while preserving latest coordinates
/// so rapid movement bursts do not saturate the QUIC control stream.
#[derive(Debug)]
pub struct MouseCoalescer {
    min_interval: Duration,
    last_sent: Option<Instant>,
    pending: Option<(f32, f32)>,
}

impl MouseCoalescer {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_sent: None,
            pending: None,
        }
    }

    pub fn push_move(&mut self, x: f32, y: f32, now: Instant) -> Option<InputEvent> {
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

    pub fn flush_pending(&mut self, now: Instant) -> Option<InputEvent> {
        self.take_pending(now)
            .map(|(x, y)| InputEvent::MouseMoveAbs { x, y })
    }

    pub fn emit_release_all(&mut self, ctrl: &SessionState, tracker: &mut InputStateTracker) {
        self.pending = None;
        tracker.apply(&InputEvent::ReleaseAll);
        ctrl.send_control(QueuedControl::ReleaseAll);
    }

    pub fn emit_pointer_action(
        &mut self,
        ctrl: &SessionState,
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
        ctrl.send_control(QueuedControl::Action {
            action,
            position,
            pending_drag,
        });
    }

    pub fn poll_due(&mut self, now: Instant) -> Option<InputEvent> {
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

    pub fn next_due_in(&self, now: Instant) -> Option<Duration> {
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

    fn connected(tx: ControlTx) -> SessionState {
        let ui = SessionState::default();
        *ui.session_phase.lock().unwrap() =
            crate::SessionPhase::Connected(crate::state::ConnectedSession {
                ctrl_tx: tx,
                host_locked: false,
                input_block_reason: None,
            });
        ui
    }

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
        let ctrl = connected(tx.clone());
        let mut tracker = InputStateTracker::new();
        let mut mouse = MouseCoalescer::new(MOUSE_COALESCE_INTERVAL);
        let now = Instant::now();
        let button = |pressed| PointerAction::Button {
            button: MouseButton::Left,
            pressed,
        };
        assert!(mouse.push_move(0.0, 0.0, now).is_some());
        assert!(mouse.push_move(0.1, 0.2, now).is_none());
        mouse.emit_pointer_action(&ctrl, &mut tracker, now, Some((0.75, 0.5)), button(true));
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
        let ctrl = connected(tx);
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
        let ctrl = connected(tx);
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
        let ctrl = connected(tx);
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
        let vp = (0, 218, 1000, 563);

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
        assert_eq!(
            coalescer.push_move(0.2, 0.2, t0 + Duration::from_millis(2)),
            None
        );
        assert_eq!(
            coalescer.push_move(0.3, 0.4, t0 + Duration::from_millis(5)),
            None
        );
        assert_eq!(coalescer.poll_due(t0 + Duration::from_millis(6)), None);

        assert_eq!(
            coalescer.flush_pending(t0 + Duration::from_millis(6)),
            Some(InputEvent::MouseMoveAbs { x: 0.3, y: 0.4 })
        );
        assert_eq!(coalescer.flush_pending(t0 + Duration::from_millis(6)), None);

        assert_eq!(
            coalescer.push_move(0.8, 0.9, t0 + Duration::from_millis(9)),
            None
        );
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
            .with_token("135790".to_string())
            .unwrap();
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
        let ctrl = connected(tx);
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
        let ctrl = connected(tx);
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

#[tokio::test]
async fn recovery_signal_is_bounded_and_pause_orders_controls() {
    let (tx, mut rx) = ControlTx::channel();
    for seq in (0..1_000).rev() {
        assert!(tx.recover(Some(seq)));
    }
    assert!(matches!(
        tx.video_signal().await,
        VideoSignal::Recovery(Some(999))
    ));
    assert!(tx.recover(None) && tx.recover(Some(1)));
    assert!(matches!(
        tx.video_signal().await,
        VideoSignal::Recovery(None)
    ));
    tx.send(ControlMsg::SetStreaming { paused: true }).unwrap();
    assert!(tx.recover(Some(4)));
    tx.send(ControlMsg::SetStreaming { paused: false }).unwrap();
    assert!(matches!(
        tx.video_signal().await,
        VideoSignal::Streaming(false)
    ));
    assert!(super::state::lock_unpoison(&tx.1.pending)
        .recovery
        .is_none());
    for expected in [true, false] {
        assert_eq!(
            rx.try_recv().unwrap(),
            QueuedControl::Single(ControlMsg::SetStreaming { paused: expected })
        );
    }
    assert!(rx.is_empty());
}

#[cfg(test)]
#[test]
fn ce_viewport_overflow() {
    assert!(window_pos_to_normalized(i32::MAX, 1, (i32::MAX - 1, 0, 99, 2)).is_some());
}

#[cfg(test)]
#[test]
fn pbt_window_and_mouse() {
    crate::pbt::check(|c| {
        let (x, y) = (c.at(0) as i32, c.at(1) as i32);
        let (w, h) = (c.at(2) as u32, c.at(3) as u32);
        let mx = if c.at(4) & 1 == 0 { x } else { c.at(5) as i32 };
        let my = if c.at(6) & 1 == 0 { y } else { c.at(7) as i32 };
        let inside =
            |p: i32, o: i32, len: u32| u32::try_from(p as i128 - o as i128).is_ok_and(|k| k < len);
        let v = window_pos_to_normalized(mx, my, (x, y, w, h));
        assert_eq!(v.is_some(), inside(mx, x, w) && inside(my, y, h));
        if let Some((a, b)) = v {
            assert!((0.0..=1.0).contains(&a) && (0.0..=1.0).contains(&b));
        }
        let mut m = MouseCoalescer::new(Duration::from_millis(1));
        let t = Instant::now();
        assert!(m.push_move(0., 0., t).is_some());
        for &n in &c.0 {
            assert!(m.push_move(n as f32, 1., t).is_none());
        }
        assert_eq!(
            m.flush_pending(t + Duration::from_millis(2)),
            c.0.last()
                .map(|&v| InputEvent::MouseMoveAbs { x: v as f32, y: 1. })
        );
        assert!(m.flush_pending(t + Duration::from_millis(3)).is_none());
    });
}
