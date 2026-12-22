//! SPA parameters, linear DMA-BUF access and cursor bitmap conversion.

use super::runtime::WaylandCursorState;
use anyhow::{anyhow, bail, Result};
use localdesk_core::{CursorBitmap, CursorUpdate};
use localdesk_proto::{cursor_shape_hash, MAX_CURSOR_DIM, MAX_CURSOR_IMAGE_BYTES};
use pipewire as pw;
use pw::spa;
use spa::param::video::VideoFormat;
use std::collections::HashMap;
use std::os::fd::RawFd;
use tracing::debug;

pub(super) fn build_enum_format_pod(max_fps: u32) -> Result<Vec<u8>> {
    build_enum_format_pod_inner(max_fps, false)
}

pub(super) fn build_enum_format_dmabuf_linear_pod(max_fps: u32) -> Result<Vec<u8>> {
    build_enum_format_pod_inner(max_fps, true)
}

fn build_enum_format_pod_inner(max_fps: u32, with_linear_modifier: bool) -> Result<Vec<u8>> {
    let max_fps = max_fps.max(1);
    let mut properties = vec![
        spa::pod::Property::new(
            spa::param::format::FormatProperties::MediaType.as_raw(),
            spa::pod::Value::Id(spa::utils::Id(spa::param::format::MediaType::Video.as_raw())),
        ),
        spa::pod::Property::new(
            spa::param::format::FormatProperties::MediaSubtype.as_raw(),
            spa::pod::Value::Id(spa::utils::Id(
                spa::param::format::MediaSubtype::Raw.as_raw(),
            )),
        ),
        spa::pod::Property::new(
            spa::param::format::FormatProperties::VideoFormat.as_raw(),
            spa::pod::Value::Choice(spa::pod::ChoiceValue::Id(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Enum {
                    default: spa::utils::Id(VideoFormat::BGRx.as_raw()),
                    alternatives: vec![
                        spa::utils::Id(VideoFormat::BGRx.as_raw()),
                        spa::utils::Id(VideoFormat::BGRA.as_raw()),
                        spa::utils::Id(VideoFormat::RGBx.as_raw()),
                        spa::utils::Id(VideoFormat::RGBA.as_raw()),
                    ],
                },
            ))),
        ),
        spa::pod::Property::new(
            spa::param::format::FormatProperties::VideoSize.as_raw(),
            spa::pod::Value::Choice(spa::pod::ChoiceValue::Rectangle(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Range {
                    default: spa::utils::Rectangle {
                        width: 1920,
                        height: 1080,
                    },
                    min: spa::utils::Rectangle {
                        width: 1,
                        height: 1,
                    },
                    max: spa::utils::Rectangle {
                        width: 8192,
                        height: 8192,
                    },
                },
            ))),
        ),
        spa::pod::Property::new(
            spa::param::format::FormatProperties::VideoFramerate.as_raw(),
            spa::pod::Value::Choice(spa::pod::ChoiceValue::Fraction(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Range {
                    default: spa::utils::Fraction { num: 0, denom: 1 },
                    min: spa::utils::Fraction { num: 0, denom: 1 },
                    max: spa::utils::Fraction {
                        num: max_fps,
                        denom: 1,
                    },
                },
            ))),
        ),
        spa::pod::Property::new(
            spa::param::format::FormatProperties::VideoMaxFramerate.as_raw(),
            spa::pod::Value::Choice(spa::pod::ChoiceValue::Fraction(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Range {
                    default: spa::utils::Fraction {
                        num: max_fps,
                        denom: 1,
                    },
                    min: spa::utils::Fraction { num: 1, denom: 1 },
                    max: spa::utils::Fraction {
                        num: max_fps,
                        denom: 1,
                    },
                },
            ))),
        ),
    ];
    if with_linear_modifier {
        properties.push(spa::pod::Property::new(
            spa::param::format::FormatProperties::VideoModifier.as_raw(),
            spa::pod::Value::Choice(spa::pod::ChoiceValue::Long(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Enum {
                    default: 0,
                    alternatives: vec![0],
                },
            ))),
        ));
    }
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties,
    };

    let serialized = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|err| anyhow!("serialize SPA EnumFormat Pod: {err:?}"))?
    .0
    .into_inner();
    Ok(serialized)
}

pub(super) fn build_buffers_param_pod(allow_dmabuf: bool) -> Result<Vec<u8>> {
    let data_types = if allow_dmabuf {
        (1i32 << spa::sys::SPA_DATA_DmaBuf)
            | (1i32 << spa::sys::SPA_DATA_MemFd)
            | (1i32 << spa::sys::SPA_DATA_MemPtr)
    } else {
        (1i32 << spa::sys::SPA_DATA_MemFd) | (1i32 << spa::sys::SPA_DATA_MemPtr)
    };
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties: vec![
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_BUFFERS_buffers,
                spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Range {
                        default: 4,
                        min: 2,
                        max: 8,
                    },
                ))),
            ),
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_BUFFERS_dataType,
                spa::pod::Value::Int(data_types),
            ),
        ],
    };
    let serialized = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|err| anyhow!("serialize SPA Buffers Pod: {err:?}"))?
    .0
    .into_inner();
    Ok(serialized)
}

/// Copies potentially write-combining (WC) memory into cached RAM, using AVX2 non-temporal
/// streaming loads (`vmovntdqa`) over 32-byte-aligned blocks so i915 linear DMA-BUF reads
/// run at DRAM bandwidth rather than uncached scalar speeds.
pub(super) fn copy_from_wc_memory(src: &[u8], dst: &mut Vec<u8>) {
    dst.clear();
    dst.reserve(src.len());
    let spare = &mut dst.spare_capacity_mut()[..src.len()];
    copy_wc_into(src, spare);
    // SAFETY: copy_wc_into initialized all src.len() bytes in the reserved capacity.
    unsafe { dst.set_len(src.len()) };
}

fn copy_wc_into(src: &[u8], dst: &mut [std::mem::MaybeUninit<u8>]) {
    assert_eq!(src.len(), dst.len());
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 is available and the two slices have identical lengths.
        unsafe { copy_from_wc_memory_avx2(src, dst) };
        return;
    }
    dst.write_copy_of_slice(src);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
// SAFETY: the caller checks AVX2 support and equal slice lengths.
unsafe fn copy_from_wc_memory_avx2(src: &[u8], dst: &mut [std::mem::MaybeUninit<u8>]) {
    use std::arch::x86_64::{_mm256_storeu_si256, _mm256_stream_load_si256};

    let prefix = ((src.as_ptr() as usize).wrapping_neg() & 31).min(src.len());
    dst[..prefix].write_copy_of_slice(&src[..prefix]);
    let (input, tail) = src[prefix..].as_chunks::<32>();
    let (output, rest) = dst[prefix..].as_chunks_mut::<32>();
    for (from, to) in input.iter().zip(output) {
        // SAFETY: prefix aligns each source block to 32 bytes. Each destination is a
        // disjoint full block, and the unaligned store initializes all 32 bytes.
        unsafe {
            let value = _mm256_stream_load_si256(from.as_ptr().cast());
            _mm256_storeu_si256(to.as_mut_ptr().cast(), value);
        }
    }
    rest.write_copy_of_slice(tail);
}

struct CachedDmaBufMap {
    ptr: *mut std::ffi::c_void,
    len: usize,
}

#[derive(Default)]
pub(super) struct DmaBufMapCache {
    maps: HashMap<RawFd, CachedDmaBufMap>,
}

impl DmaBufMapCache {
    pub(super) fn len(&self) -> usize {
        self.maps.len()
    }

    fn get_or_map(&mut self, fd: RawFd, map_len: usize) -> Result<(*const u8, usize)> {
        const PROT_READ: i32 = 1;
        const MAP_SHARED: i32 = 1;
        extern "C" {
            fn mmap(
                addr: *mut std::ffi::c_void,
                len: usize,
                prot: i32,
                flags: i32,
                fd: RawFd,
                offset: i64,
            ) -> *mut std::ffi::c_void;
        }

        if let Some(entry) = self.maps.get(&fd) {
            if entry.len >= map_len {
                return Ok((entry.ptr as *const u8, entry.len));
            }
        }
        self.remove(fd);
        if self.maps.len() >= 32 {
            self.clear();
        }
        let ptr = unsafe { mmap(std::ptr::null_mut(), map_len, PROT_READ, MAP_SHARED, fd, 0) };
        if ptr.is_null() || ptr == usize::MAX as *mut std::ffi::c_void {
            bail!(
                "mmap(DMA-BUF fd={fd}, len={map_len}) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        self.maps.insert(fd, CachedDmaBufMap { ptr, len: map_len });
        Ok((ptr as *const u8, map_len))
    }

    pub(super) fn remove(&mut self, fd: RawFd) {
        extern "C" {
            fn munmap(addr: *mut std::ffi::c_void, len: usize) -> i32;
        }
        if let Some(entry) = self.maps.remove(&fd) {
            if !entry.ptr.is_null() && entry.ptr != usize::MAX as *mut std::ffi::c_void {
                unsafe {
                    let _ = munmap(entry.ptr, entry.len);
                }
            }
        }
    }

    pub(super) fn clear(&mut self) {
        extern "C" {
            fn munmap(addr: *mut std::ffi::c_void, len: usize) -> i32;
        }
        for (_, entry) in self.maps.drain() {
            if !entry.ptr.is_null() && entry.ptr != usize::MAX as *mut std::ffi::c_void {
                unsafe {
                    let _ = munmap(entry.ptr, entry.len);
                }
            }
        }
    }
}

impl Drop for DmaBufMapCache {
    fn drop(&mut self) {
        self.clear();
    }
}

pub(super) fn read_dmabuf_linear_cached(
    cache: &mut DmaBufMapCache,
    fd: RawFd,
    map_offset: usize,
    chunk_offset: usize,
    expected_bytes: usize,
    maxsize: usize,
    dst: &mut Vec<u8>,
) -> Result<()> {
    with_dmabuf_linear(cache, fd, map_offset, chunk_offset, expected_bytes, maxsize,
        |src| copy_from_wc_memory(src, dst))
}

pub(super) fn read_dmabuf_linear_into_slice(
    cache: &mut DmaBufMapCache,
    fd: RawFd,
    map_offset: usize,
    chunk_offset: usize,
    maxsize: usize,
    dst: &mut [u8],
) -> Result<()> {
    with_dmabuf_linear(cache, fd, map_offset, chunk_offset, dst.len(), maxsize, |src| {
        // SAFETY: MaybeUninit<u8> has the same layout. copy_wc_into writes only
        // initialized bytes and never invalidates any previously initialized byte.
        let out = unsafe { std::slice::from_raw_parts_mut(dst.as_mut_ptr().cast(), dst.len()) };
        copy_wc_into(src, out);
    })
}

fn with_dmabuf_linear(
    cache: &mut DmaBufMapCache,
    fd: RawFd,
    map_offset: usize,
    chunk_offset: usize,
    expected_bytes: usize,
    maxsize: usize,
    copy: impl FnOnce(&[u8]),
) -> Result<()> {
    #[repr(C)]
    struct DmaBufSync {
        flags: u64,
    }
    const DMA_BUF_IOCTL_SYNC: usize = 0x4008_6200;
    const DMA_BUF_SYNC_START_READ: u64 = 1;
    const DMA_BUF_SYNC_END_READ: u64 = 5;

    extern "C" {
        fn ioctl(fd: RawFd, request: usize, ...) -> i32;
    }

    struct SyncGuard {
        fd: RawFd,
    }
    impl Drop for SyncGuard {
        fn drop(&mut self) {
            let end = DmaBufSync {
                flags: DMA_BUF_SYNC_END_READ,
            };
            unsafe {
                let _ = ioctl(self.fd, DMA_BUF_IOCTL_SYNC, &end);
            }
        }
    }

    if fd < 0 {
        bail!("invalid DMA-BUF fd {fd}");
    }
    let total_offset = map_offset
        .checked_add(chunk_offset)
        .ok_or_else(|| anyhow!("DMA-BUF offset overflow"))?;
    let need_len = total_offset
        .checked_add(expected_bytes)
        .ok_or_else(|| anyhow!("DMA-BUF byte length overflow"))?;
    let map_len = maxsize.max(need_len);
    if map_len == 0 || need_len > map_len {
        bail!("invalid DMA-BUF map bounds: need={need_len} map_len={map_len}");
    }

    let (ptr, mapped_len) = cache.get_or_map(fd, map_len)?;

    let start = DmaBufSync {
        flags: DMA_BUF_SYNC_START_READ,
    };
    let sync_rc = unsafe { ioctl(fd, DMA_BUF_IOCTL_SYNC, &start) };
    if sync_rc < 0 {
        bail!(
            "DMA_BUF_IOCTL_SYNC(START|READ) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let _sync_guard = SyncGuard { fd };

    // SAFETY: `ptr` is valid for `mapped_len >= map_len >= need_len` readable bytes while cached.
    let mapped = unsafe { std::slice::from_raw_parts(ptr, mapped_len) };
    copy(&mapped[total_offset..need_len]);
    Ok(())
}

pub(super) fn build_meta_cursor_param_pod() -> Result<Vec<u8>> {
    let hdr = (std::mem::size_of::<spa::sys::spa_meta_cursor>()
        + std::mem::size_of::<spa::sys::spa_meta_bitmap>()) as i32;
    // Allow up to 512x512 RGBA so Mutter's fixed 589,872-byte (384x384x4+48)
    // SPA_META_Cursor buffer intersects cleanly with our negotiated range.
    let max_bytes = hdr + 512 * 512 * 4;
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
        id: spa::param::ParamType::Meta.as_raw(),
        properties: vec![
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_META_type,
                spa::pod::Value::Id(spa::utils::Id(spa::sys::SPA_META_Cursor)),
            ),
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_META_size,
                spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Range {
                        default: hdr + 64 * 64 * 4,
                        min: hdr,
                        max: max_bytes,
                    },
                ))),
            ),
        ],
    };
    let serialized = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|err| anyhow!("serialize SPA MetaCursor Pod: {err:?}"))?
    .0
    .into_inner();
    Ok(serialized)
}

pub(super) fn build_meta_damage_param_pod() -> Result<Vec<u8>> {
    let region_sz = std::mem::size_of::<spa::sys::spa_meta_region>() as i32;
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
        id: spa::param::ParamType::Meta.as_raw(),
        properties: vec![
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_META_type,
                spa::pod::Value::Id(spa::utils::Id(spa::sys::SPA_META_VideoDamage)),
            ),
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_META_size,
                spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Range {
                        default: region_sz * 16,
                        min: region_sz,
                        max: region_sz * 32,
                    },
                ))),
            ),
        ],
    };
    let serialized = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|err| anyhow!("serialize SPA MetaVideoDamage Pod: {err:?}"))?
    .0
    .into_inner();
    Ok(serialized)
}

pub(super) fn build_meta_header_param_pod() -> Result<Vec<u8>> {
    let header_sz = std::mem::size_of::<spa::sys::spa_meta_header>() as i32;
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
        id: spa::param::ParamType::Meta.as_raw(),
        properties: vec![
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_META_type,
                spa::pod::Value::Id(spa::utils::Id(spa::sys::SPA_META_Header)),
            ),
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_META_size,
                spa::pod::Value::Int(header_sz),
            ),
        ],
    };
    let serialized = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|err| anyhow!("serialize SPA MetaHeader Pod: {err:?}"))?
    .0
    .into_inner();
    Ok(serialized)
}

pub(super) fn unpremultiply_rgba(rgba: &mut [u8]) {
    for px in rgba.as_chunks_mut::<4>().0 {
        let a = px[3];
        if a > 0 && a < 255 {
            let au = u16::from(a);
            for ch in &mut px[..3] {
                *ch = ((u16::from(*ch) * 255 + au / 2) / au).min(255) as u8;
            }
        }
    }
}

fn convert_meta_bitmap_to_rgba(bmp: &spa::buffer::meta::MetaBitmap, cursor: &spa::buffer::meta::MetaCursor) -> Option<CursorBitmap> {
    let w = bmp.size().width;
    let h = bmp.size().height;
    if w == 0 || h == 0 {
        return None;
    }
    if w > MAX_CURSOR_DIM || h > MAX_CURSOR_DIM {
        debug!(target: crate::LOG_TARGET, width = w, height = h, max = MAX_CURSOR_DIM, "skipping oversized PipeWire cursor bitmap");
        return None;
    }
    let raw = bmp.bitmap_data()?;
    let uw = w as usize;
    let uh = h as usize;
    let stride = bmp.stride().unsigned_abs() as usize;
    if stride < uw * 4 || raw.len() < stride.saturating_mul(uh) {
        return None;
    }
    let out_len = uw.checked_mul(uh)?.checked_mul(4)?;
    if out_len > MAX_CURSOR_IMAGE_BYTES {
        return None;
    }
    let mut rgba = vec![0u8; out_len];
    let fmt = bmp.format();
    for y in 0..uh {
        let src_row = y * stride;
        let dst_row = y * uw * 4;
        for x in 0..uw {
            let sp = src_row + x * 4;
            let dp = dst_row + x * 4;
            match fmt {
                VideoFormat::RGBA => {
                    rgba[dp..dp + 4].copy_from_slice(&raw[sp..sp + 4]);
                }
                VideoFormat::RGBx => {
                    rgba[dp] = raw[sp];
                    rgba[dp + 1] = raw[sp + 1];
                    rgba[dp + 2] = raw[sp + 2];
                    rgba[dp + 3] = 255;
                }
                VideoFormat::BGRA => {
                    rgba[dp] = raw[sp + 2];
                    rgba[dp + 1] = raw[sp + 1];
                    rgba[dp + 2] = raw[sp];
                    rgba[dp + 3] = raw[sp + 3];
                }
                VideoFormat::BGRx => {
                    rgba[dp] = raw[sp + 2];
                    rgba[dp + 1] = raw[sp + 1];
                    rgba[dp + 2] = raw[sp];
                    rgba[dp + 3] = 255;
                }
                VideoFormat::ARGB => {
                    rgba[dp] = raw[sp + 1];
                    rgba[dp + 1] = raw[sp + 2];
                    rgba[dp + 2] = raw[sp + 3];
                    rgba[dp + 3] = raw[sp];
                }
                VideoFormat::ABGR => {
                    rgba[dp] = raw[sp + 3];
                    rgba[dp + 1] = raw[sp + 2];
                    rgba[dp + 2] = raw[sp + 1];
                    rgba[dp + 3] = raw[sp];
                }
                _ => return None,
            }
        }
    }
    if matches!(
        fmt,
        VideoFormat::RGBA | VideoFormat::BGRA | VideoFormat::ARGB | VideoFormat::ABGR
    ) {
        unpremultiply_rgba(&mut rgba);
    }
    let hx = cursor.hotspot().x.clamp(0, w.saturating_sub(1) as i32);
    let hy = cursor.hotspot().y.clamp(0, h.saturating_sub(1) as i32);
    let shape_hash = cursor_shape_hash(w, h, hx, hy, &rgba);
    Some(CursorBitmap {
        shape_hash,
        width: w,
        height: h,
        hotspot_x: hx,
        hotspot_y: hy,
        rgba,
    })
}

pub(super) fn extract_pipewire_cursor_update(
    cursor: &spa::buffer::meta::MetaCursor,
    stream_w: u32,
    stream_h: u32,
    state: &mut WaylandCursorState,
) -> bool {
    if !cursor.is_valid() {
        return false;
    }
    let pos_px = cursor.position();
    let nx = (pos_px.x as f32 / stream_w.saturating_sub(1).max(1) as f32).clamp(0.0, 1.0);
    let ny = (pos_px.y as f32 / stream_h.saturating_sub(1).max(1) as f32).clamp(0.0, 1.0);
    let pos = Some((nx, ny));

    let mut visible = state.current.as_ref().map(|c| c.visible).unwrap_or(true);
    let mut new_shape: Option<CursorBitmap> = None;

    if let Some(bmp) = cursor.bitmap() {
        if bmp.offset() == 0 || bmp.size().width == 0 || bmp.size().height == 0 {
            visible = false;
        } else if bmp.is_valid() {
            if let Some(converted) = convert_meta_bitmap_to_rgba(bmp, cursor) {
                visible = true;
                if state.last_hash != Some(converted.shape_hash) {
                    state.last_hash = Some(converted.shape_hash);
                    new_shape = Some(converted);
                }
            }
        }
    }

    let prev_pos = state.current.as_ref().and_then(|c| c.pos);
    let prev_vis = state.current.as_ref().map(|c| c.visible);
    let pos_changed = match (prev_pos, pos) {
        (Some((lx, ly)), Some((cx, cy))) => (lx - cx).abs() > 1e-5 || (ly - cy).abs() > 1e-5,
        (None, Some(_)) => true,
        _ => false,
    };
    let vis_changed = prev_vis != Some(visible);

    let full_shape = new_shape
        .clone()
        .or_else(|| state.current.as_ref().and_then(|c| c.shape.clone()));
    state.current = Some(CursorUpdate {
        pos,
        visible,
        shape: full_shape,
    });

    if new_shape.is_some() || pos_changed || vis_changed {
        let prev_pending_shape = state.pending.take().and_then(|p| p.shape);
        state.pending = Some(CursorUpdate {
            pos,
            visible,
            shape: new_shape.or(prev_pending_shape),
        });
        return true;
    }
    false
}
