#![cfg(target_os = "linux")]
use anyhow::{ensure, Context, Result};
use localdesk_control::{
    ipc::{ControlEndpoint, ViewerControlClient},
    protocol::{
        ViewerControlPayload as Payload, ViewerControlRequest as Req,
        ViewerControlResponse as Reply,
    },
};
use std::{os::unix::fs::DirBuilderExt, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::{sleep, timeout},
};

struct Sandbox(PathBuf);
impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
#[tokio::test]
async fn synthetic_viewer_focus_close() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("ld-vctl-{}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let sandbox = Sandbox(dir);
    let root = &sandbox.0;
    let bin = || {
        let mut c = Command::new(env!("CARGO_BIN_EXE_localdesk"));
        c.env("HOME", root)
            .env("XDG_CONFIG_HOME", root)
            .env_remove("LOCALDESK_TOKEN")
            .arg("--log-dir")
            .arg(root)
            .kill_on_drop(true);
        c
    };
    let mut host = bin()
        .args([
            "host",
            "--bind",
            "127.0.0.1:0",
            "--ephemeral",
            "--control-ipc",
            "off",
            "--source",
            "synthetic",
            "--encoder",
            "x264",
            "--no-input",
            "--width",
            "640",
            "--height",
            "360",
            "--fps",
            "15",
        ])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut lines = BufReader::new(host.stdout.take().context("host pipe")?).lines();
    let (mut addr, mut pin) = (String::new(), String::new());
    let mut token = timeout(Duration::from_secs(15), async {
        while let Some(line) = lines.next_line().await? {
            if let Some(s) = line.strip_prefix("LocalDesk Host listening on ") {
                addr = s.split_whitespace().next().context("address")?.into();
            }
            if let Some(s) = line.strip_prefix("Fingerprint: ") {
                pin = s.into();
            }
            if let Some(s) = line.strip_prefix("Pairing Token: ") {
                return Ok(s.to_owned());
            }
        }
        anyhow::bail!("ephemeral host exited before pairing")
    })
    .await??;
    ensure!(pin.len() == 64);
    let socket = root.join("viewer.sock");
    let ep = ControlEndpoint::custom(socket.to_str().context("socket path")?);
    let mut viewer = bin()
        .args([
            "viewer",
            &addr,
            "--fingerprint",
            &pin,
            "--token-stdin",
            "--control-ipc",
            ep.as_str(),
            "--no-input",
            "--osd",
        ])
        .env("SDL_VIDEODRIVER", "offscreen")
        .env("LIBGL_ALWAYS_SOFTWARE", "1")
        .env("LOCALDESK_VIEWER_RENDER", "sdl")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    token.push('\n');
    viewer
        .stdin
        .take()
        .context("viewer pipe")?
        .write_all(token.as_bytes())
        .await?;
    drop(token);
    let call = |op| ViewerControlClient::call(&ep, op, Duration::from_millis(1500));
    timeout(Duration::from_secs(15), async {
        loop {
            ensure!(
                viewer.try_wait()?.is_none(),
                "viewer exited before GetState"
            );
            if let Ok(Reply::Ok(Payload::State(state))) = call(Req::GetState).await {
                if state.connected {
                    assert_eq!(Some(state.pid), viewer.id());
                    assert_eq!(state.target.to_string(), addr);
                    assert!(state.osd && !state.fullscreen);
                    eprintln!("GetState {state:?}");
                    return Ok::<_, anyhow::Error>(());
                }
            }
            sleep(Duration::from_millis(40)).await;
        }
    })
    .await??;
    assert_eq!(call(Req::Focus).await?, Reply::Ok(Payload::Focused));
    sleep(Duration::from_millis(200)).await;
    assert_eq!(call(Req::Close).await?, Reply::Ok(Payload::Closing));
    let status = timeout(Duration::from_millis(2500), viewer.wait()).await??;
    assert_eq!(status.code(), Some(0));
    assert!(!socket.exists() && !socket.with_extension("sock.lock").exists());
    eprintln!("Focus -> Focused, Close -> Closing, Viewer RC=0, no socket or lock");
    host.kill().await?;
    Ok(())
}
