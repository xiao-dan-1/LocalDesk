use crate::types::*;
use localdesk_proto::bitstream::{AnnexBFrame, FrameGate, GateOutput};
use localdesk_session::{
    state::{lock_unpoison, SessionState},
    PacketConsumeOutcome, SessionEvent, SessionEventSink, VideoPacketSink, WelcomeInfo,
};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
};
use tokio::sync::Notify;

#[uniffi::export(callback_interface)]
pub trait FfiSessionConsumer: Send + Sync {
    fn on_stream_reset(&self, reset: FfiStreamReset);
    fn on_video_config(&self, config: FfiVideoConfig);
    fn on_frame(&self, frame: FfiEncodedFrame);
    fn on_event(&self, event: FfiSessionEvent);
}

struct Picture {
    epoch: u64,
    config: Option<FfiVideoConfig>,
    frame: FfiEncodedFrame,
}

#[derive(Default)]
struct Video {
    epoch: u64,
    paused: bool,
    closed: bool,
    reset: Option<FfiStreamReset>,
    pictures: VecDeque<Picture>,
}
impl Video {
    fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.pictures.clear();
    }
}

#[derive(Default)]
pub(crate) struct FfiVideoQueue {
    state: Mutex<Video>,
    ready: Condvar,
    pub dropped: AtomicU64,
}
impl FfiVideoQueue {
    const CAPACITY: usize = 4;
    pub fn pause(&self, paused: bool) {
        let mut q = lock_unpoison(&self.state);
        q.invalidate();
        q.paused = paused;
        if !paused {
            self.ready.notify_one();
        }
    }
    pub fn close(&self) {
        let mut q = lock_unpoison(&self.state);
        q.closed = true;
        q.invalidate();
        q.reset = None;
        self.ready.notify_all();
    }
    fn current(&self, epoch: u64) -> bool {
        let q = lock_unpoison(&self.state);
        !q.closed && !q.paused && epoch == q.epoch
    }
    pub fn dispatch(&self, consumer: &dyn FfiSessionConsumer) {
        loop {
            let mut q = self
                .ready
                .wait_while(lock_unpoison(&self.state), |q| {
                    !q.closed && (q.paused || (q.pictures.is_empty() && q.reset.is_none()))
                })
                .unwrap_or_else(|e| e.into_inner());
            if q.closed {
                return;
            }
            if let Some(reset) = q.reset.take() {
                drop(q);
                consumer.on_stream_reset(reset);
                continue;
            }
            let Some(p) = q.pictures.pop_front() else {
                continue;
            };
            drop(q);
            if let Some(config) = p.config {
                if !self.current(p.epoch) {
                    continue;
                }
                consumer.on_video_config(config);
            }
            // The config callback itself can background, close or drop the client.
            if self.current(p.epoch) {
                consumer.on_frame(p.frame)
            }
        }
    }
}

pub(crate) struct FfiVideoSink {
    queue: Arc<FfiVideoQueue>,
    format: FfiEncapsulation,
    gate: FrameGate,
    epoch: u64,
}
impl FfiVideoSink {
    pub fn new(queue: Arc<FfiVideoQueue>, format: FfiEncapsulation) -> Self {
        Self {
            queue,
            format,
            gate: FrameGate::default(),
            epoch: 0,
        }
    }
}
impl VideoPacketSink for FfiVideoSink {
    fn on_stream_reset(&mut self, generation: u64, info: &WelcomeInfo) {
        let mut q = lock_unpoison(&self.queue.state);
        if q.closed {
            return;
        }
        q.invalidate();
        q.reset = Some(FfiStreamReset {
            generation,
            codec: info.host_codec.into(),
            chroma: info.stream_chroma.into(),
            width: info.stream_w,
            height: info.stream_h,
            intra_refresh: false,
            encoder_label: info.encoder_label.clone(),
        });
        self.queue.ready.notify_one();
    }
    async fn on_packet(
        &mut self,
        generation: u64,
        packet: localdesk_core::EncodedPacket,
    ) -> PacketConsumeOutcome {
        use PacketConsumeOutcome::*;
        {
            let mut q = lock_unpoison(&self.queue.state);
            if q.closed || q.paused {
                return Consumed;
            }
            if q.pictures.len() >= FfiVideoQueue::CAPACITY {
                self.queue
                    .dropped
                    .fetch_add(q.pictures.len() as u64 + 1, Ordering::Relaxed);
                q.invalidate();
                self.gate.reset();
                return NeedsRecovery;
            }
            if q.epoch != self.epoch {
                self.gate.reset();
                self.epoch = q.epoch;
            }
        }
        // No queue lock during scans, payload copies or callbacks.
        let h = packet.header;
        let parsed = AnnexBFrame::parse(&packet.payload, h.codec);
        let config = match self.gate.accept(&parsed, &h) {
            Ok(Some(GateOutput::Config {
                codec_string,
                description,
            })) => Some(FfiVideoConfig {
                generation,
                codec: h.codec.into(),
                chroma: h.chroma.into(),
                width: h.width,
                height: h.height,
                intra_refresh: false,
                encapsulation: self.format,
                codec_string,
                description,
                parameter_sets: parsed.parameter_sets().into(),
            }),
            Ok(Some(GateOutput::Frame)) => None,
            _ => return NeedsRecovery,
        };
        let payload = match self.format {
            FfiEncapsulation::AnnexB => packet.payload.to_vec(),
            FfiEncapsulation::LengthPrefixed => match parsed.to_length_prefixed(true, 4) {
                Ok(data) => data,
                Err(_) => {
                    self.gate.reset();
                    return NeedsRecovery;
                }
            },
        };
        let frame = FfiEncodedFrame {
            generation,
            seq: h.seq,
            width: h.width,
            height: h.height,
            codec: h.codec.into(),
            chroma: h.chroma.into(),
            is_keyframe: h.is_keyframe,
            capture_us: h.timestamps.capture_us,
            payload,
        };
        let mut q = lock_unpoison(&self.queue.state);
        if self.epoch == q.epoch && !q.paused && !q.closed {
            q.pictures.push_back(Picture {
                epoch: self.epoch,
                config,
                frame,
            });
            self.queue.ready.notify_one();
        }
        Consumed
    }
}

#[derive(Default)]
struct Events {
    pending: VecDeque<FfiSessionEvent>,
    closed: bool,
}
#[derive(Default)]
pub(crate) struct FfiEventQueue {
    state: Mutex<Events>,
    ready: Condvar,
    space: Notify,
    pub flush: Mutex<Option<(u64, std::sync::mpsc::Sender<()>)>>,
}
impl FfiEventQueue {
    const CAPACITY: usize = 128;
    fn lifecycle(e: &FfiSessionEvent) -> bool {
        matches!(
            e,
            FfiSessionEvent::Connected { .. }
                | FfiSessionEvent::Reconnecting { .. }
                | FfiSessionEvent::Ended { .. }
        )
    }
    fn try_send(&self, event: FfiSessionEvent) -> Option<FfiSessionEvent> {
        let mut q = lock_unpoison(&self.state);
        if q.closed {
            return None;
        }
        if q.pending.len() >= Self::CAPACITY {
            let index = q
                .pending
                .iter()
                .position(|e| matches!(e, FfiSessionEvent::CursorUpdated { .. }))
                .or_else(|| q.pending.iter().position(|e| !Self::lifecycle(e)));
            if let Some(i) = index {
                q.pending.remove(i);
            } else {
                return Some(event);
            }
        }
        q.pending.push_back(event);
        self.ready.notify_one();
        None
    }
    // Backpressure only the lifecycle forwarder if all 128 slots contain transitions.
    pub async fn transition(&self, mut event: FfiSessionEvent) {
        while let Some(pending) = self.try_send(event) {
            event = pending;
            self.space.notified().await;
        }
    }
    pub fn close(&self, discard: bool) {
        let mut q = lock_unpoison(&self.state);
        q.closed = true;
        if discard {
            q.pending.clear();
        }
        self.ready.notify_all();
        self.space.notify_one();
    }
    pub fn dispatch(&self, consumer: &dyn FfiSessionConsumer) {
        loop {
            let mut q = self
                .ready
                .wait_while(lock_unpoison(&self.state), |q| {
                    !q.closed && q.pending.is_empty()
                })
                .unwrap_or_else(|e| e.into_inner());
            let Some(event) = q.pending.pop_front() else {
                return;
            };
            drop(q);
            self.space.notify_one();
            consumer.on_event(event);
        }
    }
}
pub(crate) struct EventSink {
    pub queue: Arc<FfiEventQueue>,
    pub state: Arc<SessionState>,
}
impl SessionEventSink for EventSink {
    fn on_event(&self, event: SessionEvent) {
        use FfiSessionEvent as Out;
        let output = match event {
            SessionEvent::Ended(_) => return, // Only the supervisor decides retry vs terminal.
            SessionEvent::HostStatus { locked, can_unlock } => {
                Out::HostStatus { locked, can_unlock }
            }
            SessionEvent::Monitors {
                active_index,
                monitors,
            } => Out::Monitors {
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
            SessionEvent::ClipboardText => {
                let Some(text) = lock_unpoison(&self.state.clipboard.incoming_clip).take() else {
                    return;
                };
                Out::ClipboardText { text }
            }
            SessionEvent::Pong(client_us) => {
                let mut flush = lock_unpoison(&self.queue.flush);
                if let Some((_, tx)) = flush.take_if(|(stamp, _)| *stamp == client_us) {
                    let _ = tx.send(());
                    return;
                }
                Out::Pong { client_us }
            }
            SessionEvent::Wake => {
                if let Some(png) = lock_unpoison(&self.state.clipboard.incoming_clip_png).take() {
                    self.queue.try_send(Out::ClipboardPng { png });
                }
                let (c, dirty) =
                    lock_unpoison(&self.state.remote_cursor).snapshot_and_clear_dirty();
                if !dirty {
                    return;
                }
                Out::CursorUpdated {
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
                }
            }
        };
        self.queue.try_send(output);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn event_saturation_preserves_transitions() {
        use FfiSessionEvent::*;
        let events = FfiEventQueue::default();
        events.try_send(Connected { generation: 1 });
        events.try_send(Reconnecting { attempt: 1 });
        for client_us in 0..512 {
            events.try_send(Pong { client_us });
        }
        events.try_send(Ended {
            kind: FfiDisconnectKind::AuthRejected,
        });
        let q = lock_unpoison(&events.state);
        assert_eq!(q.pending.len(), 128);
        assert!(matches!(q.pending[0], Connected { .. }));
        assert!(matches!(q.pending[1], Reconnecting { .. }));
        assert!(matches!(q.pending[127], Ended { .. }));
    }
}

#[cfg(test)]
#[path = "../../recovery_sim.rs"]
mod recovery_sim;

#[cfg(test)]
impl recovery_sim::Consumer for FfiVideoSink {
    fn create() -> Self {
        Self::new(Arc::default(), FfiEncapsulation::AnnexB)
    }

    fn pop(&self) -> Option<(u64, bool)> {
        lock_unpoison(&self.queue.state).pictures.pop_front()
            .map(|picture| (picture.frame.seq, picture.config.is_some()))
    }
}

#[test]
fn recovery_simulation() {
    recovery_sim::campaign::<FfiVideoSink>();
}

#[tokio::test]
async fn mailbox_release_bursts() { recovery_sim::release_bursts::<FfiVideoSink>().await; }
#[tokio::test]
async fn mailbox_same_config() { recovery_sim::configs::<FfiVideoSink>(true,false,false).await; }
#[tokio::test]
async fn mailbox_pending_config() { recovery_sim::configs::<FfiVideoSink>(false,false,false).await; }
#[tokio::test]
async fn mailbox_changed_config() { recovery_sim::configs::<FfiVideoSink>(true,true,false).await; }
#[tokio::test]
async fn mailbox_overflow_idr() { recovery_sim::configs::<FfiVideoSink>(true,false,true).await; }
