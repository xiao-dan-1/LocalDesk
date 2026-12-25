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
const PLI_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const MAX_PLI_ATTEMPTS: u8 = 3;
// Active desktop cadence bounds how long a gap may wait before recovery starts.
const GAP_TIMEOUT_MIN: Duration = Duration::from_millis(100);
const GAP_TIMEOUT_MAX: Duration = Duration::from_millis(250);
const MAX_CADENCE_SAMPLE: Duration = Duration::from_millis(250);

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
    pub(super) failed_stream: Option<u64>,
}

/// Short-window sequence reorder buffer for concurrent QUIC unidirectional frame streams.
///
/// Recovers brief out-of-order P-frame completions without requesting an IDR, triggers
/// a PLI on timeout or reference eviction, and lets a newer IDR supersede older streams.
#[derive(Debug)]
pub(crate) struct VideoReorderBuffer {
    next_expected: Option<u64>,
    // A read that ended early cannot complete later. Only an IDR beyond the
    // last such stream repairs the whole chain, even if older reads finish.
    failed_through: Option<u64>,
    pending: BTreeMap<u64, EncodedPacket>,
    evicted_in_gap: u64,
    stall_timeout: Duration,
    lookahead_at: Option<Instant>,
    gap_deadline: Option<Instant>,
    read_deadline: Option<Instant>,
    full_deadline: Option<Instant>,
    failure_since_pli: bool,
    last_pli_at: Option<Instant>,
    pli_attempts: u8,
    recent_frame_interval: Option<Duration>,
    last_ready_at: Option<Instant>,
}

impl VideoReorderBuffer {
    pub(crate) fn new(stall_timeout: Duration) -> Self {
        Self {
            next_expected: None,
            failed_through: None,
            pending: BTreeMap::new(),
            evicted_in_gap: 0,
            stall_timeout,
            lookahead_at: None,
            gap_deadline: None,
            read_deadline: None,
            full_deadline: None,
            failure_since_pli: false,
            last_pli_at: None,
            pli_attempts: 0,
            recent_frame_interval: None,
            last_ready_at: None,
        }
    }

    /// Decide admission and its next wakeup using the same clock sample.
    pub(super) fn receive_plan(&mut self, reading: usize, now: Instant) -> (bool, Option<Instant>) {
        let total = reading + self.pending.len();
        // A lone unfinished stream can be the last change on a VFR desktop.
        // Once we have evidence of a gap, its shorter deadline takes over.
        if reading != 0 && self.last_pli_at.is_none() && self.gap_deadline.is_none() {
            self.read_deadline.get_or_insert(now + self.stall_timeout);
        } else {
            self.read_deadline = None;
        }
        if reading >= MAX_CONCURRENT_VIDEO_RECV || total >= MAX_BUFFERED_VIDEO_FRAMES {
            // Start cancellation's grace period only when all slots fill.
            self.full_deadline.get_or_insert(now + self.stall_timeout);
            return (false, self.wake_deadline());
        }
        self.full_deadline = None;
        if total < NORMAL_WINDOW || self.last_pli_at.is_some() {
            self.lookahead_at = None;
            return (true, self.wake_deadline());
        }
        // One grace period per gap, not per accepted stream. No wait on the normal path.
        let at = *self.lookahead_at.get_or_insert(now + LOOKAHEAD_GRACE);
        if now < at {
            (false, Some(self.wake_deadline().map_or(at, |t| t.min(at))))
        } else {
            (true, self.wake_deadline())
        }
    }

    fn gap_timeout(&self) -> Duration {
        let Some(interval) = self.recent_frame_interval else {
            return self.stall_timeout;
        };
        let lo = GAP_TIMEOUT_MIN.min(self.stall_timeout);
        let hi = GAP_TIMEOUT_MAX.min(self.stall_timeout);
        (interval * 2).clamp(lo, hi)
    }

    fn record_in_order_cadence(&mut self, now: Instant) {
        if let Some(prev) = self.last_ready_at {
            let elapsed = now.saturating_duration_since(prev);
            if !elapsed.is_zero() && elapsed <= MAX_CADENCE_SAMPLE {
                self.recent_frame_interval = Some(match self.recent_frame_interval {
                    Some(old) => (old + elapsed) / 2,
                    None => elapsed,
                });
            }
        }
        self.last_ready_at = Some(now);
    }

    fn stall_deadline(&self) -> Option<Instant> {
        [self.gap_deadline, self.read_deadline, self.full_deadline]
            .into_iter()
            .flatten()
            .min()
    }

    pub(super) fn read_failed(&mut self, stream_idx: u64, now: Instant) {
        if self.next_expected.is_some_and(|next| stream_idx < next)
            || self.failed_through.is_some_and(|i| stream_idx <= i)
        {
            return;
        }
        self.failed_through = Some(stream_idx);
        if self.last_pli_at.is_none() {
            // Reuse the normal timeout path. A completed newer IDR gets to
            // clear this deadline before the receive loop sends a PLI.
            self.gap_deadline = Some(now);
        } else {
            // Another stream (possibly the repair itself) has now failed.
            // Advance this retry at most once, retaining the same attempt cap.
            self.failure_since_pli = true;
        }
    }

    /// A recovery PLI can be throttled or dropped by the host, so keep retrying
    /// while the stream is stalled and an IDR has not yet arrived.
    fn retry_deadline(&self) -> Option<Instant> {
        let sent = self.last_pli_at?;
        // An unfinished opening IDR has no next_expected or pending packet.
        // The first PLI already established a stall. Progress clears last_pli_at.
        if self.pli_attempts >= MAX_PLI_ATTEMPTS {
            return None;
        }
        Some(sent + if self.failure_since_pli {
            crate::pli::PLI_MIN_INTERVAL
        } else {
            PLI_RETRY_INTERVAL
        })
    }

    fn wake_deadline(&self) -> Option<Instant> {
        match (self.stall_deadline(), self.retry_deadline()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub(super) fn poll_stall(&mut self, now: Instant) -> StallAction {
        let stall_due = self.stall_deadline().is_some_and(|t| now >= t);
        let retry_due = self.retry_deadline().is_some_and(|t| now >= t);
        if !stall_due && !retry_due {
            return StallAction::default();
        }
        self.read_deadline = None;
        let cancel_oldest = self.full_deadline.is_some_and(|t| now >= t);
        if cancel_oldest {
            self.full_deadline = None;
        }
        let request_keyframe = self.last_pli_at.is_none() || retry_due;
        // A plain timeout retry must still work if the Host wrote an IDR
        // that never arrived. Only tag newly confirmed failures.
        let failed_stream = if request_keyframe && (self.last_pli_at.is_none() || self.failure_since_pli) {
            self.failed_through
        } else {
            None
        };
        if request_keyframe {
            self.pli_attempts = self.pli_attempts.saturating_add(1);
            self.last_pli_at = Some(now);
            self.failure_since_pli = false;
        }
        self.gap_deadline = None;
        StallAction {
            cancel_oldest,
            request_keyframe,
            failed_stream,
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
        self.read_deadline = None;
        self.full_deadline = None;
        if self.next_expected.is_some_and(|expected| stream_idx < expected) {
            return ReorderOutput {
                ready: Vec::new(),
                dropped: 1,
                supersede_below_stream_id: None,
            };
        }

        let is_keyframe = pkt.header.is_keyframe;
        let contiguous = self.evicted_in_gap == 0 && self.next_expected == Some(stream_idx);
        if is_keyframe || contiguous {
            let pending_was_empty = self.pending.is_empty();
            if !is_keyframe && contiguous && pending_was_empty {
                self.record_in_order_cadence(now);
            } else {
                self.last_ready_at = Some(now);
            }
            let mut dropped = 0;
            if is_keyframe {
                let before = self.pending.len();
                self.pending.retain(|&k, _| k > stream_idx);
                // Evictions are reported immediately, not again when the IDR skips this gap.
                dropped = match self.next_expected {
                    Some(n) => (stream_idx - n).saturating_sub(self.evicted_in_gap),
                    None if self.failed_through.is_some() => stream_idx.saturating_sub(self.evicted_in_gap),
                    None => (before - self.pending.len()) as u64,
                };
                self.evicted_in_gap = 0;
                if self.failed_through.is_some_and(|i| stream_idx > i) {
                    self.failed_through = None;
                }
            }
            let mut ready = vec![pkt];
            let next = self.drain_contiguous_from(stream_idx.saturating_add(1), &mut ready);
            self.next_expected = Some(next);
            self.lookahead_at = None;
            if self.failed_through.is_none() {
                self.failure_since_pli = false;
                self.last_pli_at = None;
                self.pli_attempts = 0;
                self.gap_deadline = (!self.pending.is_empty()).then(|| now + self.gap_timeout());
            }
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
        if self.last_pli_at.is_none() {
            if overflow {
                self.gap_deadline = Some(now);
            } else {
                self.gap_deadline.get_or_insert(now + self.gap_timeout());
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
    fn failed_last_read_survives_earlier_completions_and_shares_the_retry_budget() {
        let now = Instant::now();
        let mut buf = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        buf.push(mk_pkt(0, true), 0, 3, now);
        buf.read_failed(3, now);
        assert_eq!(buf.receive_plan(2, now), (true, Some(now)));
        assert_eq!(buf.poll_stall(now).failed_stream, Some(3));
        buf.read_failed(2, now);
        assert_eq!(buf.push(mk_pkt(1, false), 1, 7, now).ready.len(), 1);
        assert!(!buf.poll_stall(now).request_keyframe);
        let retry = now + PLI_RETRY_INTERVAL;
        assert_eq!(buf.receive_plan(0, now), (true, Some(retry)));
        let action = buf.poll_stall(retry);
        assert!(action.request_keyframe && action.failed_stream.is_none());
        // Even a failed recovery IDR must not start a new burst of requests.
        buf.read_failed(4, retry);
        assert!(!buf.poll_stall(retry).request_keyframe);
        let early = retry + crate::pli::PLI_MIN_INTERVAL;
        assert_eq!(buf.receive_plan(0, retry).1, Some(early));
        assert_eq!(buf.poll_stall(early).failed_stream, Some(4));
        buf.read_failed(5, retry + PLI_RETRY_INTERVAL);
        assert_eq!(buf.receive_plan(0, retry + PLI_RETRY_INTERVAL), (true, None));
        let out = buf.push(mk_pkt(20, true), 6, 27, retry + PLI_RETRY_INTERVAL);
        assert_eq!(out.dropped, 4);
        assert_eq!(out.ready.len(), 1);
        assert!(buf.failed_through.is_none());
    }

    #[test]
    fn failed_opening_idr_retries_without_a_following_frame() {
        let now = Instant::now();
        let mut buf = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        buf.read_failed(0, now);
        assert!(buf.poll_stall(now).request_keyframe);
        let retry = now + PLI_RETRY_INTERVAL;
        assert_eq!(buf.receive_plan(0, now), (true, Some(retry)));
        assert!(buf.poll_stall(retry).request_keyframe);
        let out = buf.push(mk_pkt(13, true), 1, 7, retry);
        assert_eq!(out.dropped, 1);
        assert_eq!(buf.receive_plan(0, retry), (true, None));
    }

    #[test]
    fn only_a_newer_idr_supersedes_a_failed_read() {
        let now = Instant::now();
        let mut buf = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        buf.read_failed(2, now);
        buf.push(mk_pkt(0, true), 0, 3, now);
        buf.push(mk_pkt(1, false), 1, 7, now);
        assert_eq!(buf.receive_plan(0, now).1, Some(now));
        assert!(buf.push(mk_pkt(3, false), 3, 15, now).ready.is_empty());
        let out = buf.push(mk_pkt(4, true), 4, 19, now);
        assert_eq!(out.dropped, 2);
        buf.read_failed(1, now); // A superseded read lost the cancellation race.
        assert_eq!(buf.poll_stall(now), StallAction::default());
        assert_eq!(buf.receive_plan(0, now), (true, None));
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
    fn active_cadence_shortens_gap_recovery_deadline() {
        let mut buf = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        let t0 = Instant::now();
        let step = Duration::from_millis(40);
        assert_eq!(buf.push(mk_pkt(0, true), 0, 3, t0).ready.len(), 1);
        for idx in 1..=4 {
            let out = buf.push(mk_pkt(idx, false), idx, 3 + idx * 4, t0 + step * idx as u32);
            assert_eq!(out.ready.len(), 1);
        }
        // Frame 5 is missing; frame 6 completes one cadence later.
        let gap_at = t0 + step * 5;
        assert!(buf.push(mk_pkt(6, false), 6, 3 + 6 * 4, gap_at).ready.is_empty());
        // 2 x the observed 40 ms cadence clamps to the 100 ms floor instead of
        // the idle 500 ms timeout.
        let deadline = gap_at + Duration::from_millis(100);
        assert_eq!(buf.receive_plan(1, gap_at), (true, Some(deadline)));
        assert_eq!(
            buf.poll_stall(deadline - Duration::from_millis(1)),
            StallAction::default()
        );
        assert!(buf.poll_stall(deadline).request_keyframe);

        // A slower 100 ms cadence gets 200 ms, still well below the 250 ms cap.
        let mut slow = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        slow.push(mk_pkt(0, true), 0, 3, t0);
        let step = Duration::from_millis(100);
        for idx in 1..=3 {
            slow.push(mk_pkt(idx, false), idx, 3 + idx * 4, t0 + step * idx as u32);
        }
        let gap_at = t0 + step * 4;
        slow.push(mk_pkt(5, false), 5, 3 + 5 * 4, gap_at);
        assert_eq!(
            slow.receive_plan(1, gap_at).1,
            Some(gap_at + Duration::from_millis(200))
        );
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
        assert_eq!(buf.receive_plan(2, now), (true, Some(now + VIDEO_STALL_TIMEOUT)));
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
    fn final_read_deadline_survives_admission_and_clears_on_progress() {
        let mut buf = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        let now = Instant::now();
        buf.push(mk_pkt(0, true), 0, 3, now);
        let start = now + Duration::from_secs(60);
        assert_eq!(buf.receive_plan(0, start), (true, None));
        let due = start + VIDEO_STALL_TIMEOUT;
        assert_eq!(buf.receive_plan(1, start), (true, Some(due)));
        let later = due - Duration::from_millis(1);
        assert_eq!(buf.receive_plan(2, later), (true, Some(due)));
        assert_eq!(buf.poll_stall(later), StallAction::default());
        let action = buf.poll_stall(due);
        assert!(action.request_keyframe && !action.cancel_oldest);
        assert_eq!(buf.receive_plan(2, due), (true, Some(due + PLI_RETRY_INTERVAL)));
        assert_eq!(buf.push(mk_pkt(1, false), 1, 7, due).ready.len(), 1);
        assert_eq!(buf.push(mk_pkt(2, false), 2, 11, due).ready.len(), 1);
        assert_eq!(buf.receive_plan(0, due), (true, None));
        assert_eq!(buf.poll_stall(due + PLI_RETRY_INTERVAL), StallAction::default());
    }

    #[test]
    fn incomplete_opening_idr_retries_but_does_not_cancel_new_readers_early() {
        let mut buf = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        let now = Instant::now();
        let first = now + VIDEO_STALL_TIMEOUT;
        assert_eq!(buf.receive_plan(1, now), (true, Some(first)));
        let full = first - Duration::from_millis(1);
        assert_eq!(buf.receive_plan(4, full), (false, Some(first)));
        let action = buf.poll_stall(first);
        assert!(action.request_keyframe && !action.cancel_oldest);
        let cancel = full + VIDEO_STALL_TIMEOUT;
        assert_eq!(buf.receive_plan(4, first), (false, Some(cancel)));
        let action = buf.poll_stall(cancel);
        assert!(action.cancel_oldest && !action.request_keyframe);
        let retry = first + PLI_RETRY_INTERVAL;
        assert_eq!(buf.receive_plan(3, cancel), (true, Some(retry)));
        assert!(buf.poll_stall(retry).request_keyframe);
        assert!(buf.poll_stall(retry + PLI_RETRY_INTERVAL).request_keyframe);
        assert_eq!(buf.receive_plan(1, retry + PLI_RETRY_INTERVAL), (true, None));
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
            StallAction { cancel_oldest: true, request_keyframe: true, failed_stream: None }
        );
        assert_eq!(buf.receive_plan(3, deadline), (true, Some(deadline + PLI_RETRY_INTERVAL)));
        assert!(!buf.receive_plan(4, deadline).0);
        assert_eq!(
            buf.poll_stall(deadline + VIDEO_STALL_TIMEOUT),
            StallAction { cancel_oldest: true, request_keyframe: true, failed_stream: None }
        );
        buf.push(mk_pkt(5, true), 5, 23, deadline + VIDEO_STALL_TIMEOUT);
        assert_eq!(buf.stall_deadline(), None);
        assert!(buf.last_pli_at.is_none());
    }

    #[test]
    fn stalled_pli_retries_until_progress_or_keyframe() {
        let mut buf = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        let t0 = Instant::now();
        let idr = buf.push(mk_pkt(0, true), 0, 3, t0);
        assert_eq!(idr.ready.len(), 1);
        // Frame 1 is missing; frame 2 is buffered out of order.
        let gap_at = t0 + Duration::from_millis(10);
        let out = buf.push(mk_pkt(2, false), 2, 11, gap_at);
        assert!(out.ready.is_empty());
        let first = gap_at + VIDEO_STALL_TIMEOUT;
        assert!(buf.poll_stall(first).request_keyframe);

        // If the host throttled or ignored that PLI, the viewer must ask again
        // instead of waiting forever for an IDR that was never requested.
        let retry = first + PLI_RETRY_INTERVAL;
        assert_eq!(buf.receive_plan(0, first + Duration::from_millis(100)).1, Some(retry));
        assert!(!buf.poll_stall(retry - Duration::from_millis(1)).request_keyframe);
        assert!(buf.poll_stall(retry).request_keyframe);
        let retry2 = retry + PLI_RETRY_INTERVAL;
        assert_eq!(buf.receive_plan(0, retry).1, Some(retry2));
        assert!(buf.poll_stall(retry2).request_keyframe);
        // Retries are bounded so a long pause/outage cannot generate PLI traffic forever.
        assert_eq!(buf.receive_plan(0, retry2).1, None);
        assert!(!buf.poll_stall(retry2 + PLI_RETRY_INTERVAL).request_keyframe);

        // Progress resets the retry state.
        let out = buf.push(mk_pkt(1, false), 1, 7, retry + Duration::from_millis(10));
        let ready: Vec<_> = out.ready.iter().map(|pkt| pkt.header.seq).collect();
        assert_eq!(ready, [1, 2]);
        assert_eq!(buf.receive_plan(0, retry + Duration::from_millis(20)), (true, None));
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
        assert!(buf.last_pli_at.is_none());

        let o2 = buf.push(mk_pkt(2, false), 2, 11, t0 + Duration::from_millis(10));
        assert!(o2.ready.is_empty());
        assert_eq!(buf.pending.len(), 1);
        assert!(buf.last_pli_at.is_none());
        assert!(buf.poll_stall(t0 + Duration::from_millis(510)).request_keyframe);
        assert!(buf.last_pli_at.is_some());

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
        assert!(buf.last_pli_at.is_none());
    }
}
