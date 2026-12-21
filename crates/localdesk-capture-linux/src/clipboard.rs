//! Portal clipboard transfers, MIME selection and bounded reads from clipboard fds.

use super::runtime::{PortalSessionGuard, WaylandClipboardPayload, WaylandRuntime};
use anyhow::{anyhow, Context, Result};
use ashpd::desktop::clipboard::{Clipboard, SetSelectionOptions};
use ashpd::desktop::remote_desktop::RemoteDesktop;
use futures_util::StreamExt;
use localdesk_core::ClipboardBackend;
use localdesk_proto::{
    is_valid_png_header, should_prefer_clipboard_image_over_text, MAX_CLIPBOARD_IMAGE_BYTES,
    MAX_CLIPBOARD_TEXT_BYTES,
};
use std::fs;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, warn};

impl WaylandClipboardPayload {
    fn mimes(&self) -> Vec<&'static str> {
        match self {
            Self::Text(_) => vec!["text/plain;charset=utf-8", "text/plain"],
            Self::ImagePng(_) => vec!["image/png"],
        }
    }
}

pub(super) fn select_wayland_text_and_png_mimes(mimes: &[String]) -> (Option<&str>, bool) {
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
    pub(super) runtime: Arc<WaylandRuntime>,
    pub(super) local_rx: mpsc::UnboundedReceiver<String>,
    pub(super) local_img_rx: mpsc::UnboundedReceiver<Vec<u8>>,
}

pub(super) async fn spawn_clipboard_worker(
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
                        warn!(target: crate::LOG_TARGET, error = %err, "Wayland clipboard set_selection failed");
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
                                debug!(target: crate::LOG_TARGET, error = %err, "Wayland clipboard text selection_read failed");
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
                                        warn!(target: crate::LOG_TARGET,
                                            bytes = bytes.len(),
                                            "Wayland clipboard image/png payload failed PNG signature check"
                                        );
                                    }
                                }
                            }
                            Err(err) => {
                                warn!(target: crate::LOG_TARGET, error = %err, "Wayland clipboard image/png selection_read failed");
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
                                    warn!(target: crate::LOG_TARGET, error = %err, "Wayland clipboard image/png selection_write failed");
                                } else {
                                    debug!(target: crate::LOG_TARGET, error = %err, "Wayland clipboard selection_write failed");
                                }
                            }
                        }
                    }
                    if let Err(err) = clipboard.selection_write_done(rd_sess, serial, wrote_ok).await {
                        debug!(target: crate::LOG_TARGET, error = %err, "Wayland clipboard selection_write_done failed");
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

pub(super) fn read_fd_bytes_limited(fd: OwnedFd, max_bytes: usize) -> Result<Option<Vec<u8>>> {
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
