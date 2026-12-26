//! Clipboard forwarding, local change detection and remote echo suppression.

use super::{shared::lock_unpoison, ViewerUiShared};
use crate::bulk::OutgoingPng;
#[cfg(target_os = "linux")]
use crate::linux_clipboard::{LinuxClipboard, LinuxClipboardEvent};
#[cfg(target_os = "windows")]
use localdesk_core::ClipboardBackend as _;
use localdesk_proto::{ClipboardGuard, ClipboardImageGuard, ControlMsg};
use std::sync::Mutex;
use tracing::{info, warn};

#[derive(Default)]
pub(super) struct ClipboardForwarder {
    pub(super) text: ClipboardGuard,
    pub(super) image: ClipboardImageGuard,
    pub(super) last_local_clip: Option<String>,
}

impl ClipboardForwarder {
    pub(super) fn forward_local_text(&mut self, text: String, ctrl: &ViewerUiShared) {
        if self.last_local_clip.as_ref() == Some(&text) {
            return;
        }
        if let Some(to_send) = self.text.should_send_local(&text) {
            ctrl.send_control_msg(ControlMsg::ClipboardText(to_send));
        }
        self.last_local_clip = Some(text);
    }

    #[cfg(any(target_os = "linux", windows, test))]
    pub(super) fn forward_local_png(
        &mut self,
        png: Vec<u8>,
        outgoing: &OutgoingPng,
        backend: Option<&'static str>,
    ) {
        if self.image.should_send_local(&png) {
            info!(target: super::LOG_TARGET,
                bytes = png.len(),
                direction = "viewer->host",
                backend,
                "queued clipboard image sync"
            );
            outgoing.enqueue(png);
        }
    }
}

pub(super) struct ViewerClipboardSync {
    forwarder: ClipboardForwarder,
    #[cfg(target_os = "windows")]
    win_clip: localdesk_capture_windows::WindowsClipboard,
    #[cfg(target_os = "linux")]
    linux_clip: LinuxClipboard,
}

impl ViewerClipboardSync {
    pub(super) fn new(video: &sdl2::VideoSubsystem) -> Self {
        #[cfg(target_os = "linux")]
        let linux_clip = LinuxClipboard::new(video.current_video_driver());
        #[cfg(target_os = "linux")]
        let last_local_clip = if linux_clip.handles_text_natively() {
            None
        } else {
            video.clipboard().clipboard_text().ok()
        };
        #[cfg(not(target_os = "linux"))]
        let last_local_clip = video.clipboard().clipboard_text().ok();
        Self {
            forwarder: ClipboardForwarder {
                last_local_clip,
                ..Default::default()
            },
            #[cfg(target_os = "windows")]
            win_clip: localdesk_capture_windows::WindowsClipboard::new(),
            #[cfg(target_os = "linux")]
            linux_clip,
        }
    }

    pub(super) fn on_focus_gained(&self) {
        #[cfg(target_os = "linux")]
        self.linux_clip.notify_focus_gained();
    }

    pub(super) fn on_clipboard_update(&self) {
        #[cfg(target_os = "linux")]
        self.linux_clip.notify_clipboard_update();
    }

    pub(super) fn should_poll_unfocused(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.linux_clip.handles_text_natively()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    pub(super) fn poll_local(
        &mut self,
        video: &sdl2::VideoSubsystem,
        shared: &ViewerUiShared,
        outgoing_png: &OutgoingPng,
    ) {
        #[cfg(target_os = "windows")]
        {
            use localdesk_capture_windows::WinClipboardChange;
            let _ = video;
            if let Some(change) = self.win_clip.poll_local_change_item() {
                match change {
                    WinClipboardChange::Text(text) => {
                        self.forwarder.forward_local_text(text, shared);
                    }
                    WinClipboardChange::ImagePng(png) => {
                        self.forwarder.forward_local_png(png, outgoing_png, None);
                    }
                    WinClipboardChange::ImageBgra { width, height, bgra } => {
                        match localdesk_media::encode_bgra_to_png(width, height, &bgra) {
                            Ok(png) => self.forwarder.forward_local_png(png, outgoing_png, None),
                            Err(err) => {
                                warn!(target: super::LOG_TARGET, error = %err, "viewer failed to encode CF_DIB clipboard image to PNG");
                            }
                        }
                    }
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            for ev in self.linux_clip.poll_local() {
                match ev {
                    LinuxClipboardEvent::Text(text) => {
                        self.forwarder.forward_local_text(text, shared);
                    }
                    LinuxClipboardEvent::ImagePng(png) => self.forwarder.forward_local_png(
                        png,
                        outgoing_png,
                        Some(self.linux_clip.backend_name()),
                    ),
                }
            }
            if self.linux_clip.handles_text_natively() {
                return;
            }
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        let _ = outgoing_png;
        #[cfg(not(target_os = "windows"))]
        if let Ok(text) = video.clipboard().clipboard_text() {
            self.forwarder.forward_local_text(text, shared);
        }
    }

    pub(super) fn apply_remote(
        &mut self,
        video: &sdl2::VideoSubsystem,
        incoming_text: &Mutex<Option<String>>,
        incoming_png: &Mutex<Option<Vec<u8>>>,
    ) {
        let remote_text = lock_unpoison(incoming_text).take();
        if let Some(remote_text) = remote_text {
            if let Some(clean_text) = self.forwarder.text.accept_remote(&remote_text) {
                #[cfg(target_os = "windows")]
                {
                    let _ = video;
                    if self.win_clip.set_text(&clean_text).is_ok() {
                        self.forwarder.last_local_clip = Some(clean_text);
                    }
                }
                #[cfg(target_os = "linux")]
                {
                    if self.linux_clip.handles_text_natively() {
                        match self.linux_clip.set_text(&clean_text) {
                            Ok(()) => self.forwarder.last_local_clip = Some(clean_text),
                            Err(err) => {
                                warn!(target: super::LOG_TARGET, error = %err, "viewer linux clipboard set_text failed");
                            }
                        }
                    } else if video.clipboard().set_clipboard_text(&clean_text).is_ok() {
                        self.forwarder.last_local_clip = Some(clean_text);
                    }
                }
                #[cfg(all(not(target_os = "windows"), not(target_os = "linux")))]
                {
                    if video.clipboard().set_clipboard_text(&clean_text).is_ok() {
                        self.forwarder.last_local_clip = Some(clean_text);
                    }
                }
            }
        }
        let remote_png = lock_unpoison(incoming_png).take();
        if let Some(remote_png) = remote_png {
            if self.forwarder.image.accept_remote(&remote_png) {
                #[cfg(target_os = "windows")]
                {
                    let dib = localdesk_media::decode_png_to_bgra(&remote_png)
                        .and_then(|(w, h, bgra)| localdesk_capture_windows::bgra_to_cf_dib(w, h, &bgra))
                        .ok();
                    if let Err(err) = self
                        .win_clip
                        .set_image_png_and_dib(&remote_png, dib.as_deref())
                    {
                        warn!(target: super::LOG_TARGET, error = %err, "viewer windows clipboard image apply failed");
                    } else {
                        info!(target: super::LOG_TARGET,
                            bytes = remote_png.len(),
                            direction = "host->viewer",
                            "applied remote clipboard image"
                        );
                    }
                }
                #[cfg(target_os = "linux")]
                {
                    let bytes = remote_png.len();
                    match self.linux_clip.set_image_png(&remote_png) {
                        Ok(()) => info!(target: super::LOG_TARGET,
                            bytes,
                            direction = "host->viewer",
                            backend = self.linux_clip.backend_name(),
                            "applied remote clipboard image"
                        ),
                        Err(err) => warn!(target: super::LOG_TARGET,
                            error = %err,
                            backend = self.linux_clip.backend_name(),
                            "viewer linux clipboard set_image_png failed"
                        ),
                    }
                }
            }
        }
    }
}
