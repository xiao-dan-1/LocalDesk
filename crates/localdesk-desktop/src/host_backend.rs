//! Serialise lifecycle changes and keep ownership of the exact child handle.
use crate::{
    launcher::{command, sibling},
    state::Operation,
};
use anyhow::{Context, Result, ensure, bail};
use localdesk_control::{
    identity::SecretToken, ipc::{ControlEndpoint, HostControlClient, IpcError},
    monitors::{LocalMonitorInfo, list_local_monitors},
    protocol::{
        ControlPayload as Payload, ControlRequest as Request, ControlResponse,
        HostRunMode, HostStatusSnapshot,
    },
    supervisor::{self, HostServiceState as Service},
};
use std::time::Duration;
use tokio::{process::Child, time::{timeout, sleep}};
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
                && (self.status.is_none() || self.service == Some(Service::Running)) => {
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
    Copy(SecretToken),
    #[cfg(windows)]
    ElevationRequired,
}

pub struct Backend {
    endpoint: ControlEndpoint,
    custom: bool,
    child: Option<Child>,
}

impl Backend {
    pub fn new(endpoint: ControlEndpoint, custom: bool) -> Self {
        Self {
            endpoint,
            custom,
            child: None,
        }
    }
    async fn call(&self, req: Request) -> Result<Payload> {
        match HostControlClient::call(&self.endpoint, req, Duration::from_millis(1800))
            .await?
        {
            ControlResponse::Ok(data) => Ok(data),
            _ => bail!("Host 拒绝操作"),
        }
    }
    async fn status(&self) -> Result<Option<HostStatusSnapshot>> {
        match self.call(Request::GetStatus).await {
            Ok(Payload::Status(s)) => Ok(Some(s)),
            Err(
                e,
            ) if matches!(
                e.downcast_ref::< IpcError > (), Some(IpcError::Io(io)) if matches!(io
                .kind(), std::io::ErrorKind::NotFound |
                std::io::ErrorKind::ConnectionRefused)
            ) => Ok(None),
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
            } else if let Ok(Payload::Pairing(p)) = self
                .call(Request::GetPairingInfo)
                .await
            {
                snap.addresses = p
                    .lan_ips
                    .iter()
                    .map(|ip| format!("{ip}:{}", s.addr.port()))
                    .collect::<Vec<_>>()
                    .join("  ·  ");
            }
            if snap.addresses.is_empty() {
                snap.addresses = s.addr.to_string();
            }
        } else if let Ok(Ok(ms)) = timeout(Duration::from_secs(2), list_local_monitors())
            .await
        {
            snap.local = ms
        }
        snap
    }
    async fn spawn(&mut self) -> Result<Outcome> {
        self.reap()?;
        ensure!(self.child.is_none() && self.status(). await ?.is_none(), "已有 Host");
        let child = command(sibling()?)
            .args(["host", "--control-ipc", self.endpoint.as_str()])
            .env("LOCALDESK_HOST_RUN_MODE", "managed_child")
            .kill_on_drop(true)
            .spawn()?;
        self.child = Some(child);
        Ok(
            Outcome::Done(
                if cfg!(windows) {
                    "已启动普通权限 Host，UIPI 限制对高权限窗口的输入"
                } else {
                    "已请求启动本机 Host"
                },
            ),
        )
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
        if let Some(mut c) = self.child.take() {
            if timeout(Duration::from_secs(4), c.wait()).await.is_err() {
                c.kill().await?;
            }
        }
        Ok(())
    }
    pub async fn execute(&mut self, op: Operation) -> Result<Outcome> {
        use Operation::*;
        match op {
            Request(req) => {
                self.call(req).await?;
                return Ok(Outcome::Done("Host 操作已完成"));
            }
            CopyToken | Reveal => {
                let Payload::Pairing(p) = self.call(self::Request::GetPairingInfo).await?
                else { bail!("配对信息不可用") };
                return Ok(
                    if op == Reveal {
                        Outcome::Reveal(p.pairing_token)
                    } else {
                        Outcome::Copy(p.pairing_token)
                    },
                );
            }
            Install | Elevate => {
                ensure!(! self.custom, "自定义控制端点禁用服务变更");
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
            return Ok(Outcome::Done("用户服务操作完成"));
        }
        let status = status?;
        if op != Start {
            if status.is_some() {
                self.call(self::Request::Shutdown).await?;
                for _ in 0..40 {
                    sleep(Duration::from_millis(100)).await;
                    if matches!(self.status(). await, Ok(None)) {
                        break;
                    }
                }
            } else if service == Service::Running {
                bail!("控制端点未响应")
            }
            if op == Stop {
                return Ok(Outcome::Done("已请求停止 Host"));
            }
        }
        ensure!(self.status(). await ?.is_none(), "Host 已运行");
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
        .await else { return Service::Unknown };
    let text = String::from_utf8_lossy(&out.stdout);
    let prop = |prefix: &str| {
        text.lines().find_map(|s| s.strip_prefix(prefix)).unwrap_or("")
    };
    supervisor::systemd_user_state(prop("LoadState="), prop("ActiveState="))
}

#[cfg(target_os = "linux")]
async fn systemctl(args: &[&str]) -> Result<()> {
    let status = timeout(
            Duration::from_secs(20),
            command("systemctl").arg("--user").args(args).kill_on_drop(true).status(),
        )
        .await??;
    ensure!(status.success(), "用户服务操作失败");
    Ok(())
}

#[cfg(target_os = "linux")]
async fn configure(_: Operation) -> Result<Outcome> {
    use std::{fs, time::SystemTime};
    let dir = localdesk_transport::default_config_dir()
        .context("找不到配置目录")?;
    let unit = supervisor::systemd_user_unit_path(
        dir.parent().context("配置目录无效")?,
    );
    let text = supervisor::render_systemd_user_unit(&sibling()?.canonicalize()?)?;
    fs::create_dir_all(unit.parent().context("服务目录无效")?)?;
    if unit.try_exists()? {
        let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_nanos();
        let backup = unit.with_extension(format!("service.bak.{stamp}"));
        fs::copy(&unit, backup)?;
    }
    localdesk_transport::write_private_file(&unit, text.as_bytes(), false)?;
    systemctl(&["daemon-reload"]).await?;
    Ok(Outcome::Done("已刷新用户服务单元，可在本机页启动"))
}

#[cfg(windows)]
async fn service_state() -> Service {
    let args = supervisor::windows_task_query();
    let Ok(out) = command(args[0]).args(&args[1..]).kill_on_drop(true).output().await
    else { return Service::Unknown };
    let data = if out.status.success() { out.stdout } else { out.stderr };
    supervisor::parse_windows_task_state(
        out.status.success(),
        &String::from_utf8_lossy(&data),
    )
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
    let text = String::from_utf8_lossy(&out.stderr).to_lowercase();
    if out.status.code() == Some(5) || text.contains("denied") || text.contains("拒绝")
        || text.contains('\u{fffd}')
    {
        return Ok(Outcome::ElevationRequired);
    }
    bail!("计划任务启动失败")
}

#[cfg(windows)]
async fn configure(op: Operation) -> Result<Outcome> {
    use windows::{
        core::{HSTRING, w, PCWSTR},
        Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_HIDE},
    };
    let system = std::path::PathBuf::from(
            std::env::var_os("SystemRoot").context("Windows 目录不可用")?,
        )
        .join("System32");
    let (program, params) = if op == Operation::Elevate {
        (system.join("schtasks.exe"), "/Run /TN LocalDeskHost".to_owned())
    } else {
        let exe = sibling()?.canonicalize()?;
        let path = exe
            .to_str()
            .context("程序路径无效")?
            .trim_start_matches(r"\\?\")
            .replace('\'', "''");
        ensure!(
            ! path.chars().any(char::is_control) && ! path.contains('"'),
            "程序路径无效"
        );
        let script = format!(
            r#"-NoProfile -NonInteractive -Command "$ErrorActionPreference='Stop'; $exe='{path}'; $user=[Security.Principal.WindowsIdentity]::GetCurrent().Name; $a=New-ScheduledTaskAction -Execute $exe -Argument 'host' -WorkingDirectory (Split-Path -LiteralPath $exe); $t=New-ScheduledTaskTrigger -AtLogOn -User $user; $p=New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Highest; $s=New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero); Register-ScheduledTask -TaskName LocalDeskHost -Action $a -Trigger $t -Principal $p -Settings $s -Force""#
        );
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
        ipc::HostControlListener, protocol::{CONTROL_PROTOCOL_VERSION, ShutdownResult},
    };
    #[tokio::test]
    async fn shutdown_is_scoped_to_the_owned_child() -> Result<()> {
        let path = std::env::temp_dir()
            .join(format!("desktop-owner-{}.sock", std::process::id()));
        let ep = ControlEndpoint::custom(path.to_string_lossy());
        let mut listener = HostControlListener::bind_current(ep.clone())?;
        let mut backend = Backend::new(ep, true);
        backend.exit().await?;
        assert!(
            timeout(Duration::from_millis(30), listener.accept_request()). await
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
            conn.respond(
                    ControlResponse::Ok(
                        Payload::Status(HostStatusSnapshot {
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
                        }),
                    ),
                )
                .await?;
            let (conn, req) = listener.accept_request().await?.context("shutdown")?;
            assert_eq!(req, Request::Shutdown);
            conn.respond(
                    ControlResponse::Ok(
                        Payload::Shutdown(ShutdownResult { stopping: true }),
                    ),
                )
                .await?;
            drop(pipe);
            Ok::<_, anyhow::Error>(())
        };
        timeout(
                Duration::from_secs(5),
                async { tokio::try_join!(backend.exit(), server) },
            )
            .await??;
        assert!(backend.child.is_none());
        drop(listener);
        std::fs::remove_file(path.with_extension("sock.lock"))?;
        Ok(())
    }
}
