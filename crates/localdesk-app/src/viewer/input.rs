use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use localdesk_proto::{ControlMsg, InputEvent, InputStateTracker, MouseButton};
use sdl2::mouse::MouseButton as SdlMouseButton;
use tokio::sync::mpsc;

pub(super) const MOUSE_COALESCE_INTERVAL: Duration = Duration::from_millis(4);

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum DatagramMouseCmd {
    Move(f32, f32),
    CancelSettle,
}

pub(crate) type ControlTxSlot = Arc<Mutex<Option<ControlTx>>>;
pub(crate) type DatagramTxSlot = Arc<Mutex<Option<mpsc::UnboundedSender<DatagramMouseCmd>>>>;

#[derive(Clone)]
pub(crate) struct ControlTx(mpsc::UnboundedSender<QueuedControl>);

pub(super) enum QueuedControl {
    Single(ControlMsg),
    Pointer { x: f32, y: f32, action: InputEvent },
}

impl QueuedControl {
    pub(super) fn into_messages(self) -> impl Iterator<Item = ControlMsg> {
        let (position, msg) = match self {
            Self::Single(msg) => (None, msg),
            Self::Pointer { x, y, action } => (
                Some(ControlMsg::Input(InputEvent::MouseMoveAbs { x, y })),
                ControlMsg::Input(action),
            ),
        };
        position.into_iter().chain(std::iter::once(msg))
    }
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
}

pub(super) async fn run_viewer_mouse_datagram_loop(
    tx: localdesk_transport::DatagramSender,
    mut rx: mpsc::UnboundedReceiver<DatagramMouseCmd>,
    ctrl_fallback: ControlTx,
    stop: Arc<AtomicBool>,
) {
    const MOUSE_SETTLE_ECHO_DELAY: Duration = Duration::from_millis(18);
    let mut pending_settle: Option<(u32, f32, f32, tokio::time::Instant)> = None;
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let settle_sleep = tokio::time::sleep_until(
            pending_settle
                .map(|(_, _, _, deadline)| deadline)
                .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(3600)),
        );
        tokio::pin!(settle_sleep);

        tokio::select! {
            maybe_cmd = rx.recv() => {
                let Some(cmd) = maybe_cmd else { break; };
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                match cmd {
                    DatagramMouseCmd::Move(x, y) => {
                        match tx.send_mouse_move(x, y) {
                            Ok(seq) => {
                                pending_settle = Some((
                                    seq,
                                    x,
                                    y,
                                    tokio::time::Instant::now() + MOUSE_SETTLE_ECHO_DELAY,
                                ));
                            }
                            Err(_) => {
                                pending_settle = None;
                                let _ = ctrl_fallback
                                    .send(ControlMsg::Input(InputEvent::MouseMoveAbs { x, y }));
                            }
                        }
                    }
                    DatagramMouseCmd::CancelSettle => pending_settle = None,
                }
            }
            _ = &mut settle_sleep, if pending_settle.is_some() => {
                if let Some((seq, x, y, _)) = pending_settle.take() {
                    let _ = tx.resend_mouse_move(seq, x, y);
                }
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

pub(super) fn emit_input(ctrl_slot: &ControlTxSlot, tracker: &mut InputStateTracker, event: InputEvent) {
    tracker.apply(&event);
    send_control_msg(ctrl_slot, ControlMsg::Input(event));
}

pub(super) fn emit_ephemeral_mouse_move(
    ctrl_slot: &ControlTxSlot,
    dgram_slot: &DatagramTxSlot,
    tracker: &mut InputStateTracker,
    x: f32,
    y: f32,
) {
    let ev = InputEvent::MouseMoveAbs { x, y };
    tracker.apply(&ev);
    if let Ok(guard) = dgram_slot.lock() {
        if let Some(ref tx) = *guard {
            if tx.send(DatagramMouseCmd::Move(x, y)).is_ok() {
                return;
            }
        }
    }
    send_control_msg(ctrl_slot, ControlMsg::Input(ev));
}

fn cancel_dgram_mouse_settle(dgram_slot: &DatagramTxSlot) {
    if let Ok(guard) = dgram_slot.lock() {
        if let Some(ref tx) = *guard {
            let _ = tx.send(DatagramMouseCmd::CancelSettle);
        }
    }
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
        dgram: &DatagramTxSlot,
        tracker: &mut InputStateTracker,
    ) {
        self.pending = None;
        cancel_dgram_mouse_settle(dgram);
        emit_input(ctrl, tracker, InputEvent::ReleaseAll);
    }

    pub(super) fn emit_pointer_action(
        &mut self,
        ctrl: &ControlTxSlot,
        dgram: &DatagramTxSlot,
        tracker: &mut InputStateTracker,
        now: Instant,
        position: Option<(f32, f32)>,
        action: InputEvent,
    ) {
        cancel_dgram_mouse_settle(dgram);
        tracker.apply(&action);
        let pending = self.take_pending(now);
        let position = match action {
            InputEvent::MouseWheel { .. } => position.or(pending),
            _ => position,
        };
        let item = match position {
            Some((x, y)) => QueuedControl::Pointer { x, y, action },
            None => QueuedControl::Single(ControlMsg::Input(action)),
        };
        enqueue_control(ctrl, item);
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
        if self.pending.is_none() {
            return None;
        }
        match self.last_sent {
            Some(last) => Some(self.min_interval.saturating_sub(now.duration_since(last))),
            None => Some(Duration::ZERO),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_proto::{ChromaFormat, DatagramMsg, VideoCodec};
    use localdesk_transport::QuicClient;

    #[test]
    fn pointer_action_queues_one_item_and_releases_outside_the_viewport() {
        let (tx, mut rx) = ControlTx::channel();
        let ctrl = Arc::new(Mutex::new(Some(tx.clone())));
        let (moves, mut commands) = mpsc::unbounded_channel();
        let dgram = Arc::new(Mutex::new(Some(moves)));
        let mut tracker = InputStateTracker::new();
        let mut mouse = MouseCoalescer::new(MOUSE_COALESCE_INTERVAL);
        let now = Instant::now();
        let button = |pressed| InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed,
        };
        assert!(mouse.push_move(0.0, 0.0, now).is_some());
        assert!(mouse.push_move(0.1, 0.2, now).is_none());
        mouse.emit_pointer_action(
            &ctrl,
            &dgram,
            &mut tracker,
            now,
            Some((0.75, 0.5)),
            button(true),
        );
        let fallback = ControlMsg::Input(InputEvent::MouseMoveAbs { x: 0.2, y: 0.3 });
        tx.send(fallback.clone()).unwrap();
        assert_eq!(commands.try_recv().unwrap(), DatagramMouseCmd::CancelSettle);
        assert_eq!(tracker.active_count(), 1);
        assert_eq!(mouse.next_due_in(now), None);
        assert_eq!(
            rx.try_recv().unwrap().into_messages().collect::<Vec<_>>(),
            [
                ControlMsg::Input(InputEvent::MouseMoveAbs { x: 0.75, y: 0.5 }),
                ControlMsg::Input(button(true)),
            ]
        );
        assert_eq!(
            rx.try_recv().unwrap().into_messages().collect::<Vec<_>>(),
            [fallback]
        );

        assert!(mouse.push_move(0.2, 0.3, now).is_none());
        mouse.emit_pointer_action(&ctrl, &dgram, &mut tracker, now, None, button(false));
        assert_eq!(commands.try_recv().unwrap(), DatagramMouseCmd::CancelSettle);
        assert_eq!(tracker.active_count(), 0);
        assert_eq!(mouse.poll_due(now + MOUSE_COALESCE_INTERVAL), None);
        assert_eq!(
            rx.try_recv().unwrap().into_messages().collect::<Vec<_>>(),
            [ControlMsg::Input(button(false))]
        );
        assert!(rx.is_empty());
    }

    #[test]
    fn wheel_prefers_event_position_and_falls_back_to_pending_motion() {
        let (tx, mut rx) = ControlTx::channel();
        let ctrl = Arc::new(Mutex::new(Some(tx)));
        let dgram = Arc::new(Mutex::new(None));
        let mut tracker = InputStateTracker::new();
        let mut mouse = MouseCoalescer::new(MOUSE_COALESCE_INTERVAL);
        let now = Instant::now();
        let wheel = InputEvent::MouseWheel { dx: 0, dy: 1 };
        let event_pos = (0.75, 0.5);
        let pending_pos = (0.25, 0.5);
        assert!(mouse.push_move(0.0, 0.0, now).is_some());
        for (position, (x, y)) in [(Some(event_pos), event_pos), (None, pending_pos)] {
            assert!(mouse.push_move(pending_pos.0, pending_pos.1, now).is_none());
            mouse.emit_pointer_action(&ctrl, &dgram, &mut tracker, now, position, wheel.clone());
            assert_eq!(
                rx.try_recv().unwrap().into_messages().collect::<Vec<_>>(),
                [
                    ControlMsg::Input(InputEvent::MouseMoveAbs { x, y }),
                    ControlMsg::Input(wheel.clone()),
                ]
            );
            assert!(rx.is_empty());
            assert_eq!(mouse.poll_due(now + MOUSE_COALESCE_INTERVAL), None);
        }
    }

    #[test]
    fn release_all_clears_both_pending_moves() {
        let (tx, mut rx) = ControlTx::channel();
        let ctrl = Arc::new(Mutex::new(Some(tx)));
        let (moves, mut commands) = mpsc::unbounded_channel();
        let dgram = Arc::new(Mutex::new(Some(moves)));
        let mut tracker = InputStateTracker::new();
        let mut mouse = MouseCoalescer::new(MOUSE_COALESCE_INTERVAL);
        let now = Instant::now();
        assert!(mouse.push_move(0.1, 0.1, now).is_some());
        assert!(mouse.push_move(0.2, 0.2, now).is_none());
        tracker.apply(&InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        });
        mouse.emit_release_all(&ctrl, &dgram, &mut tracker);
        assert_eq!(tracker.active_count(), 0);
        assert_eq!(commands.try_recv().unwrap(), DatagramMouseCmd::CancelSettle);
        assert_eq!(
            rx.try_recv().unwrap().into_messages().collect::<Vec<_>>(),
            [ControlMsg::Input(InputEvent::ReleaseAll)]
        );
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

    #[tokio::test]
    async fn datagram_cancel_settle_suppresses_18ms_echo_retransmit() {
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

        let dgram_sender = client.datagram_sender().expect("v2 datagram sender");
        let h_rx = host_sess
            .datagram_receiver()
            .expect("v2 datagram receiver");
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<DatagramMouseCmd>();
        let (ctrl_tx, _ctrl_rx) = ControlTx::channel();
        let stop = Arc::new(AtomicBool::new(false));

        let loop_handle = tokio::spawn(run_viewer_mouse_datagram_loop(
            dgram_sender,
            cmd_rx,
            ctrl_tx,
            Arc::clone(&stop),
        ));

        // 1. Uncancelled move emits initial datagram + 18ms settle echo with matching seq.
        cmd_tx.send(DatagramMouseCmd::Move(0.20, 0.30)).unwrap();
        let first = tokio::time::timeout(Duration::from_millis(200), h_rx.recv_datagram())
            .await
            .expect("first datagram")
            .unwrap();
        let echo = tokio::time::timeout(Duration::from_millis(200), h_rx.recv_datagram())
            .await
            .expect("settle echo datagram")
            .unwrap();
        assert_eq!(first, echo);
        assert!(matches!(
            first,
            DatagramMsg::MouseMoveAbs { x, y, .. } if (x - 0.20).abs() < 1e-6 && (y - 0.30).abs() < 1e-6
        ));

        // 2. Move followed immediately by CancelSettle sends only initial datagram and skips echo.
        cmd_tx.send(DatagramMouseCmd::Move(0.80, 0.90)).unwrap();
        cmd_tx.send(DatagramMouseCmd::CancelSettle).unwrap();
        let second = tokio::time::timeout(Duration::from_millis(200), h_rx.recv_datagram())
            .await
            .expect("second datagram")
            .unwrap();
        assert!(matches!(
            second,
            DatagramMsg::MouseMoveAbs { x, y, .. } if (x - 0.80).abs() < 1e-6 && (y - 0.90).abs() < 1e-6
        ));
        let unexpected =
            tokio::time::timeout(Duration::from_millis(45), h_rx.recv_datagram()).await;
        assert!(
            unexpected.is_err(),
            "CancelSettle must suppress 18ms settle retransmit, got {unexpected:?}"
        );

        stop.store(true, Ordering::Release);
        drop(cmd_tx);
        let _ = loop_handle.await;
        client.close("done");
    }
}
