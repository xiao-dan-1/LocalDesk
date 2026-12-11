//! Windows desktop capture (DXGI Desktop Duplication) and input injection (`SendInput`).

/// Virtual-screen rectangle (`left`, `top`, `width`, `height`) of the captured monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorBounds {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

/// Converts normalized `[0.0, 1.0]` coordinates inside `mon` into Windows
/// `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` `[0..=65535]` integers
/// spanning `vscreen = (vx, vy, vw, vh)`.
pub fn monitor_norm_to_virtual_abs(
    nx: f32,
    ny: f32,
    mon: MonitorBounds,
    vscreen: (i32, i32, i32, i32),
) -> (i32, i32) {
    let (vx, vy, vw, vh) = vscreen;
    let cx = nx.clamp(0.0, 1.0);
    let cy = ny.clamp(0.0, 1.0);

    let mon_w = mon.width.max(1) as f64;
    let mon_h = mon.height.max(1) as f64;
    // Center on pixel inside [left, left + width)
    let abs_px = f64::from(mon.left) + f64::from(cx) * (mon_w - 1.0).max(0.0);
    let abs_py = f64::from(mon.top) + f64::from(cy) * (mon_h - 1.0).max(0.0);

    let span_w = f64::from((vw - 1).max(1));
    let span_h = f64::from((vh - 1).max(1));

    let norm_vx = ((abs_px - f64::from(vx)) / span_w).clamp(0.0, 1.0);
    let norm_vy = ((abs_py - f64::from(vy)) / span_h).clamp(0.0, 1.0);

    (
        (norm_vx * 65535.0).round() as i32,
        (norm_vy * 65535.0).round() as i32,
    )
}

/// DXGI hardware cursor bitmap encoding format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerShapeKind {
    Monochrome,
    Color,
    MaskedColor,
}

/// Captured cursor bitmap metadata and raw pixel/mask bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointerShape {
    pub kind: PointerShapeKind,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub data: Vec<u8>,
}

/// Current remote pointer overlay state (top-left coordinates on the captured monitor).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PointerState {
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    pub shape: Option<PointerShape>,
}

/// Composites `pointer` onto an in-place tightly packed `BGRA` frame (`stride = frame_w * 4`).
///
/// DXGI `PointerPosition.Position` is already the top-left of the pointer bitmap in
/// desktop coordinates, so `hotspot` is not subtracted here.
pub fn composite_pointer_bgra(
    frame_bgra: &mut [u8],
    frame_w: u32,
    frame_h: u32,
    pointer: &PointerState,
) {
    if !pointer.visible || frame_w == 0 || frame_h == 0 {
        return;
    }
    let Some(ref shape) = pointer.shape else {
        return;
    };
    let stride = (frame_w as usize).saturating_mul(4);
    if frame_bgra.len() < stride.saturating_mul(frame_h as usize) {
        return;
    }

    let cursor_w = shape.width as usize;
    let cursor_h = match shape.kind {
        PointerShapeKind::Monochrome => (shape.height / 2) as usize,
        PointerShapeKind::Color | PointerShapeKind::MaskedColor => shape.height as usize,
    };
    let pitch = shape.pitch as usize;
    if cursor_w == 0 || cursor_h == 0 || pitch == 0 {
        return;
    }

    match shape.kind {
        PointerShapeKind::Color => {
            if shape.data.len() < cursor_h.saturating_mul(pitch) || pitch < cursor_w * 4 {
                return;
            }
            for cy in 0..cursor_h {
                let fy = pointer.y + cy as i32;
                if fy < 0 || fy >= frame_h as i32 {
                    continue;
                }
                let src_row = cy * pitch;
                let dst_row = (fy as usize) * stride;
                for cx in 0..cursor_w {
                    let fx = pointer.x + cx as i32;
                    if fx < 0 || fx >= frame_w as i32 {
                        continue;
                    }
                    let sp = src_row + cx * 4;
                    let dp = dst_row + (fx as usize) * 4;
                    let a = shape.data[sp + 3] as u32;
                    if a == 0 {
                        continue;
                    }
                    if a == 255 {
                        frame_bgra[dp] = shape.data[sp];
                        frame_bgra[dp + 1] = shape.data[sp + 1];
                        frame_bgra[dp + 2] = shape.data[sp + 2];
                    } else {
                        let inv = 255 - a;
                        frame_bgra[dp] =
                            ((shape.data[sp] as u32 * a + frame_bgra[dp] as u32 * inv + 127) / 255)
                                as u8;
                        frame_bgra[dp + 1] = ((shape.data[sp + 1] as u32 * a
                            + frame_bgra[dp + 1] as u32 * inv
                            + 127)
                            / 255) as u8;
                        frame_bgra[dp + 2] = ((shape.data[sp + 2] as u32 * a
                            + frame_bgra[dp + 2] as u32 * inv
                            + 127)
                            / 255) as u8;
                    }
                }
            }
        }
        PointerShapeKind::MaskedColor => {
            if shape.data.len() < cursor_h.saturating_mul(pitch) || pitch < cursor_w * 4 {
                return;
            }
            for cy in 0..cursor_h {
                let fy = pointer.y + cy as i32;
                if fy < 0 || fy >= frame_h as i32 {
                    continue;
                }
                let src_row = cy * pitch;
                let dst_row = (fy as usize) * stride;
                for cx in 0..cursor_w {
                    let fx = pointer.x + cx as i32;
                    if fx < 0 || fx >= frame_w as i32 {
                        continue;
                    }
                    let sp = src_row + cx * 4;
                    let dp = dst_row + (fx as usize) * 4;
                    let mask_flag = shape.data[sp + 3];
                    if mask_flag == 0 {
                        frame_bgra[dp] = shape.data[sp];
                        frame_bgra[dp + 1] = shape.data[sp + 1];
                        frame_bgra[dp + 2] = shape.data[sp + 2];
                    } else {
                        frame_bgra[dp] ^= shape.data[sp];
                        frame_bgra[dp + 1] ^= shape.data[sp + 1];
                        frame_bgra[dp + 2] ^= shape.data[sp + 2];
                    }
                }
            }
        }
        PointerShapeKind::Monochrome => {
            let xor_offset = cursor_h.saturating_mul(pitch);
            if shape.data.len() < xor_offset.saturating_mul(2)
                || pitch < cursor_w.div_ceil(8)
            {
                return;
            }
            for cy in 0..cursor_h {
                let fy = pointer.y + cy as i32;
                if fy < 0 || fy >= frame_h as i32 {
                    continue;
                }
                let and_row = cy * pitch;
                let xor_row = xor_offset + cy * pitch;
                let dst_row = (fy as usize) * stride;
                for cx in 0..cursor_w {
                    let fx = pointer.x + cx as i32;
                    if fx < 0 || fx >= frame_w as i32 {
                        continue;
                    }
                    let byte_idx = cx >> 3;
                    let bit_mask = 0x80u8 >> (cx & 7);
                    let and_bit = (shape.data[and_row + byte_idx] & bit_mask) != 0;
                    let xor_bit = (shape.data[xor_row + byte_idx] & bit_mask) != 0;
                    let dp = dst_row + (fx as usize) * 4;
                    match (and_bit, xor_bit) {
                        (false, false) => {
                            frame_bgra[dp] = 0;
                            frame_bgra[dp + 1] = 0;
                            frame_bgra[dp + 2] = 0;
                        }
                        (false, true) => {
                            frame_bgra[dp] = 255;
                            frame_bgra[dp + 1] = 255;
                            frame_bgra[dp + 2] = 255;
                        }
                        (true, false) => {}
                        (true, true) => {
                            frame_bgra[dp] ^= 0xFF;
                            frame_bgra[dp + 1] ^= 0xFF;
                            frame_bgra[dp + 2] ^= 0xFF;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod win_impl {
    use std::mem::size_of;
    use std::ptr;
    use std::time::Duration;

    use anyhow::{anyhow, Context, Result};
    use localdesk_core::{ClipboardBackend, InputInjector, RawFrame, ScreenCapturer};
    use localdesk_proto::keymap::hid_to_win_scancode;
    use localdesk_proto::{
        unix_now_us, InputEvent, InputStateTracker, MouseButton, PixelFormat,
        MAX_CLIPBOARD_TEXT_BYTES,
    };
    use tracing::{debug, info, warn};
    use windows::core::Interface;
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
        IDXGIOutputDuplication, IDXGIResource, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_ACCESS_LOST,
        DXGI_ERROR_MORE_DATA, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT,
        DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
    };
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        SRCCOPY,
    };
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
        IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows::Win32::System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    };
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
        MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, VIRTUAL_KEY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };

    use super::{
        composite_pointer_bgra, monitor_norm_to_virtual_abs, MonitorBounds, PointerShape,
        PointerShapeKind, PointerState,
    };

    /// Marks the Windows process as Per-Monitor DPI Aware v2 so DXGI and `SendInput`
    /// operate in unscaled physical pixels.
    pub fn enable_dpi_awareness() {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
    }

    /// DXGI Desktop Duplication screen capturer for Windows 8+/10/11.
    pub struct DxgiCapturer {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        output1: IDXGIOutput1,
        duplication: IDXGIOutputDuplication,
        staging: ID3D11Texture2D,
        bounds: MonitorBounds,
        clean_bgra: Option<Vec<u8>>,
        pointer: PointerState,
        pointer_buf: Vec<u8>,
        pending_initial_frame: bool,
        seq: u64,
    }

    // D3D11 immediate context and IDXGIOutputDuplication are driven exclusively by the
    // single owning ScreenCapturer thread via `&mut self`.
    unsafe impl Send for DxgiCapturer {}

    impl Drop for DxgiCapturer {
        fn drop(&mut self) {
            unsafe {
                let _ = SetThreadExecutionState(ES_CONTINUOUS);
            }
        }
    }

    impl DxgiCapturer {
        /// Enumerates hardware DXGI adapters and attached desktop outputs, skipping empty
        /// virtual adapters and preferring the primary monitor (`(0, 0)`).
        pub fn new() -> Result<Self> {
            enable_dpi_awareness();
            let factory: IDXGIFactory1 =
                unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1 failed")?;

            struct Candidate {
                adapter: IDXGIAdapter1,
                output: IDXGIOutput,
                bounds: MonitorBounds,
                is_primary: bool,
                area: u64,
                adapter_name: String,
            }

            let mut best: Option<Candidate> = None;

            for adapter_idx in 0.. {
                let adapter = match unsafe { factory.EnumAdapters1(adapter_idx) } {
                    Ok(a) => a,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(e) => return Err(e).context("IDXGIAdapter1 enumeration failed"),
                };
                let desc = unsafe { adapter.GetDesc1() }.context("IDXGIAdapter1::GetDesc1")?;
                if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                    continue;
                }
                let adapter_name = utf16_cstr(&desc.Description);

                for out_idx in 0.. {
                    let output = match unsafe { adapter.EnumOutputs(out_idx) } {
                        Ok(o) => o,
                        Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(e) => return Err(e).context("IDXGIAdapter::EnumOutputs failed"),
                    };
                    let odesc = unsafe { output.GetDesc() }.context("IDXGIOutput::GetDesc")?;
                    if !odesc.AttachedToDesktop.as_bool() {
                        continue;
                    }
                    let rc = odesc.DesktopCoordinates;
                    let w = (rc.right - rc.left).max(0) as u32;
                    let h = (rc.bottom - rc.top).max(0) as u32;
                    if w == 0 || h == 0 {
                        continue;
                    }
                    let is_primary = rc.left == 0 && rc.top == 0;
                    let area = u64::from(w) * u64::from(h);
                    let replace = match &best {
                        None => true,
                        Some(prev) => {
                            (is_primary && !prev.is_primary)
                                || (is_primary == prev.is_primary && area > prev.area)
                        }
                    };
                    if replace {
                        best = Some(Candidate {
                            adapter: adapter.clone(),
                            output,
                            bounds: MonitorBounds {
                                left: rc.left,
                                top: rc.top,
                                width: w,
                                height: h,
                            },
                            is_primary,
                            area,
                            adapter_name: adapter_name.clone(),
                        });
                    }
                }
            }

            let chosen = best.ok_or_else(|| {
                anyhow!("no attached desktop monitor found via DXGI (check interactive Session 1)")
            })?;

            info!(
                adapter = %chosen.adapter_name,
                left = chosen.bounds.left,
                top = chosen.bounds.top,
                width = chosen.bounds.width,
                height = chosen.bounds.height,
                "selected DXGI desktop output"
            );

            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            unsafe {
                D3D11CreateDevice(
                    &chosen.adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            }
            .context("D3D11CreateDevice on DXGI adapter failed")?;

            let device = device.ok_or_else(|| anyhow!("D3D11CreateDevice returned null device"))?;
            let context =
                context.ok_or_else(|| anyhow!("D3D11CreateDevice returned null context"))?;
            let output1: IDXGIOutput1 = chosen
                .output
                .cast()
                .context("IDXGIOutput does not support IDXGIOutput1")?;

            let duplication = unsafe { output1.DuplicateOutput(&device) }
                .context("IDXGIOutput1::DuplicateOutput failed (Session 0 or protected desktop?)")?;

            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: chosen.bounds.width,
                Height: chosen.bounds.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging: Option<ID3D11Texture2D> = None;
            unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
                .context("CreateTexture2D(staging) failed")?;
            let staging = staging.ok_or_else(|| anyhow!("CreateTexture2D returned null"))?;

            unsafe {
                let _ = SetThreadExecutionState(
                    ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED,
                );
            }

            let clean_bgra = match capture_gdi_desktop_bgra(chosen.bounds) {
                Ok(buf) => {
                    debug!(
                        width = chosen.bounds.width,
                        height = chosen.bounds.height,
                        "captured initial GDI fallback desktop frame"
                    );
                    Some(buf)
                }
                Err(err) => {
                    warn!(error = %err, "initial GDI fallback frame unavailable");
                    None
                }
            };

            Ok(Self {
                device,
                context,
                output1,
                duplication,
                staging,
                bounds: chosen.bounds,
                clean_bgra,
                pointer: PointerState::default(),
                pointer_buf: Vec::new(),
                pending_initial_frame: true,
                seq: 0,
            })
        }

        pub fn monitor_bounds(&self) -> MonitorBounds {
            self.bounds
        }

        fn recreate_duplication(&mut self) -> Result<()> {
            self.duplication = unsafe { self.output1.DuplicateOutput(&self.device) }
                .context("recreate DXGI DuplicateOutput after access lost")?;
            self.pending_initial_frame = true;
            Ok(())
        }

        fn update_pointer_from_info(&mut self, frame_info: &DXGI_OUTDUPL_FRAME_INFO) {
            if frame_info.LastMouseUpdateTime == 0 {
                return;
            }
            self.pointer.visible = frame_info.PointerPosition.Visible.as_bool();
            self.pointer.x = frame_info.PointerPosition.Position.x;
            self.pointer.y = frame_info.PointerPosition.Position.y;

            let buf_size = frame_info.PointerShapeBufferSize;
            if buf_size == 0 {
                return;
            }
            if self.pointer_buf.len() < buf_size as usize {
                self.pointer_buf.resize(buf_size as usize, 0);
            }
            let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            let mut required: u32 = 0;
            let mut res = unsafe {
                self.duplication.GetFramePointerShape(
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
                        self.duplication.GetFramePointerShape(
                            required,
                            self.pointer_buf.as_mut_ptr() as *mut core::ffi::c_void,
                            &mut required,
                            &mut shape_info,
                        )
                    };
                }
            }
            if let Err(err) = res {
                debug!(error = %err, "GetFramePointerShape failed");
                return;
            }

            let kind = match shape_info.Type as i32 {
                t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 => {
                    PointerShapeKind::Monochrome
                }
                t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 => PointerShapeKind::Color,
                t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 => {
                    PointerShapeKind::MaskedColor
                }
                other => {
                    debug!(kind = other, "unsupported DXGI pointer shape type");
                    return;
                }
            };
            let copy_len = (required as usize).min(self.pointer_buf.len());
            self.pointer.shape = Some(PointerShape {
                kind,
                width: shape_info.Width,
                height: shape_info.Height,
                pitch: shape_info.Pitch,
                hotspot_x: shape_info.HotSpot.x,
                hotspot_y: shape_info.HotSpot.y,
                data: self.pointer_buf[..copy_len].to_vec(),
            });
        }

        fn emit_composited_frame(&mut self) -> Option<RawFrame> {
            let clean = self.clean_bgra.as_ref()?;
            let w = self.bounds.width;
            let h = self.bounds.height;
            let dst_stride = w * 4;
            let mut data = clean.clone();
            composite_pointer_bgra(&mut data, w, h, &self.pointer);
            let seq = self.seq;
            self.seq += 1;
            Some(RawFrame {
                seq,
                width: w,
                height: h,
                stride: dst_stride,
                format: PixelFormat::Bgra,
                data,
                dirty_rects: Vec::new(),
                capture_us: unix_now_us(),
            })
        }
    }

    impl ScreenCapturer for DxgiCapturer {
        fn resolution(&self) -> (u32, u32) {
            (self.bounds.width, self.bounds.height)
        }

        fn next_frame(&mut self) -> Result<Option<RawFrame>> {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;

            match unsafe {
                self.duplication
                    .AcquireNextFrame(50, &mut frame_info, &mut resource)
            } {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if self.pending_initial_frame {
                        if let Some(frame) = self.emit_composited_frame() {
                            self.pending_initial_frame = false;
                            return Ok(Some(frame));
                        }
                    }
                    return Ok(None);
                }
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    debug!("DXGI_ERROR_ACCESS_LOST; recreating output duplication");
                    if let Err(err) = self.recreate_duplication() {
                        warn!(error = %err, "failed to recreate DXGI duplication");
                    }
                    return Ok(None);
                }
                Err(e) => return Err(e).context("AcquireNextFrame failed"),
            }

            let mut dirty = false;

            if frame_info.LastPresentTime != 0 {
                if let Some(res) = resource {
                    let src_tex: ID3D11Texture2D = match res.cast() {
                        Ok(tex) => tex,
                        Err(err) => {
                            let _ = unsafe { self.duplication.ReleaseFrame() };
                            return Err(err).context("cast IDXGIResource to ID3D11Texture2D");
                        }
                    };

                    unsafe {
                        self.context.CopyResource(&self.staging, &src_tex);
                    }
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    let map_res = unsafe {
                        self.context
                            .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    };
                    if let Err(err) = map_res {
                        let _ = unsafe { self.duplication.ReleaseFrame() };
                        return Err(err).context("ID3D11DeviceContext::Map(staging) failed");
                    }

                    let w = self.bounds.width as usize;
                    let h = self.bounds.height as usize;
                    let dst_stride = w * 4;
                    let src_pitch = mapped.RowPitch as usize;
                    let expected = dst_stride * h;
                    let buf = self.clean_bgra.get_or_insert_with(|| vec![0u8; expected]);
                    if buf.len() != expected {
                        buf.resize(expected, 0);
                    }
                    unsafe {
                        let src_base = mapped.pData as *const u8;
                        for y in 0..h {
                            ptr::copy_nonoverlapping(
                                src_base.add(y * src_pitch),
                                buf.as_mut_ptr().add(y * dst_stride),
                                dst_stride,
                            );
                        }
                        self.context.Unmap(&self.staging, 0);
                    }
                    dirty = true;
                }
            }

            if frame_info.LastMouseUpdateTime != 0 {
                self.update_pointer_from_info(&frame_info);
                dirty = true;
            }

            let _ = unsafe { self.duplication.ReleaseFrame() };

            if dirty || self.pending_initial_frame {
                if let Some(frame) = self.emit_composited_frame() {
                    self.pending_initial_frame = false;
                    return Ok(Some(frame));
                }
            }

            Ok(None)
        }
    }

    fn capture_gdi_desktop_bgra(bounds: MonitorBounds) -> Result<Vec<u8>> {
        let w = bounds.width as i32;
        let h = bounds.height as i32;
        if w <= 0 || h <= 0 {
            return Err(anyhow!("invalid monitor bounds {}x{}", bounds.width, bounds.height));
        }
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return Err(anyhow!("GetDC(None) failed"));
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_invalid() {
                ReleaseDC(None, screen_dc);
                return Err(anyhow!("CreateCompatibleDC failed"));
            }
            let bmp = CreateCompatibleBitmap(screen_dc, w, h);
            if bmp.is_invalid() {
                let _ = DeleteDC(mem_dc);
                ReleaseDC(None, screen_dc);
                return Err(anyhow!("CreateCompatibleBitmap failed"));
            }
            let old = SelectObject(mem_dc, bmp);
            let blt_res = BitBlt(
                mem_dc,
                0,
                0,
                w,
                h,
                screen_dc,
                bounds.left,
                bounds.top,
                SRCCOPY,
            );
            let mut out = vec![0u8; (bounds.width as usize) * (bounds.height as usize) * 4];
            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };
            let dib_rows = if blt_res.is_ok() {
                GetDIBits(
                    mem_dc,
                    bmp,
                    0,
                    bounds.height,
                    Some(out.as_mut_ptr() as *mut core::ffi::c_void),
                    &mut bmi,
                    DIB_RGB_COLORS,
                )
            } else {
                0
            };
            let _ = SelectObject(mem_dc, old);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            blt_res.context("GDI BitBlt desktop capture failed")?;
            if dib_rows == 0 {
                return Err(anyhow!("GetDIBits returned 0 rows"));
            }
            Ok(out)
        }
    }

    /// Windows `SendInput` keyboard/mouse/wheel injector bound to the captured monitor.
    pub struct WindowsInputInjector {
        monitor: MonitorBounds,
        tracker: InputStateTracker,
    }

    impl WindowsInputInjector {
        pub fn new(monitor: MonitorBounds) -> Self {
            enable_dpi_awareness();
            Self {
                monitor,
                tracker: InputStateTracker::new(),
            }
        }

        fn dispatch_event(&self, event: &InputEvent) -> Result<()> {
            match event {
                InputEvent::Key { scancode, pressed } => {
                    let Some(scan) = hid_to_win_scancode(*scancode) else {
                        return Ok(());
                    };
                    let mut flags = KEYEVENTF_SCANCODE;
                    if scan.extended {
                        flags |= KEYEVENTF_EXTENDEDKEY;
                    }
                    if !*pressed {
                        flags |= KEYEVENTF_KEYUP;
                    }
                    let input = INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(0),
                                wScan: scan.code,
                                dwFlags: flags,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    };
                    send_single_input(input)?;
                }
                InputEvent::MouseMoveAbs { x, y } => {
                    let vscreen = unsafe {
                        (
                            GetSystemMetrics(SM_XVIRTUALSCREEN),
                            GetSystemMetrics(SM_YVIRTUALSCREEN),
                            GetSystemMetrics(SM_CXVIRTUALSCREEN),
                            GetSystemMetrics(SM_CYVIRTUALSCREEN),
                        )
                    };
                    let (dx, dy) = monitor_norm_to_virtual_abs(*x, *y, self.monitor, vscreen);
                    let input = INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx,
                                dy,
                                mouseData: 0,
                                dwFlags: MOUSEEVENTF_MOVE
                                    | MOUSEEVENTF_ABSOLUTE
                                    | MOUSEEVENTF_VIRTUALDESK,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    };
                    send_single_input(input)?;
                }
                InputEvent::MouseButton { button, pressed } => {
                    let (flags, data) = match (button, *pressed) {
                        (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                        (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
                        (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                        (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
                        (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                        (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                        (MouseButton::X1, true) => (MOUSEEVENTF_XDOWN, 1),
                        (MouseButton::X1, false) => (MOUSEEVENTF_XUP, 1),
                        (MouseButton::X2, true) => (MOUSEEVENTF_XDOWN, 2),
                        (MouseButton::X2, false) => (MOUSEEVENTF_XUP, 2),
                    };
                    let input = INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: 0,
                                dy: 0,
                                mouseData: data,
                                dwFlags: flags,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    };
                    send_single_input(input)?;
                }
                InputEvent::MouseWheel { dx, dy } => {
                    if *dy != 0 {
                        let input = INPUT {
                            r#type: INPUT_MOUSE,
                            Anonymous: INPUT_0 {
                                mi: MOUSEINPUT {
                                    dx: 0,
                                    dy: 0,
                                    mouseData: (*dy * 120) as u32,
                                    dwFlags: MOUSEEVENTF_WHEEL,
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        };
                        send_single_input(input)?;
                    }
                    if *dx != 0 {
                        let input = INPUT {
                            r#type: INPUT_MOUSE,
                            Anonymous: INPUT_0 {
                                mi: MOUSEINPUT {
                                    dx: 0,
                                    dy: 0,
                                    mouseData: (*dx * 120) as u32,
                                    dwFlags: MOUSEEVENTF_HWHEEL,
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        };
                        send_single_input(input)?;
                    }
                }
                InputEvent::ReleaseAll => {}
            }
            Ok(())
        }
    }

    impl InputInjector for WindowsInputInjector {
        fn inject(&mut self, event: &InputEvent) -> Result<()> {
            if matches!(event, InputEvent::ReleaseAll) {
                return self.release_all();
            }
            self.tracker.apply(event);
            self.dispatch_event(event)
        }

        fn release_all(&mut self) -> Result<()> {
            for ev in self.tracker.release_all() {
                self.dispatch_event(&ev)?;
            }
            Ok(())
        }
    }

    impl Drop for WindowsInputInjector {
        fn drop(&mut self) {
            if self.tracker.active_count() > 0 {
                let _ = self.release_all();
            }
        }
    }

    fn send_single_input(input: INPUT) -> Result<()> {
        let sent = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
        if sent == 0 {
            debug!("SendInput returned 0 (UIPI/desktop lock or blocked)");
        }
        Ok(())
    }

    fn utf16_cstr(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    const CF_UNICODETEXT: u32 = 13;

    /// Windows native `CF_UNICODETEXT` clipboard backend with sequence-number polling.
    pub struct WindowsClipboard {
        last_seq: u32,
    }

    impl WindowsClipboard {
        pub fn new() -> Self {
            Self {
                last_seq: unsafe { GetClipboardSequenceNumber() },
            }
        }
    }

    impl Default for WindowsClipboard {
        fn default() -> Self {
            Self::new()
        }
    }

    impl ClipboardBackend for WindowsClipboard {
        fn set_text(&mut self, text: &str) -> Result<()> {
            if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
                return Ok(());
            }
            let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            let byte_len = utf16.len() * size_of::<u16>();

            let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) }
                .context("GlobalAlloc for clipboard text")?;
            let locked = unsafe { GlobalLock(hmem) } as *mut u16;
            if locked.is_null() {
                unsafe {
                    let _ = GlobalFree(hmem);
                }
                return Err(anyhow!("GlobalLock returned null"));
            }
            unsafe {
                ptr::copy_nonoverlapping(utf16.as_ptr(), locked, utf16.len());
                let _ = GlobalUnlock(hmem);
            }

            if let Err(err) = open_clipboard_retry() {
                unsafe {
                    let _ = GlobalFree(hmem);
                }
                return Err(err);
            }

            let set_res = unsafe {
                let _ = EmptyClipboard();
                SetClipboardData(CF_UNICODETEXT, HANDLE(hmem.0))
            };
            unsafe {
                let _ = CloseClipboard();
            }
            if let Err(err) = set_res {
                unsafe {
                    let _ = GlobalFree(hmem);
                }
                return Err(err).context("SetClipboardData(CF_UNICODETEXT) failed");
            }

            self.last_seq = unsafe { GetClipboardSequenceNumber() };
            Ok(())
        }

        fn poll_local_change(&mut self) -> Option<String> {
            let seq = unsafe { GetClipboardSequenceNumber() };
            if seq == self.last_seq {
                return None;
            }
            self.last_seq = seq;

            if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) }.is_err() {
                return None;
            }
            if open_clipboard_retry().is_err() {
                return None;
            }

            let text = unsafe {
                let res = GetClipboardData(CF_UNICODETEXT)
                    .ok()
                    .and_then(|handle| read_unicode_handle(HGLOBAL(handle.0)));
                let _ = CloseClipboard();
                res
            };
            text.filter(|s| !s.is_empty() && s.len() <= MAX_CLIPBOARD_TEXT_BYTES)
        }
    }

    fn open_clipboard_retry() -> Result<()> {
        for attempt in 0..3 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(());
            }
            if attempt < 2 {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        unsafe { OpenClipboard(None) }.context("OpenClipboard failed after retries")
    }

    unsafe fn read_unicode_handle(hmem: HGLOBAL) -> Option<String> {
        if hmem.is_invalid() {
            return None;
        }
        let ptr = GlobalLock(hmem) as *const u16;
        if ptr.is_null() {
            return None;
        }
        let max_units = (MAX_CLIPBOARD_TEXT_BYTES / 2) + 2;
        let mut len = 0usize;
        while len < max_units && *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let decoded = String::from_utf16(slice).ok();
        let _ = GlobalUnlock(hmem);
        decoded
    }
}

#[cfg(target_os = "windows")]
pub use win_impl::{enable_dpi_awareness, DxgiCapturer, WindowsClipboard, WindowsInputInjector};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_monitor_normalized_maps_to_virtual_desk_corners() {
        let mon = MonitorBounds {
            left: 0,
            top: 0,
            width: 2560,
            height: 1440,
        };
        let vscreen = (0, 0, 2560, 1440);
        assert_eq!(monitor_norm_to_virtual_abs(0.0, 0.0, mon, vscreen), (0, 0));
        assert_eq!(
            monitor_norm_to_virtual_abs(1.0, 1.0, mon, vscreen),
            (65535, 65535)
        );
        let mid = monitor_norm_to_virtual_abs(0.5, 0.5, mon, vscreen);
        assert!((mid.0 - 32768).abs() <= 1);
        assert!((mid.1 - 32768).abs() <= 1);
    }

    #[test]
    fn secondary_monitor_offset_maps_into_combined_virtual_screen() {
        // Right monitor (1920x1080) placed to the right of primary (2560x1440):
        // Virtual screen spans (0, 0, 4480, 1440).
        let mon = MonitorBounds {
            left: 2560,
            top: 0,
            width: 1920,
            height: 1080,
        };
        let vscreen = (0, 0, 4480, 1440);
        let top_left = monitor_norm_to_virtual_abs(0.0, 0.0, mon, vscreen);
        let expected_left = ((2560.0_f64 / 4479.0) * 65535.0).round() as i32;
        assert_eq!(top_left, (expected_left, 0));

        let bottom_right = monitor_norm_to_virtual_abs(1.0, 1.0, mon, vscreen);
        let expected_bottom = ((1079.0_f64 / 1439.0) * 65535.0).round() as i32;
        assert_eq!(bottom_right, (65535, expected_bottom));
    }

    #[test]
    fn composite_color_and_masked_pointer_and_clipping() {
        let mut frame = vec![100u8; 4 * 4 * 4];
        // Semi-transparent blue cursor 2x2 placed at (3, 3) -> clipped to (3,3) only.
        let color_ptr = PointerState {
            x: 3,
            y: 3,
            visible: true,
            shape: Some(PointerShape {
                kind: PointerShapeKind::Color,
                width: 2,
                height: 2,
                pitch: 8,
                hotspot_x: 0,
                hotspot_y: 0,
                data: vec![
                    255, 0, 0, 255, 0, 255, 0, 255, // row 0: opaque B, opaque G
                    0, 0, 255, 255, 0, 0, 0, 0,
                ],
            }),
        };
        composite_pointer_bgra(&mut frame, 4, 4, &color_ptr);
        let idx = (3 * 4 + 3) * 4;
        assert_eq!(&frame[idx..idx + 4], &[255, 0, 0, 100]);
        // Adjacent pixel untouched.
        assert_eq!(&frame[0..4], &[100, 100, 100, 100]);

        // Invisible cursor makes no change.
        let hidden = PointerState {
            visible: false,
            ..color_ptr
        };
        let before = frame.clone();
        composite_pointer_bgra(&mut frame, 4, 4, &hidden);
        assert_eq!(frame, before);

        // MaskedColor: alpha==0 replaces, alpha!=0 XORs RGB.
        let mut frame2 = vec![0x10u8; 4 * 2 * 2];
        let masked = PointerState {
            x: 0,
            y: 0,
            visible: true,
            shape: Some(PointerShape {
                kind: PointerShapeKind::MaskedColor,
                width: 2,
                height: 1,
                pitch: 8,
                hotspot_x: 0,
                hotspot_y: 0,
                data: vec![0xAA, 0xBB, 0xCC, 0x00, 0xFF, 0x00, 0xFF, 0xFF],
            }),
        };
        composite_pointer_bgra(&mut frame2, 2, 2, &masked);
        assert_eq!(&frame2[0..3], &[0xAA, 0xBB, 0xCC]);
        assert_eq!(&frame2[4..7], &[0xEF, 0x10, 0xEF]);
    }

    #[test]
    fn composite_monochrome_pointer_masks() {
        // 4x2 monochrome bitmap: height=4 (2 AND rows + 2 XOR rows), pitch=1.
        // Row 0 bits: px0=(0,0) black, px1=(0,1) white, px2=(1,0) transparent, px3=(1,1) invert
        // AND row 0 = 0b0011_0000 = 0x30; XOR row 0 = 0b0101_0000 = 0x50.
        let mut frame = vec![40u8; 4 * 4 * 1];
        let mono = PointerState {
            x: 0,
            y: 0,
            visible: true,
            shape: Some(PointerShape {
                kind: PointerShapeKind::Monochrome,
                width: 4,
                height: 2,
                pitch: 1,
                hotspot_x: 0,
                hotspot_y: 0,
                data: vec![0x30, 0x50],
            }),
        };
        composite_pointer_bgra(&mut frame, 4, 1, &mono);
        assert_eq!(&frame[0..3], &[0, 0, 0]);
        assert_eq!(&frame[4..7], &[255, 255, 255]);
        assert_eq!(&frame[8..11], &[40, 40, 40]);
        assert_eq!(&frame[12..15], &[40 ^ 0xFF, 40 ^ 0xFF, 40 ^ 0xFF]);
    }
}
