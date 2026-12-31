//! FFmpeg codec and device ownership, rate control and D3D11 encoding.

use super::backend::{EncoderConfig, EncoderPreference, FfmpegEncoderKind};
use super::drop_order::DropOrder;
use super::ffmpeg_input::{copy_bgra_into_avframe, copy_i420_into_avframe, shared_bgra_frame};
use anyhow::{anyhow, bail, Context, Result};
use bytes::{Bytes, BytesMut};
#[cfg(target_os = "windows")]
use localdesk_core::GpuRawFrame;
use localdesk_core::{CapturedFrame, EncodedPacket, RawFrame, VideoEncoder};
use localdesk_proto::{
    unix_now_us, ChromaFormat, FrameTimestamps, PixelFormat, VideoCodec, VideoFrameHeader,
};
use rsmpeg::avcodec::{AVCodec, AVCodecContext};
use rsmpeg::avutil::{AVDictionary, AVFrame, AVHWDeviceContext, AVRational};
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use rsmpeg::swscale::SwsContext;
use rsmpeg::UnsafeDerefMut;
#[cfg(target_os = "windows")]
use std::ffi::c_void;
use std::ffi::CString;
use std::slice;
use std::sync::Arc;
#[cfg(target_os = "linux")]
use tracing::debug;
use tracing::{info, warn};

#[cfg(target_os = "windows")]
#[repr(C)]
struct AvD3D11VADeviceContext {
    device: *mut c_void,
    device_context: *mut c_void,
    video_device: *mut c_void,
    video_context: *mut c_void,
    lock: Option<unsafe extern "C" fn(*mut c_void)>,
    unlock: Option<unsafe extern "C" fn(*mut c_void)>,
    lock_ctx: *mut c_void,
    bind_flags: u32,
    misc_flags: u32,
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct AvD3D11VAFramesContext {
    texture: *mut c_void,
    bind_flags: u32,
    misc_flags: u32,
    texture_infos: *mut c_void,
}

#[cfg(target_os = "windows")]
const D3D11_BIND_SHADER_RESOURCE: u32 = 0x8;
#[cfg(target_os = "windows")]
const D3D11_BIND_RENDER_TARGET: u32 = 0x20;
#[cfg(target_os = "windows")]
const D3D11_HW_POOL_SIZE: i32 = 4;

#[cfg(target_os = "windows")]
struct D3D11EncoderState {
    device_gen: u64,
    hw_device_ctx: *mut ffi::AVBufferRef,
    hw_frames_ctx: *mut ffi::AVBufferRef,
}

#[cfg(target_os = "windows")]
impl D3D11EncoderState {
    fn destination<'a>(
        &self,
        frame: &'a mut AVFrame,
    ) -> Result<localdesk_core::BorrowedD3d11Texture<'a>> {
        let rc = unsafe { ffi::av_hwframe_get_buffer(self.hw_frames_ctx, frame.as_mut_ptr(), 0) };
        if rc < 0 {
            bail!("av_hwframe_get_buffer(D3D11) failed: {rc}");
        }
        // SAFETY: this pool belongs to device_gen. The exclusive AVFrame borrow
        // keeps its texture and array slice leased until the copy completes.
        unsafe {
            localdesk_core::BorrowedD3d11Texture::from_raw(
                frame.data[0].cast(),
                frame.data[1] as usize as u32,
                self.device_gen,
            )
        }
        .context("FFmpeg returned a null D3D11 texture")
    }
}

#[cfg(target_os = "windows")]
impl Drop for D3D11EncoderState {
    fn drop(&mut self) {
        // SAFETY: `hw_frames_ctx` and `hw_device_ctx` are owned `AVBufferRef*` handles created
        // by FFmpeg; `hw_frames_ctx` is released first before the parent device context.
        unsafe {
            if !self.hw_frames_ctx.is_null() {
                ffi::av_buffer_unref(&mut self.hw_frames_ctx);
            }
            if !self.hw_device_ctx.is_null() {
                ffi::av_buffer_unref(&mut self.hw_device_ctx);
            }
        }
    }
}

struct EncoderOutput {
    kind: FfmpegEncoderKind,
    width: u32,
    height: u32,
    chroma: ChromaFormat,
}

/// Low-latency FFmpeg video encoder (`hevc_nvenc` / `h264_nvenc` / `libx264`).
pub struct FfmpegH264Encoder {
    pub(super) kind: FfmpegEncoderKind,
    pub(super) width: u32,
    pub(super) height: u32,
    #[cfg_attr(not(target_os = "windows"), expect(dead_code, reason = "encoder FPS is consumed by the Windows path"))]
    fps: u32,
    pub(super) chroma: ChromaFormat,
    bitrate_kbps: u32,
    max_bitrate_kbps: u32,
    input_pix_fmt: ffi::AVPixelFormat,
    pub(super) codec_ctx: DropOrder<AVCodecContext, EncoderDevice>,
    #[cfg(target_os = "windows")]
    d3d11_disabled: bool,
    #[cfg(windows)]
    allow_intra_refresh: bool,
    pub(super) input_frame: AVFrame,
    pub(super) next_pts: i64,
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
        Self::open(config, &EncoderDevice::default())
    }

    /// Keep the previous encoder usable if opening its replacement fails.
    pub fn rebuild(&mut self, config: EncoderConfig) -> Result<()> {
        *self = Self::open(config, self.codec_ctx.backing())?;
        Ok(())
    }

    pub(super) fn open(config: EncoderConfig, device: &EncoderDevice) -> Result<Self> {
        let width = (config.width & !1).max(16);
        let height = (config.height & !1).max(16);
        let fps = config.fps.max(1);
        let bitrate_kbps = config.bitrate_kbps.max(200);

        let chroma = config.chroma;

        use FfmpegEncoderKind::{Nvenc, X264};
        let candidates: &[FfmpegEncoderKind] = match config.preference {
            EncoderPreference::Auto if chroma == ChromaFormat::Yuv444 => {
                &[Nvenc(VideoCodec::Hevc), Nvenc(VideoCodec::H264), X264]
            }
            EncoderPreference::Auto => &[Nvenc(VideoCodec::H264), X264],
            EncoderPreference::HevcNvenc => &[Nvenc(VideoCodec::Hevc)],
            EncoderPreference::Nvenc => &[Nvenc(VideoCodec::H264)],
            EncoderPreference::X264 => &[X264],
        };

        let mut last_err = None;
        let mut opened = None;
        for &kind in candidates {
            let name = kind.name();
            // NVIDIA Turing+ NVENC driver crashes or corrupts heap on teardown when
            // `avcodec_open2` rejects sub-minimum frame sizes (< 144px for HEVC/H.264).
            if kind.is_nvenc() && (width < 144 || height < 144) {
                last_err = Some((
                    name,
                    anyhow!("{name} requires dimensions >= 144x144 (got {width}x{height})"),
                ));
                continue;
            }
            let spec = EncoderOpenSpec {
                kind,
                width,
                height,
                fps,
                bitrate_kbps,
                chroma,
                allow_intra_refresh: config.allow_intra_refresh,
                hw_frames_ctx: None,
            };
            match device.open(spec) {
                Ok((ctx, device)) => {
                    opened = Some((kind, ctx, device));
                    break;
                }
                Err(err) => {
                    if candidates.len() > 1 {
                        warn!(target: crate::LOG_TARGET, encoder = name, error = %err, "encoder unavailable, trying next fallback");
                    }
                    last_err = Some((name, err));
                }
            }
        }
        let (kind, codec_ctx, device) = match opened {
            Some(ok) => ok,
            None => {
                let Some((name, err)) = last_err else {
                    bail!("no encoder candidates");
                };
                return Err(err).with_context(|| format!("open {name} encoder"));
            }
        };

        info!(target: crate::LOG_TARGET,
            width,
            height,
            fps,
            bitrate_kbps,
            ?chroma,
            codec = ?kind.codec(),
            encoder = kind.name(),
            "initialized video encoder"
        );

        let codec_ctx = DropOrder::new(codec_ctx, device);
        let input_pix_fmt = kind.input_format(chroma);

        let mut input_frame = AVFrame::new();
        input_frame.set_width(width as i32);
        input_frame.set_height(height as i32);
        input_frame.set_format(input_pix_fmt);
        input_frame
            .get_buffer(32)
            .context("allocate encoder input AVFrame buffer")?;

        Ok(Self {
            kind,
            width,
            height,
            fps,
            chroma,
            bitrate_kbps,
            #[cfg(windows)]
            allow_intra_refresh: config.allow_intra_refresh,
            max_bitrate_kbps: bitrate_kbps,
            input_pix_fmt,
            codec_ctx,
            #[cfg(target_os = "windows")]
            d3d11_disabled: false,
            input_frame,
            next_pts: 0,
            sws: None,
            sws_src_w: 0,
            sws_src_h: 0,
            sws_src_fmt: ffi::AV_PIX_FMT_NONE,
        })
    }

    pub fn codec(&self) -> VideoCodec {
        self.kind.codec()
    }

    pub fn output_resolution(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Updates target bitrate and VBV burst caps in place without rebuilding the encoder.
    pub fn set_bitrate_kbps(&mut self, target_kbps: u32) {
        let clamped = target_kbps.clamp(250, self.max_bitrate_kbps.max(250));
        if clamped == self.bitrate_kbps {
            return;
        }
        apply_bitrate_to_ctx(&mut self.codec_ctx, clamped, self.max_bitrate_kbps);
        self.bitrate_kbps = clamped;
    }

    fn output_format(&self) -> EncoderOutput {
        EncoderOutput {
            kind: self.kind,
            width: self.width,
            height: self.height,
            chroma: self.chroma,
        }
    }

    fn encode_avframe_inner(
        output: EncoderOutput,
        codec_ctx: &mut AVCodecContext,
        next_pts: &mut i64,
        av_frame: &mut AVFrame,
        seq: u64,
        capture_us: u64,
        force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        // Monotonic encoder PTS independent of `frame.seq` so re-encoding a cached
        // frame on static-desktop reconnects never produces duplicate FFmpeg PTS.
        av_frame.set_pts(*next_pts);
        *next_pts += 1;
        if force_keyframe || seq == 0 {
            av_frame.set_pict_type(ffi::AV_PICTURE_TYPE_I);
        } else {
            av_frame.set_pict_type(ffi::AV_PICTURE_TYPE_NONE);
        }

        codec_ctx
            .send_frame(Some(av_frame))
            .context("send frame to video encoder")?;

        let mut out = BytesMut::new();
        let mut is_keyframe = false;

        loop {
            match codec_ctx.receive_packet() {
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
                Err(err) => return Err(err).context("receive packet from video encoder"),
            }
        }

        if out.is_empty() {
            bail!("encoder {} produced no packet for seq {seq}", output.kind.name());
        }

        let payload: Bytes = out.freeze();
        let header = VideoFrameHeader {
            seq,
            width: output.width,
            height: output.height,
            codec: output.kind.codec(),
            chroma: output.chroma,
            is_keyframe,
            timestamps: FrameTimestamps {
                capture_us,
                encode_done_us: unix_now_us(),
                ..Default::default()
            },
            payload_len: u32::try_from(payload.len())?,
        };

        Ok(EncodedPacket { header, payload })
    }

    #[cfg(target_os = "windows")]
    fn ensure_d3d11_encoder(&mut self, gpu: &GpuRawFrame) -> Result<bool> {
        let dev_gen = gpu.surface.device_generation();
        if self
            .codec_ctx
            .backing()
            .d3d11
            .as_ref()
            .is_some_and(|state| state.device_gen == dev_gen)
        {
            return Ok(false);
        }

        // Allocate `AVHWDeviceContext` before asking the surface to AddRef its D3D11 device so
        // an allocation error never leaks a COM reference, and `D3D11EncoderState::drop` cleans
        // up on any subsequent failure.
        let hw_device_ref = unsafe { ffi::av_hwdevice_ctx_alloc(ffi::AV_HWDEVICE_TYPE_D3D11VA) };
        if hw_device_ref.is_null() {
            bail!("av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_D3D11VA) returned null");
        }
        let mut state = D3D11EncoderState {
            device_gen: dev_gen,
            hw_device_ctx: hw_device_ref,
            hw_frames_ctx: std::ptr::null_mut(),
        };

        let Some(d3d11_device) = gpu.surface.addref_d3d11_device() else {
            bail!("GPU capture surface does not provide a D3D11 device");
        };
        unsafe {
            let dev_ctx = &mut *((*state.hw_device_ctx).data as *mut ffi::AVHWDeviceContext);
            let d3d11_hwctx = &mut *(dev_ctx.hwctx as *mut AvD3D11VADeviceContext);
            d3d11_hwctx.device = d3d11_device;
            let rc = ffi::av_hwdevice_ctx_init(state.hw_device_ctx);
            if rc < 0 {
                bail!("av_hwdevice_ctx_init(D3D11VA) failed: {rc}");
            }
        }

        let hw_frames_ref = unsafe { ffi::av_hwframe_ctx_alloc(state.hw_device_ctx) };
        if hw_frames_ref.is_null() {
            bail!("av_hwframe_ctx_alloc(D3D11) returned null");
        }
        state.hw_frames_ctx = hw_frames_ref;
        unsafe {
            let frames_ctx = &mut *((*state.hw_frames_ctx).data as *mut ffi::AVHWFramesContext);
            frames_ctx.format = ffi::AV_PIX_FMT_D3D11;
            frames_ctx.sw_format = ffi::AV_PIX_FMT_BGRA;
            frames_ctx.width = self.width as i32;
            frames_ctx.height = self.height as i32;
            frames_ctx.initial_pool_size = D3D11_HW_POOL_SIZE;

            let d3d11_frames_hwctx = &mut *(frames_ctx.hwctx as *mut AvD3D11VAFramesContext);
            d3d11_frames_hwctx.bind_flags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;

            let rc = ffi::av_hwframe_ctx_init(state.hw_frames_ctx);
            if rc < 0 {
                bail!("av_hwframe_ctx_init(D3D11) failed: {rc}");
            }
        }

        let mut new_ctx = EncoderOpenSpec {
            kind:self.kind, width:self.width, height:self.height, fps:self.fps,
            bitrate_kbps:self.bitrate_kbps, chroma:self.chroma,
            allow_intra_refresh:self.allow_intra_refresh, hw_frames_ctx:Some(state.hw_frames_ctx),
        }.open(None)?;
        apply_bitrate_to_ctx(&mut new_ctx, self.bitrate_kbps, self.max_bitrate_kbps);

        // FFmpeg owns the AddRef transferred above. Replace the entire pair
        // so the old NVENC session closes before its D3D11 references.
        self.codec_ctx = DropOrder::new(new_ctx, EncoderDevice { d3d11: Some(state) });
        self.input_pix_fmt = ffi::AV_PIX_FMT_D3D11;

        info!(target: crate::LOG_TARGET,
            width = self.width,
            height = self.height,
            fps = self.fps,
            bitrate_kbps = self.bitrate_kbps,
            chroma = ?self.chroma,
            codec = ?self.kind.codec(),
            encoder = self.kind.name(),
            device_gen = dev_gen,
            zero_copy = "d3d11",
            "switched video encoder to D3D11 zero-copy GPU input"
        );
        Ok(true)
    }

    #[cfg(target_os = "windows")]
    fn restore_cpu_encoder(&mut self) -> Result<()> {
        if self.codec_ctx.backing().d3d11.is_none() {
            return Ok(());
        }
        let mut new_ctx = EncoderOpenSpec {
            kind:self.kind, width:self.width, height:self.height, fps:self.fps,
            bitrate_kbps:self.bitrate_kbps, chroma:self.chroma,
            allow_intra_refresh:self.allow_intra_refresh, hw_frames_ctx:None,
        }.open(None)?;
        apply_bitrate_to_ctx(&mut new_ctx, self.bitrate_kbps, self.max_bitrate_kbps);
        self.codec_ctx = DropOrder::new(new_ctx, EncoderDevice::default());
        self.input_pix_fmt = ffi::AV_PIX_FMT_BGRA;
        Ok(())
    }

    #[cfg(target_os = "windows")]
    fn encode_d3d11_gpu(
        &mut self,
        gpu: &GpuRawFrame,
        force_keyframe: bool,
        fallback_eligible: &mut bool,
    ) -> Result<EncodedPacket> {
        let rebuilt = self.ensure_d3d11_encoder(gpu)?;
        *fallback_eligible = rebuilt;
        let state = self
            .codec_ctx
            .backing()
            .d3d11
            .as_ref()
            .context("missing D3D11 encoder state")?;

        let mut hw_frame = AVFrame::new();
        let dst = state.destination(&mut hw_frame)?;
        gpu.surface.copy_to_d3d11_texture(dst)?;
        Self::encode_avframe_inner(
            self.output_format(),
            &mut self.codec_ctx,
            &mut self.next_pts,
            &mut hw_frame,
            gpu.seq,
            gpu.capture_us,
            force_keyframe || rebuilt,
        )
    }

    /// Shares matching CPU and pinned frames with NVENC. Other inputs keep their normal
    /// conversion or GPU path, including switches out of a D3D11 session.
    pub fn encode_shared(
        &mut self,
        frame: &Arc<CapturedFrame>,
        force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        if self.input_pix_fmt != ffi::AV_PIX_FMT_BGRA
            || frame.width() != self.width
            || frame.height() != self.height
        {
            return self.encode_captured(frame, force_keyframe);
        }
        let Some(mut input) = shared_bgra_frame(frame)? else {
            return self.encode_captured(frame, force_keyframe);
        };
        Self::encode_avframe_inner(
            self.output_format(),
            &mut self.codec_ctx,
            &mut self.next_pts,
            &mut input,
            frame.seq(),
            frame.capture_us(),
            force_keyframe,
        )
    }

    pub(super) fn prepare_input_frame(&mut self, frame: &RawFrame) -> Result<()> {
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

        let sws = self.sws.as_mut().context("encoder SwsContext missing after initialization")?;
        match src_fmt {
            ffi::AV_PIX_FMT_BGRA => {
                let row_bytes = (frame.width as usize)
                    .checked_mul(4)
                    .ok_or_else(|| anyhow!("BGRA width overflow"))?;
                let src_stride = frame.stride as usize;
                if src_stride < row_bytes {
                    bail!("BGRA stride {src_stride} smaller than row_bytes {row_bytes}");
                }
                let needed = src_stride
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
                if !frame.width.is_multiple_of(2) || !frame.height.is_multiple_of(2) {
                    bail!("I420 frame dimensions {}x{} must be even", frame.width, frame.height);
                }
                let y_size = (frame.width as usize)
                    .checked_mul(frame.height as usize)
                    .ok_or_else(|| anyhow!("I420 dimension overflow"))?;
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
        self.kind.name()
    }

    fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) {
        FfmpegH264Encoder::set_bitrate_kbps(self, bitrate_kbps);
    }

    fn encode(&mut self, frame: &RawFrame, force_keyframe: bool) -> Result<EncodedPacket> {
        self.prepare_input_frame(frame)?;
        Self::encode_avframe_inner(
            self.output_format(),
            &mut self.codec_ctx,
            &mut self.next_pts,
            &mut self.input_frame,
            frame.seq,
            frame.capture_us,
            force_keyframe,
        )
    }

    #[cfg(target_os = "windows")]
    fn encode_captured(
        &mut self,
        frame: &CapturedFrame,
        force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        match frame {
            CapturedFrame::Cpu(raw) => {
                if self.codec_ctx.backing().d3d11.is_some() {
                    self.restore_cpu_encoder()?;
                    self.encode(raw, true)
                } else {
                    self.encode(raw, force_keyframe)
                }
            }
            CapturedFrame::Gpu(gpu) => {
                if !self.d3d11_disabled
                    && self.kind.is_nvenc()
                    && gpu.format == PixelFormat::Bgra
                    && gpu.width == self.width
                    && gpu.height == self.height
                {
                    let mut fallback_eligible = true;
                    match self.encode_d3d11_gpu(gpu, force_keyframe, &mut fallback_eligible) {
                        Ok(pkt) => return Ok(pkt),
                        Err(err) if fallback_eligible => {
                            warn!(target: crate::LOG_TARGET,
                                error = %err,
                                encoder = self.kind.name(),
                                zero_copy = "cpu_fallback",
                                "D3D11 zero-copy encoder path failed; falling back to CPU upload"
                            );
                            self.d3d11_disabled = true;
                            self.restore_cpu_encoder()?;
                            let raw = gpu.to_cpu_raw_frame()?;
                            return self.encode(&raw, true);
                        }
                        Err(err) => return Err(err),
                    }
                }
                let raw = gpu.to_cpu_raw_frame()?;
                self.encode(&raw, force_keyframe)
            }
        }
    }
}

fn apply_bitrate_to_ctx(ctx: &mut AVCodecContext, target_kbps: u32, max_bitrate_kbps: u32) {
    ctx.set_bit_rate(i64::from(target_kbps) * 1000);
    // SAFETY: updating VBV `rc_max_rate` and `rc_buffer_size` in place between
    // synchronous `encode()` calls on this exclusively owned `AVCodecContext`.
    unsafe {
        if target_kbps >= max_bitrate_kbps {
            ctx.deref_mut().rc_max_rate = i64::from(target_kbps) * 1350;
            ctx.deref_mut().rc_buffer_size = i64::from(target_kbps)
                .saturating_mul(200)
                .clamp(100_000, i64::from(i32::MAX)) as i32;
        } else {
            ctx.deref_mut().rc_max_rate =
                (i64::from(target_kbps) * 1050).min(i64::from(max_bitrate_kbps) * 1350);
            ctx.deref_mut().rc_buffer_size = i64::from(target_kbps)
                .saturating_mul(125)
                .clamp(100_000, i64::from(i32::MAX)) as i32;
        }
    }
}

const PERIODIC_GOP_SECS: u32 = 10;

pub(super) fn periodic_gop_frames(fps: u32) -> i32 {
    fps.max(1)
        .saturating_mul(PERIODIC_GOP_SECS)
        .min(i32::MAX as u32) as i32
}

fn build_nvenc_opts(
    codec: VideoCodec,
    chroma: ChromaFormat,
    enable_intra_refresh: bool,
) -> AVDictionary {
    let mut base = AVDictionary::new(c"preset", c"p1", 0)
        .set(c"tune", c"ull", 0)
        .set(c"zerolatency", c"1", 0)
        .set(c"delay", c"0", 0)
        .set(c"rc-lookahead", c"0", 0)
        .set(c"forced-idr", c"1", 0)
        .set(c"no-scenecut", c"1", 0)
        .set(c"rc", c"vbr", 0)
        .set(c"cq", c"18", 0);
    if enable_intra_refresh {
        base = base.set(c"intra-refresh", c"1", 0);
    }
    match chroma {
        ChromaFormat::Yuv420 => base.set(c"rgb_mode", c"yuv420", 0),
        ChromaFormat::Yuv444 => {
            let profile = if codec == VideoCodec::Hevc {
                c"rext"
            } else {
                c"high444p"
            };
            base.set(c"profile", profile, 0)
                .set(c"rgb_mode", c"yuv444", 0)
        }
    }
}

/// Owned by one encoder stream. FFmpeg holds a separate reference while
/// each codec is live, including the brief overlap during a resize.
#[derive(Default)]
pub(super) struct EncoderDevice {
    #[cfg(windows)]
    d3d11: Option<D3D11EncoderState>,
    #[cfg(target_os = "linux")]
    pub(super) cuda: Option<AVHWDeviceContext>,
}

impl EncoderDevice {
    fn open(&self, spec: EncoderOpenSpec) -> Result<(AVCodecContext, Self)> {
        #[cfg(target_os = "linux")]
        if spec.kind.is_nvenc() {
            let device = match &self.cuda {
                Some(device) => Ok(device.clone()),
                None => AVHWDeviceContext::create(ffi::AV_HWDEVICE_TYPE_CUDA, None, None, 0),
            };
            if let Ok(device) = device {
                match spec.open(Some(&device)) {
                    Ok(ctx) => return Ok((ctx, Self { cuda: Some(device) })),
                    Err(err) => debug!(target: crate::LOG_TARGET,
                        encoder = spec.kind.name(),
                        error = %err,
                        "retrying NVENC with FFmpeg device selection"
                    ),
                }
            }
        }
        // FFmpeg may find another GPU when the default device lacks this profile.
        Ok((spec.open(None)?, Self::default()))
    }
}

#[derive(Clone, Copy)]
pub(super) struct EncoderOpenSpec {
    pub(super) allow_intra_refresh: bool,
    pub(super) kind: FfmpegEncoderKind,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) fps: u32,
    pub(super) bitrate_kbps: u32,
    pub(super) chroma: ChromaFormat,
    pub(super) hw_frames_ctx: Option<*mut ffi::AVBufferRef>,
}

impl EncoderOpenSpec {
    pub(super) fn open(self, device: Option<&AVHWDeviceContext>) -> Result<AVCodecContext> {
        if self.allow_intra_refresh && self.kind.is_nvenc() {
            match try_open_encoder_with_hw_opts(self, device, true) {
                Ok(ctx) => return Ok(ctx),
                Err(err) => {
                    warn!(target: crate::LOG_TARGET,
                        encoder = self.kind.name(),
                        error = %err,
                        "NVENC open with intra-refresh failed; retrying on a fresh context without intra-refresh"
                    );
                }
            }
        }
        try_open_encoder_with_hw_opts(self, device, false)
    }
}

fn try_open_encoder_with_hw_opts(
    spec: EncoderOpenSpec,
    device: Option<&AVHWDeviceContext>,
    enable_nvenc_intra_refresh: bool,
) -> Result<AVCodecContext> {
    let EncoderOpenSpec {
        kind,
        width,
        height,
        fps,
        bitrate_kbps,
        chroma,
        hw_frames_ctx,
        ..
    } = spec;
    let name = kind.name();
    let cname = CString::new(name)?;
    let codec = AVCodec::find_encoder_by_name(&cname)
        .ok_or_else(|| anyhow!("FFmpeg encoder '{name}' not found"))?;
    let mut ctx = AVCodecContext::new(&codec);
    ctx.set_width(width as i32);
    ctx.set_height(height as i32);
    if let Some(hw_frames_ref) = hw_frames_ctx {
        if hw_frames_ref.is_null() {
            bail!("null hw_frames_ctx passed to encoder");
        }
        ctx.set_pix_fmt(ffi::AV_PIX_FMT_D3D11);
        // SAFETY: `sw_pix_fmt` declares the underlying D3D11 surface format (`BGRA8888`)
        // and `av_buffer_ref` grants FFmpeg its own reference-counted handle to `hw_frames_ctx`.
        unsafe {
            ctx.deref_mut().sw_pix_fmt = ffi::AV_PIX_FMT_BGRA;
            let cloned = ffi::av_buffer_ref(hw_frames_ref);
            if cloned.is_null() {
                bail!("av_buffer_ref(hw_frames_ctx) returned null");
            }
            ctx.deref_mut().hw_frames_ctx = cloned;
        }
    } else {
        ctx.set_pix_fmt(kind.input_format(chroma));
    }
    if let Some(device) = device {
        ctx.set_hw_device_ctx(device.clone());
    }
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
    // SAFETY: configure tight capped VBR rate control (`maxrate = 1.35x target`, `bufsize = 200 ms`)
    // so crisp text and PLI frames retain headroom while eliminating multi-frame Wi-Fi bursts.
    unsafe {
        ctx.deref_mut().rc_max_rate = i64::from(bitrate_kbps) * 1350;
        ctx.deref_mut().rc_buffer_size = i64::from(bitrate_kbps)
            .saturating_mul(200)
            .clamp(100_000, i64::from(i32::MAX)) as i32;
    }

    let opts = if let FfmpegEncoderKind::Nvenc(codec) = kind {
        build_nvenc_opts(codec, chroma, enable_nvenc_intra_refresh)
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

    open_encoder_with_options(&mut ctx, opts)
        .with_context(|| format!("avcodec_open2 failed for '{name}'"))?;
    Ok(ctx)
}

fn open_encoder_with_options(
    ctx: &mut AVCodecContext,
    options: AVDictionary,
) -> Result<(), RsmpegError> {
    // SAFETY: FFmpeg can replace or consume the dictionary even on failure.
    // rsmpeg 0.18 drops the original pointer on error. Transfer ownership before
    // the call and free only the options FFmpeg returns, on either path.
    let mut remaining = options.into_raw().as_ptr();
    let status = unsafe {
        let status = ffi::avcodec_open2(ctx.as_mut_ptr(), std::ptr::null(), &mut remaining);
        ffi::av_dict_free(&mut remaining);
        status
    };
    if status < 0 {
        return Err(RsmpegError::AVError(status));
    }
    Ok(())
}
