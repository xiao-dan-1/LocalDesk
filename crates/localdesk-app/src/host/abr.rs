//! PLI throttling and adaptive bitrate decisions for the active encoder.

use super::telemetry::HostSessionCounters;
use crate::pli::PliOrigin;
use anyhow::Result;
use localdesk_core::{AbrController, AbrSample};
use localdesk_transport::QuicStatsSnapshot;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tracing::info;

pub(super) const PLI_MIN_INTERVAL: Duration = Duration::from_millis(250);
pub(super) const ABR_TICK_INTERVAL: Duration = Duration::from_millis(500);
// FFmpeg HEVC NVENC emits an IDR on each rate change. Keep the first drop immediate,
// then collapse successive cuts into the latest still-congested target.
const NVENC_DROP_INTERVAL: Duration = Duration::from_secs(2);

pub(super) struct PliThrottle {
    last_accepted: Option<Instant>,
    min_interval: Duration,
}

impl PliThrottle {
    pub(super) fn new(min_interval: Duration) -> Self {
        Self {
            last_accepted: None,
            min_interval,
        }
    }

    pub(super) fn allow(&mut self, origin: PliOrigin, now: Instant) -> bool {
        if origin == PliOrigin::User
            || self
                .last_accepted
                .is_none_or(|prev| now.duration_since(prev) >= self.min_interval)
        {
            self.last_accepted = Some(now);
            true
        } else {
            false
        }
    }
}

pub(super) fn should_apply_abr_reconfig(
    published_kbps: u32,
    desired_kbps: u32,
    max_kbps: u32,
    measured_kbps: u32,
    backpressure: u64,
    elapsed_since_publish: Option<Duration>,
) -> bool {
    if desired_kbps == published_kbps {
        return false;
    }
    if desired_kbps < published_kbps {
        if backpressure == 0 && desired_kbps > measured_kbps.saturating_mul(115) / 100 {
            return false;
        }
        return backpressure >= 4
            || desired_kbps <= published_kbps.saturating_mul(75) / 100
            || elapsed_since_publish.is_none_or(|d| d >= Duration::from_millis(2500));
    }
    elapsed_since_publish.is_none_or(|d| d >= Duration::from_millis(3000))
        && (desired_kbps == max_kbps || desired_kbps >= published_kbps.saturating_mul(145) / 100)
}

pub(super) fn after_rate_update<T>(
    update: Result<u32>,
    encode: impl FnOnce() -> Result<T>,
) -> (Option<u32>, Result<T>) {
    match update {
        Ok(accepted) => (Some(accepted), encode()),
        Err(error) => (None, Err(error)),
    }
}

/// A half-weight exponential average plus three consecutive votes. A single
/// spike must not earn further votes while its tail is still in the average.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct FpsFilter {
    average: Option<f64>,
    candidate: u32,
    votes: u8,
}

impl FpsFilter {
    pub(super) fn sample(&mut self, frames: u64, interval: Duration, max: u32) -> Option<u32> {
        if frames < 3 || interval.is_zero() {
            *self = Self::default();
            return None;
        }
        let raw = (frames as f64 / interval.as_secs_f64()).min(f64::from(max));
        let avg = self.average.map_or(raw, |prev| (prev + raw) * 0.5);
        self.average = Some(avg);
        let bucket = |fps: f64| {
            [15, 20, 30, 45, 60, max]
                .into_iter()
                .filter(|&v| v <= max)
                .min_by_key(|&v| v.abs_diff(fps.round() as u32))
                .unwrap_or(max)
        };
        let next = bucket(avg);
        if next != self.candidate {
            self.candidate = next;
            self.votes = 0;
        }
        if next != bucket(raw) {
            self.votes = 0;
            return None;
        }
        self.votes = self.votes.saturating_add(1);
        (self.votes == 3).then_some(next)
    }
}

pub(super) struct HostAbrLoop {
    pub(super) abr: AbrController,
    max_bitrate_kbps: u32,
    last_publish_at: Option<Instant>,
    last_drop_at: Option<Instant>,
    last_sample_at: Option<Instant>,
    prev_quic: QuicStatsSnapshot,
    prev_frames: u64,
    prev_qbp: u64,
    prev_drop: u64,
}

impl HostAbrLoop {
    pub(super) fn new(max_bitrate_kbps: u32, initial_quic: QuicStatsSnapshot) -> Self {
        Self {
            abr: AbrController::new(max_bitrate_kbps),
            max_bitrate_kbps: max_bitrate_kbps.max(500),
            last_publish_at: None,
            last_drop_at: None,
            last_sample_at: None,
            prev_quic: initial_quic,
            prev_frames: 0,
            prev_qbp: 0,
            prev_drop: 0,
        }
    }

    pub(super) fn step(&mut self, cur_quic: QuicStatsSnapshot, counters: &HostSessionCounters) {
        self.step_at(cur_quic, counters, Instant::now());
    }

    pub(super) fn step_at(&mut self, cur_quic: QuicStatsSnapshot, counters: &HostSessionCounters, now: Instant) {
        let qd = cur_quic.delta_since(&self.prev_quic);
        self.prev_quic = cur_quic;

        let cur_frames = counters.frames_sent.load(Ordering::Relaxed);
        let cur_qbp = counters.queue_backpressure.load(Ordering::Relaxed);
        let cur_drop = counters.send_dropped.load(Ordering::Relaxed);
        let d_frames = cur_frames.saturating_sub(self.prev_frames);
        let d_qbp = cur_qbp.saturating_sub(self.prev_qbp);
        let d_drop = cur_drop.saturating_sub(self.prev_drop);
        self.prev_frames = cur_frames;
        self.prev_qbp = cur_qbp;
        self.prev_drop = cur_drop;

        let interval = self
            .last_sample_at
            .replace(now)
            .map_or(ABR_TICK_INTERVAL, |prev| now.duration_since(prev));
        let measured_kbps = (u128::from(qd.udp_tx_bytes) * 8_000 / interval.as_micros().max(1))
            .min(u128::from(u32::MAX)) as u32;
        let mut rates = counters.lock_rates();
        // Publish under the same lock as bitrate, including ticks on which
        // the bitrate gate defers an adjustment.
        rates.sample_fps(d_frames, interval);
        let published_kbps = rates.published_kbps;
        let space_drops = rates.encoder.is_some_and(|e| e.needs_drop_spacing);
        let sample = AbrSample {
            measured_kbps,
            applied_kbps: Some(rates.accepted_kbps.unwrap_or(published_kbps)),
            rtt_us: qd.rtt_us,
            min_rtt_us: qd.min_rtt_us,
            sent_packets: qd.sent_packets,
            lost_packets: qd.lost_packets,
            congestion_events: qd.congestion_events,
            queue_backpressure: d_qbp,
            send_dropped: d_drop,
            active_frames: d_frames,
        };
        let decision = self.abr.update(sample);
        let desired_kbps = self.abr.current_bitrate_kbps();
        rates.desired_kbps = desired_kbps;
        // Recheck the current target, never replay a stale increase or a suppressed drop.
        let reason = if desired_kbps > published_kbps {
            self.abr.recovery_ready().then_some(
                decision.map_or("deferred_recovery", |dec| dec.reason),
            )
        } else if space_drops && self.abr.congested_at_floor() {
            Some("congestion_at_floor")
        } else {
            decision
                .filter(|dec| dec.new_bitrate_kbps < dec.old_bitrate_kbps)
                .map(|dec| dec.reason)
        };
        if let Some(reason) = reason {
            let dropping = desired_kbps < published_kbps;
            if space_drops
                && dropping
                && self.last_drop_at.is_some_and(|t| now.duration_since(t) < NVENC_DROP_INTERVAL)
            {
                return;
            }
            let elapsed = self.last_publish_at.map(|t| now.duration_since(t));
            if !should_apply_abr_reconfig(
                published_kbps,
                desired_kbps,
                self.max_bitrate_kbps,
                measured_kbps,
                d_qbp,
                elapsed,
            ) {
                return;
            }
            rates.published_kbps = desired_kbps;
            drop(rates);
            self.last_publish_at = Some(now);
            self.last_drop_at = dropping.then_some(now);
            let loss_pct = if qd.sent_packets > 0 {
                (qd.lost_packets as f64 * 100.0) / qd.sent_packets as f64
            } else {
                0.0
            };
            info!(target: super::LOG_TARGET,
                old_kbps = published_kbps,
                new_kbps = desired_kbps,
                max_kbps = self.max_bitrate_kbps,
                measured_kbps,
                reason,
                rtt_ms = qd.rtt_us as f64 / 1000.0,
                min_rtt_ms = qd.min_rtt_us as f64 / 1000.0,
                loss_pct = format!("{loss_pct:.2}"),
                congestion_events = qd.congestion_events,
                backpressure = d_qbp,
                "ABR adjusted target encoder bitrate"
            );
        }
    }
}
