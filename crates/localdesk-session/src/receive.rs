//! Sans-I/O receive policy. The caller owns read tasks and the consumer.
//! Feed each delivery's result back before polling for the next action.
use crate::{
    reorder::{VideoReorderBuffer, VIDEO_STALL_TIMEOUT},
    PacketConsumeOutcome,
};
use localdesk_core::EncodedPacket;
use localdesk_proto::ControlMsg;
use localdesk_transport::pli::PliRequest;
use std::time::Instant;

#[derive(Clone, Copy)]
pub struct Receipt {
    index: u64,
    idr_seq: Option<u64>,
}

#[derive(Default)]
pub struct Deliveries {
    pub cancel_below: Option<u64>,
    pub dropped: u64,
    first: u64,
    packets: Vec<EncodedPacket>,
}

impl Deliveries {
    /// Preserve the reorder release boundary even for sinks consuming one packet at a time.
    pub fn for_sink<S: crate::VideoPacketSink>(
        self,
        sink: &mut S,
    ) -> impl Iterator<Item = (Receipt, EncodedPacket)> {
        if !self.packets.is_empty() {
            sink.begin_batch(&self.packets);
        }
        self.packets()
    }

    pub fn packets(self) -> impl Iterator<Item = (Receipt, EncodedPacket)> {
        let first = self.first;
        self.packets
            .into_iter()
            .enumerate()
            .map(move |(offset, p)| {
                let idr_seq = p.header.is_keyframe.then_some(p.header.seq);
                (
                    Receipt {
                        index: first + offset as u64,
                        idr_seq,
                    },
                    p,
                )
            })
    }
}

/// Automatic requests have no way to select a user bypass.
#[derive(Debug, PartialEq)]
pub struct Repair {
    after: Option<u64>,
    pub consumer: bool,
    backoff: bool,
}

impl Repair {
    pub fn message(&self) -> ControlMsg {
        self.after
            .map_or(PliRequest::ReorderStall, PliRequest::FailedStream)
            .message()
    }
}

pub struct Timeout {
    pub cancel_oldest: bool,
    pub request: Option<Repair>,
}

pub struct VideoReceiver {
    reorder: VideoReorderBuffer,
    min_idr_stream_id: u64,
    last_open: Option<(u64, u64)>,
    delivered: Option<u64>,
    accepted_idr_seq: Option<u64>,
    paused: bool,
}

impl Default for VideoReceiver {
    fn default() -> Self {
        Self {
            reorder: VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT),
            min_idr_stream_id: 0,
            last_open: None,
            delivered: None,
            accepted_idr_seq: None,
            paused: false,
        }
    }
}

impl VideoReceiver {
    pub fn plan(&mut self, reading: usize, now: Instant) -> (bool, Option<Instant>) {
        self.reorder
            .receive_plan(if self.paused { 0 } else { reading }, now)
    }

    pub fn accept(&mut self, sid: u64, index: u64) -> bool {
        if sid < self.min_idr_stream_id {
            return false;
        }
        self.last_open = Some((sid, index));
        !self.paused
    }

    pub fn failed(&mut self, sid: u64, index: u64, now: Instant) {
        if !self.paused && sid >= self.min_idr_stream_id {
            self.reorder.read_failed(index, now);
        }
    }

    pub fn complete(
        &mut self,
        sid: u64,
        index: u64,
        packet: EncodedPacket,
        now: Instant,
    ) -> Deliveries {
        if self.paused || sid < self.min_idr_stream_id {
            return Deliveries::default();
        }
        let out = self.reorder.push(packet, index, sid, now);
        if let Some(idr) = out.supersede_below_stream_id {
            self.min_idr_stream_id = idr;
        }
        Deliveries {
            first: index,
            dropped: out.dropped,
            cancel_below: out.supersede_below_stream_id,
            packets: out.ready,
        }
    }

    pub fn feedback(
        &mut self,
        receipt: Receipt,
        result: PacketConsumeOutcome,
        now: Instant,
    ) -> bool {
        self.delivered = Some(receipt.index);
        match result {
            PacketConsumeOutcome::Stop => return false,
            PacketConsumeOutcome::Consumed => {
                if let Some(seq) = receipt.idr_seq {
                    self.accepted_idr_seq = Some(seq);
                    self.reorder.accepted_idr(receipt.index, now);
                }
            }
            PacketConsumeOutcome::NeedsRecovery => self.consumer_lost(None, now),
        }
        true
    }

    pub fn consumer_lost(&mut self, after_seq: Option<u64>, now: Instant) {
        if self.paused
            || self
                .accepted_idr_seq
                .zip(after_seq)
                .is_some_and(|(idr, seq)| idr > seq)
        {
            return;
        }
        // Capture seq can jump. Only QUIC indexes are comparable at the host.
        self.reorder.consumer_lost(self.delivered.unwrap_or(0), now);
    }

    /// Returns the cancellation boundary for pre-pause reads, including
    /// those racing completion. A collapsed pause/resume still invalidates them.
    pub fn streaming(&mut self, paused: bool, now: Instant) -> u64 {
        self.paused = paused;
        self.reorder = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        if let Some((sid, index)) = self.last_open {
            self.min_idr_stream_id = sid.saturating_add(1);
            self.delivered = Some(index);
        }
        if !paused {
            self.consumer_lost(None, now);
        }
        self.min_idr_stream_id
    }

    pub fn timeout(&mut self, now: Instant) -> Timeout {
        let action = self.reorder.poll_stall(now);
        Timeout {
            cancel_oldest: action.cancel_oldest,
            request: action.request_keyframe.then(|| Repair {
                after: action.failed_stream,
                backoff: action.is_backoff,
                consumer: self.reorder.consumer_demand(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PacketConsumeOutcome::{Consumed, NeedsRecovery};
    use std::time::Duration;

    #[test]
    fn automatic_repair_never_uses_manual_admission() {
        for (after, expected) in [(Some(7), "failed video stream 7"), (None, "video reorder stall")] {
            for consumer in [false, true] {
                let repair = Repair { after, consumer, backoff: after.is_none() };
                let ControlMsg::RequestKeyframe { reason } = repair.message() else {
                    panic!("missing repair");
                };
                assert_eq!(reason, expected);
            }
        }
    }

    #[test]
    fn recovery_requires_newer_accepted_idr() {
        let mut rx = VideoReceiver::default();
        let now = Instant::now();
        rx.failed(23, 5, now);
        let request = rx.timeout(now).request.unwrap();
        assert_eq!(request.after, Some(5));
        assert!(!request.consumer);
        rx.feedback(
            Receipt {
                index: 3,
                idr_seq: Some(3000),
            },
            Consumed,
            now,
        );
        let retry = now + Duration::from_millis(500);
        assert_eq!(rx.plan(0, now).1, Some(retry));
        rx.feedback(
            Receipt {
                index: 6,
                idr_seq: Some(3010),
            },
            NeedsRecovery,
            now,
        );
        assert_eq!(rx.plan(0, now).1, Some(retry));
        let probe = rx.timeout(retry).request.unwrap();
        assert!(probe.consumer && probe.after.is_none());
        rx.feedback(
            Receipt {
                index: 7,
                idr_seq: Some(4000),
            },
            Consumed,
            retry,
        );
        rx.consumer_lost(Some(3010), retry);
        assert_eq!(rx.plan(0, retry).1, None);
        rx.consumer_lost(Some(4000), retry);
        assert_eq!(rx.timeout(retry).request.unwrap().after, Some(7));
    }

    #[test]
    fn recovery_pause_invalidates_reads_and_rearms_after_resume() {
        let now = Instant::now();
        let mut rx = VideoReceiver::default();
        assert!(rx.accept(43, 10));
        rx.failed(43, 10, now);
        assert_eq!(rx.streaming(true, now), 44);
        assert!(!rx.accept(47, 11));
        rx.consumer_lost(None, now);
        assert_eq!(rx.plan(1, now).1, None);
        assert_eq!(rx.streaming(false, now), 48);
        rx.failed(43, 10, now);
        assert_eq!(rx.timeout(now).request.unwrap().after, Some(11));
    }
}
