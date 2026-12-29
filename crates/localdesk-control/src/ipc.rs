//! Authenticated single-shot connections. No request parsing before peer checks.
use crate::protocol::*;
use std::{fmt, io, time::Duration};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    time::timeout,
};
#[cfg(target_os = "linux")]
mod unix;
#[cfg(target_os = "linux")]
use unix as platform;
#[cfg(target_os = "linux")]
pub use unix::SingleInstanceLock;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;
pub use platform::HostControlListener;
pub fn build_host_pipe_sddl(user_sid: &str) -> anyhow::Result<String> {
    let valid = user_sid.strip_prefix("S-1-").is_some_and(|s| {
        s.split('-').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    });
    anyhow::ensure!(valid, "invalid user SID");
    Ok(format!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{user_sid})S:(ML;;NW;;;ME)"))
}

pub fn evaluate_windows_client_policy(
    server_session: u32,
    client_session: u32,
    expected_user_sid: &str,
    client_sid: &str,
    client_il_rid: u32,
) -> Result<(), &'static str> {
    if server_session != client_session {
        return Err("foreign session");
    }
    if client_sid != expected_user_sid {
        return Err("foreign user");
    }
    if client_il_rid < 0x2000 {
        return Err("below medium integrity");
    }
    Ok(())
}

pub fn evaluate_windows_server_policy(
    client_session: u32,
    server_session: u32,
    expected_user_sid: &str,
    server_sid: &str,
) -> Result<(), &'static str> {
    if server_session != client_session {
        return Err("foreign session");
    }
    if ![expected_user_sid, "S-1-5-18", "S-1-5-32-544"].contains(&server_sid) {
        return Err("untrusted server");
    }
    Ok(())
}

#[derive(Debug)]
pub enum IpcError {
    AlreadyRunning,
    Unauthorized,
    Io(io::Error),
    Timeout,
    BadRequest,
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "control IPC: {e}"),
            Self::AlreadyRunning => f.write_str("control endpoint already running"),
            Self::Unauthorized => f.write_str(ERR_UNAUTHORIZED),
            Self::Timeout => f.write_str("control IPC timeout"),
            Self::BadRequest => f.write_str(ERR_BAD_REQUEST),
        }
    }
}

impl std::error::Error for IpcError {}

impl From<io::Error> for IpcError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<BadRequest> for IpcError {
    fn from(_: BadRequest) -> Self {
        Self::BadRequest
    }
}

impl From<tokio::time::error::Elapsed> for IpcError {
    fn from(_: tokio::time::error::Elapsed) -> Self {
        Self::Timeout
    }
}

const LIMIT: Duration = Duration::from_secs(2);
#[derive(Clone, Debug)]
pub struct ControlEndpoint(String);
impl ControlEndpoint {
    pub fn custom(path: impl Into<String>) -> Self {
        Self(path.into())
    }
    pub fn default_host_endpoint() -> Result<Self, IpcError> {
        platform::endpoint("host")
    }
    pub fn default_desktop_endpoint() -> Result<Self, IpcError> {
        platform::endpoint("desktop")
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub struct HostControlClient;
impl HostControlClient {
    pub async fn call(
        endpoint: &ControlEndpoint,
        req: ControlRequest,
        deadline: Duration,
    ) -> Result<ControlResponse, IpcError> {
        use ControlPayload as P;
        use ControlRequest as R;
        timeout(deadline, async {
            let mut stream = platform::connect(endpoint).await?;
            let line = encode_request_line(&req)?;
            // An unauthorized peer can receive its rejection before writing.
            let sent = stream.write_all(&line).await;
            let reply = read_bounded_line(BufReader::new(stream)).await;
            if reply.is_err() {
                sent?;
            }
            let response = decode_response_line(&reply?)?;
            if let ControlResponse::Ok(payload) = &response {
                if !matches!((req, payload),
                    (R::GetStatus, P::Status(_))
                    | (R::GetPairingInfo, P::Pairing(_))
                    | (R::SwitchMonitor { .. }, P::SwitchMonitor(_))
                    | (R::DisconnectViewer, P::DisconnectViewer(_))
                    | (R::RotateToken { .. }, P::RotateToken { .. })
                    | (R::Shutdown, P::Shutdown(_))
                ) {
                    return Err(IpcError::BadRequest);
                }
            }
            Ok(response)
        }).await?
    }
}

pub struct Connection(platform::ServerStream);
impl Connection {
    pub async fn respond(mut self, response: ControlResponse) -> Result<(), IpcError> {
        let bytes = encode_response_line(&response)
            .or_else(|_| encode_response_line(
                &ControlResponse::error(ERR_BAD_REQUEST, "oversized response"),
            ))?;
        timeout(LIMIT, self.0.write_all(&bytes)).await??;
        Ok(())
    }
}

impl HostControlListener {
    pub fn bind_current(endpoint: ControlEndpoint) -> Result<Self, IpcError> {
        platform::bind_current(endpoint)
    }
    pub async fn accept_request(
        &mut self,
    ) -> Result<Option<(Connection, ControlRequest)>, IpcError> {
        let (mut stream, authorized) = self.accept_peer().await?;
        if !authorized {
            // Never dispatch or decode an unauthorized request.
            Connection(stream)
                .respond(ControlResponse::error(ERR_UNAUTHORIZED, "unauthorized"))
                .await?;
            return Ok(None);
        }
        let read = timeout(LIMIT, read_bounded_line(BufReader::new(&mut stream))).await;
        if let Ok(Ok(bytes)) = read {
            if let Ok(req) = decode_request_line(&bytes) {
                return Ok(Some((Connection(stream), req)));
            }
        }
        Connection(stream)
            .respond(ControlResponse::error(ERR_BAD_REQUEST, "invalid request"))
            .await?;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn m6_windows_policy() {
        let sid = "S-1-5-21-123";
        for bad in ["S-1-5;SY", "S-1-5)", "S-1--1", "", "S-1-1\0"] {
            assert!(build_host_pipe_sddl(bad).is_err());
        }
        assert_eq!(
            build_host_pipe_sddl(sid).unwrap(),
            "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;S-1-5-21-123)S:(ML;;NW;;;ME)"
        );
        for il in [0, 0x1000] {
            assert!(evaluate_windows_client_policy(1, 1, sid, sid, il).is_err());
        }
        for il in [0x2000, 0x3000] {
            assert!(evaluate_windows_client_policy(1, 1, sid, sid, il).is_ok());
        }
        assert!(evaluate_windows_client_policy(1, 2, sid, sid, 0x3000).is_err());
        assert!(evaluate_windows_client_policy(1, 1, sid, "S-1-5-18", 0x3000).is_err());
        assert!(evaluate_windows_server_policy(1, 1, sid, "S-1-5-21-124").is_err());
        assert!(evaluate_windows_server_policy(1, 2, sid, sid).is_err());
        for server in [sid, "S-1-5-18", "S-1-5-32-544"] {
            assert!(evaluate_windows_server_policy(1, 1, sid, server).is_ok());
        }
    }
}
