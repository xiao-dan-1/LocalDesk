//! Shared and copied CPU input buffers for FFmpeg encoders.

use anyhow::{anyhow, bail, Result};
use localdesk_core::{CapturedFrame, RawFrame};
use localdesk_proto::PixelFormat;
use rsmpeg::avutil::AVFrame;
use rsmpeg::ffi;
use rsmpeg::UnsafeDerefMut;
use std::ffi::c_void;
use std::slice;
use std::sync::Arc;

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
    let src_stride = frame.stride as usize;
    let rows = frame.height as usize;
    let dst_ptr = dst.data[0];
    let dst_stride = usize::try_from(dst.linesize[0])
        .map_err(|_| anyhow!("negative AVFrame linesize {}", dst.linesize[0]))?;
    if dst_ptr.is_null() || dst_stride < row_bytes {
        bail!("invalid destination AVFrame BGRA plane");
    }
    if src_stride == row_bytes && dst_stride == row_bytes {
        // SAFETY: `dst_ptr` is valid for `rows * row_bytes` bytes.
        unsafe {
            slice::from_raw_parts_mut(dst_ptr, rows * row_bytes)
                .copy_from_slice(&frame.data[..rows * row_bytes]);
        }
    } else {
        for y in 0..rows {
            let src_row = &frame.data[y * src_stride..y * src_stride + row_bytes];
            // SAFETY: `dst_ptr` has `dst_stride` bytes per row for `rows` rows.
            let dst_row =
                unsafe { slice::from_raw_parts_mut(dst_ptr.add(y * dst_stride), row_bytes) };
            dst_row.copy_from_slice(src_row);
        }
    }
    Ok(())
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
    let expected = y_len + 2 * uv_w * uv_h;
    if frame.data.len() < expected {
        bail!("I420 frame smaller than expected");
    }

    let src_y = &frame.data[..y_len];
    let src_u = &frame.data[y_len..y_len + uv_w * uv_h];
    let src_v = &frame.data[y_len + uv_w * uv_h..expected];

    for (plane, req_row) in [(0usize, w), (1, uv_w), (2, uv_w)] {
        let ls = usize::try_from(dst.linesize[plane])
            .map_err(|_| anyhow!("negative AVFrame linesize on plane {plane}"))?;
        if dst.data[plane].is_null() || ls < req_row {
            bail!("invalid destination AVFrame I420 plane {plane}");
        }
    }

    unsafe {
        copy_plane_to_avframe(src_y, w, h, dst.data[0], dst.linesize[0] as usize);
        copy_plane_to_avframe(src_u, uv_w, uv_h, dst.data[1], dst.linesize[1] as usize);
        copy_plane_to_avframe(src_v, uv_w, uv_h, dst.data[2], dst.linesize[2] as usize);
    }
    Ok(())
}

unsafe fn copy_plane_to_avframe(
    src: &[u8],
    row_bytes: usize,
    rows: usize,
    dst_ptr: *mut u8,
    dst_stride: usize,
) {
    for y in 0..rows {
        let src_row = &src[y * row_bytes..(y + 1) * row_bytes];
        let dst_row = unsafe { slice::from_raw_parts_mut(dst_ptr.add(y * dst_stride), row_bytes) };
        dst_row.copy_from_slice(src_row);
    }
}
