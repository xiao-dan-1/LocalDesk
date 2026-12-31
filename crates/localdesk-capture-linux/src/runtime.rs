//! Session resources, generation tracking and shared state for the Wayland workers.

use anyhow::{anyhow, Result};
use ashpd::desktop::remote_desktop::RemoteDesktop;
use ashpd::desktop::screencast::Screencast;
use ashpd::desktop::Session;
use super::frames::{Latest, SharedPool};
use localdesk_core::{CaptureAvailabilityState, CursorUpdate};
use localdesk_proto::InputEvent;
use pipewire as pw;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Notify};
use tracing::{debug, info, warn};

const GNOME_INHIBIT_SUSPEND_AND_IDLE: u32 = 4 | 8;

pub(super) enum PortalSessionGuard {
    ScreenCast(Session<Screencast>),
    RemoteDesktop(Session<RemoteDesktop>),
}

pub(super) enum PwCommand {
    Quit,
    SetActive(bool),
    SwitchNode {
        node_id: u32,
        portal_size: Option<(u32, u32)>,
        reply_tx: std::sync::mpsc::SyncSender<Result<(u32, u32)>>,
    },
}

pub(super) enum StreamReadyReply {
    Async(oneshot::Sender<Result<(u32, u32)>>),
    Sync(std::sync::mpsc::SyncSender<Result<(u32, u32)>>),
}

impl StreamReadyReply {
    pub(super) fn send(self, res: Result<(u32, u32)>) {
        match self {
            Self::Async(tx) => {
                let _ = tx.send(res);
            }
            Self::Sync(tx) => {
                let _ = tx.send(res);
            }
        }
    }

    pub(super) fn is_sync(&self) -> bool {
        matches!(self, Self::Sync(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PortalStreamMeta {
    pub(super) node_id: u32,
    pub(super) name: String,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) position: Option<(i32, i32)>,
    pub(super) is_primary: bool,
}

pub(super) struct ActivePipeWireSession {
    pub(super) cmd_tx: pw::channel::Sender<PwCommand>,
    pub(super) thread: Option<JoinHandle<()>>,
    pub(super) watcher_cancel: Option<oneshot::Sender<()>>,
}

impl ActivePipeWireSession {
    pub(super) fn trigger_stop(&mut self) {
        if let Some(cancel) = self.watcher_cancel.take() {
            let _ = cancel.send(());
        }
        let _ = self.cmd_tx.send(PwCommand::Quit);
    }

    pub(super) fn take_thread(&mut self) -> Option<JoinHandle<()>> {
        self.thread.take()
    }
}

/// Host-lifetime D-Bus lease preventing GNOME automatic idle blanking/suspend
/// without mutating user `gsettings`. Automatically released on drop or process exit.
pub(super) struct WaylandIdleInhibitor {
    stop_tx: Option<oneshot::Sender<()>>,
}

impl WaylandIdleInhibitor {
    pub(super) async fn acquire() -> Option<Self> {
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
                    info!(target: crate::LOG_TARGET, backend, cookie, "released Wayland idle/suspend inhibit lease");
                }
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                }
            }
        });

        match tokio::time::timeout(Duration::from_secs(2), ready_rx).await {
            Ok(Ok(Ok((backend, cookie)))) => {
                info!(target: crate::LOG_TARGET, backend, cookie, "acquired Wayland idle/suspend inhibit lease");
                Some(Self {
                    stop_tx: Some(stop_tx),
                })
            }
            Ok(Ok(Err(err))) => {
                warn!(target: crate::LOG_TARGET, error = %err, "unable to acquire Wayland idle/suspend inhibit lease");
                None
            }
            Ok(Err(_)) | Err(_) => {
                warn!(target: crate::LOG_TARGET, "timed out acquiring Wayland idle/suspend inhibit lease");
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

pub(super) async fn build_uncached_proxy<'a>(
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
pub(super) struct WaylandCursorState {
    pub(super) pending: Option<CursorUpdate>,
    pub(super) current: Option<CursorUpdate>,
    pub(super) last_hash: Option<u64>,
}

#[derive(Clone)]
pub(super) enum WaylandClipboardPayload {
    Text(String),
    ImagePng(Vec<u8>),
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

pub(super) struct WaylandRuntime {
    pub(super) width: AtomicU32,
    pub(super) height: AtomicU32,
    pub(super) active_node_id: AtomicU32,
    pub(super) active_monitor_index: AtomicUsize,
    pub(super) portal_streams: Mutex<Vec<PortalStreamMeta>>,
    pub(super) max_fps: u32,
    pub(super) enable_input: bool,
    pub(super) unattended: bool,
    availability_state: AtomicU8,
    pub(super) capture_active: AtomicBool,
    pub(super) sleeping: AtomicBool,
    pub(super) shutdown: AtomicBool,
    pub(super) generation: AtomicU64,
    pub(super) frame_seq: Arc<AtomicU64>,
    pub(super) latest: Latest,
    pub(super) control_pending: AtomicBool,
    pub(super) pinned_pool: SharedPool,
    pub(super) recycled_bufs: Arc<Mutex<Vec<Vec<u8>>>>,
    pub(super) cursor_metadata_active: AtomicBool,
    pub(super) cursor_pending: Arc<AtomicBool>,
    pub(super) cursor_state: Arc<Mutex<WaylandCursorState>>,
    pub(super) active_input_tx: Mutex<Option<mpsc::UnboundedSender<InputEvent>>>,
    pub(super) clip_remote: Arc<Mutex<Option<WaylandClipboardPayload>>>,
    pub(super) clip_local_tx: mpsc::UnboundedSender<String>,
    pub(super) clip_local_img_tx: mpsc::UnboundedSender<Vec<u8>>,
    pub(super) active_clip_set_tx: Mutex<Option<mpsc::UnboundedSender<()>>>,
    pub(super) active_pw: Mutex<Option<ActivePipeWireSession>>,
    pub(super) idle_inhibitor: Mutex<Option<WaylandIdleInhibitor>>,
    pub(super) recovery_notify: Arc<Notify>,
}

impl WaylandRuntime {
    pub(super) fn new(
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
            availability_state: AtomicU8::new(CaptureAvailabilityState::PortalNotReady as u8),
            capture_active: AtomicBool::new(true),
            sleeping: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            generation: AtomicU64::new(1),
            frame_seq: Arc::new(AtomicU64::new(0)),
            latest: Arc::new((Mutex::new(None), Condvar::new())),
            control_pending: AtomicBool::new(false),
            pinned_pool: Arc::default(),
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
    pub(super) fn new_for_test(initial_gen: u64, available: bool) -> Arc<Self> {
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
            control_pending: AtomicBool::new(false),
            pinned_pool: Arc::default(),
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

    pub(super) fn set_availability_state(&self, state: CaptureAvailabilityState) {
        self.availability_state.store(state as u8, Ordering::Release);
    }

    pub(super) fn availability_state(&self) -> CaptureAvailabilityState {
        CaptureAvailabilityState::from_u8(self.availability_state.load(Ordering::Acquire))
    }

    pub(super) fn is_available(&self) -> bool {
        self.availability_state() == CaptureAvailabilityState::Ready
    }

    pub(super) fn invalidate_current(&self, reason: &str) -> bool {
        let gen = self.generation.load(Ordering::Acquire);
        self.invalidate(gen, reason)
    }

    pub(super) fn invalidate(&self, gen: u64, reason: &str) -> bool {
        if self.shutdown.load(Ordering::Acquire) {
            return false;
        }
        if self.generation.load(Ordering::Acquire) != gen {
            return false;
        }
        if self
            .availability_state
            .compare_exchange(
                CaptureAvailabilityState::Ready as u8,
                CaptureAvailabilityState::PortalNotReady as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return false;
        }

        warn!(target: crate::LOG_TARGET,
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

    pub(super) fn install_bundle(&self, gen: u64, bundle: PortalBundle) {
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
        let (_, cvar) = &*self.latest;
        cvar.notify_all();
        debug!(target: crate::LOG_TARGET, generation = gen, active_node, "installed rebuilt Wayland session bundle");
    }
}

pub(super) struct PortalBundle {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) streams: Vec<PortalStreamMeta>,
    pub(super) active_index: usize,
    pub(super) pw: ActivePipeWireSession,
    pub(super) cursor_metadata_active: bool,
    pub(super) input_tx: Option<mpsc::UnboundedSender<InputEvent>>,
    pub(super) clip_set_tx: Option<mpsc::UnboundedSender<()>>,
}
