use super::*;
use crate::wire::{GateResult,KeyframeGate};
use localdesk_core::EncodedPacket;
use localdesk_session::{PacketConsumeOutcome,VideoPacketSink};
use std::collections::VecDeque;
use tokio::sync::Notify;

const CAPACITY: usize = 4;

// Queue and gate share one critical section: a reset cannot race a pending
// enqueue, and a configuration is always retired with its associated IDR.
#[derive(Default)]
struct Pending {
    gate: KeyframeGate,
    frames: VecDeque<GateResult>,
}

#[derive(Default)]
pub(super) struct VideoQueue {
    pending: Mutex<Pending>,
    ready: Notify,
}

impl VideoQueue {
    pub fn invalidate(&self) {
        let mut queue = lock_unpoison(&self.pending);
        queue.frames.clear();
        queue.gate.invalidate();
    }

    pub async fn next(&self) -> GateResult {
        loop {
            if let Some(item) = lock_unpoison(&self.pending).frames.pop_front() {
                return item;
            }
            self.ready.notified().await;
        }
    }
}

pub(super) struct VideoSink {
    pub video_tx: Arc<VideoQueue>,
    pub avcc: bool,
    pub intra_refresh: bool,
}

impl VideoPacketSink for VideoSink {
    fn on_stream_reset(&mut self, generation:u64, _: &WelcomeInfo) {
        let mut queue = lock_unpoison(&self.video_tx.pending);
        queue.frames.clear();
        queue.gate.reset(generation);
    }

    async fn on_packet(&mut self, _:u64, packet:EncodedPacket) -> PacketConsumeOutcome {
        let mut queue = lock_unpoison(&self.video_tx.pending);
        if queue.frames.len() == CAPACITY {
            queue.frames.clear();
            queue.gate.invalidate();
            return PacketConsumeOutcome::NeedsRecovery;
        }
        match queue.gate.accept(&packet,self.avcc,self.intra_refresh) {
            Ok(Some(item)) => {
                queue.frames.push_back(item);
                self.video_tx.ready.notify_one();
                PacketConsumeOutcome::Consumed
            }
            _ => {
                queue.gate.invalidate();
                PacketConsumeOutcome::NeedsRecovery
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_proto::{VideoCodec,ChromaFormat,VideoFrameHeader};
    use PacketConsumeOutcome::{Consumed,NeedsRecovery};

    fn packet(key:bool,inline:bool,width:u32) -> EncodedPacket {
        let mut data = Vec::new();
        if inline { data.extend([0,0,1,103,100,0,42,0,0,1,104,1]); }
        data.extend([0,0,1,if key {101} else {65},3]);
        EncodedPacket { header: VideoFrameHeader {seq:1,width,height:720,
            codec:VideoCodec::H264,chroma:ChromaFormat::Yuv420,is_keyframe:key,
            timestamps:Default::default(),payload_len:data.len() as u32},payload:data.into() }
    }

    #[tokio::test]
    async fn n7_overflow_and_reset() {
        let q = Arc::new(VideoQueue::default());
        let mut sink = VideoSink {video_tx:q.clone(),avcc:false,intra_refresh:false};
        for p in [packet(false,false,1280),packet(true,false,1280)] {
            assert!(matches!(sink.on_packet(1,p).await,NeedsRecovery));
        }
        assert!(lock_unpoison(&q.pending).frames.is_empty());
        assert!(matches!(sink.on_packet(1,packet(true,true,1280)).await,Consumed));
        assert_eq!(q.next().await.config.unwrap().width,1280);
        for _ in 0..4 {
            assert!(matches!(sink.on_packet(1,packet(false,false,1280)).await,Consumed));
        }
        assert!(matches!(sink.on_packet(1,packet(false,false,1280)).await,NeedsRecovery));
        assert!(lock_unpoison(&q.pending).frames.is_empty());
        assert!(matches!(sink.on_packet(1,packet(false,false,1280)).await,NeedsRecovery));
        for width in [1280,1920] {
            assert!(matches!(sink.on_packet(1,packet(true,true,width)).await,Consumed));
            assert_eq!(q.next().await.config.unwrap().width,width);
        }
        q.invalidate();
        assert!(matches!(sink.on_packet(1,packet(false,false,1920)).await,NeedsRecovery));
    }
}

#[cfg(test)]
#[path = "../../../recovery_sim.rs"]
mod recovery_sim;

#[cfg(test)]
impl recovery_sim::Consumer for VideoSink {
    fn create() -> Self {
        Self { video_tx: Arc::default(), avcc: false, intra_refresh: false }
    }

    fn pop(&self) -> Option<(u64, bool)> {
        lock_unpoison(&self.video_tx.pending).frames.pop_front().map(|picture| {
            let (header, _) = crate::wire::WireHeader::decode(&picture.frame).unwrap();
            (header.seq, picture.config.is_some())
        })
    }
}

#[test]
fn recovery_simulation() {
    recovery_sim::campaign::<VideoSink>();
}

#[tokio::test]
async fn mailbox_release_bursts() { recovery_sim::release_bursts::<VideoSink>().await; }
#[tokio::test]
async fn mailbox_same_config() { recovery_sim::configs::<VideoSink>(true,false,false).await; }
#[tokio::test]
async fn mailbox_pending_config() { recovery_sim::configs::<VideoSink>(false,false,false).await; }
#[tokio::test]
async fn mailbox_changed_config() { recovery_sim::configs::<VideoSink>(true,true,false).await; }
#[tokio::test]
async fn mailbox_overflow_idr() { recovery_sim::configs::<VideoSink>(true,false,true).await; }
