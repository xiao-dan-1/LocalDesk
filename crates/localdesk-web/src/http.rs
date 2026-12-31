use crate::{
    bridge,
    cli::{random_hex, GatewayArgs, Policy, WebAuthPolicy},
    tls::TransportStream,
    ws,
};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use localdesk_session::UnlockOptions;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf},
    net::{TcpListener, TcpStream},
    sync::{oneshot, Mutex, OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
    time::timeout,
};

type Stream = BufReader<TransportStream>;
pub(crate) type Reader = ws::Messages<ReadHalf<Stream>>;
pub(crate) type Writer = WriteHalf<Stream>;
const LIMIT: u64 = 16 * 1024;
const DEADLINE: Duration = Duration::from_secs(5);
const COOKIE: &str = "localdesk_web_session";
const TTL: Duration = Duration::from_secs(12 * 3600);
const WINDOW: Duration = Duration::from_secs(60);
type Hash = [u8; 32];

fn digest(value: &str) -> Hash {
    Sha256::digest(value.as_bytes()).into()
}

use localdesk_transport::constant_time_eq;

#[derive(Default)]
struct Sessions {
    failures: VecDeque<Instant>,
    active: VecDeque<(Instant, Hash)>,
}

impl Sessions {
    fn limited(&mut self, now: Instant) -> bool {
        self.failures.retain(|t| now.duration_since(*t) < WINDOW);
        self.failures.len() >= 5
    }

    fn issue(&mut self, now: Instant) -> Result<String> {
        let value = random_hex::<32>()?;
        if self.active.len() >= 16 {
            self.active.pop_front();
        }
        self.active.push_back((now, digest(&value)));
        Ok(value)
    }

    fn contains(&mut self, cookie: &Hash, now: Instant) -> bool {
        self.active.retain(|(t, _)| now.duration_since(*t) < TTL);
        let mut valid = false;
        for (_, hash) in &self.active {
            valid |= constant_time_eq(hash, cookie);
        }
        valid
    }

    fn revoke(&mut self, cookie: &Hash) {
        self.active.retain(|(_, hash)| !constant_time_eq(hash, cookie));
    }
}

struct Tab {
    cookie: Hash,
    replace: oneshot::Sender<()>,
    done: JoinHandle<()>,
}

impl Tab {
    async fn stop(mut self) {
        let _ = self.replace.send(());
        if timeout(DEADLINE, &mut self.done).await.is_err() {
            self.done.abort();
            let _ = self.done.await;
        }
    }
}

struct Site {
    scheme: &'static str,
    url: String,
    authorities: Vec<String>,
    csp: String,
}

impl Site {
    fn new(hosts: &[String], primary: &str, port: u16, tls: bool) -> Self {
        let (scheme, ws, default) = if tls {
            ("https", "wss", 443)
        } else {
            ("http", "ws", 80)
        };
        let host = |h: &str| {
            if h.contains(':') {
                format!("[{h}]")
            } else {
                h.to_owned()
            }
        };
        let mut authorities = Vec::new();
        for h in hosts {
            authorities.push(format!("{}:{port}", host(h)));
            if port == default {
                authorities.push(host(h));
            }
        }
        let suffix = if port == default {
            String::new()
        } else {
            format!(":{port}")
        };
        let url = format!("{scheme}://{}{suffix}/", host(primary));
        let sources = authorities
            .iter()
            .map(|h| format!("{ws}://{h}"))
            .collect::<Vec<_>>()
            .join(" ");
        let csp = format!("default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data: blob:; connect-src 'self' {sources};");
        Self {
            scheme,
            url,
            authorities,
            csp,
        }
    }

    fn allows(&self, host: &str) -> bool {
        self.authorities.iter().any(|h| h.eq_ignore_ascii_case(host))
    }

    fn origin(&self, request: &Request) -> bool {
        let Some((scheme, authority)) = request.header("origin").split_once("://") else {
            return false;
        };
        scheme == self.scheme && self.allows(authority)
    }
}

struct Server {
    site: Site,
    policy: Policy,
    args: GatewayArgs,
    options: UnlockOptions,
    sessions: Mutex<Sessions>,
    active: Mutex<Option<Tab>>,
}

pub struct GatewayServer {
    listener: TcpListener,
    shared: Arc<Server>,
}

impl GatewayServer {
    pub async fn bind(args: GatewayArgs) -> Result<Self> {
        // Resolve credentials and TLS before exposing even a temporary listener.
        let policy = args.resolve_policy(args.listen)?;
        let options = args.resolve_options()?;
        let listener = TcpListener::bind(args.listen).await.context("bind web gateway")?;
        let site = Site::new(
            &policy.hosts,
            &policy.primary,
            listener.local_addr()?.port(),
            policy.tls.is_some(),
        );
        let shared = Arc::new(Server {
            site,
            policy,
            args,
            options,
            sessions: Mutex::default(),
            active: Mutex::new(None),
        });
        Ok(Self { listener, shared })
    }

    pub fn url(&self) -> String {
        self.shared.site.url.clone()
    }

    pub fn fingerprint(&self) -> Option<&str> {
        self.shared
            .policy
            .tls
            .as_ref()
            .map(|tls| tls.fingerprint_sha256.as_str())
    }

    pub fn generated_token(&self) -> Option<&str> {
        match &self.shared.policy.auth {
            WebAuthPolicy::LanAccessCookie {
                access_token,
                auto_generated: true,
            } => Some(access_token),
            _ => None,
        }
    }

    pub async fn run(self) -> Result<()> {
        let slots = Arc::new(Semaphore::new(64));
        loop {
            let (stream, _) = self.listener.accept().await?;
            let Ok(permit) = slots.clone().try_acquire_owned() else {
                continue;
            };
            let server = self.shared.clone();
            tokio::spawn(async move {
                if server.serve(stream, permit).await.is_err() {
                    tracing::debug!("web connection closed");
                }
            });
        }
    }
}

impl Server {
    async fn serve(&self, stream: TcpStream, _permit: OwnedSemaphorePermit) -> Result<()> {
        stream.set_nodelay(true)?;
        let mut stream = BufReader::new(match &self.policy.tls {
            Some(tls) => {
                TransportStream::Tls(Box::new(timeout(DEADLINE, tls.acceptor.accept(stream)).await??))
            }
            None => TransportStream::Plain(stream),
        });
        let request = timeout(DEADLINE, read_request(&mut stream)).await??;
        let reply = self.route(&request, &mut stream).await?;
        if let Some(reply) = reply {
            return timeout(DEADLINE, reply.write(&mut stream, &self.site.csp)).await?;
        }
        let key = request.header("sec-websocket-key");
        let handshake = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",ws::websocket_accept(key));
        timeout(DEADLINE, async {
            stream.write_all(handshake.as_bytes()).await?;
            stream.flush().await
        }).await??;
        let (read, write) = tokio::io::split(stream);
        let mut active = self.active.lock().await;
        let cookie = request.cookie();
        if matches!(self.policy.auth, WebAuthPolicy::LanAccessCookie { .. })
            && !self.sessions.lock().await.contains(&cookie, Instant::now())
        {
            return Ok(());
        }
        if let Some(old) = active.take() {
            old.stop().await;
        }
        let (replace, signal) = oneshot::channel();
        let done = tokio::spawn(bridge::run(
            self.args.clone(),
            self.options.clone(),
            ws::Messages::new(read),
            write,
            signal,
        ));
        *active = Some(Tab { cookie, replace, done });
        Ok(())
    }

    // Only an authenticated RFC 6455 upgrade returns None.
    async fn route(&self, r: &Request, stream: &mut Stream) -> Result<Option<Response>> {
        let forbidden = || Some(Response::error(403, "Forbidden"));
        if !self.site.allows(r.header("host")) || r.headers.contains_key("transfer-encoding") {
            return Ok(forbidden());
        }
        let cookie = r.cookie();
        let (token, mode, authenticated) = match &self.policy.auth {
            WebAuthPolicy::LoopbackMetaToken(t) => (t.as_str(), "loopback", true),
            WebAuthPolicy::LanAccessCookie { .. } => {
                let valid = self.sessions.lock().await.contains(&cookie, Instant::now());
                ("", if valid { "cookie_ready" } else { "cookie_required" }, valid)
            }
        };
        let path = r.path.as_str();
        Ok(Some(match (r.method.as_str(), path) {
            ("GET", "/") => Response::ok("text/html; charset=utf-8", index_html(token, mode)),
            ("GET", "/auth/status") => {
                let policy = if mode == "loopback" {
                    "loopback"
                } else {
                    "lan_cookie"
                };
                Response::ok(
                    "application/json",
                    serde_json::json!({"mode":policy,"authenticated":authenticated}).to_string(),
                )
            }
            ("POST", "/auth" | "/logout") => {
                let WebAuthPolicy::LanAccessCookie { access_token, .. } = &self.policy.auth else {
                    return Ok(forbidden());
                };
                if !self.site.origin(r) {
                    return Ok(forbidden());
                }
                if path == "/logout" {
                    let mut active = self.active.lock().await;
                    self.sessions.lock().await.revoke(&cookie);
                    if let Some(tab) = active.take_if(|tab| constant_time_eq(&tab.cookie, &cookie)) {
                        tab.stop().await;
                    }
                    Response::ok("text/plain", "").with_header(format!(
                        "Set-Cookie: {COOKIE}=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Strict"
                    ))
                } else {
                    self.login(r, stream, access_token).await?
                }
            }
            ("GET", _) if path == "/ws" || path.starts_with("/ws?") => {
                let authorized = match &self.policy.auth {
                    WebAuthPolicy::LoopbackMetaToken(t) => path
                        .strip_prefix("/ws?token=")
                        .is_some_and(|s| constant_time_eq(&digest(s), &digest(t))),
                    WebAuthPolicy::LanAccessCookie { .. } => path == "/ws" && authenticated,
                };
                if authorized && self.site.origin(r) && r.upgrade() {
                    return Ok(None);
                }
                return Ok(forbidden());
            }
            ("GET", _) => match static_asset(path) {
                Some((mime, body)) => Response::ok(mime, body),
                None => Response::error(404, "Not Found"),
            },
            ("POST", _) => Response::error(404, "Not Found"),
            _ => Response::error(405, "Method Not Allowed"),
        }))
    }

    async fn login(&self, r: &Request, stream: &mut Stream, expected: &str) -> Result<Response> {
        let length = r.header("content-length");
        let forbidden = || Response::error(403, "Forbidden");
        let Ok(size @ 1..=1024) = length.parse::<usize>() else {
            return Ok(forbidden());
        };
        if !length.bytes().all(|b| b.is_ascii_digit())
            || !r.header("content-type").eq_ignore_ascii_case("application/json")
        {
            return Ok(forbidden());
        }
        let mut body = vec![0; size];
        timeout(DEADLINE, stream.read_exact(&mut body)).await??;
        let mut sessions = self.sessions.lock().await;
        let now = Instant::now();
        if sessions.limited(now) {
            return Ok(Response::error(429, "Too Many Requests").with_header("Retry-After: 60".into()));
        }
        if !valid_login(&body, expected)
        {
            sessions.failures.push_back(now);
            return Ok(forbidden());
        }
        let session = sessions.issue(now)?;
        Ok(Response::ok("text/plain", "").with_header(format!(
            "Set-Cookie: {COOKIE}={session}; Path=/; HttpOnly; Secure; SameSite=Strict"
        )))
    }
}

struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
}

impl Request {
    fn header(&self, key: &str) -> &str {
        self.headers.get(key).map_or("", String::as_str)
    }
    fn cookie(&self) -> Hash {
        let mut values = self
            .header("cookie")
            .split(';')
            .filter_map(|s| s.trim().split_once('='))
            .filter(|(name, _)| *name == COOKIE);
        match (values.next(), values.next()) {
            (Some((_, value)), None) => digest(value),
            _ => digest(""),
        }
    }
    fn upgrade(&self) -> bool {
        self.header("upgrade").eq_ignore_ascii_case("websocket")
            && self
                .header("connection")
                .split(',')
                .any(|s| s.trim().eq_ignore_ascii_case("upgrade"))
            && self.header("sec-websocket-version") == "13"
            && STANDARD
                .decode(self.header("sec-websocket-key"))
                .is_ok_and(|bytes| bytes.len() == 16)
            && matches!(self.header("content-length"), "" | "0")
    }
}

async fn read_request(stream: &mut Stream) -> Result<Request> {
    let mut limited = stream.take(LIMIT);
    let mut buf = Vec::new();
    while !buf.ends_with(b"\r\n\r\n") {
        if limited.read_until(b'\n', &mut buf).await? == 0 {
            bail!("incomplete request")
        }
    }
    let mut lines = std::str::from_utf8(&buf)?.split("\r\n");
    let (method, path) = lines
        .next()
        .and_then(|l| l.strip_suffix(" HTTP/1.1"))
        .and_then(|l| l.split_once(' '))
        .context("invalid request")?;
    let mut headers = HashMap::new();
    for line in lines.take_while(|s| !s.is_empty()) {
        let (name, value) = line.split_once(':').context("invalid header")?;
        let name = name.to_ascii_lowercase();
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || value.contains(['\r', '\n', '\0'])
            || headers
                .insert(name, value.trim_matches([' ', '\t']).to_owned())
                .is_some()
        {
            bail!("ambiguous request");
        }
    }
    Ok(Request {
        method: method.into(),
        path: path.into(),
        headers,
    })
}

struct Response {
    code: u16,
    mime: &'static str,
    body: String,
    extra: String,
}

impl Response {
    fn ok(mime: &'static str, body: impl Into<String>) -> Self {
        Self {
            code: 200,
            mime,
            body: body.into(),
            extra: String::new(),
        }
    }
    fn error(code: u16, body: &str) -> Self {
        Self {
            code,
            ..Self::ok("text/plain", body)
        }
    }
    fn with_header(mut self, header: String) -> Self {
        self.extra = header + "\r\n";
        self
    }

    async fn write(self, stream: &mut Stream, csp: &str) -> Result<()> {
        let reason = if self.code == 200 { "OK" } else { &self.body };
        let headers = format!(
            "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
            X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-store\r\n\
            Content-Security-Policy: {csp}\r\n{}Connection: close\r\n\r\n",
            self.code,
            self.mime,
            self.body.len(),
            self.extra
        );
        stream.write_all(headers.as_bytes()).await?;
        stream.write_all(self.body.as_bytes()).await?;
        stream.flush().await?;
        let _ = stream.shutdown().await;
        Ok(())
    }
}

fn index_html(token: &str, mode: &str) -> String {
    const INDEX: &str = include_str!("../assets/index.html");
    const fn has_marker(html: &[u8], marker: &[u8]) -> bool {
        let mut i = 0;
        while i + marker.len() <= html.len() {
            let mut j = 0;
            while j < marker.len() && html[i + j] == marker[j] {
                j += 1;
            }
            if j == marker.len() { return true; }
            i += 1;
        }
        false
    }
    const _: () = assert!(has_marker(INDEX.as_bytes(), b"__AUTH_MODE__"));
    INDEX.replace("__AUTH_MODE__", mode).replace("__WS_TOKEN__", token)
}

fn static_asset(path: &str) -> Option<(&'static str, &'static str)> {
    match path {
        "/assets/style.css" => Some(("text/css; charset=utf-8", include_str!("../assets/style.css"))),
        "/assets/protocol.js" => Some((
            "text/javascript; charset=utf-8",
            include_str!("../assets/protocol.js"),
        )),
        "/assets/decoder.js" => Some((
            "text/javascript; charset=utf-8",
            include_str!("../assets/decoder.js"),
        )),
        "/assets/input.js" => Some((
            "text/javascript; charset=utf-8",
            include_str!("../assets/input.js"),
        )),
        "/assets/cursor.js" => Some((
            "text/javascript; charset=utf-8",
            include_str!("../assets/cursor.js"),
        )),
        "/assets/app.js" => Some(("text/javascript; charset=utf-8", include_str!("../assets/app.js"))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_includes_only_specific_hosts_and_default_port_aliases() {
        for (tls, port, scheme) in [(true, 443, "https"), (false, 80, "http")] {
            let hosts = ["::1".to_owned(), "my.lan".to_owned()];
            let site = Site::new(&hosts, "::1", port, tls);
            assert_eq!(site.url, format!("{scheme}://[::1]/"));
            assert!(site.allows("[::1]") && site.allows("MY.lan"));
            assert!(site.allows(&format!("MY.lan:{port}")));
            assert!(!site.allows("*") && !site.allows("my.lan:0"));
            assert!(!Site::new(&hosts, "my.lan", 1234, tls).allows("my.lan"));
        }
    }

    #[test]
    fn sessions_expire_and_evict_oldest() -> Result<()> {
        let mut sessions = Sessions::default();
        let now = Instant::now();
        let a = digest(&sessions.issue(now)?);
        let b = digest(&sessions.issue(now)?);
        for _ in 0..14 {
            sessions.issue(now)?;
        }
        assert!(sessions.contains(&a, now));
        sessions.issue(now)?;
        assert!(!sessions.contains(&a, now));
        assert!(sessions.contains(&b, now));
        assert!(!sessions.contains(&b, now + TTL));
        Ok(())
    }

    #[test]
    fn failures_slide_independently() {
        let now = Instant::now();
        let mut sessions = Sessions::default();
        for i in 0..5 {
            sessions.failures.push_back(now + Duration::from_secs(i));
        }
        assert!(sessions.limited(now + WINDOW - Duration::from_secs(1)));
        assert!(!sessions.limited(now + WINDOW));
        assert_eq!(sessions.failures.len(), 4);
    }
}

fn valid_login(body: &[u8], expected: &str) -> bool {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Login {
        token: String,
    }
    body.trim_ascii_start().starts_with(b"{")
        && serde_json::from_slice::<Login>(body)
            .is_ok_and(|login| constant_time_eq(&digest(&login.token), &digest(expected)))
}

#[cfg(test)]
#[test]
fn ce_object_login() {
    assert!(!valid_login(br#"["test"]"#, "test"));
    assert!(valid_login(br#"{"token":"test"}"#, "test"));
}

#[cfg(test)]
#[test]
fn pbt_login_shape() {
    crate::pbt::check(|c| {
        let token = c.text();
        let make = |v: serde_json::Value| v.to_string().into_bytes();
        assert!(valid_login(
            &make(serde_json::json!({"token":token})),
            &token
        ));
        assert!(!valid_login(&make(serde_json::json!([token])), &token));
        assert!(!valid_login(
            &make(serde_json::json!({"token":token,"x":1})),
            &token
        ));
    });
}
