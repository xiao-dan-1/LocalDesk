// Exercise the production owners and frame guards without loading either GPU library.
use super::*;
use std::{cell::RefCell, rc::Rc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    None,
    Initialize,
    Output,
    Allocate,
    Register,
    Map,
    Format,
    Encode,
    Lock,
    Pts,
    Empty,
    NullData,
    Unlock,
    Unmap,
}

#[derive(Clone)]
struct Probe {
    fault: Fault,
    events: Rc<RefCell<Vec<&'static str>>>,
}

impl Probe {
    fn new(fault: Fault) -> Self {
        Self {
            fault,
            events: Rc::default(),
        }
    }

    fn record(&self, event: &'static str) {
        self.events.borrow_mut().push(event);
    }

    fn take(&self) -> Vec<&'static str> {
        self.events.take()
    }

    fn start(&self) -> Result<CudaSession<Self, Self>> {
        OpenedSession(self.clone())
            .initialize(&mut Init::new())?
            .cuda(super::tests::config(), self.clone())
    }
}

impl CudaMemory for Probe {
    fn allocate(&self, bytes: usize) -> Result<u64> {
        self.record("allocate");
        assert_eq!(bytes, 1920 * 1080 * 4);
        ensure!(self.fault != Fault::Allocate, "allocate");
        Ok(4096)
    }

    fn free(&self, address: u64) -> Result<()> {
        assert_eq!(address, 4096);
        self.record("cuMemFree");
        Ok(())
    }
}

static PAYLOAD: [u8; 4] = [1, 2, 3, 4];

// The three handles are opaque tokens. Only the bitstream data is dereferenced.
fn token(n: usize) -> Handle {
    Handle::new(std::ptr::without_provenance_mut(n)).unwrap()
}

// SAFETY: lock only returns a null pointer or a slice of static PAYLOAD.
unsafe impl Operations for Probe {
    fn initialize(&self, _: &mut Init) -> Result<()> {
        self.record("initialize");
        ensure!(self.fault != Fault::Initialize, "initialize");
        Ok(())
    }
    fn create_output(&self) -> Result<Handle> {
        self.record("createOutput");
        ensure!(self.fault != Fault::Output, "createOutput");
        Ok(token(1))
    }
    fn destroy_output(&self, output: Handle) -> Result<()> {
        assert_eq!(output, token(1));
        self.record("destroyOutput");
        Ok(())
    }
    fn register(&self, params: &mut Register) -> Result<Handle> {
        self.record("register");
        assert_eq!(params.format, BGRA);
        match params.resource.addr() {
            4096 => assert_eq!((params.kind, params.pitch), (1, 1920 * 4)),
            8192 => assert_eq!((params.kind, params.pitch), (0, 0)),
            _ => panic!("unexpected registration"),
        }
        ensure!(self.fault != Fault::Register, "register");
        Ok(token(2))
    }
    fn unregister(&self, handle: Handle) -> Result<()> {
        assert_eq!(handle, token(2));
        self.record("unregister");
        Ok(())
    }
    fn map(&self, handle: Handle) -> Result<(Handle, u32)> {
        self.record("map");
        assert_eq!(handle, token(2));
        ensure!(self.fault != Fault::Map, "map");
        Ok((token(3), if self.fault == Fault::Format { 0 } else { BGRA }))
    }
    fn unmap(&self, input: Handle) -> Result<()> {
        assert_eq!(input, token(3));
        self.record("unmap");
        ensure!(self.fault != Fault::Unmap, "unmap");
        Ok(())
    }
    fn encode(&self, p: &mut Picture) -> Result<()> {
        if p.flags == EOS {
            self.record("EOS");
        } else {
            self.record("encode");
            assert_eq!((p.input, p.output), (token(3).as_ptr(), token(1).as_ptr()));
            ensure!(self.fault != Fault::Encode, "encode");
        }
        Ok(())
    }
    fn lock(&self, output: Handle, lock: &mut Lock) -> Result<()> {
        self.record("lock");
        assert_eq!(output, token(1));
        ensure!(self.fault != Fault::Lock, "lock");
        lock.pts = u64::from(self.fault == Fault::Pts);
        if self.fault != Fault::Empty {
            lock.len = PAYLOAD.len() as u32;
        }
        if self.fault != Fault::NullData {
            lock.data = PAYLOAD.as_ptr().cast_mut().cast();
        }
        lock.picture_type = PICTURE_TYPE_IDR;
        Ok(())
    }
    fn unlock(&self, output: Handle) -> Result<()> {
        self.record("unlock");
        assert_eq!(output, token(1));
        ensure!(self.fault != Fault::Unlock, "unlock");
        Ok(())
    }
    fn close(&self) -> Result<()> {
        self.record("destroyEncoder");
        Ok(())
    }
}

const TEARDOWN: [&str; 5] = [
    "EOS",
    "unregister",
    "destroyOutput",
    "destroyEncoder",
    "cuMemFree",
];
const FRAME: [&str; 5] = ["map", "encode", "lock", "unlock", "unmap"];

fn frame_error(fault: Fault, error: &str, events: &[&str]) {
    let probe = Probe::new(fault);
    let mut ready = probe.start().unwrap();
    assert_eq!(
        probe.take(),
        ["initialize", "createOutput", "allocate", "register"]
    );
    let err = ready
        .submit(ready.inputs.handle, &mut Picture::new())
        .unwrap_err();
    assert_eq!(err.to_string(), error);
    // Check before session destruction: a deferred unlock/unmap would fail here.
    assert_eq!(probe.take(), events);
    drop(ready);
    assert_eq!(probe.take(), TEARDOWN);
}

#[test]
fn failed_map_does_not_unmap() {
    frame_error(Fault::Map, "map", &["map"]);
}

#[test]
fn wrong_format_unmaps() {
    frame_error(
        Fault::Format,
        "unexpected mapped NVENC format",
        &["map", "unmap"],
    );
}

#[test]
fn failed_encode_unmaps() {
    frame_error(Fault::Encode, "encode", &["map", "encode", "unmap"]);
}

#[test]
fn failed_lock_only_unmaps() {
    frame_error(Fault::Lock, "lock", &["map", "encode", "lock", "unmap"]);
}

#[test]
fn wrong_pts_unlocks_before_unmap() {
    frame_error(Fault::Pts, "unexpected NVENC bitstream", &FRAME);
}

#[test]
fn empty_bitstream_unlocks_before_unmap() {
    frame_error(Fault::Empty, "unexpected NVENC bitstream", &FRAME);
}

#[test]
fn null_bitstream_unlocks_before_unmap() {
    frame_error(Fault::NullData, "unexpected NVENC bitstream", &FRAME);
}

#[test]
fn failed_unlock_still_unmaps_once() {
    frame_error(Fault::Unlock, "unlock", &FRAME);
}

#[test]
fn failed_unmap_is_not_retried() {
    frame_error(Fault::Unmap, "unmap", &FRAME);
}

#[test]
fn failed_init_closes_without_eos() {
    let probe = Probe::new(Fault::Initialize);
    assert!(probe.start().is_err());
    assert_eq!(probe.take(), ["initialize", "destroyEncoder"]);
}

#[test]
fn failed_output_sends_eos_before_close() {
    let probe = Probe::new(Fault::Output);
    assert!(probe.start().is_err());
    assert_eq!(
        probe.take(),
        ["initialize", "createOutput", "EOS", "destroyEncoder"]
    );
}

#[test]
fn failed_allocation_releases_output() {
    let probe = Probe::new(Fault::Allocate);
    assert!(probe.start().is_err());
    assert_eq!(
        probe.take(),
        [
            "initialize",
            "createOutput",
            "allocate",
            "EOS",
            "destroyOutput",
            "destroyEncoder",
        ]
    );
}

#[test]
fn failed_registration_closes_before_free() {
    let probe = Probe::new(Fault::Register);
    assert!(probe.start().is_err());
    assert_eq!(
        probe.take(),
        [
            "initialize",
            "createOutput",
            "allocate",
            "register",
            "EOS",
            "destroyOutput",
            "destroyEncoder",
            "cuMemFree",
        ]
    );
}

#[test]
fn complete_session_releases_each_resource_once() {
    let probe = Probe::new(Fault::None);
    let mut ready = probe.start().unwrap();
    assert_eq!(
        probe.take(),
        ["initialize", "createOutput", "allocate", "register"]
    );
    for _ in 0..2 {
        let (bytes, idr) = ready
            .submit(ready.inputs.handle, &mut Picture::new())
            .unwrap();
        assert_eq!(&bytes[..], PAYLOAD);
        assert!(idr);
        assert_eq!(probe.take(), FRAME);
    }
    drop(ready);
    assert_eq!(probe.take(), TEARDOWN);
    assert_eq!(Rc::strong_count(&probe.events), 1);
}

#[test]
fn direct_texture_eviction_unregisters_once_without_cuda() {
    let probe = Probe::new(Fault::None);
    let mut ready = OpenedSession(probe.clone())
        .initialize(&mut Init::new())
        .unwrap()
        .prepare(|| Ok(()), |_, _| Ok(Vec::new()))
        .unwrap();
    assert_eq!(probe.take(), ["initialize", "createOutput"]);
    for _ in 0..2 {
        let texture = InputResource::Direct(token(8192).as_ptr());
        ready.inputs.push(
            ready
                .encoder
                .register(super::tests::config(), texture)
                .unwrap(),
        );
    }
    ready.inputs[0].unregister().unwrap();
    ready.inputs.remove(0);
    assert_eq!(probe.take(), ["register", "register", "unregister"]);
    drop(ready);
    assert_eq!(
        probe.take(),
        ["EOS", "unregister", "destroyOutput", "destroyEncoder"]
    );
}
