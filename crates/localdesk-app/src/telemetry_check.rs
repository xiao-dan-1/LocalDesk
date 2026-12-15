use std::collections::HashMap;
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

#[derive(Debug, Clone)]
struct TelemetryRecord {
    ts_utc: String,
    event: String,
    session_id: u64,
    version: String,
    role: String,
    mode: String,
    peer: String,
    width: u64,
    height: u64,
    chroma: String,
    encoder: String,
    decoder: Option<String>,
    elapsed_ms: u64,
    window_ms: u64,
    encode: StageSummaryJson,
    decode_queue: Option<StageSummaryJson>,
    decode_exec: Option<StageSummaryJson>,
    present: Option<StageSummaryJson>,
    total: Option<StageSummaryJson>,
    frames: u64,
    stats_samples: Option<u64>,
    stats_truncated: Option<bool>,
    jitter: StageSummaryJson,
    active_jitter: Option<StageSummaryJson>,
    active_jitter_samples: Option<u64>,
    frames_dropped: u64,
    codec_errors: u64,
    quic_lost_packets: u64,
    quic_sent_packets: u64,
    quic_loss_rate_pct: f64,
    log_dropped_events: u64,
}

impl TelemetryRecord {
    fn from_json_line(line: &str) -> Result<Self> {
        let raw: TelemetryJsonRecord =
            serde_json::from_str(line).context("parse telemetry JSON line")?;
        Ok(Self {
            ts_utc: raw.ts_utc,
            event: raw.event,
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
            encode: raw.latency_ms.encode,
            decode_queue: raw.latency_ms.decode_queue,
            decode_exec: raw.latency_ms.decode_exec,
            present: raw.latency_ms.present,
            total: raw.latency_ms.total,
            frames: raw.frames,
            stats_samples: raw.stats_samples,
            stats_truncated: raw.stats_truncated,
            jitter: raw.inter_frame_jitter_ms,
            active_jitter: raw.active_jitter_ms,
            active_jitter_samples: raw.active_jitter_samples,
            frames_dropped: raw.backpressure.frames_dropped,
            codec_errors: raw.backpressure.codec_errors,
            quic_lost_packets: raw.transport.quic_lost_packets,
            quic_sent_packets: raw.transport.quic_sent_packets,
            quic_loss_rate_pct: raw.transport.quic_loss_rate_pct,
            log_dropped_events: raw.log_dropped_events,
        })
    }
}

#[derive(Debug, Clone)]
struct SessionGroup {
    records: Vec<TelemetryRecord>,
    last_elapsed_ms: u64,
    last_seq: usize,
}

fn group_sessions(records: Vec<TelemetryRecord>) -> Vec<SessionGroup> {
    let mut sessions: Vec<SessionGroup> = Vec::new();
    let mut active_by_key: HashMap<(String, u64, String, String), usize> = HashMap::new();

    for (seq, rec) in records.into_iter().enumerate() {
        let key = (
            rec.role.clone(),
            rec.session_id,
            rec.peer.clone(),
            rec.mode.clone(),
        );
        let is_end = rec.event == "session_end";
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
struct EvaluatedSession {
    source_label: String,
    role: String,
    mode: String,
    session_id: u64,
    version: String,
    peer: String,
    width: u64,
    height: u64,
    chroma: String,
    encoder: String,
    decoder: Option<String>,
    frames: u64,
    duration_ms: u64,
    encode_p95: Option<StageAggregate>,
    decode_queue_p95: Option<StageAggregate>,
    decode_exec_p95: Option<StageAggregate>,
    total_p95: Option<StageAggregate>,
    total_p99: Option<StageAggregate>,
    present_p95: Option<StageAggregate>,
    jitter_p95: Option<StageAggregate>,
    active_jitter_p95: Option<StageAggregate>,
    has_active_jitter_telemetry: bool,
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
        .filter(|r| r.event == "interval")
        .collect();
    let session_end = group.records.iter().rfind(|r| r.event == "session_end");

    if let Some(end) = session_end.filter(|_| last_intervals.is_none() || intervals.is_empty()) {
        let mut notes = Vec::new();
        if last_intervals.is_some() && intervals.is_empty() {
            notes.push("NOTE: session has no 5s interval windows; fell back to session_end".to_string());
        }
        let active_intervals: Vec<&TelemetryRecord> =
            intervals.iter().copied().filter(|r| r.frames > 0).collect();
        let interval_worst_total = aggregate_stage(
            &active_intervals
                .iter()
                .filter_map(|r| r.total.map(|t| t.p95))
                .collect::<Vec<_>>(),
        )
        .map(|a| a.worst);
        let interval_worst_encode = aggregate_stage(
            &active_intervals
                .iter()
                .map(|r| r.encode.p95)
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

        let active_data = end.frames > 0;
        let has_active_jitter_telemetry =
            end.active_jitter_samples.is_some() || end.active_jitter.is_some();
        if end.role == "viewer" {
            notes.push("NOTE: viewer QUIC loss reflects viewer->host control packets; check host telemetry for host->viewer video packet loss".to_string());
        }
        return Ok(EvaluatedSession {
            source_label: format!("session_end ({})", end.ts_utc),
            role: end.role.clone(),
            mode: end.mode.clone(),
            session_id: end.session_id,
            version: end.version.clone(),
            peer: end.peer.clone(),
            width: end.width,
            height: end.height,
            chroma: end.chroma.clone(),
            encoder: end.encoder.clone(),
            decoder: end.decoder.clone(),
            frames: end.frames,
            duration_ms: end.elapsed_ms,
            encode_p95: active_data.then_some(StageAggregate {
                worst: end.encode.p95,
                median: end.encode.p95,
            }),
            decode_queue_p95: active_data
                .then_some(end.decode_queue.map(|d| StageAggregate {
                    worst: d.p95,
                    median: d.p95,
                }))
                .flatten(),
            decode_exec_p95: active_data
                .then_some(end.decode_exec.map(|d| StageAggregate {
                    worst: d.p95,
                    median: d.p95,
                }))
                .flatten(),
            total_p95: active_data
                .then_some(end.total.map(|t| StageAggregate {
                    worst: t.p95,
                    median: t.p95,
                }))
                .flatten(),
            total_p99: active_data
                .then_some(end.total.map(|t| StageAggregate {
                    worst: t.p99,
                    median: t.p99,
                }))
                .flatten(),
            present_p95: active_data
                .then_some(end.present.map(|p| StageAggregate {
                    worst: p.p95,
                    median: p.p95,
                }))
                .flatten(),
            jitter_p95: (end.frames > 1).then_some(StageAggregate {
                worst: end.jitter.p95,
                median: end.jitter.p95,
            }),
            active_jitter_p95: active_data
                .then_some(end.active_jitter.map(|j| StageAggregate {
                    worst: j.p95,
                    median: j.p95,
                }))
                .flatten(),
            has_active_jitter_telemetry,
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

    let last = *selected.last().expect("non-empty selected intervals");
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

    let encode_p95 = aggregate_stage(&active.iter().map(|r| r.encode.p95).collect::<Vec<_>>());
    let decode_queue_p95 = aggregate_stage(
        &active
            .iter()
            .filter_map(|r| r.decode_queue.map(|d| d.p95))
            .collect::<Vec<_>>(),
    );
    let decode_exec_p95 = aggregate_stage(
        &active
            .iter()
            .filter_map(|r| r.decode_exec.map(|d| d.p95))
            .collect::<Vec<_>>(),
    );
    let total_p95 = aggregate_stage(
        &active
            .iter()
            .filter_map(|r| r.total.map(|t| t.p95))
            .collect::<Vec<_>>(),
    );
    let total_p99 = aggregate_stage(
        &active
            .iter()
            .filter_map(|r| r.total.map(|t| t.p99))
            .collect::<Vec<_>>(),
    );
    let present_p95 = aggregate_stage(
        &active
            .iter()
            .filter_map(|r| r.present.map(|p| p.p95))
            .collect::<Vec<_>>(),
    );
    let jitter_p95 = aggregate_stage(
        &active
            .iter()
            .filter(|r| r.frames > 1)
            .map(|r| r.jitter.p95)
            .collect::<Vec<_>>(),
    );
    let has_active_jitter_telemetry = selected
        .iter()
        .any(|r| r.active_jitter_samples.is_some() || r.active_jitter.is_some());
    let active_jitter_p95 = aggregate_stage(
        &active
            .iter()
            .filter_map(|r| r.active_jitter.map(|j| j.p95))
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
        encoder: last.encoder.clone(),
        decoder: last.decoder.clone(),
        frames: total_frames,
        duration_ms,
        encode_p95,
        decode_queue_p95,
        decode_exec_p95,
        total_p95,
        total_p99,
        present_p95,
        jitter_p95,
        active_jitter_p95,
        has_active_jitter_telemetry,
        frames_dropped,
        codec_errors,
        quic_lost_packets,
        quic_sent_packets,
        quic_loss_rate_pct,
        log_dropped_events: last.log_dropped_events,
        notes,
    })
}

fn format_stage_measured(agg: Option<&StageAggregate>, is_interval: bool) -> String {
    match agg {
        Some(a) if is_interval => format!("max={:.2} ms (med {:.2} ms)", a.worst, a.median),
        Some(a) => format!("{:.2} ms", a.worst),
        None => "N/A".to_string(),
    }
}

fn evaluate_gates(eval: &EvaluatedSession, opts: &CheckTelemetryOptions) -> Vec<GateRow> {
    let mut rows = Vec::new();
    let is_viewer = eval.role == "viewer";
    let is_interval = eval.source_label.starts_with("interval(");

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

    if !opts.allow_sw {
        let enc_hw = is_hardware_encoder(&eval.encoder);
        rows.push(GateRow {
            metric: "Encoder HW Accel",
            measured: eval.encoder.clone(),
            threshold: "HW encoder".to_string(),
            status: if enc_hw { "PASS" } else { "FAIL" },
            passed: enc_hw,
        });

        if is_viewer {
            let dec_str = eval.decoder.as_deref().unwrap_or("null");
            let dec_hw = eval.decoder.as_deref().is_some_and(is_hardware_decoder);
            rows.push(GateRow {
                metric: "Decoder HW Accel",
                measured: dec_str.to_string(),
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
        measured: format_stage_measured(eval.encode_p95.as_ref(), is_interval),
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
            measured: format_stage_measured(eval.total_p95.as_ref(), is_interval),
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
            measured: format_stage_measured(eval.total_p99.as_ref(), is_interval),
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
                measured: format_stage_measured(eval.present_p95.as_ref(), is_interval),
                threshold: format!("<= {:.2} ms", opts.max_present_p95_ms),
                status: if pres_ok { "PASS" } else { "FAIL" },
                passed: pres_ok,
            });
        } else {
            rows.push(GateRow {
                metric: "Present Latency P95",
                measured: format!(
                    "{} (mode={})",
                    format_stage_measured(eval.present_p95.as_ref(), is_interval),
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
                measured: format_stage_measured(Some(dq), is_interval),
                threshold: "diagnostic".to_string(),
                status: "INFO",
                passed: true,
            });
        }
        if let Some(ref dx) = eval.decode_exec_p95 {
            rows.push(GateRow {
                metric: "Decode Exec P95",
                measured: format_stage_measured(Some(dx), is_interval),
                threshold: "diagnostic".to_string(),
                status: "INFO",
                passed: true,
            });
        }
    }

    if eval.has_active_jitter_telemetry {
        if let Some(ref aj) = eval.active_jitter_p95 {
            let jitter_ok = aj.worst <= opts.max_jitter_p95_ms;
            rows.push(GateRow {
                metric: "Active Jitter P95",
                measured: format_stage_measured(Some(aj), is_interval),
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
        if eval.jitter_p95.is_some() {
            rows.push(GateRow {
                metric: "Raw Frame Jitter P95",
                measured: format_stage_measured(eval.jitter_p95.as_ref(), is_interval),
                threshold: "raw (incl idle)".to_string(),
                status: "INFO",
                passed: true,
            });
        }
    } else {
        let jitter_ok = eval
            .jitter_p95
            .as_ref()
            .is_some_and(|a| a.worst <= opts.max_jitter_p95_ms);
        rows.push(GateRow {
            metric: "Inter-Frame Jitter P95",
            measured: format_stage_measured(eval.jitter_p95.as_ref(), is_interval),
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

fn discover_telemetry_file(log_dir: Option<&Path>) -> Result<PathBuf> {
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

fn load_telemetry_records(path: &Path) -> Result<(Vec<TelemetryRecord>, usize)> {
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
        eval.encoder,
        eval.decoder.as_deref().unwrap_or("n/a"),
        eval.source_label
    );
    if malformed > 0 {
        println!("NOTE: skipped {malformed} malformed line(s)");
    }
    for note in &eval.notes {
        println!("{note}");
    }
    println!(
        "{:<24} | {:<32} | {:<14} | {}",
        "Metric", "Measured", "Threshold", "Status"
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
    fn serde_json_handles_escapes_unicode_and_schema_roundtrip() {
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
            backpressure: BackpressureSummary::default(),
            transport: TransportSummary::default(),
            log_dropped_events: 0,
        };
        let line = summary.to_json_line();
        let rec = TelemetryRecord::from_json_line(&line).expect("parse written telemetry JSON");
        assert_eq!(rec.peer, "a\"b\\c\n中");
        assert_eq!(rec.session_id, 9);
        assert_eq!(rec.stats_samples, Some(300));
        assert_eq!(rec.stats_truncated, Some(false));
        assert!((rec.encode.p95 - 8.25).abs() < 1e-6);
    }

    #[test]
    fn groups_interleaved_host_and_viewer_sessions_and_passes_clean_viewer() {
        let lines = vec![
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
        let lines = vec![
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
        assert!((eval.jitter_p95.as_ref().unwrap().worst - 11.2).abs() < 1e-6);
        assert!((eval.quic_loss_rate_pct - 0.1980198).abs() < 1e-3);
        let rows = evaluate_gates(&eval, &opts);
        assert!(rows.iter().all(|r| r.passed), "expected pass: {rows:?}");
    }

    #[test]
    fn selects_most_recently_active_session_even_when_short_session_started_later() {
        let lines = vec![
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
    fn active_jitter_preferred_over_polluted_raw_jitter_on_static_pause_sessions() {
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
            backpressure: BackpressureSummary::default(),
            transport: TransportSummary::default(),
            log_dropped_events: 0,
        };
        let line = summary.to_json_line();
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
