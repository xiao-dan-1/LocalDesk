//! Synchronous NVENC with one outstanding picture per session. Bitstream
//! unlock precedes input unmap. A failed submission retires the whole session.
mod abi;
mod driver;
use self::{
    abi::*,
    driver::{check, Cuda, Driver},
};
use super::{EncoderConfig, EncoderPreference};
use anyhow::{bail, ensure, Context, Result};
use bytes::Bytes;
use localdesk_core::{EncodedPacket, RawFrame};
use localdesk_proto::{
    unix_now_us, ChromaFormat, FrameTimestamps, PixelFormat, VideoCodec, VideoFrameHeader,
};
use std::{
    ptr::{from_mut, null_mut},
    sync::Arc,
};
use tracing::{info, warn};

#[repr(u32)]
#[derive(Clone, Copy)]
enum EncodeCap {
    DynamicBitrate = 20,
    IntraRefresh = 25,
    Yuv444 = 33,
}

const TUNING_ULTRA_LOW_LATENCY: u32 = 3;
const FIELD_MODE_FRAME: u32 = 1;
const PICTURE_STRUCT_FRAME: u32 = 1;
const PICTURE_TYPE_IDR: u32 = 3;
const FRAME_INTERVAL_NO_B_FRAMES: u32 = 1;
const TARGET_QUALITY: u8 = 18;
const AVC_CHROMA_420: u32 = 1;
const LIMITED_BT601_VUI: [u32; 7] = [1, 5, 0, 1, 6, 6, 6];
const RATE_CONTROL_VBR: u32 = 1;
const ENABLE_PICTURE_TYPE_DECISION: u32 = 1;
// resetEncoder=0, forceIDR=0. Preserve reference pictures and RC history.
const RECONFIG_PRESERVE_REF_AND_RC: u32 = 0;
const FORCE_IDR: u32 = 2;
const OUTPUT_HEADERS: u32 = 4;
const EOS: u32 = 8;
const IR_HEVC: u32 = 1 << 8;
const IR_AVC: u32 = 1 << 10;
const CHROMA_444: u32 = 3 << 9;
const ZERO_REORDER: u32 = 1 << 9;
const LIMIT_QP: u32 = 1 << 1;

fn rates(rc: &mut Rate, k: u32, ceiling: u32) {
    let at_ceiling = k >= ceiling;
    // Zero selects the driver default initial fullness, in bits.
    rc.initial = 0;
    if at_ceiling && rc.cq != 0 {
        // Capped CQ: let targetQuality drive VBR without a competing average.
        // Use the driver VBV default. A short explicit VBV can push P frames
        // to the QP ceiling immediately after the first intra picture.
        rc.average = 0;
        rc.vbv = 0;
    } else {
        // An ABR cut needs a bitrate target and a short VBV. Plain VBR
        // (no IR/CQ support) also needs an average at the ceiling.
        rc.average = k.saturating_mul(1000);
        rc.vbv = k
            .saturating_mul(if at_ceiling { 200 } else { 125 })
            .max(100_000);
    }
    rc.peak = k.saturating_mul(if at_ceiling { 1350 } else { 1050 });
    // Keep recovery IDRs legible after high-entropy content. ABR cuts
    // release the intra bound, leaving the full QP range for every picture.
    if rc.flags & LIMIT_QP != 0 {
        rc.max_qp = [51, 51, if at_ceiling { 32 } else { 51 }];
    }
}

// Only the caller-owned candidate is updated. The live configuration is
// replaced after the synchronous reconfigure call succeeds.
fn reconfigure_params(init: Init, next: &mut Config, kbps: u32, ceiling: u32) -> Reconfigure {
    rates(&mut next.rc, kbps, ceiling);
    let mut request = Reconfigure::new();
    request.params = init;
    request.params.cfg = from_mut(next);
    request.flags = RECONFIG_PRESERVE_REF_AND_RC;
    request
}

fn configure(c: &mut Config, cfg: EncoderConfig, hevc: bool, ir: bool) {
    c.profile = if hevc { REXT } else { HIGH };
    c.gop = cfg.fps.saturating_mul(10);
    c.interval = FRAME_INTERVAL_NO_B_FRAMES;
    c.field_mode = FIELD_MODE_FRAME;
    c.rc = Rate::new();
    c.rc.mode = RATE_CONTROL_VBR;
    c.rc.flags = ZERO_REORDER;
    if ir {
        c.rc.flags |= LIMIT_QP;
        c.rc.cq = TARGET_QUALITY;
    }
    rates(&mut c.rc, cfg.bitrate_kbps, cfg.bitrate_kbps);
    let period = if ir {
        cfg.fps.saturating_mul(2).max(2)
    } else {
        0
    };
    let count = if ir { (cfg.fps / 6).clamp(1, 10) } else { 0 };
    let p = &mut c.codec;
    // Driver RGB conversion must match the viewer's limited BT.601 matrix.
    // VUI starts at byte 64 (HEVC) / 72 (AVC), videoSignalTypePresent at +8.
    let signal = if hevc { 18 } else { 20 };
    p[signal..signal + LIMITED_BT601_VUI.len()].copy_from_slice(&LIMITED_BT601_VUI);
    if hevc {
        p[4] = (p[4] & !(IR_HEVC | CHROMA_444)) | CHROMA_444 | if ir { IR_HEVC } else { 0 };
        p[5] = c.gop;
        p[6] = period;
        p[7] = count;
    } else {
        p[0] = (p[0] & !IR_AVC) | if ir { IR_AVC } else { 0 };
        p[2] = c.gop;
        p[13] = period;
        p[14] = count;
        p[48] = AVC_CHROMA_420;
    }
}

struct Registration {
    handle: Ptr,
    #[cfg(windows)]
    texture: Option<localdesk_core::D3d11Input>,
}
pub(super) struct Native {
    driver: Driver,
    cu: Option<Arc<Cuda>>,
    #[cfg(windows)]
    generation: u64,
    session: Ptr,
    #[cfg(windows)]
    device: Option<localdesk_core::D3d11Input>,
    spec: EncoderConfig,
    codec: VideoCodec,
    config: Box<Config>,
    init: Init,
    initialized: bool,
    gpu: u64,
    resources: Vec<Registration>,
    output: Ptr,
    mapped: Ptr,
    locked: bool,
    pts: u64,
}
// SAFETY: all driver calls and capture leases are exclusive to &mut Native.
// CUDA bindings are scoped per operation. DXGI devices are multithread protected.
unsafe impl Send for Native {}

impl Native {
    pub fn name(&self) -> &'static str {
        if self.codec == VideoCodec::Hevc {
            "native_hevc_nvenc"
        } else {
            "native_h264_nvenc"
        }
    }
    pub fn codec(&self) -> VideoCodec {
        self.codec
    }
    pub fn create(cfg: EncoderConfig, previous: Option<&Self>) -> Result<Self> {
        #[cfg(windows)]
        if let Some(old) = previous {
            if let Some(lease) = &old.device {
                return Self::direct(cfg, lease, old.generation);
            }
        }
        Self::cuda(cfg, previous)
    }
    #[cfg(windows)]
    fn direct(
        cfg: EncoderConfig,
        lease: &localdesk_core::D3d11Input,
        generation: u64,
    ) -> Result<Self> {
        let mut next = Self::open(cfg, None, lease.device())?;
        next.device = Some(lease.clone());
        next.generation = generation;
        Ok(next)
    }
    fn cuda(cfg: EncoderConfig, previous: Option<&Self>) -> Result<Self> {
        let cu = match previous.and_then(|n| n.cu.as_ref()) {
            Some(c) => Arc::clone(c),
            None => Cuda::new()?,
        };
        let _bound = cu.enter()?;
        Self::open(cfg, Some(Arc::clone(&cu)), cu.ctx)
    }
    fn open(cfg: EncoderConfig, cu: Option<Arc<Cuda>>, device: Ptr) -> Result<Self> {
        let codec = match (cfg.preference, cfg.chroma) {
            (EncoderPreference::Auto | EncoderPreference::HevcNvenc, ChromaFormat::Yuv444) => {
                VideoCodec::Hevc
            }
            (EncoderPreference::Auto | EncoderPreference::Nvenc, ChromaFormat::Yuv420) => {
                VideoCodec::H264
            }
            _ => bail!("unsupported native codec/chroma"),
        };
        ensure!(
            cfg.width >= 144
                && cfg.height >= 144
                && cfg.width <= 8192
                && cfg.height <= 8192
                && cfg.width % 2 == 0
                && cfg.height % 2 == 0
                && cfg.fps > 0,
            "invalid NVENC dimensions or fps"
        );
        let mut retry = false;
        let first = Self::attempt(cfg, codec, cu.clone(), device, true, &mut retry);
        match first {
            Err(err) if retry => {
                warn!(%err,"NVENC intra-refresh rejected, retrying VBR on a fresh session");
                Self::attempt(cfg, codec, cu, device, false, &mut retry)
            }
            r => r,
        }
    }
    fn attempt(
        spec: EncoderConfig,
        codec: VideoCodec,
        cu: Option<Arc<Cuda>>,
        device: Ptr,
        try_ir: bool,
        retry: &mut bool,
    ) -> Result<Self> {
        let driver = Driver::load()?;
        let t = driver.table;
        let mut s = Self {
            driver,
            cu,
            session: null_mut(),
            #[cfg(windows)]
            device: None,
            spec,
            codec,
            config: Box::new(Config::new()),
            init: Init::new(),
            initialized: false,
            gpu: 0,
            resources: Vec::new(),
            output: null_mut(),
            mapped: null_mut(),
            locked: false,
            pts: 0,
            #[cfg(windows)]
            generation: 0,
        };
        let mut o = OpenParams::new();
        o.device = device;
        o.kind = u32::from(s.cu.is_some());
        o.api = API;
        let open = t.open.context("missing openSessionEx")?;
        check(unsafe { open(&mut o, &mut s.session) }, "openSessionEx")?;
        ensure!(!s.session.is_null(), "empty NVENC session");
        let hevc = codec == VideoCodec::Hevc;
        let guid = if hevc { HEVC } else { AVC };
        let cap = |n: EncodeCap| -> Result<bool> {
            let mut c = Caps::new();
            c.query = n as u32;
            let mut v = 0;
            let f = t.caps.context("missing getEncodeCaps")?;
            check(
                unsafe { f(s.session, guid, &mut c, &mut v) },
                "getEncodeCaps",
            )?;
            Ok(v != 0)
        };
        ensure!(
            cap(EncodeCap::DynamicBitrate)? && (!hevc || cap(EncodeCap::Yuv444)?),
            "no dynamic bitrate or 4:4:4 support"
        );
        let ir = try_ir && cap(EncodeCap::IntraRefresh).unwrap_or(false);
        let mut preset = Preset::new();
        preset.cfg = Config::new();
        let query = t.preset.context("missing getPresetConfigEx")?;
        check(
            unsafe { query(s.session, guid, P1, TUNING_ULTRA_LOW_LATENCY, &mut preset) },
            "getPresetConfigEx",
        )?;
        *s.config = preset.cfg;
        configure(&mut s.config, spec, hevc, ir);
        let mut init = Init::new();
        init.codec = guid;
        init.preset = P1;
        init.width = spec.width;
        init.height = spec.height;
        init.dar_w = spec.width;
        init.dar_h = spec.height;
        init.max_w = spec.width;
        init.max_h = spec.height;
        init.fps = spec.fps;
        init.den = 1;
        init.ptd = ENABLE_PICTURE_TYPE_DECISION;
        init.tuning = TUNING_ULTRA_LOW_LATENCY;
        init.cfg = from_mut(&mut *s.config);
        *retry = ir;
        s.call(t.init, from_mut(&mut init).cast(), "initializeEncoder")?;
        *retry = false;
        s.init = init;
        s.initialized = true;
        let mut out = Output::new();
        s.call(
            t.create_output,
            from_mut(&mut out).cast(),
            "createBitstreamBuffer",
        )?;
        s.output = out.handle;
        ensure!(!s.output.is_null(), "missing NVENC output");
        if let Some(cu) = &s.cu {
            s.gpu = cu.allocate((spec.width * spec.height * 4) as usize)?;
            let handle = s.register(s.gpu as Ptr, spec.width * 4)?;
            s.resources.push(Registration {
                handle,
                #[cfg(windows)]
                texture: None,
            });
        }
        info!(
            encoder = s.name(),
            abi = API,
            ir,
            cq = s.config.rc.cq,
            width = spec.width,
            height = spec.height,
            input = if s.cu.is_some() { "cuda" } else { "d3d11" },
            "initialized native NVENC"
        );
        Ok(s)
    }
    // The typed API table and parameter layouts are checked against the SDK ABI.
    fn call(&self, entry: Option<Call>, p: Ptr, op: &str) -> Result<()> {
        let f = entry.context("missing NVENC entry point")?;
        check(unsafe { f(self.session, p) }, op)
    }
    fn register(&self, resource: Ptr, pitch: u32) -> Result<Ptr> {
        let mut r = Register::new();
        r.kind = u32::from(self.cu.is_some());
        r.width = self.spec.width;
        r.height = self.spec.height;
        r.pitch = pitch;
        r.resource = resource;
        r.format = BGRA;
        self.call(
            self.driver.table.register,
            from_mut(&mut r).cast(),
            "registerResource",
        )?;
        ensure!(!r.handle.is_null(), "missing registered resource");
        Ok(r.handle)
    }
    pub fn reconfigure(&mut self, k: u32) -> Result<()> {
        let _bound = self.cu.as_ref().map(|cu| cu.enter()).transpose()?;
        let mut next = self.config.clone();
        let mut r = reconfigure_params(self.init, &mut next, k, self.spec.bitrate_kbps);
        self.call(
            self.driver.table.reconfigure,
            from_mut(&mut r).cast(),
            "reconfigureEncoder",
        )?;
        self.config = next;
        self.init.cfg = from_mut(&mut *self.config);
        Ok(())
    }
    pub fn cpu(&mut self, x: &RawFrame, key: bool, k: u32) -> Result<EncodedPacket> {
        let stride = self.spec.width * 4;
        ensure!(
            x.format == PixelFormat::Bgra
                && x.width == self.spec.width
                && x.height == self.spec.height
                && x.stride >= stride,
            "native input requires matching BGRA"
        );
        let need = (x.height - 1) as usize * x.stride as usize + stride as usize;
        ensure!(x.data.len() >= need, "short BGRA input");
        #[cfg(windows)]
        if self.cu.is_none() {
            let mut cpu = Self::cuda(self.spec, None)?;
            if k != self.spec.bitrate_kbps {
                cpu.reconfigure(k)?
            }
            *self = cpu;
        }
        #[cfg(not(windows))]
        let _ = k;
        let cu = Arc::clone(self.cu.as_ref().context("no CUDA device")?);
        let _bound = cu.enter()?;
        if x.stride == stride {
            cu.copy(self.gpu, &x.data[..need])?
        } else {
            let mut packed = Vec::with_capacity((stride * x.height) as usize);
            for row in x.data[..need].chunks(x.stride as usize) {
                packed.extend_from_slice(&row[..stride as usize]);
            }
            cu.copy(self.gpu, &packed)?
        }
        self.submit(self.resources[0].handle, stride, x.seq, x.capture_us, key)
    }
    #[cfg(windows)]
    pub fn surface(
        &mut self,
        x: &localdesk_core::GpuRawFrame,
        key: bool,
        k: u32,
    ) -> Result<EncodedPacket> {
        ensure!(
            x.format == PixelFormat::Bgra
                && (x.width, x.height) == (self.spec.width, self.spec.height),
            "incompatible D3D11 surface"
        );
        let lease = x
            .surface
            .d3d11_input()
            .context("D3D11 handles unavailable")?;
        let generation = x.surface.device_generation();
        if self.cu.is_some()
            || self.generation != generation
            || self.device.as_ref().map(|d| d.device()) != Some(lease.device())
        {
            let mut next = Self::direct(self.spec, &lease, generation)?;
            if k != self.spec.bitrate_kbps {
                next.reconfigure(k)?
            }
            *self = next;
        }
        let texture = lease.texture();
        let handle = if let Some(r) = self
            .resources
            .iter()
            .find(|r| r.texture.as_ref().is_some_and(|l| l.texture() == texture))
        {
            r.handle
        } else {
            // Bound registrations even if a capturer allocates transient textures.
            if self.resources.len() >= 8 {
                self.call(
                    self.driver.table.unregister,
                    self.resources[0].handle,
                    "unregisterResource",
                )?;
                self.resources.remove(0);
            }
            let handle = self.register(texture, 0)?;
            self.resources.push(Registration {
                handle,
                texture: Some(lease),
            });
            handle
        };
        self.submit(handle, 0, x.seq, x.capture_us, key)
    }
    fn submit(
        &mut self,
        handle: Ptr,
        pitch: u32,
        seq: u64,
        capture_us: u64,
        key: bool,
    ) -> Result<EncodedPacket> {
        let t = &self.driver.table;
        let mut map = Map::new();
        map.handle = handle;
        self.call(t.map, from_mut(&mut map).cast(), "mapInputResource")?;
        self.mapped = map.mapped;
        ensure!(
            !self.mapped.is_null() && map.format == BGRA,
            "unexpected mapped NVENC format"
        );
        let mut p = Picture::new();
        p.width = self.spec.width;
        p.height = self.spec.height;
        p.pitch = pitch;
        p.index = self.pts as u32;
        p.pts = self.pts;
        p.duration = 1;
        p.input = self.mapped;
        p.output = self.output;
        p.format = map.format;
        p.structure = PICTURE_STRUCT_FRAME;
        if key || self.pts == 0 {
            p.flags = FORCE_IDR | OUTPUT_HEADERS
        }
        self.call(t.encode, from_mut(&mut p).cast(), "encodePicture")?;
        let mut lock = Lock::new();
        lock.output = self.output;
        self.call(t.lock, from_mut(&mut lock).cast(), "lockBitstream")?;
        self.locked = true;
        ensure!(
            lock.pts == self.pts && !lock.data.is_null() && lock.len > 0,
            "unexpected NVENC bitstream"
        );
        // SAFETY: valid until unlock, copied into packet-owned storage.
        let payload = Bytes::copy_from_slice(unsafe {
            std::slice::from_raw_parts(lock.data.cast(), lock.len as usize)
        });
        self.call(t.unlock, self.output, "unlockBitstream")?;
        self.locked = false;
        self.call(t.unmap, self.mapped, "unmapInputResource")?;
        self.mapped = null_mut();
        self.pts += 1;
        let is_keyframe = lock.picture_type == PICTURE_TYPE_IDR;
        ensure!(p.flags == 0 || is_keyframe, "NVENC did not honor IDR");
        Ok(EncodedPacket {
            header: VideoFrameHeader {
                seq,
                width: p.width,
                height: p.height,
                codec: self.codec,
                chroma: self.spec.chroma,
                is_keyframe,
                timestamps: FrameTimestamps {
                    capture_us,
                    encode_done_us: unix_now_us(),
                    ..Default::default()
                },
                payload_len: lock.len,
            },
            payload,
        })
    }
}
impl Drop for Native {
    fn drop(&mut self) {
        let _bound = self.cu.as_ref().and_then(|c| c.enter().ok());
        if self.session.is_null() {
            return;
        }
        let t = &self.driver.table;
        let release = |f, p, op| {
            if let Err(err) = self.call(f, p, op) {
                warn!(%err,"NVENC teardown")
            }
        };
        if self.locked {
            release(t.unlock, self.output, "unlock")
        }
        if self.initialized {
            let mut p = Picture::new();
            p.flags = EOS;
            release(t.encode, from_mut(&mut p).cast(), "EOS")
        }
        if !self.mapped.is_null() {
            release(t.unmap, self.mapped, "unmap")
        }
        for r in &self.resources {
            release(t.unregister, r.handle, "unregister")
        }
        if !self.output.is_null() {
            release(t.destroy_output, self.output, "destroy output")
        }
        if let Some(close) = t.close {
            if let Err(err) = check(unsafe { close(self.session) }, "destroy encoder") {
                warn!(%err)
            }
        }
        if let Some(c) = &self.cu {
            if self.gpu != 0 {
                if let Err(err) = c.free(self.gpu) {
                    warn!(%err)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BackendChoice, DesktopEncoder, VideoEncoder};
    fn config() -> EncoderConfig {
        EncoderConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 12_000,
            preference: EncoderPreference::Auto,
            chroma: ChromaFormat::Yuv444,
        }
    }

    #[test]
    fn reject_old_abi_and_fall_through_to_ffmpeg() -> Result<()> {
        assert!(driver::negotiate(0xbf).is_err());
        assert_eq!(driver::negotiate(0xc0)?, API);
        assert_eq!(driver::negotiate(0xd0)?, API);
        // Dimensions below NVENC minimum force the FFmpeg software path
        // deterministically, without changing the process's GPU visibility.
        let cfg = EncoderConfig {
            width: 128,
            height: 128,
            ..config()
        };
        for choice in [BackendChoice::Native, BackendChoice::Auto] {
            let mut called = false;
            let enc = DesktopEncoder::select(cfg, choice, None, || {
                called = true;
                driver::negotiate(0xbf)?;
                panic!("old driver accepted")
            })?;
            assert!(called);
            assert_eq!(enc.name(), "libx264");
            assert!(!enc.supports_idr_free_reconfig() && !enc.needs_drop_spacing());
        }
        let enc =
            DesktopEncoder::select(cfg, BackendChoice::Ffmpeg, None, || panic!("native called"))?;
        assert_eq!(enc.name(), "libx264");
        Ok(())
    }

    #[test]
    #[ignore = "requires native CUDA NVENC and FFmpeg HEVC NVENC"]
    fn native_resize_reuses_cuda_and_fallback_releases_it() -> Result<()> {
        use crate::ActiveEncoder;
        let mut enc = DesktopEncoder::open(config(), BackendChoice::Auto, None)?;
        let device = |enc: &DesktopEncoder| match &enc.active {
            ActiveEncoder::Native(n) => Arc::downgrade(n.cu.as_ref().unwrap()),
            _ => panic!("expected native CUDA"),
        };
        let first = device(&enc);
        for i in 0..8 {
            let (width, height) = if i % 2 == 0 {
                (1280, 720)
            } else {
                (1920, 1080)
            };
            enc.rebuild(EncoderConfig {
                width,
                height,
                ..config()
            })?;
            assert!(first.ptr_eq(&device(&enc)));
            assert_eq!(first.strong_count(), 1);
            assert!(!enc.needs_drop_spacing());
        }
        enc.fallback(anyhow::anyhow!("simulated device failure"))?;
        assert!(first.upgrade().is_none());
        assert_eq!(enc.name(), "hevc_nvenc");
        assert!(!enc.supports_idr_free_reconfig() && enc.needs_drop_spacing());
        Ok(())
    }

    #[test]
    fn reconfigure_keeps_reference_chain_and_points_to_candidate_rc() {
        for hevc in [false, true] {
            for ir in [false, true] {
                let mut spec = config();
                if !hevc {
                    spec.chroma = ChromaFormat::Yuv420;
                }
                let mut live = Config::new();
                configure(&mut live, spec, hevc, ir);
                let mut init = Init::new();
                init.cfg = from_mut(&mut live);
                init.width = spec.width;
                let mut candidate = live;
                for rate in [12_000, 8400, 5880, 4116, 2000, 250, 12_000, 12_000] {
                    let r = reconfigure_params(init, &mut candidate, rate, spec.bitrate_kbps);
                    assert_eq!(r.version, 0xf001000c);
                    assert_eq!(r.params.version, 0xf005000c);
                    assert_eq!(r.flags, 0);
                    assert_eq!(r.params.width, spec.width);
                    assert_ne!(r.params.cfg, init.cfg);
                    assert!(std::ptr::eq(r.params.cfg, &candidate));
                    let rc = &candidate.rc;
                    let top = rate == spec.bitrate_kbps;
                    assert_eq!(rc.average, if ir && top { 0 } else { rate * 1000 });
                    assert_eq!(rc.peak, rate * if top { 1350 } else { 1050 });
                    assert_eq!(
                        rc.vbv,
                        if ir && top {
                            0
                        } else {
                            (rate * if top { 200 } else { 125 }).max(100_000)
                        }
                    );
                    assert_eq!(rc.cq, if ir { 18 } else { 0 });
                    assert_eq!(live.rc.peak, 16_200_000);
                }
            }
        }
    }

    #[test]
    fn sdk_bitfields_ir_and_rate_limits() {
        let mut c = Config::new();
        configure(&mut c, config(), true, true);
        assert_eq!(c.rc.flags, 0x202);
        assert_eq!(c.rc.cq, 18);
        assert_eq!(c.rc.max_qp, [51, 51, 32]);
        assert_eq!(&c.codec[4..8], &[0x700, 600, 120, 10]);
        assert_eq!(&c.codec[18..25], &[1, 5, 0, 1, 6, 6, 6]);
        rates(&mut c.rc, 2000, 12000);
        assert_eq!(
            (c.rc.average, c.rc.peak, c.rc.vbv),
            (2_000_000, 2_100_000, 250_000)
        );
        assert_eq!(c.rc.max_qp, [51; 3]);
        let mut c = Config::new();
        configure(&mut c, config(), false, true);
        assert_eq!(c.codec[0], 0x400);
        assert_eq!(c.codec[48], 1);
        assert_eq!(&c.codec[13..15], &[120, 10]);
        configure(&mut c, config(), false, false);
        assert_eq!(c.codec[0], 0);
        assert_eq!(&c.codec[13..15], &[0, 0]);
        assert_eq!((c.rc.flags, c.rc.mode, c.rc.cq), (0x200, 1, 0));
        assert_eq!(FORCE_IDR | OUTPUT_HEADERS, 6);
    }
}

#[cfg(test)]
#[test]
fn capped_cq_round_trip_preserves_policy_across_frame_sizes() {
    for (width, height, fps) in [
        (1280, 720, 30),
        (1920, 1080, 60),
        (2560, 1440, 60),
        (3840, 2160, 120),
    ] {
        let spec = EncoderConfig {
            width,
            height,
            fps,
            bitrate_kbps: 12_000,
            preference: EncoderPreference::Auto,
            chroma: ChromaFormat::Yuv444,
        };
        let mut c = Config::new();
        configure(&mut c, spec, true, true);
        let snapshot = |r: &Rate| (r.average, r.peak, r.vbv, r.initial, r.max_qp);
        let top = (0, 16_200_000, 0, 0, [51, 51, 32]);
        assert_eq!(snapshot(&c.rc), top);
        for k in [8400, 5880, 4116, 2000, 1500, 250] {
            rates(&mut c.rc, k, spec.bitrate_kbps);
            assert_eq!(
                snapshot(&c.rc),
                (k * 1000, k * 1050, (k * 125).max(100_000), 0, [51; 3])
            );
        }
        rates(&mut c.rc, spec.bitrate_kbps, spec.bitrate_kbps);
        assert_eq!(snapshot(&c.rc), top);
        assert_eq!((c.rc.cq, c.rc.flags), (18, ZERO_REORDER | LIMIT_QP));
        configure(&mut c, spec, true, false);
        assert_eq!(
            (c.rc.average, c.rc.vbv, c.rc.initial),
            (12_000_000, 2_400_000, 0)
        );
        assert_eq!((c.rc.cq, c.rc.flags), (0, ZERO_REORDER));
    }
}
