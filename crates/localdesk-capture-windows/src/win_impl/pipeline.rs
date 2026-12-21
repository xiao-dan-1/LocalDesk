//! DXGI output selection and initialization of a monitor capture pipeline.

use super::surface::{capture_gdi_desktop_bgra, enable_dpi_awareness, GpuRing};
use super::utf16_cstr;
use crate::dxgi::MultithreadD3D11Device;
use crate::{select_monitor_index, MonitorBounds, MonitorInfo};
use anyhow::{anyhow, Context, Result};
use std::sync::{Arc, Mutex};
use tracing::{debug, info, warn};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    IDXGIOutputDuplication, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND,
};

pub(super) struct DxgiPipeline {
    pub(super) context: ID3D11DeviceContext,
    pub(super) output1: IDXGIOutput1,
    pub(super) duplication: IDXGIOutputDuplication,
    pub(super) staging: Arc<Mutex<ID3D11Texture2D>>,
    pub(super) gpu_ring: Option<GpuRing>,
    pub(super) bounds: MonitorBounds,
    pub(super) clean_bgra: Option<Vec<u8>>,
    pub(super) monitors: Vec<MonitorInfo>,
    pub(super) active_monitor_index: usize,
}

struct DxgiCandidate {
    info: MonitorInfo,
    adapter: IDXGIAdapter1,
    output: IDXGIOutput,
}

fn enumerate_dxgi_candidates(factory: &IDXGIFactory1) -> Result<Vec<DxgiCandidate>> {
    let mut candidates = Vec::new();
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
            let index = candidates.len();
            let name = utf16_cstr(&odesc.DeviceName);
            let bounds = MonitorBounds {
                left: rc.left,
                top: rc.top,
                width: w,
                height: h,
            };
            let is_primary = rc.left == 0 && rc.top == 0;
            candidates.push(DxgiCandidate {
                info: MonitorInfo {
                    index,
                    name,
                    adapter_name: adapter_name.clone(),
                    bounds,
                    is_primary,
                },
                adapter: adapter.clone(),
                output,
            });
        }
    }
    Ok(candidates)
}

/// Lists attached hardware DXGI desktop monitors in enumeration order.
pub fn list_dxgi_monitors() -> Result<Vec<MonitorInfo>> {
    enable_dpi_awareness();
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1 failed")?;
    let candidates = enumerate_dxgi_candidates(&factory)?;
    Ok(candidates.into_iter().map(|c| c.info).collect())
}

pub(super) fn acquire_dxgi_pipeline(
    monitor_selector: Option<&str>,
    fallback_to_primary: bool,
) -> Result<DxgiPipeline> {
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1 failed")?;
    let mut candidates = enumerate_dxgi_candidates(&factory)?;
    let infos: Vec<MonitorInfo> = candidates.iter().map(|c| c.info.clone()).collect();

    let chosen_idx = match select_monitor_index(&infos, monitor_selector) {
        Ok(idx) => idx,
        Err(err) if fallback_to_primary && monitor_selector.is_some() => {
            warn!(target: super::LOG_TARGET,
                selector = ?monitor_selector,
                error = %err,
                "requested DXGI monitor unavailable on recreate; falling back to primary"
            );
            select_monitor_index(&infos, None).map_err(|e| anyhow!(e))?
        }
        Err(err) => return Err(anyhow!(err)),
    };

    let chosen = candidates.swap_remove(chosen_idx);

    info!(target: super::LOG_TARGET,
        index = chosen.info.index,
        name = %chosen.info.name,
        adapter = %chosen.info.adapter_name,
        is_primary = chosen.info.is_primary,
        left = chosen.info.bounds.left,
        top = chosen.info.bounds.top,
        width = chosen.info.bounds.width,
        height = chosen.info.bounds.height,
        "selected DXGI desktop output"
    );

    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let video_flags = D3D11_CREATE_DEVICE_FLAG(
        D3D11_CREATE_DEVICE_BGRA_SUPPORT.0 | D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0,
    );
    let create_res = unsafe {
        D3D11CreateDevice(
            &chosen.adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            None,
            video_flags,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    };
    if let Err(err) = create_res {
        warn!(target: super::LOG_TARGET,
            error = %err,
            "D3D11CreateDevice with VIDEO_SUPPORT failed; retrying with BGRA_SUPPORT only"
        );
        device = None;
        context = None;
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
    }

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
        Width: chosen.info.bounds.width,
        Height: chosen.info.bounds.height,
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
    let staging = Arc::new(Mutex::new(
        staging.ok_or_else(|| anyhow!("CreateTexture2D returned null"))?,
    ));

    let gpu_ring = match MultithreadD3D11Device::new(device) {
        Ok(protected) => {
            info!(target: super::LOG_TARGET,
                device_gen = protected.generation(),
                "verified D3D11 multithread protection"
            );
            Some(GpuRing::new(protected, Arc::clone(&staging), chosen.info.bounds)?)
        }
        Err(err) => {
            warn!(target: super::LOG_TARGET,
                error = %err,
                "D3D11 multithread protection unavailable, disabling GPU sharing and using CPU staging"
            );
            None
        }
    };

    let clean_bgra = match capture_gdi_desktop_bgra(chosen.info.bounds) {
        Ok(buf) => {
            debug!(target: super::LOG_TARGET,
                width = chosen.info.bounds.width,
                height = chosen.info.bounds.height,
                "captured initial GDI fallback desktop frame"
            );
            Some(buf)
        }
        Err(err) => {
            warn!(target: super::LOG_TARGET, error = %err, "initial GDI fallback frame unavailable");
            None
        }
    };

    let active_monitor_index = chosen.info.index;
    Ok(DxgiPipeline {
        context,
        output1,
        duplication,
        staging,
        gpu_ring,
        bounds: chosen.info.bounds,
        clean_bgra,
        monitors: infos,
        active_monitor_index,
    })
}
