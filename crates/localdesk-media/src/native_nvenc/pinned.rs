//! Linux host staging. Leases own their allocation and only weakly reference the cache.
use anyhow::Result;
use localdesk_core::{GpuCaptureSurface, PinnedFrameBuffer, PinnedFramePool};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, Weak};

const MAX_PINNED_SLOTS: usize = 3;

/// # Safety
/// Each success transfers a distinct writable allocation of exactly `bytes` accessible
/// on any thread until the matching free. The allocator owns its context.
// SAFETY: implementations must uphold the allocation and lifetime contract above.
pub(super) unsafe trait HostOps: Send + Sync + 'static {
    fn allocate_host(&self, bytes: usize) -> Option<NonNull<u8>>;
    /// # Safety
    /// The pointer must be a live allocation of this allocator with no remaining borrows.
    // SAFETY: ownership returns to the allocator exactly once at the end of the lease.
    unsafe fn free_host(&self, ptr: NonNull<u8>, bytes: usize);
}

struct Block<C: HostOps> {
    cu: Arc<C>,
    ptr: NonNull<u8>,
    capacity: usize,
}

// SAFETY: HostOps permits cross-thread access and the block uniquely owns its allocation.
unsafe impl<C: HostOps> Send for Block<C> {}
// SAFETY: shared references expose immutable bytes only. Writes require an exclusive lease.
unsafe impl<C: HostOps> Sync for Block<C> {}

impl<C: HostOps> Drop for Block<C> {
    fn drop(&mut self) {
        // SAFETY: sole owner, all slice borrows ended. The Arc keeps the context alive.
        unsafe { self.cu.free_host(self.ptr, self.capacity) };
    }
}

struct Slots<C: HostOps> {
    bytes: usize,
    leased: usize,
    idle: Vec<Block<C>>,
}

pub(super) struct CudaPinnedPool<C: HostOps> {
    cu: Arc<C>,
    slots: Arc<Mutex<Slots<C>>>,
}

impl<C: HostOps> CudaPinnedPool<C> {
    pub(super) fn new(cu: Arc<C>) -> Self {
        Self {
            cu,
            slots: Arc::new(Mutex::new(Slots {
                bytes: 0,
                leased: 0,
                idle: Vec::with_capacity(MAX_PINNED_SLOTS),
            })),
        }
    }
}

impl<C: HostOps> PinnedFramePool for CudaPinnedPool<C> {
    fn acquire(&self, bytes: usize) -> Option<Box<dyn PinnedFrameBuffer>> {
        if bytes == 0 || bytes > isize::MAX as usize {
            return None;
        }
        let mut slots = self.slots.lock().ok()?;
        if slots.bytes != bytes {
            slots.idle.clear();
            slots.bytes = bytes;
        }
        // Even outstanding frames from the previous resolution count against the limit.
        if slots.leased >= MAX_PINNED_SLOTS {
            return None;
        }
        let block = match slots.idle.pop() {
            Some(block) => block,
            None => {
                let ptr = self.cu.allocate_host(bytes)?;
                // SAFETY: fresh exclusive allocation. Initialize once before forming Rust slices.
                unsafe { ptr.as_ptr().write_bytes(0, bytes) };
                Block { cu: self.cu.clone(), ptr, capacity: bytes }
            }
        };
        slots.leased += 1;
        Some(Box::new(PinnedBgraSurface {
            block: Some(block),
            slots: Arc::downgrade(&self.slots),
        }))
    }
}

struct PinnedBgraSurface<C: HostOps> {
    // Taken only during Drop, after the last surface reference disappears.
    block: Option<Block<C>>,
    slots: Weak<Mutex<Slots<C>>>,
}

impl<C: HostOps> std::fmt::Debug for PinnedBgraSurface<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinnedBgraSurface").finish_non_exhaustive()
    }
}

impl<C: HostOps> PinnedFrameBuffer for PinnedBgraSurface<C> {
    fn as_mut_slice(&mut self) -> &mut [u8] {
        let Some(b) = &mut self.block else { return &mut [] };
        // SAFETY: the initialized block is uniquely borrowed until publication.
        unsafe { std::slice::from_raw_parts_mut(b.ptr.as_ptr(), b.capacity) }
    }

    fn into_surface(self: Box<Self>) -> Arc<dyn GpuCaptureSurface> {
        Arc::<Self>::from(self)
    }
}

impl<C: HostOps> GpuCaptureSurface for PinnedBgraSurface<C> {
    fn device_generation(&self) -> u64 { 0 }

    fn pinned_bgra(&self) -> Option<&[u8]> {
        let b = self.block.as_ref()?;
        // SAFETY: the initialized block stays immutable and leased for this entire borrow.
        Some(unsafe { std::slice::from_raw_parts(b.ptr.as_ptr(), b.capacity) })
    }

    fn download_bgra(&self) -> Result<Vec<u8>> {
        Ok(self.pinned_bgra().ok_or_else(|| anyhow::anyhow!("released staging block"))?.to_vec())
    }
}

impl<C: HostOps> Drop for PinnedBgraSurface<C> {
    fn drop(&mut self) {
        let Some(pool) = self.slots.upgrade() else { return };
        let Ok(mut slots) = pool.lock() else { return };
        if let Some(block) = self.block.take() {
            slots.leased -= 1;
            if block.capacity == slots.bytes && slots.idle.len() < MAX_PINNED_SLOTS {
                slots.idle.push(block);
            }
        }
    }
}

#[cfg(test)]
mod tests;
