//! Read-only analyzer for `telemetry-*.jsonl` files.
//!
//! Unlike `check-telemetry`, which gates a single session against fixed
//! thresholds, this command explains where latency and stutter come from and
//! compares two telemetry files with an explicit noise floor.

use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::observability::StageSummaryJson;
use crate::telemetry_check::{SessionGroup, TelemetryRecord, WindowKind};

#[derive(Debug, Clone, Default)]
pub struct AnalyzeOptions {
    pub file: Option<PathBuf>,
    pub log_dir: Option<PathBuf>,
    pub role: Option<String>,
    pub session_id: Option<u64>,
    pub compare: Option<PathBuf>,
    pub json: bool,
    pub fail_on_regression: bool,
}

pub fn run_analyze_telemetry(_opts: AnalyzeOptions) -> Result<()> {
    anyhow::bail!("analyze-telemetry is not implemented yet")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bottleneck {
    NetworkQueue,
    BitrateLimited,
    Decode,
    Encode,
    Render,
    Mixed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageSummary {
    pub stage: String,
    pub p50_median: Option<f64>,
    pub p95_median: Option<f64>,
    pub p95_p95: Option<f64>,
    pub samples: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisReport {
    pub file: String,
    pub role: String,
    pub mode: String,
    pub session_id: u64,
    pub version: String,
    pub peer: String,
    pub width: u64,
    pub height: u64,
    pub chroma: String,
    pub encoder: Option<String>,
    pub decoder: Option<String>,
    pub total_windows: usize,
    pub active_windows: usize,
    pub frames: u64,
    pub stages: Vec<StageSummary>,
    pub jitter_p95_median: Option<f64>,
    pub jitter_p95_p95: Option<f64>,
    pub jitter_samples: usize,
    pub bitrate_median_kbps: Option<f64>,
    pub bitrate_p95_kbps: Option<f64>,
    pub rtt_median_ms: Option<f64>,
    pub max_loss_rate_pct: f64,
    pub frames_dropped: u64,
    pub codec_errors: u64,
    pub network_queue_windows: usize,
    pub bottleneck: Bottleneck,
    pub bottleneck_evidence: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonVerdict {
    Improved,
    Regressed,
    WithinNoise,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricComparison {
    pub metric: String,
    pub baseline: Option<f64>,
    pub candidate: Option<f64>,
    pub delta: Option<f64>,
    pub delta_pct: Option<f64>,
    pub noise_threshold: Option<f64>,
    pub verdict: ComparisonVerdict,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComparisonReport {
    pub baseline_file: String,
    pub candidate_file: String,
    pub metrics: Vec<MetricComparison>,
    pub improved_count: usize,
    pub regressed_count: usize,
    pub within_noise_count: usize,
}

fn is_active(rec: &TelemetryRecord) -> bool {
    rec.frames >= 5 && rec.fps >= 5.0
}

fn total_windows(records: &[TelemetryRecord]) -> usize {
    records.len()
}

fn active_windows(records: &[TelemetryRecord]) -> usize {
    records.iter().filter(|r| is_active(r)).count()
}

fn stage_median(
    records: &[&TelemetryRecord],
    get: impl Fn(&TelemetryRecord) -> Option<f64>,
) -> Option<f64> {
    let values: Vec<f64> = records.iter().filter_map(|r| get(r)).collect();
    median(&values)
}

fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    if n % 2 == 1 {
        Some(sorted[n / 2])
    } else {
        Some((sorted[n / 2 - 1] + sorted[n / 2]) / 2.0)
    }
}

fn percentile_nearest(values: &[f64], pct: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let rank = ((pct / 100.0) * sorted.len() as f64).ceil() as usize;
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    Some(sorted[idx])
}

fn stage_summary(
    stage: &str,
    active: &[&TelemetryRecord],
    get: impl Fn(&TelemetryRecord) -> Option<StageSummaryJson>,
) -> StageSummary {
    let p50: Vec<f64> = active
        .iter()
        .filter_map(|r| get(r).and_then(|s| s.p50))
        .collect();
    let p95: Vec<f64> = active
        .iter()
        .filter_map(|r| get(r).and_then(|s| s.p95))
        .collect();
    StageSummary {
        stage: stage.to_string(),
        p50_median: median(&p50),
        p95_median: median(&p95),
        p95_p95: percentile_nearest(&p95, 95.0),
        samples: p95.len().max(p50.len()),
    }
}

fn window_jitter_p95(rec: &TelemetryRecord) -> Option<f64> {
    if rec.active_jitter.is_some() {
        rec.active_jitter.and_then(|j| j.p95)
    } else {
        rec.jitter.p95
    }
}

fn analyze_windows(source_file: &str, group: &SessionGroup) -> AnalysisReport {
    let intervals: Vec<&TelemetryRecord> = group
        .records
        .iter()
        .filter(|r| r.event == WindowKind::Interval)
        .collect();
    let active: Vec<&TelemetryRecord> = intervals
        .iter()
        .copied()
        .filter(|r| is_active(r))
        .collect();

    let meta = intervals
        .first()
        .copied()
        .or_else(|| group.records.first());
    let (role, mode, session_id, version, peer, width, height, chroma, encoder, decoder) = match meta {
        Some(r) => (
            r.role.clone(),
            r.mode.clone(),
            r.session_id,
            r.version.clone(),
            r.peer.clone(),
            r.width,
            r.height,
            r.chroma.clone(),
            r.encoder.clone(),
            r.decoder.clone(),
        ),
        None => (
            String::new(),
            String::new(),
            0,
            String::new(),
            String::new(),
            0,
            0,
            String::new(),
            None,
            None,
        ),
    };

    let stages = vec![
        stage_summary("encode", &active, |r| Some(r.encode)),
        stage_summary("net", &active, |r| r.net),
        stage_summary("decode", &active, |r| r.decode),
        stage_summary("present", &active, |r| r.present),
        stage_summary("total", &active, |r| r.total),
    ];

    let jitters: Vec<f64> = active
        .iter()
        .filter_map(|r| window_jitter_p95(r))
        .collect();
    let bitrates: Vec<f64> = active
        .iter()
        .map(|r| r.bitrate_kbps)
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect();
    let rtts: Vec<f64> = active
        .iter()
        .map(|r| r.quic_rtt_ms)
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect();

    let network_queue_windows = active
        .iter()
        .filter(|r| {
            let net_high = r.net.and_then(|n| n.p95).is_some_and(|v| v >= 25.0);
            let queue_high = (r.quic_rtt_ms - r.quic_min_rtt_ms) >= 20.0;
            net_high || queue_high
        })
        .count();
    let max_loss_rate_pct = intervals
        .iter()
        .map(|r| r.quic_loss_rate_pct)
        .fold(0.0_f64, f64::max);
    let frames_dropped = intervals.iter().map(|r| r.frames_dropped).sum();
    let codec_errors = intervals.iter().map(|r| r.codec_errors).sum();
    let frames = active.iter().map(|r| r.frames).sum();

    AnalysisReport {
        file: source_file.to_string(),
        role,
        mode,
        session_id,
        version,
        peer,
        width,
        height,
        chroma,
        encoder,
        decoder,
        total_windows: total_windows_refs(&intervals),
        active_windows: active.len(),
        frames,
        stages,
        jitter_p95_median: median(&jitters),
        jitter_p95_p95: percentile_nearest(&jitters, 95.0),
        jitter_samples: jitters.len(),
        bitrate_median_kbps: median(&bitrates),
        bitrate_p95_kbps: percentile_nearest(&bitrates, 95.0),
        rtt_median_ms: median(&rtts),
        max_loss_rate_pct,
        frames_dropped,
        codec_errors,
        network_queue_windows,
        bottleneck: Bottleneck::Mixed,
        bottleneck_evidence: Vec::new(),
    }
}

fn total_windows_refs(records: &[&TelemetryRecord]) -> usize {
    records.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage_json(v: Option<f64>) -> String {
        match v {
            Some(x) => format!("{{\"p50\":{x:.2},\"p95\":{x:.2},\"p99\":{x:.2}}}"),
            None => "null".to_string(),
        }
    }

    fn record_with(
        role: &str,
        frames: u64,
        fps: f64,
        encode_p95: Option<f64>,
        net_p50: Option<f64>,
        total_p95: Option<f64>,
    ) -> TelemetryRecord {
        let encode = stage_json(encode_p95);
        let net = stage_json(net_p50);
        let total = stage_json(total_p95);
        TelemetryRecord::from_json_line(&format!(
            r#"{{"schema_version":1,"ts_utc":"2026-12-23T00:00:00.000Z","event":"interval","session_id":1,"version":"1.14.3","role":"{role}","mode":"sdl","peer":"10.100.24.235:9443","width":1920,"height":1080,"chroma":"4:4:4","encoder":"native_hevc_nvenc","decoder":"hevc-cuda","elapsed_ms":5000,"window_ms":5000,"latency_ms":{{"encode":{encode},"net":{net},"decode":null,"present":null,"total":{total}}},"frames":{frames},"fps":{fps},"inter_frame_jitter_ms":{{"p50":1.00,"p95":5.00,"p99":8.00}},"backpressure":{{"frames_dropped":0,"queue_overwrites":0,"queue_backpressure":0,"seq_gap_dropped":0,"codec_errors":0}},"transport":{{"video_bytes":1000,"bitrate_kbps":1600.00,"idr_frames":0,"pli_requests":0,"quic_rtt_ms":20.00,"quic_min_rtt_ms":4.00,"quic_lost_packets":0,"quic_lost_bytes":0,"quic_sent_packets":100,"quic_loss_rate_pct":0.00,"quic_congestion_events":0,"quic_udp_tx_bytes":1000,"quic_udp_rx_bytes":1000}}}}"#
        ))
        .expect("parse record")
    }

    fn record(
        role: &str,
        frames: u64,
        fps: f64,
        encode_p95: Option<f64>,
        net_p50: Option<f64>,
        total_p95: Option<f64>,
    ) -> TelemetryRecord {
        record_with(role, frames, fps, encode_p95, net_p50, total_p95)
    }

    #[test]
    fn active_windows_exclude_idle_and_aggregate_stages() {
        let rows = vec![
            record("viewer", 60, 60.0, Some(8.0), None, Some(40.0)),
            record("viewer", 60, 60.0, Some(10.0), None, Some(60.0)),
            record("viewer", 0, 0.0, Some(0.0), None, Some(0.0)),
        ];
        let refs: Vec<&TelemetryRecord> = rows.iter().collect();
        let active: Vec<&TelemetryRecord> = refs.iter().copied().filter(|r| is_active(r)).collect();
        assert_eq!(total_windows(&rows), 3);
        assert_eq!(active_windows(&rows), 2);
        assert_eq!(stage_median(&active, |r| r.encode.p95), Some(9.0));
        assert_eq!(stage_median(&active, |r| r.total.and_then(|t| t.p95)), Some(50.0));
        assert_eq!(stage_median(&active, |r| r.net.and_then(|t| t.p50)), None);
    }

    #[test]
    fn missing_optional_stage_is_none() {
        let rows = vec![record("viewer", 60, 60.0, Some(8.0), None, None)];
        let refs: Vec<&TelemetryRecord> = rows.iter().collect();
        assert_eq!(stage_median(&refs, |r| r.total.and_then(|t| t.p95)), None);
        assert_eq!(stage_median(&refs, |r| r.present.and_then(|p| p.p95)), None);
    }

    #[test]
    fn analyze_windows_reports_stage_medians_and_transport() {
        let rows = vec![
            record("viewer", 60, 60.0, Some(8.0), Some(15.0), Some(40.0)),
            record("viewer", 60, 60.0, Some(10.0), Some(25.0), Some(60.0)),
            record("viewer", 0, 0.0, Some(0.0), Some(0.0), Some(0.0)),
        ];
        let group = SessionGroup {
            records: rows,
            last_elapsed_ms: 5000,
            last_seq: 2,
        };
        let report = analyze_windows("sample.jsonl", &group);
        assert_eq!(report.total_windows, 3);
        assert_eq!(report.active_windows, 2);
        assert_eq!(report.frames, 120);
        let stage = |name: &str| {
            report
                .stages
                .iter()
                .find(|s| s.stage == name)
                .expect("stage present")
        };
        assert_eq!(stage("encode").p95_median, Some(9.0));
        assert_eq!(stage("net").p50_median, Some(20.0));
        assert_eq!(stage("total").p95_median, Some(50.0));
        assert_eq!(stage("decode").samples, 0);
        assert_eq!(report.bitrate_median_kbps, Some(1600.0));
        assert_eq!(report.rtt_median_ms, Some(20.0));
    }
}
