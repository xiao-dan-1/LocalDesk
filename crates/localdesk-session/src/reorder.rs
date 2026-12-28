use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use localdesk_core::EncodedPacket;

// Let the normal three-frame window drain before looking ahead for an IDR.
const NORMAL_WINDOW: usize = 3;
const LOOKAHEAD_GRACE: Duration = Duration::from_millis(1);
pub(super) const MAX_CONCURRENT_VIDEO_RECV: usize = 4;
const MAX_REORDER_QUEUE: usize = 8;
/// One completing stream can release all buffered successors.
pub const MAX_RELEASE: usize = 1 + MAX_REORDER_QUEUE;
const MAX_BUFFERED_VIDEO_FRAMES: usize = NORMAL_WINDOW + MAX_REORDER_QUEUE;
pub(super) const VIDEO_STALL_TIMEOUT: Duration = Duration::from_millis(500);
const PLI_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const FAST_PLI_ATTEMPTS: u8 = 3;
const BACKOFF_INITIAL_DELAY: Duration = Duration::from_secs(1);
const BACKOFF_MAX_DELAY: Duration = Duration::from_secs(8);
// Active desktop cadence bounds how long a gap may wait before recovery starts.
const GAP_TIMEOUT_MIN: Duration = Duration::from_millis(100);
const GAP_TIMEOUT_MAX: Duration = Duration::from_millis(250);
const MAX_CADENCE_SAMPLE: Duration = Duration::from_millis(250);

#[derive(Debug)]
pub struct ReorderOutput {
    pub ready: Vec<EncodedPacket>,
    pub dropped: u64,
    pub supersede_below_stream_id: Option<u64>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct StallAction {
    pub(super) cancel_oldest: bool,
    pub(super) request_keyframe: bool,
    pub(super) failed_stream: Option<u64>,
    pub(super) is_backoff: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryPhase {
    Idle {
        gap_deadline: Option<Instant>,
        read_deadline: Option<Instant>,
    },
    FastRetry {
        last_pli_at: Instant,
        attempts: u8,
        failure_since_pli: bool,
    },
    Backoff {
        next_at: Instant,
        delay: Duration,
        failure_since_pli: bool,
    },
}

#[derive(Debug, Copy, Clone)]
struct Demand {
    through: u64,
    consumer: bool,
}

/// Short-window sequence reorder buffer for concurrent QUIC unidirectional frame streams.
///
/// Recovers brief out-of-order P-frame completions without requesting an IDR, triggers
/// a PLI on timeout or reference eviction, and lets a newer IDR supersede older streams.
#[derive(Debug)]
pub struct VideoReorderBuffer {
    next_expected: Option<u64>,
    // Once a request is due, only a newer accepted IDR can retire it.
    demand: Option<Demand>,
    pending: BTreeMap<u64, EncodedPacket>,
    evicted_in_gap: u64,
    stall_timeout: Duration,
    lookahead_at: Option<Instant>,
    recovery: RecoveryPhase,
    full_deadline: Option<Instant>,
    recent_frame_interval: Option<Duration>,
    last_ready_at: Option<Instant>,
}

impl VideoReorderBuffer {
    pub fn new(stall_timeout: Duration) -> Self {
        Self {
            next_expected: None,
            demand: None,
            pending: BTreeMap::new(),
            evicted_in_gap: 0,
            stall_timeout,
            lookahead_at: None,
            recovery: RecoveryPhase::Idle { gap_deadline: None, read_deadline: None },
            full_deadline: None,
            recent_frame_interval: None,
            last_ready_at: None,
        }
    }

    /// Decide admission and its next wakeup using the same clock sample.
    pub(super) fn receive_plan(&mut self, reading: usize, now: Instant) -> (bool, Option<Instant>) {
        let total = reading + self.pending.len();
        // A lone unfinished stream can be the last change on a VFR desktop.
        // Once we have evidence of a gap, its shorter deadline takes over.
        if let RecoveryPhase::Idle { gap_deadline, read_deadline } = &mut self.recovery {
            if reading != 0 && gap_deadline.is_none() {
                read_deadline.get_or_insert(now + self.stall_timeout);
            } else {
                *read_deadline = None;
            }
        }
        if reading >= MAX_CONCURRENT_VIDEO_RECV || total >= MAX_BUFFERED_VIDEO_FRAMES {
            // Start cancellation's grace period only when all slots fill.
            self.full_deadline.get_or_insert(now + self.stall_timeout);
            return (false, self.wake_deadline());
        }
        self.full_deadline = None;
        if total < NORMAL_WINDOW || self.is_recovering() {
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

    fn is_recovering(&self) -> bool {
        !matches!(self.recovery, RecoveryPhase::Idle { .. })
    }

    pub(super) fn read_failed(&mut self, stream_idx: u64, now: Instant) {
        if self.next_expected.is_some_and(|next| stream_idx < next) {
            return;
        }
        self.require(stream_idx, false, now);
    }

    pub(super) fn consumer_lost(&mut self, through: u64, now: Instant) {
        self.require(through, true, now);
    }

    fn require(&mut self, through: u64, consumer: bool, now: Instant) {
        if self.demand.is_some_and(|old| old.through >= through) {
            return;
        }
        self.demand = Some(Demand { through, consumer });
        // Repeated sink rejections advance the watermark without restarting
        // the retry budget or turning a timeout probe into a numbered PLI.
        if consumer && self.is_recovering() {
            return;
        }
        match &mut self.recovery {
            RecoveryPhase::Idle { gap_deadline, read_deadline } => {
                *gap_deadline = Some(now);
                *read_deadline = None;
            }
            RecoveryPhase::FastRetry { failure_since_pli, .. }
            | RecoveryPhase::Backoff { failure_since_pli, .. } => {
                // Tag the next PLI in either phase, but only accelerate fast retries.
                *failure_since_pli = true;
            }
        }
    }

    fn recovery_deadline(&self) -> Option<Instant> {
        match self.recovery {
            RecoveryPhase::Idle { gap_deadline, read_deadline } => gap_deadline.or(read_deadline),
            RecoveryPhase::FastRetry { last_pli_at, failure_since_pli, .. } => {
                let interval = if failure_since_pli {
                    crate::pli::PLI_MIN_INTERVAL
                } else {
                    PLI_RETRY_INTERVAL
                };
                Some(last_pli_at + interval)
            }
            RecoveryPhase::Backoff { next_at, .. } => Some(next_at),
        }
    }

    fn wake_deadline(&self) -> Option<Instant> {
        self.full_deadline.into_iter().chain(self.recovery_deadline()).min()
    }

    pub(super) fn poll_stall(&mut self, now: Instant) -> StallAction {
        let full_due = self.full_deadline.is_some_and(|t| now >= t);
        let recovery_due = self.recovery_deadline().is_some_and(|t| now >= t);
        if !full_due && !recovery_due {
            return StallAction::default();
        }
        if full_due {
            self.full_deadline = None;
        }
        let mut action = StallAction {
            cancel_oldest: full_due,
            request_keyframe: recovery_due || (full_due && !self.is_recovering()),
            ..StallAction::default()
        };
        if !action.request_keyframe {
            return action;
        }

        // A plain timeout can mean a repair IDR was lost. Only tag new failures.
        self.recovery = match self.recovery {
            RecoveryPhase::Idle { .. } => {
                let demand = self.demand.get_or_insert(Demand {
                    through: self.next_expected.unwrap_or(0),
                    consumer: false,
                });
                action.failed_stream = Some(demand.through);
                RecoveryPhase::FastRetry { last_pli_at: now, attempts: 1, failure_since_pli: false }
            }
            RecoveryPhase::FastRetry { attempts, failure_since_pli, .. } => {
                if failure_since_pli {
                    action.failed_stream = self.demand.map(|d| d.through);
                }
                if attempts + 1 < FAST_PLI_ATTEMPTS {
                    RecoveryPhase::FastRetry {
                        last_pli_at: now,
                        attempts: attempts + 1,
                        failure_since_pli: false,
                    }
                } else {
                    RecoveryPhase::Backoff {
                        next_at: now + BACKOFF_INITIAL_DELAY,
                        delay: BACKOFF_INITIAL_DELAY,
                        failure_since_pli: false,
                    }
                }
            }
            RecoveryPhase::Backoff { delay, failure_since_pli, .. } => {
                action.is_backoff = true;
                if failure_since_pli {
                    action.failed_stream = self.demand.map(|d| d.through);
                }
                let next_delay = (delay * 2).min(BACKOFF_MAX_DELAY);
                RecoveryPhase::Backoff {
                    next_at: now + next_delay,
                    delay: next_delay,
                    failure_since_pli: false,
                }
            }
        };
        action
    }

    pub(super) fn consumer_demand(&self) -> bool {
        self.demand.is_some_and(|d| d.consumer)
    }

    pub(super) fn accepted_idr(&mut self, index: u64, now: Instant) {
        if self.demand.is_some_and(|d| index > d.through) {
            self.demand = None;
            self.recovery = RecoveryPhase::Idle {
                gap_deadline: (!self.pending.is_empty()).then(|| now + self.gap_timeout()),
                read_deadline: None,
            };
        }
    }

    fn drain_contiguous_from(&mut self, mut start_idx: u64, out: &mut Vec<EncodedPacket>) -> u64 {
        while let Some(pkt) = self.pending.remove(&start_idx) {
            out.push(pkt);
            start_idx = start_idx.saturating_add(1);
        }
        start_idx
    }

    pub fn push(
        &mut self,
        pkt: EncodedPacket,
        stream_idx: u64,
        stream_id: u64,
        now: Instant,
    ) -> ReorderOutput {
        if let RecoveryPhase::Idle { read_deadline, .. } = &mut self.recovery {
            *read_deadline = None;
        }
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
                    None if self.demand.is_some() => stream_idx.saturating_sub(self.evicted_in_gap),
                    None => (before - self.pending.len()) as u64,
                };
                self.evicted_in_gap = 0;
            }
            let mut ready = vec![pkt];
            let next = self.drain_contiguous_from(stream_idx.saturating_add(1), &mut ready);
            self.next_expected = Some(next);
            self.lookahead_at = None;
            if self.demand.is_none() {
                self.recovery = RecoveryPhase::Idle {
                    gap_deadline: (!self.pending.is_empty()).then(|| now + self.gap_timeout()),
                    read_deadline: None,
                };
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
        let timeout = self.gap_timeout();
        if let RecoveryPhase::Idle { gap_deadline, read_deadline } = &mut self.recovery {
            *read_deadline = None;
            if overflow {
                *gap_deadline = Some(now);
            } else {
                gap_deadline.get_or_insert(now + timeout);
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
        assert_eq!(
            buf.receive_plan(0, retry + PLI_RETRY_INTERVAL),
            (true, Some(early + Duration::from_secs(1)))
        );
        assert!(!buf.poll_stall(retry + PLI_RETRY_INTERVAL).request_keyframe);
        let out = buf.push(mk_pkt(20, true), 6, 27, retry + PLI_RETRY_INTERVAL);
        buf.accepted_idr(6, retry + PLI_RETRY_INTERVAL);
        assert_eq!(out.dropped, 4);
        assert_eq!(out.ready.len(), 1);
        assert!(buf.demand.is_none());
        assert_eq!(buf.receive_plan(0, retry + PLI_RETRY_INTERVAL), (true, None));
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
        buf.accepted_idr(1, retry);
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
        buf.accepted_idr(4, now);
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
        assert_eq!(buf.wake_deadline(), None);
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
        assert_eq!(buf.receive_plan(0, due), (true, Some(due + PLI_RETRY_INTERVAL)));
        buf.push(mk_pkt(3, true), 3, 15, due);
        buf.accepted_idr(3, due);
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
        let third = retry + PLI_RETRY_INTERVAL;
        assert_eq!(buf.receive_plan(1, third), (true, Some(third + Duration::from_secs(1))));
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
            StallAction { cancel_oldest: true, request_keyframe: true, failed_stream: Some(0), is_backoff: false }
        );
        assert_eq!(buf.receive_plan(3, deadline), (true, Some(deadline + PLI_RETRY_INTERVAL)));
        assert!(!buf.receive_plan(4, deadline).0);
        assert_eq!(
            buf.poll_stall(deadline + VIDEO_STALL_TIMEOUT),
            StallAction { cancel_oldest: true, request_keyframe: true, failed_stream: None, is_backoff: false }
        );
        buf.push(mk_pkt(5, true), 5, 23, deadline + VIDEO_STALL_TIMEOUT);
        buf.accepted_idr(5, deadline + VIDEO_STALL_TIMEOUT);
        assert_eq!(buf.wake_deadline(), None);
        assert!(!buf.is_recovering());
    }

    #[test]
    fn stalled_pli_retries_until_accepted_keyframe() {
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
        assert!(!buf.poll_stall(retry2 + PLI_RETRY_INTERVAL).request_keyframe);
        let mut sent = retry2;
        for secs in [1, 2, 4, 8, 8] {
            let due = sent + Duration::from_secs(secs);
            assert_eq!(buf.receive_plan(0, sent).1, Some(due));
            let action = buf.poll_stall(due);
            assert!(action.request_keyframe && action.is_backoff);
            assert_eq!(action.failed_stream, None);
            sent = due;
        }

        // Late deltas restore ordering but do not acknowledge an outstanding PLI.
        let out = buf.push(mk_pkt(1, false), 1, 7, sent + Duration::from_millis(10));
        let ready: Vec<_> = out.ready.iter().map(|pkt| pkt.header.seq).collect();
        assert_eq!(ready, [1, 2]);
        assert_eq!(buf.receive_plan(0, sent + Duration::from_millis(20)).1, Some(sent + Duration::from_secs(8)));
        buf.push(mk_pkt(3, true), 3, 15, sent + Duration::from_millis(20));
        buf.accepted_idr(3, sent + Duration::from_millis(20));
        assert_eq!(buf.receive_plan(0, sent + Duration::from_millis(20)), (true, None));
    }

    #[test]
    fn recovery_phase_backs_off_exponentially_capped_at_8s_and_heals_after_multiple_failures() {
        let mut buf = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        let mut now = Instant::now();
        buf.read_failed(0, now);
        for (delta_ms, failed_stream) in [(0, Some(0)), (500, None), (250, Some(1))] {
            if failed_stream == Some(1) {
                buf.read_failed(1, now);
            }
            let due = now + Duration::from_millis(delta_ms);
            assert_eq!(buf.receive_plan(0, now), (true, Some(due)));
            assert_eq!(buf.poll_stall(due - Duration::from_millis(1)), StallAction::default());
            let action = buf.poll_stall(due);
            assert!(action.request_keyframe && !action.is_backoff);
            assert_eq!(action.failed_stream, failed_stream);
            now = due;
        }

        // Saturation can release a reader without advancing the next probe.
        let full = now + VIDEO_STALL_TIMEOUT;
        assert_eq!(buf.receive_plan(MAX_CONCURRENT_VIDEO_RECV, now), (false, Some(full)));
        assert_eq!(buf.poll_stall(full), StallAction { cancel_oldest: true, ..Default::default() });
        for (idx, secs) in [1, 2, 4, 8, 8].into_iter().enumerate() {
            let due = now + Duration::from_secs(secs);
            let failure = (idx < 4).then_some(idx as u64 + 2);
            let check = now + VIDEO_STALL_TIMEOUT;
            if let Some(stream) = failure {
                buf.read_failed(stream, check);
            }
            assert_eq!(buf.receive_plan(0, check), (true, Some(due)));
            assert_eq!(buf.poll_stall(due - Duration::from_millis(1)), StallAction::default());
            let action = buf.poll_stall(due);
            assert!(action.request_keyframe && action.is_backoff);
            assert_eq!(action.failed_stream, failure);
            now = due;
        }

        let out = buf.push(mk_pkt(6, true), 6, 27, now);
        buf.accepted_idr(6, now);
        assert_eq!(out.ready.len(), 1);
        assert_eq!(out.ready[0].header.seq, 6);
        assert!(!buf.is_recovering());
        assert_eq!(buf.receive_plan(0, now), (true, None));
        buf.read_failed(7, now);
        let action = buf.poll_stall(now);
        assert!(action.request_keyframe && !action.is_backoff);
        assert_eq!(action.failed_stream, Some(7));
        assert!(matches!(buf.recovery, RecoveryPhase::FastRetry { attempts: 1, .. }));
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
        assert_eq!(buf.full_deadline, None);
        assert_eq!(buf.wake_deadline(), Some(now + PLI_RETRY_INTERVAL));
        let idr = buf.push(mk_pkt(13, true), 13, 55, now);
        buf.accepted_idr(13, now);
        assert_eq!(idr.ready.len(), 1);
        assert_eq!(idr.ready[0].header.seq, 13);
        assert_eq!(idr.dropped, 8);
        assert_eq!(idr.supersede_below_stream_id, Some(55));
        assert!(buf.pending.is_empty());
        assert_eq!(buf.wake_deadline(), None);
        assert_eq!(buf.push(mk_pkt(14, false), 14, 59, now).ready.len(), 1);
    }

    #[test]
    fn video_reorder_buffer_recovers_out_of_order_p_frames_and_supersedes_on_idr() {
        let t0 = Instant::now();
        let mut buf = VideoReorderBuffer::new(Duration::from_millis(120));

        let o0 = buf.push(mk_pkt(10, true), 10, 40, t0);
        assert_eq!(o0.ready.len(), 1);
        assert_eq!(o0.ready[0].header.seq, 10);
        assert_eq!(buf.wake_deadline(), None);

        // Out-of-order P-frame on stream_idx 12 arrives while waiting for 11 -> buffered, no gap drop yet.
        let o12 = buf.push(mk_pkt(12, false), 12, 48, t0 + Duration::from_millis(5));
        assert!(o12.ready.is_empty());
        assert_eq!(o12.dropped, 0);
        assert_eq!(o12.supersede_below_stream_id, None);
        assert_eq!(
            buf.wake_deadline(),
            Some(t0 + Duration::from_millis(5) + Duration::from_millis(120))
        );
        assert!(!buf.poll_stall(t0 + Duration::from_millis(50)).request_keyframe);

        let o11 = buf.push(mk_pkt(11, false), 11, 44, t0 + Duration::from_millis(12));
        let ready_seqs: Vec<u64> = o11.ready.iter().map(|p| p.header.seq).collect();
        assert_eq!(ready_seqs, vec![11, 12]);
        assert_eq!(o11.dropped, 0);
        assert_eq!(buf.wake_deadline(), None);
        assert!(!buf.poll_stall(t0 + Duration::from_millis(300)).request_keyframe);

        // Simulate persistent loss on stream_idx 13 while 14 arrives -> triggers PLI at 120ms once.
        let t_gap = t0 + Duration::from_millis(20);
        let o14 = buf.push(mk_pkt(14, false), 14, 56, t_gap);
        assert!(o14.ready.is_empty());
        assert!(!buf.poll_stall(t_gap + Duration::from_millis(119)).request_keyframe);
        assert!(buf.poll_stall(t_gap + Duration::from_millis(120)).request_keyframe);
        assert!(!buf.poll_stall(t_gap + Duration::from_millis(200)).request_keyframe);

        let o16 = buf.push(mk_pkt(16, true), 16, 64, t_gap + Duration::from_millis(130));
        buf.accepted_idr(16, t_gap + Duration::from_millis(130));
        assert_eq!(o16.ready.len(), 1);
        assert_eq!(o16.ready[0].header.seq, 16);
        assert_eq!(o16.dropped, 3);
        assert_eq!(o16.supersede_below_stream_id, Some(64));
        assert_eq!(buf.wake_deadline(), None);
    }

    #[test]
    fn video_reorder_buffer_holds_cold_start_p_frame_until_idr_and_ignores_capture_seq_skips() {
        let t0 = Instant::now();
        let mut buf = VideoReorderBuffer::new(Duration::from_millis(300));

        // Cold-start race: smaller P-frame on stream_idx 1 finishes before large IDR on stream_idx 0.
        let early_p = buf.push(mk_pkt(1, false), 1, 7, t0);
        assert!(early_p.ready.is_empty());
        assert_eq!(early_p.dropped, 0);
        assert!(buf.wake_deadline().is_some());

        let cold_idr = buf.push(mk_pkt(0, true), 0, 3, t0 + Duration::from_millis(3));
        let ready_seqs: Vec<u64> = cold_idr.ready.iter().map(|p| p.header.seq).collect();
        assert_eq!(ready_seqs, vec![0, 1]);
        assert_eq!(cold_idr.dropped, 0);
        assert_eq!(cold_idr.supersede_below_stream_id, None);
        assert_eq!(buf.wake_deadline(), None);

        // Host capture skips frames (pkt.header.seq jumps 1 -> 6) over contiguous QUIC stream_idx 2.
        let after_skip = buf.push(mk_pkt(6, false), 2, 11, t0 + Duration::from_millis(20));
        assert_eq!(after_skip.ready.len(), 1);
        assert_eq!(after_skip.ready[0].header.seq, 6);
        assert_eq!(after_skip.dropped, 0);
        assert_eq!(buf.wake_deadline(), None);
    }

    #[test]
    fn video_reorder_buffer_caps_pending_while_awaiting_pli_idr() {
        let t0 = Instant::now();
        let mut buf = VideoReorderBuffer::new(Duration::from_millis(500));
        let start = buf.push(mk_pkt(0, true), 0, 3, t0);
        assert_eq!(start.ready.len(), 1);
        assert!(buf.pending.is_empty());
        assert!(!buf.is_recovering());

        let o2 = buf.push(mk_pkt(2, false), 2, 11, t0 + Duration::from_millis(10));
        assert!(o2.ready.is_empty());
        assert_eq!(buf.pending.len(), 1);
        assert!(!buf.is_recovering());
        assert!(buf.poll_stall(t0 + Duration::from_millis(510)).request_keyframe);
        assert!(buf.is_recovering());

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
        buf.accepted_idr(idr_idx, t0 + Duration::from_millis(540));
        assert_eq!(rec.ready.len(), 1);
        assert_eq!(rec.ready[0].header.seq, idr_idx);
        assert_eq!(rec.supersede_below_stream_id, Some(idr_sid));
        assert!(buf.pending.is_empty());
        assert!(!buf.is_recovering());
    }
}

#[test]
fn recovery_phase_structure() {
    fn production(src:&str) -> String {
        src.split("#[cfg(test)]").next().unwrap().lines()
            .map(|line|line.split("//").next().unwrap()).collect::<Vec<_>>().join("\n")
    }
    let reorder = production(include_str!("reorder.rs"));
    assert!(reorder.contains("enum RecoveryPhase"));
    assert!(!reorder.contains("MAX_PLI_ATTEMPTS"));
    let fields = reorder.split_once("struct VideoReorderBuffer {").unwrap().1
        .split_once('}').unwrap().0;
    assert!(fields.contains("recovery: RecoveryPhase"));
    for field in ["last_pli_at:", "pli_attempts:", "failure_since_pli:", "gap_deadline:", "read_deadline:"] {
        assert!(!fields.contains(field), "flat recovery field {field}");
    }
    assert!(fields.lines().filter(|line| line.contains(':')).count() <= 10);
}

#[test]
fn recovery_manual_entry_points() {
    let android = include_str!("../../../android/app/src/main/kotlin/com/localdesk/android/LocalDeskViewModel.kt");
    let ffi = include_str!("../../localdesk-ffi/src/session.rs");
    let app = include_str!("../../localdesk-web/assets/app.js");
    let decoder = include_str!("../../localdesk-web/assets/decoder.js");
    let desktop = include_str!("../../localdesk-app/src/viewer/session.rs");
    assert!(!android.contains("post { refreshFrame() }"));
    assert_eq!(android.matches(".requestKeyframe(").count(), 1);
    assert_eq!(ffi.matches(".request_keyframe(").count(), 1);
    assert!(!decoder.contains("requestKeyframe"));
    assert_eq!(app.matches("requestKeyframe").count(), 2);
    assert!(!desktop.contains("PliRequest::"));
    let engine = include_str!("engine.rs");
    assert_eq!(engine.matches("PliRequest::User").count(), 1);
    assert!(!include_str!("receive.rs").contains("PliRequest::User"));
    let input = include_str!("../../localdesk-web/src/bridge/input.rs");
    assert_eq!(input.matches(".request_keyframe(").count(), 1);
    assert!(input.contains("handle.request_recovery(seq)"));
    assert!(app.contains("after_seq: seq?.toString()"));
    assert!(android.contains("client.ffi.requestRecovery(seq)"));
    let codec = include_str!("../../../android/app/src/main/kotlin/com/localdesk/android/video/VideoDecoderEngine.kt");
    for legacy in ["requestIfDue", "lastRequest", "requestKeyframe", "250_000_000"] {
        assert!(!codec.contains(legacy), "Android decoder retained {legacy}");
    }
}
