//! Handwritten NVENC 12.0, 64-bit C ABI. Only used fields have names.
//! NVIDIA nvEncodeAPI.h, SHA256 067c51597e586b72ced8127b2456f48dfe3a9f7d7e0d00dcbb26f9535c05b4ad.
//! The driver API version in a structure differs from the maximum-version query.
use std::ffi::c_void;
pub(super) type Ptr = *mut c_void;
pub(super) const API: u32 = 12;
pub(super) const BGRA: u32 = 0x01000000;
pub(super) const fn version(n: u32, extended: bool) -> u32 {
    API | (n << 16) | if extended { 0xf0000000 } else { 0x70000000 }
}
#[repr(C)]
#[derive(Copy, Clone)]
pub(super) struct Guid(u32, u16, u16, [u8; 8]);
pub(super) const AVC: Guid = Guid(
    0x6bc82762,
    0x4e63,
    0x4ca4,
    0xaa851e50f321f6bfu64.to_be_bytes(),
);
pub(super) const HEVC: Guid = Guid(
    0x790cdc88,
    0x4522,
    0x4d7b,
    0x9425bda9975f7603u64.to_be_bytes(),
);
pub(super) const HIGH: Guid = Guid(
    0xe7cbc309,
    0x4f7a,
    0x4b89,
    0xaf2ad537c92be310u64.to_be_bytes(),
);
pub(super) const REXT: Guid = Guid(
    0x51ec32b5,
    0x1b4c,
    0x453c,
    0x9cbdb616bd621341u64.to_be_bytes(),
);
pub(super) const P1: Guid = Guid(
    0xfc0a8d3e,
    0x45f8,
    0x4cf8,
    0x80c7298871590ebfu64.to_be_bytes(),
);
pub(super) type Call = unsafe extern "system" fn(Ptr, Ptr) -> i32;
type Open = unsafe extern "system" fn(*mut OpenParams, *mut Ptr) -> i32;
type PresetQuery = unsafe extern "system" fn(Ptr, Guid, Guid, u32, *mut Preset) -> i32;
type Capability = unsafe extern "system" fn(Ptr, Guid, *mut Caps, *mut i32) -> i32;
type Close = unsafe extern "system" fn(Ptr) -> i32;

// All members are integers, nullable function pointers, raw pointers or
// reserved bytes. Initialize the entire object including reserved regions.
macro_rules! layout {
    ($name:ident, $size:literal, $v:expr, { $($field:ident: $ty:ty),* $(,)? }) => {
        #[repr(C, align(8))]
        #[derive(Clone, Copy)]
        pub(super) struct $name {
            pub version: u32,
            $(pub $field: $ty),*
        }
        impl $name {
            pub fn new() -> Self {
                // SAFETY: all fields admit zero, including nullable function pointers.
                let mut x: Self = unsafe { std::mem::zeroed() };
                x.version = $v;
                x
            }
        }
        const _: () = assert!(std::mem::size_of::<$name>() == $size);
    };
}
layout!(Table, 2552, version(2, false), {
    _a: [u8; 60],
    caps: Option<Capability>,
    _b: [u8; 24],
    init: Option<Call>,
    _c: [u8; 16],
    create_output: Option<Call>,
    destroy_output: Option<Call>,
    encode: Option<Call>,
    lock: Option<Call>,
    unlock: Option<Call>,
    _d: [u8; 48],
    map: Option<Call>,
    unmap: Option<Call>,
    close: Option<Close>,
    _e: [u8; 8],
    open: Option<Open>,
    register: Option<Call>,
    unregister: Option<Call>,
    reconfigure: Option<Call>,
    _f: [u8; 48],
    preset: Option<PresetQuery>,
    _g: [u8; 2224],
});
layout!(OpenParams, 1552, version(1, false), {
    kind: u32,
    device: Ptr,
    _a: u64,
    api: u32,
    _tail: [u8; 1524],
});
layout!(Caps, 256, version(1, false), {
    query: u32,
    _tail: [u8; 248],
});
layout!(Preset, 5128, version(4, true), {
    _pad: u32,
    cfg: Config,
    _tail: [u8; 1536],
});
layout!(Config, 3584, version(8, true), {
    profile: Guid,
    gop: u32,
    interval: u32,
    _a: u32,
    field_mode: u32,
    _b: u32,
    rc: Rate,
    codec: [u32; 854],
});
layout!(Rate, 128, version(1, false), {
    mode: u32,
    _qp: [u32; 3],
    average: u32,
    peak: u32,
    vbv: u32,
    initial: u32,
    flags: u32,
    _min_qp: [u32; 3],
    max_qp: [u32; 3],
    _pad: [u8; 24],
    cq: u8,
    fraction: u8,
    lookahead: u16,
    _tail: [u8; 36],
});
layout!(Init, 1808, version(5, true), {
    codec: Guid,
    preset: Guid,
    width: u32,
    height: u32,
    dar_w: u32,
    dar_h: u32,
    fps: u32,
    den: u32,
    _async: u32,
    ptd: u32,
    _pad: [u8; 20],
    cfg: *mut Config,
    max_w: u32,
    max_h: u32,
    _a: [u8; 32],
    tuning: u32,
    _tail: [u8; 1668],
});
layout!(Reconfigure, 1824, version(1, true), {
    _pad: u32,
    params: Init,
    flags: u32,
    _tail: u32,
});
layout!(Output, 776, version(1, false), {
    _pad: [u8; 12],
    handle: Ptr,
    _tail: [u8; 752],
});
layout!(Register, 1536, version(4, false), {
    kind: u32,
    width: u32,
    height: u32,
    pitch: u32,
    index: u32,
    resource: Ptr,
    handle: Ptr,
    format: u32,
    usage: u32,
    _tail: [u8; 1488],
});
layout!(Map, 1544, version(4, false), {
    _pad: [u8; 12],
    handle: Ptr,
    mapped: Ptr,
    format: u32,
    _tail: [u8; 1508],
});
layout!(Picture, 3360, version(6, true), {
    width: u32,
    height: u32,
    pitch: u32,
    flags: u32,
    index: u32,
    pts: u64,
    duration: u64,
    input: Ptr,
    output: Ptr,
    _completion: Ptr,
    format: u32,
    structure: u32,
    _tail: [u8; 3288],
});
layout!(Lock, 1544, version(2, false), {
    _flags: u32,
    output: Ptr,
    _pad: [u8; 20],
    len: u32,
    pts: u64,
    _duration: u64,
    data: Ptr,
    picture_type: u32,
    _tail: [u8; 1476],
});

const fn assert_api_12_offsets() {
    macro_rules! check {
        ($t:ty, $($f:ident = $n:literal),+) => {
            assert!(std::mem::offset_of!($t, version) == 0);
            $(assert!(std::mem::offset_of!($t, $f) == $n,
                concat!(stringify!($t), ".", stringify!($f), " offset mismatch"));)+
        };
    }
    check!(
        Table,
        caps = 64,
        init = 96,
        create_output = 120,
        destroy_output = 128,
        encode = 136,
        lock = 144,
        unlock = 152,
        map = 208,
        unmap = 216,
        close = 224,
        open = 240,
        register = 248,
        unregister = 256,
        reconfigure = 264,
        preset = 320
    );
    check!(OpenParams, kind = 4, device = 8, api = 24);
    check!(Caps, query = 4);
    check!(Preset, cfg = 8);
    check!(
        Config,
        profile = 4,
        gop = 20,
        interval = 24,
        field_mode = 32,
        rc = 40,
        codec = 168
    );
    check!(
        Rate,
        mode = 4,
        average = 20,
        peak = 24,
        vbv = 28,
        initial = 32,
        flags = 36,
        max_qp = 52,
        cq = 88,
        fraction = 89,
        lookahead = 90
    );
    check!(
        Init,
        codec = 4,
        preset = 20,
        width = 36,
        height = 40,
        dar_w = 44,
        dar_h = 48,
        fps = 52,
        den = 56,
        ptd = 64,
        cfg = 88,
        max_w = 96,
        max_h = 100,
        tuning = 136
    );
    check!(Reconfigure, params = 8, flags = 1816);
    check!(Output, handle = 16);
    check!(
        Register,
        kind = 4,
        width = 8,
        height = 12,
        pitch = 16,
        index = 20,
        resource = 24,
        handle = 32,
        format = 40,
        usage = 44
    );
    check!(Map, handle = 16, mapped = 24, format = 32);
    check!(
        Picture,
        width = 4,
        height = 8,
        pitch = 12,
        flags = 16,
        index = 20,
        pts = 24,
        duration = 32,
        input = 40,
        output = 48,
        format = 64,
        structure = 68
    );
    check!(
        Lock,
        output = 8,
        len = 36,
        pts = 40,
        data = 56,
        picture_type = 64
    );
}

const _: () = assert_api_12_offsets();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_12_offsets() {
        assert_api_12_offsets();
        assert_eq!(Reconfigure::new().flags & 3, 0);
        assert_eq!(Config::new().version, 0xf008000c);
    }
}
