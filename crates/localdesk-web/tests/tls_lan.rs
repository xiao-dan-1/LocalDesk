// Exercise the actual CLI, PEM parser, TLS handshake and HTTP boundary together.
#![forbid(unsafe_code)]

use anyhow::{ensure, Context, Result};
use localdesk_transport::HostIdentity;
use rustls::{
    pki_types::{pem::PemObject, CertificateDer},
    ClientConfig, RootCertStore,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufRead, BufReader, Read},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::TlsConnector;

const PAIR: &str = "test-pairing-value";
const ACCESS: &str = "test-web-access";
const LAN: &[&str] = &["--listen", "0.0.0.0:0", "--allowed-host", "127.0.0.1"];
const TLS: &[&str] = &["--tls-self-signed"];
const WS:&str="Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n";

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Fixture {
    fn new() -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("test-web-tls-{}", rand::random::<u64>()));
        localdesk_transport::ensure_private_dir(&dir)?;
        Ok(Self(dir))
    }

    fn cmd(&self, args: &[&str]) -> Command {
        self.target("127.0.0.1:1", args)
    }

    fn target(&self, target: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_localdesk-web"));
        cmd.current_dir(&self.0)
            .args([target, "--tofu"])
            .args(args)
            .env("APPDATA", &self.0)
            .env("XDG_CONFIG_HOME", &self.0)
            .env("LOCALDESK_TOKEN", PAIR)
            .env("LOCALDESK_WEB_ACCESS_TOKEN", ACCESS)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn reject(&self, args: &[&str], access: &str, reason: &str) -> Result<()> {
        let mut child = self.cmd(args).env("LOCALDESK_WEB_ACCESS_TOKEN", access).spawn()?;
        for _ in 0..300 {
            if child.try_wait()?.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if child.try_wait()?.is_none() {
            child.kill()?;
            child.wait()?;
            anyhow::bail!("invalid configuration started");
        }
        let out = child.wait_with_output()?;
        assert!(!out.status.success() && out.stdout.is_empty());
        let err = String::from_utf8(out.stderr)?;
        assert!(err.contains(reason), "missing error {reason}");
        assert!(!err.contains(PAIR) && !err.contains(ACCESS) && !err.contains("BEGIN PRIVATE KEY"));
        Ok(())
    }

    fn web(&self) -> PathBuf {
        self.0.join("localdesk/web-tls")
    }

    #[cfg(unix)]
    fn openssl(&self, args: &str) -> Result<String> {
        let out = Command::new("openssl")
            .args(args.split_whitespace())
            .current_dir(&self.0)
            .env("LC_ALL", "C")
            .output()?;
        ensure!(out.status.success(), "openssl {args} failed");
        Ok(String::from_utf8(out.stdout)?)
    }
}

struct Gateway {
    child: Child,
    stdout: BufReader<std::process::ChildStdout>,
    addr: SocketAddr,
    fp: String,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Gateway {
    fn start(mut cmd: Command) -> Result<Self> {
        let mut child = cmd.spawn()?;
        let stdout = BufReader::new(child.stdout.take().context("stdout")?);
        let mut g = Self {
            child,
            stdout,
            addr: "127.0.0.1:0".parse()?,
            fp: String::new(),
        };
        let url = g.line("LOCALDESK_WEB_URL=https://")?;
        let port = url
            .trim_end_matches('/')
            .rsplit_once(':')
            .context("port")?
            .1
            .parse()?;
        g.addr.set_port(port);
        g.fp = g.line("LOCALDESK_WEB_TLS_FINGERPRINT=")?;
        assert_eq!(g.fp.len(), 64);
        Ok(g)
    }

    fn line(&mut self, prefix: &str) -> Result<String> {
        let mut line = String::new();
        self.stdout.read_line(&mut line)?;
        Ok(line
            .trim()
            .strip_prefix(prefix)
            .context("startup protocol")?
            .into())
    }

    fn check_logs(&mut self, session: &str) -> Result<()> {
        self.child.kill()?;
        self.child.wait()?;
        let mut logs = String::new();
        self.stdout.read_to_string(&mut logs)?;
        assert!(logs.is_empty());
        self.child
            .stderr
            .take()
            .context("stderr")?
            .read_to_string(&mut logs)?;
        for secret in [PAIR, ACCESS, session, "PRIVATE KEY", "localdesk_web_session"] {
            assert!(!logs.contains(secret));
        }
        Ok(())
    }

    async fn request(&self, client: &TlsConnector, req: &str, code: u16) -> Result<String> {
        Ok(self.exchange(client, req, code).await?.0)
    }

    async fn exchange(
        &self,
        client: &TlsConnector,
        req: &str,
        code: u16,
    ) -> Result<(String, tokio_rustls::client::TlsStream<TcpStream>)> {
        timeout(Duration::from_secs(5), async {
            let tcp = TcpStream::connect(self.addr).await?;
            let mut stream = client.connect(self.addr.ip().into(), tcp).await?;
            assert_eq!(stream.get_ref().1.alpn_protocol(), Some(b"http/1.1".as_slice()));
            let req = req.replace("HOST", &self.addr.to_string());
            stream.write_all(req.as_bytes()).await?;
            stream.flush().await?;
            let mut buf = Vec::new();
            while !buf.ends_with(b"\r\n\r\n") {
                buf.push(stream.read_u8().await?);
            }
            let mut reply = String::from_utf8(buf)?;
            assert!(!reply.to_lowercase().contains("strict-transport-security"));
            assert!(
                reply.starts_with(&format!("HTTP/1.1 {code} ")),
                "expected {code}, got {}",
                reply.lines().next().unwrap_or("")
            );
            if code != 101 {
                stream.read_to_string(&mut reply).await?;
            }
            assert!(!reply.contains(PAIR) && !reply.contains(ACCESS));
            Ok((reply, stream))
        })
        .await?
    }

    async fn auth(&self, client: &TlsConnector, token: &str, code: u16) -> Result<String> {
        let json = serde_json::json!({"token":token}).to_string();
        self.request(client,&format!("POST /auth HTTP/1.1\r\nHost: HOST\r\nOrigin: https://HOST\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{json}",json.len()),code).await
    }

    async fn upgrade(
        &self,
        client: &TlsConnector,
        path: &str,
        origin: &str,
        cookie: &str,
        code: u16,
    ) -> Result<()> {
        self.request(client,&format!("GET {path} HTTP/1.1\r\nHost: HOST\r\nOrigin: {origin}\r\nCookie: other=1; {cookie}\r\n{WS}\r\n"),code).await?;
        Ok(())
    }
}

fn client(root: &Path) -> Result<TlsConnector> {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(&fs::read(root)?)?)?;
    let mut config = ClientConfig::builder_with_provider(Arc::new(localdesk_transport::ring_crypto_provider()))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsConnector::from(Arc::new(config)))
}

fn session(reply: &str) -> Result<&str> {
    let header = reply
        .lines()
        .find_map(|line| line.strip_prefix("Set-Cookie: "))
        .context("no cookie")?;
    let cookie = header
        .strip_suffix("; Path=/; HttpOnly; Secure; SameSite=Strict")
        .context("cookie attributes")?;
    let value = cookie.strip_prefix("localdesk_web_session=").context("name")?;
    assert!(value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()));
    Ok(cookie)
}

#[test]
fn n2_reject_before_bind() -> Result<()> {
    let f = Fixture::new()?;
    for (args, reason) in [
        (vec!["--listen", "0.0.0.0:18443"], "loopback"),
        (vec!["--listen", "10.110.216.46:18443"], "loopback"),
        (
            vec!["--listen", "0.0.0.0:18443", "--tls-self-signed"],
            "--allowed-host",
        ),
        (vec!["--listen", "[::]:0", "--tls-self-signed"], "--allowed-host"),
        (vec!["--tls-cert", "cert"], "--tls-key"),
        (vec!["--tls-key", "key"], "--tls-cert"),
        (
            vec!["--tls-cert", "cert", "--tls-key", "key", "--tls-self-signed"],
            "--tls-self-signed",
        ),
        (vec!["--require-web-auth"], "require TLS"),
        (vec!["--allowed-host", "localhost"], "require TLS"),
        (vec!["--web-token", ACCESS], "unexpected argument"),
    ] {
        f.reject(&args, ACCESS, reason)?;
    }
    for bad in ["*.lan", "evil.com; x", "https://a", "0.0.0.0"] {
        f.reject(
            &["--tls-self-signed", "--allowed-host", bad],
            ACCESS,
            "expected a specific",
        )?;
    }
    for bad in ["", "1234", "abc defghi", "12345678\n"] {
        f.reject(&[LAN, TLS].concat(), bad, "ERR_WEB_ACCESS_TOKEN")?;
    }
    assert!(!f.web().exists());
    Ok(())
}

#[test]
fn n3_isolated_persistence() -> Result<()> {
    let f = Fixture::new()?;
    let host = f.0.join("localdesk");
    HostIdentity::load_or_generate(&host, None)?;
    let identities = || {
        ["host_cert.der", "host_key.der", "host_token"]
            .map(|name| Sha256::digest(fs::read(host.join(name)).unwrap()))
    };
    let initial = identities();
    let start = |name: &str| Gateway::start(f.cmd(&["--tls-self-signed", "--allowed-host", name]));
    let mut g = start("Demo.LAN")?;
    let fp = g.fp.clone();
    g.check_logs("unused-session")?;
    let dir = f.web();
    let cert = CertificateDer::from_pem_slice(&fs::read(dir.join("web_cert.pem"))?)?;
    assert_eq!(format!("{:x}", Sha256::digest(cert.as_ref())), fp);
    let metadata = dir.join("web_meta.json");
    let mut meta: Value = serde_json::from_slice(&fs::read(&metadata)?)?;
    assert_eq!(meta["version"], 1);
    assert_eq!(
        meta["sans"],
        serde_json::json!(["127.0.0.1", "::1", "demo.lan", "localhost"])
    );
    assert_eq!(meta["fingerprint_sha256"], fp);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for (name, mode) in [
            ("web_key.pem", 0o600),
            ("web_cert.pem", 0o644),
            ("web_meta.json", 0o644),
        ] {
            assert_eq!(fs::metadata(dir.join(name))?.permissions().mode() & 0o777, mode);
        }
        let dump = f.openssl("x509 -in localdesk/web-tls/web_cert.pem -noout -text")?;
        for item in [
            "prime256v1",
            "ecdsa-with-SHA256",
            "TLS Web Server Authentication",
            "CA:FALSE",
            "Digital Signature",
            "IP Address:127.0.0.1, IP Address:0:0:0:0:0:0:0:1, DNS:demo.lan, DNS:localhost",
        ] {
            assert!(dump.contains(item), "missing {item}");
        }
        let dates = f.openssl("x509 -in localdesk/web-tls/web_cert.pem -noout -dates")?;
        let epoch = |line: &str| -> Result<u64> {
            let date = line.split_once('=').context("date")?.1;
            Ok(String::from_utf8(
                Command::new("date")
                    .args(["-u", "-d", date, "+%s"])
                    .output()?
                    .stdout,
            )?
            .trim()
            .parse()?)
        };
        let mut lines = dates.lines();
        let from = epoch(lines.next().context("from")?)?;
        let to = epoch(lines.next().context("to")?)?;
        assert_eq!(to - from, 366 * 86400);
        assert_eq!(meta["not_after_unix"], to);
    }
    assert_eq!(start("demo.lan")?.fp, fp);
    let renewed = start("other.lan")?.fp.clone();
    assert_ne!(renewed, fp);
    meta = serde_json::from_slice(&fs::read(&metadata)?)?;
    meta["not_after_unix"] = serde_json::json!(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
            + 86400
    );
    fs::write(&metadata, serde_json::to_vec(&meta)?)?;
    let rotated = start("other.lan")?.fp.clone();
    assert_ne!(rotated, renewed);
    fs::write(dir.join("web_key.pem"), b"bad")?;
    assert_ne!(start("other.lan")?.fp, rotated);
    for (cert, key) in [
        ("localdesk/host_cert.der", "localdesk/web-tls/web_key.pem"),
        ("localdesk/web-tls/web_cert.pem", "localdesk/host_key.der"),
    ] {
        f.reject(
            &["--tls-cert", cert, "--tls-key", key],
            ACCESS,
            "ERR_HOST_IDENTITY",
        )?;
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(host.join("host_key.der"), f.0.join("alias.pem"))?;
        f.reject(
            &[
                "--tls-cert",
                "localdesk/web-tls/web_cert.pem",
                "--tls-key",
                "alias.pem",
            ],
            ACCESS,
            "ERR_HOST_IDENTITY",
        )?;
    }
    assert_eq!(identities(), initial);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn n4_real_ca_chain_and_keys() -> Result<()> {
    let f = Fixture::new()?;
    f.openssl("req -new -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout root.key -out root.pem -subj /CN=Root -addext basicConstraints=critical,CA:TRUE")?;
    f.openssl("req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout ca.key -out ca.csr -subj /CN=Intermediate")?;
    fs::write(
        f.0.join("ca.ext"),
        "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign",
    )?;
    f.openssl("x509 -req -in ca.csr -CA root.pem -CAkey root.key -set_serial 2 -extfile ca.ext -out ca.pem")?;
    fs::write(
        f.0.join("leaf.ext"),
        "basicConstraints=critical,CA:FALSE\nextendedKeyUsage=serverAuth\nsubjectAltName=IP:127.0.0.1",
    )?;
    let client = client(&f.0.join("root.pem"))?;
    let args = |cert, key| [LAN, &["--tls-cert", cert, "--tls-key", key]].concat();
    for kind in ["pkcs8", "sec1", "rsa"] {
        match kind {
            "pkcs8" => f.openssl("genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out leaf.key")?,
            "sec1" => f.openssl("ecparam -name prime256v1 -genkey -noout -out leaf.key")?,
            _ => f.openssl("genrsa -traditional -out leaf.key 2048")?,
        };
        f.openssl("req -new -key leaf.key -out leaf.csr -subj /CN=localhost")?;
        f.openssl(
            "x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -set_serial 3 -extfile leaf.ext -out leaf.pem",
        )?;
        fs::write(
            f.0.join("chain.pem"),
            [fs::read(f.0.join("leaf.pem"))?, fs::read(f.0.join("ca.pem"))?].concat(),
        )?;
        let g = Gateway::start(f.cmd(&args("chain.pem", "leaf.key")))?;
        let mut plain = TcpStream::connect(g.addr).await?;
        plain
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await?;
        let mut data = Vec::new();
        let _ = timeout(Duration::from_secs(5), plain.read_to_end(&mut data)).await?;
        assert!(!data.starts_with(b"HTTP/"));
        let reply = g.auth(&client, ACCESS, 200).await?;
        g.upgrade(&client, "/ws", "https://HOST", session(&reply)?, 101)
            .await?;
        println!("verified root -> intermediate -> leaf, {kind}, HTTPS + WSS");
    }
    fs::write(f.0.join("empty"), "")?;
    fs::write(
        f.0.join("bad"),
        "-----BEGIN CERTIFICATE-----\n%%%\n-----END CERTIFICATE-----",
    )?;
    for (cert, key) in [
        ("chain.pem", "ca.key"),
        ("empty", "leaf.key"),
        ("bad", "leaf.key"),
        ("chain.pem", "bad"),
        ("missing", "leaf.key"),
        ("chain.pem", "missing"),
        ("chain.pem", "empty"),
    ] {
        f.reject(&args(cert, key), ACCESS, "Error:")?;
    }
    Ok(())
}

#[tokio::test]
async fn n5_cookie_boundary() -> Result<()> {
    let f = Fixture::new()?;
    let mut g = Gateway::start(f.cmd(&[LAN, TLS].concat()))?;
    let c = client(&f.web().join("web_cert.pem"))?;
    let page = g.request(&c, "GET / HTTP/1.1\r\nHost: HOST\r\n\r\n", 200).await?;
    for expected in [
        "localdesk-ws-token\" content=\"\"",
        "localdesk-auth-mode\" content=\"cookie_required\"",
        "no-store",
        "no-referrer",
        "nosniff",
        &format!("connect-src 'self' wss://{};", g.addr),
    ] {
        assert!(page.contains(expected), "missing {expected}");
    }
    g.request(&c, "GET / HTTP/1.1\r\nHost: evil\r\n\r\n", 403).await?;
    g.request(&c, "PUT / HTTP/1.1\r\nHost: HOST\r\n\r\n", 405).await?;
    let status = g
        .request(&c, "GET /auth/status HTTP/1.1\r\nHost: HOST\r\n\r\n", 200)
        .await?;
    assert!(status.contains("\"authenticated\":false") && status.contains("\"mode\":\"lan_cookie\""));
    let query = format!("/ws?token={ACCESS}");
    for path in ["/ws", &query] {
        g.upgrade(&c, path, "https://HOST", "", 403).await?;
    }
    let body = serde_json::json!({"token":ACCESS}).to_string();
    let post=format!("POST /auth HTTP/1.1\r\nHost: HOST\r\nOrigin: https://HOST\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",body.len());
    for bad in [
        post.replace("https://HOST", "http://HOST"),
        post.replace("https://HOST", "https://evil"),
        post.replace("application/json", "text/plain"),
        post.replace(
            "Content-Length: ",
            "Transfer-Encoding: chunked\r\nContent-Length: ",
        ),
        post.replace("Content-Length: ", "Content-Length: 1025"),
    ] {
        g.request(&c, &bad, 403).await?;
    }
    let reply = g.auth(&c, ACCESS, 200).await?;
    let cookie = session(&reply)?;
    for (path, expected) in [("/", "cookie_ready"), ("/auth/status", "\"authenticated\":true")] {
        let response = g
            .request(
                &c,
                &format!("GET {path} HTTP/1.1\r\nHost: HOST\r\nCookie: {cookie}\r\n\r\n"),
                200,
            )
            .await?;
        assert!(response.contains(expected) && !response.contains(cookie));
    }
    g.upgrade(&c, "/ws", "https://evil", cookie, 403).await?;
    g.upgrade(&c, &query, "https://HOST", cookie, 403).await?;
    g.upgrade(&c, "/ws", "https://HOST", cookie, 101).await?;
    let logout =
        format!("POST /logout HTTP/1.1\r\nHost: HOST\r\nOrigin: https://HOST\r\nCookie: {cookie}\r\n\r\n");
    g.request(&c, &logout.replace("https://HOST", "https://evil"), 403)
        .await?;
    let expired = g.request(&c, &logout, 200).await?;
    assert!(expired.contains(
        "Set-Cookie: localdesk_web_session=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Strict"
    ));
    g.upgrade(&c, "/ws", "https://HOST", cookie, 403).await?;
    for _ in 0..5 {
        g.auth(&c, "incorrect", 403).await?;
    }
    assert!(g.auth(&c, "incorrect", 429).await?.contains("Retry-After: 60"));
    g.auth(&c, ACCESS, 429).await?;
    g.check_logs(cookie.split_once('=').context("cookie")?.1)?;
    Ok(())
}

#[tokio::test]
async fn n5_token_sources() -> Result<()> {
    let f = Fixture::new()?;
    let mut cmd = f.cmd(&[LAN, TLS].concat());
    cmd.env_remove("LOCALDESK_WEB_ACCESS_TOKEN");
    let mut g = Gateway::start(cmd)?;
    let token = g.line("LOCALDESK_WEB_ACCESS_TOKEN=")?;
    assert!(
        token.len() == 32
            && token
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );
    let c = client(&f.web().join("web_cert.pem"))?;
    g.auth(&c, &token, 200).await?;
    g.check_logs(&token)?;
    #[cfg(unix)]
    {
        let path = f.0.join("fd");
        fs::write(&path, "test-fd-access\n")?;
        let mut cmd = f.cmd(&[LAN, TLS, &["--web-token-fd", "0"]].concat());
        cmd.stdin(fs::File::open(&path)?);
        let mut g = Gateway::start(cmd)?;
        g.auth(&c, ACCESS, 403).await?;
        g.auth(&c, "test-fd-access", 200).await?;
        g.check_logs("test-fd-access")?;
    }
    Ok(())
}

#[tokio::test]
async fn n5_authenticated_wss_bridges_video_and_input() -> Result<()> {
    use localdesk_core::EncodedPacket;
    use localdesk_proto::{
        ChromaFormat, ClientCapabilities, ControlMsg, InputEvent, VideoCodec, VideoFrameHeader,
    };
    use localdesk_transport::{HostCapabilities, HostInfo, QuicHost};
    let f = Fixture::new()?;
    let host = QuicHost::bind_with_capabilities(
        "127.0.0.1:0".parse()?,
        HostIdentity::generate()?.with_token(PAIR.into())?,
        HostInfo {
            host_name: "test".into(),
            width: 320,
            height: 180,
            codec: VideoCodec::H264,
            chroma: ChromaFormat::Yuv420,
            encoder_name: "test".into(),
        },
        HostCapabilities {
            supported_profiles: ClientCapabilities::desktop().preferred_profiles,
            ..Default::default()
        },
    )?;
    let g = Gateway::start(f.target(&host.local_addr()?.to_string(), &[LAN, TLS].concat()))?;
    let c = client(&f.web().join("web_cert.pem"))?;
    let reply = g.auth(&c, ACCESS, 200).await?;
    let cookie = session(&reply)?;
    let request =
        format!("GET /ws HTTP/1.1\r\nHost: HOST\r\nOrigin: https://HOST\r\nCookie: {cookie}\r\n{WS}\r\n");
    let (_, mut s) = g.exchange(&c, &request, 101).await?;
    timeout(Duration::from_secs(5), async {
        let msg=r#"{"type":"client_hello","codecs":["h264"],"allow_intra_refresh":true,"encapsulation":"annexb"}"#; {
            s.write_all(&[129,128+msg.len() as u8,0,0,0,0]).await?;
            s.write_all(msg.as_bytes()).await?;
            s.flush().await?;
        }
        let mut peer=host.accept().await?;
        let data=vec![0,0,1,103,100,0,42, 0xac, 0xd9,0,0,1,104,1,0,0,1,101,2];
        peer.video.send_video_frame(&EncodedPacket {header:VideoFrameHeader {
            seq:1,width:320,height:180,is_keyframe:true,codec:VideoCodec::H264,chroma:ChromaFormat::Yuv420,
            timestamps:Default::default(),payload_len:data.len() as u32},payload:data.clone().into()}).await?;
        let mut welcome=false;
        loop {
            let op=s.read_u8().await?;
            let len=match s.read_u8().await? {
                126=>s.read_u16().await? as usize,
                127=>s.read_u64().await? as usize,
                n=>n as usize,
            };
            ensure!(len<65536);
            let mut bytes=vec![0;len];
            s.read_exact(&mut bytes).await?;
            if op==130 {
                assert!(welcome);
                assert_eq!(&bytes[32..],data);
                break;
            }
            assert_eq!(op,129);
            welcome |= serde_json::from_slice::<Value>(&bytes)?["type"]=="welcome";
        }
        let key=br#"{"type":"key","code":"KeyA","pressed":true}"#;
        s.write_all(&[129,128+key.len() as u8,0,0,0,0]).await?;
        s.write_all(key).await?;
        s.flush().await?;
        loop {
            if let ControlMsg::Input(InputEvent::Key {pressed:true,..})=peer.control_rx.recv_control().await? {break;}
        }
        Ok::<_,anyhow::Error>(())
    }).await?
}

#[tokio::test]
async fn logout_closes_active_wss() -> Result<()> {
    let f = Fixture::new()?;
    let g = Gateway::start(f.cmd(&[LAN, TLS].concat()))?;
    let c = client(&f.web().join("web_cert.pem"))?;
    let reply = g.auth(&c, ACCESS, 200).await?;
    let cookie = session(&reply)?;
    let request = format!("GET /ws HTTP/1.1\r\nHost: HOST\r\nOrigin: https://HOST\r\nCookie: {cookie}\r\n{WS}\r\n");
    let (_, mut active) = g.exchange(&c, &request, 101).await?;
    let ping = [0x89, 0x80, 0, 0, 0, 0];
    active.write_all(&ping).await?;
    active.flush().await?;
    assert_eq!(timeout(Duration::from_secs(1), active.read_u16()).await??, 0x8a00);
    let logout = format!("POST /logout HTTP/1.1\r\nHost: HOST\r\nOrigin: https://HOST\r\nCookie: {cookie}\r\n\r\n");
    g.request(&c, &logout, 200).await?;
    ensure!(timeout(Duration::from_secs(1), active.read_u8()).await.context("logout did not close WSS")?? == 0x88);
    Ok(())
}
