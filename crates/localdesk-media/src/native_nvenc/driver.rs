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
#[cfg(target_os = "linux")]
use super::pinned::{CudaPinnedPool, HostOps};
#[cfg(target_os = "linux")]
use std::{ptr::NonNull, sync::{Mutex, Weak}};

#[cfg(target_os = "linux")]
struct HostFns {
    // SAFETY: matching CUDA driver ABI. Cuda owns the library for both entry points.
    alloc: unsafe extern "system" fn(*mut Ptr, usize, u32) -> i32,
    free: ContextFn,
}

#[cfg(target_os = "linux")]
impl HostFns {
    fn load(lib: &Library) -> Result<Self> {
        Ok(Self {
            alloc: symbol!(lib, c"cuMemHostAlloc", (*mut Ptr, usize, u32)),
            free: symbol!(lib, c"cuMemFreeHost", (Ptr)),
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
#[derive(Default)]
pub(super) struct Counts {
    pub uploads: std::sync::atomic::AtomicUsize,
    pub host_alloc: std::sync::atomic::AtomicUsize,
    pub host_free: std::sync::atomic::AtomicUsize,
    pub device_alloc: std::sync::atomic::AtomicUsize,
    pub device_free: std::sync::atomic::AtomicUsize,
}

pub(super) struct Cuda {
    #[cfg(target_os = "linux")]
    host: Option<HostFns>,
    #[cfg(target_os = "linux")]
    pool: Mutex<Weak<CudaPinnedPool<Self>>>,
    #[cfg(all(test, target_os = "linux"))]
    pub counts: Arc<Counts>,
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
// SAFETY: the context is detached before publication. Its library and entry points
// remain live until the last encoder or host block releases its Arc.
unsafe impl Send for Cuda {}
// SAFETY: CUDA supports concurrent thread-local push/pop of a shared context.
// Capture allocates independent host blocks, only the encoder uses its device buffer.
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
            #[cfg(target_os = "linux")]
            host: HostFns::load(&lib).ok(),
            #[cfg(target_os = "linux")]
            pool: Mutex::default(),
            #[cfg(all(test, target_os = "linux"))]
            counts: Arc::default(),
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
        #[cfg(all(test, target_os = "linux"))]
        self.counts.device_alloc.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(ptr)
    }
    pub fn copy(&self, ptr: u64, src: &[u8]) -> Result<()> {
        #[cfg(all(test, target_os = "linux"))]
        self.counts.uploads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        check(
            unsafe { (self.upload)(ptr, src.as_ptr(), src.len()) },
            "cuMemcpyHtoD",
        )?;
        check(unsafe { (self.sync)(null_mut()) }, "cuStreamSynchronize")
            .context("complete BGRA upload")
    }
    pub fn free(&self, p: u64) -> Result<()> {
        // SAFETY: CudaInputBuffer drops its unique device allocation once, after
        // unregistering the input and before releasing the owning context.
        check(unsafe { (self.free)(p) }, "cuMemFree")?;
        #[cfg(all(test, target_os = "linux"))]
        self.counts.device_free.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn pinned_pool(self: &Arc<Self>) -> Option<Arc<dyn localdesk_core::PinnedFramePool>> {
        self.host.as_ref()?;
        let mut weak = self.pool.lock().ok()?;
        let pool = weak.upgrade().unwrap_or_else(|| {
            let pool = Arc::new(CudaPinnedPool::new(self.clone()));
            *weak = Arc::downgrade(&pool);
            pool
        });
        Some(pool)
    }
}
impl Drop for Cuda {
    fn drop(&mut self) {
        if !self.ctx.is_null() && unsafe { (self.destroy)(self.ctx) } != 0 {
            tracing::warn!("cuCtxDestroy failed")
        }
    }
}

#[cfg(target_os = "linux")]
// SAFETY: portable CUDA host allocations are disjoint, CPU accessible across threads,
// and remain live until freed with the matching driver under this context.
unsafe impl HostOps for Cuda {
    fn allocate_host(&self, bytes: usize) -> Option<NonNull<u8>> {
        const CU_MEMHOSTALLOC_PORTABLE: u32 = 0x01;
        let host = self.host.as_ref()?;
        let _guard = self.enter().ok()?;
        let mut ptr = null_mut();
        // SAFETY: valid output pointer, current context and a supported flag.
        let status = unsafe { (host.alloc)(&mut ptr, bytes, CU_MEMHOSTALLOC_PORTABLE) };
        if status != 0 {
            tracing::warn!(status, bytes, "cuMemHostAlloc failed, using pageable frame");
            return None;
        }
        #[cfg(test)]
        self.counts.host_alloc.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        NonNull::new(ptr.cast())
    }

    // SAFETY: the caller returns the exact pointer from allocate_host once.
    unsafe fn free_host(&self, ptr: NonNull<u8>, _bytes: usize) {
        let (Some(host), Ok(_guard)) = (&self.host, self.enter()) else {
            tracing::error!("cannot bind CUDA context to release host memory");
            return;
        };
        // SAFETY: Block::drop transfers its unique live allocation under this context.
        let status = unsafe { (host.free)(ptr.as_ptr().cast()) };
        if status != 0 {
            tracing::error!(status, "cuMemFreeHost failed");
        }
        #[cfg(test)]
        if status == 0 {
            self.counts.host_free.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}
