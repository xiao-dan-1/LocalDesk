use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use localdesk_core::EncodedPacket;

// Let the normal three-frame window drain before looking ahead for an IDR.
const NORMAL_WINDOW: usize = 3;
const LOOKAHEAD_GRACE: Duration = Duration::from_millis(1);
pub(super) const MAX_CONCURRENT_VIDEO_RECV: usize = 4;
const MAX_REORDER_QUEUE: usize = 8;
const MAX_BUFFERED_VIDEO_FRAMES: usize = NORMAL_WINDOW + MAX_REORDER_QUEUE;
pub(super) const VIDEO_STALL_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug)]
pub(crate) struct ReorderOutput {
    pub(crate) ready: Vec<EncodedPacket>,
    pub(crate) dropped: u64,
    pub(crate) supersede_below_stream_id: Option<u64>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct StallAction {
    pub(super) cancel_oldest: bool,
    pub(super) request_keyframe: bool,
}

/// Short-window sequence reorder buffer for concurrent QUIC unidirectional frame streams.
///
/// Recovers brief out-of-order P-frame completions without requesting an IDR, triggers
/// a PLI on timeout or reference eviction, and lets a newer IDR supersede older streams.
#[derive(Debug)]
pub(crate) struct VideoReorderBuffer {
    next_expected: Option<u64>,
    pending: BTreeMap<u64, EncodedPacket>,
    evicted_in_gap: u64,
    stall_timeout: Duration,
    lookahead_at: Option<Instant>,
    gap_deadline: Option<Instant>,
    full_deadline: Option<Instant>,
    pli_sent_for_stall: bool,
}

impl VideoReorderBuffer {
    pub(crate) fn new(stall_timeout: Duration) -> Self {
        Self {
            next_expected: None,
            pending: BTreeMap::new(),
            evicted_in_gap: 0,
            stall_timeout,
            lookahead_at: None,
            gap_deadline: None,
            full_deadline: None,
            pli_sent_for_stall: false,
        }
    }

    /// Decide admission and its next wakeup using the same clock sample.
    pub(super) fn receive_plan(&mut self, reading: usize, now: Instant) -> (bool, Option<Instant>) {
        let total = reading + self.pending.len();
        if reading >= MAX_CONCURRENT_VIDEO_RECV || total >= MAX_BUFFERED_VIDEO_FRAMES {
            // A full set of unfinished reads has no completed packet to start a gap timer.
            self.full_deadline.get_or_insert(now + self.stall_timeout);
            return (false, self.stall_deadline());
        }
        self.full_deadline = None;
        if total < NORMAL_WINDOW || self.pli_sent_for_stall {
            self.lookahead_at = None;
            return (true, self.gap_deadline);
        }
        // One grace period per gap, not per accepted stream. No wait on the normal path.
        let at = *self.lookahead_at.get_or_insert(now + LOOKAHEAD_GRACE);
        if now < at {
            (false, Some(self.gap_deadline.map_or(at, |t| t.min(at))))
        } else {
            (true, self.gap_deadline)
        }
    }

    fn stall_deadline(&self) -> Option<Instant> {
        match (self.gap_deadline, self.full_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (gap, full) => gap.or(full),
        }
    }

    pub(super) fn poll_stall(&mut self, now: Instant) -> StallAction {
        if self.stall_deadline().is_none_or(|t| now < t) {
            return StallAction::default();
        }
        let cancel_oldest = self.full_deadline.is_some_and(|t| now >= t);
        if cancel_oldest {
            self.full_deadline = None;
        }
        let request_keyframe = !self.pli_sent_for_stall;
        self.pli_sent_for_stall = true;
        self.gap_deadline = None;
        StallAction {
            cancel_oldest,
            request_keyframe,
        }
    }

    fn drain_contiguous_from(&mut self, mut start_idx: u64, out: &mut Vec<EncodedPacket>) -> u64 {
        while let Some(pkt) = self.pending.remove(&start_idx) {
            out.push(pkt);
            start_idx = start_idx.saturating_add(1);
        }
        start_idx
    }

    pub(crate) fn push(
        &mut self,
        pkt: EncodedPacket,
        stream_idx: u64,
        stream_id: u64,
        now: Instant,
    ) -> ReorderOutput {
        self.full_deadline = None;
        if self.next_expected.is_some_and(|expected| stream_idx < expected) {
            return ReorderOutput {
                ready: Vec::new(),
                dropped: 1,
                supersede_below_stream_id: None,
            };
        }

        let is_keyframe = pkt.header.is_keyframe;
        if is_keyframe || (self.evicted_in_gap == 0 && self.next_expected == Some(stream_idx)) {
            let mut dropped = 0;
            if is_keyframe {
                let before = self.pending.len();
                self.pending.retain(|&k, _| k > stream_idx);
                // Evictions are reported immediately, not again when the IDR skips this gap.
                dropped = match self.next_expected {
                    Some(n) => (stream_idx - n).saturating_sub(self.evicted_in_gap),
                    None => (before - self.pending.len()) as u64,
                };
                self.evicted_in_gap = 0;
            }
            let mut ready = vec![pkt];
            let next = self.drain_contiguous_from(stream_idx.saturating_add(1), &mut ready);
            self.next_expected = Some(next);
            self.lookahead_at = None;
            self.pli_sent_for_stall = false;
            self.gap_deadline = (!self.pending.is_empty()).then(|| now + self.stall_timeout);
            return ReorderOutput {
                ready,
                dropped,
                supersede_below_stream_id: (is_keyframe && stream_idx > 0).then_some(stream_id),
            };
        }

        if self.pending.contains_key(&stream_idx) {
            return ReorderOutput {
                ready: Vec::new(),
                dropped: 1,
                supersede_below_stream_id: None,
            };
        }

        self.pending.insert(stream_idx, pkt);
        let overflow = self.pending.len() > MAX_REORDER_QUEUE;
        if overflow {
            // Losing a reference makes this gap irrecoverable without a fresh IDR.
            self.pending.pop_first();
            self.evicted_in_gap += 1;
        }
        if !self.pli_sent_for_stall {
            if overflow {
                self.gap_deadline = Some(now);
            } else {
                self.gap_deadline.get_or_insert(now + self.stall_timeout);
            }
        }
        ReorderOutput {
            ready: Vec::new(),
            dropped: u64::from(overflow),
            supersede_below_stream_id: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_proto::{ChromaFormat, FrameTimestamps, VideoCodec};

    fn mk_pkt(seq: u64, is_keyframe: bool) -> EncodedPacket {
        EncodedPacket {
            header: localdesk_proto::VideoFrameHeader {
                seq,
                width: 640,
                height: 360,
                codec: VideoCodec::Hevc,
                chroma: ChromaFormat::Yuv444,
                is_keyframe,
                timestamps: FrameTimestamps::default(),
                payload_len: 1,
            },
            payload: vec![0xAAu8].into(),
        }
    }

    #[test]
    fn full_reorder_window_never_releases_frames_across_a_gap() {
        let t0 = Instant::now();
        let mut buf = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        buf.push(mk_pkt(0, true), 0, 3, t0);
        for idx in 2..=9 {
            let out = buf.push(mk_pkt(idx, false), idx, 3 + idx * 4, t0);
            assert!(out.ready.is_empty(), "released P{idx} without P1");
            assert_eq!(out.dropped, 0);
        }
        assert_eq!(buf.pending.len(), MAX_REORDER_QUEUE);
        let out = buf.push(mk_pkt(1, false), 1, 7, t0 + Duration::from_millis(40));
        let ready: Vec<_> = out.ready.iter().map(|pkt| pkt.header.seq).collect();
        assert_eq!(ready, [1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(buf.stall_deadline(), None);
    }

    #[test]
    fn wifi_60fps_single_frame_retransmit_recovers_without_pli_or_drop() {
        let mut buf = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        let start = Instant::now();
        let frame = Duration::from_nanos(16_666_667);
        let p1 = start + frame;
        assert_eq!(buf.push(mk_pkt(0, true), 0, 3, start).dropped, 0);
        // P2 arrives 2 ms ahead of its nominal completion. This puts P8 just
        // before P1's 115 ms retransmission, with 60 fps spacing throughout.
        for idx in 2..=8 {
            let now = start + frame * idx as u32 - Duration::from_millis(2);
            let out = buf.push(mk_pkt(idx, false), idx, 3 + idx * 4, now);
            assert!(out.ready.is_empty());
            assert_eq!(out.dropped, 0);
            assert!(!buf.poll_stall(now).request_keyframe);
        }
        let now = p1 + Duration::from_millis(115);
        assert!(!buf.poll_stall(now).request_keyframe);
        let out = buf.push(mk_pkt(1, false), 1, 7, now);
        assert_eq!(out.dropped, 0);
        let ready: Vec<_> = out.ready.iter().map(|pkt| pkt.header.seq).collect();
        assert_eq!(ready, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert!(!buf.poll_stall(now + VIDEO_STALL_TIMEOUT).request_keyframe);
    }

    #[test]
    fn lookahead_uses_one_grace_period_across_out_of_order_completions() {
        let mut buf = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        let now = Instant::now();
        let at = now + LOOKAHEAD_GRACE;
        buf.push(mk_pkt(0, true), 0, 3, now);
        assert_eq!(buf.receive_plan(2, now), (true, None));
        assert_eq!(buf.receive_plan(3, now), (false, Some(at)));
        let later = now + LOOKAHEAD_GRACE / 2;
        buf.push(mk_pkt(2, false), 2, 11, later);
        buf.push(mk_pkt(3, false), 3, 15, later);
        assert_eq!(buf.receive_plan(1, later), (false, Some(at)));
        assert_eq!(buf.poll_stall(at), StallAction::default());
        assert_eq!(buf.receive_plan(1, at), (true, Some(later + VIDEO_STALL_TIMEOUT)));
        buf.push(mk_pkt(4, true), 4, 19, at);
        assert_eq!(buf.receive_plan(0, at), (true, None));
    }

    #[test]
    fn reader_saturation_times_out_without_pending_packets_but_idle_does_not() {
        let mut buf = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        let now = Instant::now();
        let deadline = now + VIDEO_STALL_TIMEOUT;
        assert_eq!(buf.receive_plan(0, now), (true, None));
        assert_eq!(buf.receive_plan(4, now), (false, Some(deadline)));
        assert_eq!(
            buf.receive_plan(4, now + Duration::from_millis(200)),
            (false, Some(deadline))
        );
        assert_eq!(
            buf.poll_stall(deadline - Duration::from_millis(1)),
            StallAction::default()
        );
        assert_eq!(
            buf.poll_stall(deadline),
            StallAction { cancel_oldest: true, request_keyframe: true }
        );
        assert_eq!(buf.receive_plan(3, deadline), (true, None));
        assert!(!buf.receive_plan(4, deadline).0);
        assert_eq!(
            buf.poll_stall(deadline + VIDEO_STALL_TIMEOUT),
            StallAction { cancel_oldest: true, request_keyframe: false }
        );
        buf.push(mk_pkt(5, true), 5, 23, deadline + VIDEO_STALL_TIMEOUT);
        assert_eq!(buf.stall_deadline(), None);
        assert!(!buf.pli_sent_for_stall);
    }

    #[test]
    fn overflow_requests_recovery_once_and_preserves_the_total_budget() {
        let mut buf = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        let now = Instant::now();
        buf.push(mk_pkt(0, true), 0, 3, now);
        for idx in 2..=9 {
            buf.push(mk_pkt(idx, false), idx, 3 + idx * 4, now);
            assert_eq!(buf.poll_stall(now), StallAction::default());
        }
        assert!(!buf.receive_plan(2, now).0);
        let now = now + LOOKAHEAD_GRACE;
        assert!(buf.receive_plan(2, now).0);
        assert!(!buf.receive_plan(3, now).0);
        for idx in 10..=12 {
            let out = buf.push(mk_pkt(idx, false), idx, 3 + idx * 4, now);
            assert!(out.ready.is_empty());
            assert_eq!(out.dropped, 1);
            assert_eq!(buf.pending.len(), MAX_REORDER_QUEUE);
            let action = buf.poll_stall(now);
            assert_eq!(action.request_keyframe, idx == 10);
            assert!(!action.cancel_oldest);
        }
        // P1 can no longer restore the evicted P2. It must not rearm the same PLI.
        let late = buf.push(mk_pkt(1, false), 1, 7, now);
        assert!(late.ready.is_empty());
        assert_eq!(late.dropped, 1);
        assert_eq!(buf.stall_deadline(), None);
        let idr = buf.push(mk_pkt(13, true), 13, 55, now);
        assert_eq!(idr.ready.len(), 1);
        assert_eq!(idr.ready[0].header.seq, 13);
        assert_eq!(idr.dropped, 8);
        assert_eq!(idr.supersede_below_stream_id, Some(55));
        assert!(buf.pending.is_empty());
        assert_eq!(buf.stall_deadline(), None);
        assert_eq!(buf.push(mk_pkt(14, false), 14, 59, now).ready.len(), 1);
    }

    #[test]
    fn video_reorder_buffer_recovers_out_of_order_p_frames_and_supersedes_on_idr() {
        let t0 = Instant::now();
        let mut buf = VideoReorderBuffer::new(Duration::from_millis(120));

        let o0 = buf.push(mk_pkt(10, true), 10, 40, t0);
        assert_eq!(o0.ready.len(), 1);
        assert_eq!(o0.ready[0].header.seq, 10);
        assert_eq!(buf.stall_deadline(), None);

        // Out-of-order P-frame on stream_idx 12 arrives while waiting for 11 -> buffered, no gap drop yet.
        let o12 = buf.push(mk_pkt(12, false), 12, 48, t0 + Duration::from_millis(5));
        assert!(o12.ready.is_empty());
        assert_eq!(o12.dropped, 0);
        assert_eq!(o12.supersede_below_stream_id, None);
        assert_eq!(
            buf.stall_deadline(),
            Some(t0 + Duration::from_millis(5) + Duration::from_millis(120))
        );
        assert!(!buf.poll_stall(t0 + Duration::from_millis(50)).request_keyframe);

        let o11 = buf.push(mk_pkt(11, false), 11, 44, t0 + Duration::from_millis(12));
        let ready_seqs: Vec<u64> = o11.ready.iter().map(|p| p.header.seq).collect();
        assert_eq!(ready_seqs, vec![11, 12]);
        assert_eq!(o11.dropped, 0);
        assert_eq!(buf.stall_deadline(), None);
        assert!(!buf.poll_stall(t0 + Duration::from_millis(300)).request_keyframe);

        // Simulate persistent loss on stream_idx 13 while 14 arrives -> triggers PLI at 120ms once.
        let t_gap = t0 + Duration::from_millis(20);
        let o14 = buf.push(mk_pkt(14, false), 14, 56, t_gap);
        assert!(o14.ready.is_empty());
        assert!(!buf.poll_stall(t_gap + Duration::from_millis(119)).request_keyframe);
        assert!(buf.poll_stall(t_gap + Duration::from_millis(120)).request_keyframe);
        assert!(!buf.poll_stall(t_gap + Duration::from_millis(200)).request_keyframe);

        let o16 = buf.push(mk_pkt(16, true), 16, 64, t_gap + Duration::from_millis(130));
        assert_eq!(o16.ready.len(), 1);
        assert_eq!(o16.ready[0].header.seq, 16);
        assert_eq!(o16.dropped, 3);
        assert_eq!(o16.supersede_below_stream_id, Some(64));
        assert_eq!(buf.stall_deadline(), None);
    }

    #[test]
    fn video_reorder_buffer_holds_cold_start_p_frame_until_idr_and_ignores_capture_seq_skips() {
        let t0 = Instant::now();
        let mut buf = VideoReorderBuffer::new(Duration::from_millis(300));

        // Cold-start race: smaller P-frame on stream_idx 1 finishes before large IDR on stream_idx 0.
        let early_p = buf.push(mk_pkt(1, false), 1, 7, t0);
        assert!(early_p.ready.is_empty());
        assert_eq!(early_p.dropped, 0);
        assert!(buf.stall_deadline().is_some());

        let cold_idr = buf.push(mk_pkt(0, true), 0, 3, t0 + Duration::from_millis(3));
        let ready_seqs: Vec<u64> = cold_idr.ready.iter().map(|p| p.header.seq).collect();
        assert_eq!(ready_seqs, vec![0, 1]);
        assert_eq!(cold_idr.dropped, 0);
        assert_eq!(cold_idr.supersede_below_stream_id, None);
        assert_eq!(buf.stall_deadline(), None);

        // Host capture skips frames (pkt.header.seq jumps 1 -> 6) over contiguous QUIC stream_idx 2.
        let after_skip = buf.push(mk_pkt(6, false), 2, 11, t0 + Duration::from_millis(20));
        assert_eq!(after_skip.ready.len(), 1);
        assert_eq!(after_skip.ready[0].header.seq, 6);
        assert_eq!(after_skip.dropped, 0);
        assert_eq!(buf.stall_deadline(), None);
    }

    #[test]
    fn video_reorder_buffer_caps_pending_while_awaiting_pli_idr() {
        let t0 = Instant::now();
        let mut buf = VideoReorderBuffer::new(Duration::from_millis(500));
        let start = buf.push(mk_pkt(0, true), 0, 3, t0);
        assert_eq!(start.ready.len(), 1);
        assert!(buf.pending.is_empty());
        assert!(!buf.pli_sent_for_stall);

        let o2 = buf.push(mk_pkt(2, false), 2, 11, t0 + Duration::from_millis(10));
        assert!(o2.ready.is_empty());
        assert_eq!(buf.pending.len(), 1);
        assert!(!buf.pli_sent_for_stall);
        assert!(buf.poll_stall(t0 + Duration::from_millis(510)).request_keyframe);
        assert!(buf.pli_sent_for_stall);

        // Once PLI has fired, pushing > MAX_REORDER_QUEUE P-frames must NOT emit orphaned P-frames;
        // it must keep the queue bounded until the recovery IDR arrives.
        let mut total_dropped = 0u64;
        for idx in 3..=(MAX_REORDER_QUEUE as u64 + 4) {
            let out = buf.push(
                mk_pkt(idx, false),
                idx,
                3 + idx * 4,
                t0 + Duration::from_millis(520 + idx),
            );
            assert!(out.ready.is_empty());
            assert!(buf.pending.len() <= MAX_REORDER_QUEUE);
            total_dropped += out.dropped;
        }
        assert_eq!(buf.pending.len(), MAX_REORDER_QUEUE);
        assert!(total_dropped > 0);

        let idr_idx = MAX_REORDER_QUEUE as u64 + 5;
        let idr_sid = 3 + idr_idx * 4;
        let rec = buf.push(
            mk_pkt(idr_idx, true),
            idr_idx,
            idr_sid,
            t0 + Duration::from_millis(540),
        );
        assert_eq!(rec.ready.len(), 1);
        assert_eq!(rec.ready[0].header.seq, idr_idx);
        assert_eq!(rec.supersede_below_stream_id, Some(idr_sid));
        assert!(buf.pending.is_empty());
        assert!(!buf.pli_sent_for_stall);
    }
}
