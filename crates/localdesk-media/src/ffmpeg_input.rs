//! Shared and copied CPU input buffers for FFmpeg encoders.

use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::{CapturedFrame, RawFrame};
use localdesk_proto::PixelFormat;
use rsmpeg::avutil::AVFrame;
use rsmpeg::avcodec::AVPacket;
use rsmpeg::ffi;
use rsmpeg::UnsafeDerefMut;
use std::ffi::c_void;
use super::csc::{copy_rows, YuvPlane};
use std::sync::Arc;

/// Allocate an FFmpeg-padded packet and copy an untrusted wire payload into it.
pub(super) fn packet_from_bytes(bytes: &[u8]) -> Result<AVPacket> {
    let len = i32::try_from(bytes.len()).context("packet too large")?;
    let mut packet = AVPacket::new();
    // SAFETY: FFmpeg allocates a buffer with its required padding for `len` bytes.
    let rc = unsafe { ffi::av_new_packet(packet.as_mut_ptr(), len) };
    if rc < 0 {
        bail!("av_new_packet failed with error {rc}");
    }
    // SAFETY: `av_new_packet` initialized `data` for exactly `bytes.len()` bytes.
    unsafe { std::slice::from_raw_parts_mut(packet.data, bytes.len()).copy_from_slice(bytes) };
    Ok(packet)
}

fn checked_bgra_row_bytes(width: u32, height: u32, stride: u32, len: usize) -> Result<usize> {
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| anyhow!("BGRA width overflow"))?;
    let src_stride = stride as usize;
    if src_stride < row_bytes {
        bail!("BGRA stride {src_stride} smaller than row_bytes {row_bytes}");
    }
    let rows = height as usize;
    let needed = src_stride
        .checked_mul(rows)
        .ok_or_else(|| anyhow!("BGRA stride overflow"))?;
    if len < needed {
        bail!(
            "BGRA frame too small: got {} bytes, expected at least {}",
            len,
            needed
        );
    }

    Ok(row_bytes)
}

/// Borrow only immutable, host-readable BGRA. Opaque textures still need
/// their platform-specific path, and other pixel formats need conversion.
pub(super) fn shared_bgra_frame(frame: &Arc<CapturedFrame>) -> Result<Option<AVFrame>> {
    let (data, stride) = match frame.as_ref() {
        CapturedFrame::Cpu(raw) if raw.format == PixelFormat::Bgra => {
            (raw.data.as_slice(), raw.stride)
        }
        #[cfg(target_os = "linux")]
        CapturedFrame::Gpu(gpu) if gpu.format == PixelFormat::Bgra => {
            let Some(data) = gpu.surface.pinned_bgra() else {
                return Ok(None);
            };
            (data, gpu.stride)
        }
        _ => return Ok(None),
    };
    checked_bgra_row_bytes(frame.width(), frame.height(), stride, data.len())?;
    let mut input = AVFrame::new();
    input.set_format(ffi::AV_PIX_FMT_BGRA);
    input.set_width(i32::try_from(frame.width())?);
    input.set_height(i32::try_from(frame.height())?);
    let stride = i32::try_from(stride)?;
    let pixels = data.as_ptr().cast_mut();
    let owner = Arc::into_raw(Arc::clone(frame));

    unsafe extern "C" fn release(owner: *mut c_void, _: *mut u8) {
        // SAFETY: FFmpeg calls this once when the final AVBufferRef is released.
        unsafe { drop(Arc::from_raw(owner.cast::<CapturedFrame>())) };
    }

    // SAFETY: the extra reference retains the Vec or pinned lease even when the
    // codec retains the frame after send_frame. FFmpeg must copy before writing.
    unsafe {
        let buffer = ffi::av_buffer_create(
            pixels,
            data.len(),
            Some(release),
            owner.cast_mut().cast(),
            ffi::AV_BUFFER_FLAG_READONLY as i32,
        );
        if buffer.is_null() {
            drop(Arc::from_raw(owner));
            bail!("allocate shared BGRA buffer reference");
        }
        let inner = input.deref_mut();
        inner.buf[0] = buffer;
        inner.data[0] = pixels;
        inner.linesize[0] = stride;
    }
    Ok(Some(input))
}

pub(super) fn copy_bgra_into_avframe(frame: &RawFrame, dst: &mut AVFrame) -> Result<()> {
    let row_bytes =
        checked_bgra_row_bytes(frame.width, frame.height, frame.stride, frame.data.len())?;
    write_plane(dst, 0, &frame.data, frame.stride as usize, row_bytes, frame.height as usize)
}

/// The caller supplies a writable FFmpeg frame allocated for this format.
pub(super) fn write_plane(
    dst: &mut AVFrame, i: usize, data: &[u8], stride: usize, width: usize, height: usize,
) -> Result<()> {
    let pitch = usize::try_from(dst.linesize[i])?;
    if height > usize::try_from(dst.height)? {
        bail!("short destination frame");
    }
    // SAFETY: FFmpeg allocated the target plane; copy_rows checks the pointer,
    // pitch and source span before copying from independent CPU storage.
    unsafe { copy_rows(YuvPlane { data, stride }, dst.data[i], pitch, width, height) }
}

pub(super) fn copy_i420_into_avframe(frame: &RawFrame, dst: &mut AVFrame) -> Result<()> {
    if !frame.width.is_multiple_of(2) || !frame.height.is_multiple_of(2) {
        bail!(
            "I420 frame dimensions {}x{} must be even",
            frame.width,
            frame.height
        );
    }
    let w = frame.width as usize;
    let h = frame.height as usize;
    let uv_w = w / 2;
    let uv_h = h / 2;
    let y_len = w
        .checked_mul(h)
        .ok_or_else(|| anyhow!("I420 dimension overflow"))?;
    let uv_len = y_len / 4;
    let expected = y_len.checked_add(2 * uv_len).ok_or_else(|| anyhow!("I420 size overflow"))?;
    if frame.data.len() < expected {
        bail!("I420 frame smaller than expected");
    }
    let (y, uv) = frame.data[..expected].split_at(y_len);
    let (u, v) = uv.split_at(uv_len);
    write_plane(dst, 0, y, w, w, h)?;
    write_plane(dst, 1, u, uv_w, uv_w, uv_h)?;
    write_plane(dst, 2, v, uv_w, uv_w, uv_h)
}
