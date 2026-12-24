//! Portal consent, session lifetime, monitor selection and PipeWire startup.

use super::clipboard::spawn_clipboard_worker;
use super::input::spawn_input_worker;
use super::monitors::{list_wayland_monitors, WaylandMonitorInfo};
use super::pipewire_loop::{run_pipewire_loop, PwStreamSpec};
use super::runtime::{
    ActivePipeWireSession, PortalBundle, PortalSessionGuard, PortalStreamMeta, PwCommand,
    WaylandRuntime,
};
use super::tokens::{
    classify_portal_start_error, default_token_path, handle_portal_token_after_start,
    load_restore_token, save_restore_token, token_path_for,
};
use super::unlock::is_gnome_screen_locked;
use anyhow::{anyhow, bail, Context, Result};
use ashpd::desktop::clipboard::Clipboard;
use ashpd::desktop::remote_desktop::{DeviceType, RemoteDesktop, SelectDevicesOptions};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};
use futures_util::StreamExt;
use localdesk_core::CaptureMonitor;
use pipewire as pw;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tokio::sync::oneshot;
use tracing::{debug, info, warn};

const UNATTENDED_PORTAL_START_TIMEOUT: Duration = Duration::from_secs(12);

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
                    debug!(target: crate::LOG_TARGET, generation = gen, error = %err, "failed to subscribe ScreenCast Session::Closed");
                    let _ = cancel_rx.await;
                    return;
                }
            },
            PortalSessionGuard::RemoteDesktop(s) => match s.receive_closed().await {
                Ok(st) => st.map(|_| ()).boxed(),
                Err(err) => {
                    debug!(target: crate::LOG_TARGET, generation = gen, error = %err, "failed to subscribe RemoteDesktop Session::Closed");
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

async fn choose_portal_cursor_mode(screencast: &Screencast) -> Option<CursorMode> {
    match screencast.available_cursor_modes().await {
        Ok(modes) if modes.contains(CursorMode::Metadata) => Some(CursorMode::Metadata),
        Ok(modes) if modes.contains(CursorMode::Embedded) => Some(CursorMode::Embedded),
        Ok(modes) if modes.contains(CursorMode::Hidden) => Some(CursorMode::Hidden),
        Ok(modes) => {
            debug!(target: crate::LOG_TARGET, ?modes, "portal does not advertise a usable cursor mode; leaving cursor mode unset");
            None
        }
        Err(err) => {
            debug!(target: crate::LOG_TARGET, error = %err, "failed to query AvailableCursorModes; leaving cursor mode unset");
            None
        }
    }
}

async fn select_screencast_sources_with_fallback<I>(
    screencast: &Screencast,
    session: &Session<I>,
    gen: u64,
    label: &str,
    build_opts: impl Fn(Option<CursorMode>) -> SelectSourcesOptions,
) -> Result<bool>
where
    I: ashpd::desktop::SessionPortal + ashpd::desktop::screencast::IsScreencastSession,
{
    let mut cursor_mode = choose_portal_cursor_mode(screencast).await;
    if let Err(err) = screencast
        .select_sources(session, build_opts(cursor_mode))
        .await
    {
        if cursor_mode == Some(CursorMode::Metadata) {
            warn!(target: crate::LOG_TARGET,
                generation = gen,
                error = %err,
                "{label} select_sources rejected CursorMode::Metadata; falling back to Embedded"
            );
            cursor_mode = Some(CursorMode::Embedded);
            screencast
                .select_sources(session, build_opts(cursor_mode))
                .await
                .with_context(|| format!("select ScreenCast sources for {label}"))?;
        } else {
            return Err(err).with_context(|| format!("select ScreenCast sources for {label}"));
        }
    }
    info!(target: crate::LOG_TARGET, generation = gen, ?cursor_mode, "{label}: selected Wayland cursor mode");
    Ok(cursor_mode == Some(CursorMode::Metadata))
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

type PortalStream = (u32, Option<(u32, u32)>, Option<(i32, i32)>);

fn extract_portal_streams(
    streams: &[ashpd::desktop::screencast::Stream],
    label: &str,
) -> Result<Vec<PortalStream>> {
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

pub(super) fn match_portal_streams_to_monitors(
    streams: &[PortalStream],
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

pub(super) fn initial_portal_stream_index(streams: &[PortalStreamMeta]) -> usize {
    streams.iter().position(|s| s.is_primary).unwrap_or(0)
}

pub(super) async fn connect_portal_bundle(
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
            info!(target: crate::LOG_TARGET, generation = gen, "reusing saved Wayland ScreenCast restore_token");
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
        info!(target: crate::LOG_TARGET,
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
        info!(target: crate::LOG_TARGET, generation = gen, "reusing saved Wayland RemoteDesktop restore_token");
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

    info!(target: crate::LOG_TARGET,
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
        warn!(target: crate::LOG_TARGET, "GNOME RemoteDesktop portal did not grant Keyboard device; remote typing will be ignored");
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
                info!(target: crate::LOG_TARGET, generation = gen, "Wayland portal clipboard sync active");
                Some(tx)
            }
            Err(err) => {
                warn!(target: crate::LOG_TARGET, error = %err, "failed to start Wayland clipboard worker");
                None
            }
        },
        Some(_) => {
            warn!(target: crate::LOG_TARGET,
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
                warn!(target: crate::LOG_TARGET, stage, error = %err, "org.freedesktop.portal.Clipboard request failed; clipboard sync disabled");
                None
            }
        },
        Err(err) => {
            warn!(target: crate::LOG_TARGET, stage, error = %err, "org.freedesktop.portal.Clipboard unavailable; clipboard sync disabled");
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
            info!(target: crate::LOG_TARGET,
                clipboard_enabled,
                "Wayland RemoteDesktop authorization granted clipboard access"
            );
        } else {
            warn!(target: crate::LOG_TARGET,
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
        debug!(target: crate::LOG_TARGET, error = %err, "closing temporary monitor authorization portal session");
    }

    let tok = new_token.ok_or_else(|| {
        anyhow!("Wayland portal did not return a restore_token; kept existing token unchanged")
    })?;
    let path = token_path.ok_or_else(|| {
        anyhow!("cannot resolve LocalDesk config directory to store restore_token")
    })?;
    save_restore_token(&path, &tok)?;
    info!(target: crate::LOG_TARGET,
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

    info!(target: crate::LOG_TARGET, generation = gen, node_id, width, height, "Wayland PipeWire capture active");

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
