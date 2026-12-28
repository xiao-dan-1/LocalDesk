use crate::{
    input::{run_control_writer, ControlTx, QueuedControl},
    is_non_retryable_connect_error,
    reads::InFlightVideoReads,
    reorder::{VideoReorderBuffer, VIDEO_STALL_TIMEOUT},
    state::{lock_unpoison, ConnectedSession, RemoteCursorState, SessionState},
    ReconnectPolicy, SessionPhase, SessionPhaseSnapshot, SessionStatsSnapshot,
    SessionTelemetryCounters,
};
use anyhow::{bail, Result};
use localdesk_core::{CursorBitmap, EncodedPacket};
use localdesk_proto::{
    unix_now_us, ChromaFormat, ControlMsg, DatagramMsg, DatagramSeqGuard, InputEvent,
    MonitorInfoMsg, NegotiatedVideo, PointerAction, VideoCodec, MAX_CURSOR_DIM,
    MAX_CURSOR_IMAGE_BYTES,
};
use localdesk_transport::{
    pli::PliRequest, ClientSession, DisconnectKind, SessionHandle, CLOSE_CODE_NORMAL,
};
use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
#[derive(Clone)]
pub struct WelcomeInfo {
    pub host_name: String,
    pub stream_w: u32,
    pub stream_h: u32,
    pub host_codec: VideoCodec,
    pub raw_encoder_name: String,
    pub stream_chroma: ChromaFormat,
    pub video: NegotiatedVideo,
    pub encoder_label: String,
}

pub fn parse_welcome_info(welcome: ControlMsg, fallback_label: &str) -> Result<WelcomeInfo> {
    let (host_name, stream_w, stream_h, video, encoder_name) = match welcome {
        ControlMsg::WelcomeV5 {
            host_name,
            width,
            height,
            video,
            encoder_name,
            ..
        } => (host_name, width, height, video, encoder_name),
        ControlMsg::Welcome {
            host_name,
            width,
            height,
            codec,
            chroma,
            encoder_name,
        } => (
            host_name,
            width,
            height,
            NegotiatedVideo::Stream {
                codec,
                chroma,
                intra_refresh: false,
            },
            encoder_name,
        ),
        _ => bail!("unexpected welcome message"),
    };
    // Legacy desktop labels are used only by video consumers.
    let (host_codec, stream_chroma) = match video {
        NegotiatedVideo::Stream { codec, chroma, .. } => (codec, chroma),
        NegotiatedVideo::Disabled => (VideoCodec::H264, ChromaFormat::Yuv420),
    };
    let tag = match stream_chroma {
        ChromaFormat::Yuv420 => "4:2:0",
        ChromaFormat::Yuv444 => "4:4:4",
    };
    let (raw_encoder_name, encoder_label) =
        if encoder_name.is_empty() || video == NegotiatedVideo::Disabled {
            (fallback_label.to_owned(), fallback_label.to_owned())
        } else {
            let label = format!("{encoder_name} {tag}");
            (encoder_name, label)
        };
    Ok(WelcomeInfo {
        video,
        host_name,
        stream_w,
        stream_h,
        host_codec,
        stream_chroma,
        raw_encoder_name,
        encoder_label,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorEvent {
    Connected(u64),
    Reconnecting(u32),
    Stopped(DisconnectKind),
}

pub enum PacketConsumeOutcome {
    Consumed,
    Stop,
    RequestKeyframe,
}

pub trait VideoPacketSink: Send + 'static {
    fn on_stream_reset(&mut self, _generation: u64, _info: &WelcomeInfo) {}
    fn on_packet(
        &mut self,
        generation: u64,
        packet: EncodedPacket,
    ) -> impl Future<Output = PacketConsumeOutcome> + Send;
    fn on_session_end(&mut self, _generation: u64) {}
}

struct PacketStream<V: VideoPacketSink>(V, u64);
impl<V: VideoPacketSink> Drop for PacketStream<V> {
    fn drop(&mut self) {
        self.0.on_session_end(self.1);
    }
}

pub enum SessionEvent {
    Wake,
    Ended(DisconnectKind),
    HostStatus {
        locked: bool,
        can_unlock: bool,
    },
    Monitors {
        monitors: Vec<MonitorInfoMsg>,
        active_index: u32,
    },
    ClipboardText,
    Pong(u64),
}

pub trait SessionEventSink: Send + Sync + 'static {
    fn on_event(&self, event: SessionEvent);
}

#[derive(Clone)]
pub struct ClientSessionHandle {
    pub conn_handle: SessionHandle,
    pub ctrl_out_tx: ControlTx,
    pub datagrams_enabled: bool,
    pub telemetry_counters: Arc<SessionTelemetryCounters>,
    pub session_stop: Arc<AtomicBool>,
    state: Arc<SessionState>,
}

impl ClientSessionHandle {
    fn send(&self, msg: ControlMsg) -> bool {
        self.ctrl_out_tx.send(msg).is_ok()
    }
    pub fn send_key(&self, scancode: u32, pressed: bool) -> bool {
        self.send(ControlMsg::Input(InputEvent::Key { scancode, pressed }))
    }
    pub fn send_mouse_move(&self, x: f32, y: f32) -> bool {
        self.ctrl_out_tx.send_motion(x, y).is_ok()
    }
    pub fn send_pointer_action(&self, action: PointerAction, position: Option<(f32, f32)>) -> bool {
        self.ctrl_out_tx.enqueue(QueuedControl::Action {
            action,
            position,
            pending_drag: None,
        })
    }
    pub fn release_all_inputs(&self) -> bool {
        self.ctrl_out_tx.enqueue(QueuedControl::ReleaseAll)
    }
    pub fn send_clipboard_text(&self, text: String) -> bool {
        self.send(ControlMsg::ClipboardText(text))
    }
    pub fn send_clipboard_png(&self, png: Vec<u8>) {
        self.state.clipboard.outgoing_clip_png_slot.enqueue(png);
    }
    pub fn take_clipboard_text(&self) -> Option<String> {
        lock_unpoison(&self.state.clipboard.incoming_clip).take()
    }
    pub fn switch_monitor(&self, index: u32) -> bool {
        self.send(ControlMsg::SwitchMonitor { index })
    }
    pub fn set_streaming_paused(&self, paused: bool) -> bool {
        self.send(ControlMsg::SetStreaming { paused })
    }
    pub fn request_keyframe(&self) -> bool {
        self.send(PliRequest::UserKey.message())
    }
    pub fn request_match_resolution(&self, width: u32, height: u32) -> bool {
        self.send(ControlMsg::MatchResolution { width, height })
    }
    pub fn ping(&self, client_us: u64) -> bool {
        self.send(ControlMsg::Ping { client_us })
    }
    pub fn snapshot_stats(&self) -> SessionStatsSnapshot {
        SessionStatsSnapshot {
            counters: self.telemetry_counters.snapshot(),
            transport: self.conn_handle.stats(),
        }
    }
    pub fn phase(&self) -> SessionPhaseSnapshot {
        if self.session_stop.load(Ordering::Acquire) {
            SessionPhaseSnapshot::Closed
        } else {
            self.state.session_snapshot()
        }
    }
    pub fn close(&self) {
        self.session_stop.store(true, Ordering::Release);
        self.conn_handle.close(CLOSE_CODE_NORMAL, b"session closed");
    }
}

pub struct ClientSessionEngine {
    pub handle: ClientSessionHandle,
    ctrl_send_task: tokio::task::JoinHandle<()>,
    ctrl_recv_task: tokio::task::JoinHandle<()>,
    dgram_recv_task: Option<tokio::task::JoinHandle<()>>,
    bulk_send_task: tokio::task::JoinHandle<()>,
    bulk_recv_task: tokio::task::JoinHandle<()>,
    ping_task: tokio::task::JoinHandle<()>,
    video_recv_task: tokio::task::JoinHandle<()>,
}

impl ClientSessionEngine {
    pub async fn wait(&mut self) -> DisconnectKind {
        tokio::select! {
            _=&mut self.ctrl_recv_task=>{},
            _=&mut self.ctrl_send_task=>{},
            _=&mut self.video_recv_task=>{},
        }
        self.handle.conn_handle.disconnect_kind()
    }
    fn retire(&self, close_reason: &[u8]) {
        self.handle.session_stop.store(true, Ordering::Release);
        self.handle
            .conn_handle
            .close(CLOSE_CODE_NORMAL, close_reason);
        self.video_recv_task.abort();

        self.ping_task.abort();
        if let Some(ref t) = self.dgram_recv_task {
            t.abort();
        }
        self.bulk_send_task.abort();
        self.bulk_recv_task.abort();
        self.ctrl_send_task.abort();
        self.ctrl_recv_task.abort();
    }

    pub async fn abort_and_close(mut self, close_reason: &[u8]) {
        self.retire(close_reason);

        // A handle selected by the supervisor has already yielded its output.
        // Join any still-running workers before reusing the shared UI state.
        for task in [
            &mut self.video_recv_task,
            &mut self.ping_task,
            &mut self.bulk_send_task,
            &mut self.bulk_recv_task,
            &mut self.ctrl_send_task,
            &mut self.ctrl_recv_task,
        ]
        .into_iter()
        .chain(self.dgram_recv_task.iter_mut())
        {
            if !task.is_finished() {
                let _ = task.await;
            }
        }
    }
}

impl Drop for ClientSessionEngine {
    fn drop(&mut self) {
        self.retire(b"client engine dropped");
    }
}

pub fn normalize_cursor_pos(x: f32, y: f32) -> Option<(f32, f32)> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    Some((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
}

fn apply_remote_cursor_pos(
    remote_cursor: &Mutex<RemoteCursorState>,
    latest: &dyn SessionEventSink,
    x: f32,
    y: f32,
    visible: bool,
) {
    if let Some(pos) = normalize_cursor_pos(x, y) {
        let mut should_wake = false;
        {
            let mut guard = lock_unpoison(remote_cursor);
            guard.pos = Some(pos);
            guard.pos_version = guard.pos_version.wrapping_add(1);
            guard.visible = visible;
            if guard.active {
                guard.dirty = true;
                should_wake = true;
            }
        }
        if should_wake {
            latest.on_event(SessionEvent::Wake);
        }
    }
}

impl ClientSessionEngine {
    /// Attach an authenticated connection. Install consumers before starting any I/O.
    pub fn connect_once<V: VideoPacketSink, E: SessionEventSink, T>(
        session: ClientSession,
        info: &WelcomeInfo,
        shared: Arc<SessionState>,
        generation: u64,
        setup: impl FnOnce(&ClientSessionHandle) -> (V, E, T),
    ) -> (Self, T) {
        let conn_handle = session.handle();
        let peer_addr = conn_handle.remote_address();
        let dgram_rx = session.datagram_receiver();
        let datagrams_enabled = session.datagrams_enabled();
        let bulk_tx = session.bulk_sender();
        let bulk_rx = session.bulk_receiver();

        let session_stop = Arc::new(AtomicBool::new(false));
        let telemetry_counters = Arc::new(SessionTelemetryCounters::default());
        let control_tx = session.control_tx;
        let mut control_rx = session.control_rx;
        let video_rx = session.video;

        let (ctrl_out_tx, ctrl_out_rx) = ControlTx::channel();

        let handle = ClientSessionHandle {
            conn_handle: conn_handle.clone(),
            ctrl_out_tx: ctrl_out_tx.clone(),
            datagrams_enabled,
            telemetry_counters: telemetry_counters.clone(),
            session_stop: session_stop.clone(),
            state: shared.clone(),
        };
        let (mut sink, events, consumer) = setup(&handle);
        let events: Arc<dyn SessionEventSink> = Arc::new(events);
        {
            let mut phase = lock_unpoison(&shared.session_phase);
            if matches!(*phase, SessionPhase::Connecting) {
                *phase = SessionPhase::Connected(ConnectedSession {
                    ctrl_tx: ctrl_out_tx.clone(),
                    host_locked: false,
                    input_block_reason: None,
                });
            }
        }
        sink.on_stream_reset(generation, info);
        let mut stream = PacketStream(sink, generation);
        let stop_dgram_rx = Arc::clone(&session_stop);
        let cursor_dgram_rx = Arc::clone(&shared.remote_cursor);
        let latest_dgram_rx = Arc::clone(&events);
        let dgram_recv_task = dgram_rx.map(|rx| {
            tokio::spawn(async move {
                let mut seq_guard = DatagramSeqGuard::default();
                loop {
                    if stop_dgram_rx.load(Ordering::Relaxed) {
                        break;
                    }
                    match rx.recv_datagram().await {
                        Ok(DatagramMsg::CursorPos { seq, x, y, visible }) => {
                            if seq_guard.accept(seq) {
                                apply_remote_cursor_pos(
                                    &cursor_dgram_rx,
                                    latest_dgram_rx.as_ref(),
                                    x,
                                    y,
                                    visible,
                                );
                            }
                        }
                        Ok(DatagramMsg::MouseMoveAbs(_)) => {}
                        Err(_) => break,
                    }
                }
            })
        });

        let ctrl_send_task = tokio::spawn(run_control_writer(
            control_tx,
            ctrl_out_rx,
            Arc::clone(&session_stop),
            Arc::clone(&telemetry_counters),
        ));

        let bulk_send_task = tokio::spawn(
            Arc::clone(&shared.clipboard.outgoing_clip_png_slot).send_images(
                bulk_tx,
                Arc::clone(&session_stop),
                "viewer->host",
            ),
        );

        let stop_bulk_rx = Arc::clone(&session_stop);
        let in_png_slot = Arc::clone(&shared.clipboard.incoming_clip_png);
        let latest_bulk_rx = Arc::clone(&events);
        let bulk_recv_task = tokio::spawn(async move {
            while let Some(png) =
                localdesk_transport::bulk::next_image(&bulk_rx, &stop_bulk_rx, "viewer").await
            {
                *lock_unpoison(&in_png_slot) = Some(png);
                latest_bulk_rx.on_event(SessionEvent::Wake);
            }
        });

        let stop_ctrl_rx = Arc::clone(&session_stop);
        let offset_ctrl_rx = Arc::clone(&shared.clock_offset_us);
        let clip_ctrl_rx = Arc::clone(&shared.clipboard.incoming_clip);
        let counters_ctrl_rx = Arc::clone(&telemetry_counters);
        let ctrl_ui = Arc::clone(&shared);
        let latest_ctrl_rx = Arc::clone(&events);
        let cursor_ctrl_rx = Arc::clone(&shared.remote_cursor);
        let resolution = Arc::clone(&shared.resolution);

        let ctrl_recv_task = tokio::spawn(async move {
            loop {
                let msg = match control_rx.recv_control().await {
                    Ok(msg) => msg,
                    Err(err) => {
                        if !stop_ctrl_rx.load(Ordering::Acquire) && !ctrl_ui.is_closed() {
                            warn!(target: super::LOG_TARGET, error = %err, "viewer control channel closed; ending session");
                        } else {
                            debug!(target: super::LOG_TARGET, error = %err, "viewer control channel closed");
                        }
                        break;
                    }
                };
                match msg {
                    ControlMsg::Pong { client_us, host_us } => {
                        latest_ctrl_rx.on_event(SessionEvent::Pong(client_us));
                        let t3 = unix_now_us();
                        let mut clock = lock_unpoison(&counters_ctrl_rx.probe_clock);
                        let (best_offset, best_rtt) = clock.record_pong(client_us, host_us, t3);
                        offset_ctrl_rx.store(best_offset, Ordering::Release);
                        debug!(target: super::LOG_TARGET,
                            best_offset_us = best_offset,
                            best_rtt_us = best_rtt,
                            "updated clock offset"
                        );
                    }
                    ControlMsg::ClipboardText(text) => {
                        *lock_unpoison(&clip_ctrl_rx) = Some(text);
                        latest_ctrl_rx.on_event(SessionEvent::ClipboardText);
                    }
                    ControlMsg::CursorShape {
                        shape_hash,
                        width,
                        height,
                        hotspot_x,
                        hotspot_y,
                        rgba,
                        visible,
                    } => {
                        let expected = (width as usize)
                            .saturating_mul(height as usize)
                            .saturating_mul(4);
                        if width > 0
                            && height > 0
                            && width <= MAX_CURSOR_DIM
                            && height <= MAX_CURSOR_DIM
                            && expected <= MAX_CURSOR_IMAGE_BYTES
                            && rgba.len() == expected
                        {
                            {
                                let mut guard = lock_unpoison(&cursor_ctrl_rx);
                                guard.active = true;
                                guard.visible = visible;
                                guard.shape = Some(Arc::new(CursorBitmap {
                                    shape_hash,
                                    width,
                                    height,
                                    hotspot_x: hotspot_x.clamp(0, width.saturating_sub(1) as i32),
                                    hotspot_y: hotspot_y.clamp(0, height.saturating_sub(1) as i32),
                                    rgba,
                                }));
                                guard.shape_version = guard.shape_version.wrapping_add(1);
                                guard.dirty = true;
                            }
                            debug!(target: super::LOG_TARGET,
                                shape_hash,
                                width,
                                height,
                                hotspot_x,
                                hotspot_y,
                                visible,
                                "received remote cursor shape"
                            );
                            latest_ctrl_rx.on_event(SessionEvent::Wake);
                        }
                    }
                    ControlMsg::CursorPos { x, y, visible } => {
                        apply_remote_cursor_pos(
                            &cursor_ctrl_rx,
                            latest_ctrl_rx.as_ref(),
                            x,
                            y,
                            visible,
                        );
                    }
                    ControlMsg::HostStatus { locked, can_unlock } => {
                        let changed = ctrl_ui.set_host_locked(locked);
                        latest_ctrl_rx.on_event(SessionEvent::HostStatus { locked, can_unlock });
                        if changed == Some(true) {
                            if locked {
                                if can_unlock {
                                    warn!(target: super::LOG_TARGET,
                                        addr = %peer_addr,
                                        can_unlock,
                                        "remote host screen is locked; run: localdesk unlock --addr {peer_addr}"
                                    );
                                } else {
                                    warn!(target: super::LOG_TARGET,
                                        addr = %peer_addr,
                                        can_unlock,
                                        "remote host capture unavailable (locked without GDM unlock, recovering, or awaiting local portal consent); check host logs or run 'localdesk doctor' on host"
                                    );
                                }
                            } else {
                                info!(target: super::LOG_TARGET, "remote host screen unlocked/restored; resuming stream");
                            }
                            latest_ctrl_rx.on_event(SessionEvent::Wake);
                        }
                    }
                    ControlMsg::InputBlockStatus { blocked, reason } => {
                        let next = if blocked { Some(reason) } else { None };
                        if ctrl_ui.set_input_block_reason(next.clone()) {
                            if let Some(ref why) = next {
                                warn!(target: super::LOG_TARGET,
                                    addr = %peer_addr,
                                    reason = %why,
                                    "remote host input injection blocked ({why}); run host as administrator (-RunLevel Highest) or switch away from elevated window"
                                );
                            } else {
                                info!(target: super::LOG_TARGET, "remote host input injection unblocked");
                            }
                            latest_ctrl_rx.on_event(SessionEvent::Wake);
                        }
                    }
                    ControlMsg::ResolutionMatchResult {
                        applied,
                        width,
                        height,
                        reason,
                    } => {
                        if applied {
                            info!(target: super::LOG_TARGET, applied, width, height, %reason, "host resolution matched");
                        } else {
                            warn!(target: super::LOG_TARGET, applied, width, height, %reason, "host resolution unchanged");
                        }
                    }
                    ControlMsg::MonitorList {
                        monitors,
                        active_index,
                    } => {
                        if let Some(active) = monitors.iter().find(|m| m.index == active_index) {
                            lock_unpoison(&resolution)
                                .initial_monitor((active.width, active.height));
                        }
                        let count = monitors.len();
                        latest_ctrl_rx.on_event(SessionEvent::Monitors {
                            monitors,
                            active_index,
                        });
                        {
                            let mut guard = lock_unpoison(&cursor_ctrl_rx);
                            guard.visible = false;
                            guard.dirty = true;
                        }
                        info!(target: super::LOG_TARGET, count, active_index, "updated remote host monitor list");
                        latest_ctrl_rx.on_event(SessionEvent::Wake);
                    }
                    _ => {}
                }
            }
            stop_ctrl_rx.store(true, Ordering::Release);
            latest_ctrl_rx.on_event(SessionEvent::Ended(conn_handle.disconnect_kind()));
        });

        let ping_ctrl_tx = ctrl_out_tx.clone();
        let ping_stop = Arc::clone(&session_stop);
        let ping_ui = Arc::clone(&shared);
        let ping_task = tokio::spawn(async move {
            // Send 3 fast initial probes so HUD/headless clock offset converges within ~200ms.
            for i in 0..3u8 {
                if ping_stop.load(Ordering::Acquire) || ping_ui.is_closed() {
                    return;
                }
                if ping_ctrl_tx
                    .send(ControlMsg::Ping {
                        client_us: unix_now_us(),
                    })
                    .is_err()
                {
                    return;
                }
                if i < 2 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;
            while !ping_stop.load(Ordering::Acquire) && !ping_ui.is_closed() {
                interval.tick().await;
                if ping_ctrl_tx
                    .send(ControlMsg::Ping {
                        client_us: unix_now_us(),
                    })
                    .is_err()
                {
                    break;
                }
            }
        });

        let stop_recv = Arc::clone(&session_stop);
        let counters_recv = Arc::clone(&telemetry_counters);
        let ctrl_pli_recv = ctrl_out_tx.clone();
        let video_recv_task = tokio::spawn(async move {
            let stream = &mut stream;
            let mut reorder = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
            let mut in_flight = InFlightVideoReads::new();
            let mut min_idr_stream_id: Option<u64> = None;
            let mut accept_closed = false;

            loop {
                if stop_recv.load(Ordering::Acquire) || (accept_closed && in_flight.is_empty()) {
                    break;
                }
                let (allow_accept, wakeup) = reorder.receive_plan(in_flight.len(), Instant::now());
                // Drain already completed reads before timing out or opening another stream.
                // This branch can run at most MAX_CONCURRENT_VIDEO_RECV times without an accept.
                tokio::select! {
                    biased;
                    Some(joined) = in_flight.join_next(), if !in_flight.is_empty() => {
                        let (sid, sidx, res) = match joined {
                            Ok(triple) => triple,
                            Err(err) => {
                                warn!(target: super::LOG_TARGET, error = %err, "video receive stream task panicked");
                                continue;
                            }
                        };
                        // The IDR already accounted for these streams, even if read won the cancel race.
                        if min_idr_stream_id.is_some_and(|idr_sid| sid < idr_sid) {
                            continue;
                        }
                        match res {
                            Ok(Some(pkt)) => {
                                let out = reorder.push(pkt, sidx, sid, Instant::now());
                                if out.dropped > 0 {
                                    counters_recv
                                        .seq_gap_dropped
                                        .fetch_add(out.dropped, Ordering::Relaxed);
                                }
                                if let Some(idr_sid) = out.supersede_below_stream_id {
                                    min_idr_stream_id = Some(
                                        min_idr_stream_id.map_or(idr_sid, |prev| prev.max(idr_sid)),
                                    );
                                    in_flight.cancel_below(idr_sid);
                                }
                                for ready_pkt in out.ready {
                                    counters_recv
                                        .video_bytes
                                        .fetch_add(ready_pkt.payload.len() as u64, Ordering::Relaxed);
                                    counters_recv.frames_received.fetch_add(1, Ordering::Relaxed);
                                    if ready_pkt.header.is_keyframe {
                                        counters_recv.idr_frames.fetch_add(1, Ordering::Relaxed);
                                    }
                                    match stream.0.on_packet(generation,ready_pkt).await {
                                        PacketConsumeOutcome::Consumed => {}
                                        PacketConsumeOutcome::Stop => return,
                                        PacketConsumeOutcome::RequestKeyframe => {let _=ctrl_pli_recv.send(PliRequest::DecoderError.message());}
                                    }
                                }
                            }
                            Ok(None) => {} // Locally cancelled for saturation or supersession.
                            Err(err) => {
                                debug!(target: super::LOG_TARGET, stream_id = sid, error = %err, "video stream read ended");
                                if !accept_closed && !video_rx.is_closed() {
                                    reorder.read_failed(sidx, Instant::now());
                                }
                            }
                        }
                    }
                    _ = crate::deadline::wait_until(wakeup.map(tokio::time::Instant::from_std)) => {
                        let action = reorder.poll_stall(Instant::now());
                        if action.cancel_oldest {
                            if let Some(sid) = in_flight.cancel_oldest() {
                                debug!(target: super::LOG_TARGET, stream_id = sid, "releasing stalled video reader");
                            }
                        }
                        if action.request_keyframe && !accept_closed && !video_rx.is_closed() {
                            if action.is_backoff {
                                debug!(target: super::LOG_TARGET, "video recovery backoff; requesting keyframe");
                            } else {
                                warn!(target: super::LOG_TARGET, "video stream reorder stall; requesting keyframe");
                            }
                            let request = action.failed_stream
                                .map_or(PliRequest::ReorderStall, PliRequest::FailedStream);
                            let _ = ctrl_pli_recv.send(request.message());
                        }
                    }
                    accepted = video_rx.accept_video_stream(), if !accept_closed && allow_accept => {
                        match accepted {
                            Ok(mut incoming) => {
                                let sid = incoming.stream_id();
                                let sidx = incoming.stream_index();
                                if min_idr_stream_id.is_some_and(|idr_sid| sid < idr_sid) {
                                    incoming.stop(0);
                                    continue;
                                }
                                in_flight.spawn(sid, sidx, |cancel| async move {
                                    tokio::select! {
                                        res = incoming.read_frame() => res.map(Some),
                                        _ = cancel => {
                                            incoming.stop(0);
                                            Ok(None)
                                        }
                                    }
                                });
                            }
                            Err(err) => {
                                debug!(target: super::LOG_TARGET, error = %err, "video receive accept ended");
                                accept_closed = true;
                            }
                        }
                    }
                }
            }
        });

        (
            Self {
                handle,
                ctrl_send_task,
                ctrl_recv_task,
                dgram_recv_task,
                bulk_send_task,
                bulk_recv_task,
                ping_task,
                video_recv_task,
            },
            consumer,
        )
    }
}
async fn wait_ui_abort_or_sleep(
    delay: Duration,
    ui_closed: &AtomicBool,
    ui_closed_rx: &mut tokio::sync::watch::Receiver<bool>,
    reconnect_wake: Option<Arc<tokio::sync::Notify>>,
) -> ReconnectWait {
    if ui_closed.load(Ordering::Acquire) {
        return ReconnectWait::Closed;
    }
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    let wake = async move {
        match reconnect_wake {
            Some(notify) => notify.notified().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(wake);
    loop {
        tokio::select! {
            _ = &mut sleep => return if ui_closed.load(Ordering::Acquire) { ReconnectWait::Closed } else { ReconnectWait::Elapsed },
            _ = &mut wake => return if ui_closed.load(Ordering::Acquire) { ReconnectWait::Closed } else { ReconnectWait::Woken },
            res = ui_closed_rx.changed() => {
                if ui_closed.load(Ordering::Acquire) || res.is_err() {
                    return ReconnectWait::Closed;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReconnectWait {
    Elapsed,
    Woken,
    Closed,
}

/// The consumer owns its decoder lifecycle. The engine owns retry and takeover policy.
pub trait SupervisedSession: Send + Sync {
    type Decoder: Send;
    type Workers: Send;
    fn state(&self) -> &SessionState;
    fn start(
        &self,
        generation: u64,
        session: ClientSession,
        info: &WelcomeInfo,
        decoder: Self::Decoder,
    ) -> Self::Workers;
    fn wait(workers: &mut Self::Workers) -> impl Future<Output = ()> + Send;
    fn connection(workers: &Self::Workers) -> &SessionHandle;
    fn finish(workers: Self::Workers, reason: &'static [u8]) -> impl Future<Output = ()> + Send;
    fn mark_closed(&self);
    fn enter_reconnecting(&self, banner: &str);
    fn update_reconnect_banner(&self, banner: String);
    fn reconnect(&self) -> impl Future<Output = Result<(ClientSession, ControlMsg)>> + Send;
    fn decoder(&self, info: &WelcomeInfo) -> Result<Self::Decoder>;
    fn is_reconnect_paused(&self) -> bool {
        false
    }
    fn wait_reconnect_ready(&self) -> impl Future<Output = ()> + Send {
        std::future::ready(())
    }
    fn reconnect_wake(&self) -> Option<Arc<tokio::sync::Notify>> {
        None
    }
}

pub struct Supervision {
    pub auto_reconnect: bool,
    pub encoder_label: String,
    pub policy: ReconnectPolicy,
    pub event_tx: Option<mpsc::UnboundedSender<SupervisorEvent>>,
    pub closed: tokio::sync::watch::Receiver<bool>,
}

impl ClientSessionEngine {
    pub async fn run_supervised<S: SupervisedSession>(
        shared: S,
        initial: (ClientSession, WelcomeInfo, S::Decoder),
        config: Supervision,
    ) {
        let Supervision {
            auto_reconnect,
            encoder_label,
            policy,
            event_tx,
            closed: mut ui_closed_rx,
        } = config;
        let mut policy = policy;
        let mut session_id: u64 = 1;
        let (mut cur_session, mut cur_info, mut cur_decoder) = initial;

        'supervisor: loop {
            let mut workers = shared.start(session_id, cur_session, &cur_info, cur_decoder);
            if shared.state().is_closed() || *ui_closed_rx.borrow() {
                S::finish(workers, b"viewer closed during startup").await;
                shared.mark_closed();
                if let Some(ref tx) = event_tx {
                    let _ = tx.send(SupervisorEvent::Stopped(DisconnectKind::LocalClose));
                }
                break;
            }
            if let Some(ref tx) = event_tx {
                let _ = tx.send(SupervisorEvent::Connected(session_id));
            }

            tokio::select! {
                _ = S::wait(&mut workers) => {}
                _ = ui_closed_rx.changed() => {}
            }

            let kind = S::connection(&workers).disconnect_kind();
            let retry = auto_reconnect && kind.is_retryable();
            let local_close = shared.state().is_closed() || *ui_closed_rx.borrow();
            if retry && !local_close {
                shared.enter_reconnecting("RECONNECTING...");
            } else {
                shared.mark_closed();
            }
            S::finish(workers, b"viewer session ended").await;

            if local_close || (retry && shared.state().is_closed()) {
                if let Some(ref tx) = event_tx {
                    let _ = tx.send(SupervisorEvent::Stopped(DisconnectKind::LocalClose));
                }
                break;
            }

            if !retry {
                match &kind {
                    DisconnectKind::EvictedByTakeover => {
                        warn!(target: super::LOG_TARGET, "viewer session evicted by another viewer takeover; not reconnecting");
                    }
                    DisconnectKind::AuthRejected | DisconnectKind::ProtocolError => {
                        warn!(target: super::LOG_TARGET, ?kind, "viewer session terminated without reconnect");
                    }
                    DisconnectKind::LocalClose => {
                        info!(target: super::LOG_TARGET, "viewer session closed locally");
                    }
                    DisconnectKind::Recoverable(reason) => {
                        info!(target: super::LOG_TARGET, %reason, "viewer disconnected (--no-reconnect active)");
                    }
                }
                if let Some(ref tx) = event_tx {
                    let _ = tx.send(SupervisorEvent::Stopped(kind));
                }
                break;
            }

            warn!(target: super::LOG_TARGET, ?kind, "viewer connection lost; starting auto-reconnect");
            let mut announced = false;
            loop {
                let mut immediate = false;
                while shared.is_reconnect_paused() {
                    shared.update_reconnect_banner("PAUSED IN BACKGROUND".into());
                    tokio::select! {
                        biased;
                        _ = ui_closed_rx.changed() => {
                            shared.mark_closed();
                            if let Some(ref tx) = event_tx {
                                let _ = tx.send(SupervisorEvent::Stopped(DisconnectKind::LocalClose));
                            }
                            break 'supervisor;
                        }
                        _ = shared.wait_reconnect_ready() => {
                            policy.reset();
                            immediate = true;
                        }
                    }
                }

                let (attempt, delay) = policy.next_delay();
                let delay = if immediate { Duration::ZERO } else { delay };
                shared.update_reconnect_banner(format!(
                    "RECONNECTING #{attempt} ({:.1}s)",
                    delay.as_secs_f64()
                ));
                if !announced {
                    if let Some(ref tx) = event_tx {
                        let _ = tx.send(SupervisorEvent::Reconnecting(attempt));
                    }
                    announced = true;
                }

                let wait = if immediate {
                    ReconnectWait::Elapsed
                } else {
                    wait_ui_abort_or_sleep(
                        delay,
                        shared.state().close_flag(),
                        &mut ui_closed_rx,
                        shared.reconnect_wake(),
                    )
                    .await
                };
                if wait == ReconnectWait::Closed || shared.state().is_closed() || *ui_closed_rx.borrow() {
                    shared.mark_closed();
                    if let Some(ref tx) = event_tx {
                        let _ = tx.send(SupervisorEvent::Stopped(DisconnectKind::LocalClose));
                    }
                    break 'supervisor;
                }
                if shared.is_reconnect_paused() {
                    continue;
                }
                if wait == ReconnectWait::Woken {
                    policy.reset();
                }
                announced = false;
                let connect_res = tokio::select! {
                    biased;
                    _ = ui_closed_rx.changed() => {
                        shared.mark_closed();
                        if let Some(ref tx) = event_tx {
                            let _ = tx.send(SupervisorEvent::Stopped(DisconnectKind::LocalClose));
                        }
                        break 'supervisor;
                    }
                    res = shared.reconnect() => res,
                };

                match connect_res {
                    Ok((sess, welcome)) => {
                        let info = match parse_welcome_info(welcome, &encoder_label) {
                            Ok(i) => i,
                            Err(err) => {
                                warn!(target: super::LOG_TARGET, error = %err, "unexpected handshake welcome on reconnect; stopping");
                                shared.mark_closed();
                                if let Some(ref tx) = event_tx {
                                    let _ = tx.send(SupervisorEvent::Stopped(
                                        DisconnectKind::ProtocolError,
                                    ));
                                }
                                break 'supervisor;
                            }
                        };
                        let dec = match shared.decoder(&info) {
                            Ok(d) => d,
                            Err(err) => {
                                warn!(target: super::LOG_TARGET, error = %err, "failed to create decoder after reconnect; retrying");
                                sess.close("decoder init failed");
                                continue;
                            }
                        };
                        info!(target: super::LOG_TARGET,
                            attempt,
                            host_name = %info.host_name,
                            stream_w = info.stream_w,
                            stream_h = info.stream_h,

                            "viewer reconnected to host"
                        );
                        policy.reset();
                        session_id = session_id.saturating_add(1);
                        cur_session = sess;
                        cur_info = info;
                        cur_decoder = dec;
                        break;
                    }
                    Err(err) => {
                        if is_non_retryable_connect_error(&err) {
                            warn!(target: super::LOG_TARGET, error = %err, "non-retryable reconnect failure; stopping");
                            shared.mark_closed();
                            if let Some(ref tx) = event_tx {
                                let _ =
                                    tx.send(SupervisorEvent::Stopped(DisconnectKind::AuthRejected));
                            }
                            break 'supervisor;
                        }
                        warn!(target: super::LOG_TARGET, attempt, error = %err, "reconnect attempt failed; backing off");
                    }
                }
            }
        }
    }
}
