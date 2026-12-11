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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    Key { scancode: u32, pressed: bool },
    MouseMoveAbs { x: f32, y: f32 },
    MouseButton { button: MouseButton, pressed: bool },
    MouseWheel { dx: i32, dy: i32 },
    ReleaseAll,
}

/// Control messages exchanged over the reliable bidirectional QUIC control stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
}
