use std::collections::VecDeque;

pub mod quality;
pub use quality::{evaluate_bgra_quality, FineTextCapturer, QualityMetrics};

use anyhow::Result;
use bytes::Bytes;
use localdesk_proto::{
    unix_now_us, FrameTimestamps, InputEvent, PixelFormat, Rect, VideoFrameHeader,
};

/// Uncompressed captured or decoded video frame.
#[derive(Debug, Clone)]
pub struct RawFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub data: Vec<u8>,
    pub dirty_rects: Vec<Rect>,
    pub capture_us: u64,
}

/// Compressed video frame paired with its wire header.
#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub header: VideoFrameHeader,
    pub payload: Bytes,
}

/// Normalized RGBA8888 cursor bitmap and hotspot metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorBitmap {
    pub shape_hash: u64,
    pub width: u32,
    pub height: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub rgba: Vec<u8>,
}

/// Incremental out-of-band cursor state produced by a `ScreenCapturer`.
#[derive(Debug, Clone, PartialEq)]
pub struct CursorUpdate {
    pub pos: Option<(f32, f32)>,
    pub visible: bool,
    pub shape: Option<CursorBitmap>,
}

/// Platform screen capturer abstraction (PipeWire/X11 on Linux, DXGI on Windows).
pub trait ScreenCapturer: Send {
    fn resolution(&self) -> (u32, u32);
    fn next_frame(&mut self) -> Result<Option<RawFrame>>;

    /// Returns and clears any pending out-of-band cursor position/shape update.
    fn take_cursor_update(&mut self) -> Option<CursorUpdate> {
        None
    }

    /// Returns a snapshot of the current cursor state for newly connected viewers.
    fn current_cursor_state(&self) -> Option<CursorUpdate> {
        None
    }

    /// Returns `false` while the capture backend is temporarily unavailable (e.g.,
    /// Wayland Portal session invalidated by lock screen and awaiting recovery).
    fn is_available(&self) -> bool {
        true
    }
}

/// Low-latency video encoder abstraction (NVENC / VA-API / QSV / x264).
pub trait VideoEncoder: Send {
    fn name(&self) -> &'static str;
    fn encode(&mut self, frame: &RawFrame, force_keyframe: bool) -> Result<EncodedPacket>;
}

/// Low-latency video decoder abstraction.
pub trait VideoDecoder: Send {
    fn name(&self) -> &'static str;
    fn decode(&mut self, packet: &EncodedPacket) -> Result<RawFrame>;
}

/// Platform input injector abstraction (`SendInput`, `XTest`, Portal RemoteDesktop).
pub trait InputInjector: Send {
    fn inject(&mut self, event: &InputEvent) -> Result<()>;
    fn release_all(&mut self) -> Result<()>;
}

/// Platform text clipboard abstraction for loop-safe Host synchronization.
pub trait ClipboardBackend: Send {
    fn set_text(&mut self, text: &str) -> Result<()>;
    fn poll_local_change(&mut self) -> Option<String>;
}

/// NTP-style min-RTT clock offset estimator (`host_clock - client_clock` in microseconds).
///
/// Selects the sample with the lowest round-trip time across a sliding window so
/// network jitter spikes never corrupt latency telemetry. Used strictly for HUD/stats,
/// never to alter decode/present scheduling.
#[derive(Debug)]
pub struct ClockOffsetEstimator {
    capacity: usize,
    samples: VecDeque<(u64, i64)>,
}

impl Default for ClockOffsetEstimator {
    fn default() -> Self {
        Self::new(16)
    }
}

impl ClockOffsetEstimator {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            samples: VecDeque::with_capacity(capacity.max(1)),
        }
    }

    /// Records a `Ping`/`Pong` sample (`t1 = client send`, `t2 = host reply`, `t3 = client recv`)
    /// and returns `(best_offset_us, best_rtt_us)`.
    pub fn record_pong(
        &mut self,
        t1_client_us: u64,
        t2_host_us: u64,
        t3_recv_us: u64,
    ) -> (i64, u64) {
        let rtt_us = t3_recv_us.saturating_sub(t1_client_us);
        let midpoint = ((t1_client_us as i128) + (t3_recv_us as i128)) / 2;
        let offset_us = ((t2_host_us as i128) - midpoint)
            .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
        if self.samples.len() == self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back((rtt_us, offset_us));
        self.best().unwrap_or((offset_us, rtt_us))
    }

    /// Returns `(best_offset_us, best_rtt_us)` from the minimum-RTT sample seen so far.
    pub fn best(&self) -> Option<(i64, u64)> {
        self.samples
            .iter()
            .min_by_key(|(rtt, _)| *rtt)
            .map(|&(rtt, off)| (off, rtt))
    }

    pub fn offset_us(&self) -> i64 {
        self.best().map(|(off, _)| off).unwrap_or(0)
    }
}

/// Single-frame latency breakdown derived from `FrameTimestamps`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatencySample {
    pub encode_us: u64,
    pub net_us: u64,
    pub decode_us: u64,
    pub present_stage_us: u64,
    pub total_us: u64,
    pub present_us: u64,
}

impl LatencySample {
    /// Builds a latency sample from a frame's pipeline timestamps assuming zero clock skew.
    pub fn from_timestamps(ts: FrameTimestamps) -> Self {
        Self::from_timestamps_with_offset(ts, 0)
    }

    /// Builds a latency sample subtracting `host_minus_client_us` from Host-side
    /// timestamps (`capture_us`, `send_us`) to remove cross-machine clock skew.
    pub fn from_timestamps_with_offset(ts: FrameTimestamps, host_minus_client_us: i64) -> Self {
        let encode_us = ts.encode_done_us.saturating_sub(ts.capture_us);
        let decode_us = ts.decode_done_us.saturating_sub(ts.recv_us);
        let present_stage_us = ts.present_us.saturating_sub(ts.decode_done_us);
        let send_in_client = shift_host_to_client_us(ts.send_us, host_minus_client_us);
        let capture_in_client = shift_host_to_client_us(ts.capture_us, host_minus_client_us);
        let net_us = ts.recv_us.saturating_sub(send_in_client);
        let total_us = ts.present_us.saturating_sub(capture_in_client);
        Self {
            encode_us,
            net_us,
            decode_us,
            present_stage_us,
            total_us,
            present_us: ts.present_us,
        }
    }
}

fn shift_host_to_client_us(host_us: u64, host_minus_client_us: i64) -> u64 {
    let adjusted = (host_us as i128) - (host_minus_client_us as i128);
    if adjusted <= 0 {
        0
    } else if adjusted >= u64::MAX as i128 {
        u64::MAX
    } else {
        adjusted as u64
    }
}

/// Percentile summary in milliseconds for a single pipeline stage.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StageSummary {
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
}

/// Aggregated pipeline latency and FPS metrics over a sliding window.
#[derive(Debug, Clone, PartialEq)]
pub struct LatencyReport {
    pub sample_count: usize,
    pub fps: f64,
    pub encode: StageSummary,
    pub net: StageSummary,
    pub decode: StageSummary,
    pub present: StageSummary,
    pub total: StageSummary,
    pub jitter: StageSummary,
}

/// Sliding-window latency statistics recorder (default capacity: 120 frames).
#[derive(Debug)]
pub struct LatencyStats {
    capacity: usize,
    samples: VecDeque<LatencySample>,
}

impl Default for LatencyStats {
    fn default() -> Self {
        Self::new(120)
    }
}

impl LatencyStats {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            samples: VecDeque::with_capacity(capacity.max(1)),
        }
    }

    pub fn push_timestamps(&mut self, ts: FrameTimestamps) {
        self.push_sample(LatencySample::from_timestamps(ts));
    }

    pub fn push_timestamps_with_offset(
        &mut self,
        ts: FrameTimestamps,
        host_minus_client_us: i64,
    ) {
        self.push_sample(LatencySample::from_timestamps_with_offset(
            ts,
            host_minus_client_us,
        ));
    }

    pub fn push_sample(&mut self, sample: LatencySample) {
        if self.samples.len() == self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }

    /// Computes P50/P95/P99 latencies (in ms) for each stage, inter-frame jitter, and effective FPS across the window.
    pub fn report(&self) -> Option<LatencyReport> {
        if self.samples.is_empty() {
            return None;
        }

        let encode = summarize_stage(self.samples.iter().map(|s| s.encode_us));
        let net = summarize_stage(self.samples.iter().map(|s| s.net_us));
        let decode = summarize_stage(self.samples.iter().map(|s| s.decode_us));
        let present = summarize_stage(self.samples.iter().map(|s| s.present_stage_us));
        let total = summarize_stage(self.samples.iter().map(|s| s.total_us));

        let jitter = if self.samples.len() >= 3 {
            let mut jitters = Vec::with_capacity(self.samples.len() - 2);
            let mut iter = self.samples.iter();
            let mut prev_ts = iter.next().unwrap().present_us;
            let second_ts = iter.next().unwrap().present_us;
            let mut prev_dt = second_ts.saturating_sub(prev_ts);
            prev_ts = second_ts;
            for s in iter {
                let dt = s.present_us.saturating_sub(prev_ts);
                jitters.push(dt.abs_diff(prev_dt));
                prev_dt = dt;
                prev_ts = s.present_us;
            }
            summarize_stage(jitters.into_iter())
        } else {
            StageSummary::default()
        };

        let fps = if self.samples.len() >= 2 {
            let first = self.samples.front().unwrap().present_us;
            let last = self.samples.back().unwrap().present_us;
            let span_us = last.saturating_sub(first);
            if span_us > 0 {
                ((self.samples.len() - 1) as f64) * 1_000_000.0 / (span_us as f64)
            } else {
                0.0
            }
        } else {
            0.0
        };

        Some(LatencyReport {
            sample_count: self.samples.len(),
            fps,
            encode,
            net,
            decode,
            present,
            total,
            jitter,
        })
    }
}

fn summarize_stage(values: impl Iterator<Item = u64>) -> StageSummary {
    let mut sorted: Vec<u64> = values.collect();
    sorted.sort_unstable();
    StageSummary {
        p50_ms: percentile_ms(&sorted, 0.50),
        p95_ms: percentile_ms(&sorted, 0.95),
        p99_ms: percentile_ms(&sorted, 0.99),
    }
}

fn percentile_ms(sorted: &[u64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted[idx.min(sorted.len() - 1)] as f64 / 1000.0
}

/// Deterministic BGRA frame generator with a moving vertical bar for headless
/// pipeline and codec testing without requiring a display server.
#[derive(Debug)]
pub struct SyntheticCapturer {
    width: u32,
    height: u32,
    seq: u64,
    bar_width: u32,
    base_bgra: Vec<u8>,
}

impl SyntheticCapturer {
    pub fn new(width: u32, height: u32) -> Self {
        let stride = width * 4;
        let mut base_bgra = vec![0u8; (stride * height) as usize];
        for y in 0..height {
            let row_offset = (y * stride) as usize;
            let bg_blue = ((y * 255) / height.max(1)) as u8;
            for x in 0..width {
                let px = row_offset + (x * 4) as usize;
                base_bgra[px] = bg_blue;
                base_bgra[px + 1] = 24;
                base_bgra[px + 2] = 32;
                base_bgra[px + 3] = 255;
            }
        }
        Self {
            width,
            height,
            seq: 0,
            bar_width: (width / 16).max(8),
            base_bgra,
        }
    }
}

impl ScreenCapturer for SyntheticCapturer {
    fn resolution(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        let stride = self.width * 4;
        let mut data = self.base_bgra.clone();
        let bar_x = ((self.seq * 8) as u32) % self.width.max(1);
        let bar_end = (bar_x + self.bar_width).min(self.width);

        for y in 0..self.height {
            let row_offset = (y * stride) as usize;
            for x in bar_x..bar_end {
                let px = row_offset + (x * 4) as usize;
                // Bright green moving bar in BGRA layout
                data[px] = 40;
                data[px + 1] = 240;
                data[px + 2] = 40;
                data[px + 3] = 255;
            }
        }

        let seq = self.seq;
        self.seq += 1;

        Ok(Some(RawFrame {
            seq,
            width: self.width,
            height: self.height,
            stride,
            format: PixelFormat::Bgra,
            data,
            dirty_rects: vec![Rect {
                x: bar_x,
                y: 0,
                w: bar_end.saturating_sub(bar_x),
                h: self.height,
            }],
            capture_us: unix_now_us(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_stats_percentiles_and_window_eviction() {
        let mut stats = LatencyStats::new(100);
        // Push 120 samples; oldest 20 (0..20ms) should be evicted leaving 20..120ms.
        for i in 0..120u64 {
            let base = 1_000_000 + i * 16_667;
            let encode = (i + 1) * 100; // 0.1ms .. 12.0ms
            let net = (i + 1) * 200;
            let decode = (i + 1) * 50;
            let ts = FrameTimestamps {
                capture_us: base,
                encode_done_us: base + encode,
                send_us: base + encode + 10,
                recv_us: base + encode + 10 + net,
                decode_done_us: base + encode + 10 + net + decode,
                present_us: base + encode + 10 + net + decode + 100,
            };
            stats.push_timestamps(ts);
        }

        assert_eq!(stats.len(), 100);
        let report = stats.report().expect("non-empty report");
        assert_eq!(report.sample_count, 100);
        // Remaining encode values are 2.1ms .. 12.0ms; median ~ 7.0ms, p95 ~ 11.5ms
        assert!((report.encode.p50_ms - 7.0).abs() <= 0.2);
        assert!((report.encode.p95_ms - 11.5).abs() <= 0.2);
        assert!((report.net.p50_ms - 14.0).abs() <= 0.4);
        assert!((report.decode.p50_ms - 3.5).abs() <= 0.2);
        assert!(report.fps > 55.0 && report.fps < 65.0);
    }

    #[test]
    fn synthetic_capturer_produces_deterministic_moving_bar() {
        let mut cap = SyntheticCapturer::new(128, 64);
        assert_eq!(cap.resolution(), (128, 64));

        let f0 = cap.next_frame().unwrap().unwrap();
        let f1 = cap.next_frame().unwrap().unwrap();

        assert_eq!(f0.seq, 0);
        assert_eq!(f1.seq, 1);
        assert_eq!(f0.format, PixelFormat::Bgra);
        assert_eq!(f0.data.len(), 128 * 64 * 4);
        assert_ne!(f0.data, f1.data);
        assert_eq!(f0.dirty_rects[0].x, 0);
        assert_eq!(f1.dirty_rects[0].x, 8);
    }

    #[test]
    fn clock_offset_cancels_positive_and_negative_skew_and_rejects_jitter() {
        for skew_us in [970_000i64, -970_000i64] {
            let mut est = ClockOffsetEstimator::new(16);
            // Low-RTT clean sample: true one-way = 1_500us (RTT = 3_000us)
            let t1_clean = 10_000_000u64;
            let t2_clean = ((t1_clean as i64) + 1_500 + skew_us) as u64;
            let t3_clean = t1_clean + 3_000;
            let (off1, rtt1) = est.record_pong(t1_clean, t2_clean, t3_clean);
            assert_eq!(rtt1, 3_000);
            assert!((off1 - skew_us).abs() <= 1);

            // Asymmetric jitter spike (forward 40ms, return 2ms, RTT = 42ms) should NOT replace min-RTT.
            let t1_jit = 11_000_000u64;
            let t2_jit = ((t1_jit as i64) + 40_000 + skew_us) as u64;
            let t3_jit = t1_jit + 42_000;
            let (off2, rtt2) = est.record_pong(t1_jit, t2_jit, t3_jit);
            assert_eq!(rtt2, 3_000);
            assert_eq!(off2, off1);

            let capture_client = 20_000_000u64;
            let ts = FrameTimestamps {
                capture_us: ((capture_client as i64) + skew_us) as u64,
                encode_done_us: ((capture_client as i64) + 6_000 + skew_us) as u64,
                send_us: ((capture_client as i64) + 6_100 + skew_us) as u64,
                recv_us: capture_client + 6_100 + 1_500,
                decode_done_us: capture_client + 6_100 + 1_500 + 2_500,
                present_us: capture_client + 6_100 + 1_500 + 2_500 + 200,
            };
            let sample = LatencySample::from_timestamps_with_offset(ts, off2);
            assert_eq!(sample.encode_us, 6_000);
            assert_eq!(sample.net_us, 1_500);
            assert_eq!(sample.decode_us, 2_500);
            assert_eq!(sample.present_stage_us, 200);
            assert_eq!(sample.total_us, 10_300);
        }
    }

    #[test]
    fn latency_stats_computes_present_p99_and_inter_frame_jitter() {
        let mut stats = LatencyStats::new(16);
        // Presentation timestamps: 0, 16ms, 34ms (+2ms jitter), 50ms (+2ms jitter), 70ms (+4ms jitter)
        let present_offsets_us = [0u64, 16_000, 34_000, 50_000, 70_000];
        for (i, &p_off) in present_offsets_us.iter().enumerate() {
            let present_us = 1_000_000 + p_off;
            let decode_done_us = present_us - ((i as u64 + 1) * 500); // 0.5ms .. 2.5ms
            let recv_us = decode_done_us - 1_000;
            let send_us = recv_us - 500;
            let encode_done_us = send_us;
            let capture_us = encode_done_us - 2_000;
            stats.push_timestamps(FrameTimestamps {
                capture_us,
                encode_done_us,
                send_us,
                recv_us,
                decode_done_us,
                present_us,
            });
        }

        let report = stats.report().expect("report");
        assert!((report.present.p50_ms - 1.5).abs() < 1e-6);
        assert!((report.present.p99_ms - 2.5).abs() < 1e-6);
        // Intervals: [16, 18, 16, 20] ms -> jitter deltas: [2.0, 2.0, 4.0] ms
        assert!((report.jitter.p50_ms - 2.0).abs() < 1e-6);
        assert!((report.jitter.p99_ms - 4.0).abs() < 1e-6);

        stats.clear();
        assert!(stats.is_empty());
        assert!(stats.report().is_none());
    }
}
