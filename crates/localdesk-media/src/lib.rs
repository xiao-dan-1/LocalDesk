use std::ffi::{CStr, CString};
use std::slice;

use anyhow::{anyhow, bail, Context, Result};
use bytes::{Bytes, BytesMut};
use localdesk_core::{EncodedPacket, RawFrame, VideoDecoder, VideoEncoder};
use localdesk_proto::{
    unix_now_us, ChromaFormat, FrameTimestamps, PixelFormat, VideoCodec, VideoFrameHeader,
};
use rsmpeg::avcodec::{AVCodec, AVCodecContext, AVPacket};
use rsmpeg::avutil::{AVDictionary, AVFrame, AVRational};
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use rsmpeg::swscale::SwsContext;
use rsmpeg::UnsafeDerefMut;
use tracing::{info, warn};

/// Preferred H.264 encoder backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderPreference {
    Auto,
    Nvenc,
    X264,
}

/// Configuration for `FfmpegH264Encoder`.
#[derive(Debug, Clone, Copy)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub preference: EncoderPreference,
    pub chroma: ChromaFormat,
}

/// Low-latency FFmpeg H.264 encoder (`h264_nvenc` / `libx264`).
pub struct FfmpegH264Encoder {
    backend_name: &'static str,
    width: u32,
    height: u32,
    chroma: ChromaFormat,
    input_pix_fmt: ffi::AVPixelFormat,
    codec_ctx: AVCodecContext,
    input_frame: AVFrame,
    next_pts: i64,
    sws: Option<SwsContext>,
    sws_src_w: u32,
    sws_src_h: u32,
    sws_src_fmt: ffi::AVPixelFormat,
}

// SAFETY: `FfmpegH264Encoder` exclusively owns its FFmpeg contexts and is only
// accessed via `&mut self`.
unsafe impl Send for FfmpegH264Encoder {}

impl FfmpegH264Encoder {
    pub fn new(config: EncoderConfig) -> Result<Self> {
        let width = (config.width & !1).max(16);
        let height = (config.height & !1).max(16);
        let fps = config.fps.max(1);
        let bitrate_kbps = config.bitrate_kbps.max(200);

        let chroma = config.chroma;

        let (backend_name, codec_ctx) = match config.preference {
            EncoderPreference::Auto => {
                match try_open_encoder("h264_nvenc", width, height, fps, bitrate_kbps, chroma) {
                    Ok(ctx) => {
                        info!(width, height, fps, bitrate_kbps, ?chroma, "initialized h264_nvenc encoder");
                        ("h264_nvenc", ctx)
                    }
                    Err(err) => {
                        warn!(
                            error = %err,
                            "h264_nvenc unavailable, falling back to libx264 zerolatency"
                        );
                        let ctx = try_open_encoder("libx264", width, height, fps, bitrate_kbps, chroma)
                            .context("open fallback libx264 encoder")?;
                        info!(width, height, fps, bitrate_kbps, ?chroma, "initialized libx264 encoder");
                        ("libx264", ctx)
                    }
                }
            }
            EncoderPreference::Nvenc => {
                let ctx = try_open_encoder("h264_nvenc", width, height, fps, bitrate_kbps, chroma)
                    .context("open h264_nvenc encoder")?;
                ("h264_nvenc", ctx)
            }
            EncoderPreference::X264 => {
                let ctx = try_open_encoder("libx264", width, height, fps, bitrate_kbps, chroma)
                    .context("open libx264 encoder")?;
                ("libx264", ctx)
            }
        };

        let input_pix_fmt = if backend_name == "h264_nvenc" {
            ffi::AV_PIX_FMT_BGRA
        } else {
            match chroma {
                ChromaFormat::Yuv420 => ffi::AV_PIX_FMT_YUV420P,
                ChromaFormat::Yuv444 => ffi::AV_PIX_FMT_YUV444P,
            }
        };

        let mut input_frame = AVFrame::new();
        input_frame.set_width(width as i32);
        input_frame.set_height(height as i32);
        input_frame.set_format(input_pix_fmt);
        input_frame
            .get_buffer(32)
            .context("allocate encoder input AVFrame buffer")?;

        Ok(Self {
            backend_name,
            width,
            height,
            chroma,
            input_pix_fmt,
            codec_ctx,
            input_frame,
            next_pts: 0,
            sws: None,
            sws_src_w: 0,
            sws_src_h: 0,
            sws_src_fmt: ffi::AV_PIX_FMT_NONE,
        })
    }

    pub fn output_resolution(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn prepare_input_frame(&mut self, frame: &RawFrame) -> Result<()> {
        self.input_frame
            .make_writable()
            .context("make encoder input AVFrame writable")?;

        match frame.format {
            PixelFormat::Bgra
                if self.input_pix_fmt == ffi::AV_PIX_FMT_BGRA
                    && frame.width == self.width
                    && frame.height == self.height =>
            {
                copy_bgra_into_avframe(frame, &mut self.input_frame)
            }
            PixelFormat::Bgra => self.convert_via_sws(frame, ffi::AV_PIX_FMT_BGRA),
            PixelFormat::I420
                if self.input_pix_fmt == ffi::AV_PIX_FMT_YUV420P
                    && frame.width == self.width
                    && frame.height == self.height =>
            {
                copy_i420_into_avframe(frame, &mut self.input_frame)
            }
            PixelFormat::I420 => self.convert_via_sws(frame, ffi::AV_PIX_FMT_YUV420P),
            PixelFormat::Nv12 => self.convert_via_sws(frame, ffi::AV_PIX_FMT_NV12),
            PixelFormat::I444 => self.convert_via_sws(frame, ffi::AV_PIX_FMT_YUV444P),
        }
    }

    fn convert_via_sws(&mut self, frame: &RawFrame, src_fmt: ffi::AVPixelFormat) -> Result<()> {
        if self.sws.is_none()
            || self.sws_src_w != frame.width
            || self.sws_src_h != frame.height
            || self.sws_src_fmt != src_fmt
        {
            let sws_flags = if self.input_pix_fmt == ffi::AV_PIX_FMT_YUV444P {
                ffi::SWS_BICUBIC | ffi::SWS_FULL_CHR_H_INT | ffi::SWS_FULL_CHR_H_INP | ffi::SWS_ACCURATE_RND
            } else {
                ffi::SWS_FAST_BILINEAR
            };
            let sws = SwsContext::get_context(
                frame.width as i32,
                frame.height as i32,
                src_fmt,
                self.width as i32,
                self.height as i32,
                self.input_pix_fmt,
                sws_flags as _,
                None,
                None,
                None,
            )
            .ok_or_else(|| anyhow!("failed to create SwsContext for encoder"))?;
            self.sws = Some(sws);
            self.sws_src_w = frame.width;
            self.sws_src_h = frame.height;
            self.sws_src_fmt = src_fmt;
        }

        let sws = self.sws.as_mut().unwrap();
        match src_fmt {
            ffi::AV_PIX_FMT_BGRA => {
                let needed = (frame.stride as usize)
                    .checked_mul(frame.height as usize)
                    .ok_or_else(|| anyhow!("stride overflow"))?;
                if frame.data.len() < needed {
                    bail!(
                        "BGRA frame too small: got {} bytes, expected at least {}",
                        frame.data.len(),
                        needed
                    );
                }
                let src_slices = [frame.data.as_ptr(), std::ptr::null(), std::ptr::null(), std::ptr::null()];
                let src_strides = [frame.stride as i32, 0, 0, 0];
                // SAFETY: `src_slices` points to a valid BGRA buffer of `frame.height` rows
                // with `frame.stride` bytes per row, and `self.input_frame` is allocated and writable.
                unsafe {
                    sws.scale(
                        src_slices.as_ptr(),
                        src_strides.as_ptr(),
                        0,
                        frame.height as i32,
                        self.input_frame.data.as_ptr(),
                        self.input_frame.linesize.as_ptr(),
                    )?;
                }
                Ok(())
            }
            ffi::AV_PIX_FMT_YUV420P => {
                let y_size = (frame.width * frame.height) as usize;
                let uv_w = (frame.width / 2) as usize;
                let uv_h = (frame.height / 2) as usize;
                let uv_size = uv_w * uv_h;
                if frame.data.len() < y_size + 2 * uv_size {
                    bail!("I420 frame buffer truncated");
                }
                let y_ptr = frame.data.as_ptr();
                let u_ptr = unsafe { y_ptr.add(y_size) };
                let v_ptr = unsafe { u_ptr.add(uv_size) };
                let src_slices = [y_ptr, u_ptr, v_ptr, std::ptr::null()];
                let src_strides = [frame.width as i32, uv_w as i32, uv_w as i32, 0];
                unsafe {
                    sws.scale(
                        src_slices.as_ptr(),
                        src_strides.as_ptr(),
                        0,
                        frame.height as i32,
                        self.input_frame.data.as_ptr(),
                        self.input_frame.linesize.as_ptr(),
                    )?;
                }
                Ok(())
            }
            _ => bail!("unsupported SwsContext input pixel format {src_fmt}"),
        }
    }
}

impl VideoEncoder for FfmpegH264Encoder {
    fn name(&self) -> &'static str {
        self.backend_name
    }

    fn encode(&mut self, frame: &RawFrame, force_keyframe: bool) -> Result<EncodedPacket> {
        self.prepare_input_frame(frame)?;
        // Monotonic encoder PTS independent of `frame.seq` so re-encoding a cached
        // frame on static-desktop reconnects never produces duplicate FFmpeg PTS.
        self.input_frame.set_pts(self.next_pts);
        self.next_pts += 1;
        if force_keyframe || frame.seq == 0 {
            self.input_frame
                .set_pict_type(ffi::AV_PICTURE_TYPE_I);
        } else {
            self.input_frame
                .set_pict_type(ffi::AV_PICTURE_TYPE_NONE);
        }

        self.codec_ctx
            .send_frame(Some(&self.input_frame))
            .context("send frame to H.264 encoder")?;

        let mut out = BytesMut::new();
        let mut is_keyframe = false;

        loop {
            match self.codec_ctx.receive_packet() {
                Ok(pkt) => {
                    if (pkt.flags & ffi::AV_PKT_FLAG_KEY as i32) != 0 {
                        is_keyframe = true;
                    }
                    if !pkt.data.is_null() && pkt.size > 0 {
                        // SAFETY: FFmpeg guarantees `pkt.data` is valid for `pkt.size` bytes.
                        let slice =
                            unsafe { slice::from_raw_parts(pkt.data, pkt.size as usize) };
                        out.extend_from_slice(slice);
                    }
                }
                Err(RsmpegError::EncoderDrainError) => break,
                Err(err) => return Err(err).context("receive packet from H.264 encoder"),
            }
        }

        if out.is_empty() {
            bail!("encoder {} produced no packet for seq {}", self.backend_name, frame.seq);
        }

        let payload: Bytes = out.freeze();
        let header = VideoFrameHeader {
            seq: frame.seq,
            width: self.width,
            height: self.height,
            codec: VideoCodec::H264,
            chroma: self.chroma,
            is_keyframe,
            timestamps: FrameTimestamps {
                capture_us: frame.capture_us,
                encode_done_us: unix_now_us(),
                ..Default::default()
            },
            payload_len: u32::try_from(payload.len())?,
        };

        Ok(EncodedPacket { header, payload })
    }
}

const PERIODIC_GOP_SECS: u32 = 10;

fn periodic_gop_frames(fps: u32) -> i32 {
    fps.max(1)
        .saturating_mul(PERIODIC_GOP_SECS)
        .min(i32::MAX as u32) as i32
}

fn try_open_encoder(
    name: &str,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    chroma: ChromaFormat,
) -> Result<AVCodecContext> {
    let cname = CString::new(name)?;
    let codec = AVCodec::find_encoder_by_name(&cname)
        .ok_or_else(|| anyhow!("FFmpeg encoder '{name}' not found"))?;
    let mut ctx = AVCodecContext::new(&codec);
    ctx.set_width(width as i32);
    ctx.set_height(height as i32);
    ctx.set_pix_fmt(if name == "h264_nvenc" {
        ffi::AV_PIX_FMT_BGRA
    } else {
        match chroma {
            ChromaFormat::Yuv420 => ffi::AV_PIX_FMT_YUV420P,
            ChromaFormat::Yuv444 => ffi::AV_PIX_FMT_YUV444P,
        }
    });
    ctx.set_time_base(AVRational {
        num: 1,
        den: fps as i32,
    });
    ctx.set_framerate(AVRational {
        num: fps as i32,
        den: 1,
    });
    ctx.set_gop_size(periodic_gop_frames(fps));
    ctx.set_max_b_frames(0);
    ctx.set_bit_rate(i64::from(bitrate_kbps) * 1000);
    // SAFETY: configure capped VBR rate control (`maxrate = 2x target`, `bufsize = 1s`)
    // so crisp text/IDR frames are never starved by strict single-frame CBR caps.
    unsafe {
        ctx.deref_mut().rc_max_rate = i64::from(bitrate_kbps) * 2000;
        ctx.deref_mut().rc_buffer_size = (bitrate_kbps as i32) * 1000;
    }

    let opts = if name == "h264_nvenc" {
        let base = AVDictionary::new(c"preset", c"p4", 0)
            .set(c"tune", c"ull", 0)
            .set(c"zerolatency", c"1", 0)
            .set(c"delay", c"0", 0)
            .set(c"rc-lookahead", c"0", 0)
            .set(c"forced-idr", c"1", 0)
            .set(c"rc", c"vbr", 0)
            .set(c"cq", c"18", 0);
        match chroma {
            ChromaFormat::Yuv420 => base.set(c"rgb_mode", c"yuv420", 0),
            ChromaFormat::Yuv444 => base
                .set(c"profile", c"high444p", 0)
                .set(c"rgb_mode", c"yuv444", 0),
        }
    } else {
        let base = AVDictionary::new(c"preset", c"ultrafast", 0)
            .set(c"tune", c"zerolatency", 0)
            .set(c"crf", c"18", 0)
            .set(c"repeat-headers", c"1", 0);
        match chroma {
            ChromaFormat::Yuv420 => base,
            ChromaFormat::Yuv444 => base.set(c"profile", c"high444", 0),
        }
    };

    ctx.open(Some(opts))
        .with_context(|| format!("avcodec_open2 failed for '{name}'"))?;
    Ok(ctx)
}

fn copy_bgra_into_avframe(frame: &RawFrame, dst: &mut AVFrame) -> Result<()> {
    let row_bytes = (frame.width as usize) * 4;
    let src_stride = frame.stride as usize;
    let rows = frame.height as usize;
    let needed = src_stride
        .checked_mul(rows)
        .ok_or_else(|| anyhow!("BGRA stride overflow"))?;
    if frame.data.len() < needed {
        bail!(
            "BGRA frame too small: got {} bytes, expected at least {}",
            frame.data.len(),
            needed
        );
    }

    let dst_ptr = dst.data[0];
    let dst_stride = dst.linesize[0] as usize;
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

fn copy_i420_into_avframe(frame: &RawFrame, dst: &mut AVFrame) -> Result<()> {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let uv_w = w / 2;
    let uv_h = h / 2;
    let expected = w * h + 2 * uv_w * uv_h;
    if frame.data.len() < expected {
        bail!("I420 frame smaller than expected");
    }

    let src_y = &frame.data[..w * h];
    let src_u = &frame.data[w * h..w * h + uv_w * uv_h];
    let src_v = &frame.data[w * h + uv_w * uv_h..expected];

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

/// Low-latency FFmpeg H.264 software decoder (`thread_count = 1`, `AV_CODEC_FLAG_LOW_DELAY`).
pub struct FfmpegH264Decoder {
    codec_ctx: AVCodecContext,
    sws: Option<SwsContext>,
    sws_w: i32,
    sws_h: i32,
    sws_fmt: ffi::AVPixelFormat,
    i420_frame: AVFrame,
}

// SAFETY: `FfmpegH264Decoder` exclusively owns its FFmpeg contexts and is only
// accessed via `&mut self`.
unsafe impl Send for FfmpegH264Decoder {}

impl FfmpegH264Decoder {
    pub fn new() -> Result<Self> {
        let codec = AVCodec::find_decoder(ffi::AV_CODEC_ID_H264)
            .ok_or_else(|| anyhow!("FFmpeg H.264 decoder not found"))?;
        let mut ctx = AVCodecContext::new(&codec);
        ctx.set_flags(ctx.flags | ffi::AV_CODEC_FLAG_LOW_DELAY as i32);
        // SAFETY: setting `thread_count = 1` before `open()` avoids multi-frame
        // reorder/threading buffering latency.
        unsafe {
            ctx.deref_mut().thread_count = 1;
        }
        ctx.open(None).context("open H.264 decoder")?;

        Ok(Self {
            codec_ctx: ctx,
            sws: None,
            sws_w: 0,
            sws_h: 0,
            sws_fmt: ffi::AV_PIX_FMT_NONE,
            i420_frame: AVFrame::new(),
        })
    }

    /// Decodes `packet` into a tightly packed `PixelFormat::I420` `RawFrame` and
    /// returns updated `FrameTimestamps` with `decode_done_us` populated.
    pub fn decode_with_timestamps(
        &mut self,
        packet: &EncodedPacket,
    ) -> Result<(RawFrame, FrameTimestamps)> {
        if packet.payload.is_empty() {
            bail!("cannot decode empty H.264 packet");
        }

        let mut av_pkt = AVPacket::new();
        let len_i32 = i32::try_from(packet.payload.len()).context("packet too large")?;
        // SAFETY: `av_new_packet` allocates a refcounted buffer of `len_i32` bytes
        // with FFmpeg's required padding.
        let alloc_rc = unsafe { ffi::av_new_packet(av_pkt.as_mut_ptr(), len_i32) };
        if alloc_rc < 0 {
            bail!("av_new_packet failed with error {alloc_rc}");
        }
        // SAFETY: `av_pkt.data` is valid for `packet.payload.len()` bytes after `av_new_packet`.
        unsafe {
            slice::from_raw_parts_mut(av_pkt.data, packet.payload.len())
                .copy_from_slice(&packet.payload);
        }
        av_pkt.set_pts(packet.header.seq as i64);
        av_pkt.set_dts(packet.header.seq as i64);

        self.codec_ctx
            .send_packet(Some(&av_pkt))
            .context("send packet to H.264 decoder")?;

        let av_frame = self
            .codec_ctx
            .receive_frame()
            .context("receive decoded frame from H.264 decoder")?;

        let width = u32::try_from(av_frame.width).context("invalid decoded width")?;
        let height = u32::try_from(av_frame.height).context("invalid decoded height")?;
        let (format, stride, data) = if av_frame.format == ffi::AV_PIX_FMT_YUV444P
            || av_frame.format == ffi::AV_PIX_FMT_YUVJ444P
        {
            let bgra = self.extract_tight_bgra(&av_frame, width, height)?;
            (PixelFormat::Bgra, width * 4, bgra)
        } else {
            let i420 = self.extract_tight_i420(&av_frame, width, height)?;
            (PixelFormat::I420, width, i420)
        };

        let mut timestamps = packet.header.timestamps;
        timestamps.decode_done_us = unix_now_us();

        let raw = RawFrame {
            seq: packet.header.seq,
            width,
            height,
            stride,
            format,
            data,
            dirty_rects: Vec::new(),
            capture_us: timestamps.capture_us,
        };

        Ok((raw, timestamps))
    }

    fn extract_tight_bgra(&mut self, src: &AVFrame, width: u32, height: u32) -> Result<Vec<u8>> {
        let w = width as usize;
        let h = height as usize;
        if src.data[0].is_null() || src.data[1].is_null() || src.data[2].is_null() {
            bail!("decoded YUV444P AVFrame has null plane pointer");
        }
        let y_stride = usize::try_from(src.linesize[0]).context("negative Y linesize")?;
        let u_stride = usize::try_from(src.linesize[1]).context("negative U linesize")?;
        let v_stride = usize::try_from(src.linesize[2]).context("negative V linesize")?;
        if y_stride < w || u_stride < w || v_stride < w {
            bail!("YUV444P plane linesize smaller than frame width {w}");
        }

        // SAFETY: `src.data[0..3]` are valid for `h` rows of `*_stride` bytes each.
        let (y_plane, u_plane, v_plane) = unsafe {
            (
                slice::from_raw_parts(src.data[0], y_stride * h),
                slice::from_raw_parts(src.data[1], u_stride * h),
                slice::from_raw_parts(src.data[2], v_stride * h),
            )
        };
        let is_full_range = src.format == ffi::AV_PIX_FMT_YUVJ444P
            || src.color_range == ffi::AVCOL_RANGE_JPEG;

        let mut out = vec![0u8; w * h * 4];
        yuv444p_to_bgra_bt601(
            y_plane,
            y_stride,
            u_plane,
            u_stride,
            v_plane,
            v_stride,
            w,
            h,
            is_full_range,
            &mut out,
        );
        Ok(out)
    }

    fn extract_tight_i420(&mut self, src: &AVFrame, width: u32, height: u32) -> Result<Vec<u8>> {
        let w = width as usize;
        let h = height as usize;
        let uv_w = w / 2;
        let uv_h = h / 2;
        let total = w * h + 2 * uv_w * uv_h;
        let mut out = vec![0u8; total];

        if src.format == ffi::AV_PIX_FMT_YUV420P {
            let (y_slice, rest) = out.split_at_mut(w * h);
            let (u_slice, v_slice) = rest.split_at_mut(uv_w * uv_h);
            unsafe {
                copy_plane_from_avframe(src.data[0], src.linesize[0] as usize, w, h, y_slice);
                copy_plane_from_avframe(src.data[1], src.linesize[1] as usize, uv_w, uv_h, u_slice);
                copy_plane_from_avframe(src.data[2], src.linesize[2] as usize, uv_w, uv_h, v_slice);
            }
            return Ok(out);
        }

        // Convert non-YUV420P decoder output (e.g., NV12) to YUV420P.
        if self.sws.is_none()
            || self.sws_w != src.width
            || self.sws_h != src.height
            || self.sws_fmt != src.format
        {
            self.sws = Some(
                SwsContext::get_context(
                    src.width,
                    src.height,
                    src.format,
                    src.width,
                    src.height,
                    ffi::AV_PIX_FMT_YUV420P,
                    ffi::SWS_FAST_BILINEAR as _,
                    None,
                    None,
                    None,
                )
                .ok_or_else(|| anyhow!("failed to create decoder SwsContext"))?,
            );
            self.sws_w = src.width;
            self.sws_h = src.height;
            self.sws_fmt = src.format;

            let mut converted = AVFrame::new();
            converted.set_width(src.width);
            converted.set_height(src.height);
            converted.set_format(ffi::AV_PIX_FMT_YUV420P);
            converted.get_buffer(32)?;
            self.i420_frame = converted;
        }

        self.i420_frame.make_writable()?;
        self.sws
            .as_mut()
            .unwrap()
            .scale_frame(src, 0, src.height, &mut self.i420_frame)?;

        let (y_slice, rest) = out.split_at_mut(w * h);
        let (u_slice, v_slice) = rest.split_at_mut(uv_w * uv_h);
        unsafe {
            copy_plane_from_avframe(
                self.i420_frame.data[0],
                self.i420_frame.linesize[0] as usize,
                w,
                h,
                y_slice,
            );
            copy_plane_from_avframe(
                self.i420_frame.data[1],
                self.i420_frame.linesize[1] as usize,
                uv_w,
                uv_h,
                u_slice,
            );
            copy_plane_from_avframe(
                self.i420_frame.data[2],
                self.i420_frame.linesize[2] as usize,
                uv_w,
                uv_h,
                v_slice,
            );
        }
        Ok(out)
    }
}

impl VideoDecoder for FfmpegH264Decoder {
    fn name(&self) -> &'static str {
        "ffmpeg-h264"
    }

    fn decode(&mut self, packet: &EncodedPacket) -> Result<RawFrame> {
        let (frame, _) = self.decode_with_timestamps(packet)?;
        Ok(frame)
    }
}

unsafe fn copy_plane_from_avframe(
    src_ptr: *const u8,
    src_stride: usize,
    row_bytes: usize,
    rows: usize,
    dst: &mut [u8],
) {
    for y in 0..rows {
        let src_row = unsafe { slice::from_raw_parts(src_ptr.add(y * src_stride), row_bytes) };
        dst[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src_row);
    }
}

#[allow(clippy::too_many_arguments)]
fn yuv444p_to_bgra_bt601(
    y_plane: &[u8],
    y_stride: usize,
    u_plane: &[u8],
    u_stride: usize,
    v_plane: &[u8],
    v_stride: usize,
    width: usize,
    height: usize,
    is_full_range: bool,
    out_bgra: &mut [u8],
) {
    let dst_stride = width * 4;
    for row in 0..height {
        let y_row = &y_plane[row * y_stride..row * y_stride + width];
        let u_row = &u_plane[row * u_stride..row * u_stride + width];
        let v_row = &v_plane[row * v_stride..row * v_stride + width];
        let dst_row = &mut out_bgra[row * dst_stride..row * dst_stride + dst_stride];

        if is_full_range {
            for x in 0..width {
                let y_s = (y_row[x] as i32) * 65536;
                let d = u_row[x] as i32 - 128;
                let e = v_row[x] as i32 - 128;
                let r = ((y_s + 91881 * e + 32768) >> 16).clamp(0, 255) as u8;
                let g = ((y_s - 22554 * d - 46802 * e + 32768) >> 16).clamp(0, 255) as u8;
                let b = ((y_s + 116130 * d + 32768) >> 16).clamp(0, 255) as u8;
                let p = x * 4;
                dst_row[p] = b;
                dst_row[p + 1] = g;
                dst_row[p + 2] = r;
                dst_row[p + 3] = 255;
            }
        } else {
            for x in 0..width {
                let y_s = (y_row[x] as i32 - 16).max(0) * 76309;
                let d = u_row[x] as i32 - 128;
                let e = v_row[x] as i32 - 128;
                let r = ((y_s + 104597 * e + 32768) >> 16).clamp(0, 255) as u8;
                let g = ((y_s - 25675 * d - 53279 * e + 32768) >> 16).clamp(0, 255) as u8;
                let b = ((y_s + 132201 * d + 32768) >> 16).clamp(0, 255) as u8;
                let p = x * 4;
                dst_row[p] = b;
                dst_row[p + 1] = g;
                dst_row[p + 2] = r;
                dst_row[p + 3] = 255;
            }
        }
    }
}

/// Converts a decoded `RawFrame` (`Bgra` or `I420`) into a tightly packed
/// `PixelFormat::Bgra` buffer (`width * height * 4` bytes).
pub fn raw_frame_to_bgra(frame: &RawFrame) -> Result<Vec<u8>> {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let row_bytes = w * 4;
    match frame.format {
        PixelFormat::Bgra => {
            let src_stride = frame.stride as usize;
            let needed = src_stride
                .checked_mul(h)
                .ok_or_else(|| anyhow!("BGRA stride overflow"))?;
            if frame.data.len() < needed {
                bail!("BGRA buffer truncated");
            }
            if src_stride == row_bytes {
                Ok(frame.data[..h * row_bytes].to_vec())
            } else {
                let mut out = Vec::with_capacity(h * row_bytes);
                for y in 0..h {
                    let start = y * src_stride;
                    out.extend_from_slice(&frame.data[start..start + row_bytes]);
                }
                Ok(out)
            }
        }
        PixelFormat::I420 => {
            let uv_w = w / 2;
            let uv_h = h / 2;
            let y_len = w * h;
            let uv_len = uv_w * uv_h;
            if frame.data.len() < y_len + 2 * uv_len {
                bail!("I420 buffer truncated");
            }
            let sws = SwsContext::get_context(
                frame.width as i32,
                frame.height as i32,
                ffi::AV_PIX_FMT_YUV420P,
                frame.width as i32,
                frame.height as i32,
                ffi::AV_PIX_FMT_BGRA,
                ffi::SWS_FAST_BILINEAR as _,
                None,
                None,
                None,
            )
            .ok_or_else(|| anyhow!("failed to create I420->BGRA SwsContext"))?;
            let mut sws = sws;
            let y_ptr = frame.data.as_ptr();
            let u_ptr = unsafe { y_ptr.add(y_len) };
            let v_ptr = unsafe { u_ptr.add(uv_len) };
            let src_slices = [y_ptr, u_ptr, v_ptr, std::ptr::null()];
            let src_strides = [w as i32, uv_w as i32, uv_w as i32, 0];

            let mut out = vec![0u8; h * row_bytes];
            let dst_slices = [
                out.as_mut_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ];
            let dst_strides = [row_bytes as i32, 0, 0, 0];
            // SAFETY: `src_slices` and `dst_slices` point to valid buffers sized for `w x h`.
            unsafe {
                sws.scale(
                    src_slices.as_ptr(),
                    src_strides.as_ptr(),
                    0,
                    frame.height as i32,
                    dst_slices.as_ptr(),
                    dst_strides.as_ptr(),
                )?;
            }
            Ok(out)
        }
        other => bail!("raw_frame_to_bgra does not support pixel format {other:?}"),
    }
}

/// Lists available H.264 encoder names compiled into the linked FFmpeg library.
pub fn available_h264_encoders() -> Vec<String> {
    let candidates = ["h264_nvenc", "h264_vaapi", "h264_qsv", "libx264"];
    candidates
        .iter()
        .filter_map(|&name| {
            let cname = CString::new(name).ok()?;
            AVCodec::find_encoder_by_name(&cname as &CStr).map(|_| name.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_core::{ScreenCapturer, SyntheticCapturer};

    #[test]
    fn x264_encode_decode_30_frames() {
        let mut cap = SyntheticCapturer::new(640, 360);
        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            width: 640,
            height: 360,
            fps: 60,
            bitrate_kbps: 4000,
            preference: EncoderPreference::X264,
            chroma: ChromaFormat::Yuv420,
        })
        .expect("init libx264 encoder");
        let mut dec = FfmpegH264Decoder::new().expect("init H.264 decoder");

        let mut enc_us_sum = 0u64;
        let mut dec_us_sum = 0u64;

        for i in 0..30 {
            let raw = cap.next_frame().unwrap().unwrap();
            let pkt = enc.encode(&raw, false).expect("encode frame");
            if i == 0 {
                assert!(pkt.header.is_keyframe, "first frame must be a keyframe");
            }
            enc_us_sum += pkt
                .header
                .timestamps
                .encode_done_us
                .saturating_sub(pkt.header.timestamps.capture_us);

            let (decoded, ts) = dec.decode_with_timestamps(&pkt).expect("decode frame");
            dec_us_sum += ts.decode_done_us.saturating_sub(pkt.header.timestamps.encode_done_us);

            assert_eq!(decoded.width, 640);
            assert_eq!(decoded.height, 360);
            assert_eq!(decoded.format, PixelFormat::I420);
            assert_eq!(decoded.data.len(), 640 * 360 * 3 / 2);
            assert_eq!(decoded.seq, raw.seq);
        }

        println!(
            "x264 640x360 avg encode={:.2}ms, decode={:.2}ms",
            (enc_us_sum as f64) / 30_000.0,
            (dec_us_sum as f64) / 30_000.0
        );
    }

    #[test]
    fn auto_encoder_smoke_test() {
        let mut cap = SyntheticCapturer::new(640, 360);
        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            width: 640,
            height: 360,
            fps: 60,
            bitrate_kbps: 4000,
            preference: EncoderPreference::Auto,
            chroma: ChromaFormat::Yuv420,
        })
        .expect("init auto encoder");
        let mut dec = FfmpegH264Decoder::new().expect("init H.264 decoder");

        println!("auto selected encoder: {}", enc.name());
        for _ in 0..15 {
            let raw = cap.next_frame().unwrap().unwrap();
            let pkt = enc.encode(&raw, false).expect("encode auto frame");
            let decoded = dec.decode(&pkt).expect("decode auto frame");
            assert_eq!(decoded.width, 640);
            assert_eq!(decoded.height, 360);
        }
    }

    #[test]
    fn nvenc_and_x264_yuv444_roundtrip() {
        for pref in [EncoderPreference::Auto, EncoderPreference::X264] {
            let mut cap = SyntheticCapturer::new(640, 360);
            let mut enc = FfmpegH264Encoder::new(EncoderConfig {
                width: 640,
                height: 360,
                fps: 60,
                bitrate_kbps: 8000,
                preference: pref,
                chroma: ChromaFormat::Yuv444,
            })
            .expect("init yuv444 encoder");
            let mut dec = FfmpegH264Decoder::new().expect("init decoder");

            for _ in 0..10 {
                let raw = cap.next_frame().unwrap().unwrap();
                let pkt = enc.encode(&raw, false).expect("encode yuv444");
                assert_eq!(pkt.header.chroma, ChromaFormat::Yuv444);
                let decoded = dec.decode(&pkt).expect("decode yuv444");
                assert_eq!(decoded.width, 640);
                assert_eq!(decoded.height, 360);
                assert_eq!(decoded.format, PixelFormat::Bgra);
                assert_eq!(decoded.stride, 640 * 4);
                assert_eq!(decoded.data.len(), 640 * 360 * 4);
            }
        }
    }

    #[test]
    fn yuv444p_to_bgra_bt601_preserves_primary_colors() {
        // Limited-range BT.601 YUV values for: White, Black, Red, Green, Blue
        let y = [235u8, 16, 81, 145, 41];
        let u = [128u8, 128, 90, 54, 240];
        let v = [128u8, 128, 240, 34, 110];
        let mut bgra = vec![0u8; 5 * 4];
        yuv444p_to_bgra_bt601(&y, 5, &u, 5, &v, 5, 5, 1, false, &mut bgra);

        // White: (255, 255, 255)
        assert_eq!(&bgra[0..4], &[255, 255, 255, 255]);
        // Black: (0, 0, 0)
        assert_eq!(&bgra[4..8], &[0, 0, 0, 255]);
        // Red: R >= 250, G <= 5, B <= 5
        assert!(bgra[10] >= 250 && bgra[9] <= 5 && bgra[8] <= 5);
        // Green: G >= 250, R <= 5, B <= 5
        assert!(bgra[13] >= 250 && bgra[14] <= 5 && bgra[12] <= 5);
        // Blue: B >= 250, R <= 5, G <= 5
        assert!(bgra[16] >= 250 && bgra[18] <= 5 && bgra[17] <= 5);
    }

    #[test]
    fn periodic_gop_avoids_one_second_idr_churn() {
        assert_eq!(periodic_gop_frames(60), 600);
        let mut cap = SyntheticCapturer::new(640, 360);
        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            width: 640,
            height: 360,
            fps: 60,
            bitrate_kbps: 4000,
            preference: EncoderPreference::X264,
            chroma: ChromaFormat::Yuv420,
        })
        .expect("init libx264 encoder");

        let mut keyframes = 0usize;
        for _ in 0..120 {
            let raw = cap.next_frame().unwrap().unwrap();
            let pkt = enc.encode(&raw, false).expect("encode synthetic frame");
            if pkt.header.is_keyframe {
                keyframes += 1;
            }
        }
        assert_eq!(keyframes, 1, "expected only initial IDR across 120 frames");
    }
}
