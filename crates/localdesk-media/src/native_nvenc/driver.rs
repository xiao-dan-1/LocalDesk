use super::abi::*;
use anyhow::{ensure, Context, Result};
use crate::gpu_driver::Library;
use std::{ptr::null_mut, sync::Arc};

macro_rules! symbol {
    ($lib:expr, $name:expr, ($($t:ty),*)) => {{
        let p = $lib.symbol($name)?;
        // SAFETY: these named driver entry points use the system ABI.
        unsafe { std::mem::transmute::<Ptr, unsafe extern "system" fn($($t),*) -> i32>(p) }
    }};
}
pub(super) fn check(code: i32, operation: &str) -> Result<()> {
    ensure!(code == 0, "{operation} returned driver status {code}");
    Ok(())
}
pub(super) fn negotiate(max: u32) -> Result<u32> {
    ensure!(
        max >= API << 4,
        "NVENC driver API {}.{} < 12.0",
        max >> 4,
        max & 15
    );
    Ok(API)
}
pub(super) struct Driver {
    pub table: Table,
    _module: Library,
}
impl Driver {
    pub fn load() -> Result<Self> {
        let lib = Library::nvenc()?;
        let query = symbol!(lib, c"NvEncodeAPIGetMaxSupportedVersion", (*mut u32));
        let mut max = 0;
        check(
            unsafe { query(&mut max) },
            "NvEncodeAPIGetMaxSupportedVersion",
        )?;
        negotiate(max)?;
        let create = symbol!(lib, c"NvEncodeAPICreateInstance", (*mut Table));
        let mut table = Table::new();
        check(unsafe { create(&mut table) }, "NvEncodeAPICreateInstance")?;
        ensure!(
            table.close.is_some()
                && table.unlock.is_some()
                && table.unmap.is_some()
                && table.unregister.is_some()
                && table.destroy_output.is_some()
                && table.reconfigure.is_some(),
            "incomplete NVENC API"
        );
        tracing::debug!(max, abi = API, "negotiated NVENC API");
        Ok(Self {
            table,
            _module: lib,
        })
    }
}

type ContextFn = unsafe extern "system" fn(Ptr) -> i32;
pub(super) struct Cuda {
    _lib: Library,
    pub ctx: Ptr,
    push: ContextFn,
    pop: unsafe extern "system" fn(*mut Ptr) -> i32,
    destroy: ContextFn,
    alloc: unsafe extern "system" fn(*mut u64, usize) -> i32,
    free: unsafe extern "system" fn(u64) -> i32,
    upload: unsafe extern "system" fn(u64, *const u8, usize) -> i32,
    sync: ContextFn,
}
// SAFETY: only shared by a single encoder and its replacement while rebuilding.
// Context binding is thread-local, balanced by Current, with no concurrent calls.
unsafe impl Send for Cuda {}
unsafe impl Sync for Cuda {}
pub(super) struct Current<'a>(&'a Cuda);
impl Drop for Current<'_> {
    fn drop(&mut self) {
        let mut old = null_mut();
        if unsafe { (self.0.pop)(&mut old) } != 0 || old != self.0.ctx {
            tracing::error!("CUDA context stack mismatch")
        }
    }
}
impl Cuda {
    pub fn new() -> Result<Arc<Self>> {
        let lib = Library::cuda_eager()?;
        let init = symbol!(lib, c"cuInit", (u32));
        let dev = symbol!(lib, c"cuDeviceGet", (*mut i32, i32));
        let create = symbol!(lib, c"cuCtxCreate_v2", (*mut Ptr, u32, i32));
        let mut d = Self {
            ctx: null_mut(),
            push: symbol!(lib, c"cuCtxPushCurrent_v2", (Ptr)),
            pop: symbol!(lib, c"cuCtxPopCurrent_v2", (*mut Ptr)),
            destroy: symbol!(lib, c"cuCtxDestroy_v2", (Ptr)),
            alloc: symbol!(lib, c"cuMemAlloc_v2", (*mut u64, usize)),
            free: symbol!(lib, c"cuMemFree_v2", (u64)),
            upload: symbol!(lib, c"cuMemcpyHtoD_v2", (u64, *const u8, usize)),
            sync: symbol!(lib, c"cuStreamSynchronize", (Ptr)),
            _lib: lib,
        };
        let mut id = 0;
        check(unsafe { init(0) }, "cuInit")?;
        check(unsafe { dev(&mut id, 0) }, "cuDeviceGet")?;
        check(unsafe { create(&mut d.ctx, 0, id) }, "cuCtxCreate")?;
        let mut prev = null_mut();
        check(unsafe { (d.pop)(&mut prev) }, "cuCtxPopCurrent")?;
        ensure!(prev == d.ctx, "unexpected CUDA context");
        Ok(Arc::new(d))
    }
    pub fn enter(&self) -> Result<Current<'_>> {
        check(unsafe { (self.push)(self.ctx) }, "cuCtxPushCurrent")?;
        Ok(Current(self))
    }
    pub fn allocate(&self, len: usize) -> Result<u64> {
        let mut ptr = 0;
        check(unsafe { (self.alloc)(&mut ptr, len) }, "cuMemAlloc")?;
        Ok(ptr)
    }
    pub fn copy(&self, ptr: u64, src: &[u8]) -> Result<()> {
        check(
            unsafe { (self.upload)(ptr, src.as_ptr(), src.len()) },
            "cuMemcpyHtoD",
        )?;
        check(unsafe { (self.sync)(null_mut()) }, "cuStreamSynchronize")
            .context("complete BGRA upload")
    }
    pub fn free(&self, p: u64) -> Result<()> {
        check(unsafe { (self.free)(p) }, "cuMemFree")
    }
}
impl Drop for Cuda {
    fn drop(&mut self) {
        if !self.ctx.is_null() && unsafe { (self.destroy)(self.ctx) } != 0 {
            tracing::warn!("cuCtxDestroy failed")
        }
    }
}
