use crate::types::*;
use localdesk_core::EncodedPacket;
use localdesk_proto::bitstream::AnnexBFrame;
use localdesk_session::{
    mailbox::{Format, Mailbox, Sink, Slot},
    state::{lock_unpoison, SessionState},
    SessionEvent, SessionEventSink, WelcomeInfo,
};
use std::sync::{Arc, Mutex};

#[uniffi::export(callback_interface)]
pub trait FfiSessionConsumer: Send + Sync {
    fn on_stream_reset(&self, reset: FfiStreamReset);
    fn on_video_config(&self, config: FfiVideoConfig);
    fn on_frame(&self, frame: FfiEncodedFrame);
    fn on_event(&self, event: FfiSessionEvent);
}

pub(crate) type FfiMailbox = Mailbox<FfiEncapsulation>;
pub(crate) type FfiVideoSink = Sink<FfiEncapsulation>;
pub(crate) type Flush = Arc<Mutex<Option<(u64, std::sync::mpsc::Sender<()>)>>>;

impl Format for FfiEncapsulation {
    type Event = FfiSessionEvent;
    type Config = FfiVideoConfig;
    type Frame = FfiEncodedFrame;
    type Reset = FfiStreamReset;
    fn reset(&self, generation: u64, info: &WelcomeInfo) -> Option<Self::Reset> {
        Some(FfiStreamReset {
            generation,
            codec: info.host_codec.into(),
            chroma: info.stream_chroma.into(),
            width: info.stream_w,
            height: info.stream_h,
            intra_refresh: false,
            encoder_label: info.encoder_label.clone(),
        })
    }
    fn config(
        &self,
        generation: u64,
        p: &EncodedPacket,
        parsed: &AnnexBFrame<'_>,
        codec_string: String,
        description: Vec<u8>,
    ) -> Self::Config {
        let h = p.header;
        FfiVideoConfig {
            generation,
            codec: h.codec.into(),
            chroma: h.chroma.into(),
            width: h.width,
            height: h.height,
            intra_refresh: false,
            encapsulation: *self,
            codec_string,
            description,
            parameter_sets: parsed.parameter_sets().into(),
        }
    }
    fn bytes(frame: &Self::Frame) -> usize {
        frame.payload.capacity()
    }
    fn frame(
        &self,
        generation: u64,
        p: &EncodedPacket,
        parsed: &AnnexBFrame<'_>,
    ) -> anyhow::Result<Self::Frame> {
        let h = p.header;
        let payload = match self {
            Self::AnnexB => p.payload.to_vec(),
            Self::LengthPrefixed => parsed
                .to_length_prefixed(true, 4)?
                .into_boxed_slice()
                .into_vec(),
        };
        Ok(FfiEncodedFrame {
            generation,
            seq: h.seq,
            width: h.width,
            height: h.height,
            codec: h.codec.into(),
            chroma: h.chroma.into(),
            is_keyframe: h.is_keyframe,
            capture_us: h.timestamps.capture_us,
            payload,
        })
    }
}

pub(crate) struct EventSink {
    pub mailbox: Arc<FfiMailbox>,
    pub flush: Flush,
    pub versions: Mutex<(u64, u64)>,
    pub state: Arc<SessionState>,
}
impl SessionEventSink for EventSink {
    fn on_event(&self, event: SessionEvent) {
        use FfiSessionEvent as Out;
        let (slot, output) = match event {
            SessionEvent::Ended(_) => return, // Only the supervisor decides retry vs terminal.
            SessionEvent::HostStatus { locked, can_unlock } => {
                (Slot::Status, Out::HostStatus { locked, can_unlock })
            }
            SessionEvent::Monitors {
                active_index,
                monitors,
            } => (
                Slot::Monitors,
                Out::Monitors {
                    active_index,
                    monitors: monitors
                        .into_iter()
                        .map(|m| FfiMonitorInfo {
                            index: m.index,
                            name: m.name,
                            width: m.width,
                            height: m.height,
                            is_primary: m.is_primary,
                        })
                        .collect(),
                },
            ),
            SessionEvent::ClipboardText => {
                let Some(text) = lock_unpoison(&self.state.clipboard.incoming_clip).take() else {
                    return;
                };
                (Slot::Text, Out::ClipboardText { text })
            }
            SessionEvent::Pong(client_us) => {
                let mut flush = lock_unpoison(&self.flush);
                if let Some((_, tx)) = flush.take_if(|(stamp, _)| *stamp == client_us) {
                    let _ = tx.send(());
                    return;
                }
                (Slot::Pong, Out::Pong { client_us })
            }
            SessionEvent::Wake => {
                if let Some(png) = lock_unpoison(&self.state.clipboard.incoming_clip_png).take() {
                    self.mailbox.put(Slot::Image, Out::ClipboardPng { png });
                }
                // FFI exposes a full snapshot. Preserve both dirty bits while
                // serializing concurrent shape and datagram position updates.
                let mut versions = lock_unpoison(&self.versions);
                let mut cursor = lock_unpoison(&self.state.remote_cursor);
                let (c, dirty) = cursor.snapshot_and_clear_dirty();
                let next = (c.shape_version, cursor.pos_version);
                drop(cursor);
                if !dirty {
                    return;
                }
                let output = Out::CursorUpdated {
                    cursor: FfiCursorSnapshot {
                        active: c.active,
                        visible: c.visible,
                        x: c.pos.map(|p| p.0),
                        y: c.pos.map(|p| p.1),
                        shape_version: c.shape_version,
                        shape: c.shape.map(|s| FfiCursorBitmap {
                            shape_hash: s.shape_hash,
                            width: s.width,
                            height: s.height,
                            hotspot_x: s.hotspot_x,
                            hotspot_y: s.hotspot_y,
                            rgba: s.rgba.clone(),
                        }),
                    },
                };
                if versions.0 != next.0 {
                    self.mailbox.put(Slot::Shape, output.clone())
                }
                if versions.1 != next.1 {
                    self.mailbox.put(Slot::Position, output)
                }
                *versions = next;
                return;
            }
        };
        self.mailbox.put(slot, output);
    }
}

#[cfg(test)]
#[path = "../../recovery_sim.rs"]
mod recovery_sim;

#[cfg(test)]
impl recovery_sim::Consumer for FfiVideoSink {
    fn create() -> Self {
        recovery_sim::connected(
            FfiEncapsulation::AnnexB,
            FfiSessionEvent::Connected { generation: 1 },
        )
    }

    fn pop(&self) -> Option<(u64, bool)> {
        use localdesk_session::mailbox::{Delivery, Video};
        match self.mailbox.try_next()? {
            Delivery::Video(Video::Picture(config, frame)) => Some((frame.seq, config.is_some())),
            _ => panic!("unexpected delivery"),
        }
    }
}

#[test]
fn recovery_simulation() {
    recovery_sim::campaign::<FfiVideoSink>();
}

#[tokio::test]
async fn mailbox_release_bursts() {
    recovery_sim::release_bursts::<FfiVideoSink>().await;
}
#[tokio::test]
async fn mailbox_same_config() {
    recovery_sim::configs::<FfiVideoSink>(true, false, false).await;
}
#[tokio::test]
async fn mailbox_pending_config() {
    recovery_sim::configs::<FfiVideoSink>(false, false, false).await;
}
#[tokio::test]
async fn mailbox_changed_config() {
    recovery_sim::configs::<FfiVideoSink>(true, true, false).await;
}
#[tokio::test]
async fn mailbox_overflow_idr() {
    recovery_sim::configs::<FfiVideoSink>(true, false, true).await;
}

#[tokio::test]
async fn event_saturation_preserves_transitions() {
    use localdesk_session::mailbox::{Delivery, Transition};
    use FfiSessionEvent::*;
    let m = FfiMailbox::default();
    m.transition(Transition::Connected(1), Connected { generation: 1 })
        .await;
    m.transition(Transition::Reconnecting, Reconnecting { attempt: 1 })
        .await;
    for client_us in 0..512 {
        m.put(Slot::Pong, Pong { client_us });
    }
    m.transition(
        Transition::Ended,
        Ended {
            kind: FfiDisconnectKind::AuthRejected,
        },
    )
    .await;
    assert!(matches!(
        m.try_next(),
        Some(Delivery::Event(Connected { generation: 1 }))
    ));
    assert!(matches!(
        m.try_next(),
        Some(Delivery::Event(Reconnecting { attempt: 1 }))
    ));
    assert!(matches!(
        m.try_next(),
        Some(Delivery::Event(Ended {
            kind: FfiDisconnectKind::AuthRejected
        }))
    ));
    assert!(m.try_next().is_none());
}
