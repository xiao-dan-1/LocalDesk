use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod keymap;

/// Maximum serialized byte size of a single control message or frame header.
pub const MAX_CONTROL_MSG_LEN: usize = 1024 * 1024;

/// Maximum byte size of a single encoded video frame payload (16 MiB).
pub const MAX_VIDEO_PAYLOAD_LEN: usize = 16 * 1024 * 1024;

/// Maximum UTF-8 byte length accepted for clipboard text synchronization (256 KiB).
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 256 * 1024;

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

    #[error("bincode error: {0}")]
    Bincode(#[from] bincode::Error),
}

/// Returns monotonic microseconds elapsed since an arbitrary process-wide epoch.
pub fn now_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_micros() as u64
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Hevc,
}

/// Chroma subsampling format negotiated or tagged per frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChromaFormat {
    Yuv420,
    Yuv444,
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

/// Control messages exchanged over the reliable bidirectional QUIC control stream.
// IMPORTANT: Always append new variants at the end to preserve bincode wire discriminants.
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
}

impl std::fmt::Debug for ControlMsg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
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

    /// Releases all currently held keys and buttons, returning synthetic
    /// release events for each one in deterministic order.
    pub fn release_all(&mut self) -> Vec<InputEvent> {
        let mut keys: Vec<u32> = self.pressed_keys.drain().collect();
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
            if self.pressed_buttons.remove(&button) {
                events.push(InputEvent::MouseButton {
                    button,
                    pressed: false,
                });
            }
        }

        events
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

    /// Returns `Some(text)` if a locally observed clipboard change should be sent
    /// to the peer (non-empty, `<= MAX_CLIPBOARD_TEXT_BYTES`, and not matching `last_synced`).
    pub fn should_send_local(&mut self, text: &str) -> Option<String> {
        if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return None;
        }
        if self.last_synced.as_deref() == Some(text) {
            return None;
        }
        self.last_synced = Some(text.to_string());
        Some(text.to_string())
    }

    /// Returns `Some(text)` if a peer `ClipboardText` payload should be applied to
    /// the local OS clipboard, recording it to suppress echo feedback.
    pub fn accept_remote(&mut self, text: &str) -> Option<String> {
        if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return None;
        }
        if self.last_synced.as_deref() == Some(text) {
            return None;
        }
        self.last_synced = Some(text.to_string());
        Some(text.to_string())
    }
}

/// Serializes `value` with a 4-byte little-endian length prefix, enforcing `max_len`.
pub fn encode_framed<T: Serialize>(value: &T, max_len: usize) -> Result<Vec<u8>, ProtoError> {
    let payload = bincode::serialize(value)?;
    if payload.len() > max_len {
        return Err(ProtoError::FrameTooLarge {
            len: payload.len(),
            max_len,
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| ProtoError::FrameTooLarge {
        len: payload.len(),
        max_len,
    })?;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len_u32.to_le_bytes());
    out.extend_from_slice(&payload);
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
    let expected = 4 + len;
    if bytes.len() < expected {
        return Err(ProtoError::Truncated {
            expected,
            actual: bytes.len(),
        });
    }
    Ok(bincode::deserialize(&bytes[4..expected])?)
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

        let released = tracker.release_all();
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

        // Viewer copies "hello" -> Host applies -> Host local poll sees "hello" -> suppressed!
        let outgoing = viewer_guard.should_send_local("hello").expect("send hello");
        let to_apply = host_guard.accept_remote(&outgoing).expect("host accept");
        assert_eq!(to_apply, "hello");
        assert!(host_guard.should_send_local(&to_apply).is_none());

        // Host copies "world" -> Viewer applies -> Viewer local poll sees "world" -> suppressed!
        let back = host_guard.should_send_local("world").expect("send world");
        let v_apply = viewer_guard.accept_remote(&back).expect("viewer accept");
        assert_eq!(v_apply, "world");
        assert!(viewer_guard.should_send_local(&v_apply).is_none());

        // Empty and > 256 KiB payloads are ignored cleanly.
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
        ];

        for (expected_idx, msg) in variants.iter().enumerate() {
            let framed = encode_framed(msg, MAX_CONTROL_MSG_LEN).expect("encode variant");
            let wire_idx = u32::from_le_bytes([framed[4], framed[5], framed[6], framed[7]]);
            assert_eq!(
                wire_idx, expected_idx as u32,
                "wire discriminant drifted for {msg:?}"
            );
        }
    }
}
