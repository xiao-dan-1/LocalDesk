mod backend;
mod csc;
mod decode_output;
mod decoder;
mod desktop_encoder;
mod drop_order;
mod ffmpeg_encoder;
mod ffmpeg_input;
#[cfg(any(target_os = "linux", windows))]
pub mod gpu_driver;
mod image;
#[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
mod native_nvenc;

pub use backend::{
    probe_supported_profiles, preference_for_profile, annex_b_has_idr, available_h264_encoders, CodecBackend, EncoderConfig, EncoderPreference,
};
pub use csc::raw_frame_to_bgra;
pub use decode_output::DecodedFrame;
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub use decode_output::{CudaSwPixFmt, DecodedCudaFrame};
pub use decoder::{prewarm_hw_decoder, DecodeProfile, FfmpegH264Decoder};
pub use desktop_encoder::DesktopEncoder;
pub use ffmpeg_encoder::FfmpegH264Encoder;
pub use image::{decode_image_to_png, decode_png_to_bgra, encode_bgra_to_png};

// Preserve the crate's original tracing target for existing log filters.
const LOG_TARGET: &str = module_path!();

#[cfg(test)]
mod decoder_fixture;
#[cfg(test)]
mod tests;

#[cfg(all(test, target_pointer_width = "64", any(target_os = "linux", windows)))]
use backend::BackendChoice;
#[cfg(all(test, target_pointer_width = "64", any(target_os = "linux", windows)))]
use desktop_encoder::ActiveEncoder;
#[cfg(test)]
use localdesk_core::VideoEncoder;

#[cfg(test)]
#[path = "../../pbt.rs"]
pub mod pbt;
