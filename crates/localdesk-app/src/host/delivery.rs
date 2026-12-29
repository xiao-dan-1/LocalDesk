use super::video_link::{HostVideoLink, KeyframeCause, QueuedVideo};
use super::build_monitor_list_msg;
use anyhow::Result;
use localdesk_core::{CapturedFrame, ScreenCapturer};
use localdesk_proto::ControlMsg;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tokio::sync::mpsc;

#[derive(Default)]
pub(super) enum FrameDeliveryCache {
    #[default]
    Empty,
    Cached(Arc<CapturedFrame>),
    Pending {
        frame: Arc<CapturedFrame>,
        sid: u64,
    },
}

impl FrameDeliveryCache {
    fn take_frame(&mut self) -> Option<Arc<CapturedFrame>> {
        match std::mem::take(self) {
            Self::Empty => None,
            Self::Cached(frame) | Self::Pending { frame, .. } => Some(frame),
        }
    }

    pub(super) fn quarantine(&mut self) -> Option<CapturedFrame> {
        self.take_frame().and_then(Arc::into_inner)
    }

    pub(super) fn replace(&mut self, frame: CapturedFrame) -> Option<CapturedFrame> {
        // A synchronous encoder normally leaves the cache as sole owner.
        // FFmpeg can still hold a reference to the old input after submission.
        if let Some(mut shared) = self.take_frame() {
            if let Some(slot) = Arc::get_mut(&mut shared) {
                let old = std::mem::replace(slot, frame);
                *self = Self::Cached(shared);
                return Some(old);
            }
        }
        *self = Self::Cached(Arc::new(frame));
        None
    }

    pub(super) fn frame(&self) -> Option<&Arc<CapturedFrame>> {
        match self {
            Self::Empty => None,
            Self::Cached(frame) | Self::Pending { frame, .. } => Some(frame),
        }
    }

    pub(super) fn defer(&mut self, sid: u64) {
        if let Some(frame) = self.take_frame() {
            *self = Self::Pending { frame, sid };
        }
    }

    pub(super) fn encoded(&mut self, sid: u64, success: bool) {
        if !success {
            self.defer(sid);
        } else {
            self.clear_pending();
        }
    }

    fn clear_pending(&mut self) {
        if matches!(self, Self::Pending { .. }) {
            if let Some(frame) = self.take_frame() {
                *self = Self::Cached(frame);
            }
        }
    }

    pub(super) fn idle_retry(
        &mut self,
        sid: u64,
        key: bool,
        capacity: usize,
        active: bool,
    ) -> bool {
        if matches!(self, Self::Pending { sid: owner, .. } if *owner != sid) {
            // The new viewer can request a cached IDR but never inherits a delta retry.
            self.clear_pending();
        }
        active
            && (key || (capacity > 0 && matches!(self, Self::Pending { .. })))
            && self.frame().is_some()
    }
}

pub(super) struct ActiveSessionSnapshot {
    pub require_inline_headers: bool,
    pub negotiated_video: localdesk_proto::NegotiatedVideo,
    pub close_on_error: Box<dyn Fn() + Send + Sync>,
    pub sid: u64,
    pub video: mpsc::Sender<QueuedVideo>,
    pub control: mpsc::UnboundedSender<ControlMsg>,
    pub link: Arc<HostVideoLink>,
    pub paused: AtomicBool,
    pub initial_cursor: AtomicBool,
    pub resolution_request: Mutex<Option<(u32, u32)>>,
    pub v4_resolution_enabled: bool,
    pub monitor_switch: Mutex<Option<usize>>,
    initial_monitors: AtomicBool,
    peer: Option<(String, localdesk_transport::SessionHandle)>,
}

impl ActiveSessionSnapshot {
    pub(super) fn with_peer(mut self, name: String, conn: localdesk_transport::SessionHandle) -> Self {
        self.peer = Some((name, conn));
        self
    }

    pub(super) fn peer_snapshot(&self) -> Option<localdesk_control::protocol::ActiveViewerSnapshot> {
        let (name, conn) = self.peer.as_ref()?;
        Some(localdesk_control::protocol::ActiveViewerSnapshot {
            client_name: name.chars().filter(|c| !c.is_control()).take(128).collect(),
            peer_addr: conn.remote_address(),
            negotiated_video: self.negotiated_video,
            video_disabled: self.negotiated_video == localdesk_proto::NegotiatedVideo::Disabled,
            rtt_us: conn.stats().rtt_us,
        })
    }

    pub(super) fn new(
        negotiation: (localdesk_proto::NegotiatedVideo, bool),
        close_on_error: impl Fn() + Send + Sync + 'static,
        v4_resolution_enabled: bool,
        sid: u64,
        video: mpsc::Sender<QueuedVideo>,
        control: mpsc::UnboundedSender<ControlMsg>,
        link: Arc<HostVideoLink>,
    ) -> Self {
        Self {
            negotiated_video: negotiation.0, require_inline_headers: negotiation.1,
            close_on_error: Box::new(close_on_error),
            sid,
            video,
            control,
            link,
            paused: AtomicBool::new(false),
            initial_cursor: AtomicBool::new(true),
            resolution_request: Mutex::default(),
            v4_resolution_enabled,
            monitor_switch: Mutex::default(),
            initial_monitors: AtomicBool::new(true),
            peer: None,
        }
    }
}

#[derive(Default)]
pub(super) struct ActiveSessions(Mutex<Option<Arc<ActiveSessionSnapshot>>>);

impl ActiveSessions {
    fn slot(&self) -> std::sync::MutexGuard<'_, Option<Arc<ActiveSessionSnapshot>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn install(&self, session: Arc<ActiveSessionSnapshot>) {
        *self.slot() = Some(session);
    }

    pub(super) fn retire(&self, sid: u64) {
        self.slot().take_if(|s| s.sid == sid);
    }

    pub(super) fn request_keyframe(&self) {
        if let Some(s) = self.slot().as_ref() {
            s.link.request_keyframe(KeyframeCause::InternalReset);
        }
    }

    pub(super) fn monitor_changed(&self) {
        if let Some(s) = self.slot().as_ref() {
            s.initial_cursor.store(true, Ordering::Release);
            s.link.request_keyframe(KeyframeCause::InternalReset);
        }
    }

    pub(super) fn notify_monitors(&self, capturer: &dyn ScreenCapturer, requested: bool) {
        let control = self.slot().as_ref().and_then(|s| {
            (s.initial_monitors.swap(false, Ordering::AcqRel) || requested)
                .then(|| s.control.clone())
        });
        if let Some(tx) = control {
            let _ = tx.send(build_monitor_list_msg(capturer));
        }
    }

    pub(super) fn activity(&self) -> Option<bool> {
        self.slot()
            .as_ref()
            .map(|s| s.negotiated_video != localdesk_proto::NegotiatedVideo::Disabled && !s.paused.load(Ordering::Acquire))
    }

    pub(super) fn current(&self) -> Option<Arc<ActiveSessionSnapshot>> {
        self.slot().clone()
    }

    pub(super) fn take_monitor_switch(&self) -> Option<usize> {
        let slot = self.slot();
        let request = slot
            .as_ref()?
            .monitor_switch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        request
    }

    pub(super) fn keyframe_requested(&self) -> bool {
        self.slot().as_ref().is_some_and(|s| {
            s.link.frame_request().needs_keyframe()
        })
    }

    // This is the sole source of a dispatch snapshot. A takeover may happen
    // while capture blocks, so no channel or keyframe flag escapes beforehand.
    pub(super) fn capture(
        &self,
        capturer: &mut dyn ScreenCapturer,
    ) -> (
        Result<Option<CapturedFrame>>,
        Option<Arc<ActiveSessionSnapshot>>,
    ) {
        let result = capturer.next_captured_frame();
        let session = self.slot().clone();
        (result, session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_core::{RawFrame, SyntheticCapturer};

    fn frame(seq: u64) -> CapturedFrame {
        let mut frame = SyntheticCapturer::new(16, 16)
            .next_frame()
            .unwrap()
            .unwrap();
        frame.seq = seq;
        CapturedFrame::Cpu(frame)
    }

    #[test]
    fn replaces_unique_frames_in_place_and_preserves_encoder_leases() {
        let mut cache = FrameDeliveryCache::default();
        cache.replace(frame(0));
        let slot = Arc::as_ptr(cache.frame().unwrap());
        for seq in 1..=600 {
            cache.defer(7);
            assert_eq!(cache.replace(frame(seq)).unwrap().seq(), seq - 1);
            assert_eq!(Arc::as_ptr(cache.frame().unwrap()), slot);
            assert!(!cache.idle_retry(7, false, 1, true));
        }
        let leased = cache.frame().unwrap().clone();
        assert!(cache.replace(frame(601)).is_none());
        assert_eq!(leased.seq(), 600);
        assert!(!Arc::ptr_eq(cache.frame().unwrap(), &leased));
        assert_eq!(cache.quarantine().unwrap().seq(), 601);
    }

    #[test]
    fn idle_delivery_retries_only_the_latest_pending_frame_until_success() {
        let mut cache = FrameDeliveryCache::default();
        assert!(!cache.idle_retry(1, true, 1, true));
        assert!(cache.replace(frame(7)).is_none());
        assert!(!cache.idle_retry(1, false, 1, true));
        cache.defer(1);
        assert!(!cache.idle_retry(1, false, 0, true));
        assert!(!cache.idle_retry(1, false, 1, false));
        assert!(cache.idle_retry(1, true, 0, true));
        assert_eq!(cache.replace(frame(8)).unwrap().seq(), 7);
        assert!(!cache.idle_retry(1, false, 1, true));
        cache.encoded(1, false);
        assert!(cache.idle_retry(1, false, 1, true));
        cache.encoded(1, false);
        assert!(cache.idle_retry(1, false, 1, true));
        assert_eq!(cache.frame().unwrap().seq(), 8);
        cache.encoded(1, true);
        assert!(!cache.idle_retry(1, false, 1, true));
        assert!(cache.idle_retry(1, true, 0, true));
    }

    #[test]
    fn quarantine_and_takeover_clear_pending_without_replaying_old_deltas() {
        let mut cache = FrameDeliveryCache::default();
        cache.replace(frame(4));
        cache.defer(1);
        assert!(!cache.idle_retry(2, false, 2, true));
        assert!(!cache.idle_retry(1, false, 2, true));
        assert!(cache.idle_retry(2, true, 0, true));
        cache.defer(2);
        assert_eq!(cache.quarantine().unwrap().seq(), 4);
        assert!(matches!(cache, FrameDeliveryCache::Empty));
        assert!(!cache.idle_retry(2, true, 2, true));
        assert!(cache.quarantine().is_none());
        cache.replace(frame(5));
        assert!(!cache.idle_retry(2, false, 2, true));
    }

    #[test]
    fn takeover_during_capture_returns_one_coherent_dispatch_snapshot() {
        struct Handoff {
            sessions: Arc<ActiveSessions>,
            next: Arc<ActiveSessionSnapshot>,
        }
        impl ScreenCapturer for Handoff {
            fn resolution(&self) -> (u32, u32) {
                (16, 16)
            }
            fn next_frame(&mut self) -> Result<Option<RawFrame>> {
                self.sessions.install(self.next.clone());
                self.sessions.retire(1);
                Ok(None)
            }
        }

        let sessions = Arc::new(ActiveSessions::default());
        let make = |sid| {
            let (video, _rx) = mpsc::channel(2);
            let (control, _ctrl_rx) = mpsc::unbounded_channel();
            Arc::new(ActiveSessionSnapshot::new(
                (localdesk_proto::NegotiatedVideo::Disabled, false), || {}, false,
                sid,
                video,
                control,
                Arc::default(),
            ))
        };
        let first = make(1);
        sessions.install(first.clone());
        let next = make(2);
        let mut cap = Handoff {
            sessions: sessions.clone(),
            next: next.clone(),
        };
        let (result, session) = sessions.capture(&mut cap);
        assert!(result.unwrap().is_none());
        let current = session.unwrap();
        assert!(Arc::ptr_eq(&current, &next));
        assert!(current.video.same_channel(&next.video));
        assert!(current.control.same_channel(&next.control));
        assert!(Arc::ptr_eq(&current.link, &next.link));
        first.link.frame_request().complete(localdesk_core::EncodedPacket {
            header: localdesk_proto::VideoFrameHeader {
                seq: 0,
                width: 16,
                height: 16,
                codec: localdesk_proto::VideoCodec::H264,
                chroma: localdesk_proto::ChromaFormat::Yuv420,
                is_keyframe: true,
                timestamps: Default::default(),
                payload_len: 1,
            },
            payload: vec![0].into(),
        }).unwrap();
        assert!(!first.link.frame_request().needs_keyframe());
        assert!(current.link.frame_request().needs_keyframe());
        sessions.retire(2);
        assert_eq!(sessions.activity(), None);
    }
}
