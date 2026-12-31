use localdesk_proto::{
    bitstream::{
        annex_b_to_length_prefixed, build_avcc_description, build_hvcc_description,
        codec_string_from_h264_sps, codec_string_from_hevc_sps, AnnexBFrame, ParameterSets,
    },
    ChromaFormat, VideoCodec,
};
use localdesk_session::SessionPhaseSnapshot;
use localdesk_transport::DisconnectKind;
#[derive(Debug, uniffi::Error)]
pub enum FfiError {
    InvalidInput(String),
    KnownHostStore(String),
    Internal(String),
}

impl std::fmt::Display for FfiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::KnownHostStore(msg) => write!(f, "known host store: {msg}"),
            Self::Internal(msg) => write!(f, "internal error: {msg}"),
        }
    }
}

impl std::error::Error for FfiError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiCodec {
    H264,
    Hevc,
}

impl From<VideoCodec> for FfiCodec {
    fn from(codec: VideoCodec) -> Self {
        match codec {
            VideoCodec::H264 => Self::H264,
            VideoCodec::Hevc => Self::Hevc,
        }
    }
}

impl From<FfiCodec> for VideoCodec {
    fn from(codec: FfiCodec) -> Self {
        match codec {
            FfiCodec::H264 => VideoCodec::H264,
            FfiCodec::Hevc => VideoCodec::Hevc,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiChroma {
    Yuv420,
    Yuv444,
}

impl From<ChromaFormat> for FfiChroma {
    fn from(chroma: ChromaFormat) -> Self {
        match chroma {
            ChromaFormat::Yuv420 => Self::Yuv420,
            ChromaFormat::Yuv444 => Self::Yuv444,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiEncapsulation {
    /// Android MediaCodec byte-buffer input: original Annex-B access unit.
    AnnexB,
    /// iOS VideoToolbox CMSampleBuffer input: 4-byte length-prefixed NAL units.
    LengthPrefixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiMouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiParameterSets {
    pub vps: Option<Vec<u8>>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
}

impl From<ParameterSets<'_>> for FfiParameterSets {
    fn from(sets: ParameterSets<'_>) -> Self {
        Self {
            vps: sets.vps.map(Vec::from),
            sps: sets.sps.map(Vec::from),
            pps: sets.pps.map(Vec::from),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiStreamReset {
    pub generation: u64,
    pub codec: FfiCodec,
    pub chroma: FfiChroma,
    pub width: u32,
    pub height: u32,
    pub intra_refresh: bool,
    pub encoder_label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiVideoConfig {
    pub generation: u64,
    pub codec: FfiCodec,
    pub chroma: FfiChroma,
    pub width: u32,
    pub height: u32,
    pub intra_refresh: bool,
    pub encapsulation: FfiEncapsulation,
    pub codec_string: String,
    /// avcC or hvcC decoder configuration record.
    pub description: Vec<u8>,
    pub parameter_sets: FfiParameterSets,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiEncodedFrame {
    pub generation: u64,
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub codec: FfiCodec,
    pub chroma: FfiChroma,
    pub is_keyframe: bool,
    pub capture_us: u64,
    /// Bytes in the encapsulation announced by the preceding `FfiVideoConfig`.
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FfiDisconnectKind {
    LocalClose,
    EvictedByTakeover,
    AuthRejected,
    ProtocolError,
    Recoverable,
    KnownHostStore,
}
impl From<DisconnectKind> for FfiDisconnectKind {
    fn from(d: DisconnectKind) -> Self {
        match d {
            DisconnectKind::LocalClose => Self::LocalClose,
            DisconnectKind::EvictedByTakeover => Self::EvictedByTakeover,
            DisconnectKind::AuthRejected => Self::AuthRejected,
            DisconnectKind::KnownHostStore => Self::KnownHostStore,
            DisconnectKind::ProtocolError => Self::ProtocolError,
            DisconnectKind::Recoverable(_) => Self::Recoverable,
        }
    }
}
#[derive(Clone, uniffi::Record)]
pub struct FfiKnownHostEntry {
    pub address: String,
    pub fingerprint: String,
    pub token: String,
    pub alias: Option<String>,
}
#[derive(Clone, uniffi::Record)]
pub struct FfiConnectConfig {
    pub address: String,
    pub fingerprint: Option<String>,
    pub token: Option<String>,
    pub alias: Option<String>,
    pub tofu: bool,
    pub auto_reconnect: bool,
    pub encapsulation: FfiEncapsulation,
}
#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiMonitorInfo {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
}
#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiCursorBitmap {
    pub shape_hash: u64,
    pub width: u32,
    pub height: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub rgba: Vec<u8>,
}
#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiCursorSnapshot {
    pub active: bool,
    pub visible: bool,
    pub x: Option<f32>,
    pub y: Option<f32>,
    pub shape: Option<FfiCursorBitmap>,
    pub shape_version: u64,
}
#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiSessionEvent {
    Connected {
        generation: u64,
    },
    Reconnecting {
        attempt: u32,
    },
    Ended {
        kind: FfiDisconnectKind,
    },
    CursorUpdated {
        cursor: FfiCursorSnapshot,
    },
    HostStatus {
        locked: bool,
        can_unlock: bool,
    },
    Monitors {
        active_index: u32,
        monitors: Vec<FfiMonitorInfo>,
    },
    ClipboardText {
        text: String,
    },
    ClipboardPng {
        png: Vec<u8>,
    },
    Pong {
        client_us: u64,
    },
}
#[derive(Debug, Clone, Default, uniffi::Record)]
pub struct FfiSessionStats {
    pub frames_received: u64,
    pub video_bytes: u64,
    pub idr_frames: u64,
    pub seq_gap_dropped: u64,
    pub pli_requests: u64,
    pub pli_user: u64,
    pub pli_network: u64,
    pub pli_consumer: u64,
    pub rtt_us: u64,
    pub lost_packets: u64,
    pub ffi_frames_dropped_slow_consumer: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FfiSessionPhase {
    Connecting,
    Connected {
        host_locked: bool,
        input_block_reason: Option<String>,
    },
    Reconnecting {
        banner: String,
    },
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiBitstreamInfo {
    pub nal_types: Vec<u8>,
    pub is_keyframe: bool,
    pub has_inline_parameter_sets: bool,
    pub codec_string: Option<String>,
    pub parameter_sets: FfiParameterSets,
}

#[uniffi::export]
pub fn analyze_annexb(codec: FfiCodec, payload: Vec<u8>) -> Result<FfiBitstreamInfo, FfiError> {
    let nal_codec: VideoCodec = codec.into();
    let frame = AnnexBFrame::parse(&payload, nal_codec);
    let sets = frame.parameter_sets();
    let codec_string = match (nal_codec, sets.sps) {
        (VideoCodec::H264, Some(sps)) => Some(
            codec_string_from_h264_sps(sps).map_err(|e| FfiError::InvalidInput(e.to_string()))?,
        ),
        (VideoCodec::Hevc, Some(sps)) => Some(
            codec_string_from_hevc_sps(sps).map_err(|e| FfiError::InvalidInput(e.to_string()))?,
        ),
        _ => None,
    };
    Ok(FfiBitstreamInfo {
        nal_types: frame.nals().iter().map(|n| n.nal_type).collect(),
        is_keyframe: frame.is_keyframe(),
        has_inline_parameter_sets: frame.has_inline_parameter_sets(),
        codec_string,
        parameter_sets: sets.into(),
    })
}

#[uniffi::export]
pub fn convert_annexb_to_length_prefixed(
    codec: FfiCodec,
    payload: Vec<u8>,
    strip_parameter_sets: bool,
) -> Result<Vec<u8>, FfiError> {
    annex_b_to_length_prefixed(&payload, codec.into(), strip_parameter_sets, 4)
        .map_err(|e| FfiError::InvalidInput(e.to_string()))
}

#[uniffi::export]
pub fn build_decoder_description(
    codec: FfiCodec,
    parameter_sets: FfiParameterSets,
) -> Result<Vec<u8>, FfiError> {
    match codec {
        FfiCodec::H264 => {
            let sps = parameter_sets
                .sps
                .as_deref()
                .ok_or_else(|| FfiError::InvalidInput("missing SPS".into()))?;
            let pps = parameter_sets
                .pps
                .as_deref()
                .ok_or_else(|| FfiError::InvalidInput("missing PPS".into()))?;
            build_avcc_description(sps, pps).map_err(|e| FfiError::InvalidInput(e.to_string()))
        }
        FfiCodec::Hevc => {
            let vps = parameter_sets
                .vps
                .as_deref()
                .ok_or_else(|| FfiError::InvalidInput("missing VPS".into()))?;
            let sps = parameter_sets
                .sps
                .as_deref()
                .ok_or_else(|| FfiError::InvalidInput("missing SPS".into()))?;
            let pps = parameter_sets
                .pps
                .as_deref()
                .ok_or_else(|| FfiError::InvalidInput("missing PPS".into()))?;
            build_hvcc_description(vps, sps, pps).map_err(|e| FfiError::InvalidInput(e.to_string()))
        }
    }
}

pub fn map_phase(snapshot: SessionPhaseSnapshot) -> FfiSessionPhase {
    match snapshot {
        SessionPhaseSnapshot::Connecting => FfiSessionPhase::Connecting,
        SessionPhaseSnapshot::Connected {
            host_locked,
            input_block_reason,
        } => FfiSessionPhase::Connected {
            host_locked,
            input_block_reason,
        },
        SessionPhaseSnapshot::Reconnecting { banner } => FfiSessionPhase::Reconnecting { banner },
        SessionPhaseSnapshot::Closed => FfiSessionPhase::Closed,
    }
}

#[uniffi::export]
pub fn web_code_to_hid_scancode(code: String) -> Option<u32> {
    localdesk_proto::keymap::web_code_to_hid(&code)
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiPairingInfo {
    pub address: String,
    pub fingerprint: String,
    pub token: Option<String>,
    pub alias: Option<String>,
}

#[uniffi::export]
pub fn parse_pairing_uri(uri: String) -> Result<FfiPairingInfo, FfiError> {
    use localdesk_transport::pairing_uri;
    let raw = pairing_uri::PairingSecret(uri);
    let info = pairing_uri::parse_pairing_uri(&raw.0)
        .map_err(|err| FfiError::InvalidInput(err.to_string()))?;
    Ok(FfiPairingInfo {
        address: info.addr.to_string(),
        fingerprint: info.fingerprint,
        token: info.token.map(|mut s| std::mem::take(&mut s.0)),
        alias: info.alias,
    })
}
