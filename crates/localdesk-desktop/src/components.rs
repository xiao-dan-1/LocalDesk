//! Shared C1 controls. All interactive styles derive from the current palette.
use crate::{
    icons::{brand_badge, icon, Glyph as G},
    state::{Action as A, Notice, NoticeKind, Page},
    tokens::*,
};
use iced::{
    advanced::{layout, mouse, renderer, widget::Tree, Layout, Widget},
    widget::{
        button, container, row, scrollable, space, stack, text, text_input, Button, Text, TextInput,
    },
    Alignment::Center,
    Border, Color, Element, Fill, Font, Length, Radians, Rectangle, Renderer, Shadow, Size, Theme,
    Vector,
};

pub type Ui<'a> = Element<'a, A>;
pub fn label<'a>(s: impl Into<String>, color: Color) -> Text<'a> {
    text(s.into())
        .size(BODY)
        .color(color)
        .wrapping(text::Wrapping::WordOrGlyph)
}
pub fn small<'a>(s: impl Into<String>, color: Color) -> Text<'a> {
    label(s, color).size(CAPTION)
}
pub fn strong<'a>(s: impl Into<String>, color: Color) -> Text<'a> {
    label(s, color).font(font_bold())
}
pub fn mono<'a>(s: impl Into<String>, color: Color) -> Text<'a> {
    small(s, color).font(font_mono())
}
fn outline(color: Color, radius: f32) -> Border {
    Border {
        color,
        width: 1.,
        radius: radius.into(),
    }
}
fn shadow(color: Color, y: f32, blur_radius: f32) -> Shadow {
    Shadow {
        color,
        offset: Vector::new(0., y),
        blur_radius,
    }
}
fn surface(c: Color, r: f32) -> container::Style {
    container::Style {
        background: Some(c.into()),
        border: Border {
            radius: r.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}
pub fn panel<'a>(body: impl Into<Ui<'a>>, bg: Color, r: f32) -> iced::widget::Container<'a, A> {
    container(body).style(move |_| surface(bg, r))
}
pub fn card<'a>(body: impl Into<Ui<'a>>, p: Palette) -> iced::widget::Container<'a, A> {
    container(body)
        .width(Fill)
        .padding([16, 20])
        .style(move |_| container::Style {
            border: outline(p.edge, CARD),
            shadow: shadow(
                Color::BLACK.scale_alpha(if p.dark { 0.26 } else { 0.04 }),
                2.,
                9.,
            ),
            ..surface(p.card, CARD)
        })
}
pub fn island<'a>(body: impl Into<Ui<'a>>, p: Palette) -> iced::widget::Container<'a, A> {
    card(body, p).style(move |_| container::Style {
        border: outline(p.edge, CARD),
        shadow: shadow(
            Color::BLACK.scale_alpha(if p.dark { 0.44 } else { 0.065 }),
            4.,
            16.,
        ),
        ..surface(p.card, CARD)
    })
}
pub fn line<'a>(p: Palette) -> Ui<'a> {
    panel(space().width(Fill).height(1), p.line, 0.).into()
}
pub fn divider<'a>(h: u32, p: Palette) -> Ui<'a> {
    panel(space().width(1).height(h), p.line, 0.).into()
}
fn dot<'a>(c: Color) -> Ui<'a> {
    panel(space().width(6).height(6), c, PILL).into()
}
pub fn led<'a>(c: Color) -> Ui<'a> {
    panel(dot(c), c.scale_alpha(0.20), PILL)
        .center_x(12)
        .center_y(12)
        .into()
}
pub fn badge<'a>(g: G, size: f32, fg: Color, bg: Color) -> Ui<'a> {
    panel(icon(g, size * 0.56, fg), bg, size * 0.28)
        .center_x(size)
        .center_y(size)
        .into()
}
pub fn chip<'a>(s: impl Into<String>, fg: Color, bg: Color) -> Ui<'a> {
    panel(mono(s, fg), bg, CHIP).padding([2, 7]).into()
}
pub fn status<'a>(s: &str, fg: Color, bg: Color, c: Color) -> Ui<'a> {
    panel(
        row![led(c), small(s, fg).font(font_bold())]
            .spacing(XS)
            .align_y(Center),
        bg,
        PILL,
    )
    .padding([4, 10])
    .into()
}
pub fn scroll<'a>(body: impl Into<Ui<'a>>) -> iced::widget::Scrollable<'a, A> {
    scrollable(body)
        .width(Fill)
        .height(Fill)
        .direction(scrollable::Direction::Vertical(
            scrollable::Scrollbar::new().width(6).scroller_width(6),
        ))
        .style(|theme, status| {
            let p = Palette::of(theme);
            let mut style = scrollable::default(theme, status);
            let opacity = if matches!(status, scrollable::Status::Active { .. }) {
                0.28
            } else {
                0.58
            };
            style.vertical_rail.background = None;
            style.vertical_rail.border = Border::default();
            style.vertical_rail.scroller.background = p.sub.scale_alpha(opacity).into();
            style.vertical_rail.scroller.border = Border {
                radius: 3.into(),
                ..Default::default()
            };
            style
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Tinted,
    Subtle,
    Ghost,
    Danger,
}

pub fn button_style(p: Palette, v: ButtonVariant, s: button::Status) -> button::Style {
    use button::Status::*;
    use ButtonVariant::*;
    let mut style = button::Style {
        text_color: p.text,
        border: Border {
            radius: CONTROL.into(),
            ..Default::default()
        },
        ..Default::default()
    };
    if s == Disabled {
        style.background = Some(p.sunken.into());
        style.text_color = p.muted;
        return style;
    }
    match v {
        Primary | Danger => {
            let g = if v == Primary {
                p.primary
            } else {
                p.destructive
            }
            .shade(match s {
                Hovered => 0.08,
                Pressed => 0.18,
                _ => 0.,
            });
            style.background = Some(
                iced::gradient::Linear::new(Radians(std::f32::consts::PI))
                    .add_stop(0., g.edge)
                    .add_stop(0.1, g.start)
                    .add_stop(1., g.end)
                    .into(),
            );
            style.text_color = Color::WHITE;
            style.border = outline(if p.dark { g.edge } else { g.end }, CONTROL);
            if s != Pressed {
                style.shadow = shadow(g.end.scale_alpha(0.25), 2., 6.);
            }
        }
        Tinted | Subtle | Ghost => {
            if v == Subtle {
                style.border = outline(p.edge, CONTROL);
            }
            if v == Tinted {
                style.text_color = p.blue;
            }
            style.background = match (s, v) {
                (Hovered, Tinted) => Some(p.selection.into()),
                (Hovered, _) => Some(p.active.into()),
                (Pressed, _) => Some(p.sunken.into()),
                (_, Ghost) => None,
                (_, Tinted) => Some(p.tint.into()),
                _ => Some(p.card.into()),
            };
        }
    }
    style
}

pub fn control<'a>(content: impl Into<Ui<'a>>, v: ButtonVariant, a: Option<A>) -> Button<'a, A> {
    button(content)
        .padding([6, 11])
        .on_press_maybe(a)
        .style(move |t, s| button_style(Palette::of(t), v, s))
}
pub fn ghost<'a>(content: impl Into<Ui<'a>>, a: impl Into<Option<A>>) -> Button<'a, A> {
    control(content, ButtonVariant::Ghost, a.into()).padding(0)
}

pub fn action<'a>(
    s: &str,
    g: Option<G>,
    v: ButtonVariant,
    a: impl Into<Option<A>>,
    pad: [u16; 2],
    p: Palette,
) -> Ui<'a> {
    use ButtonVariant::*;
    let a = a.into();
    let mut body = row![].align_y(Center).spacing(SM);
    if let Some(g) = g {
        let fg = if a.is_none() {
            p.muted
        } else {
            button_style(p, v, button::Status::Active).text_color
        };
        body = body.push(icon(g, 14., fg));
    }
    let font = if matches!(v, Subtle | Ghost) {
        font_regular()
    } else {
        font_bold()
    };
    let body = body.push(
        text(s.to_owned())
            .font(font)
            .size(if matches!(v, Primary | Danger) {
                BODY
            } else {
                CAPTION
            }),
    );
    let button = control(body, v, a).padding(pad);
    if v == Primary {
        container(button).id("primary").into()
    } else {
        button.into()
    }
}
pub fn subtle<'a>(s: &str, a: impl Into<Option<A>>, p: Palette) -> Ui<'a> {
    action(s, None, ButtonVariant::Subtle, a, [6, 11], p)
}
pub fn tinted_action<'a>(s: &str, fg: Color, bg: Color, a: Option<A>, p: Palette) -> Ui<'a> {
    let fg = if a.is_some() { fg } else { p.muted };
    ghost(
        panel(
            small(s, fg).font(font_bold()),
            if a.is_some() { bg } else { p.sunken },
            INSET,
        )
        .padding([6, 12]),
        a,
    )
    .into()
}

pub fn toggle_switch<'a>(on: bool, a: Option<A>, p: Palette) -> Ui<'a> {
    let thumb = panel(space().width(14).height(14), Color::WHITE, PILL);
    let body = container(thumb)
        .width(34)
        .height(20)
        .padding(3)
        .align_y(Center)
        .align_x(if on {
            iced::alignment::Horizontal::Right
        } else {
            iced::alignment::Horizontal::Left
        });
    button(body)
        .padding(0)
        .on_press_maybe(a)
        .style(move |_, s| {
            let c = if on { p.primary.edge } else { p.control };
            let c = match s {
                button::Status::Disabled => p.edge,
                button::Status::Hovered => blend(c, Color::BLACK, 0.08),
                button::Status::Pressed => blend(c, Color::BLACK, 0.18),
                _ => c,
            };
            button::Style {
                background: Some(c.into()),
                border: Border {
                    radius: PILL.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        })
        .into()
}

#[derive(Clone, Copy, Default)]
pub enum Validation {
    #[default]
    Normal,
    Valid,
    Error,
}
pub fn input_style(p: Palette, s: text_input::Status, state: Validation) -> text_input::Style {
    use text_input::Status::*;
    let (color, width) = match (s, state) {
        (Disabled, _) => (p.control, 1.),
        (_, Validation::Error) => (p.danger, FOCUS),
        (Focused { .. }, _) => (p.focus, FOCUS),
        (_, Validation::Valid) => (p.ok, 1.),
        (Hovered, _) => (p.sub, 1.),
        (Active, _) => (p.control, 1.),
    };
    text_input::Style {
        background: if matches!(s, Disabled) {
            p.card
        } else {
            p.sunken
        }
        .into(),
        border: Border {
            width,
            ..outline(color, CONTROL)
        },
        icon: p.muted,
        placeholder: p.muted,
        value: if matches!(s, Disabled) {
            p.muted
        } else {
            p.text
        },
        selection: p.selection,
    }
}
pub fn field<'a>(
    id: &'static str,
    hint: &str,
    value: &str,
    change: impl Fn(String) -> A + 'a,
    validation: Validation,
) -> TextInput<'a, A> {
    text_input(hint, value)
        .id(id)
        .size(BODY)
        .padding([9, 12])
        .on_input(change)
        .style(move |theme, status| input_style(Palette::of(theme), status, validation))
}

pub fn notice_banner<'a>(n: Notice, diagnostics: bool, p: Palette) -> Ui<'a> {
    let (fg, bg, g) = match n.kind {
        NoticeKind::Info => (p.blue, p.tint, G::Monitor),
        NoticeKind::Success => (p.ok, p.green, G::Check),
        NoticeKind::Warn => (p.warn, p.amber, G::Warn),
        NoticeKind::Error => (p.danger, p.red, G::Warn),
    };
    let mut r = row![
        badge(g, 22., fg, fg.scale_alpha(0.12)),
        small(n.message, fg).font(font_bold()).width(Fill)
    ]
    .align_y(Center)
    .spacing(SM);
    if diagnostics {
        r = r.push(subtle("查看诊断", A::Page(Page::Settings), p));
    }
    r = r.push(ghost(icon(G::Close, 14., fg), A::Dismiss).padding(4));
    container(r)
        .width(Fill)
        .padding([8, 12])
        .style(move |_| container::Style {
            border: outline(fg.scale_alpha(0.25), CONTROL),
            ..surface(bg, CONTROL)
        })
        .into()
}

pub fn top_pill<'a>(
    page: Page,
    host: (&str, Color, Color, Color),
    compact: bool,
    p: Palette,
) -> Ui<'a> {
    let (name, fg, bg, led_color) = host;
    let tab = |target, g, title: &str| {
        let active = target == page;
        let mut content = row![
            icon(g, 14., if active { p.text } else { p.muted }),
            small(title, if active { p.text } else { p.sub }).font(if active {
                font_bold()
            } else {
                Font::DEFAULT
            })
        ]
        .align_y(Center)
        .spacing(SM);
        if target == Page::Host && led_color != p.muted {
            content = content.push(dot(led_color));
        }
        button(content)
            .on_press(A::Page(target))
            .padding(if compact { [5, 10] } else { [6, 14] })
            .style(move |_, s| {
                let mut style = button_style(p, ButtonVariant::Ghost, s);
                style.border.radius = PILL.into();
                if active {
                    style.background = Some(p.active.into());
                    style.border = outline(p.edge, PILL);
                }
                style
            })
    };
    let bar = container(
        row![
            tab(Page::Viewer, G::Monitor, "远端桌面"),
            tab(Page::Host, G::Broadcast, "本机被控端"),
            tab(Page::Settings, G::Sliders, "设置与诊断")
        ]
        .spacing(XS),
    )
    .padding(4)
    .style(move |_| container::Style {
        border: outline(p.edge, PILL),
        shadow: shadow(
            Color::BLACK.scale_alpha(if p.dark { 0.48 } else { 0.09 }),
            3.,
            14.,
        ),
        ..surface(p.card, PILL)
    });
    let w = if compact { 116 } else { 136 };
    row![
        container(
            row![brand_badge(24.), strong("LocalDesk", p.text).size(SECTION)]
                .spacing(SM)
                .align_y(Center)
        )
        .width(w),
        space::horizontal(),
        bar,
        space::horizontal(),
        container(ghost(status(name, fg, bg, led_color), A::Page(Page::Host)))
            .width(w)
            .align_x(iced::alignment::Horizontal::Right)
    ]
    .align_y(Center)
    .into()
}

// Keep the exact underlying widget tree (including scroll offsets), but remove it
// from hit testing and focus traversal until the sheet has gone away.
struct Inert<'a>(Ui<'a>);
impl Widget<A, Theme, Renderer> for Inert<'_> {
    fn size(&self) -> Size<Length> {
        self.0.as_widget().size()
    }
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        self.0.as_widget().tag()
    }
    fn state(&self) -> iced::advanced::widget::tree::State {
        self.0.as_widget().state()
    }
    fn children(&self) -> Vec<Tree> {
        self.0.as_widget().children()
    }
    fn diff(&self, tree: &mut Tree) {
        self.0.as_widget().diff(tree)
    }
    fn layout(&mut self, tree: &mut Tree, r: &Renderer, limits: &layout::Limits) -> layout::Node {
        self.0.as_widget_mut().layout(tree, r, limits)
    }
    fn draw(
        &self,
        tree: &Tree,
        r: &mut Renderer,
        t: &Theme,
        s: &renderer::Style,
        l: Layout<'_>,
        _: mouse::Cursor,
        v: &Rectangle,
    ) {
        self.0
            .as_widget()
            .draw(tree, r, t, s, l, mouse::Cursor::Unavailable, v);
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        e: &iced::Event,
        l: Layout<'_>,
        _: mouse::Cursor,
        r: &Renderer,
        c: &mut dyn iced::advanced::Clipboard,
        s: &mut iced::advanced::Shell<'_, A>,
        v: &Rectangle,
    ) {
        if matches!(
            e,
            iced::Event::Window(iced::window::Event::RedrawRequested(_))
        ) {
            self.0
                .as_widget_mut()
                .update(tree, e, l, mouse::Cursor::Unavailable, r, c, s, v);
        }
    }
}
pub fn overlay<'a>(base: Ui<'a>, sheet: Option<Ui<'a>>, p: Palette) -> Ui<'a> {
    if let Some(sheet) = sheet {
        let scrim = panel(sheet, p.scrim, 0.).center_x(Fill).center_y(Fill);
        stack![Element::new(Inert(base)), scrim].into()
    } else {
        stack![base].into()
    }
}
pub fn sheet<'a>(body: impl Into<Ui<'a>>, width: u32, p: Palette) -> Ui<'a> {
    container(body)
        .width(width)
        .padding([22, 24])
        .style(move |_| container::Style {
            border: outline(p.edge, CARD),
            shadow: shadow(
                Color::BLACK.scale_alpha(if p.dark { 0.52 } else { 0.28 }),
                12.,
                28.,
            ),
            ..surface(p.card, CARD)
        })
        .into()
}
