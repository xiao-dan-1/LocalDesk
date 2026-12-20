use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{ensure, Context, Result};

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

pub(super) trait Device {
    type Context;

    fn multithread(&self) -> Result<impl Multithread>;
    fn immediate_context(&self) -> Result<Self::Context>;
}

pub(super) trait Multithread {
    fn enable(&self);
    fn is_protected(&self) -> bool;
}

#[cfg(windows)]
mod d3d11 {
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    };

    use super::*;

    impl Device for ID3D11Device {
        type Context = ID3D11DeviceContext;

        fn multithread(&self) -> Result<impl Multithread> {
            self.cast::<ID3D11Multithread>()
                .context("query ID3D11Multithread")
        }

        fn immediate_context(&self) -> Result<Self::Context> {
            unsafe { self.GetImmediateContext() }.context("get D3D11 immediate context")
        }
    }

    impl Multithread for ID3D11Multithread {
        fn enable(&self) {
            // Set returns the previous protection state, not a success flag.
            unsafe {
                let _ = self.SetMultithreadProtected(true);
            }
        }

        fn is_protected(&self) -> bool {
            unsafe { self.GetMultithreadProtected().as_bool() }
        }
    }
}

pub(super) struct MultithreadD3D11Device<D: Device> {
    device: D,
    context: D::Context,
    generation: u64,
}

impl<D: Device> MultithreadD3D11Device<D> {
    pub(super) fn new(device: D) -> Result<Self> {
        {
            let mt = device.multithread()?;
            mt.enable();
            ensure!(
                mt.is_protected(),
                "GetMultithreadProtected returned false after enabling D3D11 protection"
            );
        }
        let context = device.immediate_context()?;
        let generation = NEXT_GENERATION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .ok()
            .context("D3D11 device generations exhausted")?;
        Ok(Self {
            device,
            context,
            generation,
        })
    }

    pub(super) fn as_device(&self) -> &D {
        &self.device
    }

    pub(super) fn context(&self) -> &D::Context {
        &self.context
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }
}

pub(super) struct AcquiredFrameGuard<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> AcquiredFrameGuard<F> {
    pub(super) fn new(release: F) -> Self {
        Self(Some(release))
    }

    pub(super) fn release(&mut self) {
        if let Some(release) = self.0.take() {
            release();
        }
    }
}

impl<F: FnOnce()> Drop for AcquiredFrameGuard<F> {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct MockDevice<'a> {
        readback: Option<bool>,
        enabled: &'a Cell<bool>,
    }

    impl Device for MockDevice<'_> {
        type Context = u32;

        fn multithread(&self) -> Result<impl Multithread> {
            self.readback.context("cast failed")?;
            Ok(self)
        }

        fn immediate_context(&self) -> Result<u32> {
            assert_eq!(self.readback, Some(true));
            Ok(42)
        }
    }

    impl Multithread for &MockDevice<'_> {
        fn enable(&self) {
            assert!(!self.enabled.replace(true));
        }

        fn is_protected(&self) -> bool {
            assert!(self.enabled.get());
            self.readback.unwrap()
        }
    }

    #[test]
    fn verified_device_has_context_and_monotonic_generation() {
        let first = Cell::new(false);
        let second = Cell::new(false);
        let a = MultithreadD3D11Device::new(MockDevice {
            readback: Some(true),
            enabled: &first,
        })
        .unwrap();
        let b = MultithreadD3D11Device::new(MockDevice {
            readback: Some(true),
            enabled: &second,
        })
        .unwrap();
        assert!(a.as_device().enabled.get() && b.as_device().enabled.get());
        assert_eq!(*a.context(), 42);
        assert!(a.generation() < b.generation());
    }

    #[test]
    fn failed_multithread_cast_rejects_device() {
        let enabled = Cell::new(false);
        let device = MultithreadD3D11Device::new(MockDevice {
            readback: None,
            enabled: &enabled,
        });
        assert!(device.is_err());
        assert!(!enabled.get());
    }

    #[test]
    fn false_readback_after_enable_rejects_device() {
        let enabled = Cell::new(false);
        let device = MultithreadD3D11Device::new(MockDevice {
            readback: Some(false),
            enabled: &enabled,
        });
        assert!(enabled.get());
        assert!(device.is_err());
    }

    #[test]
    fn frame_drop_releases_once() {
        let count = Cell::new(0);
        let frame = AcquiredFrameGuard::new(|| count.set(count.get() + 1));
        assert_eq!(count.get(), 0);
        drop(frame);
        assert_eq!(count.get(), 1);
    }

    #[test]
    fn frame_error_releases_on_early_return() {
        fn capture(count: &Cell<u32>) -> Result<()> {
            let _frame = AcquiredFrameGuard::new(|| count.set(count.get() + 1));
            anyhow::bail!("texture cast failed")
        }
        let count = Cell::new(0);
        assert!(capture(&count).is_err());
        assert_eq!(count.get(), 1);
    }

    #[test]
    fn release_before_recreate_is_idempotent() {
        let count = Cell::new(0);
        let mut frame = AcquiredFrameGuard::new(|| count.set(count.get() + 1));
        frame.release();
        assert_eq!(count.get(), 1);
        frame.release();
        drop(frame);
        assert_eq!(count.get(), 1);
    }
}
