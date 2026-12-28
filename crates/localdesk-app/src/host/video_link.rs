//! Hot-path video sending, backpressure, bitrate handoff and recovery epochs.

use anyhow::Result;
use localdesk_core::{CaptureWake, EncodePressure, EncodedPacket, VideoEncoder};
use localdesk_media::{CodecBackend, DesktopEncoder};
use localdesk_proto::unix_now_us;
use localdesk_proto::VideoFrameHeader;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::debug;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EncoderProfile {
    pub(super) name: &'static str,
    pub(super) backend: CodecBackend,
    pub(super) needs_drop_spacing: bool,
}

impl EncoderProfile {
    pub(super) fn current(encoder: &DesktopEncoder) -> Self {
        Self {
            name: encoder.name(),
            backend: encoder.backend(),
            needs_drop_spacing: encoder.needs_drop_spacing(),
        }
    }
}

#[derive(Default, Clone, Copy, Debug)]
pub(super) struct RateSnapshot {
    pub(super) published_kbps: u32,
    pub(super) accepted_kbps: Option<u32>,
    pub(super) encoder: Option<EncoderProfile>,
}

impl RateSnapshot {
    fn new(max_kbps: u32) -> Self {
        let initial = max_kbps.max(500);
        Self {
            published_kbps: initial,
            ..Self::default()
        }
    }

    // The encoder may change on either the rate update or the ensuing upload.
    // A failed encode does not undo an already successful reconfiguration.
    pub(super) fn observe(&mut self, encoder: EncoderProfile, accepted: Option<u32>) -> bool {
        if let Some(kbps) = accepted {
            self.accepted_kbps = Some(kbps);
        }
        self.encoder.replace(encoder) != Some(encoder)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeyframeCause {
    /// External viewer PLI. Advances the video epoch and increments telemetry.
    ExternalPli,
    /// Internal reference-chain invalidation. Advances the video epoch only.
    InternalReset,
}

type SentFrame = (VideoFrameHeader, usize, u64, Instant);

pub(super) fn spawn_video_send_task(
    video_tx: localdesk_transport::VideoSender,
    mut pkt_rx: mpsc::Receiver<QueuedVideo>,
    link: Arc<HostVideoLink>,
    stop_flag: Arc<AtomicBool>,
) -> (
    mpsc::UnboundedReceiver<SentFrame>,
    tokio::task::JoinHandle<()>,
) {
    let (sent_tx, sent_rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        let mut awaiting_idr = false;
        while let Some(queued) = pkt_rx.recv().await {
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            // Even discarding an obsolete generation returns a queue slot.
            let pkt = queued.packet;
            let pending = link.begin_write(Instant::now(), pkt.payload.len());
            if (awaiting_idr && !pkt.header.is_keyframe)
                || queued.generation != link.video_epoch()
            {
                continue;
            }
            // A delayed delta can still be the final update. Only an accepted
            // request for an independent picture makes the old chain disposable.
            let superseded = async {
                while link.video_epoch() == queued.generation {
                    link.repair.notified().await;
                }
            };
            let result = video_tx.send_video_frame_until(&pkt, superseded).await;
            drop(pending);
            let index = match result {
                Ok(Some(index)) => index,
                Ok(None) => {
                    // STOP_SENDING can beat the reliable PLI. Keep the
                    // session alive but never send dependencies of this frame.
                    awaiting_idr = true;
                    continue;
                }
                Err(err) => {
                    link.send_dropped.fetch_add(1, Ordering::Relaxed);
                    debug!(target: super::LOG_TARGET, error = %err, "video send ended");
                    break;
                }
            };
            link.frames_sent.fetch_add(1, Ordering::Relaxed);
            if pkt.header.is_keyframe {
                awaiting_idr = false;
                link.last_idr_index.store(index, Ordering::Release);
            }
            if sent_tx
                .send((pkt.header, pkt.payload.len(), unix_now_us(), Instant::now()))
                .is_err()
            {
                break;
            }
        }
    });
    (sent_rx, handle)
}

/// Samples only completed writes. Expire inflation after an idle period.
#[derive(Default)]
pub(super) struct RecentRtt(VecDeque<(Instant, u64)>);
impl RecentRtt {
    pub(super) fn due(&self, now: Instant) -> bool {
        self.0.back().is_none_or(|(at, _)| now.duration_since(*at) >= Duration::from_millis(10))
    }
    pub(super) fn sample(&mut self, now: Instant, rtt: u64) -> u64 {
        while self
            .0
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) > Duration::from_millis(300))
        {
            self.0.pop_front();
        }
        if rtt == 0 {
            return 0;
        }
        self.0.push_back((now, rtt));
        let min = self.0.iter().map(|&(_, r)| r).min().unwrap_or(rtt);
        rtt.saturating_sub(min)
    }
}

#[derive(Default)]
pub(super) struct SendPressure {
    pending: Option<(Instant, usize)>,
    pub(super) rtt: Option<(Instant, u64)>,
    on_space: Option<Arc<dyn CaptureWake>>,
    on_completion: Option<Arc<dyn CaptureWake>>,
}

impl SendPressure {
    pub(super) fn sample(&self, now: Instant, queued: usize, target_kbps: u32) -> Option<EncodePressure> {
        let (start, recent_bytes) = self.pending?;
        let rtt_rise_us = self
            .rtt
            .filter(|(at, _)| {
                now.checked_duration_since(*at)
                    .is_some_and(|age| age <= Duration::from_millis(150))
            })
            .map_or(0, |(_, rise)| rise);
        Some(EncodePressure {
            pending_us: now
                .saturating_duration_since(start)
                .as_micros()
                .min(u64::MAX as u128) as u64,
            queued,
            recent_bytes,
            rtt_rise_us,
            target_kbps,
        })
    }
}

pub(super) struct PendingWrite<'a>(&'a HostVideoLink);

impl Drop for PendingWrite<'_> {
    fn drop(&mut self) {
        let wake = {
            let mut pressure = self.0.lock_pressure();
            pressure.pending = None;
            pressure.on_completion.take()
        };
        if let Some(wake) = wake {
            wake.wake();
        }
    }
}

pub(super) struct QueuedVideo {
    pub(super) packet: EncodedPacket,
    generation: u64,
}

// A PLI arriving during encode belongs to the next frame. Only the single
// capture thread acknowledges requests, using the generation it saw at start.
pub(super) struct FrameRequest<'a> {
    generation: u64,
    pending: Option<&'a AtomicU64>,
}

impl FrameRequest<'_> {
    pub(super) fn needs_keyframe(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn complete(self, packet: EncodedPacket) -> Result<QueuedVideo> {
        if let Some(recovered) = self.pending {
            anyhow::ensure!(
                packet.header.is_keyframe,
                "encoder did not honor recovery request"
            );
            recovered.store(self.generation, Ordering::Relaxed);
        }
        Ok(QueuedVideo {
            packet,
            generation: self.generation,
        })
    }
}

impl HostVideoLink {
    pub(super) fn last_idr_index(&self) -> u64 {
        self.last_idr_index.load(Ordering::Acquire)
    }

    pub(super) fn record_pli(&self, origin: crate::pli::PliOrigin, decision: crate::pli::Admission) {
        let source = if origin == crate::pli::PliOrigin::User { &self.pli_user } else { &self.pli_auto };
        source.fetch_add(1, Ordering::Relaxed);
        if decision == crate::pli::Admission::Deferred {
            self.pli_deferred.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn request_keyframe(&self, cause: KeyframeCause) {
        if matches!(cause, KeyframeCause::ExternalPli) {
            self.pli_requests.fetch_add(1, Ordering::Relaxed);
        }
        self.video_epoch.fetch_add(1, Ordering::Release);
        self.repair.notify_one();
    }

    pub(super) fn video_epoch(&self) -> u64 {
        self.video_epoch.load(Ordering::Acquire)
    }

    pub(super) fn frame_request(&self) -> FrameRequest<'_> {
        let generation = self.video_epoch();
        FrameRequest {
            generation,
            pending: (self.recovered_epoch.load(Ordering::Relaxed) != generation)
                .then_some(&self.recovered_epoch),
        }
    }

    pub(super) fn new(max_kbps: u32) -> Self {
        Self {
            pressure: std::sync::Mutex::default(),
            rates: std::sync::Mutex::new(RateSnapshot::new(max_kbps)),
            inline_header_violations: AtomicU64::new(0),
            encode_errors: AtomicU64::new(0),
            queue_backpressure: AtomicU64::new(0),
            send_dropped: AtomicU64::new(0),
            repair: tokio::sync::Notify::new(),
            frames_sent: AtomicU64::new(0),
            last_idr_index: AtomicU64::new(0),
            video_epoch: AtomicU64::new(1),
            recovered_epoch: AtomicU64::new(0),
            pli_requests: AtomicU64::new(0),
            pli_user: AtomicU64::new(0),
            pli_auto: AtomicU64::new(0),
            pli_deferred: AtomicU64::new(0),
        }
    }

    pub(super) fn lock_rates(&self) -> std::sync::MutexGuard<'_, RateSnapshot> {
        self.rates.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn lock_pressure(&self) -> std::sync::MutexGuard<'_, SendPressure> {
        self.pressure.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn rates(&self) -> RateSnapshot {
        *self.lock_rates()
    }

    pub(super) fn current_encoder_name(&self) -> Option<&'static str> {
        self.lock_rates().encoder.map(|profile| profile.name)
    }

    pub(super) fn observe_encoder(
        &self,
        before: RateSnapshot,
        profile: EncoderProfile,
        accepted: Option<u32>,
    ) -> bool {
        if before.encoder == Some(profile)
            && (accepted.is_none() || before.accepted_kbps == accepted)
        {
            return false;
        }
        self.lock_rates().observe(profile, accepted)
    }

    pub(super) fn begin_write(&self, now: Instant, bytes: usize) -> PendingWrite<'_> {
        let wake = {
            let mut pressure = self.lock_pressure();
            pressure.pending = Some((now, bytes));
            pressure.on_space.take()
        };
        if let Some(wake) = wake {
            wake.wake();
        }
        PendingWrite(self)
    }

    pub(super) fn reserve_video<'a>(
        &self,
        tx: &'a mpsc::Sender<QueuedVideo>,
        fresh_delta_rate: Option<u32>,
        waker: Option<&Arc<dyn CaptureWake>>,
    ) -> Option<mpsc::Permit<'a, QueuedVideo>> {
        let mut pressure = self.lock_pressure();
        pressure.on_completion = None;
        pressure.on_space = None;
        let permit = match tx.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(())) => {
                pressure.on_space = waker.cloned();
                return None;
            }
            Err(mpsc::error::TrySendError::Closed(())) => return None,
        };
        if let (Some(kbps), Some(_)) = (fresh_delta_rate, pressure.pending) {
            let remaining = tx.capacity();
            let queued = tx.max_capacity() - remaining - 1;
            if pressure
                .sample(Instant::now(), queued, kbps)
                .is_some_and(|p| p.defer(false, remaining))
            {
                pressure.on_completion = waker.cloned();
                return None;
            }
        }
        Some(permit)
    }
}

pub(super) struct HostVideoLink {
    pub(super) pressure: std::sync::Mutex<SendPressure>,
    pub(super) rates: std::sync::Mutex<RateSnapshot>,
    pub(super) inline_header_violations: AtomicU64,
    pub(super) encode_errors: AtomicU64,
    pub(super) queue_backpressure: AtomicU64,
    pub(super) send_dropped: AtomicU64,
    pli_requests: AtomicU64,
    pli_user: AtomicU64,
    pli_auto: AtomicU64,
    pli_deferred: AtomicU64,
    repair: tokio::sync::Notify,
    pub(super) frames_sent: AtomicU64,
    last_idr_index: AtomicU64,
    video_epoch: AtomicU64,
    recovered_epoch: AtomicU64,
}

impl Default for HostVideoLink {
    fn default() -> Self {
        Self::new(0)
    }
}

#[derive(Default, Clone, Copy)]
pub(super) struct HostCounterSnapshot {
    pub(super) encode_errors: u64,
    pub(super) queue_backpressure: u64,
    pub(super) send_dropped: u64,
    pub(super) pli_requests: u64,
    pub(super) pli_user: u64,
    pub(super) pli_auto: u64,
    pub(super) pli_deferred: u64,
}

impl HostVideoLink {
    pub(super) fn snapshot_counters(&self) -> HostCounterSnapshot {
        HostCounterSnapshot {
            // Preserve the telemetry schema: both failures count as codec errors.
            encode_errors: self.encode_errors.load(Ordering::Relaxed)
                .saturating_add(self.inline_header_violations.load(Ordering::Relaxed)),
            queue_backpressure: self.queue_backpressure.load(Ordering::Relaxed),
            send_dropped: self.send_dropped.load(Ordering::Relaxed),
            pli_requests: self.pli_requests.load(Ordering::Relaxed),
            pli_user: self.pli_user.load(Ordering::Relaxed),
            pli_auto: self.pli_auto.load(Ordering::Relaxed),
            pli_deferred: self.pli_deferred.load(Ordering::Relaxed),
        }
    }
}
