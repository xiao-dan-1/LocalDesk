//! One authenticated WebSocket owns one supervised QUIC client at a time.
mod events;
mod video;
mod input;

use crate::{cli::GatewayArgs,http::{Reader,Writer},ws::{self,Frame}};
use anyhow::{Context,Result,bail};
use base64::{engine::general_purpose::STANDARD,Engine as _};
use localdesk_proto::{ClientCapabilities,ControlMsg,NegotiatedVideo,MAX_CLIPBOARD_TEXT_BYTES,
    is_valid_png_header,unix_now_us};
use localdesk_session::{ClientSessionEngine,ClientSessionHandle,FileKnownHostStore,
    SupervisedSession,Supervision,SupervisorEvent,UnlockOptions,WelcomeInfo,
    connect_with_store,parse_welcome_info,state::{SessionState,lock_unpoison}};
use localdesk_transport::{ClientSession,DisconnectKind,SessionHandle};
use serde_json::{Value,json};
use std::{sync::{Arc,Mutex,atomic::Ordering},time::Duration};
use tokio::{sync::{oneshot,watch,Notify},time::timeout};
use video::{WebFormat,VideoSink};
use localdesk_session::mailbox::{Mailbox,Slot,Transition,Video,Delivery};

const IO_LIMIT:Duration = Duration::from_secs(5);
type Current = Arc<Mutex<Option<(ClientSessionHandle,Arc<SessionState>)>>>;

fn text(value:Value) -> Frame { Frame::Text(value.to_string().into_bytes()) }

struct Output {
    mailbox: Arc<Mailbox<WebFormat>>,
    barrier:Mutex<Option<(u64,oneshot::Sender<()>)>>,
    stopped:Notify,
    ended:Notify,
}

impl Output {
    fn emit(&self,slot:Slot,value:Value) {
        self.mailbox.put(slot,text(value));
    }

    async fn release(&self,handle:ClientSessionHandle) {
        if !handle.release_all_inputs() { return }
        // The pong is ordered after ReleaseAll on the same reliable stream.
        let stamp = unix_now_us();
        let (tx,rx) = oneshot::channel();
        *lock_unpoison(&self.barrier) = Some((stamp,tx));
        if handle.ping(stamp) {
            let _ = timeout(Duration::from_millis(350),rx).await;
        }
    }
}

async fn write(writer:&mut Writer,frame:&Frame,output:&Output)->Result<()> {
    // Never splice a close header into a partly written binary message.
    // Stop the session at the deadline. If reads resume during the bounded
    // shutdown window, finish this same write and report the close code.
    let finish=async {
        let pending=ws::write_frame(writer,frame);
        tokio::pin!(pending);
        if let Ok(result)=timeout(IO_LIMIT,&mut pending).await {return result.map(|_|false)}
        output.stopped.notify_one();
        timeout(Duration::from_millis(750),pending).await??;
        Ok::<_,anyhow::Error>(true)
    }.await?;
    if finish {
        if !matches!(frame,Frame::Close(_)) {
            timeout(Duration::from_millis(100),ws::write_frame(writer,&ws::close(1013,"slow client"))).await??;
        }
        bail!("slow client")
    }
    Ok(())
}

async fn writer_loop(mut writer:Writer,output:&Output)->Result<()> {
    while let Some(item)=output.mailbox.next().await {
        let frame=match item {
            Delivery::Event(frame)=>frame,
            Delivery::Video(Video::Reset(never))=>match never {},
            Delivery::Video(Video::Picture(config,data))=>{
                if let Some((config,_))=config {
                    write(&mut writer,&Frame::Text(serde_json::to_vec(&config)?),output).await?;
                }
                Frame::Binary(data)
            }
        };
        write(&mut writer,&frame,output).await?;
        if matches!(frame,Frame::Close(_)){break}
    }
    Ok(())
}

struct Supervisor {
    lifecycle:SessionState,
    current:Current,
    output:Arc<Output>,
    opts:UnlockOptions,
    name:String,
    caps:ClientCapabilities,
    avcc:bool,
}

impl SupervisedSession for Supervisor {
    type Decoder = ();
    type Workers = ClientSessionEngine;

    fn state(&self) -> &SessionState { &self.lifecycle }

    fn start(&self,generation:u64,session:ClientSession,info:&WelcomeInfo,_:()) -> Self::Workers {
        let state = Arc::new(SessionState::default());
        let ir = matches!(info.video,NegotiatedVideo::Stream {intra_refresh:true,..});
        ClientSessionEngine::connect_once(session,info,state.clone(),generation,|handle| {
            *lock_unpoison(&self.current) = Some((handle.clone(),state.clone()));
            (VideoSink::new(self.output.mailbox.clone(),WebFormat{avcc:self.avcc,intra_refresh:ir}),
                events::Events::new(state,self.output.clone()),())
        }).0
    }

    async fn transition(&self,event:SupervisorEvent,info:&WelcomeInfo) {
        let (kind,frame)=match event {
            SupervisorEvent::Connected(generation)=>{
                let ir=matches!(info.video,NegotiatedVideo::Stream{intra_refresh:true,..});
                (Transition::Connected(generation),text(json!({"type":"welcome","generation":generation,
            "host_name":info.host_name,"width":info.stream_w,"height":info.stream_h,
            "codec":"h264","chroma":"4:2:0","intra_refresh":ir,
            "encapsulation":if self.avcc {"avcc"} else {"annexb"},"encoder":info.raw_encoder_name})))
            }
            SupervisorEvent::Reconnecting(attempt)=>(Transition::Reconnecting,text(json!({
                "type":"status","phase":"reconnecting","attempt":attempt,"banner":format!("Reconnecting #{attempt}")}))),
            SupervisorEvent::Stopped(kind)=>(Transition::Ended,ended(kind)),
        };
        self.output.mailbox.transition(kind,frame).await;
        if kind==Transition::Ended {self.output.ended.notify_one()}
    }
    async fn wait(engine:&mut Self::Workers) { engine.wait().await; }
    fn connection(engine:&Self::Workers) -> &SessionHandle { &engine.handle.conn_handle }
    async fn finish(engine:Self::Workers,reason:&'static [u8]) { engine.abort_and_close(reason).await; }
    fn mark_closed(&self) {
        self.lifecycle.close_flag().store(true,Ordering::Release);
        lock_unpoison(&self.current).take();
        self.output.mailbox.reconfigure();
    }
    fn enter_reconnecting(&self,_:&str) {
        lock_unpoison(&self.current).take();
        self.output.mailbox.reconfigure();
    }
    fn update_reconnect_banner(&self,_:String) {}
    async fn reconnect(&self) -> Result<(ClientSession,ControlMsg)> {
        connect_with_store(&self.opts,&self.name,self.caps.clone(),&FileKnownHostStore).await
    }
    fn decoder(&self,_:&WelcomeInfo) -> Result<()> { Ok(()) }
}

fn ended(kind:DisconnectKind) -> Frame {
    let reason = match kind {
        DisconnectKind::EvictedByTakeover => "evicted_by_takeover",
        DisconnectKind::AuthRejected => "auth_rejected",
        DisconnectKind::ProtocolError => "protocol_error",
        DisconnectKind::LocalClose => "local_close",
        DisconnectKind::Recoverable(_) => "recoverable",
    };
    text(json!({"type":"session_ended","reason":reason,"retryable":false,"message":reason.replace('_'," ")}))
}

#[derive(serde::Deserialize)]
struct Hello {
    #[serde(rename="type")]
    kind:String,
    codecs:Vec<String>,
    allow_intra_refresh:bool,
    encapsulation:String,
}

async fn hello(reader:&mut Reader,writer:&mut Writer) -> Result<Hello> {
    loop {
        match reader.next().await? {
            Frame::Ping(data) => ws::write_frame(writer,&Frame::Pong(data)).await?,
            Frame::Pong(_) => (),
            Frame::Text(data) => {
                let msg:Hello = serde_json::from_slice(&data)?;
                if msg.kind!="client_hello" || !msg.codecs.iter().any(|c| c=="h264")
                    || !matches!(msg.encapsulation.as_str(),"annexb"|"avcc") {
                    bail!("invalid client hello")
                }
                return Ok(msg)
            }
            _ => bail!("expected client hello"),
        }
    }
}

fn replaced() -> Frame { ws::close(4001,"replaced by newer browser tab") }

pub(crate) async fn run(args:GatewayArgs,opts:UnlockOptions,mut reader:Reader,
    mut writer:Writer,mut replace:oneshot::Receiver<()>) {
    let first = tokio::select! {
        _ = &mut replace => Err(replaced()),
        result = timeout(IO_LIMIT,hello(&mut reader,&mut writer)) => match result {
            Ok(Ok(h)) => Ok(h),
            _ => Err(ws::close(1002,"invalid hello")),
        }
    };
    let hello = match first {
        Ok(h)=>h,
        Err(close)=>{let _ = ws::write_frame(&mut writer,&close).await; return}
    };
    let output=Arc::new(Output{mailbox:Arc::default(),barrier:Mutex::default(),
        stopped:Notify::new(),ended:Notify::new()});
    let current = Current::default();
    let supervisor = Supervisor {lifecycle:SessionState::default(),current:current.clone(),
        output:output.clone(),opts,caps:args.capabilities(hello.allow_intra_refresh),
        name:args.name,avcc:args.avcc_fallback || hello.encapsulation=="avcc"};
    let initial = tokio::select! {
        _ = &mut replace => {let _ = ws::write_frame(&mut writer,&replaced()).await;return}
        result = supervisor.reconnect() => result.and_then(|(s,w)| Ok((s,parse_welcome_info(w,"web")?,()))),
    };
    let initial = match initial {
        Ok(t)=>t,
        Err(err)=>{
            let kind = if err.is::<localdesk_transport::PairingRejectedError>() {DisconnectKind::AuthRejected}
                else if localdesk_session::is_non_retryable_connect_error(&err) {DisconnectKind::ProtocolError}
                else {DisconnectKind::Recoverable(String::new())};
            let _ = ws::write_frame(&mut writer,&ended(kind)).await;
            let _ = ws::write_frame(&mut writer,&ws::close(1000,"connection failed")).await;
            return;
        }
    };
    let (stop,closed) = watch::channel(false);
    let config = Supervision {auto_reconnect:!args.no_reconnect,encoder_label:"web".into(),
        policy:Default::default(),event_tx:None,closed};
    let task = tokio::spawn(ClientSessionEngine::run_supervised(supervisor,initial,config));
    let out=output.clone();
    let writing=tokio::spawn(async move {
        let _=writer_loop(writer,&out).await;
        out.mailbox.close(true);
        out.stopped.notify_one();
    });
    let reading = input::read(reader,&output,&current);
    tokio::pin!(reading);
    let mut ticks = tokio::time::interval(Duration::from_secs(1));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let close = loop {
        tokio::select! {
            biased;
            _ = &mut replace => break Some(replaced()),
            _ = output.stopped.notified() => break None,
            _ = output.ended.notified() => break Some(ws::close(1000,"session ended")),
            frame = &mut reading => break Some(frame),
            _ = ticks.tick() => {
                if let Some((handle,state)) = lock_unpoison(&current).as_ref() {
                    let stats = handle.snapshot_stats();
                    output.emit(Slot::Stats,json!({"type":"stats","quic_rtt_ms":stats.transport.rtt_us as f64/1000.,
                        "frames_received":stats.counters.frames_received,"idr_frames":stats.counters.idr_frames,
                        "pli_user":stats.counters.pli_user,"pli_network":stats.counters.pli_network,
                        "pli_consumer":stats.counters.pli_consumer,
                        "video_bytes":stats.counters.video_bytes,"clock_offset_us":state.clock_offset_us.load(Ordering::Acquire)}));
                }
            }
        }
    };
    let active = lock_unpoison(&current).take();
    if let Some((handle,_)) = active { output.release(handle).await; }
    if let Some(close)=close {
        output.mailbox.transition(Transition::Close,close).await;
    } else {
        output.mailbox.close(true);
    }
    let _ = stop.send(true);
    let _ = writing.await;
    let _ = task.await;
}
