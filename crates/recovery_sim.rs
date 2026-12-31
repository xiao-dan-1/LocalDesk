// Shared by the real FFI and gateway queues. Only the wire, desktop, encoder
// and consumer service time are modelled. All times below are microseconds.
use localdesk_core::EncodedPacket;
use localdesk_proto::{ChromaFormat, ControlMsg, VideoCodec, VideoFrameHeader};
use localdesk_session::{receive::VideoReceiver, VideoPacketSink};
use localdesk_transport::pli::{Admission, PliOrigin, PliThrottle};
use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    pin::pin,
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

pub fn connected<A: localdesk_session::mailbox::Format>(
    format: A,
    event: A::Event,
) -> localdesk_session::mailbox::Sink<A> {
    use localdesk_session::mailbox::{Delivery, Sink, Transition};
    let mut sink = Sink::new(Default::default(), format);
    sink.on_stream_reset(
        1,
        &localdesk_session::WelcomeInfo {
            host_name: String::new(),
            stream_w: 1280,
            stream_h: 720,
            host_codec: VideoCodec::H264,
            raw_encoder_name: String::new(),
            stream_chroma: ChromaFormat::Yuv420,
            video: localdesk_proto::NegotiatedVideo::Stream {
                codec: VideoCodec::H264,
                chroma: ChromaFormat::Yuv420,
                intra_refresh: false,
            },
            encoder_label: String::new(),
        },
    );
    let mut cx = Context::from_waker(Waker::noop());
    assert!(
        pin!(sink.mailbox.transition(Transition::Connected(1), event))
            .poll(&mut cx)
            .is_ready()
    );
    assert!(matches!(sink.mailbox.try_next(), Some(Delivery::Event(_))));
    // Drain an optional stream reset.
    let _ = sink.mailbox.try_next();
    sink
}

pub trait Consumer: VideoPacketSink + Sized {
    fn create() -> Self;
    fn pop(&self) -> Option<(u64, bool)>;
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Scenario {
    Clean,
    Retransmit,
    Stall,
    Combined,
    Rebuild,
    All,
    Legacy,
    LostIdr,
    Pause,
}

struct Random(u64);
impl Random {
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        lo + self.0 % (hi - lo)
    }
}

enum Event {
    Damage(u64),
    Open(u64, u64, EncodedPacket),
    Finish(u64, EncodedPacket),
    Control(PliOrigin),
    Consume,
    Reject,
    Pause(bool),
}

#[derive(Default)]
struct Clock {
    order: u64,
    events: BTreeMap<(u64, u64), Event>,
}
impl Clock {
    fn schedule(&mut self, at: u64, event: Event) {
        self.order += 1;
        self.events.insert((at, self.order), event);
    }
}

fn packet(idx: u64, key: bool) -> EncodedPacket {
    let payload = if key {
        vec![0, 0, 1, 103, 100, 0, 42, 0xac, 0xd9, 0, 0, 1, 104, 1, 0, 0, 1, 101, 3]
    } else {
        vec![0, 0, 1, 65, 3]
    };
    // Deliberately distinct capture and QUIC numbering.
    EncodedPacket {
        header: VideoFrameHeader {
            seq: 101 + 3 * idx,
            width: 1280,
            height: 720,
            codec: VideoCodec::H264,
            chroma: ChromaFormat::Yuv420,
            is_keyframe: key,
            timestamps: Default::default(),
            payload_len: payload.len() as u32,
        },
        payload: payload.into(),
    }
}

fn trial<S: Consumer>(case: Scenario, seed: u64, tails: &mut Vec<u64>) -> u64 {
    use Scenario::*;
    let label = format!("{case:?} seed={seed}");
    let mut rng = Random((seed + 1).wrapping_mul(0x9e3779b97f4a7c15) | 1);
    let mut clock = Clock::default();
    let mut bursts = Vec::new();
    let mut time = 0;
    let mut content = 0;
    let scripted = matches!(case, LostIdr | Pause | Legacy);
    for _ in 0..if scripted { 1 } else { 6 } {
        for _ in 0..if scripted { 2 } else { rng.range(3, 60) } {
            content += 1;
            clock.schedule(time, Event::Damage(content));
            time += 16_667;
        }
        bursts.push((time - 16_667, content));
        time += rng.range(400_000, 2_500_000);
    }
    // A decoder loses the last picture, recovers, then loses it again
    // inside the host cooldown. Drop the second repair AFTER host send.
    if scripted {
        clock.schedule(50_000, Event::Reject);
        clock.schedule(150_000, Event::Reject);
        if case == Pause {
            clock.schedule(180_000, Event::Pause(true));
            clock.schedule(800_000, Event::Reject);
            clock.schedule(1_000_000, Event::Pause(false));
        }
    }
    let latency = rng.range(500, 8_000);
    let start = Instant::now();
    let us = |i: Instant| i.duration_since(start).as_micros() as u64;
    let mut host = PliThrottle::default();
    let mut receiver = VideoReceiver::default();
    let mut sink = S::create();
    let mut waiting = VecDeque::new();
    let mut reading = std::collections::BTreeSet::new();
    let mut last_auto = None;
    let mut last_idr = 0;
    let mut latest = 0;
    let mut tx_free = 0;
    let mut pictures = Vec::new();
    let mut requests = 0;
    let mut repairs = 0;
    let mut paused = false;
    let mut busy = false;
    let mut shown = Vec::new();
    let mut now = 0;
    loop {
        let (allow, wake) = receiver.plan(reading.len(), start + Duration::from_micros(now));
        if allow {
            if let Some((idx, finish, p)) = waiting.pop_front() {
                if !receiver.accept(idx * 4 + 3, idx) {
                    continue;
                }
                reading.insert(idx);
                clock.schedule(now.max(finish), Event::Finish(idx, p));
                continue;
            }
        }
        let event_at = clock.events.first_key_value().map(|(&(at, _), _)| at);
        let Some(next) = event_at
            .into_iter()
            .chain(wake.map(us))
            .chain(host.deadline().map(us))
            .min()
        else {
            break;
        };
        if next > time + 20_000_000 {
            break;
        }
        now = next.max(now);
        let at = start + Duration::from_micros(now);
        let mut encode = None;
        let mut pli = None;
        if host.deadline().is_some_and(|d| d <= at) {
            if host.retry_due(at, last_idr) {
                encode = Some(true)
            }
        } else if wake.is_some_and(|d| d <= at) {
            let action = receiver.timeout(at);
            if action.cancel_oldest {
                reading.pop_first();
            }
            pli = action.request;
        } else {
            match clock.events.pop_first().unwrap().1 {
                Event::Damage(c) => {
                    latest = c;
                    encode = Some(pictures.is_empty());
                }
                Event::Control(origin) => {
                    if host.admit(origin, at, last_idr) == Admission::Send {
                        encode = Some(true)
                    }
                }
                Event::Open(idx, finish, p) => waiting.push_back((idx, finish, p)),
                Event::Finish(idx, p) => {
                    if !reading.remove(&idx) {
                        continue;
                    }
                    let out = receiver.complete(idx * 4 + 3, idx, p, at);
                    if let Some(bound) = out.cancel_below {
                        reading.retain(|i| *i * 4 + 3 >= bound);
                    }
                    for (receipt, pkt) in out.for_sink(&mut sink) {
                        let mut cx = Context::from_waker(Waker::noop());
                        let Poll::Ready(result) = pin!(sink.on_packet(1, pkt)).poll(&mut cx) else {
                            panic!("{label}: blocking sink")
                        };
                        assert!(receiver.feedback(receipt, result, at), "{label}");
                    }
                    if !busy {
                        busy = true;
                        clock.schedule(now, Event::Consume);
                    }
                }
                Event::Consume => {
                    if let Some((seq, config)) = sink.pop() {
                        let mut cost = rng.range(1500, 7000);
                        if config && matches!(case, Rebuild | All) {
                            cost += 90_000;
                        }
                        if matches!(case, Stall | Combined | All) && rng.range(0, 100) < 3 {
                            cost += rng.range(40_000, 250_000);
                        }
                        shown.push((now + cost, pictures[((seq - 101) / 3) as usize]));
                        clock.schedule(now + cost, Event::Consume);
                    } else {
                        busy = false;
                    }
                }
                Event::Reject => {
                    shown.clear();
                    if case == Legacy {
                        requests += 1;
                        clock.schedule(
                            now + latency,
                            Event::Control(PliOrigin::from_wire("decoder error")),
                        );
                    } else {
                        receiver.consumer_lost(None, at);
                    }
                }
                Event::Pause(value) => {
                    paused = value;
                    let bound = receiver.streaming(value, at);
                    reading.retain(|i| *i * 4 + 3 >= bound);
                }
            }
        }
        if let Some(request) = pli {
            requests += 1;
            assert!(!paused && case != Clean, "{label}: unexpected PLI at {now}");
            let ControlMsg::RequestKeyframe { reason } = request.message() else {
                panic!("{label}")
            };
            let origin = PliOrigin::from_wire(&reason);
            assert_ne!(origin, PliOrigin::User, "{label}");
            clock.schedule(now + latency, Event::Control(origin));
        }
        if let Some(key) = encode {
            let idx = pictures.len() as u64;
            pictures.push(latest);
            if key {
                last_idr = idx;
                if idx > 0 {
                    repairs += 1;
                    if let Some(prev) = last_auto {
                        assert!(now - prev >= 250_000, "{label}: IDR gap {}us", now - prev);
                    }
                    last_auto = Some(now);
                    if scripted && case != Legacy && repairs == 2 {
                        assert!(now <= 450_000, "{label}: missing deferred repair at {now}");
                        continue;
                    }
                }
            }
            tx_free = tx_free.max(now + 3000) + if key { 4000 } else { 400 };
            let mut finish = tx_free + latency;
            if matches!(case, Retransmit | Combined | All) && rng.range(0, 100) < 4 {
                finish += 2 * latency + rng.range(5000, 180_000);
            }
            clock.schedule(
                tx_free + latency,
                Event::Open(idx, finish, packet(idx, key)),
            );
        }
    }
    assert_eq!(
        shown.last().map(|s| s.1),
        Some(content),
        "{label}: stale final picture"
    );
    if scripted {
        assert_eq!(repairs, if case == Legacy { 2 } else { 3 }, "{label}");
    }
    for (end, c) in bursts {
        tails.push(
            shown
                .iter()
                .find(|s| s.1 >= c)
                .unwrap()
                .0
                .saturating_sub(end),
        );
    }
    requests
}

pub fn campaign<S: Consumer>() {
    use Scenario::*;
    let count = std::env::var("LOCALDESK_SEEDS").map_or(500, |n| n.parse::<u64>().unwrap());
    let single = std::env::var("LOCALDESK_SEED")
        .ok()
        .map(|n| n.parse::<u64>().unwrap());
    let seeds = single.map_or(0..count, |s| s..s + 1);
    assert!(!seeds.is_empty());
    for case in [
        Clean, Retransmit, Stall, Combined, Rebuild, All, LostIdr, Pause, Legacy,
    ] {
        let mut tails = Vec::new();
        let requests: u64 = seeds
            .clone()
            .map(|seed| trial::<S>(case, seed, &mut tails))
            .sum();
        tails.sort_unstable();
        let p99 = tails[(tails.len() * 99).div_ceil(100) - 1];
        println!(
            "{} {case:?} seeds={seeds:?} stale=0 tails={} p99_us={p99} pli={requests}",
            std::any::type_name::<S>(),
            tails.len()
        );
        if single.is_none() && count >= 500 {
            let limit = match case {
                Retransmit => 41_071,
                Combined => 71_503,
                Rebuild => 27_771,
                _ => u64::MAX,
            };
            assert!(
                u128::from(requests) * 10_000 < u128::from(limit) * count as u128,
                "{case:?} seeds={count} pli={requests}"
            );
            if case == Combined && count >= 10_000 {
                assert!(p99 <= 285_000, "p99_us={p99}");
            }
        }
        if case == Combined && single.is_none() {
            assert!(p99 <= 500_000, "{case:?} seeds={seeds:?} p99_us={p99}");
        }
    }
}

pub async fn release_bursts<S: Consumer>() {
    use localdesk_session::PacketConsumeOutcome::Consumed;
    let now = Instant::now();
    for n in 2..=localdesk_session::reorder::MAX_RELEASE as u64 {
        // An IDR can itself rescue an overflow. Exercise releases both with
        // that escape hatch and with a chain of deltas only.
        for first in [0, 1] {
            let mut sink = S::create();
            let mut rx = VideoReceiver::default();
            if first == 1 {
                let key = rx.complete(3, 0, packet(0, true), now);
                for (receipt, pkt) in key.for_sink(&mut sink) {
                    let result = sink.on_packet(1, pkt).await;
                    assert!(matches!(result, Consumed) && rx.feedback(receipt, result, now));
                }
                assert_eq!(sink.pop(), Some((101, true)));
            }
            for idx in (first..first + n).rev() {
                let out = rx.complete(idx * 4 + 3, idx, packet(idx, idx == 0), now);
                assert_eq!(out.dropped, 0);
                let mut count = 0;
                for (receipt, pkt) in out.for_sink(&mut sink) {
                    let result = sink.on_packet(1, pkt).await;
                    assert!(matches!(result, Consumed), "release={n} offset={count}");
                    assert!(rx.feedback(receipt, result, now));
                    count += 1;
                }
                assert_eq!(count, if idx == first { n } else { 0 });
            }
            assert!(rx.timeout(now).request.is_none());
            for idx in first..first + n {
                assert_eq!(sink.pop(), Some((101 + idx * 3, idx == 0)));
            }
            assert_eq!(sink.pop(), None);
            println!("release={n} dropped=0 pli=0 ordered=true first={first}");
        }
    }
}

pub async fn configs<S: Consumer>(delivered: bool, changed: bool, inline_idr: bool) {
    use localdesk_session::PacketConsumeOutcome::{Consumed, NeedsRecovery};
    let mut sink = S::create();
    assert!(matches!(sink.on_packet(1, packet(0, true)).await, Consumed));
    if delivered {
        assert_eq!(sink.pop(), Some((101, true)));
    }
    for idx in 1..=if delivered { 4 } else { 3 } {
        assert!(matches!(
            sink.on_packet(1, packet(idx, false)).await,
            Consumed
        ));
    }
    if !inline_idr {
        assert!(matches!(
            sink.on_packet(1, packet(5, false)).await,
            NeedsRecovery
        ));
        assert_eq!(sink.pop(), None);
    }
    let mut key = packet(6, true);
    if changed {
        let mut bytes = key.payload.to_vec();
        bytes[13] = 2;
        key.payload = bytes.into();
    }
    assert!(
        matches!(sink.on_packet(1, key).await, Consumed),
        "IDR on overflow"
    );
    assert_eq!(sink.pop(), Some((119, changed || !delivered)));
    assert_eq!(sink.pop(), None);
}
