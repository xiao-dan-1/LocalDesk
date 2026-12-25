//! Shared rate and pressure snapshots, video send accounting and telemetry.

use crate::observability::{
    chroma_tag, emit_telemetry, format_utc_rfc3339_ms, log_dropped_events, unix_now_ms,
    BackpressureSummary, TelemetrySummary, TransportSummary, SESSION_STATS_CAPACITY,
};
use anyhow::Result;
use localdesk_core::{CaptureWake, EncodePressure, EncodedPacket, LatencyStats, StageSummary, VideoEncoder};
use localdesk_media::{CodecBackend, DesktopEncoder};
use localdesk_proto::{unix_now_us, ChromaFormat, VideoFrameHeader};
use localdesk_transport::{HostInfo, QuicStatsSnapshot};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::debug;

#[derive(Clone)]
pub(super) struct HostTelemetryMeta {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) chroma: ChromaFormat,
    pub(super) encoder: String,
}

impl HostTelemetryMeta {
    pub(super) fn from_host_info(info: &HostInfo) -> Self {
        Self {
            width: info.width,
            height: info.height,
            chroma: info.chroma,
            encoder: info.encoder_name.clone(),
        }
    }
}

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

type SentFrame = (VideoFrameHeader, usize, u64, Instant);

pub(super) fn spawn_video_send_task(
    video_tx: localdesk_transport::VideoSender,
    mut pkt_rx: mpsc::Receiver<QueuedVideo>,
    counters: Arc<HostSessionCounters>,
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
            let pending = counters.begin_write(Instant::now(), pkt.payload.len());
            if (awaiting_idr && !pkt.header.is_keyframe)
                || queued.generation != counters.pli_requests.load(Ordering::Acquire)
            {
                continue;
            }
            // A delayed delta can still be the final update. Only an accepted
            // request for an independent picture makes the old chain disposable.
            let superseded = async {
                while counters.pli_requests.load(Ordering::Acquire) == queued.generation {
                    counters.repair.notified().await;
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
                    counters.send_dropped.fetch_add(1, Ordering::Relaxed);
                    debug!(target: super::LOG_TARGET, error = %err, "video send ended");
                    break;
                }
            };
            counters.frames_sent.fetch_add(1, Ordering::Relaxed);
            if pkt.header.is_keyframe {
                awaiting_idr = false;
                counters.last_idr_index.store(index, Ordering::Release);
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

pub(super) struct PendingWrite<'a>(&'a HostSessionCounters);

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

impl HostSessionCounters {
    pub(super) fn last_idr_index(&self) -> u64 {
        self.last_idr_index.load(Ordering::Acquire)
    }

    pub(super) fn request_recovery_keyframe(&self) {
        self.pli_requests.fetch_add(1, Ordering::Release);
        self.repair.notify_one();
    }

    pub(super) fn frame_request(&self) -> FrameRequest<'_> {
        let generation = self.pli_requests.load(Ordering::Acquire);
        FrameRequest {
            generation,
            pending: (self.recovered.load(Ordering::Relaxed) != generation)
                .then_some(&self.recovered),
        }
    }

    pub(super) fn new(max_kbps: u32) -> Self {
        Self {
            rates: std::sync::Mutex::new(RateSnapshot::new(max_kbps)),
            ..Self::default()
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

    pub(super) fn observe_encoder(
        &self,
        before: RateSnapshot,
        profile: EncoderProfile,
        accepted: Option<u32>,
    ) -> bool {
        // Only the capture thread writes these two fields. ABR can publish a
        // new target during encode, so merge changes into the live snapshot.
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

    /// Reserve before encoding. Once NVENC has consumed a reference picture
    /// we cannot drop its packet without breaking the subsequent delta chain.
    pub(super) fn reserve_video<'a>(
        &self,
        tx: &'a mpsc::Sender<QueuedVideo>,
        fresh_delta_rate: Option<u32>,
        waker: Option<&Arc<dyn CaptureWake>>,
    ) -> Option<mpsc::Permit<'a, QueuedVideo>> {
        // The sender takes this same lock after dequeue and on write completion.
        // No drain can slip between observing pressure and arming the wake.
        let mut pressure = self.lock_pressure();
        // Only the latest capture matters. Supersede its predecessor's wake,
        // including when the session has closed or an IDR can proceed now.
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
        // Nothing to time or estimate on an empty writer.
        if let (Some(kbps), Some(_)) = (fresh_delta_rate, pressure.pending) {
            // Count queued frames without our permit, but use the remaining
            // space *after* reservation. Otherwise the last-slot guard in
            // EncodePressure is unreachable even during total ACK loss.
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

#[derive(Default)]
pub(super) struct HostSessionCounters {
    pub(super) pressure: std::sync::Mutex<SendPressure>,
    pub(super) rates: std::sync::Mutex<RateSnapshot>,
    pub(super) encode_errors: AtomicU64,
    pub(super) queue_backpressure: AtomicU64,
    pub(super) send_dropped: AtomicU64,
    pli_requests: AtomicU64,
    repair: tokio::sync::Notify,
    pub(super) frames_sent: AtomicU64,
    last_idr_index: AtomicU64,
    recovered: AtomicU64,
}

#[derive(Default, Clone, Copy)]
pub(super) struct HostCounterSnapshot {
    encode_errors: u64,
    queue_backpressure: u64,
    send_dropped: u64,
    pli_requests: u64,
}

impl HostSessionCounters {
    fn snapshot(&self) -> HostCounterSnapshot {
        HostCounterSnapshot {
            encode_errors: self.encode_errors.load(Ordering::Relaxed),
            queue_backpressure: self.queue_backpressure.load(Ordering::Relaxed),
            send_dropped: self.send_dropped.load(Ordering::Relaxed),
            pli_requests: self.pli_requests.load(Ordering::Relaxed),
        }
    }
}

pub(super) struct SentVideoStats<'a> {
    pub(super) frames: u64,
    pub(super) bytes: u64,
    pub(super) idr: u64,
    pub(super) stats: &'a LatencyStats,
}

pub(super) struct HostTelemetryRecorder {
    session_id: u64,
    mode: &'static str,
    peer: String,
    meta: HostTelemetryMeta,
    counters: Arc<HostSessionCounters>,
    session_start: Instant,
    window_start: Instant,
    pub(super) window_stats: LatencyStats,
    pub(super) session_stats: LatencyStats,
    pub(super) win_frames: u64,
    pub(super) win_bytes: u64,
    pub(super) win_idr: u64,
    pub(super) tot_frames: u64,
    pub(super) tot_bytes: u64,
    pub(super) tot_idr: u64,
    prev_counters: HostCounterSnapshot,
    prev_quic: QuicStatsSnapshot,
    base_quic: QuicStatsSnapshot,
}

impl HostTelemetryRecorder {
    pub(super) fn new(
        session_id: u64,
        mode: &'static str,
        peer: String,
        meta: HostTelemetryMeta,
        counters: Arc<HostSessionCounters>,
        initial_quic: QuicStatsSnapshot,
    ) -> Self {
        let now = Instant::now();
        Self {
            session_id,
            mode,
            peer,
            meta,
            counters,
            session_start: now,
            window_start: now,
            window_stats: LatencyStats::new(600),
            session_stats: LatencyStats::new(SESSION_STATS_CAPACITY),
            win_frames: 0,
            win_bytes: 0,
            win_idr: 0,
            tot_frames: 0,
            tot_bytes: 0,
            tot_idr: 0,
            prev_counters: HostCounterSnapshot::default(),
            prev_quic: initial_quic,
            base_quic: initial_quic,
        }
    }

    pub(super) fn record_sent_header(&mut self, header: &VideoFrameHeader, payload_len: usize, sent_done_us: u64) {
        self.meta.width = header.width;
        self.meta.height = header.height;
        let mut ts = header.timestamps;
        ts.present_us = sent_done_us;
        self.window_stats.push_timestamps(ts);
        self.session_stats.push_timestamps(ts);

        let bytes = payload_len as u64;
        self.win_frames += 1;
        self.win_bytes += bytes;
        self.tot_frames += 1;
        self.tot_bytes += bytes;
        if header.is_keyframe {
            self.win_idr += 1;
            self.tot_idr += 1;
        }
    }

    pub(super) fn build_summary(
        &self,
        event: &'static str,
        window_ms: u64,
        elapsed_ms: u64,
        sent: SentVideoStats<'_>,
        counters: HostCounterSnapshot,
        quic_delta: QuicStatsSnapshot,
    ) -> TelemetrySummary {
        let SentVideoStats { frames, bytes, idr, stats } = sent;
        let rep = stats.report();
        let encode_ms: StageSummary = rep.as_ref().map(|r| r.encode).unwrap_or_default();
        let jitter_ms: StageSummary = rep.as_ref().map(|r| r.jitter).unwrap_or_default();
        let active_jitter_ms = rep.as_ref().and_then(|r| r.active_jitter);
        let active_jitter_samples = rep
            .as_ref()
            .map(|r| r.active_jitter_samples as u64)
            .unwrap_or(0);
        let fps = rep.as_ref().map(|r| r.fps).unwrap_or(0.0);
        let stats_samples = stats.len() as u64;
        let stats_truncated = frames > stats_samples;

        TelemetrySummary {
            schema_version: 1,
            ts_utc: format_utc_rfc3339_ms(unix_now_ms()),
            event,
            session_id: self.session_id,
            version: env!("CARGO_PKG_VERSION"),
            role: "host",
            mode: self.mode,
            peer: self.peer.clone(),
            width: self.meta.width,
            height: self.meta.height,
            chroma: chroma_tag(self.meta.chroma),
            encoder: self
                .counters
                .rates()
                .encoder
                .map_or_else(|| self.meta.encoder.clone(), |e| e.name.into()),
            decoder: None,
            elapsed_ms,
            window_ms,
            encode_ms,
            net_ms: None,
            decode_ms: None,
            decode_queue_ms: None,
            decode_exec_ms: None,
            present_ms: None,
            total_ms: None,
            clock_offset_us: 0,
            ping_min_rtt_ms: None,
            frames,
            stats_samples,
            stats_truncated,
            fps,
            inter_frame_jitter_ms: jitter_ms,
            active_jitter_ms,
            active_jitter_samples,
            // Host present_us is send completion, not a Viewer presentation.
            transit_jitter_ms: None,
            backpressure: BackpressureSummary {
                frames_dropped: counters.send_dropped,
                queue_overwrites: 0,
                queue_backpressure: counters.queue_backpressure,
                seq_gap_dropped: 0,
                codec_errors: counters.encode_errors,
            },
            transport: TransportSummary::from_quic(
                &quic_delta,
                bytes,
                window_ms,
                idr,
                counters.pli_requests,
            ),
            log_dropped_events: log_dropped_events(),
        }
    }

    pub(super) fn emit_interval(&mut self, cur_quic: QuicStatsSnapshot) {
        let window_ms = self.window_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let elapsed_ms = self.session_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let cur_counters = self.counters.snapshot();
        let delta_counters = HostCounterSnapshot {
            encode_errors: cur_counters.encode_errors.saturating_sub(self.prev_counters.encode_errors),
            queue_backpressure: cur_counters
                .queue_backpressure
                .saturating_sub(self.prev_counters.queue_backpressure),
            send_dropped: cur_counters.send_dropped.saturating_sub(self.prev_counters.send_dropped),
            pli_requests: cur_counters.pli_requests.saturating_sub(self.prev_counters.pli_requests),
        };
        let quic_delta = cur_quic.delta_since(&self.prev_quic);

        let summary = self.build_summary(
            "interval",
            window_ms,
            elapsed_ms,
            SentVideoStats {
                frames: self.win_frames,
                bytes: self.win_bytes,
                idr: self.win_idr,
                stats: &self.window_stats,
            },
            delta_counters,
            quic_delta,
        );
        emit_telemetry(&summary);

        self.window_stats.clear();
        self.window_start = Instant::now();
        self.win_frames = 0;
        self.win_bytes = 0;
        self.win_idr = 0;
        self.prev_counters = cur_counters;
        self.prev_quic = cur_quic;
    }

    pub(super) fn emit_session_end(&self, cur_quic: QuicStatsSnapshot) {
        let elapsed_ms = self.session_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let cur_counters = self.counters.snapshot();
        let quic_tot = cur_quic.delta_since(&self.base_quic);
        let summary = self.build_summary(
            "session_end",
            elapsed_ms,
            elapsed_ms,
            SentVideoStats {
                frames: self.tot_frames,
                bytes: self.tot_bytes,
                idr: self.tot_idr,
                stats: &self.session_stats,
            },
            cur_counters,
            quic_tot,
        );
        emit_telemetry(&summary);
    }
}
