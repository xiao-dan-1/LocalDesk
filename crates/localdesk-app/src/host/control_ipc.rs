//! The local listener handles framing and peer authentication independently.
//! Only the session owner can tear down a connection or rotate credentials.
use super::delivery::ActiveSessions;
use super::input::InputGuard;
use super::session::{teardown_active_session, ActiveSession};
use anyhow::Result;
use localdesk_control::identity::{detect_lan_ipv4_addrs, rotate_token, SecretToken};
use localdesk_control::ipc::{Connection, ControlEndpoint, HostControlListener, IpcError};
use localdesk_control::protocol::*;
use localdesk_core::{CaptureAvailabilityState, CaptureWake, ScreenCapturer};
use localdesk_transport::{generate_pairing_token, QuicHost, CLOSE_CODE_NORMAL};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tracing::warn;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum HostControlIpcMode {
    #[default]
    Disabled,
    DefaultUser,
    Custom(String),
}

impl HostControlIpcMode {
    pub fn resolve(path: Option<String>, ephemeral: bool) -> Self {
        match path {
            Some(s) if s == "off" => Self::Disabled,
            Some(path) => Self::Custom(path),
            None if ephemeral => Self::Disabled,
            None => Self::DefaultUser,
        }
    }

    fn bind(self) -> Result<Option<HostControlListener>> {
        let endpoint = match self {
            Self::Disabled => return Ok(None),
            Self::Custom(s) => return Ok(Some(HostControlListener::bind_current(ControlEndpoint::custom(s))?)),
            Self::DefaultUser => ControlEndpoint::default_host_endpoint()?,
        };
        match HostControlListener::bind_current(endpoint) {
            Ok(listener) => Ok(Some(listener)),
            Err(IpcError::AlreadyRunning) => {
                warn!("default Host IPC already owned, continuing with QUIC only");
                Ok(None)
            }
            Err(err) => Err(err.into()),
        }
    }
}

#[derive(Default)]
pub(super) struct ControlConfig {
    pub mode: HostControlIpcMode,
    pub config_dir: Option<PathBuf>,
}

#[derive(Default, Clone)]
struct HostLiveMonitors {
    monitors: Vec<HostMonitorSnapshot>,
    active_monitor: u32,
}

impl HostLiveMonitors {
    fn read(capturer: &dyn ScreenCapturer) -> Self {
        let (list, active) = capturer.monitors();
        let monitors = list.into_iter().map(|m| HostMonitorSnapshot {
            index: m.index as u32,
            name: m.name,
            width: m.width,
            height: m.height,
            is_primary: m.is_primary,
        }).collect();
        Self { monitors, active_monitor: active as u32 }
    }
}

pub(super) struct Switch {
    pub index: usize,
    pub reply: oneshot::Sender<Result<SwitchMonitorResult, String>>,
}

pub(super) struct CaptureControl {
    live: Arc<RwLock<HostLiveMonitors>>,
    pending: Option<mpsc::Receiver<Switch>>,
}

impl CaptureControl {
    pub fn take(&mut self) -> Option<Switch> {
        let req = self.pending.as_mut()?.try_recv().ok()?;
        (!req.reply.is_closed()).then_some(req)
    }

    pub fn refresh(&self, capturer: &dyn ScreenCapturer) {
        if self.pending.is_some() {
            let next = HostLiveMonitors::read(capturer);
            *self.live.write().unwrap_or_else(|e| e.into_inner()) = next;
        }
    }

    pub fn finish(&self, capturer: &dyn ScreenCapturer, req: Option<Switch>, result: Result<bool>) {
        self.refresh(capturer);
        if let Some(req) = req {
            let live = self.live.read().unwrap_or_else(|e| e.into_inner());
            let reply = result.map(|switched| SwitchMonitorResult {
                switched,
                active_monitor: live.active_monitor,
                monitors: live.monitors.clone(),
            }).map_err(|e| e.to_string());
            let _ = req.reply.send(reply);
        }
    }
}

type Command = (Connection, ControlRequest);

pub(super) struct ControlPlane {
    listener: Option<tokio::task::JoinHandle<()>>,
    commands: mpsc::Receiver<Command>,
    live: Arc<RwLock<HostLiveMonitors>>,
    switches: mpsc::Sender<Switch>,
    wake: Option<Arc<dyn CaptureWake>>,
    config_dir: Option<PathBuf>,
    host: Arc<QuicHost>,
    sessions: Arc<ActiveSessions>,
    state: Arc<AtomicU8>,
}

impl Drop for ControlPlane {
    fn drop(&mut self) {
        // Cancels pending accept/connect/read, including overlapped Windows I/O.
        if let Some(task) = self.listener.take() {
            task.abort();
        }
    }
}

impl ControlPlane {
    pub fn start(config: ControlConfig, host: Arc<QuicHost>, sessions: Arc<ActiveSessions>,
                 state: Arc<AtomicU8>, capturer: &dyn ScreenCapturer) -> Result<(Self, CaptureControl)> {
        let (tx, commands) = mpsc::channel(4);
        let (switches, rx) = mpsc::channel(1);
        let live = Arc::new(RwLock::new(HostLiveMonitors::default()));
        let listener = config.mode.bind()?.map(|mut server| tokio::spawn(async move {
            loop {
                match server.accept_request().await {
                    Ok(Some(command)) => {
                        if tx.send(command).await.is_err() { break; }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        warn!(%err, "local control connection failed");
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                }
            }
        }));
        let capture = CaptureControl {
            live: live.clone(),
            pending: listener.is_some().then_some(rx),
        };
        let wake = listener.as_ref().and_then(|_| capturer.capture_waker());
        let plane = Self {
            listener, commands, live, switches, wake,
            config_dir: config.config_dir, host, sessions, state,
        };
        Ok((plane, capture))
    }

    pub async fn close(&mut self) {
        if let Some(task) = self.listener.take() {
            task.abort();
            let _ = task.await;
        }
    }

    pub async fn recv(&mut self) -> Command {
        match self.commands.recv().await {
            Some(cmd) => cmd,
            None => std::future::pending().await,
        }
    }

    async fn switch(&self, index: u32) -> Result<SwitchMonitorResult> {
        let valid = self.live.read().unwrap_or_else(|e| e.into_inner())
            .monitors.iter().any(|m| m.index == index);
        anyhow::ensure!(valid, "unknown monitor");
        let (reply, response) = oneshot::channel();
        self.switches.try_send(Switch { index: index as usize, reply })
            .map_err(|_| anyhow::anyhow!("capture busy"))?;
        if let Some(wake) = &self.wake { wake.wake(); }
        tokio::time::timeout(Duration::from_secs(2), response).await??
            .map_err(anyhow::Error::msg)
    }

    async fn rotate(&self) -> Result<()> {
        let current = SecretToken::new(self.host.current_pairing_token())?;
        let next = if let Some(dir) = self.config_dir.clone() {
            tokio::task::spawn_blocking(move || rotate_token(&dir, Some(current.as_str()))).await??
        } else {
            loop {
                let token = SecretToken::new(generate_pairing_token())?;
                if token.as_str() != current.as_str() { break token; }
            }
        };
        self.host.set_pairing_token(next.as_str().to_owned())
    }

    fn status(&self) -> Result<HostStatusSnapshot> {
        let live = self.live.read().unwrap_or_else(|e| e.into_inner()).clone();
        let active_viewer = self.sessions.current().and_then(|session| session.peer_snapshot());
        let state = CaptureAvailabilityState::from_u8(self.state.load(Ordering::Acquire));
        let run_mode = match std::env::var("LOCALDESK_HOST_RUN_MODE").as_deref() {
            Ok("managed_child") => HostRunMode::ManagedChild,
            Ok("scheduled_task") => HostRunMode::ScheduledTask,
            _ if cfg!(target_os = "linux") && std::env::var_os("INVOCATION_ID").is_some() => HostRunMode::SystemdUser,
            _ => HostRunMode::Standalone,
        };
        Ok(HostStatusSnapshot {
            version: CONTROL_PROTOCOL_VERSION, pid: std::process::id(),
            addr: self.host.local_addr()?, fingerprint: self.host.identity().fingerprint_sha256.clone(),
            run_mode, persistent: self.config_dir.is_some(),
            active_viewer, monitors: live.monitors, active_monitor: live.active_monitor,
            capture_state: state.as_str().into(), encoder: self.host.host_info().encoder_name,
        })
    }

    async fn disconnect(&self, active: &mut Option<ActiveSession>, guard: &Arc<Mutex<InputGuard>>) -> bool {
        if let Some(cur) = active.take() {
            teardown_active_session(cur, CLOSE_CODE_NORMAL, b"disconnected by host", &self.sessions, guard).await;
            true
        } else {
            false
        }
    }

    async fn execute(&self, req: ControlRequest, active: &mut Option<ActiveSession>,
                     guard: &Arc<Mutex<InputGuard>>) -> Result<ControlPayload> {
        Ok(match req {
            ControlRequest::GetStatus => ControlPayload::Status(self.status()?),
            ControlRequest::GetPairingInfo => ControlPayload::Pairing(PairingInfoSnapshot {
                addr: self.host.local_addr()?,
                fingerprint: self.host.identity().fingerprint_sha256.clone(),
                pairing_token: SecretToken::new(self.host.current_pairing_token())?,
                lan_ips: detect_lan_ipv4_addrs(),
            }),
            ControlRequest::SwitchMonitor { index } => ControlPayload::SwitchMonitor(self.switch(index).await?),
            ControlRequest::RotateToken { kick_current } => {
                self.rotate().await?;
                ControlPayload::RotateToken {
                    rotated: true,
                    disconnected: kick_current && self.disconnect(active, guard).await,
                }
            }
            ControlRequest::DisconnectViewer => ControlPayload::DisconnectViewer(DisconnectViewerResult {
                disconnected: self.disconnect(active, guard).await,
            }),
            ControlRequest::Shutdown => ControlPayload::Shutdown(ShutdownResult { stopping: true }),
        })
    }

    pub async fn handle(&self, (conn, req): Command, active: &mut Option<ActiveSession>,
                        guard: &Arc<Mutex<InputGuard>>) -> bool {
        let response = match self.execute(req, active, guard).await {
            Ok(payload) => ControlResponse::Ok(payload),
            Err(_) => {
                let code = match req {
                    ControlRequest::SwitchMonitor { .. } => "ERR_SWITCH_MONITOR",
                    ControlRequest::RotateToken { .. } => "ERR_ROTATE_TOKEN",
                    _ => "ERR_HOST",
                };
                ControlResponse::error(code, "host command failed")
            }
        };
        // Reply before stopping. A lost acknowledgement cannot undo an accepted command.
        let stopping = matches!(response, ControlResponse::Ok(ControlPayload::Shutdown(
            ShutdownResult { stopping: true }
        )));
        if let Err(err) = conn.respond(response).await {
            warn!(%err, "could not send local control reply");
        }
        stopping
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_is_opt_in_for_ephemeral_hosts() {
        use HostControlIpcMode::*;
        assert_eq!(HostControlIpcMode::resolve(None, true), Disabled);
        assert_eq!(HostControlIpcMode::resolve(None, false), DefaultUser);
        assert_eq!(HostControlIpcMode::resolve(Some("off".into()), false), Disabled);
        assert_eq!(HostControlIpcMode::resolve(Some("one".into()), true), Custom("one".into()));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn m9_authorized_shutdown_survives_client_close() -> Result<()> {
        use localdesk_core::SyntheticCapturer;
        use localdesk_proto::{ChromaFormat, VideoCodec};
        use localdesk_transport::{HostIdentity, HostInfo};
        use tokio::io::AsyncWriteExt;

        let info = HostInfo {
            host_name: "shutdown-test".into(),
            width: 320, height: 180,
            codec: VideoCodec::H264, chroma: ChromaFormat::Yuv420,
            encoder_name: "test".into(),
        };
        let host = QuicHost::bind("127.0.0.1:0".parse()?, HostIdentity::generate()?, info)?;
        let path = std::env::temp_dir().join(format!("d1-early-{}.sock", std::process::id()));
        let config = ControlConfig {
            mode: HostControlIpcMode::Custom(path.to_string_lossy().into_owned()),
            config_dir: None,
        };
        let (mut plane, _capture) = ControlPlane::start(
            config, Arc::new(host), Default::default(), Default::default(),
            &SyntheticCapturer::new(320, 180),
        )?;
        let guard = Arc::new(Mutex::new(InputGuard::new(None)));
        let mut active = None;
        for req in [ControlRequest::GetStatus, ControlRequest::Shutdown] {
            let mut client = tokio::net::UnixStream::connect(&path).await?;
            client.write_all(&encode_request_line(&req)?).await?;
            // The client is gone before the session owner can attempt the reply.
            drop(client);
            let cmd = tokio::time::timeout(Duration::from_secs(3), plane.recv()).await?;
            assert_eq!(cmd.1, req);
            let stopping = plane.handle(cmd, &mut active, &guard).await;
            assert_eq!(stopping, req == ControlRequest::Shutdown, "early close after {req:?}");
        }
        plane.close().await;
        assert!(!path.exists());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn ipc_switch_idle_and_connected_notifies_remote() -> Result<()> {
        use crate::host::{prepare_host_with_capturer, serve_sessions_inner};
        use localdesk_control::ipc::HostControlClient;
        use localdesk_core::{CaptureMonitor, RawFrame};
        use localdesk_media::EncoderPreference;
        use localdesk_proto::{ChromaFormat, ControlMsg};
        use localdesk_transport::QuicClient;

        struct TwoDisplays(usize);
        impl ScreenCapturer for TwoDisplays {
            fn resolution(&self) -> (u32, u32) { (320, 180) }
            fn monitors(&self) -> (Vec<CaptureMonitor>, usize) {
                let monitors = (0..2).map(|index| CaptureMonitor {
                    index, name: format!("screen {index}"), width: 320, height: 180,
                    is_primary: index == 0,
                }).collect();
                (monitors, self.0)
            }
            fn switch_monitor(&mut self, index: usize) -> Result<bool> {
                anyhow::ensure!(index < 2);
                Ok(std::mem::replace(&mut self.0, index) != index)
            }
            fn next_frame(&mut self) -> Result<Option<RawFrame>> { Ok(None) }
        }

        let prepared = prepare_host_with_capturer(
            "127.0.0.1:0".parse()?, Box::new(TwoDisplays(0)), EncoderPreference::X264,
            ChromaFormat::Yuv420, 2000, 30, true,
        )?;
        let addr = prepared.local_addr()?;
        let fp = prepared.fingerprint().to_owned();
        let token = prepared.pairing_token().to_owned();
        let path = std::env::temp_dir().join(format!("d1-live-{}.sock", std::process::id()));
        let endpoint = ControlEndpoint::custom(path.to_string_lossy());
        let config = ControlConfig {
            mode: HostControlIpcMode::Custom(endpoint.as_str().into()), config_dir: None,
        };
        let task = tokio::spawn(serve_sessions_inner(prepared, Default::default(), false, config));
        let limit = Duration::from_secs(4);
        tokio::time::timeout(limit, async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await?;
        let call = |req| HostControlClient::call(&endpoint, req, limit);
        let switch = |index| call(ControlRequest::SwitchMonitor { index });
        assert!(matches!(switch(1).await?, ControlResponse::Ok(ControlPayload::SwitchMonitor(
            SwitchMonitorResult { switched: true, active_monitor: 1, .. }
        ))));
        let (mut client, _) = QuicClient::connect(addr, &fp, &token, "switch-test").await?;
        for expected in [1, 0] {
            if expected == 0 {
                assert!(matches!(switch(0).await?, ControlResponse::Ok(ControlPayload::SwitchMonitor(
                    SwitchMonitorResult { switched: true, active_monitor: 0, .. }
                ))));
            }
            tokio::time::timeout(limit, async {
                loop {
                    if let ControlMsg::MonitorList { active_index, monitors } = client.control_rx.recv_control().await? {
                        assert_eq!(active_index, expected);
                        assert_eq!(monitors.len(), 2);
                        break Ok::<_, anyhow::Error>(());
                    }
                }
            }).await??;
            assert!(matches!(call(ControlRequest::GetStatus).await?,
                ControlResponse::Ok(ControlPayload::Status(s)) if s.active_monitor == expected && s.active_viewer.is_some()
            ));
        }
        assert!(matches!(call(ControlRequest::Shutdown).await?, ControlResponse::Ok(ControlPayload::Shutdown(_))));
        tokio::time::timeout(limit, task).await???;
        Ok(())
    }
}
