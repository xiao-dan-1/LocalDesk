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

pub(super) const VIDEO_FRAG_SRC: &str = r#"#version 330 core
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

// One footprint for planes of equal size. Clamp taps explicitly because
// texelFetch bypasses the sampler's CLAMP_TO_EDGE addressing.
struct Footprint {
    ivec4 x, y;
    vec4 wx, wy;
};

Footprint footprint(ivec2 size) {
    vec2 pos = v_uv * vec2(size) - 0.5;
    vec2 f = fract(pos);
    ivec2 origin = ivec2(floor(pos));
    ivec4 offset = ivec4(-1, 0, 1, 2);
    return Footprint(clamp(origin.x + offset, 0, size.x - 1),
                     clamp(origin.y + offset, 0, size.y - 1),
                     weights(f.x), weights(f.y));
}

vec4 samplePlane(sampler2D tex, Footprint fp) {
    vec4 lo = vec4(1.0), hi = vec4(0.0);
    vec4 result = vec4(0.0);
    for (int j = 0; j < 4; ++j) {
        vec4 row = vec4(0.0);
        for (int i = 0; i < 4; ++i) {
            ivec2 p = ivec2(fp.x[i], fp.y[j]);
            vec4 v = texelFetch(tex, p, 0);
            row += fp.wx[i] * v;
            if (i >= 1 && i <= 2 && j >= 1 && j <= 2) {
                lo = min(lo, v);
                hi = max(hi, v);
            }
        }
        result += row * fp.wy[j];
    }
    // Limit ringing to the range of the central 2x2 neighborhood.
    return clamp(result, lo, hi);
}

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
        vec4 first = samplePlane(u_tex0, fp);
        if (u_mode == 2) {
            frag_color = vec4(first.rgb, 1.0);
            return;
        }
        y_raw = first.r;
        ivec2 chroma = textureSize(u_tex1, 0);
        if (chroma != size) fp = footprint(chroma);
        vec2 uv = samplePlane(u_tex1, fp).rg;
        u_raw = uv.x;
        v_raw = u_mode == 1 ? uv.y : samplePlane(u_tex2, fp).r;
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

    #[test]
    fn lanczos_weights_preserve_dc_and_integer_centers() {
        assert_eq!(weights(0.0), [0.0, 1.0, 0.0, 0.0]);
        for i in 0..1024 {
            let taps = weights(f64::from(i) / 1024.0);
            assert!((taps.iter().sum::<f64>() - 1.0).abs() < 1e-12);
        }
    }

    #[test]
    fn lanczos_clamp_removes_halos_but_preserves_steeper_step() {
        let low = 32.0_f64;
        let high = 240.0_f64;
        let sample = |v: [f64; 4], f| {
            let raw: f64 = weights(f).into_iter().zip(v).map(|(a, b)| a * b).sum();
            (raw, raw.clamp(v[1].min(v[2]), v[1].max(v[2])))
        };
        let (under, black) = sample([low, low, low, high], 0.5);
        let (over, white) = sample([low, high, high, high], 0.5);
        assert!(under < low && over > high);
        assert_eq!((black, white), (low, high));
        let step = [low, low, high, high];
        assert!(sample(step, 0.75).1 - sample(step, 0.25).1 > (high - low) * 0.5);
    }
}
