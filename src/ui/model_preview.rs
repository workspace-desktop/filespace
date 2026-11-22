//! Lightweight orbit preview for bounded, geometry-only meshes.
use egui::{Color32, Sense, Stroke, pos2, vec2};
#[derive(Clone)]
pub struct ViewState {
    yaw: f32,
    pitch: f32,
    zoom: f32,
    pan: egui::Vec2,
    wire: bool,
}
impl Default for ViewState {
    fn default() -> Self {
        Self {
            yaw: -0.5,
            pitch: 0.4,
            zoom: 1.,
            pan: egui::Vec2::ZERO,
            wire: false,
        }
    }
}
/// `show_model` is the "Show 3D model" checkbox; unticking it switches to the file's text.
pub fn show(
    ui: &mut egui::Ui,
    model: &crate::fs::mesh::Model,
    state: &mut ViewState,
    show_model: &mut bool,
    theme: &super::Theme,
) {
    egui::Frame::NONE
        .inner_margin(8.)
        .show(ui, |ui| show_inner(ui, model, state, show_model, theme));
}
fn show_inner(
    ui: &mut egui::Ui,
    model: &crate::fs::mesh::Model,
    state: &mut ViewState,
    show_model: &mut bool,
    theme: &super::Theme,
) {
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(show_model, "Show 3D model");
        if ui.button("Reset view").clicked() {
            *state = ViewState::default();
        }
        ui.checkbox(&mut state.wire, "Wireframe");
    });
    ui.label(
        egui::RichText::new(format!(
            "{} triangles · Geometry only",
            model.triangles.len()
        ))
        .small()
        .color(theme.text_dim),
    );
    if let Some(note) = &model.note {
        ui.label(egui::RichText::new(note).small().color(theme.warning));
    }
    ui.label(
        egui::RichText::new("Drag to rotate · Scroll to zoom · Shift-drag to pan")
            .small()
            .color(theme.text_dim),
    );
    let rect = ui.available_rect_before_wrap();
    let response = ui.allocate_rect(rect, Sense::click_and_drag());
    if response.double_clicked() {
        *state = ViewState::default();
    }
    if response.dragged() {
        let delta = response.drag_delta();
        if ui.input(|i| i.modifiers.shift) {
            state.pan += delta;
        } else {
            state.yaw += delta.x * 0.01;
            state.pitch = (state.pitch + delta.y * 0.01).clamp(-1.55, 1.55);
        }
    }
    if response.hovered() {
        let (scroll, pinch) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
        state.zoom = (state.zoom * (scroll * 0.003).exp() * pinch).clamp(0.1, 12.);
    }
    let (sy, cy) = state.yaw.sin_cos();
    let (sp, cp) = state.pitch.sin_cos();
    let rotate = |p: [f32; 3]| {
        let x = p[0] * cy + p[2] * sy;
        let z = -p[0] * sy + p[2] * cy;
        [x, p[1] * cp - z * sp, p[1] * sp + z * cp]
    };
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
}
