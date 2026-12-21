//! Clipboard image validation, decoding and PNG encoding.

use anyhow::{anyhow, bail, Context, Result};
use localdesk_proto::{is_valid_png_header, MAX_CLIPBOARD_IMAGE_BYTES};
use rsmpeg::avcodec::{AVCodec, AVCodecContext, AVPacket};
use rsmpeg::avutil::{AVFrame, AVRational};
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use rsmpeg::swscale::SwsContext;
use std::slice;

const MAX_PNG_DIM: u32 = 8192;
const MAX_PNG_PIXELS: usize = 33_554_432;

fn validate_png_dimensions(width: u32, height: u32) -> Result<(usize, usize)> {
    if width == 0 || height == 0 || width > MAX_PNG_DIM || height > MAX_PNG_DIM {
        bail!("PNG dimensions {width}x{height} out of bounds (1..={MAX_PNG_DIM})");
    }
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| anyhow!("PNG pixel count overflow"))?;
    if pixels > MAX_PNG_PIXELS {
        bail!("PNG pixel count {pixels} exceeds maximum {MAX_PNG_PIXELS}");
    }
    Ok((width as usize, height as usize))
}

/// Encodes tightly packed `BGRA` pixels into a standard PNG byte stream via FFmpeg.
pub fn encode_bgra_to_png(width: u32, height: u32, bgra: &[u8]) -> Result<Vec<u8>> {
    let (w, h) = validate_png_dimensions(width, height)?;
    let row_bytes = w
        .checked_mul(4)
        .ok_or_else(|| anyhow!("PNG row bytes overflow"))?;
    let expected = row_bytes
        .checked_mul(h)
        .ok_or_else(|| anyhow!("PNG buffer size overflow"))?;
    if bgra.len() != expected {
        bail!(
            "BGRA buffer length {} does not match {}x{}x4 ({expected})",
            bgra.len(),
            width,
            height
        );
    }

    let codec = AVCodec::find_encoder(ffi::AV_CODEC_ID_PNG)
        .ok_or_else(|| anyhow!("FFmpeg PNG encoder not found"))?;
    let mut ctx = AVCodecContext::new(&codec);
    let w_i32 = i32::try_from(width)?;
    let h_i32 = i32::try_from(height)?;
    ctx.set_width(w_i32);
    ctx.set_height(h_i32);
    ctx.set_pix_fmt(ffi::AV_PIX_FMT_RGBA);
    ctx.set_time_base(AVRational { num: 1, den: 1 });
    ctx.open(None).context("open FFmpeg PNG encoder")?;

    let mut rgba_frame = AVFrame::new();
    rgba_frame.set_width(w_i32);
    rgba_frame.set_height(h_i32);
    rgba_frame.set_format(ffi::AV_PIX_FMT_RGBA);
    rgba_frame.set_pts(0);
    rgba_frame.get_buffer(32).context("allocate PNG RGBA AVFrame")?;

    let mut sws = SwsContext::get_context(
        w_i32,
        h_i32,
        ffi::AV_PIX_FMT_BGRA,
        w_i32,
        h_i32,
        ffi::AV_PIX_FMT_RGBA,
        ffi::SWS_POINT as _,
        None,
        None,
        None,
    )
    .ok_or_else(|| anyhow!("failed to create BGRA->RGBA SwsContext for PNG"))?;
    let src_slices = [
        bgra.as_ptr(),
        std::ptr::null(),
        std::ptr::null(),
        std::ptr::null(),
    ];
    let src_strides = [row_bytes as i32, 0, 0, 0];
    // SAFETY: `src_slices` points to `expected` BGRA bytes and `rgba_frame` owns valid allocated buffers.
    unsafe {
        sws.scale(
            src_slices.as_ptr(),
            src_strides.as_ptr(),
            0,
            h_i32,
            rgba_frame.data.as_ptr(),
            rgba_frame.linesize.as_ptr(),
        )
        .context("convert BGRA to RGBA for PNG")?;
    }

    ctx.send_frame(Some(&rgba_frame))
        .context("send RGBA frame to PNG encoder")?;
    ctx.send_frame(None).context("flush PNG encoder")?;

    let mut out = Vec::new();
    loop {
        match ctx.receive_packet() {
            Ok(pkt) => {
                if !pkt.data.is_null() && pkt.size > 0 {
                    // SAFETY: FFmpeg guarantees `pkt.data` is valid for `pkt.size` bytes.
                    let slice = unsafe { slice::from_raw_parts(pkt.data, pkt.size as usize) };
                    if out.len().saturating_add(slice.len()) > MAX_CLIPBOARD_IMAGE_BYTES {
                        bail!("encoded PNG exceeds maximum {MAX_CLIPBOARD_IMAGE_BYTES} bytes");
                    }
                    out.extend_from_slice(slice);
                }
            }
            Err(RsmpegError::EncoderDrainError) | Err(RsmpegError::EncoderFlushedError) => break,
            Err(err) => return Err(err).context("receive packet from PNG encoder"),
        }
    }
    if !is_valid_png_header(&out) {
        bail!("PNG encoder produced invalid output ({} bytes)", out.len());
    }
    Ok(out)
}

fn decode_codec_image_to_bgra(codec_id: ffi::AVCodecID, bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    if bytes.is_empty() || bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        bail!(
            "invalid or oversized clipboard image input ({} bytes)",
            bytes.len()
        );
    }

    let codec = AVCodec::find_decoder(codec_id)
        .ok_or_else(|| anyhow!("FFmpeg image decoder {codec_id} not found"))?;
    let mut ctx = AVCodecContext::new(&codec);
    ctx.open(None).context("open FFmpeg image decoder")?;

    let mut av_pkt = AVPacket::new();
    let len_i32 = i32::try_from(bytes.len()).context("image packet too large")?;
    // SAFETY: `av_new_packet` allocates FFmpeg-padded packet buffer for `len_i32` bytes.
    let alloc_rc = unsafe { ffi::av_new_packet(av_pkt.as_mut_ptr(), len_i32) };
    if alloc_rc < 0 {
        bail!("av_new_packet failed with error {alloc_rc}");
    }
    // SAFETY: `av_pkt.data` is valid for `bytes.len()` bytes after `av_new_packet`.
    unsafe {
        slice::from_raw_parts_mut(av_pkt.data, bytes.len()).copy_from_slice(bytes);
    }

    ctx.send_packet(Some(&av_pkt))
        .context("send image packet to decoder")?;
    ctx.send_packet(None).context("flush image decoder")?;

    let frame = ctx
        .receive_frame()
        .context("receive decoded image frame")?;
    let width = u32::try_from(frame.width).map_err(|_| anyhow!("negative image width"))?;
    let height = u32::try_from(frame.height).map_err(|_| anyhow!("negative image height"))?;
    let (w, h) = validate_png_dimensions(width, height)?;
    let row_bytes = w * 4;
    let mut out = vec![0u8; row_bytes * h];

    if frame.format == ffi::AV_PIX_FMT_BGRA {
        let src_stride = usize::try_from(frame.linesize[0])
            .map_err(|_| anyhow!("invalid image BGRA linesize"))?;
        if frame.data[0].is_null() || src_stride < row_bytes {
            bail!("invalid image BGRA frame plane");
        }
        for y in 0..h {
            // SAFETY: `frame.data[0]` holds `h` rows of stride `src_stride`.
            let row = unsafe {
                slice::from_raw_parts(frame.data[0].add(y * src_stride), row_bytes)
            };
            out[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(row);
        }
        return Ok((width, height, out));
    }

    let mut sws = SwsContext::get_context(
        frame.width,
        frame.height,
        frame.format,
        frame.width,
        frame.height,
        ffi::AV_PIX_FMT_BGRA,
        ffi::SWS_POINT as _,
        None,
        None,
        None,
    )
    .ok_or_else(|| anyhow!("failed to create image->BGRA SwsContext"))?;
    let dst_slices = [
        out.as_mut_ptr(),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
    ];
    let dst_strides = [row_bytes as i32, 0, 0, 0];
    // SAFETY: `frame.data`/`linesize` belong to valid decoded `AVFrame` and `out` holds `h * row_bytes`.
    unsafe {
        sws.scale(
            frame.data.as_ptr().cast(),
            frame.linesize.as_ptr(),
            0,
            frame.height,
            dst_slices.as_ptr(),
            dst_strides.as_ptr(),
        )
        .context("convert decoded image frame to BGRA")?;
    }

    Ok((width, height, out))
}

/// Decodes a PNG byte stream into tightly packed `(width, height, bgra)` pixels via FFmpeg.
pub fn decode_png_to_bgra(png_bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    if !is_valid_png_header(png_bytes) {
        bail!(
            "invalid or oversized PNG input ({} bytes)",
            png_bytes.len()
        );
    }
    decode_codec_image_to_bgra(ffi::AV_CODEC_ID_PNG, png_bytes)
}

/// Validates PNG bytes or transcodes supported clipboard image MIMEs (`image/bmp`, `image/jpeg`, `image/webp`) to PNG.
pub fn decode_image_to_png(mime: &str, bytes: &[u8]) -> Result<Vec<u8>> {
    if bytes.is_empty() || bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        bail!(
            "invalid or oversized clipboard image ({} bytes)",
            bytes.len()
        );
    }
    let norm = mime
        .split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase();
    let codec_id = match norm.as_str() {
        "image/png" => {
            if !is_valid_png_header(bytes) {
                bail!("clipboard image/png payload missing valid PNG signature");
            }
            return Ok(bytes.to_vec());
        }
        "image/bmp" | "image/x-bmp" | "image/x-ms-bmp" => ffi::AV_CODEC_ID_BMP,
        "image/jpeg" | "image/jpg" => ffi::AV_CODEC_ID_MJPEG,
        "image/webp" => ffi::AV_CODEC_ID_WEBP,
        _ => bail!("unsupported clipboard image mime '{mime}'"),
    };
    let (w, h, bgra) = decode_codec_image_to_bgra(codec_id, bytes)?;
    encode_bgra_to_png(w, h, &bgra)
}
