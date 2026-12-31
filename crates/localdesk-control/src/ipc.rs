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
    Ok(format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{user_sid})S:(ML;;NW;;;ME)"))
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

// Win32 ACCESS_ALLOWED_ACE_TYPE, also needed by the cross-platform policy tests.
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

pub fn evaluate_windows_server_policy(
    client_session: u32,
    server_session: u32,
    expected_user_sid: &str,
    owner_sid: &str,
    dacl_aces: &[(u8, String)],
) -> Result<(), &'static str> {
    if server_session != client_session {
        return Err("foreign session");
    }
    let trusted = [expected_user_sid, "S-1-5-18", "S-1-5-32-544"];
    if !trusted.contains(&owner_sid) {
        return Err("untrusted pipe owner");
    }
    if dacl_aces.is_empty() {
        return Err("missing pipe permissions");
    }
    for (kind, sid) in dacl_aces {
        if *kind != ACCESS_ALLOWED_ACE_TYPE || !trusted.contains(&sid.as_str()) {
            return Err("untrusted pipe ACE");
        }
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

#[cfg(any(windows, test))]
async fn wait_for_pipe_reader(stream: &mut (impl tokio::io::AsyncRead + Unpin)) {
    use tokio::io::AsyncReadExt;
    // A single-shot client closes its handle after reading the reply line.
    // A silent client must not keep the session owner waiting indefinitely.
    let mut drain = [0u8; 1];
    let _ = timeout(Duration::from_millis(250), stream.read(&mut drain)).await;
}

pub struct Connection(platform::ServerStream);
impl Connection {
    pub async fn respond(mut self, response: ControlResponse) -> Result<(), IpcError> {
        let bytes = encode_response_line(&response)
            .or_else(|_| encode_response_line(
                &ControlResponse::error(ERR_BAD_REQUEST, "oversized response"),
            ))?;
        timeout(LIMIT, self.0.write_all(&bytes)).await??;
        platform::finish_reply(&mut self.0).await
    }
}

mod peer {
    use super::*;

    pub(super) enum PeerAuth {
        Authorized(AuthorizedStream),
        Unauthorized(RejectedStream),
    }
    pub(super) struct AuthorizedStream(pub(super) platform::ServerStream);
    pub(super) struct RejectedStream(platform::ServerStream);

    pub(super) fn classify(stream: platform::ServerStream, authorized: bool) -> PeerAuth {
        if authorized {
            PeerAuth::Authorized(AuthorizedStream(stream))
        } else {
            tracing::warn!("rejected unauthorized local IPC peer");
            PeerAuth::Unauthorized(RejectedStream(stream))
        }
    }
    impl RejectedStream {
        pub(super) async fn reject(self) -> Result<(), IpcError> {
            Connection(self.0)
                .respond(ControlResponse::error(ERR_UNAUTHORIZED, "unauthorized"))
                .await
        }
        pub(super) async fn reject_viewer(self) -> Result<(), IpcError> {
            ViewerConnection(self.0).respond(ViewerControlResponse::Err {
                code: ERR_UNAUTHORIZED.into(),
                message: "request rejected".into(),
            }).await
        }
    }
}
use peer::{AuthorizedStream, PeerAuth};

impl HostControlListener {
    pub fn bind_current(endpoint: ControlEndpoint) -> Result<Self, IpcError> {
        platform::bind_current(endpoint)
    }
    pub async fn accept_request(
        &mut self,
    ) -> Result<Option<(Connection, ControlRequest)>, IpcError> {
        let mut stream = match self.accept_peer().await? {
            PeerAuth::Authorized(AuthorizedStream(stream)) => stream,
            PeerAuth::Unauthorized(rejected) => {
                rejected.reject().await?;
                return Ok(None);
            }
        };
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
    #[tokio::test]
    async fn pipe_reply_waits_for_close_but_bounds_silent_clients() {
        let (mut server, client) = tokio::io::duplex(1);
        let wait = wait_for_pipe_reader(&mut server);
        tokio::pin!(wait);
        assert!(timeout(Duration::from_millis(10), &mut wait).await.is_err(),
            "reply returned while client still reading");
        drop(client);
        timeout(Duration::from_secs(1), wait).await.unwrap();

        let (mut server, _silent) = tokio::io::duplex(1);
        timeout(Duration::from_secs(1), wait_for_pipe_reader(&mut server))
            .await.expect("silent reader blocked the server");
    }

    #[test]
    fn m6_windows_policy() {
        let sid = "S-1-5-21-123";
        for bad in ["S-1-5;SY", "S-1-5)", "S-1--1", "", "S-1-1\0"] {
            assert!(build_host_pipe_sddl(bad).is_err());
        }
        for il in [0, 0x1000] {
            assert!(evaluate_windows_client_policy(1, 1, sid, sid, il).is_err());
        }
        for il in [0x2000, 0x3000] {
            assert!(evaluate_windows_client_policy(1, 1, sid, sid, il).is_ok());
        }
        assert!(evaluate_windows_client_policy(1, 2, sid, sid, 0x3000).is_err());
        assert!(evaluate_windows_client_policy(1, 1, sid, "S-1-5-18", 0x3000).is_err());
    }

    #[test]
    fn m6b_protected_dacl_sddl() {
        let sid = "S-1-5-21-123";
        assert_eq!(
            build_host_pipe_sddl(sid).unwrap(),
            "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;S-1-5-21-123)S:(ML;;NW;;;ME)"
        );
    }

    #[test]
    fn m6b_server_owner_session_and_every_ace() {
        let user = "S-1-5-21-123";
        let trusted = [user, "S-1-5-18", "S-1-5-32-544"];
        let aces = trusted.map(|sid| (0, sid.to_owned()));
        for owner in trusted {
            assert!(evaluate_windows_server_policy(1, 1, user, owner, &aces).is_ok());
        }
        assert!(evaluate_windows_server_policy(1, 2, user, user, &aces).is_err());
        assert!(evaluate_windows_server_policy(1, 1, user, "S-1-5-21-124", &aces).is_err());
        for (kind, sid) in [
            (0, "S-1-1-0"), (0, "S-1-5-11"), (0, "S-1-5-21-124"),
            (1, user), (0xff, "S-1-5-18"),
        ] {
            let mut mixed = aces.clone();
            mixed[1] = (kind, sid.to_owned());
            assert!(
                evaluate_windows_server_policy(1, 1, user, user, &mixed).is_err(),
                "permitted ACE type {kind} for {sid} between two trusted entries"
            );
        }
    }

    #[test]
    fn m6b_empty_dacl_is_not_trusted() {
        let sid = "S-1-5-21-123";
        assert!(evaluate_windows_server_policy(1, 1, sid, sid, &[]).is_err());
    }
}

const ACTIVATED: &[u8] = b"{\"ok\":true}\n";

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Activation {
    op: Activate,
    #[serde(skip_serializing_if = "Option::is_none")]
    activation_token: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
enum Activate {
    #[serde(rename = "activate")]
    Activate,
}

impl Activation {
    fn validate(&self) -> Result<(), IpcError> {
        if self.activation_token.as_ref().is_some_and(|t| {
            t.len() > 512 || t.chars().any(char::is_control)
        }) {
            return Err(IpcError::BadRequest);
        }
        Ok(())
    }

    fn parse(line: &[u8]) -> Result<Self, IpcError> {
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        let request: Self = serde_json::from_slice(object_body(body)?).map_err(|_| IpcError::BadRequest)?;
        request.validate()?;
        Ok(request)
    }
}

/// Separate protocol, sharing the Host listener's exclusive bind and peer authentication.
pub struct DesktopActivationListener(HostControlListener);

impl DesktopActivationListener {
    pub fn bind(endpoint: ControlEndpoint) -> Result<Self, IpcError> {
        HostControlListener::bind_current(endpoint).map(Self)
    }

    pub async fn accept(&mut self) -> Result<Option<String>, IpcError> {
        let mut stream = match self.0.accept_peer().await? {
            PeerAuth::Authorized(AuthorizedStream(stream)) => stream,
            PeerAuth::Unauthorized(rejected) => {
                rejected.reject().await?;
                return Err(IpcError::Unauthorized);
            }
        };
        let line = timeout(LIMIT, read_bounded_line(BufReader::new(&mut stream))).await??;
        let activation = Activation::parse(&line)?;
        timeout(LIMIT, stream.write_all(ACTIVATED)).await??;
        platform::finish_reply(&mut stream).await?;
        Ok(activation.activation_token)
    }
}

pub async fn send_desktop_activate(
    endpoint: &ControlEndpoint,
    activation_token: Option<String>,
    deadline: Duration,
) -> Result<(), IpcError> {
    let request = Activation { op: Activate::Activate, activation_token };
    request.validate()?;
    let mut bytes = serde_json::to_vec(&request).map_err(|_| IpcError::BadRequest)?;
    bytes.push(b'\n');
    timeout(deadline, async {
        let mut stream = platform::connect(endpoint).await?;
        let sent = stream.write_all(&bytes).await;
        let line = read_bounded_line(BufReader::new(stream)).await?;
        if line == ACTIVATED {
            sent?;
            return Ok(());
        }
        if matches!(decode_response_line(&line)?, ControlResponse::Err {code, ..} if code == ERR_UNAUTHORIZED) {
            return Err(IpcError::Unauthorized);
        }
        Err(IpcError::BadRequest)
    }).await?
}

#[cfg(test)]
mod activation_tests {
    use super::*;

    #[test]
    fn strict_activation() {
        for bad in [r#"["activate",null]"#,r#"{"op":"shutdown"}"#, r#"{"op":"activate","extra":1}"#,
            r#"{"op":"activate","activation_token":"x\n"}"#, r#"{"op":"activate","op":"activate"}"#] {
            assert!(Activation::parse(bad.as_bytes()).is_err());
        }
        for (size, valid) in [(512,true),(513,false)] {
            let bytes = format!(r#"{{"op":"activate","activation_token":"{}"}}"#, "a".repeat(size));
            assert_eq!(Activation::parse(bytes.as_bytes()).is_ok(),valid);
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn desktop_single_instance() -> anyhow::Result<()> {
        let path = std::env::temp_dir().join(format!("d2-{}.sock",std::process::id()));
        let endpoint = ControlEndpoint::custom(path.to_string_lossy());
        let mut first = DesktopActivationListener::bind(endpoint.clone())?;
        assert!(matches!(DesktopActivationListener::bind(endpoint.clone()),Err(IpcError::AlreadyRunning)));
        let mut wrong = tokio::net::UnixStream::connect(&path).await?;
        wrong.write_all(b"{\"op\":\"shutdown\"}\n").await?;
        assert!(matches!(first.accept().await,Err(IpcError::BadRequest)));
        for token in [Some("activation".to_owned()),None] {
            let (rx,tx) = tokio::join!(first.accept(), send_desktop_activate(&endpoint, token.clone(), LIMIT));
            tx?;
            assert_eq!(rx?,token);
        }
        drop(first);
        assert!(!path.exists());
        use std::os::unix::fs::MetadataExt;
        let wrong_uid = std::fs::metadata(path.with_extension("sock.lock"))?.uid().wrapping_add(1);
        let mut other = DesktopActivationListener(HostControlListener::bind(endpoint.clone(),wrong_uid)?);
        let (rx,tx) = tokio::join!(other.accept(), send_desktop_activate(&endpoint,None,LIMIT));
        assert!(matches!(rx,Err(IpcError::Unauthorized)));
        assert!(matches!(tx,Err(IpcError::Unauthorized)));
        drop(other);
        std::fs::remove_file(path.with_extension("sock.lock"))?;
        Ok(())
    }
}

impl ControlEndpoint {
    pub fn viewer_endpoint(tag: &str) -> Result<Self, IpcError> {
        if !(1..=64).contains(&tag.len())
            || !tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(IpcError::BadRequest);
        }
        #[cfg(target_os = "linux")]
        {
            platform::endpoint(&format!("viewer-{tag}"))
        }
        #[cfg(windows)]
        {
            Ok(Self(format!(
                "{}-{tag}",
                platform::endpoint("viewer")?.as_str()
            )))
        }
    }
}
pub struct ViewerControlClient;
impl ViewerControlClient {
    pub async fn call(
        endpoint: &ControlEndpoint,
        req: ViewerControlRequest,
        deadline: Duration,
    ) -> Result<ViewerControlResponse, IpcError> {
        use ViewerControlPayload as P;
        use ViewerControlRequest as R;
        timeout(deadline.min(LIMIT), async {
            let mut stream = platform::connect(endpoint).await?;
            let sent = stream.write_all(&encode_viewer_request_line(&req)?).await;
            let line = read_bounded_line(BufReader::new(stream)).await;
            if line.is_err() {
                sent?;
            }
            let response = decode_viewer_response_line(&line?)?;
            if let ViewerControlResponse::Ok(payload) = &response {
                if !matches!(
                    (req, payload),
                    (R::Focus, P::Focused) | (R::Close, P::Closing) | (R::GetState, P::State(_))
                ) {
                    return Err(IpcError::BadRequest);
                }
            }
            Ok(response)
        })
        .await?
    }
}
pub struct ViewerConnection(platform::ServerStream);
impl ViewerConnection {
    pub async fn respond(mut self, response: ViewerControlResponse) -> Result<(), IpcError> {
        let line = encode_viewer_response_line(&response)?;
        timeout(LIMIT, self.0.write_all(&line)).await??;
        platform::finish_reply(&mut self.0).await
    }
}
pub struct ViewerControlListener(HostControlListener);
impl ViewerControlListener {
    pub fn bind_current(endpoint: ControlEndpoint) -> Result<Self, IpcError> {
        #[cfg(target_os = "linux")]
        {
            HostControlListener::bind_viewer(endpoint).map(Self)
        }
        #[cfg(windows)]
        {
            HostControlListener::bind_current(endpoint).map(Self)
        }
    }
    pub async fn accept_request(
        &mut self,
    ) -> Result<Option<(ViewerConnection, ViewerControlRequest)>, IpcError> {
        let mut stream = match self.0.accept_peer().await? {
            PeerAuth::Authorized(AuthorizedStream(stream)) => stream,
            PeerAuth::Unauthorized(rejected) => {
                rejected.reject_viewer().await?;
                return Ok(None);
            }
        };
        if let Ok(Ok(line)) = timeout(LIMIT, read_bounded_line(BufReader::new(&mut stream))).await {
            if let Ok(req) = decode_viewer_request_line(&line) {
                return Ok(Some((ViewerConnection(stream), req)));
            }
        }
        let code = ERR_BAD_REQUEST;
        ViewerConnection(stream)
            .respond(ViewerControlResponse::Err {
                code: code.into(),
                message: "request rejected".into(),
            })
            .await?;
        Ok(None)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod viewer_tests {
    use super::*;
    #[test]
    fn reject_bad_tags_and_payloads() {
        for tag in [
            "",
            "../escape",
            "a.b",
            "x/y",
            "a b",
            "测试",
            &"x".repeat(65),
        ] {
            assert!(ControlEndpoint::viewer_endpoint(tag).is_err());
        }
        assert!(ControlEndpoint::viewer_endpoint(&"x".repeat(64)).is_ok());
        for line in [
            "[\"close\"]\n",
            "{\"op\":\"close\",\"x\":0}\n",
            "{\"op\":\"close\",\"op\":\"focus\"}\n",
        ] {
            assert!(decode_viewer_request_line(line.as_bytes()).is_err());
        }
        assert!(decode_viewer_response_line(
            b"{\"ok\":{\"state\":[1,\"127.0.0.1:1\",true,true,true]}}\n"
        )
        .is_err());
    }
    #[tokio::test]
    async fn viewer_rejects_arrays_oversize_unauthorized_and_mismatch() -> anyhow::Result<()> {
        let ep = ControlEndpoint::viewer_endpoint(&format!("negative-{}", std::process::id()))?;
        let mut listener = ViewerControlListener::bind_current(ep.clone())?;
        for (body, code) in [
            (b"[\"focus\"]\n".to_vec(), ERR_BAD_REQUEST),
            (
                format!("{{\"op\":\"focus\"}}{}\n", " ".repeat(4096)).into_bytes(),
                ERR_BAD_REQUEST,
            ),
            (vec![], ERR_UNAUTHORIZED),
        ] {
            if code == ERR_UNAUTHORIZED {
                drop(listener);
                listener = ViewerControlListener(HostControlListener::bind(ep.clone(), u32::MAX)?);
            }
            let mut stream = platform::connect(&ep).await?;
            stream.write_all(&body).await?;
            assert!(timeout(Duration::from_secs(1), listener.accept_request())
                .await??
                .is_none());
            let reply =
                decode_viewer_response_line(&read_bounded_line(BufReader::new(stream)).await?)?;
            assert!(matches!(reply,ViewerControlResponse::Err{code:c,..} if c==code));
        }
        drop(listener);
        let mut listener = ViewerControlListener::bind_current(ep.clone())?;
        let server = async {
            let (conn, _) = listener.accept_request().await.unwrap().unwrap();
            conn.respond(ViewerControlResponse::Ok(ViewerControlPayload::Closing))
                .await
                .unwrap();
        };
        let (_, reply) = tokio::join!(
            server,
            ViewerControlClient::call(&ep, ViewerControlRequest::Focus, LIMIT)
        );
        assert!(matches!(reply, Err(IpcError::BadRequest)));
        drop(listener);
        assert!(!std::path::Path::new(ep.as_str()).exists());
        assert!(!std::path::Path::new(&format!("{}.lock", ep.as_str())).exists());
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn pbt_activation_pipe() {
    crate::pbt::check(|c| {
        let n = c.at(0) as u32;
        let token = "a".repeat(n as usize % 600);
        let data = serde_json::json!({"op":"activate","activation_token":token});
        assert_eq!(
            Activation::parse(data.to_string().as_bytes()).is_ok(),
            token.len() <= 512
        );
        for bad in [
            serde_json::json!(["activate", token]),
            serde_json::json!({"op":"activate","bad":n}),
        ] {
            assert!(Activation::parse(bad.to_string().as_bytes()).is_err());
        }
        let sid = format!("S-1-5-21-{n}");
        assert!(build_host_pipe_sddl(&sid).unwrap().contains(&sid));
        assert!(build_host_pipe_sddl(&format!("{sid})")).is_err());
        let level = c.at(1) as u32;
        assert_eq!(
            evaluate_windows_client_policy(n, n, &sid, &sid, level).is_ok(),
            level >= 0x2000
        );
        assert!(evaluate_windows_client_policy(n, !n, &sid, &sid, 0x3000).is_err());
        let mut aces = vec![(0, sid.clone())];
        assert!(evaluate_windows_server_policy(n, n, &sid, &sid, &aces).is_ok());
        aces.push((0, format!("S-1-5-21-{}", !n)));
        assert!(evaluate_windows_server_policy(n, n, &sid, &sid, &aces).is_err());
    });
}
