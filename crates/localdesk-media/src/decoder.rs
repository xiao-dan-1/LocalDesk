//! Hardware device selection, packet decoding, profiling and software fallback.

use super::backend::CodecBackend;
#[cfg(any(target_os = "linux", target_os = "windows"))]
use super::decode_output::{try_wrap_cuda_frame, CudaSwPixFmt, DecodedCudaFrame};
use super::decode_output::{CpuFrameConverter, DecodedFrame};
use super::drop_order::DropOrder;
use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::{push_recycled_frame_buffer, EncodedPacket, RawFrame, VideoDecoder};
use localdesk_proto::{unix_now_us, FrameTimestamps, VideoCodec};
use rsmpeg::avcodec::{AVCodec, AVCodecContext, AVPacket};
use rsmpeg::avutil::{AVFrame, AVHWDeviceContext, AVHWDeviceType};
use rsmpeg::ffi;
use rsmpeg::UnsafeDerefMut;
use std::ffi::CStr;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use tracing::{debug, info, warn};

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
    pub(super) active_backend_name: &'static str,
    sw_backend_name: &'static str,
    pub(super) target_hw_fmt: ffi::AVPixelFormat,
    hw_fallback_logged: bool,
    pub(super) had_decoded_frame: bool,
    pub(super) last_pkt_w: u32,
    pub(super) last_pkt_h: u32,
    next_decode_pts: i64,
    codec_ctx: DropOrder<AVCodecContext, Option<Box<HwFormatState>>>,
    pub(super) sw_frame: AVFrame,
    sw_frame_hw_fmt: ffi::AVPixelFormat,
    pub(super) output: CpuFrameConverter,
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
            debug!(target: crate::LOG_TARGET,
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
                    info!(target: crate::LOG_TARGET,
                        ?codec,
                        decoder = dec.active_backend_name,
                        "initialized video decoder"
                    );
                    return Ok(dec);
                }
                Err(err) => {
                    warn!(target: crate::LOG_TARGET,
                        ?codec,
                        hw_backend = hw_name,
                        error = %err,
                        "hardware decode device unavailable; trying next backend"
                    );
                }
            }
        }

        if !candidates.is_empty() {
            warn!(target: crate::LOG_TARGET,
                ?codec,
                active = sw_backend_name(codec),
                "all hardware decode backends unavailable; falling back to software decoder"
            );
        }
        let dec = Self::new_software(codec)?;
        info!(target: crate::LOG_TARGET,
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

    pub(super) fn new_software(codec: VideoCodec) -> Result<Self> {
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

    pub(super) fn try_decode_packet(&mut self, av_pkt: &AVPacket) -> Result<AVFrame> {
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
            info!(target: crate::LOG_TARGET,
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
                warn!(target: crate::LOG_TARGET,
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
                    warn!(target: crate::LOG_TARGET,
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
            warn!(target: crate::LOG_TARGET,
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

    pub(super) fn transfer_hw_frame_to_sw(&mut self, hw_frame: &AVFrame, retries: Option<&mut u32>) -> Result<()> {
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

impl VideoDecoder for FfmpegH264Decoder {
    fn name(&self) -> &'static str {
        self.active_backend_name
    }

    fn decode(&mut self, packet: &EncodedPacket) -> Result<RawFrame> {
        let (frame, _) = self.decode_with_timestamps(packet)?;
        Ok(frame)
    }
}
