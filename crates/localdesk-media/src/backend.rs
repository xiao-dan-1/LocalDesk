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
    pub allow_intra_refresh: bool,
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

pub fn preference_for_profile(base: EncoderPreference, target: localdesk_proto::StreamProfile) -> EncoderPreference {
    match target.codec {
        VideoCodec::Hevc => EncoderPreference::HevcNvenc,
        VideoCodec::H264 if base == EncoderPreference::X264 => EncoderPreference::X264,
        VideoCodec::H264 => EncoderPreference::Nvenc,
    }
}

// Capability checks are process-local. Only the result is shared, never an
// encoder or GPU context. Session setup and rebuild still verify the codec.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Probe {
    backend: BackendChoice,
    preference: EncoderPreference,
    profile: localdesk_proto::StreamProfile,
}

type ProbeCache = std::sync::Mutex<Vec<(Probe, bool)>>;

fn supported_profiles(
    base: EncoderPreference,
    default_chroma: ChromaFormat,
    backend: BackendChoice,
    cache: &ProbeCache,
    mut open: impl FnMut(Probe) -> bool,
) -> Vec<localdesk_proto::StreamProfile> {
    use ChromaFormat::*;
    use VideoCodec::*;
    [(Hevc, Yuv444), (H264, Yuv420), (Hevc, Yuv420), (H264, Yuv444)]
        .into_iter()
        .filter(|&(codec, chroma)| {
            (default_chroma == Yuv444 || chroma == Yuv420)
                && (codec != Hevc || !matches!(base, EncoderPreference::X264 | EncoderPreference::Nvenc))
        })
        .map(|(codec, chroma)| localdesk_proto::StreamProfile { codec, chroma })
        .filter(|&profile| {
            let probe = Probe {
                backend,
                preference: preference_for_profile(base, profile),
                profile,
            };
            // Serialize cold probes to avoid concurrent NVENC allocations.
            // This lock is never taken by the capture or delivery loop.
            let mut results = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, supported)) = results.iter().find(|(key, _)| *key == probe) {
                return *supported;
            }
            let supported = open(probe);
            results.push((probe, supported));
            supported
        })
        .collect()
}

pub fn probe_supported_profiles(
    base: EncoderPreference,
    default_chroma: ChromaFormat,
) -> Vec<localdesk_proto::StreamProfile> {
    static CACHE: ProbeCache = std::sync::Mutex::new(Vec::new());
    let backend = BackendChoice::parse(&std::env::var("LOCALDESK_NVENC_BACKEND").unwrap_or_default());
    supported_profiles(base, default_chroma, backend, &CACHE, |probe| {
        let config = EncoderConfig {
            width: 640,
            height: 360,
            fps: 30,
            bitrate_kbps: 2000,
            preference: probe.preference,
            chroma: probe.profile.chroma,
            allow_intra_refresh: false,
        };
        // Opening may silently fall back to x264. Never advertise that as HEVC.
        crate::DesktopEncoder::open(config, probe.backend, None)
            .is_ok_and(|enc| enc.codec() == probe.profile.codec)
    })
}

#[test]
fn repeated_hosts_probe_each_backend_and_profile_only_once() {
    use ChromaFormat::*;
    use EncoderPreference::*;
    use VideoCodec::*;
    let cache = ProbeCache::default();
    let mut opens = Vec::new();
    for _ in 0..2 {
        for (backend, pref, chroma, expected) in [
            (BackendChoice::Auto, Auto, Yuv420, 1),
            (BackendChoice::Auto, Auto, Yuv444, 3),
            (BackendChoice::Auto, X264, Yuv444, 2),
            (BackendChoice::Ffmpeg, Nvenc, Yuv420, 1),
        ] {
            let profiles = supported_profiles(pref, chroma, backend, &cache, |probe| {
                opens.push(probe);
                (probe.profile.codec, probe.profile.chroma) != (Hevc, Yuv420)
            });
            assert_eq!(profiles.len(), expected);
            if chroma == Yuv420 {
                assert_eq!((profiles[0].codec, profiles[0].chroma), (H264, Yuv420));
            }
        }
    }
    // Four Auto profiles (including the unavailable one), two x264, one FFmpeg.
    assert_eq!(opens.len(), 7);
}
