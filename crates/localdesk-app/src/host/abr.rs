//! PLI throttling and adaptive bitrate decisions for the active encoder.

use super::telemetry::{EncoderProfile, HostSessionCounters};
use crate::pli::PliOrigin;
use anyhow::Result;
use localdesk_core::{AbrAdmission, AbrCadence, AbrController, AbrSample};
use localdesk_transport::QuicStatsSnapshot;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tracing::info;

pub(super) const ABR_TICK_INTERVAL: Duration = Duration::from_millis(500);
// FFmpeg HEVC NVENC emits an IDR on each rate change. Keep the first drop immediate,
// then re-evaluate against the published cap when the encoder can change again.
const NVENC_DROP_INTERVAL: Duration = Duration::from_secs(2);

pub(super) struct PliThrottle {
    last_accepted: Option<Instant>,
    min_interval: Duration,
    deferred_failure: Option<u64>,
}

impl PliThrottle {
    pub(super) fn new(min_interval: Duration) -> Self {
        Self {
            last_accepted: None,
            min_interval,
            deferred_failure: None,
        }
    }

    pub(super) fn allow(&mut self, origin: PliOrigin, now: Instant) -> bool {
        if origin == PliOrigin::User
            || self
                .last_accepted
                .is_none_or(|prev| now.duration_since(prev) >= self.min_interval)
        {
            self.last_accepted = Some(now);
            self.deferred_failure = None;
            true
        } else {
            if let PliOrigin::FailedStream(index) = origin {
                self.deferred_failure = Some(self.deferred_failure.map_or(index, |i| i.max(index)));
            }
            false
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deferred_failure?;
        Some(self.last_accepted? + self.min_interval)
    }

    pub(super) fn retry_due(&mut self, now: Instant, last_idr: u64) -> bool {
        if !self.deadline().is_some_and(|at| now >= at) {
            return false;
        }
        // A newer IDR repairs every older failure. Receiving an IDR on the
        // failed stream itself is impossible, so equality still needs repair.
        self.deferred_failure.take().is_some_and(|i| last_idr <= i)
            && self.allow(PliOrigin::Recovery, now)
    }
}

pub(super) fn should_apply_abr_reconfig(
    published_kbps: u32,
    desired_kbps: u32,
    max_kbps: u32,
    sample: &AbrSample,
    elapsed_since_publish: Option<Duration>,
) -> bool {
    if desired_kbps == published_kbps {
        return false;
    }
    if desired_kbps < published_kbps {
        let effective_desired_kbps = sample.effective_budget_kbps(desired_kbps);
        if sample.queue_backpressure == 0
            && u64::from(effective_desired_kbps) > u64::from(sample.measured_kbps) * 115 / 100
        {
            return false;
        }
        return sample.queue_backpressure >= 4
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

pub(super) struct HostAbrLoop {
    pub(super) abr: AbrController,
    max_bitrate_kbps: u32,
    max_fps: u32,
    last_publish_at: Option<Instant>,
    last_drop_at: Option<Instant>,
    last_sample_at: Option<Instant>,
    last_encoder: Option<EncoderProfile>,
    prev_quic: QuicStatsSnapshot,
    prev_frames: u64,
    prev_qbp: u64,
    prev_drop: u64,
}

impl HostAbrLoop {
    pub(super) fn new(
        max_bitrate_kbps: u32,
        max_fps: u32,
        initial_quic: QuicStatsSnapshot,
    ) -> Self {
        Self {
            abr: AbrController::new(max_bitrate_kbps),
            max_bitrate_kbps: max_bitrate_kbps.max(500),
            max_fps,
            last_publish_at: None,
            last_drop_at: None,
            last_sample_at: None,
            last_encoder: None,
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
        let published_kbps = rates.published_kbps;
        if self.last_encoder != rates.encoder {
            self.abr.discard_deferred_steps();
            self.last_encoder = rates.encoder;
        }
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
            cadence: Some(AbrCadence {
                max_fps: self.max_fps,
                interval_us: interval.as_micros().min(u128::from(u64::MAX)) as u64,
            }),
        };
        let elapsed = self.last_publish_at.map(|t| now.duration_since(t));
        let native = rates.encoder.is_some_and(|e| e.backend.is_native());
        let decision = self.abr.update_with_policy(sample, |target| {
            if target > published_kbps && native {
                // Native reconfiguration keeps the reference chain. The
                // controller already requires cooldown and clean, busy ticks.
                return AbrAdmission::Publish;
            }
            if !should_apply_abr_reconfig(
                published_kbps,
                target,
                self.max_bitrate_kbps,
                &sample,
                elapsed,
            ) {
                return if target > published_kbps {
                    AbrAdmission::Defer
                } else {
                    AbrAdmission::Reject
                };
            }
            if space_drops && target < published_kbps
                && self.last_drop_at.is_some_and(|t| now.duration_since(t) < NVENC_DROP_INTERVAL)
            {
                return AbrAdmission::Defer;
            }
            AbrAdmission::Publish
        });
        if let Some(decision) = decision {
            let desired_kbps = decision.new_bitrate_kbps;
            let dropping = desired_kbps < published_kbps;
            let reason = decision.reason;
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
