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

#[cfg(target_os = "windows")]
mod win_impl {
    use std::mem::size_of;
    use std::ptr;

    use anyhow::{anyhow, Context, Result};
    use localdesk_core::{InputInjector, RawFrame, ScreenCapturer};
    use localdesk_proto::keymap::hid_to_win_scancode;
    use localdesk_proto::{unix_now_us, InputEvent, InputStateTracker, MouseButton, PixelFormat};
    use tracing::{debug, info, warn};
    use windows::core::Interface;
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
        DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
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

    use super::{monitor_norm_to_virtual_abs, MonitorBounds};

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
        seq: u64,
    }

    // D3D11 immediate context and IDXGIOutputDuplication are driven exclusively by the
    // single owning ScreenCapturer thread via `&mut self`.
    unsafe impl Send for DxgiCapturer {}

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

            Ok(Self {
                device,
                context,
                output1,
                duplication,
                staging,
                bounds: chosen.bounds,
                seq: 0,
            })
        }

        pub fn monitor_bounds(&self) -> MonitorBounds {
            self.bounds
        }

        fn recreate_duplication(&mut self) -> Result<()> {
            self.duplication = unsafe { self.output1.DuplicateOutput(&self.device) }
                .context("recreate DXGI DuplicateOutput after access lost")?;
            Ok(())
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
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    debug!("DXGI_ERROR_ACCESS_LOST; recreating output duplication");
                    if let Err(err) = self.recreate_duplication() {
                        warn!(error = %err, "failed to recreate DXGI duplication");
                    }
                    return Ok(None);
                }
                Err(e) => return Err(e).context("AcquireNextFrame failed"),
            }

            if frame_info.LastPresentTime == 0 {
                let _ = unsafe { self.duplication.ReleaseFrame() };
                return Ok(None);
            }

            let src_tex: ID3D11Texture2D = match resource {
                Some(res) => match res.cast() {
                    Ok(tex) => tex,
                    Err(err) => {
                        let _ = unsafe { self.duplication.ReleaseFrame() };
                        return Err(err).context("cast IDXGIResource to ID3D11Texture2D");
                    }
                },
                None => {
                    let _ = unsafe { self.duplication.ReleaseFrame() };
                    return Ok(None);
                }
            };

            unsafe {
                self.context.CopyResource(&self.staging, &src_tex);
                let _ = self.duplication.ReleaseFrame();
            }

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                self.context
                    .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            }
            .context("ID3D11DeviceContext::Map(staging) failed")?;

            let w = self.bounds.width as usize;
            let h = self.bounds.height as usize;
            let dst_stride = w * 4;
            let src_pitch = mapped.RowPitch as usize;
            let mut data = vec![0u8; dst_stride * h];
            unsafe {
                let src_base = mapped.pData as *const u8;
                for y in 0..h {
                    ptr::copy_nonoverlapping(
                        src_base.add(y * src_pitch),
                        data.as_mut_ptr().add(y * dst_stride),
                        dst_stride,
                    );
                }
                self.context.Unmap(&self.staging, 0);
            }

            let seq = self.seq;
            self.seq += 1;

            Ok(Some(RawFrame {
                seq,
                width: self.bounds.width,
                height: self.bounds.height,
                stride: dst_stride as u32,
                format: PixelFormat::Bgra,
                data,
                dirty_rects: Vec::new(),
                capture_us: unix_now_us(),
            }))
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
}

#[cfg(target_os = "windows")]
pub use win_impl::{enable_dpi_awareness, DxgiCapturer, WindowsInputInjector};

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
}
