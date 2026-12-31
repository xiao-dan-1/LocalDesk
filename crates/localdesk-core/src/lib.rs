use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::Arc;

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

mod d3d11;
pub use d3d11::BorrowedD3d11Texture;
#[cfg(any(windows, test))]
pub use d3d11::D3d11Input;

/// Exclusive staging storage, frozen into a shared immutable surface at publication.
pub trait PinnedFrameBuffer: Send {
    /// Exactly the byte count requested from the pool, including row padding.
    fn as_mut_slice(&mut self) -> &mut [u8];
    fn into_surface(self: Box<Self>) -> Arc<dyn GpuCaptureSurface>;
}

/// Optional capture destination. Exhaustion or allocation failure selects CPU storage.
pub trait PinnedFramePool: Send + Sync {
    fn acquire(&self, bytes: usize) -> Option<Box<dyn PinnedFrameBuffer>>;
}

/// Opaque GPU texture or host staging surface.
pub trait GpuCaptureSurface: Send + Sync + std::fmt::Debug {
    /// Borrow the staging allocation. Published pinned pixels must remain
    /// immutable for the lifetime of this surface, including cached IDR reuse.
    fn pinned_bgra(&self) -> Option<&[u8]> {
        None
    }

    /// Monotonic generation ID incremented whenever the backing GPU device is recreated.
    fn device_generation(&self) -> u64;

    #[cfg(windows)]
    fn d3d11_input(&self) -> Option<D3d11Input> {
        None
    }

    /// Returns a newly `AddRef`'d raw `ID3D11Device*` whose single COM reference is
    /// transferred to FFmpeg (`AVD3D11VADeviceContext`), which releases it on teardown.
    fn addref_d3d11_device(&self) -> Option<*mut c_void> {
        None
    }

    /// GPU-to-GPU copy from this captured texture into an FFmpeg D3D11 destination texture
    /// and subresource index on the same D3D11 device.
    fn copy_to_d3d11_texture(&self, _dst: BorrowedD3d11Texture<'_>) -> Result<()> {
        anyhow::bail!("surface does not support D3D11 texture copy")
    }

    /// Fallback GPU-to-CPU readback returning tightly packed BGRA bytes (`width * height * 4`).
    fn download_bgra(&self) -> Result<Vec<u8>>;
}

/// Captured video frame backed by a GPU texture or pinned host allocation.
#[derive(Debug, Clone)]
pub struct GpuRawFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub dirty_rects: Vec<Rect>,
    pub capture_us: u64,
    pub surface: Arc<dyn GpuCaptureSurface>,
}

impl GpuRawFrame {
    /// Downloads the GPU texture into a CPU `RawFrame` for software/upload fallback encoding.
    pub fn to_cpu_raw_frame(&self) -> Result<RawFrame> {
        let data = self.surface.download_bgra()?;
        Ok(RawFrame {
            seq: self.seq,
            width: self.width,
            height: self.height,
            stride: self.stride,
            format: self.format,
            data,
            dirty_rects: self.dirty_rects.clone(),
            capture_us: self.capture_us,
        })
    }
}

/// Captured video frame emitted by [`ScreenCapturer::next_captured_frame`].
#[derive(Debug, Clone)]
pub enum CapturedFrame {
    Cpu(RawFrame),
    Gpu(GpuRawFrame),
}

impl From<RawFrame> for CapturedFrame {
    fn from(raw: RawFrame) -> Self {
        Self::Cpu(raw)
    }
}

impl CapturedFrame {
    pub fn seq(&self) -> u64 {
        match self {
            Self::Cpu(f) => f.seq,
            Self::Gpu(f) => f.seq,
        }
    }

    pub fn set_seq(&mut self, seq: u64) {
        match self {
            Self::Cpu(f) => f.seq = seq,
            Self::Gpu(f) => f.seq = seq,
        }
    }

    pub fn width(&self) -> u32 {
        match self {
            Self::Cpu(f) => f.width,
            Self::Gpu(f) => f.width,
        }
    }

    pub fn height(&self) -> u32 {
        match self {
            Self::Cpu(f) => f.height,
            Self::Gpu(f) => f.height,
        }
    }

    pub fn capture_us(&self) -> u64 {
        match self {
            Self::Cpu(f) => f.capture_us,
            Self::Gpu(f) => f.capture_us,
        }
    }

    pub fn set_capture_us(&mut self, capture_us: u64) {
        match self {
            Self::Cpu(f) => f.capture_us = capture_us,
            Self::Gpu(f) => f.capture_us = capture_us,
        }
    }

    pub fn into_recyclable_buffer(self) -> Option<Vec<u8>> {
        match self {
            Self::Cpu(f) => Some(f.data),
            Self::Gpu(_) => None,
        }
    }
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

/// Invert the Viewer's `pixel / extent` input coordinates. At a different
/// resolution use the nearest pixel, keeping the far edge inside the surface.
pub fn input_pixel(position: f32, extent: u32) -> u32 {
    if !position.is_finite() {
        return 0;
    }
    let pixel = (position.clamp(0.0, 1.0) * extent as f32).round() as u32;
    pixel.min(extent.saturating_sub(1))
}

/// Incremental out-of-band cursor state produced by a `ScreenCapturer`.
#[derive(Debug, Clone, PartialEq)]
pub struct CursorUpdate {
    pub pos: Option<(f32, f32)>,
    pub visible: bool,
    pub shape: Option<CursorBitmap>,
}

/// High-level availability/health state reported by a [`ScreenCapturer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CaptureAvailabilityState {
    Ready = 0,
    Locked = 1,
    PortalNotReady = 2,
    ConsentRequired = 3,
}

impl CaptureAvailabilityState {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Ready,
            1 => Self::Locked,
            2 => Self::PortalNotReady,
            3 => Self::ConsentRequired,
            _ => Self::PortalNotReady,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Locked => "locked",
            Self::PortalNotReady => "portal_not_ready",
            Self::ConsentRequired => "consent_required",
        }
    }
}

/// Monitor descriptor returned by [`ScreenCapturer::monitors`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureMonitor {
    pub index: usize,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
}

#[derive(Debug)]
pub struct ResolutionMatchOutcome {
    pub applied: bool,
    pub width: u32,
    pub height: u32,
    pub reason: String,
}

/// Interrupt a blocking frame wait to service control work. A wake just before
/// the wait must also be observed. Multiple pending notifications may coalesce.
pub trait CaptureWake: Send + Sync {
    fn wake(&self);
}

/// Platform screen capturer abstraction (PipeWire/X11 on Linux, DXGI on Windows).
pub trait ScreenCapturer: Send {
    fn capture_waker(&self) -> Option<Arc<dyn CaptureWake>> {
        None
    }

    fn set_pinned_frame_pool(&mut self, _pool: Option<Arc<dyn PinnedFramePool>>) {}

    fn supports_resolution_match(&self) -> bool {
        false
    }

    fn match_resolution(&mut self, _width: u32, _height: u32) -> Result<ResolutionMatchOutcome> {
        let (width, height) = self.resolution();
        Ok(ResolutionMatchOutcome {
            applied: false,
            width,
            height,
            reason: "unsupported on this platform".into(),
        })
    }

    fn restore_resolution(&mut self) -> Result<bool> {
        Ok(false)
    }

    fn resolution(&self) -> (u32, u32);
    fn next_frame(&mut self) -> Result<Option<RawFrame>>;

    /// Captures the next frame, preserving GPU residency when supported by the backend.
    fn next_captured_frame(&mut self) -> Result<Option<CapturedFrame>> {
        self.next_frame().map(|opt| opt.map(CapturedFrame::Cpu))
    }

    /// Lists available capture monitors and returns `(monitors, active_index)`.
    fn monitors(&self) -> (Vec<CaptureMonitor>, usize) {
        let (width, height) = self.resolution();
        (
            vec![CaptureMonitor {
                index: 0,
                name: "Display 1".to_string(),
                width,
                height,
                is_primary: true,
            }],
            0,
        )
    }

    /// Switches live capture to monitor `index`. Returns `Ok(true)` if the active
    /// monitor changed, or `Ok(false)` if already on `index` or unsupported.
    fn switch_monitor(&mut self, _index: usize) -> Result<bool> {
        Ok(false)
    }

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

    /// Returns the detailed availability state of this capture backend.
    fn availability_state(&self) -> CaptureAvailabilityState {
        if self.is_available() {
            CaptureAvailabilityState::Ready
        } else {
            CaptureAvailabilityState::Locked
        }
    }

    /// Returns a previously emitted frame's backing buffer to the capturer for reuse,
    /// avoiding per-frame heap allocation / zero-page-fault churn.
    fn recycle_frame_buffer(&mut self, _buf: Vec<u8>) {}

    /// Returns `true` when the capturer paces frame emission to the configured target FPS
    /// internally so the host encode loop should not add a second pre-capture sleep.
    fn is_self_paced(&self) -> bool {
        false
    }

    /// Activates or suspends frame capture when no active Viewer needs frames.
    fn set_capture_active(&mut self, _active: bool) -> Result<()> {
        Ok(())
    }
}

fn take_recycled(pool: &mut Vec<Vec<u8>>, min_cap: usize) -> Option<Vec<u8>> {
    let pos = pool.iter().rposition(|b| b.capacity() >= min_cap)?;
    Some(pool.swap_remove(pos))
}

/// Returns an empty buffer for callers that append pixels.
pub fn pop_recycled_frame_buffer(pool: &mut Vec<Vec<u8>>, min_cap: usize) -> Option<Vec<u8>> {
    let mut buf = take_recycled(pool, min_cap)?;
    buf.clear();
    Some(buf)
}

/// Returns initialized bytes for in-place writers. Reused pixels must be overwritten.
pub fn take_frame_buffer(pool: &mut Vec<Vec<u8>>, len: usize) -> Vec<u8> {
    let mut buf = take_recycled(pool, len).unwrap_or_default();
    buf.resize(len, 0);
    buf
}

pub fn push_recycled_frame_buffer(pool: &mut Vec<Vec<u8>>, buf: Vec<u8>, max_entries: usize) {
    if buf.capacity() > 0 && pool.len() < max_entries {
        pool.push(buf);
    }
}

/// Low-latency video encoder abstraction (NVENC / VA-API / QSV / x264).
pub trait VideoEncoder: Send {
    /// True only if the active backend can change bitrate without requesting an IDR.
    fn supports_idr_free_reconfig(&self) -> bool {
        false
    }

    fn name(&self) -> &'static str;
    fn encode(&mut self, frame: &RawFrame, force_keyframe: bool) -> Result<EncodedPacket>;
    fn encode_captured(
        &mut self,
        frame: &CapturedFrame,
        force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        match frame {
            CapturedFrame::Cpu(raw) => self.encode(raw, force_keyframe),
            CapturedFrame::Gpu(gpu) => {
                let raw = gpu.to_cpu_raw_frame()?;
                self.encode(&raw, force_keyframe)
            }
        }
    }
    fn set_bitrate_kbps(&mut self, _bitrate_kbps: u32) {}
}

/// A sample of the local video sender, before consuming a reference picture.
/// A pending write is local backpressure, not a QUIC delivery acknowledgement.
#[derive(Default, Debug, Copy, Clone)]
pub struct EncodePressure {
    pub pending_us: u64,
    pub queued: usize,
    pub rtt_rise_us: u64,
    pub recent_bytes: usize,
    pub target_kbps: u32,
}
impl EncodePressure {
    pub fn defer(&self, key: bool, capacity: usize) -> bool {
        if key || self.pending_us == 0 {
            return false;
        }
        // Preserve the original hard stop independently of rate and RTT measurements.
        if capacity == 0 && self.pending_us >= 25_000 {
            return true;
        }
        if self.pending_us < 4_000 || self.rtt_rise_us < 6_000 || self.target_kbps == 0 {
            return false;
        }
        // Estimate one picture's serialization time at the published ABR rate.
        let send_us = (self.recent_bytes as u64).saturating_mul(8000) / u64::from(self.target_kbps);
        (self.queued > 0 || self.pending_us >= 8_000)
            && self.pending_us.saturating_add(send_us.min(20_000)) >= 16_000
    }
}

#[cfg(test)]
#[test]
fn rising_send_queue_preserves_keys_and_ignores_idle_rtt() {
    let p = EncodePressure {
        pending_us: 5_000,
        queued: 1,
        rtt_rise_us: 9_000,
        recent_bytes: 24_000,
        target_kbps: 12_000,
    };
    assert!(p.defer(false, 1));
    assert!(!p.defer(true, 1));
    assert!(!EncodePressure { pending_us: 0, ..p }.defer(false, 1));
    assert!(!EncodePressure {
        rtt_rise_us: 0,
        ..p
    }
    .defer(false, 1));
    assert!(!EncodePressure {
        recent_bytes: 200,
        ..p
    }
    .defer(false, 1));
    let stalled = EncodePressure {
        pending_us: 25_000,
        ..Default::default()
    };
    assert!(stalled.defer(false, 0));
    assert!(!stalled.defer(true, 0));
}

/// Configured frame rate and actual duration of one ABR sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbrCadence {
    pub max_fps: u32,
    pub interval_us: u64,
}

/// One interval snapshot fed into [`AbrController`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AbrSample {
    /// Measured QUIC transmit rate for this interval, including protocol overhead.
    pub measured_kbps: u32,
    /// Published encoder cap, when the host can defer controller decisions.
    pub applied_kbps: Option<u32>,
    pub rtt_us: u64,
    pub min_rtt_us: u64,
    pub sent_packets: u64,
    pub lost_packets: u64,
    pub congestion_events: u64,
    pub queue_backpressure: u64,
    pub send_dropped: u64,
    pub active_frames: u64,
    pub cadence: Option<AbrCadence>,
}

#[derive(Clone, Copy, PartialEq, PartialOrd)]
struct NominalKbps(u32);

struct EffectiveKbps(u32);

impl AbrSample {
    /// Scale a fixed per-frame budget to the observed cadence. The 40% floor
    /// keeps sparse cursor or typing updates from qualifying as a busy stream.
    pub fn effective_budget_kbps(&self, nominal_kbps: u32) -> u32 {
        self.effective_budget(NominalKbps(nominal_kbps)).0
    }

    fn effective_budget(&self, cap: NominalKbps) -> EffectiveKbps {
        let Some(AbrCadence { max_fps, interval_us }) = self.cadence else {
            return EffectiveKbps(cap.0);
        };
        if max_fps == 0 || interval_us == 0 {
            return EffectiveKbps(cap.0);
        }
        let cadence_basis_points = u128::from(self.active_frames) * 10_000 * 1_000_000
            / (u128::from(max_fps) * u128::from(interval_us));
        let scale = cadence_basis_points.clamp(4_000, 10_000);
        EffectiveKbps((u128::from(cap.0) * scale / 10_000) as u32)
    }

    fn meets_minimum_utilization(&self, kbps: u32) -> bool {
        u64::from(self.measured_kbps) * 100 >= u64::from(kbps) * 55
    }

    // During sparse updates a blocked send can inflate RTT without saturating the encoder cap.
    fn local_rate_utilized(&self, cap: NominalKbps) -> bool {
        self.meets_minimum_utilization(cap.0)
    }

    // A blocked encoder cannot fill a nominal full-fps budget. Count skipped
    // opportunities only as evidence of demand, never as delivered traffic.
    // Require near-full cadence AND useful bytes per delivered picture, so
    // sparse VFR and stalled writers cannot masquerade as saturation.
    fn pressure_limited(&self, cap: NominalKbps) -> bool {
        let Some(AbrCadence { max_fps, interval_us }) = self.cadence else {
            return false;
        };
        let expected = u128::from(max_fps) * u128::from(interval_us);
        let offered = self.active_frames.saturating_add(self.queue_backpressure);
        expected > 0
            && self.active_frames >= 3
            && self.queue_backpressure >= 5
            && u128::from(offered) * 1_000_000 * 10 >= expected * 9
            && self.meets_minimum_utilization(self.effective_budget(cap).0)
    }

    fn recovery_utilized(&self, budget: EffectiveKbps) -> bool {
        self.meets_minimum_utilization(budget.0)
    }
}

/// Bitrate adjustment emitted by [`AbrController`] when hysteresis threshold is met.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbrDecision {
    pub old_bitrate_kbps: u32,
    pub new_bitrate_kbps: u32,
    pub reason: &'static str,
}

/// Publication policy for one ABR sample. Only encoder spacing can
/// defer an otherwise justified cut, and only while congestion persists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbrAdmission {
    Publish,
    Defer,
    Reject,
}

/// Fast-drop / slow-ramp congestion controller driven by QUIC path stats & queue backpressure.
#[derive(Debug, Clone)]
pub struct AbrController {
    max_bitrate_kbps: u32,
    min_bitrate_kbps: u32,
    current_bitrate_kbps: u32,
    clean_ticks: u32,
    cooldown_ticks: u32,
    recovery_ready: bool,
    deferred_recovery: Option<u32>,
    spaced_severe_ticks: u8,
    congested_at_floor: bool,
    rtt_streak: u32,
    bp_streak: u8,
    prior_pressure: bool,
    cong_streak: u8,
    win_cur_min_rtt_us: Option<u64>,
    win_prev_min_rtt_us: Option<u64>,
    win_ticks: u32,
}

impl AbrController {
    pub fn new(max_bitrate_kbps: u32) -> Self {
        let max = max_bitrate_kbps.max(500);
        let min = if max < 2000 {
            (max / 4).max(250).min(max)
        } else {
            (max / 8).clamp(800, 2000).min(max)
        };
        Self {
            max_bitrate_kbps: max,
            min_bitrate_kbps: min,
            current_bitrate_kbps: max,
            clean_ticks: 0,
            cooldown_ticks: 0,
            recovery_ready: false,
            deferred_recovery: None,
            spaced_severe_ticks: 0,
            congested_at_floor: false,
            rtt_streak: 0,
            bp_streak: 0,
            prior_pressure: false,
            cong_streak: 0,
            win_cur_min_rtt_us: None,
            win_prev_min_rtt_us: None,
            win_ticks: 0,
        }
    }

    pub fn current_bitrate_kbps(&self) -> u32 {
        self.current_bitrate_kbps
    }

    pub fn max_bitrate_kbps(&self) -> u32 {
        self.max_bitrate_kbps
    }

    pub fn min_bitrate_kbps(&self) -> u32 {
        self.min_bitrate_kbps
    }

    /// The latest sample permits a previously deferred increase, even at the bitrate cap.
    pub fn recovery_ready(&self) -> bool {
        self.recovery_ready
    }

    /// A rate-limited encoder may still be above the floor when no further
    /// controller decrease is possible. Only retry on fresh congestion.
    pub fn congested_at_floor(&self) -> bool {
        self.congested_at_floor
    }

    /// Encoder-specific deferrals do not carry across a backend change.
    /// Preserve the published rate and network congestion history.
    pub fn discard_deferred_steps(&mut self) {
        self.deferred_recovery = None;
        self.spaced_severe_ticks = 0;
        self.prior_pressure = false;
        self.clean_ticks = 0;
    }

    fn severe_cut(&self, kbps: u32) -> u32 {
        ((f64::from(kbps) * 0.70).round() as u32).max(self.min_bitrate_kbps)
    }

    pub fn update(&mut self, sample: AbrSample) -> Option<AbrDecision> {
        self.update_with_policy(sample, |_| AbrAdmission::Publish)
    }

    /// Ingest every sample, but only change the rate when the encoder policy
    /// accepts the proposal. A rejected reduction must never compound. A
    /// deferred increase can accumulate clean steps, but cannot fund a cut.
    /// The policy checks this tick's step against the published rate. Only
    /// consecutive severe ticks deferred by spacing can compound at publish.
    pub fn update_with_policy(
        &mut self,
        sample: AbrSample,
        admit_step: impl FnOnce(u32) -> AbrAdmission,
    ) -> Option<AbrDecision> {
        self.recovery_ready = false;
        self.congested_at_floor = false;
        let loss_rate = if sample.sent_packets >= 10 {
            sample.lost_packets as f64 / sample.sent_packets as f64
        } else {
            0.0
        };

        // Only adjacent events corroborate each other. Even idle keepalives
        // consume the prior sample. One blocked interval can be a Wi-Fi stall.
        let pressure = sample.pressure_limited(NominalKbps(self.current_bitrate_kbps));
        let pressure_limited = std::mem::replace(&mut self.prior_pressure, pressure) && pressure;
        let previous_cong = std::mem::take(&mut self.cong_streak);
        let spaced = std::mem::take(&mut self.spaced_severe_ticks);

        // Ignore idle keepalive RTT noise (e.g. Wi-Fi 802.11 power-save wakeups).
        if sample.active_frames == 0
            && sample.lost_packets == 0
            && sample.congestion_events == 0
            && sample.queue_backpressure == 0
            && sample.send_dropped == 0
        {
            return None;
        }

        // Track a sliding 60-tick (~30s+30s) active baseline RTT so long-lived sessions
        // whose path baseline shifts (e.g. 2.7ms -> 14ms) do not stay anchored forever to
        // a stale lifetime min_rtt.
        if sample.rtt_us > 0 {
            self.win_cur_min_rtt_us = Some(match self.win_cur_min_rtt_us {
                Some(cur_min) => cur_min.min(sample.rtt_us),
                None => sample.rtt_us,
            });
            self.win_ticks += 1;
            if self.win_ticks >= 60 {
                self.win_prev_min_rtt_us = self.win_cur_min_rtt_us;
                self.win_cur_min_rtt_us = Some(sample.rtt_us);
                self.win_ticks = 0;
            }
        }
        let baseline_rtt_us = match (self.win_cur_min_rtt_us, self.win_prev_min_rtt_us) {
            (Some(a), Some(b)) => a.min(b).max(sample.min_rtt_us),
            (Some(a), None) => a.max(sample.min_rtt_us),
            (None, _) => sample.min_rtt_us,
        };
        let rtt_inflation_us = if baseline_rtt_us > 0 {
            sample.rtt_us.saturating_sub(baseline_rtt_us)
        } else {
            0
        };

        if sample.congestion_events == 1
            && loss_rate < 0.005
            && sample.queue_backpressure == 0
            && sample.send_dropped == 0
            && rtt_inflation_us < 20_000
            && previous_cong == 0
        {
            self.cong_streak = 1;
            self.clean_ticks = 0;
            self.rtt_streak = 0;
            self.bp_streak = 0;
            return None;
        }

        let current = self.current_bitrate_kbps;
        let nominal = NominalKbps(current);
        let applied = sample.applied_kbps.map(NominalKbps).unwrap_or(nominal);
        let local_rate_utilized = sample.local_rate_utilized(nominal);
        let network_severe = loss_rate >= 0.02
            || sample.congestion_events >= 2
            || sample.send_dropped > 0;
        let local_severe = local_rate_utilized
            && (sample.queue_backpressure >= 5
                || (sample.active_frames >= 3 && rtt_inflation_us >= 45_000)
                || (sample.queue_backpressure >= 2 && rtt_inflation_us >= 25_000));
        let severe = network_severe || local_severe || pressure_limited;
        let (target, reason) = if severe {
            self.clean_ticks = 0;
            // Give a confirmed bottleneck four seconds to drain before earning
            // another probe. An isolated loss still recovers on the fast path.
            self.cooldown_ticks = self.cooldown_ticks.max(if pressure_limited { 8 } else { 2 });
            self.rtt_streak = 0;
            self.bp_streak = 0;
            // Under continuous demand the measured send rate estimates the
            // bottleneck. Leave headroom for jitter and avoid multiplying a
            // fresh capacity estimate by old, deferred FFmpeg reductions.
            let next = if pressure_limited {
                let sustainable = u64::from(sample.measured_kbps) * 9 / 10;
                (sustainable.min(u64::from(current) * 85 / 100) as u32).max(self.min_bitrate_kbps)
            } else {
                self.severe_cut(current)
            };
            (next, "severe_congestion")
        } else if loss_rate >= 0.005
            || sample.congestion_events >= 1
            || (local_rate_utilized && sample.queue_backpressure >= 4)
        {
            self.clean_ticks = 0;
            self.cooldown_ticks = self.cooldown_ticks.max(1);
            self.rtt_streak = 0;
            self.bp_streak = 0;
            let next = ((f64::from(current) * 0.85).round() as u32).max(self.min_bitrate_kbps);
            (next, "mild_congestion")
        } else if local_rate_utilized && sample.queue_backpressure >= 2 {
            self.bp_streak = self.bp_streak.saturating_add(1);
            self.rtt_streak = 0;
            self.clean_ticks = 0;
            if self.bp_streak >= 2 {
                self.cooldown_ticks = self.cooldown_ticks.max(1);
                self.bp_streak = 0;
                let next = ((f64::from(current) * 0.85).round() as u32).max(self.min_bitrate_kbps);
                (next, "mild_congestion")
            } else {
                return None;
            }
        } else if local_rate_utilized && sample.active_frames >= 3 && rtt_inflation_us >= 20_000 {
            self.clean_ticks = 0;
            self.bp_streak = 0;
            self.rtt_streak = self.rtt_streak.saturating_add(1);
            if self.rtt_streak >= 2 {
                self.cooldown_ticks = self.cooldown_ticks.max(1);
                let next = ((f64::from(current) * 0.85).round() as u32).max(self.min_bitrate_kbps);
                (next, "mild_congestion")
            } else {
                return None;
            }
        } else if sample.active_frames >= 3
            && sample.lost_packets == 0
            && sample.congestion_events == 0
            && sample.queue_backpressure == 0
            && sample.send_dropped == 0
            && rtt_inflation_us < 15_000
            // A quiet desktop doesn't establish that a higher rate is sustainable.
            && sample.recovery_utilized(sample.effective_budget(applied))
        {
            self.rtt_streak = 0;
            self.bp_streak = 0;
            if self.cooldown_ticks > 0 {
                self.cooldown_ticks -= 1;
                return None;
            }
            let earned = self.deferred_recovery.unwrap_or(current);
            // A deferred step can exceed the applied cap. Recheck it on a
            // clean, utilized sample, but require evidence to earn another.
            let utilized = sample.recovery_utilized(sample.effective_budget(NominalKbps(earned)));
            self.clean_ticks = if utilized {
                self.clean_ticks.saturating_add(1)
            } else {
                0
            };
            self.recovery_ready = earned > applied.0 || self.clean_ticks >= 4;
            if self.clean_ticks >= 4
                && (self.clean_ticks - 4).is_multiple_of(2)
                && earned < self.max_bitrate_kbps
            {
                let step = 1000u32
                    .max(earned / 5)
                    .max((self.max_bitrate_kbps - earned) / 3);
                (
                    earned.saturating_add(step).min(self.max_bitrate_kbps),
                    "recovery",
                )
            } else if self.deferred_recovery.is_some() {
                (earned, "deferred_recovery")
            } else {
                return None;
            }
        } else {
            self.clean_ticks = 0;
            self.rtt_streak = 0;
            self.bp_streak = 0;
            return None;
        };

        self.deferred_recovery = None;
        self.congested_at_floor = current == self.min_bitrate_kbps && target == current;
        let min_delta = 250u32.min((current / 10).max(50));
        if target != current
            && (target == self.min_bitrate_kbps
                || target == self.max_bitrate_kbps
                || current.abs_diff(target) >= min_delta)
        {
            match admit_step(target) {
                AbrAdmission::Reject => return None,
                AbrAdmission::Defer => {
                    if severe {
                        self.spaced_severe_ticks = spaced.saturating_add(1);
                    } else if target > current {
                        self.deferred_recovery = Some(target);
                    }
                    return None;
                }
                AbrAdmission::Publish => {}
            }
            let mut published = target;
            if severe && !pressure_limited {
                for _ in 0..spaced {
                    published = self.severe_cut(published);
                    if published == self.min_bitrate_kbps {
                        break;
                    }
                }
            }
            self.current_bitrate_kbps = published;
            Some(AbrDecision {
                old_bitrate_kbps: current,
                new_bitrate_kbps: published,
                reason,
            })
        } else {
            None
        }
    }
}

/// Low-latency video decoder abstraction.
pub trait VideoDecoder: Send {
    fn name(&self) -> &'static str;
    fn decode(&mut self, packet: &EncodedPacket) -> Result<RawFrame>;
}

/// Reported input injection availability status (e.g., Windows UIPI or Secure Desktop).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InputBlockStatus {
    pub blocked: bool,
    pub reason: String,
}

/// Platform input injector abstraction (`SendInput`, `XTest`, Portal RemoteDesktop).
pub trait InputInjector: Send {
    fn inject(&mut self, event: &InputEvent) -> Result<()>;
    fn release_all(&mut self) -> Result<()>;

    fn poll_input_block_status(&mut self) -> InputBlockStatus {
        InputBlockStatus::default()
    }
}

/// Platform clipboard abstraction for loop-safe Host synchronization (text + optional PNG images).
pub trait ClipboardBackend: Send {
    fn set_text(&mut self, text: &str) -> Result<()>;
    fn poll_local_change(&mut self) -> Option<String>;

    fn set_image_png(&mut self, _png: &[u8]) -> Result<()> {
        Ok(())
    }

    fn poll_local_image_png(&mut self) -> Option<Vec<u8>> {
        None
    }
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
    // Quarantine even low-RTT outliers until the step is confirmed.
    pending_step: Vec<(u64, i64)>,
}

impl Default for ClockOffsetEstimator {
    fn default() -> Self {
        // Three minutes at one ping per second.
        Self::new(180)
    }
}

impl ClockOffsetEstimator {
    const STEP_CONFIRMATIONS: usize = 3;
    const SCHEDULING_SLACK_US: u128 = 20_000;

    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            samples: VecDeque::with_capacity(capacity.max(1)),
            pending_step: Vec::new(),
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
        // Reject samples corrupted by a backward wall-clock step (`t3 < t1`),
        // which would otherwise report `rtt_us = 0` and permanently poison `best()`.
        if t3_recv_us < t1_client_us {
            return self.best().unwrap_or((0, 0));
        }
        let rtt_us = t3_recv_us - t1_client_us;
        let midpoint = ((t1_client_us as i128) + (t3_recv_us as i128)) / 2;
        let offset_us = ((t2_host_us as i128) - midpoint)
            .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
        if let Some((best_offset, best_rtt)) = self.best() {
            // Each midpoint can err by half its RTT. Widen before adding the RTTs.
            let bound = (u128::from(best_rtt) + u128::from(rtt_us)) / 2
                + Self::SCHEDULING_SLACK_US;
            if u128::from(offset_us.abs_diff(best_offset)) > bound {
                return self.record_possible_step((rtt_us, offset_us), (best_offset, best_rtt));
            }
            self.pending_step.clear();
        }
        if self.samples.len() == self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back((rtt_us, offset_us));
        self.best().unwrap_or((offset_us, rtt_us))
    }

    fn record_possible_step(
        &mut self,
        (rtt, offset): (u64, i64),
        best: (i64, u64),
    ) -> (i64, u64) {
        if self.pending_step.first().is_some_and(|&(_, first)| {
            (first > best.0) != (offset > best.0)
        }) {
            self.pending_step.clear();
        }
        self.pending_step.push((rtt, offset));
        if self.pending_step.len() < Self::STEP_CONFIRMATIONS {
            return best;
        }

        self.samples.clear();
        // Preserve the minimum RTT even for custom windows smaller than three.
        while self.pending_step.len() > self.capacity {
            let worst = self.pending_step.iter().enumerate().max_by_key(|(_, s)| s.0);
            if let Some((index, _)) = worst {
                self.pending_step.remove(index);
            }
        }
        self.samples.extend(self.pending_step.drain(..));
        self.best().unwrap_or((offset, rtt))
    }

    /// Returns `(best_offset_us, best_rtt_us)` from the minimum-RTT sample seen so far.
    pub fn best(&self) -> Option<(i64, u64)> {
        self.samples
            .iter()
            .min_by_key(|(rtt, _)| *rtt)
            .map(|&(rtt, off)| (off, rtt))
    }
}

/// Maximum inter-frame capture gap (100 ms / 10 Hz) considered continuous active motion.
/// Gaps above this threshold are treated as static-desktop idle pauses and reset active jitter tracking.
pub const ACTIVE_FRAME_GAP_THRESHOLD_US: u64 = 100_000;

/// Single-frame latency breakdown derived from `FrameTimestamps`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatencySample {
    pub encode_us: u64,
    pub net_us: u64,
    pub decode_us: u64,
    pub decode_queue_us: u64,
    pub decode_exec_us: u64,
    pub present_stage_us: u64,
    pub total_us: u64,
    pub present_us: u64,
    pub capture_us: u64,
}

impl LatencySample {
    /// Builds a latency sample from a frame's pipeline timestamps assuming zero clock skew.
    pub fn from_timestamps(ts: FrameTimestamps) -> Self {
        Self::from_timestamps_with_offset(ts, 0)
    }

    /// Builds a latency sample subtracting `host_minus_client_us` from Host-side
    /// timestamps (`capture_us`, `send_us`) to remove cross-machine clock skew.
    pub fn from_timestamps_with_offset(ts: FrameTimestamps, host_minus_client_us: i64) -> Self {
        Self::from_timestamps_with_decode_start(ts, host_minus_client_us, 0)
    }

    /// Builds a latency sample with explicit `decode_start_us` (viewer-side monotonic wall clock
    /// immediately before `decoder.decode_frame_with_timestamps`) to split `decode_us` into
    /// queue wait (`recv_us -> decode_start_us`) and decode execution (`decode_start_us -> decode_done_us`).
    pub fn from_timestamps_with_decode_start(
        ts: FrameTimestamps,
        host_minus_client_us: i64,
        decode_start_us: u64,
    ) -> Self {
        let encode_us = ts.encode_done_us.saturating_sub(ts.capture_us);
        let decode_us = ts.decode_done_us.saturating_sub(ts.recv_us);
        let (decode_queue_us, decode_exec_us) =
            if decode_start_us > 0 && decode_start_us >= ts.recv_us && ts.decode_done_us >= decode_start_us {
                (decode_start_us - ts.recv_us, ts.decode_done_us - decode_start_us)
            } else {
                (0, decode_us)
            };
        let present_stage_us = ts.present_us.saturating_sub(ts.decode_done_us);
        let send_in_client = shift_host_to_client_us(ts.send_us, host_minus_client_us);
        let capture_in_client = shift_host_to_client_us(ts.capture_us, host_minus_client_us);
        let net_us = ts.recv_us.saturating_sub(send_in_client);
        let total_us = ts.present_us.saturating_sub(capture_in_client);
        Self {
            encode_us,
            net_us,
            decode_us,
            decode_queue_us,
            decode_exec_us,
            present_stage_us,
            total_us,
            present_us: ts.present_us,
            capture_us: ts.capture_us,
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
    pub decode_queue: StageSummary,
    pub decode_exec: StageSummary,
    pub present: StageSummary,
    pub total: StageSummary,
    pub jitter: StageSummary,
    pub active_jitter: Option<StageSummary>,
    pub active_jitter_samples: usize,
    /// Percentiles of absolute RFC 3550 §6.4.1 transit differences, in ms.
    /// Uses presentation as arrival, including decode/render delays (no RTP EWMA).
    pub transit_jitter: Option<StageSummary>,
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
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            samples: VecDeque::with_capacity(cap),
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

    pub fn push_timestamps_with_decode_start(
        &mut self,
        ts: FrameTimestamps,
        host_minus_client_us: i64,
        decode_start_us: u64,
    ) {
        self.push_sample(LatencySample::from_timestamps_with_decode_start(
            ts,
            host_minus_client_us,
            decode_start_us,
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

    pub fn pop_front(&mut self) -> Option<LatencySample> {
        self.samples.pop_front()
    }

    /// Computes P50/P95/P99 latencies (in ms) for each stage, inter-frame jitter, and effective FPS across the window.
    pub fn report(&self) -> Option<LatencyReport> {
        report_window(&self.samples)
    }

    #[cfg(test)]
    fn sorted_report(&self) -> Option<LatencyReport> {
        if self.samples.is_empty() {
            return None;
        }

        let exact = self.exact_summaries();

        let fps = if self.samples.len() >= 2 {
            // Sum valid forward inter-frame intervals so any backward NTP clock jump
            // (whether smaller or larger than the window span) never inflates or zeroes FPS.
            let mut sum_dt = 0u64;
            let mut valid_steps = 0usize;
            let mut prev = self.samples.front()?.present_us;
            for s in self.samples.iter().skip(1) {
                if s.present_us > prev {
                    let dt = s.present_us - prev;
                    if dt < 5_000_000 {
                        sum_dt = sum_dt.saturating_add(dt);
                        valid_steps += 1;
                    }
                }
                prev = s.present_us;
            }
            if valid_steps > 0 && sum_dt > 0 {
                (valid_steps as f64) * 1_000_000.0 / (sum_dt as f64)
            } else {
                0.0
            }
        } else {
            0.0
        };

        Some(LatencyReport {
            sample_count: self.samples.len(),
            fps,
            encode: exact.encode,
            net: exact.net,
            decode: exact.decode,
            decode_queue: exact.decode_queue,
            decode_exec: exact.decode_exec,
            present: exact.present,
            total: exact.total,
            jitter: exact.jitter,
            active_jitter: exact.active_jitter,
            active_jitter_samples: exact.active_jitter_samples,
            transit_jitter: self.transit_jitter(),
        })
    }

#[cfg(test)]
    fn transit_jitter(&self) -> Option<StageSummary> {
        let mut previous: Option<(u64, u64)> = None;
        let mut deltas = Vec::with_capacity(self.samples.len().saturating_sub(1));
        for s in &self.samples {
            let (capture, present) = (s.capture_us, s.present_us);
            if capture == 0 || present == 0 {
                previous = None;
                continue;
            }
            if let Some((c, p)) = previous {
                // A replayed cached keyframe cannot advance either anchor.
                if capture == c && present >= p {
                    continue;
                }
                if capture > c && present > p {
                    deltas.push((present - p).abs_diff(capture - c));
                }
            }
            // Rebase after either clock steps backwards. Never subtract epochs
            // from different machines or filter long, legitimate VFR gaps.
            previous = Some((capture, present));
        }
        (!deltas.is_empty()).then(|| summarize_stage(deltas.into_iter()))
    }

#[cfg(test)]
    fn exact_summaries(&self) -> ExactLatencySummaries {
        let encode = summarize_stage(self.samples.iter().map(|s| s.encode_us));
        let net = summarize_stage(self.samples.iter().map(|s| s.net_us));
        let decode = summarize_stage(self.samples.iter().map(|s| s.decode_us));
        let decode_queue = summarize_stage(self.samples.iter().map(|s| s.decode_queue_us));
        let decode_exec = summarize_stage(self.samples.iter().map(|s| s.decode_exec_us));
        let present = summarize_stage(self.samples.iter().map(|s| s.present_stage_us));
        let total = summarize_stage(self.samples.iter().map(|s| s.total_us));

        let jitter = if self.samples.len() >= 3 {
            let mut jitters = Vec::with_capacity(self.samples.len() - 2);
            let mut prev_dt: Option<u64> = None;
            for (prev, s) in self.samples.iter().zip(self.samples.iter().skip(1)) {
                let prev_ts = prev.present_us;
                if s.present_us > prev_ts {
                    let dt = s.present_us - prev_ts;
                    if let Some(pdt) = prev_dt {
                        jitters.push(dt.abs_diff(pdt));
                    }
                    prev_dt = Some(dt);
                } else {
                    // Reset interval tracking across non-monotonic wall-clock jumps.
                    prev_dt = None;
                }
            }
            summarize_stage(jitters.into_iter())
        } else {
            StageSummary::default()
        };

        let (active_jitter, active_jitter_samples) = if self.samples.len() >= 3 {
            let mut active_jitters = Vec::with_capacity(self.samples.len() - 2);
            let mut prev_active_present_dt: Option<u64> = None;
            for (prev, cur) in self.samples.iter().zip(self.samples.iter().skip(1)) {
                let prev_present_us = prev.present_us;
                let prev_capture_us = prev.capture_us;
                if cur.present_us <= prev_present_us {
                    prev_active_present_dt = None;
                } else {
                    let present_dt = cur.present_us - prev_present_us;
                    let is_active_step = if cur.capture_us > 0 && prev_capture_us > 0 {
                        if cur.capture_us <= prev_capture_us {
                            false
                        } else {
                            (cur.capture_us - prev_capture_us) <= ACTIVE_FRAME_GAP_THRESHOLD_US
                        }
                    } else {
                        present_dt <= ACTIVE_FRAME_GAP_THRESHOLD_US
                    };
                    if is_active_step {
                        if let Some(pdt) = prev_active_present_dt {
                            active_jitters.push(present_dt.abs_diff(pdt));
                        }
                        prev_active_present_dt = Some(present_dt);
                    } else {
                        prev_active_present_dt = None;
                    }
                }
            }
            let n = active_jitters.len();
            let summary = (!active_jitters.is_empty()).then(|| summarize_stage(active_jitters.into_iter()));
            (summary, n)
        } else {
            (None, 0)
        };

        ExactLatencySummaries {
            encode,
            net,
            decode,
            decode_queue,
            decode_exec,
            present,
            total,
            jitter,
            active_jitter,
            active_jitter_samples,
        }
    }
}

#[cfg(test)]
struct ExactLatencySummaries {
    encode: StageSummary,
    net: StageSummary,
    decode: StageSummary,
    decode_queue: StageSummary,
    decode_exec: StageSummary,
    present: StageSummary,
    total: StageSummary,
    jitter: StageSummary,
    active_jitter: Option<StageSummary>,
    active_jitter_samples: usize,
}

fn report_window(samples: &std::collections::VecDeque<LatencySample>) -> Option<LatencyReport> {
    if samples.is_empty() {
        return None;
    }
    let n = samples.len();
    thread_local! {
        static SCRATCH: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    SCRATCH.with(|cell| {
        let mut buf = cell.borrow_mut();
        if buf.len() < n * 10 {
            buf.resize(n * 10, 0);
        }
        // Columns 0..7: per-sample metrics. Columns 7..10: jitter/active/transit.
        let (stage_cols, tail_cols) = buf.split_at_mut(n * 7);
        let (first_two, transit_rest) = tail_cols.split_at_mut(2 * n);
        let (jitter_col, active_col) = first_two.split_at_mut(n);
        let transit_col = &mut transit_rest[..n];
        let mut nj = 0usize;
        let mut na = 0usize;
        let mut nt = 0usize;

        let mut prev_dt: Option<u64> = None;
        let mut prev_active_present_dt: Option<u64> = None;
        let mut transit_prev: Option<(u64, u64)> = None;

        let mut sum_dt = 0u64;
        let mut valid_steps = 0usize;

        for (i, s) in samples.iter().enumerate() {
            stage_cols[i] = s.encode_us;
            stage_cols[n + i] = s.net_us;
            stage_cols[2 * n + i] = s.decode_us;
            stage_cols[3 * n + i] = s.decode_queue_us;
            stage_cols[4 * n + i] = s.decode_exec_us;
            stage_cols[5 * n + i] = s.present_stage_us;
            stage_cols[6 * n + i] = s.total_us;

            if i > 0 {
                let prev = &samples[i - 1];
                // fps
                if s.present_us > prev.present_us {
                    let dt = s.present_us - prev.present_us;
                    if dt < 5_000_000 {
                        sum_dt = sum_dt.saturating_add(dt);
                        valid_steps += 1;
                    }
                }

                // jitter
                if s.present_us > prev.present_us {
                    let dt = s.present_us - prev.present_us;
                    if let Some(pdt) = prev_dt {
                        jitter_col[nj] = dt.abs_diff(pdt);
                        nj += 1;
                    }
                    prev_dt = Some(dt);
                } else {
                    prev_dt = None;
                }
                // active jitter
                let prev_present_us = prev.present_us;
                let prev_capture_us = prev.capture_us;
                if s.present_us <= prev_present_us {
                    prev_active_present_dt = None;
                } else {
                    let present_dt = s.present_us - prev_present_us;
                    let is_active_step = if s.capture_us > 0 && prev_capture_us > 0 {
                        if s.capture_us <= prev_capture_us {
                            false
                        } else {
                            (s.capture_us - prev_capture_us) <= ACTIVE_FRAME_GAP_THRESHOLD_US
                        }
                    } else {
                        present_dt <= ACTIVE_FRAME_GAP_THRESHOLD_US
                    };
                    if is_active_step {
                        if let Some(pdt) = prev_active_present_dt {
                            active_col[na] = present_dt.abs_diff(pdt);
                            na += 1;
                        }
                        prev_active_present_dt = Some(present_dt);
                    } else {
                        prev_active_present_dt = None;
                    }
                }
            }
            // transit jitter
            let (capture, present) = (s.capture_us, s.present_us);
            if capture == 0 || present == 0 {
                transit_prev = None;
            } else {
                // Replayed captures do not advance either anchor.
                if let Some((c, p)) = transit_prev {
                    if capture == c && present >= p {
                        continue;
                    }
                    if capture > c && present > p {
                        transit_col[nt] = (present - p).abs_diff(capture - c);
                        nt += 1;
                    }
                }
                transit_prev = Some((capture, present));
            }
        }
        let fps = if n >= 2 && valid_steps > 0 && sum_dt > 0 {
            (valid_steps as f64) * 1_000_000.0 / (sum_dt as f64)
        } else {
            0.0
        };
        let mk = window_summary;
        let encode = mk(&mut stage_cols[0..n]);
        let net = mk(&mut stage_cols[n..2 * n]);
        let decode = mk(&mut stage_cols[2 * n..3 * n]);
        let decode_queue = mk(&mut stage_cols[3 * n..4 * n]);
        let decode_exec = mk(&mut stage_cols[4 * n..5 * n]);
        let present = mk(&mut stage_cols[5 * n..6 * n]);
        let total = mk(&mut stage_cols[6 * n..7 * n]);
        let jitter = mk(&mut jitter_col[..nj]);
        let active_jitter = if na > 0 {
            Some(mk(&mut active_col[..na]))
        } else {
            None
        };
        let transit_jitter = if nt > 0 {
            Some(mk(&mut transit_col[..nt]))
        } else {
            None
        };
        Some(LatencyReport {
            sample_count: n,
            fps,
            encode,
            net,
            decode,
            decode_queue,
            decode_exec,
            present,
            total,
            jitter,
            active_jitter,
            active_jitter_samples: na,
            transit_jitter,
        })
    })
}

fn window_summary(v: &mut [u64]) -> StageSummary {
    let n = v.len();
    if n == 0 {
        return StageSummary::default();
    }
    let [a, b, c] = [0.50, 0.95, 0.99].map(|q| percentile_index(n, q));
    if n <= 32 {
        v.sort_unstable();
    } else {
        // Partition the unexamined right suffix only. Equal ranks share the pivot.
        v.select_nth_unstable(a);
        if b > a {
            v[a + 1..].select_nth_unstable(b - a - 1);
        }
        if c > b {
            v[b + 1..].select_nth_unstable(c - b - 1);
        }
    }
    StageSummary {
        p50_ms: v[a] as f64 / 1000.0,
        p95_ms: v[b] as f64 / 1000.0,
        p99_ms: v[c] as f64 / 1000.0,
    }
}

/// Computes the nearest-rank array index for quantile `q ∈ [0.0, 1.0]` on a slice of `len` items.
#[inline]
pub fn percentile_index(len: usize, q: f64) -> usize {
    if len <= 1 {
        return 0;
    }
    let clamped_q = if q.is_finite() {
        q.clamp(0.0, 1.0)
    } else {
        0.0
    };
    (((len - 1) as f64) * clamped_q).round() as usize
}

/// Computes the quantile `q ∈ [0.0, 1.0]` over a pre-sorted `f64` slice (`0.0` if empty).
#[inline]
pub fn percentile_f64(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = percentile_index(sorted.len(), q);
    sorted[idx.min(sorted.len() - 1)]
}

#[cfg(test)]
fn summarize_stage(values: impl Iterator<Item = u64>) -> StageSummary {
    let mut sorted: Vec<u64> = values.collect();
    sorted.sort_unstable();
    StageSummary {
        p50_ms: percentile_ms(&sorted, 0.50),
        p95_ms: percentile_ms(&sorted, 0.95),
        p99_ms: percentile_ms(&sorted, 0.99),
    }
}

#[cfg(test)]
fn percentile_ms(sorted: &[u64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = percentile_index(sorted.len(), q);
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
    frame_bytes: usize,
    recycled_bufs: Vec<Vec<u8>>,
}

impl SyntheticCapturer {
    pub fn new(width: u32, height: u32) -> Self {
        assert!(width <= u32::MAX / 4, "SyntheticCapturer stride overflow");
        let stride = (width * 4) as usize;
        assert!(
            stride.checked_mul(height as usize).is_some(),
            "SyntheticCapturer buffer size overflow"
        );
        Self {
            width,
            height,
            seq: 0,
            bar_width: (width / 16).max(8),
            frame_bytes: stride * height as usize,
            recycled_bufs: Vec::with_capacity(2),
        }
    }
}

impl ScreenCapturer for SyntheticCapturer {
    fn resolution(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn recycle_frame_buffer(&mut self, buf: Vec<u8>) {
        push_recycled_frame_buffer(&mut self.recycled_bufs, buf, 2);
    }

    fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        let stride = self.width * 4;
        let mut data = take_frame_buffer(&mut self.recycled_bufs, self.frame_bytes);
        let bar_x = ((self.seq * 8) as u32) % self.width.max(1);
        let bar_end = (bar_x + self.bar_width).min(self.width);
        let (pixels, _) = data.as_chunks_mut::<4>();
        for (y, row) in pixels.chunks_exact_mut(self.width.max(1) as usize).enumerate() {
            let blue = (y as u64 * 255 / u64::from(self.height)) as u8;
            let background = [blue, 24, 32, 255];
            row[..bar_x as usize].fill(background);
            row[bar_x as usize..bar_end as usize].fill([40, 240, 40, 255]);
            row[bar_end as usize..].fill(background);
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
    fn recycled_frame_buffers_preserve_only_initialized_bytes() {
        let mut pool = Vec::new();
        assert_eq!(take_frame_buffer(&mut pool, 8), vec![0; 8]);
        let mut buf = Vec::with_capacity(8);
        buf.extend_from_slice(&[1, 2, 3]);
        let ptr = buf.as_ptr();
        push_recycled_frame_buffer(&mut pool, buf, 2);
        let reused = take_frame_buffer(&mut pool, 6);
        assert_eq!(reused.as_ptr(), ptr);
        assert_eq!(reused, [1, 2, 3, 0, 0, 0]);
        push_recycled_frame_buffer(&mut pool, reused, 2);
        assert!(pop_recycled_frame_buffer(&mut pool, 8).unwrap().is_empty());
    }

    #[test]
    #[should_panic(expected = "SyntheticCapturer stride overflow")]
    fn synthetic_capturer_rejects_oversized_stride() {
        SyntheticCapturer::new(u32::MAX / 4 + 1, 1);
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
    fn recycled_synthetic_frames_match_the_gradient_and_clipped_bar() {
        for (w, h) in [(3, 7), (19, 27), (257, 16), (2560, 1440)] {
            let mut cap = SyntheticCapturer::new(w, h);
            for seq in [0, 1, 2, 32, 319, 320] {
                cap.seq = seq;
                let frame = cap.next_frame().unwrap().unwrap();
                let start = (seq as u32 * 8) % w;
                let end = (start + (w / 16).max(8)).min(w);
                assert_eq!(frame.dirty_rects, [Rect { x: start, y: 0, w: end - start, h }]);
                for (y, row) in frame.data.chunks_exact(w as usize * 4).enumerate() {
                    let bg = [(y * 255 / h as usize) as u8, 24, 32, 255];
                    for (x, &pixel) in row.as_chunks::<4>().0.iter().enumerate() {
                        let expected = if (start..end).contains(&(x as u32)) {
                            [40, 240, 40, 255]
                        } else {
                            bg
                        };
                        assert_eq!(pixel, expected);
                    }
                }
                cap.recycle_frame_buffer(frame.data);
            }
        }
    }

    #[test]
    fn synthetic_capturer_reuses_recycled_frame_buffers() {
        let mut cap = SyntheticCapturer::new(128, 64);
        let f0 = cap.next_frame().unwrap().unwrap();
        let ptr0 = f0.data.as_ptr();
        cap.recycle_frame_buffer(f0.data);

        let f1 = cap.next_frame().unwrap().unwrap();
        assert_eq!(f1.data.as_ptr(), ptr0);
        assert_eq!(f1.seq, 1);
        assert_eq!(f1.data.len(), 128 * 64 * 4);
        assert_eq!(f1.dirty_rects[0].x, 8);
    }

    #[test]
    fn clock_offset_default_survives_sustained_wifi_jitter_burst() {
        let mut est = ClockOffsetEstimator::default();
        let base = est.record_pong(0, 3_000, 4_000);
        assert_eq!(base, (1_000, 4_000));
        for i in 1..180 {
            let t1 = i * 1_000_000;
            let rtt = 18_000 + (i % 8) * 1_000;
            // The return path takes 2 ms, all jitter is on the forward path.
            let sample = est.record_pong(t1, t1 + rtt - 2_000 + 1_000, t1 + rtt);
            assert_eq!(sample, base);
        }
        // The initial sample ages out on the 180th subsequent ping.
        assert_eq!(est.record_pong(180_000_000, 180_010_000, 180_020_000).1, 18_000);
    }

    #[test]
    fn clock_offset_rebases_after_three_consistent_clock_steps() {
        for step in [500_000i64, -200_000] {
            let mut est = ClockOffsetEstimator::default();
            let mut t1 = 0;
            let mut sample = |offset: i64, rtt: u64| {
                t1 += 1_000_000;
                est.record_pong(t1, (t1 + rtt / 2).saturating_add_signed(offset), t1 + rtt)
            };
            let base = sample(0, 4_000);
            // Even faster outliers must not displace the baseline. A reversal
            // starts a new streak, and an in-bound sample clears it.
            for noise in [step, step, -step, step, -step, step, step] {
                assert_eq!(sample(noise, 1_000), base);
            }
            assert_eq!(sample(0, 6_000), base);
            assert_eq!(sample(step + 500, 9_000), base);
            assert_eq!(sample(step, 5_000), base);
            assert_eq!(sample(step - 500, 8_000), (step, 5_000));
            assert_eq!(sample(step, 7_000), (step, 5_000));
        }
    }

    #[test]
    fn clock_offset_step_bound_is_inclusive_and_ignores_invalid_pongs() {
        let mut est = ClockOffsetEstimator::new(1);
        assert_eq!(est.record_pong(0, 2_000, 4_000), (0, 4_000));
        // 20 ms slack + (4 ms + 6 ms) / 2 is still admissible.
        let base = est.record_pong(0, 28_000, 6_000);
        assert_eq!(base, (25_000, 6_000));
        assert_eq!(est.record_pong(0, 52_001, 2_000), base);
        assert_eq!(est.record_pong(1, 0, 0), base);
        assert_eq!(est.record_pong(0, 53_001, 4_000), base);
        assert_eq!(est.record_pong(0, 54_001, 6_000), (51_001, 2_000));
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

    #[test]
    fn transit_jitter_tracks_delay_not_variable_frame_rate() {
        let mut stats = LatencyStats::new(32);
        let mut c = 81_000_000;
        let mut p = 900_000;
        for dt in [0, 20, 72, 16, 85, 20, 72, 16, 85, 2000] {
            c += dt * 1000;
            p += dt * 1000;
            stats.push_timestamps(FrameTimestamps {
                capture_us: c, present_us: p, ..Default::default()
            });
        }
        let report = stats.report().unwrap();
        assert!(report.active_jitter.unwrap().p95_ms > 50.0);
        assert_eq!(report.transit_jitter, Some(StageSummary::default()));
        stats.push_timestamps(FrameTimestamps {
            capture_us: c + 16_000, present_us: p + 116_000, ..Default::default()
        });
        assert_eq!(stats.report().unwrap().transit_jitter.unwrap().p95_ms, 100.0);
    }

    #[test]
    fn transit_jitter_ignores_cached_frames_and_rebases_clock_steps() {
        let mut stats = LatencyStats::new(12);
        for (capture_us, present_us, expected) in [
            (100, 1000, None), (100, 1500, None), (1100, 2000, Some(0.0)),
            (50, 3000, Some(0.0)), (60, 3010, Some(0.0)), (70, 100, Some(0.0)),
            (80, 110, Some(0.0)), (0, 500, Some(0.0)), (500, 6000, Some(0.0)),
            (101_500, 7000, Some(100.0)),
        ] {
            stats.push_timestamps(FrameTimestamps { capture_us, present_us, ..Default::default() });
            assert_eq!(stats.report().unwrap().transit_jitter.map(|t| t.p95_ms), expected);
        }
    }

    #[test]
    fn active_jitter_filters_static_idle_gaps_but_catches_real_network_stalls() {
        let mut stats = LatencyStats::new(64);
        let mut cap_t = 1_000_000u64;
        let mut pres_t = 1_010_000u64;
        let push = |stats: &mut LatencyStats, c: u64, p: u64| {
            stats.push_timestamps(FrameTimestamps {
                capture_us: c,
                encode_done_us: c + 2_000,
                send_us: c + 2_100,
                recv_us: p - 2_000,
                decode_done_us: p - 500,
                present_us: p,
            });
        };

        push(&mut stats, cap_t, pres_t);
        for _ in 0..9 {
            cap_t += 16_667;
            pres_t += 16_667;
            push(&mut stats, cap_t, pres_t);
        }
        cap_t += 800_000;
        pres_t += 800_000;
        push(&mut stats, cap_t, pres_t);
        for _ in 0..9 {
            cap_t += 16_667;
            pres_t += 16_667;
            push(&mut stats, cap_t, pres_t);
        }

        let rep = stats.report().expect("report after idle gap");
        assert!(
            rep.jitter.p95_ms > 500.0,
            "raw jitter must reflect the 800ms pause for legacy parity, got {}",
            rep.jitter.p95_ms
        );
        let active = rep.active_jitter.expect("active_jitter present");
        assert!(
            active.p95_ms < 1.0,
            "active_jitter must filter static idle pause, got {}",
            active.p95_ms
        );
        assert_eq!(rep.active_jitter_samples, 16);

        // Now simulate continuous 60 Hz capture where one frame stalls 120 ms in transit.
        let mut stall_stats = LatencyStats::new(32);
        let mut c = 2_000_000u64;
        let mut p = 2_010_000u64;
        push(&mut stall_stats, c, p);
        for i in 0..10 {
            c += 16_667;
            if i == 5 {
                p += 136_667; // 120 ms network stall while capture remained 60 Hz
            } else if i == 6 {
                p += 2_000; // burst recovery
            } else {
                p += 16_667;
            }
            push(&mut stall_stats, c, p);
        }
        let stall_rep = stall_stats.report().expect("stall report");
        let stall_active = stall_rep.active_jitter.expect("stall active_jitter");
        assert!(
            stall_active.p99_ms >= 100.0,
            "active_jitter must catch real active-motion network stall, got {}",
            stall_active.p99_ms
        );
    }

    #[test]
    fn decode_queue_and_exec_split_accurately_and_handles_invalid_start() {
        let ts = FrameTimestamps {
            capture_us: 100,
            encode_done_us: 500,
            send_us: 600,
            recv_us: 1_000,
            decode_done_us: 9_500,
            present_us: 10_000,
        };
        let split = LatencySample::from_timestamps_with_decode_start(ts, 0, 6_000);
        assert_eq!(split.decode_us, 8_500);
        assert_eq!(split.decode_queue_us, 5_000);
        assert_eq!(split.decode_exec_us, 3_500);

        let fallback_zero = LatencySample::from_timestamps_with_decode_start(ts, 0, 0);
        assert_eq!(fallback_zero.decode_queue_us, 0);
        assert_eq!(fallback_zero.decode_exec_us, 8_500);

        let fallback_oob = LatencySample::from_timestamps_with_decode_start(ts, 0, 12_000);
        assert_eq!(fallback_oob.decode_queue_us, 0);
        assert_eq!(fallback_oob.decode_exec_us, 8_500);
    }

    #[test]
    fn abr_controller_fast_drop_slow_ramp_and_idle_immunity() {
        let mut abr = AbrController::new(12_000);
        assert_eq!(abr.max_bitrate_kbps(), 12_000);
        assert_eq!(abr.min_bitrate_kbps(), 1_500);
        assert_eq!(abr.current_bitrate_kbps(), 12_000);

        // Idle high-RTT wakeup noise must not trigger a drop.
        assert_eq!(
            abr.update(AbrSample {
                rtt_us: 140_000,
                min_rtt_us: 3_000,
                sent_packets: 1,
                active_frames: 0,
                ..Default::default()
            }),
            None
        );
        assert_eq!(abr.current_bitrate_kbps(), 12_000);

        // Severe loss (>= 2%) triggers immediate 0.70 fast drop.
        let d1 = abr
            .update(AbrSample {
                rtt_us: 5_000,
                min_rtt_us: 3_000,
                sent_packets: 100,
                lost_packets: 3,
                active_frames: 30,
                ..Default::default()
            })
            .expect("severe drop");
        assert_eq!(d1.old_bitrate_kbps, 12_000);
        assert_eq!(d1.new_bitrate_kbps, 8_400);
        assert_eq!(d1.reason, "severe_congestion");

        // A second adjacent mild congestion event triggers the 0.85 drop.
        assert_eq!(abr.update(AbrSample {
            congestion_events: 1,
            active_frames: 25,
            ..Default::default()
        }), None);
        let d2 = abr
            .update(AbrSample {
                rtt_us: 8_000,
                min_rtt_us: 3_000,
                sent_packets: 80,
                congestion_events: 1,
                active_frames: 25,
                ..Default::default()
            })
            .expect("mild drop");
        assert_eq!(d2.old_bitrate_kbps, 8_400);
        assert_eq!(d2.new_bitrate_kbps, 7_140);
        assert_eq!(d2.reason, "mild_congestion");

        // Repeated severe congestion clamps cleanly at floor 1500.
        for _ in 0..10 {
            abr.update(AbrSample {
                rtt_us: 80_000,
                min_rtt_us: 3_000,
                sent_packets: 50,
                lost_packets: 5,
                active_frames: 20,
                ..Default::default()
            });
        }
        assert_eq!(abr.current_bitrate_kbps(), 1_500);

        // Clean recovery requires cooldown (2 ticks) + 4 clean ticks (total 6 ticks) before first ramp.
        let clean = AbrSample {
            measured_kbps: 10_000,
            rtt_us: 4_000,
            min_rtt_us: 3_000,
            sent_packets: 50,
            active_frames: 30,
            ..Default::default()
        };
        for tick in 0..5 {
            assert_eq!(abr.update(clean), None, "unexpected early ramp at tick {tick}");
        }
        let rec1 = abr.update(clean).expect("first recovery step at tick 5");
        assert_eq!(rec1.reason, "recovery");
        assert!(rec1.new_bitrate_kbps > 1_500);

        for _ in 0..30 {
            abr.update(clean);
        }
        assert_eq!(abr.current_bitrate_kbps(), 12_000);

        // Sustained pre-encode stall backpressure (>= 5) triggers severe 30% drop even at low RTT.
        let d_qbp = abr
            .update(AbrSample {
                measured_kbps: 8_000,
                rtt_us: 4_000,
                min_rtt_us: 3_000,
                sent_packets: 20,
                queue_backpressure: 5,
                active_frames: 10,
                ..Default::default()
            })
            .expect("backpressure severe drop");
        assert_eq!(d_qbp.reason, "severe_congestion");
        assert_eq!(d_qbp.new_bitrate_kbps, 8_400);
    }

    fn active_30fps() -> AbrSample {
        AbrSample {
            active_frames: 15,
            measured_kbps: 10_800,
            sent_packets: 770,
            rtt_us: 4_000,
            min_rtt_us: 4_000,
            ..Default::default()
        }
    }

    #[test]
    fn abr_isolated_single_loss_never_ping_pongs() {
        let mut abr = AbrController::new(12_000);
        let clean = active_30fps();
        let single = AbrSample { lost_packets: 1, congestion_events: 1, ..clean };
        for gap in [clean, AbrSample::default(), clean] {
            for _ in 0..12 {
                assert_eq!(abr.update(single), None);
                assert_eq!(abr.clean_ticks, 0);
                assert!(!abr.recovery_ready());
                assert_eq!(abr.update(gap), None);
            }
        }
        assert_eq!(abr.current_bitrate_kbps(), 12_000);
    }

    #[test]
    fn abr_adjacent_single_loss_drops_on_second_tick() {
        let mut abr = AbrController::new(12_000);
        let single = AbrSample { lost_packets: 1, congestion_events: 1, ..active_30fps() };
        assert_eq!(abr.update(single), None);
        let d = abr.update(single).unwrap();
        assert_eq!((d.reason, d.new_bitrate_kbps), ("mild_congestion", 10_200));
    }

    #[test]
    fn abr_real_bursts_bypass_single_event_guard() {
        let clean = active_30fps();
        let single = AbrSample { congestion_events: 1, ..clean };
        for (sample, target) in [
            (AbrSample { lost_packets: 1, sent_packets: 200, ..single }, 10_200),
            (AbrSample { congestion_events: 2, ..clean }, 8_400),
            (AbrSample { send_dropped: 1, ..single }, 8_400),
            (AbrSample { queue_backpressure: 4, ..clean }, 10_200),
            (AbrSample { queue_backpressure: 5, ..clean }, 8_400),
            (AbrSample { rtt_us: 49_000, ..clean }, 8_400),
            (AbrSample { rtt_us: 24_000, ..single }, 10_200),
        ] {
            let mut abr = AbrController::new(12_000);
            abr.update(clean);
            assert_eq!(abr.update(sample).unwrap().new_bitrate_kbps, target);
        }
        for sample in [
            AbrSample { queue_backpressure: 2, ..clean },
            AbrSample { rtt_us: 24_000, ..clean },
        ] {
            let mut abr = AbrController::new(12_000);
            abr.update(clean);
            assert_eq!(abr.update(sample), None);
            assert_eq!(abr.update(sample).unwrap().new_bitrate_kbps, 10_200);
        }
    }

    fn vfr_sample(active_frames: u64, measured_kbps: u32) -> AbrSample {
        AbrSample {
            cadence: Some(AbrCadence {
                max_fps: 60,
                interval_us: 500_000,
            }),
            active_frames,
            measured_kbps,
            ..active_30fps()
        }
    }

    #[test]
    fn abr_30fps_vfr_recovers_without_mutating_encoder_fps() {
        let mut abr = AbrController::new(12_000);
        let clean = vfr_sample(15, 4_368);
        abr.update(AbrSample { congestion_events: 2, ..clean });
        assert_eq!(abr.current_bitrate_kbps(), 8_400);
        assert_eq!(clean.effective_budget_kbps(8_400), 4_200);
        let mut steps = Vec::new();
        for _ in 0..12 {
            if let Some(d) = abr.update(clean) {
                assert_eq!(d.reason, "recovery");
                steps.push(d.new_bitrate_kbps);
            }
        }
        assert_eq!(steps, [10_080, 12_000]);
    }

    #[test]
    fn abr_vfr_blocks_quiet_30fps_and_low_fps_typing() {
        for (frames, measured, target) in [
            (15, 2_000, 8_400),
            (3, 840, 8_400),
            (3, 150, 1_500),
            (6, 1_680, 8_400),
            (30, 4_368, 8_400),
        ] {
            let mut abr = AbrController::new(12_000);
            let sample = vfr_sample(frames, measured);
            while abr.current_bitrate_kbps() > target {
                assert!(abr.update(AbrSample { congestion_events: 2, ..sample }).is_some());
            }
            assert_eq!(abr.current_bitrate_kbps(), target);
            for _ in 0..20 {
                assert_eq!(abr.update(sample), None);
                assert!(!abr.recovery_ready());
            }
            assert_eq!(abr.current_bitrate_kbps(), target);
        }
    }

    #[test]
    fn abr_24fps_vfr_recovers_and_effective_budget_handles_edge_cases() {
        let sample = vfr_sample(12, 2_400);
        assert_eq!(sample.effective_budget_kbps(8_400), 3_360);
        let mut abr = AbrController::new(12_000);
        abr.update(AbrSample { congestion_events: 2, ..sample });
        for _ in 0..8 {
            abr.update(sample);
        }
        assert_eq!(abr.current_bitrate_kbps(), 12_000);

        let budget = |max_fps, interval_us| {
            AbrSample {
                cadence: Some(AbrCadence { max_fps, interval_us }),
                ..sample
            }
            .effective_budget_kbps(10_000)
        };
        assert_eq!(active_30fps().effective_budget_kbps(4_116), 4_116);
        assert_eq!(budget(0, 500_000), 10_000);
        assert_eq!(budget(60, 0), 10_000);
        assert_eq!(budget(48, 500_000), 5_000);
        assert_eq!(budget(60, 333_333), 6_000);
        assert_eq!(budget(u32::MAX, u64::MAX), 4_000);
        assert_eq!(vfr_sample(30, 0).effective_budget_kbps(u32::MAX), u32::MAX);
        assert_eq!(vfr_sample(u64::MAX, 0).effective_budget_kbps(u32::MAX), u32::MAX);
    }

    #[test]
    fn abr_app_limited_recovery_requires_real_utilization() {
        let mut abr = AbrController::new(12_000);
        let active = AbrSample {
            active_frames: 24,
            sent_packets: 100,
            rtt_us: 4_000,
            min_rtt_us: 3_000,
            ..Default::default()
        };
        for expected in [8_400, 5_880, 4_116] {
            let drop = abr.update(AbrSample { congestion_events: 2, ..active }).unwrap();
            assert_eq!(drop.new_bitrate_kbps, expected);
        }
        for measured_kbps in [533, 374, 0, 2_263].into_iter().cycle().take(40) {
            assert_eq!(abr.update(AbrSample { measured_kbps, ..active }), None);
            assert!(!abr.recovery_ready());
            assert_eq!(abr.clean_ticks, 0);
            assert_eq!(abr.current_bitrate_kbps(), 4_116);
        }
        // ceil(4116 * 55%) = 2264. Two cooldown ticks, then four clean ticks.
        let threshold = AbrSample { measured_kbps: 2_264, ..active };
        for _ in 0..5 {
            assert_eq!(abr.update(threshold), None);
        }
        assert_eq!(abr.update(threshold).unwrap().new_bitrate_kbps, 6_744);
        for expected in [8_496, 10_195, 12_000] {
            let busy = AbrSample { measured_kbps: abr.current_bitrate_kbps(), ..active };
            assert_eq!(abr.update(busy), None);
            assert_eq!(abr.update(busy).unwrap().new_bitrate_kbps, expected);
        }
    }

    #[test]
    fn abr_dirty_active_tick_breaks_clean_streak_but_idle_pauses_it() {
        let clean = AbrSample {
            active_frames: 20,
            measured_kbps: 8_000,
            rtt_us: 4_000,
            ..Default::default()
        };
        for dirty in [
            AbrSample { measured_kbps: 533, ..clean },
            AbrSample { active_frames: 2, ..clean },
            AbrSample { queue_backpressure: 1, ..clean },
            AbrSample { rtt_us: 19_000, ..clean },
            AbrSample { rtt_us: 24_000, ..clean },
        ] {
            let mut abr = AbrController::new(12_000);
            abr.update(AbrSample { congestion_events: 2, ..clean });
            for _ in 0..5 {
                assert_eq!(abr.update(clean), None);
            }
            assert_eq!(abr.clean_ticks, 3);
            assert_eq!(abr.update(AbrSample::default()), None);
            assert_eq!(abr.clean_ticks, 3);
            assert!(!abr.recovery_ready());
            assert_eq!(abr.update(dirty), None);
            assert_eq!(abr.clean_ticks, 0);
            assert!(!abr.recovery_ready());
            for _ in 0..3 {
                assert_eq!(abr.update(clean), None);
            }
            assert_eq!(abr.update(clean).unwrap().reason, "recovery");
        }
    }

    #[test]
    fn abr_ignores_single_transient_queue_backpressure_and_drops_on_sustained() {
        let mut abr = AbrController::new(12_000);

        // Single transient queue_backpressure == 1 with 0% loss, 0 congestion_events, and low RTT
        // must NOT trigger a bitrate step (which would force an unrequested NVENC IDR).
        assert_eq!(
            abr.update(AbrSample {
                measured_kbps: 10_800,
                rtt_us: 13_000,
                min_rtt_us: 3_500,
                sent_packets: 60,
                queue_backpressure: 1,
                active_frames: 30,
                ..Default::default()
            }),
            None
        );
        assert_eq!(abr.current_bitrate_kbps(), 12_000);

        // Single isolated queue_backpressure == 2 with 0% loss and low RTT is debounced;
        // 2 consecutive ticks with queue_backpressure == 2 triggers mild 0.85x drop.
        let bp2 = AbrSample {
            measured_kbps: 10_800,
            rtt_us: 13_000,
            min_rtt_us: 3_500,
            sent_packets: 60,
            queue_backpressure: 2,
            active_frames: 30,
            ..Default::default()
        };
        assert_eq!(abr.update(bp2), None);
        let d_mild = abr
            .update(bp2)
            .expect("sustained backpressure=2 triggers mild drop on tick 2");
        assert_eq!(d_mild.reason, "mild_congestion");
        assert_eq!(d_mild.new_bitrate_kbps, 10_200);

        // queue_backpressure == 5 triggers severe 0.70x drop.
        let d_sev = abr
            .update(AbrSample {
                measured_kbps: 10_800,
                rtt_us: 13_000,
                min_rtt_us: 3_500,
                sent_packets: 60,
                queue_backpressure: 5,
                active_frames: 30,
                ..Default::default()
            })
            .expect("backpressure=5 triggers severe drop");
        assert_eq!(d_sev.reason, "severe_congestion");
        assert_eq!(d_sev.new_bitrate_kbps, 7_140);
    }

    #[test]
    fn abr_stalled_send_with_low_utilization_does_not_collapse_bitrate() {
        // Replays host log 2026-12-23: a path RTT spike and blocked send path
        // inflate queue_backpressure while measured throughput stays far below
        // the configured target. Cutting the encoder cap cannot relieve that
        // stall and previously ratcheted the target down 30% per tick to floor.
        let active = AbrSample {
            active_frames: 15,
            measured_kbps: 700,
            rtt_us: 20_000,
            min_rtt_us: 5_000,
            sent_packets: 120,
            ..Default::default()
        };
        let mut abr = AbrController::new(12_000);
        for _ in 0..4 {
            assert_eq!(abr.update(active), None);
        }
        let stalled = [
            AbrSample { rtt_us: 119_000, queue_backpressure: 24, ..active },
            AbrSample { rtt_us: 160_853, queue_backpressure: 2, ..active },
            AbrSample { rtt_us: 238_752, queue_backpressure: 0, ..active },
            AbrSample { rtt_us: 17_230, measured_kbps: 0, queue_backpressure: 30, ..active },
        ];
        for sample in stalled {
            assert_eq!(
                abr.update(sample),
                None,
                "app-limited stall must not cut target: {sample:?}"
            );
        }
        assert_eq!(abr.current_bitrate_kbps(), 12_000);
    }

    #[test]
    fn abr_vfr_rtt_spike_below_nominal_utilization_does_not_cut() {
        let cadence = Some(AbrCadence {
            max_fps: 60,
            interval_us: 500_000,
        });
        let sparse = AbrSample {
            active_frames: 8,
            measured_kbps: 3_000,
            rtt_us: 20_000,
            min_rtt_us: 5_000,
            sent_packets: 120,
            cadence,
            ..Default::default()
        };
        let mut abr = AbrController::new(12_000);
        for _ in 0..3 {
            assert_eq!(abr.update(sparse), None);
        }
        // 3,000 kbps clears the VFR-scaled effective budget (40% floor -> 55%
        // = 2,640 kbps) but is far below 55% of the nominal 12,000 kbps cap.
        // A path RTT spike cannot be relieved by cutting a non-binding cap.
        let spike = AbrSample {
            rtt_us: 155_000,
            queue_backpressure: 8,
            ..sparse
        };
        assert_eq!(abr.update(spike), None);
        assert_eq!(abr.current_bitrate_kbps(), 12_000);

        // A stream actually pushing near the nominal cap still fast-drops.
        let busy = AbrSample {
            active_frames: 30,
            measured_kbps: 9_000,
            rtt_us: 20_000,
            ..sparse
        };
        assert_eq!(abr.update(busy), None);
        let busy_spike = AbrSample {
            rtt_us: 155_000,
            ..busy
        };
        assert_eq!(
            abr.update(busy_spike).map(|d| d.new_bitrate_kbps),
            Some(8_400)
        );
    }

    #[test]
    fn abr_controller_debounces_transient_mild_backpressure_without_delaying_severe() {
        let mut abr = AbrController::new(12_000);
        let clean = AbrSample {
            measured_kbps: 10_800,
            rtt_us: 4_000,
            min_rtt_us: 3_000,
            sent_packets: 60,
            active_frames: 30,
            ..Default::default()
        };
        let transient_bp2 = AbrSample {
            measured_kbps: 10_800,
            rtt_us: 9_000,
            min_rtt_us: 3_000,
            sent_packets: 60,
            queue_backpressure: 2,
            active_frames: 30,
            ..Default::default()
        };

        // Isolated single-tick bp=2 followed by clean tick must NOT oscillate bitrate.
        assert_eq!(abr.update(transient_bp2), None);
        assert_eq!(abr.update(clean), None);
        assert_eq!(abr.update(transient_bp2), None);
        assert_eq!(abr.current_bitrate_kbps(), 12_000);

        // Clean tick resets streak; queue_backpressure == 4 triggers mild immediately.
        assert_eq!(abr.update(clean), None);
        let d4 = abr
            .update(AbrSample {
                queue_backpressure: 4,
                ..transient_bp2
            })
            .expect("bp=4 triggers mild immediately");
        assert_eq!(d4.reason, "mild_congestion");
        assert_eq!(d4.new_bitrate_kbps, 10_200);

        // queue_backpressure == 5 stays instantaneous severe drop.
        let d5 = abr
            .update(AbrSample {
                queue_backpressure: 5,
                ..transient_bp2
            })
            .expect("bp=5 triggers severe immediately");
        assert_eq!(d5.reason, "severe_congestion");
        assert_eq!(d5.new_bitrate_kbps, 7_140);
    }

    struct XorShift64(u64);
    impl XorShift64 {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
    }

    #[test]
    fn prop_abr_controller_never_stuck_and_adapts_to_baseline_shift() {
        // Counterexample 1a: low max_bitrate_kbps (2000 -> min 500) under persistent congestion
        // previously froze permanently at 1445 kbps because 15% < 250 kbps.
        let mut abr_low = AbrController::new(2_000);
        assert_eq!(abr_low.min_bitrate_kbps(), 800);
        for _ in 0..3 {
            abr_low.update(AbrSample {
                measured_kbps: 1_800,
                rtt_us: 3_000,
                min_rtt_us: 3_000,
                sent_packets: 50,
                active_frames: 10,
                ..Default::default()
            });
        }
        for _ in 0..20 {
            abr_low.update(AbrSample {
                measured_kbps: 1_800,
                rtt_us: 28_000,
                min_rtt_us: 3_000,
                sent_packets: 50,
                active_frames: 10,
                ..Default::default()
            });
        }
        assert_eq!(abr_low.current_bitrate_kbps(), 800);

        let mut abr_tiny = AbrController::new(1_600);
        assert_eq!(abr_tiny.min_bitrate_kbps(), 400);
        for _ in 0..3 {
            abr_tiny.update(AbrSample {
                measured_kbps: 1_500,
                rtt_us: 3_000,
                min_rtt_us: 3_000,
                sent_packets: 50,
                active_frames: 10,
                ..Default::default()
            });
        }
        for _ in 0..20 {
            abr_tiny.update(AbrSample {
                measured_kbps: 1_500,
                rtt_us: 28_000,
                min_rtt_us: 3_000,
                sent_packets: 50,
                active_frames: 10,
                ..Default::default()
            });
        }
        assert_eq!(abr_tiny.current_bitrate_kbps(), 400);

        // Counterexample 1b: baseline RTT shifts from 2.7ms -> 15ms permanently (0% loss);
        // windowed baseline must adapt so ABR recovers to 12000 instead of oscillating forever.
        let mut abr_shift = AbrController::new(12_000);
        for tick in 0..200 {
            let rtt = if tick < 5 { 3_000 } else { 15_000 };
            abr_shift.update(AbrSample {
                rtt_us: rtt,
                min_rtt_us: 2_694,
                sent_packets: 60,
                active_frames: 20,
                ..Default::default()
            });
        }
        assert_eq!(abr_shift.current_bitrate_kbps(), 12_000);

        // Randomized invariants across 300 sequences & max bitrates in [500, 100_000]
        let mut rng = XorShift64(0x5555_aaaa_1111_9999);
        for _ in 0..300 {
            let max_k = 500 + (rng.next() % 99_500) as u32;
            let mut abr = AbrController::new(max_k);
            for _ in 0..40 {
                let sample = AbrSample {
                    measured_kbps: max_k,
                    applied_kbps: None,
                    rtt_us: 1_000 + (rng.next() % 100_000),
                    min_rtt_us: 2_000,
                    sent_packets: 50,
                    lost_packets: rng.next() % 4,
                    congestion_events: rng.next() % 3,
                    queue_backpressure: rng.next() % 6,
                    send_dropped: rng.next() % 2,
                    active_frames: rng.next() % 30,
                    cadence: None,
                };
                if let Some(d) = abr.update(sample) {
                    assert_ne!(d.old_bitrate_kbps, d.new_bitrate_kbps);
                    assert!(d.new_bitrate_kbps >= abr.min_bitrate_kbps());
                    assert!(d.new_bitrate_kbps <= abr.max_bitrate_kbps());
                }
                assert!(abr.current_bitrate_kbps() >= abr.min_bitrate_kbps());
                assert!(abr.current_bitrate_kbps() <= abr.max_bitrate_kbps());
            }
        }
    }

    #[test]
    fn prop_clock_offset_rejects_backward_clock_jump_and_bounds_skew() {
        let mut est = ClockOffsetEstimator::new(16);
        let (off0, rtt0) = est.record_pong(10_000_000, 10_001_500, 10_003_000);
        assert_eq!(rtt0, 3_000);
        // Counterexample: backward wall-clock jump (t3 < t1) must NOT poison best() with rtt=0!
        let (off_bad, rtt_bad) = est.record_pong(20_000_000, 20_000_000, 19_990_000);
        assert_eq!((off_bad, rtt_bad), (off0, rtt0));

        let mut rng = XorShift64(0xfeed_face_cafe_babe);
        for _ in 0..300 {
            let skew = ((rng.next() % 2_000_000_000) as i64) - 1_000_000_000;
            let mut e = ClockOffsetEstimator::new(16);
            let t1 = 5_000_000_000u64;
            let one_way = 1_000 + (rng.next() % 5_000);
            let t2 = ((t1 as i128) + (one_way as i128) + (skew as i128)) as u64;
            let t3 = t1 + one_way * 2;
            let (off, rtt) = e.record_pong(t1, t2, t3);
            assert_eq!(rtt, one_way * 2);
            assert!((off - skew).abs() <= 1);
            // Asymmetric jitter spike must not replace clean min-RTT
            let t2_jit = ((t1 as i128) + 80_000 + (skew as i128)) as u64;
            let (off2, rtt2) = e.record_pong(t1 + 1000, t2_jit, t1 + 1000 + 82_000);
            assert_eq!((off2, rtt2), (off, rtt));
        }
    }

    #[test]
    fn prop_percentile_index_and_latency_stats_exact_eviction() {
        assert_eq!(percentile_index(0, 0.95), 0);
        assert_eq!(percentile_index(1, 0.95), 0);
        assert_eq!(percentile_index(20, 0.95), 18); // strictly < 19 (max)
        for len in 1..=200 {
            let i50 = percentile_index(len, 0.50);
            let i95 = percentile_index(len, 0.95);
            let i99 = percentile_index(len, 0.99);
            assert!(i50 <= i95 && i95 <= i99 && i99 < len);
        }

        let mut stats = LatencyStats::new(600);
        let mut rng = XorShift64(0xabcd_1234_5678_90ef);
        for i in 0..1000u64 {
            let base = 1_000_000 + i * 16_667 + (rng.next() % 2_000);
            let enc = 2_000 + (rng.next() % 12_000);
            let net = 500 + (rng.next() % 10_000);
            let dec = 1_500 + (rng.next() % 8_000);
            stats.push_timestamps(FrameTimestamps {
                capture_us: base,
                encode_done_us: base + enc,
                send_us: base + enc + 50,
                recv_us: base + enc + 50 + net,
                decode_done_us: base + enc + 50 + net + dec,
                present_us: base + enc + 50 + net + dec + 300,
            });
        }
        assert_eq!(stats.len(), 600);
        let rep = stats.report().unwrap();
        assert_eq!(Some(rep.clone()), stats.sorted_report());
        let ex = stats.exact_summaries();
        assert_eq!(rep.encode, ex.encode);
        assert_eq!(rep.net, ex.net);
        assert_eq!(rep.decode, ex.decode);
        assert_eq!(rep.decode_queue, ex.decode_queue);
        assert_eq!(rep.decode_exec, ex.decode_exec);
        assert_eq!(rep.present, ex.present);
        assert_eq!(rep.total, ex.total);
        assert_eq!(rep.jitter, ex.jitter);
        assert_eq!(rep.active_jitter, ex.active_jitter);
        assert_eq!(rep.active_jitter_samples, ex.active_jitter_samples);
        for s in [rep.encode, rep.net, rep.decode, rep.present, rep.total, rep.jitter] {
            assert!(s.p50_ms <= s.p95_ms && s.p95_ms <= s.p99_ms);
        }
    }

    #[test]
    fn percentile_f64_handles_empty_single_and_quantiles() {
        assert_eq!(percentile_f64(&[], 0.50), 0.0);
        assert_eq!(percentile_f64(&[42.5], 0.99), 42.5);
        let vals: Vec<f64> = (0..=100).map(|v| v as f64).collect();
        assert_eq!(percentile_f64(&vals, 0.50), 50.0);
        assert_eq!(percentile_f64(&vals, 0.95), 95.0);
        assert_eq!(percentile_f64(&vals, 0.99), 99.0);
        assert_eq!(percentile_f64(&vals, f64::NAN), 0.0);
    }

    #[test]
    fn counterexample_latency_stats_survives_backward_clock_step() {
        let mut stats = LatencyStats::new(64);
        let mut clock = 10_000_000u64;
        for i in 0..30u64 {
            if i == 15 {
                // Backward NTP wall-clock jump larger than remaining window span (14 * 16.67ms = 233ms < 300ms)
                clock -= 300_000;
            } else {
                clock += 16_667;
            }
            stats.push_timestamps(FrameTimestamps {
                capture_us: clock.saturating_sub(5_000),
                encode_done_us: clock.saturating_sub(3_000),
                send_us: clock.saturating_sub(2_950),
                recv_us: clock.saturating_sub(1_500),
                decode_done_us: clock.saturating_sub(500),
                present_us: clock,
            });
        }
        let rep = stats.report().unwrap();
        assert!(
            (rep.fps - 60.0).abs() < 2.0,
            "expected ~60fps despite backward clock step, got {}",
            rep.fps
        );
        assert!(
            rep.jitter.p95_ms < 1.0,
            "backward clock step polluted jitter p95={}ms",
            rep.jitter.p95_ms
        );
    }

    #[derive(Debug)]
    struct MockGpuSurface {
        gen: u64,
        pixels: Vec<u8>,
    }

    impl GpuCaptureSurface for MockGpuSurface {
        fn device_generation(&self) -> u64 {
            self.gen
        }

        fn download_bgra(&self) -> Result<Vec<u8>> {
            Ok(self.pixels.clone())
        }
    }

    struct MockVideoEncoder {
        seen_seq: Option<u64>,
        seen_bytes: usize,
        seen_key: bool,
    }

    impl VideoEncoder for MockVideoEncoder {
        fn name(&self) -> &'static str {
            "mock"
        }

        fn encode(&mut self, frame: &RawFrame, force_keyframe: bool) -> Result<EncodedPacket> {
            self.seen_seq = Some(frame.seq);
            self.seen_bytes = frame.data.len();
            self.seen_key = force_keyframe;
            Ok(EncodedPacket {
                header: VideoFrameHeader {
                    seq: frame.seq,
                    width: frame.width,
                    height: frame.height,
                    codec: localdesk_proto::VideoCodec::H264,
                    chroma: localdesk_proto::ChromaFormat::Yuv444,
                    is_keyframe: force_keyframe,
                    timestamps: FrameTimestamps {
                        capture_us: frame.capture_us,
                        ..Default::default()
                    },
                    payload_len: 1,
                },
                payload: Bytes::from_static(&[0x01]),
            })
        }
    }

    #[test]
    fn captured_frame_accessors_and_gpu_fallback_encode_work() {
        let pixels = vec![7u8; 4 * 2 * 2];
        let mut gpu = CapturedFrame::Gpu(GpuRawFrame {
            seq: 11,
            width: 2,
            height: 2,
            stride: 8,
            format: PixelFormat::Bgra,
            dirty_rects: Vec::new(),
            capture_us: 1234,
            surface: Arc::new(MockGpuSurface {
                gen: 5,
                pixels: pixels.clone(),
            }),
        });
        assert_eq!(gpu.seq(), 11);
        assert_eq!((gpu.width(), gpu.height()), (2, 2));
        assert_eq!(gpu.capture_us(), 1234);
        gpu.set_seq(42);
        gpu.set_capture_us(5678);
        assert_eq!(gpu.seq(), 42);
        assert_eq!(gpu.capture_us(), 5678);

        let CapturedFrame::Gpu(ref g) = gpu else {
            panic!("expected a GPU frame");
        };
        assert_eq!(g.surface.device_generation(), 5);
        assert!(g.surface.addref_d3d11_device().is_none());
        // SAFETY: this mock never dereferences the stand-in texture.
        let mut texture = 0u8;
        let dst = unsafe {
            BorrowedD3d11Texture::from_raw(std::ptr::from_mut(&mut texture).cast(), 0, 5)
        };
        assert!(g.surface.copy_to_d3d11_texture(dst.unwrap()).is_err());

        let cpu_converted = g.to_cpu_raw_frame().unwrap();
        assert_eq!(cpu_converted.seq, 42);
        assert_eq!(cpu_converted.capture_us, 5678);
        assert_eq!(cpu_converted.data, pixels);

        let mut enc = MockVideoEncoder {
            seen_seq: None,
            seen_bytes: 0,
            seen_key: false,
        };
        let pkt = enc.encode_captured(&gpu, true).unwrap();
        assert_eq!(pkt.header.seq, 42);
        assert!(pkt.header.is_keyframe);
        assert_eq!(enc.seen_seq, Some(42));
        assert_eq!(enc.seen_bytes, 16);
        assert!(enc.seen_key);

        assert!(gpu.into_recyclable_buffer().is_none());
        let cpu = CapturedFrame::Cpu(cpu_converted);
        assert_eq!(cpu.into_recyclable_buffer().map(|b| b.len()), Some(16));
    }

    #[test]
    fn latency_stats_pop_front_updates_len_and_report() {
        let mut stats = LatencyStats::new(4);
        assert!(stats.pop_front().is_none());

        stats.push_timestamps(FrameTimestamps {
            capture_us: 1_000,
            encode_done_us: 2_000,
            send_us: 2_000,
            recv_us: 3_000,
            decode_done_us: 4_000,
            present_us: 5_000,
        });
        stats.push_timestamps(FrameTimestamps {
            capture_us: 20_000,
            encode_done_us: 23_000,
            send_us: 23_000,
            recv_us: 25_000,
            decode_done_us: 28_000,
            present_us: 29_000,
        });
        assert_eq!(stats.len(), 2);

        let popped = stats.pop_front().expect("first sample");
        assert_eq!(popped.present_us, 5_000);
        assert_eq!(stats.len(), 1);
        let rep = stats.report().expect("remaining sample");
        assert_eq!(rep.sample_count, 1);
        assert!((rep.encode.p50_ms - 3.0).abs() < 1e-6);

        let popped2 = stats.pop_front().expect("second sample");
        assert_eq!(popped2.present_us, 29_000);
        assert!(stats.is_empty());
        assert!(stats.report().is_none());
    }

    #[test]
    #[ignore = "benchmark"]
    fn bench_latency_stats_and_quality_honest() {
        use std::hint::black_box;
        use std::time::Instant;

        fn print_stats(label: &str, unit: &str, vals: &[f64]) {
            let mut s = vals.to_vec();
            s.sort_by(|a, b| a.total_cmp(b));
            let n = s.len();
            let med = if n % 2 == 1 {
                s[n / 2]
            } else {
                0.5 * (s[n / 2 - 1] + s[n / 2])
            };
            let mean = s.iter().sum::<f64>() / (n as f64);
            println!(
                "{label:<52} n={n} min={:.3} med={med:.3} mean={mean:.3} max={:.3} {unit}",
                s[0],
                s[n - 1]
            );
        }

        let mut rng = XorShift64(0xCAFE_BABE_1234_5678);
        let mut t = 1_700_000_000_000_000u64;
        let real_72k: Vec<FrameTimestamps> = (0..72_000)
            .map(|_| {
                let r = rng.next();
                let spike = if (r & 0x3f) == 0 {
                    30_000 + (rng.next() % 130_000)
                } else if (r & 0x0f) == 0 {
                    8_000 + (rng.next() % 17_000)
                } else {
                    0
                };
                let dt = 15_500 + (rng.next() % 3_000) + spike / 4;
                t += dt;
                let enc = 5_200 + (rng.next() % 3_500) + spike / 4;
                let sg = 60 + (rng.next() % 250);
                let net = 1_800 + (rng.next() % 14_000) + spike / 2;
                let dec = 3_800 + (rng.next() % 3_200) + spike / 4;
                let pres = 200 + (rng.next() % 1_200);
                FrameTimestamps {
                    capture_us: t,
                    encode_done_us: t + enc,
                    send_us: t + enc + sg,
                    recv_us: t + enc + sg + net,
                    decode_done_us: t + enc + sg + net + dec,
                    present_us: t + enc + sg + net + dec + pres,
                }
            })
            .collect();

        // 1. push_timestamps per-frame overhead
        {
            let mut stats = LatencyStats::new(600);
            let mut trials = Vec::with_capacity(30);
            for tr in 0..33 {
                let t0 = Instant::now();
                for w in 0..100usize {
                    stats.clear();
                    let base = (w * 180) % 50_000;
                    for &ts in &real_72k[base..base + 180] {
                        stats.push_timestamps(black_box(ts));
                    }
                }
                let ns = t0.elapsed().as_nanos() as f64 / 18_000.0;
                black_box(stats.len());
                if tr >= 3 {
                    trials.push(ns);
                }
            }
            print_stats("LatencyStats::push (cap=600, 180f/win)", "ns/push", &trials);
        }
        {
            let mut stats = LatencyStats::new(36_000);
            for &ts in &real_72k[0..36_000] {
                stats.push_timestamps(ts);
            }
            let mut trials = Vec::with_capacity(30);
            for tr in 0..33 {
                let t0 = Instant::now();
                for &ts in &real_72k[36_000..72_000] {
                    stats.push_timestamps(black_box(ts));
                }
                let ns = t0.elapsed().as_nanos() as f64 / 36_000.0;
                black_box(stats.len());
                if tr >= 3 {
                    trials.push(ns);
                }
            }
            print_stats("LatencyStats::push (cap=36000, evict)", "ns/push", &trials);
        }

        // 2. report() warm & 32 MiB LLC-flushed cold single-shot
        let mut llc_buf = vec![0u8; 32 * 1024 * 1024];
        for &(cap, fill, reps_warm, tag) in &[
            (120usize, 120usize, 500usize, "cap=120 fill=120"),
            (600, 180, 500, "cap=600 fill=180"),
            (36_000, 36_000, 20, "cap=36000 fill=36000"),
        ] {
            let mut stats = LatencyStats::new(cap);
            for &ts in &real_72k[0..fill] {
                stats.push_timestamps(ts);
            }
            let mut warm = Vec::with_capacity(30);
            for tr in 0..33 {
                let t0 = Instant::now();
                for _ in 0..reps_warm {
                    black_box(stats.report().unwrap());
                }
                let us = t0.elapsed().as_secs_f64() * 1e6 / (reps_warm as f64);
                if tr >= 3 {
                    warm.push(us);
                }
            }
            print_stats(&format!("report WARM real {tag}"), "us/rep", &warm);

            let mut cold = Vec::with_capacity(30);
            for tr in 0..33u8 {
                let mut acc = 0u64;
                for (i, b) in llc_buf.iter_mut().enumerate().step_by(64) {
                    *b = b.wrapping_add(tr).wrapping_add((i >> 6) as u8);
                    acc = acc.wrapping_add(*b as u64);
                }
                black_box(acc);
                let t0 = Instant::now();
                let r = black_box(stats.report().unwrap());
                let us = t0.elapsed().as_secs_f64() * 1e6;
                black_box(r);
                if tr >= 3 {
                    cold.push(us);
                }
            }
            print_stats(&format!("report COLD real {tag}"), "us/rep", &cold);
        }

        // 3. evaluate_bgra_quality 1080p
        let cap = FineTextCapturer::new(1920, 1080);
        let ref_bgra = cap.base_bgra().to_vec();
        let mut cand_bgra = ref_bgra.clone();
        for (i, px) in cand_bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let d = ((i % 7) as i16) - 3;
            px[0] = (px[0] as i16 + d).clamp(0, 255) as u8;
            px[1] = (px[1] as i16 - d / 2).clamp(0, 255) as u8;
            px[2] = (px[2] as i16 + d / 2).clamp(0, 255) as u8;
        }
        let mut q_trials = Vec::with_capacity(20);
        let mut last_q = None;
        for tr in 0..22 {
            let t0 = Instant::now();
            let q = evaluate_bgra_quality(black_box(&ref_bgra), black_box(&cand_bgra), 1920, 1080);
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            last_q = Some(black_box(q));
            if tr >= 2 {
                q_trials.push(ms);
            }
        }
        print_stats("evaluate_bgra_quality (1080p perturbed)", "ms/frame", &q_trials);
        let q = last_q.unwrap();
        println!(
            "QUALITY_METRICS: ssim={:.6} psnr_rgb={:.4} psnr_chroma={:.4} stroke={:.6}",
            q.ssim_luma, q.psnr_rgb_db, q.psnr_colored_chroma_db, q.stroke_retention
        );
    }
}

#[cfg(test)]
#[path = "../../pbt.rs"]
pub mod pbt;

#[cfg(test)]
#[test]
fn pbt_vfr_spike() {
    crate::pbt::check(|c| {
        let mut abr = AbrController::new(12000);
        let s = AbrSample {
            cadence: Some(AbrCadence {
                max_fps: 60,
                interval_us: 500000,
            }),
            active_frames: 3 + c.at(0) % 9,
            measured_kbps: 2700 + (c.at(1) % 3000) as u32,
            rtt_us: 20000,
            min_rtt_us: 5000,
            sent_packets: 120,
            ..Default::default()
        };
        for _ in 0..3 {
            assert!(abr.update(s).is_none());
        }
        assert!(abr
            .update(AbrSample {
                rtt_us: 150000 + c.at(2) % 50000,
                queue_backpressure: c.at(3) % 9,
                ..s
            })
            .is_none());
        assert_eq!(abr.current_bitrate_kbps(), 12000);
    });
}

#[cfg(test)]
#[test]
fn pbt_congestion_policy() {
    crate::pbt::check(|c| {
        let mut abr = AbrController::new(500 + (c.at(0) % 60000) as u32);
        for &x in &c.0 {
            let before = abr.current_bitrate_kbps();
            let s = AbrSample {
                active_frames: x % 32,
                sent_packets: 150,
                lost_packets: (x >> 12) % 4,
                rtt_us: x % 200000,
                queue_backpressure: (x >> 9) % 8,
                measured_kbps: (x >> 4) as u32 % 60000,
                cadence: Some(AbrCadence {
                    max_fps: 60,
                    interval_us: 500000,
                }),
                ..Default::default()
            };
            let result = abr.update_with_policy(s, |_| match x % 3 {
                0 => AbrAdmission::Reject,
                1 => AbrAdmission::Defer,
                _ => AbrAdmission::Publish,
            });
            if x % 3 != 2 {
                assert!(result.is_none());
                assert_eq!(abr.current_bitrate_kbps(), before);
            }
            assert!((abr.min_bitrate_kbps()..=abr.max_bitrate_kbps())
                .contains(&abr.current_bitrate_kbps()));
            let p = EncodePressure {
                pending_us: x % 50000,
                queued: x as usize % 5,
                rtt_rise_us: x % 20000,
                recent_bytes: x as usize,
                target_kbps: before,
            };
            assert!(!p.defer(true, 0));
            if p.pending_us >= 25000 {
                assert!(p.defer(false, 0));
            }
            if p.pending_us < 4000 {
                assert!(!p.defer(false, 1));
            }
        }
    });
}

#[cfg(test)]
#[test]
fn pbt_clock_and_window() {
    crate::pbt::check(|c| {
        let mut estimate = ClockOffsetEstimator::new(16);
        let mut stats = LatencyStats::new(1 + c.at(0) as usize % 420);
        for (i, &x) in c.0.iter().cycle().take(c.0.len() * 9).enumerate() {
            let t = c.at(i % 5);
            let host = x.rotate_left(32);
            let prior = estimate.best();
            estimate.record_pong(t, host, x);
            if x < t {
                assert_eq!(estimate.best(), prior);
            }
            stats.push_timestamps(FrameTimestamps {
                capture_us: t,
                encode_done_us: x,
                send_us: x,
                recv_us: host,
                decode_done_us: x / 2,
                present_us: if i % 7 == 0 { 0 } else { x },
            });
        }
        assert_eq!(stats.report(), stats.sorted_report());
        for _ in 0..c.at(1) % 8 {
            stats.pop_front();
        }
        assert_eq!(stats.report(), stats.sorted_report());
    });
}
