//! Passive host telemetry recording and reporting.

use crate::observability::{
    chroma_tag, emit_telemetry, format_utc_rfc3339_ms, log_dropped_events, unix_now_ms,
    BackpressureSummary, TelemetryJsonRecord, TransportSummary, SESSION_STATS_CAPACITY,
};
use localdesk_core::{LatencyStats, StageSummary};
use localdesk_proto::{ChromaFormat, VideoFrameHeader};
use localdesk_transport::{HostInfo, QuicStatsSnapshot};
use std::sync::Arc;
use std::time::Instant;
use super::video_link::{HostCounterSnapshot, HostVideoLink};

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
    counters: Arc<HostVideoLink>,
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
        counters: Arc<HostVideoLink>,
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
    ) -> TelemetryJsonRecord {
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

        TelemetryJsonRecord {
            schema_version: 1,
            ts_utc: format_utc_rfc3339_ms(unix_now_ms()),
            event: event.into(),
            session_id: self.session_id,
            version: env!("CARGO_PKG_VERSION").into(),
            role: "host".into(),
            mode: self.mode.into(),
            peer: self.peer.clone(),
            width: self.meta.width,
            height: self.meta.height,
            chroma: chroma_tag(self.meta.chroma).into(),
            encoder: Some(self
                .counters
                .current_encoder_name()
                .map_or_else(|| self.meta.encoder.clone(), Into::into)),
            decoder: None,
            elapsed_ms,
            window_ms,
            latency_ms: Some(crate::observability::LatencyBreakdownJson {
                encode: Some(encode_ms.into()),
                net: None,
                decode: None,
                decode_queue: None,
                decode_exec: None,
                present: None,
                total: None,
            }),
            clock_offset_us: 0,
            ping_min_rtt_ms: None,
            frames,
            stats_samples: Some(stats_samples),
            stats_truncated: Some(stats_truncated),
            fps,
            inter_frame_jitter_ms: Some(jitter_ms.into()),
            active_jitter_ms: active_jitter_ms.map(Into::into),
            active_jitter_samples: Some(active_jitter_samples),
            // Host present_us is send completion, not a Viewer presentation.
            transit_jitter_ms: None,
            backpressure: BackpressureSummary {
                frames_dropped: counters.send_dropped,
                queue_overwrites: 0,
                queue_backpressure: counters.queue_backpressure,
                seq_gap_dropped: 0,
                codec_errors: counters.encode_errors,
            },
            transport: TransportSummary {
                pli_user: counters.pli_user,
                pli_auto: counters.pli_auto,
                pli_deferred: counters.pli_deferred,
                ..TransportSummary::from_quic(
                    &quic_delta,
                    bytes,
                    window_ms,
                    idr,
                    counters.pli_requests,
                )
            },
            log_dropped_events: log_dropped_events(),
        }
    }

    pub(super) fn emit_interval(&mut self, cur_quic: QuicStatsSnapshot) {
        let window_ms = self.window_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let elapsed_ms = self.session_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let cur_counters = self.counters.snapshot_counters();
        let delta_counters = HostCounterSnapshot {
            encode_errors: cur_counters.encode_errors.saturating_sub(self.prev_counters.encode_errors),
            queue_backpressure: cur_counters
                .queue_backpressure
                .saturating_sub(self.prev_counters.queue_backpressure),
            send_dropped: cur_counters.send_dropped.saturating_sub(self.prev_counters.send_dropped),
            pli_requests: cur_counters.pli_requests.saturating_sub(self.prev_counters.pli_requests),
            pli_user: cur_counters.pli_user.saturating_sub(self.prev_counters.pli_user),
            pli_auto: cur_counters.pli_auto.saturating_sub(self.prev_counters.pli_auto),
            pli_deferred: cur_counters.pli_deferred.saturating_sub(self.prev_counters.pli_deferred),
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
        let cur_counters = self.counters.snapshot_counters();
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
