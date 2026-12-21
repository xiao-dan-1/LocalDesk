//! CUDA surface lifetime and conversion of decoded frames to CPU pixels.

use super::csc::{copy_plane_from_avframe, yuv444p_to_bgra_bt601, YuvPlane};
use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::{take_frame_buffer, RawFrame};
use localdesk_proto::{PixelFormat, VideoFrameHeader};
use rsmpeg::avutil::AVFrame;
use rsmpeg::ffi;
use rsmpeg::swscale::SwsContext;
use rsmpeg::UnsafeDerefMut;
use std::ffi::c_void;
use std::slice;

#[cfg(any(target_os = "linux", target_os = "windows"))]
/// Underlying pixel format of a zero-copy NVDEC CUDA surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CudaSwPixFmt {
    Nv12,
    Yuv444p,
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
impl CudaSwPixFmt {
    pub(super) fn from_ffmpeg(fmt: ffi::AVPixelFormat) -> Option<Self> {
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
    pub(super) frame: AVFrame,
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

/// Decoded video frame returned by [`FfmpegH264Decoder::decode_frame_with_timestamps`](crate::FfmpegH264Decoder::decode_frame_with_timestamps).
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

pub(super) struct CpuFrameConverter {
    pub(super) recycled_bufs: Vec<Vec<u8>>,
    sws_cache: DecoderSwsCache,
    i420_frame: AVFrame,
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
    pub(super) fn new() -> Self {
        Self {
            recycled_bufs: Vec::with_capacity(2),
            sws_cache: DecoderSwsCache::new(),
            i420_frame: AVFrame::new(),
        }
    }

    pub(super) fn convert(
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
pub(super) fn try_wrap_cuda_frame(av_frame: &AVFrame, header: &VideoFrameHeader) -> Option<DecodedCudaFrame> {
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
