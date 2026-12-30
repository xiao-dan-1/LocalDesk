use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{anyhow, bail, Context, Result};
use localdesk_transport::default_config_dir;

use crate::observability::{
    is_hardware_decoder, is_hardware_encoder, StageSummaryJson, TelemetryJsonRecord,
};

#[derive(Debug, Clone)]
pub struct CheckTelemetryOptions {
    pub file: Option<PathBuf>,
    pub log_dir: Option<PathBuf>,
    pub role: Option<String>,
    pub session_id: Option<u64>,
    pub peer: Option<String>,
    pub last_intervals: Option<usize>,
    pub allow_sw: bool,
    pub min_frames: u64,
    pub min_duration_secs: u64,
    pub max_encode_p95_ms: f64,
    pub max_total_p95_ms: f64,
    pub max_total_p99_ms: f64,
    pub max_present_p95_ms: f64,
    pub max_jitter_p95_ms: f64,
    pub max_dropped_frames: u64,
    pub max_loss_rate_pct: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowKind {
    Interval,
    SessionEnd,
    Other,
}

impl From<&str> for WindowKind {
    fn from(event: &str) -> Self {
        match event {
            "interval" => Self::Interval,
            "session_end" => Self::SessionEnd,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JitterMetric {
    Raw,
    Active,
    Transit,
}

#[derive(Debug, Clone)]
pub(crate) struct TelemetryRecord {
    pub(crate) ts_utc: String,
    pub(crate) event: WindowKind,
    pub(crate) session_id: u64,
    pub(crate) version: String,
    pub(crate) role: String,
    pub(crate) mode: String,
    pub(crate) peer: String,
    pub(crate) width: u64,
    pub(crate) height: u64,
    pub(crate) chroma: String,
    pub(crate) encoder: Option<String>,
    pub(crate) decoder: Option<String>,
    pub(crate) elapsed_ms: u64,
    pub(crate) window_ms: u64,
    pub(crate) encode: StageSummaryJson,
    pub(crate) net: Option<StageSummaryJson>,
    pub(crate) decode: Option<StageSummaryJson>,
    pub(crate) decode_queue: Option<StageSummaryJson>,
    pub(crate) decode_exec: Option<StageSummaryJson>,
    pub(crate) present: Option<StageSummaryJson>,
    pub(crate) total: Option<StageSummaryJson>,
    pub(crate) frames: u64,
    pub(crate) fps: f64,
    pub(crate) stats_samples: Option<u64>,
    pub(crate) stats_truncated: Option<bool>,
    pub(crate) jitter: StageSummaryJson,
    pub(crate) active_jitter: Option<StageSummaryJson>,
    pub(crate) transit_jitter: Option<StageSummaryJson>,
    pub(crate) active_jitter_samples: Option<u64>,
    pub(crate) frames_dropped: u64,
    pub(crate) codec_errors: u64,
    pub(crate) quic_lost_packets: u64,
    pub(crate) quic_sent_packets: u64,
    pub(crate) quic_loss_rate_pct: f64,
    pub(crate) bitrate_kbps: f64,
    pub(crate) quic_rtt_ms: f64,
    pub(crate) quic_min_rtt_ms: f64,
    pub(crate) log_dropped_events: u64,
}

impl TelemetryRecord {
    // Transit is diagnostic. Its presence must never bypass the existing
    // active gate or the raw gate on older records.
    pub(crate) fn gated_jitter(&self) -> JitterMetric {
        if self.active_jitter_samples.is_some() || self.active_jitter.is_some() {
            JitterMetric::Active
        } else {
            JitterMetric::Raw
        }
    }

    pub(crate) fn jitter_p95(&self, metric: JitterMetric) -> Option<f64> {
        match metric {
            JitterMetric::Raw => self.jitter.p95,
            JitterMetric::Active => self.active_jitter?.p95,
            JitterMetric::Transit => self.transit_jitter?.p95,
        }
    }

    pub(crate) fn validate_active_samples(&self) -> Result<()> {
        // A Viewer with no presentations may report received frames and zero samples.
        // Older logs do not include the sample count.
        if self.stats_samples == Some(0) {
            bail!("{} frames but no latency samples", self.frames);
        }
        self.encode.p95.context("missing encode P95")?;
        if self.role == "viewer" {
            let total = self.total.context("missing total latency")?;
            total.p95.context("missing total P95")?;
            total.p99.context("missing total P99")?;
            if self.mode == "sdl" {
                self.present.and_then(|s| s.p95).context("missing SDL present P95")?;
            }
        }
        if self.active_jitter_samples.is_some_and(|n| n > 0) || self.active_jitter.is_some() {
            self.jitter_p95(JitterMetric::Active)
                .context("missing active jitter P95")?;
        } else if self.gated_jitter() == JitterMetric::Raw && self.frames > 1 {
            self.jitter_p95(JitterMetric::Raw)
                .context("missing inter-frame jitter P95")?;
        }
        Ok(())
    }

    pub(crate) fn from_json_line(line: &str) -> Result<Self> {
        let raw: TelemetryJsonRecord =
            serde_json::from_str(line).context("parse telemetry JSON line")?;
        let latency = raw.latency_ms.unwrap_or_default();
        Ok(Self {
            ts_utc: raw.ts_utc,
            event: raw.event.as_str().into(),
            session_id: raw.session_id,
            version: raw.version,
            role: raw.role,
            mode: raw.mode,
            peer: raw.peer,
            width: u64::from(raw.width),
            height: u64::from(raw.height),
            chroma: raw.chroma,
            encoder: raw.encoder,
            decoder: raw.decoder,
            elapsed_ms: raw.elapsed_ms,
            window_ms: raw.window_ms,
            encode: latency.encode.unwrap_or_default(),
            net: latency.net,
            decode: latency.decode,
            decode_queue: latency.decode_queue,
            decode_exec: latency.decode_exec,
            present: latency.present,
            total: latency.total,
            frames: raw.frames,
            fps: raw.fps,
            stats_samples: raw.stats_samples,
            stats_truncated: raw.stats_truncated,
            jitter: raw.inter_frame_jitter_ms.unwrap_or_default(),
            active_jitter: raw.active_jitter_ms,
            transit_jitter: raw.transit_jitter_ms,
            active_jitter_samples: raw.active_jitter_samples,
            frames_dropped: raw.backpressure.frames_dropped,
            codec_errors: raw.backpressure.codec_errors,
            quic_lost_packets: raw.transport.quic_lost_packets,
            quic_sent_packets: raw.transport.quic_sent_packets,
            quic_loss_rate_pct: raw.transport.quic_loss_rate_pct,
            bitrate_kbps: raw.transport.bitrate_kbps,
            quic_rtt_ms: raw.transport.quic_rtt_ms,
            quic_min_rtt_ms: raw.transport.quic_min_rtt_ms,
            log_dropped_events: raw.log_dropped_events,
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SessionGroup {
    pub(crate) records: Vec<TelemetryRecord>,
    pub(crate) last_elapsed_ms: u64,
    pub(crate) last_seq: usize,
}

pub(crate) fn group_sessions(records: Vec<TelemetryRecord>) -> Vec<SessionGroup> {
    let mut sessions: Vec<SessionGroup> = Vec::new();
    let mut active_by_key: HashMap<(String, u64, String, String), usize> = HashMap::new();

    for (seq, rec) in records.into_iter().enumerate() {
        let key = (
            rec.role.clone(),
            rec.session_id,
            rec.peer.clone(),
            rec.mode.clone(),
        );
        let is_end = rec.event == WindowKind::SessionEnd;
        let elapsed = rec.elapsed_ms;

        if let Some(&idx) = active_by_key.get(&key) {
            if elapsed < sessions[idx].last_elapsed_ms {
                // Process restart or counter reset: close prior group and start fresh.
                active_by_key.remove(&key);
            } else {
                sessions[idx].last_elapsed_ms = elapsed;
                sessions[idx].last_seq = seq;
                sessions[idx].records.push(rec);
                if is_end {
                    active_by_key.remove(&key);
                }
                continue;
            }
        }

        let idx = sessions.len();
        sessions.push(SessionGroup {
            last_elapsed_ms: elapsed,
            last_seq: seq,
            records: vec![rec],
        });
        if !is_end {
            active_by_key.insert(key, idx);
        }
    }

    sessions
}

#[derive(Debug, Clone)]
struct GateRow {
    metric: &'static str,
    measured: String,
    threshold: String,
    status: &'static str,
    passed: bool,
}

#[derive(Debug, Clone)]
struct StageAggregate {
    worst: f64,
    median: f64,
}

fn aggregate_stage(values: &[f64]) -> Option<StageAggregate> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let worst = *sorted.last()?;
    let median = sorted[(sorted.len() - 1) / 2];
    Some(StageAggregate { worst, median })
}

#[derive(Debug, Clone)]
struct WindowCoverage {
    encoders: Vec<String>,
    decoders: Vec<String>,
}

impl WindowCoverage {
    fn from_active_windows<'a>(records: impl Iterator<Item = &'a TelemetryRecord>) -> Result<Self> {
        let mut encoders = BTreeSet::new();
        let mut decoders = BTreeSet::new();
        for rec in records.filter(|r| r.frames > 0) {
            rec.validate_active_samples().with_context(|| {
                format!(
                    "incomplete {:?} at {} (elapsed {} ms)",
                    rec.event, rec.ts_utc, rec.elapsed_ms
                )
            })?;
            encoders.insert(rec.encoder.as_deref().unwrap_or("unknown"));
            if rec.role == "viewer" {
                decoders.insert(rec.decoder.as_deref().unwrap_or("unknown"));
            }
        }
        Ok(Self {
            encoders: encoders.into_iter().map(str::to_owned).collect(),
            decoders: decoders.into_iter().map(str::to_owned).collect(),
        })
    }
}

#[derive(Debug, Clone)]
struct MotionJitter {
    active_p95: Option<StageAggregate>,
    raw_p95: Option<StageAggregate>,
}

#[derive(Debug, Clone)]
struct JitterStats {
    legacy_p95: Option<StageAggregate>,
    transit_p95: Option<StageAggregate>,
    motion: Option<MotionJitter>,
}

impl JitterStats {
    fn from_windows(records: &[&TelemetryRecord]) -> Self {
        let (modern, legacy): (Vec<_>, Vec<_>) = records
            .iter()
            .copied()
            .filter(|r| r.frames > 0)
            .partition(|r| r.gated_jitter() == JitterMetric::Active);
        let raw_p95 = |windows: &[&TelemetryRecord]| {
            aggregate_stage(&windows.iter()
                .filter(|r| r.frames > 1)
                .filter_map(|r| r.jitter_p95(JitterMetric::Raw))
                .collect::<Vec<_>>())
        };
        Self {
            legacy_p95: raw_p95(&legacy),
            transit_p95: aggregate_stage(
                &records
                    .iter()
                    .filter(|r| r.frames > 0)
                    .filter_map(|r| r.jitter_p95(JitterMetric::Transit))
                    .collect::<Vec<_>>(),
            ),
            motion: (!modern.is_empty()).then(|| MotionJitter {
                active_p95: aggregate_stage(&modern.iter()
                    .filter_map(|r| r.jitter_p95(JitterMetric::Active))
                    .collect::<Vec<_>>()),
                raw_p95: raw_p95(&modern),
            }),
        }
    }
}

#[derive(Debug, Clone)]
struct EvaluatedSession {
    source: WindowKind,
    source_label: String,
    role: String,
    mode: String,
    session_id: u64,
    version: String,
    peer: String,
    width: u64,
    height: u64,
    chroma: String,
    coverage: WindowCoverage,
    frames: u64,
    duration_ms: u64,
    encode_p95: Option<StageAggregate>,
    decode_queue_p95: Option<StageAggregate>,
    decode_exec_p95: Option<StageAggregate>,
    total_p95: Option<StageAggregate>,
    total_p99: Option<StageAggregate>,
    present_p95: Option<StageAggregate>,
    jitter: JitterStats,
    frames_dropped: u64,
    codec_errors: u64,
    quic_lost_packets: u64,
    quic_sent_packets: u64,
    quic_loss_rate_pct: f64,
    log_dropped_events: u64,
    notes: Vec<String>,
}

fn evaluate_session_group(
    group: &SessionGroup,
    last_intervals: Option<usize>,
) -> Result<EvaluatedSession> {
    let intervals: Vec<&TelemetryRecord> = group
        .records
        .iter()
        .filter(|r| r.event == WindowKind::Interval)
        .collect();
    let session_end = group
        .records
        .iter()
        .rfind(|r| r.event == WindowKind::SessionEnd);

    if let Some(end) = session_end.filter(|_| last_intervals.is_none() || intervals.is_empty()) {
        let mut notes = Vec::new();
        if last_intervals.is_some() && intervals.is_empty() {
            notes.push("NOTE: session has no 5s interval windows; fell back to session_end".to_string());
        }
        let coverage = WindowCoverage::from_active_windows(intervals.iter().copied().chain([end]))?;
        let active_intervals: Vec<&TelemetryRecord> =
            intervals.iter().copied().filter(|r| r.frames > 0).collect();
        let interval_worst_total = aggregate_stage(
            &active_intervals
                .iter()
                .filter_map(|r| r.total.and_then(|t| t.p95))
                .collect::<Vec<_>>(),
        )
        .map(|a| a.worst);
        let interval_worst_encode = aggregate_stage(
            &active_intervals
                .iter()
                .filter_map(|r| r.encode.p95)
                .collect::<Vec<_>>(),
        )
        .map(|a| a.worst);

        let truncated = end.stats_truncated == Some(true)
            || (end.stats_samples.is_none() && end.frames > 4096);
        if truncated {
            let sample_desc = end
                .stats_samples
                .map(|s| s.to_string())
                .unwrap_or_else(|| "legacy<=4096".to_string());
            let extra = match (interval_worst_total, interval_worst_encode) {
                (Some(wt), _) => format!("; worst 5s active-window total P95={wt:.2}ms"),
                (None, Some(we)) => format!("; worst 5s active-window encode P95={we:.2}ms"),
                _ => String::new(),
            };
            notes.push(format!(
                "NOTE: session_end percentiles cover trailing {sample_desc} of {} frames{extra}",
                end.frames
            ));
        }

        let stage = |value: Option<f64>| {
            value.filter(|_| end.frames > 0).map(|ms| StageAggregate { worst: ms, median: ms })
        };
        if end.role == "viewer" {
            notes.push("NOTE: viewer QUIC loss reflects viewer->host control packets; check host telemetry for host->viewer video packet loss".to_string());
        }
        return Ok(EvaluatedSession {
            source: end.event,
            source_label: format!("session_end ({})", end.ts_utc),
            role: end.role.clone(),
            mode: end.mode.clone(),
            session_id: end.session_id,
            version: end.version.clone(),
            peer: end.peer.clone(),
            width: end.width,
            height: end.height,
            chroma: end.chroma.clone(),
            coverage,
            frames: end.frames,
            duration_ms: end.elapsed_ms,
            encode_p95: stage(end.encode.p95),
            decode_queue_p95: stage(end.decode_queue.and_then(|d| d.p95)),
            decode_exec_p95: stage(end.decode_exec.and_then(|d| d.p95)),
            total_p95: stage(end.total.and_then(|t| t.p95)),
            total_p99: stage(end.total.and_then(|t| t.p99)),
            present_p95: stage(end.present.and_then(|p| p.p95)),
            jitter: JitterStats::from_windows(&[end]),
            frames_dropped: end.frames_dropped,
            codec_errors: end.codec_errors,
            quic_lost_packets: end.quic_lost_packets,
            quic_sent_packets: end.quic_sent_packets,
            quic_loss_rate_pct: end.quic_loss_rate_pct,
            log_dropped_events: end.log_dropped_events,
            notes,
        });
    }

    if intervals.is_empty() {
        bail!("selected session has no interval or session_end records");
    }

    let selected: &[&TelemetryRecord] = match last_intervals {
        Some(n) if n > 0 && intervals.len() > n => &intervals[intervals.len() - n..],
        Some(0) => bail!("--last-intervals must be >= 1"),
        _ => &intervals[..],
    };

    let coverage = WindowCoverage::from_active_windows(selected.iter().copied())?;
    let last = *selected.last().context("non-empty selected intervals")?;
    let active: Vec<&TelemetryRecord> = selected.iter().copied().filter(|r| r.frames > 0).collect();

    let total_frames: u64 = selected.iter().map(|r| r.frames).sum();
    let duration_ms: u64 = selected.iter().map(|r| r.window_ms).sum();
    let frames_dropped: u64 = selected.iter().map(|r| r.frames_dropped).sum();
    let codec_errors: u64 = selected.iter().map(|r| r.codec_errors).sum();
    let quic_lost_packets: u64 = selected.iter().map(|r| r.quic_lost_packets).sum();
    let quic_sent_packets: u64 = selected.iter().map(|r| r.quic_sent_packets).sum();
    let quic_loss_rate_pct = if quic_sent_packets > 0 {
        (quic_lost_packets as f64) * 100.0 / (quic_sent_packets as f64)
    } else {
        0.0
    };

    let encode_p95 = aggregate_stage(
        &active.iter().filter_map(|r| r.encode.p95).collect::<Vec<_>>(),
    );
    let decode_queue_p95 = aggregate_stage(
        &active
            .iter()
            .filter_map(|r| r.decode_queue.and_then(|d| d.p95))
            .collect::<Vec<_>>(),
    );
    let decode_exec_p95 = aggregate_stage(
        &active
            .iter()
            .filter_map(|r| r.decode_exec.and_then(|d| d.p95))
            .collect::<Vec<_>>(),
    );
    let total_p95 = aggregate_stage(
        &active
            .iter()
            .filter_map(|r| r.total.and_then(|t| t.p95))
            .collect::<Vec<_>>(),
    );
    let total_p99 = aggregate_stage(
        &active
            .iter()
            .filter_map(|r| r.total.and_then(|t| t.p99))
            .collect::<Vec<_>>(),
    );
    let present_p95 = aggregate_stage(
        &active
            .iter()
            .filter_map(|r| r.present.and_then(|p| p.p95))
            .collect::<Vec<_>>(),
    );

    let mut notes = vec![format!(
        "NOTE: aggregated from {}/{} active 5s interval windows (latency/jitter show worst active window; session elapsed={}ms)",
        active.len(),
        selected.len(),
        last.elapsed_ms
    )];
    if last.role == "viewer" {
        notes.push("NOTE: viewer QUIC loss reflects viewer->host control packets; check host telemetry for host->viewer video packet loss".to_string());
    }

    Ok(EvaluatedSession {
        source: last.event,
        source_label: format!(
            "interval({}/{}, end={})",
            active.len(),
            selected.len(),
            last.ts_utc
        ),
        role: last.role.clone(),
        mode: last.mode.clone(),
        session_id: last.session_id,
        version: last.version.clone(),
        peer: last.peer.clone(),
        width: last.width,
        height: last.height,
        chroma: last.chroma.clone(),
        coverage,
        frames: total_frames,
        duration_ms,
        encode_p95,
        decode_queue_p95,
        decode_exec_p95,
        total_p95,
        total_p99,
        present_p95,
        jitter: JitterStats::from_windows(&active),
        frames_dropped,
        codec_errors,
        quic_lost_packets,
        quic_sent_packets,
        quic_loss_rate_pct,
        log_dropped_events: last.log_dropped_events,
        notes,
    })
}

fn format_stage_measured(agg: Option<&StageAggregate>, source: WindowKind) -> String {
    match agg {
        Some(a) if source == WindowKind::Interval => {
            format!("max={:.2} ms (med {:.2} ms)", a.worst, a.median)
        }
        Some(a) => format!("{:.2} ms", a.worst),
        None => "N/A".to_string(),
    }
}

fn evaluate_gates(eval: &EvaluatedSession, opts: &CheckTelemetryOptions) -> Vec<GateRow> {
    let mut rows = Vec::new();
    let is_viewer = eval.role == "viewer";

    rows.push(GateRow {
        metric: "Active Frames",
        measured: format!("{}", eval.frames),
        threshold: format!(">= {}", opts.min_frames),
        status: if eval.frames >= opts.min_frames {
            "PASS"
        } else {
            "FAIL"
        },
        passed: eval.frames >= opts.min_frames,
    });

    let duration_secs = eval.duration_ms as f64 / 1000.0;
    let min_dur_ms = opts.min_duration_secs.saturating_mul(1000);
    rows.push(GateRow {
        metric: "Session Duration",
        measured: format!("{duration_secs:.1} s"),
        threshold: format!(">= {} s", opts.min_duration_secs),
        status: if eval.duration_ms >= min_dur_ms {
            "PASS"
        } else {
            "FAIL"
        },
        passed: eval.duration_ms >= min_dur_ms,
    });

    if eval.frames > 0 && !opts.allow_sw {
        let encoders = &eval.coverage.encoders;
        let enc_hw = !encoders.is_empty() && encoders.iter().all(|s| is_hardware_encoder(s));
        rows.push(GateRow {
            metric: "Encoder HW Accel",
            measured: encoders.join(", "),
            threshold: "HW encoder".to_string(),
            status: if enc_hw { "PASS" } else { "FAIL" },
            passed: enc_hw,
        });

        if is_viewer {
            let decoders = &eval.coverage.decoders;
            let dec_hw = !decoders.is_empty() && decoders.iter().all(|s| is_hardware_decoder(s));
            rows.push(GateRow {
                metric: "Decoder HW Accel",
                measured: decoders.join(", "),
                threshold: "HW decoder".to_string(),
                status: if dec_hw { "PASS" } else { "FAIL" },
                passed: dec_hw,
            });
        }
    }

    let enc_ok = eval
        .encode_p95
        .as_ref()
        .is_some_and(|a| a.worst <= opts.max_encode_p95_ms);
    rows.push(GateRow {
        metric: "Encode Latency P95",
        measured: format_stage_measured(eval.encode_p95.as_ref(), eval.source),
        threshold: format!("<= {:.2} ms", opts.max_encode_p95_ms),
        status: if enc_ok { "PASS" } else { "FAIL" },
        passed: enc_ok,
    });

    if is_viewer {
        let tot95_ok = eval
            .total_p95
            .as_ref()
            .is_some_and(|a| a.worst <= opts.max_total_p95_ms);
        rows.push(GateRow {
            metric: "Total Latency P95",
            measured: format_stage_measured(eval.total_p95.as_ref(), eval.source),
            threshold: format!("<= {:.2} ms", opts.max_total_p95_ms),
            status: if tot95_ok { "PASS" } else { "FAIL" },
            passed: tot95_ok,
        });

        let tot99_ok = eval
            .total_p99
            .as_ref()
            .is_some_and(|a| a.worst <= opts.max_total_p99_ms);
        rows.push(GateRow {
            metric: "Total Latency P99",
            measured: format_stage_measured(eval.total_p99.as_ref(), eval.source),
            threshold: format!("<= {:.2} ms", opts.max_total_p99_ms),
            status: if tot99_ok { "PASS" } else { "FAIL" },
            passed: tot99_ok,
        });

        if eval.mode == "sdl" {
            let pres_ok = eval
                .present_p95
                .as_ref()
                .is_some_and(|a| a.worst <= opts.max_present_p95_ms);
            rows.push(GateRow {
                metric: "Present Latency P95",
                measured: format_stage_measured(eval.present_p95.as_ref(), eval.source),
                threshold: format!("<= {:.2} ms", opts.max_present_p95_ms),
                status: if pres_ok { "PASS" } else { "FAIL" },
                passed: pres_ok,
            });
        } else {
            rows.push(GateRow {
                metric: "Present Latency P95",
                measured: format!(
                    "{} (mode={})",
                    format_stage_measured(eval.present_p95.as_ref(), eval.source),
                    eval.mode
                ),
                threshold: "sdl only".to_string(),
                status: "SKIP",
                passed: true,
            });
        }

        if let Some(ref dq) = eval.decode_queue_p95 {
            rows.push(GateRow {
                metric: "Decode Queue P95",
                measured: format_stage_measured(Some(dq), eval.source),
                threshold: "diagnostic".to_string(),
                status: "INFO",
                passed: true,
            });
        }
        if let Some(ref dx) = eval.decode_exec_p95 {
            rows.push(GateRow {
                metric: "Decode Exec P95",
                measured: format_stage_measured(Some(dx), eval.source),
                threshold: "diagnostic".to_string(),
                status: "INFO",
                passed: true,
            });
        }
    }

    if let Some(motion) = &eval.jitter.motion {
        if let Some(aj) = &motion.active_p95 {
            let jitter_ok = aj.worst <= opts.max_jitter_p95_ms;
            rows.push(GateRow {
                metric: "Active Jitter P95",
                measured: format_stage_measured(Some(aj), eval.source),
                threshold: format!("<= {:.2} ms", opts.max_jitter_p95_ms),
                status: if jitter_ok { "PASS" } else { "FAIL" },
                passed: jitter_ok,
            });
        } else {
            rows.push(GateRow {
                metric: "Active Jitter P95",
                measured: "N/A (static/idle)".to_string(),
                threshold: format!("<= {:.2} ms", opts.max_jitter_p95_ms),
                status: "SKIP",
                passed: true,
            });
        }
        if let Some(raw) = &motion.raw_p95 {
            rows.push(GateRow {
                metric: "Raw Frame Jitter P95",
                measured: format_stage_measured(Some(raw), eval.source),
                threshold: "raw (incl idle)".to_string(),
                status: "INFO",
                passed: true,
            });
        }
    }
    if eval.frames > 0 && (eval.jitter.motion.is_none() || eval.jitter.legacy_p95.is_some()) {
        let legacy = eval.jitter.legacy_p95.as_ref();
        let jitter_ok = legacy.is_some_and(|a| a.worst <= opts.max_jitter_p95_ms);
        rows.push(GateRow {
            metric: "Inter-Frame Jitter P95",
            measured: format_stage_measured(legacy, eval.source),
            threshold: format!("<= {:.2} ms", opts.max_jitter_p95_ms),
            status: if jitter_ok { "PASS" } else { "FAIL" },
            passed: jitter_ok,
        });
    }

    rows.push(GateRow {
        metric: "Dropped Frames",
        measured: format!("{}", eval.frames_dropped),
        threshold: format!("<= {}", opts.max_dropped_frames),
        status: if eval.frames_dropped <= opts.max_dropped_frames {
            "PASS"
        } else {
            "FAIL"
        },
        passed: eval.frames_dropped <= opts.max_dropped_frames,
    });

    rows.push(GateRow {
        metric: "Codec Errors",
        measured: format!("{}", eval.codec_errors),
        threshold: "== 0".to_string(),
        status: if eval.codec_errors == 0 {
            "PASS"
        } else {
            "FAIL"
        },
        passed: eval.codec_errors == 0,
    });

    let loss_ok = eval.quic_loss_rate_pct <= opts.max_loss_rate_pct;
    rows.push(GateRow {
        metric: "QUIC Loss Rate",
        measured: format!(
            "{:.2}% ({}/{})",
            eval.quic_loss_rate_pct, eval.quic_lost_packets, eval.quic_sent_packets
        ),
        threshold: format!("<= {:.2}%", opts.max_loss_rate_pct),
        status: if loss_ok { "PASS" } else { "FAIL" },
        passed: loss_ok,
    });

    rows.push(GateRow {
        metric: "Log Dropped Events",
        measured: format!("{}", eval.log_dropped_events),
        threshold: "== 0".to_string(),
        status: if eval.log_dropped_events == 0 {
            "PASS"
        } else {
            "FAIL"
        },
        passed: eval.log_dropped_events == 0,
    });

    rows
}

pub(crate) fn discover_telemetry_file(log_dir: Option<&Path>) -> Result<PathBuf> {
    let dir = match log_dir {
        Some(d) => d.to_path_buf(),
        None => default_config_dir()
            .map(|d| d.join("logs"))
            .ok_or_else(|| anyhow!("cannot determine default config directory; pass --file"))?,
    };
    let mut candidates: Vec<(std::time::SystemTime, String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(&dir)
        .with_context(|| format!("read telemetry directory {}", dir.display()))?
    {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("telemetry-") || !name.ends_with(".jsonl") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        candidates.push((mtime, name.to_string(), path));
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    candidates
        .pop()
        .map(|(_, _, path)| path)
        .ok_or_else(|| anyhow!("no non-empty telemetry-*.jsonl found in {}", dir.display()))
}

pub(crate) fn load_telemetry_records(path: &Path) -> Result<(Vec<TelemetryRecord>, usize)> {
    let file = File::open(path)
        .with_context(|| format!("open telemetry file {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut records = Vec::new();
    let mut malformed = 0usize;
    for line in reader.lines() {
        let line = line.with_context(|| format!("read line from {}", path.display()))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match TelemetryRecord::from_json_line(trimmed) {
            Ok(rec) => records.push(rec),
            Err(_) => malformed += 1,
        }
    }
    Ok((records, malformed))
}

fn select_session<'a>(
    sessions: &'a [SessionGroup],
    opts: &CheckTelemetryOptions,
) -> Result<&'a SessionGroup> {
    sessions
        .iter()
        .filter(|group| {
            let Some(first) = group.records.first() else {
                return false;
            };
            if let Some(ref role) = opts.role {
                if first.role != *role {
                    return false;
                }
            }
            if let Some(sid) = opts.session_id {
                if first.session_id != sid {
                    return false;
                }
            }
            if let Some(ref peer_sub) = opts.peer {
                if !first.peer.contains(peer_sub) {
                    return false;
                }
            }
            true
        })
        .max_by_key(|group| group.last_seq)
        .ok_or_else(|| anyhow!("no matching session found in telemetry log"))
}

pub fn run_check_telemetry(opts: CheckTelemetryOptions) -> Result<()> {
    let path = match opts.file {
        Some(ref p) => p.clone(),
        None => discover_telemetry_file(opts.log_dir.as_deref())?,
    };
    let (records, malformed) = load_telemetry_records(&path)?;
    if records.is_empty() {
        bail!(
            "no valid telemetry records parsed from {} (malformed={malformed})",
            path.display()
        );
    }
    let sessions = group_sessions(records);
    let selected = select_session(&sessions, &opts)?;
    let eval = evaluate_session_group(selected, opts.last_intervals)?;
    let rows = evaluate_gates(&eval, &opts);
    let backend_names = |names: &[String]| {
        if names.is_empty() { "n/a".into() } else { names.join(", ") }
    };

    println!();
    println!("=== LocalDesk Telemetry Check ({}) ===", path.display());
    println!(
        "Session: role={} mode={} sid={} version={} peer={} {}x{} {} [enc={} -> dec={}] source={}",
        eval.role,
        eval.mode,
        eval.session_id,
        eval.version,
        eval.peer,
        eval.width,
        eval.height,
        eval.chroma,
        backend_names(&eval.coverage.encoders),
        backend_names(&eval.coverage.decoders),
        eval.source_label
    );
    if malformed > 0 {
        println!("NOTE: skipped {malformed} malformed line(s)");
    }
    if let Some(transit) = &eval.jitter.transit_p95 {
        println!(
            "NOTE: Transit Jitter P95={} (diagnostic only)",
            format_stage_measured(Some(transit), eval.source)
        );
    }
    for note in &eval.notes {
        println!("{note}");
    }
    println!(
        "{:<24} | {:<32} | {:<14} | Status",
        "Metric", "Measured", "Threshold"
    );
    println!("{}", "-".repeat(86));
    for r in &rows {
        println!(
            "{:<24} | {:<32} | {:<14} | {}",
            r.metric, r.measured, r.threshold, r.status
        );
    }
    println!("{}", "-".repeat(86));
    let total = rows.len();
    let passed = rows.iter().filter(|r| r.passed).count();
    let failed = total - passed;
    println!("SUMMARY: {passed}/{total} checks PASSED");

    if failed > 0 {
        bail!("telemetry check failed: {failed} check(s) did not meet thresholds");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_opts() -> CheckTelemetryOptions {
        CheckTelemetryOptions {
            file: None,
            log_dir: None,
            role: None,
            session_id: None,
            peer: None,
            last_intervals: None,
            allow_sw: false,
            min_frames: 30,
            min_duration_secs: 0,
            max_encode_p95_ms: 12.0,
            max_total_p95_ms: 25.0,
            max_total_p99_ms: 40.0,
            max_present_p95_ms: 8.0,
            max_jitter_p95_ms: 15.0,
            max_dropped_frames: 0,
            max_loss_rate_pct: 0.5,
        }
    }

    struct SampleLineOpts<'a> {
        event: &'a str,
        role: &'a str,
        mode: &'a str,
        sid: u64,
        elapsed_ms: u64,
        window_ms: u64,
        encoder: &'a str,
        decoder: Option<&'a str>,
        frames: u64,
        encode_p95: f64,
        total_p95: Option<f64>,
        total_p99: Option<f64>,
        present_p95: Option<f64>,
        jitter_p95: f64,
        dropped: u64,
        lost: u64,
        sent: u64,
    }

    fn sample_line(opts: SampleLineOpts<'_>) -> String {
        let SampleLineOpts {
            event,
            role,
            mode,
            sid,
            elapsed_ms,
            window_ms,
            encoder,
            decoder,
            frames,
            encode_p95,
            total_p95,
            total_p99,
            present_p95,
            jitter_p95,
            dropped,
            lost,
            sent,
        } = opts;
        let dec_json = match decoder {
            Some(d) => format!("\"{d}\""),
            None => "null".to_string(),
        };
        let total_json = match (total_p95, total_p99) {
            (Some(p95), Some(p99)) => format!("{{\"p50\":10.00,\"p95\":{p95:.2},\"p99\":{p99:.2}}}"),
            _ => "null".to_string(),
        };
        let present_json = match present_p95 {
            Some(p95) => format!("{{\"p50\":0.50,\"p95\":{p95:.2},\"p99\":{p95:.2}}}"),
            None => "null".to_string(),
        };
        let loss_pct = if sent > 0 {
            (lost as f64) * 100.0 / (sent as f64)
        } else {
            0.0
        };
        format!(
            "{{\"schema_version\":1,\"ts_utc\":\"2026-12-12T18:00:00.000Z\",\"event\":\"{event}\",\"session_id\":{sid},\"version\":\"1.2.0\",\"role\":\"{role}\",\"mode\":\"{mode}\",\"peer\":\"10.100.50.102:9443\",\"width\":2560,\"height\":1440,\"chroma\":\"4:4:4\",\"encoder\":\"{encoder}\",\"decoder\":{dec_json},\"elapsed_ms\":{elapsed_ms},\"window_ms\":{window_ms},\"latency_ms\":{{\"encode\":{{\"p50\":7.00,\"p95\":{encode_p95:.2},\"p99\":{encode_p95:.2}}},\"net\":null,\"decode\":null,\"present\":{present_json},\"total\":{total_json}}},\"clock_offset_us\":0,\"ping_min_rtt_ms\":4.00,\"frames\":{frames},\"fps\":60.00,\"inter_frame_jitter_ms\":{{\"p50\":1.00,\"p95\":{jitter_p95:.2},\"p99\":{jitter_p95:.2}}},\"backpressure\":{{\"frames_dropped\":{dropped},\"queue_overwrites\":0,\"queue_backpressure\":0,\"seq_gap_dropped\":0,\"codec_errors\":0}},\"transport\":{{\"video_bytes\":500000,\"bitrate_kbps\":800.00,\"idr_frames\":1,\"pli_requests\":0,\"quic_rtt_ms\":5.00,\"quic_min_rtt_ms\":3.00,\"quic_lost_packets\":{lost},\"quic_lost_bytes\":0,\"quic_sent_packets\":{sent},\"quic_loss_rate_pct\":{loss_pct:.2},\"quic_congestion_events\":0,\"quic_udp_tx_bytes\":510000,\"quic_udp_rx_bytes\":10000}},\"log_dropped_events\":0}}"
        )
    }

    #[test]
    fn serde_json_handles_escapes_unicode_and_schema_roundtrip() -> Result<()> {
        use crate::observability::{BackpressureSummary, TelemetrySummary, TransportSummary};
        use localdesk_core::StageSummary;

        let summary = TelemetrySummary {
            schema_version: 1,
            ts_utc: "2026-12-13T00:00:00.000Z".into(),
            event: "interval",
            session_id: 9,
            version: "1.3.0",
            role: "host",
            mode: "persistent",
            peer: "a\"b\\c\n\u{4e2d}".into(),
            width: 1920,
            height: 1080,
            chroma: "4:4:4",
            encoder: "hevc_nvenc".into(),
            decoder: None,
            elapsed_ms: 5000,
            window_ms: 5000,
            encode_ms: StageSummary { p50_ms: 6.1, p95_ms: 8.25, p99_ms: 9.0 },
            net_ms: None,
            decode_ms: None,
            decode_queue_ms: None,
            decode_exec_ms: None,
            present_ms: None,
            total_ms: None,
            clock_offset_us: 0,
            ping_min_rtt_ms: None,
            frames: 300,
            stats_samples: 300,
            stats_truncated: false,
            fps: 60.0,
            inter_frame_jitter_ms: StageSummary { p50_ms: 0.5, p95_ms: 1.5, p99_ms: 2.0 },
            active_jitter_ms: Some(StageSummary { p50_ms: 0.4, p95_ms: 1.2, p99_ms: 1.8 }),
            active_jitter_samples: 298,
            transit_jitter_ms: None,
            backpressure: BackpressureSummary::default(),
            transport: TransportSummary::default(),
            log_dropped_events: 0,
        };
        let line = summary.to_json_line()?;
        let rec = TelemetryRecord::from_json_line(&line).expect("parse written telemetry JSON");
        assert_eq!(rec.peer, "a\"b\\c\n中");
        assert_eq!(rec.session_id, 9);
        assert_eq!(rec.stats_samples, Some(300));
        assert_eq!(rec.stats_truncated, Some(false));
        assert_eq!(rec.encode.p95, Some(8.25));
        Ok(())
    }

    #[test]
    fn groups_interleaved_host_and_viewer_sessions_and_passes_clean_viewer() {
        let lines = [
            sample_line(SampleLineOpts {
                event: "interval", role: "host", mode: "loopback", sid: 1, elapsed_ms: 5000, window_ms: 5000,
                encoder: "hevc_nvenc", decoder: None, frames: 300, encode_p95: 7.5,
                total_p95: None, total_p99: None, present_p95: None, jitter_p95: 2.0, dropped: 0, lost: 0, sent: 500,
            }),
            sample_line(SampleLineOpts {
                event: "interval", role: "viewer", mode: "sdl", sid: 1, elapsed_ms: 5000, window_ms: 5000,
                encoder: "hevc_nvenc", decoder: Some("hevc-cuda"), frames: 300, encode_p95: 7.5,
                total_p95: Some(18.0), total_p99: Some(22.0), present_p95: Some(1.5), jitter_p95: 2.5, dropped: 0, lost: 1, sent: 500,
            }),
            sample_line(SampleLineOpts {
                event: "session_end", role: "host", mode: "loopback", sid: 1, elapsed_ms: 5200, window_ms: 5200,
                encoder: "hevc_nvenc", decoder: None, frames: 310, encode_p95: 7.6,
                total_p95: None, total_p99: None, present_p95: None, jitter_p95: 2.1, dropped: 0, lost: 0, sent: 520,
            }),
            sample_line(SampleLineOpts {
                event: "session_end", role: "viewer", mode: "sdl", sid: 1, elapsed_ms: 5200, window_ms: 5200,
                encoder: "hevc_nvenc", decoder: Some("hevc-cuda"), frames: 310, encode_p95: 7.6,
                total_p95: Some(17.9), total_p99: Some(21.5), present_p95: Some(1.4), jitter_p95: 2.4, dropped: 0, lost: 1, sent: 520,
            }),
        ];
        let recs: Vec<_> = lines
            .iter()
            .map(|l| TelemetryRecord::from_json_line(l).expect("parse record"))
            .collect();
        let sessions = group_sessions(recs);
        assert_eq!(sessions.len(), 2);

        let mut opts = default_opts();
        opts.role = Some("viewer".to_string());
        let selected = select_session(&sessions, &opts).expect("select viewer");
        let eval = evaluate_session_group(selected, None).expect("evaluate");
        let rows = evaluate_gates(&eval, &opts);
        assert!(rows.iter().all(|r| r.passed), "expected all pass: {rows:?}");
    }

    fn viewer_window(elapsed_ms: u64) -> TelemetryRecord {
        TelemetryRecord::from_json_line(&sample_line(SampleLineOpts {
            event: "interval", role: "viewer", mode: "sdl", sid: 1, elapsed_ms, window_ms: 5000,
            encoder: "hevc_nvenc", decoder: Some("hevc-cuda"), frames: 300, encode_p95: 7.5,
            total_p95: Some(18.0), total_p99: Some(22.0), present_p95: Some(1.5),
            jitter_p95: 2.5, dropped: 0, lost: 0, sent: 500,
        })).unwrap()
    }

    #[test]
    fn legacy_and_transit_jsonl_keep_original_jitter_gates() {
        let mut line = serde_json::json!({
            "event":"interval", "role":"host", "version":"1.9.0", "frames":60,
            "encoder":"hevc_nvenc", "latency_ms":{"encode":{"p95":3.0}},
            "inter_frame_jitter_ms":{"p95":25.0}, "backpressure":{}, "transport":{}
        });
        let evaluate = |line: &serde_json::Value| {
            let r = TelemetryRecord::from_json_line(&line.to_string()).unwrap();
            let eval = evaluate_session_group(&group_sessions(vec![r])[0], None).unwrap();
            let rows = evaluate_gates(&eval, &default_opts());
            (
                eval,
                rows.into_iter()
                    .filter(|r| !r.passed)
                    .map(|r| r.metric)
                    .collect::<Vec<_>>(),
            )
        };
        let (old, failures) = evaluate(&line);
        assert_eq!(old.source, WindowKind::Interval);
        assert_eq!(failures, ["Inter-Frame Jitter P95"]);
        line["transit_jitter_ms"] = serde_json::json!({"p95":0.1});
        assert_eq!(evaluate(&line).1, failures);
        for version in ["1.12.0", "1.13.0"] {
            line["version"] = version.into();
            line["event"] = "session_end".into();
            line["active_jitter_samples"] = 58.into();
            line["active_jitter_ms"] = serde_json::json!({"p95":15.01});
            assert_eq!(evaluate(&line).1, ["Active Jitter P95"]);
            line["active_jitter_ms"]["p95"] = 15.0.into();
            line["transit_jitter_ms"]["p95"] = 90.0.into();
            let (current, failures) = evaluate(&line);
            assert_eq!(current.source, WindowKind::SessionEnd);
            assert!(failures.is_empty());
            assert_eq!(current.jitter.transit_p95.unwrap().worst, 90.0);
            line["transit_jitter_ms"]["p95"] = 0.1.into();
        }
    }

    #[test]
    fn hardware_gate_checks_every_selected_active_window_even_with_session_end() {
        let mut first = viewer_window(5000);
        first.encoder = Some("libx264".into());
        first.decoder = Some("h264-sw".into());
        let mut end = viewer_window(10000);
        end.event = "session_end".into();
        let groups = group_sessions(vec![first, viewer_window(10000), end]);
        let mut opts = default_opts();
        for span in [None, Some(2), Some(1)] {
            let eval = evaluate_session_group(&groups[0], span).unwrap();
            let rows = evaluate_gates(&eval, &opts);
            let failed: Vec<_> = rows.iter().filter(|r| !r.passed).map(|r| r.metric).collect();
            if span == Some(1) {
                assert!(failed.is_empty());
            } else {
                assert_eq!(failed, ["Encoder HW Accel", "Decoder HW Accel"]);
            }
        }
        opts.allow_sw = true;
        let eval = evaluate_session_group(&groups[0], None).unwrap();
        assert!(evaluate_gates(&eval, &opts).iter().all(|r| r.passed));
    }

    #[test]
    fn null_encoder_is_an_unknown_backend_not_a_malformed_record() {
        let line = serde_json::json!({
            "event": "interval", "role": "host", "frames": 40, "encoder": null,
            "latency_ms": {"encode": {"p95": 3.0}}, "active_jitter_samples": 0,
            "backpressure": {}, "transport": {}
        });
        let rec = TelemetryRecord::from_json_line(&line.to_string()).unwrap();
        let eval = evaluate_session_group(&group_sessions(vec![rec])[0], None).unwrap();
        let rows = evaluate_gates(&eval, &default_opts());
        assert!(rows.iter().any(|r| r.metric == "Encoder HW Accel" && !r.passed));
    }

    #[test]
    fn required_samples_cannot_disappear_inside_an_aggregate() {
        let mut missing = viewer_window(5000);
        missing.total = None;
        let mut end = viewer_window(10000);
        end.event = "session_end".into();
        let groups = group_sessions(vec![missing, viewer_window(10000), end]);
        for span in [None, Some(2)] {
            let err = evaluate_session_group(&groups[0], span).unwrap_err();
            assert!(format!("{err:#}").contains("total"));
        }
        assert!(evaluate_session_group(&groups[0], Some(1)).is_ok());

        let check = |record| evaluate_session_group(&group_sessions(vec![record])[0], None);
        let mut no_present = viewer_window(5000);
        no_present.present = None;
        assert!(check(no_present.clone()).is_err());
        no_present.mode = "headless".into();
        assert!(check(no_present).is_ok());

        let mut no_stats = viewer_window(5000);
        no_stats.stats_samples = Some(0);
        assert!(check(no_stats).is_err());

        let mut stationary = viewer_window(5000);
        stationary.active_jitter_samples = Some(0);
        assert!(check(stationary.clone()).is_ok());
        stationary.active_jitter_samples = Some(38);
        assert!(check(stationary).is_err());
    }

    #[test]
    fn absent_percentiles_are_not_zero_measurements() {
        let line = serde_json::json!({
            "event":"interval", "role":"viewer", "mode":"sdl", "frames":40,
            "latency_ms":{"encode":{}, "present":{}, "total":{}},
            "backpressure":{}, "transport":{}, "active_jitter_samples":0
        });
        let check = |value: &serde_json::Value| {
            let record = TelemetryRecord::from_json_line(&value.to_string()).unwrap();
            evaluate_session_group(&group_sessions(vec![record])[0], None)
        };
        assert!(check(&line).is_err());
        let mut complete = line;
        complete["latency_ms"] = serde_json::json!({
            "encode":{"p95":0.0}, "total":{"p95":0.0, "p99":0.0}, "present":{"p95":0.0}
        });
        assert!(check(&complete).is_ok());
        for pointer in ["/latency_ms", "/latency_ms/encode", "/latency_ms/total/p99"] {
            let mut missing = complete.clone();
            *missing.pointer_mut(pointer).unwrap() = serde_json::Value::Null;
            assert!(check(&missing).is_err(), "{pointer}");
        }
        complete["latency_ms"]["total"].as_object_mut().unwrap().remove("p99");
        assert!(check(&complete).is_err());
    }

    #[test]
    fn catches_sw_decoder_fallback_latency_drops_and_quic_loss() {
        let line = sample_line(SampleLineOpts {
            event: "session_end",
            role: "viewer",
            mode: "sdl",
            sid: 1,
            elapsed_ms: 10000,
            window_ms: 10000,
            encoder: "h264_nvenc",
            decoder: Some("h264-sw"),
            frames: 600,
            encode_p95: 9.0,
            total_p95: Some(32.0),
            total_p99: Some(55.0),
            present_p95: Some(10.5),
            jitter_p95: 18.0,
            dropped: 3,
            lost: 10,
            sent: 1000,
        });
        let rec = TelemetryRecord::from_json_line(&line).expect("parse");
        let sessions = group_sessions(vec![rec]);
        let opts = default_opts();
        let eval = evaluate_session_group(&sessions[0], None).expect("eval");
        let rows = evaluate_gates(&eval, &opts);

        let failed_metrics: Vec<&str> = rows
            .iter()
            .filter(|r| !r.passed)
            .map(|r| r.metric)
            .collect();
        assert_eq!(
            failed_metrics,
            vec![
                "Decoder HW Accel",
                "Total Latency P95",
                "Total Latency P99",
                "Present Latency P95",
                "Inter-Frame Jitter P95",
                "Dropped Frames",
                "QUIC Loss Rate",
            ]
        );
    }

    #[test]
    fn aggregates_live_host_intervals_with_idle_windows_honestly() {
        let lines = [
            sample_line(SampleLineOpts {
                event: "interval", role: "host", mode: "persistent", sid: 1, elapsed_ms: 5000, window_ms: 5000,
                encoder: "hevc_nvenc", decoder: None, frames: 0, encode_p95: 0.0,
                total_p95: None, total_p99: None, present_p95: None, jitter_p95: 0.0, dropped: 0, lost: 0, sent: 5,
            }),
            sample_line(SampleLineOpts {
                event: "interval", role: "host", mode: "persistent", sid: 1, elapsed_ms: 10000, window_ms: 5000,
                encoder: "hevc_nvenc", decoder: None, frames: 200, encode_p95: 8.1,
                total_p95: None, total_p99: None, present_p95: None, jitter_p95: 11.2, dropped: 0, lost: 1, sent: 300,
            }),
            sample_line(SampleLineOpts {
                event: "interval", role: "host", mode: "persistent", sid: 1, elapsed_ms: 15000, window_ms: 5000,
                encoder: "hevc_nvenc", decoder: None, frames: 180, encode_p95: 9.4,
                total_p95: None, total_p99: None, present_p95: None, jitter_p95: 9.5, dropped: 0, lost: 0, sent: 200,
            }),
        ];
        let recs: Vec<_> = lines
            .iter()
            .map(|l| TelemetryRecord::from_json_line(l).expect("parse"))
            .collect();
        let sessions = group_sessions(recs);
        assert_eq!(sessions.len(), 1);
        let opts = default_opts();
        let eval = evaluate_session_group(&sessions[0], Some(3)).expect("eval");
        assert_eq!(eval.frames, 380);
        assert_eq!(eval.duration_ms, 15000);
        assert!((eval.encode_p95.as_ref().unwrap().worst - 9.4).abs() < 1e-6);
        assert!((eval.jitter.legacy_p95.as_ref().unwrap().worst - 11.2).abs() < 1e-6);
        assert!((eval.quic_loss_rate_pct - 0.1980198).abs() < 1e-3);
        let rows = evaluate_gates(&eval, &opts);
        assert!(rows.iter().all(|r| r.passed), "expected pass: {rows:?}");
    }

    #[test]
    fn selects_most_recently_active_session_even_when_short_session_started_later() {
        let lines = [
            sample_line(SampleLineOpts {
                event: "interval", role: "host", mode: "persistent", sid: 1, elapsed_ms: 5000, window_ms: 5000,
                encoder: "hevc_nvenc", decoder: None, frames: 200, encode_p95: 8.0,
                total_p95: None, total_p99: None, present_p95: None, jitter_p95: 2.0, dropped: 0, lost: 0, sent: 200,
            }),
            sample_line(SampleLineOpts {
                event: "session_end", role: "host", mode: "persistent", sid: 2, elapsed_ms: 1000, window_ms: 1000,
                encoder: "h264_nvenc", decoder: None, frames: 50, encode_p95: 6.0,
                total_p95: None, total_p99: None, present_p95: None, jitter_p95: 1.5, dropped: 0, lost: 0, sent: 50,
            }),
            sample_line(SampleLineOpts {
                event: "interval", role: "host", mode: "persistent", sid: 1, elapsed_ms: 10000, window_ms: 5000,
                encoder: "hevc_nvenc", decoder: None, frames: 210, encode_p95: 8.5,
                total_p95: None, total_p99: None, present_p95: None, jitter_p95: 2.1, dropped: 0, lost: 0, sent: 210,
            }),
        ];
        let recs: Vec<_> = lines
            .iter()
            .map(|l| TelemetryRecord::from_json_line(l).expect("parse"))
            .collect();
        let sessions = group_sessions(recs);
        assert_eq!(sessions.len(), 2);
        let opts = default_opts();
        let selected = select_session(&sessions, &opts).expect("select latest active");
        assert_eq!(selected.records[0].session_id, 1);
    }

    #[test]
    fn idle_only_selection_lacks_samples_without_proving_a_backend_or_jitter_failure() {
        let mut idle = viewer_window(10000);
        idle.frames = 0;
        idle.stats_samples = Some(0);
        idle.active_jitter_samples = Some(0);
        let groups = group_sessions(vec![viewer_window(5000), idle]);
        let eval = evaluate_session_group(&groups[0], Some(1)).unwrap();
        let rows = evaluate_gates(&eval, &default_opts());
        assert!(rows.iter().any(|r| r.metric == "Active Frames" && !r.passed));
        assert!(!rows.iter().any(|r| {
            !r.passed && (r.metric.contains("HW Accel") || r.metric.contains("Jitter"))
        }));
    }

    #[test]
    fn modern_windows_do_not_hide_legacy_jitter_or_gate_idle_gaps() {
        let mut legacy = viewer_window(5000);
        legacy.jitter.p95 = Some(25.0);
        let mut modern = viewer_window(10000);
        modern.jitter.p95 = Some(850.0);
        modern.active_jitter_samples = Some(0);

        for frames in [0, 300] {
            modern.frames = frames;
            let groups = group_sessions(vec![legacy.clone(), modern.clone()]);
            let eval = evaluate_session_group(&groups[0], None).unwrap();
            let rows = evaluate_gates(&eval, &default_opts());
            let failed: Vec<_> = rows.iter().filter(|r| !r.passed).collect();
            assert_eq!(failed.len(), 1);
            assert_eq!(failed[0].metric, "Inter-Frame Jitter P95");
            assert_eq!(eval.jitter.legacy_p95.unwrap().worst, 25.0);
        }
        legacy.jitter.p95 = Some(2.0);
        let groups = group_sessions(vec![legacy, modern]);
        let eval = evaluate_session_group(&groups[0], None).unwrap();
        assert!(evaluate_gates(&eval, &default_opts()).iter().all(|r| r.passed));
    }

    #[test]
    fn active_jitter_preferred_over_polluted_raw_jitter_on_static_pause_sessions() -> Result<()> {
        use crate::observability::{BackpressureSummary, TelemetrySummary, TransportSummary};
        use localdesk_core::StageSummary;

        let summary = TelemetrySummary {
            schema_version: 1,
            ts_utc: "2026-12-15T10:00:00.000Z".into(),
            event: "interval",
            session_id: 1,
            version: "1.8.0",
            role: "viewer",
            mode: "sdl",
            peer: "10.100.50.102:9443".into(),
            width: 2560,
            height: 1440,
            chroma: "4:4:4",
            encoder: "hevc_nvenc".into(),
            decoder: Some("hevc-cuda".into()),
            elapsed_ms: 5000,
            window_ms: 5000,
            encode_ms: StageSummary { p50_ms: 5.0, p95_ms: 6.0, p99_ms: 7.0 },
            net_ms: Some(StageSummary { p50_ms: 6.0, p95_ms: 10.0, p99_ms: 12.0 }),
            decode_ms: Some(StageSummary { p50_ms: 3.0, p95_ms: 4.0, p99_ms: 5.0 }),
            decode_queue_ms: Some(StageSummary { p50_ms: 0.1, p95_ms: 0.3, p99_ms: 0.5 }),
            decode_exec_ms: Some(StageSummary { p50_ms: 2.9, p95_ms: 3.7, p99_ms: 4.5 }),
            present_ms: Some(StageSummary { p50_ms: 0.9, p95_ms: 1.2, p99_ms: 1.5 }),
            total_ms: Some(StageSummary { p50_ms: 15.0, p95_ms: 21.0, p99_ms: 25.0 }),
            clock_offset_us: 0,
            ping_min_rtt_ms: Some(4.0),
            frames: 90,
            stats_samples: 90,
            stats_truncated: false,
            fps: 18.0,
            inter_frame_jitter_ms: StageSummary { p50_ms: 12.0, p95_ms: 850.0, p99_ms: 1200.0 },
            active_jitter_ms: Some(StageSummary { p50_ms: 1.1, p95_ms: 3.2, p99_ms: 4.8 }),
            active_jitter_samples: 80,
            transit_jitter_ms: None,
            backpressure: BackpressureSummary::default(),
            transport: TransportSummary::default(),
            log_dropped_events: 0,
        };
        let line = summary.to_json_line()?;
        let rec = TelemetryRecord::from_json_line(&line).expect("parse P0 telemetry");
        let sessions = group_sessions(vec![rec]);
        let mut opts = default_opts();
        opts.role = Some("viewer".to_string());
        let eval = evaluate_session_group(&sessions[0], None).expect("evaluate");
        let rows = evaluate_gates(&eval, &opts);
        assert!(rows.iter().all(|r| r.passed), "expected pass: {rows:?}");
        assert!(rows.iter().any(|r| r.metric == "Active Jitter P95" && r.status == "PASS"));
        assert!(rows.iter().any(|r| r.metric == "Decode Queue P95" && r.status == "INFO"));
        assert!(rows.iter().any(|r| r.metric == "Decode Exec P95" && r.status == "INFO"));
        assert!(eval.notes.iter().any(|n| n.contains("viewer->host control packets")));
        Ok(())
    }

    #[test]
    fn counterexample_deep_nested_json_rejected_without_stack_overflow() {
        let mut deep = "[".repeat(10_000);
        deep.push_str(&"]".repeat(10_000));
        assert!(TelemetryRecord::from_json_line(&deep).is_err());
        let err = serde_json::from_str::<serde_json::Value>(&deep)
            .expect_err("deeply nested JSON must be rejected");
        assert!(err.to_string().contains("recursion limit"));
    }
}

#[cfg(test)]
#[test]
fn pbt_stage_bounds() {
    crate::pbt::check(|c| {
        let mut values: Vec<_> = c.0.iter().map(|&v| v as f64).collect();
        let agg = aggregate_stage(&values);
        values.sort_by(f64::total_cmp);
        assert_eq!(agg.as_ref().map(|a| a.worst), values.last().copied());
        if let Some(agg) = agg {
            assert_eq!(agg.median, values[(values.len() - 1) / 2]);
        }
        assert!(TelemetryRecord::from_json_line(&c.text()).is_err());
    });
}
