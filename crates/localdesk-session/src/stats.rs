use localdesk_core::ClockOffsetEstimator;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::Duration,
};
pub struct SessionStatsSnapshot {
    pub counters: SessionCounterSnapshot,
    pub transport: localdesk_transport::QuicStatsSnapshot,
}
const RECONNECT_INITIAL_DELAY: Duration = Duration::from_millis(500);
const RECONNECT_MAX_DELAY: Duration = Duration::from_millis(5000);

#[derive(Clone, Debug)]
pub struct ReconnectPolicy {
    initial: Duration,
    max: Duration,
    current: Duration,
    attempt: u32,
}

impl ReconnectPolicy {
    pub fn new(initial: Duration, max: Duration) -> Self {
        let initial = initial.max(Duration::from_millis(10));
        let max = max.max(initial);
        Self {
            initial,
            max,
            current: initial,
            attempt: 0,
        }
    }

    pub fn next_delay(&mut self) -> (u32, Duration) {
        self.attempt = self.attempt.saturating_add(1);
        let delay = self.current.min(self.max);
        self.current = self.current.saturating_mul(2).min(self.max);
        (self.attempt, delay)
    }

    pub fn reset(&mut self) {
        self.attempt = 0;
        self.current = self.initial;
    }
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self::new(RECONNECT_INITIAL_DELAY, RECONNECT_MAX_DELAY)
    }
}

pub struct SessionTelemetryCounters {
    pub video_bytes: AtomicU64,
    pub frames_received: AtomicU64,
    pub idr_frames: AtomicU64,
    pub seq_gap_dropped: AtomicU64,
    pub decode_errors: AtomicU64,
    pub present_overwritten: AtomicU64,
    pub pli_requests: AtomicU64,
    pub pli_user: AtomicU64,
    pub pli_network: AtomicU64,
    pub pli_consumer: AtomicU64,
    pub probe_clock: Mutex<ClockOffsetEstimator>,
}

impl Default for SessionTelemetryCounters {
    fn default() -> Self {
        Self {
            video_bytes: AtomicU64::new(0),
            frames_received: AtomicU64::new(0),
            idr_frames: AtomicU64::new(0),
            seq_gap_dropped: AtomicU64::new(0),
            decode_errors: AtomicU64::new(0),
            present_overwritten: AtomicU64::new(0),
            pli_requests: AtomicU64::new(0),
            pli_user: AtomicU64::new(0),
            pli_network: AtomicU64::new(0),
            pli_consumer: AtomicU64::new(0),
            probe_clock: Mutex::default(),
        }
    }
}

#[derive(Default, Clone, Copy)]
pub struct SessionCounterSnapshot {
    pub video_bytes: u64,
    pub frames_received: u64,
    pub idr_frames: u64,
    pub seq_gap_dropped: u64,
    pub decode_errors: u64,
    pub present_overwritten: u64,
    pub pli_requests: u64,
    pub pli_user: u64,
    pub pli_network: u64,
    pub pli_consumer: u64,
}

impl SessionTelemetryCounters {
    pub fn probe_clock(&self) -> Option<(i64, u64)> {
        self.probe_clock.lock().ok()?.best()
    }

    pub fn ping_min_rtt_ms(&self) -> Option<f64> {
        self.probe_clock().map(|(_, rtt)| rtt as f64 / 1000.0)
    }

    pub fn snapshot(&self) -> SessionCounterSnapshot {
        SessionCounterSnapshot {
            video_bytes: self.video_bytes.load(Ordering::Relaxed),
            frames_received: self.frames_received.load(Ordering::Relaxed),
            idr_frames: self.idr_frames.load(Ordering::Relaxed),
            seq_gap_dropped: self.seq_gap_dropped.load(Ordering::Relaxed),
            decode_errors: self.decode_errors.load(Ordering::Relaxed),
            present_overwritten: self.present_overwritten.load(Ordering::Relaxed),
            pli_requests: self.pli_requests.load(Ordering::Relaxed),
            pli_user: self.pli_user.load(Ordering::Relaxed),
            pli_network: self.pli_network.load(Ordering::Relaxed),
            pli_consumer: self.pli_consumer.load(Ordering::Relaxed),
        }
    }
}
