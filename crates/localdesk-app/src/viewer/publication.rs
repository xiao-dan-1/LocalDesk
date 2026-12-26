use super::{
    push_recycled_frame_buf, LatestFrameSlot, ViewerFrame, ViewerTelemetryCounters, ViewerUiShared,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

#[derive(Default)]
pub(super) struct FrameSlot {
    pub(super) generation: u64,
    pub(super) frame: Option<ViewerFrame>,
}

impl FrameSlot {
    fn advance(&mut self) -> u64 {
        // Reusing a generation would let a stale publisher write into a new session.
        assert!(self.generation < u64::MAX, "session generation overflow");
        self.generation += 1;
        self.generation
    }
}

pub(super) struct SessionFramePublisher {
    generation: u64,
    latest: LatestFrameSlot,
    pool: Arc<Mutex<Vec<Vec<u8>>>>,
    prefer_cuda: Arc<AtomicBool>,
    decoder: Arc<Mutex<String>>,
    counters: Arc<ViewerTelemetryCounters>,
}

impl SessionFramePublisher {
    pub(super) fn start(
        shared: &ViewerUiShared,
        decoder: Arc<Mutex<String>>,
        counters: Arc<ViewerTelemetryCounters>,
    ) -> Self {
        let (generation, retired) = {
            let mut slot = shared.latest.slot.lock().unwrap_or_else(|e| e.into_inner());
            (slot.advance(), slot.frame.take())
        };
        let publisher = Self {
            generation,
            latest: shared.latest.clone(),
            pool: shared.recycle_pool.clone(),
            prefer_cuda: shared.prefer_cuda_zero_copy.clone(),
            decoder,
            counters,
        };
        publisher.recycle(retired);
        publisher
    }

    pub(super) fn is_current(&self) -> bool {
        self.latest.is_current(self.generation)
    }

    pub(super) fn invalidate(&self) {
        let retired = {
            let mut slot = self.latest.slot.lock().unwrap_or_else(|e| e.into_inner());
            if slot.generation != self.generation {
                return;
            }
            slot.advance();
            slot.frame.take()
        };
        self.recycle(retired);
    }

    fn recycle(&self, frame: Option<ViewerFrame>) {
        if let Some((frame, _, _, mut sample)) = frame {
            if let Some(p) = &mut sample {
                p.overwritten();
            }
            if let Some(buf) = frame.into_recyclable_buffer() {
                push_recycled_frame_buf(&self.pool, buf);
            }
        }
    }

    // Validation and publication share the slot lock. Never hold it across
    // decoding, driver teardown, profile I/O, or a wait for another worker.
    pub(super) fn publish(
        &self,
        item: ViewerFrame,
        decoder_change: Option<&str>,
        disable_cuda: bool,
    ) -> bool {
        let mut slot = self.latest.slot.lock().unwrap_or_else(|e| e.into_inner());
        if slot.generation != self.generation {
            drop(slot);
            self.recycle(Some(item));
            return false;
        }
        if disable_cuda {
            self.prefer_cuda.store(false, Ordering::Release);
        }
        if let Some(name) = decoder_change {
            let mut decoder = self.decoder.lock().unwrap_or_else(|e| e.into_inner());
            name.clone_into(&mut decoder);
        }
        let old = slot.frame.replace(item);
        if old.is_some() {
            self.counters
                .present_overwritten
                .fetch_add(1, Ordering::Relaxed);
        }
        self.latest.cvar.notify_one();
        drop(slot);
        self.latest.notify_sdl_only();
        self.recycle(old);
        true
    }

    pub(super) fn record_error(&self) -> bool {
        let slot = self.latest.slot.lock().unwrap_or_else(|e| e.into_inner());
        if slot.generation != self.generation {
            return false;
        }
        self.counters.decode_errors.fetch_add(1, Ordering::Relaxed);
        true
    }

    pub(super) fn finish(&self, close_ui: Option<&ViewerUiShared>) {
        if let Some(ui) = close_ui {
            ui.mark_closed_if_current(Some(self.generation));
            return;
        }
        let slot = self.latest.slot.lock().unwrap_or_else(|e| e.into_inner());
        if slot.generation != self.generation {
            return;
        }
        self.latest.cvar.notify_all();
        drop(slot);
        self.latest.notify_sdl_only();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_core::{ScreenCapturer, SyntheticCapturer};
    use localdesk_media::DecodedFrame;
    use tokio::sync::oneshot;

    #[test]
    #[should_panic(expected = "session generation overflow")]
    fn exhausted_generation_cannot_be_reused() {
        let mut slot = FrameSlot {
            generation: u64::MAX - 1,
            frame: None,
        };
        assert_eq!(slot.advance(), u64::MAX);
        slot.advance();
    }

    fn frame(seq: u64) -> ViewerFrame {
        let mut raw = SyntheticCapturer::new(16, 16)
            .next_frame()
            .unwrap()
            .unwrap();
        raw.seq = seq;
        (DecodedFrame::Cpu(raw), Default::default(), 0, None)
    }

    #[tokio::test]
    async fn late_blocking_decode_cannot_publish_into_new_session() {
        let ui = Arc::new(ViewerUiShared::new(String::new(), String::new()));
        let decoder = Arc::new(Mutex::new("initial".to_string()));
        let counters = Arc::new(ViewerTelemetryCounters::default());
        let old = Arc::new(SessionFramePublisher::start(
            &ui,
            decoder.clone(),
            counters.clone(),
        ));
        let (started, ready) = oneshot::channel();
        let (resume, blocked) = oneshot::channel();
        let late = old.clone();
        let closed = ui.clone();
        let task = tokio::task::spawn_blocking(move || {
            let item = frame(11);
            started.send(()).unwrap();
            blocked.blocking_recv().unwrap();
            assert!(!late.publish(item, Some("old-sw"), true));
            assert!(!late.record_error());
            late.finish(Some(&closed));
        });
        ready.await.unwrap();
        old.invalidate();
        task.abort();
        let current = SessionFramePublisher::start(&ui, decoder.clone(), counters.clone());
        ui.prefer_cuda_zero_copy.store(true, Ordering::Release);
        assert!(current.publish(frame(22), Some("new-cuda"), false));
        resume.send(()).unwrap();
        task.await.unwrap();
        old.invalidate();
        assert_eq!(ui.latest.take_frame().unwrap().unwrap().0.seq(), 22);
        assert!(ui.prefer_cuda_zero_copy.load(Ordering::Acquire));
        assert!(!ui.is_closed());
        assert_eq!(*decoder.lock().unwrap(), "new-cuda");
        assert_eq!(counters.decode_errors.load(Ordering::Relaxed), 0);
        assert_eq!(counters.present_overwritten.load(Ordering::Relaxed), 0);
        assert_eq!(ui.recycle_pool.lock().unwrap().len(), 1);
    }

    #[test]
    fn retired_ui_frame_cannot_reenter_an_empty_new_slot() {
        let ui = ViewerUiShared::new(String::new(), String::new());
        let old = SessionFramePublisher::start(&ui, Arc::default(), Arc::default());
        assert!(old.publish(frame(1), Some("old"), false));
        let (generation, pending) = ui.latest.take_for_ui().unwrap();
        old.invalidate();
        let _new = SessionFramePublisher::start(&ui, Arc::default(), Arc::default());
        assert!(!ui
            .latest
            .defer_if_latest(generation, pending.unwrap())
            .unwrap());
        assert!(!ui.latest.has_frame());
    }
}
