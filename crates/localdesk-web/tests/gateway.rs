use anyhow::{Context, Result, bail};
use localdesk_core::EncodedPacket;
use localdesk_proto::{ChromaFormat, ControlMsg, PointerCommand, VideoCodec, VideoFrameHeader};
use localdesk_transport::{HostIdentity, HostInfo, HostSession, QuicHost, CLOSE_CODE_EVICTED_TAKEOVER};
use serde_json::{Value, json};
use std::{io::{BufRead, BufReader}, net::SocketAddr, path::PathBuf, process::{Child,Command,Stdio}, time::Duration};
use tokio::{io::{AsyncReadExt,AsyncWriteExt}, net::TcpStream, time::timeout};

const SECRET: &str = "fixture-private-value";
const WAIT: Duration = Duration::from_secs(5);
const HELLO: &str = r#"{"type":"client_hello","codecs":["h264"],"allow_intra_refresh":true,"encapsulation":"annexb"}"#;

struct Gateway {
    child: Child,
    dir: PathBuf,
    addr: SocketAddr,
    token: String,
    output: BufReader<std::process::ChildStdout>,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Gateway {
    async fn new(host: &QuicHost, options: &[&str]) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("web-test-{}",rand::random::<u64>()));
        std::fs::create_dir(&dir)?;
        let mut child = Command::new(env!("CARGO_BIN_EXE_localdesk-web"))
            .args(["--tofu",&host.local_addr()?.to_string()]).args(options)
            .env("APPDATA",&dir).env("XDG_CONFIG_HOME",&dir).env("LOCALDESK_TOKEN",SECRET)
            .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let mut output = BufReader::new(child.stdout.take().context("stdout")?);
        let mut line = String::new();
        output.read_line(&mut line)?;
        let addr = line.trim().strip_prefix("LOCALDESK_WEB_URL=http://").context("url")?
            .trim_end_matches('/').parse()?;
        let mut gateway = Self {child,dir,addr,token:String::new(),output};
        let page = gateway.get("/", &addr.to_string()).await?;
        assert!(!page.contains(SECRET));
        gateway.token = page.split("localdesk-ws-token\" content=\"").nth(1)
            .and_then(|rest| rest.split('"').next()).context("meta")?.to_string();
        assert_eq!(gateway.token.len(),32);
        Ok(gateway)
    }

    async fn get(&self, path:&str, host:&str) -> Result<String> {
        let mut s = TcpStream::connect(self.addr).await?;
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes()).await?;
        let mut body = String::new();
        timeout(WAIT,s.read_to_string(&mut body)).await??;
        Ok(body)
    }

    async fn upgrade(&self, path:&str, origin:&str, version:&str) -> Result<(u16,TcpStream)> {
        let mut s = TcpStream::connect(self.addr).await?;
        let origin = if origin.is_empty() { String::new() } else { format!("Origin: {origin}\r\n") };
        let req = format!("GET {path} HTTP/1.1\r\nHost: {}\r\n{origin}Connection: keep-alive, Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: {version}\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",self.addr);
        s.write_all(req.as_bytes()).await?;
        let mut response = vec![];
        while !response.ends_with(b"\r\n\r\n") {
            response.push(timeout(WAIT,s.read_u8()).await??);
        }
        Ok((std::str::from_utf8(&response[9..12])?.parse()?,s))
    }

    async fn socket(&self) -> Result<TcpStream> {
        let (status,s) = self.upgrade(&format!("/ws?token={}",self.token),
            &format!("http://{}",self.addr),"13").await?;
        assert_eq!(status,101);
        Ok(s)
    }

    async fn tab(&self) -> Result<TcpStream> {
        let mut s = self.socket().await?;
        send(&mut s,129,HELLO).await?;
        Ok(s)
    }
}

fn bind(addr:SocketAddr, id:HostIdentity) -> Result<QuicHost> {
    QuicHost::bind_with_capabilities(addr,id,HostInfo {host_name:"test".into(),width:320,height:180,
        codec:VideoCodec::H264,chroma:ChromaFormat::Yuv420,encoder_name:"test".into()}, localdesk_transport::HostCapabilities {supported_profiles:localdesk_proto::ClientCapabilities::desktop().preferred_profiles,..Default::default()})
}

fn fixture() -> Result<QuicHost> {
    bind("127.0.0.1:0".parse()?,HostIdentity::generate()?.with_token(SECRET.into())?)
}

async fn send(s:&mut TcpStream, op:u8, text:&str) -> Result<()> {
    s.write_u8(op).await?;
    match text.len() {
        n @ 0..=125 => s.write_u8(128+n as u8).await?,
        n @ 126..=65535 => {s.write_u8(254).await?; s.write_u16(n as u16).await?;}
        n => {s.write_u8(255).await?; s.write_u64(n as u64).await?;}
    }
    s.write_all(&[0;4]).await?;
    s.write_all(text.as_bytes()).await?;
    Ok(())
}

async fn frame(s:&mut TcpStream) -> Result<(u8,Vec<u8>)> {
    timeout(WAIT,async {
        let op = s.read_u8().await?;
        let len = match s.read_u8().await? {
            126 => s.read_u16().await? as usize,
            127 => s.read_u64().await? as usize,
            n => n as usize,
        };
        assert!(len < 1024*1024);
        let mut bytes = vec![0;len];
        s.read_exact(&mut bytes).await?;
        assert!(!String::from_utf8_lossy(&bytes).contains(SECRET));
        Ok((op,bytes))
    }).await?
}

async fn event(s:&mut TcpStream, ty:&str) -> Result<Value> {
    timeout(WAIT,async {
        loop {
            let (op,bytes) = frame(s).await?;
            if op != 129 { bail!("expected {ty}, got opcode {op}") }
            let v:Value = serde_json::from_slice(&bytes)?;
            if v["type"] == ty { return Ok(v); }
        }
    }).await?
}

#[tokio::test]
async fn n5_loopback_security() -> Result<()> {
    let out = Command::new(env!("CARGO_BIN_EXE_localdesk-web"))
        .args(["--listen","0.0.0.0:18080","127.0.0.1:1","--tofu"])
        .env("LOCALDESK_TOKEN",SECRET).env("XDG_CONFIG_HOME",std::env::temp_dir())
        .output()?;
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("loopback"));
    let host = fixture()?;
    let mut g = Gateway::new(&host,&[]).await?;
    assert!(g.get("/", &format!("evil.example:{}",g.addr.port())).await?.starts_with("HTTP/1.1 403"));
    let path = format!("/ws?token={}",g.token);
    let origin = format!("http://{}",g.addr);
    for (p,o,v) in [(&path[..],"","13"),(&path,"https://evil.example","13"),
        ("/ws?token=bad",&origin,"13"),("/ws",&origin,"13"),
        (&format!("/ws_evil?token={}",g.token),&origin,"13"),(&path,&origin,"12")] {
        assert!(matches!(g.upgrade(p,o,v).await?.0,403|404));
    }
    for path in ["/","/assets/protocol.js","/assets/decoder.js","/assets/input.js","/assets/cursor.js","/assets/app.js"] {
        let body = g.get(path,&g.addr.to_string()).await?;
        assert!(!body.contains(SECRET));
        if path == "/" {
            for required in ["no-store","nosniff","no-referrer","img-src 'self' data: blob:",&format!("ws://{}",g.addr)] {
                assert!(body.contains(required),"{required}");
            }
        }
    }
    g.child.kill()?;
    g.child.wait()?;
    let mut logs = String::new();
    std::io::Read::read_to_string(&mut g.output,&mut logs)?;
    assert!(logs.is_empty());
    std::io::Read::read_to_string(&mut g.child.stderr.take().context("stderr")?,&mut logs)?;
    assert!(!logs.contains(SECRET) && !logs.contains(&g.token));
    let v6 = Gateway::new(&host,&["--listen","[::1]:0"]).await?;
    assert!(v6.addr.is_ipv6());
    Ok(())
}

#[tokio::test]
async fn n5_protocol_close_and_continuation() -> Result<()> {
    let host = fixture()?;
    let g = Gateway::new(&host,&[]).await?;
    for bad in [0x81,0xc1,0x09,0x80] {
        let mut s = g.socket().await?;
        if bad == 0x81 {s.write_all(&[bad,0]).await?;} else {send(&mut s,bad,"").await?;}
        let (op,b) = frame(&mut s).await?;
        assert_eq!(op,136);
        assert_eq!(&b[..2],&1002u16.to_be_bytes());
        assert!(timeout(WAIT,s.read_u8()).await?.is_err());
    }
    let mut s = g.socket().await?;
    send(&mut s,1,&HELLO[..5]).await?;
    send(&mut s,137,"ok").await?;
    assert_eq!(frame(&mut s).await?,(138,b"ok".to_vec()));
    send(&mut s,128,&HELLO[5..]).await?;
    let _session = timeout(WAIT,host.accept()).await??;
    event(&mut s,"welcome").await?;
    Ok(())
}

async fn video(s:&mut TcpStream, peer:&HostSession, generation:u64) -> Result<()> {
    let welcome = event(s,"welcome").await?;
    assert_eq!(welcome["intra_refresh"],false);
    let data = vec![0,0,1,103,100,0,42, 0xac, 0xd9,0,0,1,104,1,0,0,1,101,2];
    peer.video.send_video_frame(&EncodedPacket {header: VideoFrameHeader {
        seq:1,width:320,height:180,is_keyframe:true,codec:VideoCodec::H264,chroma:ChromaFormat::Yuv420,
        timestamps:Default::default(),payload_len:data.len() as u32},payload:data.clone().into()}).await?;
    let config = event(s,"video_config").await?;
    assert_eq!(config["generation"],generation);
    assert_eq!(config["intra_refresh"],false);
    let (op,packet) = frame(s).await?;
    assert_eq!(op,130);
    assert_eq!(&packet[32..],data);
    Ok(())
}

#[tokio::test]
async fn n7_negotiated_ir_and_config_order() -> Result<()> {
    let host = fixture()?;
    let g = Gateway::new(&host,&[]).await?;
    let mut s = g.tab().await?;
    video(&mut s,&timeout(WAIT,host.accept()).await??,1).await
}

#[tokio::test]
async fn n8_bad_input_does_not_kill_session() -> Result<()> {
    let host = fixture()?;
    let g = Gateway::new(&host,&[]).await?;
    let mut s = g.tab().await?;
    let mut peer = timeout(WAIT,host.accept()).await??;
    event(&mut s,"welcome").await?;
    for msg in [r#"{"type":"key","code":"FakeKey","pressed":true}"#,
        r#"{"type":"mouse_move","x":NaN,"y":0}"#,
        r#"{"type":"clipboard_png","png_b64":"YmFk"}"#,
        &json!({"type":"clipboard_text","text":"a".repeat(localdesk_proto::MAX_CLIPBOARD_TEXT_BYTES+1)}).to_string()] {
        send(&mut s,129,msg).await?;
        event(&mut s,"error").await?;
    }
    send(&mut s,129,r#"{"type":"ping","client_ms":32}"#).await?;
    assert_eq!(event(&mut s,"pong").await?["client_ms"],32);
    send(&mut s,129,r#"{"type":"clipboard_text","text":"marker"}"#).await?;
    timeout(WAIT,async {
        loop {
            match peer.control_rx.recv_control().await? {
                ControlMsg::ClipboardText(t) if t=="marker" => break,
                ControlMsg::Ping{..} | ControlMsg::RequestKeyframe{..} => (),
                _ => bail!("unexpected injection")
            }
        }
        Ok::<_,anyhow::Error>(())
    }).await??;
    peer.control_tx.send_control(&ControlMsg::ClipboardText("response".into())).await?;
    assert_eq!(event(&mut s,"clipboard_text").await?["text"],"response");
    use localdesk_transport::BulkMessage;
    send(&mut s,129,r#"{"type":"clipboard_png","png_b64":"iVBORw0KGgo="}"#).await?;
    let image = timeout(WAIT,peer.bulk_receiver().recv_bulk()).await?.map_err(|_|anyhow::anyhow!("bulk"))?;
    let BulkMessage::ClipboardImagePng(ref png) = image;
    assert_eq!(png,b"\x89PNG\r\n\x1a\n");
    peer.bulk_sender().send_bulk(&image).await?;
    assert_eq!(event(&mut s,"clipboard_png").await?["png_b64"],"iVBORw0KGgo=");
    Ok(())
}

#[tokio::test]
async fn n9_tab_replacement() -> Result<()> {
    let host = fixture()?;
    let g = Gateway::new(&host,&[]).await?;
    let mut first = g.tab().await?;
    let mut peer = timeout(WAIT,host.accept()).await??;
    event(&mut first,"welcome").await?;
    let mut second = g.tab().await?;
    timeout(WAIT,async {
        let mut released = false;
        loop {
            match peer.control_rx.recv_control().await? {
                ControlMsg::Pointer {command:PointerCommand::ReleaseAll,..} => released=true,
                ControlMsg::Ping {client_us} => {
                    peer.control_tx.send_control(&ControlMsg::Pong {client_us,host_us:localdesk_proto::unix_now_us()}).await?;
                    if released {break;}
                }
                _ => ()
            }
        }
        Ok::<_,anyhow::Error>(())
    }).await??;
    let (op,close) = timeout(WAIT, async {
        loop {
            let (op,b) = frame(&mut first).await?;
            if op!=129 {return Ok::<_,anyhow::Error>((op,b));}
            assert_eq!(serde_json::from_slice::<Value>(&b)?["type"],"stats");
        }
    }).await??;
    assert_eq!(op,136);
    assert_eq!(&close[..2],&4001u16.to_be_bytes());
    let _new = timeout(WAIT,host.accept()).await??;
    event(&mut second,"welcome").await?;
    Ok(())
}

#[tokio::test]
async fn n9_terminal_reasons() -> Result<()> {
    for (flags,code,reason) in [(&[][..],CLOSE_CODE_EVICTED_TAKEOVER,"evicted_by_takeover"),
        (&["--no-reconnect"],0,"recoverable"),(&[],1,"auth_rejected"),(&[],2,"protocol_error")] {
        let host = fixture()?;
        let g = Gateway::new(&host,flags).await?;
        let mut s = g.tab().await?;
        let peer = timeout(WAIT,host.accept()).await??;
        event(&mut s,"welcome").await?;
        peer.handle().close(code,b"closed");
        let ended = event(&mut s,"session_ended").await?;
        assert_eq!(ended["reason"],reason);
        assert_eq!(ended["retryable"],false);
        assert!(timeout(Duration::from_millis(750),host.accept_admitted()).await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn n9_restart() -> Result<()> {
    let id = HostIdentity::generate()?.with_token(SECRET.into())?;
    let host = bind("127.0.0.1:0".parse()?,id.clone())?;
    let addr = host.local_addr()?;
    let g = Gateway::new(&host,&[]).await?;
    let mut s = g.tab().await?;
    let peer = timeout(WAIT,host.accept()).await??;
    event(&mut s,"welcome").await?;
    peer.close("restart");
    drop(peer);
    host.close();
    drop(host);
    assert_eq!(event(&mut s,"status").await?["phase"],"reconnecting");
    let host = timeout(WAIT,async {
        loop {
            if let Ok(h)=bind(addr,id.clone()) {break h;}
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await?;
    video(&mut s,&timeout(Duration::from_secs(12),host.accept()).await??,2).await
}

#[tokio::test]
async fn n8_position_and_cursor_versions() -> Result<()> {
    let host = fixture()?;
    let g = Gateway::new(&host,&[]).await?;
    let mut s = g.tab().await?;
    let mut peer = timeout(WAIT,host.accept()).await??;
    event(&mut s,"welcome").await?;
    send(&mut s,129,r#"{"type":"key","code":"KeyA","pressed":true}"#).await?;
    send(&mut s,129,r#"{"type":"mouse_button","button":"left","x":-2,"y":2,"pressed":true}"#).await?;
    send(&mut s,129,r#"{"type":"mouse_wheel","dx":2,"dy":-3,"x":0.25,"y":0.75}"#).await?;
    let mut actions = Vec::new();
    timeout(WAIT,async {
        while actions.len()<3 {
            let msg = peer.control_rx.recv_control().await?;
            if !matches!(msg,ControlMsg::Ping{..}|ControlMsg::RequestKeyframe{..}) {
                actions.push(msg);
            }
        }
        Ok::<_,anyhow::Error>(())
    }).await??;
    use localdesk_proto::{InputEvent,PointerAction};
    assert!(matches!(actions[0],ControlMsg::Input(InputEvent::Key {pressed:true,..})));
    assert!(matches!(actions[1],ControlMsg::Pointer {command:PointerCommand::Action {
        position:Some((0.,1.)),action:PointerAction::Button {pressed:true,..}},..}));
    assert!(matches!(actions[2],ControlMsg::Pointer {command:PointerCommand::Action {
        position:Some((0.25,0.75)),action:PointerAction::Wheel {dx:2,dy:-3}},..}));
    peer.control_tx.send_control(&ControlMsg::CursorShape {shape_hash:u64::MAX,
        width:1,height:1,hotspot_x:0,hotspot_y:0,rgba:vec![255;4],visible:true}).await?;
    assert_eq!(event(&mut s,"cursor_shape").await?["shape_hash"],u64::MAX.to_string());
    for x in [0.25,0.5] {
        peer.control_tx.send_control(&ControlMsg::CursorPos {x,y:0.5,visible:true}).await?;
        loop {
            let v:Value = serde_json::from_slice(&frame(&mut s).await?.1)?;
            if v["type"]=="stats" {continue}
            assert_eq!(v["type"],"cursor_pos");
            assert_eq!(v["x"],x);
            break;
        }
    }
    Ok(())
}

#[tokio::test]
async fn recovery_browser_protocol() -> Result<()> {
    let host = fixture()?;
    let gateway = Gateway::new(&host, &[]).await?;
    let mut socket = gateway.tab().await?;
    let mut peer = timeout(WAIT, host.accept()).await??;
    video(&mut socket, &peer, 1).await?;
    send(
        &mut socket,
        129,
        r#"{"type":"request_recovery","after_seq":9007199254740993}"#,
    )
    .await?;
    event(&mut socket, "error").await?;
    // The first IDR (seq=1) covers this stale report. Fence it with the button.
    send(
        &mut socket,
        129,
        r#"{"type":"request_recovery","after_seq":"0"}"#,
    )
    .await?;
    for (msg, expected) in [
        (r#"{"type":"request_keyframe"}"#, "user key K"),
        (
            r#"{"type":"request_recovery","after_seq":"9007199254740993"}"#,
            "failed video stream 0",
        ),
        (r#"{"type":"request_keyframe"}"#, "user key K"),
    ] {
        send(&mut socket, 129, msg).await?;
        let reason = timeout(WAIT, async {
            loop {
                if let ControlMsg::RequestKeyframe { reason } =
                    peer.control_rx.recv_control().await?
                {
                    return Ok::<_, anyhow::Error>(reason);
                }
            }
        })
        .await??;
        assert_eq!(reason, expected);
    }
    Ok(())
}

async fn stalled_gateway() -> Result<(
    QuicHost,
    Gateway,
    TcpStream,
    HostSession,
    tokio::time::Instant,
)> {
    let host = fixture()?;
    let gateway = Gateway::new(&host, &[]).await?;
    let mut s = gateway.tab().await?;
    let peer = timeout(WAIT, host.accept()).await??;
    event(&mut s, "welcome").await?;
    let mut data = vec![0, 0, 1, 103, 100, 0, 42, 0xac, 0xd9, 0, 0, 1, 104, 1, 0, 0, 1, 101];
    data.resize(7_000_000, 2);
    let start = tokio::time::Instant::now();
    for seq in 1..=2 {
        peer.video
            .send_video_frame(&EncodedPacket {
                header: VideoFrameHeader {
                    seq,
                    width: 320,
                    height: 180,
                    is_keyframe: true,
                    codec: VideoCodec::H264,
                    chroma: ChromaFormat::Yuv420,
                    timestamps: Default::default(),
                    payload_len: data.len() as u32,
                },
                payload: data.clone().into(),
            })
            .await?;
    }
    // Synchronize on the first decoded header before timing a stalled
    // writer. A QUIC send can return before either payload is received.
    event(&mut s, "video_config").await?;
    println!("first config after {:?}", start.elapsed());
    s.set_nodelay(true)?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok((host, gateway, s, peer, start))
}

async fn read_backlog(s: &mut TcpStream) -> Result<(u8, Vec<u8>)> {
    let op = s.read_u8().await?;
    let len = match s.read_u8().await? {
        126 => s.read_u16().await? as usize,
        127 => s.read_u64().await? as usize,
        n => n as usize,
    };
    assert!(len <= 7_000_032);
    let mut data = vec![0; len];
    s.read_exact(&mut data).await?;
    Ok((op, data))
}

async fn key_up(s: &mut TcpStream, peer: &mut HostSession) -> Result<Duration> {
    let start = tokio::time::Instant::now();
    send(s, 129, r#"{"type":"key","code":"KeyA","pressed":false}"#).await?;
    timeout(Duration::from_millis(150), async {
        loop {
            if matches!(
                peer.control_rx.recv_control().await?,
                ControlMsg::Input(localdesk_proto::InputEvent::Key {
                    scancode: 4,
                    pressed: false
                })
            ) {
                return Ok::<_, anyhow::Error>(start.elapsed());
            }
        }
    })
    .await?
}

#[tokio::test]
async fn mailbox_ping_backlog_allows_release() -> Result<()> {
    let (_host, _gateway, mut s, mut peer, _) = stalled_gateway().await?;
    for _ in 0..100 {
        send(&mut s, 137, "ping").await?;
    }
    println!("key_up={:?}", key_up(&mut s, &mut peer).await?);
    Ok(())
}

#[tokio::test]
async fn mailbox_cursor_stall() -> Result<()> {
    let (_host, _gateway, mut s, mut peer, _) = stalled_gateway().await?;
    let start = tokio::time::Instant::now();
    peer.control_tx
        .send_control(&ControlMsg::CursorShape {
            shape_hash: 31,
            width: 1,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: vec![255; 4],
            visible: true,
        })
        .await?;
    peer.control_tx
        .send_control(&ControlMsg::HostStatus {
            locked: true,
            can_unlock: true,
        })
        .await?;
    peer.control_tx
        .send_control(&ControlMsg::ClipboardText("during stall".into()))
        .await?;
    let mut moves = 0;
    while start.elapsed() < Duration::from_millis(1200) {
        peer.control_tx
            .send_control(&ControlMsg::CursorPos {
                x: (moves % 100) as f32 / 100.,
                y: 0.5,
                visible: true,
            })
            .await?;
        moves += 1;
        tokio::time::sleep(Duration::from_millis(8)).await;
    }
    assert!(moves > 100);
    peer.control_tx
        .send_control(&ControlMsg::CursorPos {
            x: 0.875,
            y: 0.25,
            visible: true,
        })
        .await?;
    let elapsed = key_up(&mut s, &mut peer).await;
    send(&mut s, 137, "alive").await?;
    let mut seen = [false; 5];
    timeout(WAIT, async {
        loop {
            let (op, b) = read_backlog(&mut s).await?;
            match op {
                130 => continue,
                138 => seen[0] = b == b"alive",
                129 => {
                    let v: Value = serde_json::from_slice(&b)?;
                    match v["type"].as_str() {
                        Some("cursor_shape") => seen[1] = v["shape_hash"] == "31",
                        Some("cursor_pos") => seen[2] = v["x"] == 0.875 && v["y"] == 0.25,
                        Some("host_status") => {
                            seen[3] = v["locked"] == true && v["can_unlock"] == true
                        }
                        Some("clipboard_text") => seen[4] = v["text"] == "during stall",
                        _ => (),
                    }
                }
                _ => bail!("unexpected opcode {op} {b:?}"),
            }
            if seen.iter().all(|&v| v) {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    println!(
        "moves={moves} key_up_us={} pong shape final_pos=(0.875,0.25) locked clipboard OK",
        elapsed?.as_micros()
    );
    Ok(())
}

#[tokio::test]
async fn mailbox_slow_client_timeout() -> Result<()> {
    let (_host, _gateway, mut s, mut peer, start) = stalled_gateway().await?;
    timeout(
        Duration::from_secs(6).saturating_sub(start.elapsed()),
        async { while peer.control_rx.recv_control().await.is_ok() {} },
    )
    .await?;
    let elapsed = start.elapsed();
    println!("QUIC closed {elapsed:?}");
    assert!((WAIT..=Duration::from_secs(6)).contains(&elapsed));
    timeout(Duration::from_secs(1), async {
        loop {
            let (op, b) = read_backlog(&mut s).await?;
            if op == 136 {
                assert_eq!(&b[..2], &1013u16.to_be_bytes());
                assert_eq!(&b[2..], b"slow client");
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn mailbox_decoder_reset_requires_config() -> Result<()> {
    let host = fixture()?;
    let gateway = Gateway::new(&host, &[]).await?;
    let mut s = gateway.tab().await?;
    let mut peer = timeout(WAIT, host.accept()).await??;
    video(&mut s, &peer, 1).await?;
    // JS discards the decoder on an exception. A manual refresh alone does
    // not tear it down. Exercise both with the very same SPS and PPS.
    for (seq, msg) in [
        (2, r#"{"type":"request_keyframe"}"#),
        (3, r#"{"type":"request_recovery","after_seq":null}"#),
    ] {
        send(&mut s, 129, msg).await?;
        timeout(WAIT, async {
            loop {
                if matches!(
                    peer.control_rx.recv_control().await?,
                    ControlMsg::RequestKeyframe { .. }
                ) {
                    return Ok::<_, anyhow::Error>(());
                }
            }
        })
        .await??;
        let data = vec![0, 0, 1, 103, 100, 0, 42, 0xac, 0xd9, 0, 0, 1, 104, 1, 0, 0, 1, 101, 2];
        peer.video
            .send_video_frame(&EncodedPacket {
                header: VideoFrameHeader {
                    seq,
                    width: 320,
                    height: 180,
                    is_keyframe: true,
                    codec: VideoCodec::H264,
                    chroma: ChromaFormat::Yuv420,
                    timestamps: Default::default(),
                    payload_len: data.len() as u32,
                },
                payload: data.into(),
            })
            .await?;
        let mut configs = 0;
        loop {
            let (op, bytes) = frame(&mut s).await?;
            if op == 130 {
                assert_eq!(localdesk_web::wire::WireHeader::decode(&bytes)?.0.seq, seq);
                break;
            }
            assert_eq!(op, 129);
            let value: Value = serde_json::from_slice(&bytes)?;
            if value["type"] == "video_config" {
                configs += 1
            }
        }
        assert_eq!(configs, u8::from(seq == 3));
    }
    Ok(())
}

#[tokio::test]
async fn monitor_list_hides_cursor() -> Result<()> {
    let host = fixture()?;
    let gateway = Gateway::new(&host, &[]).await?;
    let mut tab = gateway.tab().await?;
    let mut peer = timeout(WAIT, host.accept()).await??;
    event(&mut tab, "welcome").await?;
    peer.control_tx.send_control(&ControlMsg::CursorShape {
        shape_hash: 7, width: 1, height: 1, hotspot_x: 0, hotspot_y: 0, rgba: vec![255; 4], visible: true,
    }).await?;
    event(&mut tab, "cursor_shape").await?;
    peer.control_tx.send_control(&ControlMsg::CursorPos { x: 0.25, y: 0.5, visible: true }).await?;
    assert_eq!(event(&mut tab, "cursor_pos").await?["visible"], true);
    peer.control_tx.send_control(&ControlMsg::MonitorList { monitors: vec![], active_index: 0 }).await?;
    assert_eq!(event(&mut tab, "cursor_pos").await?["visible"], false);
    Ok(())
}

#[tokio::test]
async fn stalled_peer_allows_new_tab() -> Result<()> {
    let (host, gateway, _unread, _peer, _) = stalled_gateway().await?;
    timeout(Duration::from_secs(8), async {
        let mut tab = gateway.tab().await?;
        let _new_peer = host.accept().await?;
        event(&mut tab, "welcome").await?;
        Ok::<_, anyhow::Error>(())
    }).await?
}
