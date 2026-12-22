//! PipeWire frame state, validation, pacing and latest-frame publication.

use super::dmabuf_pod::DmaBufMapCache;
use super::runtime::{StreamReadyReply, WaylandCursorState};
use localdesk_core::{push_recycled_frame_buffer, CapturedFrame, PinnedFramePool};
use pipewire as pw;
use pw::spa;
use spa::param::video::VideoInfoRaw;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub(super) type Latest = Arc<(Mutex<Option<CapturedFrame>>, Condvar)>;
pub(super) type SharedPool = Arc<Mutex<Option<Arc<dyn PinnedFramePool>>>>;

pub(super) struct StreamState {
    pub(super) format: VideoInfoRaw,
    pub(super) negotiated: bool,
    pub(super) was_active: bool,
    pub(super) cursor_metadata: bool,
    pub(super) enable_dmabuf: bool,
    pub(super) enable_pacer: bool,
    pub(super) warned_dmabuf: bool,
    pub(super) skipped_invalid_frames: u64,
    pub(super) stream_frames: u64,
    pub(super) frame_seq: Arc<AtomicU64>,
    pub(super) pacer: PipeWireFramePacer,
    pub(super) dmabuf_maps: DmaBufMapCache,
    pub(super) ready_tx: Option<StreamReadyReply>,
    pub(super) switched_out: Rc<Cell<bool>>,
    pub(super) latest: Latest,
    pub(super) pinned_pool: SharedPool,
    pub(super) recycled_bufs: Arc<Mutex<Vec<Vec<u8>>>>,
    pub(super) cursor_pending: Arc<AtomicBool>,
    pub(super) cursor_state: Arc<Mutex<WaylandCursorState>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PipeWireVideoSkipReason {
    MissingData,
    HeaderCorrupted,
    ChunkCorrupted,
    ChunkEmpty,
    ZeroChunkSize,
    ZeroDamage,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PipeWireSkipInfo {
    pub(super) reason: PipeWireVideoSkipReason,
    pub(super) data_type: Option<spa::buffer::DataType>,
    pub(super) chunk_size: usize,
    pub(super) chunk_flags: i32,
    pub(super) header_flags: Option<u32>,
}

pub(super) fn classify_pipewire_video_buffer(
    header_flags: Option<u32>,
    chunk_flags: i32,
    chunk_size: usize,
    has_zero_damage: bool,
) -> std::result::Result<(), PipeWireVideoSkipReason> {
    if header_flags.is_some_and(|f| (f & spa::sys::SPA_META_HEADER_FLAG_CORRUPTED) != 0) {
        return Err(PipeWireVideoSkipReason::HeaderCorrupted);
    }
    let cflags = chunk_flags as u32;
    if (cflags & spa::sys::SPA_CHUNK_FLAG_CORRUPTED) != 0 {
        return Err(PipeWireVideoSkipReason::ChunkCorrupted);
    }
    if (cflags & spa::sys::SPA_CHUNK_FLAG_EMPTY) != 0 {
        return Err(PipeWireVideoSkipReason::ChunkEmpty);
    }
    if chunk_size == 0 {
        return Err(PipeWireVideoSkipReason::ZeroChunkSize);
    }
    if has_zero_damage {
        return Err(PipeWireVideoSkipReason::ZeroDamage);
    }
    Ok(())
}

pub(super) fn select_latest_valid_video_buffer<T, E>(
    slot: &mut Option<T>,
    candidate: T,
    validity: std::result::Result<(), E>,
) -> Option<E> {
    match validity {
        Ok(()) => {
            *slot = Some(candidate);
            None
        }
        Err(err) => {
            drop(candidate);
            Some(err)
        }
    }
}

pub(super) fn inspect_pipewire_video_buffer(
    buf: &mut pw::buffer::Buffer<'_>,
    stream_frames: u64,
    cursor_metadata: bool,
    cursor_updated: bool,
) -> std::result::Result<(), PipeWireSkipInfo> {
    let header_flags = buf
        .find_meta::<spa::buffer::meta::MetaHeader>()
        .map(|h| h.flags().bits());
    let has_zero_damage = stream_frames > 0
        && cursor_metadata
        && cursor_updated
        && buf
            .find_meta::<spa::buffer::meta::MetaVideoDamage>()
            .is_some_and(|damage| damage.iter().next().is_none());
    let Some(data) = buf.datas_mut().first() else {
        return Err(PipeWireSkipInfo {
            reason: PipeWireVideoSkipReason::MissingData,
            data_type: None,
            chunk_size: 0,
            chunk_flags: 0,
            header_flags,
        });
    };
    let data_type = data.type_();
    let chunk = data.chunk();
    let chunk_flags = chunk.as_raw().flags;
    let chunk_size = chunk.size() as usize;
    classify_pipewire_video_buffer(header_flags, chunk_flags, chunk_size, has_zero_damage).map_err(
        |reason| PipeWireSkipInfo {
            reason,
            data_type: Some(data_type),
            chunk_size,
            chunk_flags,
            header_flags,
        },
    )
}

pub(super) fn validate_pipewire_chunk(
    width: u32,
    height: u32,
    chunk_offset: usize,
    chunk_size: usize,
    chunk_stride: i32,
    slice_len: usize,
) -> Option<(u32, usize)> {
    if width == 0 || height == 0 || chunk_size == 0 || chunk_stride < 0 {
        return None;
    }
    let chunk_end = chunk_offset.checked_add(chunk_size)?;
    if chunk_end > slice_len {
        return None;
    }
    let min_stride = (width as usize).checked_mul(4)?;
    let stride = if chunk_stride > 0 {
        let s = chunk_stride as usize;
        if s < min_stride {
            return None;
        }
        s
    } else {
        min_stride
    };
    let expected_bytes = stride.checked_mul(height as usize)?;
    if chunk_size < expected_bytes {
        return None;
    }
    Some((u32::try_from(stride).ok()?, expected_bytes))
}

pub(super) fn wake_for_cursor_update(latest: &(Mutex<Option<CapturedFrame>>, Condvar)) {
    let _guard = latest.0.lock();
    latest.1.notify_one();
}

pub(super) fn push_latest_frame<T: Into<CapturedFrame>>(
    latest: &(Mutex<Option<T>>, Condvar),
    recycled_bufs: &Mutex<Vec<Vec<u8>>>,
    frame: T,
) {
    let (lock, cvar) = latest;
    let displaced = if let Ok(mut guard) = lock.lock() {
        // Latest-frame drop policy: replace any unconsumed frame so
        // capture queue latency stays near zero.
        let prev = guard.replace(frame);
        cvar.notify_one();
        prev
    } else {
        None
    };
    if let Some(CapturedFrame::Cpu(old_frame)) = displaced.map(Into::into) {
        if let Ok(mut pool) = recycled_bufs.lock() {
            push_recycled_frame_buffer(&mut pool, old_frame.data, 2);
        }
    }
}

/// Uses `target_fps` as the PipeWire `maxFramerate` ceiling by default so compositors
/// on high-refresh displays (e.g. `144.003 Hz`) lock onto an exact integer divisor
/// (`48.0 Hz` with zero cadence beat) instead of quantizing to `72 Hz` and introducing
/// deterministic `13.89 ms` frame-skip jitter (`18-22 ms` P95). Set
/// `LOCALDESK_PW_MAX_FPS=<n>` to override the PipeWire ceiling explicitly.
pub(super) fn pipewire_max_fps_for_target(target_fps: u32) -> u32 {
    let exact = std::env::var("LOCALDESK_PW_EXACT_FPS").ok().as_deref() == Some("1");
    let override_max = std::env::var("LOCALDESK_PW_MAX_FPS")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok());
    pipewire_max_fps_for_target_with(target_fps, exact, override_max)
}

pub(super) fn pipewire_max_fps_for_target_with(
    target_fps: u32,
    exact: bool,
    override_max: Option<u32>,
) -> u32 {
    let target = target_fps.max(1);
    if exact {
        return target;
    }
    if let Some(custom) = override_max.filter(|&v| v > 0) {
        return custom.max(target);
    }
    target
}

/// Phase-accumulating pacer run inside PipeWire `process()` BEFORE DMA-BUF copy so
/// fractional high-refresh streams (e.g. `72.0 Hz` on `144.003 Hz` output) align cleanly
/// to `target_fps` without sitting stale in `latest`.
pub(super) struct PipeWireFramePacer {
    interval: Duration,
    early_tolerance: Duration,
    next_due: Option<Instant>,
}

impl PipeWireFramePacer {
    pub(super) fn new(target_fps: u32) -> Self {
        let interval = Duration::from_micros(1_000_000 / u64::from(target_fps.max(1)));
        let early_tolerance = (interval / 10).min(Duration::from_micros(1_500));
        Self {
            interval,
            early_tolerance,
            next_due: None,
        }
    }

    pub(super) fn should_emit(&mut self, now: Instant) -> bool {
        let Some(due) = self.next_due else {
            self.next_due = Some(now + self.interval);
            return true;
        };
        if now + self.early_tolerance < due {
            return false;
        }
        let advanced = due + self.interval;
        if advanced <= now {
            // Reset anchor after idle periods or slower sources to avoid burst catch-up.
            self.next_due = Some(now + self.interval);
        } else {
            self.next_due = Some(advanced);
        }
        true
    }

    pub(super) fn reset(&mut self) {
        self.next_due = None;
    }
}
