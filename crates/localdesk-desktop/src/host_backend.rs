//! Serialise lifecycle changes and keep ownership of the exact child handle.
use crate::{
    launcher::{command, sibling},
    state::Operation,
};
use anyhow::{bail, ensure, Context, Result};
use localdesk_control::{
    identity::{detect_lan_ipv4_addrs, SecretToken},
    ipc::{ControlEndpoint, HostControlClient, IpcError},
    monitors::{list_local_monitors, LocalMonitorInfo},
    protocol::{
        ControlPayload as Payload, ControlRequest as Request, ControlResponse, HostRunMode,
        HostStatusSnapshot,
    },
    supervisor::{self, HostServiceState as Service},
};
use std::time::Duration;
use tokio::{
    process::Child,
    time::{sleep, timeout},
};
#[derive(Default)]
pub struct Snapshot {
    pub status: Option<HostStatusSnapshot>,
    pub service: Option<Service>,
    pub local: Vec<LocalMonitorInfo>,
    pub addresses: String,
    pub unreachable: bool,
}

impl Snapshot {
    pub fn running(&self) -> bool {
        self.status.is_some() || self.service == Some(Service::Running)
    }
    pub fn mode(&self) -> &'static str {
        match self.status.as_ref().map(|s| &s.run_mode) {
            Some(HostRunMode::ManagedChild) => "受控子进程",
            Some(HostRunMode::SystemdUser) => "systemd --user",
            Some(HostRunMode::ScheduledTask) => "Windows 高权限计划任务",
            _ if matches!(self.service, Some(Service::Running | Service::Stopped))
                && (self.status.is_none() || self.service == Some(Service::Running)) =>
            {
                if cfg!(windows) {
                    "Windows 高权限计划任务"
                } else {
                    "systemd --user"
                }
            }
            Some(_) => "独立进程",
            None => "受控子进程",
        }
    }
}

pub enum Outcome {
    Done(&'static str),
    Reveal(SecretToken),
    Qr(localdesk_control::protocol::PairingInfoSnapshot),
    Copy(SecretToken),
    #[cfg(windows)]
    ElevationRequired,
}

pub struct Backend {
    pub mdns_broadcast: bool,
    endpoint: ControlEndpoint,
    custom: bool,
    child: Option<Child>,
    host_command: fn() -> Result<tokio::process::Command>,
}

impl Backend {
    pub fn new(endpoint: ControlEndpoint, custom: bool) -> Self {
        Self {
            endpoint,
            custom,
            child: None,
            mdns_broadcast: true,
            host_command: || Ok(command(sibling()?)),
        }
    }
    async fn call(&self, req: Request) -> Result<Payload> {
        match HostControlClient::call(&self.endpoint, req, Duration::from_millis(1800)).await? {
            ControlResponse::Ok(data) => Ok(data),
            _ => bail!("Host 拒绝操作"),
        }
    }
    async fn status(&self) -> Result<Option<HostStatusSnapshot>> {
        match self.call(Request::GetStatus).await {
            Ok(Payload::Status(s)) => Ok(Some(s)),
            Err(e)
                if matches!(
                    e.downcast_ref::< IpcError > (), Some(IpcError::Io(io)) if matches!(io
                    .kind(), std::io::ErrorKind::NotFound |
                    std::io::ErrorKind::ConnectionRefused)
                ) =>
            {
                Ok(None)
            }
            _ => bail!("本机控制通道不可用"),
        }
    }
    async fn service(&self) -> Service {
        if self.custom {
            return Service::NotInstalled;
        }
        timeout(Duration::from_secs(2), service_state())
            .await
            .unwrap_or(Service::Unknown)
    }
    fn reap(&mut self) -> Result<()> {
        if let Some(c) = &mut self.child {
            if c.try_wait()?.is_some() {
                self.child = None;
            }
        }
        Ok(())
    }
    pub async fn refresh(&mut self) -> Snapshot {
        let _ = self.reap();
        let (result, service) = tokio::join!(self.status(), self.service());
        let mut snap = Snapshot {
            service: Some(service),
            unreachable: result.is_err(),
            status: result.ok().flatten(),
            ..Snapshot::default()
        };
        if let Some(s) = &snap.status {
            if s.addr.ip().is_loopback() {
                snap.addresses = s.addr.to_string();
            } else {
                snap.addresses = detect_lan_ipv4_addrs()
                    .iter()
                    .map(|ip| format!("{ip}:{}", s.addr.port()))
                    .collect::<Vec<_>>()
                    .join("  ·  ");
            }
            if snap.addresses.is_empty() {
                snap.addresses = s.addr.to_string();
            }
        } else if let Ok(Ok(ms)) = timeout(Duration::from_secs(2), list_local_monitors()).await {
            snap.local = ms
        }
        snap
    }
    // Bound the whole wait, including IPC on an endpoint that accepts but never replies.
    async fn wait_for_endpoint(&self, running: bool, owner: Option<u32>, limit: Duration) -> bool {
        timeout(limit, async {
            loop {
                match self.status().await {
                    Ok(Some(s)) if running && owner.is_none_or(|pid| pid == s.pid) => return,
                    Ok(None) if !running => return,
                    _ => sleep(Duration::from_millis(100)).await,
                }
            }
        })
        .await
        .is_ok()
    }

    async fn spawn(&mut self) -> Result<Outcome> {
        self.reap()?;
        ensure!(
            self.child.is_none() && self.status().await?.is_none(),
            "已有 Host"
        );
        let mut cmd = (self.host_command)()?;
        cmd.args(["host", "--control-ipc", self.endpoint.as_str()]);
        if !self.mdns_broadcast {
            cmd.arg("--no-mdns");
        }
        let mut child = cmd
            .env("LOCALDESK_HOST_RUN_MODE", "managed_child")
            .kill_on_drop(true)
            .spawn()?;
        // Do not publish the handle until the child has survived startup. Observe exit
        // even while a status request is blocked; portal consent may outlive the deadline.
        ensure!(child.try_wait()?.is_none(), "本机 Host 启动失败");
        let pid = child.id().context("本机 Host 启动失败")?;
        let ready = tokio::select! {
            result = child.wait() => {
                result?;
                bail!("本机 Host 启动失败");
            }
            ready = self.wait_for_endpoint(true, Some(pid), Duration::from_secs(3)) => ready,
        };
        ensure!(child.try_wait()?.is_none(), "本机 Host 启动失败");
        self.child = Some(child);
        Ok(Outcome::Done(if cfg!(windows) {
            "已请求启动普通权限 Host，UIPI 限制对高权限窗口的输入"
        } else if ready {
            "本机 Host 已启动"
        } else {
            "本机 Host 正在启动，请检查屏幕共享授权"
        }))
    }

    // The control socket can disappear before the capture thread finishes joining.
    async fn wait_and_clear_owned_child(&mut self) -> Result<()> {
        if let Some(mut child) = self.child.take() {
            match timeout(Duration::from_secs(4), child.wait()).await {
                Ok(result) => {
                    result?;
                }
                Err(_) => {
                    child.kill().await?;
                    child.wait().await?;
                }
            }
        }
        Ok(())
    }

    /// Exit is deliberately separate from the user's explicit Stop command.
    pub async fn exit(&mut self) -> Result<()> {
        self.reap()?;
        if self.child.is_none() {
            return Ok(());
        }
        for _ in 0..20 {
            if let Ok(Some(s)) = self.status().await {
                if self.child.as_ref().and_then(Child::id) == Some(s.pid)
                    && matches!(s.run_mode, HostRunMode::ManagedChild)
                {
                    let _ = self.call(Request::Shutdown).await;
                }
                break;
            }
            self.reap()?;
            if self.child.is_none() {
                return Ok(());
            }
            sleep(Duration::from_millis(100)).await;
        }
        self.wait_and_clear_owned_child().await
    }
    pub async fn execute(&mut self, op: Operation) -> Result<Outcome> {
        use Operation::*;
        match op {
            Request(req) => {
                self.call(req).await?;
                return Ok(Outcome::Done("Host 操作已完成"));
            }
            CopyToken | Reveal | RevealQr => {
                let Payload::Pairing(p) = self.call(self::Request::GetPairingInfo).await? else {
                    bail!("配对信息不可用")
                };
                return Ok(if op == RevealQr {
                    Outcome::Qr(p)
                } else if op == Reveal {
                    Outcome::Reveal(p.pairing_token)
                } else {
                    Outcome::Copy(p.pairing_token)
                });
            }
            Install | Elevate => {
                ensure!(!self.custom, "自定义控制端点禁用服务变更");
                return configure(op).await;
            }
            Authorize => {
                ensure!(cfg!(target_os = "linux"), "仅 Linux 支持屏幕授权");
                let status = timeout(
                    Duration::from_secs(120),
                    command(sibling()?)
                        .arg("authorize-monitors")
                        .kill_on_drop(true)
                        .status(),
                )
                .await??;
                ensure!(status.success(), "授权失败");
                return Ok(Outcome::Done("已更新共享授权，请重启 Host"));
            }
            Fallback => return self.spawn().await,
            Start | Stop | Restart => {}
        }
        let service = self.service().await;
        let status = self.status().await;
        #[cfg(target_os = "linux")]
        if service == Service::Running
            || (service == Service::Stopped && matches!(status, Ok(None)))
        {
            let cmd = match op {
                Start => "start",
                Stop => "stop",
                _ => "restart",
            };
            systemctl(&[cmd, "localdesk-host.service"]).await?;
            let ready = self
                .wait_for_endpoint(op != Stop, None, Duration::from_millis(2500))
                .await;
            return Ok(Outcome::Done(if ready {
                "用户服务操作完成"
            } else {
                "已提交用户服务操作，等待控制通道更新"
            }));
        }
        let status = status?;
        if op != Start {
            if status.is_some() {
                self.call(self::Request::Shutdown).await?;
            } else if service == Service::Running && self.child.is_none() {
                bail!("控制端点未响应")
            }
            self.wait_and_clear_owned_child().await?;
            if status.is_some() {
                self.wait_for_endpoint(false, None, Duration::from_secs(4))
                    .await;
            }
            if op == Stop {
                return Ok(Outcome::Done("已请求停止 Host"));
            }
        }
        ensure!(self.status().await?.is_none(), "Host 已运行");
        #[cfg(windows)]
        if service != Service::NotInstalled {
            for _ in 0..30 {
                if op != Restart || self.service().await != Service::Running {
                    break;
                }
                sleep(Duration::from_millis(100)).await;
            }
            return run_task().await;
        }
        self.spawn().await
    }
}

#[cfg(target_os = "linux")]
async fn service_state() -> Service {
    let Ok(out) = command("systemctl")
        .args([
            "--user",
            "show",
            "-p",
            "LoadState,ActiveState",
            "localdesk-host.service",
        ])
        .kill_on_drop(true)
        .output()
        .await
    else {
        return Service::Unknown;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let prop = |prefix: &str| {
        text.lines()
            .find_map(|s| s.strip_prefix(prefix))
            .unwrap_or("")
    };
    supervisor::systemd_user_state(prop("LoadState="), prop("ActiveState="))
}

#[cfg(target_os = "linux")]
async fn systemctl(args: &[&str]) -> Result<()> {
    let status = timeout(
        Duration::from_secs(20),
        command("systemctl")
            .arg("--user")
            .args(args)
            .kill_on_drop(true)
            .status(),
    )
    .await??;
    ensure!(status.success(), "用户服务操作失败");
    Ok(())
}

#[cfg(target_os = "linux")]
async fn configure(_: Operation) -> Result<Outcome> {
    use std::{fs, time::SystemTime};
    let dir = localdesk_transport::default_config_dir().context("找不到配置目录")?;
    let unit = supervisor::systemd_user_unit_path(dir.parent().context("配置目录无效")?);
    let text = supervisor::render_systemd_user_unit(&sibling()?.canonicalize()?)?;
    fs::create_dir_all(unit.parent().context("服务目录无效")?)?;
    if unit.try_exists()? {
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_nanos();
        let backup = unit.with_extension(format!("service.bak.{stamp}"));
        fs::copy(&unit, backup)?;
    }
    localdesk_transport::write_private_file(&unit, text.as_bytes(), false)?;
    systemctl(&["daemon-reload"]).await?;
    Ok(Outcome::Done("已刷新用户服务单元，可在本机页启动"))
}

#[cfg(windows)]
fn decode_code_page(bytes: &[u8], page: u32) -> Option<String> {
    use windows::Win32::Globalization::{MultiByteToWideChar, MULTI_BYTE_TO_WIDE_CHAR_FLAGS};
    let flags = MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0);
    // SAFETY: the input is live for both calls. Query the exact UTF-16 length first,
    // then pass a writable slice of that length and check how many units were written.
    let count = unsafe { MultiByteToWideChar(page, flags, bytes, None) };
    if count <= 0 {
        return None;
    }
    let mut utf16 = vec![0; count as usize];
    // SAFETY: the slices do not overlap, and the binding derives both lengths from them.
    let written = unsafe { MultiByteToWideChar(page, flags, bytes, Some(&mut utf16)) };
    if written != count {
        return None;
    }
    String::from_utf16(&utf16).ok()
}

#[cfg(windows)]
fn decode_windows_console_bytes(bytes: &[u8]) -> String {
    use windows::Win32::Globalization::{CP_ACP, CP_OEMCP};
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    decode_code_page(bytes, CP_OEMCP)
        .or_else(|| decode_code_page(bytes, CP_ACP))
        .unwrap_or_default()
}

#[cfg(any(windows, test))]
fn task_access_denied(code: Option<i32>, message: &str) -> bool {
    code == Some(5) || message.to_ascii_lowercase().contains("denied") || message.contains("拒绝")
}

#[cfg(windows)]
async fn service_state() -> Service {
    let args = supervisor::windows_task_query();
    let Ok(out) = command(args[0])
        .args(&args[1..])
        .kill_on_drop(true)
        .output()
        .await
    else {
        return Service::Unknown;
    };
    let data = if out.status.success() {
        out.stdout
    } else {
        out.stderr
    };
    supervisor::parse_windows_task_state(out.status.success(), &decode_windows_console_bytes(&data))
}

#[cfg(windows)]
async fn run_task() -> Result<Outcome> {
    let out = command("schtasks.exe")
        .args(["/Run", "/TN", "LocalDeskHost"])
        .output()
        .await?;
    if out.status.success() {
        return Ok(Outcome::Done("已请求启动高权限 Host"));
    }
    let message = decode_windows_console_bytes(&out.stderr);
    if task_access_denied(out.status.code(), &message) {
        return Ok(Outcome::ElevationRequired);
    }
    bail!("计划任务启动失败")
}

#[cfg(windows)]
async fn configure(op: Operation) -> Result<Outcome> {
    use windows::{
        core::{w, HSTRING, PCWSTR},
        Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_HIDE},
    };
    let system =
        std::path::PathBuf::from(std::env::var_os("SystemRoot").context("Windows 目录不可用")?)
            .join("System32");
    let (program, params) = if op == Operation::Elevate {
        (
            system.join("schtasks.exe"),
            "/Run /TN LocalDeskHost".to_owned(),
        )
    } else {
        let exe = sibling()?.canonicalize()?;
        let script = supervisor::windows_register_task_script(&exe)?;
        (system.join("WindowsPowerShell/v1.0/powershell.exe"), script)
    };
    // SAFETY: all three null-terminated strings remain alive for ShellExecuteW.
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            &HSTRING::from(program.as_os_str()),
            &HSTRING::from(params),
            PCWSTR::null(),
            SW_HIDE,
        )
    };
    ensure!((result.0 as isize) > 32, "已取消提权");
    Ok(Outcome::Done("已提交高权限请求，请刷新状态确认"))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use localdesk_control::{
        ipc::HostControlListener,
        protocol::{ShutdownResult, CONTROL_PROTOCOL_VERSION},
    };
    #[tokio::test]
    async fn shutdown_is_scoped_to_the_owned_child() -> Result<()> {
        let path = std::env::temp_dir().join(format!("desktop-owner-{}.sock", std::process::id()));
        let ep = ControlEndpoint::custom(path.to_string_lossy());
        let mut listener = HostControlListener::bind_current(ep.clone())?;
        let mut backend = Backend::new(ep, true);
        backend.exit().await?;
        assert!(
            timeout(Duration::from_millis(30), listener.accept_request())
                .await
                .is_err()
        );
        let mut child = command("/bin/cat")
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let pipe = child.stdin.take();
        let pid = child.id().context("missing pid")?;
        backend.child = Some(child);
        let server = async {
            let (conn, req) = listener.accept_request().await?.context("status")?;
            assert_eq!(req, Request::GetStatus);
            conn.respond(ControlResponse::Ok(Payload::Status(HostStatusSnapshot {
                version: CONTROL_PROTOCOL_VERSION,
                pid,
                addr: "127.0.0.1:9443".parse()?,
                fingerprint: String::new(),
                run_mode: HostRunMode::ManagedChild,
                persistent: false,
                monitors: vec![],
                active_monitor: 0,
                active_viewer: None,
                capture_state: String::new(),
                encoder: String::new(),
            })))
            .await?;
            let (conn, req) = listener.accept_request().await?.context("shutdown")?;
            assert_eq!(req, Request::Shutdown);
            conn.respond(ControlResponse::Ok(Payload::Shutdown(ShutdownResult {
                stopping: true,
            })))
            .await?;
            drop(pipe);
            Ok::<_, anyhow::Error>(())
        };
        timeout(Duration::from_secs(5), async {
            tokio::try_join!(backend.exit(), server)
        })
        .await??;
        assert!(backend.child.is_none());
        drop(listener);
        std::fs::remove_file(path.with_extension("sock.lock"))?;
        Ok(())
    }
    fn fixture(case: &str) -> (std::path::PathBuf, Backend) {
        let path = std::env::temp_dir().join(format!("desktop-{case}-{}.sock", std::process::id()));
        let ep = ControlEndpoint::custom(path.to_string_lossy());
        (path, Backend::new(ep, true))
    }

    async fn answer_status(listener: &mut HostControlListener, pid: u32) -> Result<()> {
        let (conn, req) = listener.accept_request().await?.context("missing status")?;
        assert_eq!(req, Request::GetStatus);
        conn.respond(ControlResponse::Ok(Payload::Status(HostStatusSnapshot {
            version: CONTROL_PROTOCOL_VERSION,
            pid,
            addr: "0.0.0.0:9443".parse()?,
            fingerprint: String::new(),
            run_mode: HostRunMode::ManagedChild,
            persistent: false,
            monitors: vec![],
            active_monitor: 0,
            active_viewer: None,
            capture_state: String::new(),
            encoder: String::new(),
        })))
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn r1_failed_start_is_reaped() {
        let (_, mut backend) = fixture("early-exit");
        backend.host_command = || Ok(command("/bin/false"));
        let result = backend.spawn().await;
        assert!(
            result.is_err(),
            "reported success for an immediately exiting host"
        );
        assert!(backend.child.is_none());
    }

    #[tokio::test]
    async fn r2_restart_waits_for_process_after_socket_closes() -> Result<()> {
        use std::process::Stdio;
        let (path, mut backend) = fixture("restart");
        let mut listener = HostControlListener::bind_current(backend.endpoint.clone())?;
        // EOF represents completion of plane.close(). The capture thread still needs 200 ms.
        let mut old = command("/bin/sh")
            .args(["-c", "read -r line; exec sleep 0.2"])
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let old_pid = old.id().context("missing pid")?;
        let pipe = old.stdin.take();
        backend.child = Some(old);
        backend.host_command = || {
            let mut cmd = command("/bin/sh");
            cmd.args(["-c", "exec sleep 10"]);
            Ok(cmd)
        };
        let server = async move {
            answer_status(&mut listener, old_pid).await?;
            let (conn, req) = listener
                .accept_request()
                .await?
                .context("missing shutdown")?;
            assert_eq!(req, Request::Shutdown);
            conn.respond(ControlResponse::Ok(Payload::Shutdown(ShutdownResult {
                stopping: true,
            })))
            .await?;
            drop(listener);
            drop(pipe);
            Ok::<_, anyhow::Error>(())
        };
        let (result, ()) = timeout(Duration::from_secs(6), async {
            tokio::try_join!(backend.execute(Operation::Restart), server)
        })
        .await??;
        assert!(matches!(result, Outcome::Done(_)));
        let child = backend.child.as_mut().context("replacement missing")?;
        assert_ne!(child.id().context("new pid")?, old_pid);
        assert!(child.try_wait()?.is_none());
        assert!(!std::path::Path::new(&format!("/proc/{old_pid}")).exists());
        child.kill().await?;
        std::fs::remove_file(path.with_extension("sock.lock"))?;
        Ok(())
    }

    #[tokio::test]
    async fn reveal_qr_reads_pairing_once() -> Result<()> {
        let (path, mut backend) = fixture("qr-once");
        let mut listener = HostControlListener::bind_current(backend.endpoint.clone())?;
        let server = async {
            let (conn, request) = listener
                .accept_request()
                .await?
                .context("missing pairing request")?;
            assert_eq!(request, Request::GetPairingInfo);
            conn.respond(ControlResponse::Ok(Payload::Pairing(
                localdesk_control::protocol::PairingInfoSnapshot {
                    addr: "0.0.0.0:9443".parse()?,
                    fingerprint: "aa".repeat(32),
                    pairing_token: SecretToken::new("private".into())?,
                    lan_ips: vec![],
                },
            )))
            .await?;
            assert!(
                timeout(Duration::from_millis(200), listener.accept_request())
                    .await
                    .is_err()
            );
            Ok::<_, anyhow::Error>(())
        };
        let (outcome, result) = tokio::join!(backend.execute(Operation::RevealQr), server);
        drop(listener);
        std::fs::remove_file(path.with_extension("sock.lock"))?;
        result?;
        assert!(matches!(outcome?, Outcome::Qr(_)));
        Ok(())
    }

    #[tokio::test]
    async fn r4_refresh_reads_only_status() -> Result<()> {
        let (path, mut backend) = fixture("status-only");
        let mut listener = HostControlListener::bind_current(backend.endpoint.clone())?;
        let server = async {
            answer_status(&mut listener, 123).await?;
            if let Ok(Ok(Some((_, request)))) =
                timeout(Duration::from_millis(200), listener.accept_request()).await
            {
                anyhow::bail!("unexpected periodic IPC: {request:?}");
            }
            Ok::<_, anyhow::Error>(())
        };
        let (snapshot, result) = tokio::join!(backend.refresh(), server);
        drop(listener);
        std::fs::remove_file(path.with_extension("sock.lock"))?;
        result?;
        assert!(snapshot.running());
        assert!(snapshot.addresses.contains(":9443"));
        Ok(())
    }
}

#[test]
fn r3_elevation_requires_explicit_denial() {
    assert!(task_access_denied(Some(5), ""));
    assert!(task_access_denied(Some(1), "Access DENIED"));
    assert!(task_access_denied(Some(1), "拒绝访问"));
    assert!(!task_access_denied(Some(1), "找不到指定的文件"));
    assert!(!task_access_denied(
        Some(1),
        &char::REPLACEMENT_CHARACTER.to_string()
    ));
}

#[cfg(all(windows, test))]
#[test]
fn r3_console_utf8_and_cp936() {
    for text in ["正在运行", "就绪", "找不到指定的文件", "拒绝访问"] {
        assert_eq!(decode_windows_console_bytes(text.as_bytes()), text);
    }
    assert_eq!(
        decode_code_page(&[0xbe, 0xdc, 0xbe, 0xf8, 0xb7, 0xc3, 0xce, 0xca], 936).as_deref(),
        Some("拒绝访问")
    );
}

#[cfg(test)]
#[test]
fn pbt_backend_snapshot() {
    crate::pbt::check(|c| {
        let mut state = Snapshot::default();
        for &event in &c.0 {
            state.service = match event % 3 {
                0 => None,
                1 => Some(Service::Stopped),
                _ => Some(Service::Running),
            };
            state.unreachable = event & 4 != 0;
            state.status = (event & 8 != 0).then(|| HostStatusSnapshot {
                version: 1,
                pid: event as u32,
                addr: "127.0.0.1:1".parse().unwrap(),
                fingerprint: String::new(),
                run_mode: HostRunMode::ManagedChild,
                persistent: false,
                monitors: vec![],
                active_monitor: 0,
                active_viewer: None,
                capture_state: String::new(),
                encoder: String::new(),
            });
            assert_eq!(state.running(), event & 8 != 0 || event % 3 == 2);
            assert_eq!(
                state.mode() == "受控子进程",
                event & 8 != 0 || event % 3 == 0
            );
        }
    });
}
