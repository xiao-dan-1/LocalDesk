use crate::{
    delivery::*,
    store::{FfiKnownHostStore, Store},
    types::*,
};
use localdesk_proto::{unix_now_us, ClientCapabilities, ControlMsg, PointerAction};
use localdesk_session::{
    connect_with_store, is_non_retryable_connect_error,
    mailbox::Transition,
    parse_welcome_info,
    state::{lock_unpoison, SessionState},
    ClientSessionEngine, ClientSessionHandle, SupervisedSession, Supervision, SupervisorEvent,
    UnlockOptions, WelcomeInfo,
};
use localdesk_transport::{ClientSession, SessionHandle};
use std::{
    sync::{atomic::Ordering, Arc, Condvar, Mutex},
    thread,
    time::Duration,
};
use tokio::sync::watch;

#[derive(Default)]
struct Workers {
    count: Mutex<usize>,
    stopped: Condvar,
}
struct Ticket(Arc<Workers>);
impl Drop for Ticket {
    fn drop(&mut self) {
        *lock_unpoison(&self.0.count) -= 1;
        self.0.stopped.notify_all();
    }
}
impl Workers {
    fn spawn(
        self: &Arc<Self>,
        name: &str,
        run: impl FnOnce() + Send + 'static,
    ) -> Result<(), FfiError> {
        *lock_unpoison(&self.count) += 1;
        let ticket = Ticket(self.clone());
        thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let _ticket = ticket;
                run()
            })
            .map_err(|e| FfiError::Internal(e.to_string()))?;
        Ok(())
    }
}

#[derive(Default)]
struct Control {
    handle: Option<ClientSessionHandle>,
    backgrounded: bool,
    closed: bool,
    banner: Option<String>,
    store_failed: bool,
}
struct Shared {
    lifecycle: SessionState,
    control: Mutex<Control>,
    mailbox: Arc<FfiMailbox>,
    flush: Flush,
    foreground_tx: watch::Sender<bool>,
    reconnect_wake: Arc<tokio::sync::Notify>,
}
impl Default for Shared {
    fn default() -> Self {
        let (foreground_tx, _) = watch::channel(true);
        Self {
            lifecycle: SessionState::default(),
            control: Mutex::new(Control::default()),
            mailbox: Arc::default(),
            flush: Arc::default(),
            foreground_tx,
            reconnect_wake: Arc::new(tokio::sync::Notify::new()),
        }
    }
}
struct Supervisor {
    shared: Arc<Shared>,
    opts: UnlockOptions,
    store: Store,
    format: FfiEncapsulation,
    foreground_rx: watch::Receiver<bool>,
    reconnect_wake: Arc<tokio::sync::Notify>,
}

impl SupervisedSession for Supervisor {
    type Decoder = ();
    type Workers = ClientSessionEngine;
    fn state(&self) -> &SessionState {
        &self.shared.lifecycle
    }
    fn start(
        &self,
        generation: u64,
        session: ClientSession,
        info: &WelcomeInfo,
        _: (),
    ) -> Self::Workers {
        let state = Arc::new(SessionState::default());
        let mut c = lock_unpoison(&self.shared.control);
        self.shared.mailbox.pause(c.backgrounded);
        let (engine, ()) =
            ClientSessionEngine::connect_once(session, info, state.clone(), generation, |handle| {
                if c.closed {
                    handle.close();
                } else if c.backgrounded {
                    handle.set_streaming_paused(true);
                }
                (
                    FfiVideoSink::new(self.shared.mailbox.clone(), self.format),
                    EventSink {
                        mailbox: self.shared.mailbox.clone(),
                        versions: Mutex::default(),
                        flush: self.shared.flush.clone(),
                        state,
                    },
                    (),
                )
            });
        if !c.closed {
            c.handle = Some(engine.handle.clone());
            c.banner = None;
        }
        engine
    }
    async fn transition(&self, event: SupervisorEvent, _: &WelcomeInfo) {
        let (kind, event) = match event {
            SupervisorEvent::Connected(generation) => (
                Transition::Connected(generation),
                FfiSessionEvent::Connected { generation },
            ),
            SupervisorEvent::Reconnecting(attempt) => (
                Transition::Reconnecting,
                FfiSessionEvent::Reconnecting { attempt },
            ),
            SupervisorEvent::Stopped(kind) => {
                let mut c = lock_unpoison(&self.shared.control);
                c.closed = true;
                let kind = if c.store_failed {
                    FfiDisconnectKind::KnownHostStore
                } else {
                    kind.into()
                };
                (Transition::Ended, FfiSessionEvent::Ended { kind })
            }
        };
        self.shared.mailbox.transition(kind, event).await;
    }
    async fn wait(engine: &mut Self::Workers) {
        engine.wait().await;
    }
    fn connection(engine: &Self::Workers) -> &SessionHandle {
        &engine.handle.conn_handle
    }
    async fn finish(engine: Self::Workers, reason: &'static [u8]) {
        engine.abort_and_close(reason).await;
    }
    fn mark_closed(&self) {
        self.shared
            .lifecycle
            .close_flag()
            .store(true, Ordering::Release);
        lock_unpoison(&self.shared.control).handle.take();
        self.shared.mailbox.pause(true);
    }
    fn enter_reconnecting(&self, banner: &str) {
        let mut c = lock_unpoison(&self.shared.control);
        c.handle = None;
        c.banner = Some(banner.into());
        self.shared.mailbox.pause(true);
    }
    fn update_reconnect_banner(&self, banner: String) {
        lock_unpoison(&self.shared.control).banner = Some(banner);
    }
    async fn reconnect(&self) -> anyhow::Result<(ClientSession, ControlMsg)> {
        // A resume also wakes the watch waiter. Consume any permit for this
        // dial so it cannot wake a later, unrelated backoff.
        tokio::select! {
            biased;
            _ = self.reconnect_wake.notified() => {}
            _ = std::future::ready(()) => {}
        }
        connect_with_store(
            &self.opts,
            "mobile",
            ClientCapabilities::mobile(),
            &self.store,
        )
        .await
        .map_err(|err| {
            if err.is::<FfiError>() {
                // Report persistence failure distinctly while signalling a non-retryable
                // connection configuration error to the shared supervisor.
                lock_unpoison(&self.shared.control).store_failed = true;
                err.context(localdesk_session::SessionConfigError::InvalidTarget)
            } else {
                err
            }
        })
    }
    fn decoder(&self, _: &WelcomeInfo) -> anyhow::Result<()> {
        Ok(())
    }
    fn is_reconnect_paused(&self) -> bool {
        !*self.foreground_rx.borrow()
    }
    async fn wait_reconnect_ready(&self) {
        let mut foreground = self.foreground_rx.clone();
        while !*foreground.borrow() {
            if foreground.changed().await.is_err() {
                return;
            }
        }
    }
    fn reconnect_wake(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(self.reconnect_wake.clone())
    }
}

impl Supervisor {
    async fn run(mut self, mut closed: watch::Receiver<bool>, auto_reconnect: bool) {
        let shared = self.shared.clone();
        let result = tokio::select! {
            _=closed.changed()=>return,
            r=connect_with_store(&self.opts,"mobile",ClientCapabilities::mobile(),&self.store)=>r
        };
        let (session, info) =
            match result.and_then(|(s, w)| Ok((s, parse_welcome_info(w, "mobile")?))) {
                Ok(pair) => pair,
                Err(e) => {
                    let kind = if e.is::<FfiError>() {
                        FfiDisconnectKind::KnownHostStore
                    } else if is_non_retryable_connect_error(&e) {
                        FfiDisconnectKind::AuthRejected
                    } else {
                        FfiDisconnectKind::Recoverable
                    };
                    lock_unpoison(&shared.control).closed = true;
                    shared
                        .mailbox
                        .transition(Transition::Ended, FfiSessionEvent::Ended { kind })
                        .await;
                    return;
                }
            };
        // Reconnect strictly from the persisted pin, even after first-use pairing.
        self.opts.tofu = false;
        self.opts.token = None;
        let config = Supervision {
            auto_reconnect,
            encoder_label: "mobile".into(),
            policy: Default::default(),
            event_tx: None,
            closed,
        };
        ClientSessionEngine::run_supervised(self, (session, info, ()), config).await;
    }
}

#[derive(uniffi::Object)]
pub struct FfiSessionClient {
    shared: Arc<Shared>,
    stop_tx: watch::Sender<bool>,
    workers: Arc<Workers>,
}

impl FfiSessionClient {
    fn with_handle(&self, send: impl FnOnce(&ClientSessionHandle) -> bool) -> bool {
        let c = lock_unpoison(&self.shared.control);
        !c.closed && !c.backgrounded && c.handle.as_ref().is_some_and(send)
    }
}

#[uniffi::export]
impl FfiSessionClient {
    #[uniffi::constructor]
    pub fn connect(
        config: FfiConnectConfig,
        store: Box<dyn FfiKnownHostStore>,
        consumer: Box<dyn FfiSessionConsumer>,
    ) -> Result<Arc<Self>, FfiError> {
        let opts = UnlockOptions {
            addr: config
                .address
                .parse()
                .map_err(|_| FfiError::InvalidInput("invalid address".into()))?,
            fingerprint: config.fingerprint,
            token: config.token,
            alias: config.alias,
            tofu: config.tofu,
            persist_known_host: true,
        };
        let (stop_tx, rx) = watch::channel(false);
        let shared = Arc::new(Shared::default());
        let client = Arc::new(Self {
            shared: shared.clone(),
            stop_tx,
            workers: Arc::default(),
        });
        let consumer: Arc<dyn FfiSessionConsumer> = consumer.into();
        let video = shared.mailbox.clone();
        let sink = consumer.clone();
        client.workers.spawn("localdesk-ffi-video", move || {
            video.dispatch_video(
                |r| sink.on_stream_reset(r),
                |c| sink.on_video_config(c),
                |f| sink.on_frame(f),
            )
        })?;
        let events = shared.mailbox.clone();
        client.workers.spawn("localdesk-ffi-event", move || {
            events.dispatch_events(|e| consumer.on_event(e))
        })?;
        let supervisor = Supervisor {
            shared: shared.clone(),
            opts,
            store: Store(store),
            format: config.encapsulation,
            foreground_rx: shared.foreground_tx.subscribe(),
            reconnect_wake: shared.reconnect_wake.clone(),
        };
        // The owner outlives all network tasks. No Runtime or JoinHandle is ever dropped by a callback.
        let (ready, started) = std::sync::mpsc::channel();
        client.workers.spawn("localdesk-ffi-owner", move || {
            match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("localdesk-ffi-rt")
                .enable_all()
                .build()
            {
                Ok(rt) => {
                    let _ = ready.send(Ok(()));
                    rt.block_on(async {
                        supervisor.run(rx, config.auto_reconnect).await;
                        // A QUIC close queues a datagram. Give the endpoint driver
                        // a bounded drain window before tearing down its runtime.
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    });
                    rt.shutdown_background();
                }
                Err(e) => {
                    let _ = ready.send(Err(FfiError::Internal(e.to_string())));
                }
            }
            lock_unpoison(&shared.control).closed = true;
            shared.mailbox.close(false);
        })?;
        started
            .recv()
            .map_err(|e| FfiError::Internal(e.to_string()))??;
        Ok(client)
    }
    pub fn send_key(&self, scancode: u32, pressed: bool) -> bool {
        self.with_handle(|h| h.send_key(scancode, pressed))
    }

    pub fn send_mouse_move(&self, x: f32, y: f32) -> bool {
        x.is_finite() && y.is_finite() && self.with_handle(|h| h.send_mouse_move(x, y))
    }

    pub fn send_mouse_button(
        &self,
        button: FfiMouseButton,
        pressed: bool,
        x: Option<f32>,
        y: Option<f32>,
    ) -> bool {
        let button = match button {
            FfiMouseButton::Left => localdesk_proto::MouseButton::Left,
            FfiMouseButton::Right => localdesk_proto::MouseButton::Right,
            FfiMouseButton::Middle => localdesk_proto::MouseButton::Middle,
            FfiMouseButton::X1 => localdesk_proto::MouseButton::X1,
            FfiMouseButton::X2 => localdesk_proto::MouseButton::X2,
        };
        let action = PointerAction::Button { button, pressed };
        if x.is_some() != y.is_some() || x.into_iter().chain(y).any(|v| !v.is_finite()) {
            return false;
        }
        let pos = x.zip(y);
        self.with_handle(|h| h.send_pointer_action(action, pos))
    }

    pub fn send_mouse_wheel(&self, dx: i32, dy: i32) -> bool {
        self.with_handle(|h| h.send_pointer_action(PointerAction::Wheel { dx, dy }, None))
    }

    pub fn release_all_inputs(&self) -> bool {
        self.with_handle(|h| h.release_all_inputs())
    }

    pub fn send_clipboard_text(&self, text: String) -> bool {
        text.len() <= localdesk_proto::MAX_CLIPBOARD_TEXT_BYTES
            && self.with_handle(|h| h.send_clipboard_text(text))
    }

    pub fn switch_monitor(&self, index: u32) -> bool {
        self.with_handle(|h| h.switch_monitor(index))
    }

    pub fn set_streaming_paused(&self, paused: bool) -> bool {
        self.with_handle(|h| h.set_streaming_paused(paused))
    }

    pub fn request_recovery(&self, after_seq: Option<u64>) -> bool {
        self.with_handle(|h| h.request_recovery(after_seq))
    }
    pub fn request_keyframe(&self) -> bool {
        self.with_handle(|h| h.request_keyframe())
    }

    pub fn request_match_resolution(&self, width: u32, height: u32) -> bool {
        self.with_handle(|h| h.request_match_resolution(width, height))
    }

    pub fn send_clipboard_png(&self, png: Vec<u8>) -> bool {
        localdesk_proto::is_valid_png_header(&png)
            && self.with_handle(|h| {
                h.send_clipboard_png(png);
                true
            })
    }
    pub fn ping(&self, client_us: u64) -> bool {
        self.with_handle(|h| h.ping(client_us))
    }
    pub fn phase(&self) -> FfiSessionPhase {
        let c = lock_unpoison(&self.shared.control);
        if c.closed {
            FfiSessionPhase::Closed
        } else if let Some(h) = &c.handle {
            map_phase(h.phase())
        } else if let Some(b) = &c.banner {
            FfiSessionPhase::Reconnecting { banner: b.clone() }
        } else {
            FfiSessionPhase::Connecting
        }
    }
    pub fn snapshot_stats(&self) -> FfiSessionStats {
        let c = lock_unpoison(&self.shared.control);
        let mut stats = FfiSessionStats {
            ffi_frames_dropped_slow_consumer: self.shared.mailbox.dropped(),
            ..Default::default()
        };
        if let Some(h) = &c.handle {
            let s = h.snapshot_stats();
            stats.frames_received = s.counters.frames_received;
            stats.idr_frames = s.counters.idr_frames;
            stats.video_bytes = s.counters.video_bytes;
            stats.pli_requests = s.counters.pli_requests;
            stats.pli_user = s.counters.pli_user;
            stats.pli_network = s.counters.pli_network;
            stats.pli_consumer = s.counters.pli_consumer;
            stats.seq_gap_dropped = s.counters.seq_gap_dropped;
            stats.rtt_us = s.transport.rtt_us;
            stats.lost_packets = s.transport.lost_packets;
        }
        stats
    }
    pub fn enter_background(&self) -> bool {
        let mut c = lock_unpoison(&self.shared.control);
        if c.closed {
            return false;
        }
        c.backgrounded = true;
        let _ = self.shared.foreground_tx.send(false);
        self.shared.mailbox.pause(true);
        if c.banner.is_some() {
            self.shared.reconnect_wake.notify_one();
        }
        c.handle
            .as_ref()
            .is_none_or(|h| h.release_all_inputs() && h.set_streaming_paused(true))
    }
    pub fn enter_foreground(&self) -> bool {
        let mut c = lock_unpoison(&self.shared.control);
        if c.closed {
            return false;
        }
        // A background transition lets the native consumer discard its
        // decoder. Request a fresh config while video is still suspended.
        if c.backgrounded {
            self.shared.mailbox.reconfigure();
        }
        c.backgrounded = false;
        let _ = self.shared.foreground_tx.send(true);
        self.shared.mailbox.pause(false);
        if c.banner.is_some() {
            self.shared.reconnect_wake.notify_one();
        }
        c.handle.as_ref().is_none_or(|h| {
            let resumed = h.set_streaming_paused(false);
            let _ = h.ping(unix_now_us());
            resumed
        })
    }
    pub fn reconnect_now(&self) -> bool {
        let c = lock_unpoison(&self.shared.control);
        if c.closed || c.backgrounded || c.handle.is_some() || c.banner.is_none() {
            return false;
        }
        self.shared.reconnect_wake.notify_one();
        true
    }
    /// Close the network session. Kotlin reserves close() for releasing the object handle.
    #[uniffi::method(name = "close_session")]
    pub fn close(&self) {
        let handle = {
            let mut c = lock_unpoison(&self.shared.control);
            // An in-flight packet can finish the video task before the stop
            // notification. Publish local shutdown before invalidating either sink.
            self.shared
                .lifecycle
                .close_flag()
                .store(true, Ordering::Release);
            self.shared.mailbox.close(true);
            if c.closed {
                return;
            }
            c.closed = true;
            c.handle.take()
        };
        if let Some(h) = handle {
            if h.release_all_inputs() {
                let stamp = unix_now_us();
                let (tx, rx) = std::sync::mpsc::channel();
                *lock_unpoison(&self.shared.flush) = Some((stamp, tx));
                if h.ping(stamp) {
                    let _ = rx.recv_timeout(Duration::from_millis(80));
                }
            }
            h.close();
        }
        let _ = self.stop_tx.send(true);
    }
    pub fn wait_stopped(&self, timeout_ms: u64) -> bool {
        let guard = lock_unpoison(&self.workers.count);
        let (count, _) = self
            .workers
            .stopped
            .wait_timeout_while(guard, Duration::from_millis(timeout_ms), |n| *n != 0)
            .unwrap_or_else(|e| e.into_inner());
        *count == 0
    }
}

impl Drop for FfiSessionClient {
    fn drop(&mut self) {
        self.close();
    }
}
