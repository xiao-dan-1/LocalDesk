//! Reconnect backoff and per-session telemetry.

use crate::observability::{
    chroma_tag, emit_telemetry, format_utc_rfc3339_ms, log_dropped_events, unix_now_ms,
    BackpressureSummary, TelemetryJsonRecord, TransportSummary, SESSION_STATS_CAPACITY,
    TELEMETRY_INTERVAL,
};
use crate::osd::OsdSourceSnapshot;
use localdesk_core::{LatencyStats, StageSummary};
use localdesk_proto::{ChromaFormat, FrameTimestamps};
use localdesk_transport::{QuicStatsSnapshot, SessionHandle};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub(crate) use localdesk_session::{ReconnectPolicy,SessionTelemetryCounters as ViewerTelemetryCounters, SessionCounterSnapshot as ViewerCounterSnapshot};
#[derive(Clone)]
pub(crate) struct ViewerTelemetryMeta {
    pub(super) peer: String,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(crate) chroma: ChromaFormat,
    pub(crate) encoder: String,
    pub(crate) decoder: Arc<Mutex<String>>,
}

pub(crate) struct ViewerTelemetryRecorder {
    session_id: u64,
    mode: &'static str,
    meta: ViewerTelemetryMeta,
    conn_handle: SessionHandle,
    pub(super) counters: Arc<ViewerTelemetryCounters>,
    clock_offset_us: Arc<AtomicI64>,
    session_start: Instant,
    window_start: Instant,
    window_stats: LatencyStats,
    session_stats: LatencyStats,
    win_presented: u64,
    tot_presented: u64,
    prev_counters: ViewerCounterSnapshot,
    prev_quic: QuicStatsSnapshot,
    base_quic: QuicStatsSnapshot,
}

struct ViewerSummaryInput<'a> {
    event: &'static str,
    elapsed_ms: u64,
    window_ms: u64,
    rep: Option<&'a localdesk_core::LatencyReport>,
    frames: u64,
    stats_samples: u64,
    stats_truncated: bool,
    backpressure: BackpressureSummary,
    transport: TransportSummary,
}

impl ViewerTelemetryRecorder {
    pub(crate) fn new(
        session_id: u64,
        mode: &'static str,
        meta: ViewerTelemetryMeta,
        conn_handle: SessionHandle,
        counters: Arc<ViewerTelemetryCounters>,
        clock_offset_us: Arc<AtomicI64>,
    ) -> Self {
        let initial_quic = conn_handle.stats();
        let now = Instant::now();
        Self {
            session_id,
            mode,
            meta,
            conn_handle,
            counters,
            clock_offset_us,
            session_start: now,
            window_start: now,
            window_stats: LatencyStats::new(600),
            session_stats: LatencyStats::new(SESSION_STATS_CAPACITY),
            win_presented: 0,
            tot_presented: 0,
            prev_counters: ViewerCounterSnapshot::default(),
            prev_quic: initial_quic,
            base_quic: initial_quic,
        }
    }

    pub(crate) fn record_presented(&mut self, ts: FrameTimestamps, offset_us: i64, decode_start_us: u64) {
        self.window_stats
            .push_timestamps_with_decode_start(ts, offset_us, decode_start_us);
        self.session_stats
            .push_timestamps_with_decode_start(ts, offset_us, decode_start_us);
        self.win_presented += 1;
        self.tot_presented += 1;
    }

    pub(super) fn update_resolution(&mut self, width: u32, height: u32) {
        self.meta.width = width;
        self.meta.height = height;
    }

    pub(super) fn osd_source_snapshot(&self) -> OsdSourceSnapshot {
        let cur = self.counters.snapshot();
        let ping_min_rtt_ms = self.counters.ping_min_rtt_ms();
        let decoder = self
            .meta
            .decoder
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "unknown".to_string());
        OsdSourceSnapshot {
            session_id: self.session_id,
            width: self.meta.width,
            height: self.meta.height,
            chroma: chroma_tag(self.meta.chroma),
            encoder: self.meta.encoder.clone(),
            decoder,
            video_bytes: cur.video_bytes,
            presented_frames: self.tot_presented,
            seq_gap_dropped: cur.seq_gap_dropped,
            present_overwritten: cur.present_overwritten,
            pli_requests: cur.pli_requests,
            decode_errors: cur.decode_errors,
            ping_min_rtt_ms,
            quic: self.conn_handle.stats(),
        }
    }

    pub(crate) fn maybe_emit_interval(&mut self) {
        if self.window_start.elapsed() < TELEMETRY_INTERVAL {
            return;
        }
        let window_ms = self.window_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let elapsed_ms = self.session_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let cur = self.counters.snapshot();
        let cur_quic = self.conn_handle.stats();
        let quic_delta = cur_quic.delta_since(&self.prev_quic);

        let d_bytes = cur.video_bytes.saturating_sub(self.prev_counters.video_bytes);
        let d_idr = cur.idr_frames.saturating_sub(self.prev_counters.idr_frames);
        let d_pli = cur.pli_requests.saturating_sub(self.prev_counters.pli_requests);
        let d_gap = cur
            .seq_gap_dropped
            .saturating_sub(self.prev_counters.seq_gap_dropped);
        let d_over = cur
            .present_overwritten
            .saturating_sub(self.prev_counters.present_overwritten);
        let d_dec_err = cur.decode_errors.saturating_sub(self.prev_counters.decode_errors);
        let d_rx = cur
            .frames_received
            .saturating_sub(self.prev_counters.frames_received);
        let frames = if self.win_presented > 0 {
            self.win_presented
        } else {
            d_rx
        };

        let rep = self.window_stats.report();
        let stats_samples = self.window_stats.len() as u64;
        let stats_truncated = self.win_presented > stats_samples;
        let summary = self.build_summary(ViewerSummaryInput {
            event: "interval",
            elapsed_ms,
            window_ms,
            rep: rep.as_ref(),
            frames,
            stats_samples,
            stats_truncated,
            backpressure: BackpressureSummary {
                frames_dropped: d_gap.saturating_add(d_over),
                queue_overwrites: d_over,
                queue_backpressure: 0,
                seq_gap_dropped: d_gap,
                codec_errors: d_dec_err,
            },
            transport: TransportSummary {
                pli_user: cur.pli_user.saturating_sub(self.prev_counters.pli_user),
                pli_network: cur.pli_network.saturating_sub(self.prev_counters.pli_network),
                pli_consumer: cur.pli_consumer.saturating_sub(self.prev_counters.pli_consumer),
                ..TransportSummary::from_quic(&quic_delta, d_bytes, window_ms, d_idr, d_pli)
            },
        });
        emit_telemetry(&summary);

        self.window_stats.clear();
        self.window_start = Instant::now();
        self.win_presented = 0;
        self.prev_counters = cur;
        self.prev_quic = cur_quic;
    }

    pub(crate) fn emit_session_end(&self) {
        let elapsed_ms = self.session_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let cur = self.counters.snapshot();
        let cur_quic = self.conn_handle.stats();
        let quic_tot = cur_quic.delta_since(&self.base_quic);
        let frames = if self.tot_presented > 0 {
            self.tot_presented
        } else {
            cur.frames_received
        };

        let rep = self.session_stats.report();
        let stats_samples = self.session_stats.len() as u64;
        let stats_truncated = self.tot_presented > stats_samples;
        let summary = self.build_summary(ViewerSummaryInput {
            event: "session_end",
            elapsed_ms,
            window_ms: elapsed_ms,
            rep: rep.as_ref(),
            frames,
            stats_samples,
            stats_truncated,
            backpressure: BackpressureSummary {
                frames_dropped: cur.seq_gap_dropped.saturating_add(cur.present_overwritten),
                queue_overwrites: cur.present_overwritten,
                queue_backpressure: 0,
                seq_gap_dropped: cur.seq_gap_dropped,
                codec_errors: cur.decode_errors,
            },
            transport: TransportSummary {
                pli_user: cur.pli_user,
                pli_network: cur.pli_network,
                pli_consumer: cur.pli_consumer,
                ..TransportSummary::from_quic(
                    &quic_tot,
                    cur.video_bytes,
                    elapsed_ms,
                    cur.idr_frames,
                    cur.pli_requests,
                )
            },
        });
        emit_telemetry(&summary);
    }

    fn build_summary(&self, input: ViewerSummaryInput<'_>) -> TelemetryJsonRecord {
        let ViewerSummaryInput {
            event,
            elapsed_ms,
            window_ms,
            rep,
            frames,
            stats_samples,
            stats_truncated,
            backpressure,
            transport,
        } = input;
        let encode_ms: StageSummary = rep.map(|r| r.encode).unwrap_or_default();
        let net_ms = rep.map(|r| r.net);
        let decode_ms = rep.map(|r| r.decode);
        let decode_queue_ms = rep.map(|r| r.decode_queue);
        let decode_exec_ms = rep.map(|r| r.decode_exec);
        let present_ms = rep.map(|r| r.present);
        let total_ms = rep.map(|r| r.total);
        let fps = rep.map(|r| r.fps).unwrap_or(0.0);
        let inter_frame_jitter_ms = rep.map(|r| r.jitter).unwrap_or_default();
        let active_jitter_ms = rep.and_then(|r| r.active_jitter);
        let active_jitter_samples = rep.map(|r| r.active_jitter_samples as u64).unwrap_or(0);
        let ping_min_rtt_ms = self.counters.ping_min_rtt_ms();

        let decoder_name = self
            .meta
            .decoder
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "unknown".to_string());
        TelemetryJsonRecord {
            schema_version: 1,
            ts_utc: format_utc_rfc3339_ms(unix_now_ms()),
            event: event.into(),
            session_id: self.session_id,
            version: env!("CARGO_PKG_VERSION").into(),
            role: "viewer".into(),
            mode: self.mode.into(),
            peer: self.meta.peer.clone(),
            width: self.meta.width,
            height: self.meta.height,
            chroma: chroma_tag(self.meta.chroma).into(),
            encoder: Some(self.meta.encoder.clone()),
            decoder: Some(decoder_name),
            elapsed_ms,
            window_ms,
            latency_ms: Some(crate::observability::LatencyBreakdownJson {
                encode: Some(encode_ms.into()),
                net: net_ms.map(Into::into),
                decode: decode_ms.map(Into::into),
                decode_queue: decode_queue_ms.map(Into::into),
                decode_exec: decode_exec_ms.map(Into::into),
                present: present_ms.map(Into::into),
                total: total_ms.map(Into::into),
            }),
            clock_offset_us: self.clock_offset_us.load(Ordering::Acquire),
            ping_min_rtt_ms,
            frames,
            stats_samples: Some(stats_samples),
            stats_truncated: Some(stats_truncated),
            fps,
            inter_frame_jitter_ms: Some(inter_frame_jitter_ms.into()),
            active_jitter_ms: active_jitter_ms.map(Into::into),
            active_jitter_samples: Some(active_jitter_samples),
            transit_jitter_ms: rep.and_then(|r| r.transit_jitter).map(Into::into),
            backpressure,
            transport,
            log_dropped_events: log_dropped_events(),
        }
    }
}
