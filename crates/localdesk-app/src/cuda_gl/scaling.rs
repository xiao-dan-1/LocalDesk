//! Hidden-window GL readbacks and timer queries. Never linked into the viewer.
use super::*;
use localdesk_core::{percentile_index, FineTextCapturer, ScreenCapturer, VideoEncoder};
use localdesk_media::{
    DecodedFrame, EncoderConfig, EncoderPreference, FfmpegH264Decoder, FfmpegH264Encoder,
};
use localdesk_proto::ChromaFormat;
use ScaleFilterPref::{Auto, Linear};

type Pixel = [u8; 4];

fn upload(p: &CudaGlPresenter, index: usize, fmt: u32, data: &[u8]) {
    let half = index > 0 && p.tex_mode != Some(GlSurfaceMode::Yuv444p);
    let (w, h) = (p.tex_w >> u32::from(half), p.tex_h >> u32::from(half));
    let channels = match fmt {
        GL_RED => 1,
        GL_RG => 2,
        _ => {
            assert_eq!(fmt, GL_BGRA);
            4
        }
    };
    assert_eq!(data.len(), (w * h * channels) as usize);
    let gl = &p.gl;
    unsafe {
        (gl.pixel_storei)(GL_UNPACK_ALIGNMENT, 1);
        (gl.pixel_storei)(GL_UNPACK_ROW_LENGTH, 0);
        (gl.bind_texture)(GL_TEXTURE_2D, p.ring.slots[p.ring.current].planes[index]);
        (gl.tex_sub_image_2d)(
            GL_TEXTURE_2D,
            0,
            0,
            0,
            w as i32,
            h as i32,
            fmt,
            GL_UNSIGNED_BYTE,
            data.as_ptr().cast(),
        );
        assert_eq!((gl.get_error)(), 0);
    }
}

fn readback(p: &mut CudaGlPresenter, pref: ScaleFilterPref) -> Result<Vec<Pixel>> {
    let read: unsafe extern "system" fn(i32, i32, i32, i32, u32, u32, *mut c_void) =
        unsafe { load_gl_sym(p.window.subsystem(), "glReadPixels")? };
    p.set_scale_filter(pref);
    p.draw_current_surface(None, None);
    let (dw, dh) = p.window.drawable_size();
    let (x, y, w, h) = compute_viewport_rect(dw, dh, p.tex_w, p.tex_h);
    let mut pixels = vec![[0; 4]; (w * h) as usize];
    unsafe {
        read(
            x,
            dh as i32 - y - h as i32,
            w as i32,
            h as i32,
            GL_RGBA,
            GL_UNSIGNED_BYTE,
            pixels.as_mut_ptr().cast(),
        );
        assert_eq!((p.gl.get_error)(), 0);
    }
    Ok(pixels)
}

// Use the 1px glyph ROI for Tenengrad, and measure peak contrast against
// the local background at each of the sixteen isolated horizontal hairlines.
fn metrics(pixels: &[Pixel], w: usize, h: usize, src: (u32, u32), dark: bool) -> (f64, f64) {
    let lum = |x: usize, y: usize| {
        let [r, g, b, _] = pixels[(h - 1 - y) * w + x];
        (299. * f64::from(r) + 587. * f64::from(g) + 114. * f64::from(b)) / 1000.
    };
    let x = |n: usize| (n + if dark { src.0 as usize / 2 } else { 0 }) * w / src.0 as usize;
    let y = |n: usize| n * h / src.1 as usize;
    let mut energy = 0.;
    let mut count = 0;
    for j in y(236)..y(392) {
        for i in x(36)..x(330) {
            let col = |u| lum(u, j - 1) + 2. * lum(u, j) + lum(u, j + 1);
            let row = |v| lum(i - 1, v) + 2. * lum(i, v) + lum(i + 1, v);
            energy += (col(i + 1) - col(i - 1)).powi(2) + (row(j + 1) - row(j - 1)).powi(2);
            count += 1;
        }
    }
    let mut contrast = 0.;
    for line in 0..16 {
        let j = y(40 + line * 10);
        let background = lum(x(100), j + 3);
        contrast += (j - 1..=j + 2)
            .map(|v| (lum(x(100), v) - background).abs())
            .fold(0., f64::max);
    }
    (energy / f64::from(count), contrast / 16.)
}

fn text(p: &mut CudaGlPresenter, sw: u32, sh: u32) -> Result<()> {
    let src = FineTextCapturer::new(sw, sh);
    let mut planes = [Vec::new(), Vec::new(), Vec::new()];
    for (i, px) in src.base_bgra().as_chunks::<4>().0.iter().enumerate() {
        let mut rgb = [px[2], px[1], px[0]];
        if i % sw as usize >= sw as usize / 2 {
            rgb = match rgb {
                [20, 24, 30] => [32; 3],
                [240, 235, 230] | [240, 240, 240] => [216; 3],
                _ => rgb,
            };
        }
        let [r, g, b] = rgb.map(f64::from);
        let l = 0.299 * r + 0.587 * g + 0.114 * b;
        let yuv = [l, 128. + (b - l) / 1.772, 128. + (r - l) / 1.402];
        for (plane, v) in planes.iter_mut().zip(yuv) {
            plane.push(v.round() as u8);
        }
    }
    p.recreate_surface(sw, sh, GlSurfaceMode::Yuv444p, true, None)?;
    for (i, plane) in planes.iter().enumerate() {
        upload(p, i, GL_RED, plane);
    }
    let linear = readback(p, Linear)?;
    let auto = readback(p, Auto)?;
    let (dw, dh) = p.window.drawable_size();
    let (_, _, w, h) = compute_viewport_rect(dw, dh, sw, sh);
    if dh == 1043 {
        assert_eq!((w, h), (1854, 1043));
    }
    if (sw, sh) == (w, h) {
        let diff = max_diff(&auto, &linear)?;
        eprintln!("identity {w}x{h} max_abs_diff={diff}");
        assert_eq!(diff, 0);
    } else {
        for dark in [false, true] {
            let score = |v: &[Pixel]| metrics(v, w as usize, h as usize, (sw, sh), dark);
            let (e, c) = score(&linear);
            let (a, b) = score(&auto);
            eprintln!(
                "text {sw}x{sh}->{w}x{h} dark={dark} energy={e:.3}->{a:.3} contrast={c:.3}->{b:.3} gain={:.2}%/{:.2}%",
                100.0 * (a/e - 1.0), 100.0 * (b/c - 1.0)
            );
            assert!(
                a > e && b > c,
                "scaled glyphs must beat linear for both metrics"
            );
        }
    }
    Ok(())
}

fn max_diff(a: &[Pixel], b: &[Pixel]) -> Result<u8> {
    assert_eq!(a.len(), b.len());
    a.as_flattened()
        .iter()
        .zip(b.as_flattened())
        .map(|(x, y)| x.abs_diff(*y))
        .max()
        .context("empty viewport")
}

fn ringing(p: &mut CudaGlPresenter) -> Result<()> {
    p.recreate_surface(2560, 1440, GlSurfaceMode::Bgra, true, None)?;
    for (bg, fg) in [(240u8, 32u8), (32, 216)] {
        let mut data = vec![[bg; 4]; 2560 * 1440];
        // Include all subpixel phases in both directions.
        for (j, row) in data
            .as_chunks_mut::<2560>()
            .0
            .iter_mut()
            .enumerate()
            .take(1201)
            .skip(241)
        {
            row[321 + (j / 240)..2239 - (j / 240)].fill([fg; 4]);
        }
        upload(p, 0, GL_BGRA, data.as_flattened());
        let pixels = readback(p, Auto)?;
        let rgb = pixels.iter().flat_map(|px| px[..3].iter().copied());
        let low = rgb.clone().min().context("empty RGB readback")?;
        let high = rgb.max().context("empty RGB readback")?;
        let under = bg.min(fg).saturating_sub(low);
        let over = high.saturating_sub(bg.max(fg));
        eprintln!("step {bg}->{fg} min={low} max={high} under={under} over={over}");
        assert_eq!((low, high), (bg.min(fg), bg.max(fg)));
    }
    Ok(())
}

fn formats(p: &mut CudaGlPresenter, w: u32, h: u32) -> Result<()> {
    let n = (w * h) as usize;
    for full in [false, true] {
        let mut nv = None;
        for mode in [
            GlSurfaceMode::Yuv444p,
            GlSurfaceMode::Nv12,
            GlSurfaceMode::I420,
            GlSurfaceMode::Bgra,
        ] {
            p.recreate_surface(w, h, mode, full, None)?;
            let (r, g, b) = yuv_pixel_to_rgb(123, 89, 167, full);
            match mode {
                GlSurfaceMode::Bgra => upload(p, 0, GL_BGRA, &[b, g, r, 255].repeat(n)),
                _ => {
                    upload(p, 0, GL_RED, &vec![123; n]);
                    if mode == GlSurfaceMode::Nv12 {
                        upload(p, 1, GL_RG, &[89, 167].repeat(n / 4));
                    } else {
                        let len = if mode == GlSurfaceMode::Yuv444p {
                            n
                        } else {
                            n / 4
                        };
                        upload(p, 1, GL_RED, &vec![89; len]);
                        upload(p, 2, GL_RED, &vec![167; len]);
                    }
                }
            }
            let pixels = readback(p, Auto)?;
            let diff = max_diff(&pixels, &vec![[r, g, b, 255]; pixels.len()])?;
            eprintln!("solid {w}x{h} {mode:?} full={full} max_abs_diff={diff}");
            assert!(diff <= 1);
            if matches!(mode, GlSurfaceMode::I420 | GlSurfaceMode::Nv12) {
                let u: Vec<_> = (0..n / 4)
                    .map(|i| {
                        if i % (w as usize / 2) < w as usize / 4 {
                            89u8
                        } else {
                            167
                        }
                    })
                    .collect();
                let v: Vec<_> = u.iter().rev().copied().collect();
                if mode == GlSurfaceMode::Nv12 {
                    let uv: Vec<_> = u.iter().zip(v).flat_map(|(&a, b)| [a, b]).collect();
                    upload(p, 1, GL_RG, &uv);
                    nv = Some(readback(p, Auto)?);
                } else {
                    upload(p, 1, GL_RED, &u);
                    upload(p, 2, GL_RED, &v);
                    let planar = readback(p, Auto)?;
                    let diff = max_diff(&planar, &nv.take().context("missing NV12 reference")?)?;
                    let split = planar[..1920].iter().position(|c| c[2] > c[0]);
                    eprintln!("chroma planar/interleaved diff={diff} split={split:?}");
                    assert!(diff <= 1);
                    assert_eq!(split, Some(960));
                }
            }
        }
    }
    Ok(())
}

fn percentiles(mut samples: Vec<u64>) -> [u64; 3] {
    samples.sort_unstable();
    [0.50, 0.95, 0.99].map(|q| samples[percentile_index(samples.len(), q)])
}

// Issue an independent batch on the same uploaded 4:4:4 surface. Read
// query results only after all draws, outside the asynchronous UI pass.
fn gpu_ns(p: &mut CudaGlPresenter) -> Result<[u64; 3]> {
    const ELAPSED: u32 = 0x88BF;
    const RESULT: u32 = 0x8866;
    let video = p.window.subsystem();
    unsafe {
        let gen: unsafe extern "system" fn(i32, *mut u32) = load_gl_sym(video, "glGenQueries")?;
        let begin: unsafe extern "system" fn(u32, u32) = load_gl_sym(video, "glBeginQuery")?;
        let end: unsafe extern "system" fn(u32) = load_gl_sym(video, "glEndQuery")?;
        let get: unsafe extern "system" fn(u32, u32, *mut u64) =
            load_gl_sym(video, "glGetQueryObjectui64v")?;
        let delete: unsafe extern "system" fn(i32, *const u32) =
            load_gl_sym(video, "glDeleteQueries")?;
        let mut ids = [0; 144];
        gen(ids.len() as i32, ids.as_mut_ptr());
        for &id in &ids {
            begin(ELAPSED, id);
            p.draw_current_surface(None, None);
            end(ELAPSED);
        }
        let mut ns = Vec::new();
        for &id in &ids[24..] {
            let mut n = 0;
            get(id, RESULT, &mut n);
            ns.push(n);
        }
        delete(ids.len() as i32, ids.as_ptr());
        assert_eq!((p.gl.get_error)(), 0);
        assert!(ns.iter().all(|&n| n > 0));
        Ok(percentiles(ns))
    }
}

fn benchmark(p: &mut CudaGlPresenter) -> Result<()> {
    let mut enc = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: 2560,
        height: 1440,
        fps: 60,
        bitrate_kbps: 20_000,
        chroma: ChromaFormat::Yuv444,
        preference: EncoderPreference::HevcNvenc,
    })?;
    let mut dec = FfmpegH264Decoder::new_for_codec(enc.codec())?;
    let mut linear_p95 = 0;
    for pref in [Linear, Auto] {
        let mut cap = FineTextCapturer::new(2560, 1440);
        p.set_scale_filter(pref);
        let mut ui = Vec::new();
        let mut retries = 0;
        for i in 0..144 {
            let raw = cap.next_frame()?.context("missing frame")?;
            let pkt = enc.encode(&raw, i == 0)?;
            let (frame, _) = dec.decode_frame_with_timestamps(&pkt, true)?;
            let DecodedFrame::Cuda(cu) = frame else {
                bail!("NVDEC required")
            };
            let mut t = RenderTimes::default();
            p.present_cuda(&cu, None, None, Some(&mut t))?;
            assert_eq!(p.tex_mode, Some(GlSurfaceMode::Yuv444p));
            if i >= 24 {
                assert_eq!(
                    t.draw_us,
                    t.draw_surface_us.saturating_add(t.fence_create_us)
                );
                retries += t.busy_retries;
                ui.push(t.texture_update_us + t.draw_present_us);
            }
        }
        let gpu = gpu_ns(p)?;
        let cpu = percentiles(ui);
        eprintln!("bench {pref:?} UI_us={cpu:?} GPU_ns={gpu:?} retries={retries}");
        assert_eq!(retries, 0);
        if pref == Linear {
            linear_p95 = cpu[1];
        } else {
            assert!(cpu[1] < linear_p95 + 200, "UI P95 overhead reached 200 us");
            assert!(gpu[1] <= 500_000, "GPU P95 exceeded 0.50 ms");
        }
    }
    Ok(())
}

pub(super) fn run() -> Result<()> {
    let sdl = sdl2::init().map_err(anyhow::Error::msg)?;
    let video = sdl.video().map_err(anyhow::Error::msg)?;
    let open = |h| CudaGlPresenter::open(&video, "Scaling test", 1920, h, false, true);
    {
        let mut p = open(1043)?;
        assert_eq!(p.window.drawable_size(), (1920, 1043));
        text(&mut p, 2560, 1440)?;
    }
    let mut p = open(1080)?;
    assert_eq!(p.window.drawable_size(), (1920, 1080));
    eprintln!("GL {} {}", unsafe { gl_str(&p.gl, GL_RENDERER) }, unsafe {
        gl_str(&p.gl, GL_VERSION)
    });
    text(&mut p, 1920, 1080)?;
    text(&mut p, 2560, 1440)?;
    text(&mut p, 1280, 720)?;
    ringing(&mut p)?;
    formats(&mut p, 1280, 720)?;
    formats(&mut p, 2560, 1440)?;
    benchmark(&mut p)
}
