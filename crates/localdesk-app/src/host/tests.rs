use super::abr::{
    after_rate_update, should_apply_abr_reconfig, HostAbrLoop, ABR_TICK_INTERVAL,
};
use super::capture_loop::{ensure_monotonic_frame_seq, frame_pace_anchor, ContinuousRedrawPacer};
use super::prepare::ResolvedCaptureSource;
use super::telemetry::{HostTelemetryMeta, HostTelemetryRecorder, SentVideoStats};
use super::video_link::{
    spawn_video_send_task, EncoderProfile, HostCounterSnapshot, HostVideoLink, KeyframeCause,
    RecentRtt,
};
use super::unlock::{compute_host_status, UnlockCoordinator, UnlockPrecheck};
use super::{
    is_host_control_proto_error, prepare_host_with_capturer, serve_sessions, serve_single_session,
    CaptureSource, PasswordScrub,
};
use crate::pli::{Admission, PliOrigin, PliThrottle};
use anyhow::{bail, Context, Result};
use localdesk_core::{
    AbrSample, CaptureAvailabilityState, InputBlockStatus, InputInjector, RawFrame, ScreenCapturer,
    SyntheticCapturer, VideoEncoder,
};
use localdesk_media::{CodecBackend, EncoderConfig, EncoderPreference, FfmpegH264Encoder};
use localdesk_proto::{
    unix_now_us, ChromaFormat, ControlMsg, InputEvent, InputStateTracker, PixelFormat,
    VideoFrameHeader, UNLOCK_CLIENT_NAME,
};
use localdesk_transport::{QuicClient, QuicStatsSnapshot};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn capture_source_resolves_auto_and_preserves_explicit_choices() {
    use ResolvedCaptureSource as Resolved;
    #[cfg(target_os = "linux")]
    assert_eq!(CaptureSource::Auto.resolve(), Resolved::Wayland);
    #[cfg(windows)]
    assert_eq!(CaptureSource::Auto.resolve(), Resolved::Dxgi);
    #[cfg(not(any(target_os = "linux", windows)))]
    assert_eq!(CaptureSource::Auto.resolve(), Resolved::Synthetic);
    assert_eq!(CaptureSource::Wayland.resolve(), Resolved::Wayland);
    assert_eq!(CaptureSource::Dxgi.resolve(), Resolved::Dxgi);
    assert_eq!(CaptureSource::Synthetic.resolve(), Resolved::Synthetic);
}

struct ToggleCapturer {
    width: u32,
    height: u32,
    available: Arc<AtomicBool>,
    seq: Arc<AtomicU64>,
    emitted_while_available: Arc<AtomicU64>,
}

impl ScreenCapturer for ToggleCapturer {
    fn resolution(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn is_available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }

    fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        if !self.is_available() {
            return Ok(None);
        }
        let seq = self.seq.fetch_add(1, Ordering::AcqRel);
        self.emitted_while_available.fetch_add(1, Ordering::Relaxed);
        // Emit one frame immediately per new availability phase, then idle `None` until forced or bumped.
        let val = ((seq % 200) + 20) as u8;
        let len = (self.width * self.height * 4) as usize;
        Ok(Some(RawFrame {
            seq,
            width: self.width,
            height: self.height,
            stride: self.width * 4,
            format: PixelFormat::Bgra,
            data: vec![val; len],
            dirty_rects: Vec::new(),
            capture_us: unix_now_us(),
        }))
    }
}

struct MockInjectorState {
    tracker: InputStateTracker,
    release_all_calls: usize,
}

struct MockInjector {
    state: Arc<Mutex<MockInjectorState>>,
}

impl InputInjector for MockInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<()> {
        let mut g = self.state.lock().unwrap();
        g.tracker.apply(event);
        Ok(())
    }

    fn release_all(&mut self) -> Result<()> {
        let mut g = self.state.lock().unwrap();
        g.release_all_calls += 1;
        let _ = g.tracker.release_all();
        Ok(())
    }
}

#[tokio::test]
async fn serve_sessions_quarantines_stale_frame_and_releases_keys_on_capture_unavailability() {
    let available = Arc::new(AtomicBool::new(true));
    let seq = Arc::new(AtomicU64::new(0));
    let emitted = Arc::new(AtomicU64::new(0));
    let capturer = Box::new(ToggleCapturer {
        width: 128,
        height: 64,
        available: Arc::clone(&available),
        seq: Arc::clone(&seq),
        emitted_while_available: Arc::clone(&emitted),
    });
    let inj_state = Arc::new(Mutex::new(MockInjectorState {
        tracker: InputStateTracker::new(),
        release_all_calls: 0,
    }));
    let injector = Box::new(MockInjector {
        state: Arc::clone(&inj_state),
    });

    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        capturer,
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        30,
        true,
    )
    .expect("prepare host")
    .with_injector(Some(injector));

    let addr = prepared.local_addr().expect("addr");
    let fp = prepared.fingerprint().to_string();
    let tok = prepared.pairing_token().to_string();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

    // 1. Viewer 1 connects while available, receives frames, and holds a key.
    let (mut s1, _) = QuicClient::connect(addr, &fp, &tok, "v1")
        .await
        .expect("v1 connect");
    let pkt1 = tokio::time::timeout(Duration::from_secs(3), s1.video.recv_video_frame())
        .await
        .expect("v1 first frame timeout")
        .expect("v1 first frame");
    assert!(pkt1.header.is_keyframe);
    let max_s1_seq = pkt1.header.seq;
    s1.control_tx
        .send_control(&ControlMsg::Input(InputEvent::Key {
            scancode: 0x04,
            pressed: true,
        }))
        .await
        .expect("send held key");

    for _ in 0..40 {
        if inj_state.lock().unwrap().tracker.active_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(inj_state.lock().unwrap().tracker.active_count(), 1);

    // 2. Flip capture unavailable -> held inputs must be released and last_raw quarantined.
    available.store(false, Ordering::Release);
    for _ in 0..40 {
        if inj_state.lock().unwrap().tracker.active_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    {
        let g = inj_state.lock().unwrap();
        assert_eq!(g.tracker.active_count(), 0);
        assert!(g.release_all_calls >= 1);
    }
    drop(s1);
    tokio::time::sleep(Duration::from_millis(60)).await;

    // 3. Viewer 2 connects while unavailable -> must receive ZERO stale frames.
    let (s2, _) = QuicClient::connect(addr, &fp, &tok, "v2")
        .await
        .expect("v2 connect");
    let stale_attempt =
        tokio::time::timeout(Duration::from_millis(200), s2.video.recv_video_frame()).await;
    assert!(
        stale_attempt.is_err(),
        "Viewer 2 unexpectedly received a stale frame while capture was unavailable"
    );

    // 4. Flip capture available again -> Viewer 2 immediately receives a fresh IDR keyframe.
    available.store(true, Ordering::Release);
    let pkt2 = tokio::time::timeout(Duration::from_secs(3), s2.video.recv_video_frame())
        .await
        .expect("v2 recovered frame timeout")
        .expect("v2 recovered frame");
    assert!(pkt2.header.is_keyframe);
    assert!(pkt2.header.seq > max_s1_seq);

    drop(s2);
    stop.store(true, Ordering::Release);
    let _ = host_task.await;
}

#[tokio::test]
async fn unlock_session_does_not_evict_active_viewer() {
    let available = Arc::new(AtomicBool::new(true));
    let capturer = Box::new(ToggleCapturer {
        width: 128,
        height: 64,
        available: Arc::clone(&available),
        seq: Arc::new(AtomicU64::new(0)),
        emitted_while_available: Arc::new(AtomicU64::new(0)),
    });

    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        capturer,
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        30,
        true,
    )
    .expect("prepare host");

    let addr = prepared.local_addr().expect("addr");
    let fp = prepared.fingerprint().to_string();
    let tok = prepared.pairing_token().to_string();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

    let (mut v1, _) = QuicClient::connect(addr, &fp, &tok, "viewer-keepalive")
        .await
        .expect("v1 connect");
    let first_status = v1.control_rx.recv_control().await.expect("initial HostStatus");
    assert!(matches!(first_status, ControlMsg::HostStatus { locked: false, .. }));

    // Connect isolated unlock helper; must reply cleanly AND keep v1 alive.
    let (mut unl, _) = QuicClient::connect(addr, &fp, &tok, UNLOCK_CLIENT_NAME)
        .await
        .expect("unlock connect");
    unl.control_tx
        .send_control(&ControlMsg::UnlockRequest {
            password: "dummy-password".to_string(),
        })
        .await
        .expect("send unlock");
    let res = tokio::time::timeout(Duration::from_secs(3), unl.control_rx.recv_control())
        .await
        .expect("unlock result timeout")
        .expect("unlock result");
    assert!(matches!(res, ControlMsg::UnlockResult { ok: false, .. }));

    // Active viewer v1 control stream must still respond to Ping!
    v1.control_tx
        .send_control(&ControlMsg::Ping { client_us: 42 })
        .await
        .expect("ping v1");
    let mut got_pong = false;
    for _ in 0..4 {
        let msg = tokio::time::timeout(Duration::from_secs(2), v1.control_rx.recv_control())
            .await
            .expect("v1 pong timeout")
            .expect("v1 ctrl msg");
        if matches!(msg, ControlMsg::Pong { client_us: 42, .. }) {
            got_pong = true;
            break;
        }
    }
    assert!(got_pong, "expected Pong(42) on active viewer v1");

    drop(unl);
    drop(v1);
    stop.store(true, Ordering::Release);
    let _ = host_task.await;
}

#[test]
fn recovery_keyframe_failure_or_older_idr_leaves_the_newest_request_pending() -> Result<()> {
    use localdesk_core::EncodedPacket;
    use localdesk_proto::VideoCodec;

    let packet = |is_keyframe| EncodedPacket {
        header: VideoFrameHeader {
            seq: 1,
            width: 160,
            height: 96,
            codec: VideoCodec::H264,
            chroma: ChromaFormat::Yuv420,
            is_keyframe,
            timestamps: Default::default(),
            payload_len: 1,
        },
        payload: vec![0].into(),
    };
    let counters = HostVideoLink::default();
    assert!(counters.frame_request().needs_keyframe());
    counters.frame_request().complete(packet(true))?;
    assert!(!counters.frame_request().needs_keyframe());
    counters.request_keyframe(KeyframeCause::ExternalPli);
    let in_flight = counters.frame_request();
    assert!(in_flight.needs_keyframe());
    counters.request_keyframe(KeyframeCause::ExternalPli);
    in_flight.complete(packet(true))?;
    assert!(counters.frame_request().needs_keyframe());
    let failed = counters.frame_request();
    assert!(failed.complete(packet(false)).is_err());
    assert!(counters.frame_request().needs_keyframe());
    counters.frame_request().complete(packet(true))?;
    assert!(!counters.frame_request().needs_keyframe());
    counters.frame_request().complete(packet(false))?;
    Ok(())
}

#[tokio::test]
async fn recovery_keyframe_rejects_an_idr_queued_before_a_second_pli() -> Result<()> {
    let mut host = prepare_host_with_capturer(
        "127.0.0.1:0".parse()?,
        Box::new(SyntheticCapturer::new(160, 96)),
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        30,
        true,
    )?;
    let connect = QuicClient::connect(
        host.local_addr()?,
        host.fingerprint(),
        host.pairing_token(),
        "pli",
    );
    let (server, (client, _)) = tokio::try_join!(host.quic_host.accept(), connect)?;
    let counters = Arc::new(HostVideoLink::default());
    let (tx, rx) = tokio::sync::mpsc::channel(2);
    let mut encode = |seq, key| {
        let request = counters.frame_request();
        assert_eq!(request.needs_keyframe(), key);
        let mut frame = host.capturer.next_frame()?.context("synthetic frame")?;
        frame.seq = seq;
        let packet = host.encoder.encode(&frame, key)?;
        assert_eq!(packet.header.is_keyframe, key);
        request.complete(packet)
    };
    // Queue an entire old chain before letting the sender observe the next PLI.
    counters.request_keyframe(KeyframeCause::ExternalPli);
    tx.send(encode(0, true)?).await?;
    tx.send(encode(1, false)?).await?;
    counters.request_keyframe(KeyframeCause::ExternalPli);
    // The queue filled before the sender even began its first write. Neither
    // an ordinary picture nor a requested IDR can consume encoder state yet.
    let (wake, signal) = std::sync::mpsc::sync_channel(2);
    let wake: Arc<dyn localdesk_core::CaptureWake> = Arc::new(TestCaptureWake(wake));
    assert!(counters.reserve_video(&tx, Some(2000), Some(&wake)).is_none());
    assert!(counters.reserve_video(&tx, None, Some(&wake)).is_none());
    assert!(counters.frame_request().needs_keyframe());
    assert!(signal.try_recv().is_err());
    let (mut sent, sender) =
        spawn_video_send_task(server.video, rx, counters.clone(), Arc::default());
    tokio::time::timeout(Duration::from_secs(3), async {
        tx.send(encode(2, true)?).await?;
        // Discarding stale generations must also notify capture, exactly once.
        signal.try_recv()?;
        tx.send(encode(3, false)?).await?;
        drop(tx);
        sender.await?;
        assert!(signal.try_recv().is_err());
        let mut seqs = Vec::new();
        while let Some((header, ..)) = sent.recv().await {
            seqs.push(header.seq);
        }
        assert_eq!(seqs, [2, 3]);
        for seq in seqs {
            assert_eq!(client.video.recv_video_frame().await?.header.seq, seq);
        }
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

#[tokio::test]
async fn repair_interrupts_a_flow_blocked_delta_without_losing_stream_identity() -> Result<()> {
    check_blocked_repair(false, KeyframeCause::ExternalPli, 1).await
}

#[tokio::test]
async fn stopped_delta_before_pli_keeps_session_and_discards_orphans() -> Result<()> {
    check_blocked_repair(true, KeyframeCause::ExternalPli, 1).await
}

#[tokio::test]
async fn internal_reset_cancels_flow_blocked_delta_without_inflating_pli_telemetry() -> Result<()> {
    check_blocked_repair(false, KeyframeCause::InternalReset, 0).await
}

async fn check_blocked_repair(
    peer_stop: bool,
    cause: KeyframeCause,
    expected_pli_requests: u64,
) -> Result<()> {
    let mut host = prepare_host_with_capturer(
        "127.0.0.1:0".parse()?,
        Box::new(SyntheticCapturer::new(160, 96)),
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        60,
        true,
    )?;
    let connect = QuicClient::connect(
        host.local_addr()?,
        host.fingerprint(),
        host.pairing_token(),
        "reset",
    );
    let (server, (client, _)) = tokio::try_join!(host.quic_host.accept(), connect)?;
    let counters = Arc::new(HostVideoLink::default());
    let (tx, rx) = tokio::sync::mpsc::channel(2);
    let (mut sent, sender) =
        spawn_video_send_task(server.video, rx, counters.clone(), Arc::default());
    let mut encode = |key| {
        let frame = host.capturer.next_frame()?.context("capture")?;
        counters
            .frame_request()
            .complete(host.encoder.encode(&frame, key)?)
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        tx.send(encode(true)?).await?;
        assert!(client.video.recv_video_frame().await?.header.is_keyframe);
        // Larger than the stream receive window. Do not drain any part of it.
        let mut blocked = encode(false)?;
        blocked.packet.payload = vec![0; 2 * 1024 * 1024].into();
        tx.send(blocked).await?;
        let mut partial = client.video.accept_video_stream().await?;
        assert_eq!(partial.stream_index(), 1);
        tx.send(encode(false)?).await?;
        if peer_stop {
            partial.stop(0);
            // Wait for the peer stop to reach the writer and for the queued
            // delta to drain before issuing the reliable repair request.
            drop(tx.reserve_many(2).await?);
        }
        counters.request_keyframe(cause);
        tx.send(encode(true)?).await?;
        drop(tx);
        let mut repair = client.video.accept_video_stream().await?;
        assert_eq!(repair.stream_index(), 2);
        let header = repair.read_frame().await?.header;
        assert!(header.is_keyframe);
        assert_eq!(header.seq, 3);
        if !peer_stop {
            assert!(partial.read_frame().await.is_err());
        }
        sender.await?;
        assert_eq!(counters.frames_sent.load(Ordering::Relaxed), 2);
        assert_eq!(counters.last_idr_index(), 2);
        assert_eq!(counters.send_dropped.load(Ordering::Relaxed), 0);
        assert_eq!(counters.snapshot_counters().pli_requests, expected_pli_requests);
        assert_eq!(sent.recv().await.unwrap().0.seq, 0);
        assert_eq!(sent.recv().await.unwrap().0.seq, 3);
        assert!(sent.recv().await.is_none());
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

#[test]
fn internal_reset_frame_request_rejects_non_keyframe_packet() -> Result<()> {
    let link = HostVideoLink::new(12_000);
    let packet = |is_keyframe| localdesk_core::EncodedPacket {
        header: VideoFrameHeader {
            seq: 1,
            width: 160,
            height: 96,
            codec: localdesk_proto::VideoCodec::H264,
            chroma: ChromaFormat::Yuv420,
            is_keyframe,
            timestamps: Default::default(),
            payload_len: 1,
        },
        payload: vec![0].into(),
    };
    link.frame_request().complete(packet(true))?;
    link.request_keyframe(KeyframeCause::InternalReset);
    assert!(link.frame_request().needs_keyframe());
    assert!(link.frame_request().complete(packet(false)).is_err());
    assert!(link.frame_request().needs_keyframe());
    link.frame_request().complete(packet(true))?;
    assert!(!link.frame_request().needs_keyframe());
    assert_eq!(link.snapshot_counters().pli_requests, 0);
    Ok(())
}

#[test]
fn new_host_video_link_demands_initial_idr_with_zero_pli_telemetry() -> Result<()> {
    let link = HostVideoLink::new(12_000);
    let packet = |is_keyframe| localdesk_core::EncodedPacket {
        header: VideoFrameHeader {
            seq: 1,
            width: 160,
            height: 96,
            codec: localdesk_proto::VideoCodec::H264,
            chroma: ChromaFormat::Yuv420,
            is_keyframe,
            timestamps: Default::default(),
            payload_len: 1,
        },
        payload: vec![0].into(),
    };
    assert!(link.frame_request().needs_keyframe());
    assert_eq!(link.snapshot_counters().pli_requests, 0);
    assert!(link.frame_request().complete(packet(false)).is_err());
    assert!(link.frame_request().needs_keyframe());
    link.frame_request().complete(packet(true))?;
    assert!(!link.frame_request().needs_keyframe());
    link.request_keyframe(KeyframeCause::InternalReset);
    assert!(link.frame_request().needs_keyframe());
    assert_eq!(link.snapshot_counters().pli_requests, 0);
    assert!(link.frame_request().complete(packet(false)).is_err());
    assert!(link.frame_request().needs_keyframe());
    link.frame_request().complete(packet(true))?;
    assert!(!link.frame_request().needs_keyframe());
    link.frame_request().complete(packet(false))?;
    Ok(())
}

#[test]
fn host_telemetry_and_delivery_l1_boundary_fitness() {
    let telemetry = include_str!("telemetry.rs");
    for forbidden in [
        "VideoSender",
        "tokio::spawn",
        "SendPressure",
        "FrameRequest",
        "PendingWrite",
        "send_video_frame_until",
        "RateSnapshot",
    ] {
        assert!(!telemetry.contains(forbidden), "telemetry.rs contains {forbidden}");
    }
    let delivery = include_str!("delivery.rs");
    assert!(!delivery.contains("pub keyframe:"));
    assert!(!delivery.contains("keyframe: AtomicBool"));
}

#[tokio::test]
async fn recovery_keyframe_replays_static_capture_after_each_accepted_request() -> Result<()> {
    use crate::pli::PliRequest;

    let prepared = prepare_host_with_capturer(
        "127.0.0.1:0".parse()?,
        Box::new(MockSuspendCapturer {
            active_transitions: Arc::default(),
            frames_emitted_while_paused: Arc::default(),
            paused_flag: Arc::default(),
            static_after_first: true,
            emitted: 0,
        }),
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        60,
        true,
    )?;
    let addr = prepared.local_addr()?;
    let fingerprint = prepared.fingerprint().to_owned();
    let token = prepared.pairing_token().to_owned();
    let stop = Arc::new(AtomicBool::new(false));
    let host = tokio::spawn(serve_single_session(prepared, stop.clone()));
    let (mut client, _) = QuicClient::connect(addr, &fingerprint, &token, "idle-pli").await?;
    let timeout = Duration::from_secs(3);
    let result = tokio::time::timeout(timeout, async {
        let initial = client.video.recv_video_frame().await?.header;
        for (i, request) in [PliRequest::ReorderStall, PliRequest::UserKey].iter().enumerate() {
            client.control_tx.send_control(&request.message()).await?;
            let replay = client.video.recv_video_frame().await?.header;
            assert!(replay.is_keyframe);
            assert_eq!(replay.seq, initial.seq + i as u64 + 1);
            assert_eq!(replay.timestamps.capture_us, initial.timestamps.capture_us);
        }
        Ok::<_, anyhow::Error>(())
    })
    .await;
    client.close("done");
    stop.store(true, Ordering::Release);
    tokio::time::timeout(timeout, host).await???;
    result.context("no cached recovery IDR")?
}

#[test]
fn throttle_coalesces_numbered_and_legacy_requests_to_the_latest() {
    let mut throttle = PliThrottle::default();
    let t = Instant::now();
    let due = t + Duration::from_millis(250);
    assert_eq!(throttle.admit(PliOrigin::Recovery, t, 0), Admission::Send);
    assert_eq!(throttle.admit(PliOrigin::Recovery, t, 0), Admission::Deferred);
    assert_eq!(throttle.deadline(), Some(due));
    for i in [3, 8, 6] {
        assert_eq!(throttle.admit(PliOrigin::FailedStream(i), t, 0), Admission::Deferred);
    }
    assert_eq!(throttle.deadline(), Some(due));
    assert!(!throttle.retry_due(due - Duration::from_millis(1), 8));
    assert!(throttle.retry_due(due, 8));
    assert!(!throttle.retry_due(due, 8));
    assert!(throttle.deadline().is_none());
    assert_eq!(throttle.admit(PliOrigin::FailedStream(9), due, 0), Admission::Deferred);
    let next = due + Duration::from_millis(250);
    assert!(!throttle.retry_due(next, 10), "already repaired");
    assert!(throttle.deadline().is_none());
    assert_eq!(throttle.admit(PliOrigin::Recovery, next, 0), Admission::Send);
    assert_eq!(throttle.admit(PliOrigin::FailedStream(11), next, 0), Admission::Deferred);
    assert_eq!(throttle.admit(PliOrigin::User, next, 0), Admission::Send);
    assert!(throttle.deadline().is_none());
}

#[test]
fn pli_throttle_limits_bursts_and_allows_user_override() {
    let mut throttle = PliThrottle::default();
    let t0 = Instant::now();
    assert_eq!(throttle.admit(PliOrigin::Recovery, t0, 0), Admission::Send);
    assert_eq!(throttle.admit(PliOrigin::Recovery, t0 + Duration::from_millis(50), 0), Admission::Deferred);
    assert_eq!(throttle.admit(PliOrigin::Recovery, t0 + Duration::from_millis(200), 0), Admission::Deferred);
    // Manual user request (`user ...`) always bypasses throttle.
    assert_eq!(throttle.admit(PliOrigin::User, t0 + Duration::from_millis(210), 0), Admission::Send);
    // Cooldown window restarts from the accepted user request.
    assert_eq!(throttle.admit(PliOrigin::Recovery, t0 + Duration::from_millis(300), 0), Admission::Deferred);
    assert_eq!(throttle.admit(PliOrigin::Recovery, t0 + Duration::from_millis(470), 0), Admission::Send);
}

#[tokio::test]
async fn bug7_bad_token_does_not_block_valid_viewer_connect() {
    let capturer = Box::new(ToggleCapturer {
        width: 128,
        height: 64,
        available: Arc::new(AtomicBool::new(true)),
        seq: Arc::new(AtomicU64::new(0)),
        emitted_while_available: Arc::new(AtomicU64::new(0)),
    });
    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        capturer,
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        30,
        true,
    )
    .expect("prepare host");
    let addr = prepared.local_addr().unwrap();
    let fp = prepared.fingerprint().to_string();
    let tok = prepared.pairing_token().to_string();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

    // Concurrently hammer invalid token handshakes while valid viewer connects.
    let mut bad_tasks = Vec::new();
    for i in 0..3 {
        let fp_c = fp.clone();
        bad_tasks.push(tokio::spawn(async move {
            QuicClient::connect(addr, &fp_c, "wrong-token-000", &format!("bad-{i}")).await
        }));
    }
    let (good, _) = tokio::time::timeout(
        Duration::from_secs(3),
        QuicClient::connect(addr, &fp, &tok, "valid-viewer"),
    )
    .await
    .expect("valid viewer connect timeout")
    .expect("valid viewer connect");
    let pkt = tokio::time::timeout(Duration::from_secs(3), good.video.recv_video_frame())
        .await
        .expect("first frame timeout")
        .expect("first frame");
    assert!(pkt.header.is_keyframe);
    for t in bad_tasks {
        assert!(t.await.unwrap().is_err());
    }

    drop(good);
    stop.store(true, Ordering::Release);
    let _ = host_task.await;
}

struct TestCaptureWake(std::sync::mpsc::SyncSender<()>);
impl localdesk_core::CaptureWake for TestCaptureWake {
    fn wake(&self) {
        let _ = self.0.try_send(());
    }
}

#[test]
fn blocked_writer_keeps_last_slot_for_repair_or_final_update_without_rtt() {
    let counters = HostVideoLink::new(12_000);
    let (tx, _rx) = tokio::sync::mpsc::channel(2);
    let pending = counters.begin_write(Instant::now() - Duration::from_millis(30), 24_000);
    let first = counters.reserve_video(&tx, Some(12_000), None).unwrap();
    assert!(counters.reserve_video(&tx, Some(12_000), None).is_none());
    assert_eq!(tx.capacity(), 1);
    assert!(counters.reserve_video(&tx, None, None).is_some());
    drop(pending);
    assert!(counters.reserve_video(&tx, Some(12_000), None).is_some());
    drop(first);
}

#[test]
fn soft_pressure_wakes_once_on_completion_unless_superseded() {
    let counters = HostVideoLink::default();
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let (wake, signal) = std::sync::mpsc::sync_channel(2);
    let wake: Arc<dyn localdesk_core::CaptureWake> = Arc::new(TestCaptureWake(wake));
    let reserve = |rate| counters.reserve_video(&tx, rate, Some(&wake));
    for supersede in [false, true] {
        let now = Instant::now();
        counters.lock_pressure().rtt = Some((now, 9_000));
        let pending = counters.begin_write(now - Duration::from_millis(10), 24_000);
        assert!(reserve(Some(12_000)).is_none());
        assert!(reserve(Some(12_000)).is_none());
        assert_eq!(tx.capacity(), 1);
        assert!(signal.try_recv().is_err());
        if supersede {
            assert!(reserve(None).is_some());
        }
        drop(pending);
        assert_eq!(signal.try_iter().count(), usize::from(!supersede));
    }
    drop(rx);
    assert!(reserve(None).is_none());
    assert!(signal.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stalled_send_delivers_last_update_once_when_capture_goes_idle() -> Result<()> {
    const LAST: u64 = 12;
    struct FiniteCapture {
        source: SyntheticCapturer,
        last_us: Option<u64>,
        idle: Option<tokio::sync::oneshot::Sender<u64>>,
        wake: Arc<TestCaptureWake>,
        signal: std::sync::mpsc::Receiver<()>,
    }
    impl ScreenCapturer for FiniteCapture {
        fn capture_waker(&self) -> Option<Arc<dyn localdesk_core::CaptureWake>> {
            Some(self.wake.clone())
        }

        fn resolution(&self) -> (u32, u32) {
            self.source.resolution()
        }

        fn next_frame(&mut self) -> Result<Option<RawFrame>> {
            if let Some(ts) = self.last_us {
                if let Some(idle) = self.idle.take() {
                    // Ignore any session startup notification.
                    let _ = self.signal.try_recv();
                    let _ = idle.send(ts);
                    // A real Wayland wait times out after 50 ms. Require the
                    // notification itself, independent of scheduler timing.
                    self.signal.recv_timeout(Duration::from_secs(1))
                        .context("sender freed space without waking capture")?;
                }
                return Ok(None);
            }
            let frame = self.source.next_frame()?.expect("synthetic frame");
            if frame.seq == LAST {
                self.last_us = Some(frame.capture_us);
            }
            Ok(Some(frame))
        }
    }

    let (idle, idle_rx) = tokio::sync::oneshot::channel();
    let (wake, signal) = std::sync::mpsc::sync_channel(1);
    let inj_state = Arc::new(Mutex::new(MockInjectorState {
        tracker: InputStateTracker::new(),
        release_all_calls: 0,
    }));
    let prepared = prepare_host_with_capturer(
        "127.0.0.1:0".parse()?,
        Box::new(FiniteCapture {
            source: SyntheticCapturer::new(320, 180),
            last_us: None,
            idle: Some(idle),
            wake: Arc::new(TestCaptureWake(wake)),
            signal,
        }),
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        60,
        true,
    )?.with_injector(Some(Box::new(MockInjector { state: inj_state.clone() })));
    let addr = prepared.local_addr()?;
    let fp = prepared.fingerprint().to_owned();
    let token = prepared.pairing_token().to_owned();
    let stop = Arc::new(AtomicBool::new(false));
    let host = tokio::spawn(serve_single_session(prepared, stop.clone()));
    let (mut client, _) = QuicClient::connect(addr, &fp, &token, "static-tail").await?;

    // Withhold stream credit until the last capture has passed the full send queue.
    let timeout = Duration::from_secs(2);
    let observed = tokio::time::timeout(timeout, async {
        let last_us = idle_rx.await?;
        // Both edges must reach the injector before we return any video credit.
        for pressed in [true, false] {
            client.control_tx.send_control(&ControlMsg::Input(InputEvent::Key {
                scancode: 0x04, pressed,
            })).await?;
            while inj_state.lock().unwrap().tracker.active_count() != usize::from(pressed) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        let mut seqs = Vec::new();
        let last = loop {
            let header = client.video.recv_video_frame().await?.header;
            seqs.push(header.seq);
            if header.seq == LAST {
                break header;
            }
        };
        let extra = tokio::time::timeout(
            Duration::from_millis(100),
            client.video.recv_video_frame(),
        )
        .await;
        Ok::<_, anyhow::Error>((seqs, last, last_us, extra))
    })
    .await;
    client.close("done");
    stop.store(true, Ordering::Release);
    tokio::time::timeout(timeout, host).await???;
    let (seqs, last, last_us, extra) = observed.context("static update timed out")??;
    assert_eq!(last.timestamps.capture_us, last_us);
    assert!(!last.is_keyframe, "ordinary update forced a keyframe");
    assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(seqs.len() < LAST as usize + 1, "send stall did not shed any frames");
    assert!(extra.is_err(), "duplicate update on static desktop");
    Ok(())
}

#[tokio::test]
async fn bug8_and_26_static_disconnect_and_stalled_send_release_keys_fast() {
    struct ControllableStaticCapturer {
        width: u32,
        height: u32,
        emit_remaining: Arc<AtomicU64>,
        seq: u64,
    }
    impl ScreenCapturer for ControllableStaticCapturer {
        fn resolution(&self) -> (u32, u32) {
            (self.width, self.height)
        }
        fn next_frame(&mut self) -> Result<Option<RawFrame>> {
            if self.emit_remaining.try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                if v > 0 { Some(v - 1) } else { None }
            }).is_ok() {
                let s = self.seq;
                self.seq += 1;
                let len = (self.width * self.height * 4) as usize;
                return Ok(Some(RawFrame {
                    seq: s,
                    width: self.width,
                    height: self.height,
                    stride: self.width * 4,
                    format: PixelFormat::Bgra,
                    data: vec![((s % 200) + 10) as u8; len],
                    dirty_rects: Vec::new(),
                    capture_us: unix_now_us(),
                }));
            }
            thread::sleep(Duration::from_millis(5));
            Ok(None)
        }
    }

    let emit_remaining = Arc::new(AtomicU64::new(1));
    let capturer = Box::new(ControllableStaticCapturer {
        width: 128,
        height: 64,
        emit_remaining: Arc::clone(&emit_remaining),
        seq: 0,
    });
    let inj_state = Arc::new(Mutex::new(MockInjectorState {
        tracker: InputStateTracker::new(),
        release_all_calls: 0,
    }));
    let injector = Box::new(MockInjector {
        state: Arc::clone(&inj_state),
    });
    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        capturer,
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        60,
        false,
    )
    .expect("prepare host")
    .with_injector(Some(injector));

    let addr = prepared.local_addr().unwrap();
    let fp = prepared.fingerprint().to_string();
    let tok = prepared.pairing_token().to_string();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

    // Bug #8: Hold key during static screen (`Ok(None)`), disconnect, verify release < 500ms.
    let (mut s1, _) = QuicClient::connect(addr, &fp, &tok, "static-v1")
        .await
        .expect("v1 connect");
    let _ = tokio::time::timeout(Duration::from_secs(3), s1.video.recv_video_frame())
        .await
        .expect("v1 initial frame")
        .expect("v1 frame");
    s1.control_tx
        .send_control(&ControlMsg::Input(InputEvent::Key {
            scancode: 0x04,
            pressed: true,
        }))
        .await
        .unwrap();
    for _ in 0..40 {
        if inj_state.lock().unwrap().tracker.active_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(inj_state.lock().unwrap().tracker.active_count(), 1);
    let disc_start = Instant::now();
    drop(s1);
    while disc_start.elapsed() < Duration::from_millis(500) {
        if inj_state.lock().unwrap().tracker.active_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        inj_state.lock().unwrap().tracker.active_count(),
        0,
        "Bug #8: held key must release within 500ms on static screen disconnect"
    );

    // Bug #26: flood frames while viewer stops draining video channel (stalled send), then disconnect.
    let (mut s2, _) = QuicClient::connect(addr, &fp, &tok, "stalled-v2")
        .await
        .expect("v2 connect");
    emit_remaining.store(500, Ordering::Release);
    s2.control_tx
        .send_control(&ControlMsg::Input(InputEvent::Key {
            scancode: 0x05,
            pressed: true,
        }))
        .await
        .unwrap();
    for _ in 0..40 {
        if inj_state.lock().unwrap().tracker.active_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(inj_state.lock().unwrap().tracker.active_count(), 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let stall_disc_start = Instant::now();
    drop(s2);
    while stall_disc_start.elapsed() < Duration::from_millis(500) {
        if inj_state.lock().unwrap().tracker.active_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        inj_state.lock().unwrap().tracker.active_count(),
        0,
        "Bug #26: control channel must not starve key release when video send stalls"
    );

    stop.store(true, Ordering::Release);
    let _ = host_task.await;
}

#[tokio::test]
async fn bug9_takeover_barrier_mid_next_frame_preserves_idr_for_new_viewer() {
    struct BarrierCapturer {
        arm_barrier: Arc<AtomicBool>,
        entered: Arc<AtomicBool>,
        release: Arc<AtomicBool>,
        return_some: Arc<AtomicBool>,
        seq: u64,
    }
    impl ScreenCapturer for BarrierCapturer {
        fn resolution(&self) -> (u32, u32) {
            (128, 64)
        }
        fn next_frame(&mut self) -> Result<Option<RawFrame>> {
            if self.arm_barrier.swap(false, Ordering::AcqRel) {
                self.entered.store(true, Ordering::Release);
                while !self.release.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(2));
                }
                self.entered.store(false, Ordering::Release);
                self.release.store(false, Ordering::Release);
                if !self.return_some.load(Ordering::Acquire) {
                    return Ok(None);
                }
            }
            let s = self.seq;
            self.seq += 1;
            Ok(Some(RawFrame {
                seq: s,
                width: 128,
                height: 64,
                stride: 128 * 4,
                format: PixelFormat::Bgra,
                data: vec![((s % 200) + 15) as u8; 128 * 64 * 4],
                dirty_rects: Vec::new(),
                capture_us: unix_now_us(),
            }))
        }
    }

    let arm = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let return_some = Arc::new(AtomicBool::new(true));
    let capturer = Box::new(BarrierCapturer {
        arm_barrier: Arc::clone(&arm),
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        return_some: Arc::clone(&return_some),
        seq: 0,
    });
    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        capturer,
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        30,
        true,
    )
    .expect("prepare host");
    let addr = prepared.local_addr().unwrap();
    let fp = prepared.fingerprint().to_string();
    let tok = prepared.pairing_token().to_string();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

    let (v1, _) = QuicClient::connect(addr, &fp, &tok, "v1").await.unwrap();
    let p1 = tokio::time::timeout(Duration::from_secs(3), v1.video.recv_video_frame())
        .await
        .unwrap()
        .unwrap();
    assert!(p1.header.is_keyframe);

    // Phase A: Takeover occurs mid-next_frame() when next_frame() returns Ok(Some).
    return_some.store(true, Ordering::Release);
    arm.store(true, Ordering::Release);
    for _ in 0..100 {
        if entered.load(Ordering::Acquire) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(entered.load(Ordering::Acquire));
    let (mut v2, _) = QuicClient::connect(addr, &fp, &tok, "v2").await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), v2.control_rx.recv_control())
        .await
        .unwrap()
        .unwrap();
    release.store(true, Ordering::Release);
    let p2 = tokio::time::timeout(Duration::from_secs(3), v2.video.recv_video_frame())
        .await
        .unwrap()
        .unwrap();
    assert!(p2.header.is_keyframe, "v2 must receive fresh IDR after Ok(Some) takeover");

    // Phase B: Takeover occurs mid-next_frame() when next_frame() returns Ok(None).
    return_some.store(false, Ordering::Release);
    arm.store(true, Ordering::Release);
    for _ in 0..100 {
        if entered.load(Ordering::Acquire) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(entered.load(Ordering::Acquire));
    let (mut v3, _) = QuicClient::connect(addr, &fp, &tok, "v3").await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), v3.control_rx.recv_control())
        .await
        .unwrap()
        .unwrap();
    release.store(true, Ordering::Release);
    let p3 = tokio::time::timeout(Duration::from_secs(3), v3.video.recv_video_frame())
        .await
        .unwrap()
        .unwrap();
    assert!(
        p3.header.is_keyframe,
        "v3 must receive fresh IDR from last_raw even when next_frame returns Ok(None)"
    );

    drop(v1);
    drop(v2);
    drop(v3);
    stop.store(true, Ordering::Release);
    let _ = host_task.await;
}

#[tokio::test]
async fn bug15_unlock_coordinator_cooldown_and_password_scrub() {
    let mut storage = String::from("test-口令");
    let len = storage.len();
    drop(PasswordScrub(&mut storage));
    assert_eq!(storage.as_bytes(), vec![0; len]);

    let coord = UnlockCoordinator::new();
    let empty = coord.unlock_with(String::new(), |_| Box::pin(async { Ok(()) })).await;
    assert!(matches!(empty, ControlMsg::UnlockResult { ok: false, .. }));

    let calls = Arc::new(AtomicU64::new(0));
    let c1 = Arc::clone(&calls);
    let r1 = coord
        .unlock_with("bad".to_string(), move |_| {
            Box::pin(async move {
                c1.fetch_add(1, Ordering::Relaxed);
                Err(UnlockPrecheck::Failed("wrong password".into()))
            })
        })
        .await;
    assert!(matches!(r1, ControlMsg::UnlockResult { ok: false, .. }));

    // Immediate retry within 1s must be rejected by cooldown without invoking attempt().
    let c2 = Arc::clone(&calls);
    let r2 = coord
        .unlock_with("bad2".to_string(), move |_| {
            Box::pin(async move {
                c2.fetch_add(1, Ordering::Relaxed);
                Ok(())
            })
        })
        .await;
    match r2 {
        ControlMsg::UnlockResult { ok, message } => {
            assert!(!ok);
            assert!(message.contains("rate limited"));
        }
        _ => panic!("expected UnlockResult"),
    }
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[test]
fn bug18_prop_continuous_redraw_pacer_500_seeds_never_compounds_drift() {
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let mut next_u64 = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    let interval = Duration::from_micros(16_666);
    let t0 = Instant::now();
    for _seed in 0..500 {
        let mut pacer = ContinuousRedrawPacer::new(interval);
        let mut now = t0;
        // First frame after idle or forced IDR has 0 sleep.
        assert_eq!(pacer.sleep_duration(now, false, false), None);

        for _step in 0..40 {
            let encode_start = now;
            let encode_us = (next_u64() % 22_000) + 500;
            pacer.mark_encoded(encode_start);
            now += Duration::from_micros(encode_us);

            // Bypass cases never sleep.
            assert_eq!(pacer.sleep_duration(now, true, false), None);
            assert_eq!(pacer.sleep_duration(now, false, true), None);

            let sleep = pacer.sleep_duration(now, false, false);
            if Duration::from_micros(encode_us) >= interval {
                assert_eq!(sleep, None);
            } else {
                let s = sleep.expect("expected residual pace sleep");
                assert_eq!(s + Duration::from_micros(encode_us), interval);
                now += s;
            }
        }
    }
}

#[test]
fn frame_pace_anchor_subtracts_capture_overhead_and_clamps() {
    let interval = Duration::from_micros(16_666);
    let tick_start = Instant::now();
    let encode_start = tick_start + Duration::from_millis(5);
    // Suppose DXGI AcquireNextFrame->Map->memcpy took 4 ms before encode_start.
    let anchor = frame_pace_anchor(encode_start, tick_start + Duration::from_millis(1), interval);
    assert_eq!(encode_start.duration_since(anchor), Duration::from_millis(4));

    // With 4 ms capture + 8 ms encode = 12 ms total, residual sleep should be ~4.666 ms
    // so full cycle stays at 60 fps instead of 5ms + 16.666ms = 46 fps.
    let mut pacer = ContinuousRedrawPacer::new(interval);
    pacer.mark_encoded(anchor);
    let after_encode = encode_start + Duration::from_millis(8);
    let sleep = pacer
        .sleep_duration(after_encode, false, false)
        .expect("expected residual sleep");
    assert_eq!(
        Duration::from_millis(4) + Duration::from_millis(8) + sleep,
        interval
    );

    // Extreme/skewed timestamps clamp safely to frame_interval (never panic).
    let clamped =
        frame_pace_anchor(encode_start + Duration::from_secs(4), tick_start, interval);
    assert_eq!(
        (encode_start + Duration::from_secs(4)).duration_since(clamped),
        interval
    );
}

#[tokio::test]
async fn bug19_mid_session_resize_updates_stream_info_releases_keys_and_emits_idr() {
    struct ResizeCapturer {
        phase: Arc<AtomicBool>, // false -> 128x64, true -> 160x96
        seq: u64,
    }
    impl ScreenCapturer for ResizeCapturer {
        fn resolution(&self) -> (u32, u32) {
            if self.phase.load(Ordering::Acquire) {
                (160, 96)
            } else {
                (128, 64)
            }
        }
        fn next_frame(&mut self) -> Result<Option<RawFrame>> {
            let (w, h) = self.resolution();
            let s = self.seq;
            self.seq += 1;
            Ok(Some(RawFrame {
                seq: s,
                width: w,
                height: h,
                stride: w * 4,
                format: PixelFormat::Bgra,
                data: vec![((s % 200) + 10) as u8; (w * h * 4) as usize],
                dirty_rects: Vec::new(),
                capture_us: unix_now_us(),
            }))
        }
    }

    let phase = Arc::new(AtomicBool::new(false));
    let capturer = Box::new(ResizeCapturer {
        phase: Arc::clone(&phase),
        seq: 0,
    });
    let inj_state = Arc::new(Mutex::new(MockInjectorState {
        tracker: InputStateTracker::new(),
        release_all_calls: 0,
    }));
    let injector = Box::new(MockInjector {
        state: Arc::clone(&inj_state),
    });
    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        capturer,
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        30,
        true,
    )
    .expect("prepare host")
    .with_injector(Some(injector));

    let addr = prepared.local_addr().unwrap();
    let fp = prepared.fingerprint().to_string();
    let tok = prepared.pairing_token().to_string();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

    let (mut s1, w1) = QuicClient::connect(addr, &fp, &tok, "resize-v1").await.unwrap();
    assert!(matches!(
        w1,
        ControlMsg::Welcome {
            width: 128,
            height: 64,
            ..
        }
    ));
    s1.control_tx
        .send_control(&ControlMsg::Input(InputEvent::Key {
            scancode: 0x04,
            pressed: true,
        }))
        .await
        .unwrap();
    for _ in 0..40 {
        if inj_state.lock().unwrap().tracker.active_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(inj_state.lock().unwrap().tracker.active_count(), 1);

    // Trigger resolution change 128x64 -> 160x96 mid-session.
    phase.store(true, Ordering::Release);
    let mut resized_idr = None;
    for _ in 0..30 {
        let pkt = tokio::time::timeout(Duration::from_secs(2), s1.video.recv_video_frame())
            .await
            .unwrap()
            .unwrap();
        if pkt.header.width == 160 && pkt.header.height == 96 && pkt.header.is_keyframe {
            resized_idr = Some(pkt);
            break;
        }
    }
    assert!(resized_idr.is_some(), "expected 160x96 IDR after resize");
    assert_eq!(inj_state.lock().unwrap().tracker.active_count(), 0);
    assert!(inj_state.lock().unwrap().release_all_calls >= 1);

    let (s2, w2) = QuicClient::connect(addr, &fp, &tok, "resize-v2").await.unwrap();
    assert!(matches!(
        w2,
        ControlMsg::Welcome {
            width: 160,
            height: 96,
            ..
        }
    ));

    drop(s1);
    drop(s2);
    stop.store(true, Ordering::Release);
    let _ = host_task.await;
}

#[test]
fn bug21_stats_truncated_tracks_overflow_accurately() {
    let meta = HostTelemetryMeta {
        width: 1920,
        height: 1080,
        chroma: ChromaFormat::Yuv420,
        encoder: "x264".into(),
    };
    let counters = Arc::new(HostVideoLink::default());
    let mut rec = HostTelemetryRecorder::new(
        1,
        "persistent",
        "127.0.0.1:0".into(),
        meta,
        counters,
        QuicStatsSnapshot::default(),
    );
    // Push 650 frames: exceeds window_stats capacity (600) but fits session_stats (36,000).
    for seq in 0..650u64 {
        let hdr = VideoFrameHeader {
            seq,
            is_keyframe: seq == 0,
            width: 1920,
            height: 1080,
            codec: localdesk_proto::VideoCodec::H264,
            chroma: ChromaFormat::Yuv420,
            payload_len: 4096,
            timestamps: localdesk_proto::FrameTimestamps {
                capture_us: 1000 + seq * 16_666,
                encode_done_us: 3000 + seq * 16_666,
                send_us: 3500 + seq * 16_666,
                recv_us: 0,
                decode_done_us: 0,
                present_us: 0,
            },
        };
        rec.record_sent_header(&hdr, 4096, 3600 + seq * 16_666);
    }
    let win_sum = rec.build_summary(
        "interval",
        5000,
        5000,
        SentVideoStats {
            frames: rec.win_frames,
            bytes: rec.win_bytes,
            idr: rec.win_idr,
            stats: &rec.window_stats,
        },
        HostCounterSnapshot::default(),
        QuicStatsSnapshot::default(),
    );
    assert_eq!(win_sum.stats_samples, 600);
    assert!(win_sum.stats_truncated);

    let ses_sum = rec.build_summary(
        "session_end",
        5000,
        5000,
        SentVideoStats {
            frames: rec.tot_frames,
            bytes: rec.tot_bytes,
            idr: rec.tot_idr,
            stats: &rec.session_stats,
        },
        HostCounterSnapshot::default(),
        QuicStatsSnapshot::default(),
    );
    assert_eq!(ses_sum.stats_samples, 650);
    assert!(!ses_sum.stats_truncated);
}

#[test]
fn bug24_is_host_control_proto_error_classifies_proto_vs_disconnect() {
    let proto_err: anyhow::Error = localdesk_proto::ProtoError::FrameTooLarge {
        len: 999999,
        max_len: 1024,
    }
    .into();
    assert!(is_host_control_proto_error(&proto_err.context("reading input")));
    for context in ["decode control message", "wait exceeds maximum", "peer closed"] {
        let timeout = std::io::Error::from(std::io::ErrorKind::TimedOut);
        assert!(!is_host_control_proto_error(&anyhow::Error::new(timeout).context(context)));
    }
}

#[test]
fn compute_host_status_maps_unattended_availability_states() {
    assert_eq!(
        compute_host_status(CaptureAvailabilityState::Ready, true),
        (false, false)
    );
    assert_eq!(
        compute_host_status(CaptureAvailabilityState::Locked, true),
        (true, true)
    );
    assert_eq!(
        compute_host_status(CaptureAvailabilityState::Locked, false),
        (true, false)
    );
    assert_eq!(
        compute_host_status(CaptureAvailabilityState::PortalNotReady, true),
        (true, false)
    );
    assert_eq!(
        compute_host_status(CaptureAvailabilityState::ConsentRequired, true),
        (true, false)
    );
}

struct StateCapturer {
    width: u32,
    height: u32,
    state: Arc<AtomicU8>,
    seq: Arc<AtomicU64>,
}

impl ScreenCapturer for StateCapturer {
    fn resolution(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn is_available(&self) -> bool {
        self.availability_state() == CaptureAvailabilityState::Ready
    }

    fn availability_state(&self) -> CaptureAvailabilityState {
        CaptureAvailabilityState::from_u8(self.state.load(Ordering::Acquire))
    }

    fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        if !self.is_available() {
            return Ok(None);
        }
        let seq = self.seq.fetch_add(1, Ordering::AcqRel);
        if seq > 0 {
            return Ok(None);
        }
        let len = (self.width * self.height * 4) as usize;
        Ok(Some(RawFrame {
            seq,
            width: self.width,
            height: self.height,
            stride: self.width * 4,
            format: PixelFormat::Bgra,
            data: vec![64; len],
            dirty_rects: Vec::new(),
            capture_us: unix_now_us(),
        }))
    }
}

#[tokio::test]
async fn host_status_updates_across_consent_required_and_ready_transitions() {
    let cap_state = Arc::new(AtomicU8::new(CaptureAvailabilityState::ConsentRequired as u8));
    let capturer = StateCapturer {
        width: 320,
        height: 240,
        state: Arc::clone(&cap_state),
        seq: Arc::new(AtomicU64::new(0)),
    };
    let prepared = prepare_host_with_capturer(
        "127.0.0.1:0".parse().unwrap(),
        Box::new(capturer),
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        30,
        true,
    )
    .expect("prepare host");
    let addr = prepared.local_addr().expect("local addr");
    let fp = prepared.fingerprint().to_string();
    let tok = prepared.pairing_token().to_string();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move {
        serve_sessions(prepared, stop_host).await.expect("serve host");
    });

    let (client, _) = QuicClient::connect(addr, &fp, &tok, "state-viewer")
        .await
        .expect("connect");
    let mut ctrl_rx = client.control_rx;

    let msg1 = tokio::time::timeout(Duration::from_secs(3), ctrl_rx.recv_control())
        .await
        .expect("initial status timeout")
        .expect("initial status");
    assert!(matches!(
        msg1,
        ControlMsg::HostStatus {
            locked: true,
            can_unlock: false
        }
    ));

    cap_state.store(CaptureAvailabilityState::Ready as u8, Ordering::Release);
    let mut saw_ready = false;
    for _ in 0..10 {
        if let Ok(Ok(msg)) =
            tokio::time::timeout(Duration::from_secs(2), ctrl_rx.recv_control()).await
        {
            if matches!(
                msg,
                ControlMsg::HostStatus {
                    locked: false,
                    can_unlock: false
                }
            ) {
                saw_ready = true;
                break;
            }
        }
    }
    assert!(saw_ready, "viewer did not observe HostStatus locked=false after Ready");

    stop.store(true, Ordering::Release);
    let _ = tokio::time::timeout(Duration::from_secs(3), host_task).await;
}

struct MockSwitchCapturer {
    specs: Vec<(String, u32, u32, u8)>,
    active: usize,
    seq: u64,
}

impl ScreenCapturer for MockSwitchCapturer {
    fn resolution(&self) -> (u32, u32) {
        let s = &self.specs[self.active];
        (s.1, s.2)
    }

    fn monitors(&self) -> (Vec<localdesk_core::CaptureMonitor>, usize) {
        let list = self
            .specs
            .iter()
            .enumerate()
            .map(|(i, (name, w, h, _))| localdesk_core::CaptureMonitor {
                index: i,
                name: name.clone(),
                width: *w,
                height: *h,
                is_primary: i == 0,
            })
            .collect();
        (list, self.active)
    }

    fn switch_monitor(&mut self, index: usize) -> Result<bool> {
        if index >= self.specs.len() {
            anyhow::bail!("monitor index {index} out of range");
        }
        if index == self.active {
            return Ok(false);
        }
        self.active = index;
        // Intentionally reset per-stream seq to 0 (mimics PipeWire StreamRc recreate)
        // to verify Host guarantees monotonic video frame seq across switches.
        self.seq = 0;
        Ok(true)
    }

    fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        let (_, w, h, fill) = self.specs[self.active];
        let len = (w * h * 4) as usize;
        let seq = self.seq;
        self.seq += 1;
        Ok(Some(RawFrame {
            seq,
            width: w,
            height: h,
            stride: w * 4,
            format: PixelFormat::Bgra,
            data: vec![fill; len],
            dirty_rects: Vec::new(),
            capture_us: unix_now_us(),
        }))
    }
}

#[tokio::test]
async fn host_monitor_switch_releases_keys_emits_idr_and_broadcasts_list() {
    let capturer = MockSwitchCapturer {
        specs: vec![
            ("MON-A".to_string(), 160, 120, 30),
            ("MON-B-SAME".to_string(), 160, 120, 180),
            ("MON-C-RESIZE".to_string(), 320, 180, 220),
        ],
        active: 0,
        seq: 0,
    };
    let inj_state = Arc::new(Mutex::new(MockInjectorState {
        tracker: InputStateTracker::new(),
        release_all_calls: 0,
    }));
    let injector = MockInjector {
        state: Arc::clone(&inj_state),
    };
    let prepared = prepare_host_with_capturer(
        "127.0.0.1:0".parse().unwrap(),
        Box::new(capturer),
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        60,
        true,
    )
    .expect("prepare host")
    .with_injector(Some(Box::new(injector)));

    let addr = prepared.local_addr().expect("local addr");
    let fp = prepared.fingerprint().to_string();
    let tok = prepared.pairing_token().to_string();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move {
        serve_sessions(prepared, stop_host).await.expect("serve host");
    });

    let (client, _) = QuicClient::connect(addr, &fp, &tok, "mon-viewer")
        .await
        .expect("connect");
    let mut control_tx = client.control_tx;
    let mut ctrl_rx = client.control_rx;
    let video_rx = client.video;

    let mut saw_init = false;
    for _ in 0..8 {
        if let Ok(Ok(ControlMsg::MonitorList { monitors, active_index })) =
            tokio::time::timeout(Duration::from_secs(2), ctrl_rx.recv_control()).await
        {
            assert_eq!(monitors.len(), 3);
            assert_eq!(active_index, 0);
            saw_init = true;
            break;
        }
    }
    assert!(saw_init, "expected initial MonitorList");

    let init_pkt = tokio::time::timeout(Duration::from_secs(2), video_rx.recv_video_frame())
        .await
        .expect("init video timeout")
        .expect("init video pkt");
    let pre_switch_seq = init_pkt.header.seq;

    // Hold a modifier key before switching, then verify ReleaseAll runs on switch.
    control_tx
        .send_control(&ControlMsg::Input(InputEvent::Key {
            scancode: 0xE0,
            pressed: true,
        }))
        .await
        .expect("send key down");
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Same-resolution switch 0 -> 1 must emit fresh IDR and update active_index=1.
    control_tx
        .send_control(&ControlMsg::SwitchMonitor { index: 1 })
        .await
        .expect("switch to 1");
    let mut saw_sw1 = false;
    for _ in 0..10 {
        if let Ok(Ok(ControlMsg::MonitorList { active_index, .. })) =
            tokio::time::timeout(Duration::from_secs(2), ctrl_rx.recv_control()).await
        {
            if active_index == 1 {
                saw_sw1 = true;
                break;
            }
        }
    }
    assert!(saw_sw1, "expected MonitorList active_index=1");

    let mut saw_same_res_idr = false;
    let mut post_switch_seq = 0;
    for _ in 0..40 {
        let pkt = tokio::time::timeout(Duration::from_secs(2), video_rx.recv_video_frame())
            .await
            .expect("video timeout")
            .expect("video pkt");
        if pkt.header.is_keyframe
            && pkt.header.width == 160
            && pkt.header.height == 120
            && pkt.header.seq > pre_switch_seq
        {
            saw_same_res_idr = true;
            post_switch_seq = pkt.header.seq;
            break;
        }
    }
    assert!(
        saw_same_res_idr && post_switch_seq > pre_switch_seq,
        "expected monotonic-seq IDR on same-resolution monitor switch"
    );
    {
        let mut g = inj_state.lock().unwrap();
        assert!(
            g.tracker.release_all().is_empty(),
            "expected no held keys after ReleaseAll on monitor switch"
        );
        assert!(g.release_all_calls >= 1);
    }

    // Cross-resolution switch 1 -> 2 must rebuild encoder and emit 320x180 IDR.
    control_tx
        .send_control(&ControlMsg::SwitchMonitor { index: 2 })
        .await
        .expect("switch to 2");
    let mut saw_sw2 = false;
    for _ in 0..10 {
        if let Ok(Ok(ControlMsg::MonitorList { active_index, .. })) =
            tokio::time::timeout(Duration::from_secs(2), ctrl_rx.recv_control()).await
        {
            if active_index == 2 {
                saw_sw2 = true;
                break;
            }
        }
    }
    assert!(saw_sw2, "expected MonitorList active_index=2");

    let mut saw_resized_idr = false;
    for _ in 0..40 {
        let pkt = tokio::time::timeout(Duration::from_secs(2), video_rx.recv_video_frame())
            .await
            .expect("video timeout")
            .expect("video pkt");
        if pkt.header.is_keyframe && pkt.header.width == 320 && pkt.header.height == 180 {
            saw_resized_idr = true;
            break;
        }
    }
    assert!(saw_resized_idr, "expected 320x180 IDR on cross-resolution switch");

    stop.store(true, Ordering::Release);
    let _ = tokio::time::timeout(Duration::from_secs(3), host_task).await;
}

struct MockSuspendCapturer {
    active_transitions: Arc<Mutex<Vec<bool>>>,
    frames_emitted_while_paused: Arc<AtomicU64>,
    paused_flag: Arc<AtomicBool>,
    static_after_first: bool,
    emitted: u64,
}

impl ScreenCapturer for MockSuspendCapturer {
    fn resolution(&self) -> (u32, u32) {
        (160, 120)
    }

    fn set_capture_active(&mut self, active: bool) -> Result<()> {
        self.paused_flag.store(!active, Ordering::Release);
        self.active_transitions.lock().unwrap().push(active);
        Ok(())
    }

    fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        if self.paused_flag.load(Ordering::Acquire) {
            self.frames_emitted_while_paused
                .fetch_add(1, Ordering::Relaxed);
        }
        if self.static_after_first && self.emitted > 0 {
            std::thread::sleep(Duration::from_millis(15));
            return Ok(None);
        }
        let seq = self.emitted;
        self.emitted += 1;
        Ok(Some(RawFrame {
            seq,
            width: 160,
            height: 120,
            stride: 160 * 4,
            format: PixelFormat::Bgra,
            data: vec![0x5Au8; 160 * 120 * 4],
            dirty_rects: Vec::new(),
            capture_us: unix_now_us(),
        }))
    }
}

#[tokio::test]
async fn host_suspends_capture_when_idle_or_paused_and_resumes_with_cached_idr() {
    let active_transitions = Arc::new(Mutex::new(Vec::new()));
    let frames_emitted_while_paused = Arc::new(AtomicU64::new(0));
    let paused_flag = Arc::new(AtomicBool::new(false));
    let capturer = MockSuspendCapturer {
        active_transitions: Arc::clone(&active_transitions),
        frames_emitted_while_paused: Arc::clone(&frames_emitted_while_paused),
        paused_flag: Arc::clone(&paused_flag),
        static_after_first: true,
        emitted: 0,
    };
    let prepared = prepare_host_with_capturer(
        "127.0.0.1:0".parse().unwrap(),
        Box::new(capturer),
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        60,
        true,
    )
    .expect("prepare host");
    let addr = prepared.local_addr().unwrap();
    let fp = prepared.fingerprint().to_string();
    let tok = prepared.pairing_token().to_string();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move {
        serve_sessions(prepared, stop_host).await.unwrap();
    });

    // 1. Before any viewer connects, Host must suspend capture (`false`).
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(active_transitions.lock().unwrap().as_slice(), &[false]);
    assert_eq!(frames_emitted_while_paused.load(Ordering::Relaxed), 0);

    // 2. Connect viewer -> must activate capture (`true`) and emit initial IDR.
    let (mut client, _) = QuicClient::connect(addr, &fp, &tok, "suspend-viewer")
        .await
        .unwrap();
    let pkt1 = tokio::time::timeout(Duration::from_secs(2), client.video.recv_video_frame())
        .await
        .unwrap()
        .unwrap();
    assert!(pkt1.header.is_keyframe);
    assert_eq!(
        active_transitions.lock().unwrap().as_slice(),
        &[false, true]
    );

    // 3. Send SetStreaming { paused: true } -> must suspend capture (`false`), 0 frames captured.
    client
        .control_tx
        .send_control(&ControlMsg::SetStreaming { paused: true })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(140)).await;
    assert_eq!(
        active_transitions.lock().unwrap().as_slice(),
        &[false, true, false]
    );
    assert_eq!(frames_emitted_while_paused.load(Ordering::Relaxed), 0);

    // Drain any already in-flight frame, then send SetStreaming { paused: false } ->
    // even though capturer returns Ok(None) (static desktop), Host must emit cached IDR.
    while tokio::time::timeout(Duration::from_millis(30), client.video.recv_video_frame())
        .await
        .is_ok()
    {}
    let resume_started = Instant::now();
    client
        .control_tx
        .send_control(&ControlMsg::SetStreaming { paused: false })
        .await
        .unwrap();
    let resume_pkt =
        tokio::time::timeout(Duration::from_secs(2), client.video.recv_video_frame())
            .await
            .unwrap()
            .unwrap();
    assert!(resume_pkt.header.is_keyframe);
    assert!(resume_pkt.header.seq > pkt1.header.seq);
    assert_eq!(
        resume_pkt.header.timestamps.capture_us,
        pkt1.header.timestamps.capture_us,
        "a cached keyframe must identify the original capture"
    );
    assert!(resume_started.elapsed() < Duration::from_millis(300));
    assert_eq!(
        active_transitions.lock().unwrap().as_slice(),
        &[false, true, false, true]
    );
    assert_eq!(frames_emitted_while_paused.load(Ordering::Relaxed), 0);

    // 4. Disconnect -> must return capture to suspended (`false`).
    client.close("done");
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        active_transitions.lock().unwrap().as_slice(),
        &[false, true, false, true, false]
    );

    stop.store(true, Ordering::Release);
    let _ = tokio::time::timeout(Duration::from_secs(3), host_task).await;
}

#[test]
fn prop_cec4b85_monotonic_seq_and_reorder_buffer_500_seeds() {
    use localdesk_session::reorder::VideoReorderBuffer;
    use localdesk_core::EncodedPacket;
    use localdesk_proto::{ChromaFormat, FrameTimestamps, VideoCodec, VideoFrameHeader};

    let mut rng: u64 = 0xCEC4_B850_1234_5678;
    let mut next_u64 = || {
        rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };

    let base_t = Instant::now();
    for _ in 0..500 {
        let mut last_emitted = None;
        let mut reorder = VideoReorderBuffer::new(Duration::from_millis(500));
        let mut prev_observed = 0u64;
        let steps = 20 + (next_u64() % 40) as usize;
        for step in 0..steps {
            // Inject resets (seq = 0/1), duplicate seqs, backward jumps, and forward skips.
            let raw_seq = match next_u64() % 5 {
                0 => 0,
                1 => prev_observed,
                2 => prev_observed.saturating_sub(next_u64() % 10),
                _ => prev_observed.saturating_add((next_u64() % 7) + 1),
            };
            let mut pkt = EncodedPacket {
                header: VideoFrameHeader {
                    seq: raw_seq,
                    width: 64,
                    height: 64,
                    codec: VideoCodec::Hevc,
                    chroma: ChromaFormat::Yuv444,
                    is_keyframe: step == 0,
                    timestamps: FrameTimestamps {
                        capture_us: step as u64 * 16_666,
                        ..Default::default()
                    },
                    payload_len: 4,
                },
                payload: vec![b'a'; 4].into(),
            };
            let timestamps = pkt.header.timestamps;
            ensure_monotonic_frame_seq(&mut last_emitted, &mut pkt.header);
            assert_eq!(pkt.header.timestamps, timestamps);
            let emitted = pkt.header.seq;
            if step > 0 {
                assert!(
                    emitted > prev_observed,
                    "emitted={emitted} must be strictly > prev={prev_observed} (raw={raw_seq})"
                );
            }
            let sidx = step as u64;
            let out = reorder.push(pkt, sidx, sidx * 4, base_t + Duration::from_millis(sidx));
            assert_eq!(out.dropped, 0);
            assert_eq!(out.ready.len(), 1);
            assert_eq!(out.ready[0].header.seq, emitted);
            prev_observed = emitted;
        }

        let mut raw_buf = VideoReorderBuffer::new(Duration::from_millis(500));
        let mk = |seq: u64, key: bool| EncodedPacket {
            header: VideoFrameHeader {
                seq,
                width: 64,
                height: 64,
                codec: VideoCodec::Hevc,
                chroma: ChromaFormat::Yuv444,
                is_keyframe: key,
                timestamps: FrameTimestamps::default(),
                payload_len: 4,
            },
            payload: vec![b'a'; 4].into(),
        };
        assert_eq!(raw_buf.push(mk(0, true), 0, 0, base_t).ready.len(), 1);
        assert_eq!(raw_buf.push(mk(10, false), 1, 4, base_t).ready.len(), 1);
        let stale_dup = raw_buf.push(mk(10, false), 1, 4, base_t);
        assert!(stale_dup.ready.is_empty());
        assert_eq!(stale_dup.dropped, 1);
        let stale_old = raw_buf.push(mk(0, false), 0, 0, base_t);
        assert!(stale_old.ready.is_empty());
        assert_eq!(stale_old.dropped, 1);
    }
}

#[test]
fn prop_frame_pace_anchor_and_redraw_pacer_500_seeds() {
    let mut rng: u64 = 0xDEAD_BEEF_9876_5432;
    let mut next_u64 = || {
        rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };

    let base = Instant::now();
    for _ in 0..500 {
        let interval = Duration::from_micros(8_333 + (next_u64() % 33_333));
        let tick_start = base + Duration::from_millis(next_u64() % 50);
        let encode_start = tick_start + Duration::from_millis(next_u64() % 50);
        // Include future anchors and capture stalls longer than one interval.
        let capture_start = if next_u64() % 10 == 0 {
            encode_start + Duration::from_micros(next_u64() % 500_000)
        } else {
            encode_start - Duration::from_micros(next_u64() % 200_000)
        };
        let anchor = frame_pace_anchor(encode_start, capture_start, interval);
        assert!(anchor <= encode_start);
        assert!(
            encode_start.duration_since(anchor) <= interval,
            "anchor cannot lag encode_start by more than frame_interval"
        );

        let mut pacer = ContinuousRedrawPacer::new(interval);
        assert!(pacer.sleep_duration(base, false, false).is_none());
        pacer.mark_encoded(encode_start);

        let d0 = pacer.sleep_duration(encode_start, false, false);
        assert_eq!(d0, Some(interval));
        assert!(pacer.sleep_duration(encode_start, true, false).is_none());
        assert!(pacer.sleep_duration(encode_start, false, true).is_none());

        let step_us = next_u64() % (interval.as_micros() as u64 * 2 + 10);
        let d_step = pacer.sleep_duration(
            encode_start + Duration::from_micros(step_us),
            false,
            false,
        );
        if Duration::from_micros(step_us) >= interval {
            assert!(d_step.is_none());
        } else {
            assert!(d_step.unwrap() <= interval);
        }
        pacer.reset();
        assert!(pacer.sleep_duration(encode_start, false, false).is_none());
    }
}

#[tokio::test]
async fn host_pushes_edge_triggered_input_block_status_transitions() {
    struct ScriptedBlockInjector {
        status: Arc<Mutex<InputBlockStatus>>,
    }

    impl InputInjector for ScriptedBlockInjector {
        fn inject(&mut self, _event: &InputEvent) -> Result<()> {
            Ok(())
        }

        fn release_all(&mut self) -> Result<()> {
            Ok(())
        }

        fn poll_input_block_status(&mut self) -> InputBlockStatus {
            self.status.lock().unwrap().clone()
        }
    }

    let block_status = Arc::new(Mutex::new(InputBlockStatus::default()));
    let injector = Box::new(ScriptedBlockInjector {
        status: Arc::clone(&block_status),
    });
    let capturer = Box::new(SyntheticCapturer::new(128, 64));
    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        capturer,
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        30,
        true,
    )
    .expect("prepare host")
    .with_injector(Some(injector));

    let addr = prepared.local_addr().expect("addr");
    let fp = prepared.fingerprint().to_string();
    let tok = prepared.pairing_token().to_string();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

    let (mut viewer, _) = QuicClient::connect(addr, &fp, &tok, "viewer-block-test")
        .await
        .expect("viewer connect");
    let first = tokio::time::timeout(Duration::from_secs(2), viewer.control_rx.recv_control())
        .await
        .expect("first ctrl timeout")
        .expect("first ctrl");
    assert!(matches!(first, ControlMsg::HostStatus { locked: false, .. }));

    // Ensure no spurious InputBlockStatus is emitted while unblocked.
    tokio::time::sleep(Duration::from_millis(260)).await;
    viewer
        .control_tx
        .send_control(&ControlMsg::Ping { client_us: 100 })
        .await
        .expect("ping 1");
    loop {
        let msg =
            tokio::time::timeout(Duration::from_secs(2), viewer.control_rx.recv_control())
                .await
                .expect("ctrl timeout")
                .expect("ctrl msg");
        if matches!(msg, ControlMsg::InputBlockStatus { .. }) {
            panic!("unexpected InputBlockStatus while unblocked: {msg:?}");
        }
        if matches!(msg, ControlMsg::Pong { client_us: 100, .. }) {
            break;
        }
    }

    *block_status.lock().unwrap() = InputBlockStatus {
        blocked: true,
        reason: "UIPI: v2rayN.exe (High IL) > Host (Medium IL)".to_string(),
    };
    let mut saw_blocked = None;
    for _ in 0..8 {
        let msg =
            tokio::time::timeout(Duration::from_secs(2), viewer.control_rx.recv_control())
                .await
                .expect("blocked ctrl timeout")
                .expect("blocked ctrl");
        if let ControlMsg::InputBlockStatus { blocked, reason } = msg {
            saw_blocked = Some((blocked, reason));
            break;
        }
    }
    assert_eq!(
        saw_blocked,
        Some((
            true,
            "UIPI: v2rayN.exe (High IL) > Host (Medium IL)".to_string()
        ))
    );

    // Stay true across ticks -> must NOT emit duplicate InputBlockStatus.
    tokio::time::sleep(Duration::from_millis(260)).await;
    viewer
        .control_tx
        .send_control(&ControlMsg::Ping { client_us: 101 })
        .await
        .expect("ping 2");
    loop {
        let msg =
            tokio::time::timeout(Duration::from_secs(2), viewer.control_rx.recv_control())
                .await
                .expect("ctrl timeout 2")
                .expect("ctrl msg 2");
        if matches!(msg, ControlMsg::InputBlockStatus { .. }) {
            panic!("duplicate InputBlockStatus while state unchanged: {msg:?}");
        }
        if matches!(msg, ControlMsg::Pong { client_us: 101, .. }) {
            break;
        }
    }

    *block_status.lock().unwrap() = InputBlockStatus::default();
    let mut saw_cleared = None;
    for _ in 0..8 {
        let msg =
            tokio::time::timeout(Duration::from_secs(2), viewer.control_rx.recv_control())
                .await
                .expect("cleared ctrl timeout")
                .expect("cleared ctrl");
        if let ControlMsg::InputBlockStatus { blocked, reason } = msg {
            saw_cleared = Some((blocked, reason));
            break;
        }
    }
    assert_eq!(saw_cleared, Some((false, String::new())));

    drop(viewer);
    stop.store(true, Ordering::Release);
    let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
}

// Feed cumulative session counters, not decisions, through the real publication gate.
fn abr_trace(ticks: &[AbrSample]) -> Vec<(u32, u32)> {
    abr_trace_for_encoder(ticks, true)
}

fn test_encoder_profile(spaced: bool) -> EncoderProfile {
    EncoderProfile {
        name: if spaced {
            "hevc_nvenc"
        } else {
            "native_hevc_nvenc"
        },
        backend: if spaced {
            CodecBackend::FfmpegHardware
        } else {
            CodecBackend::NativeNvenc
        },
        needs_drop_spacing: spaced,
    }
}

fn abr_trace_for_encoder(ticks: &[AbrSample], space_drops: bool) -> Vec<(u32, u32)> {
    let mut stats = QuicStatsSnapshot::default();
    let mut host = HostAbrLoop::new(12_000, 60, stats);
    let counters = HostVideoLink::new(12_000);
    counters.rates.lock().unwrap().encoder = Some(test_encoder_profile(space_drops));
    let start = Instant::now();
    let mut targets = Vec::new();
    for (i, tick) in ticks.iter().enumerate() {
        stats.rtt_us = tick.rtt_us;
        stats.min_rtt_us = tick.min_rtt_us;
        stats.sent_packets += tick.sent_packets;
        stats.lost_packets += tick.lost_packets;
        stats.congestion_events += tick.congestion_events;
        // Explicit rates use the real 500 ms byte counter. Existing loss traces
        // model 625-byte packets when no measured rate is specified.
        stats.udp_tx_bytes += if tick.measured_kbps == 0 {
            tick.sent_packets * 625
        } else {
            u64::from(tick.measured_kbps) * 500 / 8
        };
        counters
            .frames_sent
            .fetch_add(tick.active_frames, Ordering::Relaxed);
        counters
            .queue_backpressure
            .fetch_add(tick.queue_backpressure, Ordering::Relaxed);
        counters
            .send_dropped
            .fetch_add(tick.send_dropped, Ordering::Relaxed);
        host.step_at(stats, &counters, start + ABR_TICK_INTERVAL * i as u32);
        let rates = counters.rates();
        assert_eq!(rates.published_kbps, host.abr.current_bitrate_kbps());
        targets.push((host.abr.current_bitrate_kbps(), rates.published_kbps));
    }
    targets
}

fn clean_abr_tick() -> AbrSample {
    AbrSample {
        active_frames: 30,
        sent_packets: 1_000,
        rtt_us: 3_000,
        min_rtt_us: 3_000,
        ..Default::default()
    }
}

#[test]
fn host_abr_30fps_drops_on_congestion_and_recovers_to_ceiling() {
    let busy = AbrSample {
        active_frames: 15,
        measured_kbps: 4_368,
        ..clean_abr_tick()
    };
    let congested = AbrSample {
        measured_kbps: 5_500,
        congestion_events: 2,
        ..busy
    };
    let mut ticks = [busy; 9];
    ticks[0] = congested;
    let trace = abr_trace_for_encoder(&ticks, false);
    assert_eq!(trace[0], (8_400, 8_400));
    assert_eq!(trace[6], (10_080, 10_080));
    assert_eq!(trace[8], (12_000, 12_000));

    // Suppress a low-traffic cut at full cadence and on a quiet 30 fps desktop.
    for tick in [
        AbrSample { active_frames: 30, ..congested },
        AbrSample { measured_kbps: 2_000, ..congested },
    ] {
        assert_eq!(abr_trace_for_encoder(&[tick], false), [(12_000, 12_000)]);
    }
}

#[test]
fn host_abr_uses_configured_cap_and_actual_elapsed_time() {
    // 18 frames in 750 ms at a 48 fps cap gives a 4,200 kbps cut budget.
    // Only the second rate reaches it with the 15% publication margin.
    for (measured_kbps, expected) in [(3_200_u64, 12_000), (4_800, 8_400)] {
        let mut stats = QuicStatsSnapshot::default();
        let counters = HostVideoLink::new(12_000);
        let mut host = HostAbrLoop::new(12_000, 48, stats);
        let start = Instant::now();
        host.step_at(stats, &counters, start);
        stats.udp_tx_bytes = measured_kbps * 750 / 8;
        stats.congestion_events = 2;
        counters.frames_sent.store(18, Ordering::Relaxed);
        host.step_at(stats, &counters, start + Duration::from_millis(750));
        assert_eq!(host.abr.current_bitrate_kbps(), expected);
        assert_eq!(counters.rates().published_kbps, expected);
    }
}

#[test]
fn host_abr_idle_and_low_fps_never_falsely_recover() {
    for frames in 0..=6 {
        let quiet = AbrSample {
            active_frames: frames,
            measured_kbps: frames as u32 * 280,
            sent_packets: frames * 28,
            ..clean_abr_tick()
        };
        let mut ticks = [quiet; 24];
        ticks[0] = AbrSample { congestion_events: 2, ..clean_abr_tick() };
        let trace = abr_trace_for_encoder(&ticks, false);
        assert!(trace.iter().all(|&pair| pair == (8_400, 8_400)), "{frames}: {trace:?}");
    }
}

#[test]
fn abr_deferred_recovery_can_escape_a_low_encoder_cap() {
    let mut stats = QuicStatsSnapshot::default();
    let mut host = HostAbrLoop::new(12_000, 60, stats);
    let counters = HostVideoLink::new(12_000);
    counters.rates.lock().unwrap().encoder = Some(test_encoder_profile(true));
    let start = Instant::now();
    for i in 0..=15 {
        // A 1 ms early tick misses the 3 s publication gate. A 1,500 kbps
        // encoder cannot produce 55% of the pending 5,000 kbps target.
        let early = if i == 14 { 1 } else { 0 };
        let now = start + Duration::from_millis(i * 500 - early);
        stats.udp_tx_bytes += if i <= 8 { 625_000 } else { 87_500 };
        if i <= 8 {
            stats.congestion_events += 2;
        }
        counters.frames_sent.fetch_add(24, Ordering::Relaxed);
        host.step_at(stats, &counters, now);
        if i == 14 {
            assert_eq!(host.abr.current_bitrate_kbps(), 1_500);
            assert_eq!(counters.rates().published_kbps, 1_500);
        }
    }
    assert_eq!(counters.rates().published_kbps, 5_000);
}

#[test]
fn abr_app_limited_tick_blocks_deferred_recovery_at_cap() {
    let mut ticks = [clean_abr_tick(); 24];
    ticks[0].lost_packets = 10;
    // 625 bytes per packet over 500 ms gives 530 or 370 kbps.
    for (i, tick) in ticks[6..23].iter_mut().enumerate() {
        tick.sent_packets = if i % 2 == 0 { 53 } else { 37 };
    }
    let trace = abr_trace(&ticks);
    assert!(trace[5..23].iter().all(|&pair| pair == (10_200, 10_200)));
    assert_eq!(trace[23], (12_000, 12_000));
}

#[test]
fn abr_failed_update_preserves_accepted_rate_and_refreshes_fallback() {
    let counters = HostVideoLink::new(12_000);
    let mut stats = QuicStatsSnapshot::default();
    let mut abr = HostAbrLoop::new(12_000, 60, stats);
    let now = Instant::now();
    let native = test_encoder_profile(false);
    let ffmpeg = test_encoder_profile(true);
    assert_eq!(counters.rates().accepted_kbps, None);
    assert!(counters.observe_encoder(counters.rates(), native, Some(12_000)));
    let stable = counters.rates();
    assert!(!counters.observe_encoder(stable, native, Some(12_000)));

    stats.udp_tx_bytes += 625_000;
    stats.congestion_events += 2;
    abr.step_at(stats, &counters, now);
    let first = counters.rates();
    assert_eq!(
        (
            abr.abr.current_bitrate_kbps(),
            first.published_kbps,
            first.accepted_kbps
        ),
        (8400, 8400, Some(12_000))
    );
    let (accepted, result) =
        after_rate_update::<()>(Err(anyhow::anyhow!("injected rate failure")), || {
            panic!("must not encode after rejected rate")
        });
    assert!(result.is_err());
    assert!(counters.observe_encoder(stable, ffmpeg, accepted));
    stats.udp_tx_bytes += 625_000;
    stats.congestion_events += 2;
    abr.step_at(stats, &counters, now + ABR_TICK_INTERVAL);
    let second = counters.rates();
    assert_eq!(second.encoder, Some(ffmpeg));
    assert_eq!(
        (
            abr.abr.current_bitrate_kbps(),
            second.published_kbps,
            second.accepted_kbps
        ),
        (8400, 8400, Some(12_000))
    );

    let (accepted, result) = after_rate_update::<()>(Ok(8400), || bail!("encode failed"));
    assert!(result.is_err());
    assert!(counters.observe_encoder(second, native, accepted));
    assert_eq!(counters.rates().accepted_kbps, Some(8400));
    stats.udp_tx_bytes += 625_000;
    stats.congestion_events += 2;
    abr.step_at(stats, &counters, now + ABR_TICK_INTERVAL * 2);
    let restored = counters.rates();
    assert_eq!(restored.encoder, Some(native));
    assert_eq!(restored.published_kbps, 5880);
}

#[test]
fn monotonic_send_pressure_distinguishes_idle_zero_and_expiry() {
    let counters = HostVideoLink::new(12_000);
    let origin = Instant::now();
    let sample = |at| counters.pressure.lock().unwrap().sample(at, 1, 12_000);
    assert!(sample(origin).is_none());
    let pending = counters.begin_write(origin, 24_000);
    assert_eq!(sample(origin).unwrap().pending_us, 0);
    let at = |us| origin + Duration::from_micros(us);
    assert_eq!(sample(at(1)).unwrap().pending_us, 1);
    assert!(!sample(at(24_999)).unwrap().defer(false, 0));
    assert!(sample(at(25_000)).unwrap().defer(false, 0));
    assert!(!sample(at(25_000)).unwrap().defer(true, 0));
    counters.pressure.lock().unwrap().rtt = Some((origin, 6_000));
    assert!(!sample(at(3_999)).unwrap().defer(false, 1));
    assert!(sample(at(4_000)).unwrap().defer(false, 1));
    assert_eq!(sample(at(150_000)).unwrap().rtt_rise_us, 6_000);
    assert_eq!(sample(at(150_001)).unwrap().rtt_rise_us, 0);
    assert!(!sample(at(150_001)).unwrap().defer(false, 1));
    drop(pending);
    assert!(sample(at(150_002)).is_none());
}

#[test]
fn recent_rtt_expires_and_native_drops_are_immediate() {
    let mut window = RecentRtt::default();
    let now = Instant::now();
    assert_eq!(window.sample(now, 4_000), 0);
    assert!(!window.due(now + Duration::from_millis(5)));
    assert!(window.due(now + Duration::from_millis(10)));
    assert_eq!(window.sample(now + Duration::from_millis(20), 13_000), 9_000);
    assert_eq!(window.sample(now + Duration::from_secs(1), 13_000), 0);
    let severe = AbrSample { congestion_events: 2, ..clean_abr_tick() };
    let ticks = [severe; 2];
    assert_eq!(abr_trace_for_encoder(&ticks, false)[1], (5880, 5880));
    assert_eq!(abr_trace_for_encoder(&ticks, true)[1], (8400, 8400));
}

fn nvenc_drop_trace() -> Vec<(u32, u32)> {
    let mut ticks = [clean_abr_tick(); 7];
    for i in [0, 1, 6] {
        ticks[i].congestion_events = 2;
    }
    abr_trace(&ticks)
}

#[test]
fn abr_nvenc_spaces_drops_and_rechecks_sustained_congestion_at_floor() {
    let trace = nvenc_drop_trace();
    assert_eq!(trace[0], (8_400, 8_400));
    assert!(trace[1..6].iter().all(|&pair| pair == (8_400, 8_400)));
    assert_eq!(trace[6], (5_880, 5_880));

    let severe = AbrSample { congestion_events: 2, ..clean_abr_tick() };
    let sustained = abr_trace(&[severe; 22]);
    assert_eq!(sustained[4], (2_017, 2_017));
    assert_eq!(sustained[8], (1_500, 1_500));
    assert_eq!(sustained[21], sustained[8]);
    for interruption in [
        clean_abr_tick(),
        AbrSample::default(),
        AbrSample {
            measured_kbps: 300,
            ..severe
        },
    ] {
        let trace = abr_trace(&[severe, severe, severe, interruption, severe]);
        assert_eq!(trace[4], (5_880, 5_880));
    }
    assert_eq!(abr_trace_for_encoder(&[severe; 2], false)[1], (5_880, 5_880));
}

#[test]
#[ignore = "requires HEVC NVENC 4:4:4"]
fn abr_nvenc_drop_trace_limits_reconfiguration_keyframes() -> Result<()> {
    let mut enc = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: 1280,
        height: 720,
        fps: 60,
        bitrate_kbps: 12_000,
        preference: EncoderPreference::HevcNvenc,
        chroma: ChromaFormat::Yuv444,
    })?;
    let mut source = localdesk_core::FineTextCapturer::new(1280, 720);
    let rates = std::iter::once(12_000).chain(nvenc_drop_trace().into_iter().map(|(_, rate)| rate));
    let mut extra_keys = 0;
    for rate in rates {
        enc.set_bitrate_kbps(rate);
        let frame = source.next_frame()?.expect("active fine-text source");
        let packet = enc.encode(&frame, false)?;
        let key = packet.header.is_keyframe;
        eprintln!("seq={} kbps={rate} key={key} bytes={}", frame.seq, packet.payload.len());
        if frame.seq != 0 && key {
            extra_keys += 1;
        }
    }
    assert!(extra_keys <= 2, "unexpected keyframe burst: {extra_keys}");
    Ok(())
}

#[test]
fn native_recovery_publishes_each_earned_step_without_ffmpeg_spacing() {
    let mut ticks = [clean_abr_tick(); 9];
    ticks[0].congestion_events = 2;
    let native = abr_trace_for_encoder(&ticks, false);
    let ffmpeg = abr_trace_for_encoder(&ticks, true);
    assert_eq!(native[..6], [(8400, 8400); 6]);
    assert_eq!(native[6], (10080, 10080));
    assert_eq!(ffmpeg[6], (8400, 8400));
    assert_eq!(native[8], (12000, 12000));
    assert_eq!(ffmpeg[8], native[8]);
}

#[test]
fn abr_reconfig_rechecks_recovery_at_first_clean_tick_after_cooldown() {
    let mut ticks = [clean_abr_tick(); 11];
    ticks[0].lost_packets = 10;
    let trace = abr_trace(&ticks);
    assert_eq!(trace[0], (10_200, 10_200));
    assert_eq!(trace[5], (10_200, 10_200)); // 2.5 s: still cooling down
    assert_eq!(trace[6], (12_000, 12_000)); // 3.0 s: no new controller change
    assert_eq!(trace[10], (12_000, 12_000));

    ticks[1..=2].fill(AbrSample::default());
    let delayed = abr_trace(&ticks);
    assert_eq!(delayed[6], (10_200, 10_200));
    assert_eq!(delayed[7], (12_000, 12_000));
}

#[test]
fn abr_reconfig_defers_on_idle_or_noise_and_discards_stale_recovery() {
    let clean = clean_abr_tick();
    let mut ticks = [clean; 8];
    ticks[0].lost_packets = 10;
    for blocked in [
        AbrSample::default(),
        AbrSample { lost_packets: 1, ..clean },
        AbrSample { rtt_us: 25_000, ..clean },
        AbrSample { queue_backpressure: 1, ..clean },
    ] {
        ticks[6] = blocked;
        let trace = abr_trace(&ticks);
        assert_eq!(trace[6], (10_200, 10_200), "{blocked:?}");
        assert_eq!(trace[7], (12_000, 12_000), "{blocked:?}");
    }

    ticks[6] = AbrSample { send_dropped: 1, ..clean };
    let congested = abr_trace(&ticks);
    assert_eq!(congested[6], (7_140, 7_140));
    assert_eq!(congested[7], (7_140, 7_140));
}

#[test]
fn abr_reconfig_does_not_replay_a_suppressed_low_traffic_drop() {
    let clean = clean_abr_tick();
    let quiet_loss = AbrSample { sent_packets: 100, lost_packets: 1, ..clean };
    assert_eq!(abr_trace(&[quiet_loss, clean]), [(12_000, 12_000); 2]);
    // Eight suppressed cuts followed by a busy loss burst. Each reduction
    // must be priced from the last published rate, even across idle ticks.
    let severe = AbrSample {
        lost_packets: 127,
        congestion_events: 8,
        measured_kbps: 8066,
        ..clean
    };
    for spaced in [false, true] {
        let quiet = AbrSample {
            measured_kbps: 300,
            ..severe
        };
        let mut samples = vec![quiet; 8];
        samples.extend([AbrSample::default(), severe, severe]);
        let trace = abr_trace_for_encoder(&samples, spaced);
        assert_eq!(trace[..9], [(12_000, 12_000); 9]);
        assert_eq!(trace[9], (8_400, 8_400));
        let expected = if spaced { 8_400 } else { 5_880 };
        assert_eq!(trace[10], (expected, expected));
    }
}

#[test]
#[ignore = "requires HEVC NVENC 4:4:4; run with --nocapture for recovery metrics"]
fn abr_nvenc_recovery_preserves_1440p_text() -> Result<()> {
    use localdesk_core::{evaluate_bgra_quality, FineTextCapturer, VideoDecoder};
    use localdesk_media::{raw_frame_to_bgra, FfmpegH264Decoder};

    let mut ticks = [clean_abr_tick(); 9];
    ticks[0].lost_packets = 10;
    let targets = abr_trace(&ticks);
    assert_eq!(targets[0].1, 10_200);
    assert_eq!(targets[5].1, 10_200);
    assert_eq!(targets[6].1, 12_000);

    let (width, height) = (2560, 1440);
    let mut encoder = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width,
        height,
        fps: 60,
        bitrate_kbps: 12_000,
        preference: EncoderPreference::HevcNvenc,
        chroma: ChromaFormat::Yuv444,
    })?;
    let mut decoder = FfmpegH264Decoder::new_for_codec(encoder.codec())?;
    // Replay identical 30-frame windows at nominal 60 Hz. Byte counts are
    // encoded payload, not measured link throughput or wall-clock latency.
    let published = std::iter::once(12_000).chain(targets.iter().map(|&(_, rate)| rate));
    for (window, rate) in published.enumerate() {
        encoder.set_bitrate_kbps(rate);
        let mut source = FineTextCapturer::new(width, height);
        let mut bytes = 0;
        for offset in 0..30 {
            let mut frame = source.next_frame()?.expect("active fine-text source");
            frame.seq = (window * 30 + offset) as u64;
            let packet = encoder.encode(&frame, false)?;
            bytes += packet.payload.len();
            let decoded = decoder.decode(&packet)?;
            assert_eq!((decoded.seq, decoded.width, decoded.height), (frame.seq, width, height));
            if window == 7 && matches!(offset, 0 | 4 | 29) {
                let bgra = raw_frame_to_bgra(&decoded)?;
                let q = evaluate_bgra_quality(&frame.data, &bgra, width, height);
                eprintln!(
                    "recovery seq={} key={} bytes={} {q:?}",
                    frame.seq, packet.header.is_keyframe, packet.payload.len()
                );
                assert!(q.ssim_luma >= 0.96 && q.psnr_rgb_db >= 32.0 && q.stroke_retention >= 0.90);
            }
            decoder.recycle_buffer(decoded.data);
        }
        eprintln!("window={window} target_kbps={rate} payload_bytes={bytes}");
    }
    Ok(())
}

#[test]
fn abr_reconfig_gate_skips_redundant_and_oscillating_steps() {
    let sample = |measured_kbps, queue_backpressure| AbrSample {
        measured_kbps,
        queue_backpressure,
        ..Default::default()
    };
    assert!(!should_apply_abr_reconfig(12_000, 12_000, 12_000, &sample(5_000, 0), None));

    // Drop when stream already sits well below desired cap and backpressure=0: skip NVENC IDR churn.
    assert!(!should_apply_abr_reconfig(12_000, 8_400, 12_000, &sample(5_000, 0), None));

    // Drop when measured bitrate approaches/exceeds desired cap, or queue backpressure hits >=4: apply.
    assert!(should_apply_abr_reconfig(12_000, 8_400, 12_000, &sample(8_000, 0), None));
    assert!(should_apply_abr_reconfig(12_000, 10_200, 12_000, &sample(5_000, 4), None));
    assert!(should_apply_abr_reconfig(
        12_000,
        8_400,
        12_000,
        &sample(7_500, 0),
        Some(Duration::from_millis(500))
    ));

    // Recovery requires >=3000ms cooldown AND (>=1.45x jump OR reaching max_kbps).
    assert!(!should_apply_abr_reconfig(
        6_000,
        12_000,
        12_000,
        &sample(4_000, 0),
        Some(Duration::from_millis(2999))
    ));
    assert!(!should_apply_abr_reconfig(
        6_000,
        7_500,
        12_000,
        &sample(4_000, 0),
        Some(Duration::from_millis(4000))
    ));
    assert!(should_apply_abr_reconfig(
        6_000,
        8_700,
        12_000,
        &sample(4_000, 0),
        Some(Duration::from_millis(3000))
    ));
    assert!(should_apply_abr_reconfig(
        8_400,
        12_000,
        12_000,
        &sample(5_000, 0),
        Some(Duration::from_millis(3000))
    ));
}

#[tokio::test]
async fn v5_switch_profiles_and_reject_without_takeover() -> Result<()> {
    use localdesk_proto::{ClientCapabilities, SessionRole, StreamProfile, VideoCodec::*};
    use ChromaFormat::*;
    let prepared = prepare_host_with_capturer(
        "127.0.0.1:0".parse()?, Box::new(SyntheticCapturer::new(320, 180)),
        EncoderPreference::X264, Yuv444, 2000, 30, true,
    )?;
    let addr = prepared.local_addr()?;
    let fp = prepared.fingerprint().to_owned();
    let token = prepared.pairing_token().to_owned();
    let stop = Arc::new(AtomicBool::new(false));
    let host = tokio::spawn(serve_sessions(prepared, stop.clone()));
    let connect = |codec, chroma, role| QuicClient::connect_with_capabilities(
        addr, &fp, &token, "probe", ClientCapabilities {
            preferred_profiles: vec![StreamProfile { codec, chroma }],
            allow_intra_refresh: false, role, ..ClientCapabilities::desktop()
        });
    let mut previous = None;
    for chroma in [Yuv420, Yuv444] {
        let (client, welcome) = connect(H264, chroma, SessionRole::Control).await?;
        assert!(matches!(welcome, ControlMsg::WelcomeV5 {
            video:localdesk_proto::NegotiatedVideo::Stream { intra_refresh:false,.. }, ..
        }));
        drop(previous.take());
        for (codec, role, expected) in [
            (Hevc, SessionRole::Control, "no common video profile"),
            (H264, SessionRole::ObserveOnly, "observe-only role is not enabled on this host"),
        ] {
            let err = connect(codec, Yuv444, role).await.err().context("must reject before takeover")?;
            assert_eq!(err.downcast_ref::<localdesk_transport::PairingRejectedError>().unwrap().reason, expected);
        }
        for n in 0..6 {
            let frame = tokio::time::timeout(Duration::from_secs(2), client.video.recv_video_frame()).await??;
            assert_eq!((frame.header.codec, frame.header.chroma), (H264, chroma));
            if n == 0 {
                assert!(frame.header.is_keyframe && localdesk_media::annex_b_has_idr(&frame));
            }
        }
        previous = Some(client);
    }
    stop.store(true, Ordering::Release);
    host.await??;
    Ok(())
}

#[tokio::test]
async fn v5_disabled_keeps_input_and_clipboard_without_capture() -> Result<()> {
    struct Clip(Arc<Mutex<String>>);
    impl localdesk_core::ClipboardBackend for Clip {
        fn set_text(&mut self, text:&str) -> Result<()> {
            *self.0.lock().unwrap() = text.to_owned();
            Ok(())
        }
        fn poll_local_change(&mut self) -> Option<String> { None }
    }
    let count = Arc::new(AtomicU64::new(0));
    let captures = Arc::new(AtomicU64::new(0));
    let clip = Arc::new(Mutex::new(String::new()));
    let state = Arc::new(Mutex::new(MockInjectorState { tracker:InputStateTracker::new(), release_all_calls:0 }));
    let mut prepared = prepare_host_with_capturer(
        "127.0.0.1:0".parse()?, Box::new(ToggleCapturer {
            width:320, height:180, available:Arc::new(AtomicBool::new(true)),
            seq:Arc::default(), emitted_while_available:captures.clone(),
        }), EncoderPreference::X264, ChromaFormat::Yuv420, 2000, 30, true,
    )?.with_injector(Some(Box::new(MockInjector { state: state.clone() })))
        .with_clipboard(Some(Box::new(Clip(clip.clone()))));
    let encoded = count.clone();
    prepared.encoder_observer = Some(Box::new(move |_| {encoded.fetch_add(1, Ordering::Relaxed);}));
    let addr = prepared.local_addr()?;
    let fp = prepared.fingerprint().to_owned();
    let token = prepared.pairing_token().to_owned();
    let stop = Arc::new(AtomicBool::new(false));
    let host = tokio::spawn(serve_sessions(prepared, stop.clone()));
    let (mut client, _) = QuicClient::connect_with_capabilities(addr, &fp, &token, "ctl",
        localdesk_proto::ClientCapabilities { video_disabled:true, preferred_profiles:vec![],
            ..localdesk_proto::ClientCapabilities::desktop() }).await?;
    client.control_tx.send_control(&ControlMsg::Input(InputEvent::Key {scancode:4,pressed:true})).await?;
    client.control_tx.send_control(&ControlMsg::ClipboardText("sample".into())).await?;
    tokio::time::timeout(Duration::from_secs(2), async {
        while clip.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await?;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(*clip.lock().unwrap(),"sample");
    assert_eq!(state.lock().unwrap().tracker.active_count(),1);
    assert_eq!(count.load(Ordering::Acquire),0);
    assert_eq!(captures.load(Ordering::Acquire),0);
    stop.store(true, Ordering::Release);
    host.await??;
    Ok(())
}

// Each backend runs in a fresh process to isolate CUDA initialization and this counter.
pub(super) static PROFILE_REBUILDS: AtomicU64 = AtomicU64::new(0);

#[tokio::test]
async fn n2_software_first_connection() -> Result<()> {
    let Ok(backend) = std::env::var("LD_TEST_SOFTWARE_BACKEND") else {
        let mut failed = Vec::new();
        for name in ["auto", "x264"] {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "host::tests::n2_software_first_connection", "--nocapture"])
                .env("LD_TEST_SOFTWARE_BACKEND", name)
                .env("CUDA_VISIBLE_DEVICES","-1").status()?;
            if !status.success() { failed.push(name); }
        }
        assert!(failed.is_empty(), "failed: {failed:?}");
        return Ok(());
    };
    let pref = if backend == "auto" { EncoderPreference::Auto } else { EncoderPreference::X264 };
    let prepared = prepare_host_with_capturer("127.0.0.1:0".parse()?,
        Box::new(SyntheticCapturer::new(320,180)), pref, ChromaFormat::Yuv420,2000,30,true)?;
    assert!(!prepared.encoder.backend().is_hardware());
    let addr = prepared.local_addr()?;
    let fp = prepared.fingerprint().to_owned();
    let token = prepared.pairing_token().to_owned();
    let stop = Arc::new(AtomicBool::new(false));
    let host = tokio::spawn(serve_sessions(prepared, stop.clone()));
    let (client, welcome) = QuicClient::connect_with_capabilities(addr, &fp, &token, "ir", localdesk_proto::ClientCapabilities::desktop()).await?;
    let ControlMsg::WelcomeV5 { video:localdesk_proto::NegotiatedVideo::Stream { intra_refresh, .. }, .. } = welcome
        else { bail!("expected v5 stream") };
    tokio::time::timeout(Duration::from_secs(5), client.video.recv_video_frame()).await??;
    stop.store(true, Ordering::Release);
    host.await??;
    let rebuilds = PROFILE_REBUILDS.load(Ordering::Relaxed);
    eprintln!("{backend}: IR={intra_refresh} rebuilds={rebuilds}");
    assert_eq!((intra_refresh, rebuilds), (false,0));
    Ok(())
}

#[tokio::test]
async fn mobile_first_frame_is_inline_idr() -> Result<()> {
    use localdesk_proto::{bitstream::AnnexBFrame, ClientCapabilities, NegotiatedVideo, VideoCodec};
    let prepared = prepare_host_with_capturer(
        "127.0.0.1:0".parse()?, Box::new(SyntheticCapturer::new(320, 180)),
        EncoderPreference::X264, ChromaFormat::Yuv444, 2000, 30, true,
    )?;
    let addr = prepared.local_addr()?;
    let fp = prepared.fingerprint().to_owned();
    let token = prepared.pairing_token().to_owned();
    let stop = Arc::new(AtomicBool::new(false));
    let host = tokio::spawn(serve_sessions(prepared, stop.clone()));
    let (client, welcome) = QuicClient::connect_with_capabilities(
        addr, &fp, &token, "mobile", ClientCapabilities::mobile()).await?;
    assert!(matches!(welcome, ControlMsg::WelcomeV5 {video: NegotiatedVideo::Stream {
        codec: VideoCodec::H264, chroma: ChromaFormat::Yuv420, intra_refresh: false }, ..}));
    let packet = tokio::time::timeout(Duration::from_secs(2), client.video.recv_video_frame()).await??;
    let frame = AnnexBFrame::parse(&packet.payload,packet.header.codec);
    assert!(packet.header.is_keyframe && frame.is_keyframe() && frame.has_inline_parameter_sets());
    stop.store(true, Ordering::Release);
    host.await??;
    Ok(())
}

// With LOCALDESK_RECOVERY_CLIENT set, run the same client fixture from a
// different revision against this process's static capture and QUIC host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_static_second_pli() -> Result<()> {
    if let Ok(addr) = std::env::var("LOCALDESK_TEST_ADDR") {
        return session_client(
            addr.parse()?,
            &std::env::var("LOCALDESK_TEST_FP")?,
            &std::env::var("LOCALDESK_TEST_TOKEN")?,
        )
        .await;
    }
    static_recovery_host(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_session_coalesces_consumer_reports() -> Result<()> {
    static_recovery_host(true).await
}

async fn static_recovery_host(session: bool) -> Result<()> {
    let prepared = prepare_host_with_capturer(
        "127.0.0.1:0".parse()?,
        Box::new(MockSuspendCapturer {
            active_transitions: Arc::default(),
            frames_emitted_while_paused: Arc::default(),
            paused_flag: Arc::default(),
            static_after_first: true,
            emitted: 0,
        }),
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        60,
        true,
    )?;
    let addr = prepared.local_addr()?;
    let fp = prepared.fingerprint().to_owned();
    let token = prepared.pairing_token().to_owned();
    let stop = Arc::new(AtomicBool::new(false));
    let host = tokio::spawn(serve_single_session(prepared, stop.clone()));
    let result = if session {
        session_client(addr, &fp, &token).await
    } else if let Ok(bin) = std::env::var("LOCALDESK_RECOVERY_CLIENT") {
        let status = std::process::Command::new(bin)
            .args([
                "--exact",
                "host::tests::recovery_static_second_pli",
                "--nocapture",
            ])
            .env("LOCALDESK_TEST_ADDR", addr.to_string())
            .env("LOCALDESK_TEST_FP", fp)
            .env("LOCALDESK_TEST_TOKEN", token)
            .status()?;
        anyhow::ensure!(status.success());
        Ok(())
    } else {
        static_client(addr, &fp, &token).await
    };
    stop.store(true, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(3), host).await???;
    result
}

async fn static_client(addr: SocketAddr, fp: &str, token: &str) -> Result<()> {
    let (mut client, _) = QuicClient::connect(addr, fp, token, "static-recovery").await?;
    let result = tokio::time::timeout(Duration::from_secs(3), async {
        let initial = client.video.recv_video_frame().await?.header;
        let legacy = ControlMsg::RequestKeyframe {
            reason: "decoder error".into(),
        };
        client.control_tx.send_control(&legacy).await?;
        let first = client.video.recv_video_frame().await?.header;
        assert!(first.is_keyframe && first.seq > initial.seq);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let start = Instant::now();
        client.control_tx.send_control(&legacy).await?;
        let replay = tokio::time::timeout_at(
            (start + Duration::from_millis(300)).into(),
            client.video.recv_video_frame(),
        )
        .await
        .context("missing second IDR within 300 ms")??;
        let elapsed = start.elapsed();
        println!("static_recovery_us={}", elapsed.as_micros());
        assert!(elapsed <= Duration::from_millis(300));
        assert!(replay.header.is_keyframe && replay.header.seq > first.seq);
        assert_eq!(
            replay.header.timestamps.capture_us,
            initial.timestamps.capture_us
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    client.close("done");
    result?
}

#[test]
fn recovery_virtual_window() {
    let t = Instant::now();
    for seed in 0..500 {
        let mut throttle = PliThrottle::default();
        assert_eq!(throttle.admit(PliOrigin::Recovery, t, 0), Admission::Send);
        let offset = Duration::from_millis(1 + seed * 37 % 249);
        assert_eq!(
            throttle.admit(PliOrigin::Recovery, t + offset, 0),
            Admission::Deferred
        );
        assert!(
            throttle.retry_due(t + Duration::from_millis(250), 0),
            "seed={seed}"
        );
    }
}

async fn session_client(addr: SocketAddr, fp: &str, token: &str) -> Result<()> {
    use localdesk_session::{
        parse_welcome_info, ClientSessionEngine, PacketConsumeOutcome, SessionEvent,
        SessionEventSink, VideoPacketSink,
    };
    struct Pictures(tokio::sync::mpsc::Sender<VideoFrameHeader>);
    impl VideoPacketSink for Pictures {
        async fn on_packet(
            &mut self,
            _: u64,
            p: localdesk_core::EncodedPacket,
        ) -> PacketConsumeOutcome {
            self.0.send(p.header).await.unwrap();
            PacketConsumeOutcome::Consumed
        }
    }
    struct Events;
    impl SessionEventSink for Events {
        fn on_event(&self, _: SessionEvent) {}
    }
    let (client, welcome) = QuicClient::connect(addr, fp, token, "session-recovery").await?;
    let info = parse_welcome_info(welcome, "x264")?;
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let (engine, ()) = ClientSessionEngine::connect_once(client, &info, Arc::default(), 1, |_| {
        (Pictures(tx), Events, ())
    });
    let mut previous = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await?
        .context("no initial IDR")?;
    for delay in [0, 100] {
        tokio::time::sleep(Duration::from_millis(delay)).await;
        let start = Instant::now();
        for _ in 0..32 {
            assert!(engine.handle.request_recovery(Some(previous.seq)));
        }
        let next = tokio::time::timeout(Duration::from_millis(300), rx.recv())
            .await?
            .context("no IDR")?;
        println!(
            "session_recovery_us={} delay_ms={delay}",
            start.elapsed().as_micros()
        );
        assert!(next.is_keyframe && next.seq > previous.seq);
        assert_eq!(next.timestamps.capture_us, previous.timestamps.capture_us);
        previous = next;
    }
    let stats = engine.handle.snapshot_stats().counters;
    assert_eq!(
        (stats.pli_consumer, stats.pli_network, stats.pli_user),
        (2, 0, 0)
    );
    engine.abort_and_close(b"done").await;
    Ok(())
}

#[test]
fn recovery_host_counts_deferred_and_manual_requests_separately() {
    let link = HostVideoLink::new(2000);
    let mut throttle = PliThrottle::default();
    let now = Instant::now();
    for origin in [
        PliOrigin::Recovery,
        PliOrigin::FailedStream(7),
        PliOrigin::User,
    ] {
        let action = throttle.admit(origin, now, 6);
        link.record_pli(origin, action);
        if action == Admission::Send {
            link.request_keyframe(KeyframeCause::ExternalPli);
        }
    }
    let counters = link.snapshot_counters();
    assert_eq!(
        (
            counters.pli_requests,
            counters.pli_user,
            counters.pli_auto,
            counters.pli_deferred
        ),
        (2, 1, 2, 1)
    );
}
