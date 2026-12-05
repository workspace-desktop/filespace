//! Orthographic projection and picking for the orientation sphere. The mesh renderer
//! and the handles both use camera-space +Z towards the viewer and +Y upwards.
use super::Theme;
use cgmath::{Matrix3, Quaternion, Vector3};
use egui::{Align2, Color32, CursorIcon, FontId, Painter, Pos2, Rect, Stroke, Vec2, vec2};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Axis {
    X,
    Y,
    Z,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Pole {
    axis: Axis,
    positive: bool,
}

impl Pole {
    fn direction(self) -> Vector3<f32> {
        let v = match self.axis {
            Axis::X => Vector3::unit_x(),
            Axis::Y => Vector3::unit_y(),
            Axis::Z => Vector3::unit_z(),
        };
        if self.positive { v } else { -v }
    }

    fn opposite(self) -> Self {
        Self {
            positive: !self.positive,
            ..self
        }
    }

    fn destination(self, orientation: Quaternion<f32>) -> Self {
        // Within one degree of this side, offer the view from the other side.
        if (orientation * self.direction()).z > 1_f32.to_radians().cos() {
            self.opposite()
        } else {
            self
        }
    }

    pub(super) fn snap(self, orientation: Quaternion<f32>) -> Quaternion<f32> {
        let normal = self.destination(orientation).direction();
        let up = if normal.y != 0. {
            -normal.y * Vector3::unit_z()
        } else {
            Vector3::unit_y()
        };
        Matrix3::look_to_lh(normal, up).into()
    }

    fn name(self) -> &'static str {
        match (self.axis, self.positive) {
            (Axis::X, true) => "Right (+X)",
            (Axis::X, false) => "Left (−X)",
            (Axis::Y, true) => "Top (+Y)",
            (Axis::Y, false) => "Bottom (−Y)",
            (Axis::Z, true) => "Front (+Z)",
            (Axis::Z, false) => "Back (−Z)",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Hit {
    Ball(Pole),
    Body,
    Ring,
}

impl Hit {
    pub(super) fn cursor(self) -> CursorIcon {
        match self {
            Self::Ball(_) => CursorIcon::PointingHand,
            Self::Body | Self::Ring => CursorIcon::Grab,
        }
    }

    pub(super) fn tooltip(self, orientation: Quaternion<f32>) -> String {
        match self {
            Self::Ball(pole) => {
                let target = pole.destination(orientation);
                let action = if target == pole { "snap" } else { "flip" };
                format!(
                    "{} · Click to {action}\nDrag to orbit · Shift-drag horizontally to roll",
                    target.name()
                )
            }
            Self::Body => "Drag to orbit · Shift-drag horizontally to roll".into(),
            Self::Ring => "Drag around the ring to roll".into(),
        }
    }
}

#[derive(Clone, Copy)]
struct Ball {
    pole: Pole,
    center: Pos2,
    depth: f32,
}

pub(super) struct Gizmo {
    pub center: Pos2,
    radius: f32,
    balls: [Ball; 6],
}

impl Gizmo {
    pub(super) fn in_view(view: Rect, orientation: Quaternion<f32>) -> Option<Self> {
        // All sizes are logical points so egui scales both drawing and input together.
        let radius = 49_f32.min((view.width().min(view.height()) - 12.) * 0.5);
        if radius < 20. {
            return None;
        }
        let center = view.right_top() + vec2(-radius - 6., radius + 6.);
        let mut balls = std::array::from_fn(|i| {
            let pole = Pole {
                axis: [Axis::X, Axis::Y, Axis::Z][i / 2],
                positive: i % 2 == 0,
            };
            let v = orientation * pole.direction();
            Ball {
                pole,
                center: center + vec2(v.x, -v.y) * radius * 0.61,
                depth: v.z,
            }
        });
        balls.sort_by(|a, b| a.depth.total_cmp(&b.depth));
        Some(Self {
            center,
            radius,
            balls,
        })
    }

    fn ball_radius(&self, pole: Pole) -> f32 {
        self.radius * if pole.positive { 0.19 } else { 0.13 }
    }

    pub(super) fn hit(&self, point: Pos2) -> Option<Hit> {
        let d = self.center.distance(point);
        if d > self.radius {
            return None;
        }
        if d >= self.radius * 0.83 {
            return Some(Hit::Ring);
        }
        // Reverse paint order makes the visible ball win when looking straight down an axis.
        for b in self.balls.iter().rev() {
            if b.center.distance(point) <= self.ball_radius(b.pole) + 1. {
                return Some(Hit::Ball(b.pole));
            }
        }
        Some(Hit::Body)
    }

    pub(super) fn paint(&self, painter: &Painter, theme: &Theme, hovered: Option<Hit>) {
        let r = self.radius;
        let c = self.center;
        let rim = if hovered == Some(Hit::Ring) {
            theme.accent
        } else {
            theme.separator
        };
        painter.circle(c, r, theme.bg, Stroke::new(1.2, rim));
        let edge = if hovered == Some(Hit::Body) {
            theme.text_dim
        } else {
            theme.separator
        };
        painter.circle(c, r * 0.83, theme.surface, Stroke::new(1., edge));

        // A soft off-center highlight gives the sphere volume without baking it to pixels.
        let mut shading = egui::Mesh::default();
        shading.colored_vertex(
            c - vec2(r * 0.18, r * 0.24),
            theme.surface.lerp_to_gamma(theme.text, 0.13),
        );
        for n in 0..40 {
            let edge = Vec2::angled(n as f32 * std::f32::consts::TAU / 40.);
            shading.colored_vertex(c + edge * (r * 0.83 - 1.), theme.surface);
            shading.add_triangle(0, n + 1, (n + 1) % 40 + 1);
        }
        painter.add(egui::Shape::mesh(shading));
        for b in &self.balls {
            let (glyph, color) = match b.pole.axis {
                Axis::X => ("X", Color32::from_rgb(246, 115, 123)),
                Axis::Y => ("Y", Color32::from_rgb(130, 212, 129)),
                Axis::Z => ("Z", Color32::from_rgb(118, 173, 255)),
            };
            let fill = if b.pole.positive {
                color
            } else {
                theme.surface.lerp_to_gamma(color, 0.48)
            };
            painter.line_segment([c, b.center], Stroke::new(1.6, fill));
            let selected = hovered == Some(Hit::Ball(b.pole));
            let stroke = if selected {
                Stroke::new(2., theme.text)
            } else {
                Stroke::new(1., theme.bg)
            };
            painter.circle(b.center, self.ball_radius(b.pole), fill, stroke);
            if b.pole.positive {
                painter.text(
                    b.center,
                    Align2::CENTER_CENTER,
                    glyph,
                    FontId::proportional(r * 0.25),
                    Color32::from_gray(25),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cgmath::InnerSpace;

    #[test]
    fn all_six_snaps_are_upright_and_clicking_the_visible_pole_flips() {
        let start = super::super::ViewState::default().orientation;
        let view = Rect::from_min_size(Pos2::ZERO, vec2(400., 320.));
        for axis in [Axis::X, Axis::Y, Axis::Z] {
            for positive in [false, true] {
                let pole = Pole { axis, positive };
                let q = pole.snap(start);
                let normal = pole.direction();
                assert!((q * normal - Vector3::unit_z()).magnitude() < 1e-5);
                let up = if axis == Axis::Y {
                    -normal.y * Vector3::unit_z()
                } else {
                    Vector3::unit_y()
                };
                assert!((q * up - Vector3::unit_y()).magnitude() < 1e-5);

                let gizmo = Gizmo::in_view(view, q).unwrap();
                assert!(gizmo.hit(gizmo.center) == Some(Hit::Ball(pole)));
                let flipped = pole.snap(q);
                assert!((flipped * normal + Vector3::unit_z()).magnitude() < 1e-5);
            }
        }
    }
}
