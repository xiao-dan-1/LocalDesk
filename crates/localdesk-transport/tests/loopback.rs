use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use bytes::Bytes;
use localdesk_core::EncodedPacket;
use localdesk_proto::{
    unix_now_us, ChromaFormat, ControlMsg, FrameTimestamps, InputEvent, VideoCodec,
    VideoFrameHeader,
};
use localdesk_transport::{
    ConnectFailure, DisconnectKind, HostIdentity, HostInfo, PairingRejectedError, QuicClient, QuicHost,
    CLOSE_CODE_EVICTED_TAKEOVER, CLOSE_CODE_NORMAL,
};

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

    let error = client_res.err().expect("client should fail on wrong pairing token");
    let rejected = error.downcast_ref::<PairingRejectedError>().expect("expected Reject");
    assert_eq!(rejected.reason, "invalid pairing token");
    assert_eq!(error.to_string(), "host rejected pairing: invalid pairing token");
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
    let error = client_res.err().expect("client should fail TLS verification on mismatched fingerprint");
    assert!(error.downcast_ref::<PairingRejectedError>().is_none());
    assert_eq!(
        error.downcast_ref::<ConnectFailure>(),
        Some(&ConnectFailure::Certificate)
    );

    let _ = host_task.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tofu_connect_pins_fingerprint_and_rejects_changed_cert() {
    let identity1 = HostIdentity::generate().expect("generate identity 1");
    let expected_fp = identity1.fingerprint_sha256.clone();
    let token = identity1.pairing_token.clone();

    let host1 = QuicHost::bind(
        localhost_any(),
        identity1,
        HostInfo {
            host_name: "tofu-host".to_string(),
            width: 1280,
            height: 720,
            codec: VideoCodec::H264,
            encoder_name: "libx264".to_string(),
            chroma: ChromaFormat::Yuv444,
        },
    )
    .expect("bind host 1");
    let addr1 = host1.local_addr().expect("addr 1");
    let host1_task = tokio::spawn(async move { host1.accept().await });

    let (client1, _welcome, pinned_fp) =
        QuicClient::connect_tofu(addr1, &token, "tofu-viewer")
            .await
            .expect("TOFU connect should succeed");
    assert_eq!(pinned_fp, expected_fp);
    client1.close("done");
    let sess1 = host1_task.await.expect("join host1").expect("host1 ok");
    sess1.close("done");

    // Reconnecting with a different host certificate against the pinned fingerprint fails.
    let identity2 = HostIdentity::generate().expect("generate identity 2").with_token(token.clone()).expect("valid token");
    assert_ne!(identity2.fingerprint_sha256, pinned_fp);
    let host2 = QuicHost::bind(
        localhost_any(),
        identity2,
        HostInfo {
            host_name: "impostor-host".to_string(),
            width: 1280,
            height: 720,
            codec: VideoCodec::H264,
            encoder_name: "libx264".to_string(),
            chroma: ChromaFormat::Yuv444,
        },
    )
    .expect("bind host 2");
    let addr2 = host2.local_addr().expect("addr 2");
    let host2_task = tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_secs(2), host2.accept()).await;
    });

    let err = QuicClient::connect(addr2, &pinned_fp, &token, "tofu-viewer").await;
    assert!(
        err.is_err(),
        "pinned reconnect must reject changed host certificate"
    );
    let _ = host2_task.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_handle_classifies_takeover_eviction_vs_normal_host_restart() {
    let identity = HostIdentity::generate().expect("generate identity");
    let fp = identity.fingerprint_sha256.clone();
    let token = identity.pairing_token.clone();

    let host = QuicHost::bind(
        localhost_any(),
        identity,
        HostInfo {
            host_name: "evict-host".to_string(),
            width: 1280,
            height: 720,
            codec: VideoCodec::H264,
            encoder_name: "libx264".to_string(),
            chroma: ChromaFormat::Yuv444,
        },
    )
    .expect("bind host");
    let addr = host.local_addr().expect("local addr");

    let host_task = tokio::spawn(async move {
        let s1 = host.accept().await.expect("accept client 1");
        let s2 = host.accept().await.expect("accept client 2");
        (s1, s2, host)
    });

    let (mut c1, _) = QuicClient::connect(addr, &fp, &token, "viewer-1")
        .await
        .expect("connect c1");
    let (mut c2, _) = QuicClient::connect(addr, &fp, &token, "viewer-2")
        .await
        .expect("connect c2");

    let (s1, s2, _host) = host_task.await.expect("join host");
    let h1 = c1.handle();
    let h2 = c2.handle();

    s1.handle()
        .close(CLOSE_CODE_EVICTED_TAKEOVER, b"replaced by new viewer session");
    let _ = c1.control_rx.recv_control().await;
    assert_eq!(h1.disconnect_kind(), DisconnectKind::EvictedByTakeover);
    assert!(!h1.disconnect_kind().is_retryable());

    s2.handle().close(CLOSE_CODE_NORMAL, b"host shutting down");
    let _ = c2.control_rx.recv_control().await;
    assert_eq!(
        h2.disconnect_kind(),
        DisconnectKind::Recoverable("host shutting down".to_string())
    );
    assert!(h2.disconnect_kind().is_retryable());
}

fn limited_host(config: localdesk_transport::AuthLimitConfig) -> anyhow::Result<QuicHost> {
    QuicHost::bind_with_auth_limit(
        localhost_any(),
        HostIdentity::generate()?,
        HostInfo {
            host_name: "limited".into(),
            width: 640,
            height: 360,
            codec: VideoCodec::H264,
            encoder_name: "test".into(),
            chroma: ChromaFormat::Yuv420,
        },
        config,
    )
}

#[tokio::test]
async fn pairing_limit_rejects_even_correct_token_after_three_failures() -> anyhow::Result<()> {
    let host = limited_host(localdesk_transport::AuthLimitConfig {
        source_failure_limit: 3,
        base_cooldown: Duration::from_secs(10),
        ..Default::default()
    })?;
    let addr = host.local_addr()?;
    let id = host.identity();
    for token in ["wrong", "wrong", "wrong", id.pairing_token.as_str()] {
        let (server, client) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                host.accept(),
                QuicClient::connect(addr, &id.fingerprint_sha256, token, "test")
            )
        })
        .await?;
        assert!(server.is_err());
        let Err(error) = client else {
            anyhow::bail!("unexpected acceptance")
        };
        let reject = error.downcast::<PairingRejectedError>()?;
        if token == "wrong" {
            assert_eq!(reject.reason, "invalid pairing token");
        } else {
            assert!(reject.reason.contains("rate limited"), "{}", reject.reason);
        }
    }
    Ok(())
}

#[tokio::test]
async fn pairing_slots_cover_tls_through_hello_and_return_on_disconnect() -> anyhow::Result<()> {
    use quinn::crypto::rustls::QuicClientConfig;
    use std::sync::Arc;
    use tokio::time::timeout;
    let host = Arc::new(limited_host(localdesk_transport::AuthLimitConfig {
        max_concurrent_handshakes: 2,
        ..Default::default()
    })?);
    let addr = host.local_addr()?;
    let id = host.identity();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(id.cert_der.clone())?;
    let mut tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![localdesk_transport::ALPN_LOCALDESK_V5.to_vec()];
    let mut endpoint = quinn::Endpoint::client(localhost_any())?;
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(tls)?,
    )));
    let mut slow = Vec::new();
    for _ in 0..2 {
        let h = host.clone();
        let task = tokio::spawn(async move { h.accept().await });
        let conn = timeout(
            Duration::from_secs(2),
            endpoint.connect(addr, "localdesk.local")?,
        )
        .await??;
        slow.push((conn, task));
    }
    let third = endpoint.connect(addr, "localdesk.local")?;
    tokio::select! {
        _ = host.accept_admitted() => anyhow::bail!("third handshake admitted"),
        result = timeout(Duration::from_secs(1),third) => {
            assert!(matches!(result?,Err(quinn::ConnectionError::ConnectionClosed(e))
                if e.error_code == quinn::TransportErrorCode::CONNECTION_REFUSED));
        }
    }
    for (conn, task) in slow {
        conn.close(0u32.into(), b"done");
        assert!(timeout(Duration::from_secs(2), task).await??.is_err());
    }
    let (server, client) = timeout(Duration::from_secs(2), async {
        tokio::join!(
            host.accept(),
            QuicClient::connect(addr, &id.fingerprint_sha256, &id.pairing_token, "test")
        )
    })
    .await?;
    server?;
    client?;
    Ok(())
}
