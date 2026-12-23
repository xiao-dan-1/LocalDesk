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
    BitrateAbuse,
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
    #[serde(skip)]
    pub(crate) samples: ReportSamples,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ReportSamples {
    pub total_p50: Vec<f64>,
    pub total_p95: Vec<f64>,
    pub net_p50: Vec<f64>,
    pub net_p95: Vec<f64>,
    pub jitter_p95: Vec<f64>,
    pub bitrate_kbps: Vec<f64>,
    pub rtt_ms: Vec<f64>,
}

fn stage_values(
    active: &[&TelemetryRecord],
    get: impl Fn(&TelemetryRecord) -> Option<StageSummaryJson>,
    field: impl Fn(&StageSummaryJson) -> Option<f64>,
) -> Vec<f64> {
    active
        .iter()
        .filter_map(|r| get(r).and_then(|s| field(&s)))
        .collect()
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

/// Attribute the dominant bottleneck using the spec's first-match rule order.
pub fn classify_bottleneck(report: &AnalysisReport) -> (Bottleneck, Vec<String>) {
    let stage = |name: &str| report.stages.iter().find(|s| s.stage == name);
    let net_p95 = stage("net").and_then(|s| s.p95_median);
    let encode_p95 = stage("encode").and_then(|s| s.p95_median);
    let decode_p95 = stage("decode").and_then(|s| s.p95_median);
    let present_p95 = stage("present").and_then(|s| s.p95_median);
    let total_p95 = stage("total").and_then(|s| s.p95_median);
    let queue_ratio = if report.active_windows == 0 {
        0.0
    } else {
        report.network_queue_windows as f64 / report.active_windows as f64
    };

    if queue_ratio > 0.5 && report.max_loss_rate_pct < 1.0 {
        let mut evidence = vec![format!(
            "queued windows {}/{} ({:.0}%)",
            report.network_queue_windows,
            report.active_windows,
            queue_ratio * 100.0
        )];
        if let Some(v) = net_p95 {
            evidence.push(format!("net_p95_median={v:.1}ms"));
        }
        evidence.push(format!("loss={:.2}%", report.max_loss_rate_pct));
        return (Bottleneck::NetworkQueue, evidence);
    }
    if let Some(bitrate) = report.bitrate_median_kbps {
        if bitrate < 2500.0 {
            return (
                Bottleneck::BitrateAbuse,
                vec![
                    format!("bitrate_median={bitrate:.0}kbps < 2500kbps"),
                    format!("net_p95_median={}", fmt_opt(net_p95)),
                    format!("rtt_median={}", fmt_opt(report.rtt_median_ms)),
                ],
            );
        }
    }
    if let Some(v) = decode_p95 {
        if v >= 10.0 {
            return (
                Bottleneck::Decode,
                vec![
                    format!("decode_p95_median={v:.1}ms >= 10ms"),
                    format!("total_p95_median={}", fmt_opt(total_p95)),
                    format!("present_p95_median={}", fmt_opt(present_p95)),
                ],
            );
        }
    }
    if let Some(v) = encode_p95 {
        if v >= 12.0 {
            return (
                Bottleneck::Encode,
                vec![
                    format!("encode_p95_median={v:.1}ms >= 12ms"),
                    format!("total_p95_median={}", fmt_opt(total_p95)),
                    format!("bitrate_median={}", fmt_opt(report.bitrate_median_kbps)),
                ],
            );
        }
    }
    if let Some(v) = present_p95 {
        if v >= 5.0 {
            return (
                Bottleneck::Render,
                vec![
                    format!("present_p95_median={v:.1}ms >= 5ms"),
                    format!("total_p95_median={}", fmt_opt(total_p95)),
                    format!("jitter_p95_median={}", fmt_opt(report.jitter_p95_median)),
                ],
            );
        }
    }
    (
        Bottleneck::Mixed,
        vec![
            format!("encode_p95_median={}", fmt_opt(encode_p95)),
            format!("net_p95_median={}", fmt_opt(net_p95)),
            format!("total_p95_median={}", fmt_opt(total_p95)),
        ],
    )
}

fn fmt_opt(v: Option<f64>) -> String {
    match v {
        Some(x) => format!("{x:.1}ms"),
        None => "n/a".to_string(),
    }
}

fn fmt_kbps(v: Option<f64>) -> String {
    match v {
        Some(x) => format!("{x:.0}kbps"),
        None => "n/a".to_string(),
    }
}

/// Render a human-readable report for one analyzed telemetry file.
pub fn render_report(report: &AnalysisReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "=== LocalDesk Telemetry Analyze ({}) ===\n",
        report.file
    ));
    out.push_str(&format!(
        "session: role={} mode={} id={} version={} peer={} {}x{} chroma={} encoder={} decoder={} active={}/{} frames={}\n",
        report.role,
        report.mode,
        report.session_id,
        report.version,
        report.peer,
        report.width,
        report.height,
        report.chroma,
        report.encoder.as_deref().unwrap_or("n/a"),
        report.decoder.as_deref().unwrap_or("n/a"),
        report.active_windows,
        report.total_windows,
        report.frames,
    ));
    out.push_str("stage | p50_med | p95_med | p95_p95 | n\n");
    for s in &report.stages {
        out.push_str(&format!(
            "{} | {} | {} | {} | {}\n",
            s.stage,
            fmt_opt(s.p50_median),
            fmt_opt(s.p95_median),
            fmt_opt(s.p95_p95),
            s.samples
        ));
    }
    out.push_str(&format!(
        "jitter_p95: median={} p95={} n={} | bitrate: median={} p95={} | rtt: median={} | loss_max={:.2}% | dropped={} codec_errors={}\n",
        fmt_opt(report.jitter_p95_median),
        fmt_opt(report.jitter_p95_p95),
        report.jitter_samples,
        fmt_kbps(report.bitrate_median_kbps),
        fmt_kbps(report.bitrate_p95_kbps),
        fmt_opt(report.rtt_median_ms),
        report.max_loss_rate_pct,
        report.frames_dropped,
        report.codec_errors,
    ));
    let (bottleneck, evidence) = if report.bottleneck_evidence.is_empty() {
        classify_bottleneck(report)
    } else {
        (report.bottleneck, report.bottleneck_evidence.clone())
    };
    out.push_str(&format!(
        "BOTTLENECK: {}\n",
        serde_json::to_value(bottleneck)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| format!("{bottleneck:?}"))
    ));
    out.push_str(&format!("evidence: {}\n", evidence.join("; ")));
    out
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

    let mut report = AnalysisReport {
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
        samples: ReportSamples {
            total_p50: stage_values(&active, |r| r.total, |s| s.p50),
            total_p95: stage_values(&active, |r| r.total, |s| s.p95),
            net_p50: stage_values(&active, |r| r.net, |s| s.p50),
            net_p95: stage_values(&active, |r| r.net, |s| s.p95),
            jitter_p95: jitters,
            bitrate_kbps: bitrates,
            rtt_ms: rtts,
        },
    };
    let (bottleneck, evidence) = classify_bottleneck(&report);
    report.bottleneck = bottleneck;
    report.bottleneck_evidence = evidence;
    report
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

    fn synthetic_report(
        net_p95_windows: (usize, usize),
        loss_pct: f64,
        bitrate: Option<f64>,
        decode_p95: Option<f64>,
        encode_p95: Option<f64>,
        present_p95: Option<f64>,
    ) -> AnalysisReport {
        let stage = |name: &str, p95: Option<f64>| StageSummary {
            stage: name.to_string(),
            p50_median: p95,
            p95_median: p95,
            p95_p95: p95,
            samples: usize::from(p95.is_some()),
        };
        AnalysisReport {
            file: "synthetic.jsonl".to_string(),
            role: "viewer".to_string(),
            mode: "sdl".to_string(),
            session_id: 1,
            version: "1.14.3".to_string(),
            peer: "10.100.24.235:9443".to_string(),
            width: 1920,
            height: 1080,
            chroma: "4:4:4".to_string(),
            encoder: Some("native_hevc_nvenc".to_string()),
            decoder: Some("hevc-cuda".to_string()),
            total_windows: net_p95_windows.1,
            active_windows: net_p95_windows.1,
            frames: 600,
            stages: vec![
                stage("encode", encode_p95),
                stage("net", None),
                stage("decode", decode_p95),
                stage("present", present_p95),
                stage("total", Some(30.0)),
            ],
            jitter_p95_median: Some(5.0),
            jitter_p95_p95: Some(12.0),
            jitter_samples: 2,
            bitrate_median_kbps: bitrate,
            bitrate_p95_kbps: bitrate,
            rtt_median_ms: Some(20.0),
            max_loss_rate_pct: loss_pct,
            frames_dropped: 0,
            codec_errors: 0,
            network_queue_windows: net_p95_windows.0,
            bottleneck: Bottleneck::Mixed,
            bottleneck_evidence: Vec::new(),
            samples: ReportSamples::default(),
        }
    }

    #[test]
    fn bottleneck_network_queue_when_most_windows_queued_and_loss_low() {
        let report = synthetic_report((4, 5), 0.0, Some(6000.0), None, Some(5.0), Some(1.0));
        assert_eq!(classify_bottleneck(&report).0, Bottleneck::NetworkQueue);
    }

    #[test]
    fn bottleneck_skips_network_queue_when_loss_is_high() {
        let report = synthetic_report((5, 5), 1.5, Some(6000.0), None, Some(5.0), Some(1.0));
        assert_eq!(classify_bottleneck(&report).0, Bottleneck::Mixed);
    }

    #[test]
    fn bottleneck_bitrate_abuse_when_median_bitrate_low() {
        let report = synthetic_report((0, 5), 0.0, Some(1800.0), None, Some(5.0), Some(1.0));
        assert_eq!(classify_bottleneck(&report).0, Bottleneck::BitrateAbuse);
    }

    #[test]
    fn bottleneck_decode_encode_render_in_order() {
        let decode = synthetic_report((0, 5), 0.0, Some(6000.0), Some(10.0), Some(14.0), Some(6.0));
        assert_eq!(classify_bottleneck(&decode).0, Bottleneck::Decode);
        let encode = synthetic_report((0, 5), 0.0, Some(6000.0), Some(5.0), Some(12.0), Some(6.0));
        assert_eq!(classify_bottleneck(&encode).0, Bottleneck::Encode);
        let render = synthetic_report((0, 5), 0.0, Some(6000.0), Some(5.0), Some(5.0), Some(5.0));
        assert_eq!(classify_bottleneck(&render).0, Bottleneck::Render);
        let mixed = synthetic_report((0, 5), 0.0, Some(6000.0), Some(5.0), Some(5.0), Some(4.0));
        assert_eq!(classify_bottleneck(&mixed).0, Bottleneck::Mixed);
    }

    #[test]
    fn render_report_contains_session_table_and_bottleneck() {
        let report = synthetic_report((0, 5), 0.0, Some(1600.0), Some(2.0), Some(5.0), Some(1.0));
        let text = render_report(&report);
        assert!(text.contains("=== LocalDesk Telemetry Analyze (synthetic.jsonl) ==="));
        assert!(text.contains("stage | p50_med | p95_med | p95_p95 | n"));
        assert!(text.contains("BOTTLENECK: bitrate_abuse"));
        assert!(text.contains("active=5/5"));
    }

    #[test]
    fn render_report_shows_network_queue_attribution() {
        let mut report = synthetic_report((4, 5), 0.0, Some(1600.0), Some(2.0), Some(5.0), Some(1.0));
        let (bottleneck, evidence) = classify_bottleneck(&report);
        assert_eq!(bottleneck, Bottleneck::NetworkQueue);
        report.bottleneck = bottleneck;
        report.bottleneck_evidence = evidence;
        let text = render_report(&report);
        assert!(text.contains("BOTTLENECK: network_queue"));
        assert!(text.contains("queued windows 4/5"));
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
