use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{anyhow, bail, Context, Result};
use localdesk_transport::default_config_dir;

use crate::observability::{is_hardware_decoder, is_hardware_encoder};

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

#[derive(Debug, Clone, PartialEq)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    fn get(&self, key: &str) -> Option<&JsonValue> {
        match self {
            JsonValue::Object(entries) => {
                entries.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v)
            }
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            JsonValue::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            JsonValue::Number(n) if n.is_finite() => Some(*n),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        self.as_f64()
            .filter(|n| *n >= 0.0 && *n <= (u64::MAX as f64))
            .map(|n| n.round() as u64)
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            JsonValue::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn parse(input: &'a str) -> Result<JsonValue> {
        let mut parser = Self {
            bytes: input.as_bytes(),
            pos: 0,
        };
        let value = parser.parse_value()?;
        parser.skip_ws();
        if parser.pos != parser.bytes.len() {
            bail!("trailing characters in JSON at byte {}", parser.pos);
        }
        Ok(value)
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn expect_byte(&mut self, expected: u8) -> Result<()> {
        match self.bytes.get(self.pos) {
            Some(&b) if b == expected => {
                self.pos += 1;
                Ok(())
            }
            Some(&b) => bail!(
                "expected '{}' at byte {}, found '{}'",
                expected as char,
                self.pos,
                b as char
            ),
            None => bail!("unexpected EOF expecting '{}'", expected as char),
        }
    }

    fn parse_value(&mut self) -> Result<JsonValue> {
        self.skip_ws();
        match self.peek() {
            Some(b'n') => self.parse_literal(b"null", JsonValue::Null),
            Some(b't') => self.parse_literal(b"true", JsonValue::Bool(true)),
            Some(b'f') => self.parse_literal(b"false", JsonValue::Bool(false)),
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_object(),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(b) => bail!("unexpected byte '{}' at {}", b as char, self.pos),
            None => bail!("unexpected EOF in JSON"),
        }
    }

    fn parse_literal(&mut self, lit: &[u8], val: JsonValue) -> Result<JsonValue> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            bail!("invalid JSON literal at byte {}", self.pos);
        }
    }

    fn parse_string(&mut self) -> Result<String> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| anyhow!("unterminated escape"))?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code)
                            && self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u")
                        {
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                bail!("invalid UTF-16 low surrogate \\u{low:04x}");
                            }
                            let combined = 0x10000
                                + (((u32::from(code) - 0xD800) << 10) | (u32::from(low) - 0xDC00));
                            let ch = char::from_u32(combined)
                                .ok_or_else(|| anyhow!("invalid Unicode scalar {combined:#x}"))?;
                            out.push(ch);
                        } else {
                            let ch = char::from_u32(u32::from(code))
                                .ok_or_else(|| anyhow!("invalid Unicode BMP \\u{code:04x}"))?;
                            out.push(ch);
                        }
                    }
                    other => bail!("invalid JSON escape '\\{}'", other as char),
                }
            } else if b < 0x20 {
                bail!("unescaped control byte {b:#x} in JSON string");
            } else {
                let s = std::str::from_utf8(&self.bytes[self.pos..])
                    .context("invalid UTF-8 in JSON string")?;
                let ch = s.chars().next().ok_or_else(|| anyhow!("unexpected EOF"))?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        bail!("unterminated JSON string");
    }

    fn parse_hex4(&mut self) -> Result<u16> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| anyhow!("truncated \\uXXXX escape"))?;
        let s = std::str::from_utf8(slice).context("non-UTF8 hex escape")?;
        let val = u16::from_str_radix(s, 16).with_context(|| format!("invalid hex '{s}'"))?;
        self.pos += 4;
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<JsonValue> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => bail!("invalid JSON number at byte {start}"),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                bail!("invalid JSON fraction at byte {}", self.pos);
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                bail!("invalid JSON exponent at byte {}", self.pos);
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])?;
        let num: f64 = s.parse().with_context(|| format!("parse JSON number '{s}'"))?;
        Ok(JsonValue::Number(num))
    }

    fn parse_array(&mut self) -> Result<JsonValue> {
        self.expect_byte(b'[')?;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => bail!("expected ',' or ']' in array at byte {}", self.pos),
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue> {
        self.expect_byte(b'{')?;
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(entries));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            self.expect_byte(b':')?;
            let val = self.parse_value()?;
            entries.push((key, val));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(entries));
                }
                _ => bail!("expected ',' or '}}' in object at byte {}", self.pos),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct StageSummaryRecord {
    p95: f64,
    p99: f64,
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
    encode: StageSummaryRecord,
    present: Option<StageSummaryRecord>,
    total: Option<StageSummaryRecord>,
    frames: u64,
    stats_samples: Option<u64>,
    stats_truncated: Option<bool>,
    jitter: StageSummaryRecord,
    frames_dropped: u64,
    codec_errors: u64,
    quic_lost_packets: u64,
    quic_sent_packets: u64,
    quic_loss_rate_pct: f64,
    log_dropped_events: u64,
}

fn parse_stage_summary(val: Option<&JsonValue>) -> Option<StageSummaryRecord> {
    let obj = val?;
    if matches!(obj, JsonValue::Null) {
        return None;
    }
    Some(StageSummaryRecord {
        p95: obj.get("p95").and_then(JsonValue::as_f64).unwrap_or(0.0),
        p99: obj.get("p99").and_then(JsonValue::as_f64).unwrap_or(0.0),
    })
}

impl TelemetryRecord {
    fn from_json_line(line: &str) -> Result<Self> {
        let root = JsonParser::parse(line)?;
        let latency = root
            .get("latency_ms")
            .ok_or_else(|| anyhow!("missing latency_ms"))?;
        let backpressure = root
            .get("backpressure")
            .ok_or_else(|| anyhow!("missing backpressure"))?;
        let transport = root
            .get("transport")
            .ok_or_else(|| anyhow!("missing transport"))?;

        let event = root
            .get("event")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| anyhow!("missing event"))?
            .to_string();
        let role = root
            .get("role")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| anyhow!("missing role"))?
            .to_string();

        Ok(Self {
            ts_utc: root
                .get("ts_utc")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_string(),
            event,
            session_id: root.get("session_id").and_then(JsonValue::as_u64).unwrap_or(0),
            version: root
                .get("version")
                .and_then(JsonValue::as_str)
                .unwrap_or("unknown")
                .to_string(),
            role,
            mode: root
                .get("mode")
                .and_then(JsonValue::as_str)
                .unwrap_or("unknown")
                .to_string(),
            peer: root
                .get("peer")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_string(),
            width: root.get("width").and_then(JsonValue::as_u64).unwrap_or(0),
            height: root.get("height").and_then(JsonValue::as_u64).unwrap_or(0),
            chroma: root
                .get("chroma")
                .and_then(JsonValue::as_str)
                .unwrap_or("unknown")
                .to_string(),
            encoder: root
                .get("encoder")
                .and_then(JsonValue::as_str)
                .unwrap_or("unknown")
                .to_string(),
            decoder: root
                .get("decoder")
                .and_then(|v| match v {
                    JsonValue::Null => None,
                    _ => v.as_str().map(ToOwned::to_owned),
                }),
            elapsed_ms: root.get("elapsed_ms").and_then(JsonValue::as_u64).unwrap_or(0),
            window_ms: root.get("window_ms").and_then(JsonValue::as_u64).unwrap_or(0),
            encode: parse_stage_summary(latency.get("encode")).unwrap_or_default(),
            present: parse_stage_summary(latency.get("present")),
            total: parse_stage_summary(latency.get("total")),
            frames: root.get("frames").and_then(JsonValue::as_u64).unwrap_or(0),
            stats_samples: root.get("stats_samples").and_then(JsonValue::as_u64),
            stats_truncated: root.get("stats_truncated").and_then(JsonValue::as_bool),
            jitter: parse_stage_summary(root.get("inter_frame_jitter_ms")).unwrap_or_default(),
            frames_dropped: backpressure
                .get("frames_dropped")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            codec_errors: backpressure
                .get("codec_errors")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            quic_lost_packets: transport
                .get("quic_lost_packets")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            quic_sent_packets: transport
                .get("quic_sent_packets")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            quic_loss_rate_pct: transport
                .get("quic_loss_rate_pct")
                .and_then(JsonValue::as_f64)
                .unwrap_or(0.0),
            log_dropped_events: root
                .get("log_dropped_events")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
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
    total_p95: Option<StageAggregate>,
    total_p99: Option<StageAggregate>,
    present_p95: Option<StageAggregate>,
    jitter_p95: Option<StageAggregate>,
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

    let notes = vec![format!(
        "NOTE: aggregated from {}/{} active 5s interval windows (latency/jitter show worst active window; session elapsed={}ms)",
        active.len(),
        selected.len(),
        last.elapsed_ms
    )];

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
        total_p95,
        total_p99,
        present_p95,
        jitter_p95,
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
    }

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

    #[allow(clippy::too_many_arguments)]
    fn sample_line(
        event: &str,
        role: &str,
        mode: &str,
        sid: u64,
        elapsed_ms: u64,
        window_ms: u64,
        encoder: &str,
        decoder: Option<&str>,
        frames: u64,
        encode_p95: f64,
        total_p95: Option<f64>,
        total_p99: Option<f64>,
        present_p95: Option<f64>,
        jitter_p95: f64,
        dropped: u64,
        lost: u64,
        sent: u64,
    ) -> String {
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
    fn json_parser_handles_escapes_unicode_and_numbers() {
        let v = JsonParser::parse(
            r#"{"peer":"a\"b\\c\n\u4e2d","n":-12.5,"ok":true,"nil":null,"arr":[1,2]}"#,
        )
        .expect("parse json");
        assert_eq!(v.get("peer").and_then(JsonValue::as_str), Some("a\"b\\c\n中"));
        assert_eq!(v.get("n").and_then(JsonValue::as_f64), Some(-12.5));
        assert_eq!(v.get("ok").and_then(JsonValue::as_bool), Some(true));
        assert!(matches!(v.get("nil"), Some(JsonValue::Null)));
    }

    #[test]
    fn groups_interleaved_host_and_viewer_sessions_and_passes_clean_viewer() {
        let lines = vec![
            sample_line("interval", "host", "loopback", 1, 5000, 5000, "hevc_nvenc", None, 300, 7.5, None, None, None, 2.0, 0, 0, 500),
            sample_line("interval", "viewer", "sdl", 1, 5000, 5000, "hevc_nvenc", Some("hevc-cuda"), 300, 7.5, Some(18.0), Some(22.0), Some(1.5), 2.5, 0, 1, 500),
            sample_line("session_end", "host", "loopback", 1, 5200, 5200, "hevc_nvenc", None, 310, 7.6, None, None, None, 2.1, 0, 0, 520),
            sample_line("session_end", "viewer", "sdl", 1, 5200, 5200, "hevc_nvenc", Some("hevc-cuda"), 310, 7.6, Some(17.9), Some(21.5), Some(1.4), 2.4, 0, 1, 520),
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
        let line = sample_line(
            "session_end",
            "viewer",
            "sdl",
            1,
            10000,
            10000,
            "h264_nvenc",
            Some("h264-sw"),
            600,
            9.0,
            Some(32.0),
            Some(55.0),
            Some(10.5),
            18.0,
            3,
            10,
            1000,
        );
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
            sample_line("interval", "host", "persistent", 1, 5000, 5000, "hevc_nvenc", None, 0, 0.0, None, None, None, 0.0, 0, 0, 5),
            sample_line("interval", "host", "persistent", 1, 10000, 5000, "hevc_nvenc", None, 200, 8.1, None, None, None, 11.2, 0, 1, 300),
            sample_line("interval", "host", "persistent", 1, 15000, 5000, "hevc_nvenc", None, 180, 9.4, None, None, None, 9.5, 0, 0, 200),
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
            sample_line("interval", "host", "persistent", 1, 5000, 5000, "hevc_nvenc", None, 200, 8.0, None, None, None, 2.0, 0, 0, 200),
            sample_line("session_end", "host", "persistent", 2, 1000, 1000, "h264_nvenc", None, 50, 6.0, None, None, None, 1.5, 0, 0, 50),
            sample_line("interval", "host", "persistent", 1, 10000, 5000, "hevc_nvenc", None, 210, 8.5, None, None, None, 2.1, 0, 0, 210),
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
}
