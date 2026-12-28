//! Per-viewer control, input, clipboard and video tasks, including teardown.

use super::abr::{HostAbrLoop, PliThrottle, ABR_TICK_INTERVAL};
use super::delivery::{ActiveSessionSnapshot, ActiveSessions};
use super::input::InputGuard;
use super::is_host_control_proto_error;
use super::telemetry::{HostTelemetryMeta, HostTelemetryRecorder};
use super::video_link::{spawn_video_send_task, HostVideoLink, KeyframeCause, RecentRtt};
use super::unlock::{compute_can_unlock, compute_host_status, UnlockCoordinator};
use crate::observability::TELEMETRY_INTERVAL;
use crate::pli::{PliOrigin, PLI_MIN_INTERVAL};
use localdesk_core::{CaptureAvailabilityState, ClipboardBackend, InputBlockStatus};
use localdesk_proto::{unix_now_us, ClipboardGuard, ClipboardImageGuard, ControlMsg, DatagramMsg};
use localdesk_transport::{
    HostSession, SessionHandle, CLOSE_CODE_NORMAL, CLOSE_CODE_PROTOCOL_ERROR,
};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

pub(super) struct ActiveSession {
    pub(super) id: u64,
    session_stop: Arc<AtomicBool>,
    conn: SessionHandle,
    pub(super) handle: tokio::task::JoinHandle<()>,
}

fn log_host_control_close(err: &anyhow::Error) {
    if is_host_control_proto_error(err) {
        warn!(target: super::LOG_TARGET,
            error = %err,
            "host control channel protocol error (possible client/host version mismatch)"
        );
    } else {
        debug!(target: super::LOG_TARGET, error = %err, "host control channel closed");
    }
}

pub(super) struct HostSessionShared<'a> {
    pub(super) max_bitrate_kbps: u32,
    pub(super) max_fps: u32,
    pub(super) sessions: &'a Arc<ActiveSessions>,
    pub(super) capture_waker: Option<Arc<dyn localdesk_core::CaptureWake>>,
    pub(super) input_guard: &'a Arc<std::sync::Mutex<InputGuard>>,
    pub(super) clipboard_backend: &'a Arc<std::sync::Mutex<Option<Box<dyn ClipboardBackend>>>>,
    pub(super) capture_state: &'a Arc<AtomicU8>,
    pub(super) can_unlock_gdm: &'a Arc<AtomicBool>,
    pub(super) single_session: bool,
    pub(super) unlock_coord: &'a Arc<UnlockCoordinator>,
}

pub(super) fn spawn_session_task(
    sid: u64,
    mode: &'static str,
    session: HostSession,
    meta: HostTelemetryMeta,
    shared: HostSessionShared<'_>,
) -> ActiveSession {
    let HostSessionShared {
        max_bitrate_kbps,
        max_fps,
        sessions,
        capture_waker,
        input_guard,
        clipboard_backend,
        capture_state,
        can_unlock_gdm,
        single_session,
        unlock_coord,
    } = shared;
    let session_stop = Arc::new(AtomicBool::new(false));
    let conn = session.handle();
    if let Ok(mut guard) = input_guard.lock() {
        guard.begin_session(sid, session.ordered_pointer_enabled());
    }
    let dgram_tx = session.datagram_sender();
    let dgram_rx = session.datagram_receiver();
    let bulk_tx = session.bulk_sender();
    let bulk_rx = session.bulk_receiver();
    let peer = conn.remote_address().to_string();
    let link = Arc::new(HostVideoLink::new(max_bitrate_kbps));
    let v4 = session.resolution_match_enabled();
    let mut control_tx = session.control_tx;
    let mut control_rx = session.control_rx;
    let video_tx = session.video;

    let mut abr_loop = HostAbrLoop::new(max_bitrate_kbps, max_fps, conn.stats());
    let (pkt_tx, pkt_rx) = mpsc::channel(2);
    let stop_dgram_rx = Arc::clone(&session_stop);
    let guard_dgram_rx = Arc::clone(input_guard);
    let dgram_recv_task = dgram_rx.map(|rx| {
        tokio::spawn(async move {
            loop {
                if stop_dgram_rx.load(Ordering::Relaxed) {
                    break;
                }
                match rx.recv_datagram().await {
                    Ok(DatagramMsg::MouseMoveAbs(movement)) => {
                        if let Ok(mut guard) = guard_dgram_rx.lock() {
                            guard.handle_datagram_move(sid, movement);
                        }
                    }
                    Ok(DatagramMsg::CursorPos { .. }) => {}
                    Err(_) => break,
                }
            }
        })
    });

    let (ctrl_out_tx, mut ctrl_out_rx) = mpsc::unbounded_channel::<ControlMsg>();
    let failed = conn.clone();
    let active = Arc::new(ActiveSessionSnapshot::new(
        (session.negotiated_video, session.require_inline_headers),
        move || failed.close(CLOSE_CODE_PROTOCOL_ERROR, b"encoder profile unavailable"),
        v4,
        sid,
        pkt_tx,
        ctrl_out_tx.clone(),
        Arc::clone(&link),
    ));
    sessions.install(Arc::clone(&active));
    info!(target: super::LOG_TARGET,
        sid,
        datagrams = dgram_tx.is_some(),
        "viewer authenticated and connected"
    );
    let init_state = CaptureAvailabilityState::from_u8(capture_state.load(Ordering::Acquire));
    let (mut last_locked, mut last_can_unlock) =
        compute_host_status(init_state, can_unlock_gdm.load(Ordering::Acquire));
    let _ = ctrl_out_tx.send(ControlMsg::HostStatus {
        locked: last_locked,
        can_unlock: last_can_unlock,
    });
    let stop_send = Arc::clone(&session_stop);
    let ctrl_send_task = tokio::spawn(async move {
        let mut last_cursor_visible: Option<bool> = None;
        let mut pending_settle: Option<(u32, f32, f32, bool, tokio::time::Instant)> = None;
        loop {
            if stop_send.load(Ordering::Relaxed) {
                break;
            }
            tokio::select! {
                maybe_msg = ctrl_out_rx.recv() => {
                    let Some(msg) = maybe_msg else { break; };
                    if stop_send.load(Ordering::Relaxed) {
                        break;
                    }
                    if let ControlMsg::CursorPos { x, y, visible } = msg {
                        if let Some(ref tx) = dgram_tx {
                            if last_cursor_visible == Some(visible) {
                                if let Ok(seq) = tx.send_cursor_pos(x, y, visible) {
                                    pending_settle = Some((
                                        seq,
                                        x,
                                        y,
                                        visible,
                                        tokio::time::Instant::now() + crate::deadline::SETTLE_ECHO_DELAY,
                                    ));
                                    continue;
                                }
                            }
                        }
                        last_cursor_visible = Some(visible);
                        pending_settle = None;
                    }
                    if control_tx.send_control(&msg).await.is_err() {
                        stop_send.store(true, Ordering::Release);
                        break;
                    }
                }
                _ = crate::deadline::wait_until(pending_settle.map(|(_, _, _, _, at)| at)) => {
                    if let Some((seq, x, y, visible, _)) = pending_settle.take() {
                        if let Some(ref tx) = dgram_tx {
                            let _ = tx.resend_cursor_pos(seq, x, y, visible);
                        }
                    }
                }
            }
        }
    });

    let clip_guard = Arc::new(std::sync::Mutex::new(ClipboardGuard::new()));
    let img_guard = Arc::new(std::sync::Mutex::new(ClipboardImageGuard::new()));
    let latest_out_png = Arc::new(crate::bulk::OutgoingPng::default());

    let bulk_send_task = tokio::spawn(Arc::clone(&latest_out_png).send_images(
        bulk_tx,
        Arc::clone(&session_stop),
        "host->viewer",
    ));

    let stop_bulk_rx = Arc::clone(&session_stop);
    let img_guard_bulk_rx = Arc::clone(&img_guard);
    let clip_backend_bulk_rx = Arc::clone(clipboard_backend);
    let bulk_recv_task = tokio::spawn(async move {
        while let Some(png) = crate::bulk::next_image(&bulk_rx, &stop_bulk_rx, "host").await {
            let accepted = img_guard_bulk_rx
                .lock()
                .ok()
                .is_some_and(|mut g| g.accept_remote(&png));
            if !accepted {
                continue;
            }
            if let Ok(mut cb_slot) = clip_backend_bulk_rx.lock() {
                if let Some(cb) = cb_slot.as_mut() {
                    if let Err(err) = cb.set_image_png(&png) {
                        warn!(target: super::LOG_TARGET, error = %err, "host clipboard set_image_png failed");
                    } else {
                        info!(target: super::LOG_TARGET,
                            bytes = png.len(),
                            direction = "viewer->host",
                            "applied remote clipboard image"
                        );
                    }
                }
            }
        }
    });

    let stop_clip = Arc::clone(&session_stop);
    let clip_backend_poll = Arc::clone(clipboard_backend);
    let clip_guard_poll = Arc::clone(&clip_guard);
    let img_guard_poll = Arc::clone(&img_guard);
    let out_png_poll = Arc::clone(&latest_out_png);
    let clip_tx = ctrl_out_tx.clone();
    let cap_state_poll = Arc::clone(capture_state);
    let can_unlock_poll = Arc::clone(can_unlock_gdm);
    let guard_poll = Arc::clone(input_guard);
    let clip_poll_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(200));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_gdm_probe = Instant::now() - Duration::from_secs(5);
        let mut last_input_block = InputBlockStatus::default();
        while !stop_clip.load(Ordering::Acquire) {
            interval.tick().await;
            let cur_state =
                CaptureAvailabilityState::from_u8(cap_state_poll.load(Ordering::Acquire));
            if !single_session
                && cur_state == CaptureAvailabilityState::Locked
                && !can_unlock_poll.load(Ordering::Acquire)
                && last_gdm_probe.elapsed() >= Duration::from_secs(5)
            {
                last_gdm_probe = Instant::now();
                if compute_can_unlock().await {
                    can_unlock_poll.store(true, Ordering::Release);
                }
            }
            let (cur_locked, cur_can_unlock) =
                compute_host_status(cur_state, can_unlock_poll.load(Ordering::Acquire));
            if cur_locked != last_locked || cur_can_unlock != last_can_unlock {
                last_locked = cur_locked;
                last_can_unlock = cur_can_unlock;
                if clip_tx
                    .send(ControlMsg::HostStatus {
                        locked: cur_locked,
                        can_unlock: cur_can_unlock,
                    })
                    .is_err()
                {
                    break;
                }
            }
            let cur_input_block = if cur_locked {
                InputBlockStatus::default()
            } else {
                guard_poll
                    .lock()
                    .ok()
                    .map(|mut g| g.poll_input_block_status())
                    .unwrap_or_default()
            };
            if cur_input_block != last_input_block {
                if cur_input_block.blocked {
                    warn!(target: super::LOG_TARGET,
                        reason = %cur_input_block.reason,
                        "host input injection blocked; notifying viewer"
                    );
                } else {
                    info!(target: super::LOG_TARGET, "host input injection block cleared; notifying viewer");
                }
                last_input_block = cur_input_block.clone();
                if clip_tx
                    .send(ControlMsg::InputBlockStatus {
                        blocked: cur_input_block.blocked,
                        reason: cur_input_block.reason,
                    })
                    .is_err()
                {
                    break;
                }
            }
            let (polled_text, polled_img) = clip_backend_poll
                .lock()
                .ok()
                .map(|mut g| {
                    g.as_mut().map_or((None, None), |cb| {
                        (cb.poll_local_change(), cb.poll_local_image_png())
                    })
                })
                .unwrap_or((None, None));
            if let Some(raw_text) = polled_text {
                let to_send = clip_guard_poll
                    .lock()
                    .ok()
                    .and_then(|mut g| g.should_send_local(&raw_text));
                if let Some(text) = to_send {
                    if clip_tx.send(ControlMsg::ClipboardText(text)).is_err() {
                        break;
                    }
                }
            }
            if let Some(raw_png) = polled_img {
                let send_ok = img_guard_poll
                    .lock()
                    .ok()
                    .is_some_and(|mut g| g.should_send_local(&raw_png));
                if send_ok {
                    out_png_poll.enqueue(raw_png);
                }
            }
        }
    });

    let stop_ctrl = Arc::clone(&session_stop);
    let conn_ctrl = conn.clone();
    let guard_ctrl = Arc::clone(input_guard);
    let clip_backend_rx = Arc::clone(clipboard_backend);
    let clip_guard_rx = Arc::clone(&clip_guard);
    let pong_tx = ctrl_out_tx;
    let uc_ctrl = Arc::clone(unlock_coord);
    let mut ctrl_task = tokio::spawn(async move {
        let mut pli_throttle = PliThrottle::new(PLI_MIN_INTERVAL);
        let request_keyframe = || {
            active.link.request_keyframe(KeyframeCause::ExternalPli);
            if let Some(waker) = &capture_waker {
                waker.wake();
            }
        };
        loop {
            if stop_ctrl.load(Ordering::Relaxed) {
                break;
            }
            // recv_control reads a length and a body. Preserve that same
            // future across a timeout so a partial message is never discarded.
            let read = control_rx.recv_control();
            let message = if let Some(deadline) = pli_throttle.deadline() {
                let mut read = std::pin::pin!(read);
                tokio::select! {
                    msg = &mut read => msg,
                    _ = tokio::time::sleep_until(deadline.into()) => {
                        if !stop_ctrl.load(Ordering::Acquire)
                            && pli_throttle.retry_due(Instant::now(), active.link.last_idr_index())
                        {
                            request_keyframe();
                        }
                        read.await
                    }
                }
            } else {
                read.await
            };
            match message {
                Ok(ControlMsg::RequestKeyframe { reason }) => {
                    let origin = PliOrigin::from_wire(&reason);
                    if matches!(origin, PliOrigin::FailedStream(i) if active.link.last_idr_index() > i) {
                        continue;
                    }
                    if pli_throttle.allow(origin, Instant::now()) {
                        debug!(target: super::LOG_TARGET, %reason, "viewer requested keyframe");
                        request_keyframe();
                    } else {
                        debug!(target: super::LOG_TARGET, %reason, "throttled burst keyframe request (PLI)");
                    }
                }
                Ok(msg @ (ControlMsg::Input(_) | ControlMsg::Pointer { .. })) => {
                    if let Ok(mut guard) = guard_ctrl.lock() {
                        if let Err(err) = guard.handle_input(sid, &msg) {
                            warn!(target: super::LOG_TARGET, error = %err, "invalid pointer command");
                            conn_ctrl.close(CLOSE_CODE_PROTOCOL_ERROR, b"invalid pointer command");
                            break;
                        }
                    }
                }
                Ok(ControlMsg::ClipboardText(text)) => {
                    let accepted = clip_guard_rx
                        .lock()
                        .ok()
                        .and_then(|mut g| g.accept_remote(&text));
                    if let Some(clean_text) = accepted {
                        if let Ok(mut cb_slot) = clip_backend_rx.lock() {
                            if let Some(cb) = cb_slot.as_mut() {
                                if let Err(err) = cb.set_text(&clean_text) {
                                    warn!(target: super::LOG_TARGET, error = %err, "host clipboard set_text failed");
                                }
                            }
                        }
                    }
                }
                Ok(ControlMsg::Ping { client_us }) => {
                    let _ = pong_tx.send(ControlMsg::Pong {
                        client_us,
                        host_us: unix_now_us(),
                    });
                }
                Ok(ControlMsg::UnlockRequest { password }) => {
                    let uc = Arc::clone(&uc_ctrl);
                    let tx = pong_tx.clone();
                    tokio::spawn(async move {
                        let reply = uc.unlock(password).await;
                        let _ = tx.send(reply);
                    });
                }
                Ok(ControlMsg::MatchResolution { width, height }) => {
                    if !active.v4_resolution_enabled {
                        warn!(sid, "ignoring resolution request without localdesk-v4");
                    } else if let Ok(mut pending) = active.resolution_request.lock() {
                        *pending = Some((width, height));
                    }
                }
                Ok(ControlMsg::SwitchMonitor { index }) => {
                    info!(target: super::LOG_TARGET, target_index = index, "viewer requested monitor switch");
                    if let Ok(mut slot) = active.monitor_switch.lock() {
                        *slot = Some(index as usize);
                    }
                }
                Ok(ControlMsg::SetStreaming { paused }) => {
                    let prev = active.paused.swap(paused, Ordering::AcqRel);
                    if prev != paused {
                        info!(target: super::LOG_TARGET, paused, "viewer updated streaming pause state");
                        if !paused {
                            active.link.request_keyframe(KeyframeCause::InternalReset);
                            if let Some(waker) = &capture_waker {
                                waker.wake();
                            }
                        }
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    log_host_control_close(&err);
                    stop_ctrl.store(true, Ordering::Release);
                    break;
                }
            }
        }
        if let Ok(mut guard) = guard_ctrl.lock() {
            guard.end_session(sid);
        }
    });

    let stop_video = Arc::clone(&session_stop);
    let conn_video = conn.clone();
    let slot_cleanup = Arc::clone(sessions);
    let guard_cleanup = Arc::clone(input_guard);

    let handle = tokio::spawn(async move {
        let mut telemetry = HostTelemetryRecorder::new(
            sid,
            mode,
            peer,
            meta,
            Arc::clone(&link),
            conn_video.stats(),
        );
        let (mut sent_rx, video_send_task) = spawn_video_send_task(
            video_tx,
            pkt_rx,
            Arc::clone(&link),
            Arc::clone(&stop_video),
        );
        let mut abr_tick = tokio::time::interval(ABR_TICK_INTERVAL);
        abr_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        abr_tick.tick().await;
        let mut telemetry_tick = tokio::time::interval(TELEMETRY_INTERVAL);
        telemetry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        telemetry_tick.tick().await;

        let mut recent_rtt = RecentRtt::default();
        let mut ctrl_done = false;
        loop {
            tokio::select! {
                maybe_sent = sent_rx.recv() => {
                    let Some((header, payload_len, sent_done_us, completed)) = maybe_sent else { break; };
                    if stop_video.load(Ordering::Relaxed) {
                        break;
                    }
                    if recent_rtt.due(completed) {
                        let rise = recent_rtt.sample(completed, conn_video.stats().rtt_us);
                        link.lock_pressure().rtt = Some((completed, rise));
                    }
                    telemetry.record_sent_header(&header, payload_len, sent_done_us);
                }
                _ = abr_tick.tick() => {
                    abr_loop.step(conn_video.stats(), &link);
                }
                _ = telemetry_tick.tick() => {
                    telemetry.emit_interval(conn_video.stats());
                }
                _ = &mut ctrl_task => {
                    ctrl_done = true;
                    break;
                }
            }
        }
        telemetry.emit_session_end(conn_video.stats());
        stop_video.store(true, Ordering::Release);
        video_send_task.abort();
        conn_video.close(CLOSE_CODE_NORMAL, b"host session ended");
        let _ = video_send_task.await;
        clip_poll_task.abort();
        bulk_send_task.abort();
        bulk_recv_task.abort();
        ctrl_send_task.abort();
        if let Some(ref t) = dgram_recv_task {
            t.abort();
        }
        slot_cleanup.retire(sid);
        if !ctrl_done
            && tokio::time::timeout(Duration::from_millis(200), &mut ctrl_task)
                .await
                .is_err()
        {
            ctrl_task.abort();
            let _ = ctrl_task.await;
        }
        let _ = clip_poll_task.await;
        let _ = bulk_send_task.await;
        let _ = bulk_recv_task.await;
        let _ = ctrl_send_task.await;
        if let Some(t) = dgram_recv_task {
            let _ = t.await;
        }
        if let Ok(mut guard) = guard_cleanup.lock() {
            guard.end_session(sid);
        }
    });

    ActiveSession {
        id: sid,
        session_stop,
        conn,
        handle,
    }
}

pub(super) async fn teardown_active_session(
    mut cur: ActiveSession,
    close_code: u32,
    close_reason: &[u8],
    sessions: &ActiveSessions,
    input_guard: &Arc<std::sync::Mutex<InputGuard>>,
) {
    cur.session_stop.store(true, Ordering::Release);
    if let Ok(mut guard) = input_guard.lock() {
        guard.end_session(cur.id);
    }
    cur.conn.close(close_code, close_reason);
    sessions.retire(cur.id);
    if tokio::time::timeout(Duration::from_millis(300), &mut cur.handle)
        .await
        .is_err()
    {
        cur.handle.abort();
        let _ = cur.handle.await;
    }
}
