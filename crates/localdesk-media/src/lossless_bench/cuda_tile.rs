use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::ptr;
use std::slice;
use std::time::Instant;

use anyhow::{anyhow, bail, Result};
use localdesk_proto::VideoCodec;

use super::ffmpeg_codecs::{DecodedBenchStats, EncodedBenchFrame, LosslessBenchCodec};

const TILE_DIM: u32 = 32;
const SLOT_STRIDE: usize = 4096;
const HEADER_BYTES: usize = 32;
const PTX_SOURCE: &str = include_str!("cuda_tile_kernel.ptx");

const CU_MEMHOSTALLOC_PORTABLE: c_uint = 0x01;
#[cfg(target_os = "windows")]
const CU_MEMORYTYPE_DEVICE: u32 = 0x02;
#[cfg(target_os = "windows")]
const CU_MEMORYTYPE_ARRAY: u32 = 0x03;
#[cfg(target_os = "windows")]
const CU_GRAPHICS_REGISTER_FLAGS_NONE: c_uint = 0x00;

#[cfg(target_os = "windows")]
#[repr(C)]
#[derive(Clone, Copy)]
struct CudaMemcpy2d {
    src_x_in_bytes: usize,
    src_y: usize,
    src_memory_type: u32,
    src_host: *const c_void,
    src_device: u64,
    src_array: *mut c_void,
    src_pitch: usize,
    dst_x_in_bytes: usize,
    dst_y: usize,
    dst_memory_type: u32,
    dst_host: *mut c_void,
    dst_device: u64,
    dst_array: *mut c_void,
    dst_pitch: usize,
    width_in_bytes: usize,
    height: usize,
}

#[cfg(target_os = "windows")]
impl Default for CudaMemcpy2d {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[cfg(target_os = "linux")]
const RTLD_LAZY: c_int = 0x1;
#[cfg(target_os = "linux")]
const RTLD_LOCAL: c_int = 0x0;

#[cfg(target_os = "linux")]
extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
}

#[cfg(target_os = "windows")]
extern "system" {
    fn LoadLibraryA(lp_lib_file_name: *const c_char) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
    fn FreeLibrary(h_lib_module: *mut c_void) -> c_int;
}

type CuResult = c_int;
type CuDevice = c_int;
type CuDevicePtr = u64;
type CuContext = *mut c_void;
type CuModule = *mut c_void;
type CuFunction = *mut c_void;
type CuStream = *mut c_void;
type CuEvent = *mut c_void;

struct CudaApi {
    lib_handle: *mut c_void,
    cu_init: unsafe extern "C" fn(c_uint) -> CuResult,
    cu_device_get: unsafe extern "C" fn(*mut CuDevice, c_int) -> CuResult,
    cu_device_get_name: unsafe extern "C" fn(*mut c_char, c_int, CuDevice) -> CuResult,
    cu_ctx_create: unsafe extern "C" fn(*mut CuContext, c_uint, CuDevice) -> CuResult,
    cu_ctx_destroy: unsafe extern "C" fn(CuContext) -> CuResult,
    cu_ctx_push_current: unsafe extern "C" fn(CuContext) -> CuResult,
    cu_ctx_pop_current: unsafe extern "C" fn(*mut CuContext) -> CuResult,
    cu_module_load_data: unsafe extern "C" fn(*mut CuModule, *const c_void) -> CuResult,
    cu_module_unload: unsafe extern "C" fn(CuModule) -> CuResult,
    cu_module_get_function: unsafe extern "C" fn(*mut CuFunction, CuModule, *const c_char) -> CuResult,
    cu_mem_alloc: unsafe extern "C" fn(*mut CuDevicePtr, usize) -> CuResult,
    cu_mem_free: unsafe extern "C" fn(CuDevicePtr) -> CuResult,
    cu_mem_host_alloc: unsafe extern "C" fn(*mut *mut c_void, usize, c_uint) -> CuResult,
    cu_mem_free_host: unsafe extern "C" fn(*mut c_void) -> CuResult,
    cu_memcpy_htod_async: unsafe extern "C" fn(CuDevicePtr, *const c_void, usize, CuStream) -> CuResult,
    cu_memcpy_dtoh_async: unsafe extern "C" fn(*mut c_void, CuDevicePtr, usize, CuStream) -> CuResult,
    #[cfg(target_os = "windows")]
    cu_memcpy_2d_async: unsafe extern "C" fn(*const CudaMemcpy2d, CuStream) -> CuResult,
    #[cfg(target_os = "windows")]
    cu_d3d11_get_device: unsafe extern "C" fn(*mut CuDevice, *mut c_void) -> CuResult,
    #[cfg(target_os = "windows")]
    cu_graphics_d3d11_register_resource:
        unsafe extern "C" fn(*mut *mut c_void, *mut c_void, c_uint) -> CuResult,
    #[cfg(target_os = "windows")]
    cu_graphics_unregister_resource: unsafe extern "C" fn(*mut c_void) -> CuResult,
    #[cfg(target_os = "windows")]
    cu_graphics_map_resources: unsafe extern "C" fn(c_uint, *mut *mut c_void, CuStream) -> CuResult,
    #[cfg(target_os = "windows")]
    cu_graphics_unmap_resources:
        unsafe extern "C" fn(c_uint, *mut *mut c_void, CuStream) -> CuResult,
    #[cfg(target_os = "windows")]
    cu_graphics_subresource_get_mapped_array:
        unsafe extern "C" fn(*mut *mut c_void, *mut c_void, c_uint, c_uint) -> CuResult,
    cu_stream_create: unsafe extern "C" fn(*mut CuStream, c_uint) -> CuResult,
    cu_stream_destroy: unsafe extern "C" fn(CuStream) -> CuResult,
    cu_stream_synchronize: unsafe extern "C" fn(CuStream) -> CuResult,
    cu_event_create: unsafe extern "C" fn(*mut CuEvent, c_uint) -> CuResult,
    cu_event_destroy: unsafe extern "C" fn(CuEvent) -> CuResult,
    cu_event_record: unsafe extern "C" fn(CuEvent, CuStream) -> CuResult,
    cu_event_elapsed_time: unsafe extern "C" fn(*mut f32, CuEvent, CuEvent) -> CuResult,
    cu_launch_kernel: unsafe extern "C" fn(
        CuFunction,
        c_uint,
        c_uint,
        c_uint,
        c_uint,
        c_uint,
        c_uint,
        c_uint,
        CuStream,
        *mut *mut c_void,
        *mut *mut c_void,
    ) -> CuResult,
}

impl Drop for CudaApi {
    fn drop(&mut self) {
        if !self.lib_handle.is_null() {
            unsafe {
                #[cfg(target_os = "linux")]
                {
                    let _ = dlclose(self.lib_handle);
                }
                #[cfg(target_os = "windows")]
                {
                    let _ = FreeLibrary(self.lib_handle);
                }
            }
        }
    }
}

unsafe fn load_sym<T>(lib: *mut c_void, name: &CStr) -> Result<T> {
    #[cfg(target_os = "linux")]
    let ptr = unsafe { dlsym(lib, name.as_ptr()) };
    #[cfg(target_os = "windows")]
    let ptr = unsafe { GetProcAddress(lib, name.as_ptr()) };
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    let ptr: *mut c_void = ptr::null_mut();

    if ptr.is_null() {
        bail!("missing CUDA symbol {}", name.to_string_lossy());
    }
    Ok(unsafe { std::mem::transmute_copy(&ptr) })
}

impl CudaApi {
    fn load() -> Result<Self> {
        #[cfg(target_os = "linux")]
        let lib_handle = unsafe { dlopen(c"libcuda.so.1".as_ptr(), RTLD_LAZY | RTLD_LOCAL) };
        #[cfg(target_os = "windows")]
        let lib_handle = unsafe { LoadLibraryA(c"nvcuda.dll".as_ptr()) };
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        let lib_handle: *mut c_void = ptr::null_mut();

        if lib_handle.is_null() {
            bail!("CUDA driver library unavailable");
        }
        let res = (|| unsafe {
            Ok(Self {
                lib_handle,
                cu_init: load_sym(lib_handle, c"cuInit")?,
                cu_device_get: load_sym(lib_handle, c"cuDeviceGet")?,
                cu_device_get_name: load_sym(lib_handle, c"cuDeviceGetName")?,
                cu_ctx_create: load_sym(lib_handle, c"cuCtxCreate_v2")?,
                cu_ctx_destroy: load_sym(lib_handle, c"cuCtxDestroy_v2")?,
                cu_ctx_push_current: load_sym(lib_handle, c"cuCtxPushCurrent_v2")?,
                cu_ctx_pop_current: load_sym(lib_handle, c"cuCtxPopCurrent_v2")?,
                cu_module_load_data: load_sym(lib_handle, c"cuModuleLoadData")?,
                cu_module_unload: load_sym(lib_handle, c"cuModuleUnload")?,
                cu_module_get_function: load_sym(lib_handle, c"cuModuleGetFunction")?,
                cu_mem_alloc: load_sym(lib_handle, c"cuMemAlloc_v2")?,
                cu_mem_free: load_sym(lib_handle, c"cuMemFree_v2")?,
                cu_mem_host_alloc: load_sym(lib_handle, c"cuMemHostAlloc")?,
                cu_mem_free_host: load_sym(lib_handle, c"cuMemFreeHost")?,
                cu_memcpy_htod_async: load_sym(lib_handle, c"cuMemcpyHtoDAsync_v2")?,
                cu_memcpy_dtoh_async: load_sym(lib_handle, c"cuMemcpyDtoHAsync_v2")?,
                #[cfg(target_os = "windows")]
                cu_memcpy_2d_async: load_sym(lib_handle, c"cuMemcpy2DAsync_v2")?,
                #[cfg(target_os = "windows")]
                cu_d3d11_get_device: load_sym(lib_handle, c"cuD3D11GetDevice")?,
                #[cfg(target_os = "windows")]
                cu_graphics_d3d11_register_resource: load_sym(
                    lib_handle,
                    c"cuGraphicsD3D11RegisterResource",
                )?,
                #[cfg(target_os = "windows")]
                cu_graphics_unregister_resource: load_sym(
                    lib_handle,
                    c"cuGraphicsUnregisterResource",
                )?,
                #[cfg(target_os = "windows")]
                cu_graphics_map_resources: load_sym(lib_handle, c"cuGraphicsMapResources")?,
                #[cfg(target_os = "windows")]
                cu_graphics_unmap_resources: load_sym(lib_handle, c"cuGraphicsUnmapResources")?,
                #[cfg(target_os = "windows")]
                cu_graphics_subresource_get_mapped_array: load_sym(
                    lib_handle,
                    c"cuGraphicsSubResourceGetMappedArray",
                )?,
                cu_stream_create: load_sym(lib_handle, c"cuStreamCreate")?,
                cu_stream_destroy: load_sym(lib_handle, c"cuStreamDestroy_v2")?,
                cu_stream_synchronize: load_sym(lib_handle, c"cuStreamSynchronize")?,
                cu_event_create: load_sym(lib_handle, c"cuEventCreate")?,
                cu_event_destroy: load_sym(lib_handle, c"cuEventDestroy_v2")?,
                cu_event_record: load_sym(lib_handle, c"cuEventRecord")?,
                cu_event_elapsed_time: load_sym(lib_handle, c"cuEventElapsedTime")?,
                cu_launch_kernel: load_sym(lib_handle, c"cuLaunchKernel")?,
            })
        })();
        if res.is_err() {
            unsafe {
                #[cfg(target_os = "linux")]
                {
                    let _ = dlclose(lib_handle);
                }
                #[cfg(target_os = "windows")]
                {
                    let _ = FreeLibrary(lib_handle);
                }
            }
        }
        res
    }
}

fn check_cu(rc: CuResult, op: &str) -> Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(anyhow!("{op} failed with CUDA driver error {rc}"))
    }
}

struct CtxGuard<'a> {
    api: &'a CudaApi,
}

impl<'a> CtxGuard<'a> {
    fn push(api: &'a CudaApi, ctx: CuContext) -> Result<Self> {
        check_cu(unsafe { (api.cu_ctx_push_current)(ctx) }, "cuCtxPushCurrent")?;
        Ok(Self { api })
    }
}

impl Drop for CtxGuard<'_> {
    fn drop(&mut self) {
        let mut popped: CuContext = ptr::null_mut();
        unsafe {
            let _ = (self.api.cu_ctx_pop_current)(&mut popped);
        }
    }
}

/// Returns `true` when an encoded `cuda_ptx_dirty_tile` packet carries a GPU-detected `MoveRect`.
pub fn packet_has_scroll(payload: &[u8]) -> bool {
    payload.len() >= 12 && u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]) != 0
}

/// Counts `(solid_tiles, lossless_row_tiles, hybrid_bc1_tiles)` carried in a packet header.
pub fn packet_tile_mode_counts(payload: &[u8]) -> (u32, u32, u32) {
    if payload.len() < HEADER_BYTES {
        return (0, 0, 0);
    }
    let dirty_count = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
    let desc_end = HEADER_BYTES.saturating_add(dirty_count.saturating_mul(12));
    if payload.len() < desc_end {
        return (0, 0, 0);
    }
    let mut solid = 0u32;
    let mut row_coded = 0u32;
    let mut hybrid_bc1 = 0u32;
    for chunk in payload[HEADER_BYTES..desc_end].chunks_exact(12) {
        let flag = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        match flag {
            1 => solid += 1,
            2 => row_coded += 1,
            3 => hybrid_bc1 += 1,
            _ => {}
        }
    }
    (solid, row_coded, hybrid_bc1)
}

/// CUDA PTX parallel 32x32 dirty-tile + GPU-resident `MoveRect` scroll lossless/hybrid BGRA codec.
/// Reports both full CPU<->GPU PCIe round-trip time and pure GPU VRAM->VRAM time.
pub struct CudaPtxTileCodec {
    api: CudaApi,
    ctx: CuContext,
    module: CuModule,
    fn_row_hash: CuFunction,
    fn_detect_scroll: CuFunction,
    fn_encode: CuFunction,
    fn_compact: CuFunction,
    fn_pack: CuFunction,
    fn_scroll_copy: CuFunction,
    fn_scroll_commit: CuFunction,
    fn_decode: CuFunction,
    stream: CuStream,
    ev_enc_start: CuEvent,
    ev_enc_end: CuEvent,
    ev_dec_start: CuEvent,
    ev_dec_end: CuEvent,

    width: u32,
    height: u32,
    tiles_x: u32,
    num_tiles: u32,
    frame_bytes: usize,
    max_bitstream_bytes: usize,
    hybrid_mode: bool,
    backend_label: String,

    d_curr: CuDevicePtr,
    d_prev: CuDevicePtr,
    d_recon: CuDevicePtr,
    d_recon_tmp: CuDevicePtr,
    d_curr_row_hash: CuDevicePtr,
    d_prev_row_hash: CuDevicePtr,
    d_scroll_meta: CuDevicePtr,
    d_tile_flags: CuDevicePtr,
    d_tile_sizes: CuDevicePtr,
    d_dirty_ids: CuDevicePtr,
    d_dirty_offsets: CuDevicePtr,
    d_meta: CuDevicePtr,
    d_tile_slots: CuDevicePtr,
    d_bitstream_enc: CuDevicePtr,
    d_bitstream_dec: CuDevicePtr,

    h_curr: *mut u8,
    h_recon: *mut u8,
    h_bitstream: *mut u8,
    h_meta: *mut u32,
    #[cfg(target_os = "windows")]
    d3d11_res: *mut c_void,
}

unsafe impl Send for CudaPtxTileCodec {}

impl CudaPtxTileCodec {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        Self::new_inner(width, height, None, false)
    }

    pub fn new_hybrid(width: u32, height: u32) -> Result<Self> {
        Self::new_inner(width, height, None, true)
    }

    #[cfg(target_os = "windows")]
    pub fn new_for_d3d11_adapter(
        width: u32,
        height: u32,
        dxgi_adapter_ptr: *mut c_void,
    ) -> Result<Self> {
        if dxgi_adapter_ptr.is_null() {
            bail!("null IDXGIAdapter pointer passed to new_for_d3d11_adapter");
        }
        Self::new_inner(width, height, Some(dxgi_adapter_ptr), false)
    }

    #[cfg(target_os = "windows")]
    pub fn new_hybrid_for_d3d11_adapter(
        width: u32,
        height: u32,
        dxgi_adapter_ptr: *mut c_void,
    ) -> Result<Self> {
        if dxgi_adapter_ptr.is_null() {
            bail!("null IDXGIAdapter pointer passed to new_hybrid_for_d3d11_adapter");
        }
        Self::new_inner(width, height, Some(dxgi_adapter_ptr), true)
    }

    fn new_inner(
        width: u32,
        height: u32,
        dxgi_adapter_ptr: Option<*mut c_void>,
        hybrid_mode: bool,
    ) -> Result<Self> {
        if width == 0 || height == 0 {
            bail!("dimensions must be non-zero");
        }
        let api = CudaApi::load()?;
        check_cu(unsafe { (api.cu_init)(0) }, "cuInit")?;
        let mut dev: CuDevice = 0;
        #[cfg(target_os = "windows")]
        if let Some(adapter_ptr) = dxgi_adapter_ptr {
            check_cu(
                unsafe { (api.cu_d3d11_get_device)(&mut dev, adapter_ptr) },
                "cuD3D11GetDevice",
            )?;
        } else {
            check_cu(unsafe { (api.cu_device_get)(&mut dev, 0) }, "cuDeviceGet(0)")?;
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = dxgi_adapter_ptr;
            check_cu(unsafe { (api.cu_device_get)(&mut dev, 0) }, "cuDeviceGet(0)")?;
        }

        let mut name_buf = [0 as c_char; 128];
        let _ = unsafe { (api.cu_device_get_name)(name_buf.as_mut_ptr(), 128, dev) };
        let gpu_name = unsafe { CStr::from_ptr(name_buf.as_ptr()) }
            .to_string_lossy()
            .trim()
            .to_string();

        let mut ctx: CuContext = ptr::null_mut();
        check_cu(unsafe { (api.cu_ctx_create)(&mut ctx, 0, dev) }, "cuCtxCreate")?;
        let mut popped: CuContext = ptr::null_mut();
        let _ = unsafe { (api.cu_ctx_pop_current)(&mut popped) };

        let mut res = Self {
            api,
            ctx,
            module: ptr::null_mut(),
            fn_row_hash: ptr::null_mut(),
            fn_detect_scroll: ptr::null_mut(),
            fn_encode: ptr::null_mut(),
            fn_compact: ptr::null_mut(),
            fn_pack: ptr::null_mut(),
            fn_scroll_copy: ptr::null_mut(),
            fn_scroll_commit: ptr::null_mut(),
            fn_decode: ptr::null_mut(),
            stream: ptr::null_mut(),
            ev_enc_start: ptr::null_mut(),
            ev_enc_end: ptr::null_mut(),
            ev_dec_start: ptr::null_mut(),
            ev_dec_end: ptr::null_mut(),
            width,
            height,
            tiles_x: width.div_ceil(TILE_DIM),
            num_tiles: width.div_ceil(TILE_DIM) * height.div_ceil(TILE_DIM),
            frame_bytes: (width as usize) * (height as usize) * 4,
            max_bitstream_bytes: 0,
            hybrid_mode,
            backend_label: if hybrid_mode {
                format!("cuda-ptx-hybrid ({gpu_name})")
            } else {
                format!("cuda-ptx ({gpu_name})")
            },
            d_curr: 0,
            d_prev: 0,
            d_recon: 0,
            d_recon_tmp: 0,
            d_curr_row_hash: 0,
            d_prev_row_hash: 0,
            d_scroll_meta: 0,
            d_tile_flags: 0,
            d_tile_sizes: 0,
            d_dirty_ids: 0,
            d_dirty_offsets: 0,
            d_meta: 0,
            d_tile_slots: 0,
            d_bitstream_enc: 0,
            d_bitstream_dec: 0,
            h_curr: ptr::null_mut(),
            h_recon: ptr::null_mut(),
            h_bitstream: ptr::null_mut(),
            h_meta: ptr::null_mut(),
            #[cfg(target_os = "windows")]
            d3d11_res: ptr::null_mut(),
        };

        res.init_resources()?;
        Ok(res)
    }

    fn init_resources(&mut self) -> Result<()> {
        let _guard = CtxGuard::push(&self.api, self.ctx)?;

        let ptx_c = CString::new(PTX_SOURCE)?;
        check_cu(
            unsafe { (self.api.cu_module_load_data)(&mut self.module, ptx_c.as_ptr().cast()) },
            "cuModuleLoadData(cuda_tile_kernel.ptx)",
        )?;
        let load_fn = |dst: &mut CuFunction, name: &CStr, label: &str| -> Result<()> {
            check_cu(
                unsafe { (self.api.cu_module_get_function)(dst, self.module, name.as_ptr()) },
                label,
            )
        };
        load_fn(&mut self.fn_row_hash, c"cuda_row_hash", "cuModuleGetFunction(cuda_row_hash)")?;
        load_fn(
            &mut self.fn_detect_scroll,
            c"cuda_detect_scroll",
            "cuModuleGetFunction(cuda_detect_scroll)",
        )?;
        load_fn(&mut self.fn_encode, c"cuda_encode_tiles", "cuModuleGetFunction(cuda_encode_tiles)")?;
        load_fn(&mut self.fn_compact, c"cuda_compact_plan", "cuModuleGetFunction(cuda_compact_plan)")?;
        load_fn(&mut self.fn_pack, c"cuda_pack_bitstream", "cuModuleGetFunction(cuda_pack_bitstream)")?;
        load_fn(
            &mut self.fn_scroll_copy,
            c"cuda_apply_scroll_copy",
            "cuModuleGetFunction(cuda_apply_scroll_copy)",
        )?;
        load_fn(
            &mut self.fn_scroll_commit,
            c"cuda_apply_scroll_commit",
            "cuModuleGetFunction(cuda_apply_scroll_commit)",
        )?;
        load_fn(
            &mut self.fn_decode,
            c"cuda_decode_bitstream",
            "cuModuleGetFunction(cuda_decode_bitstream)",
        )?;

        check_cu(
            unsafe { (self.api.cu_stream_create)(&mut self.stream, 0) },
            "cuStreamCreate",
        )?;
        check_cu(
            unsafe { (self.api.cu_event_create)(&mut self.ev_enc_start, 0) },
            "cuEventCreate(enc_start)",
        )?;
        check_cu(
            unsafe { (self.api.cu_event_create)(&mut self.ev_enc_end, 0) },
            "cuEventCreate(enc_end)",
        )?;
        check_cu(
            unsafe { (self.api.cu_event_create)(&mut self.ev_dec_start, 0) },
            "cuEventCreate(dec_start)",
        )?;
        check_cu(
            unsafe { (self.api.cu_event_create)(&mut self.ev_dec_end, 0) },
            "cuEventCreate(dec_end)",
        )?;

        let nt = self.num_tiles as usize;
        let max_bs = HEADER_BYTES + nt * 12 + nt * SLOT_STRIDE;
        self.max_bitstream_bytes = max_bs;

        let alloc_dev = |ptr: &mut CuDevicePtr, bytes: usize, label: &str| -> Result<()> {
            check_cu(unsafe { (self.api.cu_mem_alloc)(ptr, bytes) }, label)
        };
        alloc_dev(&mut self.d_curr, self.frame_bytes, "cuMemAlloc(d_curr)")?;
        alloc_dev(&mut self.d_prev, self.frame_bytes, "cuMemAlloc(d_prev)")?;
        alloc_dev(&mut self.d_recon, self.frame_bytes, "cuMemAlloc(d_recon)")?;
        alloc_dev(&mut self.d_recon_tmp, self.frame_bytes, "cuMemAlloc(d_recon_tmp)")?;
        alloc_dev(
            &mut self.d_curr_row_hash,
            (self.height as usize) * 8,
            "cuMemAlloc(d_curr_row_hash)",
        )?;
        alloc_dev(
            &mut self.d_prev_row_hash,
            (self.height as usize) * 8,
            "cuMemAlloc(d_prev_row_hash)",
        )?;
        alloc_dev(&mut self.d_scroll_meta, 24, "cuMemAlloc(d_scroll_meta)")?;
        alloc_dev(&mut self.d_tile_flags, nt * 4, "cuMemAlloc(d_tile_flags)")?;
        alloc_dev(&mut self.d_tile_sizes, nt * 4, "cuMemAlloc(d_tile_sizes)")?;
        alloc_dev(&mut self.d_dirty_ids, nt * 4, "cuMemAlloc(d_dirty_ids)")?;
        alloc_dev(&mut self.d_dirty_offsets, nt * 4, "cuMemAlloc(d_dirty_offsets)")?;
        alloc_dev(&mut self.d_meta, 8, "cuMemAlloc(d_meta)")?;
        alloc_dev(&mut self.d_tile_slots, nt * SLOT_STRIDE, "cuMemAlloc(d_tile_slots)")?;
        alloc_dev(&mut self.d_bitstream_enc, max_bs, "cuMemAlloc(d_bitstream_enc)")?;
        alloc_dev(&mut self.d_bitstream_dec, max_bs, "cuMemAlloc(d_bitstream_dec)")?;

        let mut p_curr: *mut c_void = ptr::null_mut();
        let mut p_recon: *mut c_void = ptr::null_mut();
        let mut p_bs: *mut c_void = ptr::null_mut();
        let mut p_meta: *mut c_void = ptr::null_mut();
        check_cu(
            unsafe { (self.api.cu_mem_host_alloc)(&mut p_curr, self.frame_bytes, CU_MEMHOSTALLOC_PORTABLE) },
            "cuMemHostAlloc(h_curr)",
        )?;
        self.h_curr = p_curr.cast();
        check_cu(
            unsafe { (self.api.cu_mem_host_alloc)(&mut p_recon, self.frame_bytes, CU_MEMHOSTALLOC_PORTABLE) },
            "cuMemHostAlloc(h_recon)",
        )?;
        self.h_recon = p_recon.cast();
        check_cu(
            unsafe { (self.api.cu_mem_host_alloc)(&mut p_bs, max_bs, CU_MEMHOSTALLOC_PORTABLE) },
            "cuMemHostAlloc(h_bitstream)",
        )?;
        self.h_bitstream = p_bs.cast();
        check_cu(
            unsafe { (self.api.cu_mem_host_alloc)(&mut p_meta, 8, CU_MEMHOSTALLOC_PORTABLE) },
            "cuMemHostAlloc(h_meta)",
        )?;
        self.h_meta = p_meta.cast();

        Ok(())
    }
}

impl Drop for CudaPtxTileCodec {
    fn drop(&mut self) {
        if !self.ctx.is_null() {
            let _guard = CtxGuard::push(&self.api, self.ctx);
            unsafe {
                #[cfg(target_os = "windows")]
                if !self.d3d11_res.is_null() {
                    let _ = (self.api.cu_graphics_unregister_resource)(self.d3d11_res);
                    self.d3d11_res = ptr::null_mut();
                }
                if !self.h_curr.is_null() {
                    let _ = (self.api.cu_mem_free_host)(self.h_curr.cast());
                }
                if !self.h_recon.is_null() {
                    let _ = (self.api.cu_mem_free_host)(self.h_recon.cast());
                }
                if !self.h_bitstream.is_null() {
                    let _ = (self.api.cu_mem_free_host)(self.h_bitstream.cast());
                }
                if !self.h_meta.is_null() {
                    let _ = (self.api.cu_mem_free_host)(self.h_meta.cast());
                }
                for ptr in [
                    self.d_curr,
                    self.d_prev,
                    self.d_recon,
                    self.d_recon_tmp,
                    self.d_curr_row_hash,
                    self.d_prev_row_hash,
                    self.d_scroll_meta,
                    self.d_tile_flags,
                    self.d_tile_sizes,
                    self.d_dirty_ids,
                    self.d_dirty_offsets,
                    self.d_meta,
                    self.d_tile_slots,
                    self.d_bitstream_enc,
                    self.d_bitstream_dec,
                ] {
                    if ptr != 0 {
                        let _ = (self.api.cu_mem_free)(ptr);
                    }
                }
                for ev in [
                    self.ev_enc_start,
                    self.ev_enc_end,
                    self.ev_dec_start,
                    self.ev_dec_end,
                ] {
                    if !ev.is_null() {
                        let _ = (self.api.cu_event_destroy)(ev);
                    }
                }
                if !self.stream.is_null() {
                    let _ = (self.api.cu_stream_destroy)(self.stream);
                }
                if !self.module.is_null() {
                    let _ = (self.api.cu_module_unload)(self.module);
                }
            }
            drop(_guard);
            unsafe {
                let _ = (self.api.cu_ctx_destroy)(self.ctx);
            }
        }
    }
}

impl CudaPtxTileCodec {
    pub fn cuda_context(&self) -> *mut c_void {
        self.ctx
    }

    pub fn cuda_stream(&self) -> *mut c_void {
        self.stream
    }

    pub fn recon_device_ptr(&self) -> u64 {
        self.d_recon
    }

    pub fn backend_label(&self) -> &str {
        &self.backend_label
    }

    #[cfg(target_os = "windows")]
    pub fn register_d3d11_texture(&mut self, d3d11_tex_ptr: *mut c_void) -> Result<()> {
        if d3d11_tex_ptr.is_null() {
            bail!("null ID3D11Texture2D pointer passed to register_d3d11_texture");
        }
        let _guard = CtxGuard::push(&self.api, self.ctx)?;
        if !self.d3d11_res.is_null() {
            unsafe {
                let _ = (self.api.cu_graphics_unregister_resource)(self.d3d11_res);
            }
            self.d3d11_res = ptr::null_mut();
        }
        let mut res: *mut c_void = ptr::null_mut();
        check_cu(
            unsafe {
                (self.api.cu_graphics_d3d11_register_resource)(
                    &mut res,
                    d3d11_tex_ptr,
                    CU_GRAPHICS_REGISTER_FLAGS_NONE,
                )
            },
            "cuGraphicsD3D11RegisterResource",
        )?;
        self.d3d11_res = res;
        Ok(())
    }

    #[cfg(target_os = "windows")]
    pub fn encode_registered_d3d11(&mut self, frame_idx: usize) -> Result<EncodedBenchFrame> {
        if self.d3d11_res.is_null() {
            bail!("no D3D11 texture registered on CudaPtxTileCodec");
        }
        let _guard = CtxGuard::push(&self.api, self.ctx)?;
        let is_keyframe: u32 = if frame_idx == 0 { 1 } else { 0 };

        let t0 = Instant::now();
        unsafe {
            check_cu(
                (self.api.cu_event_record)(self.ev_enc_start, self.stream),
                "cuEventRecord(enc_start)",
            )?;
            check_cu(
                (self.api.cu_graphics_map_resources)(1, &mut self.d3d11_res, self.stream),
                "cuGraphicsMapResources(D3D11)",
            )?;
            let copy_res = (|| -> Result<()> {
                let mut src_arr = ptr::null_mut();
                check_cu(
                    (self.api.cu_graphics_subresource_get_mapped_array)(
                        &mut src_arr,
                        self.d3d11_res,
                        0,
                        0,
                    ),
                    "cuGraphicsSubResourceGetMappedArray(D3D11)",
                )?;
                let params = CudaMemcpy2d {
                    src_memory_type: CU_MEMORYTYPE_ARRAY,
                    src_array: src_arr,
                    dst_memory_type: CU_MEMORYTYPE_DEVICE,
                    dst_device: self.d_curr,
                    dst_pitch: (self.width as usize) * 4,
                    width_in_bytes: (self.width as usize) * 4,
                    height: self.height as usize,
                    ..Default::default()
                };
                check_cu(
                    (self.api.cu_memcpy_2d_async)(&params, self.stream),
                    "cuMemcpy2DAsync(D3D11->d_curr)",
                )
            })();
            let unmap_rc =
                (self.api.cu_graphics_unmap_resources)(1, &mut self.d3d11_res, self.stream);
            copy_res?;
            check_cu(unmap_rc, "cuGraphicsUnmapResources(D3D11)")?;
        }

        let (payload, gpu_only_encode_us) = self.run_encode_from_d_curr(is_keyframe)?;
        drop(_guard);
        std::mem::swap(&mut self.d_curr, &mut self.d_prev);
        std::mem::swap(&mut self.d_curr_row_hash, &mut self.d_prev_row_hash);
        let encode_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        Ok(EncodedBenchFrame {
            payload,
            encode_us,
            gpu_only_encode_us: Some(gpu_only_encode_us),
            is_keyframe: is_keyframe != 0,
        })
    }

    /// Decodes `payload` directly into device VRAM (`self.d_recon`) without D2H readback.
    pub fn decode_to_vram(&mut self, payload: &[u8]) -> Result<DecodedBenchStats> {
        let _guard = CtxGuard::push(&self.api, self.ctx)?;
        let t0 = Instant::now();
        self.upload_and_launch_decode(payload)?;
        check_cu(
            unsafe { (self.api.cu_stream_synchronize)(self.stream) },
            "cuStreamSynchronize(decode_to_vram)",
        )?;
        let decode_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        let mut gpu_ms: f32 = 0.0;
        check_cu(
            unsafe {
                (self.api.cu_event_elapsed_time)(&mut gpu_ms, self.ev_dec_start, self.ev_dec_end)
            },
            "cuEventElapsedTime(dec)",
        )?;
        Ok(DecodedBenchStats {
            decode_us,
            gpu_only_decode_us: Some(f64::from(gpu_ms) * 1000.0),
            backend: self.backend_label.clone(),
            decoded_pix_fmt: "bgra32-vram".to_string(),
        })
    }

    /// Copies device-resident `self.d_recon` to `out_bgra` for correctness verification.
    pub fn download_recon_bgra(&mut self, out_bgra: &mut [u8]) -> Result<()> {
        if out_bgra.len() < self.frame_bytes {
            bail!("output BGRA buffer too small");
        }
        let _guard = CtxGuard::push(&self.api, self.ctx)?;
        unsafe {
            check_cu(
                (self.api.cu_memcpy_dtoh_async)(
                    self.h_recon.cast(),
                    self.d_recon,
                    self.frame_bytes,
                    self.stream,
                ),
                "cuMemcpyDtoHAsync(download_recon)",
            )?;
            check_cu(
                (self.api.cu_stream_synchronize)(self.stream),
                "cuStreamSynchronize(download_recon)",
            )?;
            ptr::copy_nonoverlapping(self.h_recon, out_bgra.as_mut_ptr(), self.frame_bytes);
        }
        Ok(())
    }

    unsafe fn launch_encode_kernels(&self, is_keyframe: u32) -> Result<()> {
        let mut p_curr = self.d_curr;
        let mut p_prev = self.d_prev;
        let mut p_chash = self.d_curr_row_hash;
        let mut p_phash = self.d_prev_row_hash;
        let mut p_scroll = self.d_scroll_meta;
        let mut p_w = self.width;
        let mut p_h = self.height;
        let mut p_tx = self.tiles_x;
        let mut p_kf = is_keyframe;

        let mut hash_params: [*mut c_void; 4] = [
            (&mut p_curr as *mut u64).cast(),
            (&mut p_w as *mut u32).cast(),
            (&mut p_h as *mut u32).cast(),
            (&mut p_chash as *mut u64).cast(),
        ];
        check_cu(
            (self.api.cu_launch_kernel)(
                self.fn_row_hash,
                self.height,
                1,
                1,
                32,
                1,
                1,
                0,
                self.stream,
                hash_params.as_mut_ptr(),
                ptr::null_mut(),
            ),
            "cuLaunchKernel(cuda_row_hash)",
        )?;

        let mut detect_params: [*mut c_void; 8] = [
            (&mut p_curr as *mut u64).cast(),
            (&mut p_prev as *mut u64).cast(),
            (&mut p_chash as *mut u64).cast(),
            (&mut p_phash as *mut u64).cast(),
            (&mut p_w as *mut u32).cast(),
            (&mut p_h as *mut u32).cast(),
            (&mut p_kf as *mut u32).cast(),
            (&mut p_scroll as *mut u64).cast(),
        ];
        check_cu(
            (self.api.cu_launch_kernel)(
                self.fn_detect_scroll,
                1,
                1,
                1,
                128,
                1,
                1,
                0,
                self.stream,
                detect_params.as_mut_ptr(),
                ptr::null_mut(),
            ),
            "cuLaunchKernel(cuda_detect_scroll)",
        )?;

        let mut p_flags = self.d_tile_flags;
        let mut p_sizes = self.d_tile_sizes;
        let mut p_slots = self.d_tile_slots;
        let mut p_hybrid: u32 = u32::from(self.hybrid_mode);
        let mut enc_params: [*mut c_void; 11] = [
            (&mut p_curr as *mut u64).cast(),
            (&mut p_prev as *mut u64).cast(),
            (&mut p_scroll as *mut u64).cast(),
            (&mut p_w as *mut u32).cast(),
            (&mut p_h as *mut u32).cast(),
            (&mut p_tx as *mut u32).cast(),
            (&mut p_kf as *mut u32).cast(),
            (&mut p_hybrid as *mut u32).cast(),
            (&mut p_flags as *mut u64).cast(),
            (&mut p_sizes as *mut u64).cast(),
            (&mut p_slots as *mut u64).cast(),
        ];
        check_cu(
            (self.api.cu_launch_kernel)(
                self.fn_encode,
                self.num_tiles,
                1,
                1,
                32,
                1,
                1,
                0,
                self.stream,
                enc_params.as_mut_ptr(),
                ptr::null_mut(),
            ),
            "cuLaunchKernel(cuda_encode_tiles)",
        )?;

        let mut p_nt = self.num_tiles;
        let mut p_dids = self.d_dirty_ids;
        let mut p_doffs = self.d_dirty_offsets;
        let mut p_meta = self.d_meta;
        let mut p_bs = self.d_bitstream_enc;
        let mut cmp_params: [*mut c_void; 8] = [
            (&mut p_flags as *mut u64).cast(),
            (&mut p_sizes as *mut u64).cast(),
            (&mut p_scroll as *mut u64).cast(),
            (&mut p_nt as *mut u32).cast(),
            (&mut p_dids as *mut u64).cast(),
            (&mut p_doffs as *mut u64).cast(),
            (&mut p_meta as *mut u64).cast(),
            (&mut p_bs as *mut u64).cast(),
        ];
        check_cu(
            (self.api.cu_launch_kernel)(
                self.fn_compact,
                1,
                1,
                1,
                1,
                1,
                1,
                0,
                self.stream,
                cmp_params.as_mut_ptr(),
                ptr::null_mut(),
            ),
            "cuLaunchKernel(cuda_compact_plan)",
        )?;

        let mut pack_params: [*mut c_void; 6] = [
            (&mut p_dids as *mut u64).cast(),
            (&mut p_doffs as *mut u64).cast(),
            (&mut p_meta as *mut u64).cast(),
            (&mut p_sizes as *mut u64).cast(),
            (&mut p_slots as *mut u64).cast(),
            (&mut p_bs as *mut u64).cast(),
        ];
        check_cu(
            (self.api.cu_launch_kernel)(
                self.fn_pack,
                self.num_tiles,
                1,
                1,
                32,
                1,
                1,
                0,
                self.stream,
                pack_params.as_mut_ptr(),
                ptr::null_mut(),
            ),
            "cuLaunchKernel(cuda_pack_bitstream)",
        )
    }

    fn run_encode_from_d_curr(&self, is_keyframe: u32) -> Result<(Vec<u8>, f64)> {
        unsafe {
            self.launch_encode_kernels(is_keyframe)?;
            check_cu(
                (self.api.cu_event_record)(self.ev_enc_end, self.stream),
                "cuEventRecord(enc_end)",
            )?;
            check_cu(
                (self.api.cu_memcpy_dtoh_async)(self.h_meta.cast(), self.d_meta, 8, self.stream),
                "cuMemcpyDtoHAsync(d_meta)",
            )?;
            check_cu(
                (self.api.cu_stream_synchronize)(self.stream),
                "cuStreamSynchronize(meta)",
            )?;
        }

        let total_bytes = unsafe { *self.h_meta.add(1) } as usize;
        if total_bytes < HEADER_BYTES || total_bytes > self.max_bitstream_bytes {
            bail!("invalid CUDA bitstream size {total_bytes}");
        }

        let payload = unsafe {
            check_cu(
                (self.api.cu_memcpy_dtoh_async)(
                    self.h_bitstream.cast(),
                    self.d_bitstream_enc,
                    total_bytes,
                    self.stream,
                ),
                "cuMemcpyDtoHAsync(d_bitstream)",
            )?;
            check_cu(
                (self.api.cu_stream_synchronize)(self.stream),
                "cuStreamSynchronize(bitstream)",
            )?;
            slice::from_raw_parts(self.h_bitstream, total_bytes).to_vec()
        };

        let mut gpu_ms: f32 = 0.0;
        check_cu(
            unsafe {
                (self.api.cu_event_elapsed_time)(&mut gpu_ms, self.ev_enc_start, self.ev_enc_end)
            },
            "cuEventElapsedTime(enc)",
        )?;
        let gpu_only_encode_us = f64::from(gpu_ms) * 1000.0;
        Ok((payload, gpu_only_encode_us))
    }

    fn upload_and_launch_decode(&self, payload: &[u8]) -> Result<()> {
        if payload.len() < HEADER_BYTES || payload.len() > self.max_bitstream_bytes {
            bail!("invalid CUDA payload length {}", payload.len());
        }
        let dirty_count = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
        let has_scroll = u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]) != 0;

        unsafe {
            ptr::copy_nonoverlapping(payload.as_ptr(), self.h_bitstream, payload.len());
            check_cu(
                (self.api.cu_memcpy_htod_async)(
                    self.d_bitstream_dec,
                    self.h_bitstream.cast(),
                    payload.len(),
                    self.stream,
                ),
                "cuMemcpyHtoDAsync(d_bitstream_dec)",
            )?;
            check_cu(
                (self.api.cu_event_record)(self.ev_dec_start, self.stream),
                "cuEventRecord(dec_start)",
            )?;

            let mut p_bs = self.d_bitstream_dec;
            let mut p_w = self.width;
            let mut p_h = self.height;
            let mut p_tx = self.tiles_x;
            let mut p_recon = self.d_recon;
            let mut p_recon_tmp = self.d_recon_tmp;

            if has_scroll {
                let mut copy_params: [*mut c_void; 5] = [
                    (&mut p_bs as *mut u64).cast(),
                    (&mut p_recon as *mut u64).cast(),
                    (&mut p_recon_tmp as *mut u64).cast(),
                    (&mut p_w as *mut u32).cast(),
                    (&mut p_h as *mut u32).cast(),
                ];
                check_cu(
                    (self.api.cu_launch_kernel)(
                        self.fn_scroll_copy,
                        self.height,
                        1,
                        1,
                        128,
                        1,
                        1,
                        0,
                        self.stream,
                        copy_params.as_mut_ptr(),
                        ptr::null_mut(),
                    ),
                    "cuLaunchKernel(cuda_apply_scroll_copy)",
                )?;

                let mut commit_params: [*mut c_void; 5] = [
                    (&mut p_bs as *mut u64).cast(),
                    (&mut p_recon_tmp as *mut u64).cast(),
                    (&mut p_recon as *mut u64).cast(),
                    (&mut p_w as *mut u32).cast(),
                    (&mut p_h as *mut u32).cast(),
                ];
                check_cu(
                    (self.api.cu_launch_kernel)(
                        self.fn_scroll_commit,
                        self.height,
                        1,
                        1,
                        128,
                        1,
                        1,
                        0,
                        self.stream,
                        commit_params.as_mut_ptr(),
                        ptr::null_mut(),
                    ),
                    "cuLaunchKernel(cuda_apply_scroll_commit)",
                )?;
            }

            if dirty_count > 0 {
                let mut dec_params: [*mut c_void; 5] = [
                    (&mut p_bs as *mut u64).cast(),
                    (&mut p_w as *mut u32).cast(),
                    (&mut p_h as *mut u32).cast(),
                    (&mut p_tx as *mut u32).cast(),
                    (&mut p_recon as *mut u64).cast(),
                ];
                check_cu(
                    (self.api.cu_launch_kernel)(
                        self.fn_decode,
                        dirty_count,
                        1,
                        1,
                        32,
                        1,
                        1,
                        0,
                        self.stream,
                        dec_params.as_mut_ptr(),
                        ptr::null_mut(),
                    ),
                    "cuLaunchKernel(cuda_decode_bitstream)",
                )?;
            }

            check_cu(
                (self.api.cu_event_record)(self.ev_dec_end, self.stream),
                "cuEventRecord(dec_end)",
            )?;
        }
        Ok(())
    }
}

impl LosslessBenchCodec for CudaPtxTileCodec {
    fn name(&self) -> &'static str {
        if self.hybrid_mode {
            "cuda_ptx_hybrid_tile"
        } else {
            "cuda_ptx_dirty_tile"
        }
    }

    fn fidelity_class(&self) -> &'static str {
        if self.hybrid_mode {
            "hybrid_text_lossless"
        } else {
            "rgb_bit_exact"
        }
    }

    fn codec_kind(&self) -> VideoCodec {
        VideoCodec::H264
    }

    fn encode_frame(&mut self, bgra: &[u8], frame_idx: usize) -> Result<EncodedBenchFrame> {
        if bgra.len() < self.frame_bytes {
            bail!("input BGRA buffer too small");
        }
        let _guard = CtxGuard::push(&self.api, self.ctx)?;
        let is_keyframe: u32 = if frame_idx == 0 { 1 } else { 0 };

        let t0 = Instant::now();
        unsafe {
            ptr::copy_nonoverlapping(bgra.as_ptr(), self.h_curr, self.frame_bytes);
            check_cu(
                (self.api.cu_memcpy_htod_async)(
                    self.d_curr,
                    self.h_curr.cast(),
                    self.frame_bytes,
                    self.stream,
                ),
                "cuMemcpyHtoDAsync(d_curr)",
            )?;
            check_cu(
                (self.api.cu_event_record)(self.ev_enc_start, self.stream),
                "cuEventRecord(enc_start)",
            )?;
        }

        let (payload, gpu_only_encode_us) = self.run_encode_from_d_curr(is_keyframe)?;
        drop(_guard);
        std::mem::swap(&mut self.d_curr, &mut self.d_prev);
        std::mem::swap(&mut self.d_curr_row_hash, &mut self.d_prev_row_hash);
        let encode_us = t0.elapsed().as_secs_f64() * 1_000_000.0;

        Ok(EncodedBenchFrame {
            payload,
            encode_us,
            gpu_only_encode_us: Some(gpu_only_encode_us),
            is_keyframe: is_keyframe != 0,
        })
    }

    fn decode_frame(&mut self, payload: &[u8], out_bgra: &mut [u8]) -> Result<DecodedBenchStats> {
        if out_bgra.len() < self.frame_bytes {
            bail!("output BGRA buffer too small");
        }
        let _guard = CtxGuard::push(&self.api, self.ctx)?;

        let t0 = Instant::now();
        self.upload_and_launch_decode(payload)?;
        unsafe {
            check_cu(
                (self.api.cu_memcpy_dtoh_async)(
                    self.h_recon.cast(),
                    self.d_recon,
                    self.frame_bytes,
                    self.stream,
                ),
                "cuMemcpyDtoHAsync(d_recon)",
            )?;
            check_cu((self.api.cu_stream_synchronize)(self.stream), "cuStreamSynchronize(recon)")?;
            ptr::copy_nonoverlapping(self.h_recon, out_bgra.as_mut_ptr(), self.frame_bytes);
        }

        let decode_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        let mut gpu_ms: f32 = 0.0;
        check_cu(
            unsafe { (self.api.cu_event_elapsed_time)(&mut gpu_ms, self.ev_dec_start, self.ev_dec_end) },
            "cuEventElapsedTime(dec)",
        )?;
        let gpu_only_decode_us = f64::from(gpu_ms) * 1000.0;

        Ok(DecodedBenchStats {
            decode_us,
            gpu_only_decode_us: Some(gpu_only_decode_us),
            backend: self.backend_label.clone(),
            decoded_pix_fmt: "bgra32".to_string(),
        })
    }
}
