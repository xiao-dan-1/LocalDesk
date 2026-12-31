use super::*;
use localdesk_proto::{VideoCodec, VideoFrameHeader};

struct Probe;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    Ordered(u64),
    Latest(Slot, u64, u64),
}
#[derive(Clone, Copy)]
struct Frame {
    generation: u64,
    seq: u64,
    key: bool,
    width: u32,
    bytes: usize,
}
impl Format for Probe {
    type Event = Event;
    type Reset = ();
    type Frame = Frame;
    type Config = u32;
    fn reset(&self, _: u64, _: &WelcomeInfo) -> Option<()> {
        None
    }
    fn bytes(frame: &Frame) -> usize {
        frame.bytes
    }
    fn config(&self, _: u64, p: &EncodedPacket, _: &AnnexBFrame<'_>, _: String, _: Vec<u8>) -> u32 {
        p.header.width
    }
    fn frame(
        &self,
        generation: u64,
        p: &EncodedPacket,
        _: &AnnexBFrame<'_>,
    ) -> anyhow::Result<Frame> {
        Ok(Frame {
            generation,
            seq: p.header.seq,
            key: p.header.is_keyframe,
            width: p.header.width,
            bytes: p.payload.len(),
        })
    }
}
type State = Inbox<Probe>;
fn open() -> State {
    let mut q = State::default();
    q.begin(1, None);
    q.transition(Transition::Connected(1), Event::Ordered(1))
        .unwrap();
    assert!(matches!(q.next(), Some(Delivery::Event(Event::Ordered(1)))));
    q
}
#[test]
fn cursor_slots() {
    let mut q = open();
    q.put(Slot::Shape, Event::Latest(Slot::Shape, 1, 7));
    for n in 0..512 {
        q.put(Slot::Position, Event::Latest(Slot::Position, 1, n));
        assert!(q.ordered.is_empty(), "cursor in lifecycle FIFO");
    }
    assert!(matches!(
        q.next(),
        Some(Delivery::Event(Event::Latest(Slot::Shape, 1, 7)))
    ));
    assert!(matches!(
        q.next(),
        Some(Delivery::Event(Event::Latest(Slot::Position, 1, 511)))
    ));
    assert!(q.next().is_none());
}

#[tokio::test]
async fn lifecycle_backpressure() {
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Waker},
    };
    let m = Mailbox::<Probe>::default();
    for i in 0..ORDERED {
        m.transition(Transition::Reconnecting, Event::Ordered(i as u64))
            .await;
    }
    let mut pending = pin!(m.transition(Transition::Ended, Event::Ordered(999)));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(
        pending.as_mut().poll(&mut cx).is_pending(),
        "full lifecycle FIFO must wait"
    );
    assert!(matches!(
        m.try_next(),
        Some(Delivery::Event(Event::Ordered(0)))
    ));
    assert!(pending.as_mut().poll(&mut cx).is_ready());
    m.put(Slot::Status, Event::Latest(Slot::Status, 1, 2));
    for i in 1..ORDERED {
        assert!(matches!(m.try_next(),Some(Delivery::Event(Event::Ordered(n))) if n==i as u64));
    }
    m.transition(Transition::Close, Event::Ordered(1000)).await;
    for i in [999, 1000] {
        assert!(matches!(m.try_next(),Some(Delivery::Event(Event::Ordered(n))) if n==i));
    }
    assert!(m.try_next().is_none());
}

fn push(q: &mut State, seq: u64, key: bool, width: u32) {
    let payload = if key {
        vec![0, 0, 1, 103, 100, 0, 42, 0xac, 0xd9, 0, 0, 1, 104, 1, 0, 0, 1, 101, 8]
    } else {
        vec![0, 0, 1, 65, 8]
    };
    let p = EncodedPacket {
        header: VideoFrameHeader {
            seq,
            width,
            height: 720,
            is_keyframe: key,
            codec: VideoCodec::H264,
            chroma: ChromaFormat::Yuv420,
            timestamps: Default::default(),
            payload_len: payload.len() as u32,
        },
        payload: payload.into(),
    };
    let parsed = AnnexBFrame::parse(&p.payload, p.header.codec);
    let frame = Probe.frame(q.generation, &p, &parsed).unwrap();
    if !q.enqueue(&Probe, &p, &parsed, frame) {
        q.invalidate()
    }
}

#[test]
fn hard_limit_and_generation() {
    let mut q = open();
    for len in [MAX_RELEASE, BATCHES] {
        assert_eq!(
            q.reserve(Batch {
                len,
                first_idr: Some(0)
            }),
            0
        );
        for i in 0..len {
            push(&mut q, i as u64, i == 0, 1280)
        }
    }
    assert_eq!(q.frames.len(), FRAME_LIMIT);
    assert_eq!(
        q.reserve(Batch {
            len: 1,
            first_idr: None
        }),
        1,
        "hard frame limit"
    );
    assert!(q.frames.is_empty());
    push(&mut q, 100, true, 1280);
    q.put(Slot::Text, Event::Latest(Slot::Text, 1, 3));
    q.begin(2, None);
    q.transition(Transition::Connected(2), Event::Ordered(2))
        .unwrap();
    assert!(matches!(q.next(), Some(Delivery::Event(Event::Ordered(2)))));
    assert!(q.next().is_none(), "old content after welcome");
}

#[derive(Default)]
struct Model {
    ordered: VecDeque<u64>,
    latest: Vec<Event>,
    generation: u64,
    decoder: Option<u32>,
    last_seq: Option<u64>,
}
impl Model {
    fn read(&mut self, q: &mut State) -> bool {
        match q.next() {
            None => return false,
            Some(Delivery::Event(Event::Ordered(id))) => {
                assert_eq!(self.ordered.pop_front(), Some(id))
            }
            Some(Delivery::Event(e @ Event::Latest(_, g, _))) => {
                assert_eq!(g, self.generation);
                assert!(self.ordered.is_empty());
                assert_eq!(self.latest.remove(0), e);
            }
            Some(Delivery::Video(Video::Picture(c, f))) => {
                assert_eq!(f.generation, self.generation);
                assert!(!q.paused && self.ordered.is_empty());
                if let Some(width) = c {
                    assert!(f.key);
                    assert_ne!(self.decoder, Some(width));
                    self.decoder = Some(width);
                }
                assert_eq!(self.decoder, Some(f.width));
                if !f.key {
                    assert_eq!(self.last_seq, Some(f.seq - 1), "delta without reference")
                }
                self.last_seq = Some(f.seq);
            }
            _ => panic!("unexpected reset"),
        }
        true
    }
}

#[test]
fn seeded_mailbox_invariants() {
    let slots = [
        Slot::Shape,
        Slot::Position,
        Slot::Status,
        Slot::Monitors,
        Slot::Stats,
        Slot::Text,
        Slot::Image,
        Slot::Pong,
        Slot::Error,
        Slot::TransportPong,
    ];
    for seed in 1..=32u64 {
        let mut x = seed;
        let mut q = open();
        let mut model = Model {
            generation: 1,
            ..Default::default()
        };
        let (mut seq, mut width) = (0, 1280);
        for step in 1..=4096 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            match x % 32 {
                0 => {
                    model.generation += 1;
                    model.decoder = None;
                    model.last_seq = None;
                    model.latest.clear();
                    q.begin(model.generation, None);
                    q.transition(
                        Transition::Connected(model.generation),
                        Event::Ordered(step),
                    )
                    .unwrap();
                    model.ordered.push_back(step);
                }
                1 => {
                    q.transition(Transition::Reconnecting, Event::Ordered(step))
                        .unwrap();
                    model.ordered.push_back(step);
                }
                2 => {
                    q.pause(!q.paused);
                    model.last_seq = None;
                }
                3..=12 => {
                    let slot = slots[(x % 32 - 3) as usize];
                    let event = Event::Latest(slot, model.generation, step);
                    q.put(slot, event);
                    model
                        .latest
                        .retain(|e| !matches!(e,Event::Latest(k,..) if *k==slot));
                    model.latest.push(event);
                }
                13..=20 if !q.paused => {
                    let len = 1 + (x >> 8) as usize % MAX_RELEASE;
                    let key = x & 64 != 0;
                    if key && x & 128 != 0 {
                        width = 3200 - width
                    }
                    let skip = q.reserve(Batch {
                        len,
                        first_idr: key.then_some(0),
                    });
                    for i in 0..len {
                        seq += 1;
                        if i >= skip {
                            push(&mut q, seq, key && i == 0, width)
                        }
                        assert!(q.frames.len() <= FRAME_LIMIT);
                        assert!(
                            q.frames.iter().map(|p| p.frame.bytes).sum::<usize>()
                                <= FRAME_LIMIT * FRAME_BYTES
                        );
                    }
                }
                21..=29 => {
                    model.read(&mut q);
                }
                _ => {} // no consumer progress
            }
            assert!(q.latest.len() <= slots.len() && q.ordered.len() <= ORDERED);
        }
        while model.read(&mut q) {}
        assert!(
            model.latest.is_empty() && model.ordered.is_empty(),
            "seed={seed}"
        );
    }
}

#[cfg(test)]
#[test]
fn pbt_mailbox_lifecycle() {
    crate::pbt::check(|c| {
        let mut q = open();
        let mut paused = false;
        for (i, &op) in c.0.iter().enumerate() {
            match op % 8 {
                0 | 1 => {
                    paused = op & 1 != 0;
                    q.pause(paused);
                    assert!(q.frames.is_empty());
                }
                2 => {
                    q.invalidate();
                    assert!(q.gate.awaiting_keyframe());
                }
                3 => {
                    q.put(Slot::Position, Event::Latest(Slot::Position, 1, op));
                    assert!(q.latest.len() <= 1);
                }
                4 => {
                    let _ = q.video();
                }
                5 => {
                    q.transition(Transition::Close, Event::Ordered(op)).unwrap();
                    assert!(q.video().is_none());
                    q = open();
                    paused = false;
                }
                _ if q.active(1) => {
                    let key = op % 8 == 6;
                    q.reserve(Batch {
                        len: 1,
                        first_idr: key.then_some(0),
                    });
                    push(&mut q, i as u64, key, 1280);
                }
                _ => {}
            }
            assert_eq!(q.active(1), !paused);
            assert!(q.frames.len() <= FRAME_LIMIT);
            if paused {
                assert!(q.video().is_none());
            }
        }
    });
}
