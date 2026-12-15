use std::ffi::{CStr, CString};
use std::slice;
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use localdesk_core::{EncodedPacket, RawFrame, VideoDecoder, VideoEncoder};
use localdesk_proto::{ChromaFormat, FrameTimestamps, PixelFormat, VideoCodec, VideoFrameHeader};
use rsmpeg::avcodec::{AVCodec, AVCodecContext, AVPacket};
use rsmpeg::avutil::{AVDictionary, AVFrame, AVRational};
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use rsmpeg::swscale::SwsContext;
use rsmpeg::UnsafeDerefMut;

use crate::{raw_frame_to_bgra, EncoderConfig, EncoderPreference, FfmpegH264Decoder, FfmpegH264Encoder};

/// Output of a single benchmarked `encode_frame` call.
#[derive(Debug, Clone)]
pub struct EncodedBenchFrame {
    pub payload: Vec<u8>,
    pub encode_us: f64,
    pub gpu_only_encode_us: Option<f64>,
    pub is_keyframe: bool,
}

/// Output of a single benchmarked `decode_frame` call.
#[derive(Debug, Clone)]
pub struct DecodedBenchStats {
    pub decode_us: f64,
    pub gpu_only_decode_us: Option<f64>,
    pub backend: String,
    pub decoded_pix_fmt: String,
}

/// Unified interface implemented by every contender in `localdesk bench-lossless`.
pub trait LosslessBenchCodec: Send {
    fn name(&self) -> &'static str;
    fn fidelity_class(&self) -> &'static str;
    fn codec_kind(&self) -> VideoCodec;
    fn encode_frame(&mut self, bgra: &[u8], frame_idx: usize) -> Result<EncodedBenchFrame>;
    fn decode_frame(&mut self, payload: &[u8], out_bgra: &mut [u8]) -> Result<DecodedBenchStats>;
}

/// Existing LocalDesk v1.7.0 baseline: `hevc_nvenc` `4:4:4` capped VBR `CQ18`.
pub struct HevcNvencCq18Bench {
    width: u32,
    height: u32,
    encoder: FfmpegH264Encoder,
    decoder: FfmpegH264Decoder,
    scratch_buf: Vec<u8>,
}

impl HevcNvencCq18Bench {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_kbps: u32) -> Result<Self> {
        let encoder = FfmpegH264Encoder::new(EncoderConfig {
            width,
            height,
            fps,
            bitrate_kbps,
            preference: EncoderPreference::HevcNvenc,
            chroma: ChromaFormat::Yuv444,
        })?;
        let decoder = FfmpegH264Decoder::new_for_codec(VideoCodec::Hevc)?;
        Ok(Self {
            width,
            height,
            encoder,
            decoder,
            scratch_buf: vec![0u8; (width as usize) * (height as usize) * 4],
        })
    }
}

impl LosslessBenchCodec for HevcNvencCq18Bench {
    fn name(&self) -> &'static str {
        "hevc_nvenc_444_cq18"
    }

    fn fidelity_class(&self) -> &'static str {
        "lossy_444"
    }

    fn codec_kind(&self) -> VideoCodec {
        VideoCodec::Hevc
    }

    fn encode_frame(&mut self, bgra: &[u8], frame_idx: usize) -> Result<EncodedBenchFrame> {
        self.scratch_buf.copy_from_slice(bgra);
        // `RawFrame` takes an owned Vec, while `FfmpegH264Encoder::encode` ->
        // `prepare_input_frame` already copies BGRA into the encoder's `AVFrame`
        // inside `t0`; starting `t0` here avoids timing a double CPU copy.
        let t0 = Instant::now();
        let data = std::mem::take(&mut self.scratch_buf);
        let raw = RawFrame {
            seq: frame_idx as u64,
            width: self.width,
            height: self.height,
            stride: self.width * 4,
            format: PixelFormat::Bgra,
            data,
            dirty_rects: Vec::new(),
            capture_us: 0,
        };
        let pkt_res = self.encoder.encode(&raw, frame_idx == 0);
        let encode_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        self.scratch_buf = raw.data;
        let pkt = pkt_res?;
        Ok(EncodedBenchFrame {
            payload: pkt.payload.to_vec(),
            encode_us,
            gpu_only_encode_us: None,
            is_keyframe: pkt.header.is_keyframe,
        })
    }

    fn decode_frame(&mut self, payload: &[u8], out_bgra: &mut [u8]) -> Result<DecodedBenchStats> {
        let pkt = EncodedPacket {
            header: VideoFrameHeader {
                seq: 0,
                width: self.width,
                height: self.height,
                codec: VideoCodec::Hevc,
                chroma: ChromaFormat::Yuv444,
                is_keyframe: false,
                timestamps: FrameTimestamps::default(),
                payload_len: u32::try_from(payload.len())?,
            },
            payload: Bytes::copy_from_slice(payload),
        };
        let t0 = Instant::now();
        let (raw, _) = self.decoder.decode_with_timestamps(&pkt)?;
        let pix_fmt = match raw.format {
            PixelFormat::Bgra => {
                out_bgra.copy_from_slice(&raw.data);
                self.decoder.recycle_buffer(raw.data);
                "yuv444p->bgra"
            }
            PixelFormat::I420 => {
                let bgra = raw_frame_to_bgra(&raw)?;
                out_bgra.copy_from_slice(&bgra);
                self.decoder.recycle_buffer(raw.data);
                "yuv420p"
            }
            PixelFormat::Nv12 => {
                let bgra = raw_frame_to_bgra(&raw)?;
                out_bgra.copy_from_slice(&bgra);
                self.decoder.recycle_buffer(raw.data);
                "nv12"
            }
            PixelFormat::I444 => {
                let bgra = raw_frame_to_bgra(&raw)?;
                out_bgra.copy_from_slice(&bgra);
                self.decoder.recycle_buffer(raw.data);
                "yuv444p"
            }
        };
        let decode_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        Ok(DecodedBenchStats {
            decode_us,
            gpu_only_decode_us: None,
            backend: self.decoder.name().to_string(),
            decoded_pix_fmt: pix_fmt.to_string(),
        })
    }
}

/// Hardware NVENC `4:4:4` mathematical lossless in YUV444 domain (`hevc_nvenc` or `h264_nvenc`).
pub struct Nvenc444LosslessBench {
    bench_name: &'static str,
    codec_kind: VideoCodec,
    width: u32,
    height: u32,
    enc_ctx: AVCodecContext,
    input_frame: AVFrame,
    next_pts: i64,
    decoder: FfmpegH264Decoder,
}

unsafe impl Send for Nvenc444LosslessBench {}

impl Nvenc444LosslessBench {
    pub fn new_hevc(width: u32, height: u32, fps: u32) -> Result<Self> {
        Self::new_inner("hevc_nvenc_444_lossless", "hevc_nvenc", VideoCodec::Hevc, width, height, fps)
    }

    pub fn new_h264(width: u32, height: u32, fps: u32) -> Result<Self> {
        Self::new_inner("h264_nvenc_444_lossless", "h264_nvenc", VideoCodec::H264, width, height, fps)
    }

    fn new_inner(
        bench_name: &'static str,
        encoder_name: &str,
        codec_kind: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self> {
        if width < 144 || height < 144 {
            bail!("{encoder_name} requires dimensions >= 144x144 (got {width}x{height})");
        }
        let cname = CString::new(encoder_name)?;
        let codec = AVCodec::find_encoder_by_name(&cname)
            .ok_or_else(|| anyhow!("FFmpeg encoder '{encoder_name}' not found"))?;
        let mut ctx = AVCodecContext::new(&codec);
        ctx.set_width(width as i32);
        ctx.set_height(height as i32);
        ctx.set_pix_fmt(ffi::AV_PIX_FMT_BGRA);
        ctx.set_time_base(AVRational {
            num: 1,
            den: fps.max(1) as i32,
        });
        ctx.set_framerate(AVRational {
            num: fps.max(1) as i32,
            den: 1,
        });
        ctx.set_gop_size((fps.max(1) * 10) as i32);
        ctx.set_max_b_frames(0);

        let profile = if codec_kind == VideoCodec::Hevc {
            c"rext"
        } else {
            c"high444p"
        };
        let opts = AVDictionary::new(c"preset", c"p1", 0)
            .set(c"tune", c"lossless", 0)
            .set(c"zerolatency", c"1", 0)
            .set(c"delay", c"0", 0)
            .set(c"rc-lookahead", c"0", 0)
            .set(c"forced-idr", c"1", 0)
            .set(c"profile", profile, 0)
            .set(c"rgb_mode", c"yuv444", 0);

        ctx.open(Some(opts))
            .with_context(|| format!("avcodec_open2 failed for '{encoder_name}' lossless"))?;

        let mut input_frame = AVFrame::new();
        input_frame.set_width(width as i32);
        input_frame.set_height(height as i32);
        input_frame.set_format(ffi::AV_PIX_FMT_BGRA);
        input_frame
            .get_buffer(32)
            .context("allocate BGRA AVFrame for NVENC lossless")?;

        let decoder = FfmpegH264Decoder::new_for_codec(codec_kind)?;

        Ok(Self {
            bench_name,
            codec_kind,
            width,
            height,
            enc_ctx: ctx,
            input_frame,
            next_pts: 0,
            decoder,
        })
    }
}

impl LosslessBenchCodec for Nvenc444LosslessBench {
    fn name(&self) -> &'static str {
        self.bench_name
    }

    fn fidelity_class(&self) -> &'static str {
        "yuv444_lossless"
    }

    fn codec_kind(&self) -> VideoCodec {
        self.codec_kind
    }

    fn encode_frame(&mut self, bgra: &[u8], frame_idx: usize) -> Result<EncodedBenchFrame> {
        let t0 = Instant::now();
        copy_tight_bgra_to_avframe(bgra, self.width, self.height, &mut self.input_frame)?;
        self.input_frame.set_pts(self.next_pts);
        self.next_pts += 1;
        if frame_idx == 0 {
            self.input_frame.set_pict_type(ffi::AV_PICTURE_TYPE_I);
        } else {
            self.input_frame.set_pict_type(ffi::AV_PICTURE_TYPE_NONE);
        }

        self.enc_ctx
            .send_frame(Some(&self.input_frame))
            .context("send frame to NVENC lossless")?;
        let (payload, is_keyframe) = drain_encoded_packets(&mut self.enc_ctx)?;
        let encode_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        Ok(EncodedBenchFrame {
            payload,
            encode_us,
            gpu_only_encode_us: None,
            is_keyframe,
        })
    }

    fn decode_frame(&mut self, payload: &[u8], out_bgra: &mut [u8]) -> Result<DecodedBenchStats> {
        let pkt = EncodedPacket {
            header: VideoFrameHeader {
                seq: 0,
                width: self.width,
                height: self.height,
                codec: self.codec_kind,
                chroma: ChromaFormat::Yuv444,
                is_keyframe: false,
                timestamps: FrameTimestamps::default(),
                payload_len: u32::try_from(payload.len())?,
            },
            payload: Bytes::copy_from_slice(payload),
        };
        let t0 = Instant::now();
        let (raw, _) = self.decoder.decode_with_timestamps(&pkt)?;
        if raw.format != PixelFormat::Bgra {
            let fmt = raw.format;
            self.decoder.recycle_buffer(raw.data);
            bail!(
                "{} decoded to unexpected non-4:4:4 format {fmt:?} (silent chroma downgrade!)",
                self.bench_name
            );
        }
        out_bgra.copy_from_slice(&raw.data);
        self.decoder.recycle_buffer(raw.data);
        let decode_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        Ok(DecodedBenchStats {
            decode_us,
            gpu_only_decode_us: None,
            backend: self.decoder.name().to_string(),
            decoded_pix_fmt: "yuv444p->bgra".to_string(),
        })
    }
}

/// Software true RGB bit-exact H.264 lossless (`libx264rgb -preset ultrafast -crf 0`).
pub struct Libx264RgbLosslessBench {
    width: u32,
    height: u32,
    enc_ctx: AVCodecContext,
    dec_ctx: AVCodecContext,
    input_frame: AVFrame,
    next_pts: i64,
    sws: Option<SwsContext>,
    sws_src_fmt: ffi::AVPixelFormat,
}

unsafe impl Send for Libx264RgbLosslessBench {}

impl Libx264RgbLosslessBench {
    pub fn new(width: u32, height: u32, fps: u32) -> Result<Self> {
        let codec = AVCodec::find_encoder_by_name(c"libx264rgb")
            .ok_or_else(|| anyhow!("FFmpeg encoder 'libx264rgb' not found"))?;
        let mut enc_ctx = AVCodecContext::new(&codec);
        enc_ctx.set_width(width as i32);
        enc_ctx.set_height(height as i32);
        enc_ctx.set_pix_fmt(ffi::AV_PIX_FMT_BGR0);
        enc_ctx.set_time_base(AVRational {
            num: 1,
            den: fps.max(1) as i32,
        });
        enc_ctx.set_framerate(AVRational {
            num: fps.max(1) as i32,
            den: 1,
        });
        enc_ctx.set_gop_size((fps.max(1) * 10) as i32);
        enc_ctx.set_max_b_frames(0);

        let opts = AVDictionary::new(c"preset", c"ultrafast", 0)
            .set(c"tune", c"zerolatency", 0)
            .set(c"crf", c"0", 0)
            .set(c"repeat-headers", c"1", 0);
        enc_ctx
            .open(Some(opts))
            .context("avcodec_open2 failed for libx264rgb")?;

        let mut input_frame = AVFrame::new();
        input_frame.set_width(width as i32);
        input_frame.set_height(height as i32);
        input_frame.set_format(ffi::AV_PIX_FMT_BGR0);
        input_frame
            .get_buffer(32)
            .context("allocate BGR0 AVFrame for libx264rgb")?;

        let dec_codec = AVCodec::find_decoder(ffi::AV_CODEC_ID_H264)
            .ok_or_else(|| anyhow!("FFmpeg H264 software decoder not found"))?;
        let mut dec_ctx = AVCodecContext::new(&dec_codec);
        dec_ctx.set_flags(dec_ctx.flags | ffi::AV_CODEC_FLAG_LOW_DELAY as i32);
        // Use auto threads or 4 threads? Match low-delay single-frame decode (thread_count=1)
        // for zero frame-reordering latency, just like LocalDesk's production SW decoder.
        unsafe {
            dec_ctx.deref_mut().thread_count = 1;
        }
        dec_ctx.open(None).context("open H264 SW decoder for libx264rgb")?;

        Ok(Self {
            width,
            height,
            enc_ctx,
            dec_ctx,
            input_frame,
            next_pts: 0,
            sws: None,
            sws_src_fmt: ffi::AV_PIX_FMT_NONE,
        })
    }
}

impl LosslessBenchCodec for Libx264RgbLosslessBench {
    fn name(&self) -> &'static str {
        "libx264rgb_crf0"
    }

    fn fidelity_class(&self) -> &'static str {
        "rgb_bit_exact"
    }

    fn codec_kind(&self) -> VideoCodec {
        VideoCodec::H264
    }

    fn encode_frame(&mut self, bgra: &[u8], frame_idx: usize) -> Result<EncodedBenchFrame> {
        let t0 = Instant::now();
        // `AV_PIX_FMT_BGR0` has exact `[B, G, R, X]` byte layout identical to `BGRA`.
        copy_tight_bgra_to_avframe(bgra, self.width, self.height, &mut self.input_frame)?;
        self.input_frame.set_pts(self.next_pts);
        self.next_pts += 1;
        if frame_idx == 0 {
            self.input_frame.set_pict_type(ffi::AV_PICTURE_TYPE_I);
        } else {
            self.input_frame.set_pict_type(ffi::AV_PICTURE_TYPE_NONE);
        }

        self.enc_ctx
            .send_frame(Some(&self.input_frame))
            .context("send frame to libx264rgb")?;
        let (payload, is_keyframe) = drain_encoded_packets(&mut self.enc_ctx)?;
        let encode_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        Ok(EncodedBenchFrame {
            payload,
            encode_us,
            gpu_only_encode_us: None,
            is_keyframe,
        })
    }

    fn decode_frame(&mut self, payload: &[u8], out_bgra: &mut [u8]) -> Result<DecodedBenchStats> {
        let t0 = Instant::now();
        let frame = decode_packet_single(&mut self.dec_ctx, payload, self.next_pts)?;
        let fmt_name = pix_fmt_name(frame.format);
        let w = self.width as usize;
        let h = self.height as usize;

        if frame.format == ffi::AV_PIX_FMT_GBR24P {
            let g_stride = frame.linesize[0] as usize;
            let b_stride = frame.linesize[1] as usize;
            let r_stride = frame.linesize[2] as usize;
            for y in 0..h {
                // SAFETY: FFmpeg guarantees valid planar G/B/R buffers for `0..h` rows.
                let g_row = unsafe { slice::from_raw_parts(frame.data[0].add(y * g_stride), w) };
                let b_row = unsafe { slice::from_raw_parts(frame.data[1].add(y * b_stride), w) };
                let r_row = unsafe { slice::from_raw_parts(frame.data[2].add(y * r_stride), w) };
                let dst = &mut out_bgra[y * w * 4..(y + 1) * w * 4];
                for x in 0..w {
                    let off = x * 4;
                    dst[off] = b_row[x];
                    dst[off + 1] = g_row[x];
                    dst[off + 2] = r_row[x];
                    dst[off + 3] = 255;
                }
            }
        } else {
            convert_avframe_to_bgra_sws(&mut self.sws, &mut self.sws_src_fmt, &frame, w, h, out_bgra)?;
        }

        let decode_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        Ok(DecodedBenchStats {
            decode_us,
            gpu_only_decode_us: None,
            backend: "libx264rgb-sw".to_string(),
            decoded_pix_fmt: fmt_name,
        })
    }
}

/// FFmpeg built-in intra-only QOI true lossless RGB codec (`qoi`).
pub struct FfmpegQoiBench {
    width: u32,
    height: u32,
    enc_ctx: AVCodecContext,
    dec_ctx: AVCodecContext,
    input_frame: AVFrame,
    next_pts: i64,
    sws: Option<SwsContext>,
    sws_src_fmt: ffi::AVPixelFormat,
}

unsafe impl Send for FfmpegQoiBench {}

impl FfmpegQoiBench {
    pub fn new(width: u32, height: u32, fps: u32) -> Result<Self> {
        let enc_codec = AVCodec::find_encoder_by_name(c"qoi")
            .ok_or_else(|| anyhow!("FFmpeg encoder 'qoi' not found"))?;
        let mut enc_ctx = AVCodecContext::new(&enc_codec);
        enc_ctx.set_width(width as i32);
        enc_ctx.set_height(height as i32);
        enc_ctx.set_pix_fmt(ffi::AV_PIX_FMT_RGBA);
        enc_ctx.set_time_base(AVRational {
            num: 1,
            den: fps.max(1) as i32,
        });
        enc_ctx.set_framerate(AVRational {
            num: fps.max(1) as i32,
            den: 1,
        });
        enc_ctx.open(None).context("avcodec_open2 failed for qoi")?;

        let mut input_frame = AVFrame::new();
        input_frame.set_width(width as i32);
        input_frame.set_height(height as i32);
        input_frame.set_format(ffi::AV_PIX_FMT_RGBA);
        input_frame
            .get_buffer(32)
            .context("allocate RGBA AVFrame for qoi")?;

        let dec_codec = AVCodec::find_decoder_by_name(c"qoi")
            .ok_or_else(|| anyhow!("FFmpeg decoder 'qoi' not found"))?;
        let mut dec_ctx = AVCodecContext::new(&dec_codec);
        unsafe {
            dec_ctx.deref_mut().thread_count = 1;
        }
        dec_ctx.open(None).context("open qoi decoder")?;

        Ok(Self {
            width,
            height,
            enc_ctx,
            dec_ctx,
            input_frame,
            next_pts: 0,
            sws: None,
            sws_src_fmt: ffi::AV_PIX_FMT_NONE,
        })
    }
}

impl LosslessBenchCodec for FfmpegQoiBench {
    fn name(&self) -> &'static str {
        "ffmpeg_qoi"
    }

    fn fidelity_class(&self) -> &'static str {
        "rgb_bit_exact"
    }

    fn codec_kind(&self) -> VideoCodec {
        VideoCodec::H264
    }

    fn encode_frame(&mut self, bgra: &[u8], _frame_idx: usize) -> Result<EncodedBenchFrame> {
        let t0 = Instant::now();
        swizzle_bgra_to_rgba_avframe(bgra, self.width, self.height, &mut self.input_frame)?;
        self.input_frame.set_pts(self.next_pts);
        self.next_pts += 1;

        self.enc_ctx
            .send_frame(Some(&self.input_frame))
            .context("send frame to qoi encoder")?;
        let (payload, is_keyframe) = drain_encoded_packets(&mut self.enc_ctx)?;
        let encode_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        Ok(EncodedBenchFrame {
            payload,
            encode_us,
            gpu_only_encode_us: None,
            is_keyframe,
        })
    }

    fn decode_frame(&mut self, payload: &[u8], out_bgra: &mut [u8]) -> Result<DecodedBenchStats> {
        let t0 = Instant::now();
        let frame = decode_packet_single(&mut self.dec_ctx, payload, self.next_pts)?;
        let fmt_name = pix_fmt_name(frame.format);
        let w = self.width as usize;
        let h = self.height as usize;

        if frame.format == ffi::AV_PIX_FMT_RGBA {
            let src_stride = frame.linesize[0] as usize;
            let row_bytes = w * 4;
            for y in 0..h {
                // SAFETY: FFmpeg guarantees `src_stride >= row_bytes` for `h` rows.
                let src_row =
                    unsafe { slice::from_raw_parts(frame.data[0].add(y * src_stride), row_bytes) };
                let dst_row = &mut out_bgra[y * row_bytes..(y + 1) * row_bytes];
                for (sp, dp) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                    dp[0] = sp[2];
                    dp[1] = sp[1];
                    dp[2] = sp[0];
                    dp[3] = 255;
                }
            }
        } else {
            convert_avframe_to_bgra_sws(&mut self.sws, &mut self.sws_src_fmt, &frame, w, h, out_bgra)?;
        }

        let decode_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        Ok(DecodedBenchStats {
            decode_us,
            gpu_only_decode_us: None,
            backend: "ffmpeg-qoi-sw".to_string(),
            decoded_pix_fmt: fmt_name,
        })
    }
}

fn copy_tight_bgra_to_avframe(bgra: &[u8], width: u32, height: u32, dst: &mut AVFrame) -> Result<()> {
    dst.make_writable().context("make encoder AVFrame writable")?;
    let row_bytes = (width as usize) * 4;
    let rows = height as usize;
    let dst_ptr = dst.data[0];
    let dst_stride = usize::try_from(dst.linesize[0])?;
    if dst_ptr.is_null() || dst_stride < row_bytes {
        bail!("invalid destination AVFrame BGRA/BGR0 plane");
    }
    if dst_stride == row_bytes {
        // SAFETY: `dst_ptr` is valid for `rows * row_bytes` bytes.
        unsafe {
            slice::from_raw_parts_mut(dst_ptr, rows * row_bytes)
                .copy_from_slice(&bgra[..rows * row_bytes]);
        }
    } else {
        for y in 0..rows {
            let src_row = &bgra[y * row_bytes..(y + 1) * row_bytes];
            // SAFETY: `dst_ptr` has `dst_stride >= row_bytes` for `rows` rows.
            let dst_row = unsafe { slice::from_raw_parts_mut(dst_ptr.add(y * dst_stride), row_bytes) };
            dst_row.copy_from_slice(src_row);
        }
    }
    Ok(())
}

fn swizzle_bgra_to_rgba_avframe(bgra: &[u8], width: u32, height: u32, dst: &mut AVFrame) -> Result<()> {
    dst.make_writable().context("make RGBA AVFrame writable")?;
    let row_bytes = (width as usize) * 4;
    let rows = height as usize;
    let dst_ptr = dst.data[0];
    let dst_stride = usize::try_from(dst.linesize[0])?;
    if dst_ptr.is_null() || dst_stride < row_bytes {
        bail!("invalid destination AVFrame RGBA plane");
    }
    for y in 0..rows {
        let src_row = &bgra[y * row_bytes..(y + 1) * row_bytes];
        // SAFETY: `dst_ptr` has `dst_stride >= row_bytes` for `rows` rows.
        let dst_row = unsafe { slice::from_raw_parts_mut(dst_ptr.add(y * dst_stride), row_bytes) };
        for (sp, dp) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            dp[0] = sp[2];
            dp[1] = sp[1];
            dp[2] = sp[0];
            dp[3] = 255;
        }
    }
    Ok(())
}

fn drain_encoded_packets(enc_ctx: &mut AVCodecContext) -> Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let mut is_keyframe = false;
    loop {
        match enc_ctx.receive_packet() {
            Ok(pkt) => {
                if (pkt.flags & ffi::AV_PKT_FLAG_KEY as i32) != 0 {
                    is_keyframe = true;
                }
                if !pkt.data.is_null() && pkt.size > 0 {
                    // SAFETY: FFmpeg guarantees `pkt.data` is valid for `pkt.size` bytes.
                    let s = unsafe { slice::from_raw_parts(pkt.data, pkt.size as usize) };
                    out.extend_from_slice(s);
                }
            }
            Err(RsmpegError::EncoderDrainError) => break,
            Err(err) => return Err(err).context("receive packet from benchmark encoder"),
        }
    }
    if out.is_empty() {
        bail!("benchmark encoder emitted 0 bytes");
    }
    Ok((out, is_keyframe))
}

fn decode_packet_single(dec_ctx: &mut AVCodecContext, payload: &[u8], pts: i64) -> Result<AVFrame> {
    let mut av_pkt = AVPacket::new();
    let len_i32 = i32::try_from(payload.len()).context("packet too large")?;
    let rc = unsafe { ffi::av_new_packet(av_pkt.as_mut_ptr(), len_i32) };
    if rc < 0 {
        bail!("av_new_packet failed: {rc}");
    }
    unsafe {
        slice::from_raw_parts_mut(av_pkt.data, payload.len()).copy_from_slice(payload);
    }
    av_pkt.set_pts(pts);
    av_pkt.set_dts(pts);

    dec_ctx
        .send_packet(Some(&av_pkt))
        .context("send packet to benchmark decoder")?;
    dec_ctx
        .receive_frame()
        .context("receive frame from benchmark decoder")
}

fn convert_avframe_to_bgra_sws(
    sws: &mut Option<SwsContext>,
    sws_src_fmt: &mut ffi::AVPixelFormat,
    frame: &AVFrame,
    w: usize,
    h: usize,
    out_bgra: &mut [u8],
) -> Result<()> {
    if sws.is_none() || *sws_src_fmt != frame.format {
        let ctx = SwsContext::get_context(
            frame.width,
            frame.height,
            frame.format,
            w as i32,
            h as i32,
            ffi::AV_PIX_FMT_BGRA,
            ffi::SWS_POINT,
            None,
            None,
            None,
        )
        .ok_or_else(|| anyhow!("SwsContext init failed for benchmark decode"))?;
        *sws = Some(ctx);
        *sws_src_fmt = frame.format;
    }
    let ctx = sws.as_mut().expect("sws initialized");
    let mut tmp = AVFrame::new();
    tmp.set_width(w as i32);
    tmp.set_height(h as i32);
    tmp.set_format(ffi::AV_PIX_FMT_BGRA);
    tmp.get_buffer(32)?;
    ctx.scale_frame(frame, 0, frame.height, &mut tmp)?;

    let row_bytes = w * 4;
    let src_stride = tmp.linesize[0] as usize;
    for y in 0..h {
        let src = unsafe { slice::from_raw_parts(tmp.data[0].add(y * src_stride), row_bytes) };
        out_bgra[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src);
    }
    Ok(())
}

fn pix_fmt_name(fmt: ffi::AVPixelFormat) -> String {
    let ptr = unsafe { ffi::av_get_pix_fmt_name(fmt) };
    if ptr.is_null() {
        format!("fmt({fmt})")
    } else {
        unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
    }
}
