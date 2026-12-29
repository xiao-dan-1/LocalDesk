//! Deterministic, in-memory sender regression tests. Build the entire external
//! trace before either policy runs. Only queue state and encoder output feed back.
use super::{test_encoder_profile, HostAbrLoop, HostVideoLink, ABR_TICK_INTERVAL};
use localdesk_core::EncodePressure;
use localdesk_transport::QuicStatsSnapshot;
use std::{collections::VecDeque, sync::atomic::Ordering::Relaxed, time::Instant};

const CAP: u32 = 12_000;
const FPS: usize = 60;
const FRAMES: usize = FPS / 2;
const TICKS: usize = 180;
const STEP: std::ops::Range<usize> = 10..40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scenario {
    CleanLan,
    WifiJitterAndPowerSave,
    StepDownAndRecovery,
    TransientStallBurst,
    SaturatedUplink,
    StaticToScrollAndMonitorSwitchIdr,
    BaselineRttShift,
}
use Scenario::*;

struct Rng(u64);
impl Rng {
    // xorshift64*, sampled strictly inside (0, 1) for Box-Muller.
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let bits = self.0.wrapping_mul(2685821657736338717) >> 12;
        (bits as f64 + 0.5) / (1u64 << 52) as f64
    }
    fn lognormal(&mut self) -> f64 {
        let z = (-2.0 * self.unit().ln()).sqrt() * (std::f64::consts::TAU * self.unit()).cos();
        (0.55 * z).exp()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Tick {
    kbps: u64,
    stalled_frames: usize,
    loss: bool,
    path_us: u64,
    // Permille of a nominal 60 fps picture. Zero means VFR idle.
    load: [u32; FRAMES],
    switch: bool,
}

fn trace(scene: Scenario, seed: u64) -> Vec<Tick> {
    let mut link_rng = Rng(seed ^ 0x18ad_d239_bbf0_8ce3);
    let mut jitter_rng = Rng(seed ^ 0xd07b_93c5_b86f_42a1);
    let mut content_rng = Rng(seed ^ 0x6a4c_d3b0_3dd1_a8cb);
    let mut wobble = 0.0_f64;
    (0..TICKS)
        .map(|t| {
            wobble = (wobble * 0.85 + (link_rng.unit() - 0.5) * 0.04).clamp(-0.06, 0.06);
            let capacity = match scene {
                StepDownAndRecovery if STEP.contains(&t) => 4000,
                SaturatedUplink => 3000,
                CleanLan => 50000,
                _ => 20000,
            };
            let kbps = (f64::from(capacity) * (1.0 + wobble)) as u64;
            let stall = 12 + (link_rng.unit() * 13.0) as usize;
            let stalled_frames = if scene == TransientStallBurst && t % 16 == 12 {
                stall
            } else {
                0
            };
            let loss =
                link_rng.unit() < 0.04 && matches!(scene, TransientStallBurst | SaturatedUplink);
            let idle = match scene {
                CleanLan | WifiJitterAndPowerSave => t % 24 < 8,
                StaticToScrollAndMonitorSwitchIdr => t < 40,
                _ => false,
            };
            let typing =
                matches!(scene, CleanLan | WifiJitterAndPowerSave) && (8..12).contains(&(t % 24));
            let base = match scene {
                BaselineRttShift if t >= 40 => 15000,
                WifiJitterAndPowerSave => 4000,
                _ => 3000,
            };
            let noise = jitter_rng.lognormal()
                * if scene == WifiJitterAndPowerSave {
                    800.0
                } else {
                    200.0
                };
            let spike = if scene == WifiJitterAndPowerSave && idle && jitter_rng.unit() < 0.6 {
                50000 + (jitter_rng.unit() * 90000.0) as u64
            } else {
                0
            };
            // After two active min-RTT windows, a brief +9ms excursion
            // is benign on the new path but >20ms above the lifetime min.
            let roam_jitter = if scene == BaselineRttShift && (166..170).contains(&t) {
                9000
            } else {
                0
            };
            let path_us = base + noise as u64 + spike + roam_jitter;
            let load = std::array::from_fn(|_| {
                let complexity = 930 + (content_rng.unit() * 160.0) as u32;
                if idle {
                    0
                } else if typing {
                    if content_rng.unit() < 0.08 {
                        complexity / 3
                    } else {
                        0
                    }
                } else {
                    complexity
                }
            });
            Tick {
                kbps,
                stalled_frames,
                loss,
                path_us,
                load,
                switch: scene == StaticToScrollAndMonitorSwitchIdr && t == 40,
            }
        })
        .collect()
}

#[derive(Default)]
struct Pipe {
    // (remaining bytes, frame of arrival). Service is work-conserving.
    fifo: VecDeque<(u64, usize)>,
    bytes: u64,
    recent: usize,
    stats: QuicStatsSnapshot,
}

impl Pipe {
    fn drain(&mut self, mut budget: u64) {
        while budget > 0 {
            let Some((left, _)) = self.fifo.front_mut() else {
                break;
            };
            let sent = budget.min(*left);
            *left -= sent;
            self.bytes -= sent;
            budget -= sent;
            self.stats.udp_tx_bytes += sent;
            self.stats.sent_packets += sent.div_ceil(1200);
            if *left == 0 {
                self.fifo.pop_front();
            }
        }
    }

    fn tick(
        &mut self,
        t: usize,
        tick: &Tick,
        link: &HostVideoLink,
        mut key: bool,
        delays: &mut Vec<u64>,
    ) -> (usize, usize) {
        let rate = link.rates().accepted_kbps.unwrap();
        let mut offered = 0;
        let mut missed = 0;
        let mut total_delay = 0;
        for (i, &load) in tick.load.iter().enumerate() {
            let frame = t * FRAMES + i;
            let backlog_us = self.bytes * 8000 / tick.kbps;
            // Service stops completely during a blackout. Include the
            // remaining pause in the projected wait for a new arrival.
            let pause_us = tick.stalled_frames.saturating_sub(i) * 1_000_000 / FPS;
            let delay = backlog_us + pause_us as u64;
            delays.push(delay);
            total_delay += delay;
            // AQM signals at most once per frame interval while the standing
            // queue exceeds a frame. A random lost packet costs another MTU.
            if backlog_us >= 16667 && pause_us == 0 {
                self.stats.congestion_events += 1;
            }
            if load > 0 {
                offered += 1;
                let pressure = EncodePressure {
                    pending_us: self
                        .fifo
                        .front()
                        .map_or(0, |&(_, at)| ((frame - at) * 1_000_000 / FPS) as u64),
                    queued: self.fifo.len().saturating_sub(1),
                    // No fresh delivery feedback while the radio is asleep.
                    rtt_rise_us: if pause_us == 0 { backlog_us } else { 0 },
                    recent_bytes: self.recent,
                    target_kbps: rate,
                };
                if pressure.defer(key, 3usize.saturating_sub(self.fifo.len())) {
                    link.queue_backpressure.fetch_add(1, Relaxed);
                    missed += 1;
                } else if self.fifo.len() >= 3 {
                    link.send_dropped.fetch_add(1, Relaxed);
                    missed += 1;
                } else {
                    let size = u64::from(rate) * u64::from(load) / (8 * FPS as u64)
                        * if key { 3 } else { 1 };
                    key = false;
                    self.recent = size as usize;
                    let lost = if tick.loss && i == 0 {
                        size.min(1200)
                    } else {
                        0
                    };
                    self.stats.lost_bytes += lost;
                    self.stats.lost_packets += u64::from(lost != 0);
                    self.stats.congestion_events += u64::from(lost != 0);
                    self.fifo.push_back((size + lost, frame));
                    self.bytes += size + lost;
                    link.frames_sent.fetch_add(1, Relaxed);
                }
            }
            if i >= tick.stalled_frames {
                self.drain(tick.kbps * 1000 / (8 * FPS as u64));
            }
        }
        self.stats.rtt_us = tick.path_us + total_delay / FRAMES as u64;
        self.stats.min_rtt_us = match self.stats.min_rtt_us {
            0 => self.stats.rtt_us,
            min => min.min(self.stats.rtt_us),
        };
        (offered, missed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Policy {
    Production,
    StuckHigh,
    HairTrigger,
    StuckFloor,
}

#[derive(Debug, PartialEq, Eq)]
struct Metrics {
    mean: u32,
    median: u32,
    low: u32,
    tail_pct: u32,
    p50_us: u64,
    p95_us: u64,
    missed_permille: usize,
    changes: usize,
    first_settled: Option<usize>,
    idle_cuts: usize,
}

fn percentile<T: Ord + Copy>(mut values: Vec<T>, pct: usize) -> T {
    let index = (values.len() * pct).div_ceil(100) - 1;
    *values.select_nth_unstable(index).1
}

fn simulate(scene: Scenario, input: &[Tick], spaced: bool, policy: Policy) -> Metrics {
    assert_eq!(ABR_TICK_INTERVAL.as_millis(), 500);
    let origin = Instant::now();
    let link = HostVideoLink::new(CAP);
    let encoder = test_encoder_profile(spaced);
    link.observe_encoder(link.rates(), encoder, Some(CAP));
    let mut pipe = Pipe::default();
    let mut host = HostAbrLoop::new(CAP, FPS as u32, pipe.stats);
    let floor = host.abr.min_bitrate_kbps();
    let mut delays = Vec::with_capacity(TICKS * FRAMES);
    let mut rates = Vec::with_capacity(TICKS);
    let mut loss = Vec::new();
    let mut changes = 0;
    let mut last_drop = None;
    let mut idle_cuts = 0;
    let mut reconfigured = false;
    for (t, tick) in input.iter().enumerate() {
        let prev = link.rates().accepted_kbps.unwrap();
        rates.push(prev);
        loss.push(pipe.tick(
            t,
            tick,
            &link,
            tick.switch || (spaced && reconfigured),
            &mut delays,
        ));
        let now = origin + ABR_TICK_INTERVAL * (t as u32 + 1);
        let next = match policy {
            Policy::Production => {
                host.step_at(pipe.stats, &link, now);
                let published = link.rates().published_kbps;
                assert_eq!(published, host.abr.current_bitrate_kbps());
                published
            }
            Policy::StuckHigh => CAP,
            Policy::HairTrigger if pipe.stats.rtt_us > 20000 => (prev / 2).max(floor),
            Policy::HairTrigger => prev,
            Policy::StuckFloor if pipe.stats.congestion_events > 0 => floor,
            Policy::StuckFloor => prev,
        };
        assert!((floor..=CAP).contains(&next));
        reconfigured = next != prev;
        if reconfigured {
            changes += 1;
            if next < prev {
                idle_cuts += usize::from(loss[t].0 == 0);
                if spaced && policy == Policy::Production {
                    if let Some(last) = last_drop {
                        assert!(
                            now.duration_since(last).as_secs() >= 2,
                            "FFmpeg drop spacing"
                        );
                    }
                    last_drop = Some(now);
                }
            }
            link.observe_encoder(link.rates(), encoder, Some(next));
        }
    }
    // Score the bottleneck itself, never dilute it with the long recovered tail.
    let (window, limit) = match scene {
        StepDownAndRecovery => (STEP, 4000),
        SaturatedUplink => (0..TICKS, 3000),
        _ => (0..TICKS, CAP),
    };
    let first_settled = rates[window.clone()]
        .windows(2)
        .position(|pair| pair.iter().all(|&r| r <= limit));
    let steady = window.start + 10..window.end;
    let samples = &delays[window.start * FRAMES..window.end * FRAMES];
    let (offered, missed) = loss[window]
        .iter()
        .fold((0, 0), |(n, m), (a, b)| (n + a, m + b));
    let mean = |r: &[u32]| r.iter().sum::<u32>() / r.len() as u32;
    Metrics {
        mean: mean(&rates),
        median: percentile(rates[steady].to_vec(), 50),
        low: *rates.iter().min().unwrap(),
        tail_pct: mean(&rates[TICKS - 20..]) * 100 / CAP,
        p50_us: percentile(samples.to_vec(), 50),
        p95_us: percentile(samples.to_vec(), 95),
        missed_permille: missed * 1000 / offered,
        changes,
        first_settled,
        idle_cuts,
    }
}

impl Metrics {
    fn congestion_ok(&self) -> bool {
        // Across the entire bottleneck including the initial overload, allow
        // at most four frames of P95 delay and one missed opportunity in five.
        self.p95_us <= 67_000 && self.missed_permille <= 200
    }
    fn jitter_ok(&self) -> bool {
        self.idle_cuts == 0 && self.low >= CAP * 9 / 10 && self.changes <= 2
    }
    fn recovered(&self) -> bool {
        self.tail_pct >= 90
    }
    fn check(&self, scene: Scenario) -> bool {
        match scene {
            CleanLan => self.mean == CAP && self.p95_us < 5000 && self.changes == 0,
            WifiJitterAndPowerSave => self.jitter_ok() && self.mean >= CAP * 95 / 100,
            StepDownAndRecovery | SaturatedUplink => {
                let capacity = if scene == StepDownAndRecovery {
                    4000
                } else {
                    3000
                };
                self.congestion_ok()
                    && self.first_settled.is_some_and(|ticks| ticks <= 10)
                    && (capacity * 6 / 10..=capacity * 105 / 100).contains(&self.median)
                    && self.changes <= TICKS / 2
                    && (scene == SaturatedUplink || self.recovered())
            }
            TransientStallBurst => {
                self.tail_pct >= 65 && self.mean >= CAP * 6 / 10 && self.low > 1500
            }
            StaticToScrollAndMonitorSwitchIdr => {
                self.recovered() && self.idle_cuts == 0 && self.low >= CAP / 2
            }
            BaselineRttShift => {
                self.recovered() && self.mean >= CAP * 95 / 100 && self.changes == 0
            }
        }
    }
}

fn matrix(scene: Scenario) {
    let mut failed = Vec::new();
    for seed in 1..=20 {
        let input = trace(scene, seed);
        for spaced in [false, true] {
            let m = simulate(scene, &input, spaced, Policy::Production);
            let backend = if spaced { "Ffmpeg" } else { "Native" };
            println!(
                "ABR {scene:?} {backend} seed={seed} p50_us={} p95_us={} mean_kbps={} converged_kbps={} tail_pct={} changes={} missed_permille={} settled_ticks={:?} low={} idle_cuts={}",
                m.p50_us, m.p95_us, m.mean, m.median, m.tail_pct, m.changes, m.missed_permille,
                m.first_settled, m.low, m.idle_cuts
            );
            if !m.check(scene) {
                failed.push((seed, backend, m));
            }
        }
    }
    assert!(failed.is_empty(), "{scene:?}: {failed:?}");
}

#[test]
fn clean_lan() {
    matrix(CleanLan)
}
#[test]
fn wifi_jitter_and_power_save() {
    matrix(WifiJitterAndPowerSave)
}
#[test]
fn step_down_and_recovery() {
    matrix(StepDownAndRecovery)
}
#[test]
fn transient_stall_burst() {
    matrix(TransientStallBurst)
}
#[test]
fn saturated_uplink() {
    matrix(SaturatedUplink)
}
#[test]
fn static_to_scroll_and_monitor_switch_idr() {
    matrix(StaticToScrollAndMonitorSwitchIdr)
}
#[test]
fn baseline_rtt_shift() {
    matrix(BaselineRttShift)
}

fn counterexample(scene: Scenario, policy: Policy, gate: fn(&Metrics) -> bool) {
    let input = trace(scene, 1);
    let good = simulate(scene, &input, false, Policy::Production);
    let bad = simulate(scene, &input, false, policy);
    println!("A/B {scene:?} production={good:?} {policy:?}={bad:?}");
    assert!(gate(&good), "{good:?}");
    assert!(
        !gate(&bad) && !bad.check(scene),
        "{policy:?} escaped: {bad:?}"
    );
}

#[test]
fn adversarial_stuck_high_controller_fails_congestion_gate() {
    for scene in [StepDownAndRecovery, SaturatedUplink] {
        counterexample(scene, Policy::StuckHigh, Metrics::congestion_ok);
    }
}
#[test]
fn adversarial_hair_trigger_controller_fails_jitter_stability_gate() {
    counterexample(
        WifiJitterAndPowerSave,
        Policy::HairTrigger,
        Metrics::jitter_ok,
    );
}
#[test]
fn adversarial_stuck_floor_controller_fails_recovery_gate() {
    counterexample(StepDownAndRecovery, Policy::StuckFloor, Metrics::recovered);
}

#[test]
fn trace_replay_is_policy_independent() {
    let input = trace(TransientStallBurst, 13);
    let a = simulate(TransientStallBurst, &input, false, Policy::Production);
    simulate(TransientStallBurst, &input, true, Policy::StuckHigh);
    let replay = trace(TransientStallBurst, 13);
    assert_eq!(input, replay);
    assert_ne!(input, trace(TransientStallBurst, 14));
    assert_eq!(
        a,
        simulate(TransientStallBurst, &replay, false, Policy::Production)
    );
}

#[test]
fn full_fifo_reports_unsent_key_and_pre_encode_pressure() {
    let link = HostVideoLink::new(CAP);
    link.observe_encoder(link.rates(), test_encoder_profile(false), Some(CAP));
    let mut pipe = Pipe::default();
    let mut delays = Vec::new();
    let mut tick = trace(TransientStallBurst, 1).remove(12);
    // A repair picture bypasses pre-encode deferral but still needs FIFO space.
    tick.stalled_frames = FRAMES;
    pipe.tick(0, &tick, &link, false, &mut delays);
    assert!(link.queue_backpressure.load(Relaxed) > 0);
    let before = link.send_dropped.load(Relaxed);
    tick.stalled_frames = 0;
    pipe.tick(1, &tick, &link, true, &mut delays);
    assert!(link.send_dropped.load(Relaxed) > before);
    assert_eq!(pipe.bytes, 0);
}
