use crate::{bridge,cli::GatewayArgs,ws};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD,Engine as _};
use localdesk_session::UnlockOptions;
use rand::RngCore;
use std::{collections::HashMap,net::SocketAddr,sync::Arc,time::Duration};
use tokio::{
    io::{AsyncBufReadExt,AsyncReadExt,AsyncWriteExt,BufReader,ReadHalf,WriteHalf},
    net::{TcpListener,TcpStream},sync::{oneshot,Mutex},task::JoinHandle,time::timeout,
};

pub(crate) type Reader = ws::Messages<ReadHalf<BufReader<TcpStream>>>;
pub(crate) type Writer = WriteHalf<BufReader<TcpStream>>;
const LIMIT: u64 = 16 * 1024;
const DEADLINE: Duration = Duration::from_secs(5);

struct Tab {
    replace: oneshot::Sender<()>,
    done: JoinHandle<()>,
}

struct Server {
    addr: SocketAddr,
    args: GatewayArgs,
    options: UnlockOptions,
    ws_token: String,
    active: Mutex<Option<Tab>>,
}

pub struct GatewayServer {
    listener: TcpListener,
    shared: Arc<Server>,
}

impl GatewayServer {
    pub async fn bind(args: GatewayArgs) -> Result<Self> {
        let options = args.resolve_options()?;
        let listener = TcpListener::bind(args.listen).await.context("bind loopback")?;
        let addr = listener.local_addr()?;
        let mut bytes = [0u8;16];
        rand::rngs::OsRng.try_fill_bytes(&mut bytes).context("session entropy")?;
        let ws_token = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let shared = Arc::new(Server { addr,args,options,ws_token,active:Mutex::new(None) });
        Ok(Self {listener,shared})
    }

    pub fn url(&self) -> String { format!("http://{}/",self.shared.addr) }

    pub async fn run(self) -> Result<()> {
        loop {
            let (stream,_) = self.listener.accept().await?;
            let server = self.shared.clone();
            tokio::spawn(async move {
                if server.serve(stream).await.is_err() {
                    tracing::debug!("web connection closed");
                }
            });
        }
    }
}

impl Server {
    async fn serve(&self,stream:TcpStream) -> Result<()> {
        stream.set_nodelay(true)?;
        let mut stream = BufReader::new(stream);
        let request = timeout(DEADLINE,read_request(&mut stream)).await??;
        let port = self.addr.port();
        let allowed = [format!("127.0.0.1:{port}"),format!("localhost:{port}"),format!("[::1]:{port}")];
        let header = |key:&str| request.headers.get(key).map_or("",String::as_str);
        if !allowed.iter().any(|h| h==header("host")) {
            return response(&mut stream,403,"text/plain","Forbidden",port).await;
        }
        let path = request.path.as_str();
        if path == "/" {
            return response(&mut stream,200,"text/html; charset=utf-8",&index_html(&self.ws_token),port).await;
        }
        if let Some((mime,body)) = static_asset(path) {
            return response(&mut stream,200,mime,body,port).await;
        }
        if path!="/ws" && !path.starts_with("/ws?") {
            return response(&mut stream,404,"text/plain","Not Found",port).await;
        }
        let key = header("sec-websocket-key");
        let origin = header("origin").strip_prefix("http://");
        if !allowed.iter().any(|h| Some(h.as_str())==origin)
            || !valid_token(path,&self.ws_token)
            || !header("upgrade").eq_ignore_ascii_case("websocket")
            || !header("connection").split(',').any(|s| s.trim().eq_ignore_ascii_case("upgrade"))
            || header("sec-websocket-version")!="13"
            || !STANDARD.decode(key).is_ok_and(|bytes| bytes.len()==16) {
            return response(&mut stream,403,"text/plain","Forbidden",port).await;
        }
        let handshake = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",ws::websocket_accept(key));
        stream.write_all(handshake.as_bytes()).await?;
        let (read,write) = tokio::io::split(stream);
        let mut active = self.active.lock().await;
        if let Some(old) = active.take() {
            let _ = old.replace.send(());
            let _ = old.done.await;
        }
        let (replace,signal) = oneshot::channel();
        let done = tokio::spawn(bridge::run(self.args.clone(),self.options.clone(),
            ws::Messages::new(read),write,signal));
        *active = Some(Tab {replace,done});
        Ok(())
    }
}

fn valid_token(path:&str, expected:&str) -> bool {
    let Some(token) = path.strip_prefix("/ws?token=") else { return false };
    token.len()==expected.len() && token.bytes().zip(expected.bytes()).fold(0u8,|diff,(a,b)| diff|(a^b))==0
}

struct Request {
    path:String,
    headers:HashMap<String,String>,
}

async fn read_request(stream:&mut BufReader<TcpStream>) -> Result<Request> {
    let mut limited = stream.take(LIMIT);
    let mut buf = Vec::new();
    while !buf.ends_with(b"\r\n\r\n") {
        if limited.read_until(b'\n',&mut buf).await?==0 { bail!("incomplete request") }
    }
    let mut lines = std::str::from_utf8(&buf)?.split("\r\n");
    let path = lines.next().and_then(|l| l.strip_prefix("GET "))
        .and_then(|l| l.strip_suffix(" HTTP/1.1")).context("invalid request")?.to_owned();
    let mut headers = HashMap::new();
    for line in lines.take_while(|s| !s.is_empty()) {
        let (name,value) = line.split_once(':').context("invalid header")?;
        let name = name.to_ascii_lowercase();
        if name.trim()!=name || headers.insert(name,value.trim().to_owned()).is_some() {
            bail!("ambiguous request");
        }
    }
    Ok(Request {path,headers})
}

async fn response(stream:&mut BufReader<TcpStream>,code:u16,mime:&str,body:&str,port:u16) -> Result<()> {
    let reason = if code==200 {"OK"} else {body};
    let headers = format!("HTTP/1.1 {code} {reason}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n\
        X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-store\r\n\
        Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data: blob:; \
        connect-src 'self' ws://127.0.0.1:{port} ws://localhost:{port} ws://[::1]:{port};\r\nConnection: close\r\n\r\n",body.len());
    stream.write_all(headers.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    Ok(())
}

fn index_html(token: &str) -> String { include_str!("../assets/index.html").replace("__WS_TOKEN__", token) }
fn static_asset(path: &str) -> Option<(&'static str, &'static str)> {
    match path {
        "/assets/style.css" => Some(("text/css; charset=utf-8", include_str!("../assets/style.css"))),
        "/assets/protocol.js" => Some(("text/javascript; charset=utf-8", include_str!("../assets/protocol.js"))),
        "/assets/decoder.js" => Some(("text/javascript; charset=utf-8", include_str!("../assets/decoder.js"))),
        "/assets/input.js" => Some(("text/javascript; charset=utf-8", include_str!("../assets/input.js"))),
        "/assets/cursor.js" => Some(("text/javascript; charset=utf-8", include_str!("../assets/cursor.js"))),
        "/assets/app.js" => Some(("text/javascript; charset=utf-8", include_str!("../assets/app.js"))),
        _ => None,
    }
}
