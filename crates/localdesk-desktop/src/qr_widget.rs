use crate::state::Action;
use iced::{
    advanced::{layout, mouse, renderer, widget::Tree, Layout, Renderer as _, Widget},
    Color, Element, Length, Rectangle, Renderer, Size, Theme,
};
use localdesk_control::qr::{QrCode, QUIET_ZONE};
struct Matrix<'a>(&'a QrCode);

pub fn view(qr: &QrCode) -> Element<'_, Action> {
    Element::new(Matrix(qr))
}
impl Widget<Action, Theme, Renderer> for Matrix<'_> {
    fn size(&self) -> Size<Length> {
        Size::new(240.into(), 240.into())
    }
    fn layout(&mut self, _: &mut Tree, _: &Renderer, limits: &layout::Limits) -> layout::Node {
        let size = self.size();
        layout::Node::new(limits.resolve(size.width, size.height, Size::ZERO))
    }
    fn draw(
        &self,
        _: &Tree,
        r: &mut Renderer,
        _: &Theme,
        _: &renderer::Style,
        layout: Layout<'_>,
        _: mouse::Cursor,
        _: &Rectangle,
    ) {
        let b = layout.bounds();
        let n = self.0.size() + 2 * QUIET_ZONE;
        let step = (b.width.min(b.height) / n as f32).floor();
        let width = n as f32 * step;
        let left = (b.x + (b.width - width) * 0.5).round();
        let top = (b.y + (b.height - width) * 0.5).round();
        let mut square = |x, y, size, color: Color| {
            r.fill_quad(
                renderer::Quad {
                    bounds: Rectangle {
                        x,
                        y,
                        width: size,
                        height: size,
                    },
                    snap: true,
                    ..Default::default()
                },
                color,
            )
        };
        square(left, top, width, Color::WHITE);
        for y in 0..self.0.size() {
            for x in 0..self.0.size() {
                if self.0.is_dark(x, y) {
                    square(
                        left + (x + QUIET_ZONE) as f32 * step,
                        top + (y + QUIET_ZONE) as f32 * step,
                        step,
                        Color::BLACK,
                    )
                }
            }
        }
    }
}
