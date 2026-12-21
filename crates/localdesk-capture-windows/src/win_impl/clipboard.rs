//! Win32 clipboard ownership and text, PNG and DIB transfers.

use crate::cf_dib_to_bgra;
use crate::dib::MAX_CF_DIB_BYTES;
use anyhow::{anyhow, Context, Result};
use localdesk_core::ClipboardBackend;
use localdesk_proto::{
    is_valid_png_header, should_prefer_clipboard_image_over_text, MAX_CLIPBOARD_IMAGE_BYTES,
    MAX_CLIPBOARD_TEXT_BYTES,
};
use std::mem::size_of;
use std::ptr;
use std::sync::OnceLock;
use std::time::Duration;
use tracing::debug;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_DIBV5: u32 = 17;

fn registered_png_clipboard_format() -> Option<u32> {
    static PNG_FMT: OnceLock<u32> = OnceLock::new();
    const PNG_NAME: [u16; 4] = [b'P' as u16, b'N' as u16, b'G' as u16, 0];
    let id = *PNG_FMT.get_or_init(|| unsafe {
        RegisterClipboardFormatW(PCWSTR::from_raw(PNG_NAME.as_ptr()))
    });
    (id != 0).then_some(id)
}

/// Item observed on the Windows clipboard when `GetClipboardSequenceNumber()` advances.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WinClipboardChange {
    Text(String),
    ImagePng(Vec<u8>),
    ImageBgra {
        width: u32,
        height: u32,
        bgra: Vec<u8>,
    },
}

/// Windows native clipboard backend supporting `CF_UNICODETEXT`, `"PNG"`, and `CF_DIB`.
pub struct WindowsClipboard {
    last_seq: u32,
}

impl WindowsClipboard {
    pub fn new() -> Self {
        Self {
            last_seq: unsafe { GetClipboardSequenceNumber() },
        }
    }

    /// Writes both the registered `"PNG"` format and optional `CF_DIB` fallback in a single
    /// clipboard transaction so modern PNG apps and legacy GDI apps both paste cleanly.
    pub fn set_image_png_and_dib(&mut self, png: &[u8], dib: Option<&[u8]>) -> Result<()> {
        if !is_valid_png_header(png) {
            return Ok(());
        }
        let png_fmt = registered_png_clipboard_format();
        if png_fmt.is_none() && dib.is_none() {
            return Ok(());
        }

        let hmem_png = if png_fmt.is_some() {
            let h = unsafe { GlobalAlloc(GMEM_MOVEABLE, png.len()) }
                .context("GlobalAlloc for clipboard PNG")?;
            let locked = unsafe { GlobalLock(h) } as *mut u8;
            if locked.is_null() {
                unsafe {
                    let _ = GlobalFree(h);
                }
                return Err(anyhow!("GlobalLock returned null for clipboard PNG"));
            }
            unsafe {
                ptr::copy_nonoverlapping(png.as_ptr(), locked, png.len());
                let _ = GlobalUnlock(h);
            }
            Some(h)
        } else {
            None
        };

        let hmem_dib = if let Some(dib_bytes) = dib.filter(|d| !d.is_empty() && d.len() <= MAX_CF_DIB_BYTES) {
            match unsafe { GlobalAlloc(GMEM_MOVEABLE, dib_bytes.len()) } {
                Ok(h) => {
                    let locked = unsafe { GlobalLock(h) } as *mut u8;
                    if locked.is_null() {
                        unsafe {
                            let _ = GlobalFree(h);
                        }
                        None
                    } else {
                        unsafe {
                            ptr::copy_nonoverlapping(dib_bytes.as_ptr(), locked, dib_bytes.len());
                            let _ = GlobalUnlock(h);
                        }
                        Some(h)
                    }
                }
                Err(err) => {
                    debug!(target: super::LOG_TARGET, error = %err, "GlobalAlloc for CF_DIB fallback failed");
                    None
                }
            }
        } else {
            None
        };

        if let Err(err) = open_clipboard_retry() {
            if let Some(h) = hmem_png {
                unsafe {
                    let _ = GlobalFree(h);
                }
            }
            if let Some(h) = hmem_dib {
                unsafe {
                    let _ = GlobalFree(h);
                }
            }
            return Err(err);
        }

        let mut any_ok = false;
        let mut last_err: Option<windows::core::Error> = None;
        unsafe {
            let _ = EmptyClipboard();
            if let (Some(fmt), Some(h)) = (png_fmt, hmem_png) {
                match SetClipboardData(fmt, HANDLE(h.0)) {
                    Ok(_) => any_ok = true,
                    Err(err) => {
                        let _ = GlobalFree(h);
                        last_err = Some(err);
                    }
                }
            }
            if let Some(h) = hmem_dib {
                match SetClipboardData(CF_DIB, HANDLE(h.0)) {
                    Ok(_) => any_ok = true,
                    Err(err) => {
                        let _ = GlobalFree(h);
                        if last_err.is_none() {
                            last_err = Some(err);
                        }
                    }
                }
            }
            let _ = CloseClipboard();
        }

        self.last_seq = unsafe { GetClipboardSequenceNumber() };
        if !any_ok {
            if let Some(err) = last_err {
                return Err(err).context("SetClipboardData(PNG/CF_DIB) failed");
            }
        }
        Ok(())
    }

    /// Polls for any local clipboard change (preferring `"PNG"`, `CF_DIBV5`, `CF_DIB` when
    /// text is absent or merely an image URI/path, otherwise `CF_UNICODETEXT`).
    pub fn poll_local_change_item(&mut self) -> Option<WinClipboardChange> {
        let seq = unsafe { GetClipboardSequenceNumber() };
        if seq == self.last_seq {
            return None;
        }

        let has_text = unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) }.is_ok();
        let png_fmt = registered_png_clipboard_format();
        let has_png = png_fmt.is_some_and(|fmt| unsafe { IsClipboardFormatAvailable(fmt) }.is_ok());
        let has_dibv5 = unsafe { IsClipboardFormatAvailable(CF_DIBV5) }.is_ok();
        let has_dib = unsafe { IsClipboardFormatAvailable(CF_DIB) }.is_ok();
        if !has_text && !has_png && !has_dibv5 && !has_dib {
            self.last_seq = seq;
            return None;
        }
        if open_clipboard_retry().is_err() {
            // Keep `self.last_seq` unchanged so the next tick retries instead of dropping this copy.
            return None;
        }
        self.last_seq = seq;

        let change = unsafe {
            let text_opt = if has_text {
                GetClipboardData(CF_UNICODETEXT)
                    .ok()
                    .and_then(|handle| read_unicode_handle(HGLOBAL(handle.0)))
                    .filter(|s| !s.is_empty() && s.len() <= MAX_CLIPBOARD_TEXT_BYTES)
            } else {
                None
            };

            let mut res: Option<WinClipboardChange> = None;
            if (has_png || has_dibv5 || has_dib)
                && should_prefer_clipboard_image_over_text(text_opt.as_deref())
            {
                if let (true, Some(fmt)) = (has_png, png_fmt) {
                    res = GetClipboardData(fmt)
                        .ok()
                        .and_then(|handle| {
                            read_hglobal_bytes(HGLOBAL(handle.0), MAX_CLIPBOARD_IMAGE_BYTES)
                        })
                        .filter(|bytes| is_valid_png_header(bytes))
                        .map(WinClipboardChange::ImagePng);
                }
                if res.is_none() && has_dibv5 {
                    res = GetClipboardData(CF_DIBV5)
                        .ok()
                        .and_then(|handle| {
                            read_hglobal_bytes(HGLOBAL(handle.0), MAX_CF_DIB_BYTES)
                        })
                        .and_then(|dib| cf_dib_to_bgra(&dib).ok())
                        .map(|(width, height, bgra)| WinClipboardChange::ImageBgra {
                            width,
                            height,
                            bgra,
                        });
                }
                if res.is_none() && has_dib {
                    res = GetClipboardData(CF_DIB)
                        .ok()
                        .and_then(|handle| {
                            read_hglobal_bytes(HGLOBAL(handle.0), MAX_CF_DIB_BYTES)
                        })
                        .and_then(|dib| cf_dib_to_bgra(&dib).ok())
                        .map(|(width, height, bgra)| WinClipboardChange::ImageBgra {
                            width,
                            height,
                            bgra,
                        });
                }
            }
            if res.is_none() {
                res = text_opt.map(WinClipboardChange::Text);
            }
            let _ = CloseClipboard();
            res
        };
        change
    }
}

impl Default for WindowsClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardBackend for WindowsClipboard {
    fn set_text(&mut self, text: &str) -> Result<()> {
        if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return Ok(());
        }
        let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let byte_len = utf16.len() * size_of::<u16>();

        let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) }
            .context("GlobalAlloc for clipboard text")?;
        let locked = unsafe { GlobalLock(hmem) } as *mut u16;
        if locked.is_null() {
            unsafe {
                let _ = GlobalFree(hmem);
            }
            return Err(anyhow!("GlobalLock returned null"));
        }
        unsafe {
            ptr::copy_nonoverlapping(utf16.as_ptr(), locked, utf16.len());
            let _ = GlobalUnlock(hmem);
        }

        if let Err(err) = open_clipboard_retry() {
            unsafe {
                let _ = GlobalFree(hmem);
            }
            return Err(err);
        }

        let set_res = unsafe {
            let _ = EmptyClipboard();
            SetClipboardData(CF_UNICODETEXT, HANDLE(hmem.0))
        };
        unsafe {
            let _ = CloseClipboard();
        }
        if let Err(err) = set_res {
            unsafe {
                let _ = GlobalFree(hmem);
            }
            return Err(err).context("SetClipboardData(CF_UNICODETEXT) failed");
        }

        self.last_seq = unsafe { GetClipboardSequenceNumber() };
        Ok(())
    }

    fn poll_local_change(&mut self) -> Option<String> {
        match self.poll_local_change_item() {
            Some(WinClipboardChange::Text(text)) => Some(text),
            _ => None,
        }
    }
}

fn open_clipboard_retry() -> Result<()> {
    for attempt in 0..3 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            return Ok(());
        }
        if attempt < 2 {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    unsafe { OpenClipboard(None) }.context("OpenClipboard failed after retries")
}

unsafe fn read_hglobal_bytes(hmem: HGLOBAL, max_bytes: usize) -> Option<Vec<u8>> {
    if hmem.is_invalid() {
        return None;
    }
    // SAFETY: Caller passes a valid clipboard `HGLOBAL`; we verify `byte_len <= max_bytes`
    // and non-null `GlobalLock` pointer before copying and always release with `GlobalUnlock`.
    unsafe {
        let byte_len = GlobalSize(hmem);
        if byte_len == 0 || byte_len > max_bytes {
            return None;
        }
        let ptr = GlobalLock(hmem) as *const u8;
        if ptr.is_null() {
            return None;
        }
        let out = std::slice::from_raw_parts(ptr, byte_len).to_vec();
        let _ = GlobalUnlock(hmem);
        Some(out)
    }
}

unsafe fn read_unicode_handle(hmem: HGLOBAL) -> Option<String> {
    if hmem.is_invalid() {
        return None;
    }
    // SAFETY: Caller passes a `CF_UNICODETEXT` `HGLOBAL`; NUL-scan is bounded by `max_units <= byte_cap / 2`
    // so `ptr.add(len)` and `from_raw_parts` remain within the locked global buffer before `GlobalUnlock`.
    unsafe {
        let byte_cap = GlobalSize(hmem);
        if byte_cap < 2 {
            return None;
        }
        let ptr = GlobalLock(hmem) as *const u16;
        if ptr.is_null() {
            return None;
        }
        let max_units = (byte_cap / 2).min((MAX_CLIPBOARD_TEXT_BYTES / 2) + 2);
        let mut len = 0usize;
        while len < max_units && *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let decoded = String::from_utf16(slice).ok();
        let _ = GlobalUnlock(hmem);
        decoded
    }
}
