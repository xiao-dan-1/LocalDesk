#![forbid(unsafe_code)]

mod command;

use clap::Parser;
use command::{AgentMode, Cli, Command, Request};
use localdesk_core::EncodedPacket;
use localdesk_proto::{
    unix_now_us, ChromaFormat::*, ClientCapabilities, MonitorInfoMsg, NegotiatedVideo,
    StreamProfile, VideoCodec::*,
};
use localdesk_session::{
    connect_with_store, parse_welcome_info, ClientSessionEngine, FileKnownHostStore,
    PacketConsumeOutcome, SessionEvent, SessionEventSink, VideoPacketSink, WelcomeInfo,
};
use localdesk_transport::DisconnectKind;
use serde_json::{json, Value};
use std::{
    io::{self, BufRead, Write},
    process::ExitCode,
    time::Duration,
};
use tokio::sync::mpsc;

type Result<T> = std::result::Result<T, &'static str>;
const DEADLINE: Duration = Duration::from_secs(5);

fn output(value: &Value) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{value}")
        .and_then(|_| out.flush())
        .map_err(|_| "ERR_OUTPUT")
}

fn failure(id: Value, code: &str) -> Value {
    let error = match code {
        "ERR_MODE_READONLY" => "write requires --control or agent --mode control",
        "ERR_FEATURE_DISABLED" => "screenshot support is not compiled in",
        "ERR_UNTRUSTED_HOST" => "first connection requires --tofu or --fingerprint",
        "ERR_TOKEN" => "no valid pairing token available",
        "ERR_TARGET" => "unknown alias or invalid IP:port",
        "ERR_CONNECT" => "connection, authentication or negotiation failed",
        "ERR_PENDING" => "connection lost before acknowledgement",
        "ERR_CLIPBOARD" => "host has not published clipboard text",
        "ERR_TIMEOUT" => "timed out waiting for host",
        "ERR_DISCONNECTED" => "session disconnected",
        "ERR_SCREENSHOT" => "failed to decode or save screenshot",
        _ => "command failed or invalid arguments",
    };
    json!({"id":id,"ok":false,"code":code,"error":error,
        "retryable":matches!(code,"ERR_TIMEOUT"|"ERR_CLIPBOARD"|"ERR_DISCONNECTED"),
        "side_effect_possible":code=="ERR_PENDING"})
}

struct Events(mpsc::UnboundedSender<SessionEvent>);
impl SessionEventSink for Events {
    fn on_event(&self, event: SessionEvent) {
        if !matches!(event, SessionEvent::Wake) {
            let _ = self.0.send(event);
        }
    }
}

struct Frames(Option<mpsc::Sender<EncodedPacket>>);
impl VideoPacketSink for Frames {
    async fn on_packet(&mut self, _: u64, packet: EncodedPacket) -> PacketConsumeOutcome {
        if packet.header.is_keyframe {
            if let Some(tx) = self.0.as_ref() {
                let _ = tx.try_send(packet);
            }
        }
        PacketConsumeOutcome::Consumed
    }
}

struct Client {
    engine: ClientSessionEngine,
    info: WelcomeInfo,
    events: mpsc::UnboundedReceiver<SessionEvent>,
    frames: mpsc::Receiver<EncodedPacket>,
    monitors: Option<Vec<MonitorInfoMsg>>,
    active_index: u32,
    locked: Option<bool>,
    can_unlock: bool,
    clipboard: Option<String>,
    pong: Option<u64>,
}
impl Client {
    async fn open(cli: &Cli) -> Result<Self> {
        let shot = matches!(cli.command, Command::Screenshot { .. });
        let opts = cli.options()?;
        let caps = ClientCapabilities {
            preferred_profiles: if shot {
                [(H264, Yuv420), (Hevc, Yuv444), (H264, Yuv444)]
                    .map(|(codec, chroma)| StreamProfile { codec, chroma })
                    .into()
            } else {
                vec![]
            },
            video_disabled: !shot,
            allow_intra_refresh: false,
            ..ClientCapabilities::desktop()
        };
        let (session, welcome) =
            connect_with_store(&opts, "localdesk-ctl", caps, &FileKnownHostStore)
                .await
                .map_err(|_| "ERR_CONNECT")?;
        let info = parse_welcome_info(welcome, "video").map_err(|_| "ERR_CONNECT")?;
        let (event_tx, events) = mpsc::unbounded_channel();
        let (frame_tx, frames) = mpsc::channel(1);
        let (engine, ()) =
            ClientSessionEngine::connect_once(session, &info, Default::default(), 1, |_| {
                (Frames(shot.then_some(frame_tx)), Events(event_tx), ())
            });
        Ok(Self {
            engine,
            info,
            events,
            frames,
            monitors: None,
            active_index: 0,
            locked: None,
            can_unlock: false,
            clipboard: None,
            pong: None,
        })
    }

    fn event(&mut self, event: Option<SessionEvent>) -> Result<()> {
        match event {
            Some(SessionEvent::HostStatus { locked, can_unlock }) => {
                self.locked = Some(locked);
                self.can_unlock = can_unlock;
            }
            Some(SessionEvent::Monitors {
                monitors,
                active_index,
            }) => {
                self.monitors = Some(monitors);
                self.active_index = active_index;
            }
            Some(SessionEvent::ClipboardText) => {
                self.clipboard = self.engine.handle.take_clipboard_text()
            }
            Some(SessionEvent::Pong(us)) => self.pong = Some(us),
            Some(SessionEvent::Wake) => {}
            Some(SessionEvent::Ended(DisconnectKind::EvictedByTakeover)) => {
                return Err("ERR_EVICTED")
            }
            Some(SessionEvent::Ended(_)) | None => return Err("ERR_DISCONNECTED"),
        }
        Ok(())
    }

    async fn until(&mut self, ready: impl Fn(&Self) -> bool) -> Result<()> {
        tokio::time::timeout(DEADLINE, async {
            while !ready(self) {
                let event = self.events.recv().await;
                self.event(event)?;
            }
            Ok(())
        })
        .await
        .map_err(|_| "ERR_TIMEOUT")?
    }

    fn status(&self) -> Value {
        json!({"host_name":self.info.host_name,"width":self.info.stream_w,"height":self.info.stream_h,
            "negotiated_video":self.info.video,"video_disabled":self.info.video==NegotiatedVideo::Disabled,
            "locked":self.locked,"can_unlock":self.can_unlock,"monitors":self.monitors,
            "active_index":self.active_index})
    }

    async fn execute(&mut self, request: Request) -> Result<Value> {
        match request {
            Request::Status => Ok(self.status()),
            Request::Monitors => {
                Ok(json!({"monitors":self.monitors,"active_index":self.active_index}))
            }
            Request::ClipboardGet => {
                self.until(|s| s.clipboard.is_some()).await.map_err(|e| {
                    if e == "ERR_TIMEOUT" {
                        "ERR_CLIPBOARD"
                    } else {
                        e
                    }
                })?;
                Ok(json!({"text":self.clipboard}))
            }
            Request::Write(command) => {
                // A Pong on the same reliable stream confirms processing order,
                // without claiming OS-level injection or clipboard success.
                let h = &self.engine.handle;
                let stamp = unix_now_us();
                if !command.queue(h) || !h.ping(stamp) {
                    return Err("ERR_PENDING");
                }
                self.until(|s| s.pong == Some(stamp)).await.map_err(|e| {
                    if e == "ERR_EVICTED" {
                        e
                    } else {
                        "ERR_PENDING"
                    }
                })?;
                Ok(json!({"acknowledged":true}))
            }
        }
    }

    async fn screenshot(&mut self, path: &std::path::Path) -> Result<Value> {
        #[cfg(not(feature = "screenshot"))]
        {
            let _ = (path, &self.frames);
            Err("ERR_FEATURE_DISABLED")
        }
        #[cfg(feature = "screenshot")]
        {
            use localdesk_core::VideoDecoder;
            use localdesk_media::{
                annex_b_has_idr, encode_bgra_to_png, raw_frame_to_bgra, FfmpegH264Decoder,
            };
            let packet = tokio::time::timeout(DEADLINE, async {
                while let Some(packet) = self.frames.recv().await {
                    if annex_b_has_idr(&packet) {
                        return Ok(packet);
                    }
                }
                Err("ERR_DISCONNECTED")
            })
            .await
            .map_err(|_| "ERR_TIMEOUT")??;
            let mut decoder = FfmpegH264Decoder::new_for_codec(packet.header.codec)
                .map_err(|_| "ERR_SCREENSHOT")?;
            let raw = decoder.decode(&packet).map_err(|_| "ERR_SCREENSHOT")?;
            let png = raw_frame_to_bgra(&raw)
                .and_then(|bytes| encode_bgra_to_png(raw.width, raw.height, &bytes))
                .map_err(|_| "ERR_SCREENSHOT")?;
            std::fs::write(path, png).map_err(|_| "ERR_SCREENSHOT")?;
            Ok(json!({"out":path,"width":raw.width,"height":raw.height}))
        }
    }

    async fn agent(&mut self, mode: AgentMode) -> Result<()> {
        let mut hello = self.status();
        hello["type"] = json!("hello");
        hello["protocol"] = json!("automation/1");
        hello["mode"] = json!(mode);
        output(&hello)?;
        // A blocked stdin must not keep the Tokio runtime alive after takeover.
        let (tx, mut lines) = mpsc::channel(8);
        std::thread::spawn(move || {
            for line in io::stdin()
                .lock()
                .lines()
                .map_while(std::result::Result::ok)
            {
                if tx.blocking_send(line).is_err() {
                    break;
                }
            }
        });
        loop {
            let line = tokio::select! {
                biased;
                event=self.events.recv()=>{self.event(event)?; continue;}
                line=lines.recv()=>match line {Some(line)=>line,None=>return Ok(())}
            };
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                output(&failure(Value::Null, "ERR_JSON"))?;
                continue;
            };
            let id = value["id"].clone();
            let request = match mode.authorize(&value) {
                Ok(command) => command,
                Err(code) => {
                    output(&failure(id, code))?;
                    continue;
                }
            };
            let write = matches!(request, Request::Write(_));
            match self.execute(request).await {
                Ok(result) => output(
                    &json!({"id":id,"ok":true,"retryable":false,"side_effect_possible":write,"result":result}),
                )?,
                Err("ERR_EVICTED") => return Err("ERR_EVICTED"),
                Err(code) => output(&failure(id, code))?,
            }
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    let request = cli.command.request(cli.control)?;
    if !cfg!(feature = "screenshot") && matches!(cli.command, Command::Screenshot { .. }) {
        return Err("ERR_FEATURE_DISABLED");
    }
    let mut client = Client::open(&cli).await?;
    let result = async {
        let mut response = match cli.command {
            Command::Screenshot { out, .. } => client.screenshot(&out).await?,
            command => {
                client
                    .until(|s| s.locked.is_some() && s.monitors.is_some())
                    .await?;
                if let Command::Agent { mode, .. } = command {
                    return client.agent(mode).await;
                }
                client
                    .execute(request.ok_or("ERR_INVALID_ARGUMENT")?)
                    .await?
            }
        };
        response["ok"] = json!(true);
        output(&response)
    }
    .await;
    client.engine.abort_and_close(b"command complete").await;
    result
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_max_level(tracing::Level::ERROR)
        .init();
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) if !e.use_stderr() => {
            let _ = e.print();
            return ExitCode::SUCCESS;
        }
        Err(_) => {
            let _ = output(&failure(Value::Null, "ERR_INVALID_ARGUMENT"));
            return ExitCode::from(2);
        }
    };
    finish(run(cli).await)
}

fn finish(result: Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err("ERR_EVICTED") => {
            let _ = output(
                &json!({"type":"event","event":"human_pause","reason":"evicted_by_takeover"}),
            );
            ExitCode::from(10)
        }
        Err(code) => {
            let _ = output(&failure(Value::Null, code));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[path = "../../pbt.rs"]
pub mod pbt;

#[cfg(test)]
#[test]
fn pbt_cli_json_failure_contract() {
    pbt::check(|case| {
        let code = match case.at(0) % 4 {
            0 => "ERR_PENDING",
            1 => "ERR_TIMEOUT",
            2 => "ERR_EVICTED",
            _ => "ERR_INVALID_ARGUMENT",
        };
        let id = case.at(1);
        let command = json!({"cmd":"key","code":case.text(),"action":"tap"});
        assert!(matches!(AgentMode::Observe.authorize(&command), Err("ERR_MODE_READONLY")));
        let response = failure(json!(id), code);
        assert_eq!(response["id"], id);
        assert_eq!(response["ok"], false);
        assert_eq!(response["code"], code);
        assert!(response["error"].is_string());
        assert_eq!(response["side_effect_possible"], code == "ERR_PENDING");
    });
}

#[test]
fn eviction_and_pending_contract() {
    assert_eq!(finish(Err("ERR_EVICTED")), ExitCode::from(10));
    let pending = failure(json!(123), "ERR_PENDING");
    assert_eq!(pending["side_effect_possible"], true);
    assert_eq!(pending["retryable"], false);
}
