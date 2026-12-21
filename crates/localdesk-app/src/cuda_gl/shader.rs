//! GLSL 3.30 programs and the video-only scaling policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScaleFilterPref {
    Auto,
    Linear,
}

pub(super) fn parse_scale_filter_pref(val: Option<&str>) -> ScaleFilterPref {
    match val.unwrap_or_default().trim().to_ascii_lowercase().as_str() {
        "" | "auto" | "high" | "hq" | "bicubic" | "lanczos" => ScaleFilterPref::Auto,
        "linear" | "bilinear" | "off" => ScaleFilterPref::Linear,
        other => {
            tracing::warn!(
                value = other,
                "unknown LOCALDESK_VIEWER_SCALE_FILTER, using auto"
            );
            ScaleFilterPref::Auto
        }
    }
}

pub(super) fn effective_scale_filter(
    pref: ScaleFilterPref,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> i32 {
    i32::from(pref == ScaleFilterPref::Auto && (src_w, src_h) != (dst_w, dst_h))
}

pub(super) const VIDEO_VERT_SRC: &str = r#"#version 330 core
out vec2 v_uv;
void main() {
    vec2 pos = vec2((gl_VertexID == 1) ? 3.0 : -1.0, (gl_VertexID == 2) ? 3.0 : -1.0);
    v_uv = vec2(pos.x * 0.5 + 0.5, 0.5 - pos.y * 0.5);
    gl_Position = vec4(pos, 0.0, 1.0);
}
"#;

// Instantiate one GLSL body for R8, RG8 and BGRA without carrying unused channels.
macro_rules! plane_sampler {
    ($ty:literal, $name:literal, $channels:literal) => {
        concat!(
            "\n#define T ", $ty, "\n#define CHANNELS ", $channels, "\nT ", $name,
            r#"(sampler2D tex, Footprint f) {
    T a = texelFetch(tex, f.p1, 0).CHANNELS;
    T b = texelFetch(tex, ivec2(f.p2.x, f.p1.y), 0).CHANNELS;
    T c = texelFetch(tex, ivec2(f.p1.x, f.p2.y), 0).CHANNELS;
    T d = texelFetch(tex, f.p2, 0).CHANNELS;
    T lo = min(min(a, b), min(c, d));
    T hi = max(max(a, b), max(c, d));
    T result = a * f.center.x + b * f.center.y + c * f.center.z + d * f.center.w;
    result += texture(tex, vec2(f.uv12.x, f.uv0.y)).CHANNELS * f.edge.x
            + texture(tex, vec2(f.uv12.x, f.uv3.y)).CHANNELS * f.edge.y
            + texture(tex, vec2(f.uv0.x, f.uv12.y)).CHANNELS * f.edge.z
            + texture(tex, vec2(f.uv3.x, f.uv12.y)).CHANNELS * f.edge.w;
    result *= f.invSum;
    return clamp(result, lo, hi);
}
#undef CHANNELS
#undef T
"#
        )
    };
}

pub(super) const VIDEO_FRAG_SRC: &str = concat!(
    r#"#version 330 core
in vec2 v_uv;
out vec4 frag_color;
uniform sampler2D u_tex0;
uniform sampler2D u_tex1;
uniform sampler2D u_tex2;
uniform int u_mode;       // 0=Yuv444/I420, 1=Nv12, 2=Bgra
uniform int u_full_range; // 0=BT.601 limited, 1=BT.601 full

uniform int u_filter;

// Lanczos2: sinc(x) * sinc(x/2). Normalization cancels the common factor.
// At an integer center use the exact impulse instead of dividing by zero.
vec4 weights(float f) {
    if (f == 0.0) return vec4(0.0, 1.0, 0.0, 0.0);
    vec4 x = 3.14159265359 * vec4(1.0 + f, f, 1.0 - f, 2.0 - f);
    vec4 w = sin(x) * sin(0.5*x) / (x*x);
    return w / dot(w, vec4(1.0));
}

// Share coordinates and products across all planes of the same size.
struct Footprint {
    ivec2 p1, p2;
    vec2 uv0, uv12, uv3;
    vec4 center, edge;
    float invSum;
};

Footprint footprint(ivec2 size) {
    vec2 pos = v_uv * vec2(size) - 0.5;
    ivec2 base = ivec2(floor(pos));
    vec4 wx = weights(fract(pos.x));
    vec4 wy = weights(fract(pos.y));
    // Only the two positive inner taps can share a linear sample.
    vec2 w12 = vec2(wx.y + wx.z, wy.y + wy.z);
    vec2 off12 = vec2(wx.z, wy.z) / w12;
    vec2 tc = vec2(base) + 0.5;
    vec2 invSize = 1.0 / vec2(size);
    Footprint fp;
    // texelFetch bypasses CLAMP_TO_EDGE. Leave linear UVs unclamped.
    fp.p1 = clamp(base, ivec2(0), size - 1);
    fp.p2 = clamp(base + 1, ivec2(0), size - 1);
    fp.uv0 = (tc - 1.0) * invSize;
    fp.uv12 = (tc + off12) * invSize;
    fp.uv3 = (tc + 2.0) * invSize;
    fp.center = wx.yzyz * wy.yyzz;
    fp.edge = vec4(wy.xw, wx.xw) * w12.xxyy;
    // Renormalize after dropping the four outer corner products.
    fp.invSum = 1.0 / (1.0 - (wx.x + wx.w) * (wy.x + wy.w));
    return fp;
}
"#,
    plane_sampler!("float", "sampleR", "r"),
    plane_sampler!("vec2", "sampleRG", "rg"),
    plane_sampler!("vec3", "sampleRGB", "rgb"),
    r#"
void main() {
    float y_raw, u_raw, v_raw;
    if (u_filter == 0) {
        if (u_mode == 2) {
            frag_color = vec4(texture(u_tex0, v_uv).rgb, 1.0);
            return;
        }
        y_raw = texture(u_tex0, v_uv).r;
        vec2 uv = texture(u_tex1, v_uv).rg;
        u_raw = uv.x;
        v_raw = u_mode == 1 ? uv.y : texture(u_tex2, v_uv).r;
    } else {
        ivec2 size = textureSize(u_tex0, 0);
        Footprint fp = footprint(size);
        if (u_mode == 2) {
            frag_color = vec4(sampleRGB(u_tex0, fp), 1.0);
            return;
        }
        y_raw = sampleR(u_tex0, fp);
        ivec2 chroma = textureSize(u_tex1, 0);
        if (chroma != size) fp = footprint(chroma);
        if (u_mode == 1) {
            vec2 uv = sampleRG(u_tex1, fp);
            u_raw = uv.x;
            v_raw = uv.y;
        } else {
            u_raw = sampleR(u_tex1, fp);
            v_raw = sampleR(u_tex2, fp);
        }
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
"#
);

pub(super) const CURSOR_VERT_SRC: &str = r#"#version 330 core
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

pub(super) const CURSOR_FRAG_SRC: &str = r#"#version 330 core
in vec2 v_uv;
out vec4 frag_color;
uniform sampler2D u_cursor_tex;
void main() {
    frag_color = texture(u_cursor_tex, v_uv);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use ScaleFilterPref::{Auto, Linear};

    #[test]
    fn scale_filter_pref_parsing() {
        assert_eq!(parse_scale_filter_pref(None), Auto);
        for val in [
            "", "  ", "auto", " HIGH ", "HQ", "bicubic", "Lanczos", "unknown",
        ] {
            assert_eq!(parse_scale_filter_pref(Some(val)), Auto);
        }
        for val in ["linear", " BiLinear ", "OFF"] {
            assert_eq!(parse_scale_filter_pref(Some(val)), Linear);
        }
    }

    #[test]
    fn effective_scale_filter_forces_passthrough_on_one_to_one() {
        for (w, h) in [(1920, 1080), (1, 1), (1854, 1043)] {
            for pref in [Auto, Linear] {
                assert_eq!(effective_scale_filter(pref, w, h, w, h), 0);
                for (dw, dh) in [(w + 1, h), (w, h + 1), (2 * w, 2 * h), (w / 2, h / 2)] {
                    assert_eq!(
                        effective_scale_filter(pref, w, h, dw, dh),
                        i32::from(pref == Auto)
                    );
                }
            }
        }
    }

    // Mirror the signed, normalized Lanczos2 taps in VIDEO_FRAG_SRC.
    fn weights(f: f64) -> [f64; 4] {
        if f == 0.0 {
            return [0.0, 1.0, 0.0, 0.0];
        }
        let raw = [1.0 + f, f, 1.0 - f, 2.0 - f].map(|d| {
            let x = std::f64::consts::PI * d;
            x.sin() * (0.5 * x).sin() / (x * x)
        });
        let sum: f64 = raw.iter().sum();
        raw.map(|v| v / sum)
    }

    // Ideal GL_LINEAR on a pair of texels, before hardware quantization.
    fn pair(a: f64, b: f64, w: [f64; 4]) -> f64 {
        let off = w[2] / (w[1] + w[2]);
        a + off * (b - a)
    }

    fn cross(v: [[f64; 4]; 4], x: [f64; 4], y: [f64; 4]) -> (f64, f64) {
        let [a, b, c, d] = [v[1][1], v[1][2], v[2][1], v[2][2]];
        let center = (a * x[1] + b * x[2]) * y[1] + (c * x[1] + d * x[2]) * y[2];
        let rows = pair(v[0][1], v[0][2], x) * y[0] + pair(v[3][1], v[3][2], x) * y[3];
        let cols = pair(v[1][0], v[2][0], y) * x[0] + pair(v[1][3], v[2][3], y) * x[3];
        let sum = 1.0 - (x[0] + x[3]) * (y[0] + y[3]);
        let raw = (center + rows * (x[1] + x[2]) + cols * (y[1] + y[2])) / sum;
        (raw, raw.clamp(a.min(b).min(c).min(d), a.max(b).max(c).max(d)))
    }

    #[test]
    fn lanczos_weights_preserve_dc_and_integer_centers() {
        let impulse = weights(0.0);
        assert_eq!(impulse, [0.0, 1.0, 0.0, 0.0]);
        for i in 0..16 {
            let mut v = [[0.0; 4]; 4];
            v[i / 4][i % 4] = 1.0;
            let expected = v[1][1];
            assert_eq!(cross(v, impulse, impulse), (expected, expected));
        }
        let phases = (0..1024)
            .map(|i| weights(f64::from(i) / 1024.0))
            .collect::<Vec<_>>();
        for &x in &phases {
            assert!((x.iter().sum::<f64>() - 1.0).abs() < 1e-12);
            for &y in &phases {
                // Test before AR, which would hide any DC error.
                assert!((cross([[1.0; 4]; 4], x, y).0 - 1.0).abs() < 1e-12);
            }
        }
    }

    #[test]
    fn lanczos_linear_coordinates_match_clamped_fetches() {
        for size in [1, 2, 7, 2560] {
            let n = f64::from(size);
            // A ramp makes the linear sample equal to its clamped texel coordinate.
            let linear = |uv: f64| (uv * n - 0.5).clamp(0.0, n - 1.0);
            let fetch = |i: i32| f64::from(i.clamp(0, size - 1));
            for base in [-1, 0, size - 2, size - 1] {
                let tc = f64::from(base) + 0.5;
                assert_eq!(linear((tc - 1.0) / n), fetch(base - 1));
                assert_eq!(linear((tc + 2.0) / n), fetch(base + 2));
                for i in 0..1024 {
                    let w = weights(f64::from(i) / 1024.0);
                    let off = w[2] / (w[1] + w[2]);
                    assert!((0.0..=1.0).contains(&off));
                    let expected = pair(fetch(base), fetch(base + 1), w);
                    assert!((linear((tc + off) / n) - expected).abs() < 1e-12);
                }
            }
        }
    }

    #[test]
    fn lanczos_clamp_removes_halos_but_preserves_steeper_step() {
        let (low, high) = (32.0, 216.0);
        for i in 0..1024 {
            let y = weights(f64::from(i) / 1024.0);
            let sample = |row, f| cross([row; 4], weights(f), y);
            let (under, black) = sample([low, low, low, high], 0.5);
            let (over, white) = sample([low, high, high, high], 0.5);
            assert!(under < low && over > high);
            assert_eq!((black, white), (low, high));
            let step = [low, low, high, high];
            assert!(sample(step, 0.75).1 - sample(step, 0.25).1 > (high - low) * 0.5);
        }
    }
}
