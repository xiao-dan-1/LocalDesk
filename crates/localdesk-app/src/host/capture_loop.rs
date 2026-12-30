//! Frame pacing, capture and encoding across successive viewer sessions.

use super::abr::after_rate_update;
use super::control_ipc::{ControlConfig, ControlPlane};
use super::delivery::{ActiveSessionSnapshot, ActiveSessions, FrameDeliveryCache};
use super::input::InputGuard;
use super::session::{
    spawn_session_task, teardown_active_session, ActiveSession, HostSessionShared,
};
use super::telemetry::HostTelemetryMeta;
use super::video_link::{EncoderProfile, HostVideoLink, KeyframeCause, QueuedVideo, RateSnapshot};
use super::unlock::{compute_can_unlock, handle_unlock_session, UnlockCoordinator};
use super::PreparedHost;
use anyhow::{bail, Context, Result};
use localdesk_core::{EncodedPacket, CapturedFrame, CursorUpdate, ScreenCapturer, VideoEncoder};
use localdesk_media::{DesktopEncoder, preference_for_profile};
use localdesk_proto::{NegotiatedVideo, StreamProfile};
use localdesk_proto::{ControlMsg, VideoFrameHeader, MAX_CURSOR_IMAGE_BYTES, UNLOCK_CLIENT_NAME};
use localdesk_transport::{HostSession, CLOSE_CODE_EVICTED_TAKEOVER, CLOSE_CODE_NORMAL};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

fn send_cursor_update(tx: &mpsc::UnboundedSender<ControlMsg>, upd: CursorUpdate) {
    let mut sent_with_shape = false;
    if let Some(shape) = upd.shape {
        if shape.rgba.len() <= MAX_CURSOR_IMAGE_BYTES {
            let _ = tx.send(ControlMsg::CursorShape {
                shape_hash: shape.shape_hash,
                width: shape.width,
                height: shape.height,
                hotspot_x: shape.hotspot_x,
                hotspot_y: shape.hotspot_y,
                rgba: shape.rgba,
                visible: upd.visible,
            });
            sent_with_shape = true;
        }
    }
    if let Some((x, y)) = upd.pos {
        let _ = tx.send(ControlMsg::CursorPos {
            x,
            y,
            visible: upd.visible,
        });
    } else if !sent_with_shape {
        let _ = tx.send(ControlMsg::CursorPos {
            x: 0.0,
            y: 0.0,
            visible: upd.visible,
        });
    }
}

fn flush_capturer_cursor(
    capturer: &mut dyn ScreenCapturer,
    session: Option<&ActiveSessionSnapshot>,
) {
    let Some(session) = session else {
        let _ = capturer.take_cursor_update();
        return;
    };
    let tx = &session.control;
    if session.initial_cursor.swap(false, Ordering::AcqRel) {
        if let Some(cur) = capturer.current_cursor_state() {
            send_cursor_update(tx, cur);
        }
    }
    if let Some(upd) = capturer.take_cursor_update() {
        send_cursor_update(tx, upd);
    }
}

/// Paces continuous damage-driven redraws (e.g. 144Hz Wayland compositors) by anchoring
/// each deadline at `encode_start` so capture/encode durations do not compound drift.
#[derive(Debug)]
pub(super) struct ContinuousRedrawPacer {
    frame_interval: Duration,
    last_encoded_at: Option<Instant>,
}

impl ContinuousRedrawPacer {
    pub(super) fn new(frame_interval: Duration) -> Self {
        Self {
            frame_interval,
            last_encoded_at: None,
        }
    }

    pub(super) fn sleep_duration(
        &self,
        now: Instant,
        pace_to_fps: bool,
        force_keyframe: bool,
    ) -> Option<Duration> {
        if pace_to_fps || force_keyframe {
            return None;
        }
        let prev = self.last_encoded_at?;
        self.frame_interval
            .checked_sub(now.saturating_duration_since(prev))
            .filter(|d| !d.is_zero())
    }

    pub(super) fn mark_encoded(&mut self, encode_start: Instant) {
        self.last_encoded_at = Some(encode_start);
    }

    pub(super) fn reset(&mut self) {
        self.last_encoded_at = None;
    }
}

/// Include capture/staging in the frame budget, bounded to one interval.
pub(super) fn frame_pace_anchor(
    encode_start: Instant,
    capture_start: Instant,
    frame_interval: Duration,
) -> Instant {
    let elapsed = encode_start
        .saturating_duration_since(capture_start)
        .min(frame_interval);
    encode_start - elapsed
}

#[derive(Debug)]
struct MissingHeaders;

impl std::fmt::Display for MissingHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("keyframe lacks inline parameter sets")
    }
}

impl std::error::Error for MissingHeaders {}

fn validate_encoded_frame(packet: &EncodedPacket, expected: StreamProfile,
    require_inline_headers: bool, link: &HostVideoLink) -> Result<()> {
    let header = &packet.header;
    if header.codec != expected.codec || header.chroma != expected.chroma {
        link.request_keyframe(KeyframeCause::InternalReset);
        bail!("encoded frame violates negotiated profile");
    }
    if require_inline_headers {
        let frame = localdesk_proto::bitstream::AnnexBFrame::parse(&packet.payload, header.codec);
        if (header.is_keyframe || frame.is_keyframe()) && !frame.has_inline_parameter_sets() {
            link.inline_header_violations.fetch_add(1, Ordering::Relaxed);
            link.request_keyframe(KeyframeCause::InternalReset);
            return Err(MissingHeaders.into());
        }
    }
    Ok(())
}

#[derive(Default)]
struct InlineRecovery {
    sid: Option<u64>,
    consecutive_inline_violations: u8,
}

impl InlineRecovery {
    fn record(&mut self, session: &ActiveSessionSnapshot, sessions: &ActiveSessions,
        result: &Result<QueuedVideo>, rebuild: impl FnOnce() -> Result<()>) {
        if self.sid != Some(session.sid) || result.is_ok() {
            self.sid = Some(session.sid);
            self.consecutive_inline_violations = 0;
        }
        if !result.as_ref().is_err_and(|err| err.is::<MissingHeaders>()) {
            return;
        }
        self.consecutive_inline_violations = self.consecutive_inline_violations.saturating_add(1);
        match self.consecutive_inline_violations {
            1 => return, // The validator already invalidated the video epoch.
            2 => match rebuild() {
                Ok(()) => {
                    session.link.request_keyframe(KeyframeCause::InternalReset);
                    return;
                }
                Err(err) => warn!(%err, "inline header recovery failed"),
            },
            _ => {}
        }
        (session.close_on_error)();
        sessions.retire(session.sid);
    }
}

#[test]
fn inline_header_gate_and_recovery() {
    use localdesk_proto::{ChromaFormat::Yuv420, VideoCodec::*};
    let sessions = ActiveSessions::default();
    let mut recovery = InlineRecovery::default();
    let mut rebuilds = 0;
    for (sid,codec,missing,delta) in [
        (1,H264,&[0,0,1,101,1][..], [0,0,1,65,1]),
        (2,Hevc,&[0,0,1,66,1,0,0,1,68,1,0,0,1,38,1][..], [0,0,1,2,1]),
    ] {
        let link = Arc::new(HostVideoLink::default());
        let closed = Arc::new(AtomicBool::new(false));
        let mark = closed.clone();
        let session = Arc::new(ActiveSessionSnapshot::new(
            (NegotiatedVideo::Stream {codec,chroma:Yuv420,intra_refresh:false}, true),
            move || mark.store(true,Ordering::Release), true, sid,
            mpsc::channel(1).0, mpsc::unbounded_channel().0, link.clone()));
        sessions.install(session.clone());
        let expected = StreamProfile {codec,chroma:Yuv420};
        let packet = |data:&[u8],is_keyframe| EncodedPacket {
            header: VideoFrameHeader {seq:1,width:640,height:360,codec,chroma:Yuv420,
                is_keyframe,timestamps:Default::default(),payload_len:data.len() as u32},
            payload:data.to_vec().into(),
        };
        assert!(validate_encoded_frame(&packet(missing,true),expected,false,&link).is_ok());
        assert!(validate_encoded_frame(&packet(&delta,false),expected,true,&link).is_ok());
        for n in 1..=3 {
            link.frame_request().complete(packet(missing,true)).unwrap();
            let p = packet(missing,n!=1);
            let result = validate_encoded_frame(&p,expected,true,&link)
                .and_then(|()| link.frame_request().complete(p));
            assert!(result.is_err());
            assert!(link.frame_request().needs_keyframe());
            assert_eq!(link.inline_header_violations.load(Ordering::Relaxed),n);
            assert_eq!(link.snapshot_counters().encode_errors,n);
            recovery.record(&session,&sessions,&result,|| {rebuilds+=1; Ok(())});
            assert_eq!(closed.load(Ordering::Acquire),n==3);
            assert_eq!(sessions.activity().is_none(),n==3);
            assert_eq!(rebuilds,sid-1+u64::from(n>=2));
        }
    }
}

#[test]
fn v5_mismatched_packet_requires_reset() {
    use localdesk_proto::{ChromaFormat::*, VideoCodec::*};
    let link = HostVideoLink::default();
    let expected = StreamProfile {codec:H264,chroma:Yuv420};
    for (codec,chroma) in [(Hevc,Yuv420),(H264,Yuv444)] {
        let header = VideoFrameHeader {
            seq:1,width:640,height:360,codec,chroma,is_keyframe:true,
            timestamps:Default::default(),payload_len:1,
        };
        link.frame_request().complete(localdesk_core::EncodedPacket {header,payload:vec![1].into()}).unwrap();
        assert!(validate_encoded_frame(&EncodedPacket {header,payload:vec![1].into()},expected,true,&link).is_err());
        assert!(link.frame_request().needs_keyframe());
    }
}

fn dispatch_encoded_frame(
    permit: mpsc::Permit<'_, QueuedVideo>,
    link: &HostVideoLink,
    last_emitted_seq: &mut Option<u64>,
    res: Result<QueuedVideo>,
) {
    match res {
        Ok(mut queued) => {
            ensure_monotonic_frame_seq(last_emitted_seq, &mut queued.packet.header);
            permit.send(queued);
        }
        Err(err) => {
            if !err.is::<MissingHeaders>() {
                link.encode_errors.fetch_add(1, Ordering::Relaxed);
            }
            warn!(target: super::LOG_TARGET, error = %err, "frame encode failed");
        }
    }
}

// Monitor switches can restart capture numbering. A cached keyframe needs a
// new wire sequence but must retain the original capture time and pixels.
pub(super) fn ensure_monotonic_frame_seq(last_emitted_seq: &mut Option<u64>, header: &mut VideoFrameHeader) {
    if let Some(prev) = *last_emitted_seq {
        header.seq = header.seq.max(prev.saturating_add(1));
    }
    *last_emitted_seq = Some(header.seq);
}

fn recycle_capture(capturer: &mut dyn ScreenCapturer, frame: CapturedFrame) {
    if let Some(buf) = frame.into_recyclable_buffer() {
        capturer.recycle_frame_buffer(buf);
    }
}

pub(super) async fn serve_sessions_inner(
    prepared: PreparedHost,
    stop: Arc<AtomicBool>,
    single_session: bool,
    control: ControlConfig,
) -> Result<()> {
    let PreparedHost {
        quic_host,
        mut capturer,
        mut encoder,
        mut encoder_cfg,
        mut encoder_observer,
        injector,
        clipboard,
        fps,
        pace_to_fps,
    } = prepared;

    let quic_host = Arc::new(quic_host);
    let can_unlock_gdm = Arc::new(AtomicBool::new(if single_session {
        false
    } else {
        compute_can_unlock().await
    }));
    let session_mode = if single_session { "single" } else { "persistent" };
    let unlock_coord = Arc::new(UnlockCoordinator::new());
    let init_available = capturer.is_available();
    let init_state = capturer.availability_state();
    let capture_state = Arc::new(AtomicU8::new(init_state as u8));
    let input_guard = Arc::new(std::sync::Mutex::new(InputGuard::new(injector)));
    let clipboard_backend = Arc::new(std::sync::Mutex::new(clipboard));
    let sessions = Arc::new(ActiveSessions::default());
    let capture_waker = capturer.capture_waker();
    let retry_waker = capture_waker.clone();
    let capture_dead = Arc::new(AtomicBool::new(false));
    let base_preference = encoder_cfg.preference;
    let max_bitrate_kbps = encoder_cfg.bitrate_kbps;

    let stop_cap = Arc::clone(&stop);
    let capture_stop = Arc::new(AtomicBool::new(false));
    let capture_stop_thread = Arc::clone(&capture_stop);
    let sessions_cap = Arc::clone(&sessions);
    let dead_cap = Arc::clone(&capture_dead);
    let state_cap = Arc::clone(&capture_state);
    let input_guard_cap = Arc::clone(&input_guard);
    let quic_host_cap = Arc::clone(&quic_host);
    let frame_interval = Duration::from_micros(1_000_000 / u64::from(fps.max(1)));

    let (mut plane, mut local) = ControlPlane::start(
        control, quic_host.clone(), sessions.clone(), capture_state.clone(), &*capturer,
    )?;
    let (ready, initialized) = tokio::sync::oneshot::channel();
    let capture_thread = thread::Builder::new()
        .name("localdesk-host-encode".to_string())
        .spawn(move || {
            local.refresh(&*capturer);
            let _ = ready.send(());
            let mut cache = FrameDeliveryCache::default();
            let mut recovery = InlineRecovery::default();
            let mut last_emitted_seq: Option<u64> = None;
            let mut was_available = init_available;
            let mut prev_state = init_state;
            let mut capture_active = true;
            let mut redraw_pacer = ContinuousRedrawPacer::new(frame_interval);
            let mut encode = |encoder: &mut DesktopEncoder, frame: &Arc<CapturedFrame>,
                              key: bool, link: &HostVideoLink, rates: RateSnapshot| {
                let update = encoder.update_rate(rates.published_kbps)
                    .map(|()| encoder.accepted_bitrate_kbps());
                let (accepted, packet) = after_rate_update(update, || encoder.encode_shared(frame, key));
                if let Some(observe) = &mut encoder_observer {
                    observe(encoder);
                }
                let profile = EncoderProfile::current(encoder);
                if link.observe_encoder(rates, profile, accepted) {
                    let (w, h) = encoder.output_resolution();
                    quic_host_cap.update_stream_info(w, h, encoder.codec(), encoder.chroma(), profile.name);
                }
                packet
            };
            let mut resolution_owner = None;
            while !stop_cap.load(Ordering::Acquire) && !capture_stop_thread.load(Ordering::Acquire) {
                // Restore even when idle, paused, or temporarily unable to acquire frames.
                let active = sessions_cap.current();
                if resolution_owner.is_some() && resolution_owner != active.as_ref().map(|s| s.sid) {
                    resolution_owner = None;
                    if let Ok(mut guard) = input_guard_cap.lock() { guard.release_all(); }
                    if let Err(err) = capturer.restore_resolution() {
                        warn!(%err, "session display restore failed");
                    }
                    if let Some(prev) = cache.quarantine() {
                        recycle_capture(capturer.as_mut(), prev);
                    }
                    redraw_pacer.reset();
                    sessions_cap.monitor_changed();
                    sessions_cap.notify_monitors(&*capturer, true);
                    local.refresh(&*capturer);
                    let (w, h) = capturer.resolution();
                    quic_host_cap.update_stream_info(w, h, encoder.codec(), encoder.chroma(), encoder.name());
                }
                let avail = capturer.is_available();
                let cur_state = capturer.availability_state();
                state_cap.store(cur_state as u8, Ordering::Release);
                if cur_state != prev_state {
                    info!(target: super::LOG_TARGET,
                        prev_state = prev_state.as_str(),
                        cur_state = cur_state.as_str(),
                        "capture availability state changed"
                    );
                    prev_state = cur_state;
                }
                sessions_cap.notify_monitors(&*capturer, false);
                if !avail {
                    if was_available {
                        was_available = false;
                        if let Some(prev) = cache.quarantine() {
                            recycle_capture(capturer.as_mut(), prev);
                        }
                        redraw_pacer.reset();
                        sessions_cap.request_keyframe();
                        if let Ok(mut guard) = input_guard_cap.lock() {
                            guard.release_all();
                        }
                        warn!(target: super::LOG_TARGET,
                            state = cur_state.as_str(),
                            "capture backend unavailable; quarantined cached frame and released held inputs"
                        );
                    }
                    thread::sleep(Duration::from_millis(50));
                    continue;
                } else if !was_available {
                    was_available = true;
                    redraw_pacer.reset();
                    sessions_cap.request_keyframe();
                    info!(target: super::LOG_TARGET, "capture backend recovered; requesting fresh IDR keyframe");
                }

                let activity = sessions_cap.activity();
                let has_active = activity.is_some();
                let want_capture = activity == Some(true);
                if want_capture != capture_active {
                    if let Err(err) = capturer.set_capture_active(want_capture) {
                        warn!(target: super::LOG_TARGET, want_capture, error = %err, "failed to toggle capture active state");
                    } else {
                        info!(target: super::LOG_TARGET, active = want_capture, has_active, "updated screen capture active state");
                    }
                    capture_active = want_capture;
                    redraw_pacer.reset();
                    if want_capture {
                        sessions_cap.request_keyframe();
                    }
                }

                if let Some(owner) = &active {
                    let pending = owner.resolution_request.lock().unwrap_or_else(|e| e.into_inner()).take();
                    if let Some((width, height)) = pending {
                        if sessions_cap.current().is_none_or(|s| s.sid != owner.sid) {
                            continue;
                        }
                        if let Ok(mut guard) = input_guard_cap.lock() { guard.release_all(); }
                        let outcome = match capturer.match_resolution(width, height) {
                            Ok(outcome) => outcome,
                            Err(err) => {
                                let (width, height) = capturer.resolution();
                                localdesk_core::ResolutionMatchOutcome {
                                    applied: false, width, height, reason: err.to_string(),
                                }
                            }
                        };
                        if outcome.applied {
                            resolution_owner = Some(owner.sid);
                            if let Some(prev) = cache.quarantine() {
                                recycle_capture(capturer.as_mut(), prev);
                            }
                            redraw_pacer.reset();
                            sessions_cap.monitor_changed();
                            sessions_cap.notify_monitors(&*capturer, true);
                            local.refresh(&*capturer);
                        }
                        let _ = owner.control.send(ControlMsg::ResolutionMatchResult {
                            applied: outcome.applied, width: outcome.width, height: outcome.height,
                            reason: outcome.reason,
                        });
                        continue;
                    }
                }

                let request = local.take();
                let target = request.as_ref().map(|r| r.index).or_else(|| sessions_cap.take_monitor_switch());
                if let Some(target_idx) = target {
                    let switch_started = Instant::now();
                    if let Ok(mut guard) = input_guard_cap.lock() {
                        guard.release_all();
                    }
                    if resolution_owner.is_some() && {
                        let (monitors, current) = capturer.monitors();
                        target_idx != current && monitors.iter().any(|m| m.index == target_idx)
                    } {
                        if let Err(err) = capturer.restore_resolution() {
                            warn!(%err, "display restore before monitor switch failed");
                            local.finish(&*capturer, request, Err(err));
                            continue;
                        }
                        resolution_owner = None;
                        if let Some(prev) = cache.quarantine() {
                            recycle_capture(capturer.as_mut(), prev);
                        }
                        redraw_pacer.reset();
                        sessions_cap.monitor_changed();
                    }
                    let switched = capturer.switch_monitor(target_idx);
                    match &switched {
                        Ok(true) => {
                            if let Some(prev) = cache.quarantine() {
                                recycle_capture(capturer.as_mut(), prev);
                            }
                            redraw_pacer.reset();
                            sessions_cap.monitor_changed();
                            let (w, h) = capturer.resolution();
                            quic_host_cap.update_stream_info(w, h, encoder.codec(), encoder.chroma(), encoder.name());
                            info!(target: super::LOG_TARGET,
                                target_index = target_idx,
                                switch_ms = switch_started.elapsed().as_secs_f64() * 1000.0,
                                "switched capture monitor"
                            );
                        }
                        Ok(false) => {
                            debug!(target: super::LOG_TARGET,
                                target_index = target_idx,
                                "monitor switch request matched current active monitor or unsupported"
                            );
                        }
                        Err(err) => {
                            warn!(target: super::LOG_TARGET,
                                target_index = target_idx,
                                error = %err,
                                "monitor switch failed; staying on current monitor"
                            );
                        }
                    }
                    sessions_cap.notify_monitors(&*capturer, true);
                    local.finish(&*capturer, request, switched);
                }

                if !want_capture {
                    redraw_pacer.reset();
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
                let Some(owner) = active else { continue };
                let NegotiatedVideo::Stream { codec, chroma, intra_refresh } = owner.negotiated_video else { continue };
                if encoder.codec() != codec || encoder_cfg.chroma != chroma ||
                    encoder_cfg.allow_intra_refresh != intra_refresh {
                    let mut next = encoder_cfg;
                    next.preference = preference_for_profile(base_preference, StreamProfile {codec, chroma});
                    next.chroma = chroma;
                    next.allow_intra_refresh = intra_refresh;
                    #[cfg(test)]
                    super::tests::PROFILE_REBUILDS.fetch_add(1, Ordering::Relaxed);
                    let rebuilt = encoder.rebuild(next);
                    capturer.set_pinned_frame_pool(encoder.pinned_frame_pool());
                    if rebuilt.is_ok() {
                        encoder_cfg = next;
                    }
                    if rebuilt.is_err() || encoder.codec() != codec {
                        warn!(?rebuilt, ?codec, ?chroma, "negotiated encoder unavailable");
                        (owner.close_on_error)();
                        sessions_cap.retire(owner.sid);
                        continue;
                    }
                    let (w, h) = encoder.output_resolution();
                    quic_host_cap.update_stream_info(w, h, codec, chroma, encoder.name());
                    owner.link.request_keyframe(KeyframeCause::InternalReset);
                    redraw_pacer.reset();
                }

                // Cap continuous damage-driven redraws (e.g. 144Hz compositor) to
                // the configured `--fps` before pulling the freshest captured frame,
                // while keeping the first frame after an idle period at 0ms delay.
                if let Some(rem) = redraw_pacer.sleep_duration(
                    Instant::now(),
                    pace_to_fps || capturer.is_self_paced(),
                    sessions_cap.keyframe_requested(),
                ) {
                    thread::sleep(rem);
                }

                let tick_start = Instant::now();
                let (cap_res, session) = sessions_cap.capture(capturer.as_mut());
                flush_capturer_cursor(&mut *capturer, session.as_deref());
                let fresh = match cap_res {
                    Ok(Some(raw)) => {
                        let raw_w = raw.width();
                        let raw_h = raw.height();
                        let target_w = (raw_w & !1).max(16);
                        let target_h = (raw_h & !1).max(16);
                        if target_w != encoder_cfg.width || target_h != encoder_cfg.height {
                            let old_w = encoder_cfg.width;
                            let old_h = encoder_cfg.height;
                            let rebuild_start = Instant::now();
                            if let Ok(mut guard) = input_guard_cap.lock() {
                                guard.release_all();
                            }
                            let mut next_cfg = encoder_cfg;
                            next_cfg.width = target_w;
                            next_cfg.height = target_h;
                            next_cfg.bitrate_kbps = max_bitrate_kbps;
                            let rebuilt = encoder.rebuild(next_cfg);
                            capturer.set_pinned_frame_pool(encoder.pinned_frame_pool());
                            match rebuilt {
                                Ok(()) => {
                                    encoder_cfg = next_cfg;
                                    local.refresh(&*capturer);
                                    let (enc_w, enc_h) = encoder.output_resolution();
                                    quic_host_cap.update_stream_info(
                                        enc_w,
                                        enc_h,
                                        encoder.codec(),
                                        encoder.chroma(),
                                        encoder.name(),
                                    );
                                    if let Some(s) = &session {
                                        s.link.request_keyframe(KeyframeCause::InternalReset);
                                    }
                                    redraw_pacer.reset();
                                    info!(target: super::LOG_TARGET,
                                        old_w,
                                        old_h,
                                        new_w = enc_w,
                                        new_h = enc_h,
                                        encoder = encoder.name(),
                                        recovery_ms = rebuild_start.elapsed().as_secs_f64() * 1000.0,
                                        "rebuilt host encoder after capture resolution change"
                                    );
                                }
                                Err(err) => {
                                    warn!(target: super::LOG_TARGET,
                                        error = %err,
                                        old_w,
                                        old_h,
                                        new_w = raw_w,
                                        new_h = raw_h,
                                        "failed to rebuild encoder for new capture resolution"
                                    );
                                }
                            }
                        }
                        if let Some(prev) = cache.replace(raw) {
                            recycle_capture(capturer.as_mut(), prev);
                        }
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        warn!(target: super::LOG_TARGET, error = %err, "screen capture failed");
                        dead_cap.store(true, Ordering::Release);
                        break;
                    }
                };

                if let Some(session) = session {
                    // A takeover during blocking capture can change the profile.
                    if session.negotiated_video != owner.negotiated_video {
                        continue;
                    }
                    let tx = &session.video;
                    let link = &session.link;
                    let request = link.frame_request();
                    let key = request.needs_keyframe();
                    let active = capturer.is_available() && !session.paused.load(Ordering::Acquire);
                    let eligible = if fresh {
                        active
                    } else {
                        cache.idle_retry(session.sid, key, tx.capacity(), active)
                    };
                    let reserved = if eligible {
                        let rates = link.rates();
                        // Recovery and the final idle update bypass the early
                        // pressure heuristic, but still need a real queue slot.
                        let rate = (fresh && !key).then_some(rates.published_kbps);
                        link.reserve_video(tx, rate, retry_waker.as_ref())
                            .map(|permit| (permit, rates))
                    } else {
                        None
                    };
                    if let Some((permit, rates)) = reserved {
                        if let Some(frame) = cache.frame() {
                            let anchor = frame_pace_anchor(Instant::now(), tick_start, frame_interval);
                            let was_native = encoder.backend().is_native();
                            let res = encode(&mut encoder, frame, key, link, rates)
                                .and_then(|packet| {
                                    validate_encoded_frame(&packet, StreamProfile {codec, chroma},
                                        session.require_inline_headers, link)?;
                                    request.complete(packet)
                                });
                            recovery.record(&session, &sessions_cap, &res, || {
                                let result = encoder.rebuild(encoder_cfg);
                                capturer.set_pinned_frame_pool(encoder.pinned_frame_pool());
                                result
                            });
                            // Both reconfiguration and submission can retire the native session.
                            if was_native && !encoder.backend().is_native() {
                                capturer.set_pinned_frame_pool(encoder.pinned_frame_pool());
                            }
                            if fresh && res.is_ok() {
                                redraw_pacer.mark_encoded(anchor);
                            }
                            cache.encoded(session.sid, res.is_ok());
                            dispatch_encoded_frame(permit, link, &mut last_emitted_seq, res);
                        }
                    } else {
                        if eligible && fresh {
                            cache.defer(session.sid);
                            link.queue_backpressure.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }

                if pace_to_fps {
                    let elapsed = tick_start.elapsed();
                    if elapsed < frame_interval {
                        thread::sleep(frame_interval - elapsed);
                    }
                }
            }
            if let Err(err) = capturer.restore_resolution() {
                warn!(%err, "shutdown display restore failed");
            }
        })
        .context("spawn persistent host capture/encode thread")?;

    initialized.await.context("capture thread stopped during initialization")?;
    let (session_tx, mut session_rx) = mpsc::channel::<HostSession>(4);
    let quic_accept = Arc::clone(&quic_host);
    let unlock_accept = Arc::clone(&unlock_coord);
    let accept_task = tokio::spawn(async move {
        while let Some(incoming) = quic_accept.accept_admitted().await {
            let quic_hs = Arc::clone(&quic_accept);
            let stx = session_tx.clone();
            let uc = Arc::clone(&unlock_accept);
            tokio::spawn(async move {
                match quic_hs.complete_handshake(incoming).await {
                    Ok(session) => {
                        if session.client_name == UNLOCK_CLIENT_NAME {
                            handle_unlock_session(session, uc).await;
                        } else {
                            let _ = stx.send(session).await;
                        }
                    }
                    Err(err) => {
                        warn!(target: super::LOG_TARGET, error = %err, "rejected or failed viewer handshake");
                    }
                }
            });
        }
    });

    info!(target: super::LOG_TARGET, addr = %quic_host.local_addr()?, "waiting for viewer connection");

    let mut active: Option<ActiveSession> = None;
    let mut next_sid: u64 = 0;
    let mut stop_tick = tokio::time::interval(Duration::from_millis(50));
    stop_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if stop.load(Ordering::Acquire) || capture_dead.load(Ordering::Acquire) {
            break;
        }

        tokio::select! {
            command = plane.recv() => {
                if plane.handle(command, &mut active, &input_guard).await {
                    stop.store(true, Ordering::Release);
                    break;
                }
            }
            maybe_new = session_rx.recv(), if !single_session || active.is_none() => {
                let Some(new_session) = maybe_new else {
                    break;
                };
                if let Some(cur) = active.take() {
                    info!(target: super::LOG_TARGET, old_id = cur.id, "new viewer authenticated; taking over active session");
                    teardown_active_session(
                        cur,
                        CLOSE_CODE_EVICTED_TAKEOVER,
                        b"replaced by new viewer session",
                        &sessions,
                        &input_guard,
                    )
                    .await;
                }
                next_sid += 1;
                let live_meta = HostTelemetryMeta::from_host_info(&quic_host.host_info());
                active = Some(spawn_session_task(
                    next_sid,
                    session_mode,
                    new_session,
                    live_meta,
                    HostSessionShared {
                        max_bitrate_kbps,
                        max_fps: fps,
                        sessions: &sessions,
                        capture_waker: capture_waker.clone(),
                        input_guard: &input_guard,
                        clipboard_backend: &clipboard_backend,
                        capture_state: &capture_state,
                        can_unlock_gdm: &can_unlock_gdm,
                        single_session,
                        unlock_coord: &unlock_coord,
                    },
                ));
            }
            _ = async {
                if let Some(cur) = active.as_mut() {
                    let _ = (&mut cur.handle).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if active.is_some() => {
                if let Some(finished) = active.take() {
                    // Also retire a task that exited before its own cleanup (e.g. panic).
                    sessions.retire(finished.id);
                    if let Ok(mut guard) = input_guard.lock() {
                        guard.end_session(finished.id);
                    }
                }
                if single_session {
                    break;
                }
                info!(target: super::LOG_TARGET, "viewer session ended; waiting for next connection");
            }
            _ = stop_tick.tick() => {}
        }
    }

    if let Some(cur) = active.take() {
        teardown_active_session(
            cur,
            CLOSE_CODE_NORMAL,
            b"host shutting down",
            &sessions,
            &input_guard,
        )
        .await;
    }
    plane.close().await;
    capture_stop.store(true, Ordering::Release);
    quic_host.close();
    accept_task.abort();
    let _ = accept_task.await;
    let _ = tokio::task::spawn_blocking(move || {
        let _ = capture_thread.join();
    })
    .await;
    if let Ok(mut guard) = input_guard.lock() {
        guard.release_all();
    }

    if !single_session && capture_dead.load(Ordering::Acquire) && !stop.load(Ordering::Acquire) {
        bail!("screen capture terminated unexpectedly");
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn pbt_capture_epoch() {
    crate::pbt::check(|c| {
        let link = HostVideoLink::new(12000);
        let mut prev = None;
        for &seq in &c.0 {
            let mut header = VideoFrameHeader {
                seq,
                width: 640,
                height: 360,
                codec: localdesk_proto::VideoCodec::H264,
                chroma: localdesk_proto::ChromaFormat::Yuv420,
                is_keyframe: true,
                timestamps: Default::default(),
                payload_len: 1,
            };
            let old = prev;
            ensure_monotonic_frame_seq(&mut prev, &mut header);
            assert_eq!(prev, Some(header.seq));
            assert!(
                header.seq >= seq && old.is_none_or(|last| header.seq > last || last == u64::MAX)
            );
            let epoch = link.video_epoch();
            let req = link.frame_request();
            if seq & 1 != 0 {
                link.request_keyframe(KeyframeCause::ExternalPli);
            }
            assert_eq!(link.video_epoch(), epoch + (seq & 1));
            req.complete(EncodedPacket {
                header,
                payload: vec![1].into(),
            })
            .unwrap();
            assert_eq!(link.frame_request().needs_keyframe(), seq & 1 != 0);
        }
        let now = Instant::now();
        let interval = Duration::from_micros(c.at(0) % 100000);
        let dt = Duration::from_micros(c.at(1) % 100000);
        let mut p = ContinuousRedrawPacer::new(interval);
        p.mark_encoded(now);
        assert_eq!(
            p.sleep_duration(now + dt, false, false),
            (interval > dt).then(|| interval - dt)
        );
        assert!(p.sleep_duration(now + dt, false, true).is_none());
        p.reset();
        assert!(p.sleep_duration(now, false, false).is_none());
    });
}
