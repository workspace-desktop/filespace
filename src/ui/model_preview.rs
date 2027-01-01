//! Lightweight orbit preview for bounded, geometry-only meshes.
mod gizmo;

use super::{Theme, dialogs};
use cgmath::{InnerSpace, Matrix3, Quaternion, Rad, Rotation3, Vector3};
use egui::{Color32, PointerButton, Sense, Stroke, Vec2, pos2, vec2};
use gizmo::{Gizmo, Hit};

#[derive(Clone, Copy)]
struct Snap {
    from: Quaternion<f32>,
    to: Quaternion<f32>,
    started: f64,
}

#[derive(Clone)]
pub struct ViewState {
    orientation: Quaternion<f32>, // model space to view space
    snap: Option<Snap>,
    drag_origin: Option<Hit>,
    zoom: f32,
    pan: Vec2,
    wire: bool,
}
impl Default for ViewState {
    fn default() -> Self {
        Self {
            orientation: Quaternion::from_angle_x(Rad(0.4)) * Quaternion::from_angle_y(Rad(-0.5)),
            snap: None,
            drag_origin: None,
            zoom: 1.,
            pan: Vec2::ZERO,
            wire: false,
        }
    }
}

impl ViewState {
    /// Drop transient drag/snap animations while preserving orientation, zoom, pan, and wireframe.
    pub fn clear_interaction(&mut self) {
        self.snap = None;
        self.drag_origin = None;
    }

    fn orbit_gizmo(&mut self, delta: Vec2) {
        let turn = Quaternion::from_angle_x(Rad(delta.y * 0.007))
            * Quaternion::from_angle_y(Rad(delta.x * 0.007));
        self.orientation = (turn * self.orientation).normalize();
    }

    fn orbit_model(&mut self, delta: Vec2) {
        // Keep the ordinary turntable drag around model Y. Its pitch axis follows
        // the horizon, including any roll the user introduced with the gizmo.
        let up = self.orientation * Vector3::unit_y();
        let horizontal = up.x.hypot(up.y);
        let right = if horizontal > 1e-5 {
            Vector3::new(up.y / horizontal, -up.x / horizontal, 0.)
        } else {
            Vector3::unit_x()
        };
        let pitch = up.z.atan2(horizontal);
        let pole = std::f32::consts::FRAC_PI_2;
        let tilt = (pitch + delta.y * 0.01).clamp(-pole, pole) - pitch;
        self.orientation = (Quaternion::from_axis_angle(right, Rad(tilt))
            * self.orientation
            * Quaternion::from_angle_y(Rad(delta.x * 0.01)))
        .normalize();
    }

    fn roll(&mut self, angle: f32) {
        self.orientation = (Quaternion::from_angle_z(Rad(angle)) * self.orientation).normalize();
    }

    fn advance_snap(&mut self, now: f64, duration: f32) -> bool {
        let Some(snap) = self.snap else {
            return false;
        };
        let elapsed = (now - snap.started).max(0.) as f32;
        if elapsed >= duration {
            self.orientation = snap.to;
            self.snap = None;
            false
        } else {
            let t = elapsed / duration;
            self.orientation = snap.from.slerp(snap.to, t * t * (3. - 2. * t));
            true
        }
    }
}

fn ring_angle(previous: Vec2, current: Vec2) -> f32 {
    if previous.length_sq() < 4. || current.length_sq() < 4. {
        return 0.;
    }
    // Screen Y increases downwards. atan2 also keeps the angle continuous across ±π.
    (previous.y * current.x - previous.x * current.y).atan2(previous.dot(current))
}

fn navigate(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    state: &mut ViewState,
    show_gizmo: bool,
) -> Option<(Gizmo, Option<Hit>)> {
    let response = ui.allocate_rect(rect, Sense::click_and_drag());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Image, true, "3D preview"));
    let now = ui.input(|i| i.time);
    let snap_duration = if ui.style().animation_time > 0. {
        0.18
    } else {
        0.
    };
    if state.advance_snap(now, snap_duration) {
        ui.ctx().request_repaint();
    }
    let sphere = |orientation| {
        show_gizmo
            .then(|| Gizmo::in_view(rect, orientation))
            .flatten()
    };
    let gizmo = sphere(state.orientation);
    let hit_at = |p| gizmo.as_ref()?.hit(p);

    // One gesture owner for the viewport. Classify the original press, so crossing
    // the sphere's edge during a drag never hands it off to the other control.
    if response.drag_started() {
        state.drag_origin = ui.input(|i| i.pointer.press_origin()).and_then(hit_at);
        state.snap = None;
    }
    if response.dragged() {
        let delta = response.drag_delta();
        let shift = ui.input(|i| i.modifiers.shift);
        match state.drag_origin {
            Some(Hit::Ring) => {
                if let (Some(gizmo), Some(pos)) = (&gizmo, response.interact_pointer_pos()) {
                    let current = pos - gizmo.center;
                    state.roll(ring_angle(current - delta, current));
                }
            }
            Some(_) if shift => state.roll(-delta.x * 0.012),
            Some(_) => state.orbit_gizmo(delta),
            None if shift => state.pan += delta,
            None => state.orbit_model(delta),
        }
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
    } else if response.clicked_by(PointerButton::Primary) {
        match response.interact_pointer_pos().and_then(hit_at) {
            Some(Hit::Ball(pole)) => {
                state.snap = Some(Snap {
                    from: state.orientation,
                    to: pole.snap(state.orientation),
                    started: now,
                });
                if state.advance_snap(now, snap_duration) {
                    ui.ctx().request_repaint();
                }
            }
            None if response.double_clicked() => *state = ViewState::default(),
            _ => {}
        }
    }
    if response.hovered() {
        let (scroll, pinch) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
        state.zoom = (state.zoom * (scroll * 0.003).exp() * pinch).clamp(0.1, 12.);
    }
    sphere(state.orientation).map(|gizmo| {
        let hovered = response.hover_pos().and_then(|pos| gizmo.hit(pos));
        if let Some(hit) = hovered
            && !response.dragged()
        {
            response
                .on_hover_cursor(hit.cursor())
                .on_hover_text_at_pointer(dialogs::no_lone_word(
                    ui.ctx(),
                    &hit.tooltip(state.orientation),
                ));
        }
        (gizmo, hovered)
    })
}

/// `show_model` is the "Show 3D model" checkbox; unticking it switches to the file's text.
pub fn show(
    ui: &mut egui::Ui,
    model: &crate::fs::mesh::Model,
    state: &mut ViewState,
    show_model: &mut bool,
    show_gizmo: bool,
    theme: &Theme,
) {
    egui::Frame::NONE.inner_margin(8.).show(ui, |ui| {
        show_inner(ui, model, state, show_model, show_gizmo, theme)
    });
}
fn show_inner(
    ui: &mut egui::Ui,
    model: &crate::fs::mesh::Model,
    state: &mut ViewState,
    show_model: &mut bool,
    show_gizmo: bool,
    theme: &Theme,
) {
    ui.horizontal_wrapped(|ui| {
        dialogs::check_box(ui, show_model, "Show 3D model");
        if ui.button("Reset view").clicked() {
            *state = ViewState::default();
        }
        ui.checkbox(&mut state.wire, "Wireframe");
    });
    ui.label(
        egui::RichText::new(dialogs::no_lone_word_in(
            ui,
            &format!("{} triangles · Geometry only", model.triangles.len()),
            egui::TextStyle::Small,
        ))
        .small()
        .color(theme.text_dim),
    );
    if let Some(note) = &model.note {
        let note = dialogs::no_lone_word_in(ui, note, egui::TextStyle::Small);
        ui.label(egui::RichText::new(note).small().color(theme.warning));
    }
    let how = "Drag to rotate · Scroll to zoom · Shift-drag to pan";
    let how = dialogs::no_lone_word_in(ui, how, egui::TextStyle::Small);
    ui.label(egui::RichText::new(how).small().color(theme.text_dim));
    let rect = ui.available_rect_before_wrap();
    let overlay = navigate(ui, rect, state, show_gizmo);
    let rotation = Matrix3::from(state.orientation);
    let rotate = |p: [f32; 3]| -> [f32; 3] { (rotation * Vector3::from(p)).into() };
    let mut triangles: Vec<_> = model.triangles.iter().map(|t| t.map(rotate)).collect();
    triangles.sort_unstable_by(|a, b| {
        let z = |t: &[[f32; 3]; 3]| t.iter().map(|p| p[2]).sum::<f32>();
        z(a).total_cmp(&z(b))
    });
    let scale = rect.width().min(rect.height()) * 0.52 * state.zoom;
    let project = |p: [f32; 3]| rect.center() + state.pan + vec2(p[0], -p[1]) * scale;
    let painter = ui.painter().with_clip_rect(rect);
    let mut mesh = egui::Mesh::default();
    for tri in triangles {
        let points = tri.map(project);
        if state.wire {
            for i in 0..3 {
                painter.line_segment(
                    [points[i], points[(i + 1) % 3]],
                    Stroke::new(1., theme.text_dim),
                );
            }
        } else {
            let a = std::array::from_fn::<_, 3, _>(|i| tri[1][i] - tri[0][i]);
            let b = std::array::from_fn::<_, 3, _>(|i| tri[2][i] - tri[0][i]);
            let n = [
                a[1] * b[2] - a[2] * b[1],
                a[2] * b[0] - a[0] * b[2],
                a[0] * b[1] - a[1] * b[0],
            ];
            let len = n.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-10);
            let shade = 0.3
                + 0.7
                    * ((n[0] * 0.25 + n[1] * 0.4 + n[2] * 0.88) / len)
                        .abs()
                        .min(1.);
            let color = Color32::from_rgb(
                (165. * shade) as u8,
                (185. * shade) as u8,
                (210. * shade) as u8,
            );
            let i = mesh.vertices.len() as u32;
            for pos in points {
                mesh.vertices.push(egui::epaint::Vertex {
                    pos,
                    uv: pos2(0., 0.),
                    color,
                });
            }
            mesh.indices.extend_from_slice(&[i, i + 1, i + 2]);
        }
    }
    if !state.wire {
        painter.add(egui::Shape::mesh(mesh));
    }
    if let Some((gizmo, hovered)) = overlay {
        gizmo.paint(&painter, theme, hovered);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_and_modifier_roll_about_view_z_after_an_orbit() {
        let mut state = ViewState::default();
        let start = state.orientation;
        state.orbit_gizmo(vec2(51., -28.));
        let before = state.orientation;
        assert!(start.dot(before) < 0.999);
        let clockwise = ring_angle(vec2(40., 0.), vec2(0., 40.));
        assert!((clockwise + std::f32::consts::FRAC_PI_2).abs() < 1e-6);
        state.roll(clockwise);
        for axis in [Vector3::unit_x(), Vector3::unit_y(), Vector3::unit_z()] {
            let v = before * axis;
            assert!((state.orientation * axis - Vector3::new(v.y, -v.x, v.z)).magnitude() < 1e-5);
        }
        assert_eq!(ring_angle(Vec2::ZERO, vec2(4., 1.)), 0.);
        assert!(ring_angle(vec2(-40., 1.), vec2(-40., -1.)).abs() < 0.06);
    }

    #[test]
    fn shift_drag_keeps_its_owner_across_the_sphere_boundary() {
        let view = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(400., 320.));
        let initial = ViewState::default();
        let center = Gizmo::in_view(view, initial.orientation).unwrap().center;
        let outside = center - vec2(90., 0.);
        for (start, end, visible, rolls) in [
            (center, outside, true, true),
            (outside, center, true, false),
            (center, outside, false, false),
        ] {
            let ctx = egui::Context::default();
            let mut state = initial.clone();
            let modifiers = egui::Modifiers::SHIFT;
            let button = |pos, pressed| egui::Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers,
            };
            for events in [
                vec![egui::Event::ModifiersChanged(modifiers)],
                vec![egui::Event::PointerMoved(start), button(start, true)],
                vec![egui::Event::PointerMoved(end)],
                vec![button(end, false)],
            ] {
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(view),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        navigate(ui, view, &mut state, visible);
                    },
                );
                out.textures_delta.clear();
            }
            if rolls {
                assert_eq!(state.pan, Vec2::ZERO);
                let mut expected = initial.clone();
                expected.roll(-(end.x - start.x) * 0.012);
                assert!((state.orientation.dot(expected.orientation).abs() - 1.).abs() < 1e-5);
            } else {
                assert_eq!(state.pan, end - start);
                assert_eq!(state.orientation, initial.orientation);
            }
        }
    }

    #[test]
    fn snap_uses_short_arc_and_lands_exactly_with_or_without_animation() {
        let mut state = ViewState::default();
        let start = state.orientation;
        let target = -(Quaternion::from_angle_y(Rad(0.3)) * start);
        let snap = Snap {
            from: start,
            to: target,
            started: 0.,
        };
        state.snap = Some(snap);
        assert!(state.advance_snap(0.1, 0.2));
        let expected = Quaternion::from_angle_y(Rad(0.15)) * start;
        assert!((state.orientation.dot(expected).abs() - 1.).abs() < 1e-5);
        assert!(!state.advance_snap(1., 0.2));
        assert_eq!(state.orientation, target);
        assert!(state.snap.is_none());
        state.snap = Some(snap);
        assert!(!state.advance_snap(0., 0.));
        assert_eq!(state.orientation, target);
    }
}
