use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use bytes::Bytes;
use localdesk_core::EncodedPacket;
use localdesk_proto::{
    unix_now_us, ChromaFormat, ControlMsg, FrameTimestamps, InputEvent, VideoCodec,
    VideoFrameHeader,
};
use localdesk_transport::{HostIdentity, HostInfo, QuicClient, QuicHost};

fn localhost_any() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loopback_handshake_control_and_60_frames() {
    let identity = HostIdentity::generate().expect("generate identity");
    let fingerprint = identity.fingerprint_sha256.clone();
    let token = identity.pairing_token.clone();

    let host = QuicHost::bind(
        localhost_any(),
        identity,
        HostInfo {
            host_name: "test-host".to_string(),
            width: 1920,
            height: 1080,
            codec: VideoCodec::H264,
            encoder_name: "h264_nvenc".to_string(),
            chroma: ChromaFormat::Yuv444,
        },
    )
    .expect("bind QUIC host");
    let addr = host.local_addr().expect("host local addr");

    let host_task = tokio::spawn(async move {
        let mut session = host.accept().await.expect("accept viewer");

        // Receive InputEvent and RequestKeyframe on control channel
        let msg1 = session
            .control_rx
            .recv_control()
            .await
            .expect("recv control 1");
        assert_eq!(
            msg1,
            ControlMsg::Input(InputEvent::Key {
                scancode: 30,
                pressed: true
            })
        );

        let msg2 = session
            .control_rx
            .recv_control()
            .await
            .expect("recv control 2");
        assert_eq!(
            msg2,
            ControlMsg::RequestKeyframe {
                reason: "initial sync".to_string()
            }
        );

        session
            .control_tx
            .send_control(&ControlMsg::CursorPos {
                x: 0.42,
                y: 0.75,
                visible: true,
            })
            .await
            .expect("send cursor pos");

        // Stream 60 synthetic encoded frames
        for seq in 0..60u64 {
            let now = unix_now_us();
            let payload = Bytes::from(vec![(seq & 0xff) as u8; 4096 + (seq as usize * 17)]);
            let packet = EncodedPacket {
                header: VideoFrameHeader {
                    seq,
                    width: 1920,
                    height: 1080,
                    codec: VideoCodec::H264,
                    chroma: ChromaFormat::Yuv420,
                    is_keyframe: seq % 30 == 0,
                    timestamps: FrameTimestamps {
                        capture_us: now,
                        encode_done_us: now + 50,
                        ..Default::default()
                    },
                    payload_len: payload.len() as u32,
                },
                payload,
            };
            session
                .video
                .send_video_frame(&packet)
                .await
                .expect("send video frame");
        }

        // Keep session alive briefly while client reads remaining frames
        tokio::time::sleep(Duration::from_millis(200)).await;
        session
    });

    let (mut client, welcome) = QuicClient::connect(addr, &fingerprint, &token, "test-viewer")
        .await
        .expect("connect to host");

    assert_eq!(
        welcome,
        ControlMsg::Welcome {
            host_name: "test-host".to_string(),
            width: 1920,
            height: 1080,
            codec: VideoCodec::H264,
            encoder_name: "h264_nvenc".to_string(),
            chroma: ChromaFormat::Yuv444,
        }
    );

    client
        .control_tx
        .send_control(&ControlMsg::Input(InputEvent::Key {
            scancode: 30,
            pressed: true,
        }))
        .await
        .expect("send input event");
    client
        .control_tx
        .send_control(&ControlMsg::RequestKeyframe {
            reason: "initial sync".to_string(),
        })
        .await
        .expect("send keyframe request");

    let cursor_msg = client
        .control_rx
        .recv_control()
        .await
        .expect("recv cursor pos");
    assert_eq!(
        cursor_msg,
        ControlMsg::CursorPos {
            x: 0.42,
            y: 0.75,
            visible: true,
        }
    );

    let mut received: HashMap<u64, EncodedPacket> = HashMap::new();
    for _ in 0..60 {
        let pkt = client
            .video
            .recv_video_frame()
            .await
            .expect("recv video frame");
        assert!(pkt.header.timestamps.recv_us >= pkt.header.timestamps.send_us);
        assert_eq!(pkt.payload.len(), pkt.header.payload_len as usize);
        received.insert(pkt.header.seq, pkt);
    }

    assert_eq!(received.len(), 60);
    for seq in 0..60u64 {
        let pkt = received.get(&seq).expect("missing frame seq");
        let expected_len = 4096 + (seq as usize * 17);
        assert_eq!(pkt.payload.len(), expected_len);
        assert!(pkt.payload.iter().all(|&b| b == (seq & 0xff) as u8));
        assert_eq!(pkt.header.is_keyframe, seq % 30 == 0);
    }

    client.close("done");
    let host_session = host_task.await.expect("host task join");
    host_session.close("done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_wrong_pairing_token() {
    let identity = HostIdentity::generate().expect("generate identity");
    let fingerprint = identity.fingerprint_sha256.clone();
    let wrong_token = if identity.pairing_token == "000000" {
        "999999".to_string()
    } else {
        "000000".to_string()
    };

    let host = QuicHost::bind(
        localhost_any(),
        identity,
        HostInfo {
            host_name: "test-host".to_string(),
            width: 1280,
            height: 720,
            codec: VideoCodec::H264,
            encoder_name: "libx264".to_string(),
            chroma: ChromaFormat::Yuv420,
        },
    )
    .expect("bind host");
    let addr = host.local_addr().expect("local addr");

    let host_task = tokio::spawn(async move { host.accept().await });
    let client_res = QuicClient::connect(addr, &fingerprint, &wrong_token, "bad-viewer").await;

    assert!(client_res.is_err(), "client should fail on wrong pairing token");
    let host_res = host_task.await.expect("join host task");
    assert!(host_res.is_err(), "host should reject wrong pairing token");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_wrong_cert_fingerprint() {
    let identity = HostIdentity::generate().expect("generate identity");
    let token = identity.pairing_token.clone();
    let wrong_fingerprint = "0".repeat(64);

    let host = QuicHost::bind(
        localhost_any(),
        identity,
        HostInfo {
            host_name: "test-host".to_string(),
            width: 1280,
            height: 720,
            codec: VideoCodec::H264,
            encoder_name: "libx264".to_string(),
            chroma: ChromaFormat::Yuv420,
        },
    )
    .expect("bind host");
    let addr = host.local_addr().expect("local addr");

    let host_task = tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_secs(2), host.accept()).await;
    });

    let client_res = QuicClient::connect(addr, &wrong_fingerprint, &token, "viewer").await;
    assert!(
        client_res.is_err(),
        "client should fail TLS verification on mismatched fingerprint"
    );

    let _ = host_task.await;
}
