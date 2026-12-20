use std::ffi::{c_void, CStr, CString};
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use bytes::{Bytes, BytesMut};
#[cfg(any(target_os = "windows", test))]
use localdesk_core::GpuRawFrame;
use localdesk_core::{
    push_recycled_frame_buffer, take_frame_buffer, CapturedFrame, EncodedPacket, RawFrame,
    VideoDecoder, VideoEncoder,
};
use localdesk_proto::{
    is_valid_png_header, unix_now_us, ChromaFormat, FrameTimestamps, PixelFormat, VideoCodec,
    VideoFrameHeader, MAX_CLIPBOARD_IMAGE_BYTES,
};
use rsmpeg::avcodec::{AVCodec, AVCodecContext, AVPacket};
use rsmpeg::avutil::{AVDictionary, AVFrame, AVHWDeviceContext, AVHWDeviceType, AVRational};
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use rsmpeg::swscale::SwsContext;
use rsmpeg::UnsafeDerefMut;
use tracing::{debug, info, warn};

#[cfg(any(target_os = "linux", windows))]
pub mod gpu_driver;
mod drop_order;
use drop_order::DropOrder;

/// Preferred video encoder backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderPreference {
    Auto,
    HevcNvenc,
    Nvenc,
    X264,
}

/// Configuration shared by the desktop and FFmpeg encoders.
#[derive(Debug, Clone, Copy)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub preference: EncoderPreference,
    pub chroma: ChromaFormat,
}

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

#[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
mod native_nvenc;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum BackendChoice {
    Auto,
    Native,
    Ffmpeg,
}
impl BackendChoice {
    fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "ffmpeg" => Self::Ffmpeg,
            "native" => Self::Native,
            "auto" | "" => Self::Auto,
            _ => {
                warn!("unknown LOCALDESK_NVENC_BACKEND, using auto");
                Self::Auto
            }
        }
    }
}

/// Read-only classification of the currently active codec, independent of display names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecBackend {
    NativeNvenc,
    FfmpegHardware,
    Software,
    Unavailable,
}

impl CodecBackend {
    pub fn is_hardware(self) -> bool {
        matches!(self, Self::NativeNvenc | Self::FfmpegHardware)
    }

    pub fn is_native(self) -> bool {
        self == Self::NativeNvenc
    }

    /// Names are accepted only at report, telemetry and peer boundaries.
    pub fn from_encoder_name(name: &str) -> Self {
        match name {
            "native_h264_nvenc" | "native_hevc_nvenc" => Self::NativeNvenc,
            "libx264" | "libx265" | "x264" | "x265" | "sw" | "software" => Self::Software,
            _ => match name.split_once('_') {
                Some((codec, "nvenc" | "vaapi" | "amf" | "qsv" | "videotoolbox"))
                    if known_video_codec(codec) =>
                {
                    Self::FfmpegHardware
                }
                _ => Self::Unavailable,
            },
        }
    }

    pub fn from_decoder_name(name: &str) -> Self {
        match name.split_once('-') {
            Some((codec, "cuda" | "d3d11va" | "vaapi" | "videotoolbox" | "qsv"))
                if known_video_codec(codec) =>
            {
                Self::FfmpegHardware
            }
            Some((codec, "sw")) if known_video_codec(codec) => Self::Software,
            _ if matches!(name, "sw" | "software") => Self::Software,
            _ => Self::Unavailable,
        }
    }
}

fn known_video_codec(codec: &str) -> bool {
    matches!(
        codec,
        "h264" | "hevc" | "h265" | "av1" | "vp8" | "vp9" | "mjpeg" | "mpeg2" | "prores"
    )
}

#[derive(Clone, Copy)]
enum FfmpegEncoderKind {
    Nvenc(VideoCodec),
    X264,
}

impl FfmpegEncoderKind {
    fn name(self) -> &'static str {
        match self {
            Self::Nvenc(VideoCodec::Hevc) => "hevc_nvenc",
            Self::Nvenc(VideoCodec::H264) => "h264_nvenc",
            Self::X264 => "libx264",
        }
    }

    fn codec(self) -> VideoCodec {
        match self {
            Self::Nvenc(codec) => codec,
            Self::X264 => VideoCodec::H264,
        }
    }

    fn is_nvenc(self) -> bool {
        matches!(self, Self::Nvenc(_))
    }

    fn backend(self) -> CodecBackend {
        match self {
            Self::Nvenc(_) => CodecBackend::FfmpegHardware,
            Self::X264 => CodecBackend::Software,
        }
    }

    fn input_format(self, chroma: ChromaFormat) -> ffi::AVPixelFormat {
        match (self, chroma) {
            (Self::Nvenc(_), _) => ffi::AV_PIX_FMT_BGRA,
            (Self::X264, ChromaFormat::Yuv420) => ffi::AV_PIX_FMT_YUV420P,
            (Self::X264, ChromaFormat::Yuv444) => ffi::AV_PIX_FMT_YUV444P,
        }
    }
}

enum ActiveEncoder {
    #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
    Native(Box<native_nvenc::Native>),
    #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
    Retired(VideoCodec),
    Ffmpeg(Box<FfmpegH264Encoder>),
}

/// Inspect Annex B NALs for verification without equating every key packet
/// with an IDR. The three-byte prefix also matches four-byte start codes.
pub fn annex_b_has_idr(packet: &EncodedPacket) -> bool {
    packet.payload.windows(4).any(|p| {
        p[..3] == [0, 0, 1]
            && match packet.header.codec {
                VideoCodec::H264 => p[3] & 31 == 5,
                VideoCodec::Hevc => matches!((p[3] >> 1) & 63, 19 | 20),
            }
    })
}

/// Host encoder. Selection and runtime fallback are centralized here so that
/// the transport can observe the actual backend after resize or device loss.
pub struct DesktopEncoder {
    active: ActiveEncoder,
    config: EncoderConfig,
    choice: BackendChoice,
    bitrate: u32,
}
impl DesktopEncoder {
    pub fn new(config: EncoderConfig) -> Result<Self> {
        let choice =
            BackendChoice::parse(&std::env::var("LOCALDESK_NVENC_BACKEND").unwrap_or_default());
        Self::open(config, choice, None)
    }
    fn open(config: EncoderConfig, choice: BackendChoice, previous: Option<&Self>) -> Result<Self> {
        Self::select(config, choice, previous, || {
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            {
                let old = previous.and_then(|p| match &p.active {
                    ActiveEncoder::Native(n) => Some(n.as_ref()),
                    _ => None,
                });
                native_nvenc::Native::create(config, old)
                    .map(|n| ActiveEncoder::Native(Box::new(n)))
            }
            #[cfg(not(all(target_pointer_width = "64", any(target_os = "linux", windows))))]
            bail!("native NVENC requires Linux or Windows 64-bit")
        })
    }
    fn select(
        config: EncoderConfig,
        choice: BackendChoice,
        previous: Option<&Self>,
        native: impl FnOnce() -> Result<ActiveEncoder>,
    ) -> Result<Self> {
        if choice != BackendChoice::Ffmpeg && config.preference != EncoderPreference::X264 {
            match native() {
                Ok(active) => {
                    return Ok(Self {
                        active,
                        config,
                        choice,
                        bitrate: config.bitrate_kbps,
                    })
                }
                Err(err) => warn!(?choice, %err, "native NVENC unavailable, using FFmpeg"),
            }
        }
        let device = previous.and_then(|p| match &p.active {
            ActiveEncoder::Ffmpeg(f) => Some(f.codec_ctx.backing()),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            _ => None,
        });
        let ff = Self::ffmpeg(config, device.unwrap_or(&EncoderDevice::default()))?;
        Ok(Self {
            active: ActiveEncoder::Ffmpeg(Box::new(ff)),
            config,
            choice,
            bitrate: config.bitrate_kbps,
        })
    }
    fn ffmpeg(config: EncoderConfig, device: &EncoderDevice) -> Result<FfmpegH264Encoder> {
        match FfmpegH264Encoder::open(config, device) {
            Err(err)
                if matches!(
                    config.preference,
                    EncoderPreference::Nvenc | EncoderPreference::HevcNvenc
                ) =>
            {
                warn!(%err, "hardware encoder unavailable, using libx264");
                FfmpegH264Encoder::new(EncoderConfig {
                    preference: EncoderPreference::X264,
                    ..config
                })
            }
            r => r,
        }
    }
    pub fn rebuild(&mut self, config: EncoderConfig) -> Result<()> {
        *self = Self::open(config, self.choice, Some(self))?;
        Ok(())
    }
    pub fn codec(&self) -> VideoCodec {
        match &self.active {
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(n) => n.codec(),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Retired(codec) => *codec,
            ActiveEncoder::Ffmpeg(f) => f.codec(),
        }
    }
    pub fn output_resolution(&self) -> (u32, u32) {
        match &self.active {
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(_) | ActiveEncoder::Retired(_) => {
                (self.config.width, self.config.height)
            }
            ActiveEncoder::Ffmpeg(f) => f.output_resolution(),
        }
    }
    pub fn backend(&self) -> CodecBackend {
        match &self.active {
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(_) => CodecBackend::NativeNvenc,
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Retired(_) => CodecBackend::Unavailable,
            ActiveEncoder::Ffmpeg(f) => f.kind.backend(),
        }
    }

    pub fn needs_drop_spacing(&self) -> bool {
        !self.supports_idr_free_reconfig() && self.codec() == VideoCodec::Hevc
    }
    #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
    fn fallback(&mut self, err: anyhow::Error) -> Result<()> {
        warn!(%err, "retiring native NVENC session, switching to FFmpeg");
        // Retire *before* opening another session. Driver errors can leave a
        // mapping or lock live, and FFmpeg may itself need the last NVENC slot.
        self.active = ActiveEncoder::Retired(self.codec());
        self.restore()
    }
    #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
    fn restore(&mut self) -> Result<()> {
        let mut f = Self::ffmpeg(self.config, &EncoderDevice::default())?;
        f.set_bitrate_kbps(self.bitrate);
        self.active = ActiveEncoder::Ffmpeg(Box::new(f));
        Ok(())
    }
    pub fn encode_shared(
        &mut self,
        frame: &Arc<CapturedFrame>,
        force: bool,
    ) -> Result<EncodedPacket> {
        match &mut self.active {
            ActiveEncoder::Ffmpeg(f) => f.encode_shared(frame, force),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(_) | ActiveEncoder::Retired(_) => {
                self.encode_captured(frame, force)
            }
        }
    }
    /// Last target accepted by this encoder, after clamping. Not measured throughput.
    pub fn accepted_bitrate_kbps(&self) -> u32 {
        self.bitrate
    }

    pub fn update_rate(&mut self, k: u32) -> Result<()> {
        let k = k.clamp(250, self.config.bitrate_kbps.max(250));
        if k == self.bitrate {
            return Ok(());
        }
        match &mut self.active {
            ActiveEncoder::Ffmpeg(f) => f.set_bitrate_kbps(k),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Retired(_) => {
                self.restore()?;
                return self.update_rate(k);
            }
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(n) => {
                if let Err(e) = n.reconfigure(k) {
                    self.fallback(e)?;
                    return self.update_rate(k);
                }
            }
        }
        self.bitrate = k;
        Ok(())
    }
}
impl VideoEncoder for DesktopEncoder {
    fn name(&self) -> &'static str {
        match &self.active {
            ActiveEncoder::Ffmpeg(f) => f.name(),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(n) => n.name(),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Retired(_) => "unavailable",
        }
    }
    fn supports_idr_free_reconfig(&self) -> bool {
        match &self.active {
            ActiveEncoder::Ffmpeg(f) => f.supports_idr_free_reconfig(),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(_) => true,
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Retired(_) => false,
        }
    }
    fn set_bitrate_kbps(&mut self, k: u32) {
        if let Err(err) = self.update_rate(k) {
            warn!(%err,"bitrate update failed")
        }
    }
    fn encode(&mut self, raw: &RawFrame, force: bool) -> Result<EncodedPacket> {
        match &mut self.active {
            ActiveEncoder::Ffmpeg(f) => f.encode(raw, force),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Retired(_) => {
                self.restore()?;
                self.encode(raw, true)
            }
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(n) => match n.cpu(raw, force, self.bitrate) {
                Ok(p) => Ok(p),
                Err(err) => {
                    self.fallback(err)?;
                    self.encode(raw, true)
                }
            },
        }
    }
    fn encode_captured(&mut self, frame: &CapturedFrame, force: bool) -> Result<EncodedPacket> {
        match &mut self.active {
            ActiveEncoder::Ffmpeg(f) => f.encode_captured(frame, force),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Retired(_) => {
                self.restore()?;
                self.encode_captured(frame, true)
            }
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(n) => match frame {
                CapturedFrame::Cpu(x) => self.encode(x, force),
                #[cfg(windows)]
                CapturedFrame::Gpu(gpu) => match n.surface(gpu, force, self.bitrate) {
                    Ok(p) => Ok(p),
                    Err(err) => {
                        self.fallback(err)?;
                        self.encode_captured(frame, true)
                    }
                },
                #[cfg(not(windows))]
                CapturedFrame::Gpu(gpu) => {
                    let _ = n;
                    self.encode(&gpu.to_cpu_raw_frame()?, force)
                }
            },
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
    kind: FfmpegEncoderKind,
    width: u32,
    height: u32,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    fps: u32,
    chroma: ChromaFormat,
    bitrate_kbps: u32,
    max_bitrate_kbps: u32,
    input_pix_fmt: ffi::AVPixelFormat,
    codec_ctx: DropOrder<AVCodecContext, EncoderDevice>,
    #[cfg(target_os = "windows")]
    d3d11_disabled: bool,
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
        Self::open(config, &EncoderDevice::default())
    }

    /// Keep the previous encoder usable if opening its replacement fails.
    pub fn rebuild(&mut self, config: EncoderConfig) -> Result<()> {
        *self = Self::open(config, self.codec_ctx.backing())?;
        Ok(())
    }

    fn open(config: EncoderConfig, device: &EncoderDevice) -> Result<Self> {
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
                hw_frames_ctx: None,
            };
            match device.open(spec) {
                Ok((ctx, device)) => {
                    opened = Some((kind, ctx, device));
                    break;
                }
                Err(err) => {
                    if candidates.len() > 1 {
                        warn!(encoder = name, error = %err, "encoder unavailable, trying next fallback");
                    }
                    last_err = Some((name, err));
                }
            }
        }
        let (kind, codec_ctx, device) = match opened {
            Some(ok) => ok,
            None => {
                let (name, err) = last_err.expect("non-empty candidate list");
                return Err(err).with_context(|| format!("open {name} encoder"));
            }
        };

        info!(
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

        let mut new_ctx = try_open_encoder_with_hw(
            self.kind,
            self.width,
            self.height,
            self.fps,
            self.bitrate_kbps,
            self.chroma,
            Some(state.hw_frames_ctx),
        )?;
        apply_bitrate_to_ctx(&mut new_ctx, self.bitrate_kbps, self.max_bitrate_kbps);

        // FFmpeg owns the AddRef transferred above. Replace the entire pair
        // so the old NVENC session closes before its D3D11 references.
        self.codec_ctx = DropOrder::new(new_ctx, EncoderDevice { d3d11: Some(state) });
        self.input_pix_fmt = ffi::AV_PIX_FMT_D3D11;

        info!(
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
        let mut new_ctx = try_open_encoder_with_hw(
            self.kind,
            self.width,
            self.height,
            self.fps,
            self.bitrate_kbps,
            self.chroma,
            None,
        )?;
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

    /// Shares matching CPU frames with NVENC. Other inputs keep their normal
    /// conversion or GPU path, including switches out of a D3D11 session.
    pub fn encode_shared(
        &mut self,
        frame: &Arc<CapturedFrame>,
        force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        if self.input_pix_fmt != ffi::AV_PIX_FMT_BGRA
            || frame.width() != self.width
            || frame.height() != self.height
            || !matches!(frame.as_ref(), CapturedFrame::Cpu(raw) if raw.format == PixelFormat::Bgra)
        {
            return self.encode_captured(frame, force_keyframe);
        }
        let mut input = shared_bgra_frame(frame)?;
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
                            warn!(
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

fn periodic_gop_frames(fps: u32) -> i32 {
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
struct EncoderDevice {
    #[cfg(windows)]
    d3d11: Option<D3D11EncoderState>,
    #[cfg(target_os = "linux")]
    cuda: Option<AVHWDeviceContext>,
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
                    Err(err) => debug!(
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

#[cfg(target_os = "windows")]
fn try_open_encoder_with_hw(
    kind: FfmpegEncoderKind,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    chroma: ChromaFormat,
    hw_frames_ctx: Option<*mut ffi::AVBufferRef>,
) -> Result<AVCodecContext> {
    EncoderOpenSpec {
        kind,
        width,
        height,
        fps,
        bitrate_kbps,
        chroma,
        hw_frames_ctx,
    }
    .open(None)
}

#[derive(Clone, Copy)]
struct EncoderOpenSpec {
    kind: FfmpegEncoderKind,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    chroma: ChromaFormat,
    hw_frames_ctx: Option<*mut ffi::AVBufferRef>,
}

impl EncoderOpenSpec {
    fn open(self, device: Option<&AVHWDeviceContext>) -> Result<AVCodecContext> {
        if self.kind.is_nvenc() {
            match try_open_encoder_with_hw_opts(self, device, true) {
                Ok(ctx) => return Ok(ctx),
                Err(err) => {
                    warn!(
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

fn checked_bgra_row_bytes(frame: &RawFrame) -> Result<usize> {
    let row_bytes = (frame.width as usize)
        .checked_mul(4)
        .ok_or_else(|| anyhow!("BGRA width overflow"))?;
    let src_stride = frame.stride as usize;
    if src_stride < row_bytes {
        bail!("BGRA stride {src_stride} smaller than row_bytes {row_bytes}");
    }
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

    Ok(row_bytes)
}

fn shared_bgra_frame(frame: &Arc<CapturedFrame>) -> Result<AVFrame> {
    let CapturedFrame::Cpu(raw) = frame.as_ref() else {
        bail!("expected a CPU frame");
    };
    anyhow::ensure!(raw.format == PixelFormat::Bgra, "expected BGRA pixels");
    checked_bgra_row_bytes(raw)?;
    let mut input = AVFrame::new();
    input.set_format(ffi::AV_PIX_FMT_BGRA);
    input.set_width(i32::try_from(raw.width)?);
    input.set_height(i32::try_from(raw.height)?);
    let stride = i32::try_from(raw.stride)?;
    let pixels = raw.data.as_ptr().cast_mut();
    let owner = Arc::into_raw(Arc::clone(frame));

    unsafe extern "C" fn release(owner: *mut c_void, _: *mut u8) {
        // SAFETY: FFmpeg calls this once when the final AVBufferRef is released.
        unsafe { drop(Arc::from_raw(owner.cast::<CapturedFrame>())) };
    }

    // SAFETY: the extra strong reference pins the Vec allocation even when the
    // codec retains the frame after send_frame. FFmpeg must copy before writing.
    unsafe {
        let buffer = ffi::av_buffer_create(
            pixels,
            raw.data.len(),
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
    Ok(input)
}

fn copy_bgra_into_avframe(frame: &RawFrame, dst: &mut AVFrame) -> Result<()> {
    let row_bytes = checked_bgra_row_bytes(frame)?;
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

fn copy_i420_into_avframe(frame: &RawFrame, dst: &mut AVFrame) -> Result<()> {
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

fn av_codec_id(codec: VideoCodec) -> ffi::AVCodecID {
    match codec {
        VideoCodec::H264 => ffi::AV_CODEC_ID_H264,
        VideoCodec::Hevc => ffi::AV_CODEC_ID_HEVC,
    }
}

fn sw_backend_name(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "h264-sw",
        VideoCodec::Hevc => "hevc-sw",
    }
}

fn hw_backend_name(codec: VideoCodec, hw_name: &str) -> &'static str {
    match (codec, hw_name) {
        (VideoCodec::H264, "cuda") => "h264-cuda",
        (VideoCodec::H264, "d3d11va") => "h264-d3d11va",
        (VideoCodec::H264, "vaapi") => "h264-vaapi",
        (VideoCodec::Hevc, "cuda") => "hevc-cuda",
        (VideoCodec::Hevc, "d3d11va") => "hevc-d3d11va",
        (VideoCodec::Hevc, "vaapi") => "hevc-vaapi",
        _ => sw_backend_name(codec),
    }
}

fn hw_decode_candidates() -> &'static [(&'static str, AVHWDeviceType, ffi::AVPixelFormat)] {
    #[cfg(target_os = "windows")]
    {
        &[
            ("cuda", ffi::AV_HWDEVICE_TYPE_CUDA, ffi::AV_PIX_FMT_CUDA),
            (
                "d3d11va",
                ffi::AV_HWDEVICE_TYPE_D3D11VA,
                ffi::AV_PIX_FMT_D3D11,
            ),
        ]
    }
    #[cfg(target_os = "linux")]
    {
        &[
            ("cuda", ffi::AV_HWDEVICE_TYPE_CUDA, ffi::AV_PIX_FMT_CUDA),
            ("vaapi", ffi::AV_HWDEVICE_TYPE_VAAPI, ffi::AV_PIX_FMT_VAAPI),
        ]
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        &[]
    }
}

struct HwFormatState {
    target_hw_fmt: ffi::AVPixelFormat,
    fell_back_to_sw: AtomicBool,
}

unsafe extern "C" fn select_hw_pix_fmt(
    ctx: *mut ffi::AVCodecContext,
    pix_fmts: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    let state_ptr = unsafe { (*ctx).opaque as *const HwFormatState };
    let target = if state_ptr.is_null() {
        ffi::AV_PIX_FMT_NONE
    } else {
        unsafe { (*state_ptr).target_hw_fmt }
    };

    let mut sw_fallback = ffi::AV_PIX_FMT_NONE;
    let mut first_non_none = ffi::AV_PIX_FMT_NONE;
    let mut p = pix_fmts;
    if !p.is_null() {
        unsafe {
            while *p != ffi::AV_PIX_FMT_NONE {
                if first_non_none == ffi::AV_PIX_FMT_NONE {
                    first_non_none = *p;
                }
                if *p == target {
                    if !state_ptr.is_null() {
                        (*state_ptr).fell_back_to_sw.store(false, Ordering::Release);
                    }
                    return *p;
                }
                if sw_fallback == ffi::AV_PIX_FMT_NONE {
                    let desc = ffi::av_pix_fmt_desc_get(*p);
                    if let Some(d) = desc.as_ref() {
                        if (d.flags & u64::from(ffi::AV_PIX_FMT_FLAG_HWACCEL)) == 0 {
                            sw_fallback = *p;
                        }
                    }
                }
                p = p.add(1);
            }
        }
    }

    if !state_ptr.is_null() && target != ffi::AV_PIX_FMT_NONE {
        unsafe {
            (*state_ptr).fell_back_to_sw.store(true, Ordering::Release);
        }
    }
    if sw_fallback != ffi::AV_PIX_FMT_NONE {
        sw_fallback
    } else {
        first_non_none
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
/// Underlying pixel format of a zero-copy NVDEC CUDA surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CudaSwPixFmt {
    Nv12,
    Yuv444p,
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
impl CudaSwPixFmt {
    fn from_ffmpeg(fmt: ffi::AVPixelFormat) -> Option<Self> {
        match fmt {
            ffi::AV_PIX_FMT_NV12 => Some(Self::Nv12),
            ffi::AV_PIX_FMT_YUV444P => Some(Self::Yuv444p),
            _ => None,
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
#[repr(C)]
struct AvCudaDeviceContext {
    cuda_ctx: *mut c_void,
    stream: *mut c_void,
    internal: *mut c_void,
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
/// Zero-copy NVDEC-decoded CUDA GPU frame keeping its ref-counted `AVFrame` alive until drop.
/// Clones retain the same immutable device buffers via av_frame_clone. The renderer
/// owns a separate reference so the caller can still download the frame on fallback.
#[derive(Clone)]
pub struct DecodedCudaFrame {
    frame: AVFrame,
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub sw_pix_fmt: CudaSwPixFmt,
    pub is_full_range: bool,
    pub cuda_ctx: *mut c_void,
    pub cuda_stream: *mut c_void,
    pub plane_ptrs: [u64; 3],
    pub plane_pitches: [usize; 3],
    pub capture_us: u64,
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
// SAFETY: `frame` owns a ref-counted FFmpeg `AVBufferRef` keeping the CUDA surfaces and
// parent `AVHWFramesContext` valid across thread moves until dropped or read on the UI thread.
unsafe impl Send for DecodedCudaFrame {}

#[cfg(any(target_os = "linux", target_os = "windows"))]
impl std::fmt::Debug for DecodedCudaFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecodedCudaFrame")
            .field("seq", &self.seq)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("sw_pix_fmt", &self.sw_pix_fmt)
            .field("is_full_range", &self.is_full_range)
            .finish()
    }
}

/// Decoded video frame returned by [`FfmpegH264Decoder::decode_frame_with_timestamps`].
#[derive(Debug)]
pub enum DecodedFrame {
    Cpu(RawFrame),
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    Cuda(DecodedCudaFrame),
}

impl DecodedFrame {
    pub fn seq(&self) -> u64 {
        match self {
            Self::Cpu(f) => f.seq,
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            Self::Cuda(f) => f.seq,
        }
    }

    pub fn width(&self) -> u32 {
        match self {
            Self::Cpu(f) => f.width,
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            Self::Cuda(f) => f.width,
        }
    }

    pub fn height(&self) -> u32 {
        match self {
            Self::Cpu(f) => f.height,
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            Self::Cuda(f) => f.height,
        }
    }

    pub fn capture_us(&self) -> u64 {
        match self {
            Self::Cpu(f) => f.capture_us,
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            Self::Cuda(f) => f.capture_us,
        }
    }

    pub fn into_recyclable_buffer(self) -> Option<Vec<u8>> {
        match self {
            Self::Cpu(f) => Some(f.data),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            Self::Cuda(_) => None,
        }
    }
}

struct DecoderSwsCache {
    sws: Option<SwsContext>,
    w: i32,
    h: i32,
    src_fmt: ffi::AVPixelFormat,
    dst_fmt: ffi::AVPixelFormat,
    full_range: bool,
}

impl DecoderSwsCache {
    fn new() -> Self {
        Self {
            sws: None,
            w: 0,
            h: 0,
            src_fmt: ffi::AV_PIX_FMT_NONE,
            dst_fmt: ffi::AV_PIX_FMT_NONE,
            full_range: false,
        }
    }

    fn get_or_init(
        &mut self,
        (w, h): (i32, i32),
        src_fmt: ffi::AVPixelFormat,
        dst_fmt: ffi::AVPixelFormat,
        is_full_range: bool,
        set_bt601_details: bool,
        label: &str,
    ) -> Result<&mut SwsContext> {
        if self.sws.is_none()
            || self.w != w
            || self.h != h
            || self.src_fmt != src_fmt
            || self.dst_fmt != dst_fmt
            || (set_bt601_details && self.full_range != is_full_range)
        {
            let mut sws = SwsContext::get_context(
                w,
                h,
                src_fmt,
                w,
                h,
                dst_fmt,
                ffi::SWS_FAST_BILINEAR as _,
                None,
                None,
                None,
            )
            .ok_or_else(|| anyhow!("failed to create {label} decoder SwsContext"))?;
            if set_bt601_details {
                // SAFETY: configure BT.601 coefficients and exact source full/limited range.
                unsafe {
                    let coeffs = ffi::sws_getCoefficients(ffi::SWS_CS_ITU601 as i32);
                    ffi::sws_setColorspaceDetails(
                        sws.as_mut_ptr(),
                        coeffs,
                        i32::from(is_full_range),
                        coeffs,
                        1,
                        0,
                        1 << 16,
                        1 << 16,
                    );
                }
            }
            self.sws = Some(sws);
            self.w = w;
            self.h = h;
            self.src_fmt = src_fmt;
            self.dst_fmt = dst_fmt;
            self.full_range = is_full_range;
        }
        self.sws
            .as_mut()
            .ok_or_else(|| anyhow!("missing cached {label} SwsContext"))
    }
}

/// Local host-call durations, not GPU engine timestamps. A transfer can also
/// wait for submitted work. Only populated for explicitly profiled decodes.
#[derive(Default, Debug)]
pub struct DecodeProfile {
    pub decoder_name: &'static str,
    pub hw_pix_fmt: Option<&'static str>,
    pub sw_pix_fmt: &'static str,
    pub convert_branch: &'static str,
    pub packet_prepare_us: u64,
    pub decode_submit_receive_us: u64,
    pub hw_download_us: u64,
    pub hw_download_retries: u32,
    pub cpu_convert_us: u64,
    pub decode_total_us: u64,
}

fn pixel_format_name(fmt: ffi::AVPixelFormat) -> &'static str {
    // SAFETY: FFmpeg returns a static descriptor name or NULL for unknown formats.
    let ptr = unsafe { ffi::av_get_pix_fmt_name(fmt) };
    if ptr.is_null() {
        return "unknown";
    }
    unsafe { CStr::from_ptr(ptr) }.to_str().unwrap_or("unknown")
}

#[inline]
fn timed<T>(counter: Option<&mut u64>, op: impl FnOnce() -> T) -> T {
    let Some(us) = counter else { return op() };
    let start = Instant::now();
    let result = op();
    *us += start.elapsed().as_micros() as u64;
    result
}

/// Low-latency FFmpeg video decoder with hardware acceleration (`CUDA`/`D3D11VA`/`VA-API`)
/// and transparent automatic fallback to single-threaded low-delay software decoding.
pub struct FfmpegH264Decoder {
    codec: VideoCodec,
    active_backend_name: &'static str,
    sw_backend_name: &'static str,
    target_hw_fmt: ffi::AVPixelFormat,
    hw_fallback_logged: bool,
    had_decoded_frame: bool,
    last_pkt_w: u32,
    last_pkt_h: u32,
    next_decode_pts: i64,
    codec_ctx: DropOrder<AVCodecContext, Option<Box<HwFormatState>>>,
    sw_frame: AVFrame,
    sw_frame_hw_fmt: ffi::AVPixelFormat,
    output: CpuFrameConverter,
}

struct CpuFrameConverter {
    recycled_bufs: Vec<Vec<u8>>,
    sws_cache: DecoderSwsCache,
    i420_frame: AVFrame,
}

// SAFETY: the decoder exclusively owns its codec and boxed callback state.
// The get_format callback accesses that state only during exclusive codec calls.
unsafe impl Send for FfmpegH264Decoder {}

struct SharedHwDevice(AVHWDeviceContext);

// SAFETY: FFmpeg `AVBufferRef` uses atomic reference counting and CUDA/VAAPI/D3D11
// `AVHWDeviceContext` instances are designed to be shared across codec contexts.
unsafe impl Send for SharedHwDevice {}
unsafe impl Sync for SharedHwDevice {}

fn shared_hw_device_ctx(
    hw_name: &'static str,
    hw_type: AVHWDeviceType,
) -> Result<AVHWDeviceContext> {
    type DeviceEntry = (&'static str, std::result::Result<SharedHwDevice, String>);
    static CACHE: OnceLock<Mutex<Vec<DeviceEntry>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    let mut guard = cache
        .lock()
        .map_err(|_| anyhow!("hwdevice cache mutex poisoned"))?;
    if let Some((_, existing)) = guard.iter().find(|(name, _)| *name == hw_name) {
        return match existing {
            Ok(dev) => Ok(dev.0.clone()),
            Err(msg) => Err(anyhow!("{msg}")),
        };
    }
    let created = AVHWDeviceContext::create(hw_type, None, None, 0)
        .map(SharedHwDevice)
        .map_err(|err| format!("create {hw_name} hwdevice context: {err}"));
    let ret = match &created {
        Ok(dev) => Ok(dev.0.clone()),
        Err(msg) => Err(anyhow!("{msg}")),
    };
    guard.push((hw_name, created));
    ret
}

/// Pre-warms the first available shared hardware decode device (`CUDA`/`D3D11VA`/`VA-API`)
/// before network handshake so first-frame decode never stalls the live receive queue.
pub fn prewarm_hw_decoder() -> Option<&'static str> {
    let started = Instant::now();
    for &(hw_name, hw_type, _target_hw_fmt) in hw_decode_candidates() {
        if shared_hw_device_ctx(hw_name, hw_type).is_ok() {
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            debug!(
                hw_backend = hw_name,
                elapsed_ms,
                "pre-warmed shared hardware decode device"
            );
            return Some(hw_name);
        }
    }
    None
}

impl FfmpegH264Decoder {
    pub fn new() -> Result<Self> {
        Self::new_for_codec(VideoCodec::H264)
    }

    pub fn new_for_codec(codec: VideoCodec) -> Result<Self> {
        let candidates = hw_decode_candidates();
        for &(hw_name, hw_type, target_hw_fmt) in candidates {
            match Self::try_open_hw(codec, hw_name, hw_type, target_hw_fmt) {
                Ok(dec) => {
                    info!(
                        ?codec,
                        decoder = dec.active_backend_name,
                        "initialized video decoder"
                    );
                    return Ok(dec);
                }
                Err(err) => {
                    warn!(
                        ?codec,
                        hw_backend = hw_name,
                        error = %err,
                        "hardware decode device unavailable; trying next backend"
                    );
                }
            }
        }

        if !candidates.is_empty() {
            warn!(
                ?codec,
                active = sw_backend_name(codec),
                "all hardware decode backends unavailable; falling back to software decoder"
            );
        }
        let dec = Self::new_software(codec)?;
        info!(
            ?codec,
            decoder = dec.active_backend_name,
            "initialized video decoder"
        );
        Ok(dec)
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    /// Returns a previously decoded output `Vec<u8>` back to the decoder pool
    /// so subsequent frames reuse its pages without kernel `mmap`/page-fault churn.
    pub fn recycle_buffer(&mut self, buf: Vec<u8>) {
        push_recycled_frame_buffer(&mut self.output.recycled_bufs, buf, 2);
    }

    fn from_ctx(
        codec: VideoCodec,
        active_backend_name: &'static str,
        target_hw_fmt: ffi::AVPixelFormat,
        codec_ctx: DropOrder<AVCodecContext, Option<Box<HwFormatState>>>,
    ) -> Self {
        Self {
            codec,
            active_backend_name,
            sw_backend_name: sw_backend_name(codec),
            target_hw_fmt,
            hw_fallback_logged: false,
            had_decoded_frame: false,
            last_pkt_w: 0,
            last_pkt_h: 0,
            next_decode_pts: 0,
            codec_ctx,
            sw_frame: AVFrame::new(),
            sw_frame_hw_fmt: ffi::AV_PIX_FMT_NONE,
            output: CpuFrameConverter::new(),
        }
    }

    fn try_open_hw(
        codec: VideoCodec,
        hw_name: &'static str,
        hw_type: AVHWDeviceType,
        target_hw_fmt: ffi::AVPixelFormat,
    ) -> Result<Self> {
        let av_codec = AVCodec::find_decoder(av_codec_id(codec))
            .ok_or_else(|| anyhow!("FFmpeg decoder for {codec:?} not found"))?;
        let hw_dev = shared_hw_device_ctx(hw_name, hw_type)?;

        let mut ctx = AVCodecContext::new(&av_codec);
        ctx.set_flags(ctx.flags | ffi::AV_CODEC_FLAG_LOW_DELAY as i32);
        let hw_state = Box::new(HwFormatState {
            target_hw_fmt,
            fell_back_to_sw: AtomicBool::new(false),
        });
        let owner = DropOrder::try_init(ctx, Some(hw_state), |ctx, state| {
            let hw = state
                .as_deref_mut()
                .context("missing decoder callback state")?;
            // SAFETY: the box has a stable address. DropOrder frees the codec
            // before its opaque callback state, even when open() fails.
            unsafe {
                ctx.deref_mut().thread_count = 1;
                ctx.deref_mut().opaque = std::ptr::from_mut(hw).cast();
            }
            ctx.set_hw_device_ctx(hw_dev);
            ctx.set_get_format(Some(select_hw_pix_fmt));
            ctx.open(None)
                .map(drop)
                .with_context(|| format!("open {codec:?} decoder with {hw_name}"))
        })?;

        Ok(Self::from_ctx(
            codec,
            hw_backend_name(codec, hw_name),
            target_hw_fmt,
            owner,
        ))
    }

    fn new_software(codec: VideoCodec) -> Result<Self> {
        let av_codec = AVCodec::find_decoder(av_codec_id(codec))
            .ok_or_else(|| anyhow!("FFmpeg software decoder for {codec:?} not found"))?;
        let mut ctx = AVCodecContext::new(&av_codec);
        ctx.set_flags(ctx.flags | ffi::AV_CODEC_FLAG_LOW_DELAY as i32);
        // SAFETY: setting `thread_count = 1` before `open()` avoids multi-frame
        // reorder/threading buffering latency.
        unsafe {
            ctx.deref_mut().thread_count = 1;
        }
        ctx.open(None)
            .with_context(|| format!("open software decoder for {codec:?}"))?;

        Ok(Self::from_ctx(
            codec,
            sw_backend_name(codec),
            ffi::AV_PIX_FMT_NONE,
            DropOrder::new(ctx, None),
        ))
    }

    fn try_decode_packet(&mut self, av_pkt: &AVPacket) -> Result<AVFrame> {
        self.codec_ctx
            .send_packet(Some(av_pkt))
            .with_context(|| format!("send packet to {:?} decoder", self.codec))?;
        self.codec_ctx
            .receive_frame()
            .with_context(|| format!("receive decoded frame from {:?} decoder", self.codec))
    }

    /// Decodes `packet` into a tightly packed `RawFrame` (`Nv12`/`I420` for 4:2:0 or `Bgra` for 4:4:4)
    /// and returns updated `FrameTimestamps` with `decode_done_us` populated.
    pub fn decode_with_timestamps(
        &mut self,
        packet: &EncodedPacket,
    ) -> Result<(RawFrame, FrameTimestamps)> {
        self.decode_cpu_with_profile(packet, None)
    }

    pub fn backend(&self) -> CodecBackend {
        if self.target_hw_fmt != ffi::AV_PIX_FMT_NONE && !self.hw_fallback_logged {
            CodecBackend::FfmpegHardware
        } else {
            CodecBackend::Software
        }
    }

    pub fn decode_cpu_with_profile(
        &mut self,
        packet: &EncodedPacket,
        profile: Option<&mut DecodeProfile>,
    ) -> Result<(RawFrame, FrameTimestamps)> {
        let (frame, ts) = self.decode_frame_with_profile(packet, false, profile)?;
        match frame {
            DecodedFrame::Cpu(raw) => Ok((raw, ts)),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            DecodedFrame::Cuda(cuda) => Ok((self.download_cuda_to_cpu(&cuda)?, ts)),
        }
    }

    /// Decodes `packet`, keeping the surface in CUDA device memory (`DecodedFrame::Cuda`)
    /// when `prefer_cuda_zero_copy` is `true` on Linux or Windows NVDEC, or falling back cleanly to CPU.
    pub fn decode_frame_with_timestamps(
        &mut self,
        packet: &EncodedPacket,
        prefer_cuda_zero_copy: bool,
    ) -> Result<(DecodedFrame, FrameTimestamps)> {
        self.decode_frame_with_profile(packet, prefer_cuda_zero_copy, None)
    }

    /// Same production path, including resolution changes and software fallback.
    pub fn decode_frame_with_profile(
        &mut self,
        packet: &EncodedPacket,
        prefer_cuda_zero_copy: bool,
        mut profile: Option<&mut DecodeProfile>,
    ) -> Result<(DecodedFrame, FrameTimestamps)> {
        let started = profile.as_deref_mut().map(|p| {
            *p = DecodeProfile::default();
            Instant::now()
        });
        if packet.payload.is_empty() {
            bail!("cannot decode empty video packet");
        }
        if packet.header.codec != self.codec {
            bail!(
                "packet codec {:?} does not match decoder codec {:?}",
                packet.header.codec,
                self.codec
            );
        }

        // Only allow mid-stream resolution rebuild on valid keyframes so corrupted/forged
        // P-frame headers cannot tear down a healthy hardware decoder context.
        if self.had_decoded_frame
            && packet.header.is_keyframe
            && packet.header.width > 0
            && packet.header.height > 0
            && (packet.header.width != self.last_pkt_w || packet.header.height != self.last_pkt_h)
        {
            let old_w = self.last_pkt_w;
            let old_h = self.last_pkt_h;
            let started = std::time::Instant::now();
            let saved_bufs = std::mem::take(&mut self.output.recycled_bufs);
            *self = Self::new_for_codec(self.codec)?;
            self.output.recycled_bufs = saved_bufs;
            info!(
                old_w,
                old_h,
                new_w = packet.header.width,
                new_h = packet.header.height,
                decoder = self.active_backend_name,
                recovery_ms = started.elapsed().as_secs_f64() * 1000.0,
                "rebuilt video decoder for stream resolution change"
            );
        }

        let prepare = profile.as_ref().map(|_| Instant::now());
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
        // Keep decoder PTS strictly positive and independent of wire `seq` so
        // `seq == (1 << 63)` never turns into `AV_NOPTS_VALUE` (`i64::MIN`).
        let dec_pts = self.next_decode_pts;
        self.next_decode_pts = (self.next_decode_pts + 1) & 0x7FFF_FFFF_FFFF_FFFF;
        av_pkt.set_pts(dec_pts);
        av_pkt.set_dts(dec_pts);
        if let (Some(p), Some(t)) = (profile.as_deref_mut(), prepare) {
            p.packet_prepare_us = t.elapsed().as_micros() as u64;
        }

        let hw_active = self.target_hw_fmt != ffi::AV_PIX_FMT_NONE && !self.hw_fallback_logged;
        let av_frame = match timed(
            profile.as_deref_mut().map(|p| &mut p.decode_submit_receive_us),
            || self.try_decode_packet(&av_pkt),
        ) {
            Ok(frame) => frame,
            Err(err) if hw_active && !self.had_decoded_frame => {
                warn!(
                    codec = ?self.codec,
                    requested = self.active_backend_name,
                    active = self.sw_backend_name,
                    error = %err,
                    "hardware decoder failed before first frame; falling back to software decoder"
                );
                *self = Self::new_software(self.codec)?;
                self.hw_fallback_logged = true;
                timed(
                    profile.as_deref_mut().map(|p| &mut p.decode_submit_receive_us),
                    || self.try_decode_packet(&av_pkt),
                )?
            }
            Err(err) => return Err(err),
        };

        #[cfg(any(target_os = "linux", target_os = "windows"))]
        if prefer_cuda_zero_copy && av_frame.format == ffi::AV_PIX_FMT_CUDA {
            if let Some(cuda_frame) = try_wrap_cuda_frame(&av_frame, &packet.header) {
                self.had_decoded_frame = true;
                self.last_pkt_w = cuda_frame.width;
                self.last_pkt_h = cuda_frame.height;
                let mut timestamps = packet.header.timestamps;
                timestamps.decode_done_us = unix_now_us();
                if let (Some(p), Some(t)) = (profile, started) {
                    p.decode_total_us = t.elapsed().as_micros() as u64;
                    p.decoder_name = self.active_backend_name;
                    p.hw_pix_fmt = Some("cuda");
                    p.sw_pix_fmt = match cuda_frame.sw_pix_fmt {
                        CudaSwPixFmt::Nv12 => "nv12",
                        CudaSwPixFmt::Yuv444p => "yuv444p",
                    };
                    p.convert_branch = "cuda_zero_copy";
                }
                return Ok((DecodedFrame::Cuda(cuda_frame), timestamps));
            }
        }
        let _ = prefer_cuda_zero_copy;

        let mut transferred_to_sw = false;
        if av_frame.format == self.target_hw_fmt && self.target_hw_fmt != ffi::AV_PIX_FMT_NONE {
            let download = profile.as_ref().map(|_| Instant::now());
            let transfer = self.transfer_hw_frame_to_sw(
                &av_frame,
                profile.as_deref_mut().map(|p| &mut p.hw_download_retries),
            );
            if let (Some(p), Some(t)) = (profile.as_deref_mut(), download) {
                p.hw_download_us = t.elapsed().as_micros() as u64;
                p.hw_pix_fmt = Some(pixel_format_name(av_frame.format));
            }
            match transfer {
                Ok(()) => transferred_to_sw = true,
                Err(err) if !self.had_decoded_frame => {
                    warn!(
                        codec = ?self.codec,
                        requested = self.active_backend_name,
                        active = self.sw_backend_name,
                        error = %err,
                        "hardware frame transfer failed; falling back to software decoder"
                    );
                    *self = Self::new_software(self.codec)?;
                    self.hw_fallback_logged = true;
                    let sw_retry = timed(
                        profile.as_deref_mut().map(|p| &mut p.decode_submit_receive_us),
                        || self.try_decode_packet(&av_pkt),
                    )?;
                    self.sw_frame = sw_retry;
                    transferred_to_sw = true;
                }
                Err(err) => {
                    return Err(err).context("transfer hardware decoded frame to system memory")
                }
            }
        } else if self.target_hw_fmt != ffi::AV_PIX_FMT_NONE && !self.hw_fallback_logged {
            let get_format_fallback = self
                .codec_ctx
                .backing()
                .as_ref()
                .is_some_and(|s| s.fell_back_to_sw.load(Ordering::Acquire));
            warn!(
                codec = ?self.codec,
                requested = self.active_backend_name,
                active = self.sw_backend_name,
                pix_fmt = av_frame.format,
                get_format_fallback,
                "hardware decoder did not produce hardware surface; fell back to software decode"
            );
            self.hw_fallback_logged = true;
            self.active_backend_name = self.sw_backend_name;
        }

        let decoded = if transferred_to_sw { &self.sw_frame } else { &av_frame };
        let (raw, branch) = timed(profile.as_deref_mut().map(|p| &mut p.cpu_convert_us), || {
            self.output.convert(decoded, packet.header.seq, packet.header.timestamps.capture_us)
        })?;
        self.had_decoded_frame = true;
        self.last_pkt_w = raw.width;
        self.last_pkt_h = raw.height;

        let mut timestamps = packet.header.timestamps;
        timestamps.decode_done_us = unix_now_us();
        if let (Some(p), Some(t)) = (profile, started) {
            p.decode_total_us = t.elapsed().as_micros() as u64;
            p.decoder_name = self.active_backend_name;
            p.sw_pix_fmt = pixel_format_name(decoded.format);
            p.convert_branch = branch;
        }
        Ok((DecodedFrame::Cpu(raw), timestamps))
    }

    fn transfer_hw_frame_to_sw(&mut self, hw_frame: &AVFrame, retries: Option<&mut u32>) -> Result<()> {
        let can_reuse = self.sw_frame_hw_fmt == hw_frame.format
            && self.sw_frame.width == hw_frame.width
            && self.sw_frame.height == hw_frame.height
            && !self.sw_frame.buf[0].is_null();
        if !can_reuse {
            // SAFETY: `sw_frame` is owned exclusively by `&mut self`; resetting it
            // when format/dimensions change lets FFmpeg allocate matching host layout.
            unsafe {
                ffi::av_frame_unref(self.sw_frame.as_mut_ptr());
            }
            self.sw_frame_hw_fmt = ffi::AV_PIX_FMT_NONE;
        }
        let mut transfer_res = self.sw_frame.hwframe_transfer_data(hw_frame);
        if transfer_res.is_err() && can_reuse {
            unsafe {
                ffi::av_frame_unref(self.sw_frame.as_mut_ptr());
            }
            self.sw_frame_hw_fmt = ffi::AV_PIX_FMT_NONE;
            if let Some(count) = retries {
                *count += 1;
            }
            transfer_res = self.sw_frame.hwframe_transfer_data(hw_frame);
        }
        transfer_res?;
        self.sw_frame_hw_fmt = hw_frame.format;
        if hw_frame.color_range != ffi::AVCOL_RANGE_UNSPECIFIED
            || self.sw_frame.color_range == ffi::AVCOL_RANGE_UNSPECIFIED
        {
            // SAFETY: `sw_frame` is uniquely owned here and valid after transfer.
            unsafe {
                self.sw_frame.deref_mut().color_range = hw_frame.color_range;
            }
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    /// Transfers a CUDA-resident decoded frame to system memory and extracts a CPU `RawFrame`.
    pub fn download_cuda_to_cpu(&mut self, cuda: &DecodedCudaFrame) -> Result<RawFrame> {
        self.transfer_hw_frame_to_sw(&cuda.frame, None)
            .context("download CUDA frame to system memory")?;
        self.output.convert(&self.sw_frame, cuda.seq, cuda.capture_us).map(|(raw, _)| raw)
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
impl DecodedCudaFrame {
    /// Recover the in-flight frame if interop fails after decode. Subsequent
    /// frames go through the decoder's cached CPU conversion path as usual.
    pub fn download_for_sdl(&self) -> Result<RawFrame> {
        let mut sw = AVFrame::new();
        sw.hwframe_transfer_data(&self.frame).context("download in-flight CUDA frame")?;
        // SAFETY: the new software frame is uniquely owned here.
        unsafe { sw.deref_mut().color_range = self.frame.color_range };
        CpuFrameConverter::new().convert(&sw, self.seq, self.capture_us).map(|(raw, _)| raw)
    }
}

impl CpuFrameConverter {
    fn new() -> Self {
        Self {
            recycled_bufs: Vec::with_capacity(2),
            sws_cache: DecoderSwsCache::new(),
            i420_frame: AVFrame::new(),
        }
    }

    fn convert(
        &mut self,
        decoded_ref: &AVFrame,
        seq: u64,
        capture_us: u64,
    ) -> Result<(RawFrame, &'static str)> {
        let width = u32::try_from(decoded_ref.width).context("invalid decoded width")?;
        let height = u32::try_from(decoded_ref.height).context("invalid decoded height")?;
        if width == 0 || height == 0 {
            bail!("decoded frame has zero dimensions {width}x{height}");
        }
        let (format, stride, data, branch) = if decoded_ref.format == ffi::AV_PIX_FMT_NV12
            && nv12_direct_enabled()
        {
            let nv12 =
                Self::extract_tight_nv12(&mut self.recycled_bufs, decoded_ref, width, height)?;
            (PixelFormat::Nv12, width, nv12, "nv12_copy")
        } else if decoded_ref.format == ffi::AV_PIX_FMT_YUV420P
            || decoded_ref.format == ffi::AV_PIX_FMT_NV12
            || decoded_ref.format == ffi::AV_PIX_FMT_YUVJ420P
        {
            let (i420, branch) = Self::extract_tight_i420(
                &mut self.sws_cache,
                &mut self.i420_frame,
                &mut self.recycled_bufs,
                decoded_ref,
                width,
                height,
            )?;
            (PixelFormat::I420, width, i420, branch)
        } else {
            let (bgra, branch) = Self::extract_tight_bgra(
                &mut self.sws_cache,
                &mut self.recycled_bufs,
                decoded_ref,
                width,
                height,
            )?;
            (PixelFormat::Bgra, width * 4, bgra, branch)
        };

        let raw = RawFrame {
            seq,
            width,
            height,
            stride,
            format,
            data,
            dirty_rects: Vec::new(),
            capture_us,
        };
        Ok((raw, branch))
    }
}

fn nv12_direct_enabled() -> bool {
    !matches!(
        std::env::var("LOCALDESK_DECODE_NV12_DIRECT")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("0" | "false" | "off" | "no")
    )
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn try_wrap_cuda_frame(av_frame: &AVFrame, header: &VideoFrameHeader) -> Option<DecodedCudaFrame> {
    if av_frame.hw_frames_ctx.is_null() || av_frame.width <= 0 || av_frame.height <= 0 {
        return None;
    }
    let width = u32::try_from(av_frame.width).ok()?;
    let height = u32::try_from(av_frame.height).ok()?;
    // SAFETY: `av_frame.hw_frames_ctx` is a live `AVBufferRef*` pointing to `AVHWFramesContext`.
    let (sw_pix_fmt, cuda_ctx, cuda_stream) = unsafe {
        let frames_ctx = ((*av_frame.hw_frames_ctx).data as *const ffi::AVHWFramesContext).as_ref()?;
        let sw_fmt = CudaSwPixFmt::from_ffmpeg(frames_ctx.sw_format)?;
        if sw_fmt == CudaSwPixFmt::Nv12 && (width % 2 != 0 || height % 2 != 0) {
            return None;
        }
        if frames_ctx.device_ctx.is_null() {
            return None;
        }
        let dev_ctx = &*frames_ctx.device_ctx;
        if dev_ctx.type_ != ffi::AV_HWDEVICE_TYPE_CUDA || dev_ctx.hwctx.is_null() {
            return None;
        }
        let cuda_hw = &*(dev_ctx.hwctx as *const AvCudaDeviceContext);
        if cuda_hw.cuda_ctx.is_null() {
            return None;
        }
        (sw_fmt, cuda_hw.cuda_ctx, cuda_hw.stream)
    };

    let plane_ptrs = [
        av_frame.data[0] as usize as u64,
        av_frame.data[1] as usize as u64,
        av_frame.data[2] as usize as u64,
    ];
    let plane_pitches = [
        usize::try_from(av_frame.linesize[0]).ok()?,
        usize::try_from(av_frame.linesize[1]).ok()?,
        usize::try_from(av_frame.linesize[2]).ok()?,
    ];
    if plane_ptrs[0] == 0 || plane_ptrs[1] == 0 {
        return None;
    }
    if plane_pitches[0] < width as usize || plane_pitches[1] < width as usize {
        return None;
    }
    if sw_pix_fmt == CudaSwPixFmt::Yuv444p
        && (plane_ptrs[2] == 0 || plane_pitches[2] < width as usize)
    {
        return None;
    }

    // SAFETY: Clone the `AVFrame` reference so the underlying CUDA surface stays pinned
    // until `DecodedCudaFrame` is dropped.
    let mut cloned = AVFrame::new();
    let rc = unsafe { ffi::av_frame_ref(cloned.as_mut_ptr(), av_frame.as_ptr()) };
    if rc < 0 {
        return None;
    }
    let is_full_range = av_frame.color_range == ffi::AVCOL_RANGE_JPEG;

    Some(DecodedCudaFrame {
        frame: cloned,
        seq: header.seq,
        width,
        height,
        sw_pix_fmt,
        is_full_range,
        cuda_ctx,
        cuda_stream,
        plane_ptrs,
        plane_pitches,
        capture_us: header.timestamps.capture_us,
    })
}

impl CpuFrameConverter {
    fn extract_tight_bgra(
        sws_cache: &mut DecoderSwsCache,
        recycled_bufs: &mut Vec<Vec<u8>>,
        src: &AVFrame,
        width: u32,
        height: u32,
    ) -> Result<(Vec<u8>, &'static str)> {
        let w = width as usize;
        let h = height as usize;
        let is_full_range = src.format == ffi::AV_PIX_FMT_YUVJ444P
            || src.color_range == ffi::AVCOL_RANGE_JPEG;
        let norm_fmt = if src.format == ffi::AV_PIX_FMT_YUVJ444P {
            ffi::AV_PIX_FMT_YUV444P
        } else {
            src.format
        };

        let row_bytes = w * 4;
        let out_len = h * row_bytes;
        let mut out = take_frame_buffer(recycled_bufs, out_len);

        if norm_fmt == ffi::AV_PIX_FMT_YUV444P
            && src.linesize[0] >= src.width
            && src.linesize[1] >= src.width
            && src.linesize[2] >= src.width
            && !src.data[0].is_null()
            && !src.data[1].is_null()
            && !src.data[2].is_null()
        {
            let y_stride = src.linesize[0] as usize;
            let u_stride = src.linesize[1] as usize;
            let v_stride = src.linesize[2] as usize;
            let plane_len = |stride: usize| if h == 0 { 0 } else { (h - 1) * stride + w };
            // SAFETY: FFmpeg guarantees valid planar Y/U/V buffers of `(h - 1) * stride + w` bytes.
            let (y_plane, u_plane, v_plane) = unsafe {
                (
                    slice::from_raw_parts(src.data[0], plane_len(y_stride)),
                    slice::from_raw_parts(src.data[1], plane_len(u_stride)),
                    slice::from_raw_parts(src.data[2], plane_len(v_stride)),
                )
            };
            let branch = yuv444p_to_bgra_bt601(
                YuvPlane { data: y_plane, stride: y_stride },
                YuvPlane { data: u_plane, stride: u_stride },
                YuvPlane { data: v_plane, stride: v_stride },
                (w, h),
                is_full_range,
                &mut out,
            );
            return Ok((out, branch));
        }

        let sws = sws_cache.get_or_init(
            (src.width, src.height),
            norm_fmt,
            ffi::AV_PIX_FMT_BGRA,
            is_full_range,
            true,
            "444->BGRA",
        )?;

        if (w * 4).is_multiple_of(32) {
            let dst_slices = [
                out.as_mut_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ];
            let dst_strides = [row_bytes as i32, 0, 0, 0];
            // SAFETY: `src` is an FFmpeg-allocated `AVFrame` and `row_bytes` is 32-byte aligned,
            // so `sws.scale` cannot overshoot `out` (length `h * row_bytes`).
            unsafe {
                sws.scale(
                    src.data.as_ptr().cast(),
                    src.linesize.as_ptr(),
                    0,
                    src.height,
                    dst_slices.as_ptr(),
                    dst_strides.as_ptr(),
                )?;
            }
        } else {
            // Unaligned width: scale into an FFmpeg-padded `AVFrame` first so SIMD `sws_scale`
            // tail writes never overflow tight heap `Vec<u8>`.
            let mut tmp_dst = AVFrame::new();
            tmp_dst.set_width(src.width);
            tmp_dst.set_height(src.height);
            tmp_dst.set_format(ffi::AV_PIX_FMT_BGRA);
            tmp_dst.get_buffer(32)?;
            sws.scale_frame(src, 0, src.height, &mut tmp_dst)?;
            unsafe {
                copy_plane_from_avframe(
                    tmp_dst.data[0],
                    tmp_dst.linesize[0] as usize,
                    row_bytes,
                    h,
                    &mut out,
                );
            }
        }
        Ok((out, "swscale_bgra"))
    }

    fn extract_tight_nv12(
        recycled_bufs: &mut Vec<Vec<u8>>,
        src: &AVFrame,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>> {
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            bail!("NV12 decoded dimensions {width}x{height} must be even");
        }
        let w = width as usize;
        let h = height as usize;
        let uv_h = h / 2;
        if src.data[0].is_null()
            || src.data[1].is_null()
            || (src.linesize[0] as usize) < w
            || (src.linesize[1] as usize) < w
        {
            bail!("invalid NV12 AVFrame planes for {w}x{h}");
        }
        let y_len = w * h;
        let total = y_len + w * uv_h;
        let mut out = take_frame_buffer(recycled_bufs, total);
        let (y_slice, uv_slice) = out.split_at_mut(y_len);
        // SAFETY: plane pointers and strides validated above.
        unsafe {
            copy_plane_from_avframe(src.data[0], src.linesize[0] as usize, w, h, y_slice);
            copy_plane_from_avframe(src.data[1], src.linesize[1] as usize, w, uv_h, uv_slice);
        }
        Ok(out)
    }

    fn extract_tight_i420(
        sws_cache: &mut DecoderSwsCache,
        i420_frame: &mut AVFrame,
        recycled_bufs: &mut Vec<Vec<u8>>,
        src: &AVFrame,
        width: u32,
        height: u32,
    ) -> Result<(Vec<u8>, &'static str)> {
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            bail!("I420 decoded dimensions {width}x{height} must be even");
        }
        let w = width as usize;
        let h = height as usize;
        let uv_w = w / 2;
        let uv_h = h / 2;
        let total = w * h + 2 * uv_w * uv_h;
        let mut out = take_frame_buffer(recycled_bufs, total);

        if src.format == ffi::AV_PIX_FMT_YUV420P || src.format == ffi::AV_PIX_FMT_YUVJ420P {
            copy_i420_from_avframe(src, w, h, &mut out);
            return Ok((out, "i420_copy"));
        }

        let need_alloc = i420_frame.width != src.width
            || i420_frame.height != src.height
            || i420_frame.format != ffi::AV_PIX_FMT_YUV420P
            || i420_frame.buf[0].is_null();
        if need_alloc {
            let mut converted = AVFrame::new();
            converted.set_width(src.width);
            converted.set_height(src.height);
            converted.set_format(ffi::AV_PIX_FMT_YUV420P);
            converted.get_buffer(32)?;
            *i420_frame = converted;
        }
        let sws = sws_cache.get_or_init(
            (src.width, src.height),
            src.format,
            ffi::AV_PIX_FMT_YUV420P,
            false,
            false,
            "nv12->I420",
        )?;

        i420_frame.make_writable()?;
        sws.scale_frame(src, 0, src.height, i420_frame)?;

        copy_i420_from_avframe(i420_frame, w, h, &mut out);
        Ok((out, "swscale_i420"))
    }
}

fn copy_i420_from_avframe(src: &AVFrame, w: usize, h: usize, out: &mut [u8]) {
    let uv_w = w / 2;
    let uv_h = h / 2;
    let (y_slice, rest) = out.split_at_mut(w * h);
    let (u_slice, v_slice) = rest.split_at_mut(uv_w * uv_h);
    unsafe {
        copy_plane_from_avframe(src.data[0], src.linesize[0] as usize, w, h, y_slice);
        copy_plane_from_avframe(src.data[1], src.linesize[1] as usize, uv_w, uv_h, u_slice);
        copy_plane_from_avframe(src.data[2], src.linesize[2] as usize, uv_w, uv_h, v_slice);
    }
}

impl VideoDecoder for FfmpegH264Decoder {
    fn name(&self) -> &'static str {
        self.active_backend_name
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
    if src_stride == row_bytes {
        let len = row_bytes * rows;
        let src = unsafe { slice::from_raw_parts(src_ptr, len) };
        dst[..len].copy_from_slice(src);
        return;
    }
    for y in 0..rows {
        let src_row = unsafe { slice::from_raw_parts(src_ptr.add(y * src_stride), row_bytes) };
        dst[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src_row);
    }
}

#[derive(Clone, Copy)]
struct CscJob {
    y_ptr: usize,
    y_stride: usize,
    u_ptr: usize,
    u_stride: usize,
    v_ptr: usize,
    v_stride: usize,
    dst_ptr: usize,
    dst_stride: usize,
    width: usize,
    height: usize,
    is_full_range: bool,
    use_avx2: bool,
}

struct CscState {
    generation: u64,
    remaining: usize,
    job: Option<CscJob>,
}

struct CscPool {
    total_workers: usize,
    call_lock: Mutex<()>,
    shared: Arc<(Mutex<CscState>, Condvar, Condvar)>,
}

struct CscWorkerDoneGuard<'a>(&'a (Mutex<CscState>, Condvar, Condvar));

impl Drop for CscWorkerDoneGuard<'_> {
    fn drop(&mut self) {
        let mut guard = match self.0 .0.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.remaining = guard.remaining.saturating_sub(1);
        if guard.remaining == 0 {
            self.0 .2.notify_one();
        }
    }
}

fn csc_pool() -> &'static CscPool {
    static POOL: OnceLock<CscPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let requested = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 4);
        let shared = Arc::new((
            Mutex::new(CscState {
                generation: 0,
                remaining: 0,
                job: None,
            }),
            Condvar::new(),
            Condvar::new(),
        ));
        let mut spawned = 0usize;
        let total_workers_cell = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        for worker_id in 1..requested {
            let shared_w = Arc::clone(&shared);
            let total_cell = Arc::clone(&total_workers_cell);
            if std::thread::Builder::new()
                .name(format!("localdesk-csc-{worker_id}"))
                .spawn(move || {
                    let mut last_gen = 0u64;
                    loop {
                        let job = {
                            let mut guard = match shared_w.0.lock() {
                                Ok(g) => g,
                                Err(p) => p.into_inner(),
                            };
                            while guard.generation == last_gen {
                                guard = match shared_w.1.wait(guard) {
                                    Ok(g) => g,
                                    Err(p) => p.into_inner(),
                                };
                            }
                            last_gen = guard.generation;
                            guard.job
                        };
                        let _done = CscWorkerDoneGuard(&shared_w);
                        if let Some(job) = job {
                            let tw = total_cell.load(Ordering::Acquire).max(1);
                            // SAFETY: caller validated buffer bounds before dispatching `job` and
                            // holds `call_lock` while workers run on disjoint output row stripes.
                            unsafe {
                                run_csc_stripe(job, worker_id, tw);
                            }
                        }
                    }
                })
                .is_ok()
            {
                spawned += 1;
            }
        }
        let total_workers = 1 + spawned;
        total_workers_cell.store(total_workers, Ordering::Release);
        CscPool {
            total_workers,
            call_lock: Mutex::new(()),
            shared,
        }
    })
}

/// SAFETY: caller must guarantee `y/u/v/dst` pointers remain valid and non-aliasing for all rows
/// up to `job.height`, and `total_workers >= 1` with disjoint `worker_id in 0..total_workers`.
unsafe fn run_csc_stripe(job: CscJob, worker_id: usize, total_workers: usize) {
    let start_row = (worker_id * job.height) / total_workers;
    let end_row = ((worker_id + 1) * job.height) / total_workers;
    let y_base = job.y_ptr as *const u8;
    let u_base = job.u_ptr as *const u8;
    let v_base = job.v_ptr as *const u8;
    let dst_base = job.dst_ptr as *mut u8;

    for row in start_row..end_row {
        let y_row = unsafe { slice::from_raw_parts(y_base.add(row * job.y_stride), job.width) };
        let u_row = unsafe { slice::from_raw_parts(u_base.add(row * job.u_stride), job.width) };
        let v_row = unsafe { slice::from_raw_parts(v_base.add(row * job.v_stride), job.width) };
        let dst_row =
            unsafe { slice::from_raw_parts_mut(dst_base.add(row * job.dst_stride), job.dst_stride) };
        #[cfg(target_arch = "x86_64")]
        if job.use_avx2 {
            // SAFETY: runtime AVX2 check passed and slices all have `width` / `dst_stride` bytes.
            unsafe {
                yuv444p_row_to_bgra_avx2(y_row, u_row, v_row, job.is_full_range, dst_row);
            }
            continue;
        }
        yuv444p_row_to_bgra_scalar(y_row, u_row, v_row, job.is_full_range, dst_row);
    }
}

#[derive(Clone, Copy)]
struct YuvPlane<'a> {
    data: &'a [u8],
    stride: usize,
}

fn yuv444p_to_bgra_bt601(
    y: YuvPlane<'_>,
    u: YuvPlane<'_>,
    v: YuvPlane<'_>,
    (width, height): (usize, usize),
    is_full_range: bool,
    out_bgra: &mut [u8],
) -> &'static str {
    if width == 0 || height == 0 {
        return "empty";
    }
    let dst_stride = width * 4;
    assert!(y.data.len() >= (height - 1) * y.stride + width);
    assert!(u.data.len() >= (height - 1) * u.stride + width);
    assert!(v.data.len() >= (height - 1) * v.stride + width);
    assert!(out_bgra.len() >= height * dst_stride);

    #[cfg(target_arch = "x86_64")]
    let use_avx2 = std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let use_avx2 = false;

    let branch = if use_avx2 && width >= 8 { "yuv444_avx2" } else { "yuv444_scalar" };
    let job = CscJob {
        y_ptr: y.data.as_ptr() as usize,
        y_stride: y.stride,
        u_ptr: u.data.as_ptr() as usize,
        u_stride: u.stride,
        v_ptr: v.data.as_ptr() as usize,
        v_stride: v.stride,
        dst_ptr: out_bgra.as_mut_ptr() as usize,
        dst_stride,
        width,
        height,
        is_full_range,
        use_avx2,
    };

    let pool = csc_pool();
    if pool.total_workers <= 1 || width * height < 262_144 || height < pool.total_workers {
        // SAFETY: slice bounds validated above and single-stripe execution owns full output slice.
        unsafe {
            run_csc_stripe(job, 0, 1);
        }
        return branch;
    }

    let _call_guard = match pool.call_lock.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    {
        let mut guard = match pool.shared.0.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.job = Some(job);
        guard.remaining = pool.total_workers - 1;
        guard.generation = guard.generation.wrapping_add(1);
    }
    pool.shared.1.notify_all();

    // SAFETY: bounds validated above; stripe 0 writes disjoint rows `[0..height/total_workers)`
    // while workers write remaining stripes and `call_lock` holds exclusive access until completion.
    unsafe {
        run_csc_stripe(job, 0, pool.total_workers);
    }

    let mut guard = match pool.shared.0.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    while guard.remaining > 0 {
        guard = match pool.shared.2.wait(guard) {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
    }
    guard.job = None;
    branch
}

fn yuv444p_row_to_bgra_scalar(
    y_row: &[u8],
    u_row: &[u8],
    v_row: &[u8],
    is_full_range: bool,
    dst_row: &mut [u8],
) {
    let width = y_row.len();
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

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn yuv444p_row_to_bgra_avx2(
    y_row: &[u8],
    u_row: &[u8],
    v_row: &[u8],
    is_full_range: bool,
    dst_row: &mut [u8],
) {
    use std::arch::x86_64::*;

    let width = y_row.len();
    debug_assert_eq!(u_row.len(), width);
    debug_assert_eq!(v_row.len(), width);
    debug_assert!(dst_row.len() >= width * 4);

    let y_ptr = y_row.as_ptr();
    let u_ptr = u_row.as_ptr();
    let v_ptr = v_row.as_ptr();
    let dst_ptr = dst_row.as_mut_ptr();

    let c_16 = _mm256_set1_epi32(16);
    let c_128 = _mm256_set1_epi32(128);
    let c_round = _mm256_set1_epi32(32768);
    let zero = _mm256_setzero_si256();
    let c_255 = _mm256_set1_epi32(255);
    let alpha = _mm256_set1_epi32(0xFF00_0000_u32 as i32);

    let (c_y, c_rv, c_gu, c_gv, c_bu) = if is_full_range {
        (
            _mm256_set1_epi32(65536),
            _mm256_set1_epi32(91881),
            _mm256_set1_epi32(22554),
            _mm256_set1_epi32(46802),
            _mm256_set1_epi32(116130),
        )
    } else {
        (
            _mm256_set1_epi32(76309),
            _mm256_set1_epi32(104597),
            _mm256_set1_epi32(25675),
            _mm256_set1_epi32(53279),
            _mm256_set1_epi32(132201),
        )
    };

    let mut x = 0usize;
    while x + 8 <= width {
        let y64 = unsafe { std::ptr::read_unaligned(y_ptr.add(x).cast::<i64>()) };
        let u64 = unsafe { std::ptr::read_unaligned(u_ptr.add(x).cast::<i64>()) };
        let v64 = unsafe { std::ptr::read_unaligned(v_ptr.add(x).cast::<i64>()) };

        let y_raw = _mm256_cvtepu8_epi32(_mm_cvtsi64_si128(y64));
        let u_raw = _mm256_cvtepu8_epi32(_mm_cvtsi64_si128(u64));
        let v_raw = _mm256_cvtepu8_epi32(_mm_cvtsi64_si128(v64));

        let y_s = if is_full_range {
            _mm256_slli_epi32::<16>(y_raw)
        } else {
            let y_adj = _mm256_max_epi32(_mm256_sub_epi32(y_raw, c_16), zero);
            _mm256_mullo_epi32(y_adj, c_y)
        };
        let d = _mm256_sub_epi32(u_raw, c_128);
        let e = _mm256_sub_epi32(v_raw, c_128);

        let y_round = _mm256_add_epi32(y_s, c_round);
        let r_acc = _mm256_add_epi32(y_round, _mm256_mullo_epi32(e, c_rv));
        let g_acc = _mm256_sub_epi32(
            _mm256_sub_epi32(y_round, _mm256_mullo_epi32(d, c_gu)),
            _mm256_mullo_epi32(e, c_gv),
        );
        let b_acc = _mm256_add_epi32(y_round, _mm256_mullo_epi32(d, c_bu));

        let r = _mm256_min_epi32(_mm256_max_epi32(_mm256_srai_epi32::<16>(r_acc), zero), c_255);
        let g = _mm256_min_epi32(_mm256_max_epi32(_mm256_srai_epi32::<16>(g_acc), zero), c_255);
        let b = _mm256_min_epi32(_mm256_max_epi32(_mm256_srai_epi32::<16>(b_acc), zero), c_255);

        let bg = _mm256_or_si256(b, _mm256_slli_epi32::<8>(g));
        let ra = _mm256_or_si256(_mm256_slli_epi32::<16>(r), alpha);
        let px = _mm256_or_si256(bg, ra);

        unsafe {
            _mm256_storeu_si256(dst_ptr.add(x * 4).cast::<__m256i>(), px);
        }
        x += 8;
    }

    if x < width {
        yuv444p_row_to_bgra_scalar(&y_row[x..], &u_row[x..], &v_row[x..], is_full_range, &mut dst_row[x * 4..]);
    }
}

/// Converts a decoded `RawFrame` (`Bgra` or `I420`) into a tightly packed
/// `PixelFormat::Bgra` buffer (`width * height * 4` bytes).
pub fn raw_frame_to_bgra(frame: &RawFrame) -> Result<Vec<u8>> {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let row_bytes = w
        .checked_mul(4)
        .ok_or_else(|| anyhow!("BGRA row_bytes overflow"))?;
    match frame.format {
        PixelFormat::Bgra => {
            let src_stride = frame.stride as usize;
            if src_stride < row_bytes {
                bail!("BGRA stride {src_stride} smaller than row_bytes {row_bytes}");
            }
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
            if !frame.width.is_multiple_of(2) || !frame.height.is_multiple_of(2) {
                bail!("I420 frame dimensions {}x{} must be even", frame.width, frame.height);
            }
            let uv_w = w / 2;
            let uv_h = h / 2;
            let y_len = w
                .checked_mul(h)
                .ok_or_else(|| anyhow!("I420 dimension overflow"))?;
            let uv_len = uv_w * uv_h;
            if frame.data.len() < y_len + 2 * uv_len {
                bail!("I420 buffer truncated");
            }
            let mut src_frame = AVFrame::new();
            src_frame.set_width(frame.width as i32);
            src_frame.set_height(frame.height as i32);
            src_frame.set_format(ffi::AV_PIX_FMT_YUV420P);
            src_frame.get_buffer(32)?;
            unsafe {
                copy_raw_plane_to_avframe(&frame.data[..y_len], w, h, src_frame.data[0], src_frame.linesize[0] as usize);
                copy_raw_plane_to_avframe(&frame.data[y_len..y_len + uv_len], uv_w, uv_h, src_frame.data[1], src_frame.linesize[1] as usize);
                copy_raw_plane_to_avframe(&frame.data[y_len + uv_len..y_len + 2 * uv_len], uv_w, uv_h, src_frame.data[2], src_frame.linesize[2] as usize);
            }
            scale_avframe_to_tight_bgra(&src_frame, w, h, row_bytes, ffi::AV_PIX_FMT_YUV420P, "I420->BGRA")
        }
        PixelFormat::Nv12 => {
            if !frame.width.is_multiple_of(2) || !frame.height.is_multiple_of(2) {
                bail!(
                    "NV12 frame dimensions {}x{} must be even",
                    frame.width,
                    frame.height
                );
            }
            let uv_h = h / 2;
            let y_len = w
                .checked_mul(h)
                .ok_or_else(|| anyhow!("NV12 dimension overflow"))?;
            let uv_len = w
                .checked_mul(uv_h)
                .ok_or_else(|| anyhow!("NV12 UV dimension overflow"))?;
            if frame.data.len() < y_len + uv_len {
                bail!("NV12 buffer truncated");
            }
            let mut src_frame = AVFrame::new();
            src_frame.set_width(frame.width as i32);
            src_frame.set_height(frame.height as i32);
            src_frame.set_format(ffi::AV_PIX_FMT_NV12);
            src_frame.get_buffer(32)?;
            unsafe {
                copy_raw_plane_to_avframe(&frame.data[..y_len], w, h, src_frame.data[0], src_frame.linesize[0] as usize);
                copy_raw_plane_to_avframe(&frame.data[y_len..y_len + uv_len], w, uv_h, src_frame.data[1], src_frame.linesize[1] as usize);
            }
            scale_avframe_to_tight_bgra(&src_frame, w, h, row_bytes, ffi::AV_PIX_FMT_NV12, "NV12->BGRA")
        }
        other => bail!("raw_frame_to_bgra does not support pixel format {other:?}"),
    }
}

unsafe fn copy_raw_plane_to_avframe(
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

fn scale_avframe_to_tight_bgra(
    src_frame: &AVFrame,
    w: usize,
    h: usize,
    row_bytes: usize,
    src_fmt: ffi::AVPixelFormat,
    label: &str,
) -> Result<Vec<u8>> {
    let mut sws = SwsContext::get_context(
        w as i32,
        h as i32,
        src_fmt,
        w as i32,
        h as i32,
        ffi::AV_PIX_FMT_BGRA,
        // Use full horizontal chroma interpolation for RGB output. The
        // reduced precision path truncates dark limited-range BT.601 values
        // even on uniform patches (e.g. YUV 36/131/126 turns into BGR 29/22/19).
        (ffi::SWS_BILINEAR | ffi::SWS_ACCURATE_RND | ffi::SWS_FULL_CHR_H_INT) as _,
        None,
        None,
        None,
    )
    .ok_or_else(|| anyhow!("failed to create {label} SwsContext"))?;
    let mut dst_frame = AVFrame::new();
    dst_frame.set_width(w as i32);
    dst_frame.set_height(h as i32);
    dst_frame.set_format(ffi::AV_PIX_FMT_BGRA);
    dst_frame.get_buffer(32)?;
    sws.scale_frame(src_frame, 0, h as i32, &mut dst_frame)?;
    let mut out = vec![0u8; h * row_bytes];
    unsafe {
        copy_plane_from_avframe(
            dst_frame.data[0],
            dst_frame.linesize[0] as usize,
            row_bytes,
            h,
            &mut out,
        );
    }
    Ok(out)
}

/// Lists available hardware/software video encoder names compiled into the linked FFmpeg library.
pub fn available_h264_encoders() -> Vec<String> {
    let candidates = ["hevc_nvenc", "h264_nvenc", "h264_vaapi", "h264_qsv", "libx264"];
    candidates
        .iter()
        .filter_map(|&name| {
            let cname = CString::new(name).ok()?;
            AVCodec::find_encoder_by_name(&cname as &CStr).map(|_| name.to_string())
        })
        .collect()
}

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

#[cfg(test)]
mod decoder_fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_core::{ScreenCapturer, SyntheticCapturer};

    use super::decoder_fixture::{software, HardwareDecoders, TestDecoder};

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run in isolation with CUDA_VISIBLE_DEVICES=-1"]
    fn auto_without_cuda_uses_software() -> Result<()> {
        assert_eq!(std::env::var("CUDA_VISIBLE_DEVICES")?, "-1");
        let mut enc = DesktopEncoder::new(EncoderConfig {
            width: 320,
            height: 180,
            fps: 60,
            bitrate_kbps: 2000,
            preference: EncoderPreference::Auto,
            chroma: ChromaFormat::Yuv444,
        })?;
        assert_eq!(enc.name(), "libx264");
        assert!(!enc.supports_idr_free_reconfig());
        let frame = RawFrame {
            width: 320,
            height: 180,
            stride: 1280,
            seq: 0,
            capture_us: 0,
            format: PixelFormat::Bgra,
            data: vec![0; 320 * 180 * 4],
            dirty_rects: Vec::new(),
        };
        assert!(enc.encode(&frame, false)?.header.is_keyframe);
        Ok(())
    }

    #[test]
    fn backend_names_match_runtime_capabilities() {
        use FfmpegEncoderKind::{Nvenc, X264};
        for kind in [Nvenc(VideoCodec::H264), Nvenc(VideoCodec::Hevc), X264] {
            assert_eq!(kind.backend(), CodecBackend::from_encoder_name(kind.name()));
        }
        for codec in ["h264", "hevc"] {
            let native = CodecBackend::from_encoder_name(&format!("native_{codec}_nvenc"));
            assert!(native.is_native() && native.is_hardware());
            for api in ["nvenc", "vaapi", "amf", "qsv", "videotoolbox"] {
                let enc = CodecBackend::from_encoder_name(&format!("{codec}_{api}"));
                assert!(enc.is_hardware() && !enc.is_native());
            }
            for api in ["cuda", "d3d11va", "vaapi", "videotoolbox", "qsv"] {
                let dec = CodecBackend::from_decoder_name(&format!("{codec}-{api}"));
                assert!(dec.is_hardware() && !dec.is_native());
            }
            assert_eq!(
                CodecBackend::from_decoder_name(&format!("{codec}-sw")),
                CodecBackend::Software
            );
        }
        for sw in ["libx264", "libx265"] {
            assert_eq!(CodecBackend::from_encoder_name(sw), CodecBackend::Software);
        }
        for name in ["unknown", "", "not_nvenc", "libx265-cuda"] {
            assert_eq!(
                CodecBackend::from_encoder_name(name),
                CodecBackend::Unavailable
            );
            assert_eq!(
                CodecBackend::from_decoder_name(name),
                CodecBackend::Unavailable
            );
        }
    }

    #[test]
    fn nvenc_backend_choices() {
        for (input, expected) in [
            ("", BackendChoice::Auto),
            ("auto", BackendChoice::Auto),
            (" Native ", BackendChoice::Native),
            ("FFMPEG", BackendChoice::Ffmpeg),
            ("unknown", BackendChoice::Auto),
        ] {
            assert_eq!(BackendChoice::parse(input), expected);
        }
    }

    #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
    #[test]
    #[ignore = "requires NVENC/NVDEC, measures both codecs on 1080p BGRA"]
    fn native_hardware() -> Result<()> {
        use localdesk_core::{evaluate_bgra_quality, FineTextCapturer, ScreenCapturer};
        let fixture = HardwareDecoders::acquire();
        let mut quality = Vec::new();
        for chroma in [ChromaFormat::Yuv444, ChromaFormat::Yuv420] {
            let cfg = EncoderConfig {
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate_kbps: 12000,
                chroma,
                preference: EncoderPreference::Auto,
            };
            let mut enc = DesktopEncoder::open(cfg, BackendChoice::Native, None)?;
            let hevc = chroma == ChromaFormat::Yuv444;
            assert!(enc.supports_idr_free_reconfig());
            assert!(!enc.needs_drop_spacing());
            assert_eq!(
                enc.codec(),
                if hevc {
                    VideoCodec::Hevc
                } else {
                    VideoCodec::H264
                }
            );
            let mut dec = fixture.open(enc.codec())?;
            let mut src = FineTextCapturer::new(1920, 1080);
            let mut x = src.next_frame()?.unwrap();
            let mut sizes = [0usize; 6];
            let mut times = vec![];
            for (step, k) in [12000, 8400, 5880, 4116, 2000, 12000]
                .into_iter()
                .enumerate()
            {
                if step > 0 {
                    enc.update_rate(k)?
                }
                let mut peak = 0;
                for i in 0..90 {
                    let seq = 90 * step + i;
                    x.seq = seq as u64;
                    x.capture_us = unix_now_us();
                    // Same 512 x 288 animated region at each step, matching the M2-a workload.
                    let mut seed = 0x71417u32.wrapping_mul(1 + i as u32);
                    for y in (0..288).step_by(8) {
                        for bx in (0..512).step_by(8) {
                            seed ^= seed << 13;
                            seed ^= seed >> 17;
                            seed ^= seed << 5;
                            let a = (seed >> 24) as u8;
                            let b = (seed >> 16) as u8;
                            for j in y..y + 8 {
                                let start = (j * 1920 + bx) * 4;
                                for (col, pix) in
                                    x.data[start..start + 32].as_chunks_mut::<4>().0.iter_mut().enumerate()
                                {
                                    let g = if (col + j) % 8 < 4 { a } else { b };
                                    pix.copy_from_slice(&[g, g, g, 255])
                                }
                            }
                        }
                    }
                    let t = Instant::now();
                    let pkt = enc.encode(&x, false)?;
                    if seq >= 30 {
                        times.push(t.elapsed().as_micros())
                    }
                    assert!(enc.supports_idr_free_reconfig());
                    let idr = annex_b_has_idr(&pkt);
                    assert_eq!(idr, seq == 0, "extra IDR at {seq}");
                    assert_eq!(pkt.header.is_keyframe, idr);
                    sizes[step] += pkt.payload.len();
                    peak = peak.max(pkt.payload.len());
                    let raw = dec.decode(&pkt)?;
                    assert_eq!(dec.name(), if hevc { "hevc-cuda" } else { "h264-cuda" });
                    assert_eq!(raw.seq, x.seq);
                    dec.recycle_buffer(raw.data);
                }
                eprintln!(
                    "{} {k} kbps avg={} peak={peak}",
                    enc.name(),
                    sizes[step] / 90
                );
            }
            times.sort_unstable();
            eprintln!(
                "{} decoded=540 extra_idr=0 reduction={:.2}% encode p50/p95 us={}/{}",
                enc.name(),
                100. - 100. * sizes[4] as f64 / sizes[0] as f64,
                times[254],
                times[484]
            );
            assert!(sizes[4] * 100 <= sizes[0] * 40);
            // Check recovery on the same reference chain, before the GOP
            // boundary and before any resize or explicit keyframe request.
            for seq in 540..585 {
                let mut frame = src.next_frame()?.unwrap();
                frame.seq = seq;
                let pkt = enc.encode(&frame, false)?;
                assert!(!annex_b_has_idr(&pkt) && !pkt.header.is_keyframe && enc.supports_idr_free_reconfig());
                let raw = dec.decode(&pkt)?;
                assert_eq!(dec.name(), if hevc { "hevc-cuda" } else { "h264-cuda" });
                if seq == 584 {
                    let q =
                        evaluate_bgra_quality(&frame.data, &raw_frame_to_bgra(&raw)?, 1920, 1080)
                            .ssim_luma;
                    eprintln!("{} pre-resize FineText SSIM={q:.8}", enc.name());
                    quality.push(q);
                }
                dec.recycle_buffer(raw.data);
            }
            for (width, height) in [(1280, 720), (1920, 1080)] {
                let start = Instant::now();
                enc.rebuild(EncoderConfig {
                    width,
                    height,
                    ..cfg
                })?;
                let mut fine = FineTextCapturer::new(width, height);
                for i in 0..12 {
                    let mut frame = fine.next_frame()?.unwrap();
                    frame.seq += 540;
                    let pkt = enc.encode(&frame, i == 6)?;
                    assert!(enc.supports_idr_free_reconfig());
                    assert_eq!(annex_b_has_idr(&pkt), i == 0 || i == 6);
                    assert_eq!(pkt.header.is_keyframe, i == 0 || i == 6);
                    let raw = dec.decode(&pkt)?;
                    assert_eq!((raw.width, raw.height), (width, height));
                    if i == 0 {
                        eprintln!(
                            "{} resize {}x{} through decode {:?}",
                            enc.name(),
                            width,
                            height,
                            start.elapsed()
                        )
                    }
                    if i == 11 && width == 1920 {
                        let q = evaluate_bgra_quality(
                            &frame.data,
                            &raw_frame_to_bgra(&raw)?,
                            width,
                            height,
                        )
                        .ssim_luma;
                        eprintln!("{} FineText SSIM={q:.8}", enc.name());
                        quality.push(q);
                    }
                    dec.recycle_buffer(raw.data);
                }
            }
        }
        assert_eq!(quality.len(), 4);
        assert!(quality.iter().all(|q| *q >= 0.999), "{quality:?}");
        Ok(())
    }

    #[test]
    fn nv12_dark_neutrals_follow_limited_bt601() -> Result<()> {
        let mut data = vec![36; 32 * 32];
        data.extend([131, 126].repeat(16 * 16));
        let raw = RawFrame {
            width: 32,
            height: 32,
            stride: 32,
            seq: 0,
            capture_us: 0,
            format: PixelFormat::Nv12,
            data,
            dirty_rects: vec![],
        };
        // Limited-range BT.601, rounded independently of the scaler.
        let pixel = [29u8, 24, 20, 255];
        for p in raw_frame_to_bgra(&raw)?.as_chunks::<4>().0 {
            assert!(p.iter().zip(pixel).all(|(&a, b)| a.abs_diff(b) <= 1));
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn cuda_interop_accepts_only_8_bit_nv12_and_yuv444p() {
        assert_eq!(CudaSwPixFmt::from_ffmpeg(ffi::AV_PIX_FMT_NV12), Some(CudaSwPixFmt::Nv12));
        assert_eq!(CudaSwPixFmt::from_ffmpeg(ffi::AV_PIX_FMT_YUV444P), Some(CudaSwPixFmt::Yuv444p));
        for fmt in [ffi::AV_PIX_FMT_P010LE, ffi::AV_PIX_FMT_YUV444P10LE,
                    ffi::AV_PIX_FMT_YUV444P16LE, ffi::AV_PIX_FMT_YUV420P] {
            assert_eq!(CudaSwPixFmt::from_ffmpeg(fmt), None);
        }
    }

    #[test]
    fn decode_profile_software_reports_real_conversion_and_preserves_pixels() -> Result<()> {
        for chroma in [ChromaFormat::Yuv420, ChromaFormat::Yuv444] {
            let mut capture = SyntheticCapturer::new(320, 192);
            let mut enc = FfmpegH264Encoder::new(EncoderConfig {
                width: 320,
                height: 192,
                fps: 60,
                bitrate_kbps: 1200,
                preference: EncoderPreference::X264,
                chroma,
            })?;
            let packet = enc.encode(&capture.next_frame()?.unwrap(), true)?;
            let mut plain = software(VideoCodec::H264)?;
            let mut measured = software(VideoCodec::H264)?;
            let (expected, _) = plain.decode_with_timestamps(&packet)?;
            let mut sample = DecodeProfile {
                hw_download_retries: 7,
                hw_download_us: 42,
                ..Default::default()
            };
            let (raw, ts) = measured.decode_cpu_with_profile(&packet, Some(&mut sample))?;
            assert_eq!(raw.data, expected.data);
            assert_eq!(raw.format, expected.format);
            assert_eq!(ts.recv_us, packet.header.timestamps.recv_us);
            assert_eq!(sample.decoder_name, "h264-sw");
            assert_eq!(sample.hw_pix_fmt, None);
            assert_eq!((sample.hw_download_us, sample.hw_download_retries), (0, 0));
            assert!(sample.decode_total_us >= sample.packet_prepare_us
                + sample.decode_submit_receive_us + sample.cpu_convert_us);
            match chroma {
                ChromaFormat::Yuv420 => {
                    assert_eq!(sample.sw_pix_fmt, "yuv420p");
                    assert_eq!(sample.convert_branch, "i420_copy");
                }
                ChromaFormat::Yuv444 => {
                    assert_eq!(sample.sw_pix_fmt, "yuv444p");
                    #[cfg(target_arch = "x86_64")]
                    let avx2 = std::arch::is_x86_feature_detected!("avx2");
                    #[cfg(not(target_arch = "x86_64"))]
                    let avx2 = false;
                    assert_eq!(sample.convert_branch, if avx2 { "yuv444_avx2" } else { "yuv444_scalar" });
                }
            }
        }
        Ok(())
    }

    #[test]
    fn x264_encode_decode_30_frames() {
        let fixture = HardwareDecoders::acquire();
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
        let mut dec = fixture.open(VideoCodec::H264).expect("init H.264 decoder");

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
            assert!(
                matches!(decoded.format, PixelFormat::I420 | PixelFormat::Nv12),
                "unexpected 4:2:0 decoded format {:?}",
                decoded.format
            );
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
        let fixture = HardwareDecoders::acquire();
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
        let mut dec = fixture.open(VideoCodec::H264).expect("init H.264 decoder");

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
        let fixture = HardwareDecoders::acquire();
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
            let mut dec = fixture.open(enc.codec()).expect("init decoder");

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
        yuv444p_to_bgra_bt601(
            YuvPlane { data: &y, stride: 5 },
            YuvPlane { data: &u, stride: 5 },
            YuvPlane { data: &v, stride: 5 },
            (5, 1),
            false,
            &mut bgra,
        );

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

    #[test]
    fn yuv444p_to_bgra_avx2_matches_scalar_exact() {
        for (w, h, y_stride, u_stride, v_stride) in [(37usize, 5usize, 48usize, 40usize, 44usize), (640, 420, 640, 640, 640)] {
            let mut y = vec![0u8; h * y_stride];
            let mut u = vec![0u8; h * u_stride];
            let mut v = vec![0u8; h * v_stride];
            for r in 0..h {
                for x in 0..w {
                    y[r * y_stride + x] = ((r * 31 + x * 17) % 256) as u8;
                    u[r * u_stride + x] = ((r * 13 + x * 53 + 7) % 256) as u8;
                    v[r * v_stride + x] = ((r * 47 + x * 29 + 19) % 256) as u8;
                }
            }
            for is_full_range in [false, true] {
                let mut expected = vec![0u8; w * h * 4];
                for r in 0..h {
                    yuv444p_row_to_bgra_scalar(
                        &y[r * y_stride..r * y_stride + w],
                        &u[r * u_stride..r * u_stride + w],
                        &v[r * v_stride..r * v_stride + w],
                        is_full_range,
                        &mut expected[r * w * 4..(r + 1) * w * 4],
                    );
                }
                let mut actual = vec![0u8; w * h * 4];
                yuv444p_to_bgra_bt601(
                    YuvPlane { data: &y, stride: y_stride },
                    YuvPlane { data: &u, stride: u_stride },
                    YuvPlane { data: &v, stride: v_stride },
                    (w, h),
                    is_full_range,
                    &mut actual,
                );
                assert_eq!(actual, expected, "mismatch for {w}x{h} full_range={is_full_range}");
            }
        }
    }

    #[test]
    fn hevc_nvenc_444_roundtrip_and_decode_latency() {
        let fixture = HardwareDecoders::acquire();
        if !available_h264_encoders().iter().any(|n| n == "hevc_nvenc") {
            return;
        }
        let mut cap = SyntheticCapturer::new(1920, 1080);
        let Ok(mut enc) = FfmpegH264Encoder::new(EncoderConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 12000,
            preference: EncoderPreference::HevcNvenc,
            chroma: ChromaFormat::Yuv444,
        }) else {
            return;
        };
        let mut dec = fixture.open(VideoCodec::Hevc)
            .expect("init HEVC decoder");
        assert_eq!(enc.codec(), VideoCodec::Hevc);
        assert_eq!(dec.codec(), VideoCodec::Hevc);

        for _ in 0..35 {
            let raw = cap.next_frame().unwrap().unwrap();
            let pkt = enc.encode(&raw, false).expect("encode HEVC 444 frame");
            assert_eq!(pkt.header.codec, VideoCodec::Hevc);
            assert_eq!(pkt.header.chroma, ChromaFormat::Yuv444);
            let decoded = dec.decode(&pkt).expect("decode HEVC 444 frame");
            assert_eq!(decoded.width, 1920);
            assert_eq!(decoded.height, 1080);
            assert_eq!(decoded.format, PixelFormat::Bgra);
            dec.recycle_buffer(decoded.data);
        }
    }

    #[test]
    fn hevc_and_h264_decoder_handles_midstream_resolution_change() {
        let fixture = HardwareDecoders::acquire();
        for (pref, chroma) in [
            (EncoderPreference::Auto, ChromaFormat::Yuv444),
            (EncoderPreference::X264, ChromaFormat::Yuv420),
        ] {
            let mut dec: Option<TestDecoder<'_>> = None;
            for (w, h) in [(640u32, 360u32), (960u32, 540u32), (640u32, 360u32)] {
                let mut cap = SyntheticCapturer::new(w, h);
                let mut enc = FfmpegH264Encoder::new(EncoderConfig {
                    width: w,
                    height: h,
                    fps: 60,
                    bitrate_kbps: 6000,
                    preference: pref,
                    chroma,
                })
                .expect("init encoder for dynamic resolution test");
                let decoder = dec.get_or_insert_with(|| {
                    fixture.open(enc.codec()).expect("init decoder")
                });
                for _ in 0..5 {
                    let raw = cap.next_frame().unwrap().unwrap();
                    let pkt = enc.encode(&raw, false).expect("encode frame");
                    let decoded = decoder.decode(&pkt).expect("decode midstream resized frame");
                    assert_eq!(decoded.width, w);
                    assert_eq!(decoded.height, h);
                    decoder.recycle_buffer(decoded.data);
                }
            }
        }
    }

    #[test]
    fn encoder_open_returns_ffmpeg_error_when_options_were_consumed() {
        // Odd width in 4:2:0 reaches libx264's validation after FFmpeg parses options.
        let spec = EncoderOpenSpec {
            kind: FfmpegEncoderKind::X264,
            width: 641,
            height: 360,
            fps: 60,
            bitrate_kbps: 4000,
            chroma: ChromaFormat::Yuv420,
            hw_frames_ctx: None,
        };
        let Err(err) = spec.open(None) else {
            panic!("libx264 must reject odd width");
        };
        assert!(matches!(
            err.downcast_ref::<RsmpegError>(),
            Some(RsmpegError::AVError(_))
        ));
        let valid = EncoderOpenSpec { width: 640, ..spec };
        valid
            .open(None)
            .expect("opening a fresh context must still work");
    }

    #[test]
    fn failed_rebuild_preserves_the_running_encoder() {
        let config = EncoderConfig {
            width: 640,
            height: 360,
            fps: 60,
            bitrate_kbps: 4000,
            preference: EncoderPreference::X264,
            chroma: ChromaFormat::Yuv420,
        };
        let mut encoder = FfmpegH264Encoder::new(config).unwrap();
        let mut source = SyntheticCapturer::new(config.width, config.height);
        let first = source.next_frame().unwrap().unwrap();
        encoder.encode(&first, true).unwrap();
        let too_small = EncoderConfig {
            width: 64,
            height: 64,
            preference: EncoderPreference::Nvenc,
            ..config
        };
        assert!(encoder.rebuild(too_small).is_err());
        assert_eq!(encoder.output_resolution(), (640, 360));
        let next = source.next_frame().unwrap().unwrap();
        let packet = encoder.encode(&next, true).unwrap();
        assert!(packet.header.is_keyframe);
        assert_eq!((packet.header.width, packet.header.height), (640, 360));

        encoder
            .rebuild(EncoderConfig {
                preference: EncoderPreference::Auto,
                ..too_small
            })
            .unwrap();
        assert_eq!(encoder.name(), "libx264");
        assert_eq!(encoder.output_resolution(), (64, 64));
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux CUDA and H.264/HEVC NVENC"]
    fn nvenc_rebuild_reuses_only_its_own_cuda_device() {
        for (preference, chroma) in [
            (EncoderPreference::Nvenc, ChromaFormat::Yuv420),
            (EncoderPreference::HevcNvenc, ChromaFormat::Yuv444),
        ] {
            let config = EncoderConfig {
                width: 640,
                height: 360,
                fps: 60,
                bitrate_kbps: 4000,
                preference,
                chroma,
            };
            let mut encoder = FfmpegH264Encoder::new(config).unwrap();
            let device = encoder.codec_ctx.backing().cuda.as_ref().unwrap().clone();
            for (width, height) in [(960, 540), (640, 360)] {
                encoder
                    .rebuild(EncoderConfig {
                        width,
                        height,
                        ..config
                    })
                    .unwrap();
                assert!(!encoder.codec_ctx.hw_device_ctx.is_null());
                assert_eq!(
                    encoder.codec_ctx.backing().cuda.as_ref().unwrap().data,
                    device.data
                );
                let mut source = SyntheticCapturer::new(width, height);
                let frame = source.next_frame().unwrap().unwrap();
                let packet = encoder.encode(&frame, true).unwrap();
                assert!(packet.header.is_keyframe);
                assert_eq!((packet.header.width, packet.header.height), (width, height));
            }
            drop(encoder);
            assert_eq!(device.get_ref_count(), 1);
            let mut other = FfmpegH264Encoder::new(config).unwrap();
            assert_ne!(
                other.codec_ctx.backing().cuda.as_ref().unwrap().data,
                device.data
            );
            other
                .rebuild(EncoderConfig {
                    preference: EncoderPreference::X264,
                    ..config
                })
                .unwrap();
            assert!(other.codec_ctx.backing().cuda.is_none());
        }
    }

    #[test]
    fn prewarm_hw_decoder_is_idempotent() {
        let fixture = HardwareDecoders::acquire();
        assert_eq!(fixture.prewarm(), fixture.prewarm());
    }

    #[test]
    fn encoder_dynamic_bitrate_reconfig_reduces_output_size() {
        let fixture = HardwareDecoders::acquire();
        let mut prefs = vec![EncoderPreference::X264];
        if available_h264_encoders().iter().any(|n| n == "hevc_nvenc") {
            prefs.insert(0, EncoderPreference::Auto);
        }

        let w = 1280u32;
        let h = 720u32;
        let stride = w * 4;
        let make_frame = |seq: u64| {
            let mut data = vec![0u8; (stride * h) as usize];
            for y in 0..h as usize {
                let sy = y.wrapping_add((seq as usize) * 7);
                let by = sy >> 4;
                for x in 0..w as usize {
                    let idx = y * (stride as usize) + x * 4;
                    let sx = x.wrapping_add((seq as usize) * 11);
                    let bx = sx >> 4;
                    let tile = ((bx.wrapping_mul(37) ^ by.wrapping_mul(73))
                        .wrapping_add((seq as usize) * 3))
                        & 0xff;
                    let r = (tile.wrapping_add((sx & 15) * 6)) as u8;
                    let g = ((tile ^ 0x5a).wrapping_add((sy & 15) * 6)) as u8;
                    let b = (((bx.wrapping_add(by)) * 29).wrapping_add((sx ^ sy) & 31)) as u8;
                    data[idx] = b;
                    data[idx + 1] = g;
                    data[idx + 2] = r;
                    data[idx + 3] = 255;
                }
            }
            RawFrame {
                seq,
                width: w,
                height: h,
                stride,
                format: PixelFormat::Bgra,
                data,
                dirty_rects: Vec::new(),
                capture_us: seq * 16_667,
            }
        };

        for pref in prefs {
            let Ok(mut enc) = FfmpegH264Encoder::new(EncoderConfig {
                width: w,
                height: h,
                fps: 60,
                bitrate_kbps: 12_000,
                preference: pref,
                chroma: ChromaFormat::Yuv444,
            }) else {
                continue;
            };
            let mut dec = fixture.open(enc.codec()).expect("init decoder");

            let mut high_bytes = 0usize;
            for seq in 0..30u64 {
                let pkt = enc.encode(&make_frame(seq), false).expect("encode high bitrate");
                if seq > 0 {
                    high_bytes += pkt.payload.len();
                }
                let d = dec.decode(&pkt).expect("decode high");
                dec.recycle_buffer(d.data);
            }
            let high_avg = high_bytes / 29;

            enc.set_bitrate_kbps(1_500);
            let mut low_bytes = 0usize;
            for i in 0..40u64 {
                let pkt = enc
                    .encode(&make_frame(30 + i), false)
                    .expect("encode throttled bitrate");
                if i >= 10 {
                    low_bytes += pkt.payload.len();
                }
                let d = dec.decode(&pkt).expect("decode throttled");
                dec.recycle_buffer(d.data);
            }
            let low_avg = low_bytes / 30;

            eprintln!(
                "ABR_RECONFIG_TEST backend={} high_avg_bytes={} low_avg_bytes={}",
                enc.name(),
                high_avg,
                low_avg
            );
            assert!(
                low_avg * 100 < high_avg * 70,
                "expected >=30% bitrate reduction on {} (high_avg={}, low_avg={})",
                enc.name(),
                high_avg,
                low_avg
            );

            enc.set_bitrate_kbps(12_000);
            for i in 0..20u64 {
                let pkt = enc
                    .encode(&make_frame(70 + i), false)
                    .expect("encode recovered bitrate");
                let d = dec.decode(&pkt).expect("decode recovered");
                assert_eq!((d.width, d.height), (w, h));
                dec.recycle_buffer(d.data);
            }
        }
    }

    #[test]
    #[ignore = "benchmark"]
    fn bench_nvenc_idr_and_csc_honest() {
        let w = 1280u32;
        let h = 720u32;
        let stride = w * 4;
        let make_frame = |seq: u64| {
            let mut data = vec![0u8; (stride * h) as usize];
            for y in 0..h as usize {
                let sy = y.wrapping_add((seq as usize) * 7);
                let by = sy >> 4;
                for x in 0..w as usize {
                    let idx = y * (stride as usize) + x * 4;
                    let sx = x.wrapping_add((seq as usize) * 11);
                    let bx = sx >> 4;
                    let tile = ((bx.wrapping_mul(37) ^ by.wrapping_mul(73))
                        .wrapping_add((seq as usize) * 3))
                        & 0xff;
                    data[idx] = (((bx + by) * 29) + ((sx ^ sy) & 31)) as u8;
                    data[idx + 1] = ((tile ^ 0x5a) + (sy & 15) * 6) as u8;
                    data[idx + 2] = (tile + (sx & 15) * 6) as u8;
                    data[idx + 3] = 255;
                }
            }
            RawFrame {
                seq,
                width: w,
                height: h,
                stride,
                format: PixelFormat::Bgra,
                data,
                dirty_rects: Vec::new(),
                capture_us: seq * 16_667,
            }
        };

        if available_h264_encoders().iter().any(|n| n == "hevc_nvenc") {
            let mut enc = FfmpegH264Encoder::new(EncoderConfig {
                width: w,
                height: h,
                fps: 60,
                bitrate_kbps: 12_000,
                preference: EncoderPreference::HevcNvenc,
                chroma: ChromaFormat::Yuv444,
            })
            .expect("hevc_nvenc");
            let mut high_bytes = 0usize;
            for seq in 0..25u64 {
                let pkt = enc.encode(&make_frame(seq), false).unwrap();
                if seq > 0 {
                    high_bytes += pkt.payload.len();
                }
            }
            let mut idrs = 0usize;
            for (si, &kbps) in [10200u32, 8670, 7370, 1500].iter().enumerate() {
                enc.set_bitrate_kbps(kbps);
                for j in 0..3u64 {
                    if enc
                        .encode(&make_frame(25 + (si as u64) * 3 + j), false)
                        .unwrap()
                        .header
                        .is_keyframe
                    {
                        idrs += 1;
                    }
                }
            }
            let mut low_bytes = 0usize;
            for i in 0..25u64 {
                let pkt = enc.encode(&make_frame(40 + i), false).unwrap();
                low_bytes += pkt.payload.len();
            }
            println!(
                "NVENC_PROBE_CURRENT: idrs={idrs}/12f high_avg={}B low_avg={}B",
                high_bytes / 24,
                low_bytes / 25
            );
        }

        let (cw, ch) = (1920usize, 1080usize);
        let y: Vec<u8> = (0..cw * ch).map(|i| ((i.wrapping_mul(37) ^ (i >> 7)) & 0xff) as u8).collect();
        let u: Vec<u8> = (0..cw * ch).map(|i| ((i.wrapping_mul(73) ^ (i >> 5)) & 0xff) as u8).collect();
        let v: Vec<u8> = (0..cw * ch).map(|i| ((i.wrapping_mul(109) ^ (i >> 3)) & 0xff) as u8).collect();
        let mut out_test = vec![0u8; cw * ch * 4];
        let mut trials = Vec::with_capacity(20);
        for tr in 0..23usize {
            let t0 = Instant::now();
            for _ in 0..10 {
                yuv444p_to_bgra_bt601(
                    YuvPlane { data: std::hint::black_box(&y), stride: cw },
                    YuvPlane { data: std::hint::black_box(&u), stride: cw },
                    YuvPlane { data: std::hint::black_box(&v), stride: cw },
                    (cw, ch),
                    false,
                    std::hint::black_box(&mut out_test),
                );
            }
            let ms = t0.elapsed().as_secs_f64() * 1000.0 / 10.0;
            std::hint::black_box(out_test[0]);
            if tr >= 3 {
                trials.push(ms);
            }
        }
        trials.sort_by(|a, b| a.total_cmp(b));
        let n = trials.len();
        let med = 0.5 * (trials[n / 2 - 1] + trials[n / 2]);
        let mean = trials.iter().sum::<f64>() / (n as f64);
        println!(
            "CSC_1080P_HONEST (4-thread AVX2) n={n} min={:.3} med={med:.3} mean={mean:.3} max={:.3} ms/frame",
            trials[0],
            trials[n - 1]
        );
    }

    #[test]
    fn bug3_fine_text_yuv444_beats_yuv420_chroma_and_retains_1px_strokes() {
        let fixture = HardwareDecoders::acquire();
        use localdesk_core::{evaluate_bgra_quality, FineTextCapturer};
        let eval_chroma = |chroma: ChromaFormat| {
            let mut cap = FineTextCapturer::new(1280, 720);
            let mut enc = FfmpegH264Encoder::new(EncoderConfig {
                width: 1280,
                height: 720,
                fps: 60,
                bitrate_kbps: 12_000,
                preference: EncoderPreference::X264,
                chroma,
            })
            .expect("init x264");
            let mut dec = fixture.open(enc.codec()).expect("init decoder");
            let mut last = None;
            for _ in 0..4 {
                let raw = cap.next_frame().unwrap().unwrap();
                let pkt = enc.encode(&raw, false).unwrap();
                let dec_raw = dec.decode(&pkt).unwrap();
                let cand = raw_frame_to_bgra(&dec_raw).unwrap();
                last = Some(evaluate_bgra_quality(&raw.data, &cand, 1280, 720));
            }
            last.unwrap()
        };
        let q420 = eval_chroma(ChromaFormat::Yuv420);
        let q444 = eval_chroma(ChromaFormat::Yuv444);
        assert!(q444.ssim_luma >= 0.99, "ssim={}", q444.ssim_luma);
        assert!(q444.psnr_rgb_db >= 38.0, "psnr={}", q444.psnr_rgb_db);
        assert!(q444.stroke_retention >= 0.95, "stroke={}", q444.stroke_retention);
        assert!(
            q444.psnr_colored_chroma_db - q420.psnr_colored_chroma_db >= 6.0,
            "444={} vs 420={}",
            q444.psnr_colored_chroma_db,
            q420.psnr_colored_chroma_db
        );
    }

    #[test]
    fn bug6_reencoding_same_static_frame_seq_uses_monotonic_pts() {
        let fixture = HardwareDecoders::acquire();
        let mut cap = SyntheticCapturer::new(320, 180);
        let raw = cap.next_frame().unwrap().unwrap();
        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            width: 320,
            height: 180,
            fps: 60,
            bitrate_kbps: 4000,
            preference: EncoderPreference::X264,
            chroma: ChromaFormat::Yuv420,
        })
        .unwrap();
        let mut dec = fixture.open(enc.codec()).unwrap();
        for _ in 0..6 {
            let pkt = enc.encode(&raw, true).expect("re-encode cached static frame");
            assert!(pkt.header.is_keyframe);
            let d = dec.decode(&pkt).expect("decode static reconnect IDR");
            assert_eq!((d.width, d.height), (320, 180));
        }
        assert_eq!(enc.next_pts, 6);
    }

    #[test]
    fn png_bgra_roundtrip_preserves_alpha_and_rejects_invalid_inputs() {
        let w = 13u32;
        let h = 7u32;
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                bgra.push(((x * 19 + y * 7) & 0xff) as u8);
                bgra.push(((x * 11 + y * 23) & 0xff) as u8);
                bgra.push(((x * 31 + y * 5) & 0xff) as u8);
                bgra.push(if (x + y) % 2 == 0 { 255 } else { 128 });
            }
        }
        let png = encode_bgra_to_png(w, h, &bgra).expect("encode BGRA to PNG");
        assert!(is_valid_png_header(&png));
        let (dw, dh, decoded) = decode_png_to_bgra(&png).expect("decode PNG to BGRA");
        assert_eq!((dw, dh), (w, h));
        assert_eq!(decoded, bgra);

        assert!(encode_bgra_to_png(0, 10, &[]).is_err());
        assert!(encode_bgra_to_png(8193, 1, &vec![0u8; 8193 * 4]).is_err());
        assert!(encode_bgra_to_png(8192, 4097, &[]).is_err());
        assert!(encode_bgra_to_png(4, 4, &[0u8; 16]).is_err());
        assert!(decode_png_to_bgra(b"not a png").is_err());
        let mut corrupt = localdesk_proto::PNG_SIGNATURE.to_vec();
        corrupt.extend_from_slice(&[0u8; 12]);
        assert!(decode_png_to_bgra(&corrupt).is_err());
    }

    #[test]
    fn decode_image_to_png_passthrough_and_bmp_conversion() {
        // 2x2 24-bit bottom-up BMP: bottom row = [(0,0,255), (0,255,0)], top row = [(255,0,0), (255,255,255)]
        // Each row is 6 bytes + 2 bytes padding = 8 bytes, total pixel data = 16 bytes, file size = 54 + 16 = 70.
        let mut bmp = Vec::with_capacity(70);
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&70u32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&54u32.to_le_bytes());
        // BITMAPINFOHEADER (40 bytes)
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&24u16.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&16u32.to_le_bytes());
        bmp.extend_from_slice(&0i32.to_le_bytes());
        bmp.extend_from_slice(&0i32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        // Bottom row (y=1 in top-down)
        bmp.extend_from_slice(&[0, 0, 255, 0, 255, 0, 0, 0]);
        // Top row (y=0 in top-down)
        bmp.extend_from_slice(&[255, 0, 0, 255, 255, 255, 0, 0]);

        let png = decode_image_to_png("image/bmp", &bmp).expect("transcode 24-bit BMP to PNG");
        assert!(is_valid_png_header(&png));
        let (dw, dh, bgra) = decode_png_to_bgra(&png).expect("decode transcoded PNG");
        assert_eq!((dw, dh), (2, 2));
        assert_eq!(
            bgra,
            vec![
                255, 0, 0, 255, 255, 255, 255, 255,
                0, 0, 255, 255, 0, 255, 0, 255,
            ]
        );

        let passthrough = decode_image_to_png("image/png; charset=binary", &png).expect("passthrough png");
        assert_eq!(passthrough, png);
        assert!(decode_image_to_png("image/png", b"not-png").is_err());
        assert!(decode_image_to_png("image/tiff", &bmp).is_err());
        assert!(decode_image_to_png("image/bmp", b"BMcorrupt").is_err());
    }

    #[test]
    fn counterexamples_invalid_stride_odd_i420_and_extreme_bitrate_rejected_cleanly() {
        let bad_bgra = RawFrame {
            seq: 0,
            width: 16,
            height: 16,
            stride: 8, // < width * 4!
            format: PixelFormat::Bgra,
            data: vec![0u8; 16 * 16 * 4],
            dirty_rects: Vec::new(),
            capture_us: 0,
        };
        assert!(raw_frame_to_bgra(&bad_bgra).is_err());

        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            width: 64,
            height: 64,
            fps: 60,
            bitrate_kbps: 2000,
            preference: EncoderPreference::X264,
            chroma: ChromaFormat::Yuv420,
        })
        .unwrap();
        assert!(enc.encode(&bad_bgra, false).is_err());
        enc.set_bitrate_kbps(u32::MAX);
        // Must not wrap rc_buffer_size negative
        assert!(enc.codec_ctx.rc_buffer_size > 0);

        let odd_i420 = RawFrame {
            seq: 0,
            width: 17,
            height: 17,
            stride: 17,
            format: PixelFormat::I420,
            data: vec![0u8; 17 * 17 * 2],
            dirty_rects: Vec::new(),
            capture_us: 0,
        };
        assert!(raw_frame_to_bgra(&odd_i420).is_err());
    }

    #[derive(Debug)]
    struct MockMediaGpuSurface {
        bgra: Vec<u8>,
    }

    impl localdesk_core::GpuCaptureSurface for MockMediaGpuSurface {
        fn device_generation(&self) -> u64 {
            1
        }

        fn download_bgra(&self) -> Result<Vec<u8>> {
            Ok(self.bgra.clone())
        }
    }

    #[test]
    fn shared_bgra_keeps_pixels_alive_until_the_last_codec_reference() {
        let raw = SyntheticCapturer::new(192, 160).next_frame().unwrap().unwrap();
        let ptr = raw.data.as_ptr();
        let mut frame = Arc::new(CapturedFrame::Cpu(raw));
        let input = shared_bgra_frame(&frame).unwrap();
        assert_eq!(input.data[0].cast_const(), ptr);
        let mut retained = input.clone();
        drop(input);
        assert!(Arc::get_mut(&mut frame).is_none());
        retained.make_writable().unwrap();
        assert_ne!(retained.data[0].cast_const(), ptr);
        let CapturedFrame::Cpu(raw) = Arc::get_mut(&mut frame).unwrap() else {
            unreachable!()
        };
        raw.data.pop();
        assert!(shared_bgra_frame(&frame).is_err());
        assert_eq!(Arc::strong_count(&frame), 1);
    }

    #[test]
    fn shared_and_copied_input_encode_the_same_pixels() {
        for (preference, chroma) in [
            (EncoderPreference::X264, ChromaFormat::Yuv420),
            (EncoderPreference::Nvenc, ChromaFormat::Yuv420),
            (EncoderPreference::HevcNvenc, ChromaFormat::Yuv444),
        ] {
            let config = EncoderConfig {
                width: 640,
                height: 360,
                fps: 60,
                bitrate_kbps: 4000,
                preference,
                chroma,
            };
            let mut copied = match FfmpegH264Encoder::new(config) {
                Ok(enc) => enc,
                Err(err) if preference != EncoderPreference::X264 => {
                    eprintln!("skip {preference:?}: {err}");
                    continue;
                }
                Err(err) => panic!("{err}"),
            };
            let mut cap = SyntheticCapturer::new(config.width, config.height);
            let mut reference = Vec::new();
            for i in 0..12 {
                let mut frame = cap.next_frame().unwrap().unwrap();
                if i == 3 {
                    let mut padded = Vec::new();
                    for row in frame.data.chunks_exact(frame.stride as usize) {
                        padded.extend_from_slice(row);
                        padded.extend_from_slice(&[0xa5; 32]);
                    }
                    frame.stride += 32;
                    frame.data = padded;
                }
                let expected = copied.encode(&frame, i == 7).unwrap();
                reference.push((Arc::new(CapturedFrame::Cpu(frame)), expected));
            }
            drop(copied);
            let mut shared = FfmpegH264Encoder::new(config).unwrap();
            for (i, (frame, expected)) in reference.into_iter().enumerate() {
                let actual = shared.encode_shared(&frame, i == 7).unwrap();
                assert_eq!(expected.header.seq, actual.header.seq);
                assert_eq!(expected.header.is_keyframe, actual.header.is_keyframe);
                assert_eq!(actual.header.timestamps.capture_us, frame.capture_us());
                assert!(actual.payload == expected.payload, "{preference:?} frame {i}");
            }
            println!("{preference:?} {chroma:?}: 12 identical packets");
        }
    }

    #[test]
    fn encode_captured_supports_cpu_and_gpu_fallback_on_x264() {
        let w = 64u32;
        let h = 64u32;
        let pixels = vec![120u8; (w * h * 4) as usize];
        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            width: w,
            height: h,
            fps: 60,
            bitrate_kbps: 2000,
            preference: EncoderPreference::X264,
            chroma: ChromaFormat::Yuv420,
        })
        .unwrap();

        let cpu = CapturedFrame::Cpu(RawFrame {
            seq: 0,
            width: w,
            height: h,
            stride: w * 4,
            format: PixelFormat::Bgra,
            data: pixels.clone(),
            dirty_rects: Vec::new(),
            capture_us: 100,
        });
        let p0 = enc.encode_captured(&cpu, true).unwrap();
        assert!(p0.header.is_keyframe);
        assert_eq!(p0.header.seq, 0);

        let gpu = CapturedFrame::Gpu(GpuRawFrame {
            seq: 1,
            width: w,
            height: h,
            stride: w * 4,
            format: PixelFormat::Bgra,
            dirty_rects: Vec::new(),
            capture_us: 200,
            surface: Arc::new(MockMediaGpuSurface { bgra: pixels }),
        });
        let p1 = enc.encode_captured(&gpu, false).unwrap();
        assert_eq!(p1.header.seq, 1);
        assert!(!p1.payload.is_empty());
    }

    #[test]
    fn prop_yuv444p_to_bgra_avx2_matches_scalar_200_random_dims() {
        let mut seed = 0x1357_9bdf_2468_ace0u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..200 {
            let w = 1 + (next() % 130) as usize;
            let h = 1 + (next() % 25) as usize;
            let ys = w + (next() % 17) as usize;
            let us = w + (next() % 17) as usize;
            let vs = w + (next() % 17) as usize;
            let full = (next() & 1) == 1;
            let y: Vec<u8> = (0..h * ys).map(|_| (next() & 0xff) as u8).collect();
            let u: Vec<u8> = (0..h * us).map(|_| (next() & 0xff) as u8).collect();
            let v: Vec<u8> = (0..h * vs).map(|_| (next() & 0xff) as u8).collect();
            let mut expected = vec![0u8; w * h * 4];
            for r in 0..h {
                yuv444p_row_to_bgra_scalar(
                    &y[r * ys..r * ys + w],
                    &u[r * us..r * us + w],
                    &v[r * vs..r * vs + w],
                    full,
                    &mut expected[r * w * 4..(r + 1) * w * 4],
                );
            }
            let mut actual = vec![0u8; w * h * 4];
            yuv444p_to_bgra_bt601(
                YuvPlane { data: &y, stride: ys },
                YuvPlane { data: &u, stride: us },
                YuvPlane { data: &v, stride: vs },
                (w, h),
                full,
                &mut actual,
            );
            assert_eq!(actual, expected, "mismatch w={w} h={h} full={full}");
        }
    }

    #[test]
    fn counterexamples_decoder_codec_mismatch_spoofed_resize_and_nopts_seq() {
        let mut cap = SyntheticCapturer::new(128, 128);
        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            width: 128,
            height: 128,
            fps: 60,
            bitrate_kbps: 2000,
            preference: EncoderPreference::X264,
            chroma: ChromaFormat::Yuv420,
        })
        .unwrap();
        let mut dec = software(VideoCodec::H264).unwrap();

        let p0 = enc.encode(&cap.next_frame().unwrap().unwrap(), true).unwrap();
        assert!(dec.decode_with_timestamps(&p0).is_ok());

        // 1. Codec mismatch counterexample: feeding Hevc packet header to H264 decoder must error.
        let mut wrong_codec = p0.clone();
        wrong_codec.header.codec = VideoCodec::Hevc;
        assert!(dec.decode_with_timestamps(&wrong_codec).is_err());

        // 2. Spoofed non-keyframe resize counterexample: must NOT rebuild decoder or poison stream.
        let mut p1 = enc.encode(&cap.next_frame().unwrap().unwrap(), false).unwrap();
        p1.header.is_keyframe = false;
        p1.header.width = 1920;
        p1.header.height = 1080;
        let (f1, _) = dec.decode_with_timestamps(&p1).expect("P-frame with spoofed header still decodes");
        assert_eq!((f1.width, f1.height), (128, 128));
        assert_eq!(dec.last_pkt_w, 128);

        // 3. `seq == (1 << 63)` (`i64::MIN == AV_NOPTS_VALUE` when cast) must NOT confuse PTS.
        let mut p2 = enc.encode(&cap.next_frame().unwrap().unwrap(), false).unwrap();
        p2.header.seq = 1u64 << 63;
        let (f2, _) = dec.decode_with_timestamps(&p2).expect("high-bit seq decodes cleanly");
        assert_eq!(f2.seq, 1u64 << 63);
    }

    #[test]
    fn prop_nv12_and_i420_to_bgra_match_across_50_random_even_dims() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..50 {
            let w = 2 * (8 + (next() % 40) as usize);
            let h = 2 * (8 + (next() % 24) as usize);
            let uv_w = w / 2;
            let uv_h = h / 2;
            let y_len = w * h;
            let uv_len = uv_w * uv_h;

            let y: Vec<u8> = (0..y_len).map(|i| (16 + ((i * 7 + next() as usize) % 210)) as u8).collect();
            let u: Vec<u8> = (0..uv_len).map(|i| (16 + ((i * 11 + next() as usize) % 210)) as u8).collect();
            let v: Vec<u8> = (0..uv_len).map(|i| (16 + ((i * 13 + next() as usize) % 210)) as u8).collect();

            let mut i420_data = Vec::with_capacity(y_len + 2 * uv_len);
            i420_data.extend_from_slice(&y);
            i420_data.extend_from_slice(&u);
            i420_data.extend_from_slice(&v);

            let mut nv12_data = Vec::with_capacity(y_len + w * uv_h);
            nv12_data.extend_from_slice(&y);
            for i in 0..uv_len {
                nv12_data.push(u[i]);
                nv12_data.push(v[i]);
            }

            let bgra_i420 = raw_frame_to_bgra(&RawFrame {
                seq: 0,
                width: w as u32,
                height: h as u32,
                stride: w as u32,
                format: PixelFormat::I420,
                data: i420_data,
                dirty_rects: Vec::new(),
                capture_us: 0,
            })
            .unwrap();
            let bgra_nv12 = raw_frame_to_bgra(&RawFrame {
                seq: 0,
                width: w as u32,
                height: h as u32,
                stride: w as u32,
                format: PixelFormat::Nv12,
                data: nv12_data,
                dirty_rects: Vec::new(),
                capture_us: 0,
            })
            .unwrap();
            assert_eq!(bgra_i420.len(), bgra_nv12.len());
            let mut max_diff = 0u8;
            let mut worst = (0usize, 0usize, [0u8; 4], [0u8; 4]);
            for py in 0..h {
                for px in 0..w {
                    let off = (py * w + px) * 4;
                    for ch in 0..4 {
                        let d = bgra_i420[off + ch].abs_diff(bgra_nv12[off + ch]);
                        if d > max_diff {
                            max_diff = d;
                            worst = (
                                px,
                                py,
                                bgra_i420[off..off + 4].try_into().unwrap(),
                                bgra_nv12[off..off + 4].try_into().unwrap(),
                            );
                        }
                    }
                }
            }
            assert!(
                max_diff <= 2,
                "NV12 vs I420 max diff {max_diff} > 2 at {w}x{h}: worst px=({}, {}) i420={:?} nv12={:?}",
                worst.0, worst.1, worst.2, worst.3
            );
        }
    }

    #[test]
    fn nvenc_color_accuracy_and_cuda_zerocopy_probe() {
        let fixture = HardwareDecoders::acquire();
        // Test primary colors on Solid 256x256 tiles (Turing HEVC NVENC min supported dim is >=144)
        let (w, h) = (256u32, 256u32);
        let primaries: [(&str, [u8; 4]); 4] = [
            ("green", [0, 220, 0, 255]),
            ("magenta", [220, 0, 220, 255]),
            ("red", [0, 0, 220, 255]),
            ("blue", [220, 0, 0, 255]),
        ];
        for &(cname, bgra_px) in &primaries {
            let mut buf = vec![0u8; (w * h * 4) as usize];
            for px in buf.as_chunks_mut::<4>().0 {
                px.copy_from_slice(&bgra_px);
            }
            let raw = RawFrame {
                seq: 0,
                width: w,
                height: h,
                stride: w * 4,
                format: PixelFormat::Bgra,
                data: buf,
                dirty_rects: Vec::new(),
                capture_us: 100,
            };
            let mut enc = FfmpegH264Encoder::new(EncoderConfig {
                width: w,
                height: h,
                fps: 60,
                bitrate_kbps: 8000,
                preference: EncoderPreference::Auto,
                chroma: ChromaFormat::Yuv444,
            })
            .unwrap();
            let pkt = enc.encode(&raw, true).unwrap();
            let mut dec = fixture.open(enc.codec()).unwrap();
            let (d, _) = dec
                .decode_frame_with_timestamps(&pkt, cfg!(any(target_os = "linux", target_os = "windows")))
                .unwrap();
            let cpu = match d {
                DecodedFrame::Cpu(r) => r,
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                DecodedFrame::Cuda(c) => {
                    assert_eq!((c.width, c.height), (w, h));
                    let cpu = dec.download_cuda_to_cpu(&c).unwrap();
                    let recovered = c.download_for_sdl().unwrap();
                    assert_eq!(recovered.format, cpu.format);
                    assert_eq!(recovered.data, cpu.data);
                    cpu
                }
            };
            let out_bgra = raw_frame_to_bgra(&cpu).unwrap();
            let mid = ((h as usize / 2) * w as usize + (w as usize / 2)) * 4;
            let got = &out_bgra[mid..mid + 4];
            for ch in 0..3 {
                assert!(
                    got[ch].abs_diff(bgra_px[ch]) <= 24,
                    "{cname} ch {ch}: expected ~{}, got {:?}",
                    bgra_px[ch],
                    got
                );
            }
        }
    }

    #[derive(Default, Clone, Copy)]
    struct StageDurationsUs {
        enc_prep: u64,
        enc_hw: u64,
        enc_total: u64,
        dec_hw: u64,
        cuda_readback: u64,
        avx2_csc: u64,
        dec_total: u64,
    }

    fn encode_profiled(
        enc: &mut FfmpegH264Encoder,
        frame: &RawFrame,
        force_keyframe: bool,
    ) -> Result<(EncodedPacket, u64, u64, u64)> {
        let t0 = std::time::Instant::now();
        enc.prepare_input_frame(frame)?;
        let t_prep = t0.elapsed().as_micros() as u64;

        let t1 = std::time::Instant::now();
        enc.input_frame.set_pts(enc.next_pts);
        enc.next_pts += 1;
        if force_keyframe || frame.seq == 0 {
            enc.input_frame.set_pict_type(ffi::AV_PICTURE_TYPE_I);
        } else {
            enc.input_frame.set_pict_type(ffi::AV_PICTURE_TYPE_NONE);
        }
        enc.codec_ctx
            .send_frame(Some(&enc.input_frame))
            .context("send frame to encoder")?;
        let mut out = BytesMut::new();
        let mut is_keyframe = false;
        loop {
            match enc.codec_ctx.receive_packet() {
                Ok(pkt) => {
                    if (pkt.flags & ffi::AV_PKT_FLAG_KEY as i32) != 0 {
                        is_keyframe = true;
                    }
                    if !pkt.data.is_null() && pkt.size > 0 {
                        let slice = unsafe { slice::from_raw_parts(pkt.data, pkt.size as usize) };
                        out.extend_from_slice(slice);
                    }
                }
                Err(RsmpegError::EncoderDrainError) => break,
                Err(err) => return Err(err).context("receive packet from encoder"),
            }
        }
        let t_hw = t1.elapsed().as_micros() as u64;
        let t_total = t0.elapsed().as_micros() as u64;

        let payload: Bytes = out.freeze();
        let header = VideoFrameHeader {
            seq: frame.seq,
            width: enc.width,
            height: enc.height,
            codec: enc.codec(),
            chroma: enc.chroma,
            is_keyframe,
            timestamps: FrameTimestamps {
                capture_us: frame.capture_us,
                encode_done_us: unix_now_us(),
                ..Default::default()
            },
            payload_len: u32::try_from(payload.len())?,
        };
        Ok((EncodedPacket { header, payload }, t_prep, t_hw, t_total))
    }

    fn decode_profiled(
        dec: &mut TestDecoder<'_>,
        packet: &EncodedPacket,
    ) -> Result<(RawFrame, u64, u64, u64, u64)> {
        let dec = &mut **dec;
        let t0 = std::time::Instant::now();
        let mut av_pkt = AVPacket::new();
        let len_i32 = i32::try_from(packet.payload.len()).context("packet too large")?;
        let alloc_rc = unsafe { ffi::av_new_packet(av_pkt.as_mut_ptr(), len_i32) };
        if alloc_rc < 0 {
            bail!("av_new_packet failed with error {alloc_rc}");
        }
        unsafe {
            slice::from_raw_parts_mut(av_pkt.data, packet.payload.len())
                .copy_from_slice(&packet.payload);
        }
        av_pkt.set_pts(packet.header.seq as i64);
        av_pkt.set_dts(packet.header.seq as i64);

        let t_hw_start = std::time::Instant::now();
        let av_frame = dec.try_decode_packet(&av_pkt)?;
        let t_hw = t_hw_start.elapsed().as_micros() as u64;

        let t_xfer_start = std::time::Instant::now();
        let decoded = if av_frame.format == dec.target_hw_fmt && dec.target_hw_fmt != ffi::AV_PIX_FMT_NONE {
            dec.transfer_hw_frame_to_sw(&av_frame, None)?;
            &dec.sw_frame
        } else {
            &av_frame
        };
        let t_xfer = t_xfer_start.elapsed().as_micros() as u64;
        let t_csc_start = std::time::Instant::now();
        let (raw, _) = dec.output.convert(decoded, packet.header.seq, packet.header.timestamps.capture_us)?;
        let t_csc = t_csc_start.elapsed().as_micros() as u64;
        let t_total = t0.elapsed().as_micros() as u64;
        dec.had_decoded_frame = true;
        dec.last_pkt_w = raw.width;
        dec.last_pkt_h = raw.height;
        Ok((raw, t_hw, t_xfer, t_csc, t_total))
    }

    fn pct_ms(mut vals: Vec<u64>, pct: usize) -> f64 {
        if vals.is_empty() {
            return 0.0;
        }
        vals.sort_unstable();
        let idx = ((vals.len() - 1) * pct) / 100;
        vals[idx] as f64 / 1000.0
    }

    #[test]
    fn nvenc_intra_refresh_suppresses_periodic_idr_and_honors_forced_idr() {
        let fixture = HardwareDecoders::acquire();
        if !available_h264_encoders().iter().any(|n| n == "hevc_nvenc") {
            return;
        }
        let mut cap = SyntheticCapturer::new(640, 360);
        let Ok(mut enc) = FfmpegH264Encoder::new(EncoderConfig {
            width: 640,
            height: 360,
            fps: 60,
            bitrate_kbps: 8000,
            preference: EncoderPreference::HevcNvenc,
            chroma: ChromaFormat::Yuv444,
        }) else {
            return;
        };
        let mut dec =
            fixture.open(VideoCodec::Hevc).expect("init HEVC decoder");

        let mut keyframe_seqs = Vec::new();
        for seq in 0..90u64 {
            let mut raw = cap.next_frame().unwrap().unwrap();
            raw.seq = seq;
            let force = seq == 45;
            let pkt = enc.encode(&raw, force).expect("encode frame");
            if pkt.header.is_keyframe {
                keyframe_seqs.push(seq);
            }
            let (decoded, _) = dec
                .decode_frame_with_timestamps(&pkt, cfg!(any(target_os = "linux", target_os = "windows")))
                .expect("decode NVENC intra-refresh frame");
            match decoded {
                DecodedFrame::Cpu(r) => assert_eq!(r.seq, seq),
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                DecodedFrame::Cuda(c) => assert_eq!(c.seq, seq),
            }
        }
        assert_eq!(
            keyframe_seqs,
            vec![0, 45],
            "NVENC with intra-refresh + no-scenecut should only emit IDRs at seq 0 and explicit PLI (seq 45)"
        );
    }

    #[test]
    #[ignore]
    fn profile_1440p_copy_and_codec_breakdown() {
        let fixture = HardwareDecoders::acquire();
        let mut cap = SyntheticCapturer::new(2560, 1440);
        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            width: 2560,
            height: 1440,
            fps: 60,
            bitrate_kbps: 12000,
            preference: EncoderPreference::Auto,
            chroma: ChromaFormat::Yuv444,
        })
        .expect("init 1440p 4:4:4 encoder");
        let mut dec = fixture.open(enc.codec()).expect("init 1440p decoder");

        let warmup = 10usize;
        let measured = 180usize;
        let mut samples = Vec::with_capacity(measured);
        let mut payload_bytes = 0usize;

        for i in 0..(warmup + measured) {
            let raw = cap.next_frame().unwrap().unwrap();
            let (pkt, enc_prep, enc_hw, enc_total) =
                encode_profiled(&mut enc, &raw, i == 0).expect("encode 1440p frame");
            let (out, dec_hw, cuda_readback, avx2_csc, dec_total) =
                decode_profiled(&mut dec, &pkt).expect("decode 1440p frame");
            dec.recycle_buffer(out.data);
            if i >= warmup {
                payload_bytes += pkt.payload.len();
                samples.push(StageDurationsUs {
                    enc_prep,
                    enc_hw,
                    enc_total,
                    dec_hw,
                    cuda_readback,
                    avx2_csc,
                    dec_total,
                });
            }
        }

        let print_stage = |label: &str, f: fn(&StageDurationsUs) -> u64| {
            let v: Vec<u64> = samples.iter().map(f).collect();
            println!(
                "  {label:<16} P50={:>6.2} ms  P95={:>6.2} ms  P99={:>6.2} ms",
                pct_ms(v.clone(), 50),
                pct_ms(v.clone(), 95),
                pct_ms(v, 99)
            );
        };

        let copy_csc_p50 = pct_ms(
            samples.iter().map(|s| s.cuda_readback + s.avx2_csc).collect(),
            50,
        );
        let dec_tot_p50 = pct_ms(samples.iter().map(|s| s.dec_total).collect(), 50);
        let copy_share = if dec_tot_p50 > 0.0 {
            copy_csc_p50 / dec_tot_p50 * 100.0
        } else {
            0.0
        };

        println!(
            "PROFILE_1440P_444 encoder={} decoder={} frames={} avg_pkt_kb={:.1}",
            enc.name(),
            dec.active_backend_name,
            measured,
            payload_bytes as f64 / measured as f64 / 1024.0
        );
        print_stage("enc_prep_bgra", |s| s.enc_prep);
        print_stage("enc_hw", |s| s.enc_hw);
        print_stage("enc_total", |s| s.enc_total);
        print_stage("nvdec_decode", |s| s.dec_hw);
        print_stage("cuda_readback", |s| s.cuda_readback);
        print_stage("avx2_csc", |s| s.avx2_csc);
        print_stage("dec_total", |s| s.dec_total);
        println!(
            "  decode_copy_plus_csc_p50={copy_csc_p50:.2} ms ({copy_share:.1}% of dec_total P50)"
        );
    }
}
