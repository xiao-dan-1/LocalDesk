#![cfg(target_os = "linux")]

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;
use std::sync::atomic::{
    compiler_fence, AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering,
};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, bail, Context, Result};
use ashpd::desktop::clipboard::{Clipboard, SetSelectionOptions};
use ashpd::desktop::remote_desktop::{
    Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions,
};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};
use futures_util::StreamExt;
use localdesk_core::{
    pop_recycled_frame_buffer, push_recycled_frame_buffer, CaptureAvailabilityState,
    CaptureMonitor, ClipboardBackend, CursorBitmap, CursorUpdate, InputInjector, RawFrame,
    ScreenCapturer,
};
use localdesk_proto::keymap::{hid_to_evdev, mouse_button_to_evdev};
use localdesk_proto::{
    cursor_shape_hash, is_valid_png_header, should_prefer_clipboard_image_over_text, unix_now_us,
    InputEvent, InputStateTracker, PixelFormat, MAX_CLIPBOARD_IMAGE_BYTES,
    MAX_CLIPBOARD_TEXT_BYTES, MAX_CURSOR_DIM, MAX_CURSOR_IMAGE_BYTES,
};
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::Pod;
use tokio::sync::{mpsc, oneshot, Notify};
use tracing::{debug, info, warn};

const GNOME_INHIBIT_SUSPEND_AND_IDLE: u32 = 4 | 8;

enum PortalSessionGuard {
    ScreenCast(Session<Screencast>),
    RemoteDesktop(Session<RemoteDesktop>),
}

enum PwCommand {
    Quit,
    SetActive(bool),
    SwitchNode {
        node_id: u32,
        portal_size: Option<(u32, u32)>,
        reply_tx: std::sync::mpsc::SyncSender<Result<(u32, u32)>>,
    },
}

enum StreamReadyReply {
    Async(oneshot::Sender<Result<(u32, u32)>>),
    Sync(std::sync::mpsc::SyncSender<Result<(u32, u32)>>),
}

impl StreamReadyReply {
    fn send(self, res: Result<(u32, u32)>) {
        match self {
            Self::Async(tx) => {
                let _ = tx.send(res);
            }
            Self::Sync(tx) => {
                let _ = tx.send(res);
            }
        }
    }

    fn is_sync(&self) -> bool {
        matches!(self, Self::Sync(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PortalStreamMeta {
    node_id: u32,
    name: String,
    width: u32,
    height: u32,
    position: Option<(i32, i32)>,
    is_primary: bool,
}

struct ActivePipeWireSession {
    cmd_tx: pw::channel::Sender<PwCommand>,
    thread: Option<JoinHandle<()>>,
    watcher_cancel: Option<oneshot::Sender<()>>,
}

impl ActivePipeWireSession {
    fn trigger_stop(&mut self) {
        if let Some(cancel) = self.watcher_cancel.take() {
            let _ = cancel.send(());
        }
        let _ = self.cmd_tx.send(PwCommand::Quit);
    }

    fn take_thread(&mut self) -> Option<JoinHandle<()>> {
        self.thread.take()
    }
}

/// Host-lifetime D-Bus lease preventing GNOME automatic idle blanking/suspend
/// without mutating user `gsettings`. Automatically released on drop or process exit.
struct WaylandIdleInhibitor {
    stop_tx: Option<oneshot::Sender<()>>,
}

impl WaylandIdleInhibitor {
    async fn acquire() -> Option<Self> {
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (ready_tx, ready_rx) = oneshot::channel::<Result<(&'static str, u32)>>();

        tokio::spawn(async move {
            let conn = match zbus::Connection::session().await {
                Ok(c) => c,
                Err(err) => {
                    let _ = ready_tx.send(Err(anyhow!("connect D-Bus for idle inhibit: {err}")));
                    return;
                }
            };

            let acquired = match try_gnome_inhibit(&conn).await {
                Ok(cookie) => Ok(("gnome-session", cookie)),
                Err(gnome_err) => match try_screensaver_inhibit(&conn).await {
                    Ok(cookie) => Ok(("freedesktop-screensaver", cookie)),
                    Err(ss_err) => Err(anyhow!(
                        "SessionManager.Inhibit failed ({gnome_err}); ScreenSaver.Inhibit failed ({ss_err})"
                    )),
                },
            };

            match acquired {
                Ok((backend, cookie)) => {
                    let _ = ready_tx.send(Ok((backend, cookie)));
                    let _ = stop_rx.await;
                    release_inhibit_cookie(&conn, backend, cookie).await;
                    info!(backend, cookie, "released Wayland idle/suspend inhibit lease");
                }
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                }
            }
        });

        match tokio::time::timeout(Duration::from_secs(2), ready_rx).await {
            Ok(Ok(Ok((backend, cookie)))) => {
                info!(backend, cookie, "acquired Wayland idle/suspend inhibit lease");
                Some(Self {
                    stop_tx: Some(stop_tx),
                })
            }
            Ok(Ok(Err(err))) => {
                warn!(error = %err, "unable to acquire Wayland idle/suspend inhibit lease");
                None
            }
            Ok(Err(_)) | Err(_) => {
                warn!("timed out acquiring Wayland idle/suspend inhibit lease");
                None
            }
        }
    }
}

impl Drop for WaylandIdleInhibitor {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
    }
}

async fn build_uncached_proxy<'a>(
    conn: &zbus::Connection,
    dest: &'a str,
    path: &'a str,
    iface: &'a str,
) -> Result<zbus::Proxy<'a>> {
    let proxy: zbus::Proxy<'a> = zbus::proxy::Builder::new(conn)
        .destination(dest)?
        .path(path)?
        .interface(iface)?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    Ok(proxy)
}

async fn try_gnome_inhibit(conn: &zbus::Connection) -> Result<u32> {
    let proxy = build_uncached_proxy(
        conn,
        "org.gnome.SessionManager",
        "/org/gnome/SessionManager",
        "org.gnome.SessionManager",
    )
    .await?;
    let cookie: u32 = proxy
        .call(
            "Inhibit",
            &(
                "localdesk",
                0u32,
                "LocalDesk remote desktop host active",
                GNOME_INHIBIT_SUSPEND_AND_IDLE,
            ),
        )
        .await?;
    Ok(cookie)
}

async fn try_screensaver_inhibit(conn: &zbus::Connection) -> Result<u32> {
    let proxy = build_uncached_proxy(
        conn,
        "org.freedesktop.ScreenSaver",
        "/org/freedesktop/ScreenSaver",
        "org.freedesktop.ScreenSaver",
    )
    .await?;
    let cookie: u32 = proxy
        .call("Inhibit", &("localdesk", "LocalDesk remote desktop host active"))
        .await?;
    Ok(cookie)
}

async fn release_inhibit_cookie(conn: &zbus::Connection, backend: &str, cookie: u32) {
    let (dest, path, iface, method) = if backend == "gnome-session" {
        (
            "org.gnome.SessionManager",
            "/org/gnome/SessionManager",
            "org.gnome.SessionManager",
            "Uninhibit",
        )
    } else {
        (
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
            "org.freedesktop.ScreenSaver",
            "UnInhibit",
        )
    };
    if let Ok(proxy) = build_uncached_proxy(conn, dest, path, iface).await {
        let _ = proxy.call::<_, _, ()>(method, &(cookie,)).await;
    }
}

#[derive(Default)]
struct WaylandCursorState {
    pending: Option<CursorUpdate>,
    current: Option<CursorUpdate>,
    last_hash: Option<u64>,
}

/// Configuration options for connecting a Wayland capture session.
#[derive(Debug, Clone, Copy)]
pub struct WaylandConnectOptions {
    pub max_fps: u32,
    pub unattended: bool,
}

impl WaylandConnectOptions {
    pub fn new(max_fps: u32) -> Self {
        Self {
            max_fps: max_fps.max(1),
            unattended: false,
        }
    }
}

struct WaylandRuntime {
    width: AtomicU32,
    height: AtomicU32,
    active_node_id: AtomicU32,
    active_monitor_index: AtomicUsize,
    portal_streams: Mutex<Vec<PortalStreamMeta>>,
    max_fps: u32,
    enable_input: bool,
    unattended: bool,
    available: AtomicBool,
    availability_state: AtomicU8,
    capture_active: AtomicBool,
    sleeping: AtomicBool,
    shutdown: AtomicBool,
    generation: AtomicU64,
    frame_seq: Arc<AtomicU64>,
    latest: Arc<(Mutex<Option<RawFrame>>, Condvar)>,
    recycled_bufs: Arc<Mutex<Vec<Vec<u8>>>>,
    cursor_metadata_active: AtomicBool,
    cursor_pending: Arc<AtomicBool>,
    cursor_state: Arc<Mutex<WaylandCursorState>>,
    active_input_tx: Mutex<Option<mpsc::UnboundedSender<InputEvent>>>,
    clip_remote: Arc<Mutex<Option<WaylandClipboardPayload>>>,
    clip_local_tx: mpsc::UnboundedSender<String>,
    clip_local_img_tx: mpsc::UnboundedSender<Vec<u8>>,
    active_clip_set_tx: Mutex<Option<mpsc::UnboundedSender<()>>>,
    active_pw: Mutex<Option<ActivePipeWireSession>>,
    idle_inhibitor: Mutex<Option<WaylandIdleInhibitor>>,
    recovery_notify: Arc<Notify>,
}

impl WaylandRuntime {
    fn new(
        enable_input: bool,
        opts: WaylandConnectOptions,
        inhibitor: Option<WaylandIdleInhibitor>,
        clip_local_tx: mpsc::UnboundedSender<String>,
        clip_local_img_tx: mpsc::UnboundedSender<Vec<u8>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            active_node_id: AtomicU32::new(0),
            active_monitor_index: AtomicUsize::new(0),
            portal_streams: Mutex::new(Vec::new()),
            max_fps: opts.max_fps.max(1),
            enable_input,
            unattended: opts.unattended,
            available: AtomicBool::new(false),
            availability_state: AtomicU8::new(CaptureAvailabilityState::PortalNotReady as u8),
            capture_active: AtomicBool::new(true),
            sleeping: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            generation: AtomicU64::new(1),
            frame_seq: Arc::new(AtomicU64::new(0)),
            latest: Arc::new((Mutex::new(None), Condvar::new())),
            recycled_bufs: Arc::new(Mutex::new(Vec::with_capacity(2))),
            cursor_metadata_active: AtomicBool::new(false),
            cursor_pending: Arc::new(AtomicBool::new(false)),
            cursor_state: Arc::new(Mutex::new(WaylandCursorState::default())),
            active_input_tx: Mutex::new(None),
            clip_remote: Arc::new(Mutex::new(None)),
            clip_local_tx,
            clip_local_img_tx,
            active_clip_set_tx: Mutex::new(None),
            active_pw: Mutex::new(None),
            idle_inhibitor: Mutex::new(inhibitor),
            recovery_notify: Arc::new(Notify::new()),
        })
    }

    #[cfg(test)]
    fn new_for_test(initial_gen: u64, available: bool) -> Arc<Self> {
        let (clip_local_tx, _clip_local_rx) = mpsc::unbounded_channel();
        let (clip_local_img_tx, _clip_local_img_rx) = mpsc::unbounded_channel();
        Arc::new(Self {
            width: AtomicU32::new(1920),
            height: AtomicU32::new(1080),
            active_node_id: AtomicU32::new(0),
            active_monitor_index: AtomicUsize::new(0),
            portal_streams: Mutex::new(Vec::new()),
            max_fps: 60,
            enable_input: true,
            unattended: false,
            available: AtomicBool::new(available),
            availability_state: AtomicU8::new(if available {
                CaptureAvailabilityState::Ready as u8
            } else {
                CaptureAvailabilityState::Locked as u8
            }),
            capture_active: AtomicBool::new(true),
            sleeping: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            generation: AtomicU64::new(initial_gen),
            frame_seq: Arc::new(AtomicU64::new(0)),
            latest: Arc::new((Mutex::new(None), Condvar::new())),
            recycled_bufs: Arc::new(Mutex::new(Vec::with_capacity(2))),
            cursor_metadata_active: AtomicBool::new(false),
            cursor_pending: Arc::new(AtomicBool::new(false)),
            cursor_state: Arc::new(Mutex::new(WaylandCursorState::default())),
            active_input_tx: Mutex::new(None),
            clip_remote: Arc::new(Mutex::new(None)),
            clip_local_tx,
            clip_local_img_tx,
            active_clip_set_tx: Mutex::new(None),
            active_pw: Mutex::new(None),
            idle_inhibitor: Mutex::new(None),
            recovery_notify: Arc::new(Notify::new()),
        })
    }

    fn set_availability_state(&self, state: CaptureAvailabilityState) {
        self.availability_state.store(state as u8, Ordering::Release);
    }

    fn availability_state(&self) -> CaptureAvailabilityState {
        CaptureAvailabilityState::from_u8(self.availability_state.load(Ordering::Acquire))
    }

    fn invalidate_current(&self, reason: &str) -> bool {
        let gen = self.generation.load(Ordering::Acquire);
        self.invalidate(gen, reason)
    }

    fn invalidate(&self, gen: u64, reason: &str) -> bool {
        if self.shutdown.load(Ordering::Acquire) {
            return false;
        }
        if self.generation.load(Ordering::Acquire) != gen {
            return false;
        }
        if !self.available.swap(false, Ordering::AcqRel) {
            return false;
        }
        if self.availability_state() == CaptureAvailabilityState::Ready {
            self.set_availability_state(CaptureAvailabilityState::PortalNotReady);
        }

        warn!(
            generation = gen,
            reason,
            "Wayland session invalidated; quarantining capture and scheduling recovery"
        );

        let (lock, cvar) = &*self.latest;
        if let Ok(mut guard) = lock.lock() {
            *guard = None;
            cvar.notify_all();
        }
        if let Ok(mut guard) = self.cursor_state.lock() {
            *guard = WaylandCursorState::default();
            self.cursor_pending.store(false, Ordering::Release);
        }
        self.cursor_metadata_active.store(false, Ordering::Release);
        if let Ok(mut tx) = self.active_input_tx.lock() {
            *tx = None;
        }
        if let Ok(mut tx) = self.active_clip_set_tx.lock() {
            *tx = None;
        }
        if let Ok(mut pw_slot) = self.active_pw.lock() {
            if let Some(pw) = pw_slot.as_mut() {
                pw.trigger_stop();
            }
        }
        self.recovery_notify.notify_one();
        true
    }

    fn install_bundle(&self, gen: u64, bundle: PortalBundle) {
        self.width.store(bundle.width, Ordering::Release);
        self.height.store(bundle.height, Ordering::Release);
        let active_node = bundle
            .streams
            .get(bundle.active_index)
            .map(|s| s.node_id)
            .unwrap_or(0);
        self.active_node_id.store(active_node, Ordering::Release);
        self.active_monitor_index
            .store(bundle.active_index, Ordering::Release);
        if let Ok(mut streams_slot) = self.portal_streams.lock() {
            *streams_slot = bundle.streams;
        }
        self.cursor_metadata_active
            .store(bundle.cursor_metadata_active, Ordering::Release);
        if let Ok(mut pw_slot) = self.active_pw.lock() {
            *pw_slot = Some(bundle.pw);
        }
        if let Ok(mut tx_slot) = self.active_input_tx.lock() {
            *tx_slot = bundle.input_tx;
        }
        if let Ok(mut clip_slot) = self.active_clip_set_tx.lock() {
            *clip_slot = bundle.clip_set_tx;
        }
        self.set_availability_state(CaptureAvailabilityState::Ready);
        self.available.store(true, Ordering::Release);
        let (_, cvar) = &*self.latest;
        cvar.notify_all();
        debug!(generation = gen, active_node, "installed rebuilt Wayland session bundle");
    }
}

struct PortalBundle {
    width: u32,
    height: u32,
    streams: Vec<PortalStreamMeta>,
    active_index: usize,
    pw: ActivePipeWireSession,
    cursor_metadata_active: bool,
    input_tx: Option<mpsc::UnboundedSender<InputEvent>>,
    clip_set_tx: Option<mpsc::UnboundedSender<()>>,
}

/// Wayland desktop screen capturer backed by `xdg-desktop-portal` + PipeWire
/// with host-lifetime idle inhibition and event-driven lock-screen self-healing.
pub struct WaylandPipeWireCapturer {
    runtime: Arc<WaylandRuntime>,
    recovery_task: Option<tokio::task::JoinHandle<()>>,
    sleep_watcher_task: Option<tokio::task::JoinHandle<()>>,
}

/// Wayland input injector backed by the active `org.freedesktop.portal.RemoteDesktop`
/// session shared with [`WaylandPipeWireCapturer`].
pub struct WaylandInputInjector {
    runtime: Arc<WaylandRuntime>,
    generation: u64,
    tracker: InputStateTracker,
}

impl WaylandInputInjector {
    fn new(runtime: Arc<WaylandRuntime>) -> Self {
        Self {
            generation: runtime.generation.load(Ordering::Acquire),
            runtime,
            tracker: InputStateTracker::new(),
        }
    }
}

#[derive(Clone)]
enum WaylandClipboardPayload {
    Text(String),
    ImagePng(Vec<u8>),
}

impl WaylandClipboardPayload {
    fn mimes(&self) -> Vec<&'static str> {
        match self {
            Self::Text(_) => vec!["text/plain;charset=utf-8", "text/plain"],
            Self::ImagePng(_) => vec!["image/png"],
        }
    }
}

fn select_wayland_text_and_png_mimes(mimes: &[String]) -> (Option<&str>, bool) {
    let text_mime = mimes
        .iter()
        .find(|m| m.eq_ignore_ascii_case("text/plain;charset=utf-8"))
        .or_else(|| {
            mimes
                .iter()
                .find(|m| m.to_ascii_lowercase().starts_with("text/plain"))
        })
        .map(String::as_str);
    let has_png = mimes.iter().any(|m| m.eq_ignore_ascii_case("image/png"));
    (text_mime, has_png)
}

/// Wayland clipboard backend backed by `org.freedesktop.portal.Clipboard`
/// bound to the active `RemoteDesktop` session (text + `image/png`).
pub struct WaylandClipboard {
    runtime: Arc<WaylandRuntime>,
    local_rx: mpsc::UnboundedReceiver<String>,
    local_img_rx: mpsc::UnboundedReceiver<Vec<u8>>,
}

async fn spawn_clipboard_worker(
    clipboard: Clipboard,
    session: Arc<PortalSessionGuard>,
    remote_payload: Arc<Mutex<Option<WaylandClipboardPayload>>>,
    local_tx: mpsc::UnboundedSender<String>,
    local_img_tx: mpsc::UnboundedSender<Vec<u8>>,
) -> Result<mpsc::UnboundedSender<()>> {
    let rd_session = match &*session {
        PortalSessionGuard::RemoteDesktop(s) => s,
        PortalSessionGuard::ScreenCast(_) => {
            return Err(anyhow!("clipboard requires a RemoteDesktop session"));
        }
    };
    let session_tag = format!("{rd_session:?}");
    let signal_cb = Clipboard::with_connection(clipboard.connection().clone())
        .await
        .context("create clipboard signal proxy")?;

    let (set_tx, mut set_rx) = mpsc::unbounded_channel::<()>();
    let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();
    let worker_session = Arc::clone(&session);

    tokio::spawn(async move {
        let owner_res = signal_cb
            .receive_selection_owner_changed::<RemoteDesktop>()
            .await
            .context("subscribe SelectionOwnerChanged");
        let transfer_res = signal_cb
            .receive_selection_transfer::<RemoteDesktop>()
            .await
            .context("subscribe SelectionTransfer");

        let (owner_stream, transfer_stream) = match (owner_res, transfer_res) {
            (Ok(o), Ok(t)) => {
                let _ = ready_tx.send(Ok(()));
                (o, t)
            }
            (Err(e), _) | (_, Err(e)) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };

        let mut owner_stream = std::pin::pin!(owner_stream);
        let mut transfer_stream = std::pin::pin!(transfer_stream);
        let rd_sess = match &*worker_session {
            PortalSessionGuard::RemoteDesktop(s) => s,
            PortalSessionGuard::ScreenCast(_) => return,
        };

        loop {
            tokio::select! {
                maybe_set = set_rx.recv() => {
                    let Some(()) = maybe_set else { break; };
                    let mimes = remote_payload
                        .lock()
                        .ok()
                        .and_then(|g| g.as_ref().map(WaylandClipboardPayload::mimes))
                        .unwrap_or_else(|| vec!["text/plain;charset=utf-8", "text/plain"]);
                    if let Err(err) = clipboard
                        .set_selection(rd_sess, SetSelectionOptions::default().set_mime_types(&mimes))
                        .await
                    {
                        warn!(error = %err, "Wayland clipboard set_selection failed");
                    }
                }
                maybe_owner = owner_stream.next() => {
                    let Some((sig_sess, changed)) = maybe_owner else { break; };
                    if format!("{sig_sess:?}") != session_tag {
                        continue;
                    }
                    if changed.session_is_owner() == Some(true) {
                        continue;
                    }
                    let mimes = changed.mime_types();
                    let (text_mime, has_png) = select_wayland_text_and_png_mimes(mimes);
                    let text_mime = text_mime.map(str::to_owned);
                    let text_opt = if let Some(mime) = text_mime {
                        match clipboard.selection_read(rd_sess, &mime).await {
                            Ok(fd) => {
                                let std_fd: OwnedFd = fd.into();
                                tokio::task::spawn_blocking(move || read_fd_limited(std_fd))
                                    .await
                                    .ok()
                                    .and_then(|r| r.ok())
                                    .flatten()
                            }
                            Err(err) => {
                                debug!(error = %err, "Wayland clipboard text selection_read failed");
                                None
                            }
                        }
                    } else {
                        None
                    };

                    let mut sent_img = false;
                    if has_png && should_prefer_clipboard_image_over_text(text_opt.as_deref()) {
                        match clipboard.selection_read(rd_sess, "image/png").await {
                            Ok(fd) => {
                                let std_fd: OwnedFd = fd.into();
                                if let Ok(Ok(Some(bytes))) = tokio::task::spawn_blocking(move || {
                                    read_fd_bytes_limited(std_fd, MAX_CLIPBOARD_IMAGE_BYTES)
                                })
                                .await
                                {
                                    if is_valid_png_header(&bytes) {
                                        let _ = local_img_tx.send(bytes);
                                        sent_img = true;
                                    } else {
                                        warn!(
                                            bytes = bytes.len(),
                                            "Wayland clipboard image/png payload failed PNG signature check"
                                        );
                                    }
                                }
                            }
                            Err(err) => {
                                warn!(error = %err, "Wayland clipboard image/png selection_read failed");
                            }
                        }
                    }
                    if !sent_img {
                        if let Some(text) = text_opt {
                            let _ = local_tx.send(text);
                        }
                    }
                }
                maybe_transfer = transfer_stream.next() => {
                    let Some((sig_sess, mime_type, serial)) = maybe_transfer else { break; };
                    if format!("{sig_sess:?}") != session_tag {
                        continue;
                    }
                    let payload = remote_payload.lock().ok().and_then(|g| g.clone());
                    let bytes_to_write = match payload {
                        Some(WaylandClipboardPayload::Text(text))
                            if mime_type.starts_with("text/plain") =>
                        {
                            Some(text.into_bytes())
                        }
                        Some(WaylandClipboardPayload::ImagePng(png))
                            if mime_type.eq_ignore_ascii_case("image/png") =>
                        {
                            Some(png)
                        }
                        _ => None,
                    };
                    let mut wrote_ok = false;
                    if let Some(bytes) = bytes_to_write {
                        match clipboard.selection_write(rd_sess, serial).await {
                            Ok(fd) => {
                                let std_fd: OwnedFd = fd.into();
                                wrote_ok = tokio::task::spawn_blocking(move || {
                                    let mut f = fs::File::from(std_fd);
                                    f.write_all(&bytes).is_ok()
                                })
                                .await
                                .unwrap_or(false);
                            }
                            Err(err) => {
                                if mime_type.eq_ignore_ascii_case("image/png") {
                                    warn!(error = %err, "Wayland clipboard image/png selection_write failed");
                                } else {
                                    debug!(error = %err, "Wayland clipboard selection_write failed");
                                }
                            }
                        }
                    }
                    if let Err(err) = clipboard.selection_write_done(rd_sess, serial, wrote_ok).await {
                        debug!(error = %err, "Wayland clipboard selection_write_done failed");
                    }
                }
            }
        }
    });

    ready_rx
        .await
        .context("Wayland clipboard worker exited during startup")??;

    Ok(set_tx)
}

impl ClipboardBackend for WaylandClipboard {
    fn set_text(&mut self, text: &str) -> Result<()> {
        if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return Ok(());
        }
        if let Ok(mut guard) = self.runtime.clip_remote.lock() {
            *guard = Some(WaylandClipboardPayload::Text(text.to_string()));
        }
        let tx_opt = self
            .runtime
            .active_clip_set_tx
            .lock()
            .ok()
            .and_then(|g| g.clone());
        if let Some(tx) = tx_opt {
            let _ = tx.send(());
        }
        Ok(())
    }

    fn poll_local_change(&mut self) -> Option<String> {
        let mut latest = None;
        while let Ok(text) = self.local_rx.try_recv() {
            if !text.is_empty() && text.len() <= MAX_CLIPBOARD_TEXT_BYTES {
                latest = Some(text);
            }
        }
        latest
    }

    fn set_image_png(&mut self, png: &[u8]) -> Result<()> {
        if !is_valid_png_header(png) {
            return Ok(());
        }
        if let Ok(mut guard) = self.runtime.clip_remote.lock() {
            *guard = Some(WaylandClipboardPayload::ImagePng(png.to_vec()));
        }
        let tx_opt = self
            .runtime
            .active_clip_set_tx
            .lock()
            .ok()
            .and_then(|g| g.clone());
        if let Some(tx) = tx_opt {
            let _ = tx.send(());
        }
        Ok(())
    }

    fn poll_local_image_png(&mut self) -> Option<Vec<u8>> {
        let mut latest = None;
        while let Ok(bytes) = self.local_img_rx.try_recv() {
            if is_valid_png_header(&bytes) {
                latest = Some(bytes);
            }
        }
        latest
    }
}

fn read_fd_bytes_limited(fd: OwnedFd, max_bytes: usize) -> Result<Option<Vec<u8>>> {
    let mut file = fs::File::from(fd);
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];
    loop {
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        if buf.len().saturating_add(n) > max_bytes {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    if buf.is_empty() {
        return Ok(None);
    }
    Ok(Some(buf))
}

fn read_fd_limited(fd: OwnedFd) -> Result<Option<String>> {
    let Some(buf) = read_fd_bytes_limited(fd, MAX_CLIPBOARD_TEXT_BYTES)? else {
        return Ok(None);
    };
    Ok(String::from_utf8(buf).ok())
}

fn normalize_pointer_coords(x: f32, y: f32, stream_width: u32, stream_height: u32) -> Option<(f64, f64)> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    let px = f64::from(x.clamp(0.0, 1.0)) * f64::from(stream_width.max(1));
    let py = f64::from(y.clamp(0.0, 1.0)) * f64::from(stream_height.max(1));
    Some((px, py))
}

fn spawn_input_worker(
    remote_desktop: RemoteDesktop,
    session: Arc<PortalSessionGuard>,
    runtime: Arc<WaylandRuntime>,
    gen: u64,
) -> mpsc::UnboundedSender<InputEvent> {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<InputEvent>();
    let worker_session = Arc::clone(&session);
    tokio::spawn(async move {
        let rd_session = match &*worker_session {
            PortalSessionGuard::RemoteDesktop(s) => s,
            PortalSessionGuard::ScreenCast(_) => return,
        };
        while let Some(ev) = cmd_rx.recv().await {
            if runtime.generation.load(Ordering::Acquire) != gen
                || !runtime.available.load(Ordering::Acquire)
            {
                break;
            }
            // Read live stream node & dimensions so mid-session monitor switches stay aligned.
            let stream_node_id = runtime.active_node_id.load(Ordering::Acquire);
            let stream_width = runtime.width.load(Ordering::Acquire).max(1);
            let stream_height = runtime.height.load(Ordering::Acquire).max(1);
            if let Err(err) = dispatch_portal_input(
                &remote_desktop,
                rd_session,
                stream_node_id,
                stream_width,
                stream_height,
                &ev,
            )
            .await
            {
                warn!(
                    generation = gen,
                    error = %err,
                    "Wayland RemoteDesktop input injection failed"
                );
                runtime.invalidate(gen, &format!("RemoteDesktop input failed: {err}"));
                break;
            }
        }
    });
    cmd_tx
}

async fn dispatch_portal_input(
    remote_desktop: &RemoteDesktop,
    session: &Session<RemoteDesktop>,
    stream_node_id: u32,
    stream_width: u32,
    stream_height: u32,
    event: &InputEvent,
) -> Result<()> {
    match event {
        InputEvent::Key { scancode, pressed } => {
            if let Some(evdev) = hid_to_evdev(*scancode) {
                let state = if *pressed {
                    KeyState::Pressed
                } else {
                    KeyState::Released
                };
                remote_desktop
                    .notify_keyboard_keycode(session, evdev as i32, state, Default::default())
                    .await
                    .context("notify_keyboard_keycode")?;
            }
        }
        InputEvent::MouseMoveAbs { x, y } => {
            if let Some((px, py)) = normalize_pointer_coords(*x, *y, stream_width, stream_height) {
                remote_desktop
                    .notify_pointer_motion_absolute(session, stream_node_id, px, py, Default::default())
                    .await
                    .context("notify_pointer_motion_absolute")?;
            }
        }
        InputEvent::MouseButton { button, pressed } => {
            let state = if *pressed {
                KeyState::Pressed
            } else {
                KeyState::Released
            };
            remote_desktop
                .notify_pointer_button(
                    session,
                    mouse_button_to_evdev(*button),
                    state,
                    Default::default(),
                )
                .await
                .context("notify_pointer_button")?;
        }
        InputEvent::MouseWheel { dx, dy } => {
            if *dy != 0 {
                // Portal vertical axis uses positive=down; InputEvent uses positive=up.
                remote_desktop
                    .notify_pointer_axis_discrete(
                        session,
                        Axis::Vertical,
                        dy.saturating_neg(),
                        Default::default(),
                    )
                    .await
                    .context("notify_pointer_axis_discrete(Vertical)")?;
            }
            if *dx != 0 {
                remote_desktop
                    .notify_pointer_axis_discrete(
                        session,
                        Axis::Horizontal,
                        *dx,
                        Default::default(),
                    )
                    .await
                    .context("notify_pointer_axis_discrete(Horizontal)")?;
            }
        }
        InputEvent::ReleaseAll => {}
    }
    Ok(())
}

impl InputInjector for WaylandInputInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<()> {
        if matches!(event, InputEvent::ReleaseAll) {
            return self.release_all();
        }
        let slot = self
            .runtime
            .active_input_tx
            .lock()
            .map_err(|_| anyhow!("Wayland input queue lock poisoned"))?;
        let generation = self.runtime.generation.load(Ordering::Acquire);
        if self.generation != generation {
            self.generation = generation;
            self.tracker = InputStateTracker::new();
        }
        // Host retries can outlive the Portal session that accepted the press.
        if self.tracker.is_unmatched_release(event) {
            return Ok(());
        }
        if self.runtime.shutdown.load(Ordering::Acquire)
            || !self.runtime.available.load(Ordering::Acquire)
        {
            bail!("Wayland input session unavailable");
        }
        let tx = slot.as_ref().context("Wayland input queue unavailable")?;
        tx.send(event.clone()).context("Wayland input queue closed")?;
        self.tracker.apply(event);
        Ok(())
    }

    fn release_all(&mut self) -> Result<()> {
        for release in self.tracker.pending_releases() {
            self.inject(&release)?;
        }
        Ok(())
    }
}

impl Drop for WaylandInputInjector {
    fn drop(&mut self) {
        if self.tracker.active_count() > 0 {
            let _ = self.release_all();
        }
    }
}

const UNATTENDED_PORTAL_START_TIMEOUT: Duration = Duration::from_secs(12);
const CONSENT_REQUIRED_RETRY_WAIT: Duration = Duration::from_secs(30);
const MISSING_TOKEN_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortalStartFailureKind {
    Locked,
    Transient,
    ConsentRequired,
}

fn is_transient_inhibit_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.to_string().to_ascii_lowercase().contains("inhibited")
    })
}

fn classify_portal_start_error(err: &anyhow::Error, screen_locked: bool) -> PortalStartFailureKind {
    if screen_locked || is_transient_inhibit_error(err) {
        return PortalStartFailureKind::Locked;
    }
    let is_transient = err.chain().any(|cause| {
        let msg = cause.to_string().to_ascii_lowercase();
        msg.contains("serviceunknown")
            || msg.contains("namehasnoowner")
            || msg.contains("no reply")
            || msg.contains("noreply")
            || msg.contains("failed to connect")
            || msg.contains("connection refused")
            || msg.contains("broken pipe")
            || msg.contains("pipewire")
            || msg.contains("disconnected")
            || msg.contains("temporarily unavailable")
            || msg.contains("not ready")
    });
    if is_transient {
        return PortalStartFailureKind::Transient;
    }

    let is_start_consent_phase = err.chain().any(|cause| {
        let msg = cause.to_string().to_ascii_lowercase();
        msg.contains("missing wayland")
            || msg.contains("unattended ")
            || msg.contains("start screencast portal prompt")
            || msg.contains("read screencast start response")
            || msg.contains("start remotedesktop portal prompt")
            || msg.contains("read remotedesktop start response")
    });
    if is_start_consent_phase {
        PortalStartFailureKind::ConsentRequired
    } else {
        PortalStartFailureKind::Transient
    }
}

fn recovery_backoff_secs(attempt: u32) -> u64 {
    (1u64 << attempt.min(4)).min(15)
}

fn required_token_filename(enable_input: bool) -> &'static str {
    if enable_input {
        "wayland_rd_restore_token"
    } else {
        "wayland_restore_token"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TokenFileFingerprint {
    len: u64,
    modified: Option<SystemTime>,
}

fn read_token_fingerprint(path: &Path) -> Option<TokenFileFingerprint> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() == 0 {
        return None;
    }
    let _ = load_restore_token(path)?;
    Some(TokenFileFingerprint {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

async fn sleep_interruptible(duration: Duration, shutdown: &AtomicBool) {
    let deadline = tokio::time::Instant::now() + duration;
    while tokio::time::Instant::now() < deadline && !shutdown.load(Ordering::Acquire) {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        tokio::time::sleep(rem.min(Duration::from_millis(200))).await;
    }
}

fn apply_prepare_for_sleep(runtime: &WaylandRuntime, going_to_sleep: bool) {
    if runtime.shutdown.load(Ordering::Acquire) {
        return;
    }
    if going_to_sleep {
        runtime.sleeping.store(true, Ordering::Release);
        runtime.set_availability_state(CaptureAvailabilityState::PortalNotReady);
        runtime.invalidate_current("systemd-logind PrepareForSleep(true)");
    } else {
        runtime.sleeping.store(false, Ordering::Release);
        if runtime.available.load(Ordering::Acquire) {
            runtime.invalidate_current("systemd-logind PrepareForSleep(false) resume rebuild");
        } else {
            runtime.recovery_notify.notify_one();
        }
    }
}

fn spawn_logind_sleep_watcher(runtime: Arc<WaylandRuntime>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(conn) = zbus::Connection::system().await else {
            debug!("system D-Bus unavailable; skipping systemd-logind PrepareForSleep watcher");
            return;
        };
        let Ok(proxy) = build_uncached_proxy(
            &conn,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )
        .await
        else {
            debug!("org.freedesktop.login1 unavailable; skipping PrepareForSleep watcher");
            return;
        };
        let Ok(mut stream) = proxy.receive_signal("PrepareForSleep").await else {
            debug!("failed to subscribe PrepareForSleep signal");
            return;
        };
        debug!("subscribed to systemd-logind PrepareForSleep signal");

        while !runtime.shutdown.load(Ordering::Acquire) {
            let Some(msg) = stream.next().await else {
                break;
            };
            let Ok(going_to_sleep) = msg.body().deserialize::<bool>() else {
                continue;
            };
            if going_to_sleep {
                info!("system entering sleep (PrepareForSleep=true); suspending Wayland capture");
                apply_prepare_for_sleep(&runtime, true);
            } else {
                info!("system resumed from sleep (PrepareForSleep=false); settling before Wayland rebuild");
                sleep_interruptible(Duration::from_millis(600), &runtime.shutdown).await;
                apply_prepare_for_sleep(&runtime, false);
            }
        }
    })
}

fn spawn_portal_session_watcher(
    session: Arc<PortalSessionGuard>,
    runtime: Arc<WaylandRuntime>,
    gen: u64,
) -> oneshot::Sender<()> {
    let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let mut closed_stream = match &*session {
            PortalSessionGuard::ScreenCast(s) => match s.receive_closed().await {
                Ok(st) => st.map(|_| ()).boxed(),
                Err(err) => {
                    debug!(generation = gen, error = %err, "failed to subscribe ScreenCast Session::Closed");
                    let _ = cancel_rx.await;
                    return;
                }
            },
            PortalSessionGuard::RemoteDesktop(s) => match s.receive_closed().await {
                Ok(st) => st.map(|_| ()).boxed(),
                Err(err) => {
                    debug!(generation = gen, error = %err, "failed to subscribe RemoteDesktop Session::Closed");
                    let _ = cancel_rx.await;
                    return;
                }
            },
        };

        tokio::select! {
            _ = closed_stream.next() => {
                runtime.invalidate(gen, "portal Session::Closed signal");
            }
            _ = &mut cancel_rx => {}
        }
    });
    cancel_tx
}

async fn wait_until_screen_unlocked(shutdown: &AtomicBool) -> Result<()> {
    if shutdown.load(Ordering::Acquire) {
        return Ok(());
    }
    let Ok(conn) = zbus::Connection::session().await else {
        return Ok(());
    };
    let Ok(proxy) = build_uncached_proxy(
        &conn,
        "org.gnome.ScreenSaver",
        "/org/gnome/ScreenSaver",
        "org.gnome.ScreenSaver",
    )
    .await
    else {
        return Ok(());
    };

    let mut is_locked: bool = proxy.call("GetActive", &()).await.unwrap_or(false);
    if !is_locked {
        return Ok(());
    }

    info!("GNOME screen is locked; waiting for unlock signal before rebuilding Wayland session");
    let mut signals = proxy.receive_signal("ActiveChanged").await.ok();
    let mut poll_tick = tokio::time::interval(Duration::from_secs(5));
    poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    poll_tick.tick().await;
    let mut shutdown_tick = tokio::time::interval(Duration::from_millis(200));
    shutdown_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while is_locked && !shutdown.load(Ordering::Acquire) {
        tokio::select! {
            maybe_msg = async {
                match signals.as_mut() {
                    Some(s) => s.next().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(msg) = maybe_msg {
                    if let Ok(active) = msg.body().deserialize::<bool>() {
                        is_locked = active;
                    }
                } else {
                    signals = None;
                }
            }
            _ = poll_tick.tick() => {
                if let Ok(active) = proxy.call::<_, _, bool>("GetActive", &()).await {
                    is_locked = active;
                }
            }
            _ = shutdown_tick.tick() => {}
        }
    }

    if !shutdown.load(Ordering::Acquire) {
        info!("GNOME screen unlocked; settling before Wayland session rebuild");
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    Ok(())
}

async fn wait_for_token_change_or_timeout(
    token_path: Option<&Path>,
    prev_fp: Option<TokenFileFingerprint>,
    timeout: Duration,
    shutdown: &AtomicBool,
) {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline && !shutdown.load(Ordering::Acquire) {
        if let Some(path) = token_path {
            let cur_fp = read_token_fingerprint(path);
            if cur_fp.is_some() && cur_fp != prev_fp {
                info!(path = %path.display(), "detected updated Wayland restore_token; retrying recovery");
                return;
            }
        }
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        tokio::time::sleep(rem.min(Duration::from_millis(500))).await;
    }
}

async fn run_recovery_loop(runtime: Arc<WaylandRuntime>) {
    let mut logged_missing_token = false;
    while !runtime.shutdown.load(Ordering::Acquire) {
        runtime.recovery_notify.notified().await;
        // Give GNOME ScreenSaver / Mutter a short settle window after Session::Closed
        // so GetActive reflects lock state before probing create_session().
        sleep_interruptible(Duration::from_millis(300), &runtime.shutdown).await;
        let mut attempt = 0u32;

        while !runtime.available.load(Ordering::Acquire)
            && !runtime.shutdown.load(Ordering::Acquire)
        {
            let old_thread = runtime
                .active_pw
                .lock()
                .ok()
                .and_then(|mut g| g.as_mut().and_then(|pw| pw.take_thread()));
            if let Some(handle) = old_thread {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = handle.join();
                })
                .await;
            }

            while runtime.sleeping.load(Ordering::Acquire)
                && !runtime.shutdown.load(Ordering::Acquire)
            {
                runtime.set_availability_state(CaptureAvailabilityState::PortalNotReady);
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            if runtime.shutdown.load(Ordering::Acquire) {
                break;
            }

            if is_gnome_screen_locked().await {
                runtime.set_availability_state(CaptureAvailabilityState::Locked);
                let _ = wait_until_screen_unlocked(&runtime.shutdown).await;
                if runtime.shutdown.load(Ordering::Acquire) {
                    break;
                }
            }

            let token_path = token_path_for(required_token_filename(runtime.enable_input));
            if runtime.unattended {
                let has_token = token_path
                    .as_deref()
                    .and_then(load_restore_token)
                    .is_some();
                if !has_token {
                    runtime.set_availability_state(CaptureAvailabilityState::ConsentRequired);
                    if !logged_missing_token {
                        logged_missing_token = true;
                        warn!(
                            token_path = %token_path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "<unknown>".to_string()),
                            "unattended Wayland capture waiting for initial restore_token; run `localdesk host` interactively once in the desktop session to grant Portal consent"
                        );
                    }
                    wait_for_token_change_or_timeout(
                        token_path.as_deref(),
                        None,
                        MISSING_TOKEN_WAIT,
                        &runtime.shutdown,
                    )
                    .await;
                    continue;
                }
            }
            logged_missing_token = false;

            runtime.set_availability_state(CaptureAvailabilityState::PortalNotReady);
            let next_gen = runtime.generation.fetch_add(1, Ordering::AcqRel) + 1;
            match connect_portal_bundle(runtime.enable_input, next_gen, &runtime, false).await {
                Ok(bundle) => {
                    let node_id = bundle
                        .streams
                        .get(bundle.active_index)
                        .map(|s| s.node_id)
                        .unwrap_or(0);
                    let width = bundle.width;
                    let height = bundle.height;
                    runtime.install_bundle(next_gen, bundle);
                    info!(
                        generation = next_gen,
                        node_id,
                        width,
                        height,
                        "Wayland session self-healed; capture/input/clipboard restored"
                    );
                    break;
                }
                Err(err) => {
                    let locked_now = is_gnome_screen_locked().await;
                    let kind = classify_portal_start_error(&err, locked_now);
                    let err_chain = format!("{err:#}");
                    match kind {
                        PortalStartFailureKind::Locked => {
                            runtime.set_availability_state(CaptureAvailabilityState::Locked);
                            warn!(
                                generation = next_gen,
                                error = %err_chain,
                                "Wayland session recovery paused while screen is locked"
                            );
                        }
                        PortalStartFailureKind::ConsentRequired if runtime.unattended => {
                            runtime.set_availability_state(CaptureAvailabilityState::ConsentRequired);
                            let fp = token_path.as_deref().and_then(read_token_fingerprint);
                            warn!(
                                generation = next_gen,
                                error = %err_chain,
                                retry_secs = CONSENT_REQUIRED_RETRY_WAIT.as_secs(),
                                "Wayland restore_token requires fresh interactive portal consent; holding unattended standby without clearing token"
                            );
                            wait_for_token_change_or_timeout(
                                token_path.as_deref(),
                                fp,
                                CONSENT_REQUIRED_RETRY_WAIT,
                                &runtime.shutdown,
                            )
                            .await;
                        }
                        PortalStartFailureKind::Transient | PortalStartFailureKind::ConsentRequired => {
                            runtime.set_availability_state(CaptureAvailabilityState::PortalNotReady);
                            let backoff_secs = recovery_backoff_secs(attempt);
                            attempt = attempt.saturating_add(1);
                            warn!(
                                generation = next_gen,
                                error = %err_chain,
                                backoff_secs,
                                "Wayland session recovery failed; backing off"
                            );
                            sleep_interruptible(Duration::from_secs(backoff_secs), &runtime.shutdown)
                                .await;
                        }
                    }
                }
            }
        }
    }
}

async fn choose_portal_cursor_mode(screencast: &Screencast) -> CursorMode {
    match screencast.available_cursor_modes().await {
        Ok(modes) if modes.contains(CursorMode::Metadata) => CursorMode::Metadata,
        Ok(modes) => {
            debug!(?modes, "portal does not advertise CursorMode::Metadata; using Embedded");
            CursorMode::Embedded
        }
        Err(err) => {
            debug!(error = %err, "failed to query AvailableCursorModes; defaulting to Embedded");
            CursorMode::Embedded
        }
    }
}

async fn select_screencast_sources_with_fallback<I>(
    screencast: &Screencast,
    session: &Session<I>,
    gen: u64,
    label: &str,
    build_opts: impl Fn(CursorMode) -> SelectSourcesOptions,
) -> Result<bool>
where
    I: ashpd::desktop::SessionPortal + ashpd::desktop::screencast::IsScreencastSession,
{
    let mut cursor_mode = choose_portal_cursor_mode(screencast).await;
    if let Err(err) = screencast
        .select_sources(session, build_opts(cursor_mode))
        .await
    {
        if cursor_mode == CursorMode::Metadata {
            warn!(
                generation = gen,
                error = %err,
                "{label} select_sources rejected CursorMode::Metadata; falling back to Embedded"
            );
            cursor_mode = CursorMode::Embedded;
            screencast
                .select_sources(session, build_opts(cursor_mode))
                .await
                .with_context(|| format!("select ScreenCast sources for {label}"))?;
        } else {
            return Err(err).with_context(|| format!("select ScreenCast sources for {label}"));
        }
    }
    info!(generation = gen, ?cursor_mode, "{label}: selected Wayland cursor mode");
    Ok(cursor_mode == CursorMode::Metadata)
}

fn handle_portal_token_after_start(
    response_token: Option<&str>,
    token_path: Option<&PathBuf>,
    saved_token_present: bool,
    allow_clear_token: bool,
    unattended: bool,
    failure_kind: Option<PortalStartFailureKind>,
    start_failed: bool,
    label: &str,
) {
    if start_failed {
        if !unattended
            && allow_clear_token
            && saved_token_present
            && failure_kind == Some(PortalStartFailureKind::ConsentRequired)
        {
            if let Some(path) = token_path {
                warn!(path = %path.display(), "clearing stale Wayland {label} restore_token after failed start");
                clear_restore_token(path);
            }
        }
        return;
    }
    if let (Some(new_token), Some(path)) = (response_token, token_path) {
        if let Err(err) = save_restore_token(path, new_token) {
            warn!(error = %err, path = %path.display(), "failed to save Wayland {label} restore_token");
        } else {
            info!(path = %path.display(), "saved Wayland {label} restore_token for silent reconnect");
        }
    }
}

async fn run_portal_start_guarded<I, R, F, Fut>(
    session: &Session<I>,
    unattended: bool,
    has_saved_token: bool,
    label: &str,
    start_fn: F,
) -> Result<R>
where
    I: ashpd::desktop::SessionPortal,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<R>>,
{
    if unattended && !has_saved_token {
        let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
        bail!("missing Wayland {label} restore_token in unattended mode (interactive consent required)");
    }
    if unattended {
        match tokio::time::timeout(UNATTENDED_PORTAL_START_TIMEOUT, start_fn()).await {
            Ok(res) => res,
            Err(_) => {
                let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
                bail!(
                    "unattended {label} portal start timed out waiting for silent restore_token approval"
                );
            }
        }
    } else {
        start_fn().await
    }
}

fn extract_portal_streams(
    streams: &[ashpd::desktop::screencast::Stream],
    label: &str,
) -> Result<Vec<(u32, Option<(u32, u32)>, Option<(i32, i32)>)>> {
    if streams.is_empty() {
        bail!("{label} portal returned no streams");
    }
    Ok(streams
        .iter()
        .map(|s| {
            (
                s.pipe_wire_node_id(),
                s.size().map(|(w, h)| (w.max(1) as u32, h.max(1) as u32)),
                s.position(),
            )
        })
        .collect())
}

fn match_portal_streams_to_monitors(
    streams: &[(u32, Option<(u32, u32)>, Option<(i32, i32)>)],
    mutter: &[WaylandMonitorInfo],
) -> Vec<PortalStreamMeta> {
    let mut used_mutter = vec![false; mutter.len()];
    let mut metas = Vec::with_capacity(streams.len());

    for (idx, &(node_id, portal_size, position)) in streams.iter().enumerate() {
        let mut matched_idx = None;
        if let (Some((px, py)), Some((pw, ph))) = (position, portal_size) {
            matched_idx = mutter.iter().enumerate().position(|(mi, m)| {
                !used_mutter[mi]
                    && m.left == px
                    && m.top == py
                    && m.width == pw
                    && m.height == ph
            });
        }
        if matched_idx.is_none() {
            if let Some((px, py)) = position {
                matched_idx = mutter
                    .iter()
                    .enumerate()
                    .position(|(mi, m)| !used_mutter[mi] && m.left == px && m.top == py);
            }
        }
        if matched_idx.is_none() {
            if let Some((pw, ph)) = portal_size {
                let candidates: Vec<usize> = mutter
                    .iter()
                    .enumerate()
                    .filter(|(mi, m)| !used_mutter[*mi] && m.width == pw && m.height == ph)
                    .map(|(mi, _)| mi)
                    .collect();
                if candidates.len() == 1 {
                    matched_idx = Some(candidates[0]);
                }
            }
        }

        if let Some(mi) = matched_idx {
            used_mutter[mi] = true;
            let m = &mutter[mi];
            let (width, height) = portal_size.unwrap_or((m.width, m.height));
            metas.push(PortalStreamMeta {
                node_id,
                name: m.connector.clone(),
                width,
                height,
                position: position.or(Some((m.left, m.top))),
                is_primary: m.is_primary,
            });
        } else {
            let (width, height) = portal_size.unwrap_or((0, 0));
            metas.push(PortalStreamMeta {
                node_id,
                name: format!("Monitor {}", idx + 1),
                width,
                height,
                position,
                is_primary: false,
            });
        }
    }

    if !metas.is_empty() && !metas.iter().any(|m| m.is_primary) {
        metas[0].is_primary = true;
    }
    metas
}

fn initial_portal_stream_index(streams: &[PortalStreamMeta]) -> usize {
    streams.iter().position(|s| s.is_primary).unwrap_or(0)
}

async fn connect_portal_bundle(
    enable_input: bool,
    gen: u64,
    runtime: &Arc<WaylandRuntime>,
    allow_clear_token: bool,
) -> Result<PortalBundle> {
    let screencast = Screencast::new()
        .await
        .context("connect to org.freedesktop.portal.ScreenCast")?;

    if !enable_input {
        let session = screencast
            .create_session(Default::default())
            .await
            .context("create ScreenCast portal session")?;

        let token_path = default_token_path();
        let saved_token = token_path.as_deref().and_then(load_restore_token);
        if saved_token.is_some() {
            info!(generation = gen, "reusing saved Wayland ScreenCast restore_token");
        }
        let cursor_metadata = select_screencast_sources_with_fallback(
            &screencast,
            &session,
            gen,
            "ScreenCast",
            |mode| {
                let mut opts = SelectSourcesOptions::default()
                    .set_cursor_mode(mode)
                    .set_sources(SourceType::Monitor | SourceType::Window)
                    .set_multiple(true)
                    .set_persist_mode(PersistMode::ExplicitlyRevoked);
                if let Some(ref tok) = saved_token {
                    opts = opts.set_restore_token(tok.as_str());
                }
                opts
            },
        )
        .await?;

        let response = match run_portal_start_guarded(
            &session,
            runtime.unattended,
            saved_token.is_some(),
            "ScreenCast",
            || async {
                screencast
                    .start(&session, None, Default::default())
                    .await
                    .context("start ScreenCast portal prompt")
                    .and_then(|req| req.response().context("read ScreenCast start response"))
            },
        )
        .await
        {
            Ok(resp) => resp,
            Err(err) => {
                let locked = is_gnome_screen_locked().await;
                let kind = classify_portal_start_error(&err, locked);
                handle_portal_token_after_start(
                    None,
                    token_path.as_ref(),
                    saved_token.is_some(),
                    allow_clear_token,
                    runtime.unattended,
                    Some(kind),
                    true,
                    "ScreenCast",
                );
                return Err(err);
            }
        };
        handle_portal_token_after_start(
            response.restore_token(),
            token_path.as_ref(),
            saved_token.is_some(),
            allow_clear_token,
            runtime.unattended,
            None,
            false,
            "ScreenCast",
        );

        let raw_streams = extract_portal_streams(response.streams(), "ScreenCast")?;
        let mutter = list_wayland_monitors().await.unwrap_or_default();
        let mut streams = match_portal_streams_to_monitors(&raw_streams, &mutter);
        let active_index = initial_portal_stream_index(&streams);
        let node_id = streams[active_index].node_id;
        let portal_size = (streams[active_index].width > 0 && streams[active_index].height > 0)
            .then_some((streams[active_index].width, streams[active_index].height));
        let fd = screencast
            .open_pipe_wire_remote(&session, Default::default())
            .await
            .context("open PipeWire remote fd from ScreenCast portal")?;

        let guard = Arc::new(PortalSessionGuard::ScreenCast(session));
        let watcher_cancel = spawn_portal_session_watcher(guard, Arc::clone(runtime), gen);
        let (width, height, pw) = start_pipewire(
            fd,
            node_id,
            portal_size,
            cursor_metadata,
            watcher_cancel,
            Arc::clone(runtime),
            gen,
        )
        .await?;
        streams[active_index].width = width;
        streams[active_index].height = height;
        info!(
            generation = gen,
            stream_count = streams.len(),
            active_index,
            node_id,
            "authorized Wayland ScreenCast streams"
        );
        return Ok(PortalBundle {
            width,
            height,
            streams,
            active_index,
            pw,
            cursor_metadata_active: cursor_metadata,
            input_tx: None,
            clip_set_tx: None,
        });
    }

    let remote_desktop = RemoteDesktop::new()
        .await
        .context("connect to org.freedesktop.portal.RemoteDesktop")?;
    let session = remote_desktop
        .create_session(Default::default())
        .await
        .context("create RemoteDesktop portal session")?;

    let token_path = token_path_for("wayland_rd_restore_token");
    let saved_token = token_path.as_deref().and_then(load_restore_token);

    let mut dev_opts = SelectDevicesOptions::default()
        .set_devices(DeviceType::Keyboard | DeviceType::Pointer)
        .set_persist_mode(PersistMode::ExplicitlyRevoked);
    if let Some(ref tok) = saved_token {
        info!(generation = gen, "reusing saved Wayland RemoteDesktop restore_token");
        dev_opts = dev_opts.set_restore_token(tok.as_str());
    }

    remote_desktop
        .select_devices(&session, dev_opts)
        .await
        .context("select RemoteDesktop devices")?;

    let cursor_metadata = select_screencast_sources_with_fallback(
        &screencast,
        &session,
        gen,
        "RemoteDesktop",
        |mode| {
            SelectSourcesOptions::default()
                .set_cursor_mode(mode)
                .set_sources(SourceType::Monitor | SourceType::Window)
                .set_multiple(true)
                .set_persist_mode(PersistMode::DoNot)
        },
    )
    .await?;

    let clipboard_portal = request_clipboard_for_session(&session, "connect").await;

    let response = match run_portal_start_guarded(
        &session,
        runtime.unattended,
        saved_token.is_some(),
        "RemoteDesktop",
        || async {
            remote_desktop
                .start(&session, None, Default::default())
                .await
                .context("start RemoteDesktop portal prompt")
                .and_then(|req| req.response().context("read RemoteDesktop start response"))
        },
    )
    .await
    {
        Ok(resp) => resp,
        Err(err) => {
            let locked = is_gnome_screen_locked().await;
            let kind = classify_portal_start_error(&err, locked);
            handle_portal_token_after_start(
                None,
                token_path.as_ref(),
                saved_token.is_some(),
                allow_clear_token,
                runtime.unattended,
                Some(kind),
                true,
                "RemoteDesktop",
            );
            return Err(err);
        }
    };
    handle_portal_token_after_start(
        response.restore_token(),
        token_path.as_ref(),
        saved_token.is_some(),
        allow_clear_token,
        runtime.unattended,
        None,
        false,
        "RemoteDesktop",
    );

    let granted_devices = response.devices();
    let clipboard_enabled = response.is_clipboard_enabled();
    let raw_streams = extract_portal_streams(response.streams(), "RemoteDesktop")?;
    let mutter = list_wayland_monitors().await.unwrap_or_default();
    let mut streams = match_portal_streams_to_monitors(&raw_streams, &mutter);
    let active_index = initial_portal_stream_index(&streams);
    let node_id = streams[active_index].node_id;
    let portal_size = (streams[active_index].width > 0 && streams[active_index].height > 0)
        .then_some((streams[active_index].width, streams[active_index].height));
    let fd = screencast
        .open_pipe_wire_remote(&session, Default::default())
        .await
        .context("open PipeWire remote fd from RemoteDesktop session")?;

    let guard = Arc::new(PortalSessionGuard::RemoteDesktop(session));
    let watcher_cancel = spawn_portal_session_watcher(Arc::clone(&guard), Arc::clone(runtime), gen);
    let (width, height, pw) = start_pipewire(
        fd,
        node_id,
        portal_size,
        cursor_metadata,
        watcher_cancel,
        Arc::clone(runtime),
        gen,
    )
    .await?;
    streams[active_index].width = width;
    streams[active_index].height = height;

    info!(
        generation = gen,
        ?granted_devices,
        stream_count = streams.len(),
        active_index,
        node_id,
        width,
        height,
        "Wayland RemoteDesktop input active"
    );
    if !granted_devices.contains(DeviceType::Keyboard) {
        warn!("GNOME RemoteDesktop portal did not grant Keyboard device; remote typing will be ignored");
    }

    let input_tx = spawn_input_worker(
        remote_desktop,
        Arc::clone(&guard),
        Arc::clone(runtime),
        gen,
    );
    let clip_set_tx = match clipboard_portal {
        Some(cb) if clipboard_enabled => match spawn_clipboard_worker(
            cb,
            guard,
            Arc::clone(&runtime.clip_remote),
            runtime.clip_local_tx.clone(),
            runtime.clip_local_img_tx.clone(),
        )
        .await
        {
            Ok(tx) => {
                info!(generation = gen, "Wayland portal clipboard sync active");
                Some(tx)
            }
            Err(err) => {
                warn!(error = %err, "failed to start Wayland clipboard worker");
                None
            }
        },
        Some(_) => {
            warn!(
                generation = gen,
                "Wayland RemoteDesktop portal started with clipboard_enabled=false; re-run 'localdesk authorize-monitors' to grant clipboard sync"
            );
            None
        }
        None => None,
    };

    Ok(PortalBundle {
        width,
        height,
        streams,
        active_index,
        pw,
        cursor_metadata_active: cursor_metadata,
        input_tx: Some(input_tx),
        clip_set_tx,
    })
}

async fn request_clipboard_for_session(
    session: &Session<RemoteDesktop>,
    stage: &str,
) -> Option<Clipboard> {
    match Clipboard::new().await {
        Ok(cb) => match cb.request(session, Default::default()).await {
            Ok(()) => Some(cb),
            Err(err) => {
                warn!(stage, error = %err, "org.freedesktop.portal.Clipboard request failed; clipboard sync disabled");
                None
            }
        },
        Err(err) => {
            warn!(stage, error = %err, "org.freedesktop.portal.Clipboard unavailable; clipboard sync disabled");
            None
        }
    }
}

/// Opens a fresh interactive `xdg-desktop-portal` consent prompt allowing multi-monitor
/// selection and atomically persists the resulting `restore_token` without disturbing
/// any existing token if the user cancels or if no token is returned.
pub async fn authorize_wayland_monitors(enable_input: bool) -> Result<Vec<CaptureMonitor>> {
    let screencast = Screencast::new()
        .await
        .context("connect to org.freedesktop.portal.ScreenCast")?;

    let (streams, new_token, token_path, close_res) = if enable_input {
        let remote_desktop = RemoteDesktop::new()
            .await
            .context("connect to org.freedesktop.portal.RemoteDesktop")?;
        let session = remote_desktop
            .create_session(Default::default())
            .await
            .context("create RemoteDesktop portal session")?;

        let dev_opts = SelectDevicesOptions::default()
            .set_devices(DeviceType::Keyboard | DeviceType::Pointer)
            .set_persist_mode(PersistMode::ExplicitlyRevoked);
        remote_desktop
            .select_devices(&session, dev_opts)
            .await
            .context("select RemoteDesktop devices")?;

        let _cursor_metadata = select_screencast_sources_with_fallback(
            &screencast,
            &session,
            0,
            "RemoteDesktop",
            |mode| {
                SelectSourcesOptions::default()
                    .set_cursor_mode(mode)
                    .set_sources(SourceType::Monitor | SourceType::Window)
                    .set_multiple(true)
                    .set_persist_mode(PersistMode::DoNot)
            },
        )
        .await?;

        let _ = request_clipboard_for_session(&session, "authorize").await;

        let response = remote_desktop
            .start(&session, None, Default::default())
            .await
            .context("start RemoteDesktop portal prompt")?
            .response()
            .context("read RemoteDesktop start response")?;
        let clipboard_enabled = response.is_clipboard_enabled();
        if clipboard_enabled {
            info!(
                clipboard_enabled,
                "Wayland RemoteDesktop authorization granted clipboard access"
            );
        } else {
            warn!(
                clipboard_enabled,
                "Wayland RemoteDesktop authorization did not grant clipboard access"
            );
        }

        let raw_streams = extract_portal_streams(response.streams(), "RemoteDesktop")?;
        let mutter = list_wayland_monitors().await.unwrap_or_default();
        let metas = match_portal_streams_to_monitors(&raw_streams, &mutter);
        let tok = response
            .restore_token()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let close_res = session.close().await;
        (
            metas,
            tok,
            token_path_for("wayland_rd_restore_token"),
            close_res,
        )
    } else {
        let session = screencast
            .create_session(Default::default())
            .await
            .context("create ScreenCast portal session")?;

        let _cursor_metadata = select_screencast_sources_with_fallback(
            &screencast,
            &session,
            0,
            "ScreenCast",
            |mode| {
                SelectSourcesOptions::default()
                    .set_cursor_mode(mode)
                    .set_sources(SourceType::Monitor | SourceType::Window)
                    .set_multiple(true)
                    .set_persist_mode(PersistMode::ExplicitlyRevoked)
            },
        )
        .await?;

        let response = screencast
            .start(&session, None, Default::default())
            .await
            .context("start ScreenCast portal prompt")?
            .response()
            .context("read ScreenCast start response")?;

        let raw_streams = extract_portal_streams(response.streams(), "ScreenCast")?;
        let mutter = list_wayland_monitors().await.unwrap_or_default();
        let metas = match_portal_streams_to_monitors(&raw_streams, &mutter);
        let tok = response
            .restore_token()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let close_res = session.close().await;
        (metas, tok, default_token_path(), close_res)
    };

    if let Err(err) = close_res {
        debug!(error = %err, "closing temporary monitor authorization portal session");
    }

    let tok = new_token.ok_or_else(|| {
        anyhow!("Wayland portal did not return a restore_token; kept existing token unchanged")
    })?;
    let path = token_path.ok_or_else(|| {
        anyhow!("cannot resolve LocalDesk config directory to store restore_token")
    })?;
    save_restore_token(&path, &tok)?;
    info!(
        stream_count = streams.len(),
        path = %path.display(),
        "saved authorized Wayland multi-monitor restore_token"
    );

    Ok(streams
        .into_iter()
        .enumerate()
        .map(|(index, s)| CaptureMonitor {
            index,
            name: s.name,
            width: s.width,
            height: s.height,
            is_primary: s.is_primary,
        })
        .collect())
}

async fn start_pipewire(
    fd: OwnedFd,
    node_id: u32,
    portal_size: Option<(u32, u32)>,
    cursor_metadata: bool,
    watcher_cancel: oneshot::Sender<()>,
    runtime: Arc<WaylandRuntime>,
    gen: u64,
) -> Result<(u32, u32, ActivePipeWireSession)> {
    let (cmd_tx, cmd_rx) = pw::channel::channel::<PwCommand>();
    let (ready_tx, ready_rx) = oneshot::channel::<Result<(u32, u32)>>();

    let latest_bg = Arc::clone(&runtime.latest);
    let runtime_bg = Arc::clone(&runtime);
    let thread = thread::Builder::new()
        .name("localdesk-pw-capture".to_string())
        .spawn(move || {
            run_pipewire_loop(
                fd,
                PwStreamSpec {
                    node_id,
                    portal_size,
                    cursor_metadata,
                    gen,
                },
                latest_bg,
                cmd_rx,
                ready_tx,
                runtime_bg,
            );
        })
        .context("spawn PipeWire capture thread")?;

    let (width, height) = tokio::time::timeout(Duration::from_secs(10), ready_rx)
        .await
        .context("timed out waiting for PipeWire stream format negotiation")?
        .context("PipeWire thread exited before negotiating format")??;

    info!(generation = gen, node_id, width, height, "Wayland PipeWire capture active");

    Ok((
        width,
        height,
        ActivePipeWireSession {
            cmd_tx,
            thread: Some(thread),
            watcher_cancel: Some(watcher_cancel),
        },
    ))
}

const GDM_PASSWORD_SERVICE: &str = "gdm-password";
const GDM_REAUTH_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GdmSignal<'a> {
    SecretInfoQuery(&'a str),
    VerificationComplete(&'a str),
    VerificationFailed(&'a str),
    Problem(&'a str, &'a str),
    ServiceUnavailable(&'a str, &'a str),
    ConversationStopped(&'a str),
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GdmStep {
    WaitMore,
    AnswerPassword,
    Complete,
    Fail(String),
    CancelAndFail(String),
}

#[derive(Debug, Default)]
struct GdmVerifierState {
    answered: bool,
    last_problem: Option<String>,
}

impl GdmVerifierState {
    fn new() -> Self {
        Self::default()
    }

    fn handle_signal(&mut self, sig: GdmSignal<'_>) -> GdmStep {
        match sig {
            GdmSignal::SecretInfoQuery(svc) if svc == GDM_PASSWORD_SERVICE => {
                if !self.answered {
                    self.answered = true;
                    GdmStep::AnswerPassword
                } else {
                    let msg = self
                        .last_problem
                        .clone()
                        .unwrap_or_else(|| "authentication failed (invalid password)".to_string());
                    GdmStep::CancelAndFail(msg)
                }
            }
            GdmSignal::Problem(svc, msg) if svc == GDM_PASSWORD_SERVICE => {
                let cleaned = msg.trim();
                if !cleaned.is_empty() {
                    self.last_problem = Some(cleaned.to_string());
                }
                GdmStep::WaitMore
            }
            GdmSignal::VerificationComplete(svc) if svc == GDM_PASSWORD_SERVICE => GdmStep::Complete,
            GdmSignal::VerificationFailed(svc) if svc == GDM_PASSWORD_SERVICE => {
                let msg = self
                    .last_problem
                    .clone()
                    .unwrap_or_else(|| "authentication failed (invalid password)".to_string());
                GdmStep::Fail(msg)
            }
            GdmSignal::ServiceUnavailable(svc, msg) if svc == GDM_PASSWORD_SERVICE => {
                let cleaned = msg.trim();
                let err = if cleaned.is_empty() {
                    "GDM password verification service is unavailable".to_string()
                } else {
                    cleaned.to_string()
                };
                GdmStep::Fail(err)
            }
            GdmSignal::ConversationStopped(svc) if svc == GDM_PASSWORD_SERVICE => {
                let msg = self
                    .last_problem
                    .clone()
                    .unwrap_or_else(|| "GDM verification conversation stopped".to_string());
                GdmStep::Fail(msg)
            }
            _ => GdmStep::WaitMore,
        }
    }
}

async fn query_gnome_screen_locked() -> Result<bool> {
    let conn = zbus::Connection::session()
        .await
        .context("connect to session D-Bus for ScreenSaver.GetActive")?;
    let proxy = build_uncached_proxy(
        &conn,
        "org.gnome.ScreenSaver",
        "/org/gnome/ScreenSaver",
        "org.gnome.ScreenSaver",
    )
    .await
    .context("connect to org.gnome.ScreenSaver")?;
    proxy
        .call::<_, _, bool>("GetActive", &())
        .await
        .context("call org.gnome.ScreenSaver.GetActive")
}

/// Returns `true` when `org.gnome.ScreenSaver` reports an active lock screen.
pub async fn is_gnome_screen_locked() -> bool {
    query_gnome_screen_locked().await.unwrap_or(false)
}

/// Metadata describing an active Wayland monitor reported by GNOME Mutter DisplayConfig.
#[derive(Debug, Clone, PartialEq)]
pub struct WaylandMonitorInfo {
    pub index: usize,
    pub connector: String,
    pub vendor: String,
    pub product: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: f64,
    pub left: i32,
    pub top: i32,
    pub scale: f64,
    pub is_primary: bool,
}

struct RawMutterMode {
    width: i32,
    height: i32,
    refresh_hz: f64,
    is_current: bool,
}

struct RawMutterMonitor {
    connector: String,
    vendor: String,
    product: String,
    modes: Vec<RawMutterMode>,
}

struct RawLogicalMonitor {
    left: i32,
    top: i32,
    scale: f64,
    is_primary: bool,
    connectors: Vec<String>,
}

fn parse_mutter_monitors(
    monitors: &[RawMutterMonitor],
    logical: &[RawLogicalMonitor],
) -> Vec<WaylandMonitorInfo> {
    let mut result = Vec::with_capacity(monitors.len());
    for (index, mon) in monitors.iter().enumerate() {
        let mode = mon
            .modes
            .iter()
            .find(|m| m.is_current)
            .or_else(|| mon.modes.first());
        let (width, height, refresh_hz) = match mode {
            Some(m) => (m.width.max(0) as u32, m.height.max(0) as u32, m.refresh_hz),
            None => (0, 0, 0.0),
        };
        let log = logical
            .iter()
            .find(|l| l.connectors.iter().any(|c| c == &mon.connector));
        let (left, top, scale, is_primary) = match log {
            Some(l) => (l.left, l.top, l.scale, l.is_primary),
            None => (0, 0, 1.0, false),
        };
        result.push(WaylandMonitorInfo {
            index,
            connector: mon.connector.clone(),
            vendor: mon.vendor.clone(),
            product: mon.product.clone(),
            width,
            height,
            refresh_hz,
            left,
            top,
            scale,
            is_primary,
        });
    }
    result
}

/// Queries active Wayland monitors via `org.gnome.Mutter.DisplayConfig.GetCurrentState`.
pub async fn list_wayland_monitors() -> Result<Vec<WaylandMonitorInfo>> {
    type MutterMode = (
        String,
        i32,
        i32,
        f64,
        f64,
        Vec<f64>,
        HashMap<String, zbus::zvariant::OwnedValue>,
    );
    type MutterMonitor = (
        (String, String, String, String),
        Vec<MutterMode>,
        HashMap<String, zbus::zvariant::OwnedValue>,
    );
    type MutterLogicalMonitor = (
        i32,
        i32,
        f64,
        u32,
        bool,
        Vec<(String, String, String, String)>,
        HashMap<String, zbus::zvariant::OwnedValue>,
    );
    type MutterDisplayState = (
        u32,
        Vec<MutterMonitor>,
        Vec<MutterLogicalMonitor>,
        HashMap<String, zbus::zvariant::OwnedValue>,
    );

    let conn = zbus::Connection::session()
        .await
        .context("connect to session D-Bus for DisplayConfig")?;
    let reply = conn
        .call_method(
            Some("org.gnome.Mutter.DisplayConfig"),
            "/org/gnome/Mutter/DisplayConfig",
            Some("org.gnome.Mutter.DisplayConfig"),
            "GetCurrentState",
            &(),
        )
        .await
        .context("call org.gnome.Mutter.DisplayConfig.GetCurrentState")?;
    let (_serial, raw_monitors, raw_logical, _props): MutterDisplayState = reply
        .body()
        .deserialize()
        .context("deserialize Mutter DisplayConfig.GetCurrentState")?;

    let monitors: Vec<RawMutterMonitor> = raw_monitors
        .into_iter()
        .map(|((connector, vendor, product, _serial), modes, _props)| RawMutterMonitor {
            connector,
            vendor,
            product,
            modes: modes
                .into_iter()
                .map(|(_id, width, height, refresh_hz, _pref, _scales, mprops)| {
                    let is_current = mprops
                        .get("is-current")
                        .and_then(|v| v.downcast_ref::<bool>().ok())
                        .unwrap_or(false);
                    RawMutterMode {
                        width,
                        height,
                        refresh_hz,
                        is_current,
                    }
                })
                .collect(),
        })
        .collect();

    let logical: Vec<RawLogicalMonitor> = raw_logical
        .into_iter()
        .map(
            |(left, top, scale, _transform, is_primary, attached, _props)| RawLogicalMonitor {
                left,
                top,
                scale,
                is_primary,
                connectors: attached.into_iter().map(|(c, _, _, _)| c).collect(),
            },
        )
        .collect();

    Ok(parse_mutter_monitors(&monitors, &logical))
}

/// Removes saved Wayland portal `restore_token` files so the next host session
/// opens the GNOME portal monitor picker (`--monitor reselect`).
pub fn clear_wayland_restore_tokens() -> Result<usize> {
    let mut removed = 0usize;
    for filename in ["wayland_rd_restore_token", "wayland_restore_token"] {
        if let Some(path) = token_path_for(filename) {
            if path.exists() {
                fs::remove_file(&path).with_context(|| {
                    format!("remove saved Wayland restore token {}", path.display())
                })?;
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// Returns `true` when `org.gnome.DisplayManager` is reachable on the system bus.
pub async fn can_unlock_via_gdm() -> bool {
    let Ok(conn) = zbus::Connection::system().await else {
        return false;
    };
    conn.call_method(
        Some("org.gnome.DisplayManager"),
        "/org/gnome/DisplayManager/Manager",
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &("org.gnome.DisplayManager.Manager", "Version"),
    )
    .await
    .is_ok()
}

/// Parsed `[daemon]` AutomaticLogin settings from `/etc/gdm3/custom.conf` or `/etc/gdm/custom.conf`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GdmAutoLoginConfig {
    pub enabled: bool,
    pub user: Option<String>,
}

/// Parses GDM's `custom.conf` `[daemon]` section for `AutomaticLoginEnable` and `AutomaticLogin`.
pub fn parse_gdm_autologin_conf(contents: &str) -> GdmAutoLoginConfig {
    let mut cfg = GdmAutoLoginConfig::default();
    let mut in_daemon = false;
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_daemon = line[1..line.len() - 1].trim().eq_ignore_ascii_case("daemon");
            continue;
        }
        if !in_daemon {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.split('#').next().unwrap_or("").trim();
        if key.eq_ignore_ascii_case("AutomaticLoginEnable") {
            cfg.enabled = matches!(val.to_ascii_lowercase().as_str(), "true" | "1" | "yes");
        } else if key.eq_ignore_ascii_case("AutomaticLogin") && !val.is_empty() {
            cfg.user = Some(val.to_string());
        }
    }
    cfg
}

/// Read-only status of a saved Wayland portal `restore_token` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenFileStatus {
    pub path: Option<PathBuf>,
    pub exists: bool,
    pub non_empty: bool,
    pub mode_0600_ok: bool,
}

/// Read-only Wayland unattended readiness report used by `localdesk doctor`.
#[derive(Debug, Clone)]
pub struct WaylandDoctorReport {
    pub session_type: Option<String>,
    pub wayland_display: Option<String>,
    pub rd_token: TokenFileStatus,
    pub sc_token: TokenFileStatus,
    pub portal_reachable: bool,
    pub screen_locked: Option<bool>,
    pub can_unlock_gdm: bool,
    pub monitors: std::result::Result<Vec<WaylandMonitorInfo>, String>,
    pub gdm_conf_path: Option<PathBuf>,
    pub gdm_autologin: Option<GdmAutoLoginConfig>,
    pub current_user: Option<String>,
    pub host_service_enabled: Option<String>,
    pub host_service_active: Option<String>,
    pub autolock_service_enabled: Option<String>,
}

fn inspect_token_file(filename: &str) -> TokenFileStatus {
    let path = token_path_for(filename);
    let Some(ref p) = path else {
        return TokenFileStatus {
            path: None,
            exists: false,
            non_empty: false,
            mode_0600_ok: false,
        };
    };
    let exists = p.exists();
    let non_empty = load_restore_token(p).is_some();
    #[cfg(unix)]
    let mode_0600_ok = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(p)
            .map(|m| (m.permissions().mode() & 0o777) == 0o600)
            .unwrap_or(false)
    };
    #[cfg(not(unix))]
    let mode_0600_ok = exists;

    TokenFileStatus {
        path,
        exists,
        non_empty,
        mode_0600_ok,
    }
}

async fn query_portal_reachable() -> bool {
    let Ok(conn) = zbus::Connection::session().await else {
        return false;
    };
    conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &("org.freedesktop.portal.Desktop",),
    )
    .await
    .and_then(|msg| msg.body().deserialize::<bool>())
    .unwrap_or(false)
}

async fn query_screen_locked_opt() -> Option<bool> {
    let conn = zbus::Connection::session().await.ok()?;
    let proxy = build_uncached_proxy(
        &conn,
        "org.gnome.ScreenSaver",
        "/org/gnome/ScreenSaver",
        "org.gnome.ScreenSaver",
    )
    .await
    .ok()?;
    proxy.call::<_, _, bool>("GetActive", &()).await.ok()
}

async fn query_systemctl_user(args: &[&str]) -> Option<String> {
    let out = tokio::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !stdout.is_empty() {
        Some(stdout)
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if stderr.is_empty() {
            None
        } else {
            Some(stderr)
        }
    }
}

/// Inspects the local Linux GNOME Wayland environment for unattended readiness without modifying state.
pub async fn inspect_wayland_unattended_readiness() -> WaylandDoctorReport {
    let session_type = std::env::var("XDG_SESSION_TYPE")
        .ok()
        .filter(|s| !s.is_empty());
    let wayland_display = std::env::var("WAYLAND_DISPLAY")
        .ok()
        .filter(|s| !s.is_empty());
    let rd_token = inspect_token_file("wayland_rd_restore_token");
    let sc_token = inspect_token_file("wayland_restore_token");

    let (
        portal_reachable,
        screen_locked,
        can_unlock_gdm,
        monitors_res,
        host_service_enabled,
        host_service_active,
        autolock_service_enabled,
    ) = tokio::join!(
        query_portal_reachable(),
        query_screen_locked_opt(),
        can_unlock_via_gdm(),
        list_wayland_monitors(),
        query_systemctl_user(&["is-enabled", "localdesk-host.service"]),
        query_systemctl_user(&["is-active", "localdesk-host.service"]),
        query_systemctl_user(&["is-enabled", "localdesk-autolock.service"]),
    );

    let monitors = monitors_res.map_err(|e| format!("{e:#}"));
    let mut gdm_conf_path = None;
    let mut gdm_autologin = None;
    for candidate in ["/etc/gdm3/custom.conf", "/etc/gdm/custom.conf"] {
        let path = PathBuf::from(candidate);
        if path.exists() {
            gdm_conf_path = Some(path.clone());
            if let Ok(contents) = fs::read_to_string(&path) {
                gdm_autologin = Some(parse_gdm_autologin_conf(&contents));
            }
            break;
        }
    }
    let current_user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok()
        .filter(|s| !s.is_empty());

    WaylandDoctorReport {
        session_type,
        wayland_display,
        rd_token,
        sc_token,
        portal_reachable,
        screen_locked,
        can_unlock_gdm,
        monitors,
        gdm_conf_path,
        gdm_autologin,
        current_user,
        host_service_enabled,
        host_service_active,
        autolock_service_enabled,
    }
}

fn parse_cgroup_session_id(cgroup_contents: &str) -> Option<String> {
    for line in cgroup_contents.lines() {
        let Some((_, path)) = line.rsplit_once(':') else {
            continue;
        };
        if path.contains("user@") {
            return None;
        }
        for segment in path.split('/') {
            if let Some(rest) = segment
                .strip_prefix("session-")
                .and_then(|s| s.strip_suffix(".scope"))
            {
                if !rest.is_empty() {
                    return Some(rest.to_string());
                }
            }
        }
    }
    None
}

fn should_hop_to_user_manager(current_session: Option<&str>, display_session: Option<&str>) -> bool {
    match (current_session, display_session) {
        (None, _) => false,
        (Some(cur), Some(disp)) => cur != disp,
        (Some(_), None) => true,
    }
}

async fn query_login1_display_session_id() -> Option<String> {
    let conn = zbus::Connection::system().await.ok()?;
    let reply = conn
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1/user/self",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.login1.User", "Display"),
        )
        .await
        .ok()?;
    let val: zbus::zvariant::OwnedValue = reply.body().deserialize().ok()?;
    let (session_id, _path) =
        <(String, zbus::zvariant::OwnedObjectPath)>::try_from(val).ok()?;
    if session_id.is_empty() {
        None
    } else {
        Some(session_id)
    }
}

/// Returns `true` when this process is bound to a non-graphical logind session
/// (e.g. an SSH `session-*.scope`), so GDM `OpenReauthenticationChannel` must
/// be invoked from `systemd --user` to target the user's graphical session.
pub async fn needs_user_manager_hop() -> bool {
    if std::env::var_os("LOCALDESK_FORCE_GDM_HOP").is_some() {
        return true;
    }
    let Ok(cgroup) = fs::read_to_string("/proc/self/cgroup") else {
        return false;
    };
    let Some(current) = parse_cgroup_session_id(&cgroup) else {
        return false;
    };
    let display = query_login1_display_session_id().await;
    should_hop_to_user_manager(Some(&current), display.as_deref())
}

/// Unlocks the active GNOME user session via GDM's unprivileged P2P D-Bus
/// reauthentication channel (`OpenReauthenticationChannel` -> `gdm-password`),
/// routing through `systemd-run --user` when the Host runs in a non-graphical
/// logind session scope (such as an SSH PTY).
pub async fn unlock_via_gdm(password: &str) -> Result<()> {
    if needs_user_manager_hop().await {
        info!(
            "host is running in a non-graphical logind session; delegating GDM unlock to systemd --user manager"
        );
        match unlock_via_gdm_via_systemd_run(password).await {
            Ok(()) => return Ok(()),
            Err(err) => {
                let not_found = err.chain().any(|cause| {
                    cause
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
                });
                if not_found {
                    warn!(
                        error = %err,
                        "systemd-run unavailable; falling back to direct GDM reauthentication"
                    );
                    return unlock_via_gdm_direct(password).await;
                }
                return Err(err);
            }
        }
    }
    unlock_via_gdm_direct(password).await
}

async fn unlock_via_gdm_via_systemd_run(password: &str) -> Result<()> {
    let exe = std::env::current_exe()
        .context("resolve current executable for systemd-run GDM unlock helper")?;
    let mut payload = Vec::with_capacity(password.len() + 1);
    payload.extend_from_slice(password.as_bytes());
    payload.push(b'\n');

    tokio::task::spawn_blocking(move || {
        let mut child = std::process::Command::new("systemd-run")
            .args(["--user", "--quiet", "--wait", "--pipe", "--collect", "--"])
            .arg(&exe)
            .arg("__gdm-unlock-helper")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawn systemd-run --user for GDM unlock helper")?;

        let write_res = if let Some(mut stdin) = child.stdin.take() {
            let res = stdin.write_all(&payload).and_then(|_| stdin.flush());
            drop(stdin);
            res
        } else {
            Ok(())
        };
        payload.fill(0);
        compiler_fence(Ordering::SeqCst);

        if let Err(err) = write_res {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err).context("write password to systemd-run GDM unlock helper");
        }

        let start = std::time::Instant::now();
        let timeout = Duration::from_secs(22);
        let status = loop {
            match child
                .try_wait()
                .context("poll systemd-run GDM unlock helper")?
            {
                Some(status) => break status,
                None if start.elapsed() >= timeout => {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("systemd-run GDM unlock helper timed out");
                }
                None => thread::sleep(Duration::from_millis(50)),
            }
        };

        if status.success() {
            return Ok(());
        }

        let mut stderr_buf = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_string(&mut stderr_buf);
        }
        let msg = stderr_buf.trim();
        if msg.is_empty() {
            bail!("GDM unlock helper failed with status {status}");
        }
        bail!("{msg}")
    })
    .await
    .context("join systemd-run GDM unlock helper task")?
}

/// Directly performs GDM P2P D-Bus reauthentication from the current process
/// and verifies that GNOME ScreenSaver actually transitions to unlocked.
pub async fn unlock_via_gdm_direct(password: &str) -> Result<()> {
    let username = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_default()
        .trim()
        .to_string();
    if username.is_empty() {
        bail!("cannot determine current Linux username for GDM reauthentication");
    }

    let sys_conn = zbus::Connection::system()
        .await
        .context("connect to system D-Bus for GDM unlock")?;
    let mgr_proxy = build_uncached_proxy(
        &sys_conn,
        "org.gnome.DisplayManager",
        "/org/gnome/DisplayManager/Manager",
        "org.gnome.DisplayManager.Manager",
    )
    .await
    .context("connect to org.gnome.DisplayManager.Manager")?;

    let address: String = mgr_proxy
        .call("OpenReauthenticationChannel", &(username.as_str(),))
        .await
        .context("call GDM OpenReauthenticationChannel")?;

    let p2p_conn = zbus::connection::Builder::address(address.as_str())
        .context("parse GDM reauthentication socket address")?
        .p2p()
        .build()
        .await
        .context("connect to GDM P2P reauthentication channel")?;

    // Subscribe to all P2P messages BEFORE calling BeginVerificationForUser so
    // an immediate SecretInfoQuery / VerificationFailed signal cannot be missed.
    let mut stream = zbus::MessageStream::from(&p2p_conn);
    p2p_conn
        .call_method(
            None::<&str>,
            "/org/gnome/DisplayManager/Session",
            Some("org.gnome.DisplayManager.UserVerifier"),
            "BeginVerificationForUser",
            &(GDM_PASSWORD_SERVICE, username.as_str()),
        )
        .await
        .context("call GDM UserVerifier.BeginVerificationForUser")?;

    let outcome = tokio::time::timeout(GDM_REAUTH_TIMEOUT, async {
        let mut state = GdmVerifierState::new();
        while let Some(item) = stream.next().await {
            let msg = item.context("read GDM P2P D-Bus message")?;
            let header = msg.header();
            if header.message_type() != zbus::message::Type::Signal {
                continue;
            }
            if header.interface().map(|i| i.as_str())
                != Some("org.gnome.DisplayManager.UserVerifier")
            {
                continue;
            }
            let member = header.member().map(|m| m.as_str());
            let step = match member {
                Some("SecretInfoQuery") => {
                    let (svc, _query): (String, String) = msg
                        .body()
                        .deserialize()
                        .context("decode SecretInfoQuery")?;
                    state.handle_signal(GdmSignal::SecretInfoQuery(&svc))
                }
                Some("VerificationComplete") => {
                    let (svc,): (String,) = msg
                        .body()
                        .deserialize()
                        .context("decode VerificationComplete")?;
                    state.handle_signal(GdmSignal::VerificationComplete(&svc))
                }
                Some("VerificationFailed") => {
                    let (svc,): (String,) = msg
                        .body()
                        .deserialize()
                        .context("decode VerificationFailed")?;
                    state.handle_signal(GdmSignal::VerificationFailed(&svc))
                }
                Some("Problem") => {
                    let (svc, text): (String, String) =
                        msg.body().deserialize().context("decode Problem")?;
                    state.handle_signal(GdmSignal::Problem(&svc, &text))
                }
                Some("ServiceUnavailable") => {
                    let (svc, text): (String, String) = msg
                        .body()
                        .deserialize()
                        .context("decode ServiceUnavailable")?;
                    state.handle_signal(GdmSignal::ServiceUnavailable(&svc, &text))
                }
                Some("ConversationStopped") => {
                    let (svc,): (String,) = msg
                        .body()
                        .deserialize()
                        .context("decode ConversationStopped")?;
                    state.handle_signal(GdmSignal::ConversationStopped(&svc))
                }
                _ => state.handle_signal(GdmSignal::Other),
            };

            match step {
                GdmStep::WaitMore => {}
                GdmStep::AnswerPassword => {
                    p2p_conn
                        .call_method(
                            None::<&str>,
                            "/org/gnome/DisplayManager/Session",
                            Some("org.gnome.DisplayManager.UserVerifier"),
                            "AnswerQuery",
                            &(GDM_PASSWORD_SERVICE, password),
                        )
                        .await
                        .context("call GDM UserVerifier.AnswerQuery")?;
                }
                GdmStep::Complete => {
                    return confirm_screen_unlocked_with(
                        50,
                        Duration::from_millis(100),
                        query_gnome_screen_locked,
                    )
                    .await;
                }
                GdmStep::Fail(reason) => bail!("{reason}"),
                GdmStep::CancelAndFail(reason) => {
                    let _ = cancel_gdm_verifier(&p2p_conn).await;
                    bail!("{reason}");
                }
            }
        }
        bail!("GDM reauthentication stream closed unexpectedly")
    })
    .await;

    match outcome {
        Ok(res) => res,
        Err(_) => {
            let _ = tokio::time::timeout(Duration::from_millis(500), cancel_gdm_verifier(&p2p_conn))
                .await;
            bail!("GDM reauthentication timed out after 15s")
        }
    }
}

async fn confirm_screen_unlocked_with<F, Fut>(
    max_polls: usize,
    poll_interval: Duration,
    mut query_locked: F,
) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    for _ in 0..max_polls {
        if matches!(query_locked().await, Ok(false)) {
            return Ok(());
        }
        tokio::time::sleep(poll_interval).await;
    }
    bail!(
        "GDM reauthentication completed, but GNOME screen remained locked (host may be in a non-graphical logind session)"
    );
}

async fn cancel_gdm_verifier(p2p_conn: &zbus::Connection) -> Result<()> {
    p2p_conn
        .call_method(
            None::<&str>,
            "/org/gnome/DisplayManager/Session",
            Some("org.gnome.DisplayManager.UserVerifier"),
            "Cancel",
            &(),
        )
        .await?;
    Ok(())
}

fn enter_standby(runtime: &WaylandRuntime, state: CaptureAvailabilityState, reason: &str) {
    if runtime.width.load(Ordering::Acquire) == 0 {
        runtime.width.store(1920, Ordering::Release);
    }
    if runtime.height.load(Ordering::Acquire) == 0 {
        runtime.height.store(1080, Ordering::Release);
    }
    runtime.available.store(false, Ordering::Release);
    runtime.set_availability_state(state);
    warn!(state = state.as_str(), reason, "starting Wayland Host in standby mode");
    runtime.recovery_notify.notify_one();
}

async fn handle_startup_portal_error(
    runtime: &WaylandRuntime,
    unattended: bool,
    err: anyhow::Error,
) -> Result<()> {
    let screen_locked = is_gnome_screen_locked().await;
    let kind = classify_portal_start_error(&err, screen_locked);
    let err_chain = format!("{err:#}");
    match kind {
        PortalStartFailureKind::Locked => {
            enter_standby(
                runtime,
                CaptureAvailabilityState::Locked,
                &format!("GNOME screen is locked at startup ({err_chain})"),
            );
            Ok(())
        }
        PortalStartFailureKind::Transient if unattended => {
            enter_standby(
                runtime,
                CaptureAvailabilityState::PortalNotReady,
                &format!("Wayland portal/PipeWire not ready in unattended mode ({err_chain})"),
            );
            Ok(())
        }
        PortalStartFailureKind::ConsentRequired if unattended => {
            enter_standby(
                runtime,
                CaptureAvailabilityState::ConsentRequired,
                &format!(
                    "Wayland restore_token missing or requires interactive consent; run `localdesk host` interactively once in the desktop session ({err_chain})"
                ),
            );
            Ok(())
        }
        _ => Err(err),
    }
}

impl WaylandPipeWireCapturer {
    /// Connects a screen-only Wayland ScreenCast + PipeWire session capped at `max_fps`.
    pub async fn connect_with_fps_async(max_fps: u32) -> Result<Self> {
        Self::connect_with_options_async(WaylandConnectOptions::new(max_fps)).await
    }

    /// Connects a screen-only Wayland ScreenCast + PipeWire session with explicit options.
    pub async fn connect_with_options_async(opts: WaylandConnectOptions) -> Result<Self> {
        let inhibitor = WaylandIdleInhibitor::acquire().await;
        let (clip_local_tx, _clip_local_rx) = mpsc::unbounded_channel();
        let (clip_local_img_tx, _clip_local_img_rx) = mpsc::unbounded_channel();
        let runtime =
            WaylandRuntime::new(false, opts, inhibitor, clip_local_tx, clip_local_img_tx);

        if is_gnome_screen_locked().await {
            enter_standby(
                &runtime,
                CaptureAvailabilityState::Locked,
                "GNOME screen is locked at startup; skipping portal prompt until unlocked",
            );
        } else {
            match connect_portal_bundle(false, 1, &runtime, !opts.unattended).await {
                Ok(bundle) => runtime.install_bundle(1, bundle),
                Err(err) => handle_startup_portal_error(&runtime, opts.unattended, err).await?,
            }
        }

        let recovery_task = tokio::spawn(run_recovery_loop(Arc::clone(&runtime)));
        let sleep_watcher_task = spawn_logind_sleep_watcher(Arc::clone(&runtime));
        Ok(Self {
            runtime,
            recovery_task: Some(recovery_task),
            sleep_watcher_task: Some(sleep_watcher_task),
        })
    }

    /// Connects a merged `RemoteDesktop + ScreenCast + Clipboard` portal session capped at `max_fps`.
    pub async fn connect_remote_desktop_with_clipboard_and_fps_async(
        max_fps: u32,
    ) -> Result<(Self, WaylandInputInjector, Option<WaylandClipboard>)> {
        Self::connect_remote_desktop_with_clipboard_with_options_async(WaylandConnectOptions::new(
            max_fps,
        ))
        .await
    }

    /// Connects a merged `RemoteDesktop + ScreenCast + Clipboard` portal session with explicit options.
    pub async fn connect_remote_desktop_with_clipboard_with_options_async(
        opts: WaylandConnectOptions,
    ) -> Result<(Self, WaylandInputInjector, Option<WaylandClipboard>)> {
        let inhibitor = WaylandIdleInhibitor::acquire().await;
        let (clip_local_tx, clip_local_rx) = mpsc::unbounded_channel();
        let (clip_local_img_tx, clip_local_img_rx) = mpsc::unbounded_channel();
        let runtime =
            WaylandRuntime::new(true, opts, inhibitor, clip_local_tx, clip_local_img_tx);

        let has_clip = if is_gnome_screen_locked().await {
            enter_standby(
                &runtime,
                CaptureAvailabilityState::Locked,
                "GNOME screen is locked at startup; skipping portal prompt until unlocked",
            );
            true
        } else {
            match connect_portal_bundle(true, 1, &runtime, !opts.unattended).await {
                Ok(bundle) => {
                    let clip_active = bundle.clip_set_tx.is_some();
                    runtime.install_bundle(1, bundle);
                    clip_active
                }
                Err(err) => {
                    handle_startup_portal_error(&runtime, opts.unattended, err).await?;
                    true
                }
            }
        };

        let recovery_task = tokio::spawn(run_recovery_loop(Arc::clone(&runtime)));
        let sleep_watcher_task = spawn_logind_sleep_watcher(Arc::clone(&runtime));
        let capturer = Self {
            runtime: Arc::clone(&runtime),
            recovery_task: Some(recovery_task),
            sleep_watcher_task: Some(sleep_watcher_task),
        };
        let injector = WaylandInputInjector::new(Arc::clone(&runtime));
        let clipboard = if has_clip {
            Some(WaylandClipboard {
                runtime,
                local_rx: clip_local_rx,
                local_img_rx: clip_local_img_rx,
            })
        } else {
            None
        };
        Ok((capturer, injector, clipboard))
    }
}

impl ScreenCapturer for WaylandPipeWireCapturer {
    fn resolution(&self) -> (u32, u32) {
        (
            self.runtime.width.load(Ordering::Acquire),
            self.runtime.height.load(Ordering::Acquire),
        )
    }

    fn monitors(&self) -> (Vec<CaptureMonitor>, usize) {
        let streams = self
            .runtime
            .portal_streams
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        if streams.is_empty() {
            let (width, height) = self.resolution();
            return (
                vec![CaptureMonitor {
                    index: 0,
                    name: "Wayland Display".to_string(),
                    width: width.max(1),
                    height: height.max(1),
                    is_primary: true,
                }],
                0,
            );
        }
        let active = self
            .runtime
            .active_monitor_index
            .load(Ordering::Acquire)
            .min(streams.len() - 1);
        let list = streams
            .into_iter()
            .enumerate()
            .map(|(index, s)| CaptureMonitor {
                index,
                name: s.name,
                width: s.width.max(1),
                height: s.height.max(1),
                is_primary: s.is_primary,
            })
            .collect();
        (list, active)
    }

    fn switch_monitor(&mut self, index: usize) -> Result<bool> {
        if !self.is_available() {
            bail!("Wayland capture session unavailable during monitor switch");
        }
        let (target, prev_idx, prev_stream) = {
            let streams = self
                .runtime
                .portal_streams
                .lock()
                .map_err(|_| anyhow!("portal_streams lock poisoned"))?;
            if index >= streams.len() {
                bail!(
                    "Wayland monitor index {index} out of range (authorized streams={})",
                    streams.len()
                );
            }
            let cur_idx = self.runtime.active_monitor_index.load(Ordering::Acquire);
            if index == cur_idx {
                return Ok(false);
            }
            (streams[index].clone(), cur_idx, streams.get(cur_idx).cloned())
        };

        let cmd_tx = self
            .runtime
            .active_pw
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|pw| pw.cmd_tx.clone()))
            .ok_or_else(|| anyhow!("PipeWire capture session not active"))?;

        let portal_size = (target.width > 0 && target.height > 0)
            .then_some((target.width, target.height));
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        cmd_tx
            .send(PwCommand::SwitchNode {
                node_id: target.node_id,
                portal_size,
                reply_tx,
            })
            .map_err(|_| anyhow!("failed to send SwitchNode command to PipeWire loop"))?;

        match reply_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok((w, h))) => {
                self.runtime
                    .active_node_id
                    .store(target.node_id, Ordering::Release);
                self.runtime
                    .active_monitor_index
                    .store(index, Ordering::Release);
                self.runtime.width.store(w, Ordering::Release);
                self.runtime.height.store(h, Ordering::Release);
                if let Ok(mut streams) = self.runtime.portal_streams.lock() {
                    if let Some(slot) = streams.get_mut(index) {
                        slot.width = w;
                        slot.height = h;
                    }
                }
                info!(
                    monitor_index = index,
                    monitor = %target.name,
                    node_id = target.node_id,
                    width = w,
                    height = h,
                    "switched active Wayland PipeWire monitor node"
                );
                Ok(true)
            }
            Ok(Err(err)) => {
                if let Some(prev) = prev_stream {
                    let prev_size =
                        (prev.width > 0 && prev.height > 0).then_some((prev.width, prev.height));
                    let (rb_tx, rb_rx) = std::sync::mpsc::sync_channel(1);
                    if cmd_tx
                        .send(PwCommand::SwitchNode {
                            node_id: prev.node_id,
                            portal_size: prev_size,
                            reply_tx: rb_tx,
                        })
                        .is_ok()
                    {
                        let _ = rb_rx.recv_timeout(Duration::from_secs(2));
                    }
                    self.runtime
                        .active_monitor_index
                        .store(prev_idx, Ordering::Release);
                    self.runtime
                        .active_node_id
                        .store(prev.node_id, Ordering::Release);
                }
                Err(err).context("PipeWire SwitchNode failed")
            }
            Err(err) => {
                if let Some(prev) = prev_stream {
                    let prev_size =
                        (prev.width > 0 && prev.height > 0).then_some((prev.width, prev.height));
                    let (rb_tx, _rb_rx) = std::sync::mpsc::sync_channel(1);
                    let _ = cmd_tx.send(PwCommand::SwitchNode {
                        node_id: prev.node_id,
                        portal_size: prev_size,
                        reply_tx: rb_tx,
                    });
                    self.runtime
                        .active_monitor_index
                        .store(prev_idx, Ordering::Release);
                    self.runtime
                        .active_node_id
                        .store(prev.node_id, Ordering::Release);
                }
                bail!("timed out waiting for PipeWire SwitchNode to index {index}: {err}")
            }
        }
    }

    fn is_available(&self) -> bool {
        self.runtime.available.load(Ordering::Acquire)
    }

    fn availability_state(&self) -> CaptureAvailabilityState {
        self.runtime.availability_state()
    }

    fn take_cursor_update(&mut self) -> Option<CursorUpdate> {
        if !self.is_available() || !self.runtime.cursor_metadata_active.load(Ordering::Acquire) {
            return None;
        }
        self.runtime
            .cursor_state
            .lock()
            .ok()
            .and_then(|mut g| {
                self.runtime.cursor_pending.store(false, Ordering::Release);
                g.pending.take()
            })
    }

    fn current_cursor_state(&self) -> Option<CursorUpdate> {
        if !self.is_available() || !self.runtime.cursor_metadata_active.load(Ordering::Acquire) {
            return None;
        }
        self.runtime
            .cursor_state
            .lock()
            .ok()
            .and_then(|g| g.current.clone())
    }

    fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        if !self.is_available() {
            return Ok(None);
        }
        let (lock, cvar) = &*self.runtime.latest;
        let mut guard = lock
            .lock()
            .map_err(|_| anyhow!("PipeWire frame mutex poisoned"))?;
        if let Some(frame) = guard.take() {
            return Ok(Some(frame));
        }
        if self.runtime.cursor_pending.load(Ordering::Acquire) {
            return Ok(None);
        }

        let (mut guard, _) = cvar
            .wait_timeout(guard, Duration::from_millis(50))
            .map_err(|_| anyhow!("PipeWire frame mutex poisoned"))?;
        if !self.is_available() {
            *guard = None;
            return Ok(None);
        }
        Ok(guard.take())
    }

    fn recycle_frame_buffer(&mut self, buf: Vec<u8>) {
        if buf.capacity() == 0 {
            return;
        }
        if let Ok(mut pool) = self.runtime.recycled_bufs.lock() {
            push_recycled_frame_buffer(&mut pool, buf, 2);
        }
    }

    fn is_self_paced(&self) -> bool {
        std::env::var("LOCALDESK_PW_PACER").ok().as_deref() != Some("0")
    }

    fn set_capture_active(&mut self, active: bool) -> Result<()> {
        let prev = self.runtime.capture_active.swap(active, Ordering::AcqRel);
        if prev == active {
            return Ok(());
        }
        if !active {
            let (lock, cvar) = &*self.runtime.latest;
            if let Ok(mut guard) = lock.lock() {
                *guard = None;
                cvar.notify_all();
            }
        }
        if let Some(cmd_tx) = self
            .runtime
            .active_pw
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|pw| pw.cmd_tx.clone()))
        {
            let _ = cmd_tx.send(PwCommand::SetActive(active));
        }
        Ok(())
    }
}

impl Drop for WaylandPipeWireCapturer {
    fn drop(&mut self) {
        self.runtime.shutdown.store(true, Ordering::Release);
        if let Ok(mut guard) = self.runtime.idle_inhibitor.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self.runtime.active_input_tx.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self.runtime.active_clip_set_tx.lock() {
            *guard = None;
        }
        if let Some(task) = self.recovery_task.take() {
            task.abort();
        }
        if let Some(task) = self.sleep_watcher_task.take() {
            task.abort();
        }
        self.runtime.recovery_notify.notify_one();
        let (_, cvar) = &*self.runtime.latest;
        cvar.notify_all();
        let thread = self.runtime.active_pw.lock().ok().and_then(|mut g| {
            if let Some(pw) = g.as_mut() {
                pw.trigger_stop();
                pw.take_thread()
            } else {
                None
            }
        });
        if let Some(handle) = thread {
            let _ = handle.join();
        }
    }
}

struct StreamState {
    format: VideoInfoRaw,
    negotiated: bool,
    was_active: bool,
    cursor_metadata: bool,
    enable_dmabuf: bool,
    enable_pacer: bool,
    warned_dmabuf: bool,
    skipped_invalid_frames: u64,
    stream_frames: u64,
    frame_seq: Arc<AtomicU64>,
    pacer: PipeWireFramePacer,
    dmabuf_maps: DmaBufMapCache,
    ready_tx: Option<StreamReadyReply>,
    switched_out: Rc<Cell<bool>>,
    latest: Arc<(Mutex<Option<RawFrame>>, Condvar)>,
    recycled_bufs: Arc<Mutex<Vec<Vec<u8>>>>,
    cursor_pending: Arc<AtomicBool>,
    cursor_state: Arc<Mutex<WaylandCursorState>>,
}

struct ActiveStream {
    // Keep `_listener` declared before `stream` so the listener drops first.
    _listener: pw::stream::StreamListener<StreamState>,
    stream: pw::stream::StreamRc,
    switched_out: Rc<Cell<bool>>,
}

#[derive(Clone, Copy)]
struct PwStreamSpec {
    node_id: u32,
    portal_size: Option<(u32, u32)>,
    cursor_metadata: bool,
    gen: u64,
}

fn connect_active_stream(
    core: &pw::core::CoreRc,
    mainloop: &pw::main_loop::MainLoopRc,
    runtime: &Arc<WaylandRuntime>,
    latest: &Arc<(Mutex<Option<RawFrame>>, Condvar)>,
    spec: PwStreamSpec,
    ready_tx: StreamReadyReply,
) -> Result<ActiveStream> {
    let PwStreamSpec {
        node_id,
        portal_size,
        cursor_metadata,
        gen,
    } = spec;
    let stream = pw::stream::StreamRc::new(
        core.clone(),
        "localdesk-wayland-capture",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
            *pw::keys::NODE_DONT_RECONNECT => "true",
        },
    )
    .context("create PipeWire video stream")?;

    let meta_header_pod_bytes = build_meta_header_param_pod().ok();
    let meta_cursor_pod_bytes = if cursor_metadata {
        Some(build_meta_cursor_param_pod()?)
    } else {
        None
    };
    let meta_damage_pod_bytes = if cursor_metadata {
        Some(build_meta_damage_param_pod()?)
    } else {
        None
    };

    let effective_pw_fps = pipewire_max_fps_for_target(runtime.max_fps);
    let enable_dmabuf = std::env::var("LOCALDESK_PW_DMABUF").ok().as_deref() != Some("0");
    let enable_pacer = std::env::var("LOCALDESK_PW_PACER").ok().as_deref() != Some("0");
    let switched_out = Rc::new(Cell::new(false));

    let state = StreamState {
        format: Default::default(),
        negotiated: false,
        was_active: false,
        cursor_metadata,
        enable_dmabuf,
        enable_pacer,
        warned_dmabuf: false,
        skipped_invalid_frames: 0,
        stream_frames: 0,
        frame_seq: Arc::clone(&runtime.frame_seq),
        pacer: PipeWireFramePacer::new(runtime.max_fps),
        dmabuf_maps: DmaBufMapCache::default(),
        ready_tx: Some(ready_tx),
        switched_out: Rc::clone(&switched_out),
        latest: Arc::clone(latest),
        recycled_bufs: Arc::clone(&runtime.recycled_bufs),
        cursor_pending: Arc::clone(&runtime.cursor_pending),
        cursor_state: Arc::clone(&runtime.cursor_state),
    };

    let rt_state = Arc::clone(runtime);
    let rt_param = Arc::clone(runtime);
    let mainloop_state = mainloop.clone();
    let listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(move |_, user_data, old, new| {
            debug!(generation = gen, node_id, ?old, ?new, "PipeWire stream state changed");
            if user_data.switched_out.get() {
                return;
            }
            if matches!(
                new,
                pw::stream::StreamState::Paused | pw::stream::StreamState::Streaming
            ) {
                user_data.was_active = true;
            }
            let failed = matches!(new, pw::stream::StreamState::Error(_))
                || (user_data.was_active && matches!(new, pw::stream::StreamState::Unconnected));
            if failed {
                let err = anyhow!("PipeWire stream state {old:?} -> {new:?}");
                if let Some(tx) = user_data.ready_tx.take() {
                    let is_sync_switch = tx.is_sync();
                    tx.send(Err(err));
                    if is_sync_switch {
                        return;
                    }
                }
                rt_state.invalidate(gen, &format!("PipeWire stream state {old:?} -> {new:?}"));
                mainloop_state.quit();
            }
        })
        .remove_buffer(|_stream, user_data, pw_buf| {
            if pw_buf.is_null() {
                return;
            }
            // SAFETY: PipeWire guarantees `pw_buf` points to a valid `pw_buffer` for the
            // duration of `remove_buffer`; we only read its descriptor array to unmap cached fds.
            let spa_buf = unsafe { (*pw_buf).buffer };
            if spa_buf.is_null() {
                return;
            }
            let (n_datas, datas_ptr) = unsafe { ((*spa_buf).n_datas as usize, (*spa_buf).datas) };
            if n_datas == 0 || datas_ptr.is_null() {
                return;
            }
            let datas = unsafe { std::slice::from_raw_parts(datas_ptr, n_datas) };
            for d in datas {
                if d.type_ == spa::sys::SPA_DATA_DmaBuf {
                    user_data.dmabuf_maps.remove(d.fd as RawFd);
                }
            }
        })
        .param_changed(move |stream_ref, user_data, id, param| {
            let Some(param) = param else {
                return;
            };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }

            let Ok((media_type, media_subtype)) = spa::param::format_utils::parse_format(param)
            else {
                return;
            };
            if media_type != spa::param::format::MediaType::Video
                || media_subtype != spa::param::format::MediaSubtype::Raw
            {
                return;
            }

            user_data.dmabuf_maps.clear();
            user_data.pacer.reset();

            if let Err(err) = user_data.format.parse(param) {
                warn!(?err, "failed to parse PipeWire VideoInfoRaw");
                return;
            }

            let size = user_data.format.size();
            let w = if size.width > 0 {
                size.width
            } else {
                portal_size.map(|s| s.0).unwrap_or(1920)
            };
            let h = if size.height > 0 {
                size.height
            } else {
                portal_size.map(|s| s.1).unwrap_or(1080)
            };
            rt_param.width.store(w, Ordering::Release);
            rt_param.height.store(h, Ordering::Release);

            let has_modifier =
                (user_data.format.flags().bits() & spa::sys::SPA_VIDEO_FLAG_MODIFIER) != 0;
            let modifier = user_data.format.modifier();
            let allow_dmabuf = user_data.enable_dmabuf && has_modifier && modifier == 0;
            let buffers_pod_bytes = build_buffers_param_pod(allow_dmabuf).ok();

            let mut pods: Vec<&Pod> = Vec::with_capacity(4);
            if let Some(ref b) = buffers_pod_bytes {
                if let Some(p) = Pod::from_bytes(b) {
                    pods.push(p);
                }
            }
            if let Some(ref b) = meta_header_pod_bytes {
                if let Some(p) = Pod::from_bytes(b) {
                    pods.push(p);
                }
            }
            if user_data.cursor_metadata {
                if let Some(ref b) = meta_cursor_pod_bytes {
                    if let Some(p) = Pod::from_bytes(b) {
                        pods.push(p);
                    }
                }
                if let Some(ref b) = meta_damage_pod_bytes {
                    if let Some(p) = Pod::from_bytes(b) {
                        pods.push(p);
                    }
                }
            }
            if !pods.is_empty() {
                if let Err(err) = stream_ref.update_params(&mut pods) {
                    warn!(generation = gen, error = ?err, "failed to negotiate PipeWire Buffers/Meta params");
                }
            }

            user_data.negotiated = true;
            let fr = user_data.format.framerate();
            let max_fr = user_data.format.max_framerate();
            info!(
                node_id,
                width = w,
                height = h,
                format = ?user_data.format.format(),
                has_modifier,
                modifier,
                allow_dmabuf,
                framerate = %format!("{}/{}", fr.num, fr.denom),
                max_framerate = %format!("{}/{}", max_fr.num, max_fr.denom),
                cursor_metadata = user_data.cursor_metadata,
                "PipeWire stream format negotiated"
            );
            if let Some(tx) = user_data.ready_tx.take() {
                tx.send(Ok((w, h)));
                if !rt_param.capture_active.load(Ordering::Acquire) {
                    if let Err(err) = stream_ref.set_active(false) {
                        warn!(generation = gen, error = ?err, "failed to suspend newly negotiated PipeWire stream");
                    }
                }
            }
        })
        .process(|stream, user_data| {
            // Always drain all queued PipeWire buffers so stale frames are
            // returned immediately, while extracting cursor metadata from every buffer
            // in the batch so shape updates are never lost.
            let mut latest_buf = None;
            let mut cursor_updated = false;
            let cur_w = user_data.format.size().width.max(1);
            let cur_h = user_data.format.size().height.max(1);
            while let Some(mut buf) = stream.dequeue_buffer() {
                let mut buf_cursor_updated = false;
                if user_data.negotiated && user_data.cursor_metadata {
                    if let Some(meta_cursor) = buf.find_meta::<spa::buffer::meta::MetaCursor>() {
                        if let Ok(mut guard) = user_data.cursor_state.lock() {
                            if extract_pipewire_cursor_update(
                                meta_cursor,
                                cur_w,
                                cur_h,
                                &mut guard,
                            ) {
                                user_data.cursor_pending.store(true, Ordering::Release);
                                cursor_updated = true;
                                buf_cursor_updated = true;
                            }
                        }
                    }
                }
                if !user_data.negotiated {
                    continue;
                }
                let validity = inspect_pipewire_video_buffer(
                    &mut buf,
                    user_data.stream_frames,
                    user_data.cursor_metadata,
                    buf_cursor_updated,
                );
                if let Some(skip) = select_latest_valid_video_buffer(&mut latest_buf, buf, validity)
                {
                    user_data.skipped_invalid_frames += 1;
                    let skipped = user_data.skipped_invalid_frames;
                    if skipped == 1 || skipped == 25 || skipped == 60 {
                        info!(
                            reason = ?skip.reason,
                            data_type = ?skip.data_type,
                            chunk_size = skip.chunk_size,
                            chunk_flags = skip.chunk_flags,
                            header_flags = ?skip.header_flags,
                            cursor_updated = buf_cursor_updated,
                            skipped_invalid_frames = skipped,
                            "skipped invalid/cursor-only PipeWire buffer"
                        );
                    } else if skipped.is_multiple_of(1000) {
                        debug!(
                            reason = ?skip.reason,
                            data_type = ?skip.data_type,
                            chunk_size = skip.chunk_size,
                            chunk_flags = skip.chunk_flags,
                            header_flags = ?skip.header_flags,
                            cursor_updated = buf_cursor_updated,
                            skipped_invalid_frames = skipped,
                            "skipped invalid/cursor-only PipeWire buffer"
                        );
                    }
                }
            }
            if !user_data.negotiated {
                return;
            }
            let Some(mut buffer) = latest_buf else {
                if cursor_updated {
                    wake_for_cursor_update(&user_data.latest);
                }
                return;
            };

            let datas = buffer.datas_mut();
            if datas.is_empty() {
                if cursor_updated {
                    wake_for_cursor_update(&user_data.latest);
                }
                return;
            }

            // Pace BEFORE copying 8.3 MB of frame data so Mutter's 72 Hz / 144 Hz DMA-BUF
            // stream aligns to the configured target FPS without sitting stale in `latest`.
            if user_data.enable_pacer {
                let now = Instant::now();
                if user_data.stream_frames == 0 {
                    user_data.pacer.reset();
                    let _ = user_data.pacer.should_emit(now);
                } else if !user_data.pacer.should_emit(now) {
                    if cursor_updated {
                        wake_for_cursor_update(&user_data.latest);
                    }
                    return;
                }
            }

            let data = &mut datas[0];
            let data_type = data.type_();
            let chunk_offset = data.chunk().offset() as usize;
            let chunk_size = data.chunk().size() as usize;
            let chunk_stride = data.chunk().stride();
            let width = user_data.format.size().width;
            let height = user_data.format.size().height;
            let sample_seq = user_data.stream_frames;
            let copy_t0 = (sample_seq == 0 || sample_seq == 60).then(Instant::now);

            let (stride, expected_bytes, mut pixels) = if data_type == spa::buffer::DataType::DmaBuf
            {
                let raw_spa = data.as_raw();
                let fd = data.fd();
                let map_offset = raw_spa.mapoffset as usize;
                let maxsize = raw_spa.maxsize as usize;
                let buf_limit = maxsize.max(chunk_offset.saturating_add(chunk_size));
                let Some((stride, expected_bytes)) = validate_pipewire_chunk(
                    width,
                    height,
                    chunk_offset,
                    chunk_size,
                    chunk_stride,
                    buf_limit,
                ) else {
                    if !user_data.warned_dmabuf {
                        user_data.warned_dmabuf = true;
                        warn!(
                            width,
                            height,
                            chunk_offset,
                            chunk_size,
                            chunk_stride,
                            map_offset,
                            maxsize,
                            "DMA-BUF PipeWire chunk failed validation"
                        );
                    }
                    if cursor_updated {
                        wake_for_cursor_update(&user_data.latest);
                    }
                    return;
                };
                let mut pixels = user_data
                    .recycled_bufs
                    .lock()
                    .ok()
                    .and_then(|mut pool| pop_recycled_frame_buffer(&mut pool, expected_bytes))
                    .unwrap_or_else(|| Vec::with_capacity(expected_bytes));
                if let Err(err) = read_dmabuf_linear_cached(
                    &mut user_data.dmabuf_maps,
                    fd,
                    map_offset,
                    chunk_offset,
                    expected_bytes,
                    maxsize,
                    &mut pixels,
                ) {
                    if !user_data.warned_dmabuf {
                        user_data.warned_dmabuf = true;
                        warn!(error = %err, fd, map_offset, chunk_offset, maxsize, "failed to read linear DMA-BUF frame");
                    }
                    if cursor_updated {
                        wake_for_cursor_update(&user_data.latest);
                    }
                    return;
                }
                (stride, expected_bytes, pixels)
            } else {
                let Some(slice) = data.data() else {
                    if cursor_updated {
                        wake_for_cursor_update(&user_data.latest);
                    }
                    return;
                };
                let Some((stride, expected_bytes)) = validate_pipewire_chunk(
                    width,
                    height,
                    chunk_offset,
                    chunk_size,
                    chunk_stride,
                    slice.len(),
                ) else {
                    if cursor_updated {
                        wake_for_cursor_update(&user_data.latest);
                    }
                    return;
                };
                let frame_slice = &slice[chunk_offset..chunk_offset + chunk_size];
                let mut pixels = user_data
                    .recycled_bufs
                    .lock()
                    .ok()
                    .and_then(|mut pool| pop_recycled_frame_buffer(&mut pool, expected_bytes))
                    .unwrap_or_else(|| Vec::with_capacity(expected_bytes));
                pixels.extend_from_slice(&frame_slice[..expected_bytes]);
                (stride, expected_bytes, pixels)
            };

            let pw_fmt = user_data.format.format();
            if pw_fmt == VideoFormat::RGBA || pw_fmt == VideoFormat::RGBx {
                // Convert RGBA/RGBx -> BGRA in place by swapping R and B channels.
                for row in pixels.chunks_exact_mut(stride as usize) {
                    for px in row[..(width as usize * 4)].chunks_exact_mut(4) {
                        px.swap(0, 2);
                    }
                }
            } else if pw_fmt != VideoFormat::BGRA && pw_fmt != VideoFormat::BGRx {
                warn!(?pw_fmt, "unsupported PipeWire pixel format");
                return;
            }

            let frame_seq = user_data.frame_seq.fetch_add(1, Ordering::AcqRel);
            if let Some(t0) = copy_t0 {
                let step = ((expected_bytes / 4) / 64).max(1) * 4;
                let mut non_zero_px = 0usize;
                let (mut sum_b, mut sum_g, mut sum_r) = (0u64, 0u64, 0u64);
                let mut samples = 0u64;
                for px in pixels.chunks_exact(4).step_by((step / 4).max(1)).take(64) {
                    sum_b += u64::from(px[0]);
                    sum_g += u64::from(px[1]);
                    sum_r += u64::from(px[2]);
                    samples += 1;
                    if px[0] != 0 || px[1] != 0 || px[2] != 0 || px[3] != 0 {
                        non_zero_px += 1;
                    }
                }
                let denom = samples.max(1);
                let msg = if sample_seq == 0 {
                    "captured first PipeWire frame"
                } else {
                    "captured PipeWire frame sample"
                };
                info!(
                    seq = frame_seq,
                    stream_frame = sample_seq,
                    ?data_type,
                    copy_us = t0.elapsed().as_micros() as u64,
                    width,
                    height,
                    stride,
                    non_zero_px,
                    mean_b = sum_b / denom,
                    mean_g = sum_g / denom,
                    mean_r = sum_r / denom,
                    cached_maps = user_data.dmabuf_maps.len(),
                    "{msg}"
                );
            }

            let frame = RawFrame {
                seq: frame_seq,
                width,
                height,
                stride,
                format: PixelFormat::Bgra,
                data: pixels,
                dirty_rects: Vec::new(),
                capture_us: unix_now_us(),
            };
            user_data.stream_frames += 1;

            push_latest_frame(&user_data.latest, &user_data.recycled_bufs, frame);
        })
        .register()
        .context("register PipeWire stream listener")?;

    let shm_pod_bytes = build_enum_format_pod(effective_pw_fps)?;
    let dmabuf_pod_bytes = if enable_dmabuf {
        Some(build_enum_format_dmabuf_linear_pod(effective_pw_fps)?)
    } else {
        None
    };
    let mut params: Vec<&Pod> = Vec::with_capacity(2);
    if let Some(ref b) = dmabuf_pod_bytes {
        params.push(
            Pod::from_bytes(b).ok_or_else(|| anyhow!("failed to build DMA-BUF EnumFormat Pod"))?,
        );
    }
    params.push(
        Pod::from_bytes(&shm_pod_bytes)
            .ok_or_else(|| anyhow!("failed to build SPA EnumFormat Pod"))?,
    );

    stream
        .connect(
            spa::utils::Direction::Input,
            Some(node_id),
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        )
        .context("connect PipeWire input stream")?;

    Ok(ActiveStream {
        _listener: listener,
        stream,
        switched_out,
    })
}

fn run_pipewire_loop(
    fd: std::os::fd::OwnedFd,
    spec: PwStreamSpec,
    latest: Arc<(Mutex<Option<RawFrame>>, Condvar)>,
    cmd_rx: pw::channel::Receiver<PwCommand>,
    ready_tx: oneshot::Sender<Result<(u32, u32)>>,
    runtime: Arc<WaylandRuntime>,
) {
    let cursor_metadata = spec.cursor_metadata;
    let gen = spec.gen;
    pw::init();

    let res = (|| -> Result<()> {
        let mainloop =
            pw::main_loop::MainLoopRc::new(None).context("create PipeWire MainLoop")?;
        let context =
            pw::context::ContextRc::new(&mainloop, None).context("create PipeWire Context")?;
        let core = context
            .connect_fd_rc(fd, None)
            .context("connect PipeWire Context to portal fd")?;

        let initial_stream = connect_active_stream(
            &core,
            &mainloop,
            &runtime,
            &latest,
            spec,
            StreamReadyReply::Async(ready_tx),
        )?;
        let active_stream: Rc<RefCell<Option<ActiveStream>>> =
            Rc::new(RefCell::new(Some(initial_stream)));

        let _cmd_listener = cmd_rx.attach(mainloop.loop_(), {
            let mainloop = mainloop.clone();
            let core = core.clone();
            let runtime = Arc::clone(&runtime);
            let latest = Arc::clone(&latest);
            let active_stream = Rc::clone(&active_stream);
            move |cmd| match cmd {
                PwCommand::Quit => {
                    if let Some(prev) = active_stream.borrow_mut().take() {
                        prev.switched_out.set(true);
                        drop(prev);
                    }
                    mainloop.quit();
                }
                PwCommand::SetActive(active) => {
                    if let Some(ref cur) = *active_stream.borrow() {
                        match cur.stream.set_active(active) {
                            Ok(()) => {
                                info!(generation = gen, active, "updated PipeWire capture stream active state");
                            }
                            Err(err) => {
                                warn!(generation = gen, active, error = ?err, "PipeWire stream set_active failed");
                            }
                        }
                    }
                    if !active {
                        let (lock, cvar) = &*latest;
                        if let Ok(mut guard) = lock.lock() {
                            *guard = None;
                            cvar.notify_all();
                        }
                    }
                }
                PwCommand::SwitchNode {
                    node_id,
                    portal_size,
                    reply_tx,
                } => {
                    if let Some(prev) = active_stream.borrow_mut().take() {
                        prev.switched_out.set(true);
                        drop(prev);
                    }
                    let (lock, cvar) = &*latest;
                    if let Ok(mut guard) = lock.lock() {
                        *guard = None;
                        cvar.notify_all();
                    }
                    if let Ok(mut guard) = runtime.cursor_state.lock() {
                        *guard = WaylandCursorState::default();
                        runtime.cursor_pending.store(false, Ordering::Release);
                    }
                    match connect_active_stream(
                        &core,
                        &mainloop,
                        &runtime,
                        &latest,
                        PwStreamSpec {
                            node_id,
                            portal_size,
                            cursor_metadata,
                            gen,
                        },
                        StreamReadyReply::Sync(reply_tx.clone()),
                    ) {
                        Ok(next) => {
                            *active_stream.borrow_mut() = Some(next);
                        }
                        Err(err) => {
                            let _ = reply_tx.send(Err(err));
                        }
                    }
                }
            }
        });

        mainloop.run();
        Ok(())
    })();

    if let Err(err) = res {
        warn!(generation = gen, error = %err, "PipeWire capture loop failed");
    }
    if !runtime.shutdown.load(Ordering::Acquire) {
        runtime.invalidate(gen, "PipeWire mainloop exited");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PipeWireVideoSkipReason {
    MissingData,
    HeaderCorrupted,
    ChunkCorrupted,
    ChunkEmpty,
    ZeroChunkSize,
    ZeroDamage,
}

#[derive(Debug, Clone, Copy)]
struct PipeWireSkipInfo {
    reason: PipeWireVideoSkipReason,
    data_type: Option<spa::buffer::DataType>,
    chunk_size: usize,
    chunk_flags: i32,
    header_flags: Option<u32>,
}

fn classify_pipewire_video_buffer(
    header_flags: Option<u32>,
    chunk_flags: i32,
    chunk_size: usize,
    has_zero_damage: bool,
) -> std::result::Result<(), PipeWireVideoSkipReason> {
    if header_flags.is_some_and(|f| (f & spa::sys::SPA_META_HEADER_FLAG_CORRUPTED) != 0) {
        return Err(PipeWireVideoSkipReason::HeaderCorrupted);
    }
    let cflags = chunk_flags as u32;
    if (cflags & spa::sys::SPA_CHUNK_FLAG_CORRUPTED) != 0 {
        return Err(PipeWireVideoSkipReason::ChunkCorrupted);
    }
    if (cflags & spa::sys::SPA_CHUNK_FLAG_EMPTY) != 0 {
        return Err(PipeWireVideoSkipReason::ChunkEmpty);
    }
    if chunk_size == 0 {
        return Err(PipeWireVideoSkipReason::ZeroChunkSize);
    }
    if has_zero_damage {
        return Err(PipeWireVideoSkipReason::ZeroDamage);
    }
    Ok(())
}

fn select_latest_valid_video_buffer<T, E>(
    slot: &mut Option<T>,
    candidate: T,
    validity: std::result::Result<(), E>,
) -> Option<E> {
    match validity {
        Ok(()) => {
            *slot = Some(candidate);
            None
        }
        Err(err) => {
            drop(candidate);
            Some(err)
        }
    }
}

fn inspect_pipewire_video_buffer(
    buf: &mut pw::buffer::Buffer<'_>,
    stream_frames: u64,
    cursor_metadata: bool,
    cursor_updated: bool,
) -> std::result::Result<(), PipeWireSkipInfo> {
    let header_flags = buf
        .find_meta::<spa::buffer::meta::MetaHeader>()
        .map(|h| h.flags().bits());
    let has_zero_damage = stream_frames > 0
        && cursor_metadata
        && cursor_updated
        && buf
            .find_meta::<spa::buffer::meta::MetaVideoDamage>()
            .is_some_and(|damage| damage.iter().next().is_none());
    let Some(data) = buf.datas_mut().first() else {
        return Err(PipeWireSkipInfo {
            reason: PipeWireVideoSkipReason::MissingData,
            data_type: None,
            chunk_size: 0,
            chunk_flags: 0,
            header_flags,
        });
    };
    let data_type = data.type_();
    let chunk = data.chunk();
    let chunk_flags = chunk.as_raw().flags;
    let chunk_size = chunk.size() as usize;
    classify_pipewire_video_buffer(header_flags, chunk_flags, chunk_size, has_zero_damage).map_err(
        |reason| PipeWireSkipInfo {
            reason,
            data_type: Some(data_type),
            chunk_size,
            chunk_flags,
            header_flags,
        },
    )
}

fn validate_pipewire_chunk(
    width: u32,
    height: u32,
    chunk_offset: usize,
    chunk_size: usize,
    chunk_stride: i32,
    slice_len: usize,
) -> Option<(u32, usize)> {
    if width == 0 || height == 0 || chunk_size == 0 || chunk_stride < 0 {
        return None;
    }
    let chunk_end = chunk_offset.checked_add(chunk_size)?;
    if chunk_end > slice_len {
        return None;
    }
    let min_stride = (width as usize).checked_mul(4)?;
    let stride = if chunk_stride > 0 {
        let s = chunk_stride as usize;
        if s < min_stride {
            return None;
        }
        s
    } else {
        min_stride
    };
    let expected_bytes = stride.checked_mul(height as usize)?;
    if chunk_size < expected_bytes {
        return None;
    }
    Some((u32::try_from(stride).ok()?, expected_bytes))
}

fn wake_for_cursor_update(latest: &(Mutex<Option<RawFrame>>, Condvar)) {
    let _guard = latest.0.lock();
    latest.1.notify_one();
}

fn push_latest_frame(
    latest: &(Mutex<Option<RawFrame>>, Condvar),
    recycled_bufs: &Mutex<Vec<Vec<u8>>>,
    frame: RawFrame,
) {
    let (lock, cvar) = latest;
    let displaced = if let Ok(mut guard) = lock.lock() {
        // Latest-frame drop policy: replace any unconsumed frame so
        // capture queue latency stays near zero.
        let prev = guard.replace(frame);
        cvar.notify_one();
        prev
    } else {
        None
    };
    if let Some(old_frame) = displaced {
        if let Ok(mut pool) = recycled_bufs.lock() {
            push_recycled_frame_buffer(&mut pool, old_frame.data, 2);
        }
    }
}

/// Uses `target_fps` as the PipeWire `maxFramerate` ceiling by default so compositors
/// on high-refresh displays (e.g. `144.003 Hz`) lock onto an exact integer divisor
/// (`48.0 Hz` with zero cadence beat) instead of quantizing to `72 Hz` and introducing
/// deterministic `13.89 ms` frame-skip jitter (`18-22 ms` P95). Set
/// `LOCALDESK_PW_MAX_FPS=<n>` to override the PipeWire ceiling explicitly.
fn pipewire_max_fps_for_target(target_fps: u32) -> u32 {
    let exact = std::env::var("LOCALDESK_PW_EXACT_FPS").ok().as_deref() == Some("1");
    let override_max = std::env::var("LOCALDESK_PW_MAX_FPS")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok());
    pipewire_max_fps_for_target_with(target_fps, exact, override_max)
}

fn pipewire_max_fps_for_target_with(
    target_fps: u32,
    exact: bool,
    override_max: Option<u32>,
) -> u32 {
    let target = target_fps.max(1);
    if exact {
        return target;
    }
    if let Some(custom) = override_max.filter(|&v| v > 0) {
        return custom.max(target);
    }
    target
}

fn build_enum_format_pod(max_fps: u32) -> Result<Vec<u8>> {
    build_enum_format_pod_inner(max_fps, false)
}

fn build_enum_format_dmabuf_linear_pod(max_fps: u32) -> Result<Vec<u8>> {
    build_enum_format_pod_inner(max_fps, true)
}

fn build_enum_format_pod_inner(max_fps: u32, with_linear_modifier: bool) -> Result<Vec<u8>> {
    let max_fps = max_fps.max(1);
    let mut properties = vec![
        spa::pod::Property::new(
            spa::param::format::FormatProperties::MediaType.as_raw(),
            spa::pod::Value::Id(spa::utils::Id(spa::param::format::MediaType::Video.as_raw())),
        ),
        spa::pod::Property::new(
            spa::param::format::FormatProperties::MediaSubtype.as_raw(),
            spa::pod::Value::Id(spa::utils::Id(
                spa::param::format::MediaSubtype::Raw.as_raw(),
            )),
        ),
        spa::pod::Property::new(
            spa::param::format::FormatProperties::VideoFormat.as_raw(),
            spa::pod::Value::Choice(spa::pod::ChoiceValue::Id(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Enum {
                    default: spa::utils::Id(VideoFormat::BGRx.as_raw()),
                    alternatives: vec![
                        spa::utils::Id(VideoFormat::BGRx.as_raw()),
                        spa::utils::Id(VideoFormat::BGRA.as_raw()),
                        spa::utils::Id(VideoFormat::RGBx.as_raw()),
                        spa::utils::Id(VideoFormat::RGBA.as_raw()),
                    ],
                },
            ))),
        ),
        spa::pod::Property::new(
            spa::param::format::FormatProperties::VideoSize.as_raw(),
            spa::pod::Value::Choice(spa::pod::ChoiceValue::Rectangle(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Range {
                    default: spa::utils::Rectangle {
                        width: 1920,
                        height: 1080,
                    },
                    min: spa::utils::Rectangle {
                        width: 1,
                        height: 1,
                    },
                    max: spa::utils::Rectangle {
                        width: 8192,
                        height: 8192,
                    },
                },
            ))),
        ),
        spa::pod::Property::new(
            spa::param::format::FormatProperties::VideoFramerate.as_raw(),
            spa::pod::Value::Choice(spa::pod::ChoiceValue::Fraction(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Range {
                    default: spa::utils::Fraction { num: 0, denom: 1 },
                    min: spa::utils::Fraction { num: 0, denom: 1 },
                    max: spa::utils::Fraction {
                        num: max_fps,
                        denom: 1,
                    },
                },
            ))),
        ),
        spa::pod::Property::new(
            spa::param::format::FormatProperties::VideoMaxFramerate.as_raw(),
            spa::pod::Value::Choice(spa::pod::ChoiceValue::Fraction(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Range {
                    default: spa::utils::Fraction {
                        num: max_fps,
                        denom: 1,
                    },
                    min: spa::utils::Fraction { num: 1, denom: 1 },
                    max: spa::utils::Fraction {
                        num: max_fps,
                        denom: 1,
                    },
                },
            ))),
        ),
    ];
    if with_linear_modifier {
        properties.push(spa::pod::Property::new(
            spa::param::format::FormatProperties::VideoModifier.as_raw(),
            spa::pod::Value::Choice(spa::pod::ChoiceValue::Long(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Enum {
                    default: 0,
                    alternatives: vec![0],
                },
            ))),
        ));
    }
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties,
    };

    let serialized = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|err| anyhow!("serialize SPA EnumFormat Pod: {err:?}"))?
    .0
    .into_inner();
    Ok(serialized)
}

fn build_buffers_param_pod(allow_dmabuf: bool) -> Result<Vec<u8>> {
    let data_types = if allow_dmabuf {
        (1i32 << spa::sys::SPA_DATA_DmaBuf)
            | (1i32 << spa::sys::SPA_DATA_MemFd)
            | (1i32 << spa::sys::SPA_DATA_MemPtr)
    } else {
        (1i32 << spa::sys::SPA_DATA_MemFd) | (1i32 << spa::sys::SPA_DATA_MemPtr)
    };
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties: vec![
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_BUFFERS_buffers,
                spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Range {
                        default: 4,
                        min: 2,
                        max: 8,
                    },
                ))),
            ),
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_BUFFERS_dataType,
                spa::pod::Value::Int(data_types),
            ),
        ],
    };
    let serialized = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|err| anyhow!("serialize SPA Buffers Pod: {err:?}"))?
    .0
    .into_inner();
    Ok(serialized)
}

/// Copies potentially write-combining (WC) memory into cached RAM, using AVX2 non-temporal
/// streaming loads (`vmovntdqa`) over 32-byte-aligned blocks so i915 linear DMA-BUF reads
/// run at DRAM bandwidth rather than uncached scalar speeds.
fn copy_from_wc_memory(src: &[u8], dst: &mut Vec<u8>) {
    dst.clear();
    dst.reserve(src.len());
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability was just checked and all pointer arithmetic stays inside `src`/`dst`.
            unsafe { copy_from_wc_memory_avx2(src, dst) };
            return;
        }
    }
    dst.extend_from_slice(src);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn copy_from_wc_memory_avx2(src: &[u8], dst: &mut Vec<u8>) {
    use std::arch::x86_64::{__m256i, _mm256_storeu_si256, _mm256_stream_load_si256};

    let len = src.len();
    let prefix = (src.as_ptr() as usize).wrapping_neg() & 31;
    let prefix = prefix.min(len);
    dst.extend_from_slice(&src[..prefix]);

    let aligned = &src[prefix..];
    let chunks = aligned.len() / 32;
    if chunks > 0 {
        // SAFETY: `in_ptr` starts on a 32-byte boundary (`(src.as_ptr() + prefix) % 32 == 0`)
        // within `src`, `dst` was reserved for `len` bytes by the caller, and `prefix + chunks * 32 <= len`.
        unsafe {
            let mut in_ptr = aligned.as_ptr() as *const __m256i;
            let mut out_ptr = dst.as_mut_ptr().add(prefix) as *mut __m256i;
            for _ in 0..chunks {
                let v = _mm256_stream_load_si256(in_ptr);
                _mm256_storeu_si256(out_ptr, v);
                in_ptr = in_ptr.add(1);
                out_ptr = out_ptr.add(1);
            }
            dst.set_len(prefix + chunks * 32);
        }
    }

    let tail = &aligned[chunks * 32..];
    if !tail.is_empty() {
        dst.extend_from_slice(tail);
    }
}

/// Phase-accumulating pacer run inside PipeWire `process()` BEFORE DMA-BUF copy so
/// fractional high-refresh streams (e.g. `72.0 Hz` on `144.003 Hz` output) align cleanly
/// to `target_fps` without sitting stale in `latest`.
struct PipeWireFramePacer {
    interval: Duration,
    early_tolerance: Duration,
    next_due: Option<Instant>,
}

impl PipeWireFramePacer {
    fn new(target_fps: u32) -> Self {
        let interval = Duration::from_micros(1_000_000 / u64::from(target_fps.max(1)));
        let early_tolerance = (interval / 10).min(Duration::from_micros(1_500));
        Self {
            interval,
            early_tolerance,
            next_due: None,
        }
    }

    fn should_emit(&mut self, now: Instant) -> bool {
        let Some(due) = self.next_due else {
            self.next_due = Some(now + self.interval);
            return true;
        };
        if now + self.early_tolerance < due {
            return false;
        }
        let advanced = due + self.interval;
        if advanced <= now {
            // Reset anchor after idle periods or slower sources to avoid burst catch-up.
            self.next_due = Some(now + self.interval);
        } else {
            self.next_due = Some(advanced);
        }
        true
    }

    fn reset(&mut self) {
        self.next_due = None;
    }
}

struct CachedDmaBufMap {
    ptr: *mut std::ffi::c_void,
    len: usize,
}

#[derive(Default)]
struct DmaBufMapCache {
    maps: HashMap<RawFd, CachedDmaBufMap>,
}

impl DmaBufMapCache {
    fn len(&self) -> usize {
        self.maps.len()
    }

    fn get_or_map(&mut self, fd: RawFd, map_len: usize) -> Result<(*const u8, usize)> {
        const PROT_READ: i32 = 1;
        const MAP_SHARED: i32 = 1;
        extern "C" {
            fn mmap(
                addr: *mut std::ffi::c_void,
                len: usize,
                prot: i32,
                flags: i32,
                fd: RawFd,
                offset: i64,
            ) -> *mut std::ffi::c_void;
        }

        if let Some(entry) = self.maps.get(&fd) {
            if entry.len >= map_len {
                return Ok((entry.ptr as *const u8, entry.len));
            }
        }
        self.remove(fd);
        if self.maps.len() >= 32 {
            self.clear();
        }
        let ptr = unsafe { mmap(std::ptr::null_mut(), map_len, PROT_READ, MAP_SHARED, fd, 0) };
        if ptr.is_null() || ptr == usize::MAX as *mut std::ffi::c_void {
            bail!(
                "mmap(DMA-BUF fd={fd}, len={map_len}) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        self.maps.insert(fd, CachedDmaBufMap { ptr, len: map_len });
        Ok((ptr as *const u8, map_len))
    }

    fn remove(&mut self, fd: RawFd) {
        extern "C" {
            fn munmap(addr: *mut std::ffi::c_void, len: usize) -> i32;
        }
        if let Some(entry) = self.maps.remove(&fd) {
            if !entry.ptr.is_null() && entry.ptr != usize::MAX as *mut std::ffi::c_void {
                unsafe {
                    let _ = munmap(entry.ptr, entry.len);
                }
            }
        }
    }

    fn clear(&mut self) {
        extern "C" {
            fn munmap(addr: *mut std::ffi::c_void, len: usize) -> i32;
        }
        for (_, entry) in self.maps.drain() {
            if !entry.ptr.is_null() && entry.ptr != usize::MAX as *mut std::ffi::c_void {
                unsafe {
                    let _ = munmap(entry.ptr, entry.len);
                }
            }
        }
    }
}

impl Drop for DmaBufMapCache {
    fn drop(&mut self) {
        self.clear();
    }
}

fn read_dmabuf_linear_cached(
    cache: &mut DmaBufMapCache,
    fd: RawFd,
    map_offset: usize,
    chunk_offset: usize,
    expected_bytes: usize,
    maxsize: usize,
    dst: &mut Vec<u8>,
) -> Result<()> {
    #[repr(C)]
    struct DmaBufSync {
        flags: u64,
    }
    const DMA_BUF_IOCTL_SYNC: usize = 0x4008_6200;
    const DMA_BUF_SYNC_START_READ: u64 = 1;
    const DMA_BUF_SYNC_END_READ: u64 = 5;

    extern "C" {
        fn ioctl(fd: RawFd, request: usize, ...) -> i32;
    }

    struct SyncGuard {
        fd: RawFd,
    }
    impl Drop for SyncGuard {
        fn drop(&mut self) {
            let end = DmaBufSync {
                flags: DMA_BUF_SYNC_END_READ,
            };
            unsafe {
                let _ = ioctl(self.fd, DMA_BUF_IOCTL_SYNC, &end);
            }
        }
    }

    if fd < 0 {
        bail!("invalid DMA-BUF fd {fd}");
    }
    let total_offset = map_offset
        .checked_add(chunk_offset)
        .ok_or_else(|| anyhow!("DMA-BUF offset overflow"))?;
    let need_len = total_offset
        .checked_add(expected_bytes)
        .ok_or_else(|| anyhow!("DMA-BUF byte length overflow"))?;
    let map_len = maxsize.max(need_len);
    if map_len == 0 || need_len > map_len {
        bail!("invalid DMA-BUF map bounds: need={need_len} map_len={map_len}");
    }

    let (ptr, mapped_len) = cache.get_or_map(fd, map_len)?;

    let start = DmaBufSync {
        flags: DMA_BUF_SYNC_START_READ,
    };
    let sync_rc = unsafe { ioctl(fd, DMA_BUF_IOCTL_SYNC, &start) };
    if sync_rc < 0 {
        bail!(
            "DMA_BUF_IOCTL_SYNC(START|READ) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let _sync_guard = SyncGuard { fd };

    // SAFETY: `ptr` is valid for `mapped_len >= map_len >= need_len` readable bytes while cached.
    let mapped = unsafe { std::slice::from_raw_parts(ptr, mapped_len) };
    copy_from_wc_memory(&mapped[total_offset..total_offset + expected_bytes], dst);
    Ok(())
}

fn build_meta_cursor_param_pod() -> Result<Vec<u8>> {
    let hdr = (std::mem::size_of::<spa::sys::spa_meta_cursor>()
        + std::mem::size_of::<spa::sys::spa_meta_bitmap>()) as i32;
    // Allow up to 512x512 RGBA so Mutter's fixed 589,872-byte (384x384x4+48)
    // SPA_META_Cursor buffer intersects cleanly with our negotiated range.
    let max_bytes = hdr + 512 * 512 * 4;
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
        id: spa::param::ParamType::Meta.as_raw(),
        properties: vec![
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_META_type,
                spa::pod::Value::Id(spa::utils::Id(spa::sys::SPA_META_Cursor)),
            ),
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_META_size,
                spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Range {
                        default: hdr + 64 * 64 * 4,
                        min: hdr,
                        max: max_bytes,
                    },
                ))),
            ),
        ],
    };
    let serialized = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|err| anyhow!("serialize SPA MetaCursor Pod: {err:?}"))?
    .0
    .into_inner();
    Ok(serialized)
}

fn build_meta_damage_param_pod() -> Result<Vec<u8>> {
    let region_sz = std::mem::size_of::<spa::sys::spa_meta_region>() as i32;
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
        id: spa::param::ParamType::Meta.as_raw(),
        properties: vec![
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_META_type,
                spa::pod::Value::Id(spa::utils::Id(spa::sys::SPA_META_VideoDamage)),
            ),
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_META_size,
                spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Range {
                        default: region_sz * 16,
                        min: region_sz,
                        max: region_sz * 32,
                    },
                ))),
            ),
        ],
    };
    let serialized = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|err| anyhow!("serialize SPA MetaVideoDamage Pod: {err:?}"))?
    .0
    .into_inner();
    Ok(serialized)
}

fn build_meta_header_param_pod() -> Result<Vec<u8>> {
    let header_sz = std::mem::size_of::<spa::sys::spa_meta_header>() as i32;
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
        id: spa::param::ParamType::Meta.as_raw(),
        properties: vec![
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_META_type,
                spa::pod::Value::Id(spa::utils::Id(spa::sys::SPA_META_Header)),
            ),
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_META_size,
                spa::pod::Value::Int(header_sz),
            ),
        ],
    };
    let serialized = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|err| anyhow!("serialize SPA MetaHeader Pod: {err:?}"))?
    .0
    .into_inner();
    Ok(serialized)
}

fn unpremultiply_rgba(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3];
        if a > 0 && a < 255 {
            let au = u16::from(a);
            for ch in &mut px[..3] {
                *ch = ((u16::from(*ch) * 255 + au / 2) / au).min(255) as u8;
            }
        }
    }
}

fn convert_meta_bitmap_to_rgba(bmp: &spa::buffer::meta::MetaBitmap, cursor: &spa::buffer::meta::MetaCursor) -> Option<CursorBitmap> {
    let w = bmp.size().width;
    let h = bmp.size().height;
    if w == 0 || h == 0 {
        return None;
    }
    if w > MAX_CURSOR_DIM || h > MAX_CURSOR_DIM {
        debug!(width = w, height = h, max = MAX_CURSOR_DIM, "skipping oversized PipeWire cursor bitmap");
        return None;
    }
    let raw = bmp.bitmap_data()?;
    let uw = w as usize;
    let uh = h as usize;
    let stride = bmp.stride().unsigned_abs() as usize;
    if stride < uw * 4 || raw.len() < stride.saturating_mul(uh) {
        return None;
    }
    let out_len = uw.checked_mul(uh)?.checked_mul(4)?;
    if out_len > MAX_CURSOR_IMAGE_BYTES {
        return None;
    }
    let mut rgba = vec![0u8; out_len];
    let fmt = bmp.format();
    for y in 0..uh {
        let src_row = y * stride;
        let dst_row = y * uw * 4;
        for x in 0..uw {
            let sp = src_row + x * 4;
            let dp = dst_row + x * 4;
            match fmt {
                VideoFormat::RGBA => {
                    rgba[dp..dp + 4].copy_from_slice(&raw[sp..sp + 4]);
                }
                VideoFormat::RGBx => {
                    rgba[dp] = raw[sp];
                    rgba[dp + 1] = raw[sp + 1];
                    rgba[dp + 2] = raw[sp + 2];
                    rgba[dp + 3] = 255;
                }
                VideoFormat::BGRA => {
                    rgba[dp] = raw[sp + 2];
                    rgba[dp + 1] = raw[sp + 1];
                    rgba[dp + 2] = raw[sp];
                    rgba[dp + 3] = raw[sp + 3];
                }
                VideoFormat::BGRx => {
                    rgba[dp] = raw[sp + 2];
                    rgba[dp + 1] = raw[sp + 1];
                    rgba[dp + 2] = raw[sp];
                    rgba[dp + 3] = 255;
                }
                VideoFormat::ARGB => {
                    rgba[dp] = raw[sp + 1];
                    rgba[dp + 1] = raw[sp + 2];
                    rgba[dp + 2] = raw[sp + 3];
                    rgba[dp + 3] = raw[sp];
                }
                VideoFormat::ABGR => {
                    rgba[dp] = raw[sp + 3];
                    rgba[dp + 1] = raw[sp + 2];
                    rgba[dp + 2] = raw[sp + 1];
                    rgba[dp + 3] = raw[sp];
                }
                _ => return None,
            }
        }
    }
    if matches!(
        fmt,
        VideoFormat::RGBA | VideoFormat::BGRA | VideoFormat::ARGB | VideoFormat::ABGR
    ) {
        unpremultiply_rgba(&mut rgba);
    }
    let hx = cursor.hotspot().x.clamp(0, w.saturating_sub(1) as i32);
    let hy = cursor.hotspot().y.clamp(0, h.saturating_sub(1) as i32);
    let shape_hash = cursor_shape_hash(w, h, hx, hy, &rgba);
    Some(CursorBitmap {
        shape_hash,
        width: w,
        height: h,
        hotspot_x: hx,
        hotspot_y: hy,
        rgba,
    })
}

fn extract_pipewire_cursor_update(
    cursor: &spa::buffer::meta::MetaCursor,
    stream_w: u32,
    stream_h: u32,
    state: &mut WaylandCursorState,
) -> bool {
    if !cursor.is_valid() {
        return false;
    }
    let pos_px = cursor.position();
    let nx = (pos_px.x as f32 / stream_w.saturating_sub(1).max(1) as f32).clamp(0.0, 1.0);
    let ny = (pos_px.y as f32 / stream_h.saturating_sub(1).max(1) as f32).clamp(0.0, 1.0);
    let pos = Some((nx, ny));

    let mut visible = state.current.as_ref().map(|c| c.visible).unwrap_or(true);
    let mut new_shape: Option<CursorBitmap> = None;

    if let Some(bmp) = cursor.bitmap() {
        if bmp.offset() == 0 || bmp.size().width == 0 || bmp.size().height == 0 {
            visible = false;
        } else if bmp.is_valid() {
            if let Some(converted) = convert_meta_bitmap_to_rgba(bmp, cursor) {
                visible = true;
                if state.last_hash != Some(converted.shape_hash) {
                    state.last_hash = Some(converted.shape_hash);
                    new_shape = Some(converted);
                }
            }
        }
    }

    let prev_pos = state.current.as_ref().and_then(|c| c.pos);
    let prev_vis = state.current.as_ref().map(|c| c.visible);
    let pos_changed = match (prev_pos, pos) {
        (Some((lx, ly)), Some((cx, cy))) => (lx - cx).abs() > 1e-5 || (ly - cy).abs() > 1e-5,
        (None, Some(_)) => true,
        _ => false,
    };
    let vis_changed = prev_vis != Some(visible);

    let full_shape = new_shape
        .clone()
        .or_else(|| state.current.as_ref().and_then(|c| c.shape.clone()));
    state.current = Some(CursorUpdate {
        pos,
        visible,
        shape: full_shape,
    });

    if new_shape.is_some() || pos_changed || vis_changed {
        let prev_pending_shape = state.pending.take().and_then(|p| p.shape);
        state.pending = Some(CursorUpdate {
            pos,
            visible,
            shape: new_shape.or(prev_pending_shape),
        });
        return true;
    }
    false
}

fn default_token_path() -> Option<PathBuf> {
    token_path_for("wayland_restore_token")
}

fn token_path_for(filename: &str) -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("localdesk").join(filename));
        }
    }
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".config/localdesk").join(filename))
}

fn load_restore_token(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn save_restore_token(path: &Path, token: &str) -> Result<()> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create dir {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("token");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);
    {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp_path)
            .with_context(|| format!("create temp {}", tmp_path.display()))?;
        file.write_all(trimmed.as_bytes())
            .and_then(|_| file.sync_all())
            .with_context(|| format!("write temp {}", tmp_path.display()))?;
    }
    fs::rename(&tmp_path, path)
        .with_context(|| format!("rename {} -> {}", tmp_path.display(), path.display()))?;
    Ok(())
}

fn clear_restore_token(path: &Path) {
    let _ = fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_token_save_load_clear_roundtrip() {
        let unique = format!(
            "localdesk-test-token-{}-{}.txt",
            std::process::id(),
            unix_now_us()
        );
        let dir = std::env::temp_dir().join(format!("localdesk-test-{}", std::process::id()));
        let path = dir.join(unique);

        assert_eq!(load_restore_token(&path), None);
        save_restore_token(&path, "  tok_abc_123 \n").expect("save token");
        assert_eq!(load_restore_token(&path).as_deref(), Some("tok_abc_123"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("stat token").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        clear_restore_token(&path);
        assert_eq!(load_restore_token(&path), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn transient_inhibit_error_preserves_restore_token() {
        let dir = std::env::temp_dir().join(format!("localdesk-test-inhibit-{}", std::process::id()));
        let path = dir.join("token.txt");
        save_restore_token(&path, "valid_tok_xyz").expect("save token");

        let inhibit_err = anyhow!(
            "Failed to create remote desktop session: GDBus.Error:org.freedesktop.DBus.Error.Failed: Session creation inhibited"
        )
        .context("start RemoteDesktop portal prompt");
        assert!(is_transient_inhibit_error(&inhibit_err));
        if !is_transient_inhibit_error(&inhibit_err) {
            clear_restore_token(&path);
        }
        assert_eq!(load_restore_token(&path).as_deref(), Some("valid_tok_xyz"));

        let cancelled_err = anyhow!("Portal request was cancelled");
        assert!(!is_transient_inhibit_error(&cancelled_err));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_backoff_doubles_and_caps_at_15s() {
        assert_eq!(recovery_backoff_secs(0), 1);
        assert_eq!(recovery_backoff_secs(1), 2);
        assert_eq!(recovery_backoff_secs(2), 4);
        assert_eq!(recovery_backoff_secs(3), 8);
        assert_eq!(recovery_backoff_secs(4), 15);
        assert_eq!(recovery_backoff_secs(10), 15);
    }

    #[test]
    fn invalidation_deduplicates_and_ignores_stale_generation() {
        let rt = WaylandRuntime::new_for_test(2, true);
        assert!(!rt.invalidate(1, "stale old gen"));
        assert!(rt.available.load(Ordering::Acquire));

        assert!(rt.invalidate(2, "Session::Closed"));
        assert!(!rt.available.load(Ordering::Acquire));
        assert!(!rt.invalidate(2, "duplicate input failure"));
    }

    fn test_injector() -> WaylandInputInjector {
        WaylandInputInjector::new(WaylandRuntime::new_for_test(1, true))
    }

    fn input_channel(injector: &WaylandInputInjector) -> mpsc::UnboundedReceiver<InputEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        *injector.runtime.active_input_tx.lock().unwrap() = Some(tx);
        rx
    }

    fn key(pressed: bool) -> InputEvent {
        InputEvent::Key { scancode: 4, pressed }
    }

    #[test]
    fn wayland_input_rejects_missing_or_closed_queue() {
        let mut injector = test_injector();
        assert!(injector.inject(&key(true)).is_err());
        assert_eq!(injector.tracker.active_count(), 0);
        drop(input_channel(&injector));
        assert!(injector.inject(&key(true)).is_err());
        assert_eq!(injector.tracker.active_count(), 0);
        injector.release_all().unwrap();
    }

    #[test]
    fn wayland_input_keeps_failed_releases_for_retry() {
        let mut injector = test_injector();
        let mut rx = input_channel(&injector);
        injector.inject(&key(true)).unwrap();
        assert_eq!(rx.try_recv().unwrap(), key(true));
        drop(rx);
        assert!(injector.inject(&key(false)).is_err());
        assert!(injector.inject(&InputEvent::ReleaseAll).is_err());
        assert_eq!(injector.tracker.pending_releases(), [key(false)]);

        let mut rx = input_channel(&injector);
        injector.release_all().unwrap();
        injector.release_all().unwrap();
        assert_eq!(rx.try_recv().unwrap(), key(false));
        assert!(rx.is_empty());
        assert_eq!(injector.tracker.active_count(), 0);
    }

    #[test]
    fn wayland_input_never_replays_old_releases_into_a_new_portal_session() {
        let button = |pressed| InputEvent::MouseButton {
            button: localdesk_proto::MouseButton::Left,
            pressed,
        };
        let mut injector = test_injector();
        let mut old = input_channel(&injector);
        injector.inject(&key(true)).unwrap();
        injector.inject(&button(true)).unwrap();
        assert_eq!(old.try_recv().unwrap(), key(true));
        assert_eq!(old.try_recv().unwrap(), button(true));

        assert!(injector.runtime.invalidate_current("test session closed"));
        assert!(injector.release_all().is_err());
        assert!(old.is_empty());
        injector.runtime.generation.fetch_add(1, Ordering::AcqRel);
        let mut new = input_channel(&injector);
        assert!(injector.inject(&key(true)).is_err());
        injector.runtime.available.store(true, Ordering::Release);

        // Host retries individual releases before calling the injector's bulk cleanup.
        injector.inject(&key(false)).unwrap();
        injector.release_all().unwrap();
        injector.inject(&button(false)).unwrap();
        assert!(new.is_empty());

        injector.inject(&button(true)).unwrap();
        injector.release_all().unwrap();
        assert_eq!(new.try_recv().unwrap(), button(true));
        assert_eq!(new.try_recv().unwrap(), button(false));
        assert!(new.is_empty());
    }

    #[test]
    fn gdm_verifier_state_handles_happy_path_errors_and_other_services() {
        let mut st = GdmVerifierState::new();
        assert_eq!(
            st.handle_signal(GdmSignal::SecretInfoQuery("gdm-fingerprint")),
            GdmStep::WaitMore
        );
        assert_eq!(
            st.handle_signal(GdmSignal::SecretInfoQuery("gdm-password")),
            GdmStep::AnswerPassword
        );
        assert_eq!(
            st.handle_signal(GdmSignal::VerificationComplete("gdm-password")),
            GdmStep::Complete
        );

        let mut bad = GdmVerifierState::new();
        assert_eq!(
            bad.handle_signal(GdmSignal::SecretInfoQuery("gdm-password")),
            GdmStep::AnswerPassword
        );
        assert_eq!(
            bad.handle_signal(GdmSignal::Problem("gdm-password", "Sorry, password authentication didn't work.")),
            GdmStep::WaitMore
        );
        assert_eq!(
            bad.handle_signal(GdmSignal::SecretInfoQuery("gdm-password")),
            GdmStep::CancelAndFail("Sorry, password authentication didn't work.".to_string())
        );

        let mut fail = GdmVerifierState::new();
        assert_eq!(
            fail.handle_signal(GdmSignal::VerificationFailed("gdm-password")),
            GdmStep::Fail("authentication failed (invalid password)".to_string())
        );

        let mut unavail = GdmVerifierState::new();
        assert_eq!(
            unavail.handle_signal(GdmSignal::ServiceUnavailable("gdm-password", "locked out")),
            GdmStep::Fail("locked out".to_string())
        );
    }

    #[test]
    fn cgroup_session_id_and_hop_detection_handles_ssh_and_user_manager() {
        assert_eq!(
            parse_cgroup_session_id("0::/user.slice/user-1000.slice/session-66.scope\n"),
            Some("66".to_string())
        );
        assert_eq!(
            parse_cgroup_session_id(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/run-123.service\n"
            ),
            None
        );
        assert_eq!(
            parse_cgroup_session_id("1:name=systemd:/user.slice/user-1000.slice/session-2.scope\n"),
            Some("2".to_string())
        );
        assert_eq!(
            parse_cgroup_session_id("0::/user.slice/user-1000.slice/session-.scope\n"),
            None
        );

        assert!(!should_hop_to_user_manager(None, Some("2")));
        assert!(!should_hop_to_user_manager(None, None));
        assert!(should_hop_to_user_manager(Some("66"), Some("2")));
        assert!(!should_hop_to_user_manager(Some("2"), Some("2")));
        assert!(should_hop_to_user_manager(Some("66"), None));
    }

    #[test]
    fn bug1_push_latest_frame_drops_stale_frames_and_recycles_buffers() {
        let latest = (Mutex::new(None), Condvar::new());
        let recycled = Mutex::new(Vec::new());
        for seq in 0..5u64 {
            let mut data = vec![seq as u8; 64];
            data.reserve(128);
            push_latest_frame(
                &latest,
                &recycled,
                RawFrame {
                    seq,
                    width: 4,
                    height: 4,
                    stride: 16,
                    format: PixelFormat::Bgra,
                    data,
                    dirty_rects: Vec::new(),
                    capture_us: seq * 1000,
                },
            );
        }
        let guard = latest.0.lock().unwrap();
        let kept = guard.as_ref().expect("latest frame present");
        assert_eq!(kept.seq, 4, "stale queued frames must be dropped in favor of latest");
        let pool = recycled.lock().unwrap();
        assert_eq!(pool.len(), 2, "displaced buffers recycled up to cap=2");
    }

    #[test]
    fn bug16_confirm_screen_unlocked_verifies_screensaver_transition() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut locked_polls = 0usize;
            let ok = confirm_screen_unlocked_with(5, Duration::from_millis(1), || {
                locked_polls += 1;
                let still_locked = locked_polls < 3;
                async move { Ok(still_locked) }
            })
            .await;
            assert!(ok.is_ok());
            assert_eq!(locked_polls, 3);

            let still_locked = confirm_screen_unlocked_with(3, Duration::from_millis(1), || async {
                Ok(true)
            })
            .await;
            assert!(
                still_locked.is_err(),
                "must fail if ScreenSaver stays locked after GDM reauth"
            );
        });
    }

    #[test]
    fn bug17_enum_format_pod_deserializes_exact_max_framerate() {
        for &fps in &[1u32, 30, 60, 120] {
            let pod_bytes = build_enum_format_pod(fps).expect("serialize EnumFormat Pod");
            assert!(Pod::from_bytes(&pod_bytes).is_some());
            let (_, val) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(&pod_bytes)
                .expect("deserialize EnumFormat Pod");
            let spa::pod::Value::Object(obj) = val else {
                panic!("expected Pod Object");
            };
            let max_fr_prop = obj
                .properties
                .iter()
                .find(|p| p.key == spa::param::format::FormatProperties::VideoMaxFramerate.as_raw())
                .expect("VideoMaxFramerate property");
            let spa::pod::Value::Choice(spa::pod::ChoiceValue::Fraction(choice)) = &max_fr_prop.value else {
                panic!("expected Fraction Choice");
            };
            let spa::utils::ChoiceEnum::Range { default, min, max } = choice.1 else {
                panic!("expected Range choice");
            };
            assert_eq!(default, spa::utils::Fraction { num: fps, denom: 1 });
            assert_eq!(min, spa::utils::Fraction { num: 1, denom: 1 });
            assert_eq!(max, spa::utils::Fraction { num: fps, denom: 1 });
        }
    }

    #[test]
    fn bug25_meta_cursor_pod_covers_mutter_and_unpremultiply_exhaustive_65536() {
        let cursor_pod = build_meta_cursor_param_pod().expect("serialize MetaCursor Pod");
        assert!(Pod::from_bytes(&cursor_pod).is_some());
        let (_, val) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(&cursor_pod)
            .expect("deserialize MetaCursor Pod");
        let spa::pod::Value::Object(obj) = val else {
            panic!("expected Pod Object");
        };
        let size_prop = obj
            .properties
            .iter()
            .find(|p| p.key == spa::sys::SPA_PARAM_META_size)
            .expect("SPA_PARAM_META_size property");
        let spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(choice)) = &size_prop.value else {
            panic!("expected Int Choice");
        };
        let spa::utils::ChoiceEnum::Range { max, .. } = choice.1 else {
            panic!("expected Int Range");
        };
        assert!(
            max >= 589_872,
            "MetaCursor max={max} must accommodate Mutter 384x384 RGBA (589,872 B)"
        );

        let damage_pod = build_meta_damage_param_pod().expect("serialize MetaVideoDamage Pod");
        assert!(Pod::from_bytes(&damage_pod).is_some());

        // Exhaustive 256 x 256 (channel, alpha) property check on unpremultiply_rgba.
        for a in 0u8..=255 {
            for c in 0u8..=255 {
                let mut buf = [c, 0, 255 - c, a];
                unpremultiply_rgba(&mut buf);
                assert_eq!(buf[3], a);
                if a == 0 || a == 255 {
                    assert_eq!(buf[0], c);
                } else {
                    assert!(buf[0] >= c, "unpremultiplied channel cannot shrink: c={c}, a={a}");
                }
            }
        }
    }

    #[test]
    fn counterexamples_validate_pipewire_chunk_and_input_validation() {
        // Chunk offset + size overflow must not wrap around.
        assert_eq!(
            validate_pipewire_chunk(100, 100, usize::MAX - 10, 20, 400, 40_000),
            None
        );
        // Negative or undersized stride rejected cleanly.
        assert_eq!(validate_pipewire_chunk(100, 100, 0, 40_000, -400, 40_000), None);
        assert_eq!(validate_pipewire_chunk(100, 100, 0, 40_000, 200, 40_000), None);
        assert_eq!(validate_pipewire_chunk(0, 100, 0, 40_000, 400, 40_000), None);
        assert_eq!(
            validate_pipewire_chunk(100, 100, 0, 40_000, 400, 40_000),
            Some((400, 40_000))
        );

        // Non-finite coordinates and extreme wheel deltas never panic or NaN-propagate.
        assert_eq!(normalize_pointer_coords(f32::NAN, 0.5, 1920, 1080), None);
        assert_eq!(normalize_pointer_coords(0.5, f32::INFINITY, 1920, 1080), None);
        assert_eq!(normalize_pointer_coords(0.5, 0.5, 1920, 1080), Some((960.0, 540.0)));
        assert_eq!(i32::MIN.saturating_neg(), i32::MAX);
    }

    #[test]
    fn copy_from_wc_memory_matches_slice_across_alignments() {
        let backing: Vec<u8> = (0usize..65_600)
            .map(|i| ((i.wrapping_mul(131) ^ (i >> 5)) & 0xff) as u8)
            .collect();
        let mut dst = Vec::new();
        for offset in 0..32usize {
            for &len in &[0usize, 1, 15, 31, 32, 33, 63, 257, 65_537] {
                let src = &backing[offset..offset + len];
                copy_from_wc_memory(src, &mut dst);
                assert_eq!(dst.as_slice(), src, "mismatch at offset={offset} len={len}");
            }
        }
    }

    #[test]
    fn dmabuf_enum_format_and_buffers_pods_serialize_cleanly() {
        assert_eq!(pipewire_max_fps_for_target_with(60, false, None), 60);
        assert_eq!(pipewire_max_fps_for_target_with(120, false, None), 120);
        assert_eq!(pipewire_max_fps_for_target_with(60, true, None), 60);
        assert_eq!(pipewire_max_fps_for_target_with(60, false, Some(75)), 75);

        let dmabuf_pod =
            build_enum_format_dmabuf_linear_pod(60).expect("serialize DMA-BUF EnumFormat");
        assert!(Pod::from_bytes(&dmabuf_pod).is_some());
        let (_, val) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(&dmabuf_pod)
            .expect("deserialize DMA-BUF EnumFormat");
        let spa::pod::Value::Object(obj) = val else {
            panic!("expected Pod Object");
        };
        assert!(
            obj.properties
                .iter()
                .any(|p| p.key == spa::param::format::FormatProperties::VideoModifier.as_raw()),
            "DMA-BUF EnumFormat Pod must advertise VideoModifier"
        );

        for allow_dmabuf in [false, true] {
            let buf_pod = build_buffers_param_pod(allow_dmabuf).expect("serialize Buffers Pod");
            assert!(Pod::from_bytes(&buf_pod).is_some());
        }
    }

    #[test]
    fn pipewire_frame_pacer_hits_exact_60fps_across_72hz_144hz_60hz_and_idle() {
        let base = Instant::now();

        // 72 Hz (13,888 us/frame) over 600 source ticks (~8.33s) -> ~500 emitted (60.0 fps).
        let mut p72 = PipeWireFramePacer::new(60);
        let mut t = base;
        let mut emitted = 0usize;
        for i in 0..600u64 {
            t = base + Duration::from_micros(i * 13_888);
            if p72.should_emit(t) {
                emitted += 1;
            }
        }
        assert!(
            (499..=501).contains(&emitted),
            "expected ~500 emitted at 72Hz->60fps, got {emitted}"
        );

        // 144 Hz (6,944 us/frame) over 1200 source ticks (~8.33s) -> ~500 emitted (60.0 fps)
        // with consecutive inter-frame jitter <= 7.0 ms (half of 72 Hz's 13.9 ms step).
        let mut p144 = PipeWireFramePacer::new(60);
        emitted = 0;
        let mut p144_emit_times = Vec::with_capacity(505);
        for i in 0..1200u64 {
            t = base + Duration::from_micros(i * 6_944);
            if p144.should_emit(t) {
                emitted += 1;
                p144_emit_times.push(t);
            }
        }
        assert!(
            (499..=501).contains(&emitted),
            "expected ~500 emitted at 144Hz->60fps, got {emitted}"
        );
        let max_144_jitter_us = p144_emit_times
            .windows(3)
            .map(|w| {
                let d1 = w[1].duration_since(w[0]).as_micros() as u64;
                let d2 = w[2].duration_since(w[1]).as_micros() as u64;
                d1.abs_diff(d2)
            })
            .max()
            .unwrap_or(0);
        assert!(
            max_144_jitter_us <= 7_000,
            "expected 144Hz->60fps max consecutive jitter <= 7000us, got {max_144_jitter_us}us"
        );

        // 120 Hz (8,333 us/frame) over 600 source ticks (5.0s) -> 300 emitted (60.0 fps) with ~0 jitter.
        let mut p120 = PipeWireFramePacer::new(60);
        let mut p120_emit_times = Vec::with_capacity(300);
        for i in 0..600u64 {
            t = base + Duration::from_micros(i * 8_333);
            if p120.should_emit(t) {
                p120_emit_times.push(t);
            }
        }
        assert_eq!(p120_emit_times.len(), 300);
        let max_120_jitter_us = p120_emit_times
            .windows(3)
            .map(|w| {
                let d1 = w[1].duration_since(w[0]).as_micros() as u64;
                let d2 = w[2].duration_since(w[1]).as_micros() as u64;
                d1.abs_diff(d2)
            })
            .max()
            .unwrap_or(0);
        assert!(
            max_120_jitter_us <= 100,
            "expected 120Hz->60fps max consecutive jitter <= 100us, got {max_120_jitter_us}us"
        );

        // 60 Hz with deterministic +-1,000 us jitter over 300 ticks -> >= 299 emitted.
        let mut p60 = PipeWireFramePacer::new(60);
        emitted = 0;
        for i in 0..300u64 {
            let jitter: i64 = match i % 3 {
                0 => 0,
                1 => -1_000,
                _ => 1_000,
            };
            let ts_us = (i as i64 * 16_667 + jitter).max(0) as u64;
            t = base + Duration::from_micros(ts_us);
            if p60.should_emit(t) {
                emitted += 1;
            }
        }
        assert!(
            emitted >= 299,
            "expected >=299 emitted at jittered 60Hz, got {emitted}"
        );

        // 48 Hz (20,833 us/frame) -> all 300 emitted.
        let mut p48 = PipeWireFramePacer::new(60);
        emitted = 0;
        for i in 0..300u64 {
            t = base + Duration::from_micros(i * 20_833);
            if p48.should_emit(t) {
                emitted += 1;
            }
        }
        assert_eq!(emitted, 300, "48 Hz stream must never drop frames");

        // After 500ms idle gap, first frame emits immediately and next 60 ticks @ 72Hz emit ~50 (no catch-up burst).
        let after_idle = t + Duration::from_millis(500);
        assert!(p48.should_emit(after_idle), "first frame after idle must emit immediately");
        let mut post_idle = 0usize;
        for i in 1..=60u64 {
            if p48.should_emit(after_idle + Duration::from_micros(i * 13_888)) {
                post_idle += 1;
            }
        }
        assert!(
            (49..=51).contains(&post_idle),
            "expected ~50 emitted post-idle at 72Hz->60fps, got {post_idle}"
        );
    }

    #[test]
    fn parse_mutter_monitors_joins_current_mode_and_logical_layout() {
        let raw_monitors = vec![
            RawMutterMonitor {
                connector: "HDMI-1".to_string(),
                vendor: "AOC".to_string(),
                product: "2491W".to_string(),
                modes: vec![
                    RawMutterMode {
                        width: 1280,
                        height: 720,
                        refresh_hz: 60.0,
                        is_current: false,
                    },
                    RawMutterMode {
                        width: 1920,
                        height: 1080,
                        refresh_hz: 60.0,
                        is_current: true,
                    },
                ],
            },
            RawMutterMonitor {
                connector: "eDP-1".to_string(),
                vendor: "CSO".to_string(),
                product: "0x1504".to_string(),
                modes: vec![RawMutterMode {
                    width: 1920,
                    height: 1080,
                    refresh_hz: 144.003,
                    is_current: true,
                }],
            },
        ];
        let raw_logical = vec![
            RawLogicalMonitor {
                left: 1920,
                top: 0,
                scale: 1.0,
                is_primary: false,
                connectors: vec!["HDMI-1".to_string()],
            },
            RawLogicalMonitor {
                left: 0,
                top: 0,
                scale: 1.0,
                is_primary: true,
                connectors: vec!["eDP-1".to_string()],
            },
        ];

        let parsed = parse_mutter_monitors(&raw_monitors, &raw_logical);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].connector, "HDMI-1");
        assert_eq!((parsed[0].width, parsed[0].height), (1920, 1080));
        assert_eq!((parsed[0].left, parsed[0].top), (1920, 0));
        assert!(!parsed[0].is_primary);
        assert_eq!(parsed[1].connector, "eDP-1");
        assert!((parsed[1].refresh_hz - 144.003).abs() < 0.01);
        assert!(parsed[1].is_primary);
    }

    #[test]
    fn classify_portal_start_error_distinguishes_locked_transient_and_consent() {
        let locked_err = anyhow!("Session creation inhibited");
        assert_eq!(
            classify_portal_start_error(&locked_err, false),
            PortalStartFailureKind::Locked
        );
        let generic_while_locked = anyhow!("Portal request was cancelled");
        assert_eq!(
            classify_portal_start_error(&generic_while_locked, true),
            PortalStartFailureKind::Locked
        );

        let dbus_err = anyhow!("org.freedesktop.DBus.Error.ServiceUnknown: portal not started");
        assert_eq!(
            classify_portal_start_error(&dbus_err, false),
            PortalStartFailureKind::Transient
        );
        let pipewire_err = anyhow!("PipeWire stream disconnected before negotiation");
        assert_eq!(
            classify_portal_start_error(&pipewire_err, false),
            PortalStartFailureKind::Transient
        );

        let timeout_err =
            anyhow!("unattended RemoteDesktop portal start timed out waiting for silent restore_token approval");
        assert_eq!(
            classify_portal_start_error(&timeout_err, false),
            PortalStartFailureKind::ConsentRequired
        );
        let cancelled_err = anyhow!("Portal request was cancelled by user")
            .context("start RemoteDesktop portal prompt");
        assert_eq!(
            classify_portal_start_error(&cancelled_err, false),
            PortalStartFailureKind::ConsentRequired
        );
        let create_session_inhibited = anyhow!("Portal request failed: Other")
            .context("create RemoteDesktop portal session");
        assert_eq!(
            classify_portal_start_error(&create_session_inhibited, false),
            PortalStartFailureKind::Transient
        );
    }

    #[test]
    fn handle_portal_token_preserves_token_in_unattended_and_transient_cases() {
        let dir = std::env::temp_dir().join(format!("localdesk-test-preserve-{}", std::process::id()));
        let path = dir.join("rd_token.txt");
        save_restore_token(&path, "tok_keep_me").expect("save token");

        // Unattended mode NEVER deletes token even on ConsentRequired failure.
        handle_portal_token_after_start(
            None,
            Some(&path),
            true,
            true,
            true,
            Some(PortalStartFailureKind::ConsentRequired),
            true,
            "RemoteDesktop",
        );
        assert_eq!(load_restore_token(&path).as_deref(), Some("tok_keep_me"));

        // Interactive mode with Transient or Locked failure preserves token.
        handle_portal_token_after_start(
            None,
            Some(&path),
            true,
            true,
            false,
            Some(PortalStartFailureKind::Transient),
            true,
            "RemoteDesktop",
        );
        assert_eq!(load_restore_token(&path).as_deref(), Some("tok_keep_me"));

        handle_portal_token_after_start(
            None,
            Some(&path),
            true,
            true,
            false,
            Some(PortalStartFailureKind::Locked),
            true,
            "RemoteDesktop",
        );
        assert_eq!(load_restore_token(&path).as_deref(), Some("tok_keep_me"));

        // Interactive startup with ConsentRequired clears stale token.
        handle_portal_token_after_start(
            None,
            Some(&path),
            true,
            true,
            false,
            Some(PortalStartFailureKind::ConsentRequired),
            true,
            "RemoteDesktop",
        );
        assert_eq!(load_restore_token(&path), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_for_sleep_invalidates_active_session_and_resumes() {
        let rt = WaylandRuntime::new_for_test(3, true);
        assert_eq!(rt.availability_state(), CaptureAvailabilityState::Ready);

        apply_prepare_for_sleep(&rt, true);
        assert!(rt.sleeping.load(Ordering::Acquire));
        assert!(!rt.available.load(Ordering::Acquire));
        assert_eq!(
            rt.availability_state(),
            CaptureAvailabilityState::PortalNotReady
        );

        apply_prepare_for_sleep(&rt, false);
        assert!(!rt.sleeping.load(Ordering::Acquire));
    }

    #[test]
    fn parse_gdm_autologin_conf_handles_comments_and_sections() {
        let conf = r#"
# GDM configuration storage
[daemon]
# AutomaticLoginEnable = true
AutomaticLoginEnable=True
AutomaticLogin = xiaodan # inline comment

[security]
AutomaticLoginEnable=false
"#;
        let parsed = parse_gdm_autologin_conf(conf);
        assert!(parsed.enabled);
        assert_eq!(parsed.user.as_deref(), Some("xiaodan"));

        let disabled = parse_gdm_autologin_conf("[daemon]\nAutomaticLoginEnable=false\n");
        assert!(!disabled.enabled);
        assert_eq!(disabled.user, None);
    }

    #[test]
    fn match_portal_streams_to_monitors_disambiguates_same_size_by_position_and_fallbacks() {
        let mutter = vec![
            WaylandMonitorInfo {
                index: 0,
                connector: "HDMI-1".to_string(),
                vendor: "AOC".to_string(),
                product: "2491W".to_string(),
                width: 1920,
                height: 1080,
                refresh_hz: 60.0,
                left: 0,
                top: 0,
                scale: 1.0,
                is_primary: false,
            },
            WaylandMonitorInfo {
                index: 1,
                connector: "eDP-1".to_string(),
                vendor: "CMN".to_string(),
                product: "0x1760".to_string(),
                width: 1920,
                height: 1080,
                refresh_hz: 144.0,
                left: 1920,
                top: 0,
                scale: 1.0,
                is_primary: true,
            },
        ];
        // Reversed portal order with same 1920x1080 sizes, disambiguated by (left, top).
        let streams = vec![
            (121, Some((1920, 1080)), Some((1920, 0))),
            (122, Some((1920, 1080)), Some((0, 0))),
        ];
        let matched = match_portal_streams_to_monitors(&streams, &mutter);
        assert_eq!(matched.len(), 2);
        assert_eq!(matched[0].name, "eDP-1");
        assert!(matched[0].is_primary);
        assert_eq!(matched[1].name, "HDMI-1");
        assert!(!matched[1].is_primary);
        assert_eq!(initial_portal_stream_index(&matched), 0);

        // When primary is second in stream order, initial index selects it.
        let flipped = vec![matched[1].clone(), matched[0].clone()];
        assert_eq!(initial_portal_stream_index(&flipped), 1);

        // Empty Mutter list falls back cleanly without panicking.
        let fallback = match_portal_streams_to_monitors(&[(99, Some((2560, 1440)), None)], &[]);
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].name, "Monitor 1");
        assert!(fallback[0].is_primary);
        assert_eq!(fallback[0].width, 2560);
    }

    #[test]
    fn read_fd_bytes_limited_enforces_cap_and_reads_png() {
        use std::os::unix::io::{FromRawFd, IntoRawFd};

        let make_pipe_with = |data: &[u8]| -> OwnedFd {
            let (rx, mut tx) = std::io::pipe().unwrap();
            let data = data.to_vec();
            std::thread::spawn(move || {
                let _ = tx.write_all(&data);
            });
            unsafe { OwnedFd::from_raw_fd(rx.into_raw_fd()) }
        };

        let mut png = localdesk_proto::PNG_SIGNATURE.to_vec();
        png.extend_from_slice(&[1, 2, 3, 4, 5, 6]);
        let fd_ok = make_pipe_with(&png);
        assert_eq!(read_fd_bytes_limited(fd_ok, 1024).unwrap(), Some(png));

        let fd_over = make_pipe_with(&vec![0x42u8; 64]);
        assert_eq!(read_fd_bytes_limited(fd_over, 32).unwrap(), None);

        let fd_empty = make_pipe_with(&[]);
        assert_eq!(read_fd_bytes_limited(fd_empty, 32).unwrap(), None);
    }

    #[test]
    fn wayland_mime_selection_and_image_preference_work_together() {
        let mimes = vec![
            "text/html".to_string(),
            "text/plain".to_string(),
            "text/plain;charset=utf-8".to_string(),
            "IMAGE/PNG".to_string(),
        ];
        let (text_mime, has_png) = select_wayland_text_and_png_mimes(&mimes);
        assert_eq!(text_mime, Some("text/plain;charset=utf-8"));
        assert!(has_png);
        assert!(should_prefer_clipboard_image_over_text(Some(
            "https://example.com/pic.png"
        )));
        assert!(!should_prefer_clipboard_image_over_text(Some(
            "normal copied paragraph"
        )));

        let only_img = vec!["image/png".to_string()];
        assert_eq!(select_wayland_text_and_png_mimes(&only_img), (None, true));
        let only_text = vec!["TEXT/PLAIN;charset=utf-8".to_string()];
        assert_eq!(
            select_wayland_text_and_png_mimes(&only_text),
            (Some("TEXT/PLAIN;charset=utf-8"), false)
        );
    }

    #[test]
    fn classify_pipewire_video_buffer_rejects_corrupted_empty_zero_size_and_zero_damage() {
        const FULL_BYTES: usize = 1920 * 1080 * 4;
        assert_eq!(
            classify_pipewire_video_buffer(Some(0), 0, FULL_BYTES, false),
            Ok(())
        );
        assert_eq!(
            classify_pipewire_video_buffer(None, 0, FULL_BYTES, false),
            Ok(())
        );
        assert_eq!(
            classify_pipewire_video_buffer(
                Some(spa::sys::SPA_META_HEADER_FLAG_CORRUPTED),
                0,
                FULL_BYTES,
                false,
            ),
            Err(PipeWireVideoSkipReason::HeaderCorrupted)
        );
        assert_eq!(
            classify_pipewire_video_buffer(
                Some(0),
                spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32,
                0,
                false,
            ),
            Err(PipeWireVideoSkipReason::ChunkCorrupted)
        );
        assert_eq!(
            classify_pipewire_video_buffer(
                Some(0),
                spa::sys::SPA_CHUNK_FLAG_EMPTY as i32,
                FULL_BYTES,
                false,
            ),
            Err(PipeWireVideoSkipReason::ChunkEmpty)
        );
        assert_eq!(
            classify_pipewire_video_buffer(
                Some(0),
                (spa::sys::SPA_CHUNK_FLAG_CORRUPTED | spa::sys::SPA_CHUNK_FLAG_EMPTY) as i32,
                0,
                false,
            ),
            Err(PipeWireVideoSkipReason::ChunkCorrupted)
        );
        assert_eq!(
            classify_pipewire_video_buffer(Some(0), 0, 0, false),
            Err(PipeWireVideoSkipReason::ZeroChunkSize)
        );
        assert_eq!(
            classify_pipewire_video_buffer(Some(0), 0, FULL_BYTES, true),
            Err(PipeWireVideoSkipReason::ZeroDamage)
        );
    }

    #[test]
    fn select_latest_valid_video_buffer_keeps_valid_frame_and_preserves_pacer() {
        const FULL_BYTES: usize = 1920 * 1080 * 4;

        // Batch: valid frame followed by cursor-only corrupted zero-chunk buffer -> keeps valid frame.
        let mut slot: Option<u32> = None;
        assert_eq!(
            select_latest_valid_video_buffer(
                &mut slot,
                101,
                classify_pipewire_video_buffer(Some(0), 0, FULL_BYTES, false),
            ),
            None
        );
        assert_eq!(
            select_latest_valid_video_buffer(
                &mut slot,
                102,
                classify_pipewire_video_buffer(
                    Some(0),
                    spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32,
                    0,
                    false,
                ),
            ),
            Some(PipeWireVideoSkipReason::ChunkCorrupted)
        );
        assert_eq!(slot, Some(101));

        // Batch: newer valid frame replaces older valid frame.
        assert_eq!(
            select_latest_valid_video_buffer(
                &mut slot,
                103,
                classify_pipewire_video_buffer(Some(0), 0, FULL_BYTES, false),
            ),
            None
        );
        assert_eq!(slot, Some(103));

        // Batch containing only invalid/cursor-only buffers leaves `slot == None`
        // and does NOT advance `PipeWireFramePacer` so an immediately following valid frame emits.
        let base = Instant::now();
        let mut pacer = PipeWireFramePacer::new(60);
        assert!(pacer.should_emit(base));

        let mut cursor_only_slot: Option<u32> = None;
        for id in [201u32, 202u32] {
            let skipped = select_latest_valid_video_buffer(
                &mut cursor_only_slot,
                id,
                classify_pipewire_video_buffer(
                    Some(0),
                    spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32,
                    0,
                    false,
                ),
            );
            assert_eq!(skipped, Some(PipeWireVideoSkipReason::ChunkCorrupted));
        }
        assert_eq!(cursor_only_slot, None);
        // Because `cursor_only_slot` is `None`, `.process()` returns before touching `pacer`;
        // verify `pacer` still emits at the exact next 60 Hz due tick (base + 16.667 ms).
        assert!(pacer.should_emit(base + Duration::from_micros(16_667)));
    }

    #[test]
    fn meta_header_param_pod_serializes_cleanly() {
        let header_pod = build_meta_header_param_pod().expect("serialize SPA MetaHeader Pod");
        assert!(Pod::from_bytes(&header_pod).is_some());
        let (_, val) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(&header_pod)
            .expect("deserialize SPA MetaHeader Pod");
        let spa::pod::Value::Object(obj) = val else {
            panic!("expected SPA Pod Object");
        };
        assert_eq!(obj.id, spa::param::ParamType::Meta.as_raw());
        let meta_type = obj
            .properties
            .iter()
            .find(|p| p.key == spa::sys::SPA_PARAM_META_type);
        assert!(matches!(
            meta_type.map(|p| &p.value),
            Some(spa::pod::Value::Id(id)) if id.0 == spa::sys::SPA_META_Header
        ));
    }

    #[test]
    fn cursor_pending_prevents_50ms_wait_and_wakes_blocked_next_frame() {
        let rt = WaylandRuntime::new_for_test(1, true);
        rt.cursor_metadata_active.store(true, Ordering::Release);
        let mut cap = WaylandPipeWireCapturer {
            runtime: Arc::clone(&rt),
            recovery_task: None,
            sleep_watcher_task: None,
        };

        // 1. Pre-notified case: cursor arrives while encoder is busy (no waiter in `next_frame` yet).
        {
            let mut g = rt.cursor_state.lock().unwrap();
            g.pending = Some(CursorUpdate {
                pos: Some((0.35, 0.70)),
                visible: true,
                shape: None,
            });
            rt.cursor_pending.store(true, Ordering::Release);
        }
        wake_for_cursor_update(&rt.latest);

        let t0 = Instant::now();
        let res = cap.next_frame().unwrap();
        let elapsed = t0.elapsed();
        assert!(res.is_none());
        assert!(
            elapsed < Duration::from_millis(5),
            "pre-notified cursor_pending should return immediately, took {elapsed:?}"
        );
        let taken = cap.take_cursor_update();
        assert!(taken.is_some());
        assert!(!rt.cursor_pending.load(Ordering::Acquire));

        // 2. Blocked-waiter case: `next_frame()` is already sleeping when cursor arrives.
        let rt_prod = Arc::clone(&rt);
        let producer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(5));
            {
                let mut g = rt_prod.cursor_state.lock().unwrap();
                g.pending = Some(CursorUpdate {
                    pos: Some((0.45, 0.70)),
                    visible: true,
                    shape: None,
                });
                rt_prod.cursor_pending.store(true, Ordering::Release);
            }
            wake_for_cursor_update(&rt_prod.latest);
        });

        let t1 = Instant::now();
        let res2 = cap.next_frame().unwrap();
        let elapsed2 = t1.elapsed();
        producer.join().unwrap();
        assert!(res2.is_none());
        assert!(
            elapsed2 < Duration::from_millis(30),
            "blocked next_frame() should wake on cursor update well under 30ms, took {elapsed2:?}"
        );
        let taken2 = cap.take_cursor_update();
        assert_eq!(taken2.and_then(|u| u.pos), Some((0.45, 0.70)));
        assert!(!rt.cursor_pending.load(Ordering::Acquire));
    }
}
