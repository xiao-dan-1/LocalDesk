use anyhow::{Context, Result};
use localdesk_core::InputInjector;
use localdesk_proto::{ChromaFormat, ControlMsg, InputEvent, NegotiatedVideo, VideoCodec};
use localdesk_transport::{HostIdentity, HostInfo, KnownHosts, QuicHost};
use serde_json::{json, Value};
use std::{
    io::Write,
    process::{Command, Stdio},
    time::Duration,
};

#[derive(Default)]
struct Recorder(Vec<InputEvent>);
impl InputInjector for Recorder {
    fn inject(&mut self, event: &InputEvent) -> Result<()> {
        self.0.push(event.clone());
        Ok(())
    }
    fn release_all(&mut self) -> Result<()> {
        self.0.push(InputEvent::ReleaseAll);
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observe_has_no_host_writes_or_token_output() -> Result<()> {
    let token = "dummy-private-778899";
    let host = QuicHost::bind(
        "127.0.0.1:0".parse()?,
        HostIdentity::generate()?.with_token(token.into())?,
        HostInfo {
            host_name: "test-host".into(),
            width: 320,
            height: 180,
            codec: VideoCodec::H264,
            encoder_name: "test".into(),
            chroma: ChromaFormat::Yuv420,
        },
    )?;
    let addr = host.local_addr()?;
    let cfg = std::env::temp_dir().join(format!(
        "localdesk-cli-test-{}-{}",
        std::process::id(),
        addr.port()
    ));
    let mut child = Command::new(env!("CARGO_BIN_EXE_localdesk-ctl"))
        .env("XDG_CONFIG_HOME", &cfg)
        .env("APPDATA", &cfg)
        .env("LOCALDESK_TOKEN", token)
        .args(["agent", &addr.to_string(), "--tofu", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().context("stdin")?;
    let commands = [
        json!({"cmd":"key","code":"KeyA"}),
        json!({"cmd":"click","x":0.2,"y":0.7}),
        json!({"cmd":"clipboard_set","text":"sample"}),
        json!({"cmd":"mouse_move","x":0.1,"y":0.2}),
        json!({"cmd":"mouse_button","pressed":true}),
        json!({"cmd":"mouse_wheel","dx":1,"dy":0}),
        json!({"cmd":"release_all"}),
        json!({"cmd":"switch_monitor","index":1}),
    ];
    let count = commands.len();
    for (id, mut request) in commands.into_iter().enumerate() {
        request["id"] = json!(id);
        writeln!(stdin, "{request}")?;
    }
    writeln!(stdin, "{}", json!({"id":9,"cmd":"clipboard_get"}))?;
    drop(stdin);
    let mut session = tokio::time::timeout(Duration::from_secs(8), host.accept()).await??;
    assert_eq!(session.negotiated_video, NegotiatedVideo::Disabled);
    for msg in [
        ControlMsg::HostStatus {
            locked: false,
            can_unlock: false,
        },
        ControlMsg::ClipboardText("remote".into()),
        ControlMsg::MonitorList {
            monitors: vec![],
            active_index: 0,
        },
    ] {
        session.control_tx.send_control(&msg).await?;
    }
    let datagrams = session.datagram_receiver().context("v5 datagrams")?;
    let mut recorder = Recorder::default();
    let mut other_writes = 0;
    tokio::time::timeout(Duration::from_secs(10),async{
        loop {
            tokio::select!{
                msg=session.control_rx.recv_control()=>match msg{
                    Ok(ControlMsg::Ping{client_us})=>{let _=session.control_tx.send_control(&ControlMsg::Pong{client_us,host_us:localdesk_proto::unix_now_us()}).await;}
                    Ok(ControlMsg::Input(event))=>recorder.inject(&event)?,
                    Ok(_)=>other_writes+=1,
                    Err(_)=>break,
                },
                msg=datagrams.recv_datagram()=>if msg.is_ok(){other_writes+=1}else{break},
            }
        }
        Ok::<_,anyhow::Error>(())
    }).await??;
    let output = child.wait_with_output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout)?;
    assert!(!stdout.contains(token) && !String::from_utf8_lossy(&output.stderr).contains(token));
    assert_eq!(
        (recorder.0.len(), other_writes),
        (0, 0),
        "unexpected host writes"
    );
    let rows = stdout
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert_eq!(rows.len(), count + 2);
    assert_eq!(rows[0]["mode"], "observe");
    assert_eq!(rows[0]["protocol"], "automation/1");
    assert_eq!(rows[count + 1]["result"]["text"], "remote");
    for (id, row) in rows[1..=count].iter().enumerate() {
        assert_eq!(row["id"], id);
        assert_eq!(row["code"], "ERR_MODE_READONLY");
        for key in ["ok", "side_effect_possible", "retryable"] {
            assert_eq!(row[key], false);
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n3_token_rotation_and_explicit_fail_closed() -> Result<()> {
    let identity = HostIdentity::generate()?.with_token("222222".into())?;
    let host = QuicHost::bind("127.0.0.1:0".parse()?, identity.clone(), HostInfo {
        host_name:"rotate".into(), width:320, height:180, codec:VideoCodec::H264,
        encoder_name:"test".into(), chroma:ChromaFormat::Yuv420,
    })?;
    let addr = host.local_addr()?;
    let cfg = std::env::temp_dir().join(format!("ld-rotate-{}-{}", std::process::id(),addr.port()));
    let path = cfg.join("localdesk/known_hosts");
    std::fs::create_dir_all(cfg.join("localdesk"))?;
    let accept = tokio::spawn(async move {
        while let Some(next) = host.accept_admitted().await {
            if let Ok(mut s) = host.complete_handshake(next).await {
                let _ = s.control_tx.send_control(&ControlMsg::HostStatus { locked:false, can_unlock:false }).await;
                let _ = s.control_tx.send_control(&ControlMsg::MonitorList { monitors:vec![], active_index:0 }).await;
                while s.control_rx.recv_control().await.is_ok() {}
            }
        }
    });
    let mut failures = Vec::new();
    let fp = &identity.fingerprint_sha256;
    for (label, saved, token, expected_error) in [
        ("rotation", "111111", "222222", None),
        ("empty", "222222", "", Some("ERR_TOKEN")),
        ("invalid", "222222", "bad token", Some("ERR_TOKEN")),
        ("wrong", "222222", "999999", Some("ERR_CONNECT")),
    ] {
        let before = format!("{addr} {fp} {saved}\n");
        std::fs::write(&path, &before)?;
        let out = Command::new(env!("CARGO_BIN_EXE_localdesk-ctl"))
            .env("XDG_CONFIG_HOME", &cfg)
            .env("APPDATA", &cfg)
            .env("LOCALDESK_TOKEN", token)
            .args(["status", &addr.to_string(), "--json"])
            .output()?;
        let reply: Value = serde_json::from_slice(&out.stdout)?;
        let after = std::fs::read(&path)?;
        let passed = match expected_error {
            Some(code) => {
                !out.status.success()
                    && reply["ok"] == false
                    && reply["code"] == code
                    && after == before.as_bytes()
            }
            None => {
                // Verify the disk format independently of the reader, including
                // the token boundary before an optional host alias.
                let prefix = format!("v2 {fp} {addr} 222222");
                let mut rows = std::str::from_utf8(&after)?
                    .lines()
                    .filter(|line| !line.is_empty() && !line.starts_with('#'));
                let canonical = rows
                    .next()
                    .and_then(|row| row.strip_prefix(&prefix))
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '));
                let hosts = KnownHosts::load(&path)?;
                out.status.success()
                    && reply["ok"] == true
                    && canonical
                    && rows.next().is_none()
                    && hosts.identities().count() == 1
                    && hosts.find_by_fingerprint(fp).is_some_and(|host| {
                        host.entry.fingerprint == *fp
                            && host.primary_addr == addr
                            && host.entry.token == "222222"
                    })
            }
        };
        if !passed {
            failures.push(label);
        }
    }
    accept.abort();
    std::fs::remove_dir_all(cfg)?;
    assert!(failures.is_empty(), "failed cases: {failures:?}");
    Ok(())
}

#[test]
fn token_stdin_rejects_invalid_fingerprint() -> Result<()> {
    let cfg = std::env::temp_dir().join(format!("ld-invalid-pin-{}", std::process::id()));
    std::fs::create_dir(&cfg)?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_localdesk-ctl"))
        .env("XDG_CONFIG_HOME", &cfg).env("APPDATA", &cfg).env_remove("LOCALDESK_TOKEN")
        .args(["--token-stdin", "--fingerprint", "not-hex", "status", "127.0.0.1:1"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    child.stdin.take().context("stdin")?.write_all(b"fixture\n")?;
    let out = child.wait_with_output()?;
    std::fs::remove_dir_all(cfg)?;
    assert!(!out.status.success());
    let reply: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(reply["code"], "ERR_CONNECT");
    Ok(())
}
