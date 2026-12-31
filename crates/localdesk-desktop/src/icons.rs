//! Resolution-independent artwork for the CPU renderer.
use crate::{
    state::Action,
    tokens::{hex, rgba},
};
use iced::advanced::{
    layout, mouse, renderer,
    widget::{tree, Tree},
    Layout, Renderer as _, Widget,
};
use iced::{
    border, widget::container, Color, Element, Length, Point, Radians, Rectangle, Renderer, Size,
    Theme, Vector,
};
use iced_tiny_skia::graphics::geometry::{self, LineCap, LineJoin, Path, Renderer as _, Stroke};
type Ui<'a> = Element<'a, Action>;
type Frame = geometry::Frame<Renderer>;

trait Artwork: Clone + PartialEq + 'static {
    fn paint(&self, frame: &mut Frame, bounds: Rectangle);
}
// Retain geometry with the widget, so changing one control doesn't invalidate
// every icon in the window. The geometry cache tracks the layout size.
struct PictureState<T> {
    art: T,
    cache: geometry::Cache<Renderer>,
}
struct Picture<T> {
    art: T,
    size: Size,
}
fn picture<'a>(art: impl Artwork + 'a, w: f32, h: f32) -> Ui<'a> {
    Element::new(Picture {
        art,
        size: Size::new(w, h),
    })
}
impl<T: Artwork> Widget<Action, Theme, Renderer> for Picture<T> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<PictureState<T>>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(PictureState {
            art: self.art.clone(),
            cache: geometry::Cache::new(),
        })
    }
    fn diff(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<PictureState<T>>();
        if state.art != self.art {
            state.cache.clear();
            state.art = self.art.clone();
        }
    }
    fn size(&self) -> Size<Length> {
        Size::new(self.size.width.into(), self.size.height.into())
    }
    fn layout(&mut self, _: &mut Tree, _: &Renderer, limits: &layout::Limits) -> layout::Node {
        layout::Node::new(limits.resolve(self.size.width, self.size.height, Size::ZERO))
    }
    fn draw(
        &self,
        tree: &Tree,
        r: &mut Renderer,
        _: &Theme,
        _: &renderer::Style,
        layout: Layout<'_>,
        _: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let b = layout.bounds();
        if !viewport.intersects(&b) || b.width < 1. || b.height < 1. {
            return;
        }
        let state = tree.state.downcast_ref::<PictureState<T>>();
        let geometry = state.cache.draw(r, b.size(), |frame| {
            self.art.paint(frame, Rectangle::with_size(b.size()));
        });
        r.with_translation(Vector::new(b.x, b.y), |r| r.draw_geometry(geometry));
    }
}
#[derive(Clone, Copy, PartialEq)]
pub enum Glyph {
    BrandMark,
    Monitor,
    Broadcast,
    Sliders,
    Search,
    Lock,
    Power,
    Pencil,
    Trash,
    Refresh,
    Copy,
    Qr,
    Eye,
    ShieldCheck,
    Play,
    External,
    Plus,
    Globe,
    Warn,
    Close,
    Check,
    ChevronRight,
}

#[derive(Clone, Copy, PartialEq)]
struct VecIcon {
    glyph: Glyph,
    color: Color,
    accent: Color,
    stroke_w: f32,
}
impl Artwork for VecIcon {
    fn paint(&self, frame: &mut Frame, bounds: Rectangle) {
        let s = bounds.width.min(bounds.height) / 24.0;
        let pt = |x: f32, y: f32| Point::new(x * s, y * s);
        let sz = |w: f32, h: f32| Size::new(w * s, h * s);
        let st = Stroke {
            style: geometry::Style::Solid(self.color),
            width: self.stroke_w.max(1.25),
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        let st_acc = Stroke {
            style: geometry::Style::Solid(self.accent),
            ..st
        };
        match self.glyph {
            Glyph::BrandMark => {
                frame.stroke(
                    &Path::rounded_rectangle(
                        pt(2.5, 4.0),
                        sz(19.0, 12.8),
                        border::Radius::from(3.2 * s),
                    ),
                    st_acc,
                );
                frame.stroke(&Path::line(pt(12.0, 16.8), pt(12.0, 20.0)), st_acc);
                frame.stroke(&Path::line(pt(8.2, 20.0), pt(15.8, 20.0)), st_acc);
                frame.fill(
                    &Path::new(|p| {
                        p.move_to(pt(9.5, 7.6));
                        p.line_to(pt(15.5, 10.6));
                        p.line_to(pt(12.7, 11.4));
                        p.line_to(pt(14.5, 14.0));
                        p.line_to(pt(13.0, 14.8));
                        p.line_to(pt(11.2, 12.2));
                        p.line_to(pt(9.5, 13.8));
                        p.close();
                    }),
                    self.color,
                );
            }
            Glyph::Monitor => {
                frame.stroke(
                    &Path::rounded_rectangle(
                        pt(2.5, 3.8),
                        sz(19.0, 13.0),
                        border::Radius::from(2.4 * s),
                    ),
                    st,
                );
                frame.stroke(&Path::line(pt(12.0, 16.8), pt(12.0, 20.2)), st);
                frame.stroke(&Path::line(pt(8.0, 20.2), pt(16.0, 20.2)), st);
            }
            Glyph::Broadcast => {
                frame.stroke(
                    &Path::rounded_rectangle(
                        pt(3.0, 5.0),
                        sz(18.0, 12.0),
                        border::Radius::from(2.2 * s),
                    ),
                    st,
                );
                frame.stroke(&Path::line(pt(12.0, 14.0), pt(12.0, 8.2)), st);
                frame.stroke(
                    &Path::new(|p| {
                        p.move_to(pt(9.2, 10.8));
                        p.line_to(pt(12.0, 8.0));
                        p.line_to(pt(14.8, 10.8));
                    }),
                    st,
                );
                frame.stroke(&Path::line(pt(8.5, 20.0), pt(15.5, 20.0)), st);
            }
            Glyph::Sliders => {
                for (y, kx) in [(6.5, 9.0), (12.0, 15.5), (17.5, 10.5)] {
                    frame.stroke(&Path::line(pt(3.0, y), pt(kx - 2.2, y)), st);
                    frame.stroke(&Path::line(pt(kx + 2.2, y), pt(21.0, y)), st);
                    frame.stroke(&Path::circle(pt(kx, y), 2.1 * s), st);
                }
            }
            Glyph::Search => {
                frame.stroke(&Path::circle(pt(10.8, 10.8), 6.2 * s), st);
                frame.stroke(&Path::line(pt(15.4, 15.4), pt(20.5, 20.5)), st);
            }
            Glyph::Lock => {
                frame.stroke(
                    &Path::rounded_rectangle(
                        pt(5.0, 10.5),
                        sz(14.0, 10.0),
                        border::Radius::from(2.4 * s),
                    ),
                    st,
                );
                frame.stroke(
                    &Path::new(|b| {
                        b.move_to(pt(8.0, 10.5));
                        b.line_to(pt(8.0, 7.6));
                        b.arc(geometry::path::Arc {
                            center: pt(12.0, 7.6),
                            radius: 4.0 * s,
                            start_angle: Radians(std::f32::consts::PI),
                            end_angle: Radians(std::f32::consts::TAU),
                        });
                        b.line_to(pt(16.0, 10.5));
                    }),
                    st,
                );
                frame.fill(&Path::circle(pt(12.0, 15.4), 1.3 * s), self.color);
            }
            Glyph::Power => {
                frame.stroke(
                    &Path::new(|b| {
                        b.arc(geometry::path::Arc {
                            center: pt(12.0, 12.6),
                            radius: 7.4 * s,
                            start_angle: Radians(-0.95),
                            end_angle: Radians(std::f32::consts::PI + 2.2),
                        });
                    }),
                    st,
                );
                frame.stroke(&Path::line(pt(12.0, 3.0), pt(12.0, 11.4)), st);
            }
            Glyph::Pencil => {
                frame.stroke(
                    &Path::new(|b| {
                        b.move_to(pt(16.2, 3.8));
                        b.line_to(pt(20.2, 7.8));
                        b.line_to(pt(8.6, 19.4));
                        b.line_to(pt(4.0, 20.2));
                        b.line_to(pt(4.8, 15.6));
                        b.close();
                    }),
                    st,
                );
            }
            Glyph::Trash => {
                frame.stroke(&Path::line(pt(4.0, 6.5), pt(20.0, 6.5)), st);
                frame.stroke(
                    &Path::new(|b| {
                        b.move_to(pt(9.0, 6.5));
                        b.line_to(pt(9.0, 4.2));
                        b.line_to(pt(15.0, 4.2));
                        b.line_to(pt(15.0, 6.5));
                    }),
                    st,
                );
                frame.stroke(
                    &Path::rounded_rectangle(
                        pt(6.2, 6.5),
                        sz(11.6, 13.8),
                        border::Radius::from(1.8 * s),
                    ),
                    st,
                );
                frame.stroke(&Path::line(pt(10.0, 10.5), pt(10.0, 16.5)), st);
                frame.stroke(&Path::line(pt(14.0, 10.5), pt(14.0, 16.5)), st);
            }
            Glyph::Refresh => {
                frame.stroke(
                    &Path::new(|b| {
                        b.arc(geometry::path::Arc {
                            center: pt(12.0, 12.0),
                            radius: 7.2 * s,
                            start_angle: Radians(-0.35),
                            end_angle: Radians(std::f32::consts::TAU - 1.15),
                        });
                    }),
                    st,
                );
                frame.stroke(
                    &Path::new(|b| {
                        b.move_to(pt(14.0, 3.6));
                        b.line_to(pt(19.2, 5.2));
                        b.line_to(pt(17.6, 10.4));
                    }),
                    st,
                );
            }
            Glyph::Copy => {
                frame.stroke(
                    &Path::rounded_rectangle(
                        pt(8.5, 8.5),
                        sz(11.5, 11.5),
                        border::Radius::from(2.0 * s),
                    ),
                    st,
                );
                frame.stroke(
                    &Path::new(|b| {
                        b.move_to(pt(6.2, 15.5));
                        b.line_to(pt(5.2, 15.5));
                        b.line_to(pt(4.0, 14.3));
                        b.line_to(pt(4.0, 5.2));
                        b.line_to(pt(5.2, 4.0));
                        b.line_to(pt(14.3, 4.0));
                        b.line_to(pt(15.5, 5.2));
                        b.line_to(pt(15.5, 6.2));
                    }),
                    st,
                );
            }
            Glyph::Qr => {
                for (x, y) in [(3.5, 3.5), (14.5, 3.5), (3.5, 14.5)] {
                    frame.stroke(
                        &Path::rounded_rectangle(
                            pt(x, y),
                            sz(6.0, 6.0),
                            border::Radius::from(1.2 * s),
                        ),
                        st,
                    );
                }
                frame.fill(&Path::rectangle(pt(14.5, 14.5), sz(2.5, 2.5)), self.color);
                frame.fill(&Path::rectangle(pt(18.0, 18.0), sz(2.5, 2.5)), self.color);
                frame.fill(&Path::rectangle(pt(18.0, 14.5), sz(2.5, 2.5)), self.color);
            }
            Glyph::Eye => {
                frame.stroke(
                    &Path::new(|b| {
                        b.move_to(pt(2.5, 12.0));
                        b.quadratic_curve_to(pt(12.0, 4.0), pt(21.5, 12.0));
                        b.quadratic_curve_to(pt(12.0, 20.0), pt(2.5, 12.0));
                    }),
                    st,
                );
                frame.stroke(&Path::circle(pt(12.0, 12.0), 3.0 * s), st);
            }
            Glyph::ShieldCheck => {
                frame.stroke(
                    &Path::new(|b| {
                        b.move_to(pt(12.0, 3.0));
                        b.line_to(pt(19.2, 6.0));
                        b.line_to(pt(19.2, 11.8));
                        b.quadratic_curve_to(pt(19.2, 17.6), pt(12.0, 21.0));
                        b.quadratic_curve_to(pt(4.8, 17.6), pt(4.8, 11.8));
                        b.line_to(pt(4.8, 6.0));
                        b.close();
                    }),
                    st,
                );
                frame.stroke(
                    &Path::new(|b| {
                        b.move_to(pt(8.6, 12.2));
                        b.line_to(pt(11.0, 14.6));
                        b.line_to(pt(15.6, 9.6));
                    }),
                    st,
                );
            }
            Glyph::Play => {
                frame.fill(
                    &Path::new(|b| {
                        b.move_to(pt(7.5, 5.2));
                        b.line_to(pt(19.0, 12.0));
                        b.line_to(pt(7.5, 18.8));
                        b.close();
                    }),
                    self.color,
                );
            }
            Glyph::External => {
                frame.stroke(
                    &Path::new(|b| {
                        b.move_to(pt(14.0, 5.0));
                        b.line_to(pt(19.0, 5.0));
                        b.line_to(pt(19.0, 10.0));
                    }),
                    st,
                );
                frame.stroke(&Path::line(pt(11.5, 12.5), pt(19.0, 5.0)), st);
                frame.stroke(
                    &Path::new(|b| {
                        b.move_to(pt(11.0, 5.5));
                        b.line_to(pt(5.5, 5.5));
                        b.line_to(pt(5.5, 18.5));
                        b.line_to(pt(18.5, 18.5));
                        b.line_to(pt(18.5, 13.0));
                    }),
                    st,
                );
            }
            Glyph::Plus => {
                frame.stroke(&Path::line(pt(12.0, 5.0), pt(12.0, 19.0)), st);
                frame.stroke(&Path::line(pt(5.0, 12.0), pt(19.0, 12.0)), st);
            }
            Glyph::Globe => {
                frame.stroke(&Path::circle(pt(12.0, 12.0), 8.2 * s), st);
                frame.stroke(&Path::line(pt(3.8, 12.0), pt(20.2, 12.0)), st);
                frame.stroke(
                    &Path::new(|b| {
                        b.move_to(pt(12.0, 3.8));
                        b.quadratic_curve_to(pt(16.5, 12.0), pt(12.0, 20.2));
                        b.quadratic_curve_to(pt(7.5, 12.0), pt(12.0, 3.8));
                    }),
                    st,
                );
            }
            Glyph::Warn => {
                frame.stroke(
                    &Path::new(|b| {
                        b.move_to(pt(12.0, 3.5));
                        b.line_to(pt(21.0, 19.5));
                        b.line_to(pt(3.0, 19.5));
                        b.close();
                    }),
                    st,
                );
                frame.stroke(&Path::line(pt(12.0, 9.5), pt(12.0, 14.0)), st);
                frame.fill(&Path::circle(pt(12.0, 16.8), 1.1 * s), self.color);
            }
            Glyph::Close => {
                frame.stroke(&Path::line(pt(6.5, 6.5), pt(17.5, 17.5)), st);
                frame.stroke(&Path::line(pt(17.5, 6.5), pt(6.5, 17.5)), st);
            }
            Glyph::Check => {
                frame.stroke(
                    &Path::new(|b| {
                        b.move_to(pt(5.5, 12.5));
                        b.line_to(pt(10.0, 17.0));
                        b.line_to(pt(19.0, 7.5));
                    }),
                    st,
                );
            }
            Glyph::ChevronRight => {
                frame.stroke(
                    &Path::new(|b| {
                        b.move_to(pt(9.0, 6.0));
                        b.line_to(pt(15.0, 12.0));
                        b.line_to(pt(9.0, 18.0));
                    }),
                    st,
                );
            }
        }
    }
}
pub fn icon<'a>(glyph: Glyph, size: f32, color: Color) -> Ui<'a> {
    picture(
        VecIcon {
            glyph,
            color,
            accent: color,
            stroke_w: 1.5,
        },
        size,
        size,
    )
}
pub fn display<'a>(dark: bool, online: bool, compact: bool) -> Ui<'a> {
    let (w, h) = if compact { (94., 68.) } else { (118., 84.) };
    picture(StudioDisplayPro { dark, online }, w, h)
}

#[derive(Clone, Copy, PartialEq)]
struct StudioDisplayPro {
    dark: bool,
    online: bool,
}
impl Artwork for StudioDisplayPro {
    fn paint(&self, frame: &mut Frame, bounds: Rectangle) {
        let (w, h) = (bounds.width, bounds.height);
        let (disp_w, disp_h) = (w * 0.88, h * 0.72);
        let (dx, dy) = ((w - disp_w) * 0.5, h * 0.03);
        let foot_w = disp_w * 0.34;
        let foot_y = dy + disp_h + h * 0.145;
        frame.fill(
            &Path::rounded_rectangle(
                Point::new((w - foot_w * 1.24) * 0.5, foot_y + 2.0),
                Size::new(foot_w * 1.24, 5.0),
                border::Radius::from(2.5),
            ),
            rgba(0x000000, if self.dark { 0.35 } else { 0.09 }),
        );
        frame.fill(
            &Path::rounded_rectangle(
                Point::new((w - foot_w * 1.04) * 0.5, foot_y + 2.2),
                Size::new(foot_w * 1.04, 3.0),
                border::Radius::from(1.5),
            ),
            rgba(0x000000, if self.dark { 0.50 } else { 0.16 }),
        );
        let (ntw, nbw) = (disp_w * 0.135, disp_w * 0.175);
        let neck = Path::new(|p| {
            p.move_to(Point::new((w - ntw) * 0.5, dy + disp_h - 1.0));
            p.line_to(Point::new((w + ntw) * 0.5, dy + disp_h - 1.0));
            p.line_to(Point::new((w + nbw) * 0.5, foot_y));
            p.line_to(Point::new((w - nbw) * 0.5, foot_y));
            p.close();
        });
        let metal = geometry::gradient::Linear::new(
            Point::new(0.0, dy + disp_h),
            Point::new(0.0, foot_y + 3.0),
        )
        .add_stop(
            0.0,
            if self.dark {
                hex(0x36363E)
            } else {
                hex(0xB4B7C2)
            },
        )
        .add_stop(
            0.45,
            if self.dark {
                hex(0x5A5A66)
            } else {
                hex(0xE6E8EF)
            },
        )
        .add_stop(
            1.0,
            if self.dark {
                hex(0x383842)
            } else {
                hex(0xC2C5D0)
            },
        );
        frame.fill(&neck, metal);
        frame.fill(
            &Path::rounded_rectangle(
                Point::new((w - foot_w) * 0.5, foot_y - 1.0),
                Size::new(foot_w, 4.0),
                border::Radius::from(2.0),
            ),
            if self.dark {
                hex(0x5C5C68)
            } else {
                hex(0xD8DBE4)
            },
        );
        frame.stroke(
            &Path::line(
                Point::new((w - foot_w) * 0.5 + 2., foot_y - 0.6),
                Point::new((w + foot_w) * 0.5 - 2., foot_y - 0.6),
            ),
            Stroke {
                style: geometry::Style::Solid(rgba(0xffffff, if self.dark { 0.25 } else { 0.75 })),
                width: 0.9,
                ..Default::default()
            },
        );
        let chassis = Path::rounded_rectangle(
            Point::new(dx, dy),
            Size::new(disp_w, disp_h),
            border::Radius::from(8.5),
        );
        let frame_grad =
            geometry::gradient::Linear::new(Point::new(dx, dy), Point::new(dx, dy + disp_h))
                .add_stop(
                    0.0,
                    if self.dark {
                        hex(0x50505C)
                    } else {
                        hex(0xDCDFE8)
                    },
                )
                .add_stop(
                    1.0,
                    if self.dark {
                        hex(0x2F2F38)
                    } else {
                        hex(0xB8BCC8)
                    },
                );
        frame.fill(&chassis, frame_grad);
        frame.fill(
            &Path::rounded_rectangle(
                Point::new(dx + 1.5, dy + 1.5),
                Size::new(disp_w - 3.0, disp_h - 3.0),
                border::Radius::from(7.0),
            ),
            hex(0x0B0C10),
        );
        let (sx, sy, sw, sh) = (dx + 4.0, dy + 4.0, disp_w - 8.0, disp_h - 8.0);
        let wp = geometry::gradient::Linear::new(Point::new(sx, sy), Point::new(sx + sw, sy + sh))
            .add_stop(0.0, hex(0x0F2557))
            .add_stop(0.45, hex(0x1D5EC8))
            .add_stop(0.82, hex(0x2B95B5))
            .add_stop(1.0, hex(0x113254));
        frame.fill(
            &Path::rounded_rectangle(
                Point::new(sx, sy),
                Size::new(sw, sh),
                border::Radius::from(4.4),
            ),
            wp,
        );
        frame.fill(
            &Path::new(|p| {
                p.move_to(Point::new(sx, sy + sh * 0.72));
                p.quadratic_curve_to(
                    Point::new(sx + sw * 0.36, sy + sh * 0.22),
                    Point::new(sx + sw, sy + sh * 0.54),
                );
                p.line_to(Point::new(sx + sw, sy + sh));
                p.line_to(Point::new(sx, sy + sh));
                p.close();
            }),
            rgba(0xFFFFFF, 0.11),
        );
        frame.fill(
            &Path::new(|p| {
                p.move_to(Point::new(sx, sy));
                p.line_to(Point::new(sx + sw * 0.52, sy));
                p.line_to(Point::new(sx + sw * 0.22, sy + sh));
                p.line_to(Point::new(sx, sy + sh));
                p.close();
            }),
            rgba(0xFFFFFF, 0.055),
        );
        frame.fill(
            &Path::rectangle(Point::new(sx, sy), Size::new(sw, 4.0)),
            rgba(0x000000, 0.22),
        );
        let (mw, mh) = (sw * 0.52, sh * 0.45);
        let (mx, my) = (sx + (sw - mw) * 0.5, sy + sh * 0.24);
        frame.fill(
            &Path::rounded_rectangle(
                Point::new(mx, my),
                Size::new(mw, mh),
                border::Radius::from(3.0),
            ),
            rgba(0xFFFFFF, 0.17),
        );
        frame.stroke(
            &Path::rounded_rectangle(
                Point::new(mx, my),
                Size::new(mw, mh),
                border::Radius::from(3.0),
            ),
            Stroke {
                style: geometry::Style::Solid(rgba(0xFFFFFF, 0.28)),
                width: 0.75,
                ..Default::default()
            },
        );
        let dock_w = sw * 0.34;
        frame.fill(
            &Path::rounded_rectangle(
                Point::new(sx + (sw - dock_w) * 0.5, sy + sh - 5.0),
                Size::new(dock_w, 2.6),
                border::Radius::from(1.3),
            ),
            rgba(0xFFFFFF, 0.48),
        );
        if self.online {
            frame.fill(
                &Path::circle(Point::new(sx + sw - 5.2, sy + 7.2), 2.0),
                hex(0x4ADE80),
            );
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum MiniScreenKind {
    BlueAurora,
    TealUnix,
    IndigoLab,
    RadarNew,
}
#[derive(Clone, Copy, PartialEq)]
struct MiniDeviceBadge {
    kind: MiniScreenKind,
    dark: bool,
}
impl Artwork for MiniDeviceBadge {
    fn paint(&self, frame: &mut Frame, bounds: Rectangle) {
        let (w, h) = (bounds.width, bounds.height);
        let bg = Path::rounded_rectangle(Point::ORIGIN, Size::new(w, h), border::Radius::from(9.0));
        match self.kind {
            MiniScreenKind::RadarNew => {
                frame.fill(&bg, rgba(0x2563EB, if self.dark { 0.18 } else { 0.10 }));
                let c = if self.dark {
                    hex(0x60A5FA)
                } else {
                    hex(0x0066CC)
                };
                let st = Stroke {
                    style: geometry::Style::Solid(c),
                    width: 1.5,
                    line_cap: LineCap::Round,
                    ..Default::default()
                };
                for r in [w * 0.30, w * 0.18] {
                    frame.stroke(
                        &Path::new(|b| {
                            b.arc(geometry::path::Arc {
                                center: Point::new(w * 0.5, h * 0.67),
                                radius: r,
                                start_angle: Radians(-2.45),
                                end_angle: Radians(-0.69),
                            });
                        }),
                        st,
                    );
                }
                frame.fill(&Path::circle(Point::new(w * 0.5, h * 0.68), 1.8), c);
            }
            kind => {
                let (c1, c2) = match kind {
                    MiniScreenKind::BlueAurora | MiniScreenKind::RadarNew => {
                        (hex(0x1D4ED8), hex(0x38BDF8))
                    }
                    MiniScreenKind::TealUnix => (hex(0x0F766E), hex(0x34D399)),
                    MiniScreenKind::IndigoLab => (hex(0x4F46E5), hex(0x818CF8)),
                };
                frame.fill(
                    &bg,
                    if self.dark {
                        hex(0x26262F)
                    } else {
                        hex(0xEFEFF5)
                    },
                );
                let (mw, mh) = (w * 0.72, h * 0.52);
                let (mx, my) = ((w - mw) * 0.5, h * 0.18);
                frame.fill(
                    &Path::rounded_rectangle(
                        Point::new(mx - 1.1, my - 1.1),
                        Size::new(mw + 2.2, mh + 2.2),
                        border::Radius::from(3.2),
                    ),
                    hex(0x111216),
                );
                let wp = geometry::gradient::Linear::new(
                    Point::new(mx, my),
                    Point::new(mx + mw, my + mh),
                )
                .add_stop(0.0, c1)
                .add_stop(1.0, c2);
                frame.fill(
                    &Path::rounded_rectangle(
                        Point::new(mx, my),
                        Size::new(mw, mh),
                        border::Radius::from(2.2),
                    ),
                    wp,
                );
                frame.fill(
                    &Path::rectangle(
                        Point::new(w * 0.44, my + mh + 1.0),
                        Size::new(w * 0.12, h * 0.11),
                    ),
                    if self.dark {
                        hex(0x6B6B78)
                    } else {
                        hex(0x9FA2AE)
                    },
                );
                frame.fill(
                    &Path::rounded_rectangle(
                        Point::new(w * 0.32, my + mh + h * 0.11),
                        Size::new(w * 0.36, 2.2),
                        border::Radius::from(1.0),
                    ),
                    if self.dark {
                        hex(0x787886)
                    } else {
                        hex(0xA6A9B5)
                    },
                );
            }
        }
    }
}
pub fn device<'a>(fingerprint: Option<&str>, dark: bool) -> Ui<'a> {
    let kind = match fingerprint.map(|fp| {
        fp.bytes()
            .fold(0u32, |h, c| h.wrapping_mul(31).wrapping_add(u32::from(c)))
            % 3
    }) {
        Some(0) => MiniScreenKind::TealUnix,
        Some(1) => MiniScreenKind::IndigoLab,
        Some(_) => MiniScreenKind::BlueAurora,
        None => MiniScreenKind::RadarNew,
    };
    picture(MiniDeviceBadge { kind, dark }, 32., 32.)
}

pub fn brand_badge<'a>(size: f32) -> Ui<'a> {
    let inner = picture(
        VecIcon {
            glyph: Glyph::BrandMark,
            color: hex(0xf4f7fa),
            accent: hex(0x5eead4),
            stroke_w: 1.5,
        },
        size * 0.72,
        size * 0.72,
    );
    container(inner)
        .width(size)
        .height(size)
        .center_x(size)
        .center_y(size)
        .style(move |_| container::Style {
            background: Some(
                iced::gradient::Linear::new(Radians(std::f32::consts::PI))
                    .add_stop(0., hex(0x282e3a))
                    .add_stop(1., hex(0x141820))
                    .into(),
            ),
            border: iced::Border {
                color: rgba(0xffffff, 0.15),
                width: 1.,
                radius: (size * 0.27).into(),
            },
            ..Default::default()
        })
        .into()
}
