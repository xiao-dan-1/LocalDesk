//! Cold-path cleanup. GL operations require a successful binding to the owning
//! window. CUDA can still drain its own work after the GL context is lost.
use super::{check_cu, CudaDriverApi, DecodedCudaFrame, Fence, Flight, GlFns, Ring, Slot};
use anyhow::{anyhow, Result};
use std::{ffi::c_void, ptr};

type Handle = *mut c_void;

pub(super) struct Device<'a> {
    pub window: &'a sdl2::video::Window,
    pub context: &'a sdl2::video::GLContext,
    pub gl: &'a GlFns,
    pub cuda: &'a CudaDriverApi,
}

pub(super) struct Objects {
    pub programs: [u32; 2],
    pub overlays: [u32; 3],
    pub vao: u32,
}

pub(super) trait Cleanup: Sized {
    type Source;
    fn make_current(&self) -> Result<()>;
    fn finish(&self, current: &GlCurrent<Self>);
    fn delete_planes(&self, current: &GlCurrent<Self>, planes: &[u32; 3]);
    fn delete_objects(&self, current: &GlCurrent<Self>, objects: &Objects);
    fn push(&self, ctx: Handle) -> Result<()>;
    fn pop(&self) -> Result<()>;
    fn unmap(&self, handles: &mut [Handle], source: &Self::Source) -> Result<()>;
    fn sync(&self, source: &Self::Source) -> Result<()>;
    fn unregister(&self, handle: Handle) -> Result<()>;
}

impl Cleanup for Device<'_> {
    type Source = DecodedCudaFrame;

    fn make_current(&self) -> Result<()> {
        self.window
            .gl_make_current(self.context)
            .map_err(|e| anyhow!("make owner GL context current: {e}"))
    }

    fn finish(&self, _: &GlCurrent<Self>) {
        unsafe { (self.gl.finish)() };
    }

    fn delete_planes(&self, _: &GlCurrent<Self>, planes: &[u32; 3]) {
        unsafe { (self.gl.delete_textures)(3, planes.as_ptr()) };
    }

    fn delete_objects(&self, _: &GlCurrent<Self>, objects: &Objects) {
        unsafe {
            for program in objects.programs {
                (self.gl.delete_program)(program);
            }
            (self.gl.delete_textures)(objects.overlays.len() as i32, objects.overlays.as_ptr());
            (self.gl.delete_vertex_arrays)(1, &objects.vao);
        }
    }

    fn push(&self, ctx: Handle) -> Result<()> {
        check_cu(
            unsafe { (self.cuda.ctx_push_current)(ctx) },
            "cuCtxPushCurrent(drain)",
        )
    }

    fn pop(&self) -> Result<()> {
        let mut old = ptr::null_mut();
        check_cu(
            unsafe { (self.cuda.ctx_pop_current)(&mut old) },
            "cuCtxPopCurrent(drain)",
        )
    }

    fn unmap(&self, handles: &mut [Handle], source: &Self::Source) -> Result<()> {
        check_cu(
            unsafe {
                (self.cuda.graphics_unmap_resources)(
                    handles.len() as u32,
                    handles.as_mut_ptr(),
                    source.cuda_stream(),
                )
            },
            "cuGraphicsUnmapResources(drain)",
        )
    }

    fn sync(&self, source: &Self::Source) -> Result<()> {
        check_cu(
            unsafe { (self.cuda.stream_synchronize)(source.cuda_stream()) },
            "cuStreamSynchronize(drain)",
        )
    }

    fn unregister(&self, handle: Handle) -> Result<()> {
        check_cu(
            unsafe { (self.cuda.graphics_unregister_resource)(handle) },
            "cuGraphicsUnregisterResource",
        )
    }
}

pub(super) struct GlCurrent<'a, D: Cleanup>(&'a D);

impl<'a, D: Cleanup> GlCurrent<'a, D> {
    pub(super) fn acquire(device: &'a D) -> Result<Self> {
        device.make_current()?;
        Ok(Self(device))
    }

    pub(super) fn finish(&self) {
        self.0.finish(self);
    }

    pub(super) fn drain(&self, ring: &mut Ring<D::Source, Fence>, ctx: &mut Handle) -> Result<()> {
        drain(self.0, Some(self), ring, ctx)
    }

    pub(super) fn delete_planes(&self, ring: &mut Ring<D::Source, Fence>) {
        for slot in &mut ring.slots {
            if slot.registered == 0 {
                self.0.delete_planes(self, &slot.planes);
                slot.planes = [0; 3];
            }
        }
    }
}

fn drain_slot<D: Cleanup>(
    device: &D,
    current: Option<&GlCurrent<D>>,
    slot: &mut Slot<D::Source, Fence>,
) -> Result<()> {
    if let Flight::Mapped(source) = &slot.flight {
        // A failed unmap must leave the complete handle array intact for retry.
        device.unmap(&mut slot.resources[..slot.registered], source)?;
        // This is a teardown retry, not a completed upload. A sync or
        // unregister error below must never leave a drawable partial copy.
        if let Flight::Mapped(source) = std::mem::replace(&mut slot.flight, Flight::Idle) {
            slot.flight = Flight::Interrupted(source);
        }
    }
    match &slot.flight {
        Flight::Idle => {}
        Flight::Drawing { .. } if current.is_some() => {}
        // No valid GL fence covers a partial copy or a failed fence creation.
        Flight::Uploading(source)
        | Flight::ReadyToDraw(source)
        | Flight::Interrupted(source)
        | Flight::Drawing { source, .. } => device.sync(source)?,
        Flight::Mapped(_) => return Err(anyhow!("CUDA resource still mapped")),
    }

    // Compact failed registrations. A retry must never unregister a released handle.
    let mut result = Ok(());
    let mut retained = 0;
    for i in 0..slot.registered {
        let handle = slot.resources[i];
        if let Err(err) = device.unregister(handle) {
            result = result.and(Err(err));
            slot.resources[retained] = handle;
            retained += 1;
        }
    }
    slot.resources[retained..].fill(ptr::null_mut());
    slot.registered = retained;
    result
}

fn drain<D: Cleanup>(
    device: &D,
    current: Option<&GlCurrent<D>>,
    ring: &mut Ring<D::Source, Fence>,
    ctx: &mut Handle,
) -> Result<()> {
    if current.is_none() {
        // Lost-context syncs belong to GL. Disarm even if CUDA push fails.
        for slot in &mut ring.slots {
            if let Flight::Drawing { fence, .. } = &mut slot.flight {
                fence.delete = None;
            }
        }
    }
    if ctx.is_null() {
        return Ok(());
    }
    if let Some(gl) = current {
        gl.finish();
    }
    device.push(*ctx)?;
    let mut result = Ok(());
    for slot in &mut ring.slots {
        result = result.and(drain_slot(device, current, slot));
    }
    result.and(device.pop())?;
    *ctx = ptr::null_mut();
    ring.release_completed();
    Ok(())
}

pub(super) fn teardown<D: Cleanup>(
    device: &D,
    ring: &mut Ring<D::Source, Fence>,
    ctx: &mut Handle,
    objects: &Objects,
) -> Result<()> {
    let current = GlCurrent::acquire(device);
    drain(device, current.as_ref().ok(), ring, ctx)?;
    let gl = current?;
    gl.delete_planes(ring);
    gl.0.delete_objects(&gl, objects);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        ptr::NonNull,
        rc::Rc,
    };

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Fault {
        MakeCurrent,
        Push,
        Unmap,
        Sync,
        Unregister,
        Pop,
    }

    #[derive(Default)]
    struct Mock {
        fault: Cell<Option<Fault>>,
        finishes: Cell<usize>,
        deletes: Cell<usize>,
        pops: Cell<usize>,
        syncs: Cell<usize>,
        unregisters: RefCell<Vec<usize>>,
    }

    impl Mock {
        fn check(&self, operation: Fault) -> Result<()> {
            if self.fault.get() == Some(operation) {
                return Err(anyhow!("injected {operation:?}"));
            }
            Ok(())
        }
    }

    impl Cleanup for Mock {
        type Source = Rc<()>;
        fn make_current(&self) -> Result<()> {
            self.check(Fault::MakeCurrent)
        }
        fn finish(&self, _: &GlCurrent<Self>) {
            self.finishes.set(self.finishes.get() + 1);
        }
        fn delete_planes(&self, _: &GlCurrent<Self>, _: &[u32; 3]) {
            self.deletes.set(self.deletes.get() + 1);
        }
        fn delete_objects(&self, _: &GlCurrent<Self>, objects: &Objects) {
            assert_eq!(objects.overlays, [3, 4, 6]);
            self.deletes.set(self.deletes.get() + 1);
        }
        fn push(&self, _: Handle) -> Result<()> {
            self.check(Fault::Push)
        }
        fn pop(&self) -> Result<()> {
            self.pops.set(self.pops.get() + 1);
            self.check(Fault::Pop)
        }
        fn unmap(&self, handles: &mut [Handle], _: &Self::Source) -> Result<()> {
            assert_eq!(handles.len(), 3);
            self.check(Fault::Unmap)
        }
        fn sync(&self, _: &Self::Source) -> Result<()> {
            self.syncs.set(self.syncs.get() + 1);
            self.check(Fault::Sync)
        }
        fn unregister(&self, handle: Handle) -> Result<()> {
            self.unregisters.borrow_mut().push(handle.addr());
            if handle.addr() == 2 {
                self.check(Fault::Unregister)?;
            }
            Ok(())
        }
    }

    thread_local! {
        static DELETED_SYNCS: Cell<usize> = const { Cell::new(0) };
    }
    unsafe extern "system" fn count_delete(_: Handle) {
        DELETED_SYNCS.set(DELETED_SYNCS.get() + 1);
    }

    struct Fixture {
        ops: Mock,
        ring: Ring<Rc<()>, Fence>,
        source: Rc<()>,
        ctx: Handle,
    }

    impl Fixture {
        fn mapped(fault: Fault) -> Self {
            let ops = Mock::default();
            ops.fault.set(Some(fault));
            let mut ring = Ring::new();
            let source = Rc::new(());
            let slot = &mut ring.slots[0];
            slot.flight = Flight::Mapped(source.clone());
            slot.registered = 3;
            slot.resources = [1, 2, 3].map(ptr::without_provenance_mut);
            Self {
                ops,
                ring,
                source,
                ctx: ptr::without_provenance_mut(17),
            }
        }

        fn teardown(&mut self) -> Result<()> {
            teardown(
                &self.ops,
                &mut self.ring,
                &mut self.ctx,
                &Objects {
                    programs: [1, 2],
                    overlays: [3, 4, 6],
                    vao: 5,
                },
            )
        }

        fn assert_retained(&self, registered: usize) {
            assert_eq!(self.ctx.addr(), 17);
            assert_eq!(Rc::strong_count(&self.source), 2);
            assert_eq!(self.ops.deletes.get(), 0);
            let slot = &self.ring.slots[0];
            assert_eq!(slot.registered, registered);
            assert_eq!(
                slot.resources.iter().filter(|p| !p.is_null()).count(),
                registered
            );
        }

        fn retry(&mut self) {
            self.ops.fault.set(None);
            self.teardown().unwrap();
            assert!(self.ctx.is_null());
            assert_eq!(self.ring.slots[0].registered, 0);
            assert_eq!(Rc::strong_count(&self.source), 1);
            assert_eq!(self.ops.deletes.get(), super::super::SLOT_COUNT + 1);
        }
    }

    #[test]
    fn make_current_failure_skips_all_gl_calls_and_drains_cuda() {
        DELETED_SYNCS.set(0);
        let mut f = Fixture::mapped(Fault::MakeCurrent);
        f.ring.slots[0].flight = Flight::Drawing {
            source: f.source.clone(),
            fence: Fence {
                handle: NonNull::dangling(),
                delete: Some(count_delete),
            },
        };
        assert!(f.teardown().is_err());
        assert_eq!(f.ops.finishes.get(), 0);
        assert_eq!(f.ops.deletes.get(), 0);
        assert_eq!(DELETED_SYNCS.get(), 0);
        assert_eq!(f.ops.syncs.get(), 1);
        assert_eq!(*f.ops.unregisters.borrow(), [1, 2, 3]);
        assert_eq!(Rc::strong_count(&f.source), 1);
        assert!(f.ctx.is_null());
    }

    #[test]
    fn push_failure_keeps_source_and_all_registrations() {
        let mut f = Fixture::mapped(Fault::Push);
        assert!(f.teardown().is_err());
        f.assert_retained(3);
        assert_eq!(f.ops.pops.get(), 0);
        assert!(f.ops.unregisters.borrow().is_empty());
        f.retry();
    }

    #[test]
    fn unmap_failure_preserves_mapping_for_retry() {
        let mut f = Fixture::mapped(Fault::Unmap);
        assert!(f.teardown().is_err());
        f.assert_retained(3);
        assert!(matches!(f.ring.slots[0].flight, Flight::Mapped(_)));
        assert!(f.ops.unregisters.borrow().is_empty());
        assert_eq!(f.ops.pops.get(), 1);
        f.retry();
    }

    #[test]
    fn sync_failure_pins_unfenced_source() {
        let mut f = Fixture::mapped(Fault::Sync);
        assert!(f.teardown().is_err());
        f.assert_retained(3);
        assert!(matches!(f.ring.slots[0].flight, Flight::Interrupted(_)));
        assert!(f.ops.unregisters.borrow().is_empty());
        f.retry();
    }

    #[test]
    fn unregister_failure_retries_only_the_retained_handle() {
        let mut f = Fixture::mapped(Fault::Unregister);
        assert!(f.teardown().is_err());
        f.assert_retained(1);
        assert_eq!(f.ring.slots[0].resources[0].addr(), 2);
        assert_eq!(f.ops.pops.get(), 1);
        f.retry();
        assert_eq!(*f.ops.unregisters.borrow(), [1, 2, 3, 2]);
    }

    #[test]
    fn pop_failure_preserves_source_without_double_unregister() {
        let mut f = Fixture::mapped(Fault::Pop);
        assert!(f.teardown().is_err());
        f.assert_retained(0);
        f.retry();
        assert_eq!(*f.ops.unregisters.borrow(), [1, 2, 3]);
    }
}
