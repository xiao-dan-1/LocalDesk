//! Encoder configuration, backend selection and Annex B inspection.

use localdesk_core::EncodedPacket;
use localdesk_proto::{ChromaFormat, VideoCodec};
use rsmpeg::avcodec::AVCodec;
use rsmpeg::ffi;
use std::ffi::{CStr, CString};
use tracing::warn;

/// Preferred video encoder backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderPreference {
    Auto,
    HevcNvenc,
    Nvenc,
    X264,
}

/// Configuration shared by the desktop and FFmpeg encoders.
#[derive(Debug, Clone, Copy)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub preference: EncoderPreference,
    pub chroma: ChromaFormat,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum BackendChoice {
    Auto,
    Native,
    Ffmpeg,
}
impl BackendChoice {
    pub(super) fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "ffmpeg" => Self::Ffmpeg,
            "native" => Self::Native,
            "auto" | "" => Self::Auto,
            _ => {
                warn!(target: crate::LOG_TARGET, "unknown LOCALDESK_NVENC_BACKEND, using auto");
                Self::Auto
            }
        }
    }
}

/// Read-only classification of the currently active codec, independent of display names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecBackend {
    NativeNvenc,
    FfmpegHardware,
    Software,
    Unavailable,
}

impl CodecBackend {
    pub fn is_hardware(self) -> bool {
        matches!(self, Self::NativeNvenc | Self::FfmpegHardware)
    }

    pub fn is_native(self) -> bool {
        self == Self::NativeNvenc
    }

    /// Names are accepted only at report, telemetry and peer boundaries.
    pub fn from_encoder_name(name: &str) -> Self {
        match name {
            "native_h264_nvenc" | "native_hevc_nvenc" => Self::NativeNvenc,
            "libx264" | "libx265" | "x264" | "x265" | "sw" | "software" => Self::Software,
            _ => match name.split_once('_') {
                Some((codec, "nvenc" | "vaapi" | "amf" | "qsv" | "videotoolbox"))
                    if known_video_codec(codec) =>
                {
                    Self::FfmpegHardware
                }
                _ => Self::Unavailable,
            },
        }
    }

    pub fn from_decoder_name(name: &str) -> Self {
        match name.split_once('-') {
            Some((codec, "cuda" | "d3d11va" | "vaapi" | "videotoolbox" | "qsv"))
                if known_video_codec(codec) =>
            {
                Self::FfmpegHardware
            }
            Some((codec, "sw")) if known_video_codec(codec) => Self::Software,
            _ if matches!(name, "sw" | "software") => Self::Software,
            _ => Self::Unavailable,
        }
    }
}

fn known_video_codec(codec: &str) -> bool {
    matches!(
        codec,
        "h264" | "hevc" | "h265" | "av1" | "vp8" | "vp9" | "mjpeg" | "mpeg2" | "prores"
    )
}

#[derive(Clone, Copy)]
pub(super) enum FfmpegEncoderKind {
    Nvenc(VideoCodec),
    X264,
}

impl FfmpegEncoderKind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Nvenc(VideoCodec::Hevc) => "hevc_nvenc",
            Self::Nvenc(VideoCodec::H264) => "h264_nvenc",
            Self::X264 => "libx264",
        }
    }

    pub(super) fn codec(self) -> VideoCodec {
        match self {
            Self::Nvenc(codec) => codec,
            Self::X264 => VideoCodec::H264,
        }
    }

    pub(super) fn is_nvenc(self) -> bool {
        matches!(self, Self::Nvenc(_))
    }

    pub(super) fn backend(self) -> CodecBackend {
        match self {
            Self::Nvenc(_) => CodecBackend::FfmpegHardware,
            Self::X264 => CodecBackend::Software,
        }
    }

    pub(super) fn input_format(self, chroma: ChromaFormat) -> ffi::AVPixelFormat {
        match (self, chroma) {
            (Self::Nvenc(_), _) => ffi::AV_PIX_FMT_BGRA,
            (Self::X264, ChromaFormat::Yuv420) => ffi::AV_PIX_FMT_YUV420P,
            (Self::X264, ChromaFormat::Yuv444) => ffi::AV_PIX_FMT_YUV444P,
        }
    }
}

/// Inspect Annex B NALs for verification without equating every key packet
/// with an IDR. The three-byte prefix also matches four-byte start codes.
pub fn annex_b_has_idr(packet: &EncodedPacket) -> bool {
    packet.payload.windows(4).any(|p| {
        p[..3] == [0, 0, 1]
            && match packet.header.codec {
                VideoCodec::H264 => p[3] & 31 == 5,
                VideoCodec::Hevc => matches!((p[3] >> 1) & 63, 19 | 20),
            }
    })
}

/// Lists available hardware/software video encoder names compiled into the linked FFmpeg library.
pub fn available_h264_encoders() -> Vec<String> {
    let candidates = ["hevc_nvenc", "h264_nvenc", "h264_vaapi", "h264_qsv", "libx264"];
    candidates
        .iter()
        .filter_map(|&name| {
            let cname = CString::new(name).ok()?;
            AVCodec::find_encoder_by_name(&cname as &CStr).map(|_| name.to_string())
        })
        .collect()
}
