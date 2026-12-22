//! Desktop encoding, native session replacement and FFmpeg fallback.

use super::backend::{BackendChoice, CodecBackend, EncoderConfig, EncoderPreference};
use super::ffmpeg_encoder::{EncoderDevice, FfmpegH264Encoder};
#[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
use super::native_nvenc;
#[cfg(not(all(target_pointer_width = "64", any(target_os = "linux", windows))))]
use anyhow::bail;
use anyhow::Result;
use localdesk_core::{CapturedFrame, EncodedPacket, RawFrame, VideoEncoder};
use localdesk_proto::VideoCodec;
use std::sync::Arc;
use tracing::warn;

pub(super) enum ActiveEncoder {
    #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
    Native(Box<native_nvenc::Native>),
    #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
    Retired(VideoCodec),
    Ffmpeg(Box<FfmpegH264Encoder>),
}

/// Host encoder. Selection and runtime fallback are centralized here so that
/// the transport can observe the actual backend after resize or device loss.
pub struct DesktopEncoder {
    pub(super) active: ActiveEncoder,
    config: EncoderConfig,
    choice: BackendChoice,
    bitrate: u32,
}
impl DesktopEncoder {
    pub fn new(config: EncoderConfig) -> Result<Self> {
        let choice =
            BackendChoice::parse(&std::env::var("LOCALDESK_NVENC_BACKEND").unwrap_or_default());
        Self::open(config, choice, None)
    }
    pub(super) fn open(config: EncoderConfig, choice: BackendChoice, previous: Option<&Self>) -> Result<Self> {
        Self::select(config, choice, previous, || {
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            {
                let old = previous.and_then(|p| match &p.active {
                    ActiveEncoder::Native(n) => Some(n.as_ref()),
                    _ => None,
                });
                native_nvenc::Native::create(config, old)
                    .map(|n| ActiveEncoder::Native(Box::new(n)))
            }
            #[cfg(not(all(target_pointer_width = "64", any(target_os = "linux", windows))))]
            bail!("native NVENC requires Linux or Windows 64-bit")
        })
    }
    pub(super) fn select(
        config: EncoderConfig,
        choice: BackendChoice,
        previous: Option<&Self>,
        native: impl FnOnce() -> Result<ActiveEncoder>,
    ) -> Result<Self> {
        if choice != BackendChoice::Ffmpeg && config.preference != EncoderPreference::X264 {
            match native() {
                Ok(active) => {
                    return Ok(Self {
                        active,
                        config,
                        choice,
                        bitrate: config.bitrate_kbps,
                    })
                }
                Err(err) => warn!(target: crate::LOG_TARGET, ?choice, %err, "native NVENC unavailable, using FFmpeg"),
            }
        }
        let device = previous.and_then(|p| match &p.active {
            ActiveEncoder::Ffmpeg(f) => Some(f.codec_ctx.backing()),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            _ => None,
        });
        let ff = Self::ffmpeg(config, device.unwrap_or(&EncoderDevice::default()))?;
        Ok(Self {
            active: ActiveEncoder::Ffmpeg(Box::new(ff)),
            config,
            choice,
            bitrate: config.bitrate_kbps,
        })
    }
    fn ffmpeg(config: EncoderConfig, device: &EncoderDevice) -> Result<FfmpegH264Encoder> {
        match FfmpegH264Encoder::open(config, device) {
            Err(err)
                if matches!(
                    config.preference,
                    EncoderPreference::Nvenc | EncoderPreference::HevcNvenc
                ) =>
            {
                warn!(target: crate::LOG_TARGET, %err, "hardware encoder unavailable, using libx264");
                FfmpegH264Encoder::new(EncoderConfig {
                    preference: EncoderPreference::X264,
                    ..config
                })
            }
            r => r,
        }
    }
    pub fn rebuild(&mut self, config: EncoderConfig) -> Result<()> {
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        if let ActiveEncoder::Native(old) = &self.active {
            // Overlapping sessions on one context can crash the Linux driver
            // hundreds of submissions after resize, even with pageable input.
            let open = old.cuda_reopener();
            let codec = old.codec();
            let next = Self::select(config, self.choice, None, || {
                self.active = ActiveEncoder::Retired(codec);
                open(config).map(|n| ActiveEncoder::Native(Box::new(n)))
            });
            if next.is_err() && matches!(self.active, ActiveEncoder::Retired(_)) {
                // Both replacements failed. Try to restore the original stream.
                // Retired still supports lazy FFmpeg recovery on the next encode.
                if let Ok(mut original) = open(self.config) {
                    if self.bitrate != self.config.bitrate_kbps {
                        original.reconfigure(self.bitrate, self.config.fps)?;
                    }
                    self.active = ActiveEncoder::Native(Box::new(original));
                }
            }
            *self = next?;
            return Ok(());
        }
        *self = Self::open(config, self.choice, Some(self))?;
        Ok(())
    }
    pub fn pinned_frame_pool(&self) -> Option<Arc<dyn localdesk_core::PinnedFramePool>> {
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        if let ActiveEncoder::Native(n) = &self.active {
            return n.pinned_frame_pool();
        }
        None
    }

    pub fn codec(&self) -> VideoCodec {
        match &self.active {
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(n) => n.codec(),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Retired(codec) => *codec,
            ActiveEncoder::Ffmpeg(f) => f.codec(),
        }
    }
    pub fn output_resolution(&self) -> (u32, u32) {
        match &self.active {
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(_) | ActiveEncoder::Retired(_) => {
                (self.config.width, self.config.height)
            }
            ActiveEncoder::Ffmpeg(f) => f.output_resolution(),
        }
    }
    pub fn backend(&self) -> CodecBackend {
        match &self.active {
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(_) => CodecBackend::NativeNvenc,
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Retired(_) => CodecBackend::Unavailable,
            ActiveEncoder::Ffmpeg(f) => f.kind.backend(),
        }
    }

    pub fn needs_drop_spacing(&self) -> bool {
        !self.supports_idr_free_reconfig() && self.codec() == VideoCodec::Hevc
    }
    #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
    pub(super) fn fallback(&mut self, err: anyhow::Error) -> Result<()> {
        warn!(target: crate::LOG_TARGET, %err, "retiring native NVENC session, switching to FFmpeg");
        // Retire *before* opening another session. Driver errors can leave a
        // mapping or lock live, and FFmpeg may itself need the last NVENC slot.
        self.active = ActiveEncoder::Retired(self.codec());
        self.restore()
    }
    #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
    fn restore(&mut self) -> Result<()> {
        let mut f = Self::ffmpeg(self.config, &EncoderDevice::default())?;
        f.set_bitrate_kbps(self.bitrate);
        self.active = ActiveEncoder::Ffmpeg(Box::new(f));
        Ok(())
    }
    pub fn encode_shared(
        &mut self,
        frame: &Arc<CapturedFrame>,
        force: bool,
    ) -> Result<EncodedPacket> {
        match &mut self.active {
            ActiveEncoder::Ffmpeg(f) => f.encode_shared(frame, force),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(_) | ActiveEncoder::Retired(_) => {
                self.encode_captured(frame, force)
            }
        }
    }
    /// Last target accepted by this encoder, after clamping. Not measured throughput.
    pub fn accepted_bitrate_kbps(&self) -> u32 {
        self.bitrate
    }

    pub fn update_rate(&mut self, k: u32) -> Result<()> {
        self.update_rate_and_fps(k, self.effective_fps())
    }

    fn effective_fps(&self) -> u32 {
        #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
        if let ActiveEncoder::Native(n) = &self.active {
            return n.fps();
        }
        self.config.fps
    }

    /// Keep the configured cadence for rebuilds and FFmpeg fallback. Only native
    /// NVENC can change its per-picture budget without restarting the stream.
    pub fn update_rate_and_fps(&mut self, k: u32, fps: u32) -> Result<()> {
        let k = k.clamp(250, self.config.bitrate_kbps.max(250));
        let fps = if self.backend().is_native() && self.supports_idr_free_reconfig() {
            fps.clamp(1, self.config.fps.max(1))
        } else {
            self.config.fps
        };
        if k == self.bitrate && fps == self.effective_fps() {
            return Ok(());
        }
        match &mut self.active {
            ActiveEncoder::Ffmpeg(f) => f.set_bitrate_kbps(k),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Retired(_) => {
                self.restore()?;
                return self.update_rate(k);
            }
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(n) => {
                if let Err(e) = n.reconfigure(k, fps) {
                    self.fallback(e)?;
                    return self.update_rate(k);
                }
            }
        }
        self.bitrate = k;
        Ok(())
    }
}
impl VideoEncoder for DesktopEncoder {
    fn name(&self) -> &'static str {
        match &self.active {
            ActiveEncoder::Ffmpeg(f) => f.name(),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(n) => n.name(),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Retired(_) => "unavailable",
        }
    }
    fn supports_idr_free_reconfig(&self) -> bool {
        match &self.active {
            ActiveEncoder::Ffmpeg(f) => f.supports_idr_free_reconfig(),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(_) => true,
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Retired(_) => false,
        }
    }
    fn set_bitrate_kbps(&mut self, k: u32) {
        if let Err(err) = self.update_rate(k) {
            warn!(target: crate::LOG_TARGET, %err,"bitrate update failed")
        }
    }
    fn encode(&mut self, raw: &RawFrame, force: bool) -> Result<EncodedPacket> {
        match &mut self.active {
            ActiveEncoder::Ffmpeg(f) => f.encode(raw, force),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Retired(_) => {
                self.restore()?;
                self.encode(raw, true)
            }
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(n) => match n.cpu(raw, force, self.bitrate) {
                Ok(p) => Ok(p),
                Err(err) => {
                    self.fallback(err)?;
                    self.encode(raw, true)
                }
            },
        }
    }
    fn encode_captured(&mut self, frame: &CapturedFrame, force: bool) -> Result<EncodedPacket> {
        match &mut self.active {
            ActiveEncoder::Ffmpeg(f) => f.encode_captured(frame, force),
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Retired(_) => {
                self.restore()?;
                self.encode_captured(frame, true)
            }
            #[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
            ActiveEncoder::Native(n) => match frame {
                CapturedFrame::Cpu(x) => self.encode(x, force),
                #[cfg(target_os = "linux")]
                CapturedFrame::Gpu(gpu) if gpu.surface.pinned_bgra().is_none() => {
                    self.encode(&gpu.to_cpu_raw_frame()?, force)
                }
                CapturedFrame::Gpu(gpu) => match n.surface(gpu, force, self.bitrate) {
                    Ok(p) => Ok(p),
                    Err(err) => {
                        self.fallback(err)?;
                        self.encode_captured(frame, true)
                    }
                },
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_core::{FineTextCapturer, ScreenCapturer};
    use localdesk_proto::ChromaFormat;

    #[test]
    fn ffmpeg_ignores_fps_hints_without_restarting() -> Result<()> {
        let config = EncoderConfig {
            width: 640,
            height: 360,
            fps: 60,
            bitrate_kbps: 4000,
            preference: EncoderPreference::X264,
            chroma: ChromaFormat::Yuv444,
        };
        let mut encoder = DesktopEncoder::open(config, BackendChoice::Ffmpeg, None)?;
        let mut src = FineTextCapturer::new(config.width, config.height);
        for (i, fps) in [60, 30, 15, 60].into_iter().enumerate() {
            encoder.update_rate_and_fps(4000, fps)?;
            assert_eq!(encoder.effective_fps(), 60);
            let pkt = encoder.encode(&src.next_frame()?.expect("active source"), false)?;
            assert_eq!(pkt.header.is_keyframe, i == 0);
            assert_eq!(crate::annex_b_has_idr(&pkt), i == 0);
        }
        encoder.update_rate_and_fps(3000, 30)?;
        assert_eq!(encoder.accepted_bitrate_kbps(), 3000);
        assert_eq!(encoder.effective_fps(), 60);
        Ok(())
    }
}
