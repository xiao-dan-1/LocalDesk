use crate::core::Rectangle;

#[derive(Debug, Clone, PartialEq)]
pub enum Primitive {
    /// A path filled with some paint.
    Fill {
        /// The path to fill.
        path: tiny_skia::Path,
        /// The paint to use.
        paint: tiny_skia::Paint<'static>,
        /// The fill rule to follow.
        rule: tiny_skia::FillRule,
    },
    /// A path stroked with some paint.
    Stroke {
        /// The path to stroke.
        path: tiny_skia::Path,
        /// The paint to use.
        paint: tiny_skia::Paint<'static>,
        /// The stroke settings.
        stroke: tiny_skia::Stroke,
    },
}

impl Primitive {
    /// Returns the visible bounds of the [`Primitive`].
    pub fn visible_bounds(&self) -> Rectangle {
        self.paint_bounds().expand(1.0)
    }

    // Path bounds contain the centerline only. Square caps can extend
    // diagonally, and the miter limit bounds even very acute corners.
    pub(crate) fn paint_bounds(&self) -> Rectangle {
        use tiny_skia::{LineCap, LineJoin};

        let (path, padding) = match self {
            Self::Fill { path, .. } => (path, 0.0),
            Self::Stroke { path, stroke, .. } => {
                let cap = match stroke.line_cap {
                    LineCap::Square => std::f32::consts::SQRT_2,
                    _ => 1.0,
                };
                let join = match stroke.line_join {
                    LineJoin::Miter | LineJoin::MiterClip => stroke.miter_limit,
                    _ => 1.0,
                };
                (path, stroke.width * 0.5 * cap.max(join))
            }
        };
        let bounds = path.bounds();
        Rectangle {
            x: bounds.x(),
            y: bounds.y(),
            width: bounds.width(),
            height: bounds.height(),
        }
        .expand(padding)
    }
}
