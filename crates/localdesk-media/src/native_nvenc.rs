//! Synchronous NVENC with one outstanding picture per session. Bitstream
//! unlock precedes input unmap. A failed submission retires the whole session.
mod abi;
mod driver;
#[cfg(target_os = "linux")]
mod pinned;
#[cfg(test)]
mod lifecycle_tests;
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
    let cq = rc.cq != 0;
    rc.initial = 0;
    // Keep the CQ ladder within the ceiling's envelope. Every lower tier uses
    // the same peak and 150 ms credit, so neither value can fall when k rises.
    let (peak, buffer_ms) = if cq {
        (1000, 150)
    } else if at_ceiling {
        (1350, 200)
    } else {
        (1050, 125)
    };
    rc.peak = k.saturating_mul(peak);
    rc.average = k.saturating_mul(1000);
    // Even the 100 kbit floor must fit in 300 ms at the lowest ABR rates.
    rc.vbv = k
        .saturating_mul(buffer_ms)
        .max(100_000)
        .min(k.saturating_mul(300));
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

type Handle = std::ptr::NonNull<std::ffi::c_void>;

/// Static dispatch keeps fake operations out of the production driver table.
///
/// # Safety
/// On successful lock, non-null bitstream data must be readable for the
/// reported byte length until unlock, even if the picture metadata is invalid.
unsafe trait Operations {
    fn initialize(&self, init: &mut Init) -> Result<()>;
    fn create_output(&self) -> Result<Handle>;
    fn destroy_output(&self, output: Handle) -> Result<()>;
    fn register(&self, params: &mut Register) -> Result<Handle>;
    fn unregister(&self, handle: Handle) -> Result<()>;
    fn map(&self, handle: Handle) -> Result<(Handle, u32)>;
    fn unmap(&self, input: Handle) -> Result<()>;
    fn encode(&self, picture: &mut Picture) -> Result<()>;
    fn lock(&self, output: Handle, lock: &mut Lock) -> Result<()>;
    fn unlock(&self, output: Handle) -> Result<()>;
    fn close(&self) -> Result<()>;
}

struct Nvenc {
    driver: Driver,
    handle: Handle,
}

impl Nvenc {
    fn call(&self, entry: Option<Call>, p: Ptr, op: &str) -> Result<()> {
        let f = entry.context("missing NVENC entry point")?;
        // SAFETY: each private wrapper pairs the entry with its SDK parameter type.
        check(unsafe { f(self.handle.as_ptr(), p) }, op)
    }
}

// SAFETY: synchronous NVENC owns the output until unlockBitstream.
unsafe impl Operations for Nvenc {
    fn initialize(&self, init: &mut Init) -> Result<()> {
        self.call(
            self.driver.table.init,
            from_mut(init).cast(),
            "initializeEncoder",
        )
    }
    fn create_output(&self) -> Result<Handle> {
        let mut out = Output::new();
        self.call(
            self.driver.table.create_output,
            from_mut(&mut out).cast(),
            "createBitstreamBuffer",
        )?;
        Handle::new(out.handle).context("missing NVENC output")
    }
    fn destroy_output(&self, output: Handle) -> Result<()> {
        self.call(
            self.driver.table.destroy_output,
            output.as_ptr(),
            "destroyBitstreamBuffer",
        )
    }
    fn register(&self, params: &mut Register) -> Result<Handle> {
        self.call(
            self.driver.table.register,
            from_mut(params).cast(),
            "registerResource",
        )?;
        Handle::new(params.handle).context("missing registered resource")
    }
    fn unregister(&self, handle: Handle) -> Result<()> {
        self.call(
            self.driver.table.unregister,
            handle.as_ptr(),
            "unregisterResource",
        )
    }
    fn map(&self, handle: Handle) -> Result<(Handle, u32)> {
        let mut map = Map::new();
        map.handle = handle.as_ptr();
        self.call(
            self.driver.table.map,
            from_mut(&mut map).cast(),
            "mapInputResource",
        )?;
        Ok((
            Handle::new(map.mapped).context("missing mapped NVENC input")?,
            map.format,
        ))
    }
    fn unmap(&self, input: Handle) -> Result<()> {
        self.call(
            self.driver.table.unmap,
            input.as_ptr(),
            "unmapInputResource",
        )
    }
    fn encode(&self, picture: &mut Picture) -> Result<()> {
        self.call(
            self.driver.table.encode,
            from_mut(picture).cast(),
            "encodePicture",
        )
    }
    fn lock(&self, output: Handle, lock: &mut Lock) -> Result<()> {
        lock.output = output.as_ptr();
        self.call(
            self.driver.table.lock,
            from_mut(lock).cast(),
            "lockBitstream",
        )
    }
    fn unlock(&self, output: Handle) -> Result<()> {
        self.call(self.driver.table.unlock, output.as_ptr(), "unlockBitstream")
    }
    fn close(&self) -> Result<()> {
        let close = self.driver.table.close.context("missing destroyEncoder")?;
        // SAFETY: the owning session closes its live handle once, before driver unload.
        check(unsafe { close(self.handle.as_ptr()) }, "destroyEncoder")
    }
}

fn cleanup(result: Result<()>) {
    if let Err(err) = result {
        warn!(%err, "NVENC teardown");
    }
}

struct OpenedSession<D: Operations>(D);

impl<D: Operations> Drop for OpenedSession<D> {
    fn drop(&mut self) {
        cleanup(self.0.close());
    }
}

// The three owners share a single opened encoder. Rc never escapes the
// encoder or crosses threads independently. Frame submission only borrows it.
type Session<D> = std::rc::Rc<OpenedSession<D>>;
struct InitializedSession<D: Operations> {
    session: Session<D>,
}

impl<D: Operations> OpenedSession<D> {
    fn initialize(self, init: &mut Init) -> Result<InitializedSession<D>> {
        self.0.initialize(init)?;
        Ok(InitializedSession {
            session: std::rc::Rc::new(self),
        })
    }
}

impl<D: Operations> Drop for InitializedSession<D> {
    fn drop(&mut self) {
        let mut p = Picture::new();
        p.flags = EOS;
        cleanup(self.session.0.encode(&mut p));
    }
}

struct OutputBuffer<D: Operations> {
    session: Session<D>,
    handle: Handle,
}

impl<D: Operations> Drop for OutputBuffer<D> {
    fn drop(&mut self) {
        cleanup(self.session.0.destroy_output(self.handle));
    }
}

struct Registration<D: Operations> {
    session: Option<Session<D>>,
    handle: Handle,
}

#[cfg(any(windows, test))]
impl<D: Operations> Registration<D> {
    fn unregister(&mut self) -> Result<()> {
        if let Some(session) = &self.session {
            session.0.unregister(self.handle)?;
            self.session = None;
        }
        Ok(())
    }
}

impl<D: Operations> Drop for Registration<D> {
    fn drop(&mut self) {
        if let Some(session) = &self.session {
            cleanup(session.0.unregister(self.handle));
        }
    }
}

enum InputResource {
    Cuda(std::num::NonZeroU64),
    #[cfg(any(windows, test))]
    Direct(Ptr),
}

fn bgra_layout(width: u32, height: u32) -> Result<(u32, usize)> {
    ensure!(width != 0 && height != 0, "empty NVENC input");
    let pitch = u32::try_from(u64::from(width) * 4).context("NVENC pitch overflow")?;
    let bytes = pitch.checked_mul(height).context("NVENC surface overflow")?;
    Ok((pitch, usize::try_from(bytes)?))
}

impl<D: Operations> InitializedSession<D> {
    fn output(&self) -> Result<OutputBuffer<D>> {
        Ok(OutputBuffer {
            session: self.session.clone(),
            handle: self.session.0.create_output()?,
        })
    }

    fn register(&self, spec: EncoderConfig, resource: InputResource) -> Result<Registration<D>> {
        let (pitch, _) = bgra_layout(spec.width, spec.height)?;
        let mut r = Register::new();
        match resource {
            InputResource::Cuda(address) => {
                r.kind = 1;
                r.pitch = pitch;
                r.resource = address.get() as Ptr;
            }
            #[cfg(any(windows, test))]
            InputResource::Direct(texture) => {
                r.kind = 0;
                r.pitch = 0;
                r.resource = texture;
            }
        }
        r.width = spec.width;
        r.height = spec.height;
        r.format = BGRA;
        Ok(Registration {
            session: Some(self.session.clone()),
            handle: self.session.0.register(&mut r)?,
        })
    }
}

// Rust drops fields in declaration order: EOS, unregister, destroy output,
// last session reference (destroy encoder), then release backing storage.
struct Ready<D: Operations, I, B> {
    encoder: InitializedSession<D>,
    inputs: I,
    output: OutputBuffer<D>,
    backing: B,
}

impl<D: Operations> InitializedSession<D> {
    fn prepare<I, B>(
        self,
        acquire: impl FnOnce() -> Result<B>,
        register: impl FnOnce(&Self, &B) -> Result<I>,
    ) -> Result<Ready<D, I, B>> {
        // Locals drop in reverse declaration order on error. Even when
        // registration fails, close NVENC before freeing the CUDA buffer.
        let backing;
        let output;
        let encoder = self;
        output = encoder.output()?;
        backing = acquire()?;
        let inputs = register(&encoder, &backing)?;
        Ok(Ready {
            encoder,
            inputs,
            output,
            backing,
        })
    }

    fn cuda<C: CudaMemory>(self, spec: EncoderConfig, cu: C) -> Result<CudaSession<D, C>> {
        let (_, bytes) = bgra_layout(spec.width, spec.height)?;
        self.prepare(
            || {
                let address = std::num::NonZeroU64::new(cu.allocate(bytes)?)
                    .context("missing CUDA input allocation")?;
                Ok(CudaInputBuffer { cu, address })
            },
            |encoder, buffer| encoder.register(spec, InputResource::Cuda(buffer.address)),
        )
    }
}

trait CudaMemory {
    fn allocate(&self, bytes: usize) -> Result<u64>;
    fn free(&self, address: u64) -> Result<()>;
}

impl CudaMemory for Arc<Cuda> {
    fn allocate(&self, bytes: usize) -> Result<u64> {
        self.as_ref().allocate(bytes)
    }
    fn free(&self, address: u64) -> Result<()> {
        self.as_ref().free(address)
    }
}

struct CudaInputBuffer<C: CudaMemory> {
    cu: C,
    address: std::num::NonZeroU64,
}

impl<C: CudaMemory> Drop for CudaInputBuffer<C> {
    fn drop(&mut self) {
        cleanup(self.cu.free(self.address.get()));
    }
}

type CudaSession<D, C> = Ready<D, Registration<D>, CudaInputBuffer<C>>;
#[cfg(windows)]
type TextureCache = Vec<(Registration<Nvenc>, localdesk_core::D3d11Input)>;

#[derive(Clone, Copy)]
enum Device<'a> {
    Cuda(&'a Arc<Cuda>),
    #[cfg(windows)]
    Direct(&'a localdesk_core::D3d11Input),
}

enum Resources {
    Cuda(CudaSession<Nvenc, Arc<Cuda>>),
    #[cfg(windows)]
    Direct(Ready<Nvenc, TextureCache, localdesk_core::D3d11Input>),
}

impl Resources {
    fn cuda(&self) -> Option<&Arc<Cuda>> {
        match self {
            Self::Cuda(session) => Some(&session.backing.cu),
            #[cfg(windows)]
            Self::Direct(_) => None,
        }
    }

    fn ops(&self) -> &Nvenc {
        match self {
            Self::Cuda(session) => &session.encoder.session.0,
            #[cfg(windows)]
            Self::Direct(session) => &session.encoder.session.0,
        }
    }
}

struct MappedInput<'a, D: Operations> {
    ops: &'a D,
    input: Option<Handle>,
}

impl<'a, D: Operations> MappedInput<'a, D> {
    fn map(ops: &'a D, handle: Handle) -> Result<Self> {
        let (input, format) = ops.map(handle)?;
        let guard = Self { ops, input: Some(input) };
        ensure!(format == BGRA, "unexpected mapped NVENC format");
        Ok(guard)
    }

    fn lock<'m>(&'m self, output: Handle, data: &'m mut Lock) -> Result<LockedBitstream<'m, D>> {
        self.ops.lock(output, data)?;
        Ok(LockedBitstream {
            ops: self.ops,
            output,
            data,
            armed: true,
        })
    }

    fn unmap(self) -> Result<()> {
        let mut this = self;
        let input = this.input.take().context("mapped input already released")?;
        // Taking the handle disarms Drop exactly once, even when unmap reports an error.
        this.ops.unmap(input)
    }

    fn handle(&self) -> Result<Handle> {
        self.input.context("mapped input already released")
    }
}

impl<D: Operations> Drop for MappedInput<'_, D> {
    fn drop(&mut self) {
        if let Some(input) = self.input.take() {
            cleanup(self.ops.unmap(input));
        }
    }
}

struct LockedBitstream<'a, D: Operations> {
    ops: &'a D,
    output: Handle,
    data: &'a Lock,
    armed: bool,
}

impl<D: Operations> LockedBitstream<'_, D> {
    fn copy(&self, pts: u64) -> Result<(Bytes, bool)> {
        let lock = self.data;
        ensure!(
            lock.pts == pts && !lock.data.is_null() && lock.len > 0,
            "unexpected NVENC bitstream"
        );
        // SAFETY: Operations guarantees this slice until the guard unlocks it.
        let payload = Bytes::copy_from_slice(unsafe {
            std::slice::from_raw_parts(lock.data.cast(), lock.len as usize)
        });
        Ok((payload, lock.picture_type == PICTURE_TYPE_IDR))
    }

    fn unlock(self) -> Result<()> {
        let mut this = self;
        this.armed = false;
        this.ops.unlock(this.output)
    }
}

impl<D: Operations> Drop for LockedBitstream<'_, D> {
    fn drop(&mut self) {
        if self.armed {
            cleanup(self.ops.unlock(self.output));
        }
    }
}

impl<D: Operations, I, B> Ready<D, I, B> {
    fn submit(&mut self, handle: Handle, p: &mut Picture) -> Result<(Bytes, bool)> {
        let ops = &self.encoder.session.0;
        let mapped = MappedInput::map(ops, handle)?;
        p.input = mapped.handle()?.as_ptr();
        p.output = self.output.handle.as_ptr();
        p.format = BGRA;
        let pts = p.pts;
        ops.encode(p)?;
        let mut data = Lock::new();
        let locked = mapped.lock(self.output.handle, &mut data)?;
        let packet = locked.copy(pts)?;
        locked.unlock()?;
        mapped.unmap()?;
        Ok(packet)
    }
}

struct Stream {
    spec: EncoderConfig,
    codec: VideoCodec,
    pts: u64,
}

struct BgraInput<'a> {
    format: PixelFormat,
    width: u32,
    height: u32,
    stride: u32,
    seq: u64,
    capture_us: u64,
    data: &'a [u8],
    #[cfg(target_os = "linux")]
    owner: Option<&'a Arc<dyn localdesk_core::GpuCaptureSurface>>,
}

pub(super) struct Native {
    ready: std::mem::ManuallyDrop<Resources>,
    stream: Stream,
    config: Box<Config>,
    init: Init,
    // A weak identity cannot hold a pool slot or alias a recycled allocation.
    // The CUDA input is private to this synchronous, single-picture session.
    #[cfg(target_os = "linux")]
    resident: Option<std::sync::Weak<dyn localdesk_core::GpuCaptureSurface>>,
}
// SAFETY: the full Rc graph moves together. No reference escapes Native.
// CUDA bindings are scoped per operation. DXGI devices are multithread protected.
unsafe impl Send for Native {}

impl Drop for Native {
    fn drop(&mut self) {
        // Keep the context current for the entire ordered teardown, including cuMemFree.
        let cu = self.ready.cuda().cloned();
        let _bound = cu.as_ref().and_then(|c| c.enter().ok());
        // SAFETY: ready is always initialized, never moved out, and only dropped here.
        unsafe { std::mem::ManuallyDrop::drop(&mut self.ready) };
    }
}

impl Native {
    pub fn name(&self) -> &'static str {
        if self.stream.codec == VideoCodec::Hevc {
            "native_hevc_nvenc"
        } else {
            "native_h264_nvenc"
        }
    }
    pub fn codec(&self) -> VideoCodec {
        self.stream.codec
    }
    pub fn create(cfg: EncoderConfig, previous: Option<&Self>) -> Result<Self> {
        #[cfg(windows)]
        if let Some(old) = previous {
            if let Resources::Direct(session) = &*old.ready {
                return Self::direct(cfg, &session.backing);
            }
        }
        Self::cuda(cfg, previous)
    }
    #[cfg(windows)]
    fn direct(cfg: EncoderConfig, lease: &localdesk_core::D3d11Input) -> Result<Self> {
        Self::open(cfg, Device::Direct(lease))
    }
    fn cuda(cfg: EncoderConfig, previous: Option<&Self>) -> Result<Self> {
        let cu = match previous.and_then(|n| n.ready.cuda()) {
            Some(c) => Arc::clone(c),
            None => Cuda::new()?,
        };
        let _bound = cu.enter()?;
        Self::open(cfg, Device::Cuda(&cu))
    }
    fn open(cfg: EncoderConfig, device: Device<'_>) -> Result<Self> {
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
                && cfg.width.is_multiple_of(2)
                && cfg.height.is_multiple_of(2)
                && cfg.fps > 0,
            "invalid NVENC dimensions or fps"
        );
        let mut retry = false;
        let first = Self::attempt(cfg, codec, device, cfg.allow_intra_refresh, &mut retry);
        match first {
            Err(err) if retry && cfg.allow_intra_refresh => {
                warn!(%err,"NVENC intra-refresh rejected, retrying VBR on a fresh session");
                Self::attempt(cfg, codec, device, false, &mut retry)
            }
            r => r,
        }
    }
    fn attempt(
        spec: EncoderConfig,
        codec: VideoCodec,
        device: Device<'_>,
        try_ir: bool,
        retry: &mut bool,
    ) -> Result<Self> {
        let driver = Driver::load()?;
        let t = driver.table;
        let mut o = OpenParams::new();
        o.device = match device {
            Device::Cuda(cu) => cu.ctx,
            #[cfg(windows)]
            Device::Direct(lease) => lease.device(),
        };
        o.kind = u32::from(matches!(device, Device::Cuda(_)));
        o.api = API;
        let open = t.open.context("missing openSessionEx")?;
        let mut raw = null_mut();
        check(unsafe { open(&mut o, &mut raw) }, "openSessionEx")?;
        let opened = OpenedSession(Nvenc {
            driver,
            handle: Handle::new(raw).context("empty NVENC session")?,
        });
        let hevc = codec == VideoCodec::Hevc;
        let guid = if hevc { HEVC } else { AVC };
        let cap = |n: EncodeCap| -> Result<bool> {
            let mut c = Caps::new();
            c.query = n as u32;
            let mut v = 0;
            let f = t.caps.context("missing getEncodeCaps")?;
            check(unsafe { f(raw, guid, &mut c, &mut v) }, "getEncodeCaps")?;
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
            unsafe { query(raw, guid, P1, TUNING_ULTRA_LOW_LATENCY, &mut preset) },
            "getPresetConfigEx",
        )?;
        let mut config = Box::new(preset.cfg);
        configure(&mut config, spec, hevc, ir);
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
        init.cfg = from_mut(&mut *config);
        *retry = ir;
        let encoder = opened.initialize(&mut init)?;
        *retry = false;
        let ready = match device {
            Device::Cuda(cu) => Resources::Cuda(encoder.cuda(spec, Arc::clone(cu))?),
            #[cfg(windows)]
            Device::Direct(lease) => {
                Resources::Direct(encoder.prepare(|| Ok(lease.clone()), |_, _| Ok(Vec::new()))?)
            }
        };
        let s = Self {
            ready: std::mem::ManuallyDrop::new(ready),
            stream: Stream {
                spec,
                codec,
                pts: 0,
            },
            config,
            init,
            #[cfg(target_os = "linux")]
            resident: None,
        };
        info!(
            encoder = s.name(),
            abi = API,
            ir,
            cq = s.config.rc.cq,
            width = spec.width,
            height = spec.height,
            input = if matches!(device, Device::Cuda(_)) {
                "cuda"
            } else {
                "d3d11"
            },
            "initialized native NVENC"
        );
        Ok(s)
    }
    pub fn reconfigure(&mut self, k: u32) -> Result<()> {
        let _bound = self.ready.cuda().map(|cu| cu.enter()).transpose()?;
        let mut next = self.config.clone();
        let mut r = reconfigure_params(self.init, &mut next, k, self.stream.spec.bitrate_kbps);
        let ops = self.ready.ops();
        ops.call(
            ops.driver.table.reconfigure,
            from_mut(&mut r).cast(),
            "reconfigureEncoder",
        )?;
        self.config = next;
        self.init.cfg = from_mut(&mut *self.config);
        Ok(())
    }
    // Retain only device ownership. The old session must die before reopen.
    pub fn reopener(&self) -> impl Fn(EncoderConfig) -> Result<Self> + 'static {
        let cu = self.ready.cuda().cloned();
        #[cfg(windows)]
        let lease = match &*self.ready {
            Resources::Direct(session) => Some(session.backing.clone()),
            Resources::Cuda(_) => None,
        };
        move |cfg| {
            #[cfg(windows)]
            if let Some(lease) = &lease {
                return Self::direct(cfg, lease);
            }
            let cu = cu.as_ref().context("missing CUDA device")?;
            let _bound = cu.enter()?;
            Self::open(cfg, Device::Cuda(cu))
        }
    }

    #[cfg(target_os = "linux")]
    pub fn pinned_frame_pool(&self) -> Option<Arc<dyn localdesk_core::PinnedFramePool>> {
        self.ready.cuda()?.pinned_pool()
    }

    #[cfg(target_os = "linux")]
    pub fn surface(
        &mut self,
        x: &localdesk_core::GpuRawFrame,
        key: bool,
        k: u32,
    ) -> Result<EncodedPacket> {
        let data = x.surface.pinned_bgra().context("missing pinned input")?;
        self.upload(BgraInput {
            format: x.format, width: x.width, height: x.height, stride: x.stride,
            seq: x.seq, capture_us: x.capture_us, data,
            owner: Some(&x.surface),
        }, key, k)
    }

    pub fn cpu(&mut self, x: &RawFrame, key: bool, k: u32) -> Result<EncodedPacket> {
        self.upload(BgraInput {
            format: x.format, width: x.width, height: x.height, stride: x.stride,
            seq: x.seq, capture_us: x.capture_us, data: &x.data,
            #[cfg(target_os = "linux")]
            owner: None,
        }, key, k)
    }

    fn upload(&mut self, x: BgraInput<'_>, key: bool, k: u32) -> Result<EncodedPacket> {
        let (stride, bytes) = bgra_layout(x.width, x.height)?;
        ensure!(
            x.format == PixelFormat::Bgra
                && x.width == self.stream.spec.width
                && x.height == self.stream.spec.height
                && x.stride >= stride,
            "native input requires matching BGRA"
        );
        let need = super::csc::plane_len(stride as usize, x.height as usize, x.stride as usize)?;
        ensure!(x.data.len() >= need, "short BGRA input");
        #[cfg(windows)]
        if matches!(&*self.ready, Resources::Direct(_)) {
            let mut cpu = Self::cuda(self.stream.spec, None)?;
            if k != self.stream.spec.bitrate_kbps {
                cpu.reconfigure(k)?
            }
            *self = cpu;
        }
        #[cfg(not(windows))]
        let _ = k;
        #[cfg(not(windows))]
        let Resources::Cuda(session) = &mut *self.ready;
        #[cfg(windows)]
        let Resources::Cuda(session) = &mut *self.ready
        else {
            bail!("no registered CUDA input");
        };
        let buffer = &session.backing;
        let cu = Arc::clone(&buffer.cu);
        let _bound = cu.enter()?;
        // Never reuse by capture sequence, time or data pointer. A different
        // surface can reuse all three. Only tightly packed pinned input qualifies.
        #[cfg(target_os = "linux")]
        let reuse = x.stride == stride && self.resident.as_ref().zip(x.owner)
            .is_some_and(|(prev, owner)| std::ptr::addr_eq(prev.as_ptr(), Arc::as_ptr(owner)));
        #[cfg(windows)]
        let reuse = false;
        #[cfg(target_os = "linux")]
        if !reuse {
            self.resident = None;
        }
        if x.stride == stride && !reuse {
            cu.copy(buffer.address.get(), &x.data[..need])?
        } else if x.stride != stride {
            let mut packed = Vec::with_capacity(bytes);
            for row in x.data[..need].chunks(x.stride as usize) {
                packed.extend_from_slice(&row[..stride as usize]);
            }
            cu.copy(buffer.address.get(), &packed)?
        }
        let packet = self.stream.submit(
            session,
            session.inputs.handle,
            stride,
            x.seq,
            x.capture_us,
            key,
        )?;
        #[cfg(target_os = "linux")]
        if !reuse && x.stride == stride {
            self.resident = x.owner.map(Arc::downgrade);
        }
        Ok(packet)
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
                && (x.width, x.height) == (self.stream.spec.width, self.stream.spec.height),
            "incompatible D3D11 surface"
        );
        let lease = x
            .surface
            .d3d11_input()
            .context("D3D11 handles unavailable")?;
        if !matches!(&*self.ready, Resources::Direct(current)
            if current.backing.device_generation() == lease.device_generation()
                && current.backing.device() == lease.device())
        {
            let mut next = Self::direct(self.stream.spec, &lease)?;
            if k != self.stream.spec.bitrate_kbps {
                next.reconfigure(k)?
            }
            *self = next;
        }
        let texture = lease.texture();
        let Resources::Direct(ready) = &mut *self.ready else {
            bail!("missing D3D11 registration cache");
        };
        let resources = &mut ready.inputs;
        let handle = if let Some((r, _)) = resources.iter().find(|(_, l)| l.texture() == texture) {
            r.handle
        } else {
            // Keep each texture lease live through unregistration, including eviction.
            if resources.len() >= 8 {
                resources[0].0.unregister()?;
                resources.remove(0);
            }
            let registration = ready
                .encoder
                .register(self.stream.spec, InputResource::Direct(texture))?;
            let handle = registration.handle;
            resources.push((registration, lease));
            handle
        };
        self.stream
            .submit(ready, handle, 0, x.seq, x.capture_us, key)
    }
}

impl Stream {
    fn submit<I, B>(
        &mut self,
        ready: &mut Ready<Nvenc, I, B>,
        handle: Handle,
        pitch: u32,
        seq: u64,
        capture_us: u64,
        key: bool,
    ) -> Result<EncodedPacket> {
        let mut p = Picture::new();
        p.width = self.spec.width;
        p.height = self.spec.height;
        p.pitch = pitch;
        p.index = self.pts as u32;
        p.pts = self.pts;
        p.duration = 1;
        p.structure = PICTURE_STRUCT_FRAME;
        if key || self.pts == 0 {
            p.flags = FORCE_IDR | OUTPUT_HEADERS
        }
        let (payload, is_keyframe) = ready.submit(handle, &mut p)?;
        self.pts += 1;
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
                payload_len: payload.len() as u32,
            },
            payload,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BackendChoice, DesktopEncoder, VideoEncoder};
    pub(super) fn config() -> EncoderConfig {
        EncoderConfig {
            allow_intra_refresh: true,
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
            ActiveEncoder::Native(n) => Arc::downgrade(n.ready.cuda().unwrap()),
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
            for ir in [true, false] {
                let mut spec = config();
                if !hevc {
                    spec.chroma = ChromaFormat::Yuv420;
                }
                let mut live = Config::new();
                configure(&mut live, spec, hevc, ir);
                let mut init = Init::new();
                init.cfg = from_mut(&mut live);
                init.width = spec.width;
                init.fps = spec.fps;
                let mut candidate = live;
                for rate in (250..=12_000).rev().chain([12_000, 12_000]) {
                    let r = reconfigure_params(init, &mut candidate, rate, spec.bitrate_kbps);
                    assert_eq!(r.params.fps, init.fps);
                    assert_eq!(init.fps, spec.fps);
                    assert_eq!(r.version, 0xf001000c);
                    assert_eq!(r.params.version, 0xf005000c);
                    assert_eq!(r.flags, 0);
                    assert_eq!(r.params.width, spec.width);
                    assert_ne!(r.params.cfg, init.cfg);
                    assert!(std::ptr::eq(r.params.cfg, &candidate));
                    let rc = &candidate.rc;
                    assert!(
                        rc.vbv > 0 && rc.vbv <= rate * 300,
                        "ir={ir} rate={rate} vbv={}",
                        rc.vbv
                    );
                    assert_eq!(rc.average, rate * 1000);
                    assert_eq!(rc.initial, 0);
                    let (peak, ms) = match (ir, rate) {
                        (true, _) => (1000, 150),
                        (false, 12000) => (1350, 200),
                        _ => (1050, 125),
                    };
                    assert_eq!(rc.peak, rate * peak);
                    let expected = (rate * ms).max(100_000).min(rate * 300);
                    assert_eq!(rc.vbv, expected);
                    assert_eq!(rc.cq, if ir { 18 } else { 0 });
                    assert_eq!(live.rc.peak, if ir { 12_000_000 } else { 16_200_000 });
                }
            }
        }
    }

    #[test]
    fn cq_rates_are_monotonic_across_the_full_ladder() {
        let spec = config();
        let mut c = Config::new();
        configure(&mut c, spec, true, true);
        let mut previous = (0, 0, 0);
        for k in 250..=12_000 {
            rates(&mut c.rc, k, spec.bitrate_kbps);
            let current = (c.rc.vbv, c.rc.peak, c.rc.average);
            assert!(
                previous.0 <= current.0
                    && previous.1 <= current.1
                    && previous.2 <= current.2,
                "k={k}: previous={previous:?}, current={current:?}"
            );
            previous = current;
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
            (2_000_000, 2_000_000, 300_000)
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
            allow_intra_refresh: true,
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
        let top = (12_000_000, 12_000_000, 1_800_000, 0, [51, 51, 32]);
        assert_eq!(snapshot(&c.rc), top);
        for k in [10200, 8400] {
            rates(&mut c.rc, k, spec.bitrate_kbps);
            assert_eq!(snapshot(&c.rc), (k * 1000, k * 1000, k * 150, 0, [51; 3]));
        }
        for k in [8399, 5880, 4116, 2000, 1500, 250] {
            rates(&mut c.rc, k, spec.bitrate_kbps);
            assert_eq!(
                snapshot(&c.rc),
                (k * 1000, k * 1000, if k == 250 { 75_000 } else { k * 150 }, 0, [51; 3])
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

#[cfg(all(test, target_os = "linux"))]
mod pinned_hardware;

#[cfg(test)]
#[test]
fn ce_nvenc_geometry() {
    for (w,h) in [(0,1),(1,0),(65536,16385),(1 << 30,1)] {
        assert!(bgra_layout(w,h).is_err());
    }
}

#[cfg(test)]
#[test]
fn pbt_vbv_layout() {
    crate::pbt::check(|c| {
        let w = c.at(0) as u32;
        let h = c.at(1) as u32;
        assert_eq!(
            bgra_layout(w, h).is_ok(),
            w > 0 && h > 0 && u128::from(w) * u128::from(h) * 4 <= u128::from(u32::MAX)
        );
        let mut config = Config::new();
        let low = 250 + (c.at(2) % 11000) as u32;
        rates(&mut config.rc, low, 12000);
        let (vbv, peak, avg) = (config.rc.vbv, config.rc.peak, config.rc.average);
        rates(&mut config.rc, low + (c.at(3) % 750) as u32, 12000);
        assert!(config.rc.vbv >= vbv && config.rc.peak >= peak && config.rc.average >= avg);
    });
}
