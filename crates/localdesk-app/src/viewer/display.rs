//! SDL and CUDA-GL presentation, runtime fallback, cursor and OSD composition.

use super::{
    window::{configure_viewer_window, VIEWER_MIN_HEIGHT, VIEWER_MIN_WIDTH},
    compute_viewport_rect, format_monitor_badge, OverlayPosition, ViewerRedrawState,
    ViewerUiShared,
};
#[cfg(any(target_os = "linux", target_os = "windows"))]
use crate::cuda_gl::CudaGlPresenter;
use crate::decode_profile::RenderTimes;
use crate::osd::{compute_osd_rect, OsdCounterSample, OsdRenderer, OsdSampler, OsdSnapshot};
use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::{CursorBitmap, RawFrame};
use localdesk_media::DecodedFrame;
use localdesk_proto::PixelFormat;
use sdl2::mouse::{Cursor as SdlCursor, MouseUtil, SystemCursor};
use sdl2::pixels::PixelFormatEnum;
use sdl2::rect::Rect;
use sdl2::surface::Surface;
use std::cell::OnceCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tracing::{info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ViewerRenderPref {
    Auto,
    CudaGl,
    Sdl,
}

impl ViewerRenderPref {
    pub(super) fn from_env() -> Self {
        parse_viewer_render_pref(std::env::var("LOCALDESK_VIEWER_RENDER").ok().as_deref())
    }
}

pub(super) fn parse_viewer_render_pref(val: Option<&str>) -> ViewerRenderPref {
    match val.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("sdl" | "canvas" | "software") => ViewerRenderPref::Sdl,
        Some("cuda_gl" | "cudagl" | "gl" | "opengl") => ViewerRenderPref::CudaGl,
        _ => ViewerRenderPref::Auto,
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(super) fn try_cuda_gl<T>(pref: ViewerRenderPref, init: impl FnOnce() -> Result<T>) -> Option<T> {
    if pref == ViewerRenderPref::Sdl {
        return None;
    }
    match init() {
        Ok(gl) => Some(gl),
        Err(err) => {
            warn!(target: super::LOG_TARGET, error = %err, "CUDA-GL presenter unavailable; falling back to SDL2 Canvas");
            None
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(super) fn needs_sdl_fallback(prefer_cuda: &AtomicBool, present: impl FnOnce() -> Result<()>) -> bool {
    if !prefer_cuda.load(Ordering::Acquire) {
        warn!(target: super::LOG_TARGET, "decoder cannot supply a supported CUDA surface; falling back to SDL2 Canvas");
        return true;
    }
    if let Err(err) = present() {
        prefer_cuda.store(false, Ordering::Release);
        warn!(target: super::LOG_TARGET, error = %err, "CUDA-GL presentation failed; falling back to SDL2 Canvas");
        return true;
    }
    false
}

pub(super) type SdlCreator = OnceCell<sdl2::render::TextureCreator<sdl2::video::WindowContext>>;

pub(crate) enum ViewerDisplay {
    Sdl(sdl2::render::Canvas<sdl2::video::Window>),
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    CudaGl(Box<CudaGlPresenter>),
}

impl ViewerDisplay {
    pub(crate) fn open(
        video: &sdl2::VideoSubsystem,
        title: &str,
        win_w: u32,
        win_h: u32,
        fullscreen: bool,
    ) -> Result<(Self, String, String)> {
        Self::open_with_pref(
            video, title, win_w, win_h, fullscreen, ViewerRenderPref::from_env(),
        )
    }

    pub(super) fn open_with_pref(
        video: &sdl2::VideoSubsystem,
        title: &str,
        win_w: u32,
        win_h: u32,
        fullscreen: bool,
        pref: ViewerRenderPref,
    ) -> Result<(Self, String, String)> {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        if let Some(mut gl) = try_cuda_gl(pref, || {
            CudaGlPresenter::new(video, title, win_w, win_h, fullscreen)
        }) {
            configure_viewer_window(gl.window_mut());
            return Ok((Self::CudaGl(Box::new(gl)), video.current_video_driver().into(), "cuda-gl".into()));
        }
        Self::open_sdl(video, title, win_w, win_h, fullscreen)
    }

    fn open_sdl(
        video: &sdl2::VideoSubsystem,
        title: &str,
        win_w: u32,
        win_h: u32,
        fullscreen: bool,
    ) -> Result<(Self, String, String)> {
        let vdrv = video.current_video_driver().to_string();
        let mut builder = video.window(title, win_w, win_h);
        builder.position_centered().resizable().allow_highdpi();
        #[cfg(test)]
        builder.hidden();
        let window = builder.build().context("create SDL2 window")?;
        let mut canvas = window
            .into_canvas()
            .accelerated()
            .build()
            .context("create SDL2 accelerated canvas")?;
        configure_viewer_window(canvas.window_mut());
        if fullscreen {
            if let Err(err) = canvas
                .window_mut()
                .set_fullscreen(sdl2::video::FullscreenType::Desktop)
            {
                warn!(target: super::LOG_TARGET, error = %err, "failed to enable initial borderless fullscreen");
            }
        }
        let rname = canvas.info().name.to_string();
        Ok((Self::Sdl(canvas), vdrv, rname))
    }

    pub(super) fn sdl_texture<'a>(
        &self,
        creator: &'a SdlCreator,
        w: u32,
        h: u32,
    ) -> Result<Option<sdl2::render::Texture<'a>>> {
        match self {
            Self::Sdl(canvas) => creator.get_or_init(|| canvas.texture_creator())
                .create_texture_streaming(PixelFormatEnum::IYUV, w, h)
                .map(Some)
                .context("create SDL2 IYUV streaming texture"),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            Self::CudaGl(_) => Ok(None),
        }
    }

    // GL registration happens on the first real frame and again on resize.
    // Change backend once, keeping the session, including any queued CUDA frame.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub(crate) fn present_gl_or_fallback(
        &mut self,
        frame: &mut DecodedFrame,
        prefer_cuda: &AtomicBool,
        present: impl FnOnce(&mut CudaGlPresenter, &DecodedFrame) -> Result<()>,
    ) -> Result<Option<String>> {
        let mut switched = None;
        if let Self::CudaGl(gl) = self {
            if !needs_sdl_fallback(prefer_cuda, || present(gl, frame)) {
                return Ok(None);
            }
            let window = gl.window();
            let (w, h) = window.size();
            let fullscreen = window.fullscreen_state() != sdl2::video::FullscreenType::Off;
            let (mut sdl, _, name) = Self::open_sdl(
                window.subsystem(),
                window.title(),
                w.max(VIEWER_MIN_WIDTH),
                h.max(VIEWER_MIN_HEIGHT),
                fullscreen,
            )?;
            if !fullscreen {
                let (x, y) = window.position();
                sdl.window_mut().set_position(
                    sdl2::video::WindowPos::Positioned(x),
                    sdl2::video::WindowPos::Positioned(y),
                );
            }
            *self = sdl;
            switched = Some(name);
        }
        if let DecodedFrame::Cuda(cuda) = frame {
            *frame = DecodedFrame::Cpu(cuda.download_for_sdl()?);
        }
        Ok(switched)
    }

    pub(super) fn window(&self) -> &sdl2::video::Window {
        match self {
            Self::Sdl(c) => c.window(),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            Self::CudaGl(gl) => gl.window(),
        }
    }

    pub(super) fn window_mut(&mut self) -> &mut sdl2::video::Window {
        match self {
            Self::Sdl(c) => c.window_mut(),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            Self::CudaGl(gl) => gl.window_mut(),
        }
    }

    pub(crate) fn is_cuda_gl(&self) -> bool {
        match self {
            Self::Sdl(_) => false,
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            Self::CudaGl(_) => true,
        }
    }
}

impl ViewerUiShared {
    // Desktop only, before publishing the shared state to either worker. Let
    // QUIC and decode start while the UI thread is still creating the window.
    pub(super) fn prepare_desktop(&mut self, pref: ViewerRenderPref) {
        self.prefer_cuda_zero_copy.store(
            cfg!(any(target_os = "linux", target_os = "windows")) && pref != ViewerRenderPref::Sdl,
            Ordering::Release,
        );
    }

    pub(super) fn display_opened(&self, is_cuda_gl: bool) {
        // Never re-enable CUDA if the decoder already rejected a surface.
        // An in-flight CUDA frame is recovered by present_gl_or_fallback.
        if !is_cuda_gl {
            self.prefer_cuda_zero_copy.store(false, Ordering::Release);
        }
    }
}

pub(crate) fn should_hide_local_cursor(
    enable_input: bool,
    mouse_in_viewport: bool,
    window_focused: bool,
    host_locked: bool,
    remote_cursor_active: bool,
) -> bool {
    enable_input && mouse_in_viewport && window_focused && !host_locked && remote_cursor_active
}

struct CachedNativeCursor {
    shape_version: u64,
    cursor: SdlCursor,
}

/// Manages the Viewer's OS hardware cursor so active control renders the remote
/// pointer shape natively at 0 ms network latency and restores safely on Drop.
pub(super) struct ViewerCursorController<'a> {
    mouse: &'a MouseUtil,
    default_cursor: Option<SdlCursor>,
    native_cursor: Option<CachedNativeCursor>,
    local_cursor_hidden: bool,
    using_native_remote: bool,
}

impl<'a> ViewerCursorController<'a> {
    pub(super) fn new(mouse: &'a MouseUtil) -> Self {
        Self {
            mouse,
            default_cursor: SdlCursor::from_system(SystemCursor::Arrow).ok(),
            native_cursor: None,
            local_cursor_hidden: false,
            using_native_remote: false,
        }
    }

    fn build_native_cursor(bmp: &CursorBitmap) -> Option<SdlCursor> {
        let pitch = bmp.width.checked_mul(4)?;
        let mut rgba = bmp.rgba.clone();
        let surface = Surface::from_data(
            &mut rgba,
            bmp.width,
            bmp.height,
            pitch,
            PixelFormatEnum::RGBA32,
        )
        .ok()?;
        SdlCursor::from_surface(surface, bmp.hotspot_x, bmp.hotspot_y).ok()
    }

    fn set_visible(&mut self, visible: bool) {
        let hide = !visible;
        if hide != self.local_cursor_hidden {
            self.mouse.show_cursor(visible);
            self.local_cursor_hidden = hide;
        }
    }

    fn restore_default_cursor(&mut self) {
        if self.using_native_remote {
            if let Some(ref c) = self.default_cursor {
                c.set();
            }
            self.using_native_remote = false;
        }
    }

    pub(super) fn is_using_native_remote(&self) -> bool {
        self.using_native_remote
    }

    pub(super) fn is_local_cursor_hidden(&self) -> bool {
        self.local_cursor_hidden
    }

    /// Synchronizes OS cursor shape/visibility and returns `true` when the OS
    /// hardware cursor is actively displaying the remote cursor shape.
    pub(super) fn sync(
        &mut self,
        control_remote_cursor: bool,
        remote_visible: bool,
        shape: Option<&Arc<CursorBitmap>>,
        shape_version: u64,
        has_overlay_fallback: bool,
    ) -> bool {
        if control_remote_cursor && remote_visible {
            if let Some(bmp) = shape {
                let needs_build = self
                    .native_cursor
                    .as_ref()
                    .is_none_or(|c| c.shape_version != shape_version);
                if needs_build {
                    if let Some(new_cur) = Self::build_native_cursor(bmp) {
                        new_cur.set();
                        self.native_cursor = Some(CachedNativeCursor {
                            shape_version,
                            cursor: new_cur,
                        });
                        self.using_native_remote = true;
                    } else {
                        self.restore_default_cursor();
                    }
                } else if !self.using_native_remote {
                    if let Some(ref cached) = self.native_cursor {
                        cached.cursor.set();
                        self.using_native_remote = true;
                    }
                }
            } else {
                self.restore_default_cursor();
            }

            if self.using_native_remote {
                self.set_visible(true);
                return true;
            }
            self.set_visible(!has_overlay_fallback);
            return false;
        }

        self.restore_default_cursor();
        self.set_visible(!(control_remote_cursor && !remote_visible));
        false
    }
}

impl Drop for ViewerCursorController<'_> {
    fn drop(&mut self) {
        if let Some(ref c) = self.default_cursor {
            c.set();
        }
        self.native_cursor = None;
        self.mouse.show_cursor(true);
    }
}

pub(crate) struct ViewCursorOverlay<'tex, 'r> {
    pub(super) tex: &'r sdl2::render::Texture<'tex>,
    pub(super) shape_w: u32,
    pub(super) shape_h: u32,
    pub(super) hotspot_x: i32,
    pub(super) hotspot_y: i32,
    pub(super) position: OverlayPosition,
}

pub(crate) struct ViewOsdOverlay<'tex, 'r> {
    pub(super) tex: &'r sdl2::render::Texture<'tex>,
    pub(super) width: u32,
    pub(super) height: u32,
}

pub(super) struct CachedOverlayOsd<'a> {
    pub(super) version: u64,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) texture: sdl2::render::Texture<'a>,
}

impl<'a> CachedOverlayOsd<'a> {
    pub(super) fn view(&self) -> ViewOsdOverlay<'a, '_> {
        ViewOsdOverlay {
            tex: &self.texture,
            width: self.width,
            height: self.height,
        }
    }

    pub(super) fn sync(
        slot: &mut Option<Self>,
        creator: &'a SdlCreator,
        (width, height): (u32, u32),
        version: u64,
        rgba: &[u8],
    ) -> Result<()> {
        let Some(tc) = creator.get() else {
            return Ok(());
        };
        if width == 0 || height == 0 {
            *slot = None;
            return Ok(());
        }
        let pitch = width as usize * 4;
        if let Some(c) = slot
            .as_mut()
            .filter(|c| c.width == width && c.height == height)
        {
            if c.version != version {
                c.texture.update(None, rgba, pitch)?;
                c.version = version;
            }
        } else {
            let mut texture =
                tc.create_texture_streaming(PixelFormatEnum::RGBA32, width, height)?;
            texture.update(None, rgba, pitch)?;
            texture.set_blend_mode(sdl2::render::BlendMode::Blend);
            *slot = Some(Self {
                version,
                width,
                height,
                texture,
            });
        }
        Ok(())
    }
}

#[cfg_attr(
    not(any(target_os = "linux", target_os = "windows")),
    allow(unused_variables)
)]
pub(super) fn osd_renderer(display: &ViewerDisplay, rname: &str, zero_copy: bool) -> OsdRenderer {
    match display {
        ViewerDisplay::Sdl(_) => OsdRenderer::Sdl(format!("SDL ({rname})")),
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        ViewerDisplay::CudaGl(_) if zero_copy => OsdRenderer::CudaGlZeroCopy,
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        ViewerDisplay::CudaGl(_) => OsdRenderer::CudaGlCpu,
    }
}

pub(super) struct OsdViewState {
    pub(super) stream_w: u32,
    pub(super) stream_h: u32,
    pub(super) fullscreen: bool,
    pub(super) grabbed: bool,
    pub(super) one_to_one: bool,
    pub(super) host_locked: bool,
    pub(super) reconnect_banner: Option<String>,
    pub(super) input_block_reason: Option<String>,
}

pub(super) fn collect_osd_snapshot(
    now: Instant,
    shared: &ViewerUiShared,
    osd_sampler: &mut OsdSampler,
    renderer: OsdRenderer,
    view: OsdViewState,
) -> OsdSnapshot {
    let OsdViewState {
        stream_w,
        stream_h,
        fullscreen,
        grabbed,
        one_to_one,
        host_locked,
        reconnect_banner,
        input_block_reason,
    } = view;
    let (host_name, encoder_label, monitor_badge) = {
        let g = super::shared::lock_unpoison(&shared.display.display_meta);
        (
            g.host_name.clone(),
            g.encoder_label.clone(),
            format_monitor_badge(&g.monitors, g.active_monitor),
        )
    };
    let src_opt = shared.with_recorder(|r| r.osd_source_snapshot());

    if let Some(src) = src_opt {
        let total_dropped = src.seq_gap_dropped.saturating_add(src.present_overwritten);
        let rates = osd_sampler.sample_rates(OsdCounterSample {
            now,
            session_id: src.session_id,
            video_bytes: src.video_bytes,
            udp_rx_bytes: src.quic.udp_rx_bytes,
            udp_tx_bytes: src.quic.udp_tx_bytes,
            presented_frames: src.presented_frames,
            frames_dropped: total_dropped,
            pli_requests: src.pli_requests,
            codec_errors: src.decode_errors,
        });
        let report = osd_sampler.latency_report(now);
        OsdSnapshot {
            width: if stream_w > 0 { stream_w } else { src.width },
            height: if stream_h > 0 { stream_h } else { src.height },
            chroma: src.chroma,
            display_fps: rates.display_fps,
            video_bitrate_kbps: rates.video_bitrate_kbps,
            udp_rx_kbps: rates.udp_rx_kbps,
            udp_tx_kbps: rates.udp_tx_kbps,
            report,
            quic_rtt_ms: Some(src.quic.rtt_us as f64 / 1000.0),
            ping_min_rtt_ms: src.ping_min_rtt_ms,
            frames_dropped: total_dropped,
            seq_gap_dropped: src.seq_gap_dropped,
            pli_requests: src.pli_requests,
            codec_errors: src.decode_errors,
            recent_frames_dropped: rates.recent_frames_dropped,
            recent_pli_requests: rates.recent_pli_requests,
            recent_codec_errors: rates.recent_codec_errors,
            encoder: src.encoder,
            decoder: src.decoder,
            renderer,
            host_name,
            fullscreen,
            grabbed,
            one_to_one,
            host_locked,
            reconnect_banner,
            monitor_badge,
            input_block_reason,
        }
    } else {
        OsdSnapshot {
            width: stream_w,
            height: stream_h,
            chroma: "-",
            display_fps: None,
            video_bitrate_kbps: None,
            udp_rx_kbps: None,
            udp_tx_kbps: None,
            report: None,
            quic_rtt_ms: None,
            ping_min_rtt_ms: None,
            frames_dropped: 0,
            seq_gap_dropped: 0,
            pli_requests: 0,
            codec_errors: 0,
            recent_frames_dropped: 0,
            recent_pli_requests: 0,
            recent_codec_errors: 0,
            encoder: encoder_label,
            decoder: "none".to_string(),
            renderer,
            host_name,
            fullscreen,
            grabbed,
            one_to_one,
            host_locked,
            reconnect_banner,
            monitor_badge,
            input_block_reason,
        }
    }
}

pub(super) struct CachedOverlayCursor<'a> {
    pub(super) shape_version: u64,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) hotspot_x: i32,
    pub(super) hotspot_y: i32,
    pub(super) texture: sdl2::render::Texture<'a>,
}

pub(crate) struct SdlTexTarget<'a, 't> {
    pub(crate) creator: &'a sdl2::render::TextureCreator<sdl2::video::WindowContext>,
    pub(crate) texture: &'t mut sdl2::render::Texture<'a>,
    pub(crate) tex_w: &'t mut u32,
    pub(crate) tex_h: &'t mut u32,
    pub(crate) tex_format: &'t mut PixelFormat,
}

pub(crate) fn present_frame<'a, 'ov>(
    canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
    target: &mut SdlTexTarget<'a, '_>,
    frame: &RawFrame,
    osd_overlay: Option<&ViewOsdOverlay<'a, 'ov>>,
    cursor_overlay: Option<&ViewCursorOverlay<'a, 'ov>>,
) -> Result<bool> {
    present_frame_timed(canvas, target, frame, osd_overlay, cursor_overlay, None)
}

pub(super) fn present_frame_timed<'a, 'ov>(
    canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
    target: &mut SdlTexTarget<'a, '_>,
    frame: &RawFrame,
    osd_overlay: Option<&ViewOsdOverlay<'a, 'ov>>,
    cursor_overlay: Option<&ViewCursorOverlay<'a, 'ov>>,
    times: Option<&mut RenderTimes>,
) -> Result<bool> {
    present_frame_with_panels(
        canvas,
        target,
        frame,
        osd_overlay,
        None,
        cursor_overlay,
        times,
    )
}

pub(super) fn present_frame_with_panels<'a, 'ov>(
    canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
    target: &mut SdlTexTarget<'a, '_>,
    frame: &RawFrame,
    osd_overlay: Option<&ViewOsdOverlay<'a, 'ov>>,
    toolbar: Option<&ViewOsdOverlay<'a, 'ov>>,
    cursor_overlay: Option<&ViewCursorOverlay<'a, 'ov>>,
    mut times: Option<&mut RenderTimes>,
) -> Result<bool> {
    let SdlTexTarget {
        creator: texture_creator,
        texture,
        tex_w,
        tex_h,
        tex_format,
    } = target;
    if frame.width != **tex_w || frame.height != **tex_h || frame.format != **tex_format {
        let start = times.as_ref().map(|_| Instant::now());
        **tex_w = frame.width.max(1);
        **tex_h = frame.height.max(1);
        **tex_format = frame.format;
        let sdl_fmt = match **tex_format {
            PixelFormat::Bgra => PixelFormatEnum::BGRA32,
            PixelFormat::I420 => PixelFormatEnum::IYUV,
            PixelFormat::Nv12 => PixelFormatEnum::NV12,
            other => bail!("unsupported SDL presentation pixel format: {other:?}"),
        };
        **texture = texture_creator
            .create_texture_streaming(sdl_fmt, **tex_w, **tex_h)
            .context("recreate SDL2 streaming texture")?;
        if let (Some(p), Some(t)) = (times.as_deref_mut(), start) {
            p.texture_recreate_us = t.elapsed().as_micros() as u64;
        }
    }

    let update = times.as_ref().map(|_| Instant::now());
    let uploaded = match frame.format {
        PixelFormat::Bgra => {
            let min_stride = (frame.width as usize).checked_mul(4);
            let needed = (frame.stride as usize).checked_mul(frame.height as usize);
            if let (Some(ms), Some(n)) = (min_stride, needed) {
                if (frame.stride as usize) >= ms && frame.data.len() >= n {
                    texture
                        .update(None, &frame.data[..n], frame.stride as usize)
                        .map_err(|e| anyhow!("SDL2 update BGRA failed: {e}"))?;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        }
        PixelFormat::I420 => {
            let y_len = (frame.width as usize).checked_mul(frame.height as usize);
            let uv_w = (frame.width / 2) as usize;
            let uv_h = (frame.height / 2) as usize;
            let uv_len = uv_w.checked_mul(uv_h);
            let total_needed = y_len
                .and_then(|y| uv_len.and_then(|uv| uv.checked_mul(2).and_then(|u2| y.checked_add(u2).map(|tot| (y, uv, tot)))));
            if let Some((y_len, uv_len, total)) = total_needed {
                if frame.width > 0 && frame.height > 0 && frame.data.len() >= total {
                    let y_plane = &frame.data[..y_len];
                    let u_plane = &frame.data[y_len..y_len + uv_len];
                    let v_plane = &frame.data[y_len + uv_len..y_len + 2 * uv_len];
                    texture
                        .update_yuv(
                            None,
                            y_plane,
                            frame.width as usize,
                            u_plane,
                            uv_w,
                            v_plane,
                            uv_w,
                        )
                        .map_err(|e| anyhow!("SDL2 update_yuv failed: {e}"))?;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        }
        PixelFormat::Nv12 => {
            let y_len = (frame.width as usize).checked_mul(frame.height as usize);
            let uv_len = (frame.width as usize).checked_mul((frame.height / 2) as usize);
            let total_needed = y_len.and_then(|y| uv_len.and_then(|uv| y.checked_add(uv)));
            if let Some(total) = total_needed {
                if frame.width.is_multiple_of(2)
                    && frame.height.is_multiple_of(2)
                    && frame.width > 0
                    && frame.height > 0
                    && frame.data.len() >= total
                {
                    texture
                        .update(None, &frame.data[..total], frame.width as usize)
                        .map_err(|e| anyhow!("SDL2 update NV12 failed: {e}"))?;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        }
        _ => false,
    };

    if let (Some(p), Some(t)) = (times.as_deref_mut(), update) {
        p.texture_update_us = t.elapsed().as_micros() as u64;
    }
    if uploaded {
        let draw = times.as_ref().map(|_| Instant::now());
        render_viewport_with_cursor(
            canvas,
            texture,
            frame.width,
            frame.height,
            osd_overlay,
            toolbar,
            cursor_overlay,
        )?;
        if let (Some(p), Some(t)) = (times, draw) {
            p.draw_present_us = t.elapsed().as_micros() as u64;
        }
    }
    Ok(uploaded)
}

fn draw_panels(
    canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
    (w, h): (u32, u32),
    osd: Option<&ViewOsdOverlay<'_, '_>>,
    toolbar: Option<&ViewOsdOverlay<'_, '_>>,
) -> Result<()> {
    let mut copy = |panel: &ViewOsdOverlay<'_, '_>, (x, y, width, height)| {
        canvas
            .copy(panel.tex, None, Some(Rect::new(x, y, width, height)))
            .map_err(|e| anyhow!("SDL2 panel copy failed: {e}"))
    };
    if let Some(o) = osd {
        copy(o, compute_osd_rect(w, h, o.width, o.height))?;
    }
    if let Some(t) = toolbar {
        copy(
            t,
            crate::viewport::compute_toolbar_rect(w, h, t.width, t.height),
        )?;
    }
    Ok(())
}

pub(super) fn render_osd_only(
    canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
    osd: Option<&ViewOsdOverlay<'_, '_>>,
    toolbar: Option<&ViewOsdOverlay<'_, '_>>,
) -> Result<()> {
    let output = canvas
        .output_size()
        .unwrap_or_else(|_| canvas.window().size());
    canvas.clear();
    draw_panels(canvas, output, osd, toolbar)?;
    canvas.present();
    Ok(())
}

pub(super) fn render_viewport_with_cursor<'a, 'ov>(
    canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
    texture: &sdl2::render::Texture<'a>,
    frame_w: u32,
    frame_h: u32,
    osd_overlay: Option<&ViewOsdOverlay<'a, 'ov>>,
    toolbar: Option<&ViewOsdOverlay<'a, 'ov>>,
    cursor_overlay: Option<&ViewCursorOverlay<'a, 'ov>>,
) -> Result<()> {
    let (out_w, out_h) = canvas
        .output_size()
        .unwrap_or_else(|_| canvas.window().size());
    let (vx, vy, vw, vh) = compute_viewport_rect(out_w, out_h, frame_w, frame_h);
    canvas.clear();
    canvas
        .copy(texture, None, Some(Rect::new(vx, vy, vw, vh)))
        .map_err(|e| anyhow!("SDL2 canvas copy failed: {e}"))?;
    draw_panels(canvas, (out_w, out_h), osd_overlay, toolbar)?;
    if let Some(ov) = cursor_overlay {
        let dst = ov.position.cursor_rect(
            (frame_w, frame_h),
            (vx, vy, vw, vh),
            (ov.shape_w, ov.shape_h),
            (ov.hotspot_x, ov.hotspot_y),
        );
        canvas
            .copy(ov.tex, None, Some(dst))
            .map_err(|e| anyhow!("SDL2 cursor overlay copy failed: {e}"))?;
    }
    canvas.present();
    Ok(())
}

pub(super) fn toggle_fullscreen(
    window: &mut sdl2::video::Window,
    fullscreen: &mut bool,
    one_to_one: &mut bool,
    redraw_state: &mut ViewerRedrawState,
) {
    let next = !*fullscreen;
    let mode = if next {
        sdl2::video::FullscreenType::Desktop
    } else {
        sdl2::video::FullscreenType::Off
    };
    match window.set_fullscreen(mode) {
        Ok(()) => {
            *fullscreen = next;
            if next {
                *one_to_one = false;
            }
            redraw_state.request_redraw();
            info!(target: super::LOG_TARGET, fullscreen = *fullscreen, "toggled viewer borderless fullscreen");
        }
        Err(err) => {
            warn!(target: super::LOG_TARGET, error = %err, "failed to toggle viewer borderless fullscreen");
        }
    }
}

pub(super) fn toggle_one_to_one(
    window: &mut sdl2::video::Window,
    one_to_one: &mut bool,
    fullscreen: &mut bool,
    tex_w: u32,
    tex_h: u32,
) {
    if *fullscreen {
        if let Err(err) = window.set_fullscreen(sdl2::video::FullscreenType::Off) {
            warn!(target: super::LOG_TARGET, error = %err, "failed to exit fullscreen before 1:1 resize");
        } else {
            *fullscreen = false;
        }
    }
    *one_to_one = !*one_to_one;
    let (target_w, target_h) = if *one_to_one {
        (tex_w, tex_h)
    } else {
        fit_window_size(tex_w, tex_h, 1280, 720)
    };
    let _ = window.set_size(target_w, target_h);
}

pub(crate) fn fit_window_size(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w <= max_w && src_h <= max_h {
        return (src_w.max(VIEWER_MIN_WIDTH), src_h.max(VIEWER_MIN_HEIGHT));
    }
    let scale_w = max_w as f64 / src_w.max(1) as f64;
    let scale_h = max_h as f64 / src_h.max(1) as f64;
    let scale = scale_w.min(scale_h);
    (
        ((src_w as f64 * scale).round() as u32).max(VIEWER_MIN_WIDTH),
        ((src_h as f64 * scale).round() as u32).max(VIEWER_MIN_HEIGHT),
    )
}

#[cfg(test)]
#[test]
#[ignore = "run separately with SDL_VIDEODRIVER=dummy"]
fn toolbar_sdl_software_readback() -> Result<()> {
    let sdl = sdl2::init().map_err(anyhow::Error::msg)?;
    let video = sdl.video().map_err(anyhow::Error::msg)?;
    let window = video.window("toolbar", 800, 600).hidden().build()?;
    let mut canvas = window.into_canvas().software().build()?;
    let creator = OnceCell::from(canvas.texture_creator());
    let mut cache = None;
    let color = [255, 17, 191, 255];
    CachedOverlayOsd::sync(&mut cache, &creator, (520, 34), 1, &color.repeat(520 * 34))?;
    // A stable version must keep the original texture even with different input bytes.
    CachedOverlayOsd::sync(&mut cache, &creator, (520, 34), 1, &[])?;
    let bar = cache.as_ref().map(CachedOverlayOsd::view);
    let pixel = |c: &sdl2::render::Canvas<sdl2::video::Window>, x, y| {
        c.read_pixels(Rect::new(x, y, 1, 1), PixelFormatEnum::RGBA32)
            .map_err(anyhow::Error::msg)
    };
    render_osd_only(&mut canvas, None, bar.as_ref())?;
    assert_eq!(pixel(&canvas, 140, 0)?, color);
    assert_ne!(pixel(&canvas, 139, 0)?, color);
    assert_ne!(pixel(&canvas, 400, 34)?, color);
    let frame = [31, 125, 142, 255];
    let mut texture = creator
        .get()
        .context("texture creator")?
        .create_texture_streaming(PixelFormatEnum::RGBA32, 8, 6)?;
    texture.update(None, &frame.repeat(48), 32)?;
    render_viewport_with_cursor(&mut canvas, &texture, 8, 6, None, bar.as_ref(), None)?;
    assert_eq!(pixel(&canvas, 400, 0)?, color);
    assert_eq!(pixel(&canvas, 400, 300)?, frame);
    render_osd_only(&mut canvas, None, None)?;
    assert_ne!(pixel(&canvas, 400, 0)?, color);
    Ok(())
}
