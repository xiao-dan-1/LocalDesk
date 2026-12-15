#![cfg(target_os = "linux")]

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::ptr;
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::RawFrame;
use localdesk_media::{CudaSwPixFmt, DecodedCudaFrame};
use localdesk_proto::PixelFormat;
use tracing::{debug, info};

use crate::viewer::compute_viewport_rect;

const RTLD_LAZY: c_int = 0x1;
const RTLD_LOCAL: c_int = 0x0;

extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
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
const GL_PACK_ALIGNMENT: u32 = 0x0D05;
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
    lib_handle: *mut c_void,
    ctx_push_current: unsafe extern "C" fn(*mut c_void) -> i32,
    ctx_pop_current: unsafe extern "C" fn(*mut *mut c_void) -> i32,
    graphics_gl_register_image: unsafe extern "C" fn(*mut *mut c_void, u32, u32, u32) -> i32,
    graphics_unregister_resource: unsafe extern "C" fn(*mut c_void) -> i32,
    graphics_map_resources: unsafe extern "C" fn(u32, *mut *mut c_void, *mut c_void) -> i32,
    graphics_unmap_resources: unsafe extern "C" fn(u32, *mut *mut c_void, *mut c_void) -> i32,
    graphics_subresource_get_mapped_array:
        unsafe extern "C" fn(*mut *mut c_void, *mut c_void, u32, u32) -> i32,
    memcpy_2d_async: unsafe extern "C" fn(*const CudaMemcpy2d, *mut c_void) -> i32,
    memcpy_dtoh: unsafe extern "C" fn(*mut c_void, u64, usize) -> i32,
    stream_synchronize: unsafe extern "C" fn(*mut c_void) -> i32,
}

impl Drop for CudaDriverApi {
    fn drop(&mut self) {
        if !self.lib_handle.is_null() {
            unsafe {
                let _ = dlclose(self.lib_handle);
            }
        }
    }
}

unsafe fn load_cuda_sym<T>(lib: *mut c_void, name: &CStr) -> Result<T> {
    let ptr = unsafe { dlsym(lib, name.as_ptr()) };
    if ptr.is_null() {
        bail!("missing symbol {} in libcuda.so.1", name.to_string_lossy());
    }
    Ok(unsafe { std::mem::transmute_copy(&ptr) })
}

impl CudaDriverApi {
    fn load() -> Result<Self> {
        let lib_handle = unsafe { dlopen(c"libcuda.so.1".as_ptr(), RTLD_LAZY | RTLD_LOCAL) };
        if lib_handle.is_null() {
            bail!("libcuda.so.1 unavailable");
        }
        let res = (|| unsafe {
            Ok(Self {
                lib_handle,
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
        })();
        if res.is_err() {
            unsafe {
                let _ = dlclose(lib_handle);
            }
        }
        res
    }
}

struct GlFns {
    viewport: unsafe extern "C" fn(i32, i32, i32, i32),
    clear_color: unsafe extern "C" fn(f32, f32, f32, f32),
    clear: unsafe extern "C" fn(u32),
    enable: unsafe extern "C" fn(u32),
    disable: unsafe extern "C" fn(u32),
    blend_func: unsafe extern "C" fn(u32, u32),
    get_string: unsafe extern "C" fn(u32) -> *const u8,
    pixel_storei: unsafe extern "C" fn(u32, i32),
    gen_textures: unsafe extern "C" fn(i32, *mut u32),
    delete_textures: unsafe extern "C" fn(i32, *const u32),
    bind_texture: unsafe extern "C" fn(u32, u32),
    tex_parameteri: unsafe extern "C" fn(u32, u32, i32),
    tex_image_2d: unsafe extern "C" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void),
    tex_sub_image_2d: unsafe extern "C" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void),
    get_tex_image: unsafe extern "C" fn(u32, i32, u32, u32, *mut c_void),
    active_texture: unsafe extern "C" fn(u32),
    draw_arrays: unsafe extern "C" fn(u32, i32, i32),
    gen_vertex_arrays: unsafe extern "C" fn(i32, *mut u32),
    delete_vertex_arrays: unsafe extern "C" fn(i32, *const u32),
    bind_vertex_array: unsafe extern "C" fn(u32),
    create_shader: unsafe extern "C" fn(u32) -> u32,
    shader_source: unsafe extern "C" fn(u32, i32, *const *const c_char, *const i32),
    compile_shader: unsafe extern "C" fn(u32),
    get_shaderiv: unsafe extern "C" fn(u32, u32, *mut i32),
    get_shader_info_log: unsafe extern "C" fn(u32, i32, *mut i32, *mut c_char),
    create_program: unsafe extern "C" fn() -> u32,
    attach_shader: unsafe extern "C" fn(u32, u32),
    link_program: unsafe extern "C" fn(u32),
    get_programiv: unsafe extern "C" fn(u32, u32, *mut i32),
    get_program_info_log: unsafe extern "C" fn(u32, i32, *mut i32, *mut c_char),
    delete_shader: unsafe extern "C" fn(u32),
    delete_program: unsafe extern "C" fn(u32),
    use_program: unsafe extern "C" fn(u32),
    get_uniform_location: unsafe extern "C" fn(u32, *const c_char) -> i32,
    uniform1i: unsafe extern "C" fn(i32, i32),
    uniform4f: unsafe extern "C" fn(i32, f32, f32, f32, f32),
}

unsafe fn load_gl_sym<T>(video: &sdl2::VideoSubsystem, name: &str) -> Result<T> {
    let ptr = video.gl_get_proc_address(name);
    if ptr.is_null() {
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
                pixel_storei: load_gl_sym(video, "glPixelStorei")?,
                gen_textures: load_gl_sym(video, "glGenTextures")?,
                delete_textures: load_gl_sym(video, "glDeleteTextures")?,
                bind_texture: load_gl_sym(video, "glBindTexture")?,
                tex_parameteri: load_gl_sym(video, "glTexParameteri")?,
                tex_image_2d: load_gl_sym(video, "glTexImage2D")?,
                tex_sub_image_2d: load_gl_sym(video, "glTexSubImage2D")?,
                get_tex_image: load_gl_sym(video, "glGetTexImage")?,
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
    CudaBgra,
}

pub struct GlCursorOverlay<'a> {
    pub shape_version: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub norm_x: f32,
    pub norm_y: f32,
}

pub struct GlHudOverlay<'a> {
    pub version: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
}

pub struct CudaGlPresenter {
    window: sdl2::video::Window,
    _gl_ctx: sdl2::video::GLContext,
    gl: GlFns,
    cuda: CudaDriverApi,
    vao: u32,
    video_prog: u32,
    u_mode: i32,
    u_full_range: i32,
    cursor_prog: u32,
    u_cursor_rect: i32,
    planes: [u32; 3],
    cuda_res: [*mut c_void; 3],
    cuda_res_count: usize,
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
uniform int u_mode;       // 0=Yuv444/I420, 1=Nv12, 2=Bgra, 3=CudaBgra (raw BGRA bytes in RGBA8)
uniform int u_full_range; // 0=BT.601 limited, 1=BT.601 full

void main() {
    if (u_mode == 2) {
        vec4 bgra = texture(u_tex0, v_uv);
        frag_color = vec4(bgra.rgb, 1.0);
        return;
    }
    if (u_mode == 3) {
        vec4 bgra = texture(u_tex0, v_uv);
        frag_color = vec4(bgra.bgr, 1.0);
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

impl CudaGlPresenter {
    pub fn new(
        video: &sdl2::VideoSubsystem,
        title: &str,
        win_w: u32,
        win_h: u32,
        fullscreen: bool,
    ) -> Result<Self> {
        Self::new_with_visibility(video, title, win_w, win_h, fullscreen, false)
    }

    pub fn new_hidden(
        video: &sdl2::VideoSubsystem,
        title: &str,
        win_w: u32,
        win_h: u32,
    ) -> Result<Self> {
        Self::new_with_visibility(video, title, win_w, win_h, false, true)
    }

    fn new_with_visibility(
        video: &sdl2::VideoSubsystem,
        title: &str,
        win_w: u32,
        win_h: u32,
        fullscreen: bool,
        hidden: bool,
    ) -> Result<Self> {
        let cuda = CudaDriverApi::load()?;

        let gl_attr = video.gl_attr();
        gl_attr.set_context_profile(sdl2::video::GLProfile::Core);
        gl_attr.set_context_version(3, 3);
        gl_attr.set_double_buffer(true);
        gl_attr.set_accelerated_visual(true);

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
                "OpenGL context is not NVIDIA (vendor={vendor}, renderer={renderer}); CUDA-GL interop requires an NVIDIA GL context (on Optimus laptops, run with __NV_PRIME_RENDER_OFFLOAD=1 __GLX_VENDOR_LIBRARY_NAME=nvidia)"
            );
        }
        info!(
            gl_vendor = %vendor,
            gl_renderer = %renderer,
            gl_version = %version,
            "initialized Linux CUDA-GL zero-copy presenter"
        );

        let mut vao = 0u32;
        let mut planes = [0u32; 3];
        let mut cursor_tex = 0u32;
        let mut hud_tex = 0u32;
        unsafe {
            (gl.gen_vertex_arrays)(1, &mut vao);
            (gl.bind_vertex_array)(vao);
            (gl.gen_textures)(3, planes.as_mut_ptr());
            (gl.gen_textures)(1, &mut cursor_tex);
            (gl.gen_textures)(1, &mut hud_tex);
        }
        let video_prog = link_program(&gl, VIDEO_VERT_SRC, VIDEO_FRAG_SRC)?;
        let cursor_prog = match link_program(&gl, CURSOR_VERT_SRC, CURSOR_FRAG_SRC) {
            Ok(p) => p,
            Err(err) => {
                unsafe {
                    (gl.delete_program)(video_prog);
                    (gl.delete_textures)(3, planes.as_ptr());
                    (gl.delete_textures)(1, &cursor_tex);
                    (gl.delete_textures)(1, &hud_tex);
                    (gl.delete_vertex_arrays)(1, &vao);
                }
                return Err(err);
            }
        };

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

        Ok(Self {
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
            planes,
            cuda_res: [ptr::null_mut(); 3],
            cuda_res_count: 0,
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
        })
    }

    pub fn window(&self) -> &sdl2::video::Window {
        &self.window
    }

    pub fn window_mut(&mut self) -> &mut sdl2::video::Window {
        &mut self.window
    }

    fn unregister_cuda_resources(&mut self) {
        if self.cuda_res_count == 0 {
            return;
        }
        let pushed = !self.cuda_ctx.is_null()
            && unsafe { (self.cuda.ctx_push_current)(self.cuda_ctx) } == 0;
        for slot in &mut self.cuda_res[..self.cuda_res_count] {
            if !slot.is_null() {
                unsafe {
                    let _ = (self.cuda.graphics_unregister_resource)(*slot);
                }
                *slot = ptr::null_mut();
            }
        }
        self.cuda_res_count = 0;
        if pushed {
            let mut popped = ptr::null_mut();
            unsafe {
                let _ = (self.cuda.ctx_pop_current)(&mut popped);
            }
        }
    }

    pub fn detach_cuda(&mut self) {
        self.unregister_cuda_resources();
        self.cuda_ctx = ptr::null_mut();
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

    fn ensure_surface(
        &mut self,
        w: u32,
        h: u32,
        mode: GlSurfaceMode,
        is_full_range: bool,
        register_cuda_ctx: Option<*mut c_void>,
    ) -> Result<()> {
        let want_cuda = register_cuda_ctx.is_some();
        let has_cuda = self.cuda_res_count > 0;
        if self.tex_w == w
            && self.tex_h == h
            && self.tex_mode == Some(mode)
            && self.tex_full_range == is_full_range
            && has_cuda == want_cuda
            && self.cuda_ctx == register_cuda_ctx.unwrap_or(ptr::null_mut())
        {
            return Ok(());
        }

        self.unregister_cuda_resources();

        let iw = w as i32;
        let ih = h as i32;
        let plane_count = match mode {
            GlSurfaceMode::Yuv444p => {
                Self::setup_texture_2d(&self.gl, self.planes[0], GL_R8 as i32, iw, ih, GL_RED);
                Self::setup_texture_2d(&self.gl, self.planes[1], GL_R8 as i32, iw, ih, GL_RED);
                Self::setup_texture_2d(&self.gl, self.planes[2], GL_R8 as i32, iw, ih, GL_RED);
                3usize
            }
            GlSurfaceMode::Nv12 => {
                Self::setup_texture_2d(&self.gl, self.planes[0], GL_R8 as i32, iw, ih, GL_RED);
                Self::setup_texture_2d(
                    &self.gl,
                    self.planes[1],
                    GL_RG8 as i32,
                    iw / 2,
                    ih / 2,
                    GL_RG,
                );
                2usize
            }
            GlSurfaceMode::I420 => {
                Self::setup_texture_2d(&self.gl, self.planes[0], GL_R8 as i32, iw, ih, GL_RED);
                Self::setup_texture_2d(
                    &self.gl,
                    self.planes[1],
                    GL_R8 as i32,
                    iw / 2,
                    ih / 2,
                    GL_RED,
                );
                Self::setup_texture_2d(
                    &self.gl,
                    self.planes[2],
                    GL_R8 as i32,
                    iw / 2,
                    ih / 2,
                    GL_RED,
                );
                3usize
            }
            GlSurfaceMode::Bgra | GlSurfaceMode::CudaBgra => {
                Self::setup_texture_2d(
                    &self.gl,
                    self.planes[0],
                    GL_RGBA8 as i32,
                    iw,
                    ih,
                    if mode == GlSurfaceMode::CudaBgra {
                        GL_RGBA
                    } else {
                        GL_BGRA
                    },
                );
                1usize
            }
        };
        unsafe {
            (self.gl.bind_texture)(GL_TEXTURE_2D, 0);
        }

        if let Some(cuda_ctx) = register_cuda_ctx {
            let t0 = Instant::now();
            self.cuda_ctx = cuda_ctx;
            check_cu(
                unsafe { (self.cuda.ctx_push_current)(cuda_ctx) },
                "cuCtxPushCurrent",
            )?;
            let reg_res = (|| -> Result<()> {
                for i in 0..plane_count {
                    let mut res = ptr::null_mut();
                    check_cu(
                        unsafe {
                            (self.cuda.graphics_gl_register_image)(
                                &mut res,
                                self.planes[i],
                                GL_TEXTURE_2D,
                                CU_GRAPHICS_REGISTER_FLAGS_WRITE_DISCARD,
                            )
                        },
                        "cuGraphicsGLRegisterImage",
                    )?;
                    self.cuda_res[i] = res;
                    self.cuda_res_count = i + 1;
                }
                Ok(())
            })();
            let mut popped = ptr::null_mut();
            unsafe {
                let _ = (self.cuda.ctx_pop_current)(&mut popped);
            }
            if let Err(err) = reg_res {
                self.unregister_cuda_resources();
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

    pub fn present_cuda(
        &mut self,
        frame: &DecodedCudaFrame,
        hud_overlay: Option<&GlHudOverlay<'_>>,
        cursor_overlay: Option<&GlCursorOverlay<'_>>,
    ) -> Result<()> {
        let mode = match frame.sw_pix_fmt {
            CudaSwPixFmt::Nv12 => GlSurfaceMode::Nv12,
            CudaSwPixFmt::Yuv444p => GlSurfaceMode::Yuv444p,
        };
        self.ensure_surface(
            frame.width,
            frame.height,
            mode,
            frame.is_full_range,
            Some(frame.cuda_ctx),
        )?;

        let count = self.cuda_res_count as u32;
        check_cu(
            unsafe { (self.cuda.ctx_push_current)(frame.cuda_ctx) },
            "cuCtxPushCurrent",
        )?;
        let copy_res = (|| -> Result<()> {
            check_cu(
                unsafe {
                    (self.cuda.graphics_map_resources)(
                        count,
                        self.cuda_res.as_mut_ptr(),
                        frame.cuda_stream,
                    )
                },
                "cuGraphicsMapResources",
            )?;
            let inner = (|| -> Result<()> {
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
                for i in 0..self.cuda_res_count {
                    let mut dst_arr = ptr::null_mut();
                    check_cu(
                        unsafe {
                            (self.cuda.graphics_subresource_get_mapped_array)(
                                &mut dst_arr,
                                self.cuda_res[i],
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
            })();
            let unmap_rc = unsafe {
                (self.cuda.graphics_unmap_resources)(
                    count,
                    self.cuda_res.as_mut_ptr(),
                    frame.cuda_stream,
                )
            };
            inner?;
            check_cu(unmap_rc, "cuGraphicsUnmapResources")?;
            check_cu(
                unsafe { (self.cuda.stream_synchronize)(frame.cuda_stream) },
                "cuStreamSynchronize",
            )?;
            Ok(())
        })();
        let mut popped = ptr::null_mut();
        unsafe {
            let _ = (self.cuda.ctx_pop_current)(&mut popped);
        }
        copy_res?;

        self.draw_current_surface(hud_overlay, cursor_overlay);
        Ok(())
    }

    pub fn present_cuda_bgra(
        &mut self,
        width: u32,
        height: u32,
        cuda_ctx: *mut c_void,
        cuda_stream: *mut c_void,
        d_bgra_ptr: u64,
        pitch_bytes: usize,
        hud_overlay: Option<&GlHudOverlay<'_>>,
        cursor_overlay: Option<&GlCursorOverlay<'_>>,
    ) -> Result<()> {
        self.ensure_surface(width, height, GlSurfaceMode::CudaBgra, false, Some(cuda_ctx))?;

        check_cu(
            unsafe { (self.cuda.ctx_push_current)(cuda_ctx) },
            "cuCtxPushCurrent",
        )?;
        let copy_res = (|| -> Result<()> {
            check_cu(
                unsafe {
                    (self.cuda.graphics_map_resources)(
                        1,
                        self.cuda_res.as_mut_ptr(),
                        cuda_stream,
                    )
                },
                "cuGraphicsMapResources",
            )?;
            let inner = (|| -> Result<()> {
                let mut dst_arr = ptr::null_mut();
                check_cu(
                    unsafe {
                        (self.cuda.graphics_subresource_get_mapped_array)(
                            &mut dst_arr,
                            self.cuda_res[0],
                            0,
                            0,
                        )
                    },
                    "cuGraphicsSubResourceGetMappedArray",
                )?;
                let params = CudaMemcpy2d {
                    src_memory_type: CU_MEMORYTYPE_DEVICE,
                    src_device: d_bgra_ptr,
                    src_pitch: pitch_bytes,
                    dst_memory_type: CU_MEMORYTYPE_ARRAY,
                    dst_array: dst_arr,
                    width_in_bytes: (width as usize) * 4,
                    height: height as usize,
                    ..Default::default()
                };
                check_cu(
                    unsafe { (self.cuda.memcpy_2d_async)(&params, cuda_stream) },
                    "cuMemcpy2DAsync_v2(BGRA->GL)",
                )?;
                Ok(())
            })();
            let unmap_rc = unsafe {
                (self.cuda.graphics_unmap_resources)(
                    1,
                    self.cuda_res.as_mut_ptr(),
                    cuda_stream,
                )
            };
            inner?;
            check_cu(unmap_rc, "cuGraphicsUnmapResources")?;
            check_cu(
                unsafe { (self.cuda.stream_synchronize)(cuda_stream) },
                "cuStreamSynchronize",
            )?;
            Ok(())
        })();
        let mut popped = ptr::null_mut();
        unsafe {
            let _ = (self.cuda.ctx_pop_current)(&mut popped);
        }
        copy_res?;

        self.draw_current_surface(hud_overlay, cursor_overlay);
        Ok(())
    }

    /// Reads back the raw bytes stored in OpenGL texture `planes[0]` (for offline verification).
    pub fn readback_plane0_bgra(&self) -> Result<(u32, u32, Vec<u8>)> {
        if self.tex_w == 0 || self.tex_h == 0 || self.tex_mode != Some(GlSurfaceMode::CudaBgra) {
            bail!("readback_plane0_bgra requires active CudaBgra surface");
        }
        let mut out = vec![0u8; (self.tex_w as usize) * (self.tex_h as usize) * 4];
        unsafe {
            (self.gl.pixel_storei)(GL_PACK_ALIGNMENT, 1);
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.planes[0]);
            (self.gl.get_tex_image)(
                GL_TEXTURE_2D,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                out.as_mut_ptr().cast(),
            );
            (self.gl.bind_texture)(GL_TEXTURE_2D, 0);
        }
        Ok((self.tex_w, self.tex_h, out))
    }

    pub fn present_cpu(
        &mut self,
        frame: &RawFrame,
        hud_overlay: Option<&GlHudOverlay<'_>>,
        cursor_overlay: Option<&GlCursorOverlay<'_>>,
    ) -> Result<()> {
        let mode = match frame.format {
            PixelFormat::Nv12 => GlSurfaceMode::Nv12,
            PixelFormat::I420 => GlSurfaceMode::I420,
            PixelFormat::Bgra => GlSurfaceMode::Bgra,
            other => bail!("CudaGlPresenter does not support CPU format {other:?}"),
        };
        let is_full_range = false;
        self.ensure_surface(frame.width, frame.height, mode, is_full_range, None)?;

        let w = frame.width as i32;
        let h = frame.height as i32;
        unsafe {
            (self.gl.pixel_storei)(GL_UNPACK_ALIGNMENT, 1);
            match mode {
                GlSurfaceMode::Bgra => {
                    let row_px = (frame.stride / 4) as i32;
                    (self.gl.pixel_storei)(GL_UNPACK_ROW_LENGTH, row_px);
                    (self.gl.bind_texture)(GL_TEXTURE_2D, self.planes[0]);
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
                    (self.gl.bind_texture)(GL_TEXTURE_2D, self.planes[0]);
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
                    (self.gl.bind_texture)(GL_TEXTURE_2D, self.planes[1]);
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
                    (self.gl.bind_texture)(GL_TEXTURE_2D, self.planes[0]);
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
                    (self.gl.bind_texture)(GL_TEXTURE_2D, self.planes[1]);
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
                    (self.gl.bind_texture)(GL_TEXTURE_2D, self.planes[2]);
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
                GlSurfaceMode::Yuv444p | GlSurfaceMode::CudaBgra => unreachable!(),
            }
            (self.gl.bind_texture)(GL_TEXTURE_2D, 0);
        }

        self.draw_current_surface(hud_overlay, cursor_overlay);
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
                    GlSurfaceMode::CudaBgra => 3,
                };
                let plane_count = match mode {
                    GlSurfaceMode::Yuv444p | GlSurfaceMode::I420 => 3,
                    GlSurfaceMode::Nv12 => 2,
                    GlSurfaceMode::Bgra | GlSurfaceMode::CudaBgra => 1,
                };
                (self.gl.viewport)(vx, gl_vy, vw as i32, vh as i32);
                (self.gl.disable)(GL_BLEND);
                (self.gl.use_program)(self.video_prog);
                (self.gl.uniform1i)(self.u_mode, u_mode_val);
                (self.gl.uniform1i)(self.u_full_range, i32::from(self.tex_full_range));
                for i in 0..plane_count {
                    (self.gl.active_texture)(GL_TEXTURE0 + i as u32);
                    (self.gl.bind_texture)(GL_TEXTURE_2D, self.planes[i]);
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
                let scale_x = vw as f32 / self.tex_w.max(1) as f32;
                let scale_y = vh as f32 / self.tex_h.max(1) as f32;
                let dst_w = (ov.width as f32 * scale_x).max(1.0);
                let dst_h = (ov.height as f32 * scale_y).max(1.0);
                let hx = ov.hotspot_x as f32 * scale_x;
                let hy = ov.hotspot_y as f32 * scale_y;
                let cx = vx as f32 + ov.norm_x.clamp(0.0, 1.0) * (vw.saturating_sub(1) as f32);
                let cy = vy as f32 + ov.norm_y.clamp(0.0, 1.0) * (vh.saturating_sub(1) as f32);
                let x0 = 2.0 * (cx - hx) / (dw.max(1) as f32) - 1.0;
                let x1 = 2.0 * (cx - hx + dst_w) / (dw.max(1) as f32) - 1.0;
                let y0 = 1.0 - 2.0 * (cy - hy) / (dh.max(1) as f32);
                let y1 = 1.0 - 2.0 * (cy - hy + dst_h) / (dh.max(1) as f32);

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
        self.window.gl_swap_window();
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
        unsafe {
            let _ = (self.cuda.ctx_pop_current)(&mut popped);
        }
        res
    }
}

impl Drop for CudaGlPresenter {
    fn drop(&mut self) {
        let _ = self.window.gl_make_current(&self._gl_ctx);
        self.unregister_cuda_resources();
        unsafe {
            (self.gl.delete_program)(self.video_prog);
            (self.gl.delete_program)(self.cursor_prog);
            (self.gl.delete_textures)(3, self.planes.as_ptr());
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
    !lower_r.contains("llvmpipe")
        && !lower_r.contains("softpipe")
        && !lower_r.contains("swrast")
        && lower_v.contains("nvidia")
}

#[cfg(test)]
mod tests {
    use super::gl_vendor_supports_cuda_interop;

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
        assert!(!gl_vendor_supports_cuda_interop("NVIDIA Corporation", "llvmpipe"));
    }
}
