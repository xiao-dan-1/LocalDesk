use std::cell::Cell;
use std::rc::Rc;

use pipewire::spa::{pod::Pod, utils::Direction};
use pipewire::stream::{StreamFlags, StreamListener, StreamRc};

use super::StreamState;

pub(super) type ActiveStream = OwnedStream<StreamListener<StreamState>, StreamRc>;

pub(super) struct OwnedStream<L, S> {
    stream: Option<S>,
    listener: Option<L>,
    switched_out: Rc<Cell<bool>>,
}

impl<L, S> OwnedStream<L, S> {
    pub(super) fn new(listener: L, stream: S, switched_out: Rc<Cell<bool>>) -> Self {
        Self {
            stream: Some(stream),
            listener: Some(listener),
            switched_out,
        }
    }
}

impl ActiveStream {
    fn stream(&self) -> &StreamRc {
        self.stream.as_ref().expect("live PipeWire stream")
    }

    pub(super) fn connect(
        &self,
        node_id: u32,
        params: &mut [&Pod],
    ) -> Result<(), pipewire::Error> {
        self.stream().connect(
            Direction::Input,
            Some(node_id),
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
            params,
        )
    }

    pub(super) fn set_active(&self, active: bool) -> Result<(), pipewire::Error> {
        self.stream().set_active(active)
    }
}

impl<L, S> Drop for OwnedStream<L, S> {
    fn drop(&mut self) {
        self.switched_out.set(true);
        drop(self.listener.take());
        drop(self.stream.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Trace {
        switched_out: Rc<Cell<bool>>,
        drops: RefCell<Vec<(&'static str, bool)>>,
    }

    struct Probe<'a>(&'static str, &'a Trace);

    impl Drop for Probe<'_> {
        fn drop(&mut self) {
            let Probe(name, trace) = self;
            trace.drops.borrow_mut().push((*name, trace.switched_out.get()));
        }
    }

    impl Trace {
        fn owner(&self) -> OwnedStream<Probe<'_>, Probe<'_>> {
            OwnedStream::new(
                Probe("listener", self),
                Probe("stream", self),
                Rc::clone(&self.switched_out),
            )
        }

        fn assert_released(&self) {
            assert_eq!(*self.drops.borrow(), [("listener", true), ("stream", true)]);
        }
    }

    #[test]
    fn normal_drop_marks_switched_out_before_listener_and_stream() {
        let trace = Trace::default();
        let owner = trace.owner();
        assert!(!trace.switched_out.get());
        drop(owner);
        trace.assert_released();
    }

    #[test]
    fn switch_releases_only_the_previous_stream() {
        let previous = Trace::default();
        let next = Trace::default();
        let active = RefCell::new(Some(previous.owner()));
        drop(active.take());
        previous.assert_released();
        *active.borrow_mut() = Some(next.owner());
        assert!(!next.switched_out.get());
        assert!(next.drops.borrow().is_empty());
        drop(active);
        next.assert_released();
    }

    #[test]
    fn setup_error_after_registration_releases_in_order() {
        fn connect(trace: &Trace) -> Result<(), &'static str> {
            let _owner = trace.owner();
            Err("connect failed")
        }

        let trace = Trace::default();
        assert_eq!(connect(&trace), Err("connect failed"));
        trace.assert_released();
    }
}
