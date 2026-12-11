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

/// Platform screen capturer abstraction (PipeWire/X11 on Linux, DXGI on Windows).
pub trait ScreenCapturer: Send {
    fn resolution(&self) -> (u32, u32);
    fn next_frame(&mut self) -> Result<Option<RawFrame>>;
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

/// Single-frame latency breakdown derived from `FrameTimestamps`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatencySample {
    pub encode_us: u64,
    pub net_us: u64,
    pub decode_us: u64,
    pub total_us: u64,
    pub present_us: u64,
}

impl LatencySample {
    /// Builds a latency sample from a frame's pipeline timestamps using saturating
    /// subtraction to tolerate minor cross-clock skew.
    pub fn from_timestamps(ts: FrameTimestamps) -> Self {
        let encode_us = ts.encode_done_us.saturating_sub(ts.capture_us);
        let net_us = ts.recv_us.saturating_sub(ts.send_us);
        let decode_us = ts.decode_done_us.saturating_sub(ts.recv_us);
        let total_us = ts.present_us.saturating_sub(ts.capture_us);
        Self {
            encode_us,
            net_us,
            decode_us,
            total_us,
            present_us: ts.present_us,
        }
    }
}

/// Percentile summary in milliseconds for a single pipeline stage.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StageSummary {
    pub p50_ms: f64,
    pub p95_ms: f64,
}

/// Aggregated pipeline latency and FPS metrics over a sliding window.
#[derive(Debug, Clone, PartialEq)]
pub struct LatencyReport {
    pub sample_count: usize,
    pub fps: f64,
    pub encode: StageSummary,
    pub net: StageSummary,
    pub decode: StageSummary,
    pub total: StageSummary,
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

    /// Computes P50/P95 latencies (in ms) for each stage and effective FPS across the window.
    pub fn report(&self) -> Option<LatencyReport> {
        if self.samples.is_empty() {
            return None;
        }

        let encode = summarize_stage(self.samples.iter().map(|s| s.encode_us));
        let net = summarize_stage(self.samples.iter().map(|s| s.net_us));
        let decode = summarize_stage(self.samples.iter().map(|s| s.decode_us));
        let total = summarize_stage(self.samples.iter().map(|s| s.total_us));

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
            total,
        })
    }
}

fn summarize_stage(values: impl Iterator<Item = u64>) -> StageSummary {
    let mut sorted: Vec<u64> = values.collect();
    sorted.sort_unstable();
    StageSummary {
        p50_ms: percentile_ms(&sorted, 0.50),
        p95_ms: percentile_ms(&sorted, 0.95),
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
}
