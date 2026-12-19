#![cfg(any(target_os = "linux", target_os = "windows"))]

use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr;
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::RawFrame;
use localdesk_media::{CudaSwPixFmt, DecodedCudaFrame};
use localdesk_proto::PixelFormat;
use tracing::{debug, info, warn};

use crate::viewer::{compute_viewport_rect, OverlayPosition};

use crate::decode_profile::RenderTimes;

#[cfg(target_os = "linux")]
mod driver {
    use super::*;
    use std::ffi::c_int;
    pub const NAME: &str = "libcuda.so.1";

    extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
        pub(super) fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    pub fn open() -> Result<Library> {
        // RTLD_LAZY | RTLD_LOCAL
        let handle = unsafe { dlopen(c"libcuda.so.1".as_ptr(), 1) };
        if handle.is_null() {
            bail!("{NAME} unavailable");
        }
        Ok(Library(handle))
    }

    pub(super) use self::dlsym as symbol;
    pub(super) struct Library(pub(super) *mut c_void);

    impl Drop for Library {
        fn drop(&mut self) {
            unsafe { dlclose(self.0) };
        }
    }
}

#[cfg(target_os = "windows")]
mod driver {
    use super::*;
    pub const NAME: &str = "nvcuda.dll";

    #[link(name = "kernel32")]
    extern "system" {
        fn GetSystemDirectoryA(buf: *mut u8, size: u32) -> u32;
        fn LoadLibraryA(path: *const c_char) -> *mut c_void;
        fn GetProcAddress(handle: *mut c_void, name: *const c_char) -> *mut c_void;
        fn FreeLibrary(handle: *mut c_void) -> i32;
    }

    pub(super) struct Library(pub(super) *mut c_void);

    pub fn open() -> Result<Library> {
        // Only use the system driver, never search the viewer's working directory.
        let mut path = [0u8; 32768];
        let n = unsafe { GetSystemDirectoryA(path.as_mut_ptr(), path.len() as u32) } as usize;
        let suffix = b"\\nvcuda.dll\0";
        if n == 0 || n + suffix.len() > path.len() {
            bail!("cannot resolve system directory for {NAME}");
        }
        path[n..n + suffix.len()].copy_from_slice(suffix);
        let handle = unsafe { LoadLibraryA(path.as_ptr().cast()) };
        if handle.is_null() {
            bail!("{NAME} unavailable: {}", std::io::Error::last_os_error());
        }
        Ok(Library(handle))
    }

    pub unsafe fn symbol(handle: *mut c_void, name: *const c_char) -> *mut c_void {
        unsafe { GetProcAddress(handle, name) }
    }

    impl Drop for Library {
        fn drop(&mut self) {
            unsafe { FreeLibrary(self.0) };
        }
    }
}

const GL_VENDOR: u32 = 0x1F00;
const GL_RENDERER: u32 = 0x1F01;
const GL_VERSION: u32 = 0x1F02;
const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_TEXTURE0: u32 = 0x84C0;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_TEXTURE_WRAP_S: u32 = 0x2802;
const GL_TEXTURE_WRAP_T: u32 = 0x2803;
const GL_NEAREST: i32 = 0x2600;
const GL_LINEAR: i32 = 0x2601;
const GL_CLAMP_TO_EDGE: i32 = 0x812F;
const GL_UNPACK_ALIGNMENT: u32 = 0x0CF5;
const GL_UNPACK_ROW_LENGTH: u32 = 0x0CF2;
const GL_RED: u32 = 0x1903;
const GL_RG: u32 = 0x8227;
const GL_RGBA: u32 = 0x1908;
const GL_BGRA: u32 = 0x80E1;
const GL_R8: u32 = 0x8229;
const GL_RG8: u32 = 0x822B;
const GL_RGBA8: u32 = 0x8058;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_COLOR_BUFFER_BIT: u32 = 0x0000_4000;
const GL_TRIANGLES: u32 = 0x0004;
const GL_TRIANGLE_STRIP: u32 = 0x0005;
const GL_BLEND: u32 = 0x0BE2;
const GL_SRC_ALPHA: u32 = 0x0302;
const GL_ONE_MINUS_SRC_ALPHA: u32 = 0x0303;
const GL_FRAGMENT_SHADER: u32 = 0x8B30;
const GL_VERTEX_SHADER: u32 = 0x8B31;
const GL_COMPILE_STATUS: u32 = 0x8B81;
const GL_LINK_STATUS: u32 = 0x8B82;

const CU_MEMORYTYPE_DEVICE: u32 = 2;
const CU_MEMORYTYPE_ARRAY: u32 = 3;
const CU_GRAPHICS_REGISTER_FLAGS_WRITE_DISCARD: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy)]
struct CudaMemcpy2d {
    src_x_in_bytes: usize,
    src_y: usize,
    src_memory_type: u32,
    src_host: *const c_void,
    src_device: u64,
    src_array: *mut c_void,
    src_pitch: usize,
    dst_x_in_bytes: usize,
    dst_y: usize,
    dst_memory_type: u32,
    dst_host: *mut c_void,
    dst_device: u64,
    dst_array: *mut c_void,
    dst_pitch: usize,
    width_in_bytes: usize,
    height: usize,
}

impl Default for CudaMemcpy2d {
    fn default() -> Self {
        // SAFETY: all-zero bit pattern is valid (`null` pointers and zero offsets).
        unsafe { std::mem::zeroed() }
    }
}

struct CudaDriverApi {
    _library: driver::Library,
    #[cfg(target_os = "windows")]
    ctx_get_device: unsafe extern "system" fn(*mut i32) -> i32,
    #[cfg(target_os = "windows")]
    gl_get_devices: unsafe extern "system" fn(*mut u32, *mut i32, u32, u32) -> i32,
    ctx_push_current: unsafe extern "system" fn(*mut c_void) -> i32,
    ctx_pop_current: unsafe extern "system" fn(*mut *mut c_void) -> i32,
    graphics_gl_register_image: unsafe extern "system" fn(*mut *mut c_void, u32, u32, u32) -> i32,
    graphics_unregister_resource: unsafe extern "system" fn(*mut c_void) -> i32,
    graphics_map_resources: unsafe extern "system" fn(u32, *mut *mut c_void, *mut c_void) -> i32,
    graphics_unmap_resources: unsafe extern "system" fn(u32, *mut *mut c_void, *mut c_void) -> i32,
    graphics_subresource_get_mapped_array:
        unsafe extern "system" fn(*mut *mut c_void, *mut c_void, u32, u32) -> i32,
    memcpy_2d_async: unsafe extern "system" fn(*const CudaMemcpy2d, *mut c_void) -> i32,
    memcpy_dtoh: unsafe extern "system" fn(*mut c_void, u64, usize) -> i32,
    stream_synchronize: unsafe extern "system" fn(*mut c_void) -> i32,
}

unsafe fn load_cuda_sym<T>(lib: *mut c_void, name: &CStr) -> Result<T> {
    let ptr = unsafe { driver::symbol(lib, name.as_ptr()) };
    if ptr.is_null() {
        bail!("missing symbol {} in {}", name.to_string_lossy(), driver::NAME);
    }
    Ok(unsafe { std::mem::transmute_copy(&ptr) })
}

impl CudaDriverApi {
    fn load() -> Result<Self> {
        let library = driver::open()?;
        let lib_handle = library.0;
        // Library is dropped on any missing symbol and outlives every function pointer.
        unsafe {
            Ok(Self {
                _library: library,
                #[cfg(target_os = "windows")]
                ctx_get_device: load_cuda_sym(lib_handle, c"cuCtxGetDevice")?,
                #[cfg(target_os = "windows")]
                gl_get_devices: load_cuda_sym(lib_handle, c"cuGLGetDevices_v2")?,
                ctx_push_current: load_cuda_sym(lib_handle, c"cuCtxPushCurrent_v2")?,
                ctx_pop_current: load_cuda_sym(lib_handle, c"cuCtxPopCurrent_v2")?,
                graphics_gl_register_image: load_cuda_sym(
                    lib_handle,
                    c"cuGraphicsGLRegisterImage",
                )?,
                graphics_unregister_resource: load_cuda_sym(
                    lib_handle,
                    c"cuGraphicsUnregisterResource",
                )?,
                graphics_map_resources: load_cuda_sym(lib_handle, c"cuGraphicsMapResources")?,
                graphics_unmap_resources: load_cuda_sym(lib_handle, c"cuGraphicsUnmapResources")?,
                graphics_subresource_get_mapped_array: load_cuda_sym(
                    lib_handle,
                    c"cuGraphicsSubResourceGetMappedArray",
                )?,
                memcpy_2d_async: load_cuda_sym(lib_handle, c"cuMemcpy2DAsync_v2")?,
                memcpy_dtoh: load_cuda_sym(lib_handle, c"cuMemcpyDtoH_v2")?,
                stream_synchronize: load_cuda_sym(lib_handle, c"cuStreamSynchronize")?,
            })
        }
    }

    #[cfg(target_os = "windows")]
    fn check_gl_device(&self) -> Result<()> {
        let mut device = -1;
        let mut count = 0;
        let mut devices = [-1; 16];
        check_cu(unsafe { (self.ctx_get_device)(&mut device) }, "cuCtxGetDevice")?;
        // CU_GL_DEVICE_LIST_ALL. Called with the decoder's context current.
        check_cu(
            unsafe { (self.gl_get_devices)(&mut count, devices.as_mut_ptr(), devices.len() as u32, 1) },
            "cuGLGetDevices_v2",
        )?;
        if !gl_matches_decoder(device, count, &devices) {
            bail!("decoder CUDA device {device} does not match the current GL context");
        }
        Ok(())
    }
}

#[cfg(any(target_os = "windows", test))]
fn gl_matches_decoder(device: i32, count: u32, devices: &[i32]) -> bool {
    device >= 0 && devices.get(..count as usize).is_some_and(|ids| ids.contains(&device))
}

struct GlFns {
    fence_sync: unsafe extern "system" fn(u32, u32) -> *mut c_void,
    client_wait_sync: unsafe extern "system" fn(*mut c_void, u32, u64) -> u32,
    delete_sync: unsafe extern "system" fn(*mut c_void),
    finish: unsafe extern "system" fn(),
    viewport: unsafe extern "system" fn(i32, i32, i32, i32),
    clear_color: unsafe extern "system" fn(f32, f32, f32, f32),
    clear: unsafe extern "system" fn(u32),
    enable: unsafe extern "system" fn(u32),
    disable: unsafe extern "system" fn(u32),
    blend_func: unsafe extern "system" fn(u32, u32),
    get_string: unsafe extern "system" fn(u32) -> *const u8,
    get_error: unsafe extern "system" fn() -> u32,
    pixel_storei: unsafe extern "system" fn(u32, i32),
    gen_textures: unsafe extern "system" fn(i32, *mut u32),
    delete_textures: unsafe extern "system" fn(i32, *const u32),
    bind_texture: unsafe extern "system" fn(u32, u32),
    tex_parameteri: unsafe extern "system" fn(u32, u32, i32),
    tex_image_2d: unsafe extern "system" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void),
    tex_sub_image_2d: unsafe extern "system" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void),
    active_texture: unsafe extern "system" fn(u32),
    draw_arrays: unsafe extern "system" fn(u32, i32, i32),
    gen_vertex_arrays: unsafe extern "system" fn(i32, *mut u32),
    delete_vertex_arrays: unsafe extern "system" fn(i32, *const u32),
    bind_vertex_array: unsafe extern "system" fn(u32),
    create_shader: unsafe extern "system" fn(u32) -> u32,
    shader_source: unsafe extern "system" fn(u32, i32, *const *const c_char, *const i32),
    compile_shader: unsafe extern "system" fn(u32),
    get_shaderiv: unsafe extern "system" fn(u32, u32, *mut i32),
    get_shader_info_log: unsafe extern "system" fn(u32, i32, *mut i32, *mut c_char),
    create_program: unsafe extern "system" fn() -> u32,
    attach_shader: unsafe extern "system" fn(u32, u32),
    link_program: unsafe extern "system" fn(u32),
    get_programiv: unsafe extern "system" fn(u32, u32, *mut i32),
    get_program_info_log: unsafe extern "system" fn(u32, i32, *mut i32, *mut c_char),
    delete_shader: unsafe extern "system" fn(u32),
    delete_program: unsafe extern "system" fn(u32),
    use_program: unsafe extern "system" fn(u32),
    get_uniform_location: unsafe extern "system" fn(u32, *const c_char) -> i32,
    uniform1i: unsafe extern "system" fn(i32, i32),
    uniform4f: unsafe extern "system" fn(i32, f32, f32, f32, f32),
}

unsafe fn load_gl_sym<T>(video: &sdl2::VideoSubsystem, name: &str) -> Result<T> {
    let ptr = video.gl_get_proc_address(name);
    // WGL can also return invalid non-null sentinel values.
    if matches!(ptr as usize, 0..=3 | usize::MAX) {
        bail!("missing OpenGL symbol {name}");
    }
    Ok(unsafe { std::mem::transmute_copy(&ptr) })
}

impl GlFns {
    fn load(video: &sdl2::VideoSubsystem) -> Result<Self> {
        unsafe {
            Ok(Self {
                viewport: load_gl_sym(video, "glViewport")?,
                clear_color: load_gl_sym(video, "glClearColor")?,
                clear: load_gl_sym(video, "glClear")?,
                enable: load_gl_sym(video, "glEnable")?,
                disable: load_gl_sym(video, "glDisable")?,
                blend_func: load_gl_sym(video, "glBlendFunc")?,
                get_string: load_gl_sym(video, "glGetString")?,
                fence_sync: load_gl_sym(video, "glFenceSync")?,
                client_wait_sync: load_gl_sym(video, "glClientWaitSync")?,
                delete_sync: load_gl_sym(video, "glDeleteSync")?,
                finish: load_gl_sym(video, "glFinish")?,
                get_error: load_gl_sym(video, "glGetError")?,
                pixel_storei: load_gl_sym(video, "glPixelStorei")?,
                gen_textures: load_gl_sym(video, "glGenTextures")?,
                delete_textures: load_gl_sym(video, "glDeleteTextures")?,
                bind_texture: load_gl_sym(video, "glBindTexture")?,
                tex_parameteri: load_gl_sym(video, "glTexParameteri")?,
                tex_image_2d: load_gl_sym(video, "glTexImage2D")?,
                tex_sub_image_2d: load_gl_sym(video, "glTexSubImage2D")?,
                active_texture: load_gl_sym(video, "glActiveTexture")?,
                draw_arrays: load_gl_sym(video, "glDrawArrays")?,
                gen_vertex_arrays: load_gl_sym(video, "glGenVertexArrays")?,
                delete_vertex_arrays: load_gl_sym(video, "glDeleteVertexArrays")?,
                bind_vertex_array: load_gl_sym(video, "glBindVertexArray")?,
                create_shader: load_gl_sym(video, "glCreateShader")?,
                shader_source: load_gl_sym(video, "glShaderSource")?,
                compile_shader: load_gl_sym(video, "glCompileShader")?,
                get_shaderiv: load_gl_sym(video, "glGetShaderiv")?,
                get_shader_info_log: load_gl_sym(video, "glGetShaderInfoLog")?,
                create_program: load_gl_sym(video, "glCreateProgram")?,
                attach_shader: load_gl_sym(video, "glAttachShader")?,
                link_program: load_gl_sym(video, "glLinkProgram")?,
                get_programiv: load_gl_sym(video, "glGetProgramiv")?,
                get_program_info_log: load_gl_sym(video, "glGetProgramInfoLog")?,
                delete_shader: load_gl_sym(video, "glDeleteShader")?,
                delete_program: load_gl_sym(video, "glDeleteProgram")?,
                use_program: load_gl_sym(video, "glUseProgram")?,
                get_uniform_location: load_gl_sym(video, "glGetUniformLocation")?,
                uniform1i: load_gl_sym(video, "glUniform1i")?,
                uniform4f: load_gl_sym(video, "glUniform4f")?,
            })
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlSurfaceMode {
    Nv12,
    I420,
    Yuv444p,
    Bgra,
}

pub struct GlCursorOverlay<'a> {
    pub shape_version: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub position: OverlayPosition,
}

pub struct GlHudOverlay<'a> {
    pub version: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
}

const SLOT_COUNT: usize = 3;
const GL_SYNC_GPU_COMMANDS_COMPLETE: u32 = 0x9117;
const GL_ALREADY_SIGNALED: u32 = 0x911A;
const GL_TIMEOUT_EXPIRED: u32 = 0x911B;
const GL_CONDITION_SATISFIED: u32 = 0x911C;

// The CUDA stream orders map -> copies -> unmap. The unmap orders those
// copies before the subsequent GL draw. A fence *after* that draw therefore
// protects both the FFmpeg input and the GL output. Redraws extend the fence.
enum Flight<T, F> {
    Idle,
    Uploading { source: T, mapped: bool },
    Drawing { source: T, fence: F },
}

struct Slot<T, F> {
    planes: [u32; 3],
    resources: [*mut c_void; 3],
    registered: usize,
    flight: Flight<T, F>,
}

struct Ring<T, F> {
    slots: [Slot<T, F>; SLOT_COUNT],
    current: usize,
    next: usize,
}

impl<T, F> Ring<T, F> {
    fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| Slot {
                planes: [0; 3],
                resources: [ptr::null_mut(); 3],
                registered: 0,
                flight: Flight::Idle,
            }),
            current: 0,
            next: 0,
        }
    }

    // Poll at most once per slot. Busy leaves the entire ring untouched.
    fn try_begin(
        &mut self,
        retain: impl FnOnce() -> T,
        mut ready: impl FnMut(&F) -> Result<bool>,
    ) -> Result<bool> {
        if matches!(self.slots[self.current].flight, Flight::Uploading { .. }) {
            bail!("incomplete CUDA upload");
        }
        for offset in 0..SLOT_COUNT {
            let i = (self.next + offset) % SLOT_COUNT;
            let slot = &mut self.slots[i];
            match &slot.flight {
                Flight::Idle => {}
                Flight::Drawing { fence, .. } if ready(fence)? => {}
                Flight::Drawing { .. } => continue,
                Flight::Uploading { .. } => bail!("incomplete CUDA upload"),
            }
            // No public index-based overwrite: only this transition can
            // replace a submitted frame, and only after its fence signaled.
            slot.flight = Flight::Uploading { source: retain(), mapped: false };
            self.next = (i + 1) % SLOT_COUNT;
            self.current = i;
            return Ok(true);
        }
        Ok(false)
    }

    fn submitted(&mut self, fence: F) {
        let flight = &mut self.slots[self.current].flight;
        let source = match std::mem::replace(flight, Flight::Idle) {
            Flight::Uploading { source, mapped: false } | Flight::Drawing { source, .. } => source,
            _ => unreachable!("draw requires an unmapped upload or a redraw"),
        };
        *flight = Flight::Drawing { source, fence };
    }

    fn release_completed(&mut self) {
        for slot in &mut self.slots {
            slot.flight = Flight::Idle;
        }
        self.current = 0;
        self.next = 0;
    }
}

struct Fence {
    handle: ptr::NonNull<c_void>,
    delete: Option<unsafe extern "system" fn(*mut c_void)>,
}

impl Drop for Fence {
    fn drop(&mut self) {
        // The presenter drains the ring before destroying its current context.
        if let Some(delete) = self.delete {
            unsafe { delete(self.handle.as_ptr()) };
        }
    }
}

pub struct CudaGlPresenter {
    // Drop any remaining fence/source guards before SDL destroys the GL context.
    ring: Ring<DecodedCudaFrame, Fence>,
    _gl_ctx: sdl2::video::GLContext,
    window: sdl2::video::Window,
    gl: GlFns,
    cuda: CudaDriverApi,
    vao: u32,
    video_prog: u32,
    u_mode: i32,
    u_full_range: i32,
    cursor_prog: u32,
    u_cursor_rect: i32,
    busy_since: Option<Instant>,
    cuda_ctx: *mut c_void,
    tex_w: u32,
    tex_h: u32,
    tex_mode: Option<GlSurfaceMode>,
    tex_full_range: bool,
    cursor_tex: u32,
    cursor_shape_ver: u64,
    hud_tex: u32,
    hud_ver: u64,
    hud_tex_w: u32,
    hud_tex_h: u32,
}

const VIDEO_VERT_SRC: &str = r#"#version 330 core
out vec2 v_uv;
void main() {
    vec2 pos = vec2((gl_VertexID == 1) ? 3.0 : -1.0, (gl_VertexID == 2) ? 3.0 : -1.0);
    v_uv = vec2(pos.x * 0.5 + 0.5, 0.5 - pos.y * 0.5);
    gl_Position = vec4(pos, 0.0, 1.0);
}
"#;

const VIDEO_FRAG_SRC: &str = r#"#version 330 core
in vec2 v_uv;
out vec4 frag_color;
uniform sampler2D u_tex0;
uniform sampler2D u_tex1;
uniform sampler2D u_tex2;
uniform int u_mode;       // 0=Yuv444/I420, 1=Nv12, 2=Bgra
uniform int u_full_range; // 0=BT.601 limited, 1=BT.601 full

void main() {
    if (u_mode == 2) {
        vec4 bgra = texture(u_tex0, v_uv);
        frag_color = vec4(bgra.rgb, 1.0);
        return;
    }
    float y_raw = texture(u_tex0, v_uv).r;
    float u_raw;
    float v_raw;
    if (u_mode == 1) {
        vec2 uv = texture(u_tex1, v_uv).rg;
        u_raw = uv.x;
        v_raw = uv.y;
    } else {
        u_raw = texture(u_tex1, v_uv).r;
        v_raw = texture(u_tex2, v_uv).r;
    }
    float y;
    float r;
    float g;
    float b;
    float d = u_raw - (128.0 / 255.0);
    float e = v_raw - (128.0 / 255.0);
    if (u_full_range != 0) {
        y = y_raw;
        r = y + 1.402000 * e;
        g = y - 0.344136 * d - 0.714136 * e;
        b = y + 1.772000 * d;
    } else {
        y = max(y_raw - (16.0 / 255.0), 0.0) * (255.0 / 219.0);
        r = y + 1.596027 * e;
        g = y - 0.391762 * d - 0.812968 * e;
        b = y + 2.017232 * d;
    }
    frag_color = vec4(clamp(vec3(r, g, b), 0.0, 1.0), 1.0);
}
"#;

const CURSOR_VERT_SRC: &str = r#"#version 330 core
uniform vec4 u_rect; // (x0, y0, x1, y1) in NDC
out vec2 v_uv;
void main() {
    vec2 uvs[4] = vec2[](vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(0.0, 1.0), vec2(1.0, 1.0));
    vec2 uv = uvs[gl_VertexID];
    v_uv = uv;
    float x = mix(u_rect.x, u_rect.z, uv.x);
    float y = mix(u_rect.y, u_rect.w, uv.y);
    gl_Position = vec4(x, y, 0.0, 1.0);
}
"#;

const CURSOR_FRAG_SRC: &str = r#"#version 330 core
in vec2 v_uv;
out vec4 frag_color;
uniform sampler2D u_cursor_tex;
void main() {
    frag_color = texture(u_cursor_tex, v_uv);
}
"#;

fn compile_shader(gl: &GlFns, ty: u32, src: &str) -> Result<u32> {
    let csrc = CString::new(src)?;
    let shader = unsafe { (gl.create_shader)(ty) };
    if shader == 0 {
        bail!("glCreateShader failed");
    }
    let ptr = csrc.as_ptr();
    unsafe {
        (gl.shader_source)(shader, 1, &ptr, ptr::null());
        (gl.compile_shader)(shader);
    }
    let mut status = 0;
    unsafe {
        (gl.get_shaderiv)(shader, GL_COMPILE_STATUS, &mut status);
    }
    if status == 0 {
        let mut buf = [0 as c_char; 512];
        let mut len = 0;
        unsafe {
            (gl.get_shader_info_log)(shader, buf.len() as i32, &mut len, buf.as_mut_ptr());
            (gl.delete_shader)(shader);
        }
        let msg = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy();
        bail!("GLSL shader compile failed: {msg}");
    }
    Ok(shader)
}

fn link_program(gl: &GlFns, vs_src: &str, fs_src: &str) -> Result<u32> {
    let vs = compile_shader(gl, GL_VERTEX_SHADER, vs_src)?;
    let fs = match compile_shader(gl, GL_FRAGMENT_SHADER, fs_src) {
        Ok(s) => s,
        Err(err) => {
            unsafe {
                (gl.delete_shader)(vs);
            }
            return Err(err);
        }
    };
    let prog = unsafe { (gl.create_program)() };
    if prog == 0 {
        unsafe {
            (gl.delete_shader)(vs);
            (gl.delete_shader)(fs);
        }
        bail!("glCreateProgram failed");
    }
    unsafe {
        (gl.attach_shader)(prog, vs);
        (gl.attach_shader)(prog, fs);
        (gl.link_program)(prog);
        (gl.delete_shader)(vs);
        (gl.delete_shader)(fs);
    }
    let mut status = 0;
    unsafe {
        (gl.get_programiv)(prog, GL_LINK_STATUS, &mut status);
    }
    if status == 0 {
        let mut buf = [0 as c_char; 512];
        let mut len = 0;
        unsafe {
            (gl.get_program_info_log)(prog, buf.len() as i32, &mut len, buf.as_mut_ptr());
            (gl.delete_program)(prog);
        }
        let msg = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy();
        bail!("GLSL program link failed: {msg}");
    }
    Ok(prog)
}

unsafe fn gl_str(gl: &GlFns, name: u32) -> String {
    let p = unsafe { (gl.get_string)(name) };
    if p.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(p.cast()) }
        .to_string_lossy()
        .into_owned()
}

fn check_cu(rc: i32, op: &str) -> Result<()> {
    if rc == 0 {
        return Ok(());
    }
    bail!("{op} failed with CUresult={rc}");
}

// Host-side timings include all driver waits. Leave steady-state recreation
// at zero and avoid reading the clock when profiling is disabled.
#[inline]
fn measure<T>(us: Option<&mut u64>, run: impl FnOnce() -> T) -> T {
    let Some(us) = us else { return run() };
    let start = Instant::now();
    let result = run();
    *us = start.elapsed().as_micros() as u64;
    result
}

fn present_stages<T>(
    state: &mut T,
    mut times: Option<&mut RenderTimes>,
    recreate: bool,
    create: impl FnOnce(&mut T) -> Result<()>,
    update: impl FnOnce(&mut T) -> Result<()>,
    draw: impl FnOnce(&mut T),
) -> Result<()> {
    if let Some(t) = times.as_deref_mut() {
        *t = RenderTimes::default();
    }
    if recreate {
        measure(times.as_deref_mut().map(|t| &mut t.texture_recreate_us), || create(state))?;
    }
    measure(times.as_deref_mut().map(|t| &mut t.texture_update_us), || update(state))?;
    measure(times.map(|t| &mut t.draw_present_us), || draw(state));
    Ok(())
}

impl CudaGlPresenter {
    pub fn new(
        video: &sdl2::VideoSubsystem,
        title: &str,
        win_w: u32,
        win_h: u32,
        fullscreen: bool,
    ) -> Result<Self> {
        Self::open(video, title, win_w, win_h, fullscreen, false)
    }

    fn open(
        video: &sdl2::VideoSubsystem,
        title: &str,
        win_w: u32,
        win_h: u32,
        fullscreen: bool,
        hidden: bool,
    ) -> Result<Self> {
        let cuda = CudaDriverApi::load()?;

        // The high-level SDL2 attribute setters panic on failure.
        use sdl2::sys::SDL_GLattr::*;
        for (attr, value) in [
            (SDL_GL_CONTEXT_PROFILE_MASK, sdl2::sys::SDL_GLprofile::SDL_GL_CONTEXT_PROFILE_CORE as i32),
            (SDL_GL_CONTEXT_MAJOR_VERSION, 3),
            (SDL_GL_CONTEXT_MINOR_VERSION, 3),
            (SDL_GL_DOUBLEBUFFER, 1),
            (SDL_GL_ACCELERATED_VISUAL, 1),
        ] {
            if unsafe { sdl2::sys::SDL_GL_SetAttribute(attr, value) } != 0 {
                bail!("set OpenGL attribute {}: {}", attr as u32, sdl2::get_error());
            }
        }

        let mut builder = video.window(title, win_w, win_h);
        builder.position_centered().resizable().allow_highdpi().opengl();
        if hidden {
            builder.hidden();
        }
        let mut window = builder.build().context("create SDL2 OpenGL window")?;
        if fullscreen {
            let _ = window.set_fullscreen(sdl2::video::FullscreenType::Desktop);
        }
        let gl_ctx = window
            .gl_create_context()
            .map_err(|e| anyhow!("create OpenGL context: {e}"))?;
        window
            .gl_make_current(&gl_ctx)
            .map_err(|e| anyhow!("make OpenGL context current: {e}"))?;
        if video.gl_set_swap_interval(sdl2::video::SwapInterval::Immediate).is_err() {
            let _ = video.gl_set_swap_interval(sdl2::video::SwapInterval::LateSwapTearing);
        }

        let gl = GlFns::load(video)?;
        let vendor = unsafe { gl_str(&gl, GL_VENDOR) };
        let renderer = unsafe { gl_str(&gl, GL_RENDERER) };
        let version = unsafe { gl_str(&gl, GL_VERSION) };
        if !gl_vendor_supports_cuda_interop(&vendor, &renderer) {
            bail!(
                "OpenGL context is not NVIDIA (vendor={vendor}, renderer={renderer}); CUDA-GL interop requires an NVIDIA GL context"
            );
        }
        info!(
            gl_vendor = %vendor,
            gl_renderer = %renderer,
            gl_version = %version,
            "initialized CUDA-GL zero-copy presenter"
        );

        let video_prog = link_program(&gl, VIDEO_VERT_SRC, VIDEO_FRAG_SRC)?;
        let cursor_prog = link_program(&gl, CURSOR_VERT_SRC, CURSOR_FRAG_SRC).map_err(|err| {
            unsafe { (gl.delete_program)(video_prog) };
            err
        })?;
        let mut vao = 0u32;
        let ring = Ring::new();
        let mut cursor_tex = 0u32;
        let mut hud_tex = 0u32;
        unsafe {
            (gl.gen_vertex_arrays)(1, &mut vao);
            (gl.bind_vertex_array)(vao);
            (gl.gen_textures)(1, &mut cursor_tex);
            (gl.gen_textures)(1, &mut hud_tex);
        }
        let u_mode = unsafe { (gl.get_uniform_location)(video_prog, c"u_mode".as_ptr()) };
        let u_full_range =
            unsafe { (gl.get_uniform_location)(video_prog, c"u_full_range".as_ptr()) };
        let u_cursor_rect =
            unsafe { (gl.get_uniform_location)(cursor_prog, c"u_rect".as_ptr()) };
        unsafe {
            (gl.use_program)(video_prog);
            (gl.uniform1i)((gl.get_uniform_location)(video_prog, c"u_tex0".as_ptr()), 0);
            (gl.uniform1i)((gl.get_uniform_location)(video_prog, c"u_tex1".as_ptr()), 1);
            (gl.uniform1i)((gl.get_uniform_location)(video_prog, c"u_tex2".as_ptr()), 2);
            (gl.use_program)(cursor_prog);
            (gl.uniform1i)(
                (gl.get_uniform_location)(cursor_prog, c"u_cursor_tex".as_ptr()),
                0,
            );
        }

        let presenter = Self {
            window,
            _gl_ctx: gl_ctx,
            gl,
            cuda,
            vao,
            video_prog,
            u_mode,
            u_full_range,
            cursor_prog,
            u_cursor_rect,
            ring,
            busy_since: None,
            cuda_ctx: ptr::null_mut(),
            tex_w: 0,
            tex_h: 0,
            tex_mode: None,
            tex_full_range: false,
            cursor_tex,
            cursor_shape_ver: 0,
            hud_tex,
            hud_ver: 0,
            hud_tex_w: 0,
            hud_tex_h: 0,
        };
        if vao == 0 || cursor_tex == 0 || hud_tex == 0 {
            bail!("OpenGL resource allocation failed");
        }
        Ok(presenter)
    }

    pub fn window(&self) -> &sdl2::video::Window {
        &self.window
    }

    pub fn window_mut(&mut self) -> &mut sdl2::video::Window {
        &mut self.window
    }

    // Cold path only. Keep all frame references (and their CUDA context)
    // through unregistration, including partial setup and failed copies.
    fn drain(&mut self, current: bool) -> Result<()> {
        if self.cuda_ctx.is_null() {
            return Ok(());
        }
        if current {
            unsafe { (self.gl.finish)() };
        }
        check_cu(unsafe { (self.cuda.ctx_push_current)(self.cuda_ctx) }, "cuCtxPushCurrent(drain)")?;
        let mut result = Ok(());
        for slot in &mut self.ring.slots {
            let pending = match &mut slot.flight {
                Flight::Uploading { source, mapped } => {
                    if *mapped {
                        let rc = unsafe {
                            (self.cuda.graphics_unmap_resources)(
                                slot.registered as u32, slot.resources.as_mut_ptr(), source.cuda_stream,
                            )
                        };
                        *mapped = rc != 0;
                        result = result.and(check_cu(rc, "cuGraphicsUnmapResources(drain)"));
                    }
                    Some(source.cuda_stream)
                }
                Flight::Drawing { source, .. } if !current => Some(source.cuda_stream),
                _ => None,
            };
            if let Some(stream) = pending {
                // An interrupted upload may have queued a prefix of the planes
                // without ever reaching GL. No GL fence covers that prefix.
                let rc = unsafe { (self.cuda.stream_synchronize)(stream) };
                result = result.and(check_cu(rc, "cuStreamSynchronize(drain)"));
            }
            for handle in &mut slot.resources[..slot.registered] {
                if !handle.is_null() {
                    let rc = unsafe { (self.cuda.graphics_unregister_resource)(*handle) };
                    if rc == 0 {
                        *handle = ptr::null_mut();
                    } else {
                        result = result.and(check_cu(rc, "cuGraphicsUnregisterResource"));
                    }
                }
            }
            if slot.resources.iter().all(|h| h.is_null()) {
                slot.registered = 0;
            }
        }
        let mut popped = ptr::null_mut();
        let pop = check_cu(unsafe { (self.cuda.ctx_pop_current)(&mut popped) }, "cuCtxPopCurrent(drain)");
        result.and(pop)?;
        self.cuda_ctx = ptr::null_mut();
        self.tex_mode = None;
        self.ring.release_completed();
        Ok(())
    }

    fn setup_texture_2d(
        gl: &GlFns,
        tex: u32,
        internal_fmt: i32,
        w: i32,
        h: i32,
        fmt: u32,
    ) {
        unsafe {
            (gl.bind_texture)(GL_TEXTURE_2D, tex);
            (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
            (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
            (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            (gl.tex_image_2d)(
                GL_TEXTURE_2D,
                0,
                internal_fmt,
                w,
                h,
                0,
                fmt,
                GL_UNSIGNED_BYTE,
                ptr::null(),
            );
        }
    }

    fn needs_surface(
        &self,
        w: u32,
        h: u32,
        mode: GlSurfaceMode,
        is_full_range: bool,
        cuda_ctx: Option<*mut c_void>,
    ) -> bool {
        self.tex_w != w
            || self.tex_h != h
            || self.tex_mode != Some(mode)
            || self.tex_full_range != is_full_range
            || (!self.cuda_ctx.is_null()) != cuda_ctx.is_some()
            || cuda_ctx.is_some_and(|ctx| self.cuda_ctx != ctx)
    }

    fn recreate_surface(
        &mut self,
        w: u32,
        h: u32,
        mode: GlSurfaceMode,
        is_full_range: bool,
        register_cuda_ctx: Option<*mut c_void>,
    ) -> Result<()> {
        self.drain(true)?;
        self.tex_mode = None;
        // Free unused planes as well (e.g. 4:4:4 -> NV12 or CUDA -> CPU).
        self.delete_planes();
        let mut plane_count = 0;
        let count = if register_cuda_ctx.is_some() { SLOT_COUNT } else { 1 };
        for slot in &mut self.ring.slots[..count] {
            unsafe { (self.gl.gen_textures)(3, slot.planes.as_mut_ptr()) };
            if slot.planes.contains(&0) {
                bail!("OpenGL video texture allocation failed");
            }
            plane_count = Self::allocate_planes(&self.gl, &slot.planes, w, h, mode)?;
        }

        if let Some(cuda_ctx) = register_cuda_ctx {
            let t0 = Instant::now();
            self.cuda_ctx = cuda_ctx;
            check_cu(
                unsafe { (self.cuda.ctx_push_current)(cuda_ctx) },
                "cuCtxPushCurrent",
            )?;
            let reg_res = (|| -> Result<()> {
                #[cfg(target_os = "windows")]
                self.cuda.check_gl_device()?;
                for slot in &mut self.ring.slots {
                    for i in 0..plane_count {
                        let mut res = ptr::null_mut();
                        check_cu(
                            unsafe {
                                (self.cuda.graphics_gl_register_image)(
                                    &mut res,
                                    slot.planes[i],
                                    GL_TEXTURE_2D,
                                    CU_GRAPHICS_REGISTER_FLAGS_WRITE_DISCARD,
                                )
                            },
                            "cuGraphicsGLRegisterImage",
                        )?;
                        slot.resources[i] = res;
                        slot.registered = i + 1;
                    }
                }
                Ok(())
            })();
            let mut popped = ptr::null_mut();
            let pop = check_cu(
                unsafe { (self.cuda.ctx_pop_current)(&mut popped) },
                "cuCtxPopCurrent",
            );
            if let Err(err) = reg_res.and(pop) {
                if let Err(cleanup) = self.drain(true) {
                    warn!(error = %cleanup, "partial CUDA registration cleanup failed");
                }
                return Err(err);
            }
            debug!(
                width = w,
                height = h,
                ?mode,
                planes = plane_count,
                reg_ms = t0.elapsed().as_secs_f64() * 1000.0,
                "registered OpenGL textures for CUDA zero-copy interop"
            );
        }

        self.tex_w = w;
        self.tex_h = h;
        self.tex_mode = Some(mode);
        self.tex_full_range = is_full_range;
        Ok(())
    }

    fn delete_planes(&mut self) {
        for slot in &mut self.ring.slots {
            if slot.registered == 0 {
                unsafe { (self.gl.delete_textures)(3, slot.planes.as_ptr()) };
                slot.planes = [0; 3];
            }
        }
    }

    fn allocate_planes(
        gl: &GlFns, planes: &[u32; 3], w: u32, h: u32, mode: GlSurfaceMode,
    ) -> Result<usize> {
        let iw = w as i32;
        let ih = h as i32;
        let plane_count = match mode {
            GlSurfaceMode::Yuv444p => {
                Self::setup_texture_2d(gl, planes[0], GL_R8 as i32, iw, ih, GL_RED);
                Self::setup_texture_2d(gl, planes[1], GL_R8 as i32, iw, ih, GL_RED);
                Self::setup_texture_2d(gl, planes[2], GL_R8 as i32, iw, ih, GL_RED);
                3usize
            }
            GlSurfaceMode::Nv12 => {
                Self::setup_texture_2d(gl, planes[0], GL_R8 as i32, iw, ih, GL_RED);
                Self::setup_texture_2d(
                    gl,
                    planes[1],
                    GL_RG8 as i32,
                    iw / 2,
                    ih / 2,
                    GL_RG,
                );
                2usize
            }
            GlSurfaceMode::I420 => {
                Self::setup_texture_2d(gl, planes[0], GL_R8 as i32, iw, ih, GL_RED);
                Self::setup_texture_2d(
                    gl,
                    planes[1],
                    GL_R8 as i32,
                    iw / 2,
                    ih / 2,
                    GL_RED,
                );
                Self::setup_texture_2d(
                    gl,
                    planes[2],
                    GL_R8 as i32,
                    iw / 2,
                    ih / 2,
                    GL_RED,
                );
                3usize
            }
            GlSurfaceMode::Bgra => {
                Self::setup_texture_2d(
                    gl,
                    planes[0],
                    GL_RGBA8 as i32,
                    iw,
                    ih,
                    GL_BGRA,
                );
                1usize
            }
        };
        unsafe {
            (gl.bind_texture)(GL_TEXTURE_2D, 0);
        }

        let gl_error = unsafe { (gl.get_error)() };
        if gl_error != 0 {
            bail!("OpenGL texture setup failed: {gl_error:#x}");
        }

        Ok(plane_count)
    }

    /// Offline benchmarks consume every frame. Only the interactive viewer
    /// can defer an upload and replace it with newer input while pumping SDL.
    pub fn present_cuda(
        &mut self,
        frame: &DecodedCudaFrame,
        hud_overlay: Option<&GlHudOverlay<'_>>,
        cursor_overlay: Option<&GlCursorOverlay<'_>>,
        mut times: Option<&mut RenderTimes>,
    ) -> Result<()> {
        while !self.try_present_cuda(frame, hud_overlay, cursor_overlay, times.as_deref_mut())? {
            std::thread::sleep(std::time::Duration::from_micros(100));
        }
        Ok(())
    }

    /// Returns false without changing the displayed texture if all slots are busy.
    pub fn try_present_cuda(
        &mut self,
        frame: &DecodedCudaFrame,
        hud_overlay: Option<&GlHudOverlay<'_>>,
        cursor_overlay: Option<&GlCursorOverlay<'_>>,
        mut times: Option<&mut RenderTimes>,
    ) -> Result<bool> {
        let mode = match frame.sw_pix_fmt {
            CudaSwPixFmt::Nv12 => GlSurfaceMode::Nv12,
            CudaSwPixFmt::Yuv444p => GlSurfaceMode::Yuv444p,
        };
        let (w, h, full, ctx) = (frame.width, frame.height, frame.is_full_range, Some(frame.cuda_ctx));
        if self.needs_surface(w, h, mode, full, ctx) {
            measure(times.as_deref_mut().map(|t| &mut t.texture_recreate_us),
                || self.recreate_surface(w, h, mode, full, ctx))?;
        }
        let start = times.is_some().then(Instant::now);
        let acquired = self.ring.try_begin(|| frame.clone(), |fence| {
            let poll = times.is_some().then(Instant::now);
            let status = unsafe { (self.gl.client_wait_sync)(fence.handle.as_ptr(), 0, 0) };
            if let (Some(t), Some(poll)) = (times.as_deref_mut(), poll) {
                t.fence_wait_us += poll.elapsed().as_micros() as u64;
            }
            match status {
                GL_ALREADY_SIGNALED | GL_CONDITION_SATISFIED => Ok(true),
                GL_TIMEOUT_EXPIRED => Ok(false),
                code => bail!("glClientWaitSync failed: {code:#x}"),
            }
        })?;
        if !acquired {
            if self.busy_since.get_or_insert_with(Instant::now).elapsed().as_secs() >= 1 {
                bail!("CUDA-GL upload ring stalled");
            }
            if let (Some(t), Some(start)) = (times, start) {
                t.busy_retries += 1;
                t.texture_update_us += start.elapsed().as_micros() as u64;
            }
            return Ok(false);
        };

        // Pin before the first driver call. On ANY error the slot stays
        // Uploading until drain, including failures after a partial copy.
        self.busy_since = None;
        self.copy_cuda_planes(times.as_deref_mut())?;
        if let (Some(t), Some(start)) = (times.as_deref_mut(), start) {
            t.texture_update_us += start.elapsed().as_micros() as u64;
        }
        let draw = times.is_some().then(Instant::now);
        self.draw_current_surface(hud_overlay, cursor_overlay);
        self.fence_current()?;
        if let (Some(t), Some(draw)) = (times.as_deref_mut(), draw) {
            t.draw_us = draw.elapsed().as_micros() as u64;
        }
        measure(times.as_deref_mut().map(|t| &mut t.swap_us), || self.window.gl_swap_window());
        if let (Some(t), Some(draw)) = (times, draw) {
            t.draw_present_us = draw.elapsed().as_micros() as u64;
        }
        Ok(true)
    }

    fn fence_current(&mut self) -> Result<()> {
        let handle = unsafe { (self.gl.fence_sync)(GL_SYNC_GPU_COMMANDS_COMPLETE, 0) };
        self.ring.submitted(Fence {
            handle: ptr::NonNull::new(handle).context("glFenceSync failed")?,
            delete: Some(self.gl.delete_sync),
        });
        Ok(())
    }

    fn copy_cuda_planes(&mut self, mut times: Option<&mut RenderTimes>) -> Result<()> {
        let slot = &mut self.ring.slots[self.ring.current];
        let count = slot.registered as u32;
        let Flight::Uploading { source: frame, mapped } = &mut slot.flight else {
            bail!("CUDA copy without a retained source");
        };
        check_cu(
            unsafe { (self.cuda.ctx_push_current)(frame.cuda_ctx) },
            "cuCtxPushCurrent",
        )?;
        let copy_res = (|| -> Result<()> {
            measure(times.as_deref_mut().map(|t| &mut t.map_us), || check_cu(
                unsafe {
                    (self.cuda.graphics_map_resources)(
                        count,
                        slot.resources.as_mut_ptr(),
                        frame.cuda_stream,
                    )
                },
                "cuGraphicsMapResources",
            ))?;
            *mapped = true;
            let inner = measure(times.as_deref_mut().map(|t| &mut t.copy_us), || -> Result<()> {
                let plane_dims: [(usize, usize); 3] = match frame.sw_pix_fmt {
                    CudaSwPixFmt::Yuv444p => [
                        (frame.width as usize, frame.height as usize),
                        (frame.width as usize, frame.height as usize),
                        (frame.width as usize, frame.height as usize),
                    ],
                    CudaSwPixFmt::Nv12 => [
                        (frame.width as usize, frame.height as usize),
                        (frame.width as usize, (frame.height as usize) / 2),
                        (0, 0),
                    ],
                };
                for i in 0..slot.registered {
                    let mut dst_arr = ptr::null_mut();
                    check_cu(
                        unsafe {
                            (self.cuda.graphics_subresource_get_mapped_array)(
                                &mut dst_arr,
                                slot.resources[i],
                                0,
                                0,
                            )
                        },
                        "cuGraphicsSubResourceGetMappedArray",
                    )?;
                    let (w_bytes, rows) = plane_dims[i];
                    let params = CudaMemcpy2d {
                        src_memory_type: CU_MEMORYTYPE_DEVICE,
                        src_device: frame.plane_ptrs[i],
                        src_pitch: frame.plane_pitches[i],
                        dst_memory_type: CU_MEMORYTYPE_ARRAY,
                        dst_array: dst_arr,
                        width_in_bytes: w_bytes,
                        height: rows,
                        ..Default::default()
                    };
                    check_cu(
                        unsafe { (self.cuda.memcpy_2d_async)(&params, frame.cuda_stream) },
                        "cuMemcpy2DAsync_v2",
                    )?;
                }
                Ok(())
            });
            let unmap_rc = measure(times.map(|t| &mut t.unmap_us), || unsafe {
                (self.cuda.graphics_unmap_resources)(
                    count,
                    slot.resources.as_mut_ptr(),
                    frame.cuda_stream,
                )
            });
            if unmap_rc == 0 {
                *mapped = false;
            }
            inner?;
            check_cu(unmap_rc, "cuGraphicsUnmapResources")
        })();
        let mut popped = ptr::null_mut();
        let pop = check_cu(
            unsafe { (self.cuda.ctx_pop_current)(&mut popped) },
            "cuCtxPopCurrent",
        );
        copy_res.and(pop)
    }

    pub fn present_cpu(
        &mut self,
        frame: &RawFrame,
        hud_overlay: Option<&GlHudOverlay<'_>>,
        cursor_overlay: Option<&GlCursorOverlay<'_>>,
        times: Option<&mut RenderTimes>,
    ) -> Result<()> {
        let mode = match frame.format {
            PixelFormat::Nv12 => GlSurfaceMode::Nv12,
            PixelFormat::I420 => GlSurfaceMode::I420,
            PixelFormat::Bgra => GlSurfaceMode::Bgra,
            other => bail!("CudaGlPresenter does not support CPU format {other:?}"),
        };
        let (w, h) = (frame.width, frame.height);
        let recreate = self.needs_surface(w, h, mode, false, None);
        present_stages(
            self, times, recreate,
            |gl| gl.recreate_surface(w, h, mode, false, None),
            |gl| gl.upload_cpu(frame, mode),
            |gl| {
                gl.draw_current_surface(hud_overlay, cursor_overlay);
                gl.window.gl_swap_window();
            },
        )
    }

    fn upload_cpu(&self, frame: &RawFrame, mode: GlSurfaceMode) -> Result<()> {
        let w = frame.width as i32;
        let h = frame.height as i32;
        unsafe {
            (self.gl.pixel_storei)(GL_UNPACK_ALIGNMENT, 1);
            match mode {
                GlSurfaceMode::Bgra => {
                    let row_px = (frame.stride / 4) as i32;
                    (self.gl.pixel_storei)(GL_UNPACK_ROW_LENGTH, row_px);
                    (self.gl.bind_texture)(GL_TEXTURE_2D, self.ring.slots[self.ring.current].planes[0]);
                    (self.gl.tex_sub_image_2d)(
                        GL_TEXTURE_2D,
                        0,
                        0,
                        0,
                        w,
                        h,
                        GL_BGRA,
                        GL_UNSIGNED_BYTE,
                        frame.data.as_ptr().cast(),
                    );
                    (self.gl.pixel_storei)(GL_UNPACK_ROW_LENGTH, 0);
                }
                GlSurfaceMode::Nv12 => {
                    let y_len = (frame.width as usize) * (frame.height as usize);
                    let uv_len = (frame.width as usize) * (frame.height as usize / 2);
                    if frame.data.len() < y_len + uv_len {
                        bail!("truncated NV12 frame");
                    }
                    (self.gl.bind_texture)(GL_TEXTURE_2D, self.ring.slots[self.ring.current].planes[0]);
                    (self.gl.tex_sub_image_2d)(
                        GL_TEXTURE_2D,
                        0,
                        0,
                        0,
                        w,
                        h,
                        GL_RED,
                        GL_UNSIGNED_BYTE,
                        frame.data.as_ptr().cast(),
                    );
                    (self.gl.bind_texture)(GL_TEXTURE_2D, self.ring.slots[self.ring.current].planes[1]);
                    (self.gl.tex_sub_image_2d)(
                        GL_TEXTURE_2D,
                        0,
                        0,
                        0,
                        w / 2,
                        h / 2,
                        GL_RG,
                        GL_UNSIGNED_BYTE,
                        frame.data.as_ptr().add(y_len).cast(),
                    );
                }
                GlSurfaceMode::I420 => {
                    let y_len = (frame.width as usize) * (frame.height as usize);
                    let uv_len = (frame.width as usize / 2) * (frame.height as usize / 2);
                    if frame.data.len() < y_len + 2 * uv_len {
                        bail!("truncated I420 frame");
                    }
                    let base = frame.data.as_ptr();
                    (self.gl.bind_texture)(GL_TEXTURE_2D, self.ring.slots[self.ring.current].planes[0]);
                    (self.gl.tex_sub_image_2d)(
                        GL_TEXTURE_2D,
                        0,
                        0,
                        0,
                        w,
                        h,
                        GL_RED,
                        GL_UNSIGNED_BYTE,
                        base.cast(),
                    );
                    (self.gl.bind_texture)(GL_TEXTURE_2D, self.ring.slots[self.ring.current].planes[1]);
                    (self.gl.tex_sub_image_2d)(
                        GL_TEXTURE_2D,
                        0,
                        0,
                        0,
                        w / 2,
                        h / 2,
                        GL_RED,
                        GL_UNSIGNED_BYTE,
                        base.add(y_len).cast(),
                    );
                    (self.gl.bind_texture)(GL_TEXTURE_2D, self.ring.slots[self.ring.current].planes[2]);
                    (self.gl.tex_sub_image_2d)(
                        GL_TEXTURE_2D,
                        0,
                        0,
                        0,
                        w / 2,
                        h / 2,
                        GL_RED,
                        GL_UNSIGNED_BYTE,
                        base.add(y_len + uv_len).cast(),
                    );
                }
                GlSurfaceMode::Yuv444p => bail!("planar YUV444 requires a CUDA frame"),
            }
            (self.gl.bind_texture)(GL_TEXTURE_2D, 0);
        }

        Ok(())
    }

    pub fn redraw_current_surface(
        &mut self,
        hud_overlay: Option<&GlHudOverlay<'_>>,
        cursor_overlay: Option<&GlCursorOverlay<'_>>,
    ) {
        if (self.tex_mode.is_none() || self.tex_w == 0 || self.tex_h == 0) && hud_overlay.is_none()
        {
            return;
        }
        self.draw_current_surface(hud_overlay, cursor_overlay);
        if !self.cuda_ctx.is_null() {
            if let Err(err) = self.fence_current() {
                // The previous fence cannot protect this extra draw.
                unsafe { (self.gl.finish)() };
                warn!(error = %err, "synchronously drained redraw after fence failure");
            }
        }
        self.window.gl_swap_window();
    }

    fn draw_current_surface(
        &mut self,
        hud_overlay: Option<&GlHudOverlay<'_>>,
        cursor_overlay: Option<&GlCursorOverlay<'_>>,
    ) {
        let has_video = self.tex_mode.is_some() && self.tex_w > 0 && self.tex_h > 0;
        if !has_video && hud_overlay.is_none() {
            return;
        }
        let (dw, dh) = self.window.drawable_size();
        let (vx, vy, vw, vh) = if has_video {
            compute_viewport_rect(dw, dh, self.tex_w, self.tex_h)
        } else {
            (0, 0, dw.max(1), dh.max(1))
        };

        unsafe {
            (self.gl.bind_vertex_array)(self.vao);
            (self.gl.viewport)(0, 0, dw as i32, dh as i32);
            (self.gl.clear_color)(0.0, 0.0, 0.0, 1.0);
            (self.gl.clear)(GL_COLOR_BUFFER_BIT);

            if let Some(mode) = self.tex_mode.filter(|_| has_video) {
                let gl_vy = dh as i32 - (vy + vh as i32);
                let u_mode_val = match mode {
                    GlSurfaceMode::Yuv444p | GlSurfaceMode::I420 => 0,
                    GlSurfaceMode::Nv12 => 1,
                    GlSurfaceMode::Bgra => 2,
                };
                let plane_count = match mode {
                    GlSurfaceMode::Yuv444p | GlSurfaceMode::I420 => 3,
                    GlSurfaceMode::Nv12 => 2,
                    GlSurfaceMode::Bgra => 1,
                };
                (self.gl.viewport)(vx, gl_vy, vw as i32, vh as i32);
                (self.gl.disable)(GL_BLEND);
                (self.gl.use_program)(self.video_prog);
                (self.gl.uniform1i)(self.u_mode, u_mode_val);
                (self.gl.uniform1i)(self.u_full_range, i32::from(self.tex_full_range));
                for i in 0..plane_count {
                    (self.gl.active_texture)(GL_TEXTURE0 + i as u32);
                    (self.gl.bind_texture)(GL_TEXTURE_2D, self.ring.slots[self.ring.current].planes[i]);
                }
                (self.gl.draw_arrays)(GL_TRIANGLES, 0, 3);
            }

            if let Some(hud) = hud_overlay {
                let needed = (hud.width as usize)
                    .saturating_mul(hud.height as usize)
                    .saturating_mul(4);
                if hud.width > 0 && hud.height > 0 && hud.rgba.len() >= needed {
                    (self.gl.active_texture)(GL_TEXTURE0);
                    (self.gl.bind_texture)(GL_TEXTURE_2D, self.hud_tex);
                    if self.hud_ver != hud.version {
                        (self.gl.pixel_storei)(GL_UNPACK_ALIGNMENT, 1);
                        (self.gl.pixel_storei)(GL_UNPACK_ROW_LENGTH, 0);
                        if self.hud_tex_w != hud.width || self.hud_tex_h != hud.height {
                            (self.gl.tex_parameteri)(
                                GL_TEXTURE_2D,
                                GL_TEXTURE_WRAP_S,
                                GL_CLAMP_TO_EDGE,
                            );
                            (self.gl.tex_parameteri)(
                                GL_TEXTURE_2D,
                                GL_TEXTURE_WRAP_T,
                                GL_CLAMP_TO_EDGE,
                            );
                            (self.gl.tex_image_2d)(
                                GL_TEXTURE_2D,
                                0,
                                GL_RGBA8 as i32,
                                hud.width as i32,
                                hud.height as i32,
                                0,
                                GL_RGBA,
                                GL_UNSIGNED_BYTE,
                                hud.rgba.as_ptr().cast(),
                            );
                            self.hud_tex_w = hud.width;
                            self.hud_tex_h = hud.height;
                        } else {
                            (self.gl.tex_sub_image_2d)(
                                GL_TEXTURE_2D,
                                0,
                                0,
                                0,
                                hud.width as i32,
                                hud.height as i32,
                                GL_RGBA,
                                GL_UNSIGNED_BYTE,
                                hud.rgba.as_ptr().cast(),
                            );
                        }
                        self.hud_ver = hud.version;
                    }
                    let (hx, hy, dst_w, dst_h) =
                        crate::osd::compute_osd_rect(dw, dh, hud.width, hud.height);
                    let filter = if dst_w == hud.width && dst_h == hud.height {
                        GL_NEAREST
                    } else {
                        GL_LINEAR
                    };
                    (self.gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, filter);
                    (self.gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, filter);
                    (self.gl.viewport)(0, 0, dw as i32, dh as i32);
                    let x0 = 2.0 * (hx as f32) / (dw.max(1) as f32) - 1.0;
                    let x1 = 2.0 * ((hx as f32) + (dst_w as f32)) / (dw.max(1) as f32) - 1.0;
                    let y0 = 1.0 - 2.0 * (hy as f32) / (dh.max(1) as f32);
                    let y1 = 1.0 - 2.0 * ((hy as f32) + (dst_h as f32)) / (dh.max(1) as f32);
                    (self.gl.enable)(GL_BLEND);
                    (self.gl.blend_func)(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA);
                    (self.gl.use_program)(self.cursor_prog);
                    (self.gl.uniform4f)(self.u_cursor_rect, x0, y0, x1, y1);
                    (self.gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
                    (self.gl.disable)(GL_BLEND);
                }
            }

            if let Some(ov) = cursor_overlay.filter(|_| has_video) {
                if self.cursor_shape_ver != ov.shape_version && ov.width > 0 && ov.height > 0 {
                    (self.gl.active_texture)(GL_TEXTURE0);
                    (self.gl.bind_texture)(GL_TEXTURE_2D, self.cursor_tex);
                    (self.gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
                    (self.gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
                    (self.gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                    (self.gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
                    (self.gl.pixel_storei)(GL_UNPACK_ALIGNMENT, 1);
                    (self.gl.tex_image_2d)(
                        GL_TEXTURE_2D,
                        0,
                        GL_RGBA8 as i32,
                        ov.width as i32,
                        ov.height as i32,
                        0,
                        GL_RGBA,
                        GL_UNSIGNED_BYTE,
                        ov.rgba.as_ptr().cast(),
                    );
                    self.cursor_shape_ver = ov.shape_version;
                }
                (self.gl.viewport)(0, 0, dw as i32, dh as i32);
                let dst = ov.position.cursor_rect(
                    (self.tex_w, self.tex_h),
                    (vx, vy, vw, vh),
                    (ov.width, ov.height),
                    (ov.hotspot_x, ov.hotspot_y),
                );
                let x0 = 2.0 * dst.left() as f32 / dw.max(1) as f32 - 1.0;
                let x1 = 2.0 * dst.right() as f32 / dw.max(1) as f32 - 1.0;
                let y0 = 1.0 - 2.0 * dst.top() as f32 / dh.max(1) as f32;
                let y1 = 1.0 - 2.0 * dst.bottom() as f32 / dh.max(1) as f32;

                (self.gl.enable)(GL_BLEND);
                (self.gl.blend_func)(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA);
                (self.gl.use_program)(self.cursor_prog);
                (self.gl.uniform4f)(self.u_cursor_rect, x0, y0, x1, y1);
                (self.gl.active_texture)(GL_TEXTURE0);
                (self.gl.bind_texture)(GL_TEXTURE_2D, self.cursor_tex);
                (self.gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
                (self.gl.disable)(GL_BLEND);
            }
            (self.gl.active_texture)(GL_TEXTURE0);
            (self.gl.bind_texture)(GL_TEXTURE_2D, 0);
        }
    }

    /// Reads only the center texel from a CUDA-resident frame (~5 us) for `bench-remote`
    /// Phase B patch detection without copying megabytes back to CPU.
    pub fn sample_cuda_center_rgb(&self, frame: &DecodedCudaFrame) -> Result<(u8, u8, u8)> {
        if frame.width < 2 || frame.height < 2 {
            bail!("frame too small to sample");
        }
        let cx = (frame.width / 2) as usize;
        let cy = (frame.height / 2) as usize;
        check_cu(
            unsafe { (self.cuda.ctx_push_current)(frame.cuda_ctx) },
            "cuCtxPushCurrent",
        )?;
        let res = (|| -> Result<(u8, u8, u8)> {
            let mut y_byte = 0u8;
            let y_ptr = frame.plane_ptrs[0] + (cy * frame.plane_pitches[0] + cx) as u64;
            check_cu(
                unsafe { (self.cuda.memcpy_dtoh)((&mut y_byte as *mut u8).cast(), y_ptr, 1) },
                "cuMemcpyDtoH_v2(Y)",
            )?;
            let (u_byte, v_byte) = match frame.sw_pix_fmt {
                CudaSwPixFmt::Yuv444p => {
                    let mut u = 0u8;
                    let mut v = 0u8;
                    let u_ptr = frame.plane_ptrs[1] + (cy * frame.plane_pitches[1] + cx) as u64;
                    let v_ptr = frame.plane_ptrs[2] + (cy * frame.plane_pitches[2] + cx) as u64;
                    check_cu(
                        unsafe { (self.cuda.memcpy_dtoh)((&mut u as *mut u8).cast(), u_ptr, 1) },
                        "cuMemcpyDtoH_v2(U)",
                    )?;
                    check_cu(
                        unsafe { (self.cuda.memcpy_dtoh)((&mut v as *mut u8).cast(), v_ptr, 1) },
                        "cuMemcpyDtoH_v2(V)",
                    )?;
                    (u, v)
                }
                CudaSwPixFmt::Nv12 => {
                    let mut uv = [0u8; 2];
                    let uv_ptr = frame.plane_ptrs[1]
                        + ((cy / 2) * frame.plane_pitches[1] + (cx & !1)) as u64;
                    check_cu(
                        unsafe { (self.cuda.memcpy_dtoh)(uv.as_mut_ptr().cast(), uv_ptr, 2) },
                        "cuMemcpyDtoH_v2(UV)",
                    )?;
                    (uv[0], uv[1])
                }
            };
            Ok(yuv_pixel_to_rgb(y_byte, u_byte, v_byte, frame.is_full_range))
        })();
        let mut popped = ptr::null_mut();
        check_cu(unsafe { (self.cuda.ctx_pop_current)(&mut popped) }, "cuCtxPopCurrent")?;
        res
    }
}

impl Drop for CudaGlPresenter {
    fn drop(&mut self) {
        let current = self.window.gl_make_current(&self._gl_ctx).is_ok();
        if !current {
            // The lost GL context owns its remaining syncs. Never delete a
            // foreign context's handles, even if CUDA cleanup also fails.
            for slot in &mut self.ring.slots {
                if let Flight::Drawing { fence, .. } = &mut slot.flight {
                    fence.delete = None;
                }
            }
        }
        if let Err(err) = self.drain(current) {
            warn!(error = %err, "retrying CUDA cleanup after driver error");
            if let Err(err) = self.drain(current) {
                warn!(error = %err, "failed to unregister CUDA textures during shutdown");
            }
        }
        if !current {
            // Do not issue GL deletes against a different context.
            return;
        }
        unsafe {
            (self.gl.delete_program)(self.video_prog);
            (self.gl.delete_program)(self.cursor_prog);
            self.delete_planes();
            (self.gl.delete_textures)(1, &self.cursor_tex);
            (self.gl.delete_textures)(1, &self.hud_tex);
            (self.gl.delete_vertex_arrays)(1, &self.vao);
        }
    }
}

pub fn yuv_pixel_to_rgb(y: u8, u: u8, v: u8, is_full_range: bool) -> (u8, u8, u8) {
    let d = u as i32 - 128;
    let e = v as i32 - 128;
    if is_full_range {
        let y_s = (y as i32) * 65536;
        let r = ((y_s + 91881 * e + 32768) >> 16).clamp(0, 255) as u8;
        let g = ((y_s - 22554 * d - 46802 * e + 32768) >> 16).clamp(0, 255) as u8;
        let b = ((y_s + 116130 * d + 32768) >> 16).clamp(0, 255) as u8;
        (r, g, b)
    } else {
        let y_s = (y as i32 - 16).max(0) * 76309;
        let r = ((y_s + 104597 * e + 32768) >> 16).clamp(0, 255) as u8;
        let g = ((y_s - 25675 * d - 53279 * e + 32768) >> 16).clamp(0, 255) as u8;
        let b = ((y_s + 132201 * d + 32768) >> 16).clamp(0, 255) as u8;
        (r, g, b)
    }
}

fn gl_vendor_supports_cuda_interop(vendor: &str, renderer: &str) -> bool {
    let lower_v = vendor.to_ascii_lowercase();
    let lower_r = renderer.to_ascii_lowercase();
    !lower_r.is_empty()
        && !lower_r.contains("llvmpipe")
        && !lower_r.contains("softpipe")
        && !lower_r.contains("swrast")
        && !lower_r.contains("gdi generic")
        && !lower_r.contains("swiftshader")
        && lower_v.starts_with("nvidia")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_rotation_busy_redraw_and_completion() -> Result<()> {
        use std::rc::Rc;
        let frames = Rc::new(());
        let fences = Rc::new(());
        let mut ring = Ring::new();
        for i in 0..SLOT_COUNT {
            assert!(ring.try_begin(|| frames.clone(), |_| Ok(false))?);
            assert_eq!(ring.current, i);
            ring.submitted((i, fences.clone()));
        }
        ring.submitted((9, fences.clone())); // overlay redraw replaces just the fence
        let mut polls = 0;
        assert!(!ring.try_begin(|| unreachable!(), |_| { polls += 1; Ok(false) })?);
        assert_eq!(polls, SLOT_COUNT);
        assert_eq!(ring.current, 2);
        assert!(ring.try_begin(|| unreachable!(), |_| bail!("wait failed")).is_err());
        assert_eq!(Rc::strong_count(&frames), 4);
        assert_eq!(Rc::strong_count(&fences), 4);
        // Slot 0 is busy, 1 is ready, 2 has a newer redraw fence.
        assert!(ring.try_begin(|| Rc::new(()), |(id, _)| Ok(*id == 1))?);
        assert_eq!(ring.current, 1);
        assert_eq!(Rc::strong_count(&frames), 3);
        assert_eq!(Rc::strong_count(&fences), 3);
        ring.submitted((10, fences.clone()));
        assert!(!ring.try_begin(|| unreachable!(), |(id, _)| Ok(*id == 2))?);
        ring.release_completed();
        assert_eq!(Rc::strong_count(&frames), 1);
        assert_eq!(Rc::strong_count(&fences), 1);
        assert!(ring.try_begin(|| frames.clone(), |_| unreachable!())?);
        assert_eq!(ring.current, 0);
        Ok(())
    }

    #[test]
    fn partial_upload_pins_source_until_cleanup() {
        use std::rc::Rc;
        let token = Rc::new(());
        let mut ring = Ring::new();
        assert!(ring.try_begin(|| token.clone(), |_| unreachable!()).unwrap());
        assert!(ring.try_begin(|| unreachable!(), |_| Ok(true)).is_err());
        assert_eq!(Rc::strong_count(&token), 2);
        ring.release_completed();
        assert_eq!(Rc::strong_count(&token), 1);
        assert!(ring.try_begin(|| token.clone(), |_| unreachable!()).unwrap());
        ring.submitted(token.clone());
        drop(ring);
        assert_eq!(Rc::strong_count(&token), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires NVIDIA GL, NVDEC and NVENC"]
    fn cuda_gl_async_hardware() -> Result<()> {
        use localdesk_core::{percentile_index, ScreenCapturer, SyntheticCapturer, VideoEncoder};
        use localdesk_media::{DecodedFrame, EncoderConfig, EncoderPreference, FfmpegH264Decoder, FfmpegH264Encoder};
        use localdesk_proto::ChromaFormat;

        let sdl = sdl2::init().map_err(anyhow::Error::msg)?;
        let video = sdl.video().map_err(anyhow::Error::msg)?;
        let mut gl = CudaGlPresenter::open(&video, "CUDA-GL test", 1920, 1080, false, true)?;
        eprintln!("GL renderer: {}", unsafe { gl_str(&gl.gl, GL_RENDERER) });
        let read: unsafe extern "system" fn(i32, i32, i32, i32, u32, u32, *mut c_void) =
            unsafe { load_gl_sym(&video, "glReadPixels")? };
        let rgba = [255u8; 16 * 16 * 4];
        let hud = GlHudOverlay { version: 1, width: 16, height: 16, rgba: &rgba };
        let cursor = GlCursorOverlay {
            shape_version: 1, width: 16, height: 16, rgba: &rgba, hotspot_x: 0, hotspot_y: 0,
            position: OverlayPosition::Reported(0.25, 0.25),
        };
        for (width, height, chroma) in [
            (1920, 1080, ChromaFormat::Yuv444),
            (1920, 1080, ChromaFormat::Yuv420),
            (1280, 720, ChromaFormat::Yuv444),
        ] {
            let mut cap = SyntheticCapturer::new(width, height);
            let mut enc = FfmpegH264Encoder::new(EncoderConfig {
                width, height, fps: 60, bitrate_kbps: 20_000, chroma,
                preference: EncoderPreference::HevcNvenc,
            })?;
            let mut dec = FfmpegH264Decoder::new_for_codec(enc.codec())?;
            let mut timings = Vec::new();
            let mut used = [false; SLOT_COUNT];
            for i in 0..144 {
                let mut raw = cap.next_frame()?.unwrap();
                // Cycle four distinct patches so a stale slot has a different color.
                let color = [[20, 20, 220, 255], [20, 220, 20, 255], [220, 20, 20, 255], [170; 4]][i % 4];
                for row in raw.data.chunks_exact_mut(width as usize * 4).skip(height as usize / 2 - 32).take(64) {
                    for pixel in row[width as usize * 2 - 128..][..256].chunks_exact_mut(4) {
                        pixel.copy_from_slice(&color);
                    }
                }
                let pkt = enc.encode(&raw, i == 0)?;
                let (frame, _) = dec.decode_frame_with_timestamps(&pkt, true)?;
                let DecodedFrame::Cuda(cu) = frame else { bail!("NVDEC unavailable") };
                let mut t = RenderTimes::default();
                gl.present_cuda(&cu, Some(&hud), Some(&cursor), Some(&mut t))?;
                used[gl.ring.current] = true;
                if i >= 24 {
                    assert_eq!(t.texture_recreate_us, 0);
                    timings.push(t);
                } else {
                    // Readback belongs to the validation phase only.
                    let expected = gl.sample_cuda_center_rgb(&cu)?;
                    gl.redraw_current_surface(Some(&hud), Some(&cursor));
                    gl.draw_current_surface(Some(&hud), Some(&cursor));
                    let (w, h) = gl.window.drawable_size();
                    let pixel_at = |x, y| {
                        let mut pixel = [0u8; 4];
                        unsafe { read(x, y, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, pixel.as_mut_ptr().cast()) };
                        assert_eq!(unsafe { (gl.gl.get_error)() }, 0);
                        pixel
                    };
                    let (hx, hy, _, _) = crate::osd::compute_osd_rect(w, h, hud.width, hud.height);
                    assert_eq!(pixel_at(hx + 4, h as i32 - hy - 4), [255; 4]);
                    assert_eq!(pixel_at((w / 4) as i32 + 4, (h * 3 / 4) as i32 - 4), [255; 4]);
                    let pixel = pixel_at((w / 2) as i32, (h / 2) as i32);
                    for (a, b) in pixel.into_iter().zip([expected.0, expected.1, expected.2]) {
                        assert!(a.abs_diff(b) <= 4, "frame {i}: {pixel:?} vs {expected:?}");
                    }
                }
            }
            assert!(used.iter().all(|&x| x));
            eprintln!("{width}x{height} {chroma:?} n={} retries={}", timings.len(),
                timings.iter().map(|t| t.busy_retries).sum::<u64>());
            let report = |name: &str, f: fn(&RenderTimes) -> u64| {
                let mut v: Vec<_> = timings.iter().map(f).collect();
                v.sort_unstable();
                eprintln!("{name} us P50/P95/P99/max {:?}", [0.50, 0.95, 0.99, 1.0].map(|q| v[percentile_index(v.len(), q)]));
            };
            report("map", |t| t.map_us);
            report("copy", |t| t.copy_us);
            report("unmap", |t| t.unmap_us);
            report("fence_wait", |t| t.fence_wait_us);
            report("draw", |t| t.draw_us);
            report("swap", |t| t.swap_us);
            report("UI", |t| t.texture_update_us + t.draw_present_us);
        }
        let Flight::Drawing { source, .. } = &gl.ring.slots[gl.ring.current].flight else {
            bail!("missing in-flight source");
        };
        let source = source.clone();
        gl.drain(true)?;
        assert!(gl.ring.slots.iter().all(|s| s.registered == 0 && matches!(s.flight, Flight::Idle)));
        // Intercept only the teardown under test. Forward to the actual
        // driver, counting successful releases after the presenter is gone.
        use std::sync::{OnceLock, atomic::{AtomicUsize, Ordering}};
        type Unregister = unsafe extern "system" fn(*mut c_void) -> i32;
        type Delete = unsafe extern "system" fn(*mut c_void);
        type SyncStream = unsafe extern "system" fn(*mut c_void) -> i32;
        static UNREGISTER: OnceLock<Unregister> = OnceLock::new();
        static DELETE: OnceLock<Delete> = OnceLock::new();
        static SYNC: OnceLock<SyncStream> = OnceLock::new();
        static RELEASED: AtomicUsize = AtomicUsize::new(0);
        static DELETED: AtomicUsize = AtomicUsize::new(0);
        static DRAINED: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "system" fn unregister(resource: *mut c_void) -> i32 {
            let rc = unsafe { UNREGISTER.get().unwrap()(resource) };
            if rc == 0 { RELEASED.fetch_add(1, Ordering::Relaxed); }
            rc
        }
        unsafe extern "system" fn delete(sync: *mut c_void) {
            unsafe { DELETE.get().unwrap()(sync) };
            DELETED.fetch_add(1, Ordering::Relaxed);
        }
        unsafe extern "system" fn synchronize(stream: *mut c_void) -> i32 {
            let rc = unsafe { SYNC.get().unwrap()(stream) };
            if rc == 0 { DRAINED.fetch_add(1, Ordering::Relaxed); }
            rc
        }
        UNREGISTER.set(gl.cuda.graphics_unregister_resource).unwrap();
        DELETE.set(gl.gl.delete_sync).unwrap();
        SYNC.set(gl.cuda.stream_synchronize).unwrap();
        gl.cuda.graphics_unregister_resource = unregister;
        gl.gl.delete_sync = delete;
        gl.cuda.stream_synchronize = synchronize;
        // Force a real post-copy failure. The SDL replacement drops the GL
        // presenter with two submitted slots and one unfenced upload.
        for _ in 0..2 {
            gl.present_cuda(&source, None, None, None)?;
        }
        assert_eq!(DRAINED.load(Ordering::Relaxed), 0);
        unsafe extern "system" fn no_fence(_: u32, _: u32) -> *mut c_void { ptr::null_mut() }
        gl.gl.fence_sync = no_fence;
        let mut display = crate::viewer::ViewerDisplay::CudaGl(gl);
        let seq = source.seq;
        let mut frame = DecodedFrame::Cuda(source);
        let prefer = std::sync::atomic::AtomicBool::new(true);
        let switched = display.present_gl_or_fallback(&mut frame, &prefer, |gl, frame| {
            let DecodedFrame::Cuda(cu) = frame else { unreachable!() };
            gl.present_cuda(cu, None, None, None)
        })?;
        assert!(switched.is_some());
        assert_eq!(RELEASED.load(Ordering::Relaxed), 3 * SLOT_COUNT);
        assert_eq!(DELETED.load(Ordering::Relaxed), 2);
        assert_eq!(DRAINED.load(Ordering::Relaxed), 1);
        eprintln!("SDL fallback: 9/9 registrations released, 2/2 fences deleted, 1 partial upload drained");
        assert!(!prefer.load(std::sync::atomic::Ordering::Acquire));
        assert!(matches!(frame, DecodedFrame::Cpu(_)));
        assert_eq!(frame.seq(), seq);
        Ok(())
    }

    #[test]
    fn gl_timings_separate_creation_upload_and_swap() -> Result<()> {
        let mut times = RenderTimes::default();
        let mut calls = Vec::new();
        let record = |v: &mut Vec<u8>, n| {
            v.push(n);
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        for recreate in [true, false] {
            present_stages(
                &mut calls, Some(&mut times), recreate,
                |v| { record(v, 1); Ok(()) },
                |v| { record(v, 2); Ok(()) },
                |v| record(v, 3),
            )?;
            assert_eq!(times.texture_recreate_us > 0, recreate);
            assert!(times.texture_update_us > 0);
            assert!(times.draw_present_us > 0);
        }
        assert_eq!(calls, [1, 2, 3, 2, 3]);
        Ok(())
    }

    #[test]
    fn gl_failed_registration_or_upload_never_swaps() {
        for fail_registration in [true, false] {
            let mut calls = Vec::new();
            let res = present_stages(
                &mut calls, None, true,
                |v| {
                    v.push(1);
                    if fail_registration { bail!("register"); }
                    Ok(())
                },
                |v| { v.push(2); bail!("map") },
                |v| v.push(3),
            );
            assert!(res.is_err());
            assert_eq!(calls.len(), if fail_registration { 1 } else { 2 });
        }
    }

    #[test]
    fn gl_device_guard_rejects_wrong_adapter_and_incomplete_lists() {
        assert!(gl_matches_decoder(1, 2, &[0, 1]));
        assert!(!gl_matches_decoder(1, 1, &[0, 1]));
        assert!(!gl_matches_decoder(0, 0, &[0]));
        assert!(!gl_matches_decoder(0, 2, &[0]));
        assert!(!gl_matches_decoder(-1, 1, &[-1]));
    }

    #[test]
    fn gl_vendor_guard_requires_hardware_nvidia_context() {
        assert!(gl_vendor_supports_cuda_interop(
            "NVIDIA Corporation",
            "NVIDIA GeForce RTX 2070/PCIe/SSE2"
        ));
        assert!(!gl_vendor_supports_cuda_interop(
            "Intel",
            "Mesa Intel(R) UHD Graphics"
        ));
        assert!(!gl_vendor_supports_cuda_interop("Mesa", "llvmpipe"));
        assert!(!gl_vendor_supports_cuda_interop("Microsoft", "GDI Generic"));
        assert!(!gl_vendor_supports_cuda_interop("NVIDIA Corporation", ""));
        assert!(!gl_vendor_supports_cuda_interop("NVIDIA Corporation", "llvmpipe"));
    }
}
