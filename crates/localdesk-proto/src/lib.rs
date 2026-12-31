use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use bincode::Options as _;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Clear the current buffer, including when the caller is about to drop it.
/// Does not erase copies or memory released by earlier reallocations.
pub fn zeroize_volatile_bytes(bytes: &mut [u8]) {
    for b in bytes {
        // SAFETY: the byte is exclusively borrowed for this store.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

pub fn zeroize_volatile_str(text: &mut str) {
    // SAFETY: all bytes are zeroed before returning, leaving valid UTF-8.
    zeroize_volatile_bytes(unsafe { text.as_bytes_mut() });
}

pub mod bitstream;
pub mod keymap;
mod pointer;

pub use pointer::{BoundaryMoves, PointerAction, PointerCommand, PointerMove, PointerOrder};

/// Maximum serialized byte size of a single control message or frame header.
pub const MAX_CONTROL_MSG_LEN: usize = 1024 * 1024;

/// Maximum byte size of a single encoded video frame payload (16 MiB).
pub const MAX_VIDEO_PAYLOAD_LEN: usize = 16 * 1024 * 1024;

/// Maximum UTF-8 byte length accepted for clipboard text synchronization (256 KiB).
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 256 * 1024;

/// Maximum encoded PNG byte length accepted for out-of-band clipboard image sync (16 MiB).
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 16 * 1024 * 1024;

/// Standard 8-byte PNG file signature.
pub const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Returns `true` if `bytes` begins with the 8-byte PNG signature and is within `MAX_CLIPBOARD_IMAGE_BYTES`.
pub fn is_valid_png_header(bytes: &[u8]) -> bool {
    bytes.len() <= MAX_CLIPBOARD_IMAGE_BYTES && bytes.starts_with(&PNG_SIGNATURE)
}

/// Returns `true` when clipboard text is absent, empty, or merely an accompanying image URI/path
/// (e.g. browser/chat/file-manager metadata placed alongside a bitmap), so image sync takes priority.
pub fn should_prefer_clipboard_image_over_text(text: Option<&str>) -> bool {
    let Some(raw) = text else {
        return true;
    };
    let s = raw.trim();
    if s.is_empty() {
        return true;
    }
    if s.contains('\n') || s.contains('\r') {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("file://") || lower.starts_with("data:image/") {
        return true;
    }
    if (lower.starts_with("http://") || lower.starts_with("https://"))
        && !s.chars().any(char::is_whitespace)
    {
        return true;
    }
    let path_part = lower
        .split(['?', '#'])
        .next()
        .unwrap_or(&lower);
    let has_img_ext = [".png", ".jpg", ".jpeg", ".webp", ".bmp", ".gif"]
        .iter()
        .any(|ext| path_part.ends_with(ext));
    has_img_ext && (!s.chars().any(char::is_whitespace) || s.contains('/') || s.contains('\\'))
}

/// Maximum cursor bitmap width or height in pixels.
pub const MAX_CURSOR_DIM: u32 = 256;

/// Maximum RGBA8888 cursor bitmap byte size (256x256x4 = 256 KiB).
pub const MAX_CURSOR_IMAGE_BYTES: usize = (MAX_CURSOR_DIM as usize) * (MAX_CURSOR_DIM as usize) * 4;

/// Computes a deterministic 64-bit FNV-1a hash for a normalized RGBA8888 cursor shape.
pub fn cursor_shape_hash(
    width: u32,
    height: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    rgba: &[u8],
) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for bytes in [
        width.to_le_bytes(),
        height.to_le_bytes(),
        hotspot_x.to_le_bytes(),
        hotspot_y.to_le_bytes(),
    ] {
        for b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    for &b in rgba {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Reserved `ControlMsg::Hello.client_name` used by `localdesk unlock` so the Host can
/// process remote unlock over an isolated control session without evicting an active Viewer.
pub const UNLOCK_CLIENT_NAME: &str = "__localdesk_unlock__";

/// Errors produced when serializing or deserializing protocol messages.
#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("payload length {len} exceeds maximum {max_len}")]
    FrameTooLarge { len: usize, max_len: usize },

    #[error("framed message truncated: expected {expected} bytes, got {actual}")]
    Truncated { expected: usize, actual: usize },

    #[error("expected pointer epoch {expected}, got {actual}")]
    PointerEpoch { expected: u32, actual: u32 },

    #[error("bincode error: {0}")]
    Bincode(#[from] bincode::Error),
}

/// Returns microseconds elapsed since the Unix epoch (`1970-01-01T00:00:00Z`).
///
/// Used for same-host cross-process loopback latency measurements where Host
/// and Viewer run in separate processes.
pub fn unix_now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// Per-frame pipeline timestamps in microseconds (Unix epoch).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameTimestamps {
    pub capture_us: u64,
    pub encode_done_us: u64,
    pub send_us: u64,
    pub recv_us: u64,
    pub decode_done_us: u64,
    pub present_us: u64,
}

/// Video codec identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Hevc,
}

/// Chroma subsampling format negotiated or tagged per frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChromaFormat {
    Yuv420,
    Yuv444,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StreamProfile {
    pub codec: VideoCodec,
    pub chroma: ChromaFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionRole {
    Control,
    ObserveOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCapabilities {
    /// 按客户端解码偏好从高到低排序
    pub preferred_profiles: Vec<StreamProfile>,
    /// true 表示纯控制/状态会话，Host 跳过视频采集与编码
    pub video_disabled: bool,
    /// 是否接受编码器开启 Intra-Refresh（Desktop=true；Web/Mobile 探针通过前默认 false）
    pub allow_intra_refresh: bool,
    /// 关键帧是否必须内联 Annex-B SPS/PPS/VPS
    pub require_inline_headers: bool,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub max_fps: Option<u32>,
    pub role: SessionRole,
    /// 预留字段，当前须为空
    pub audio_codecs: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NegotiatedVideo {
    Disabled,
    Stream {
        codec: VideoCodec,
        chroma: ChromaFormat,
        intra_refresh: bool,
    },
}

impl ClientCapabilities {
    pub fn mobile() -> Self {
        Self {
            preferred_profiles: vec![StreamProfile { codec: VideoCodec::H264, chroma: ChromaFormat::Yuv420 }],
            video_disabled: false, allow_intra_refresh: false, require_inline_headers: true,
            max_width: None, max_height: None, max_fps: None,
            role: SessionRole::Control, audio_codecs: Vec::new(),
        }
    }

    pub fn desktop() -> Self {
        use ChromaFormat::*;
        use VideoCodec::*;
        Self {
            preferred_profiles: [(Hevc,Yuv444),(H264,Yuv444),(H264,Yuv420),(Hevc,Yuv420)]
                .map(|(codec,chroma)| StreamProfile { codec, chroma }).into(),
            video_disabled: false, allow_intra_refresh: true, require_inline_headers: true,
            max_width: None, max_height: None, max_fps: None,
            role: SessionRole::Control, audio_codecs: Vec::new(),
        }
    }
}

/// Raw pixel layout used between capturer, encoder, decoder, and renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PixelFormat {
    Bgra,
    Nv12,
    I420,
    I444,
}

/// Screen damage / dirty region rectangle in pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Wire header preceding every encoded video frame payload on the video channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoFrameHeader {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub codec: VideoCodec,
    pub chroma: ChromaFormat,
    pub is_keyframe: bool,
    pub timestamps: FrameTimestamps,
    pub payload_len: u32,
}

/// Mouse button identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

/// Input event sent from Viewer to Host.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    Key { scancode: u32, pressed: bool },
    MouseMoveAbs { x: f32, y: f32 },
    MouseButton { button: MouseButton, pressed: bool },
    MouseWheel { dx: i32, dy: i32 },
    ReleaseAll,
}

impl std::fmt::Debug for InputEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Key { pressed, .. } => f
                .debug_struct("Key")
                .field("scancode", &"<redacted>")
                .field("pressed", pressed)
                .finish(),
            Self::MouseMoveAbs { x, y } => f
                .debug_struct("MouseMoveAbs")
                .field("x", x)
                .field("y", y)
                .finish(),
            Self::MouseButton { button, pressed } => f
                .debug_struct("MouseButton")
                .field("button", button)
                .field("pressed", pressed)
                .finish(),
            Self::MouseWheel { dx, dy } => f
                .debug_struct("MouseWheel")
                .field("dx", dx)
                .field("dy", dy)
                .finish(),
            Self::ReleaseAll => f.write_str("ReleaseAll"),
        }
    }
}

/// Summary metadata for a single capture monitor exposed to a connected Viewer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfoMsg {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
}

/// Control messages exchanged over the reliable bidirectional QUIC control stream.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlMsg {
    Hello {
        pairing_token: String,
        client_name: String,
    },
    Welcome {
        host_name: String,
        width: u32,
        height: u32,
        codec: VideoCodec,
        encoder_name: String,
        chroma: ChromaFormat,
    },
    Reject {
        reason: String,
    },
    RequestKeyframe {
        reason: String,
    },
    Input(InputEvent),
    CursorPos {
        x: f32,
        y: f32,
        visible: bool,
    },
    ClipboardText(String),
    Ping {
        client_us: u64,
    },
    Pong {
        client_us: u64,
        host_us: u64,
    },
    /// Host availability/lock state transition pushed to the connected Viewer.
    HostStatus {
        locked: bool,
        can_unlock: bool,
    },
    /// One-shot desktop unlock credential sent over the authenticated TLS/QUIC channel.
    UnlockRequest {
        password: String,
    },
    /// Result of an out-of-band Host unlock attempt.
    UnlockResult {
        ok: bool,
        message: String,
    },
    /// Remote pointer bitmap (tightly packed RGBA8888) and hotspot pushed out-of-band.
    CursorShape {
        shape_hash: u64,
        width: u32,
        height: u32,
        hotspot_x: i32,
        hotspot_y: i32,
        rgba: Vec<u8>,
        visible: bool,
    },
    /// Snapshot of host monitors and the currently captured monitor index.
    MonitorList {
        monitors: Vec<MonitorInfoMsg>,
        active_index: u32,
    },
    /// Request the host to switch live capture to the specified monitor index.
    SwitchMonitor {
        index: u32,
    },
    /// Pause or resume active video frame streaming (e.g., when Viewer window is minimized).
    SetStreaming {
        paused: bool,
    },
    /// Host input injection availability / privilege block transition pushed to the Viewer.
    InputBlockStatus {
        blocked: bool,
        reason: String,
    },
    Pointer {
        epoch: u32,
        command: PointerCommand,
        previous: Option<PointerMove>,
    },
    MatchResolution {
        width: u32,
        height: u32,
    },
    ResolutionMatchResult {
        applied: bool,
        width: u32,
        height: u32,
        reason: String,
    },
    HelloV5 {
        pairing_token: String,
        client_name: String,
        capabilities: ClientCapabilities,
    },
    WelcomeV5 {
        host_name: String,
        width: u32,
        height: u32,
        video: NegotiatedVideo,
        encoder_name: String,
        supported_profiles: Vec<StreamProfile>,
    },
}

impl ControlMsg {
    pub fn is_v5_only(&self) -> bool {
        matches!(self, Self::HelloV5 { .. } | Self::WelcomeV5 { .. })
    }

    pub fn is_v4_only(&self) -> bool {
        matches!(
            self,
            Self::MatchResolution { .. } | Self::ResolutionMatchResult { .. }
        )
    }
}

impl std::fmt::Debug for ControlMsg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MatchResolution { width, height } => f
                .debug_struct("MatchResolution")
                .field("width", width)
                .field("height", height)
                .finish(),
            Self::ResolutionMatchResult {
                applied,
                width,
                height,
                reason,
            } => f
                .debug_struct("ResolutionMatchResult")
                .field("applied", applied)
                .field("width", width)
                .field("height", height)
                .field("reason", reason)
                .finish(),
            Self::HelloV5 { client_name, capabilities, .. } => f.debug_struct("HelloV5")
                .field("pairing_token", &"<redacted>")
                .field("client_name", client_name)
                .field("capabilities", capabilities).finish(),
            Self::WelcomeV5 { host_name, width, height, video, encoder_name, supported_profiles } =>
                f.debug_struct("WelcomeV5").field("host_name", host_name)
                .field("width", width).field("height", height).field("video", video)
                .field("encoder_name", encoder_name).field("supported_profiles", supported_profiles).finish(),
            Self::Hello { client_name, .. } => f
                .debug_struct("Hello")
                .field("pairing_token", &"<redacted>")
                .field("client_name", client_name)
                .finish(),
            Self::Welcome {
                host_name,
                width,
                height,
                codec,
                encoder_name,
                chroma,
            } => f
                .debug_struct("Welcome")
                .field("host_name", host_name)
                .field("width", width)
                .field("height", height)
                .field("codec", codec)
                .field("encoder_name", encoder_name)
                .field("chroma", chroma)
                .finish(),
            Self::Reject { reason } => f.debug_struct("Reject").field("reason", reason).finish(),
            Self::RequestKeyframe { reason } => f
                .debug_struct("RequestKeyframe")
                .field("reason", reason)
                .finish(),
            Self::Pointer {
                epoch,
                command,
                previous,
            } => f
                .debug_struct("Pointer")
                .field("epoch", epoch)
                .field("command", command)
                .field("previous", previous)
                .finish(),
            Self::Input(ev) => f.debug_tuple("Input").field(ev).finish(),
            Self::CursorPos { x, y, visible } => f
                .debug_struct("CursorPos")
                .field("x", x)
                .field("y", y)
                .field("visible", visible)
                .finish(),
            Self::CursorShape {
                shape_hash,
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba,
                visible,
            } => f
                .debug_struct("CursorShape")
                .field("shape_hash", shape_hash)
                .field("width", width)
                .field("height", height)
                .field("hotspot_x", hotspot_x)
                .field("hotspot_y", hotspot_y)
                .field("rgba_len", &rgba.len())
                .field("visible", visible)
                .finish(),
            Self::ClipboardText(text) => f
                .debug_struct("ClipboardText")
                .field("len", &text.len())
                .field("text", &"<redacted>")
                .finish(),
            Self::Ping { client_us } => f
                .debug_struct("Ping")
                .field("client_us", client_us)
                .finish(),
            Self::Pong { client_us, host_us } => f
                .debug_struct("Pong")
                .field("client_us", client_us)
                .field("host_us", host_us)
                .finish(),
            Self::HostStatus { locked, can_unlock } => f
                .debug_struct("HostStatus")
                .field("locked", locked)
                .field("can_unlock", can_unlock)
                .finish(),
            Self::UnlockRequest { .. } => f
                .debug_struct("UnlockRequest")
                .field("password", &"<redacted>")
                .finish(),
            Self::UnlockResult { ok, message } => f
                .debug_struct("UnlockResult")
                .field("ok", ok)
                .field("message", message)
                .finish(),
            Self::MonitorList {
                monitors,
                active_index,
            } => f
                .debug_struct("MonitorList")
                .field("count", &monitors.len())
                .field("active_index", active_index)
                .finish(),
            Self::SwitchMonitor { index } => f
                .debug_struct("SwitchMonitor")
                .field("index", index)
                .finish(),
            Self::SetStreaming { paused } => f
                .debug_struct("SetStreaming")
                .field("paused", paused)
                .finish(),
            Self::InputBlockStatus { blocked, reason } => f
                .debug_struct("InputBlockStatus")
                .field("blocked", blocked)
                .field("reason", reason)
                .finish(),
        }
    }
}

/// Tracks currently pressed keys and mouse buttons to guarantee clean release on
/// disconnect or focus loss (anti-stuck-key state machine).
#[derive(Debug, Default)]
pub struct InputStateTracker {
    pressed_keys: HashSet<u32>,
    pressed_buttons: HashSet<MouseButton>,
}

impl InputStateTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Updates internal pressed state according to an incoming or outgoing event.
    pub fn apply(&mut self, event: &InputEvent) {
        match *event {
            InputEvent::Key { scancode, pressed } => {
                if pressed {
                    self.pressed_keys.insert(scancode);
                } else {
                    self.pressed_keys.remove(&scancode);
                }
            }
            InputEvent::MouseButton { button, pressed } => {
                if pressed {
                    self.pressed_buttons.insert(button);
                } else {
                    self.pressed_buttons.remove(&button);
                }
            }
            InputEvent::ReleaseAll => {
                self.pressed_keys.clear();
                self.pressed_buttons.clear();
            }
            InputEvent::MouseMoveAbs { .. } | InputEvent::MouseWheel { .. } => {}
        }
    }

    pub fn is_unmatched_release(&self, event: &InputEvent) -> bool {
        match *event {
            InputEvent::Key { scancode, pressed: false } => !self.pressed_keys.contains(&scancode),
            InputEvent::MouseButton { button, pressed: false } => !self.pressed_buttons.contains(&button),
            _ => false,
        }
    }

    /// Plan deterministic releases without forgetting inputs a device may refuse to release.
    pub fn pending_releases(&self) -> Vec<InputEvent> {
        let mut keys: Vec<u32> = self.pressed_keys.iter().copied().collect();
        keys.sort_unstable();

        let mut events: Vec<InputEvent> = keys
            .into_iter()
            .map(|scancode| InputEvent::Key {
                scancode,
                pressed: false,
            })
            .collect();

        for button in [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::X1,
            MouseButton::X2,
        ] {
            if self.pressed_buttons.contains(&button) {
                events.push(InputEvent::MouseButton {
                    button,
                    pressed: false,
                });
            }
        }

        events
    }

    pub fn release_all(&mut self) -> Vec<InputEvent> {
        let events = self.pending_releases();
        self.apply(&InputEvent::ReleaseAll);
        events
    }

    pub fn has_pressed_buttons(&self) -> bool {
        !self.pressed_buttons.is_empty()
    }

    /// Returns the number of currently held keys and mouse buttons.
    pub fn active_count(&self) -> usize {
        self.pressed_keys.len() + self.pressed_buttons.len()
    }
}

/// Loop-safe, size-bounded text clipboard state filter.
///
/// Tracks the most recently synchronized clipboard payload so writing remote text
/// into the local OS clipboard never echoes back to the sender as a new local change.
#[derive(Debug, Default)]
pub struct ClipboardGuard {
    last_synced: Option<String>,
}

impl ClipboardGuard {
    pub fn new() -> Self {
        Self::default()
    }

    fn filter_and_record(&mut self, text: &str) -> Option<String> {
        if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return None;
        }
        if self.last_synced.as_deref() == Some(text) {
            return None;
        }
        self.last_synced = Some(text.to_string());
        Some(text.to_string())
    }

    /// Returns `Some(text)` if a locally observed clipboard change should be sent
    /// to the peer (non-empty, `<= MAX_CLIPBOARD_TEXT_BYTES`, and not matching `last_synced`).
    pub fn should_send_local(&mut self, text: &str) -> Option<String> {
        self.filter_and_record(text)
    }

    /// Returns `Some(text)` if a peer `ClipboardText` payload should be applied to
    /// the local OS clipboard, recording it to suppress echo feedback.
    pub fn accept_remote(&mut self, text: &str) -> Option<String> {
        self.filter_and_record(text)
    }
}

/// Loop-safe, size-bounded PNG clipboard image filter using a compact 128-bit fingerprint.
///
/// Stores a non-cryptographic 128-bit fingerprint and length rather than retaining multi-megabyte image
/// buffers in memory so echo suppression remains O(1) RAM.
#[derive(Debug, Default)]
pub struct ClipboardImageGuard {
    last_synced: Option<(u64, u64, usize)>,
}

/// XOR starting at the first byte of a WebSocket frame or a multiple-of-four offset.
pub fn xor_mask(data: &mut [u8], mask: [u8; 4]) {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: feature detected, both operations stay in a complete 32-byte block.
        return unsafe { unmask_avx2(data, mask) };
    }
    unmask_words(data, mask);
}

fn unmask_words(data: &mut [u8], mask: [u8; 4]) {
    let (words, tail) = data.as_chunks_mut::<8>();
    let key = u64::from(u32::from_ne_bytes(mask)) * 0x1_0000_0001;
    for word in words {
        *word = (u64::from_ne_bytes(*word) ^ key).to_ne_bytes();
    }
    for (i, b) in tail.iter_mut().enumerate() {
        *b ^= mask[i % 4];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn unmask_avx2(data: &mut [u8], mask: [u8; 4]) {
    use std::arch::x86_64::*;
    let (blocks, tail) = data.as_chunks_mut::<32>();
    let key = _mm256_set1_epi32(i32::from_ne_bytes(mask));
    for b in blocks {
        let p = b.as_mut_ptr().cast();
        unsafe {
            _mm256_storeu_si256(p, _mm256_xor_si256(_mm256_loadu_si256(p), key));
        }
    }
    unmask_words(tail, mask);
}

impl ClipboardImageGuard {
    pub fn new() -> Self {
        Self::default()
    }

    fn fingerprint(bytes: &[u8]) -> (u64, u64, usize) {
        const M: [u64; 8] = [
            0x9e37_79b9_7f4a_7c15,
            0xbf58_476d_1ce4_e5b9,
            0x94d0_49bb_1331_11eb,
            0xd6e8_feb8_6659_fd93,
            0xa076_1d64_78bd_642f,
            0xe703_7ed1_a0b4_28db,
            0x8ebc_6af0_9c88_c6e3,
            0x5899_65cc_7537_4c7b,
        ];
        const S: [u64; 8] = [
            0x243f_6a88_85a3_08d3,
            0x1319_8a2e_0370_7344,
            0xa409_3822_299f_31d0,
            0x082e_fa98_ec4e_6c89,
            0x4528_21e6_38d0_1377,
            0xbe54_66cf_34e9_0c6c,
            0xc0ac_29b7_c97c_50dd,
            0x3f84_d5b5_b547_0917,
        ];

        #[inline]
        fn fold64(mut z: u64) -> u64 {
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        let mut lanes = S;
        let (chunks, rem) = bytes.as_chunks::<64>();
        for c in chunks {
            for (i, &word) in c.as_chunks::<8>().0.iter().enumerate() {
                let w = u64::from_le_bytes(word);
                lanes[i] = (lanes[i] ^ w).wrapping_mul(M[i]);
                lanes[i] = lanes[i].rotate_left(17);
            }
        }
        for (j, &b) in rem.iter().enumerate() {
            let i = j & 7;
            lanes[i] = (lanes[i] ^ u64::from(b)).wrapping_mul(M[i]);
        }
        let len = bytes.len();
        let mut a = 0x243f_6a88_85a3_08d3u64 ^ (len as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut b = 0x1319_8a2e_0370_7344u64 ^ (len as u64).rotate_left(32);
        for i in (0..8).step_by(2) {
            a ^= fold64(lanes[i] ^ lanes[i + 1].rotate_left(29) ^ (i as u64 + 1));
            b = b.wrapping_add(fold64(
                lanes[i + 1] ^ lanes[i].rotate_left(41) ^ (i as u64 + 9),
            ));
        }
        a = fold64(a ^ b.rotate_left(13));
        b = fold64(b ^ a.rotate_left(29));
        (a, b, len)
    }

    fn filter_and_record(&mut self, png: &[u8]) -> bool {
        if !is_valid_png_header(png) {
            return false;
        }
        let fp = Self::fingerprint(png);
        if self.last_synced == Some(fp) {
            return false;
        }
        self.last_synced = Some(fp);
        true
    }

    /// Returns `true` if a locally observed PNG image should be sent to the peer.
    pub fn should_send_local(&mut self, png: &[u8]) -> bool {
        self.filter_and_record(png)
    }

    /// Returns `true` if a peer PNG image should be applied locally (recording it to prevent echo).
    pub fn accept_remote(&mut self, png: &[u8]) -> bool {
        self.filter_and_record(png)
    }
}

/// Serializes `value` with a 4-byte little-endian length prefix, enforcing `max_len`.
pub fn encode_framed<T: Serialize>(value: &T, max_len: usize) -> Result<Vec<u8>, ProtoError> {
    let payload_len_u64 = bincode::serialized_size(value)?;
    let payload_len = usize::try_from(payload_len_u64).map_err(|_| ProtoError::FrameTooLarge {
        len: usize::MAX,
        max_len,
    })?;
    if payload_len > max_len {
        return Err(ProtoError::FrameTooLarge {
            len: payload_len,
            max_len,
        });
    }
    let len_u32 = u32::try_from(payload_len).map_err(|_| ProtoError::FrameTooLarge {
        len: payload_len,
        max_len,
    })?;
    let mut out = Vec::with_capacity(4 + payload_len);
    out.extend_from_slice(&len_u32.to_le_bytes());
    bincode::serialize_into(&mut out, value)?;
    Ok(out)
}

/// Deserializes a 4-byte little-endian length-prefixed payload, enforcing `max_len`.
pub fn decode_framed<T: DeserializeOwned>(
    bytes: &[u8],
    max_len: usize,
) -> Result<T, ProtoError> {
    if bytes.len() < 4 {
        return Err(ProtoError::Truncated {
            expected: 4,
            actual: bytes.len(),
        });
    }
    let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if len > max_len {
        return Err(ProtoError::FrameTooLarge { len, max_len });
    }
    let expected = 4usize.checked_add(len).ok_or(ProtoError::FrameTooLarge { len, max_len })?;
    if bytes.len() < expected {
        return Err(ProtoError::Truncated {
            expected,
            actual: bytes.len(),
        });
    }
    // Enforce bincode allocation limit == `len` so malformed inner varint/vec lengths
    // cannot cause multi-gigabyte OOM allocation before hitting EOF.
    let val = bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .allow_trailing_bytes()
        .with_limit(len as u64)
        .deserialize(&bytes[4..expected])?;
    Ok(val)
}

/// Exact serialized byte size of a framed [`VideoFrameHeader`] (`4` len + `77` payload).
pub const VIDEO_FRAME_HEADER_FRAMED_LEN: usize = 81;

/// Zero-allocation encoder for [`VideoFrameHeader`] byte-for-byte identical to `encode_framed`.
#[inline]
pub fn encode_video_header_fixed(header: &VideoFrameHeader) -> [u8; VIDEO_FRAME_HEADER_FRAMED_LEN] {
    let mut b = [0u8; VIDEO_FRAME_HEADER_FRAMED_LEN];
    b[0..4].copy_from_slice(&77u32.to_le_bytes());
    b[4..12].copy_from_slice(&header.seq.to_le_bytes());
    b[12..16].copy_from_slice(&header.width.to_le_bytes());
    b[16..20].copy_from_slice(&header.height.to_le_bytes());
    b[20..24].copy_from_slice(&(header.codec as u32).to_le_bytes());
    b[24..28].copy_from_slice(&(header.chroma as u32).to_le_bytes());
    b[28] = u8::from(header.is_keyframe);
    b[29..37].copy_from_slice(&header.timestamps.capture_us.to_le_bytes());
    b[37..45].copy_from_slice(&header.timestamps.encode_done_us.to_le_bytes());
    b[45..53].copy_from_slice(&header.timestamps.send_us.to_le_bytes());
    b[53..61].copy_from_slice(&header.timestamps.recv_us.to_le_bytes());
    b[61..69].copy_from_slice(&header.timestamps.decode_done_us.to_le_bytes());
    b[69..77].copy_from_slice(&header.timestamps.present_us.to_le_bytes());
    b[77..81].copy_from_slice(&header.payload_len.to_le_bytes());
    b
}

/// Zero-allocation decoder for the 77-byte body of [`VideoFrameHeader`] (after 4-byte length prefix).
#[inline]
pub fn decode_video_header_body(body: &[u8; 77]) -> Result<VideoFrameHeader, ProtoError> {
    fn field<const N: usize>(body: &[u8; 77], offset: usize) -> [u8; N] {
        let mut bytes = [0; N];
        bytes.copy_from_slice(&body[offset..offset + N]);
        bytes
    }

    let codec = match u32::from_le_bytes(field(body, 16)) {
        0 => VideoCodec::H264,
        1 => VideoCodec::Hevc,
        other => {
            return Err(ProtoError::Bincode(Box::new(bincode::ErrorKind::Custom(
                format!("invalid VideoCodec discriminant {other}"),
            ))));
        }
    };
    let chroma = match u32::from_le_bytes(field(body, 20)) {
        0 => ChromaFormat::Yuv420,
        1 => ChromaFormat::Yuv444,
        other => {
            return Err(ProtoError::Bincode(Box::new(bincode::ErrorKind::Custom(
                format!("invalid ChromaFormat discriminant {other}"),
            ))));
        }
    };
    let is_keyframe = match body[24] {
        0 => false,
        1 => true,
        other => {
            return Err(ProtoError::Bincode(Box::new(bincode::ErrorKind::Custom(
                format!("invalid bool byte {other}"),
            ))));
        }
    };
    Ok(VideoFrameHeader {
        seq: u64::from_le_bytes(field(body, 0)),
        width: u32::from_le_bytes(field(body, 8)),
        height: u32::from_le_bytes(field(body, 12)),
        codec,
        chroma,
        is_keyframe,
        timestamps: FrameTimestamps {
            capture_us: u64::from_le_bytes(field(body, 25)),
            encode_done_us: u64::from_le_bytes(field(body, 33)),
            send_us: u64::from_le_bytes(field(body, 41)),
            recv_us: u64::from_le_bytes(field(body, 49)),
            decode_done_us: u64::from_le_bytes(field(body, 57)),
            present_us: u64::from_le_bytes(field(body, 65)),
        },
        payload_len: u32::from_le_bytes(field(body, 73)),
    })
}

/// Magic prefix for unreliable QUIC datagrams (`"LD"`).
pub const DATAGRAM_MAGIC: [u8; 2] = *b"LD";
/// Kind 1 was v2 motion without an epoch. Reject it even on a v3 connection.
pub const DATAGRAM_KIND_MOUSE_MOVE: u8 = 3;
/// Wire kind byte for [`DatagramMsg::CursorPos`].
pub const DATAGRAM_KIND_CURSOR_POS: u8 = 2;
/// Maximum fixed wire byte length across all [`DatagramMsg`] variants.
pub const DATAGRAM_MAX_WIRE_LEN: usize = 19;

/// Compact fixed-layout messages sent over unreliable QUIC datagrams (RFC 9221).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DatagramMsg {
    MouseMoveAbs(PointerMove),
    CursorPos {
        seq: u32,
        x: f32,
        y: f32,
        visible: bool,
    },
}

/// Encodes `msg` into a fixed zero-allocation stack buffer and returns `(buf, wire_len)`.
pub fn encode_datagram(msg: DatagramMsg) -> ([u8; DATAGRAM_MAX_WIRE_LEN], usize) {
    let mut buf = [0u8; DATAGRAM_MAX_WIRE_LEN];
    buf[0..2].copy_from_slice(&DATAGRAM_MAGIC);
    match msg {
        DatagramMsg::MouseMoveAbs(m) => {
            buf[2] = DATAGRAM_KIND_MOUSE_MOVE;
            buf[3..7].copy_from_slice(&m.epoch.to_le_bytes());
            buf[7..11].copy_from_slice(&m.seq.to_le_bytes());
            buf[11..15].copy_from_slice(&m.x.to_le_bytes());
            buf[15..19].copy_from_slice(&m.y.to_le_bytes());
            (buf, 19)
        }
        DatagramMsg::CursorPos {
            seq,
            x,
            y,
            visible,
        } => {
            buf[2] = DATAGRAM_KIND_CURSOR_POS;
            buf[3..7].copy_from_slice(&seq.to_le_bytes());
            buf[7..11].copy_from_slice(&x.to_le_bytes());
            buf[11..15].copy_from_slice(&y.to_le_bytes());
            buf[15] = u8::from(visible);
            (buf, 16)
        }
    }
}

/// Decodes a [`DatagramMsg`] from raw QUIC datagram bytes, rejecting malformed or non-finite inputs.
pub fn decode_datagram(bytes: &[u8]) -> Option<DatagramMsg> {
    if bytes.len() < 3 || bytes[0..2] != DATAGRAM_MAGIC {
        return None;
    }
    match bytes[2] {
        DATAGRAM_KIND_MOUSE_MOVE if bytes.len() == 19 => {
            let epoch = u32::from_le_bytes(bytes[3..7].try_into().ok()?);
            let seq = u32::from_le_bytes(bytes[7..11].try_into().ok()?);
            let x = f32::from_le_bytes(bytes[11..15].try_into().ok()?);
            let y = f32::from_le_bytes(bytes[15..19].try_into().ok()?);
            if !x.is_finite() || !y.is_finite() {
                return None;
            }
            Some(DatagramMsg::MouseMoveAbs(PointerMove { epoch, seq, x, y }))
        }
        DATAGRAM_KIND_CURSOR_POS if bytes.len() == 16 => {
            let seq = u32::from_le_bytes(bytes[3..7].try_into().ok()?);
            let x = f32::from_le_bytes(bytes[7..11].try_into().ok()?);
            let y = f32::from_le_bytes(bytes[11..15].try_into().ok()?);
            let visible = match bytes[15] {
                0 => false,
                1 => true,
                _ => return None,
            };
            if !x.is_finite() || !y.is_finite() {
                return None;
            }
            Some(DatagramMsg::CursorPos {
                seq,
                x,
                y,
                visible,
            })
        }
        _ => None,
    }
}

/// Monotonic sequence filter for out-of-order unreliable datagrams (RFC 1982 signed delta).
#[derive(Debug, Default, Clone, Copy)]
pub struct DatagramSeqGuard {
    last: Option<u32>,
}

impl DatagramSeqGuard {
    fn newer(seq: u32, previous: u32) -> bool {
        (seq.wrapping_sub(previous) as i32) > 0
    }

    /// Returns `true` and advances the watermark only when `seq` is strictly newer than `last`.
    pub fn accept(&mut self, seq: u32) -> bool {
        let newer = match self.last {
            None => true,
            Some(prev) => Self::newer(seq, prev),
        };
        if newer {
            self.last = Some(seq);
        }
        newer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_msg_roundtrip() {
        let msgs = [
            ControlMsg::Hello {
                pairing_token: "123456".to_string(),
                client_name: "viewer-linux".to_string(),
            },
            ControlMsg::Welcome {
                host_name: "msi".to_string(),
                width: 1920,
                height: 1080,
                codec: VideoCodec::H264,
                encoder_name: "h264_nvenc".to_string(),
                chroma: ChromaFormat::Yuv444,
            },
            ControlMsg::Reject {
                reason: "invalid token".to_string(),
            },
            ControlMsg::RequestKeyframe {
                reason: "packet loss".to_string(),
            },
            ControlMsg::Input(InputEvent::Key {
                scancode: 42,
                pressed: true,
            }),
            ControlMsg::CursorPos {
                x: 0.5,
                y: 0.25,
                visible: true,
            },
            ControlMsg::ClipboardText("hello world".to_string()),
            ControlMsg::Ping { client_us: 1000 },
            ControlMsg::Pong {
                client_us: 1000,
                host_us: 1005,
            },
            ControlMsg::HostStatus {
                locked: true,
                can_unlock: true,
            },
            ControlMsg::UnlockRequest {
                password: "secret".to_string(),
            },
            ControlMsg::UnlockResult {
                ok: true,
                message: "unlocked".to_string(),
            },
        ];

        for msg in &msgs {
            let framed = encode_framed(msg, MAX_CONTROL_MSG_LEN).expect("encode control msg");
            let decoded: ControlMsg =
                decode_framed(&framed, MAX_CONTROL_MSG_LEN).expect("decode control msg");
            assert_eq!(&decoded, msg);
        }
    }

    #[test]
    fn video_frame_header_roundtrip() {
        let header = VideoFrameHeader {
            seq: 42,
            width: 1920,
            height: 1080,
            codec: VideoCodec::H264,
            chroma: ChromaFormat::Yuv420,
            is_keyframe: true,
            timestamps: FrameTimestamps {
                capture_us: 10,
                encode_done_us: 20,
                send_us: 30,
                recv_us: 40,
                decode_done_us: 50,
                present_us: 60,
            },
            payload_len: 8192,
        };

        let framed = encode_framed(&header, MAX_CONTROL_MSG_LEN).expect("encode header");
        let decoded: VideoFrameHeader =
            decode_framed(&framed, MAX_CONTROL_MSG_LEN).expect("decode header");
        assert_eq!(decoded, header);
    }

    #[test]
    fn oversized_frame_rejected_on_encode_and_decode() {
        let big = ControlMsg::ClipboardText("a".repeat(256));
        let err = encode_framed(&big, 64).expect_err("encode should reject oversized frame");
        assert!(matches!(err, ProtoError::FrameTooLarge { .. }));

        let valid = encode_framed(&big, MAX_CONTROL_MSG_LEN).expect("encode within limit");
        let err = decode_framed::<ControlMsg>(&valid, 64)
            .expect_err("decode should reject oversized frame");
        assert!(matches!(err, ProtoError::FrameTooLarge { .. }));
    }

    #[test]
    fn input_state_tracker_releases_all_held_inputs() {
        let mut tracker = InputStateTracker::new();
        tracker.apply(&InputEvent::Key {
            scancode: 30,
            pressed: true,
        });
        tracker.apply(&InputEvent::Key {
            scancode: 17,
            pressed: true,
        });
        tracker.apply(&InputEvent::Key {
            scancode: 30,
            pressed: false,
        });
        tracker.apply(&InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        });
        tracker.apply(&InputEvent::MouseButton {
            button: MouseButton::Right,
            pressed: true,
        });
        assert_eq!(tracker.active_count(), 3);

        let pending = tracker.pending_releases();
        assert_eq!(tracker.active_count(), 3);
        let released = tracker.release_all();
        assert_eq!(pending, released);
        assert_eq!(tracker.active_count(), 0);
        assert_eq!(
            released,
            vec![
                InputEvent::Key {
                    scancode: 17,
                    pressed: false
                },
                InputEvent::MouseButton {
                    button: MouseButton::Left,
                    pressed: false
                },
                InputEvent::MouseButton {
                    button: MouseButton::Right,
                    pressed: false
                },
            ]
        );
        assert!(tracker.release_all().is_empty());
    }

    #[test]
    fn clipboard_guard_prevents_echo_loop_and_enforces_size_limit() {
        let mut host_guard = ClipboardGuard::new();
        let mut viewer_guard = ClipboardGuard::new();

        let outgoing = viewer_guard.should_send_local("hello").expect("send hello");
        let to_apply = host_guard.accept_remote(&outgoing).expect("host accept");
        assert_eq!(to_apply, "hello");
        assert!(host_guard.should_send_local(&to_apply).is_none());

        let back = host_guard.should_send_local("world").expect("send world");
        let v_apply = viewer_guard.accept_remote(&back).expect("viewer accept");
        assert_eq!(v_apply, "world");
        assert!(viewer_guard.should_send_local(&v_apply).is_none());

        assert!(viewer_guard.should_send_local("").is_none());
        let oversized = "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1);
        assert!(viewer_guard.should_send_local(&oversized).is_none());
        assert!(host_guard.accept_remote(&oversized).is_none());
    }

    #[test]
    fn debug_redacts_token_clipboard_and_key_scancode() {
        let hello = format!(
            "{:?}",
            ControlMsg::Hello {
                pairing_token: "918273".to_string(),
                client_name: "viewer-box".to_string(),
            }
        );
        assert!(!hello.contains("918273"), "leaked token in {hello}");
        assert!(hello.contains("<redacted>"));
        assert!(hello.contains("viewer-box"));

        let clip = format!(
            "{:?}",
            ControlMsg::ClipboardText("super-secret-clipboard-body".to_string())
        );
        assert!(!clip.contains("super-secret-clipboard-body"), "leaked clipboard in {clip}");
        assert!(clip.contains("<redacted>"));
        assert!(clip.contains("27"));

        let key = format!(
            "{:?}",
            ControlMsg::Input(InputEvent::Key {
                scancode: 0x1e,
                pressed: true,
            })
        );
        assert!(!key.contains("30"), "leaked scancode in {key}");
        assert!(!key.contains("0x1e"), "leaked scancode hex in {key}");
        assert!(key.contains("<redacted>"));

        let unlock = format!(
            "{:?}",
            ControlMsg::UnlockRequest {
                password: "very-secret-unlock-pw".to_string(),
            }
        );
        assert!(!unlock.contains("very-secret-unlock-pw"), "leaked unlock password in {unlock}");
        assert!(unlock.contains("<redacted>"));
    }

    #[test]
    fn video_codec_hevc_header_and_host_info_roundtrip() {
        let header = VideoFrameHeader {
            seq: 42,
            width: 2560,
            height: 1440,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv444,
            is_keyframe: true,
            timestamps: FrameTimestamps::default(),
            payload_len: 128,
        };
        let framed = encode_framed(&header, MAX_CONTROL_MSG_LEN).expect("encode VideoFrameHeader");
        let decoded: VideoFrameHeader =
            decode_framed(&framed, MAX_CONTROL_MSG_LEN).expect("decode VideoFrameHeader");
        assert_eq!(decoded.codec, VideoCodec::Hevc);
        assert_eq!(decoded, header);

        let welcome = ControlMsg::Welcome {
            host_name: "msi".to_string(),
            width: 2560,
            height: 1440,
            codec: VideoCodec::Hevc,
            encoder_name: "hevc_nvenc".to_string(),
            chroma: ChromaFormat::Yuv444,
        };
        let wbytes = encode_framed(&welcome, MAX_CONTROL_MSG_LEN).expect("encode Welcome");
        let wdec: ControlMsg =
            decode_framed(&wbytes, MAX_CONTROL_MSG_LEN).expect("decode Welcome");
        assert_eq!(wdec, welcome);
    }

    #[test]
    fn cursor_shape_hash_and_control_msg_roundtrip() {
        let rgba = vec![0x11u8, 0x22, 0x33, 0xff, 0x00, 0x00, 0x00, 0x00];
        let h1 = cursor_shape_hash(2, 1, 1, 0, &rgba);
        let h2 = cursor_shape_hash(2, 1, 1, 0, &rgba);
        let h3 = cursor_shape_hash(2, 1, 0, 0, &rgba);
        assert_eq!(h1, h2);
        assert_ne!(h1, h3);

        let msg = ControlMsg::CursorShape {
            shape_hash: h1,
            width: 2,
            height: 1,
            hotspot_x: 1,
            hotspot_y: 0,
            rgba: rgba.clone(),
            visible: true,
        };
        let bytes = encode_framed(&msg, MAX_CONTROL_MSG_LEN).expect("encode CursorShape");
        let dec: ControlMsg = decode_framed(&bytes, MAX_CONTROL_MSG_LEN).expect("decode CursorShape");
        assert_eq!(dec, msg);
    }

    // A length prefix and each enclosing enum tag occupy four bytes on the wire.
    fn assert_wire_tag(msg: &ControlMsg, offset: usize, expected: u32) {
        let framed = encode_framed(msg, MAX_CONTROL_MSG_LEN).expect("encode variant");
        let actual = u32::from_le_bytes(framed[offset..offset + 4].try_into().unwrap());
        assert_eq!(actual, expected, "wire discriminant drifted for {msg:?}");
    }

    #[test]
    fn control_msg_wire_discriminants_are_append_only() {
        let variants = vec![
            ControlMsg::Hello {
                pairing_token: "123456".to_string(),
                client_name: "c".to_string(),
            },
            ControlMsg::Welcome {
                host_name: "h".to_string(),
                width: 1920,
                height: 1080,
                codec: VideoCodec::Hevc,
                encoder_name: "hevc_nvenc".to_string(),
                chroma: ChromaFormat::Yuv444,
            },
            ControlMsg::Reject {
                reason: "r".to_string(),
            },
            ControlMsg::RequestKeyframe {
                reason: "k".to_string(),
            },
            ControlMsg::Input(InputEvent::ReleaseAll),
            ControlMsg::CursorPos {
                x: 0.5,
                y: 0.5,
                visible: true,
            },
            ControlMsg::ClipboardText("clip".to_string()),
            ControlMsg::Ping { client_us: 1 },
            ControlMsg::Pong {
                client_us: 1,
                host_us: 2,
            },
            ControlMsg::HostStatus {
                locked: false,
                can_unlock: true,
            },
            ControlMsg::UnlockRequest {
                password: "pw".to_string(),
            },
            ControlMsg::UnlockResult {
                ok: true,
                message: "ok".to_string(),
            },
            ControlMsg::CursorShape {
                shape_hash: 42,
                width: 1,
                height: 1,
                hotspot_x: 0,
                hotspot_y: 0,
                rgba: vec![0, 0, 0, 255],
                visible: true,
            },
            ControlMsg::MonitorList {
                monitors: vec![MonitorInfoMsg {
                    index: 0,
                    name: "eDP-1".to_string(),
                    width: 1920,
                    height: 1080,
                    is_primary: true,
                }],
                active_index: 0,
            },
            ControlMsg::SwitchMonitor { index: 1 },
            ControlMsg::SetStreaming { paused: true },
            ControlMsg::InputBlockStatus {
                blocked: true,
                reason: "UIPI: v2rayN.exe (High IL) > Host (Medium IL)".to_string(),
            },
            ControlMsg::Pointer {
                epoch: 1,
                command: PointerCommand::ReleaseAll,
                previous: None,
            },
        ];

        // Framed bytes captured from 46ac9ac before appending v4 messages.
        let golden: [&[u8]; 18] = [
            b"\x1b\x00\x00\x00\x00\x00\x00\x00\x06\x00\x00\x00\x00\x00\x00\x00\x31\x32\x33\x34\x35\x36\x01\x00\x00\x00\x00\x00\x00\x00\x63",
            b"\x2f\x00\x00\x00\x01\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x68\x80\x07\x00\x00\x38\x04\x00\x00\x01\x00\x00\x00\x0a\x00\x00\x00\x00\x00\x00\x00\x68\x65\x76\x63\x5f\x6e\x76\x65\x6e\x63\x01\x00\x00\x00",
            b"\x0d\x00\x00\x00\x02\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x72",
            b"\x0d\x00\x00\x00\x03\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x6b",
            b"\x08\x00\x00\x00\x04\x00\x00\x00\x04\x00\x00\x00",
            b"\x0d\x00\x00\x00\x05\x00\x00\x00\x00\x00\x00\x3f\x00\x00\x00\x3f\x01",
            b"\x10\x00\x00\x00\x06\x00\x00\x00\x04\x00\x00\x00\x00\x00\x00\x00\x63\x6c\x69\x70",
            b"\x0c\x00\x00\x00\x07\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00",
            b"\x14\x00\x00\x00\x08\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x02\x00\x00\x00\x00\x00\x00\x00",
            b"\x06\x00\x00\x00\x09\x00\x00\x00\x00\x01",
            b"\x0e\x00\x00\x00\x0a\x00\x00\x00\x02\x00\x00\x00\x00\x00\x00\x00\x70\x77",
            b"\x0f\x00\x00\x00\x0b\x00\x00\x00\x01\x02\x00\x00\x00\x00\x00\x00\x00\x6f\x6b",
            b"\x29\x00\x00\x00\x0c\x00\x00\x00\x2a\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x04\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xff\x01",
            b"\x2a\x00\x00\x00\x0d\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x05\x00\x00\x00\x00\x00\x00\x00\x65\x44\x50\x2d\x31\x80\x07\x00\x00\x38\x04\x00\x00\x01\x00\x00\x00\x00",
            b"\x08\x00\x00\x00\x0e\x00\x00\x00\x01\x00\x00\x00",
            b"\x05\x00\x00\x00\x0f\x00\x00\x00\x01",
            b"\x3a\x00\x00\x00\x10\x00\x00\x00\x01\x2d\x00\x00\x00\x00\x00\x00\x00\x55\x49\x50\x49\x3a\x20\x76\x32\x72\x61\x79\x4e\x2e\x65\x78\x65\x20\x28\x48\x69\x67\x68\x20\x49\x4c\x29\x20\x3e\x20\x48\x6f\x73\x74\x20\x28\x4d\x65\x64\x69\x75\x6d\x20\x49\x4c\x29",
            b"\x0d\x00\x00\x00\x11\x00\x00\x00\x01\x00\x00\x00\x02\x00\x00\x00\x00",
        ];
        for (expected_idx, msg) in variants.iter().enumerate() {
            let canonical_idx = match msg {
                ControlMsg::Hello { .. } => 0,
                ControlMsg::Welcome { .. } => 1,
                ControlMsg::Reject { .. } => 2,
                ControlMsg::RequestKeyframe { .. } => 3,
                ControlMsg::Input(_) => 4,
                ControlMsg::CursorPos { .. } => 5,
                ControlMsg::ClipboardText(_) => 6,
                ControlMsg::Ping { .. } => 7,
                ControlMsg::Pong { .. } => 8,
                ControlMsg::HostStatus { .. } => 9,
                ControlMsg::UnlockRequest { .. } => 10,
                ControlMsg::UnlockResult { .. } => 11,
                ControlMsg::CursorShape { .. } => 12,
                ControlMsg::MonitorList { .. } => 13,
                ControlMsg::SwitchMonitor { .. } => 14,
                ControlMsg::SetStreaming { .. } => 15,
                ControlMsg::InputBlockStatus { .. } => 16,
                ControlMsg::MatchResolution { .. } | ControlMsg::ResolutionMatchResult { .. } => {
                    panic!("v4 variant in legacy fixtures")
                }
                ControlMsg::Pointer { .. } => 17,
                ControlMsg::HelloV5 { .. } | ControlMsg::WelcomeV5 { .. } => panic!("v5 in legacy fixtures"),
            };
            assert!(!msg.is_v4_only());
            assert_eq!(
                encode_framed(msg, MAX_CONTROL_MSG_LEN).expect("encode"),
                golden[expected_idx]
            );
            assert_eq!(canonical_idx, expected_idx);
            assert_wire_tag(msg, 4, expected_idx as u32);
        }
    }

    #[test]
    fn v5_tags_and_redaction() {
        let hello = ControlMsg::HelloV5 { pairing_token: "secret-987".into(), client_name:"cli".into(), capabilities:ClientCapabilities::desktop() };
        let debug = format!("{hello:?}");
        assert!(debug.contains("<redacted>") && !debug.contains("secret-987"));
        let welcome = ControlMsg::WelcomeV5 { host_name:"host".into(), width:640,height:360,
            video:NegotiatedVideo::Disabled,encoder_name:String::new(),supported_profiles:vec![] };
        for (msg, tag) in [(hello,20),(welcome,21)] {
            assert!(msg.is_v5_only());
            assert_wire_tag(&msg,4,tag);
            let frame=encode_framed(&msg,MAX_CONTROL_MSG_LEN).unwrap();
            assert_eq!(decode_framed::<ControlMsg>(&frame,MAX_CONTROL_MSG_LEN).unwrap(),msg);
        }
    }

    #[test]
    fn resolution_v4_roundtrip() {
        for (tag, msg) in [
            (
                18,
                ControlMsg::MatchResolution {
                    width: 1920,
                    height: 1080,
                },
            ),
            (
                19,
                ControlMsg::ResolutionMatchResult {
                    applied: true,
                    width: 1920,
                    height: 1080,
                    reason: "matched".into(),
                },
            ),
        ] {
            assert!(msg.is_v4_only());
            assert_wire_tag(&msg, 4, tag);
            let bytes = encode_framed(&msg, MAX_CONTROL_MSG_LEN).expect("encode");
            // Complete frames from 3346b24, including length and v4 tag.
            let golden: &[u8] = match tag {
                18 => &[12, 0, 0, 0, 18, 0, 0, 0, 128, 7, 0, 0, 56, 4, 0, 0],
                19 => &[28, 0, 0, 0, 19, 0, 0, 0, 1, 128, 7, 0, 0, 56, 4, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 109, 97, 116, 99, 104, 101, 100],
                _ => panic!("unexpected v4 tag"),
            };
            assert_eq!(bytes, golden, "v4 wire drift for tag {tag}");
            assert_eq!(
                decode_framed::<ControlMsg>(&bytes, MAX_CONTROL_MSG_LEN).expect("decode"),
                msg
            );
        }
    }

    #[test]
    fn pointer_commands_preserve_targets_and_wire_ids() {
        let button = PointerAction::Button {
            button: MouseButton::X2,
            pressed: false,
        };
        let wheel = PointerAction::Wheel { dx: -1, dy: 2 };
        for command in [
            PointerCommand::Move { x: 0.25, y: 0.75 },
            PointerCommand::Action {
                position: None,
                action: button,
            },
            PointerCommand::Action {
                position: Some((0.75, 0.5)),
                action: wheel,
            },
            PointerCommand::ReleaseAll,
        ] {
            let previous =
                matches!(command, PointerCommand::Action { .. }).then_some(PointerMove {
                    epoch: 41,
                    seq: 123,
                    x: 0.25,
                    y: 0.5,
                });
            let message = ControlMsg::Pointer {
                epoch: 42,
                command,
                previous,
            };
            let tag = match command {
                PointerCommand::Move { .. } => 0,
                PointerCommand::Action { position, action } => {
                    let action_id = match action {
                        PointerAction::Button { .. } => 0,
                        PointerAction::Wheel { .. } => 1,
                    };
                    assert_wire_tag(
                        &message,
                        if position.is_some() { 25 } else { 17 },
                        action_id,
                    );
                    1
                }
                PointerCommand::ReleaseAll => 2,
            };
            assert_wire_tag(&message, 12, tag);
            let raw = encode_framed(&message, MAX_CONTROL_MSG_LEN).unwrap();
            if previous.is_some() {
                assert_eq!(
                    &raw[raw.len() - 17..],
                    b"\x01\x29\0\0\0\x7b\0\0\0\0\0\x80\x3e\0\0\0\x3f"
                );
            } else {
                assert_eq!(raw.last(), Some(&0));
            }
            assert_eq!(
                decode_framed::<ControlMsg>(&raw, MAX_CONTROL_MSG_LEN).unwrap(),
                message
            );
        }
    }

    #[test]
    fn input_event_wire_discriminants_are_append_only() {
        let events = [
            InputEvent::Key {
                scancode: 4,
                pressed: true,
            },
            InputEvent::MouseMoveAbs { x: 0.25, y: 0.75 },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
            InputEvent::MouseWheel { dx: -1, dy: 2 },
            InputEvent::ReleaseAll,
        ];
        for event in events {
            let expected = match event {
                InputEvent::Key { .. } => 0,
                InputEvent::MouseMoveAbs { .. } => 1,
                InputEvent::MouseButton { .. } => 2,
                InputEvent::MouseWheel { .. } => 3,
                InputEvent::ReleaseAll => 4,
            };
            assert_wire_tag(&ControlMsg::Input(event), 8, expected);
        }
    }

    #[test]
    fn mouse_button_wire_discriminants_are_append_only() {
        for button in [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::X1,
            MouseButton::X2,
        ] {
            let expected = match button {
                MouseButton::Left => 0,
                MouseButton::Right => 1,
                MouseButton::Middle => 2,
                MouseButton::X1 => 3,
                MouseButton::X2 => 4,
            };
            let event = InputEvent::MouseButton {
                button,
                pressed: true,
            };
            assert_wire_tag(&ControlMsg::Input(event), 12, expected);
        }
    }

    #[test]
    fn monitor_control_msgs_roundtrip() {
        let list = ControlMsg::MonitorList {
            monitors: vec![
                MonitorInfoMsg {
                    index: 0,
                    name: "HDMI-1".to_string(),
                    width: 1920,
                    height: 1080,
                    is_primary: false,
                },
                MonitorInfoMsg {
                    index: 1,
                    name: "eDP-1".to_string(),
                    width: 2560,
                    height: 1440,
                    is_primary: true,
                },
            ],
            active_index: 1,
        };
        let framed = encode_framed(&list, MAX_CONTROL_MSG_LEN).expect("encode MonitorList");
        let decoded =
            decode_framed::<ControlMsg>(&framed, MAX_CONTROL_MSG_LEN).expect("decode");
        assert_eq!(decoded, list);

        let sw = ControlMsg::SwitchMonitor { index: 0 };
        let framed_sw = encode_framed(&sw, MAX_CONTROL_MSG_LEN).expect("encode SwitchMonitor");
        let decoded_sw =
            decode_framed::<ControlMsg>(&framed_sw, MAX_CONTROL_MSG_LEN).expect("decode");
        assert_eq!(decoded_sw, sw);

        let st = ControlMsg::SetStreaming { paused: true };
        let framed_st = encode_framed(&st, MAX_CONTROL_MSG_LEN).expect("encode SetStreaming");
        let decoded_st =
            decode_framed::<ControlMsg>(&framed_st, MAX_CONTROL_MSG_LEN).expect("decode");
        assert_eq!(decoded_st, st);

        let block = ControlMsg::InputBlockStatus {
            blocked: true,
            reason: "UIPI: v2rayN.exe (High IL) > Host (Medium IL)".to_string(),
        };
        let framed_block =
            encode_framed(&block, MAX_CONTROL_MSG_LEN).expect("encode InputBlockStatus");
        let decoded_block =
            decode_framed::<ControlMsg>(&framed_block, MAX_CONTROL_MSG_LEN).expect("decode");
        assert_eq!(decoded_block, block);
    }

    #[test]
    fn clipboard_image_guard_suppresses_echo_and_enforces_bounds() {
        let mut png_a = PNG_SIGNATURE.to_vec();
        png_a.extend_from_slice(&[1, 2, 3, 4]);
        let mut png_b = PNG_SIGNATURE.to_vec();
        png_b.extend_from_slice(&[5, 6, 7, 8]);

        let mut host = ClipboardImageGuard::new();
        let mut viewer = ClipboardImageGuard::new();

        assert!(!is_valid_png_header(b""));
        assert!(!is_valid_png_header(b"not a png"));
        assert!(!host.should_send_local(b""));
        assert!(!host.should_send_local(b"not a png"));

        let mut oversized = PNG_SIGNATURE.to_vec();
        oversized.resize(MAX_CLIPBOARD_IMAGE_BYTES + 1, 0);
        assert!(!host.should_send_local(&oversized));
        assert!(!host.accept_remote(&oversized));

        assert!(viewer.should_send_local(&png_a));
        assert!(!viewer.should_send_local(&png_a));
        assert!(host.accept_remote(&png_a));
        assert!(!host.should_send_local(&png_a));

        assert!(host.should_send_local(&png_b));
        assert!(viewer.accept_remote(&png_b));
        assert!(!viewer.should_send_local(&png_b));
    }

    #[test]
    fn clipboard_image_vs_text_preference_handles_common_apps() {
        assert!(should_prefer_clipboard_image_over_text(None));
        assert!(should_prefer_clipboard_image_over_text(Some("")));
        assert!(should_prefer_clipboard_image_over_text(Some("   \t  ")));
        assert!(should_prefer_clipboard_image_over_text(Some(
            "file:///tmp/screenshot.png"
        )));
        assert!(should_prefer_clipboard_image_over_text(Some(
            "https://cdn.example/img.png?w=800"
        )));
        assert!(should_prefer_clipboard_image_over_text(Some(
            "data:image/png;base64,iVBORw0KGgo="
        )));
        assert!(should_prefer_clipboard_image_over_text(Some(
            r"C:\Users\a\pic.jpg"
        )));
        assert!(should_prefer_clipboard_image_over_text(Some(
            "/home/u/My Photo.png"
        )));

        assert!(!should_prefer_clipboard_image_over_text(Some("hello world")));
        assert!(!should_prefer_clipboard_image_over_text(Some("a\tb\nc\td")));
        assert!(!should_prefer_clipboard_image_over_text(Some(
            "fn main() {}"
        )));
        assert!(!should_prefer_clipboard_image_over_text(Some(
            "check https://example.com/a.png please"
        )));
    }

    #[test]
    fn datagram_wire_roundtrip_validation_and_seq_guard() {
        let mv = DatagramMsg::MouseMoveAbs(PointerMove {
            epoch: 0x04030201,
            seq: 42,
            x: 0.25,
            y: 0.75,
        });
        let (buf, len) = encode_datagram(mv);
        assert_eq!(len, 19);
        assert_eq!(&buf[..11], b"LD\x03\x01\x02\x03\x04\x2a\0\0\0");
        assert_eq!(&buf[11..15], &0.25f32.to_le_bytes());
        assert_eq!(&buf[15..], &0.75f32.to_le_bytes());
        assert_eq!(decode_datagram(&buf[..len]), Some(mv));

        let cp = DatagramMsg::CursorPos {
            seq: u32::MAX,
            x: 0.5,
            y: 0.125,
            visible: true,
        };
        let (buf2, len2) = encode_datagram(cp);
        assert_eq!(len2, 16);
        assert_eq!(&buf2[..7], b"LD\x02\xff\xff\xff\xff");
        assert_eq!(decode_datagram(&buf2[..len2]), Some(cp));

        let mut bad_magic = buf;
        bad_magic[0] = b'X';
        assert_eq!(decode_datagram(&bad_magic[..len]), None);
        assert_eq!(decode_datagram(&buf[..len - 1]), None);
        let mut oversized = buf.to_vec();
        oversized.push(0);
        assert_eq!(decode_datagram(&oversized), None);
        let mut legacy = buf;
        legacy[2] = 1;
        assert_eq!(decode_datagram(&legacy[..15]), None);
        assert_eq!(decode_datagram(&legacy), None);

        let mut bad_bool = buf2;
        bad_bool[15] = 2;
        assert_eq!(decode_datagram(&bad_bool[..len2]), None);

        let (nan_buf, nan_len) = encode_datagram(DatagramMsg::MouseMoveAbs(PointerMove {
            epoch: 0,
            seq: 1,
            x: f32::NAN,
            y: 0.5,
        }));
        assert_eq!(decode_datagram(&nan_buf[..nan_len]), None);
        let (inf_buf, inf_len) = encode_datagram(DatagramMsg::CursorPos {
            seq: 1,
            x: 0.5,
            y: f32::INFINITY,
            visible: false,
        });
        assert_eq!(decode_datagram(&inf_buf[..inf_len]), None);

        // RFC 1982 monotonic sequence guard including u32::MAX -> 0 wrap-around.
        let mut guard = DatagramSeqGuard::default();
        assert!(guard.accept(10));
        assert!(!guard.accept(10));
        assert!(!guard.accept(9));

        let mut wrap_guard = DatagramSeqGuard::default();
        assert!(wrap_guard.accept(u32::MAX - 1));
        assert!(wrap_guard.accept(u32::MAX));
        assert!(wrap_guard.accept(0));
        assert!(!wrap_guard.accept(u32::MAX));
        assert!(wrap_guard.accept(1));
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
    fn prop_video_header_fixed_matches_bincode_wire_and_rejects_oom_payloads() {
        let mut rng = XorShift64(0x9e37_79b9_7f4a_7c15);
        for _ in 0..500 {
            let hdr = VideoFrameHeader {
                seq: rng.next(),
                width: (rng.next() % 7680) as u32,
                height: (rng.next() % 4320) as u32,
                codec: if (rng.next() & 1) == 0 {
                    VideoCodec::H264
                } else {
                    VideoCodec::Hevc
                },
                chroma: if (rng.next() & 1) == 0 {
                    ChromaFormat::Yuv420
                } else {
                    ChromaFormat::Yuv444
                },
                is_keyframe: (rng.next() & 1) == 1,
                timestamps: FrameTimestamps {
                    capture_us: rng.next(),
                    encode_done_us: rng.next(),
                    send_us: rng.next(),
                    recv_us: rng.next(),
                    decode_done_us: rng.next(),
                    present_us: rng.next(),
                },
                payload_len: (rng.next() % 16_000_000) as u32,
            };
            let bincode_framed = encode_framed(&hdr, MAX_CONTROL_MSG_LEN).unwrap();
            let fixed = encode_video_header_fixed(&hdr);
            assert_eq!(bincode_framed.as_slice(), &fixed);
            let body: &[u8; 77] = fixed[4..81].try_into().unwrap();
            assert_eq!(decode_video_header_body(body).unwrap(), hdr);
            assert_eq!(
                decode_framed::<VideoFrameHeader>(&fixed, MAX_CONTROL_MSG_LEN).unwrap(),
                hdr
            );
        }

        // Counterexample: 16-byte crafted frame claiming inner String length u64::MAX must
        // return Err instead of attempting an OOM allocation.
        let mut malicious = Vec::new();
        malicious.extend_from_slice(&12u32.to_le_bytes()); // outer framed len = 12
        malicious.extend_from_slice(&6u32.to_le_bytes()); // ControlMsg::ClipboardText
        malicious.extend_from_slice(&u64::MAX.to_le_bytes()); // malicious String len
        let err = decode_framed::<ControlMsg>(&malicious, MAX_CONTROL_MSG_LEN).unwrap_err();
        assert!(matches!(err, ProtoError::Bincode(_)));
    }

    #[test]
    fn prop_input_state_tracker_and_clipboard_guard_invariants() {
        let mut rng = XorShift64(0x1234_5678_9abc_def0);
        let btns = [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::X1,
            MouseButton::X2,
        ];
        for _ in 0..200 {
            let mut tracker = InputStateTracker::new();
            for _ in 0..50 {
                match rng.next() % 5 {
                    0 | 1 => tracker.apply(&InputEvent::Key {
                        scancode: (rng.next() % 32) as u32,
                        pressed: (rng.next() & 1) == 1,
                    }),
                    2 => tracker.apply(&InputEvent::MouseButton {
                        button: btns[(rng.next() as usize) % btns.len()],
                        pressed: (rng.next() & 1) == 1,
                    }),
                    3 => tracker.apply(&InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 }),
                    _ => {
                        let _ = tracker.release_all();
                        assert_eq!(tracker.active_count(), 0);
                    }
                }
            }
            let expected_count = tracker.active_count();
            let rel = tracker.release_all();
            assert_eq!(rel.len(), expected_count);
            assert_eq!(tracker.active_count(), 0);
            assert!(tracker.release_all().is_empty());
        }

        let mut host = ClipboardGuard::new();
        let mut viewer = ClipboardGuard::new();
        for i in 0..200u64 {
            let s = format!("clip-{}-{}", i, rng.next());
            if let Some(sent) = viewer.should_send_local(&s) {
                let applied = host.accept_remote(&sent).unwrap();
                assert!(host.should_send_local(&applied).is_none());
                assert!(viewer.should_send_local(&s).is_none());
            }
        }
    }

    #[test]
    fn exhaustive_debug_redacts_all_secret_variants() {
        let tok = "TOK_SECRET_991122".to_string();
        let clip = "CLIP_SECRET_883344".to_string();
        let pw = "PW_SECRET_775566".to_string();
        let scancode = 987_654_321u32;
        let msgs = [
            ControlMsg::Hello {
                pairing_token: tok.clone(),
                client_name: "c".into(),
            },
            ControlMsg::ClipboardText(clip.clone()),
            ControlMsg::UnlockRequest { password: pw.clone() },
            ControlMsg::Input(InputEvent::Key {
                scancode,
                pressed: true,
            }),
        ];
        for m in msgs {
            let s = format!("{m:?}");
            assert!(!s.contains(&tok) && !s.contains(&clip) && !s.contains(&pw));
            assert!(!s.contains(&scancode.to_string()));
        }
    }

    #[test]
    #[ignore = "benchmark"]
    fn bench_framing_and_keymap_honest() {
        use std::hint::black_box;
        use std::time::Instant;

        struct Rng(u64);
        impl Rng {
            fn next_u64(&mut self) -> u64 {
                let mut x = self.0;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                self.0 = x;
                x
            }
        }
        fn print_stats(label: &str, unit: &str, vals: &[f64]) {
            let mut s = vals.to_vec();
            s.sort_by(|a, b| a.total_cmp(b));
            let n = s.len();
            let med = if n % 2 == 1 { s[n / 2] } else { 0.5 * (s[n / 2 - 1] + s[n / 2]) };
            let mean = s.iter().sum::<f64>() / (n as f64);
            println!(
                "{label:<48} n={n} min={:.3} med={med:.3} mean={mean:.3} max={:.3} {unit}",
                s[0],
                s[n - 1]
            );
        }

        let mut rng = Rng(0xDEAD_BEEF_9876_5432);
        let headers: Vec<VideoFrameHeader> = (0..4096)
            .map(|i| {
                let r = rng.next_u64();
                VideoFrameHeader {
                    seq: i as u64 + 1,
                    width: if (r & 1) == 0 { 1920 } else { 2560 },
                    height: if (r & 1) == 0 { 1080 } else { 1440 },
                    codec: if (r & 2) == 0 { VideoCodec::H264 } else { VideoCodec::Hevc },
                    chroma: if (r & 4) == 0 { ChromaFormat::Yuv420 } else { ChromaFormat::Yuv444 },
                    is_keyframe: (r & 8) != 0,
                    timestamps: FrameTimestamps {
                        capture_us: 1_700_000_000_000_000 + (i as u64) * 16_667,
                        encode_done_us: 1_700_000_000_006_500 + (i as u64) * 16_667,
                        send_us: 1_700_000_000_006_600 + (i as u64) * 16_667,
                        recv_us: 1_700_000_000_009_000 + (i as u64) * 16_667,
                        decode_done_us: 1_700_000_000_014_000 + (i as u64) * 16_667,
                        present_us: 1_700_000_000_014_500 + (i as u64) * 16_667,
                    },
                    payload_len: 10_000 + ((r >> 16) as u32 % 90_000),
                }
            })
            .collect();

        let iters = 100_000usize;
        let mut t_bincode = Vec::with_capacity(30);
        let mut chk_bin = 0u64;
        for tr in 0..33 {
            let t0 = Instant::now();
            let mut acc = 0u64;
            for i in 0..iters {
                let hdr = black_box(&headers[i & 4095]);
                let bytes = black_box(encode_framed(hdr, MAX_CONTROL_MSG_LEN).unwrap());
                let dec: VideoFrameHeader = decode_framed(&bytes, MAX_CONTROL_MSG_LEN).unwrap();
                acc = acc
                    .wrapping_add(dec.seq)
                    .wrapping_add(dec.payload_len as u64)
                    .wrapping_add((dec.codec as u64) << 1)
                    .wrapping_add((dec.chroma as u64) << 2)
                    .wrapping_add(u64::from(dec.is_keyframe));
            }
            let ns = t0.elapsed().as_nanos() as f64 / (iters as f64);
            chk_bin = black_box(acc);
            if tr >= 3 {
                t_bincode.push(ns);
            }
        }

        let mut t_fixed = Vec::with_capacity(30);
        let mut chk_fix = 0u64;
        for tr in 0..33 {
            let t0 = Instant::now();
            let mut acc = 0u64;
            for i in 0..iters {
                let hdr = black_box(&headers[i & 4095]);
                let buf = black_box(encode_video_header_fixed(hdr));
                let body: &[u8; 77] = buf[4..81].try_into().unwrap();
                let dec = decode_video_header_body(body).unwrap();
                acc = acc
                    .wrapping_add(dec.seq)
                    .wrapping_add(dec.payload_len as u64)
                    .wrapping_add((dec.codec as u64) << 1)
                    .wrapping_add((dec.chroma as u64) << 2)
                    .wrapping_add(u64::from(dec.is_keyframe));
            }
            let ns = t0.elapsed().as_nanos() as f64 / (iters as f64);
            chk_fix = black_box(acc);
            if tr >= 3 {
                t_fixed.push(ns);
            }
        }
        assert_eq!(chk_bin, chk_fix);
        print_stats("FRAMING_BINCODE (encode_framed+decode_framed)", "ns/op", &t_bincode);
        print_stats("FRAMING_FIXED (encode_fixed+decode_body)", "ns/op", &t_fixed);

        let queries: Vec<(u32, u16, bool)> = (0..16_384)
            .map(|_| {
                let r = rng.next_u64();
                ((r & 0xFF) as u32, ((r >> 8) & 0x7F) as u16, ((r >> 16) & 1) == 1)
            })
            .collect();
        let mut t_key = Vec::with_capacity(30);
        let mut chk_key = 0u64;
        for tr in 0..33 {
            let t0 = Instant::now();
            let mut acc = 0u64;
            for i in 0..iters {
                let (hid, sc, ext) = black_box(queries[i & 16_383]);
                acc = acc.wrapping_add(u64::from(keymap::hid_to_evdev(hid).unwrap_or(0)));
                acc = acc.wrapping_add(u64::from(
                    keymap::hid_to_win_scancode(hid)
                        .map_or(0, |s| s.code as u32 | ((s.extended as u32) << 16)),
                ));
                acc = acc.wrapping_add(u64::from(keymap::win_scancode_to_hid(sc, ext).unwrap_or(0)));
            }
            let ns = t0.elapsed().as_nanos() as f64 / (iters as f64);
            chk_key = black_box(acc);
            if tr >= 3 {
                t_key.push(ns);
            }
        }
        print_stats("KEYMAP_PROD (random 3 lookups)", "ns/iter", &t_key);
        println!("CHECKSUMS: framing={chk_fix} keymap={chk_key}");
    }
}

#[cfg(test)]
#[path = "../../pbt.rs"]
pub mod pbt;

#[cfg(test)]
#[test]
fn shrinks_sequence_and_integer() {
    let mut input = vec![1; 32];
    input[20] = 243;
    let reduced = crate::pbt::minimize(crate::pbt::Case(input), |x| x.0.iter().any(|&v| v >= 7));
    assert_eq!(reduced.0, [7]);
    let edges = crate::pbt::Case(vec![0, 1, 2, 3, 4, 5]);
    assert!(edges.float(0).is_nan() && edges.float(1).is_infinite());
    assert_eq!(edges.float(3).to_bits(), (-0.0f32).to_bits());
    assert_eq!(edges.bytes().len(), 48);
    assert_eq!(edges.text().chars().count(), 6);
}

#[cfg(test)]
#[test]
fn pbt_xor_mask() {
    crate::pbt::check(|case| {
        let mask = [case.at(0) as u8, case.at(1) as u8, case.at(2) as u8, case.at(3) as u8];
        for offset in 0..32 {
            let len = case.at(4) as usize % 1025;
            let mut input = vec![0u8; offset + len];
            for (i, byte) in input[offset..].iter_mut().enumerate() {
                *byte = (case.at(i + 5) as u8).wrapping_add(i as u8);
            }
            let mut expected = input[offset..].to_vec();
            for (i, byte) in expected.iter_mut().enumerate() {
                *byte ^= mask[i % 4];
            }
            let mut actual = input;
            crate::xor_mask(&mut actual[offset..], mask);
            assert_eq!(&actual[offset..], expected.as_slice());
        }
    });
}
#[cfg(test)]
#[test]
fn pbt_framed_header_gate() {
    crate::pbt::check(|c| {
        let h = VideoFrameHeader {
            seq: c.at(0),
            width: c.at(1) as u32,
            height: c.at(2) as u32,
            codec: VideoCodec::H264,
            chroma: ChromaFormat::Yuv420,
            is_keyframe: true,
            timestamps: FrameTimestamps {
                capture_us: c.at(3),
                present_us: c.at(4),
                ..Default::default()
            },
            payload_len: (c.at(5) % 65536) as u32,
        };
        let fixed = encode_video_header_fixed(&h);
        assert_eq!(fixed.len(), 81);
        assert_eq!(encode_framed(&h, 77).unwrap(), fixed);
        assert_eq!(decode_framed::<VideoFrameHeader>(&fixed, 77).unwrap(), h);
        assert_eq!(
            decode_video_header_body(fixed[4..].try_into().unwrap()).unwrap(),
            h
        );
        assert!(decode_framed::<VideoFrameHeader>(&fixed[..80], 77).is_err());
        let mut gate = bitstream::FrameGate::default();
        let key = bitstream::AnnexBFrame::parse(
            &[0, 0, 1, 103, 66, 0, 42, 0, 0, 1, 104, 1, 0, 0, 1, 101, 8],
            h.codec,
        );
        assert!(matches!(
            gate.accept(&key, &h),
            Ok(Some(bitstream::GateOutput::Config { .. }))
        ));
        assert!(matches!(
            gate.accept(&key, &h),
            Ok(Some(bitstream::GateOutput::Frame))
        ));
        let delta = bitstream::AnnexBFrame::parse(&[0, 0, 1, 65, 1], h.codec);
        let mut p = h;
        p.is_keyframe = false;
        assert!(gate.accept(&delta, &p).unwrap().is_some());
        p.width ^= 1;
        assert!(gate.accept(&delta, &p).unwrap().is_none() && gate.awaiting_keyframe());
    });
}

#[cfg(test)]
#[test]
fn pbt_pointer_boundaries() {
    crate::pbt::check(|c| {
        let mut order = PointerOrder::default();
        let mut guard = DatagramSeqGuard::default();
        let mut last: Option<u32> = None;
        for (i, &v) in c.0.iter().enumerate() {
            let epoch = i as u32;
            let seq = v as u32;
            let mv = PointerMove {
                epoch,
                seq,
                x: (v % 100) as f32 / 100.,
                y: 0.5,
            };
            let msg = DatagramMsg::MouseMoveAbs(mv);
            let (buf, n) = encode_datagram(msg);
            assert_eq!(decode_datagram(&buf[..n]), Some(msg));
            assert!(decode_datagram(&buf[..n - 1]).is_none());
            let newer = last.is_none_or(|n| (1..(1 << 31)).contains(&seq.wrapping_sub(n)));
            assert_eq!(guard.accept(seq), newer);
            if newer {
                last = Some(seq);
            }
            let early = PointerMove {
                epoch: epoch + 1,
                seq: seq.wrapping_add(1),
                ..mv
            };
            assert!(order.motion(early).is_none());
            assert!(order.advance(epoch, None).is_err());
            let out = order.advance(epoch + 1, Some(mv)).unwrap();
            if i == 0 {
                assert_eq!(out.before, Some(mv));
            }
            assert_eq!(out.after, Some(early));
            assert!(order.motion(mv).is_none() && order.motion(early).is_none());
        }
    });
}

#[cfg(test)]
#[test]
fn pbt_keys_clipboard() {
    crate::pbt::check(|c| {
        let mut tracker = InputStateTracker::new();
        let mut held = std::collections::HashSet::new();
        for &n in &c.0 {
            let key = n as u32 % 256;
            let pressed = n & 256 != 0;
            tracker.apply(&InputEvent::Key {
                scancode: key,
                pressed,
            });
            if pressed {
                held.insert(key);
            } else {
                held.remove(&key);
            }
            assert_eq!(tracker.active_count(), held.len());
            if let Some(scan) = keymap::hid_to_win_scancode(key) {
                let hid = keymap::win_scancode_to_hid(scan.code, scan.extended).unwrap();
                assert_eq!(keymap::hid_to_win_scancode(hid), Some(scan));
            }
            assert_eq!(keymap::is_gui_key(key), matches!(key, 227 | 231));
        }
        assert_eq!(tracker.release_all().len(), held.len());
        assert!(tracker.release_all().is_empty());
        let mut guard = ClipboardGuard::new();
        let text = format!("abc{}", c.at(0));
        assert!(guard.accept_remote(&text).is_some() && guard.should_send_local(&text).is_none());
        assert!(!should_prefer_clipboard_image_over_text(Some(&text)));
        assert!(should_prefer_clipboard_image_over_text(Some(&format!(
            "file:///{text}.png"
        ))));
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend(c.bytes());
        png.push(1);
        let mut image = ClipboardImageGuard::new();
        assert!(image.accept_remote(&png) && !image.should_send_local(&png));
        let i = 8 + c.at(1) as usize % (png.len() - 8);
        png[i] ^= 1;
        assert!(image.should_send_local(&png) && !image.accept_remote(&png));
    });
}

#[test]
fn volatile_cleanup_preserves_length_and_utf8() {
    let mut text = String::from("test测试");
    let len = text.len();
    zeroize_volatile_str(&mut text);
    assert_eq!(text.as_bytes(), vec![0; len]);
    let mut bytes = [255, 254, 0];
    zeroize_volatile_bytes(&mut bytes);
    assert_eq!(bytes, [0; 3]);
}
