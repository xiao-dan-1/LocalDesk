//! Read-only analyzer for `telemetry-*.jsonl` files.
//!
//! Unlike `check-telemetry`, which gates a single session against fixed
//! thresholds, this command explains where latency and stutter come from and
//! compares two telemetry files with an explicit noise floor.

use std::path::PathBuf;

use anyhow::{anyhow, Result};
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

fn mad(values: &[f64]) -> Option<f64> {
    let med = median(values)?;
    let deviations: Vec<f64> = values.iter().map(|v| (v - med).abs()).collect();
    median(&deviations)
}

fn noise_threshold(baseline: f64, samples: &[f64]) -> f64 {
    let relative = 0.05 * baseline.abs();
    let mad_floor = if samples.len() < 2 {
        None
    } else {
        mad(samples).filter(|m| *m > 0.0).map(|m| 1.4826 * m)
    };
    match mad_floor {
        Some(m) => relative.max(m),
        None => 0.05 * baseline.abs().max(1.0),
    }
}

fn compare_metric(
    metric: &str,
    baseline: Option<f64>,
    candidate: Option<f64>,
    baseline_samples: &[f64],
    lower_is_better: bool,
) -> MetricComparison {
    let (Some(base), Some(cand)) = (baseline, candidate) else {
        return MetricComparison {
            metric: metric.to_string(),
            baseline,
            candidate,
            delta: None,
            delta_pct: None,
            noise_threshold: None,
            verdict: ComparisonVerdict::Unavailable,
        };
    };
    let threshold = noise_threshold(base, baseline_samples);
    let delta = cand - base;
    let delta_pct = if base != 0.0 {
        Some(delta / base.abs() * 100.0)
    } else {
        None
    };
    let verdict = if delta.abs() < threshold {
        ComparisonVerdict::WithinNoise
    } else if lower_is_better {
        if delta < 0.0 {
            ComparisonVerdict::Improved
        } else {
            ComparisonVerdict::Regressed
        }
    } else if delta > 0.0 {
        ComparisonVerdict::Improved
    } else {
        ComparisonVerdict::Regressed
    };
    MetricComparison {
        metric: metric.to_string(),
        baseline: Some(base),
        candidate: Some(cand),
        delta: Some(delta),
        delta_pct,
        noise_threshold: Some(threshold),
        verdict,
    }
}

/// Compare two analyzed reports metric by metric with an explicit noise floor.
pub fn compare_reports(
    baseline: &AnalysisReport,
    candidate: &AnalysisReport,
) -> Result<ComparisonReport> {
    if baseline.role != candidate.role {
        anyhow::bail!(
            "cannot compare telemetry with different roles: baseline={} candidate={}",
            baseline.role,
            candidate.role
        );
    }
    let stage_metric = |name: &str, field: fn(&StageSummary) -> Option<f64>| {
        let s = |r: &AnalysisReport| {
            r.stages
                .iter()
                .find(|st| st.stage == name)
                .and_then(field)
        };
        (s(baseline), s(candidate))
    };
    let mut metrics = Vec::new();
    for (metric, name, field) in [
        ("total_p50_median", "total", (|s: &StageSummary| s.p50_median) as fn(&StageSummary) -> Option<f64>),
        ("total_p95_median", "total", |s: &StageSummary| s.p95_median),
        ("net_p50_median", "net", |s: &StageSummary| s.p50_median),
        ("net_p95_median", "net", |s: &StageSummary| s.p95_median),
        ("jitter_p95_median", "", |_: &StageSummary| None),
    ] {
        if name.is_empty() {
            let samples = if baseline.samples.jitter_p95.is_empty() {
                &baseline.samples.bitrate_kbps[..0]
            } else {
                &baseline.samples.jitter_p95[..]
            };
            metrics.push(compare_metric(
                metric,
                baseline.jitter_p95_median,
                candidate.jitter_p95_median,
                samples,
                true,
            ));
            continue;
        }
        let (b, c) = stage_metric(name, field);
        let samples: &[f64] = match metric {
            "total_p50_median" => &baseline.samples.total_p50,
            "total_p95_median" => &baseline.samples.total_p95,
            "net_p50_median" => &baseline.samples.net_p50,
            _ => &baseline.samples.net_p95,
        };
        metrics.push(compare_metric(metric, b, c, samples, true));
    }
    metrics.push(compare_metric(
        "bitrate_median_kbps",
        baseline.bitrate_median_kbps,
        candidate.bitrate_median_kbps,
        &baseline.samples.bitrate_kbps,
        false,
    ));
    metrics.push(compare_metric(
        "rtt_median_ms",
        baseline.rtt_median_ms,
        candidate.rtt_median_ms,
        &baseline.samples.rtt_ms,
        true,
    ));

    let improved_count = metrics
        .iter()
        .filter(|m| m.verdict == ComparisonVerdict::Improved)
        .count();
    let regressed_count = metrics
        .iter()
        .filter(|m| m.verdict == ComparisonVerdict::Regressed)
        .count();
    let within_noise_count = metrics
        .iter()
        .filter(|m| m.verdict == ComparisonVerdict::WithinNoise)
        .count();
    let unavailable_count = metrics
        .iter()
        .filter(|m| m.verdict == ComparisonVerdict::Unavailable)
        .count();
    Ok(ComparisonReport {
        baseline_file: baseline.file.clone(),
        candidate_file: candidate.file.clone(),
        metrics,
        improved_count,
        regressed_count,
        within_noise_count,
        unavailable_count,
    })
}

fn verdict_label(v: ComparisonVerdict) -> &'static str {
    match v {
        ComparisonVerdict::Improved => "improved",
        ComparisonVerdict::Regressed => "regressed",
        ComparisonVerdict::WithinNoise => "within_noise",
        ComparisonVerdict::Unavailable => "unavailable",
    }
}

/// Render a human-readable comparison table.
pub fn render_comparison(cmp: &ComparisonReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "=== LocalDesk Telemetry Compare ({} -> {}) ===\n",
        cmp.baseline_file, cmp.candidate_file
    ));
    out.push_str("metric | baseline | candidate | delta | delta_pct | noise_threshold | verdict\n");
    for m in &cmp.metrics {
        out.push_str(&format!(
            "{} | {} | {} | {} | {} | {} | {}\n",
            m.metric,
            fmt_num(m.baseline),
            fmt_num(m.candidate),
            fmt_delta(m.delta),
            m.delta_pct.map(|v| format!("{v:+.1}%")).unwrap_or_else(|| "n/a".into()),
            fmt_num(m.noise_threshold),
            verdict_label(m.verdict),
        ));
    }
    out.push_str(&format!(
        "summary: improved={} regressed={} within_noise={} unavailable={}\n",
        cmp.improved_count,
        cmp.regressed_count,
        cmp.within_noise_count,
        cmp.unavailable_count
    ));
    out
}

fn fmt_num(v: Option<f64>) -> String {
    v.map(|x| format!("{x:.2}")).unwrap_or_else(|| "n/a".into())
}

fn fmt_delta(v: Option<f64>) -> String {
    v.map(|x| format!("{x:+.2}")).unwrap_or_else(|| "n/a".into())
}

fn select_group<'a>(
    groups: &'a [SessionGroup],
    role: Option<&str>,
    session_id: Option<u64>,
) -> Result<&'a SessionGroup> {
    groups
        .iter()
        .filter(|group| {
            let Some(first) = group.records.first() else {
                return false;
            };
            if let Some(role) = role {
                if first.role != role {
                    return false;
                }
            }
            if let Some(sid) = session_id {
                if first.session_id != sid {
                    return false;
                }
            }
            true
        })
        .max_by_key(|group| group.last_seq)
        .ok_or_else(|| {
            anyhow!(
                "no matching session found (role={}, session_id={})",
                role.unwrap_or("any"),
                session_id
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "any".into())
            )
        })
}

fn load_report(
    path: &std::path::Path,
    role: Option<&str>,
    session_id: Option<u64>,
) -> Result<AnalysisReport> {
    let (records, malformed) = crate::telemetry_check::load_telemetry_records(path)?;
    if records.is_empty() {
        anyhow::bail!(
            "no valid telemetry records in {} ({} malformed lines)",
            path.display(),
            malformed
        );
    }
    let groups = crate::telemetry_check::group_sessions(records);
    let group = select_group(&groups, role, session_id)
        .map_err(|err| anyhow::anyhow!("{err} in {}", path.display()))?;
    let report = analyze_windows(&path.display().to_string(), group);
    if report.active_windows == 0 {
        anyhow::bail!(
            "session in {} has no active windows (frames>=5 and fps>=5); was the viewer idle?",
            path.display()
        );
    }
    Ok(report)
}

pub fn run_analyze_telemetry(opts: AnalyzeOptions) -> Result<()> {
    let path = match opts.file {
        Some(ref p) => p.clone(),
        None => crate::telemetry_check::discover_telemetry_file(opts.log_dir.as_deref())?,
    };
    let report = load_report(&path, opts.role.as_deref(), opts.session_id)?;

    if let Some(compare_path) = opts.compare.as_ref() {
        let baseline = load_report(compare_path, None, opts.session_id)?;
        let cmp = compare_reports(&baseline, &report)?;
        if opts.json {
            let doc = serde_json::json!({
                "baseline": baseline,
                "candidate": report,
                "comparison": cmp,
            });
            println!("{}", serde_json::to_string_pretty(&doc)?);
        } else {
            print!("{}", render_comparison(&cmp));
        }
        if opts.fail_on_regression && cmp.regressed_count > 0 {
            anyhow::bail!(
                "{} metric(s) regressed beyond the noise floor",
                cmp.regressed_count
            );
        }
        return Ok(());
    }

    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_report(&report));
    }
    Ok(())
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
    Unavailable,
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
    pub unavailable_count: usize,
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

    let is_viewer = report.role != "host";
    if is_viewer && queue_ratio > 0.5 && report.max_loss_rate_pct < 1.0 {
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
        if is_viewer && bitrate < 2500.0 {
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
                    format!("bitrate_median={}", fmt_kbps(report.bitrate_median_kbps)),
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

fn effective_fps(rec: &TelemetryRecord) -> f64 {
    if rec.fps > 0.0 {
        rec.fps
    } else if rec.window_ms > 0 {
        rec.frames as f64 * 1000.0 / rec.window_ms as f64
    } else {
        0.0
    }
}

fn is_active(rec: &TelemetryRecord) -> bool {
    rec.frames >= 5 && effective_fps(rec) >= 5.0
}

#[cfg(test)]
fn total_windows(records: &[TelemetryRecord]) -> usize {
    records.len()
}

#[cfg(test)]
fn active_windows(records: &[TelemetryRecord]) -> usize {
    records.iter().filter(|r| is_active(r)).count()
}

#[cfg(test)]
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
            let queue_high = r.quic_min_rtt_ms > 0.0
                && (r.quic_rtt_ms - r.quic_min_rtt_ms) >= 20.0;
            net_high || queue_high
        })
        .count();
    let max_loss_rate_pct = active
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
        let rows = [record("viewer", 60, 60.0, Some(8.0), None, None)];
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

    fn report_with_samples(
        role: &str,
        total_p95_samples: Vec<f64>,
        bitrate_samples: Vec<f64>,
    ) -> AnalysisReport {
        let med_total = median(&total_p95_samples);
        let mut report = synthetic_report((0, total_p95_samples.len()), 0.0, median(&bitrate_samples), None, None, None);
        report.role = role.to_string();
        report.stages[4] = StageSummary {
            stage: "total".to_string(),
            p50_median: None,
            p95_median: med_total,
            p95_p95: med_total,
            samples: total_p95_samples.len(),
        };
        report.samples.total_p95 = total_p95_samples;
        report.samples.bitrate_kbps = bitrate_samples;
        report
    }

    #[test]
    fn compare_within_noise_when_below_threshold() {
        let baseline = report_with_samples("viewer", vec![40.0, 40.0, 40.0, 40.0], vec![3000.0]);
        let candidate = report_with_samples("viewer", vec![41.0, 41.0, 41.0, 41.0], vec![3010.0]);
        let cmp = compare_reports(&baseline, &candidate).expect("same role");
        let total = cmp.metrics.iter().find(|m| m.metric == "total_p95_median").unwrap();
        assert_eq!(total.verdict, ComparisonVerdict::WithinNoise);
    }

    #[test]
    fn compare_improved_when_candidate_lower_beyond_threshold() {
        let baseline = report_with_samples("viewer", vec![40.0, 40.0, 40.0, 40.0], vec![3000.0]);
        let candidate = report_with_samples("viewer", vec![30.0, 30.0, 30.0, 30.0], vec![3000.0]);
        let cmp = compare_reports(&baseline, &candidate).expect("same role");
        let total = cmp.metrics.iter().find(|m| m.metric == "total_p95_median").unwrap();
        assert_eq!(total.verdict, ComparisonVerdict::Improved);
        assert_eq!(total.delta, Some(-10.0));
    }

    #[test]
    fn compare_regressed_when_candidate_higher_beyond_threshold() {
        let baseline = report_with_samples("viewer", vec![40.0, 40.0, 40.0, 40.0], vec![3000.0]);
        let candidate = report_with_samples("viewer", vec![50.0, 50.0, 50.0, 50.0], vec![3000.0]);
        let cmp = compare_reports(&baseline, &candidate).expect("same role");
        let total = cmp.metrics.iter().find(|m| m.metric == "total_p95_median").unwrap();
        assert_eq!(total.verdict, ComparisonVerdict::Regressed);
        assert_eq!(cmp.regressed_count, 1);
    }

    #[test]
    fn compare_uses_mad_noise_floor() {
        let baseline = report_with_samples("viewer", vec![30.0, 30.0, 50.0, 50.0], vec![3000.0]);
        let candidate = report_with_samples("viewer", vec![43.0, 43.0, 43.0, 43.0], vec![3000.0]);
        let cmp = compare_reports(&baseline, &candidate).expect("same role");
        let total = cmp.metrics.iter().find(|m| m.metric == "total_p95_median").unwrap();
        assert_eq!(total.baseline, Some(40.0));
        assert!((total.noise_threshold.unwrap() - 14.826).abs() < 1e-9);
        assert_eq!(total.verdict, ComparisonVerdict::WithinNoise);
    }

    #[test]
    fn compare_rejects_role_mismatch() {
        let baseline = report_with_samples("viewer", vec![40.0], vec![3000.0]);
        let candidate = report_with_samples("host", vec![40.0], vec![3000.0]);
        assert!(compare_reports(&baseline, &candidate).is_err());
    }

    #[test]
    fn bitrate_higher_is_improvement() {
        let baseline = report_with_samples("viewer", vec![40.0], vec![3000.0]);
        let candidate = report_with_samples("viewer", vec![40.0], vec![4000.0]);
        let cmp = compare_reports(&baseline, &candidate).expect("same role");
        let bitrate = cmp.metrics.iter().find(|m| m.metric == "bitrate_median_kbps").unwrap();
        assert_eq!(bitrate.verdict, ComparisonVerdict::Improved);
    }

    #[test]
    fn render_comparison_contains_table_and_counts() {
        let baseline = report_with_samples("viewer", vec![40.0], vec![3000.0]);
        let candidate = report_with_samples("viewer", vec![50.0], vec![3000.0]);
        let cmp = compare_reports(&baseline, &candidate).expect("same role");
        let text = render_comparison(&cmp);
        assert!(text.contains("metric | baseline | candidate | delta | delta_pct | noise_threshold | verdict"));
        assert!(text.contains("regressed=1"));
    }

    #[test]
    fn legacy_record_without_fps_derives_fps_for_active_window() {
        let mut rec = record("viewer", 60, 0.0, Some(8.0), None, Some(40.0));
        rec.window_ms = 5000;
        assert!(is_active(&rec));
        rec.frames = 2;
        assert!(!is_active(&rec));
    }

    #[test]
    fn analyze_windows_real_queue_rule_and_zero_min_rtt() {
        let mut rows = Vec::new();
        for i in 0..5 {
            let mut r = record("viewer", 60, 60.0, Some(8.0), Some(if i < 4 { 30.0 } else { 10.0 }), Some(40.0));
            r.quic_rtt_ms = if i < 4 { 50.0 } else { 10.0 };
            r.quic_min_rtt_ms = 5.0;
            r.quic_loss_rate_pct = 0.0;
            rows.push(r);
        }
        let group = SessionGroup { records: rows, last_elapsed_ms: 5000, last_seq: 4 };
        let report = analyze_windows("sample.jsonl", &group);
        assert_eq!(report.network_queue_windows, 4);
        assert_eq!(report.bottleneck, Bottleneck::NetworkQueue);

        let mut zero_min = Vec::new();
        for _ in 0..5 {
            let mut r = record("viewer", 60, 60.0, Some(8.0), Some(10.0), Some(40.0));
            r.quic_rtt_ms = 50.0;
            r.quic_min_rtt_ms = 0.0;
            zero_min.push(r);
        }
        let group = SessionGroup { records: zero_min, last_elapsed_ms: 5000, last_seq: 4 };
        let report = analyze_windows("sample.jsonl", &group);
        assert_eq!(report.network_queue_windows, 0);
    }

    #[test]
    fn host_report_does_not_get_viewer_only_bottleneck_rules() {
        let mut report = synthetic_report((0, 5), 0.0, Some(500.0), None, None, None);
        report.role = "host".to_string();
        assert_eq!(classify_bottleneck(&report).0, Bottleneck::Mixed);
    }

    #[test]
    fn compare_missing_metric_is_unavailable_not_within_noise() {
        let mut baseline = report_with_samples("viewer", vec![40.0], vec![3000.0]);
        baseline.stages[1] = StageSummary { stage: "net".to_string(), p50_median: None, p95_median: None, p95_p95: None, samples: 0 };
        baseline.samples.net_p50.clear();
        baseline.samples.net_p95.clear();
        let mut candidate = report_with_samples("viewer", vec![40.0], vec![3000.0]);
        candidate.stages[1] = StageSummary { stage: "net".to_string(), p50_median: Some(10.0), p95_median: None, p95_p95: None, samples: 0 };
        let cmp = compare_reports(&baseline, &candidate).expect("same role");
        let net = cmp.metrics.iter().find(|m| m.metric == "net_p95_median").unwrap();
        assert_eq!(net.verdict, ComparisonVerdict::Unavailable);
        assert_eq!(cmp.unavailable_count, 3);
    }

    #[test]
    fn cli_compare_role_mismatch_bails_with_role_error() {
        let dir = std::env::temp_dir().join(format!("ld-analyze-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let viewer = dir.join("viewer.jsonl");
        let host = dir.join("host.jsonl");
        std::fs::write(&viewer, sample_jsonl("viewer", 1)).unwrap();
        std::fs::write(&host, sample_jsonl("host", 1)).unwrap();
        let err = run_analyze_telemetry(AnalyzeOptions {
            file: Some(viewer),
            log_dir: None,
            role: Some("viewer".to_string()),
            session_id: None,
            compare: Some(host),
            json: false,
            fail_on_regression: false,
        })
        .expect_err("role mismatch must fail");
        assert!(err.to_string().contains("different roles"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sample_jsonl(role: &str, count: usize) -> String {
        let mut out = String::new();
        for i in 0..count {
            out.push_str(&format!(
                "{{\"schema_version\":1,\"ts_utc\":\"2026-12-23T00:00:00.000Z\",\"event\":\"interval\",\"session_id\":1,\"version\":\"1.14.3\",\"role\":\"{role}\",\"mode\":\"sdl\",\"peer\":\"10.100.24.235:9443\",\"width\":1920,\"height\":1080,\"chroma\":\"4:4:4\",\"encoder\":\"native_hevc_nvenc\",\"decoder\":\"hevc-cuda\",\"elapsed_ms\":{},\"window_ms\":5000,\"latency_ms\":{{\"encode\":{{\"p50\":5.0,\"p95\":8.0,\"p99\":9.0}},\"net\":{{\"p50\":10.0,\"p95\":12.0,\"p99\":14.0}},\"decode\":{{\"p50\":2.0,\"p95\":3.0,\"p99\":4.0}},\"present\":{{\"p50\":0.2,\"p95\":0.3,\"p99\":0.4}},\"total\":{{\"p50\":20.0,\"p95\":25.0,\"p99\":30.0}}}},\"frames\":60,\"fps\":60.0,\"inter_frame_jitter_ms\":{{\"p50\":1.0,\"p95\":5.0,\"p99\":8.0}},\"backpressure\":{{\"frames_dropped\":0,\"codec_errors\":0}},\"transport\":{{\"bitrate_kbps\":3000.0,\"quic_rtt_ms\":10.0,\"quic_min_rtt_ms\":5.0,\"quic_loss_rate_pct\":0.0}}}}\n",
                (i as u64 + 1) * 5000
            ));
        }
        out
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

    #[test]
    fn max_loss_ignores_idle_windows() {
        let mut active = record("viewer", 60, 60.0, Some(8.0), Some(15.0), Some(40.0));
        active.quic_loss_rate_pct = 0.0;
        let mut idle = record("viewer", 0, 0.0, Some(0.0), Some(0.0), Some(0.0));
        idle.quic_loss_rate_pct = 15.0;
        let group = SessionGroup {
            records: vec![active, idle],
            last_elapsed_ms: 5000,
            last_seq: 1,
        };
        let report = analyze_windows("sample.jsonl", &group);
        assert_eq!(report.active_windows, 1);
        assert_eq!(report.max_loss_rate_pct, 0.0);
    }
}

#[cfg(test)]
#[test]
fn pbt_analysis_bounds() {
    crate::pbt::check(|c| {
        let mut data: Vec<_> = c.0.iter().map(|v| (v % 10000) as f64).collect();
        let mid = median(&data);
        let p95 = percentile_nearest(&data, 95.);
        data.sort_by(f64::total_cmp);
        let n = data.len();
        assert_eq!(
            p95,
            data.get((95 * n).div_ceil(100).saturating_sub(1)).copied()
        );
        if n == 0 {
            assert!(mid.is_none());
        } else {
            assert_eq!(mid, Some((data[(n - 1) / 2] + data[n / 2]) / 2.));
        }
    });
}
