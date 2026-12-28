//! Bounded delivery to a non-blocking video sink. The inbox owns policy. The
//! mailbox adds wakeups for one serial writer or independent event/video workers.
use crate::{
    reorder::MAX_RELEASE, state::lock_unpoison, PacketConsumeOutcome, VideoPacketSink, WelcomeInfo,
};
use localdesk_core::EncodedPacket;
use localdesk_proto::{
    bitstream::{AnnexBFrame, FrameGate, GateOutput},
    ChromaFormat, MAX_VIDEO_PAYLOAD_LEN,
};
use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex},
};
use tokio::sync::Notify;

const BATCHES: usize = 4;
pub const FRAME_LIMIT: usize = BATCHES + MAX_RELEASE;
const _: () = assert!(FRAME_LIMIT - BATCHES == crate::reorder::MAX_RELEASE);
// Converting three-byte start codes to four-byte lengths can add at most
// one byte per nonempty NAL. Leave room for a framing header as well.
const FRAME_BYTES: usize = MAX_VIDEO_PAYLOAD_LEN + MAX_VIDEO_PAYLOAD_LEN / 4 + 64;
const ORDERED: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Shape,
    Position,
    Status,
    Monitors,
    Stats,
    Text,
    Image,
    Pong,
    Error,
    TransportPong,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    Connected(u64),
    Reconnecting,
    Ended,
    Close,
}

pub trait Format: Send + 'static {
    type Event: Send;
    type Reset: Send;
    type Frame: Send;
    type Config: Clone + Eq + Send + Sync;
    fn reset(&self, generation: u64, info: &WelcomeInfo) -> Option<Self::Reset>;
    fn frame(
        &self,
        generation: u64,
        p: &EncodedPacket,
        parsed: &AnnexBFrame<'_>,
    ) -> anyhow::Result<Self::Frame>;
    fn bytes(frame: &Self::Frame) -> usize;
    fn config(
        &self,
        generation: u64,
        p: &EncodedPacket,
        parsed: &AnnexBFrame<'_>,
        codec: String,
        description: Vec<u8>,
    ) -> Self::Config;
}

struct Pending<A: Format> {
    batch: u64,
    config: Arc<A::Config>,
    frame: A::Frame,
}
pub enum Video<A: Format> {
    Reset(A::Reset),
    Picture(Option<A::Config>, A::Frame),
}
pub enum Delivery<A: Format> {
    Event(A::Event),
    Video(Video<A>),
}

// The head reserves the entire release before the consumer can see it.
// There is only one producer. No other release can interleave with its tail.
#[derive(Clone, Copy)]
struct Batch {
    len: usize,
    first_idr: Option<usize>,
}

struct Inbox<A: Format> {
    generation: u64,
    welcomed: bool,
    ended: bool,
    closed: bool,
    paused: bool,
    ordered: VecDeque<(Transition, A::Event)>,
    latest: VecDeque<(Slot, A::Event)>,
    reset: Option<A::Reset>,
    frames: VecDeque<Pending<A>>,
    batch: u64,
    epoch: u64,
    dropped: u64,
    gate: FrameGate,
    chroma: Option<ChromaFormat>,
    current: Option<Arc<A::Config>>,
    delivered: Option<Arc<A::Config>>,
    video_busy: bool,
    prefer_video: bool,
}
impl<A: Format> Default for Inbox<A> {
    fn default() -> Self {
        Self {
            generation: 0,
            welcomed: false,
            ended: false,
            closed: false,
            paused: false,
            ordered: VecDeque::new(),
            latest: VecDeque::new(),
            reset: None,
            frames: VecDeque::new(),
            batch: 0,
            epoch: 0,
            dropped: 0,
            gate: FrameGate::default(),
            chroma: None,
            current: None,
            delivered: None,
            video_busy: false,
            prefer_video: false,
        }
    }
}
impl<A: Format> Inbox<A> {
    fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.frames.clear();
        self.gate.reset();
        self.current = None;
    }
    fn pause(&mut self, value: bool) {
        self.invalidate();
        self.paused = value;
    }
    fn retire(&mut self) {
        self.welcomed = false;
        self.latest.clear();
        self.reset = None;
        self.invalidate();
        self.delivered = None;
    }
    fn begin(&mut self, generation: u64, reset: Option<A::Reset>) {
        if self.closed || self.ended {
            return;
        }
        self.retire();
        self.generation = generation;
        self.reset = reset;
    }
    fn put(&mut self, slot: Slot, event: A::Event) {
        if self.closed || self.ended {
            return;
        }
        // Move replacements to the tail so visibility changes on shape and
        // position reach the consumer in the order of their last writes.
        self.latest.retain(|(kind, _)| *kind != slot);
        self.latest.push_back((slot, event));
    }
    fn transition(&mut self, kind: Transition, event: A::Event) -> Result<(), A::Event> {
        if self.closed || (self.ended && kind != Transition::Close) {
            return Ok(());
        }
        if self.ordered.len() == ORDERED {
            return Err(event);
        }
        if matches!(kind, Transition::Ended | Transition::Close) {
            self.ended = true;
            self.retire();
        }
        self.ordered.push_back((kind, event));
        Ok(())
    }
    fn event(&mut self) -> Option<(Option<Transition>, A::Event)> {
        if !self.ordered.is_empty() {
            if self.video_busy {
                return None;
            }
            return self.ordered.pop_front().map(|(k, v)| (Some(k), v));
        }
        if !self.welcomed {
            return None;
        }
        self.latest.pop_front().map(|(_, v)| (None, v))
    }
    fn published(&mut self, kind: Option<Transition>) {
        if kind == Some(Transition::Connected(self.generation)) && !self.ended {
            self.welcomed = true;
        }
    }
    fn active(&self, generation: u64) -> bool {
        generation == self.generation && !self.paused && !self.closed && !self.ended
    }
    fn reserve(&mut self, batch: Batch) -> usize {
        self.batch = self.batch.wrapping_add(1);
        let full = self
            .frames
            .front()
            .is_some_and(|f| self.batch.wrapping_sub(f.batch) >= BATCHES as u64);
        if full || self.frames.len() + batch.len > FRAME_LIMIT {
            let skip = batch.first_idr.unwrap_or(batch.len);
            self.dropped += (self.frames.len() + skip) as u64;
            self.invalidate();
            return skip;
        }
        0
    }
    fn enqueue(
        &mut self,
        format: &A,
        p: &EncodedPacket,
        parsed: &AnnexBFrame<'_>,
        frame: A::Frame,
    ) -> bool {
        let h = &p.header;
        if A::bytes(&frame) > FRAME_BYTES {
            return false;
        }
        if self.chroma != Some(h.chroma) {
            self.gate.reset();
            self.chroma = Some(h.chroma);
        }
        match self.gate.accept(parsed, h) {
            Ok(Some(GateOutput::Config {
                codec_string,
                description,
            })) => {
                self.current = Some(Arc::new(format.config(
                    self.generation,
                    p,
                    parsed,
                    codec_string,
                    description,
                )));
            }
            Ok(Some(GateOutput::Frame)) => {}
            _ => return false,
        }
        let Some(config) = self.current.clone() else {
            return false;
        };
        self.frames.push_back(Pending {
            batch: self.batch,
            config,
            frame,
        });
        true
    }
    fn video(&mut self) -> Option<Video<A>> {
        if !self.welcomed || self.paused || self.closed || self.ended || !self.ordered.is_empty() {
            return None;
        }
        if let Some(reset) = self.reset.take() {
            return Some(Video::Reset(reset));
        }
        let p = self.frames.pop_front()?;
        // Admission is speculative. Only handoff commits a configuration.
        let config = if self.delivered.as_ref() != Some(&p.config) {
            self.delivered = Some(p.config.clone());
            Some((*p.config).clone())
        } else {
            None
        };
        Some(Video::Picture(config, p.frame))
    }
    fn next(&mut self) -> Option<Delivery<A>> {
        if self.prefer_video {
            self.prefer_video = false;
            if let Some(v) = self.video() {
                return Some(Delivery::Video(v));
            }
        }
        if let Some((kind, e)) = self.event() {
            self.published(kind);
            self.prefer_video = kind.is_none();
            return Some(Delivery::Event(e));
        }
        self.video().map(Delivery::Video)
    }
}

pub struct Mailbox<A: Format> {
    state: Mutex<Inbox<A>>,
    events: Condvar,
    video: Condvar,
    ready: Notify,
    space: Notify,
    lifecycle: tokio::sync::Mutex<()>,
}
impl<A: Format> Default for Mailbox<A> {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            events: Condvar::new(),
            video: Condvar::new(),
            ready: Notify::new(),
            space: Notify::new(),
            lifecycle: Default::default(),
        }
    }
}
impl<A: Format> Mailbox<A> {
    pub fn dropped(&self) -> u64 {
        lock_unpoison(&self.state).dropped
    }
    pub fn pause(&self, value: bool) {
        let mut q = lock_unpoison(&self.state);
        q.pause(value);
        self.video.notify_one();
    }
    pub fn reconfigure(&self) {
        let mut q = lock_unpoison(&self.state);
        q.invalidate();
        q.delivered = None;
    }
    pub fn put(&self, slot: Slot, event: A::Event) {
        lock_unpoison(&self.state).put(slot, event);
        self.events.notify_one();
        self.ready.notify_one();
    }
    /// Serialize lifecycle announcements with local close. Neither input nor
    /// the network workers take this lock.
    pub async fn transition(&self, kind: Transition, mut event: A::Event) {
        let _producer = self.lifecycle.lock().await;
        loop {
            let result = lock_unpoison(&self.state).transition(kind, event);
            match result {
                Ok(()) => {
                    self.events.notify_one();
                    self.ready.notify_one();
                    return;
                }
                Err(e) => event = e,
            }
            self.space.notified().await;
        }
    }
    pub fn close(&self, discard: bool) {
        let mut q = lock_unpoison(&self.state);
        q.closed = true;
        q.retire();
        if discard {
            q.ordered.clear()
        }
        self.events.notify_all();
        self.video.notify_all();
        self.space.notify_one();
        self.ready.notify_one();
    }
    pub fn try_next(&self) -> Option<Delivery<A>> {
        let item = lock_unpoison(&self.state).next();
        if matches!(item, Some(Delivery::Event(_))) {
            self.space.notify_one();
        }
        item
    }
    pub async fn next(&self) -> Option<Delivery<A>> {
        loop {
            if let Some(item) = self.try_next() {
                return Some(item);
            }
            if lock_unpoison(&self.state).closed {
                return None;
            }
            self.ready.notified().await;
        }
    }
    pub fn dispatch_events(&self, mut send: impl FnMut(A::Event)) {
        let mut q = lock_unpoison(&self.state);
        loop {
            if let Some((kind, event)) = q.event() {
                drop(q);
                self.space.notify_one();
                send(event);
                q = lock_unpoison(&self.state);
                q.published(kind);
                if kind.is_some() {
                    self.video.notify_one()
                }
            } else if q.closed && q.ordered.is_empty() {
                return;
            } else {
                q = self.events.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        }
    }
    pub fn dispatch_video(
        &self,
        mut reset: impl FnMut(A::Reset),
        mut config: impl FnMut(A::Config),
        mut frame: impl FnMut(A::Frame),
    ) {
        let mut q = lock_unpoison(&self.state);
        loop {
            if q.closed {
                return;
            }
            if let Some(v) = q.video() {
                q.video_busy = true;
                let epoch = q.epoch;
                drop(q);
                match v {
                    Video::Reset(r) => reset(r),
                    Video::Picture(c, f) => {
                        if let Some(c) = c {
                            config(c)
                        }
                        // A config callback may itself pause or close the consumer.
                        if lock_unpoison(&self.state).epoch == epoch {
                            frame(f)
                        }
                    }
                }
                q = lock_unpoison(&self.state);
                q.video_busy = false;
                if !q.ordered.is_empty() {
                    self.events.notify_one()
                }
            } else {
                q = self.video.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        }
    }
}

pub struct Sink<A: Format> {
    pub mailbox: Arc<Mailbox<A>>,
    format: A,
    batch: Option<Batch>,
    remaining: usize,
    skip: usize,
    rejected: bool,
}
impl<A: Format> Sink<A> {
    pub fn new(mailbox: Arc<Mailbox<A>>, format: A) -> Self {
        Self {
            mailbox,
            format,
            batch: None,
            remaining: 0,
            skip: 0,
            rejected: false,
        }
    }
}
impl<A: Format> VideoPacketSink for Sink<A> {
    fn on_stream_reset(&mut self, generation: u64, info: &WelcomeInfo) {
        lock_unpoison(&self.mailbox.state).begin(generation, self.format.reset(generation, info));
    }
    fn begin_batch(&mut self, packets: &[EncodedPacket]) {
        assert!(packets.len() <= MAX_RELEASE);
        self.batch = Some(Batch {
            len: packets.len(),
            first_idr: packets.iter().position(|p| p.header.is_keyframe),
        });
    }
    async fn on_packet(&mut self, generation: u64, p: EncodedPacket) -> PacketConsumeOutcome {
        use PacketConsumeOutcome::*;
        let epoch = {
            let mut q = lock_unpoison(&self.mailbox.state);
            if !q.active(generation) {
                return Consumed;
            }
            if self.remaining == 0 || self.batch.is_some() {
                let batch = self.batch.take().unwrap_or(Batch {
                    len: 1,
                    first_idr: p.header.is_keyframe.then_some(0),
                });
                self.remaining = batch.len;
                self.skip = q.reserve(batch);
                self.rejected = self.skip == batch.len;
            }
            self.remaining -= 1;
            if self.skip > 0 {
                self.skip -= 1;
                return if self.rejected {
                    NeedsRecovery
                } else {
                    Consumed
                };
            }
            q.epoch
        };
        // Parse and copy outside the lock. Recheck the epoch across pause/reset.
        let parsed = AnnexBFrame::parse(&p.payload, p.header.codec);
        let converted = self.format.frame(generation, &p, &parsed);
        let mut q = lock_unpoison(&self.mailbox.state);
        if epoch != q.epoch || !q.active(generation) {
            return Consumed;
        }
        if !converted.is_ok_and(|f| q.enqueue(&self.format, &p, &parsed, f)) {
            q.invalidate();
            return NeedsRecovery;
        }
        drop(q);
        self.mailbox.video.notify_one();
        self.mailbox.ready.notify_one();
        Consumed
    }
}

#[cfg(test)]
mod tests;
