use crate::prefs::Prefs;
use anyhow::{ensure, Context, Result};
use localdesk_control::{hosts::normalize_fingerprint, identity::SecretToken};
use std::{net::SocketAddr, path::PathBuf, process::Stdio};
use tokio::{
    process::{Command, Child},
    io::AsyncWriteExt,
};
pub fn sibling() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("LOCALDESK_BIN") {
        return Ok(p.into());
    }
    Ok(
        std::env::current_exe()?
            .with_file_name(if cfg!(windows) { "localdesk.exe" } else { "localdesk" }),
    )
}

pub fn command(path: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(path);
    #[cfg(windows)] cmd.creation_flags(0x08000000);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    cmd
}

pub struct ViewerLaunchRequest {
    pub addr: SocketAddr,
    pub fingerprint: Option<String>,
    pub alias: Option<String>,
    pub tofu: bool,
    pub token: Option<SecretToken>,
    pub options: Prefs,
    pub view_only: bool,
}

#[derive(Debug)]
pub struct LaunchSpec {
    pub control: ControlEndpoint,
    pub args: Vec<String>,
    pub stdin_secret: Option<SecretToken>,
}

pub fn build_viewer_launch_spec(request: ViewerLaunchRequest) -> Result<LaunchSpec> {
    let ViewerLaunchRequest {
        addr,
        fingerprint,
        alias,
        tofu,
        token,
        options,
        view_only,
    } = request;
    ensure!(addr.port() != 0 && ! addr.ip().is_unspecified(), "无效地址");
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tag = format!("d{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
    let control = ControlEndpoint::viewer_endpoint(&tag)?;
    let mut args = vec![
        "viewer".to_owned(), addr.to_string(), "--control-ipc".into(), control.as_str().into(),
    ];
    if let Some(fp) = fingerprint {
        args.extend(["--fingerprint".into(), normalize_fingerprint(&fp)?]);
    } else {
        ensure!(tofu && token.is_some(), "首次连接需确认信任");
        args.push("--tofu".into());
    }
    if let Some(name) = alias {
        localdesk_transport::validate_host_alias(&name)?;
        args.push(format!("--alias={name}"));
    }
    for (enabled, key) in [
        (options.fullscreen, "--fullscreen"),
        (options.osd, "--osd"),
        (options.match_resolution, "--match-resolution"),
        (view_only, "--no-input"),
        (!options.auto_reconnect, "--no-reconnect"),
        (token.is_some(), "--token-stdin"),
    ] {
        if enabled {
            args.push(key.into())
        }
    }
    if let Some(secret) = &token {
        ensure!(
            ! args.iter().any(| a | a == secret.as_str() || a.strip_prefix("--alias=") ==
            Some(secret.as_str())), "不要将配对码用作别名"
        );
    }
    Ok(LaunchSpec {
        control,
        args,
        stdin_secret: token,
    })
}

pub async fn spawn_viewer(spec: LaunchSpec) -> Result<Child> {
    launch(sibling()?, spec).await
}

#[cfg(target_os = "linux")]
fn viewer_wmclass_env(
    mut parent: impl FnMut(&str) -> Option<std::ffi::OsString>,
) -> impl Iterator<Item = (&'static str, &'static str)> {
    use localdesk_control::icon::{DESKTOP_APP_ID, VIEWER_WMCLASS_KEYS};
    VIEWER_WMCLASS_KEYS.into_iter().filter_map(move |key| {
        parent(key).is_none_or(|value| value.is_empty()).then_some((key, DESKTOP_APP_ID))
    })
}

async fn launch(bin: PathBuf, spec: LaunchSpec) -> Result<Child> {
    let mut cmd = command(bin);
    #[cfg(target_os = "linux")]
    cmd.envs(viewer_wmclass_env(|key| std::env::var_os(key)));
    cmd.args(spec.args);
    if spec.stdin_secret.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.kill_on_drop(true).spawn()?;
    if let Some(token) = spec.stdin_secret {
        let mut pipe = child.stdin.take().context("缺少匿名管道")?;
        pipe.write_all(token.as_str().as_bytes()).await?;
        pipe.write_all(b"\n").await?;
    }
    Ok(child)
}

use localdesk_control::{
    ipc::{ControlEndpoint, ViewerControlClient},
    protocol::{ViewerControlRequest as Request, ViewerControlResponse as Response},
};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::sync::oneshot;

const IPC_TIMEOUT: Duration = Duration::from_millis(1500);
const FOCUS_READY_TIMEOUT: Duration = Duration::from_millis(4000);
const EXIT_TIMEOUT: Duration = Duration::from_millis(2500);

pub struct Viewer {
    pub target: SocketAddr,
    pub fingerprint: Option<String>,
    pub control: ControlEndpoint,
    pub force_kill: Option<oneshot::Sender<()>>,
    // One outstanding request per endpoint: queued during spawn, in flight once active.
    pub focus_when_ready: bool,
}
impl Viewer {
    pub fn matches(&self, req: &ViewerLaunchRequest) -> bool {
        self.target == req.addr
            || self
                .fingerprint
                .as_ref()
                .zip(req.fingerprint.as_ref())
                .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
    }
}
pub enum LaunchDecision<'a> {
    Focus(&'a mut Viewer),
    Pending,
    Start(Viewer, LaunchSpec),
}
// Reserve the identity before scheduling spawn so rapid clicks cannot race.
pub fn plan_launch<'a, 'b>(
    req: ViewerLaunchRequest,
    mut active: impl Iterator<Item = &'a mut Viewer>,
    mut pending: impl Iterator<Item = &'b mut Viewer>,
) -> Result<LaunchDecision<'a>> {
    if let Some(v) = active.find(|v| v.matches(&req)) {
        return Ok(LaunchDecision::Focus(v));
    }
    if let Some(v) = pending.find(|v| v.matches(&req)) {
        v.focus_when_ready = true;
        return Ok(LaunchDecision::Pending);
    }
    let target = req.addr;
    let fingerprint = req.fingerprint.clone();
    let spec = build_viewer_launch_spec(req)?;
    Ok(LaunchDecision::Start(
        Viewer {
            target,
            fingerprint,
            control: spec.control.clone(),
            force_kill: None,
            focus_when_ready: false,
        },
        spec,
    ))
}

pub async fn focus(control: ControlEndpoint) -> Result<()> {
    // The process may still be connecting to QUIC before its socket is bound.
    tokio::time::timeout(FOCUS_READY_TIMEOUT, async {
        loop {
            match ViewerControlClient::call(&control, Request::Focus, IPC_TIMEOUT).await {
                Ok(Response::Ok(_)) => return Ok(()),
                Err(localdesk_control::ipc::IpcError::Io(_)) => {
                    tokio::time::sleep(Duration::from_millis(50)).await
                }
                _ => anyhow::bail!("无法唤醒查看器"),
            }
        }
    })
    .await?
}

pub async fn close(control: ControlEndpoint, mut force_kill: oneshot::Sender<()>) {
    let accepted = matches!(
        ViewerControlClient::call(&control, Request::Close, IPC_TIMEOUT).await,
        Ok(Response::Ok(_))
    );
    if !accepted
        || tokio::time::timeout(EXIT_TIMEOUT, force_kill.closed())
            .await
            .is_err()
    {
        let _ = force_kill.send(());
    }
}

pub async fn watch(
    mut child: Child,
    force: oneshot::Receiver<()>,
) -> std::io::Result<std::process::ExitStatus> {
    tokio::select! {
        biased;
        status = child.wait() => status,
        Ok(()) = force => {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            child.start_kill()?;
            child.wait().await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request() -> Result<ViewerLaunchRequest> {
        Ok(ViewerLaunchRequest {
            addr: "127.0.0.1:9443".parse()?,
            fingerprint: None,
            alias: Some("desk".into()),
            tofu: true,
            token: Some(SecretToken::new("test-canary".into())?),
            options: Prefs {
                fullscreen: true,
                osd: true,
                match_resolution: true,
                auto_reconnect: false,
                ..Prefs::default()
            },
            view_only: true,
        })
    }
    #[test]
    fn credential_never_in_args_or_debug() -> Result<()> {
        let spec = build_viewer_launch_spec(request()?)?;
        assert!(
            ! spec.args.iter().any(| s | s == "--token" || s.contains("test-canary"))
        );
        assert!(! format!("{spec:?}") .contains("test-canary"));
        for flag in [
            "--fullscreen",
            "--osd",
            "--match-resolution",
            "--no-input",
            "--no-reconnect",
            "--token-stdin",
            "--tofu",
        ] {
            assert!(spec.args.iter().any(| s | s == flag));
        }
        let mut saved = request()?;
        saved.token = None;
        saved.fingerprint = Some("ab".repeat(32));
        let spec = build_viewer_launch_spec(saved)?;
        assert!(
            spec.stdin_secret.is_none() && ! spec.args.iter().any(| s | s
            .contains("token") || s == "--tofu")
        );
        Ok(())
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_viewer_wmclass_defaults_and_overrides() {
        let defaults = [
            ("SDL_VIDEO_X11_WMCLASS", "localdesk-desktop"),
            ("SDL_VIDEO_WAYLAND_WMCLASS", "localdesk-desktop"),
        ];
        assert!(viewer_wmclass_env(|_| None).eq(defaults));
        assert!(viewer_wmclass_env(|_| Some("".into())).eq(defaults));
        for index in 0..2 {
            let vars = viewer_wmclass_env(|key| (key == defaults[index].0).then(|| "custom".into()));
            assert!(vars.eq([defaults[1 - index]]));
        }
        assert!(viewer_wmclass_env(|_| Some("custom".into())).next().is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn real_anonymous_pipe_closes_after_line() -> Result<()> {
        let mut spec = build_viewer_launch_spec(request()?)?;
        spec.args
            .splice(
                0..0,
                [
                    "-c".into(),
                    r#"read -r line && test "$line" = test-canary && ! read -r extra && test "${*#*test-canary}" = "$*""#
                        .into(),
                ],
            );
        let mut c = launch("/bin/sh".into(), spec).await?;
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), c.wait()). await
            ??.success()
        );
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod controller_tests {
    use super::*;
    use crate::state::{Action, Effect, Model};
    use localdesk_control::{
        ipc::ViewerControlListener, protocol::ViewerControlPayload as Payload,
    };
    use std::os::unix::process::ExitStatusExt;
    fn connection(target: &str) -> Result<ViewerLaunchRequest> {
        let mut m = Model::new(Prefs::default(), true);
        m.target = target.into();
        m.pin = "ab".repeat(32);
        m.token.0 = "test-canary".into();
        let Effect::Launch(req) = m.update(Action::Connect(None)) else {
            anyhow::bail!("launch not dispatched")
        };
        Ok(req)
    }
    #[tokio::test]
    async fn dedup_by_address_or_pin_focus_once() -> Result<()> {
        let mut active = Vec::new();
        let mut pending = Vec::new();
        let mut spawns = 0;
        let addr = "127.0.0.1:9900";
        let mut listener = None;
        for n in 0..4 {
            let mut req = connection(if n == 3 { "127.0.0.1:9901" } else { addr })?;
            if n == 2 {
                req.fingerprint = None;
            }
            match plan_launch(req, active.iter_mut(), pending.iter_mut())? {
                LaunchDecision::Start(v, spec) => {
                    spawns += 1;
                    assert_eq!(spawns, 1);
                    assert!(spec
                        .args
                        .windows(2)
                        .any(|w| w[0] == "--control-ipc" && w[1] == v.control.as_str()));
                    listener = Some(ViewerControlListener::bind_current(v.control.clone())?);
                    pending.push(v);
                }
                LaunchDecision::Pending => {
                    assert_eq!(n, 1);
                    let v = pending.pop().context("reservation")?;
                    assert!(v.focus_when_ready);
                    active.push(v);
                }
                LaunchDecision::Focus(viewer) => {
                    let ep = viewer.control.clone();
                    let server = async {
                        let (client, request) = listener
                            .as_mut()
                            .context("listener")?
                            .accept_request()
                            .await?
                            .context("request")?;
                        assert_eq!(request, Request::Focus);
                        client.respond(Response::Ok(Payload::Focused)).await?;
                        Ok::<_, anyhow::Error>(())
                    };
                    tokio::time::timeout(Duration::from_secs(3), async {
                        tokio::try_join!(server, focus(ep))
                    })
                    .await??;
                }
            }
        }
        assert_eq!(spawns, 1);
        eprintln!(
            "same target + same pin at changed target: spawn count={spawns}, Focus acknowledged"
        );
        Ok(())
    }
    #[tokio::test]
    async fn focus_waits_for_delayed_viewer_socket() -> Result<()> {
        let ep = build_viewer_launch_spec(connection("127.0.0.1:9910")?)?.control;
        let server = async {
            tokio::time::sleep(IPC_TIMEOUT + Duration::from_millis(100)).await;
            let mut listener = ViewerControlListener::bind_current(ep.clone())?;
            let (client, request) = listener.accept_request().await?.context("request")?;
            assert_eq!(request, Request::Focus);
            client.respond(Response::Ok(Payload::Focused)).await?;
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(server, focus(ep.clone()))?;
        Ok(())
    }

    #[tokio::test]
    async fn close_before_kill_only_hung_child_is_killed() -> Result<()> {
        for hung in [false, true] {
            let ep = build_viewer_launch_spec(connection("127.0.0.1:9911")?)?.control;
            let mut listener = ViewerControlListener::bind_current(ep.clone())?;
            let mut child = command("/bin/sh")
                .args(["-c", "read -r line && test \"$line\" = close"])
                .stdin(Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;
            let mut input = child.stdin.take().context("child stdin")?;
            let (tx, rx) = oneshot::channel();
            let server = async {
                let (client, req) = listener.accept_request().await?.context("no request")?;
                assert_eq!(req, Request::Close);
                client.respond(Response::Ok(Payload::Closing)).await?;
                if !hung {
                    input.write_all(b"close\n").await?;
                }
                Ok::<_, anyhow::Error>(())
            };
            let start = tokio::time::Instant::now();
            let (status, _, reply) = tokio::time::timeout(Duration::from_secs(6), async {
                tokio::join!(watch(child, rx), close(ep, tx), server)
            })
            .await?;
            reply?;
            let status = status?;
            if hung {
                assert!(start.elapsed() >= Duration::from_millis(2500));
                assert_eq!(status.signal(), Some(9));
            } else {
                assert_eq!(status.code(), Some(0));
            }
            eprintln!(
                "Close acknowledged, hung={hung}, child={status}, elapsed={:?}",
                start.elapsed()
            );
        }
        Ok(())
    }
}
