use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use localdesk_core::EncodedPacket;

pub(super) const MAX_CONCURRENT_VIDEO_RECV: usize = 3;
const MAX_REORDER_QUEUE: usize = 4;
pub(super) const VIDEO_STALL_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug)]
pub(crate) struct ReorderOutput {
    pub(crate) ready: Vec<EncodedPacket>,
    pub(crate) dropped: u64,
    pub(crate) supersede_below_stream_id: Option<u64>,
}

/// Short-window sequence reorder buffer for concurrent QUIC unidirectional frame streams.
///
/// Recovers brief out-of-order P-frame completions without requesting an IDR, triggers
/// a single PLI when a head-of-line gap persists past `stall_timeout`, and lets any newer
/// IDR supersede stalled older streams immediately.
#[derive(Debug)]
pub(crate) struct VideoReorderBuffer {
    awaiting_first_keyframe: bool,
    next_expected: Option<u64>,
    pending: BTreeMap<u64, (EncodedPacket, u64)>,
    stall_timeout: Duration,
    stall_since: Option<Instant>,
    pli_sent_for_stall: bool,
}

impl VideoReorderBuffer {
    pub(crate) fn new(stall_timeout: Duration) -> Self {
        Self {
            awaiting_first_keyframe: true,
            next_expected: None,
            pending: BTreeMap::new(),
            stall_timeout,
            stall_since: None,
            pli_sent_for_stall: false,
        }
    }

    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub(crate) fn pli_sent(&self) -> bool {
        self.pli_sent_for_stall
    }

    pub(crate) fn stall_deadline(&self) -> Option<Instant> {
        if self.pli_sent_for_stall || self.pending.is_empty() {
            return None;
        }
        self.stall_since.map(|since| since + self.stall_timeout)
    }

    pub(crate) fn poll_stall_pli(&mut self, now: Instant) -> bool {
        if !self.pli_sent_for_stall
            && !self.pending.is_empty()
            && self
                .stall_since
                .is_some_and(|since| now.duration_since(since) >= self.stall_timeout)
        {
            self.pli_sent_for_stall = true;
            true
        } else {
            false
        }
    }

    fn drain_contiguous_from(&mut self, mut start_idx: u64, out: &mut Vec<EncodedPacket>) -> u64 {
        while let Some((pkt, _)) = self.pending.remove(&start_idx) {
            out.push(pkt);
            start_idx = start_idx.saturating_add(1);
        }
        start_idx
    }

    fn refresh_stall_state(&mut self, now: Instant) {
        if self.pending.is_empty() {
            self.stall_since = None;
            self.pli_sent_for_stall = false;
        } else {
            self.stall_since = Some(now);
            self.pli_sent_for_stall = false;
        }
    }

    pub(crate) fn push(
        &mut self,
        pkt: EncodedPacket,
        stream_idx: u64,
        stream_id: u64,
        now: Instant,
    ) -> ReorderOutput {
        let is_keyframe = pkt.header.is_keyframe;

        if self.awaiting_first_keyframe {
            if is_keyframe {
                let mut dropped = 0u64;
                self.pending.retain(|&k, _| {
                    if k > stream_idx {
                        true
                    } else {
                        dropped = dropped.saturating_add(1);
                        false
                    }
                });
                let mut ready = vec![pkt];
                let next = self.drain_contiguous_from(stream_idx.saturating_add(1), &mut ready);
                self.awaiting_first_keyframe = false;
                self.next_expected = Some(next);
                self.refresh_stall_state(now);
                return ReorderOutput {
                    ready,
                    dropped,
                    supersede_below_stream_id: (stream_idx > 0).then_some(stream_id),
                };
            }

            if self.pending.contains_key(&stream_idx) {
                return ReorderOutput {
                    ready: Vec::new(),
                    dropped: 1,
                    supersede_below_stream_id: None,
                };
            }

            self.pending.insert(stream_idx, (pkt, stream_id));
            if self.stall_since.is_none() {
                self.stall_since = Some(now);
                self.pli_sent_for_stall = false;
            }
            let mut dropped = 0u64;
            while self.pending.len() > MAX_REORDER_QUEUE {
                if self.pending.pop_first().is_some() {
                    dropped = dropped.saturating_add(1);
                }
            }
            return ReorderOutput {
                ready: Vec::new(),
                dropped,
                supersede_below_stream_id: None,
            };
        }

        let Some(expected) = self.next_expected else {
            self.next_expected = Some(stream_idx.saturating_add(1));
            return ReorderOutput {
                ready: vec![pkt],
                dropped: 0,
                supersede_below_stream_id: None,
            };
        };

        if stream_idx < expected {
            return ReorderOutput {
                ready: Vec::new(),
                dropped: 1,
                supersede_below_stream_id: None,
            };
        }

        if is_keyframe {
            let skipped = stream_idx.saturating_sub(expected);
            self.pending.retain(|&k, _| k > stream_idx);
            let mut ready = vec![pkt];
            let next = self.drain_contiguous_from(stream_idx.saturating_add(1), &mut ready);
            self.next_expected = Some(next);
            self.refresh_stall_state(now);
            return ReorderOutput {
                ready,
                dropped: skipped,
                supersede_below_stream_id: Some(stream_id),
            };
        }

        if stream_idx == expected {
            let mut ready = vec![pkt];
            let next = self.drain_contiguous_from(stream_idx.saturating_add(1), &mut ready);
            self.next_expected = Some(next);
            self.refresh_stall_state(now);
            return ReorderOutput {
                ready,
                dropped: 0,
                supersede_below_stream_id: None,
            };
        }

        if self.pending.contains_key(&stream_idx) {
            return ReorderOutput {
                ready: Vec::new(),
                dropped: 1,
                supersede_below_stream_id: None,
            };
        }

        self.pending.insert(stream_idx, (pkt, stream_id));
        if self.stall_since.is_none() {
            self.stall_since = Some(now);
            self.pli_sent_for_stall = false;
        }

        if self.pli_sent_for_stall {
            let mut dropped = 0u64;
            while self.pending.len() > MAX_REORDER_QUEUE {
                if self.pending.pop_first().is_some() {
                    dropped = dropped.saturating_add(1);
                }
            }
            return ReorderOutput {
                ready: Vec::new(),
                dropped,
                supersede_below_stream_id: None,
            };
        }

        if self.pending.len() >= MAX_REORDER_QUEUE {
            if let Some(&min_idx) = self.pending.keys().next() {
                let skipped = min_idx.saturating_sub(expected);
                let mut ready = Vec::new();
                let next = self.drain_contiguous_from(min_idx, &mut ready);
                self.next_expected = Some(next);
                self.refresh_stall_state(now);
                return ReorderOutput {
                    ready,
                    dropped: skipped,
                    supersede_below_stream_id: None,
                };
            }
        }

        ReorderOutput {
            ready: Vec::new(),
            dropped: 0,
            supersede_below_stream_id: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_proto::{ChromaFormat, FrameTimestamps, VideoCodec};

    #[test]
    fn video_reorder_buffer_recovers_out_of_order_p_frames_and_supersedes_on_idr() {
        let mk_pkt = |seq: u64, is_keyframe: bool| EncodedPacket {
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
        };

        let t0 = Instant::now();
        let mut buf = VideoReorderBuffer::new(Duration::from_millis(120));

        // In-order start.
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
        assert!(!buf.poll_stall_pli(t0 + Duration::from_millis(50)));

        // Missing P-frame on stream_idx 11 arrives -> flushes 11 then 12 in order and clears stall.
        let o11 = buf.push(mk_pkt(11, false), 11, 44, t0 + Duration::from_millis(12));
        let ready_seqs: Vec<u64> = o11.ready.iter().map(|p| p.header.seq).collect();
        assert_eq!(ready_seqs, vec![11, 12]);
        assert_eq!(o11.dropped, 0);
        assert_eq!(buf.stall_deadline(), None);
        assert!(!buf.poll_stall_pli(t0 + Duration::from_millis(300)));

        // Simulate persistent loss on stream_idx 13 while 14 arrives -> triggers PLI at 120ms once.
        let t_gap = t0 + Duration::from_millis(20);
        let o14 = buf.push(mk_pkt(14, false), 14, 56, t_gap);
        assert!(o14.ready.is_empty());
        assert!(!buf.poll_stall_pli(t_gap + Duration::from_millis(119)));
        assert!(buf.poll_stall_pli(t_gap + Duration::from_millis(120)));
        assert!(!buf.poll_stall_pli(t_gap + Duration::from_millis(200)));

        // IDR stream_idx 16 arrives on stream_id 64 -> supersedes 13, 14, 15 and cancels < 64.
        let o16 = buf.push(mk_pkt(16, true), 16, 64, t_gap + Duration::from_millis(130));
        assert_eq!(o16.ready.len(), 1);
        assert_eq!(o16.ready[0].header.seq, 16);
        assert_eq!(o16.dropped, 3);
        assert_eq!(o16.supersede_below_stream_id, Some(64));
        assert_eq!(buf.stall_deadline(), None);
    }

    #[test]
    fn video_reorder_buffer_holds_cold_start_p_frame_until_idr_and_ignores_capture_seq_skips() {
        let mk_pkt = |seq: u64, is_keyframe: bool| EncodedPacket {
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
            payload: vec![0xBBu8].into(),
        };

        let t0 = Instant::now();
        let mut buf = VideoReorderBuffer::new(Duration::from_millis(300));

        // Cold-start race: smaller P-frame on stream_idx 1 finishes before large IDR on stream_idx 0.
        let early_p = buf.push(mk_pkt(1, false), 1, 7, t0);
        assert!(early_p.ready.is_empty());
        assert_eq!(early_p.dropped, 0);
        assert!(buf.stall_deadline().is_some());

        // Cold-start IDR arrives on stream_idx 0 -> flushes IDR(0) then P(1) without decoder error.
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
        let mk_pkt = |seq: u64, is_keyframe: bool| EncodedPacket {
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
            payload: vec![0xCCu8].into(),
        };

        let t0 = Instant::now();
        let mut buf = VideoReorderBuffer::new(Duration::from_millis(500));
        let start = buf.push(mk_pkt(0, true), 0, 3, t0);
        assert_eq!(start.ready.len(), 1);
        assert_eq!(buf.pending_len(), 0);
        assert!(!buf.pli_sent());

        // Stream 1 stalls; stream 2 arrives and arms stall timer.
        let o2 = buf.push(mk_pkt(2, false), 2, 11, t0 + Duration::from_millis(10));
        assert!(o2.ready.is_empty());
        assert_eq!(buf.pending_len(), 1);
        assert!(!buf.pli_sent());
        assert!(buf.poll_stall_pli(t0 + Duration::from_millis(510)));
        assert!(buf.pli_sent());

        // Once PLI has fired, pushing > MAX_REORDER_QUEUE P-frames must NOT emit orphaned P-frames;
        // it must keep pending_len() bounded at MAX_REORDER_QUEUE until recovery IDR arrives.
        let mut total_dropped = 0u64;
        for idx in 3..=(MAX_REORDER_QUEUE as u64 + 4) {
            let out = buf.push(
                mk_pkt(idx, false),
                idx,
                3 + idx * 4,
                t0 + Duration::from_millis(520 + idx),
            );
            assert!(out.ready.is_empty());
            assert!(buf.pending_len() <= MAX_REORDER_QUEUE);
            total_dropped += out.dropped;
        }
        assert_eq!(buf.pending_len(), MAX_REORDER_QUEUE);
        assert!(total_dropped > 0);

        // Recovery IDR arrives -> supersedes all older streams cleanly and resets pli_sent.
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
        assert_eq!(buf.pending_len(), 0);
        assert!(!buf.pli_sent());
    }
}
