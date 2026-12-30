use std::collections::VecDeque;
use std::time::{Duration, Instant};

use localdesk_core::{LatencyReport, LatencyStats};
use localdesk_media::CodecBackend;
use localdesk_proto::FrameTimestamps;
use localdesk_transport::QuicStatsSnapshot;

use crate::osd_font::{glyph_alpha_at, CHAR_ADV_X, GLYPH_H, GLYPH_W};

pub const OSD_REFRESH_INTERVAL: Duration = Duration::from_millis(500);
pub const OSD_WINDOW_DURATION: Duration = Duration::from_secs(2);
const OSD_LATENCY_CAP: usize = 240;
const OSD_MIN_STEADY_SAMPLES: usize = 5;
const OSD_FIXED_COLS: usize = 48;

pub fn choose_osd_scale(drawable_w: u32, drawable_h: u32, logical_w: u32, logical_h: u32) -> u32 {
    let scale_x = drawable_w as f32 / logical_w.max(1) as f32;
    let scale_y = drawable_h as f32 / logical_h.max(1) as f32;
    let dpi_ratio = scale_x.max(scale_y);
    if dpi_ratio >= 1.75 || (drawable_w >= 3200 && drawable_h >= 1800) {
        2
    } else {
        1
    }
}

pub use crate::viewport::compute_osd_rect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RatePoint {
    at: Instant,
    video_bytes: u64,
    udp_rx_bytes: u64,
    udp_tx_bytes: u64,
    presented_frames: u64,
    frames_dropped: u64,
    pli_requests: u64,
    codec_errors: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct OsdRates {
    pub display_fps: Option<f64>,
    pub video_bitrate_kbps: Option<f64>,
    pub udp_rx_kbps: Option<f64>,
    pub udp_tx_kbps: Option<f64>,
    pub recent_frames_dropped: u64,
    pub recent_pli_requests: u64,
    pub recent_codec_errors: u64,
}

/// Time-bounded (~2 s) sliding-window sampler for OSD rates and latency percentiles.
pub struct OsdCounterSample {
    pub now: Instant,
    pub session_id: u64,
    pub video_bytes: u64,
    pub udp_rx_bytes: u64,
    pub udp_tx_bytes: u64,
    pub presented_frames: u64,
    pub frames_dropped: u64,
    pub pli_requests: u64,
    pub codec_errors: u64,
}

pub struct OsdSampler {
    session_id: Option<u64>,
    rate_ring: VecDeque<RatePoint>,
    latency_stats: LatencyStats,
    sample_times: VecDeque<Instant>,
}

impl Default for OsdSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl OsdSampler {
    pub fn new() -> Self {
        Self {
            session_id: None,
            rate_ring: VecDeque::with_capacity(16),
            latency_stats: LatencyStats::new(OSD_LATENCY_CAP),
            sample_times: VecDeque::with_capacity(OSD_LATENCY_CAP),
        }
    }

    pub fn reset(&mut self) {
        self.session_id = None;
        self.rate_ring.clear();
        self.latency_stats.clear();
        self.sample_times.clear();
    }

    fn prune_latency(&mut self, now: Instant) {
        while let Some(&front) = self.sample_times.front() {
            if now.saturating_duration_since(front) > OSD_WINDOW_DURATION {
                self.sample_times.pop_front();
                let _ = self.latency_stats.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn record_presented(
        &mut self,
        now: Instant,
        ts: FrameTimestamps,
        clock_offset_us: i64,
        decode_start_us: u64,
    ) {
        self.prune_latency(now);
        while self.sample_times.len() >= OSD_LATENCY_CAP {
            self.sample_times.pop_front();
            let _ = self.latency_stats.pop_front();
        }
        self.sample_times.push_back(now);
        self.latency_stats
            .push_timestamps_with_decode_start(ts, clock_offset_us, decode_start_us);
    }

    pub fn latency_report(&mut self, now: Instant) -> Option<LatencyReport> {
        self.prune_latency(now);
        self.latency_stats.report()
    }

    pub fn sample_rates(&mut self, sample: OsdCounterSample) -> OsdRates {
        let OsdCounterSample {
            now,
            session_id,
            video_bytes,
            udp_rx_bytes,
            udp_tx_bytes,
            presented_frames,
            frames_dropped,
            pli_requests,
            codec_errors,
        } = sample;
        let counter_regressed = self.rate_ring.back().is_some_and(|prev| {
            video_bytes < prev.video_bytes
                || udp_rx_bytes < prev.udp_rx_bytes
                || udp_tx_bytes < prev.udp_tx_bytes
                || presented_frames < prev.presented_frames
                || frames_dropped < prev.frames_dropped
                || pli_requests < prev.pli_requests
                || codec_errors < prev.codec_errors
        });
        if self.session_id != Some(session_id) || counter_regressed {
            self.rate_ring.clear();
            self.latency_stats.clear();
            self.sample_times.clear();
            self.session_id = Some(session_id);
        }

        let should_push = self
            .rate_ring
            .back()
            .is_none_or(|prev| now.saturating_duration_since(prev.at) >= Duration::from_millis(100));
        if should_push {
            self.rate_ring.push_back(RatePoint {
                at: now,
                video_bytes,
                udp_rx_bytes,
                udp_tx_bytes,
                presented_frames,
                frames_dropped,
                pli_requests,
                codec_errors,
            });
        }

        while self.rate_ring.len() > 2 {
            let second_age = now.saturating_duration_since(self.rate_ring[1].at);
            if second_age >= OSD_WINDOW_DURATION {
                self.rate_ring.pop_front();
            } else {
                break;
            }
        }

        let Some(oldest) = self.rate_ring.front() else {
            return OsdRates::default();
        };
        let Some(newest) = self.rate_ring.back() else {
            return OsdRates::default();
        };
        let span_ms = newest.at.saturating_duration_since(oldest.at).as_secs_f64() * 1000.0;
        if span_ms < 100.0 {
            return OsdRates::default();
        }

        let d_video = newest.video_bytes.saturating_sub(oldest.video_bytes);
        let d_rx = newest.udp_rx_bytes.saturating_sub(oldest.udp_rx_bytes);
        let d_tx = newest.udp_tx_bytes.saturating_sub(oldest.udp_tx_bytes);
        let d_frames = newest
            .presented_frames
            .saturating_sub(oldest.presented_frames);

        OsdRates {
            display_fps: Some((d_frames as f64) * 1000.0 / span_ms),
            video_bitrate_kbps: Some((d_video as f64) * 8.0 / span_ms),
            udp_rx_kbps: Some((d_rx as f64) * 8.0 / span_ms),
            udp_tx_kbps: Some((d_tx as f64) * 8.0 / span_ms),
            recent_frames_dropped: frames_dropped.saturating_sub(oldest.frames_dropped),
            recent_pli_requests: pli_requests.saturating_sub(oldest.pli_requests),
            recent_codec_errors: codec_errors.saturating_sub(oldest.codec_errors),
        }
    }
}

#[derive(Debug, Clone)]
pub struct OsdSourceSnapshot {
    pub session_id: u64,
    pub width: u32,
    pub height: u32,
    pub chroma: &'static str,
    pub encoder: String,
    pub decoder: String,
    pub video_bytes: u64,
    pub presented_frames: u64,
    pub seq_gap_dropped: u64,
    pub present_overwritten: u64,
    pub pli_requests: u64,
    pub decode_errors: u64,
    pub ping_min_rtt_ms: Option<f64>,
    pub quic: QuicStatsSnapshot,
}

#[derive(Debug, Clone)]
pub enum OsdRenderer {
    Sdl(String),
    CudaGlCpu,
    CudaGlZeroCopy,
}

impl OsdRenderer {
    fn label(&self) -> &str {
        match self {
            Self::Sdl(label) => label,
            Self::CudaGlCpu => "CUDA-GL (CPU)",
            Self::CudaGlZeroCopy => "CUDA-GL (0-copy)",
        }
    }

    fn color(&self) -> OsdColor {
        match self {
            Self::CudaGlZeroCopy => OsdColor::Good,
            Self::CudaGlCpu | Self::Sdl(_) => OsdColor::Normal,
        }
    }
}

#[derive(Debug, Clone)]
pub struct OsdSnapshot {
    pub width: u32,
    pub height: u32,
    pub chroma: &'static str,
    pub display_fps: Option<f64>,
    pub video_bitrate_kbps: Option<f64>,
    pub udp_rx_kbps: Option<f64>,
    pub udp_tx_kbps: Option<f64>,
    pub report: Option<LatencyReport>,
    pub quic_rtt_ms: Option<f64>,
    pub ping_min_rtt_ms: Option<f64>,
    pub frames_dropped: u64,
    pub seq_gap_dropped: u64,
    pub pli_requests: u64,
    pub codec_errors: u64,
    pub recent_frames_dropped: u64,
    pub recent_pli_requests: u64,
    pub recent_codec_errors: u64,
    pub encoder: String,
    pub decoder: String,
    pub renderer: OsdRenderer,
    pub host_name: String,
    pub fullscreen: bool,
    pub grabbed: bool,
    pub one_to_one: bool,
    pub host_locked: bool,
    pub reconnect_banner: Option<String>,
    pub monitor_badge: Option<String>,
    pub input_block_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsdColor {
    Title,
    Muted,
    Normal,
    Good,
    Warn,
    Alert,
}

impl OsdColor {
    fn rgba(self) -> [u8; 4] {
        match self {
            Self::Title => [135, 215, 255, 255],
            Self::Muted => [172, 186, 204, 255],
            Self::Normal => [244, 248, 252, 255],
            Self::Good => [86, 230, 140, 255],
            Self::Warn => [252, 208, 60, 255],
            Self::Alert => [255, 118, 118, 255],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsdSpan {
    pub text: String,
    pub color: OsdColor,
}

impl OsdSpan {
    fn new(text: impl Into<String>, color: OsdColor) -> Self {
        Self {
            text: text.into(),
            color,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OsdRow {
    Divider,
    Text(Vec<OsdSpan>),
}

pub(crate) fn classify_stage_p95(p95_ms: f64, warn_ms: f64, alert_ms: f64) -> OsdColor {
    if !p95_ms.is_finite() {
        return OsdColor::Muted;
    }
    if p95_ms >= alert_ms {
        OsdColor::Alert
    } else if p95_ms >= warn_ms {
        OsdColor::Warn
    } else {
        OsdColor::Normal
    }
}

pub(crate) fn classify_fps(fps: Option<f64>, has_samples: bool) -> OsdColor {
    match fps {
        None => OsdColor::Muted,
        Some(v) if !v.is_finite() => OsdColor::Muted,
        Some(v) if v < 0.05 && !has_samples => OsdColor::Muted,
        Some(_) => OsdColor::Normal,
    }
}

fn classify_drops(total_dropped: u64, recent_dropped: u64) -> OsdColor {
    if recent_dropped >= 5 {
        OsdColor::Alert
    } else if recent_dropped > 0 {
        OsdColor::Warn
    } else if total_dropped == 0 {
        OsdColor::Good
    } else {
        OsdColor::Normal
    }
}

fn classify_codec(encoder: &str, decoder: &str) -> OsdColor {
    let enc = CodecBackend::from_encoder_name(encoder);
    let dec = CodecBackend::from_decoder_name(decoder);
    if enc == CodecBackend::Software || dec == CodecBackend::Software {
        OsdColor::Warn
    } else {
        OsdColor::Normal
    }
}

fn format_rate_kbps(kbps: Option<f64>) -> String {
    match kbps {
        None => "--".to_string(),
        Some(v) if !v.is_finite() || v < 0.0 => "--".to_string(),
        Some(v) if v >= 1000.0 => format!("{:.1} Mbps", v / 1000.0),
        Some(v) if v >= 1.0 => format!("{:.0} kbps", v),
        Some(v) => format!("{:.0} bps", v * 1000.0),
    }
}

fn format_ms_compact(val: f64) -> String {
    if !val.is_finite() || val < 0.0 {
        return " -- ".to_string();
    }
    let clamped = val.min(9999.0);
    if clamped >= 100.0 {
        format!("{clamped:>4.0}")
    } else {
        format!("{clamped:>4.1}")
    }
}

/// Formats `p50/p95` into an exact 9-character cell (`" 4.4/5.2 "`, `"18.9/37.5"`, `" 120/250 "`).
fn format_p50_p95_fixed9(stage: Option<(f64, f64)>) -> String {
    match stage {
        Some((p50, p95)) if p50.is_finite() && p95.is_finite() => {
            let s50 = format_ms_compact(p50);
            let s95 = if p95 >= 100.0 {
                format!("{:<4.0}", p95.min(9999.0))
            } else {
                format!("{:<4.1}", p95.max(0.0))
            };
            format!("{s50}/{s95}")
        }
        _ => " -- / -- ".to_string(),
    }
}

fn format_ms_cell5(ms: Option<f64>) -> String {
    match ms {
        Some(v) if v.is_finite() && v >= 0.0 => {
            let clamped = v.min(9999.0);
            if clamped >= 100.0 {
                format!("{clamped:>5.0}")
            } else {
                format!("{clamped:>5.1}")
            }
        }
        _ => "   --".to_string(),
    }
}

fn truncate_ascii(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 2 {
        return s.chars().take(max_chars).collect();
    }
    let mut out: String = s.chars().take(max_chars - 2).collect();
    out.push_str("..");
    out
}

fn sanitize_ascii_osd(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| {
            if c.is_ascii() && !c.is_ascii_control() {
                c
            } else {
                '?'
            }
        })
        .collect()
}

/// Compact 3-line ASCII alert banner shown when input is blocked by Windows UIPI/Secure Desktop
/// even if the full telemetry OSD is toggled off.
pub fn format_input_block_banner_rows(reason: &str) -> Vec<OsdRow> {
    let clean = sanitize_ascii_osd(reason);
    let line2 = if clean.is_empty() {
        "Remote input blocked by Windows privilege".to_string()
    } else {
        truncate_ascii(&clean, OSD_FIXED_COLS)
    };
    vec![
        OsdRow::Text(vec![OsdSpan::new(
            "INPUT BLOCKED (WINDOWS UIPI)",
            OsdColor::Alert,
        )]),
        OsdRow::Text(vec![OsdSpan::new(line2, OsdColor::Warn)]),
        OsdRow::Text(vec![OsdSpan::new(
            "Run Host as Admin (High IL) or switch window",
            OsdColor::Normal,
        )]),
    ]
}

fn format_drop_summary(recent: u64, total: u64, gap: u64) -> String {
    let full = format!("+{recent}/{total} (gap {gap})");
    if full.chars().count() <= 16 {
        full
    } else {
        truncate_ascii(&format!("+{recent}/{total} (g{gap})"), 16)
    }
}

fn compact_monitor_tag(badge: &str) -> String {
    if let Some(rest) = badge.strip_prefix("Mon ") {
        let short = rest.split(':').next().unwrap_or(rest).trim();
        format!("[M{short}]")
    } else {
        format!("[{}]", truncate_ascii(badge, 6))
    }
}

#[cfg(test)]
fn row_char_len(spans: &[OsdSpan]) -> usize {
    spans.iter().map(|s| s.text.chars().count()).sum()
}

pub fn format_osd_lines(s: &OsdSnapshot) -> Vec<OsdRow> {
    let mut rows = Vec::with_capacity(13);

    let title_str = "LOCALDESK OSD (2s)";
    let mut badges = Vec::new();
    if let Some(ref banner) = s.reconnect_banner {
        badges.push((format!("[{}]", truncate_ascii(banner, 14)), OsdColor::Warn));
    } else if s.host_locked {
        badges.push(("[LOCKED]".to_string(), OsdColor::Alert));
    } else if s.input_block_reason.is_some() {
        badges.push(("[UIPI BLOCK]".to_string(), OsdColor::Alert));
    } else {
        badges.push(("[QUIC+TLS]".to_string(), OsdColor::Good));
    }
    if s.fullscreen {
        badges.push(("[FS]".to_string(), OsdColor::Title));
    }
    if s.grabbed {
        badges.push(("[GRAB]".to_string(), OsdColor::Warn));
    }
    if s.one_to_one {
        badges.push(("[1:1]".to_string(), OsdColor::Muted));
    }
    if let Some(ref mon) = s.monitor_badge {
        badges.push((compact_monitor_tag(mon), OsdColor::Muted));
    }

    let mut header = vec![OsdSpan::new(title_str, OsdColor::Title)];
    let max_badge_budget = OSD_FIXED_COLS.saturating_sub(title_str.len() + 1);
    let mut kept_badges = Vec::new();
    let mut used_badge_cols = 0usize;
    for (b, col) in badges {
        let blen = b.chars().count();
        let need = if kept_badges.is_empty() { blen } else { blen + 1 };
        if used_badge_cols + need <= max_badge_budget {
            used_badge_cols += need;
            kept_badges.push((b, col));
        }
    }
    let pad = OSD_FIXED_COLS
        .saturating_sub(title_str.len() + used_badge_cols)
        .max(1);
    header.push(OsdSpan::new(" ".repeat(pad), OsdColor::Normal));
    for (idx, (b, col)) in kept_badges.into_iter().enumerate() {
        if idx > 0 {
            header.push(OsdSpan::new(" ", OsdColor::Normal));
        }
        header.push(OsdSpan::new(b, col));
    }
    rows.push(OsdRow::Text(header));
    rows.push(OsdRow::Divider);

    if let Some(ref reason) = s.input_block_reason {
        if !s.host_locked && s.reconnect_banner.is_none() {
            let clean = sanitize_ascii_osd(reason);
            let msg = if clean.is_empty() {
                "UIPI/privilege block".to_string()
            } else {
                truncate_ascii(&clean, 41)
            };
            rows.push(OsdRow::Text(vec![
                OsdSpan::new("Input  ", OsdColor::Alert),
                OsdSpan::new(msg, OsdColor::Warn),
            ]));
            rows.push(OsdRow::Divider);
        }
    }

    let res_chroma = truncate_ascii(&format!("{}x{} {}", s.width, s.height, s.chroma), 16);
    let has_samples = s.report.is_some();
    let fps_col = classify_fps(s.display_fps, has_samples);
    let fps_cell = match (s.display_fps, has_samples) {
        (Some(fps), false) if fps < 0.05 => " 0.0 (idle)   ".to_string(),
        (Some(fps), _) if fps.is_finite() => format!("{fps:>5.1} fps     "),
        _ => "   -- fps     ".to_string(),
    };
    let vid_rate = truncate_ascii(&format_rate_kbps(s.video_bitrate_kbps), 10);
    rows.push(OsdRow::Text(vec![
        OsdSpan::new("Video  ", OsdColor::Muted),
        OsdSpan::new(format!("{res_chroma:<17}"), OsdColor::Normal),
        OsdSpan::new(fps_cell, fps_col),
        OsdSpan::new(format!("{vid_rate:>10}"), OsdColor::Normal),
    ]));

    let rx_rate = truncate_ascii(&format_rate_kbps(s.udp_rx_kbps), 13);
    let tx_rate = truncate_ascii(&format_rate_kbps(s.udp_tx_kbps), 11);
    rows.push(OsdRow::Text(vec![
        OsdSpan::new("Net    ", OsdColor::Muted),
        OsdSpan::new("RX ", OsdColor::Muted),
        OsdSpan::new(format!("{rx_rate:<14}"), OsdColor::Normal),
        OsdSpan::new("TX ", OsdColor::Muted),
        OsdSpan::new(format!("{tx_rate:<11}"), OsdColor::Normal),
    ]));
    rows.push(OsdRow::Divider);

    let rep = s.report.as_ref();
    let sparse = rep.is_some_and(|r| r.sample_count < OSD_MIN_STEADY_SAMPLES);
    let delay_label = match rep {
        Some(r) if sparse => {
            let label = format!("P50/P95 (n={})", r.sample_count);
            format!("{label:<17}")
        }
        _ => "P50/P95 (ms)     ".to_string(),
    };
    let jit_p95 = rep
        .filter(|r| r.sample_count >= 2)
        .map(|r| r.transit_jitter.or(r.active_jitter).unwrap_or(r.jitter).p95_ms);
    let stage_color = |p95: Option<f64>, warn, alert| match p95 {
        Some(ms) if !sparse => classify_stage_p95(ms, warn, alert),
        _ => OsdColor::Muted,
    };
    let tot_col = stage_color(rep.map(|r| r.total.p95_ms), 25.0, 45.0);
    let jit_col = stage_color(jit_p95, 15.0, 30.0);
    let enc_col = stage_color(rep.map(|r| r.encode.p95_ms), 12.0, 20.0);
    let net_col = stage_color(rep.map(|r| r.net.p95_ms), 12.0, 30.0);
    let dec_col = stage_color(rep.map(|r| r.decode.p95_ms), 8.0, 15.0);
    let prs_col = stage_color(rep.map(|r| r.present.p95_ms), 8.0, 14.0);

    let tot_cell = format_p50_p95_fixed9(rep.map(|r| (r.total.p50_ms, r.total.p95_ms)));
    let jit_cell = format_ms_cell5(jit_p95);
    rows.push(OsdRow::Text(vec![
        OsdSpan::new("Delay  ", OsdColor::Muted),
        OsdSpan::new(delay_label, OsdColor::Muted),
        OsdSpan::new("Tot ", OsdColor::Muted),
        OsdSpan::new(format!("{tot_cell} "), tot_col),
        OsdSpan::new("Jit ", OsdColor::Muted),
        OsdSpan::new(format!("{jit_cell} "), jit_col),
    ]));

    let enc_cell = format_p50_p95_fixed9(rep.map(|r| (r.encode.p50_ms, r.encode.p95_ms)));
    let net_cell = format_p50_p95_fixed9(rep.map(|r| (r.net.p50_ms, r.net.p95_ms)));
    rows.push(OsdRow::Text(vec![
        OsdSpan::new("       ", OsdColor::Muted),
        OsdSpan::new("Enc ", OsdColor::Muted),
        OsdSpan::new(format!("{enc_cell}    "), enc_col),
        OsdSpan::new("Net ", OsdColor::Muted),
        OsdSpan::new(net_cell, net_col),
    ]));

    let dec_cell = format_p50_p95_fixed9(rep.map(|r| (r.decode.p50_ms, r.decode.p95_ms)));
    let prs_cell = format_p50_p95_fixed9(rep.map(|r| (r.present.p50_ms, r.present.p95_ms)));
    rows.push(OsdRow::Text(vec![
        OsdSpan::new("       ", OsdColor::Muted),
        OsdSpan::new("Dec ", OsdColor::Muted),
        OsdSpan::new(format!("{dec_cell}    "), dec_col),
        OsdSpan::new("Prs ", OsdColor::Muted),
        OsdSpan::new(prs_cell, prs_col),
    ]));

    let q_rtt_col = s
        .quic_rtt_ms
        .map(|v| classify_stage_p95(v, 10.0, 25.0))
        .unwrap_or(OsdColor::Muted);
    let min_rtt_col = if s.ping_min_rtt_ms.is_some() {
        OsdColor::Normal
    } else {
        OsdColor::Muted
    };
    let q_rtt_cell = format_ms_cell5(s.quic_rtt_ms);
    let min_rtt_cell = format_ms_cell5(s.ping_min_rtt_ms);
    rows.push(OsdRow::Text(vec![
        OsdSpan::new("RTT    ", OsdColor::Muted),
        OsdSpan::new("QUIC ", OsdColor::Muted),
        OsdSpan::new(format!("{q_rtt_cell} ms    "), q_rtt_col),
        OsdSpan::new("Min  ", OsdColor::Muted),
        OsdSpan::new(format!("{min_rtt_cell} ms"), min_rtt_col),
    ]));

    let drop_col = classify_drops(s.frames_dropped, s.recent_frames_dropped);
    let pli_col = if s.recent_pli_requests > 0 {
        OsdColor::Warn
    } else {
        OsdColor::Normal
    };
    let err_col = if s.recent_codec_errors > 0 {
        OsdColor::Alert
    } else if s.codec_errors == 0 {
        OsdColor::Good
    } else {
        OsdColor::Normal
    };
    let drop_str = format_drop_summary(s.recent_frames_dropped, s.frames_dropped, s.seq_gap_dropped);
    let pli_str = truncate_ascii(&s.pli_requests.to_string(), 4);
    let err_str = truncate_ascii(&s.codec_errors.to_string(), 6);
    rows.push(OsdRow::Text(vec![
        OsdSpan::new("Media  ", OsdColor::Muted),
        OsdSpan::new("Drop ", OsdColor::Muted),
        OsdSpan::new(format!("{drop_str:<17}"), drop_col),
        OsdSpan::new("PLI ", OsdColor::Muted),
        OsdSpan::new(format!("{pli_str:<5}"), pli_col),
        OsdSpan::new("Err ", OsdColor::Muted),
        OsdSpan::new(err_str, err_col),
    ]));
    rows.push(OsdRow::Divider);

    let codec_col = classify_codec(&s.encoder, &s.decoder);
    let codec_str = format!("{} -> {}", s.encoder, s.decoder);
    rows.push(OsdRow::Text(vec![
        OsdSpan::new("Codec  ", OsdColor::Muted),
        OsdSpan::new(truncate_ascii(&codec_str, 41), codec_col),
    ]));

    let render_col = s.renderer.color();
    let render_part = truncate_ascii(s.renderer.label(), 16);
    let host_part = truncate_ascii(&s.host_name, 18);
    rows.push(OsdRow::Text(vec![
        OsdSpan::new("Link   ", OsdColor::Muted),
        OsdSpan::new(format!("{render_part:<17}"), render_col),
        OsdSpan::new("Host: ", OsdColor::Muted),
        OsdSpan::new(host_part, OsdColor::Normal),
    ]));

    rows
}

/// Dirty-flagged CPU RGBA8888 rasterizer cache for OSD rows.
pub struct OsdRasterCache {
    last_rows: Vec<OsdRow>,
    last_scale: u32,
    version: u64,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl Default for OsdRasterCache {
    fn default() -> Self {
        Self::new()
    }
}

impl OsdRasterCache {
    pub fn new() -> Self {
        Self {
            last_rows: Vec::new(),
            last_scale: 0,
            version: 0,
            width: 0,
            height: 0,
            rgba: Vec::new(),
        }
    }

    pub fn clear(&mut self) {
        self.last_rows.clear();
        self.last_scale = 0;
        self.width = 0;
        self.height = 0;
        self.rgba.clear();
        self.rgba.shrink_to_fit();
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    /// Updates cached RGBA bitmap ONLY if `rows` or `scale` changed.
    /// Returns `true` when the texture payload actually changed and needs GPU re-upload.
    pub fn update(&mut self, rows: Vec<OsdRow>, scale: u32) -> bool {
        let scale = scale.clamp(1, 4);
        if self.version > 0 && self.last_scale == scale && self.last_rows == rows {
            return false;
        }
        if self.rasterize(&rows, scale).is_none() { return false; }
        self.last_rows = rows;
        self.last_scale = scale;
        self.version = self.version.saturating_add(1).max(1);
        true
    }

    fn rasterize(&mut self, rows: &[OsdRow], scale: u32) -> Option<()> {
        let scale = scale.clamp(1, 4);
        const LINE_GAP_Y: u32 = 3;
        const DIVIDER_H: u32 = 9;
        const PAD_X: u32 = 12;
        const PAD_Y: u32 = 10;

        let base_w =
            PAD_X * 2 + (OSD_FIXED_COLS as u32) * CHAR_ADV_X + GLYPH_W.saturating_sub(CHAR_ADV_X);
        let mut base_h = PAD_Y * 2;
        for (i, r) in rows.iter().enumerate() {
            match r {
                OsdRow::Text(_) => {
                    base_h = base_h.checked_add(GLYPH_H)?;
                    if i + 1 < rows.len() && matches!(rows[i + 1], OsdRow::Text(_)) {
                        base_h = base_h.checked_add(LINE_GAP_Y)?;
                    }
                }
                OsdRow::Divider => base_h = base_h.checked_add(DIVIDER_H)?,
            }
        }

        let w = base_w.checked_mul(scale)?;
        let h = base_h.checked_mul(scale)?;
        let needed = usize::try_from(w.checked_mul(h)?.checked_mul(4)?).ok()?;
        self.rgba.try_reserve(needed.saturating_sub(self.rgba.len())).ok()?;
        self.width = w;
        self.height = h;
        self.rgba.resize(needed, 0);

        const BG: [u8; 4] = [12, 16, 24, 234];
        const BORDER: [u8; 4] = [105, 130, 162, 220];
        const DIVIDER: [u8; 4] = [72, 92, 118, 190];

        for px in self.rgba.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&BG);
        }

        let border_px = scale.min(2);
        fill_rect(
            &mut self.rgba,
            w,
            h,
            OsdDrawRect { x: 0, y: 0, w, h: border_px },
            BORDER,
        );
        fill_rect(
            &mut self.rgba,
            w,
            h,
            OsdDrawRect {
                x: 0,
                y: h.saturating_sub(border_px),
                w,
                h: border_px,
            },
            BORDER,
        );
        fill_rect(
            &mut self.rgba,
            w,
            h,
            OsdDrawRect { x: 0, y: 0, w: border_px, h },
            BORDER,
        );
        fill_rect(
            &mut self.rgba,
            w,
            h,
            OsdDrawRect {
                x: w.saturating_sub(border_px),
                y: 0,
                w: border_px,
                h,
            },
            BORDER,
        );

        let mut cur_y = PAD_Y;
        for (i, row) in rows.iter().enumerate() {
            match row {
                OsdRow::Divider => {
                    let div_y = (cur_y + DIVIDER_H / 2) * scale;
                    let div_x = PAD_X * scale;
                    let div_w = w.saturating_sub(PAD_X * 2 * scale);
                    fill_rect(
                        &mut self.rgba,
                        w,
                        h,
                        OsdDrawRect {
                            x: div_x,
                            y: div_y,
                            w: div_w,
                            h: scale.min(2),
                        },
                        DIVIDER,
                    );
                    cur_y += DIVIDER_H;
                }
                OsdRow::Text(spans) => {
                    let mut col = 0usize;
                    for span in spans {
                        let color = span.color.rgba();
                        for ch in span.text.chars() {
                            if col >= OSD_FIXED_COLS {
                                break;
                            }
                            let gx = (PAD_X + (col as u32) * CHAR_ADV_X) * scale;
                            let gy = cur_y * scale;
                            draw_aa_glyph(&mut self.rgba, w, h, (gx, gy), scale, ch, color);
                            col += 1;
                        }
                    }
                    cur_y += GLYPH_H;
                    if i + 1 < rows.len() && matches!(rows[i + 1], OsdRow::Text(_)) {
                        cur_y += LINE_GAP_Y;
                    }
                }
            }
        }
        Some(())
    }
}

#[derive(Clone, Copy)]
struct OsdDrawRect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

fn fill_rect(buf: &mut [u8], tex_w: u32, tex_h: u32, rect: OsdDrawRect, rgba: [u8; 4]) {
    let x_end = rect.x.saturating_add(rect.w).min(tex_w);
    let y_end = rect.y.saturating_add(rect.h).min(tex_h);
    for py in rect.y..y_end {
        let row_off = (py as usize) * (tex_w as usize) * 4;
        for px in rect.x..x_end {
            let off = row_off + (px as usize) * 4;
            buf[off..off + 4].copy_from_slice(&rgba);
        }
    }
}

#[inline]
fn blend_src_over(dst: &mut [u8], fg: [u8; 4], cov: u8) {
    if cov == 0 {
        return;
    }
    let sa = (u16::from(fg[3]) * u16::from(cov) + 127) / 255;
    if sa == 0 {
        return;
    }
    if sa == 255 {
        dst[0] = fg[0];
        dst[1] = fg[1];
        dst[2] = fg[2];
        dst[3] = 255;
        return;
    }
    let da = u16::from(dst[3]);
    let inv_sa = 255 - sa;
    let out_a = sa + (da * inv_sa + 127) / 255;
    if out_a == 0 {
        dst.copy_from_slice(&[0, 0, 0, 0]);
        return;
    }
    for ch in 0..3 {
        let num = u32::from(fg[ch]) * u32::from(sa) * 255
            + u32::from(dst[ch]) * u32::from(da) * u32::from(inv_sa);
        let den = u32::from(out_a) * 255;
        dst[ch] = ((num + den / 2) / den).min(255) as u8;
    }
    dst[3] = out_a as u8;
}

fn draw_aa_glyph(
    buf: &mut [u8],
    tex_w: u32,
    tex_h: u32,
    (gx, gy): (u32, u32),
    scale: u32,
    ch: char,
    rgba: [u8; 4],
) {
    if ch == ' ' {
        return;
    }
    for cy in 0..GLYPH_H {
        for cx in 0..GLYPH_W {
            let cov = glyph_alpha_at(ch, cx, cy);
            if cov == 0 {
                continue;
            }
            let x0 = gx + cx * scale;
            let y0 = gy + cy * scale;
            let x_end = x0.saturating_add(scale).min(tex_w);
            let y_end = y0.saturating_add(scale).min(tex_h);
            for py in y0..y_end {
                let row_off = (py as usize) * (tex_w as usize) * 4;
                for px in x0..x_end {
                    let off = row_off + (px as usize) * 4;
                    blend_src_over(&mut buf[off..off + 4], rgba, cov);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::TransportSummary;

    #[test]
    fn codec_and_renderer_colors_follow_typed_capabilities() {
        for sw in ["libx264", "libx265"] {
            assert_eq!(classify_codec(sw, "hevc-cuda"), OsdColor::Warn);
        }
        for hw in [
            "native_hevc_nvenc",
            "h264_nvenc",
            "hevc_vaapi",
            "h264_qsv",
            "h264_amf",
        ] {
            assert_eq!(classify_codec(hw, "hevc-sw"), OsdColor::Warn);
            assert_eq!(classify_codec(hw, "h264-d3d11va"), OsdColor::Normal);
        }
        assert_eq!(classify_codec("unknown", "unknown"), OsdColor::Normal);
        assert_eq!(
            OsdRenderer::Sdl("misleading 0-copy".into()).color(),
            OsdColor::Normal
        );
        assert_eq!(OsdRenderer::CudaGlCpu.color(), OsdColor::Normal);
        assert_eq!(OsdRenderer::CudaGlZeroCopy.color(), OsdColor::Good);
    }

    fn sample_snapshot() -> OsdSnapshot {
        let mut st = LatencyStats::new(16);
        st.push_timestamps(FrameTimestamps {
            capture_us: 1000,
            encode_done_us: 3100,
            send_us: 3200,
            recv_us: 4600,
            decode_done_us: 6400,
            present_us: 6700,
        });
        for i in 1..5 {
            let capture_us = 1_000 + i * 16_667;
            st.push_timestamps(FrameTimestamps {
                capture_us,
                encode_done_us: capture_us + 2_200,
                send_us: capture_us + 2_300,
                recv_us: capture_us + 3_800,
                decode_done_us: capture_us + 5_700,
                present_us: capture_us + 6_000,
            });
        }
        OsdSnapshot {
            width: 2560,
            height: 1440,
            chroma: "4:4:4",
            display_fps: Some(60.0),
            video_bitrate_kbps: Some(11_800.0),
            udp_rx_kbps: Some(12_100.0),
            udp_tx_kbps: Some(34.0),
            report: st.report(),
            quic_rtt_ms: Some(1.6),
            ping_min_rtt_ms: Some(1.5),
            frames_dropped: 0,
            seq_gap_dropped: 0,
            pli_requests: 0,
            codec_errors: 0,
            recent_frames_dropped: 0,
            recent_pli_requests: 0,
            recent_codec_errors: 0,
            encoder: "hevc_nvenc".to_string(),
            decoder: "hevc-cuda".to_string(),
            renderer: OsdRenderer::CudaGlZeroCopy,
            host_name: "msi".to_string(),
            fullscreen: true,
            grabbed: false,
            one_to_one: false,
            host_locked: false,
            reconnect_banner: None,
            monitor_badge: Some("Mon 1/2: DP-1".to_string()),
            input_block_reason: None,
        }
    }

    fn join_rows_text(rows: &[OsdRow]) -> String {
        rows.iter()
            .filter_map(|r| match r {
                OsdRow::Text(spans) => {
                    Some(spans.iter().map(|s| s.text.as_str()).collect::<String>())
                }
                OsdRow::Divider => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn font_covers_all_printable_ascii_has_descenders_and_handles_non_ascii() {
        for code in 0x20u8..=0x7Eu8 {
            let ch = code as char;
            let mut max_a = 0u8;
            for y in 0..GLYPH_H {
                for x in 0..GLYPH_W {
                    max_a = max_a.max(glyph_alpha_at(ch, x, y));
                }
            }
            if ch != ' ' {
                assert!(max_a > 0, "printable ASCII '{ch}' must have foreground pixels");
            } else {
                assert_eq!(max_a, 0);
            }
        }

        for desc_ch in ['p', 'q', 'g', 'y', 'j'] {
            let desc_pixels: usize = (12..GLYPH_H)
                .flat_map(|y| (0..GLYPH_W).map(move |x| glyph_alpha_at(desc_ch, x, y)))
                .filter(|&a| a > 0)
                .count();
            assert!(
                desc_pixels > 0,
                "glyph '{desc_ch}' must render pixels into descender rows 12..16"
            );
        }

        for y in 0..GLYPH_H {
            for x in 0..GLYPH_W {
                assert_eq!(glyph_alpha_at('中', x, y), glyph_alpha_at('?', x, y));
            }
        }

        let mut cache = OsdRasterCache::new();
        let rows = vec![OsdRow::Text(vec![OsdSpan::new("中文Host", OsdColor::Normal)])];
        assert!(cache.update(rows, 1));
        let (w, h) = cache.dimensions();
        assert!(w > 0 && h > 0);
        assert_eq!(cache.rgba().len(), (w as usize) * (h as usize) * 4);
    }

    #[test]
    fn fixed_width_layout_prevents_jitter_across_extreme_values() {
        let mut cache = OsdRasterCache::new();

        let min_snap = OsdSnapshot {
            width: 800,
            height: 600,
            chroma: "4:2:0",
            display_fps: Some(0.0),
            video_bitrate_kbps: Some(0.0),
            udp_rx_kbps: Some(0.0),
            udp_tx_kbps: Some(0.0),
            report: None,
            quic_rtt_ms: None,
            ping_min_rtt_ms: None,
            frames_dropped: 0,
            seq_gap_dropped: 0,
            pli_requests: 0,
            codec_errors: 0,
            recent_frames_dropped: 0,
            recent_pli_requests: 0,
            recent_codec_errors: 0,
            encoder: "x264".to_string(),
            decoder: "sw".to_string(),
            renderer: OsdRenderer::Sdl("SDL".into()),
            host_name: "a".to_string(),
            fullscreen: false,
            grabbed: false,
            one_to_one: false,
            host_locked: false,
            reconnect_banner: None,
            monitor_badge: None,
            input_block_reason: None,
        };

        let mut st = LatencyStats::new(8);
        st.push_timestamps(FrameTimestamps {
            capture_us: 10_000,
            encode_done_us: 35_000,
            send_us: 35_000,
            recv_us: 155_500,
            decode_done_us: 175_500,
            present_us: 260_000,
        });
        st.push_timestamps(FrameTimestamps {
            capture_us: 30_000,
            encode_done_us: 55_000,
            send_us: 55_000,
            recv_us: 255_500,
            decode_done_us: 275_500,
            present_us: 380_000,
        });

        let max_snap = OsdSnapshot {
            width: 3840,
            height: 2160,
            chroma: "4:4:4",
            display_fps: Some(144.0),
            video_bitrate_kbps: Some(98_700.0),
            udp_rx_kbps: Some(102_400.0),
            udp_tx_kbps: Some(1_250.0),
            report: st.report(),
            quic_rtt_ms: Some(142.5),
            ping_min_rtt_ms: Some(138.0),
            frames_dropped: 9999,
            seq_gap_dropped: 8888,
            pli_requests: 420,
            codec_errors: 77,
            recent_frames_dropped: 12,
            recent_pli_requests: 3,
            recent_codec_errors: 1,
            encoder: "very_long_encoder_name_v2".to_string(),
            decoder: "very_long_decoder_name_v2".to_string(),
            renderer: OsdRenderer::CudaGlZeroCopy,
            host_name: "LONG-WORKSTATION-HOSTNAME-01".to_string(),
            fullscreen: true,
            grabbed: true,
            one_to_one: true,
            host_locked: false,
            reconnect_banner: Some("RECONNECTING #12 (5.0s)".to_string()),
            monitor_badge: Some("Mon 2/3: HDMI-1".to_string()),
            input_block_reason: None,
        };

        let min_rows = format_osd_lines(&min_snap);
        let max_rows = format_osd_lines(&max_snap);
        for rows in [&min_rows, &max_rows] {
            for r in rows {
                if let OsdRow::Text(spans) = r {
                    assert!(
                        row_char_len(spans) <= OSD_FIXED_COLS,
                        "row exceeds {OSD_FIXED_COLS} cols: {spans:?}"
                    );
                }
            }
        }

        assert!(cache.update(min_rows, 1));
        let dim_min = cache.dimensions();
        assert!(cache.update(max_rows, 1));
        let dim_max = cache.dimensions();
        assert_eq!(dim_min, dim_max, "OSD texture dimensions must never jitter");
    }

    fn latency_cell<'a>(rows: &'a [OsdRow], label: &str) -> &'a OsdSpan {
        rows.iter()
            .find_map(|row| match row {
                OsdRow::Text(spans) => spans
                    .windows(2)
                    .find(|pair| pair[0].text == label)
                    .map(|pair| &pair[1]),
                OsdRow::Divider => None,
            })
            .unwrap_or_else(|| panic!("missing latency cell after {label}"))
    }

    #[test]
    fn sparse_osd_window_labels_sample_count_mutes_alerts_and_hides_single_frame_jitter() {
        let mut snap = sample_snapshot();
        let mut stats = LatencyStats::new(5);
        let mut cache = OsdRasterCache::new();
        let mut idle_dimensions = None;

        for n in 0..=5 {
            if n > 0 {
                // The first frame spends 40 ms longer in transit than the others.
                let capture_us = n * 300_000;
                let send_us = capture_us + 12_000;
                let recv_us = send_us + if n == 1 { 50_000 } else { 10_000 };
                stats.push_timestamps(FrameTimestamps {
                    capture_us,
                    encode_done_us: send_us,
                    send_us,
                    recv_us,
                    decode_done_us: recv_us + 15_000,
                    present_us: recv_us + 23_000,
                });
            }
            snap.report = stats.report();
            snap.display_fps = Some(n as f64 / 2.0);
            let rows = format_osd_lines(&snap);
            for row in &rows {
                if let OsdRow::Text(spans) = row {
                    assert!(row_char_len(spans) <= 48, "n={n}: {spans:?}");
                    for span in spans {
                        assert!(span.text.bytes().all(|b| (b' '..=b'~').contains(&b)));
                    }
                    if spans[0].text == "Delay  " {
                        assert_eq!(row_char_len(spans), 48);
                    }
                }
            }
            let label = match n {
                1..=4 => format!("P50/P95 (n={n})    "),
                _ => "P50/P95 (ms)     ".to_string(),
            };
            assert_eq!(latency_cell(&rows, "Delay  ").text, label);
            let jit = latency_cell(&rows, "Jit ");
            assert_eq!(jit.text, if n < 2 { "   -- " } else { " 40.0 " });
            assert_eq!(jit.color, if n < 5 { OsdColor::Muted } else { OsdColor::Alert });
            if n > 0 {
                let total = if n <= 2 { "85.0/85.0" } else { "45.0/85.0" };
                let net = if n <= 2 { "50.0/50.0" } else { "10.0/50.0" };
                for (name, value, steady_color) in [
                    ("Tot ", total, OsdColor::Alert),
                    ("Enc ", "12.0/12.0", OsdColor::Warn),
                    ("Net ", net, OsdColor::Alert),
                    ("Dec ", "15.0/15.0", OsdColor::Alert),
                    ("Prs ", "8.0/8.0", OsdColor::Warn),
                ] {
                    let span = latency_cell(&rows, name);
                    assert_eq!(span.text.trim(), value, "{name} at n={n}");
                    let color = if n < 5 { OsdColor::Muted } else { steady_color };
                    assert_eq!(span.color, color, "{name} at n={n}");
                }
            }
            assert!(cache.update(rows, 1));
            let dimensions = cache.dimensions();
            assert_eq!(dimensions, *idle_dimensions.get_or_insert(dimensions), "n={n}");
        }
    }

    #[test]
    fn jit_cell_uses_transit_p95_and_preserves_thresholds_and_fallback() {
        let mut snap = sample_snapshot();
        for (value, expected, color) in [
            (Some(0.0), 0.0, OsdColor::Normal),
            (Some(15.0), 15.0, OsdColor::Warn),
            (Some(30.0), 30.0, OsdColor::Alert),
            (None, 55.0, OsdColor::Alert),
        ] {
            let report = snap.report.as_mut().unwrap();
            report.active_jitter = Some(localdesk_core::StageSummary { p95_ms: 55.0, ..Default::default() });
            report.transit_jitter = value.map(|p95_ms| localdesk_core::StageSummary { p95_ms, ..Default::default() });
            let rows = format_osd_lines(&snap);
            let cell = latency_cell(&rows, "Jit ");
            assert_eq!(cell.text.trim(), format!("{expected:.1}"));
            assert_eq!(cell.color, color);
        }
    }

    #[test]
    fn semantic_rag_coloring_flags_low_fps_and_high_stage_latencies() {
        let mut st = LatencyStats::new(8);
        // Simulate real capture: enc ~5ms, net ~38ms, dec ~3ms, prs ~1ms, tot ~47ms, jit ~31ms
        st.push_timestamps(FrameTimestamps {
            capture_us: 10_000,
            encode_done_us: 14_400,
            send_us: 14_500,
            recv_us: 52_000,
            decode_done_us: 55_200,
            present_us: 56_200,
        });
        st.push_timestamps(FrameTimestamps {
            capture_us: 26_667,
            encode_done_us: 31_867,
            send_us: 31_967,
            recv_us: 69_467,
            decode_done_us: 72_767,
            present_us: 73_767,
        });
        st.push_timestamps(FrameTimestamps {
            capture_us: 43_333,
            encode_done_us: 48_333,
            send_us: 48_433,
            recv_us: 85_933,
            decode_done_us: 89_133,
            present_us: 122_133,
        });

        let mut snap = sample_snapshot();
        snap.display_fps = Some(30.0);
        snap.report = st.report();
        snap.quic_rtt_ms = Some(15.2);
        snap.ping_min_rtt_ms = Some(6.4);
        // Historical drops (11) with 0 recent drops must NOT latch yellow/red
        snap.frames_dropped = 11;
        snap.seq_gap_dropped = 4;
        snap.recent_frames_dropped = 0;

        let find_color = |rows: &[OsdRow], needle: &str| -> Option<OsdColor> {
            rows.iter().find_map(|r| match r {
                OsdRow::Text(spans) => spans
                    .iter()
                    .find(|sp| sp.text.contains(needle))
                    .map(|sp| sp.color),
                OsdRow::Divider => None,
            })
        };

        let rows = format_osd_lines(&snap);
        assert_eq!(find_color(&rows, "30.0 fps"), Some(OsdColor::Normal));
        assert_eq!(find_color(&rows, "11 (gap 4)"), Some(OsdColor::Normal));
        assert_eq!(find_color(&rows, "15.2 ms"), Some(OsdColor::Warn));
        assert_eq!(find_color(&rows, " 6.4 ms"), Some(OsdColor::Normal));

        // Active drops in the 2s window trigger Warn / Alert
        snap.recent_frames_dropped = 2;
        let rows_warn = format_osd_lines(&snap);
        assert_eq!(find_color(&rows_warn, "11 (gap 4)"), Some(OsdColor::Warn));

        snap.recent_frames_dropped = 5;
        let rows_alert = format_osd_lines(&snap);
        assert_eq!(find_color(&rows_alert, "11 (gap 4)"), Some(OsdColor::Alert));

        // Content-driven active FPS stays neutral; idle is muted
        assert_eq!(classify_fps(Some(12.0), true), OsdColor::Normal);
        assert_eq!(classify_fps(Some(60.0), true), OsdColor::Normal);
        assert_eq!(classify_fps(Some(0.0), false), OsdColor::Muted);
        assert_eq!(classify_stage_p95(45.5, 25.0, 45.0), OsdColor::Alert);
        assert_eq!(classify_stage_p95(37.5, 12.0, 30.0), OsdColor::Alert);
        assert_eq!(classify_stage_p95(5.2, 12.0, 20.0), OsdColor::Normal);
    }

    #[test]
    fn compute_osd_rect_places_top_left_and_downscales_on_tiny_windows() {
        let (x, y, w, h) = compute_osd_rect(2560, 1440, 457, 250);
        assert_eq!((w, h), (457, 250));
        assert!(x >= 6 && y >= 6);
        assert!(x as u32 + w <= 2560);
        assert!(y as u32 + h <= 1440);

        let (tx, ty, tw, th) = compute_osd_rect(320, 240, 457, 250);
        assert!(tx >= 6 && ty >= 6);
        assert!(tw <= 320 && th <= 240);
        assert!(tx as u32 + tw <= 320);
        assert!(ty as u32 + th <= 240);
        assert!(tw > 0 && th > 0);
    }

    #[test]
    fn raster_cache_dirty_flag_skips_redundant_redraws() {
        let mut cache = OsdRasterCache::new();
        let mut snap = sample_snapshot();
        let rows = format_osd_lines(&snap);

        assert!(cache.update(rows.clone(), 1));
        let v1 = cache.version();
        assert_eq!(v1, 1);

        assert!(!cache.update(rows, 1));
        assert_eq!(cache.version(), v1);

        snap.pli_requests = 1;
        let rows2 = format_osd_lines(&snap);
        assert!(cache.update(rows2, 1));
        assert_eq!(cache.version(), 2);

        cache.clear();
        assert_eq!(cache.dimensions(), (0, 0));
        assert!(cache.rgba().is_empty());
    }

    #[test]
    fn osd_sampler_matches_transport_summary_and_expires_idle_window() {
        let mut sampler = OsdSampler::new();
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);

        let r0 = sampler.sample_rates(OsdCounterSample {
            now: t0,
            session_id: 1,
            video_bytes: 100_000,
            udp_rx_bytes: 110_000,
            udp_tx_bytes: 4_000,
            presented_frames: 10,
            frames_dropped: 5,
            pli_requests: 1,
            codec_errors: 0,
        });
        assert!(r0.display_fps.is_none());
        assert_eq!(r0.recent_frames_dropped, 0);

        let r_burst = sampler.sample_rates(OsdCounterSample {
            now: t0 + Duration::from_millis(5),
            session_id: 1,
            video_bytes: 200_000,
            udp_rx_bytes: 210_000,
            udp_tx_bytes: 4_500,
            presented_frames: 11,
            frames_dropped: 7,
            pli_requests: 2,
            codec_errors: 0,
        });
        assert!(r_burst.display_fps.is_none());
        assert_eq!(r_burst.recent_frames_dropped, 0);

        let r1 = sampler.sample_rates(OsdCounterSample {
            now: t1,
            session_id: 1,
            video_bytes: 1_350_000,
            udp_rx_bytes: 1_410_000,
            udp_tx_bytes: 12_000,
            presented_frames: 70,
            frames_dropped: 7,
            pli_requests: 2,
            codec_errors: 0,
        });
        let q_delta = QuicStatsSnapshot {
            udp_rx_bytes: 1_300_000,
            udp_tx_bytes: 8_000,
            ..Default::default()
        };
        let ts = TransportSummary::from_quic(&q_delta, 1_250_000, 1000, 1, 0);
        assert!((r1.video_bitrate_kbps.unwrap() - ts.bitrate_kbps).abs() < 1e-6);
        assert!((r1.display_fps.unwrap() - 60.0).abs() < 1e-6);
        assert!((r1.udp_rx_kbps.unwrap() - 10_400.0).abs() < 1e-6);
        assert!((r1.udp_tx_kbps.unwrap() - 64.0).abs() < 1e-6);
        assert_eq!(r1.recent_frames_dropped, 2);
        assert_eq!(r1.recent_pli_requests, 1);

        let frame_ts = FrameTimestamps {
            capture_us: 10_000,
            encode_done_us: 12_500,
            send_us: 12_500,
            recv_us: 14_000,
            decode_done_us: 16_000,
            present_us: 16_500,
        };
        sampler.record_presented(t0, frame_ts, 0, 0);
        let rep = sampler.latency_report(t1).expect("within 2s window");
        assert!((rep.encode.p50_ms - 2.5).abs() < 1e-6);
        assert!((rep.total.p50_ms - 6.5).abs() < 1e-6);

        // After >2s with no new drops, recent_* decay back to 0 even though cumulative stayed 7
        let t_idle = t1 + Duration::from_millis(2500);
        assert!(sampler.latency_report(t_idle).is_none());
        let r_idle = sampler.sample_rates(OsdCounterSample {
            now: t_idle,
            session_id: 1,
            video_bytes: 1_350_000,
            udp_rx_bytes: 1_410_000,
            udp_tx_bytes: 12_000,
            presented_frames: 70,
            frames_dropped: 7,
            pli_requests: 2,
            codec_errors: 0,
        });
        assert!((r_idle.display_fps.unwrap() - 0.0).abs() < 1e-6);
        assert!((r_idle.video_bitrate_kbps.unwrap() - 0.0).abs() < 1e-6);
        assert_eq!(r_idle.recent_frames_dropped, 0);
        assert_eq!(r_idle.recent_pli_requests, 0);

        let r_reconn = sampler.sample_rates(OsdCounterSample {
            now: t_idle + Duration::from_millis(100),
            session_id: 2,
            video_bytes: 0,
            udp_rx_bytes: 0,
            udp_tx_bytes: 0,
            presented_frames: 0,
            frames_dropped: 0,
            pli_requests: 0,
            codec_errors: 0,
        });
        assert!(r_reconn.display_fps.is_none());
    }

    #[test]
    fn formatted_osd_never_displays_outbound_quic_loss_as_video_loss() {
        let rows = format_osd_lines(&sample_snapshot());
        let joined = join_rows_text(&rows);
        assert!(joined.contains("LOCALDESK OSD (2s)"));
        assert!(joined.contains("[QUIC+TLS]"));
        assert!(joined.contains("[FS]"));
        assert!(joined.contains("[M1/2]"));
        assert!(joined.contains("2560x1440 4:4:4"));
        assert!(joined.contains("QUIC"));
        assert!(joined.contains("Min"));
        assert!(!joined.contains("Ping"));
        assert!(joined.contains("Drop +0/0 (gap 0)"));
        assert!(joined.contains("CUDA-GL (0-copy)"));
        assert!(!joined.to_ascii_lowercase().contains("loss"));
    }

    #[test]
    fn media_drop_summary_shows_recent_total_gap_without_truncating_common_counts() {
        assert_eq!(format_drop_summary(0, 209, 55), "+0/209 (gap 55)");
        assert_eq!(format_drop_summary(12, 9999, 8888), "+12/9999 (g8888)");
        let extreme = format_drop_summary(3, 120_000, 50_000);
        assert!(extreme.chars().count() <= 16);

        let mut snap = sample_snapshot();
        snap.recent_frames_dropped = 0;
        snap.frames_dropped = 209;
        snap.seq_gap_dropped = 55;
        let rows = format_osd_lines(&snap);
        let joined = join_rows_text(&rows);
        assert!(joined.contains("Drop +0/209 (gap 55)"));
        for row in &rows {
            if let OsdRow::Text(spans) = row {
                assert!(row_char_len(spans) <= OSD_FIXED_COLS);
            }
        }

        snap.recent_frames_dropped = 3;
        snap.frames_dropped = 120_000;
        snap.seq_gap_dropped = 50_000;
        for row in &format_osd_lines(&snap) {
            if let OsdRow::Text(spans) = row {
                assert!(row_char_len(spans) <= OSD_FIXED_COLS);
            }
        }
    }

    #[test]
    fn choose_osd_scale_honors_hidpi_ratio_and_4k() {
        assert_eq!(choose_osd_scale(1280, 720, 1280, 720), 1);
        assert_eq!(choose_osd_scale(1920, 1080, 1920, 1080), 1);
        assert_eq!(choose_osd_scale(2560, 1440, 2560, 1440), 1);
        // 1.5x fractional scaling stays 1x (compute_osd_rect keeps crisp 15px native size)
        assert_eq!(choose_osd_scale(1920, 1080, 1280, 720), 1);
        // HiDPI 1.75x / 2x laptop display scales up cleanly
        assert_eq!(choose_osd_scale(2240, 1260, 1280, 720), 2);
        assert_eq!(choose_osd_scale(2560, 1600, 1280, 800), 2);
        assert_eq!(choose_osd_scale(3840, 2160, 3840, 2160), 2);
    }

    #[test]
    fn input_block_banner_and_osd_rows_stay_within_fixed_cols_and_ascii() {
        let banner = format_input_block_banner_rows(
            "UIPI: v2rayN.exe (High IL) > Host (Medium IL) extra_long_suffix",
        );
        assert_eq!(banner.len(), 3);
        let banner_text = join_rows_text(&banner);
        assert!(banner_text.contains("INPUT BLOCKED (WINDOWS UIPI)"));
        assert!(banner_text.contains("UIPI: v2rayN.exe (High IL)"));
        assert!(banner_text.contains("Run Host as Admin (High IL)"));
        for row in &banner {
            if let OsdRow::Text(spans) = row {
                assert!(row_char_len(spans) <= OSD_FIXED_COLS);
                for sp in spans {
                    assert!(sp.text.chars().all(|c| c.is_ascii() && !c.is_ascii_control()));
                }
            }
        }

        let mut snap = sample_snapshot();
        snap.input_block_reason =
            Some("UIPI: v2rayN.exe (High IL) > Host (Medium IL)".to_string());
        let rows = format_osd_lines(&snap);
        let text = join_rows_text(&rows);
        assert!(text.contains("[UIPI BLOCK]"));
        assert!(text.contains("Input  UIPI: v2rayN.exe (High IL)"));
        for row in &rows {
            if let OsdRow::Text(spans) = row {
                assert!(row_char_len(spans) <= OSD_FIXED_COLS);
            }
        }

        let mut cache = OsdRasterCache::new();
        assert!(cache.update(banner, 1));
        let (w, h) = cache.dimensions();
        assert!(w > 0 && h > 0);
        assert_eq!(cache.rgba().len(), (w as usize) * (h as usize) * 4);
    }
}

#[cfg(test)]
#[test]
fn ce_scale_clamped() {
    let mut cache = OsdRasterCache::new();
    assert!(cache.update(vec![OsdRow::Divider], u32::MAX));
    assert_eq!(cache.rgba.len(), (cache.width * cache.height * 4) as usize);
    assert!(!cache.update(vec![OsdRow::Divider], 4));
}

#[cfg(test)]
#[test]
fn pbt_osd_reset() {
    crate::pbt::check(|c| {
        let now = Instant::now();
        let mut s = OsdSampler::new();
        let sample = |now, n| OsdCounterSample {
            now,
            session_id: c.at(0),
            video_bytes: n,
            udp_rx_bytes: n,
            udp_tx_bytes: n,
            presented_frames: n,
            frames_dropped: n,
            pli_requests: n,
            codec_errors: n,
        };
        let n = c.at(1).max(1);
        s.sample_rates(sample(now, n));
        s.record_presented(now, Default::default(), 0, 0);
        let dt = Duration::from_millis(c.at(2) % 4001);
        assert_eq!(
            s.latency_report(now + dt).is_some(),
            dt <= OSD_WINDOW_DURATION
        );
        assert_eq!(s.sample_rates(sample(now + dt, n - 1)), OsdRates::default());
        assert!(s.latency_report(now + dt).is_none());
        let scale = choose_osd_scale(n as u32, c.at(2) as u32, c.at(3) as u32, c.at(4) as u32);
        assert!((1..=2).contains(&scale));
        let mut cache = OsdRasterCache::new();
        assert!(cache.update(vec![OsdRow::Divider], scale));
        assert_eq!(
            cache.rgba().len(),
            (cache.width * cache.height * 4) as usize
        );
        assert!(!cache.update(vec![OsdRow::Divider], scale));
    });
}
