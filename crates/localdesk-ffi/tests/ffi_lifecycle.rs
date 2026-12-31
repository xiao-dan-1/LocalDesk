#![cfg(test)]
use localdesk_core::EncodedPacket;
use localdesk_ffi::*;
use localdesk_proto::{
    bitstream::{AnnexBFrame, FrameGate, GateOutput},
    ChromaFormat, ControlMsg, InputEvent, VideoCodec, VideoFrameHeader,
};
use localdesk_transport::{
    HostIdentity, HostInfo, HostSession, QuicHost, CLOSE_CODE_EVICTED_TAKEOVER,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Barrier, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};

#[derive(Default, Clone)]
struct Store(Arc<Mutex<Vec<FfiKnownHostEntry>>>);
impl FfiKnownHostStore for Store {
    fn load(&self) -> Result<Vec<FfiKnownHostEntry>, FfiError> {
        Ok(self.0.lock().unwrap().clone())
    }
    fn save(&self, entries: Vec<FfiKnownHostEntry>) -> Result<(), FfiError> {
        *self.0.lock().unwrap() = entries;
        Ok(())
    }
}
#[derive(Debug)]
enum Item {
    Config(FfiVideoConfig),
    Frame(FfiEncodedFrame),
    Event(FfiSessionEvent),
}
type Rx = mpsc::UnboundedReceiver<Item>;
type Last = Arc<Mutex<Option<Arc<FfiSessionClient>>>>;
struct Consumer {
    tx: mpsc::UnboundedSender<Item>,
    slow: Option<Arc<Barrier>>,
    blocked: AtomicBool,
    last: Last,
    resets: Option<mpsc::UnboundedSender<u64>>,
}
impl Consumer {
    fn pair() -> (Self, Rx) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                tx,
                slow: None,
                blocked: AtomicBool::new(false),
                last: Arc::default(),
                resets: None,
            },
            rx,
        )
    }
}
impl FfiSessionConsumer for Consumer {
    fn on_stream_reset(&self, r: FfiStreamReset) {
        if let Some(tx) = &self.resets {
            let _ = tx.send(r.generation);
        }
        assert_eq!(thread::current().name(), Some("localdesk-ffi-video"));
        assert_eq!(
            (r.codec, r.chroma, r.intra_refresh),
            (FfiCodec::H264, FfiChroma::Yuv420, false)
        );
    }
    fn on_video_config(&self, c: FfiVideoConfig) {
        let _ = self.tx.send(Item::Config(c));
    }
    fn on_frame(&self, f: FfiEncodedFrame) {
        assert_eq!(thread::current().name(), Some("localdesk-ffi-video"));
        let _ = self.tx.send(Item::Frame(f));
        if let Some(barrier) = &self.slow {
            if !self.blocked.swap(true, Ordering::SeqCst) {
                barrier.wait();
            }
        }
    }
    fn on_event(&self, e: FfiSessionEvent) {
        assert_eq!(thread::current().name(), Some("localdesk-ffi-event"));
        if matches!(e, FfiSessionEvent::Pong { client_us: 991 }) {
            drop(self.last.lock().unwrap().take());
        }
        let _ = self.tx.send(Item::Event(e));
    }
}

async fn next(rx: &mut Rx) -> Item {
    timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap()
}
async fn event(rx: &mut Rx) -> FfiSessionEvent {
    loop {
        if let Item::Event(e) = next(rx).await {
            return e;
        }
    }
}
fn host() -> (QuicHost, FfiConnectConfig) {
    let id = HostIdentity::generate().unwrap();
    let token = Some(id.pairing_token.clone());
    let h = QuicHost::bind(
        "127.0.0.1:0".parse().unwrap(),
        id,
        HostInfo {
            host_name: "loopback".into(),
            width: 320,
            height: 180,
            codec: VideoCodec::H264,
            chroma: ChromaFormat::Yuv420,
            encoder_name: "test".into(),
        },
    )
    .unwrap();
    let config = FfiConnectConfig {
        address: h.local_addr().unwrap().to_string(),
        fingerprint: None,
        token,
        alias: Some("mobile".into()),
        tofu: true,
        auto_reconnect: true,
        encapsulation: FfiEncapsulation::AnnexB,
    };
    (h, config)
}
async fn accept(h: &QuicHost, rx: &mut Rx, generation: u64) -> HostSession {
    let session = timeout(Duration::from_secs(3), h.accept())
        .await
        .unwrap()
        .unwrap();
    assert!(session.require_inline_headers);
    let connected = event(rx).await;
    assert!(matches!(connected,FfiSessionEvent::Connected{generation:g} if g==generation));
    session
}
async fn open(consumer: Consumer, rx: &mut Rx) -> (QuicHost, HostSession, Arc<FfiSessionClient>) {
    let (h, config) = host();
    let c = FfiSessionClient::connect(config, Box::<Store>::default(), Box::new(consumer)).unwrap();
    let session = accept(&h, rx, 1).await;
    (h, session, c)
}
const KEY: &[u8] = &[
    0, 0, 0, 1, 103, 100, 0, 42, 0xac, 0xd9, 0, 0, 1, 104, 1, 0, 0, 1, 101, 8,
];
async fn send(s: &HostSession, seq: u64, key: bool) {
    let payload = if key { KEY } else { &[0, 0, 1, 65, 2] };
    let header = VideoFrameHeader {
        seq,
        width: 320,
        height: 180,
        codec: VideoCodec::H264,
        chroma: ChromaFormat::Yuv420,
        is_keyframe: key,
        timestamps: Default::default(),
        payload_len: payload.len() as u32,
    };
    s.video
        .send_video_frame(&EncodedPacket {
            header,
            payload: payload.to_vec().into(),
        })
        .await
        .unwrap();
}
async fn picture(rx: &mut Rx, mode: FfiEncapsulation, seq: u64) {
    let Item::Config(cfg) = next(rx).await else {
        panic!("missing config")
    };
    assert_eq!(cfg.encapsulation, mode);
    assert_eq!(cfg.codec_string, "avc1.64002a");
    assert!(cfg.description.ends_with(&[253, 248, 248, 0]));
    let Item::Frame(frame) = next(rx).await else {
        panic!("missing IDR")
    };
    assert!(frame.is_keyframe);
    assert_eq!(frame.seq, seq);
    if mode == FfiEncapsulation::AnnexB {
        assert_eq!(frame.payload, KEY)
    } else {
        assert_eq!(frame.payload, [0, 0, 0, 2, 101, 8])
    }
}
async fn control(s: &mut HostSession) -> ControlMsg {
    loop {
        let msg = timeout(Duration::from_secs(2), s.control_rx.recv_control())
            .await
            .unwrap()
            .unwrap();
        match msg {
            ControlMsg::Ping { client_us } if client_us > 10000 => continue,
            ControlMsg::Pointer { command, .. } => {
                return ControlMsg::Input(command.into_events().1)
            }
            other => return other,
        }
    }
}
async fn pong(s: &mut HostSession, client_us: u64) {
    s.control_tx
        .send_control(&ControlMsg::Pong {
            client_us,
            host_us: localdesk_proto::unix_now_us(),
        })
        .await
        .unwrap();
}
fn stop(c: &FfiSessionClient) {
    c.close();
    assert!(c.wait_stopped(2000));
    assert_eq!(c.phase(), FfiSessionPhase::Closed);
    assert!(!c.send_key(4, true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tofu_encapsulations_and_reconnect() {
    let (h, mut cfg) = host();
    let store = Store::default();
    for mode in [FfiEncapsulation::AnnexB, FfiEncapsulation::LengthPrefixed] {
        let (consumer, mut rx) = Consumer::pair();
        cfg.encapsulation = mode;
        let c = FfiSessionClient::connect(cfg.clone(), Box::new(store.clone()), Box::new(consumer))
            .unwrap();
        let s = accept(&h, &mut rx, 1).await;
        assert_eq!(store.load().unwrap()[0].alias.as_deref(), Some("mobile"));
        send(&s, 1, true).await;
        picture(&mut rx, mode, 1).await;
        s.close("transient");
        assert!(matches!(
            event(&mut rx).await,
            FfiSessionEvent::Reconnecting { attempt: 1 }
        ));
        assert!(c.enter_background());
        assert!(timeout(Duration::from_millis(600), h.accept_admitted()).await.is_err());
        assert!(c.enter_foreground());
        let new = accept(&h, &mut rx, 2).await;
        send(&new, 1, true).await;
        picture(&mut rx, mode, 1).await;
        stop(&c);
        cfg.token = None;
        cfg.tofu = false;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_consumer_isolation() {
    let (mut consumer, mut rx) = Consumer::pair();
    let barrier = Arc::new(Barrier::new(2));
    consumer.slow = Some(barrier.clone());
    let (_h, mut s, c) = open(consumer, &mut rx).await;
    send(&s, 1, true).await;
    picture(&mut rx, FfiEncapsulation::AnnexB, 1).await;
    let start = Instant::now();
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(400));
        barrier.wait();
    });
    let mut key = false;
    let mut pli = false;
    let mut ping = false;
    assert!(c.send_key(4, true) && c.ping(751));
    for seq in 2..=41 {
        send(&s, seq, false).await;
    }
    while !key || !ping {
        match control(&mut s).await {
            ControlMsg::Input(InputEvent::Key {
                scancode: 4,
                pressed: true,
            }) => key = true,
            ControlMsg::Ping { client_us: 751 } => {
                pong(&mut s, 751).await;
                ping = true;
            }
            ControlMsg::RequestKeyframe { .. } => pli = true,
            _ => {}
        }
    }
    assert!(matches!(
        event(&mut rx).await,
        FfiSessionEvent::Pong { client_us: 751 }
    ));
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_millis(150), "{elapsed:?}");
    sleep(Duration::from_millis(100)).await;
    let dropped = c.snapshot_stats().ffi_frames_dropped_slow_consumer;
    assert!(dropped > 0, "slow consumer drop counter stayed zero");
    if !pli {
        assert!(matches!(
            control(&mut s).await,
            ControlMsg::RequestKeyframe { .. }
        ));
    }
    assert!(start.elapsed() < Duration::from_millis(400));
    eprintln!("blocked=400ms frames=40 Pong={elapsed:?} drops={dropped} PLI=true");
    release.join().unwrap();
    send(&s, 42, true).await;
    let Item::Frame(frame) = next(&mut rx).await else { panic!("redundant config on recovery") };
    assert!(frame.is_keyframe);
    assert_eq!(frame.seq, 42);
    assert_eq!(frame.payload, KEY);
    stop(&c);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_order() {
    let (consumer, mut rx) = Consumer::pair();
    let (_h, mut s, c) = open(consumer, &mut rx).await;
    send(&s, 1, true).await;
    picture(&mut rx, FfiEncapsulation::AnnexB, 1).await;
    for n in [4, 5] {
        assert!(c.send_key(n, true));
    }
    assert!(c.send_mouse_button(FfiMouseButton::Left, true, Some(0.5), Some(0.5)));
    assert!(c.enter_background());
    assert!(!c.send_key(6, true));
    for n in [4, 5] {
        assert_eq!(
            control(&mut s).await,
            ControlMsg::Input(InputEvent::Key {
                scancode: n,
                pressed: true
            })
        );
    }
    assert!(matches!(
        control(&mut s).await,
        ControlMsg::Input(InputEvent::MouseButton { pressed: true, .. })
    ));
    assert_eq!(
        control(&mut s).await,
        ControlMsg::Input(InputEvent::ReleaseAll)
    );
    assert_eq!(
        control(&mut s).await,
        ControlMsg::SetStreaming { paused: true }
    );
    assert!(c.enter_foreground());
    assert_eq!(
        control(&mut s).await,
        ControlMsg::SetStreaming { paused: false }
    );
    assert!(matches!(
        control(&mut s).await,
        ControlMsg::RequestKeyframe { reason } if reason.starts_with("failed video stream ")
    ));
    // A backgrounded client can have released its decoder, even though the
    // connection and SPS/PPS did not change. Resume reconfigures exactly once.
    send(&s, 2, true).await;
    picture(&mut rx, FfiEncapsulation::AnnexB, 2).await;
    send(&s, 3, true).await;
    assert!(matches!(next(&mut rx).await, Item::Frame(f) if f.seq == 3 && f.is_keyframe));
    stop(&c);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_takeover_loop_or_auth_retry() {
    let (h, mut cfg) = host();
    for bad in [false, true] {
        let (consumer, mut rx) = Consumer::pair();
        if bad {
            cfg.token = Some("wrong".into());
        }
        let c = FfiSessionClient::connect(cfg.clone(), Box::<Store>::default(), Box::new(consumer))
            .unwrap();
        let expected = if bad {
            assert!(timeout(Duration::from_secs(2), h.accept())
                .await
                .unwrap()
                .is_err());
            FfiDisconnectKind::AuthRejected
        } else {
            let session = accept(&h, &mut rx, 1).await;
            session
                .handle()
                .close(CLOSE_CODE_EVICTED_TAKEOVER, b"taken");
            FfiDisconnectKind::EvictedByTakeover
        };
        assert!(matches!(event(&mut rx).await,FfiSessionEvent::Ended{kind} if kind==expected));
        assert!(c.wait_stopped(2000));
        assert!(timeout(Duration::from_millis(600), h.accept_admitted())
            .await
            .is_err());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_close_and_callback_drop() {
    for _ in 0..5 {
        let (consumer, mut rx) = Consumer::pair();
        let (_h, s, c) = open(consumer, &mut rx).await;
        send(&s, 1, true).await;
        picture(&mut rx, FfiEncapsulation::AnnexB, 1).await;
        let barrier = Arc::new(Barrier::new(5));
        let tasks: Vec<_> = (0..4)
            .map(|_| {
                let c = c.clone();
                let b = barrier.clone();
                thread::spawn(move || {
                    b.wait();
                    for _ in 0..50 {
                        c.send_key(5, true);
                        c.snapshot_stats();
                        c.phase();
                        c.close();
                    }
                })
            })
            .collect();
        barrier.wait();
        for t in tasks {
            t.join().unwrap();
        }
        stop(&c);
        assert!(rx.recv().await.is_none());
        let (consumer, mut rx) = Consumer::pair();
        let last = consumer.last.clone();
        let (_host, mut s, c) = open(consumer, &mut rx).await;
        let weak = Arc::downgrade(&c);
        *last.lock().unwrap() = Some(c);
        pong(&mut s, 991).await;
        assert!(matches!(
            event(&mut rx).await,
            FfiSessionEvent::Pong { client_us: 991 }
        ));
        assert!(weak.upgrade().is_none());
        assert!(timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .is_none());
        let (consumer, mut rx) = Consumer::pair();
        let (_host, _s, c) = open(consumer, &mut rx).await;
        tokio::spawn(async move { drop(c) }).await.unwrap();
        assert!(timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .is_none());
    }
}

#[test]
fn real_bitstreams() {
    for (root, dir, codec, n) in [
        (
            "/var/tmp/localdesk-probe1-webcodecs",
            "captures/ir_off/frames",
            VideoCodec::H264,
            360,
        ),
        (
            "/var/tmp/localdesk-probe1-webcodecs",
            "captures/ir_on/frames",
            VideoCodec::H264,
            360,
        ),
        (
            "/var/tmp/localdesk-probe3",
            "harness/refs/x265_frames",
            VideoCodec::Hevc,
            60,
        ),
    ] {
        let path = std::path::Path::new(root);
        if !path.exists() {
            eprintln!("{root} unavailable, testing embedded {codec:?} access unit");
            let data = if codec == VideoCodec::H264 {
                KEY.to_vec()
            } else {
                // Synthetic IRAP with the x265 reference parameter sets.
                vec![
                    0, 0, 0, 1, 64, 1, 12, 1, 255, 255, 1, 96, 0, 0, 3, 0, 144, 0, 0, 3, 0, 0, 3,
                    0, 123, 149, 152, 9, 0, 0, 0, 1, 66, 1, 1, 1, 96, 0, 0, 3, 0, 144, 0, 0, 3, 0,
                    0, 3, 0, 123, 160, 3, 192, 128, 16, 229, 150, 86, 105, 36, 202, 240, 22, 128,
                    128, 0, 0, 3, 0, 128, 0, 0, 30, 4, 0, 0, 0, 1, 68, 1, 193, 114, 180, 98, 64, 0,
                    0, 1, 38, 1, 136,
                ]
            };
            let info = analyze_annexb(codec.into(), data).unwrap();
            assert!(info.is_keyframe && info.has_inline_parameter_sets);
            assert!(
                !build_decoder_description(codec.into(), info.parameter_sets)
                    .unwrap()
                    .is_empty()
            );
            continue;
        }
        let mut gate = FrameGate::default();
        let mut configs = 0;
        for seq in 0..n {
            let data = std::fs::read(path.join(dir).join(format!("{seq:06}.bin"))).unwrap();
            let f = AnnexBFrame::parse(&data, codec);
            let h = VideoFrameHeader {
                seq,
                width: 1920,
                height: 1080,
                codec,
                chroma: ChromaFormat::Yuv420,
                is_keyframe: f.is_keyframe(),
                timestamps: Default::default(),
                payload_len: data.len() as u32,
            };
            let info = analyze_annexb(codec.into(), data.clone()).unwrap();
            assert_eq!(
                info.is_keyframe,
                seq == 0 || (seq == 29 && codec == VideoCodec::Hevc)
            );
            if let GateOutput::Config { description, .. } = gate.accept(&f, &h).unwrap().unwrap() {
                assert_eq!(
                    description,
                    build_decoder_description(codec.into(), info.parameter_sets).unwrap()
                );
                configs += 1;
            }
            let expected = f.to_length_prefixed(true, 4).unwrap();
            assert!(!expected.is_empty());
            assert_eq!(
                expected,
                convert_annexb_to_length_prefixed(codec.into(), data, true).unwrap()
            );
        }
        assert_eq!(configs, 1);
        eprintln!("{dir} {n}/{n} accepted");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_does_not_wait_for_blocked_callback() {
    let (mut consumer, mut rx) = Consumer::pair();
    let gate = Arc::new(Barrier::new(2));
    consumer.slow = Some(gate.clone());
    let (_host, s, c) = open(consumer, &mut rx).await;
    send(&s, 1, true).await;
    picture(&mut rx, FfiEncapsulation::AnnexB, 1).await;
    for seq in 2..5 {
        send(&s, seq, false).await;
    }
    let unblock = thread::spawn(move || {
        thread::sleep(Duration::from_millis(400));
        gate.wait();
    });
    let start = Instant::now();
    c.close();
    assert!(start.elapsed() < Duration::from_millis(150));
    assert!(!c.wait_stopped(5));
    unblock.join().unwrap();
    assert!(c.wait_stopped(2000));
    assert!(rx.recv().await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_persistence_closes_connection() {
    struct Fault;
    impl FfiKnownHostStore for Fault {
        fn load(&self) -> Result<Vec<FfiKnownHostEntry>, FfiError> {
            Ok(vec![])
        }
        fn save(&self, _: Vec<FfiKnownHostEntry>) -> Result<(), FfiError> {
            Err(FfiError::KnownHostStore("write failed".into()))
        }
    }
    let (h, cfg) = host();
    let (consumer, mut rx) = Consumer::pair();
    let c = FfiSessionClient::connect(cfg, Box::new(Fault), Box::new(consumer)).unwrap();
    let s = timeout(Duration::from_secs(2), h.accept())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        event(&mut rx).await,
        FfiSessionEvent::Ended {
            kind: FfiDisconnectKind::KnownHostStore
        }
    ));
    assert!(c.wait_stopped(2000));
    let reason = timeout(Duration::from_secs(2), s.conn.closed())
        .await
        .unwrap();
    assert!(
        reason.to_string().contains("known_hosts save failed"),
        "{reason}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_disconnect_waits_for_foreground() {
    let (consumer, mut rx) = Consumer::pair();
    let (h, s, c) = open(consumer, &mut rx).await;
    assert!(!c.reconnect_now());
    assert!(c.enter_background());
    s.close("transient");
    assert!(timeout(Duration::from_millis(1200), h.accept_admitted()).await.is_err());
    assert!(!c.reconnect_now());
    assert!(rx.try_recv().is_err());
    assert!(matches!(c.phase(), FfiSessionPhase::Reconnecting { banner } if banner == "PAUSED IN BACKGROUND"));
    let start = Instant::now();
    assert!(c.enter_foreground());
    assert!(matches!(event(&mut rx).await, FfiSessionEvent::Reconnecting { attempt: 1 }));
    let resumed = accept(&h, &mut rx, 2).await;
    send(&resumed, 1, true).await;
    picture(&mut rx, FfiEncapsulation::AnnexB, 1).await;
    println!("foreground to generation 2 IDR {:?}", start.elapsed());
    assert!(start.elapsed() < Duration::from_millis(1000));
    stop(&c);
    assert!(!c.reconnect_now());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backoff_interrupts_for_button_and_foreground() {
    for button in [true, false] {
        let (consumer, mut rx) = Consumer::pair();
        let (h, s, c) = open(consumer, &mut rx).await;
        s.close("transient");
        assert!(matches!(event(&mut rx).await, FfiSessionEvent::Reconnecting { attempt: 1 }));
        let incoming = timeout(Duration::from_secs(2), h.accept_admitted()).await.unwrap().unwrap();
        drop(incoming);
        assert!(matches!(event(&mut rx).await, FfiSessionEvent::Reconnecting { attempt: 2 }));
        let start = Instant::now();
        assert!(if button { c.reconnect_now() } else { c.enter_foreground() });
        let _resumed = accept(&h, &mut rx, 2).await;
        println!("button={button} wake {:?}", start.elapsed());
        assert!(start.elapsed() < Duration::from_millis(500));
        stop(&c);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_flight_pause_and_reset_wakes_without_video() {
    let (mut consumer, mut rx) = Consumer::pair();
    let (tx, mut resets) = mpsc::unbounded_channel();
    consumer.resets = Some(tx);
    let (h, s, c) = open(consumer, &mut rx).await;
    assert_eq!(timeout(Duration::from_secs(1), resets.recv()).await.unwrap(), Some(1));
    s.close("transient");
    assert!(matches!(event(&mut rx).await, FfiSessionEvent::Reconnecting { attempt: 1 }));
    let incoming = timeout(Duration::from_secs(2), h.accept_admitted()).await.unwrap().unwrap();
    assert!(c.enter_background());
    let mut resumed = h.complete_handshake(incoming).await.unwrap();
    assert!(resumed.require_inline_headers);
    assert!(matches!(event(&mut rx).await, FfiSessionEvent::Connected { generation: 2 }));
    assert_eq!(control(&mut resumed).await, ControlMsg::SetStreaming { paused: true });
    assert!(timeout(Duration::from_millis(100), resets.recv()).await.is_err());
    assert!(c.enter_foreground());
    assert_eq!(timeout(Duration::from_millis(500), resets.recv()).await.unwrap(), Some(2));
    stop(&c);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_close_interrupts_background_wait() {
    let (consumer, mut rx) = Consumer::pair();
    let (_host, session, client) = open(consumer, &mut rx).await;
    assert!(client.enter_background());
    session.close("transient");
    timeout(Duration::from_secs(1), async {
        loop {
            if matches!(client.phase(), FfiSessionPhase::Reconnecting { banner }
                if banner == "PAUSED IN BACKGROUND")
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    stop(&client);
    assert!(!client.enter_foreground());
    assert!(!client.reconnect_now());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automatic_and_manual_repair_on_wire() {
    let (consumer, mut rx) = Consumer::pair();
    let (_h, mut peer, client) = open(consumer, &mut rx).await;
    send(&peer, 1, true).await;
    picture(&mut rx, FfiEncapsulation::AnnexB, 1).await;
    for (manual, expected) in [(false, "failed video stream 0"), (true, "user key K")] {
        assert!(if manual {
            client.request_keyframe()
        } else {
            client.request_recovery(Some(1))
        });
        let ControlMsg::RequestKeyframe { reason } = control(&mut peer).await else {
            panic!("missing PLI");
        };
        assert_eq!(reason, expected);
    }
    stop(&client);
}

#[tokio::test]
async fn monitor_list_hides_cursor() {
    let (consumer, mut rx) = Consumer::pair();
    let (_host, mut peer, client) = open(consumer, &mut rx).await;
    peer.control_tx.send_control(&ControlMsg::CursorShape {
        shape_hash: 7, width: 1, height: 1, hotspot_x: 0, hotspot_y: 0, rgba: vec![255; 4], visible: true,
    }).await.unwrap();
    assert!(matches!(event(&mut rx).await, FfiSessionEvent::CursorUpdated {cursor} if cursor.active));
    peer.control_tx.send_control(&ControlMsg::CursorPos { x: 0.25, y: 0.5, visible: true }).await.unwrap();
    assert!(matches!(event(&mut rx).await, FfiSessionEvent::CursorUpdated {cursor} if cursor.visible));
    peer.control_tx.send_control(&ControlMsg::MonitorList { monitors: vec![], active_index: 0 }).await.unwrap();
    let mut hidden = false;
    let mut monitors = false;
    for _ in 0..2 {
        match event(&mut rx).await {
            FfiSessionEvent::CursorUpdated {cursor} => hidden = !cursor.visible,
            FfiSessionEvent::Monitors {..} => monitors = true,
            _ => {}
        }
    }
    assert!(hidden && monitors);
    stop(&client);
}

#[tokio::test]
async fn pause_invalidates_mailbox_until_resume() {
    let (consumer, mut rx) = Consumer::pair();
    let (_host, mut peer, client) = open(consumer, &mut rx).await;
    assert!(client.set_streaming_paused(true));
    assert_eq!(control(&mut peer).await, ControlMsg::SetStreaming { paused: true });
    send(&peer, 1, true).await;
    assert!(timeout(Duration::from_millis(200), rx.recv()).await.is_err());
    assert!(client.set_streaming_paused(false));
    send(&peer, 2, true).await;
    picture(&mut rx, FfiEncapsulation::AnnexB, 2).await;
    stop(&client);
}
