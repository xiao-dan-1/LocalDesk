//! D3D11 texture ownership, CPU staging, DPI awareness and GDI fallback.

use crate::dxgi::MultithreadD3D11Device;
use crate::MonitorBounds;
use anyhow::{anyhow, Context, Result};
use localdesk_core::{take_frame_buffer, GpuCaptureSurface};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::{Arc, Mutex};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

const GPU_SURFACE_RING_LEN: usize = 3;

pub(super) fn read_texture_via_staging(
    context: &ID3D11DeviceContext,
    staging: &ID3D11Texture2D,
    src: &ID3D11Texture2D,
    width: u32,
    height: u32,
    pool: &mut Vec<Vec<u8>>,
) -> Result<Vec<u8>> {
    let row_bytes = (width as usize).checked_mul(4).context("BGRA stride overflow")?;
    let len = row_bytes.checked_mul(height as usize).context("BGRA frame size overflow")?;
    let mut buf = take_frame_buffer(pool, len);
    unsafe {
        context.CopyResource(staging, src);
    }
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .context("ID3D11DeviceContext::Map(staging) failed")?;

    // SAFETY: Map succeeded for this staging texture and the dimensions
    // match its BGRA description. Unmap even when pitch validation fails.
    let copied = unsafe {
        let result = crate::dib::copy_staging_rows(
            mapped.pData.cast(), mapped.RowPitch as usize, row_bytes, &mut buf,
        );
        context.Unmap(staging, 0);
        result
    };
    copied?;
    Ok(buf)
}

fn create_gpu_surface_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }
        .context("CreateTexture2D(gpu surface) failed")?;
    tex.ok_or_else(|| anyhow!("CreateTexture2D(gpu surface) returned null"))
}

pub(super) struct D3D11CapturedSurface {
    pub(super) device: Arc<MultithreadD3D11Device<ID3D11Device>>,
    pub(super) texture: ID3D11Texture2D,
    staging: Arc<Mutex<ID3D11Texture2D>>,
    width: u32,
    height: u32,
}

pub(super) struct GpuRing {
    pub(super) device: Arc<MultithreadD3D11Device<ID3D11Device>>,
    slots: Vec<Arc<D3D11CapturedSurface>>,
    staging: Arc<Mutex<ID3D11Texture2D>>,
    bounds: MonitorBounds,
}

impl GpuRing {
    pub(super) fn new(
        device: MultithreadD3D11Device<ID3D11Device>,
        staging: Arc<Mutex<ID3D11Texture2D>>,
        bounds: MonitorBounds,
    ) -> Result<Self> {
        let mut ring = Self {
            device: Arc::new(device),
            slots: Vec::with_capacity(GPU_SURFACE_RING_LEN),
            staging,
            bounds,
        };
        for _ in 0..GPU_SURFACE_RING_LEN {
            ring.slots.push(ring.allocate()?);
        }
        Ok(ring)
    }

    fn allocate(&self) -> Result<Arc<D3D11CapturedSurface>> {
        let (width, height) = (self.bounds.width, self.bounds.height);
        let texture = create_gpu_surface_texture(self.device.as_device(), width, height)?;
        Ok(Arc::new(D3D11CapturedSurface {
            device: Arc::clone(&self.device),
            texture,
            staging: Arc::clone(&self.staging),
            width,
            height,
        }))
    }

    pub(super) fn acquire(&mut self) -> Result<Arc<D3D11CapturedSurface>> {
        if let Some(slot) = self.slots.iter().find(|slot| Arc::strong_count(slot) == 1) {
            return Ok(Arc::clone(slot));
        }
        let slot = self.allocate()?;
        if self.slots.len() < GPU_SURFACE_RING_LEN + 2 {
            self.slots.push(Arc::clone(&slot));
        }
        Ok(slot)
    }
}

impl std::fmt::Debug for D3D11CapturedSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("D3D11CapturedSurface")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("device_gen", &self.device.generation())
            .finish()
    }
}

impl GpuCaptureSurface for D3D11CapturedSurface {
    fn device_generation(&self) -> u64 {
        self.device.generation()
    }

    fn d3d11_input(&self) -> Option<localdesk_core::D3d11Input> {
        let owner = Arc::new((self.device.as_device().clone(), self.texture.clone()));
        // SAFETY: these COM references belong to the same verified device and
        // outlive registration. The frame leases the pixels during encode.
        unsafe {
            localdesk_core::D3d11Input::new(
                owner.0.as_raw(),
                owner.1.as_raw(),
                self.device.generation(),
                owner,
            )
        }
    }

    fn addref_d3d11_device(&self) -> Option<*mut c_void> {
        // `clone()` AddRefs the COM pointer; `into_raw()` transfers that single reference to
        // FFmpeg's `AVD3D11VADeviceContext`, which always calls `Release()` on teardown.
        Some(self.device.as_device().clone().into_raw())
    }

    fn copy_to_d3d11_texture(
        &self,
        dst: localdesk_core::BorrowedD3d11Texture<'_>,
    ) -> Result<()> {
        dst.copy_on(self.device.generation(), |texture, subresource| {
            let ptr = texture.as_ptr();
            // SAFETY: the destination lease covers this copy and its device
            // generation was checked before entering the callback.
            let dst = unsafe { ID3D11Texture2D::from_raw_borrowed(&ptr) }
                .context("invalid destination ID3D11Texture2D pointer")?;
            unsafe {
                self.device.context().CopySubresourceRegion(
                    dst, subresource, 0, 0, 0, &self.texture, 0, None,
                );
            }
            Ok(())
        })
    }

    fn download_bgra(&self) -> Result<Vec<u8>> {
        let staging = self
            .staging
            .lock()
            .map_err(|_| anyhow!("DXGI staging texture mutex poisoned"))?;
        read_texture_via_staging(
            self.device.context(),
            &staging,
            &self.texture,
            self.width,
            self.height,
            &mut Vec::new(),
        )
    }
}

/// Marks the Windows process as Per-Monitor DPI Aware v2 so DXGI and `SendInput`
/// operate in unscaled physical pixels.
pub fn enable_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub(super) fn capture_gdi_desktop_bgra(bounds: MonitorBounds) -> Result<Vec<u8>> {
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
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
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
