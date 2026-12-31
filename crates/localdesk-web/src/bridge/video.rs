use super::*;
use crate::wire::{encode_wire, VideoConfig};
use localdesk_core::EncodedPacket;
use localdesk_proto::{bitstream::AnnexBFrame, ChromaFormat, VideoCodec};
use localdesk_session::mailbox::{Format, Sink};

pub(super) struct WebFormat {
    pub avcc: bool,
    pub intra_refresh: bool,
}
pub(super) type VideoSink = Sink<WebFormat>;
impl Format for WebFormat {
    type Frame = Vec<u8>;
    type Event = Frame;
    type Reset = std::convert::Infallible;
    // Annex B omits the description on the wire, but SPS/PPS still
    // participate in configuration identity even at the same level.
    type Config = (VideoConfig, Vec<u8>);
    fn reset(&self, _: u64, _: &WelcomeInfo) -> Option<Self::Reset> {
        None
    }
    fn bytes(frame: &Self::Frame) -> usize {
        frame.capacity()
    }
    fn frame(&self, _: u64, p: &EncodedPacket, parsed: &AnnexBFrame<'_>) -> Result<Vec<u8>> {
        if p.header.codec != VideoCodec::H264 {
            bail!("WebCodecs gateway only accepts H264")
        }
        encode_wire(p, self.avcc, parsed)
    }
    fn config(
        &self,
        generation: u64,
        p: &EncodedPacket,
        _: &AnnexBFrame<'_>,
        codec: String,
        description: Vec<u8>,
    ) -> Self::Config {
        (
            VideoConfig {
                kind: "video_config",
                generation,
                codec,
                width: p.header.width,
                height: p.header.height,
                chroma: if p.header.chroma == ChromaFormat::Yuv420 {
                    "4:2:0"
                } else {
                    "4:4:4"
                },
                intra_refresh: self.intra_refresh,
                encapsulation: if self.avcc { "avcc" } else { "annexb" },
                description_b64: self.avcc.then(|| STANDARD.encode(&description)),
            },
            description,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_proto::{ChromaFormat, VideoCodec, VideoFrameHeader};
    use localdesk_session::PacketConsumeOutcome::{Consumed, NeedsRecovery};
    use localdesk_session::VideoPacketSink;

    fn packet(key: bool, inline: bool, width: u32) -> EncodedPacket {
        let mut data = Vec::new();
        if inline {
            data.extend([0, 0, 1, 103, 100, 0, 42, 0xac, 0xd9, 0, 0, 1, 104, 1]);
        }
        data.extend([0, 0, 1, if key { 101 } else { 65 }, 3]);
        EncodedPacket {
            header: VideoFrameHeader {
                seq: 1,
                width,
                height: 720,
                codec: VideoCodec::H264,
                chroma: ChromaFormat::Yuv420,
                is_keyframe: key,
                timestamps: Default::default(),
                payload_len: data.len() as u32,
            },
            payload: data.into(),
        }
    }

    #[tokio::test]
    async fn n7_overflow_and_reset() {
        let mut sink = <VideoSink as recovery_sim::Consumer>::create();
        let q = sink.mailbox.clone();
        let next = || match q.try_next() {
            Some(Delivery::Video(Video::Picture(config, _))) => config.map(|c| c.0.width),
            _ => panic!("expected frame"),
        };
        for p in [packet(false, false, 1280), packet(true, false, 1280)] {
            assert!(matches!(sink.on_packet(1, p).await, NeedsRecovery));
        }
        assert!(q.try_next().is_none());
        assert!(matches!(
            sink.on_packet(1, packet(true, true, 1280)).await,
            Consumed
        ));
        assert_eq!(next(), Some(1280));
        for _ in 0..4 {
            assert!(matches!(
                sink.on_packet(1, packet(false, false, 1280)).await,
                Consumed
            ));
        }
        assert!(matches!(
            sink.on_packet(1, packet(false, false, 1280)).await,
            NeedsRecovery
        ));
        assert!(q.try_next().is_none());
        assert!(matches!(
            sink.on_packet(1, packet(false, false, 1280)).await,
            NeedsRecovery
        ));
        for width in [1280, 1920] {
            assert!(matches!(
                sink.on_packet(1, packet(true, true, width)).await,
                Consumed
            ));
            assert_eq!(next(), (width != 1280).then_some(width));
        }
        q.reconfigure();
        assert!(matches!(
            sink.on_packet(1, packet(false, false, 1920)).await,
            NeedsRecovery
        ));
        assert!(matches!(
            sink.on_packet(1, packet(true, true, 1920)).await,
            Consumed
        ));
        assert_eq!(next(), Some(1920));
        assert!(matches!(
            sink.on_packet(1, packet(true, true, 1920)).await,
            Consumed
        ));
        assert_eq!(next(), None);
        let mut changed = packet(true, true, 1920);
        let mut data = changed.payload.to_vec();
        data[8] ^= 1;
        changed.payload = data.into();
        changed.header.payload_len = changed.payload.len() as u32;
        assert!(matches!(sink.on_packet(1, changed).await, Consumed));
        assert_eq!(next(), Some(1920));
    }
}

#[cfg(test)]
#[path = "../../../recovery_sim.rs"]
mod recovery_sim;

#[cfg(test)]
impl recovery_sim::Consumer for VideoSink {
    fn create() -> Self {
        recovery_sim::connected(
            WebFormat {
                avcc: false,
                intra_refresh: false,
            },
            text(json!({"type":"welcome"})),
        )
    }

    fn pop(&self) -> Option<(u64, bool)> {
        let Delivery::Video(Video::Picture(config, frame)) = self.mailbox.try_next()? else {
            panic!("expected picture")
        };
        let (h, _) = crate::wire::WireHeader::decode(&frame).unwrap();
        Some((h.seq, config.is_some()))
    }
}

#[test]
fn recovery_simulation() {
    recovery_sim::campaign::<VideoSink>();
}

#[tokio::test]
async fn mailbox_release_bursts() {
    recovery_sim::release_bursts::<VideoSink>().await;
}
#[tokio::test]
async fn mailbox_same_config() {
    recovery_sim::configs::<VideoSink>(true, false, false).await;
}
#[tokio::test]
async fn mailbox_pending_config() {
    recovery_sim::configs::<VideoSink>(false, false, false).await;
}
#[tokio::test]
async fn mailbox_changed_config() {
    recovery_sim::configs::<VideoSink>(true, true, false).await;
}
#[tokio::test]
async fn mailbox_overflow_idr() {
    recovery_sim::configs::<VideoSink>(true, false, true).await;
}
