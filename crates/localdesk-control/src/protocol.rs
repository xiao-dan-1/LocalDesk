//! control/v1. One request and one response per authenticated connection.
use crate::identity::SecretToken;
use serde::{Serialize, Deserialize};
use std::{fmt, net::{SocketAddr, Ipv4Addr}};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};
pub const CONTROL_PROTOCOL_VERSION: u32 = 1;
pub const MAX_IPC_LINE_BYTES: usize = 4096;
pub const ERR_BAD_REQUEST: &str = "ERR_BAD_REQUEST";
pub const ERR_UNAUTHORIZED: &str = "ERR_UNAUTHORIZED";
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlRequest {
    GetStatus,
    GetPairingInfo,
    SwitchMonitor { index: u32 },
    RotateToken { #[serde(default)] kick_current: bool },
    DisconnectViewer,
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostMonitorSnapshot {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveViewerSnapshot {
    pub client_name: String,
    pub peer_addr: SocketAddr,
    pub negotiated_video: localdesk_proto::NegotiatedVideo,
    pub video_disabled: bool,
    pub rtt_us: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostRunMode {
    SystemdUser,
    ScheduledTask,
    ManagedChild,
    Standalone,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostStatusSnapshot {
    pub version: u32,
    pub pid: u32,
    pub addr: SocketAddr,
    pub fingerprint: String,
    pub run_mode: HostRunMode,
    pub persistent: bool,
    pub monitors: Vec<HostMonitorSnapshot>,
    pub active_monitor: u32,
    pub active_viewer: Option<ActiveViewerSnapshot>,
    pub capture_state: String,
    pub encoder: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingInfoSnapshot {
    pub addr: SocketAddr,
    pub fingerprint: String,
    pub pairing_token: SecretToken,
    pub lan_ips: Vec<Ipv4Addr>,
}

impl fmt::Debug for PairingInfoSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingInfoSnapshot")
            .field("addr", &self.addr)
            .field("pairing_token", &"<redacted>")
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchMonitorResult {
    pub switched: bool,
    pub active_monitor: u32,
    pub monitors: Vec<HostMonitorSnapshot>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisconnectViewerResult {
    pub disconnected: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShutdownResult {
    pub stopping: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlPayload {
    Status(HostStatusSnapshot),
    Pairing(PairingInfoSnapshot),
    SwitchMonitor(SwitchMonitorResult),
    RotateToken { rotated: bool, disconnected: bool },
    DisconnectViewer(DisconnectViewerResult),
    Shutdown(ShutdownResult),
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlResponse {
    Ok(ControlPayload),
    Err { code: String, message: String },
}

impl fmt::Debug for ControlResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            match self {
                Self::Ok(_) => "Ok(<redacted>)",
                Self::Err { .. } => "Err(<redacted>)",
            },
        )
    }
}

impl ControlResponse {
    pub fn error(code: &str, message: &str) -> Self {
        Self::Err {
            code: code.into(),
            message: message.into(),
        }
    }
}

#[derive(Debug)]
pub struct BadRequest;
impl fmt::Display for BadRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(ERR_BAD_REQUEST)
    }
}

impl std::error::Error for BadRequest {}

fn check(line: &[u8]) -> Result<&[u8], BadRequest> {
    let body = line.strip_suffix(b"\n").ok_or(BadRequest)?;
    if body.is_empty() || body.len() > MAX_IPC_LINE_BYTES || body.contains(&b'\n')
        || !body.trim_ascii_start().starts_with(b"{")
    {
        return Err(BadRequest);
    }
    Ok(body)
}

fn encode(value: &impl Serialize) -> Result<Vec<u8>, BadRequest> {
    let mut buf = [0u8; MAX_IPC_LINE_BYTES];
    let mut out = std::io::Cursor::new(&mut buf[..]);
    serde_json::to_writer(&mut out, value).map_err(|_| BadRequest)?;
    let len = out.position() as usize;
    let mut line = buf[..len].to_vec();
    line.push(b'\n');
    Ok(line)
}

pub fn encode_request_line(req: &ControlRequest) -> Result<Vec<u8>, BadRequest> {
    encode(req)
}

pub fn encode_response_line(resp: &ControlResponse) -> Result<Vec<u8>, BadRequest> {
    encode(resp)
}

pub fn decode_request_line(line: &[u8]) -> Result<ControlRequest, BadRequest> {
    let body = check(line)?;
    let request = serde_json::from_slice(body).map_err(|_| BadRequest)?;
    // Internally tagged unit variants silently ignore extra fields in serde.
    // Require an op-only object before dispatching side effects like shutdown.
    if matches!(request, ControlRequest::GetStatus | ControlRequest::GetPairingInfo |
        ControlRequest::Shutdown | ControlRequest::DisconnectViewer)
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct OpOnly {
            #[serde(rename = "op")]
            _op: serde::de::IgnoredAny,
        }
        serde_json::from_slice::<OpOnly>(body).map_err(|_| BadRequest)?;
    }
    Ok(request)
}

pub fn decode_response_line(line: &[u8]) -> Result<ControlResponse, BadRequest> {
    let body = check(line)?;
    let value: serde_json::Value = serde_json::from_slice(body).map_err(|_| BadRequest)?;
    // Only monitors and LAN addresses are lists. In particular, serde accepts
    // positional representations of structs even with deny_unknown_fields.
    if !valid_shape(&value) {
        return Err(BadRequest);
    }
    // Decode from the original bytes so duplicate fields are still rejected.
    serde_json::from_slice(body).map_err(|_| BadRequest)
}

fn valid_shape(value: &serde_json::Value) -> bool {
    use serde_json::Value;
    match value {
        Value::Object(map) => map.iter().all(|(key, child)| match (key.as_str(), child) {
            ("monitors", Value::Array(items)) => items.iter().all(|v| v.is_object() && valid_shape(v)),
            ("lan_ips", Value::Array(items)) => items.iter().all(Value::is_string),
            _ => valid_shape(child),
        }),
        Value::Array(_) => false,
        _ => true,
    }
}

pub async fn read_bounded_line(
    reader: impl AsyncBufRead + Unpin,
) -> Result<Vec<u8>, BadRequest> {
    let mut line = Vec::with_capacity(MAX_IPC_LINE_BYTES + 1);
    reader
        .take((MAX_IPC_LINE_BYTES + 1) as u64)
        .read_until(b'\n', &mut line)
        .await
        .map_err(|_| BadRequest)?;
    check(&line)?;
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn round_trip_and_strict_frames() {
        for r in [
            ControlRequest::GetStatus,
            ControlRequest::GetPairingInfo,
            ControlRequest::Shutdown,
            ControlRequest::RotateToken {
                kick_current: true,
            },
            ControlRequest::SwitchMonitor {
                index: 1,
            },
            ControlRequest::DisconnectViewer,
        ] {
            assert_eq!(
                decode_request_line(&encode_request_line(&r).unwrap()).unwrap(), r
            );
        }
        assert_eq!(
            decode_request_line(b"{\"op\":\"rotate_token\"}\n").unwrap(),
            ControlRequest::RotateToken { kick_current : false }
        );
        for bad in [
            b"".as_slice(),
            b"\n",
            b"{}\n{}\n",
            b"{\"op\":\"shutdown\"}",
            b"{\"op\":\"status\"}\n",
            b"{\"op\":\"shutdown\",\"extra\":true}\n",
        ] {
            assert!(decode_request_line(bad).is_err())
        }
        let oversized = ControlResponse::error("x", &"x".repeat(MAX_IPC_LINE_BYTES));
        assert!(encode_response_line(&oversized).is_err());
    }
    #[test]
    fn m7_secret_redaction() {
        use crate::hosts::*;
        use localdesk_transport::{KnownHostEntry, KnownHosts};
        let marker = "D1-secret-canary";
        let mut hosts = KnownHosts::empty_in_memory();
        let addr = "127.0.0.1:9".parse().unwrap();
        hosts
            .upsert(
                addr,
                KnownHostEntry {
                    token: marker.into(),
                    alias: None,
                    fingerprint: "ab".repeat(32),
                },
            )
            .unwrap();
        let secret = SecretToken::new(marker.into()).unwrap();
        let mut text = format!(
            "{secret:?} {:?} {}", list_hosts(&hosts), format_hosts_table(&hosts)
        );
        let pairing = PairingInfoSnapshot {
            addr,
            pairing_token: secret,
            fingerprint: "ab".repeat(32),
            lan_ips: vec![],
        };
        text.push_str(&format!("{pairing:?}"));
        let response = ControlResponse::Ok(ControlPayload::Pairing(pairing));
        text.push_str(
            &format!("{response:?} {:?}", ControlResponse::error(marker, marker)),
        );
        assert!(!text.contains(marker), "secret leaked via Debug or table");
        assert!(
            matches!(decode_response_line(&encode_response_line(&response).unwrap())
            .unwrap(), ControlResponse::Ok(ControlPayload::Pairing(p)) if p.pairing_token
            .as_str() == marker)
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ViewerControlRequest {
    Focus,
    Close,
    GetState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewerControlState {
    pub pid: u32,
    pub target: SocketAddr,
    pub connected: bool,
    pub fullscreen: bool,
    pub osd: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ViewerControlPayload {
    Focused,
    Closing,
    State(ViewerControlState),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ViewerControlResponse {
    Ok(ViewerControlPayload),
    Err { code: String, message: String },
}

pub fn encode_viewer_request_line(req: &ViewerControlRequest) -> Result<Vec<u8>, BadRequest> {
    encode(req)
}
pub fn encode_viewer_response_line(
    response: &ViewerControlResponse,
) -> Result<Vec<u8>, BadRequest> {
    encode(response)
}

pub fn decode_viewer_request_line(line: &[u8]) -> Result<ViewerControlRequest, BadRequest> {
    let body = check(line)?;
    // Internally tagged unit variants can otherwise silently accept extra data.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct OpOnly {
        #[serde(rename = "op")]
        _op: String,
    }
    serde_json::from_slice::<OpOnly>(body).map_err(|_| BadRequest)?;
    serde_json::from_slice(body).map_err(|_| BadRequest)
}

pub fn decode_viewer_response_line(line: &[u8]) -> Result<ViewerControlResponse, BadRequest> {
    let body = check(line)?;
    // Struct deserializers also accept positional arrays, including nested state.
    let value: serde_json::Value = serde_json::from_slice(body).map_err(|_| BadRequest)?;
    if !value.is_object()
        || value.get("err").is_some_and(|v| !v.is_object())
        || value.pointer("/ok/state").is_some_and(|v| !v.is_object())
    {
        return Err(BadRequest);
    }
    serde_json::from_slice(body).map_err(|_| BadRequest)
}

#[cfg(test)]
#[test]
fn ce_object_only() {
    for line in ["{\"ok\":{\"shutdown\":[true]}}\n", "{\"err\":[\"a\",\"b\"]}\n", "[]\n"] {
        assert!(decode_response_line(line.as_bytes()).is_err());
        assert!(decode_viewer_response_line(line.as_bytes()).is_err());
    }
}

#[cfg(test)]
#[test]
fn pbt_object_lines() {
    crate::pbt::check(|c| {
        let text = c.text();
        let req = ControlRequest::SwitchMonitor {
            index: c.at(0) as u32,
        };
        assert_eq!(
            decode_request_line(&encode_request_line(&req).unwrap()).unwrap(),
            req
        );
        let resp = ControlResponse::error("test", &text);
        let line = encode_response_line(&resp).unwrap();
        assert_eq!(
            encode_response_line(&decode_response_line(&line).unwrap()).unwrap(),
            line
        );
        let viewer = ViewerControlRequest::GetState;
        assert_eq!(
            decode_viewer_request_line(&encode_viewer_request_line(&viewer).unwrap()).unwrap(),
            viewer
        );
        let v = ViewerControlResponse::Err {
            code: "e".into(),
            message: text.clone(),
        };
        assert_eq!(
            decode_viewer_response_line(&encode_viewer_response_line(&v).unwrap()).unwrap(),
            v
        );
        let frame = |value: serde_json::Value| format!("{value}\n").into_bytes();
        assert!(
            decode_request_line(&frame(serde_json::json!({"op":"shutdown","extra":text}))).is_err()
        );
        assert!(
            decode_viewer_request_line(&frame(serde_json::json!({"op":"close","extra":text})))
                .is_err()
        );
        if let Some(n) = c.0.first() {
            let bad = frame(serde_json::json!({"err":[n.to_string(),text]}));
            assert!(decode_response_line(&bad).is_err(), "{bad:?}");
            assert!(decode_viewer_response_line(&bad).is_err());
        }
    });
}
