use super::{
    input::{run_control_writer, ControlTx, QueuedControl},
    shared::ResolutionRequest,
};
use anyhow::{bail, Result};
use localdesk_core::{RawFrame, ResolutionMatchOutcome, ScreenCapturer, SyntheticCapturer};
use localdesk_media::EncoderPreference;
use localdesk_proto::{ChromaFormat, ControlMsg};
use localdesk_transport::QuicClient;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

#[test]
fn resolution_request_order_reconnect_and_fallback() {
    let mut request = ResolutionRequest::default();
    let (tx, mut rx) = ControlTx::channel();
    let wanted = QueuedControl::Single(ControlMsg::MatchResolution {
        width: 1920,
        height: 1080,
    });
    request.connected(true, true, (2560, 1440), &tx);
    assert!(rx.try_recv().is_err());
    request.display_ready((1920, 1080));
    assert_eq!(rx.try_recv().expect("late display"), wanted);
    request.display_ready((1920, 1080));
    request.disconnected();
    request.connected(true, false, (2560, 1440), &tx);
    request.connected(false, true, (2560, 1440), &tx);
    request.connected(true, true, (1920, 1080), &tx);
    assert!(rx.try_recv().is_err());
    request.connected(true, true, (2560, 1440), &tx);
    assert_eq!(rx.try_recv().expect("reconnected"), wanted);
    assert!(rx.try_recv().is_err());
}

#[test]
fn resolution_takeover_stale_welcome() {
    for list_first in [false, true] {
        let mut request = ResolutionRequest::default();
        let (tx, mut rx) = ControlTx::channel();
        request.display_ready((1920, 1080));
        if list_first {
            request.initial_monitor((2560, 1440));
        }
        request.connected(true, true, (1920, 1080), &tx);
        if !list_first {
            assert!(rx.try_recv().is_err());
            request.initial_monitor((2560, 1440));
        }
        assert!(matches!(
            rx.try_recv(),
            Ok(QueuedControl::Single(ControlMsg::MatchResolution {
                width: 1920,
                height: 1080
            }))
        ));
        request.initial_monitor((1600, 900));
        assert!(rx.try_recv().is_err());
        request.disconnected();
        request.connected(true, true, (1920, 1080), &tx);
        request.initial_monitor((1920, 1080));
        request.initial_monitor((1600, 900));
        assert!(rx.try_recv().is_err());
    }
}

#[derive(Default)]
struct Counts {
    matched: AtomicUsize,
    restored: AtomicUsize,
}
struct Mock {
    frame: SyntheticCapturer,
    counts: Arc<Counts>,
    active: bool,
}

impl ScreenCapturer for Mock {
    fn resolution(&self) -> (u32, u32) {
        self.frame.resolution()
    }
    fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        self.frame.next_frame()
    }
    fn supports_resolution_match(&self) -> bool {
        true
    }
    fn match_resolution(&mut self, width: u32, height: u32) -> Result<ResolutionMatchOutcome> {
        self.counts.matched.fetch_add(1, Ordering::SeqCst);
        self.frame = SyntheticCapturer::new(width, height);
        self.active = true;
        Ok(ResolutionMatchOutcome {
            applied: true,
            width,
            height,
            reason: "matched".into(),
        })
    }
    fn monitors(&self) -> (Vec<localdesk_core::CaptureMonitor>, usize) {
        let (mut monitors, _) = self.frame.monitors();
        monitors.push(localdesk_core::CaptureMonitor {
            index: 1,
            name: "second".into(),
            width: 800,
            height: 600,
            is_primary: false,
        });
        (monitors, 0)
    }
    fn switch_monitor(&mut self, index: usize) -> Result<bool> {
        assert_eq!(index, 1);
        assert!(!self.active, "must restore before switching");
        self.frame = SyntheticCapturer::new(800, 600);
        Ok(true)
    }
    fn restore_resolution(&mut self) -> Result<bool> {
        if !self.active {
            return Ok(false);
        }
        self.frame = SyntheticCapturer::new(320, 240);
        self.active = false;
        self.counts.restored.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
}

#[derive(Debug, PartialEq)]
enum Case {
    Disconnect,
    Default,
    Unsupported,
    Takeover,
    Switch,
    Shutdown,
}

async fn run(case: Case) -> Result<()> {
    let counts = Arc::new(Counts::default());
    let frame = SyntheticCapturer::new(320, 240);
    let capture: Box<dyn ScreenCapturer> = if case == Case::Unsupported {
        Box::new(frame)
    } else {
        Box::new(Mock {
            frame,
            counts: counts.clone(),
            active: false,
        })
    };
    let prepared = crate::host::prepare_host_with_capturer(
        "127.0.0.1:0".parse()?,
        capture,
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        30,
        true,
    )?;
    let addr = prepared.local_addr()?;
    let fp = prepared.fingerprint().to_owned();
    let token = prepared.pairing_token().to_owned();
    let stop = Arc::new(AtomicBool::new(false));
    let host = tokio::spawn(crate::host::serve_sessions(prepared, stop.clone()));
    let result = tokio::time::timeout(Duration::from_secs(6), async {
        let (client, welcome) = QuicClient::connect(addr, &fp, &token, "resolution-test").await?;
        let ControlMsg::Welcome { width, height, .. } = welcome else {
            bail!("welcome missing")
        };
        let v4 = client.resolution_match_enabled();
        let handle = client.handle();
        let (tx, rx) = ControlTx::channel();
        let writer = tokio::spawn(run_control_writer(
            client.control_tx,
            rx,
            Arc::default(),
            Arc::default(),
        ));
        let mut ctrl = client.control_rx;
        let mut request = ResolutionRequest::default();
        request.connected(case != Case::Default, v4, (width, height), &tx);
        request.display_ready((640, 480));
        let changed = !matches!(case, Case::Unsupported | Case::Default);
        let mut got_reply = case == Case::Default;
        let mut got_list = !changed;
        while !got_reply || !got_list {
            match ctrl.recv_control().await? {
                ControlMsg::ResolutionMatchResult {
                    applied,
                    width,
                    height,
                    reason,
                } => {
                    eprintln!("applied={applied} {width}x{height} {reason}");
                    assert_eq!(applied, changed);
                    assert_eq!(
                        (width, height),
                        if changed { (640, 480) } else { (320, 240) }
                    );
                    if !changed {
                        assert!(reason.contains("unsupported"));
                    }
                    got_reply = true;
                }
                ControlMsg::MonitorList { monitors, .. } if monitors[0].width == 640 => {
                    got_list = true
                }
                _ => {}
            }
        }
        tx.send(ControlMsg::Ping { client_us: 42 })?;
        while !matches!(
            ctrl.recv_control().await?,
            ControlMsg::Pong { client_us: 42, .. }
        ) {}
        loop {
            let packet = client.video.recv_video_frame().await?;
            if packet.header.width == if changed { 640 } else { 320 } {
                break;
            }
        }
        assert_eq!(counts.matched.load(Ordering::SeqCst), usize::from(changed));
        if case == Case::Shutdown {
            stop.store(true, Ordering::Release);
        } else if case == Case::Switch {
            tx.send(ControlMsg::SwitchMonitor { index: 1 })?;
            loop {
                if let ControlMsg::MonitorList { monitors, .. } = ctrl.recv_control().await? {
                    if monitors[0].width == 800 {
                        break;
                    }
                }
            }
            handle.close(0, b"switch complete");
        } else if case == Case::Takeover {
            let (mut next, _) = QuicClient::connect(addr, &fp, &token, "takeover").await?;
            loop {
                if let ControlMsg::MonitorList { monitors, .. } =
                    next.control_rx.recv_control().await?
                {
                    if monitors[0].width == 320 {
                        break;
                    }
                }
            }
            next.close("done");
        } else {
            handle.close(0, b"disconnect");
        }
        if changed {
            while counts.restored.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        drop(tx);
        writer.await?;
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop.store(true, Ordering::Release);
    host.await??;
    result??;
    eprintln!(
        "{case:?} matched={} restored={}",
        counts.matched.load(Ordering::SeqCst),
        counts.restored.load(Ordering::SeqCst)
    );
    assert_eq!(
        counts.matched.load(Ordering::SeqCst),
        counts.restored.load(Ordering::SeqCst)
    );
    Ok(())
}

#[tokio::test]
async fn resolution_disconnect() -> Result<()> {
    run(Case::Disconnect).await
}
#[tokio::test]
async fn resolution_default_off() -> Result<()> {
    run(Case::Default).await
}
#[tokio::test]
async fn resolution_unsupported() -> Result<()> {
    run(Case::Unsupported).await
}
#[tokio::test]
async fn resolution_takeover() -> Result<()> {
    run(Case::Takeover).await
}
#[tokio::test]
async fn resolution_shutdown() -> Result<()> {
    run(Case::Shutdown).await
}

#[tokio::test]
async fn resolution_switch_monitor() -> Result<()> {
    run(Case::Switch).await
}
