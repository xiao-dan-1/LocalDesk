//! The C1 palette and dimensions shared by layout, widget styles and their tests.
use iced::{font::Weight, Color, Font, Theme};

pub const CAPTION: u32 = 12;
pub const BODY: u32 = 13;
pub const SECTION: u32 = 15;
pub const TITLE: u32 = 17;
pub const DISPLAY: u32 = 23;
pub const DISPLAY_COMPACT: u32 = 19;

pub const XS: u32 = 4;
pub const SM: u32 = 8;
pub const MD: u32 = 12;
pub const LG: u32 = 16;
pub const XL: u32 = 24;
pub const CARD: f32 = 16.;
pub const CONTROL: f32 = 10.;
pub const INSET: f32 = 8.;
pub const CHIP: f32 = 6.;
pub const PILL: f32 = 999.;
pub const FOCUS: f32 = 1.8;
pub const COMPACT_WIDTH: f32 = 860.;

pub fn font_regular() -> Font {
    Font::with_name(if cfg!(windows) {
        "Microsoft YaHei UI"
    } else {
        "Noto Sans CJK SC"
    })
}
pub fn font_bold() -> Font {
    Font {
        weight: Weight::Bold,
        ..font_regular()
    }
}
pub fn font_mono() -> Font {
    Font::MONOSPACE
}
pub fn hex(rgb: u32) -> Color {
    Color::from_rgb8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}
pub fn rgba(rgb: u32, a: f32) -> Color {
    Color { a, ..hex(rgb) }
}

pub fn blend(a: Color, b: Color, t: f32) -> Color {
    let mix = |x: f32, y: f32| x + (y - x) * t;
    Color::from_rgb(mix(a.r, b.r), mix(a.g, b.g), mix(a.b, b.b))
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    pub bg: Color,
    pub card: Color,
    pub sunken: Color,
    pub active: Color,
    pub line: Color,
    pub edge: Color,
    pub edge_raised: Color,
    pub edge_floating: Color,
    pub edge_sheet: Color,
    pub control: Color,
    pub focus: Color,
    pub scrim: Color,
    pub text: Color,
    pub sub: Color,
    pub muted: Color,
    pub blue: Color,
    pub tint: Color,
    pub selection: Color,
    pub ok: Color,
    pub green: Color,
    pub dot: Color,
    pub warn: Color,
    pub amber: Color,
    pub purple: Color,
    pub violet: Color,
    pub danger: Color,
    pub red: Color,
    pub primary: Gradient,
    pub destructive: Gradient,
}

// The specular top edge occupies the first 10% of the button, above all glyphs.
#[derive(Clone, Copy)]
pub struct Gradient {
    pub edge: Color,
    pub start: Color,
    pub end: Color,
}
impl Gradient {
    pub fn shade(self, amount: f32) -> Self {
        let shade = |c| blend(c, Color::BLACK, amount);
        Self {
            edge: shade(self.edge),
            start: shade(self.start),
            end: shade(self.end),
        }
    }
}
pub type Tokens = Palette;
impl Palette {
    pub fn of(theme: &Theme) -> Self {
        if *theme == Theme::Dark {
            Self::dark()
        } else {
            Self::light()
        }
    }
    pub fn light() -> Self {
        Self {
            dark: false,
            bg: hex(0xf2f2f7),
            card: Color::WHITE,
            sunken: hex(0xebebf0),
            active: hex(0xeeeef4),
            line: hex(0xe5e5ec),
            edge: hex(0xe2e2ea),
            edge_raised: hex(0xcfcfd9),
            edge_floating: hex(0xbfbfcb),
            edge_sheet: hex(0x868692),
            control: hex(0x80808a),
            focus: hex(0x0873e2),
            scrim: rgba(0x0f1116, 0.36),
            text: hex(0x1c1c1e),
            sub: hex(0x51515a),
            muted: hex(0x5e5e68),
            blue: hex(0x0055ae),
            tint: hex(0xe5f0fa),
            selection: hex(0xe1edfa),
            ok: hex(0x10693f),
            green: hex(0xe1f3e9),
            dot: hex(0x13894d),
            warn: hex(0x964300),
            amber: hex(0xfdefe4),
            purple: hex(0x6926ce),
            violet: hex(0xf0e9fc),
            danger: hex(0xb52226),
            red: hex(0xfce8e8),
            primary: Gradient {
                edge: hex(0x107af0),
                start: hex(0x076fe0),
                end: hex(0x005ec4),
            },
            destructive: Gradient {
                edge: hex(0xdc3535),
                start: hex(0xd02c30),
                end: hex(0xb91c1c),
            },
        }
    }
    pub fn dark() -> Self {
        Self {
            dark: true,
            bg: hex(0x111114),
            card: hex(0x1e1e24),
            sunken: hex(0x141418),
            active: hex(0x2f2f3a),
            line: hex(0x303039),
            edge: hex(0x35353c),
            edge_raised: hex(0x474751),
            edge_floating: hex(0x585864),
            edge_sheet: hex(0x777785),
            control: hex(0x808090),
            focus: hex(0x388aff),
            scrim: rgba(0x050608, 0.56),
            text: hex(0xf5f5f7),
            sub: hex(0xb1b1c0),
            muted: hex(0xa4a4b4),
            blue: hex(0x7abbff),
            tint: hex(0x232f45),
            selection: hex(0x25334c),
            ok: hex(0x43d7a0),
            green: hex(0x162e27),
            dot: hex(0x34d399),
            warn: hex(0xffa954),
            amber: hex(0x402b20),
            purple: hex(0xb596ff),
            violet: hex(0x302946),
            danger: hex(0xff8585),
            red: hex(0x402329),
            primary: Gradient {
                edge: hex(0x237af5),
                start: hex(0x1e6de0),
                end: hex(0x125bc4),
            },
            destructive: Gradient {
                edge: hex(0xdc383d),
                start: hex(0xcf2d34),
                end: hex(0xb82328),
            },
        }
    }
}

#[cfg(test)]
mod wcag {
    use super::*;
    fn luminance(c: Color) -> f64 {
        fn linear(channel: f32) -> f64 {
            let v = f64::from(channel);
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
    }
    fn contrast(a: Color, b: Color) -> f64 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }
    fn validate_contrast(p: Tokens) -> Result<(), String> {
        let check = |fg, bg, min| {
            let ratio = contrast(fg, bg);
            if ratio < min {
                Err(format!("{fg:?} over {bg:?} = {ratio:.3} < {min}"))
            } else {
                Ok(())
            }
        };
        for bg in [
            p.bg,
            p.card,
            p.sunken,
            p.active,
            p.tint,
            p.selection,
            p.green,
            p.amber,
            p.red,
            p.violet,
        ] {
            for fg in [p.text, p.sub, p.muted] {
                check(fg, bg, 4.5)?;
            }
        }
        for (fg, tint) in [
            (p.blue, p.tint),
            (p.blue, p.selection),
            (p.ok, p.green),
            (p.warn, p.amber),
            (p.danger, p.red),
            (p.purple, p.violet),
        ] {
            for bg in [tint, p.card, p.bg, p.sunken, p.active] {
                check(fg, bg, 4.5)?;
            }
        }
        // Decorative outlines increase in contrast with elevation. A sheet
        // must also stand out against its own surface like a control.
        let mut previous = contrast(p.edge, p.card);
        for edge in [p.edge_raised, p.edge_floating, p.edge_sheet] {
            let ratio = contrast(edge, p.card);
            if ratio <= previous {
                return Err(format!(
                    "non-increasing outline contrast {ratio} <= {previous}"
                ));
            }
            previous = ratio;
        }
        check(p.edge_sheet, p.card, 3.)?;
        for border in [p.control, p.focus, p.danger, p.ok, p.sub] {
            for bg in [p.card, p.bg, p.sunken] {
                check(border, bg, 3.)?;
            }
        }
        for gradient in [p.primary, p.destructive] {
            for amount in [0., 0.08, 0.18] {
                let g = gradient.shade(amount);
                check(Color::WHITE, g.edge, 3.)?;
                for stop in [g.start, g.end] {
                    check(Color::WHITE, stop, 4.5)?;
                }
            }
        }
        Ok(())
    }
    #[test]
    fn contrast_covers_both_palettes() {
        assert_eq!(contrast(Color::BLACK, Color::WHITE), 21.);
        for p in [Tokens::light(), Tokens::dark()] {
            assert_eq!(validate_contrast(p), Ok(()));
        }
    }
    #[test]
    fn rejects_low_contrast_text_border_and_gradient() {
        let p = Tokens::light();
        for bad in [
            Tokens {
                text: hex(0xbbbbbb),
                ..p
            },
            Tokens {
                edge_raised: p.edge,
                ..p
            },
            Tokens {
                control: hex(0xeaeaea),
                ..p
            },
            Tokens {
                primary: Gradient {
                    start: Color::WHITE,
                    ..p.primary
                },
                ..p
            },
        ] {
            let err = validate_contrast(bad).unwrap_err();
            println!("rejected {err}");
        }
    }
}
