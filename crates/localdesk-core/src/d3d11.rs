use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr::NonNull;
#[cfg(any(windows, test))]
use std::sync::Arc;

use anyhow::{ensure, Result};

/// A writable D3D11 subresource leased from an AVFrame pool.
pub struct BorrowedD3d11Texture<'a> {
    texture: NonNull<c_void>,
    subresource: u32,
    device_generation: u64,
    _lease: PhantomData<&'a mut c_void>,
}

impl<'a> BorrowedD3d11Texture<'a> {
    /// # Safety
    /// A non-null pointer must identify a live ID3D11Texture2D on the device
    /// identified by `device_generation`. Its selected subresource must remain
    /// available for exclusive writes for 'a. No COM reference is transferred.
    pub unsafe fn from_raw(
        ptr: *mut c_void,
        subresource: u32,
        device_generation: u64,
    ) -> Option<Self> {
        Some(Self {
            texture: NonNull::new(ptr)?,
            subresource,
            device_generation,
            _lease: PhantomData,
        })
    }

    pub fn device_generation(&self) -> u64 {
        self.device_generation
    }

    /// Only expose the destination to the copy operation on its own device.
    pub fn copy_on(
        self,
        source_generation: u64,
        copy: impl FnOnce(NonNull<c_void>, u32) -> Result<()>,
    ) -> Result<()> {
        ensure!(
            self.device_generation() == source_generation,
            "D3D11 device generation mismatch: source {source_generation}, destination {}",
            self.device_generation()
        );
        copy(self.texture, self.subresource)
    }
}

/// COM references independent of the capture ring's Arc count.
#[cfg(any(windows, test))]
#[derive(Clone)]
pub struct D3d11Input {
    device: NonNull<c_void>,
    texture: NonNull<c_void>,
    device_generation: u64,
    _owner: Arc<dyn Send + Sync>,
}

#[cfg(any(windows, test))]
impl D3d11Input {
    /// # Safety
    /// For a non-null pair, the owner must keep the multithread-protected
    /// ID3D11Device of this generation and its BGRA ID3D11Texture2D alive.
    /// Pixels are leased separately by the captured frame.
    pub unsafe fn new(
        device: *mut c_void,
        texture: *mut c_void,
        device_generation: u64,
        owner: Arc<dyn Send + Sync>,
    ) -> Option<Self> {
        Some(Self {
            device: NonNull::new(device)?,
            texture: NonNull::new(texture)?,
            device_generation,
            _owner: owner,
        })
    }

    pub fn device(&self) -> *mut c_void {
        self.device.as_ptr()
    }

    pub fn texture(&self) -> *mut c_void {
        self.texture.as_ptr()
    }

    pub fn device_generation(&self) -> u64 {
        self.device_generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::{from_mut, null_mut};

    #[test]
    fn borrowed_texture_rejects_null() {
        // SAFETY: null is explicitly rejected.
        assert!(unsafe { BorrowedD3d11Texture::from_raw(null_mut(), 0, 1) }.is_none());
    }

    fn mock_texture(storage: &mut u8) -> BorrowedD3d11Texture<'_> {
        // SAFETY: the mock copy only compares this live address and subresource.
        unsafe { BorrowedD3d11Texture::from_raw(from_mut(storage).cast(), 3, 42) }.unwrap()
    }

    #[test]
    fn different_generation_never_calls_copy() {
        let mut storage = 0;
        let result = mock_texture(&mut storage).copy_on(41, |_, _| panic!("cross-device copy"));
        assert!(result.unwrap_err().to_string().contains("generation mismatch"));
    }

    #[test]
    fn same_generation_copies_selected_subresource() {
        let mut storage = 0;
        let expected = from_mut(&mut storage).cast::<c_void>();
        let mut copied = None;
        mock_texture(&mut storage)
            .copy_on(42, |ptr, index| {
                copied = Some((ptr.as_ptr(), index));
                Ok(())
            })
            .unwrap();
        assert_eq!(copied, Some((expected, 3)));
    }

    #[test]
    fn input_rejects_null_device() {
        let mut texture = 0u8;
        // SAFETY: the null device prevents construction.
        let input = unsafe {
            D3d11Input::new(null_mut(), from_mut(&mut texture).cast(), 7, Arc::new(()))
        };
        assert!(input.is_none());
    }

    #[test]
    fn input_rejects_null_texture() {
        let mut device = 0u8;
        // SAFETY: the null texture prevents construction.
        let input = unsafe {
            D3d11Input::new(from_mut(&mut device).cast(), null_mut(), 7, Arc::new(()))
        };
        assert!(input.is_none());
    }

    #[test]
    fn input_clone_keeps_both_handles_and_generation() {
        let owner = Arc::new([0u8, 1]);
        let device = owner.as_ptr().cast_mut().cast();
        let texture = owner[1..].as_ptr().cast_mut().cast();
        // SAFETY: the Arc owns both mock addresses, never passed to a driver.
        let input = unsafe { D3d11Input::new(device, texture, 23, owner) }.unwrap();
        let lease = input.clone();
        drop(input);
        assert_eq!((lease.device(), lease.texture()), (device, texture));
        assert_eq!(lease.device_generation(), 23);
    }
}
