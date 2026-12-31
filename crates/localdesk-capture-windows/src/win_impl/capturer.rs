//! Desktop Duplication frame acquisition, recovery and cursor updates.

use super::pipeline::{acquire_dxgi_pipeline, list_dxgi_monitors};
use super::surface::{
    enable_dpi_awareness, read_texture_via_staging, D3D11CapturedSurface, GpuRing,
};
use crate::display_mode::{gdi::Gdi, watchdog::ProcessWatchdog, ResolutionMatchController};
use crate::dxgi::AcquiredFrameGuard;
use crate::monitor::parse_d3d11_zerocopy_env;
use crate::{
    pointer_shape_to_rgba, DxgiInitialFrameGate, MonitorBounds, MonitorInfo, PointerShape,
    PointerShapeKind, PointerState,
};
use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::{
    push_recycled_frame_buffer, CaptureMonitor, CapturedFrame, CursorBitmap, CursorUpdate,
    GpuRawFrame, RawFrame, ScreenCapturer,
};
use localdesk_proto::{cursor_shape_hash, unix_now_us, PixelFormat};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11DeviceContext, ID3D11Texture2D, D3D11_TEXTURE2D_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_MORE_DATA, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(uPeriod: u32) -> u32;
    fn timeEndPeriod(uPeriod: u32) -> u32;
}

/// DXGI Desktop Duplication screen capturer for Windows 8+/10/11.
pub struct DxgiCapturer {
    override_mode: Option<ResolutionMatchController<Gdi, ProcessWatchdog>>,
    context: ID3D11DeviceContext,
    output1: IDXGIOutput1,
    duplication: Option<IDXGIOutputDuplication>,
    staging: Arc<Mutex<ID3D11Texture2D>>,
    gpu_ring: Option<GpuRing>,
    gpu_zerocopy_enabled: bool,
    bounds: MonitorBounds,
    monitors: Vec<MonitorInfo>,
    active_monitor_index: usize,
    monitor_selector: Option<String>,
    shared_bounds: Arc<Mutex<MonitorBounds>>,
    pointer: PointerState,
    pointer_buf: Vec<u8>,
    pending_cursor: Option<CursorUpdate>,
    current_cursor_bitmap: Option<CursorBitmap>,
    last_emitted_shape_hash: Option<u64>,
    last_cursor_pos: Option<(f32, f32)>,
    last_cursor_visible: Option<bool>,
    initial_gate: DxgiInitialFrameGate,
    last_recreate_warn: Option<Instant>,
    recycled_bufs: Vec<Vec<u8>>,
    seq: u64,
    timer_period_1ms: bool,
}

// D3D11 immediate context and IDXGIOutputDuplication are driven exclusively by the
// single owning ScreenCapturer thread via `&mut self`.
unsafe impl Send for DxgiCapturer {}

impl Drop for DxgiCapturer {
    fn drop(&mut self) {
        if let Err(err) = self.restore_resolution() {
            warn!(error = %err, "failed to restore display mode during capturer shutdown");
        }
        unsafe {
            let _ = SetThreadExecutionState(ES_CONTINUOUS);
            if self.timer_period_1ms {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

impl DxgiCapturer {
    /// Enumerates hardware DXGI adapters and attached desktop outputs, skipping empty
    /// virtual adapters and preferring the primary monitor (`(0, 0)`).
    pub fn new() -> Result<Self> {
        Self::new_with_monitor(None)
    }

    /// Enumerates hardware DXGI outputs and selects a monitor matching `monitor`
    /// (`None`, `"primary"`, numeric index `"0"`, or device/adapter name substring).
    pub fn new_with_monitor(monitor: Option<&str>) -> Result<Self> {
        enable_dpi_awareness();
        let monitor_selector = monitor
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let pipe = acquire_dxgi_pipeline(monitor_selector.as_deref(), false)?;

        let timer_period_1ms = unsafe {
            let _ = SetThreadExecutionState(
                ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED,
            );
            timeBeginPeriod(1) == 0
        };
        let gpu_zerocopy_enabled = parse_d3d11_zerocopy_env(
            std::env::var("LOCALDESK_WIN_D3D11_ZEROCOPY").ok().as_deref(),
        );
        info!(target: super::LOG_TARGET,
            gpu_zerocopy_enabled = gpu_zerocopy_enabled && pipe.gpu_ring.is_some(),
            device_gen = pipe.gpu_ring.as_ref().map(|ring| ring.device.generation()),
            "initialized DXGI Desktop Duplication capturer"
        );

        let shared_bounds = Arc::new(Mutex::new(pipe.bounds));
        Ok(Self {
            override_mode: None,
            context: pipe.context,
            output1: pipe.output1,
            duplication: Some(pipe.duplication),
            staging: pipe.staging,
            gpu_ring: pipe.gpu_ring,
            gpu_zerocopy_enabled,
            bounds: pipe.bounds,
            monitors: pipe.monitors,
            active_monitor_index: pipe.active_monitor_index,
            monitor_selector,
            shared_bounds,
            pointer: PointerState::default(),
            pointer_buf: Vec::new(),
            pending_cursor: None,
            current_cursor_bitmap: None,
            last_emitted_shape_hash: None,
            last_cursor_pos: None,
            last_cursor_visible: None,
            initial_gate: DxgiInitialFrameGate::new(pipe.clean_bgra),
            last_recreate_warn: None,
            recycled_bufs: Vec::with_capacity(2),
            seq: 0,
            timer_period_1ms,
        })
    }

    pub fn shared_monitor_bounds(&self) -> Arc<Mutex<MonitorBounds>> {
        Arc::clone(&self.shared_bounds)
    }

    fn recreate_duplication(&mut self, reason: &str) -> Result<()> {
        self.recreate_duplication_inner(reason, true, None)
    }

    fn recreate_duplication_inner(
        &mut self,
        reason: &str,
        fallback_to_primary: bool,
        transition: Option<(&str, (u32, u32))>,
    ) -> Result<()> {
        let started = Instant::now();
        let old_bounds = self.bounds;
        self.duplication = None;

        let pipeline = if let Some((device, expected)) = transition {
            crate::dxgi::acquire_after_mode_change(
                expected,
                || {
                    let pipe = acquire_dxgi_pipeline(Some(device), false)?;
                    if pipe.monitors.get(pipe.active_monitor_index).is_none_or(|m| m.name != device) {
                        bail!("DXGI returned a different display during mode transition");
                    }
                    let size = (pipe.bounds.width, pipe.bounds.height);
                    Ok((pipe, size))
                },
                std::thread::sleep,
            )
        } else {
            acquire_dxgi_pipeline(self.monitor_selector.as_deref(), fallback_to_primary)
        };
        match pipeline {
            Ok(pipe) => {
                self.context = pipe.context;
                self.output1 = pipe.output1;
                self.duplication = Some(pipe.duplication);
                self.staging = pipe.staging;
                self.gpu_ring = pipe.gpu_ring;
                self.bounds = pipe.bounds;
                self.monitors = pipe.monitors;
                self.active_monitor_index = pipe.active_monitor_index;
                self.initial_gate = DxgiInitialFrameGate::new(pipe.clean_bgra);
                self.pointer = PointerState::default();
                self.pending_cursor = None;
                self.current_cursor_bitmap = None;
                self.last_emitted_shape_hash = None;
                self.last_cursor_pos = None;
                self.last_cursor_visible = None;
                self.last_recreate_warn = None;
                if let Ok(mut guard) = self.shared_bounds.lock() {
                    *guard = pipe.bounds;
                }
                info!(target: super::LOG_TARGET,
                    reason,
                    active_monitor_index = self.active_monitor_index,
                    old_w = old_bounds.width,
                    old_h = old_bounds.height,
                    new_w = pipe.bounds.width,
                    new_h = pipe.bounds.height,
                    new_left = pipe.bounds.left,
                    new_top = pipe.bounds.top,
                    recovery_ms = started.elapsed().as_secs_f64() * 1000.0,
                    "recreated DXGI desktop duplication pipeline"
                );
                Ok(())
            }
            Err(err) => {
                self.duplication = None;
                let should_warn = self
                    .last_recreate_warn
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(2));
                if should_warn {
                    self.last_recreate_warn = Some(Instant::now());
                    warn!(target: super::LOG_TARGET,
                        reason,
                        error = %err,
                        "failed to recreate DXGI desktop duplication pipeline"
                    );
                }
                Err(err)
            }
        }
    }

    fn update_pointer_from_info(&mut self, frame_info: &DXGI_OUTDUPL_FRAME_INFO) {
        if frame_info.LastMouseUpdateTime == 0 {
            return;
        }
        let Some(ref duplication) = self.duplication else {
            return;
        };
        self.pointer.visible = frame_info.PointerPosition.Visible.as_bool();
        self.pointer.x = frame_info.PointerPosition.Position.x;
        self.pointer.y = frame_info.PointerPosition.Position.y;

        let buf_size = frame_info.PointerShapeBufferSize;
        let mut shape_to_emit: Option<CursorBitmap> = None;
        if buf_size > 0 {
            if self.pointer_buf.len() < buf_size as usize {
                self.pointer_buf.resize(buf_size as usize, 0);
            }
            let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            let mut required: u32 = 0;
            let mut res = unsafe {
                duplication.GetFramePointerShape(
                    self.pointer_buf.len() as u32,
                    self.pointer_buf.as_mut_ptr() as *mut core::ffi::c_void,
                    &mut required,
                    &mut shape_info,
                )
            };
            if let Err(ref e) = res {
                if e.code() == DXGI_ERROR_MORE_DATA && required > 0 {
                    self.pointer_buf.resize(required as usize, 0);
                    res = unsafe {
                        duplication.GetFramePointerShape(
                            required,
                            self.pointer_buf.as_mut_ptr() as *mut core::ffi::c_void,
                            &mut required,
                            &mut shape_info,
                        )
                    };
                }
            }
            if let Err(err) = res {
                debug!(target: super::LOG_TARGET, error = %err, "GetFramePointerShape failed");
            } else {
                let kind = match shape_info.Type as i32 {
                    t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 => {
                        Some(PointerShapeKind::Monochrome)
                    }
                    t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 => {
                        Some(PointerShapeKind::Color)
                    }
                    t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 => {
                        Some(PointerShapeKind::MaskedColor)
                    }
                    other => {
                        debug!(target: super::LOG_TARGET, kind = other, "unsupported DXGI pointer shape type");
                        None
                    }
                };
                if let Some(kind) = kind {
                    let copy_len = (required as usize).min(self.pointer_buf.len());
                    let shape = PointerShape {
                        kind,
                        width: shape_info.Width,
                        height: shape_info.Height,
                        pitch: shape_info.Pitch,
                        hotspot_x: shape_info.HotSpot.x,
                        hotspot_y: shape_info.HotSpot.y,
                        data: self.pointer_buf[..copy_len].to_vec(),
                    };
                    if let Some(conv) = pointer_shape_to_rgba(&shape) {
                        let shape_hash = cursor_shape_hash(
                            conv.width,
                            conv.height,
                            conv.hotspot_x,
                            conv.hotspot_y,
                            &conv.rgba,
                        );
                        let bmp = CursorBitmap {
                            shape_hash,
                            width: conv.width,
                            height: conv.height,
                            hotspot_x: conv.hotspot_x,
                            hotspot_y: conv.hotspot_y,
                            rgba: conv.rgba,
                        };
                        if self.last_emitted_shape_hash != Some(bmp.shape_hash) {
                            self.last_emitted_shape_hash = Some(bmp.shape_hash);
                            shape_to_emit = Some(bmp.clone());
                        }
                        self.current_cursor_bitmap = Some(bmp);
                    }
                    self.pointer.shape = Some(shape);
                }
            }
        }

        let pos = self.normalized_cursor_pos();
        let pos_changed = match (self.last_cursor_pos, pos) {
            (Some((lx, ly)), (nx, ny)) => (lx - nx).abs() > 1e-5 || (ly - ny).abs() > 1e-5,
            (None, _) => true,
        };
        let vis_changed = self.last_cursor_visible != Some(self.pointer.visible);
        self.last_cursor_pos = Some(pos);
        self.last_cursor_visible = Some(self.pointer.visible);

        if shape_to_emit.is_some() || pos_changed || vis_changed {
            let prev_shape = self.pending_cursor.take().and_then(|prev| prev.shape);
            self.pending_cursor = Some(CursorUpdate {
                pos: Some(pos),
                visible: self.pointer.visible,
                shape: shape_to_emit.or(prev_shape),
            });
        }
    }

    fn normalized_cursor_pos(&self) -> (f32, f32) {
        let (hx, hy) = self
            .current_cursor_bitmap
            .as_ref()
            .map(|b| (b.hotspot_x, b.hotspot_y))
            .or_else(|| {
                self.pointer
                    .shape
                    .as_ref()
                    .map(|s| (s.hotspot_x, s.hotspot_y))
            })
            .unwrap_or((0, 0));
        let px = self.pointer.x + hx;
        let py = self.pointer.y + hy;
        let span_w = self.bounds.width.saturating_sub(1).max(1) as f32;
        let span_h = self.bounds.height.saturating_sub(1).max(1) as f32;
        (
            (px as f32 / span_w).clamp(0.0, 1.0),
            (py as f32 / span_h).clamp(0.0, 1.0),
        )
    }

    fn emit_raw_frame(&mut self, data: Vec<u8>, capture_us: u64) -> RawFrame {
        let w = self.bounds.width;
        let h = self.bounds.height;
        let seq = self.seq;
        self.seq += 1;
        RawFrame {
            seq,
            width: w,
            height: h,
            stride: w * 4,
            format: PixelFormat::Bgra,
            data,
            dirty_rects: Vec::new(),
            capture_us,
        }
    }

    fn emit_gpu_frame(
        &mut self,
        surface: Arc<D3D11CapturedSurface>,
        capture_us: u64,
    ) -> GpuRawFrame {
        let w = self.bounds.width;
        let h = self.bounds.height;
        let seq = self.seq;
        self.seq += 1;
        GpuRawFrame {
            seq,
            width: w,
            height: h,
            stride: w * 4,
            format: PixelFormat::Bgra,
            dirty_rects: Vec::new(),
            capture_us,
            surface,
        }
    }

    fn acquire_frame_inner(&mut self, allow_gpu: bool) -> Result<Option<CapturedFrame>> {
        let Some(duplication) = &self.duplication else {
            std::thread::sleep(Duration::from_millis(50));
            let _ = self.recreate_duplication("retry_after_loss");
            return Ok(None);
        };

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;

        let acquire_res = unsafe {
            duplication.AcquireNextFrame(50, &mut frame_info, &mut resource)
        };
        let mut acquired = match acquire_res {
            Ok(()) => {
                let duplication = duplication.clone();
                AcquiredFrameGuard::new(move || {
                    // SAFETY: this guard owns one successful acquisition on this duplication.
                    let _ = unsafe { duplication.ReleaseFrame() };
                })
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                if let Some(clean) = self.initial_gate.take_fallback_if_pending() {
                    return Ok(Some(CapturedFrame::Cpu(
                        self.emit_raw_frame(clean, unix_now_us()),
                    )));
                }
                return Ok(None);
            }
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                warn!(target: super::LOG_TARGET,
                    old_w = self.bounds.width,
                    old_h = self.bounds.height,
                    "DXGI_ERROR_ACCESS_LOST (mode/DPI/desktop switch); recreating DXGI pipeline"
                );
                let _ = self.recreate_duplication("access_lost");
                return Ok(None);
            }
            Err(e) => return Err(e).context("AcquireNextFrame failed"),
        };

        // Stamp immediately on AcquireNextFrame return so GPU CopyResource or
        // CPU staging CopyResource + Map/memcpy and ReleaseFrame are observable in telemetry.
        let acquired_us = unix_now_us();
        let mut pixel_data: Option<Vec<u8>> = None;
        let mut gpu_surface: Option<Arc<D3D11CapturedSurface>> = None;

        if frame_info.LastPresentTime != 0 {
            if let Some(res) = resource {
                let src_tex: ID3D11Texture2D = res
                    .cast()
                    .context("cast IDXGIResource to ID3D11Texture2D")?;

                let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                unsafe {
                    src_tex.GetDesc(&mut src_desc);
                }
                if src_desc.Width != self.bounds.width || src_desc.Height != self.bounds.height
                {
                    acquired.release();
                    warn!(target: super::LOG_TARGET,
                        old_w = self.bounds.width,
                        old_h = self.bounds.height,
                        tex_w = src_desc.Width,
                        tex_h = src_desc.Height,
                        "DXGI texture dimensions changed; recreating DXGI pipeline"
                    );
                    let _ = self.recreate_duplication("dimension_mismatch");
                    return Ok(None);
                }

                if let Some(ring) = self.gpu_ring.as_mut().filter(|_| allow_gpu) {
                    let slot = ring.acquire()?;
                    unsafe {
                        slot.device.context().CopyResource(&slot.texture, &src_tex);
                    }
                    gpu_surface = Some(slot);
                } else {
                    let staging = self
                        .staging
                        .lock()
                        .map_err(|_| anyhow!("DXGI staging texture mutex poisoned"))?;
                    pixel_data = Some(read_texture_via_staging(
                        &self.context,
                        &staging,
                        &src_tex,
                        self.bounds.width,
                        self.bounds.height,
                        &mut self.recycled_bufs,
                    )?);
                }
                self.initial_gate.on_real_frame();
            }
        }

        if frame_info.LastMouseUpdateTime != 0 {
            self.update_pointer_from_info(&frame_info);
        }

        drop(acquired);

        if let Some(surface) = gpu_surface {
            self.initial_gate.on_real_frame();
            return Ok(Some(CapturedFrame::Gpu(
                self.emit_gpu_frame(surface, acquired_us),
            )));
        }
        if let Some(buf) = pixel_data {
            self.initial_gate.on_real_frame();
            return Ok(Some(CapturedFrame::Cpu(
                self.emit_raw_frame(buf, acquired_us),
            )));
        }
        if let Some(clean) = self.initial_gate.take_fallback_if_pending() {
            return Ok(Some(CapturedFrame::Cpu(
                self.emit_raw_frame(clean, acquired_us),
            )));
        }

        Ok(None)
    }
}

impl ScreenCapturer for DxgiCapturer {
    fn supports_resolution_match(&self) -> bool {
        true
    }

    fn match_resolution(
        &mut self,
        w: u32,
        h: u32,
    ) -> Result<localdesk_core::ResolutionMatchOutcome> {
        let device = self
            .monitors
            .get(self.active_monitor_index)
            .context("missing active DXGI monitor")?
            .name
            .clone();
        if !list_dxgi_monitors()?
            .iter()
            .any(|m| m.name == device && m.bounds == self.bounds)
        {
            bail!("active DXGI display changed before resolution request");
        }
        let mut controller = match self.override_mode.take() {
            Some(controller) => controller,
            None => ResolutionMatchController::new(
                device.clone(),
                Gdi::new(&device)?,
                ProcessWatchdog::default(),
            ),
        };
        let result = controller.match_on_device(&device, w, h);
        if controller.is_active() {
            self.override_mode = Some(controller);
        }
        let applied = result?;
        if applied {
            if let Err(err) = self.recreate_duplication_inner(
                "resolution_matched", false, Some((&device, (w, h))),
            ) {
                self.restore_resolution()?;
                return Err(err);
            }
        }
        let (width, height) = self.resolution();
        Ok(localdesk_core::ResolutionMatchOutcome {
            applied,
            width,
            height,
            reason: if applied {
                "matched"
            } else {
                "already matched"
            }
            .into(),
        })
    }

    fn restore_resolution(&mut self) -> Result<bool> {
        let Some(mut controller) = self.override_mode.take() else {
            return Ok(false);
        };
        let (device, mode) = controller.original_display().context("missing display snapshot")?;
        let device = device.to_owned();
        let changed = controller.restore_resolution()?;
        if changed {
            self.recreate_duplication_inner(
                "resolution_restored", false, Some((&device, (mode.width, mode.height))),
            )?;
        }
        Ok(changed)
    }

    fn resolution(&self) -> (u32, u32) {
        (self.bounds.width, self.bounds.height)
    }

    fn monitors(&self) -> (Vec<CaptureMonitor>, usize) {
        let list = self
            .monitors
            .iter()
            .map(|m| CaptureMonitor {
                index: m.index,
                name: m.name.clone(),
                width: m.bounds.width,
                height: m.bounds.height,
                is_primary: m.is_primary,
            })
            .collect();
        (list, self.active_monitor_index)
    }

    fn switch_monitor(&mut self, index: usize) -> Result<bool> {
        let refreshed = list_dxgi_monitors().unwrap_or_else(|_| self.monitors.clone());
        if index >= refreshed.len() {
            bail!(
                "DXGI monitor index {index} out of range (count={})",
                refreshed.len()
            );
        }
        if index == self.active_monitor_index && self.duplication.is_some() {
            self.monitors = refreshed;
            return Ok(false);
        }
        self.restore_resolution()?;
        let prev_selector = self.monitor_selector.clone();
        self.monitor_selector = Some(index.to_string());
        match self.recreate_duplication_inner("viewer switch_monitor", false, None) {
            Ok(()) => Ok(true),
            Err(err) => {
                self.monitor_selector = prev_selector;
                let _ = self.recreate_duplication_inner(
                    "rollback after failed switch_monitor",
                    true,
                    None,
                );
                Err(err)
            }
        }
    }

    fn recycle_frame_buffer(&mut self, buf: Vec<u8>) {
        push_recycled_frame_buffer(&mut self.recycled_bufs, buf, 2);
    }

    fn take_cursor_update(&mut self) -> Option<CursorUpdate> {
        self.pending_cursor.take()
    }

    fn current_cursor_state(&self) -> Option<CursorUpdate> {
        let shape = self.current_cursor_bitmap.clone();
        if shape.is_none() && self.last_cursor_visible.is_none() {
            return None;
        }
        Some(CursorUpdate {
            pos: self.last_cursor_pos,
            visible: self.pointer.visible,
            shape,
        })
    }

    fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        match self.acquire_frame_inner(false)? {
            Some(CapturedFrame::Cpu(raw)) => Ok(Some(raw)),
            Some(CapturedFrame::Gpu(gpu)) => Ok(Some(gpu.to_cpu_raw_frame()?)),
            None => Ok(None),
        }
    }

    fn next_captured_frame(&mut self) -> Result<Option<CapturedFrame>> {
        self.acquire_frame_inner(self.gpu_zerocopy_enabled)
    }
}
