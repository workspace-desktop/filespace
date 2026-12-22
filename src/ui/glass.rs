//! The layers of the Workspace desktop's default theme: one gradient across the whole window,
//! a darker title bar, a sheet of glass under the sidebar, raised cards and buttons with a
//! bright upper edge, and text fields sunk into them.
//!
//! Widgets draw rectangles in flat colors as always. Before a frame goes to the screen, the
//! rectangles in the colors of a layer get its light: a small gradient texture and thin lines.
use crate::ui::Theme;
use crate::ui::theme::mix;
use egui::epaint::{Brush, ClippedShape, PathShape, PathStroke, RectShape};
use egui::{
    Color32, ColorImage, CornerRadius, Frame, Pos2, Rect, Shadow, Shape, Stroke, TextureHandle,
    TextureOptions, pos2,
};
use std::f32::consts::FRAC_PI_2;
use std::sync::Arc;

/// Pixels along each side of a texture. The screen blends between them.
const SIDE: usize = 12;

/// From the CSS of Workspace's default theme (`config/themes/workspace.css`).
fn window(dark: bool) -> [(f32, Color32); 3] {
    let rgb = Color32::from_rgb;
    let [start, middle, end] = if dark {
        [
            rgb(0x22, 0x25, 0x2c),
            rgb(0x19, 0x1b, 0x21),
            rgb(0x12, 0x14, 0x19),
        ]
    } else {
        [
            rgb(0xfb, 0xfb, 0xfc),
            rgb(0xf1, 0xf2, 0xf4),
            rgb(0xe3, 0xe5, 0xe9),
        ]
    };
    [(0.0, start), (0.46, middle), (1.0, end)]
}

/// The sidebar is a thin sheet of glass on the window.
fn sheet(dark: bool) -> impl Fn(Color32) -> Color32 {
    let glass = if dark {
        Color32::from_rgb(0x8f, 0xa3, 0xd8)
    } else {
        Color32::WHITE
    };
    move |color| mix(color, glass, 0.09)
}

/// The color of Workspace's panels, and the light on them.
fn panel(dark: bool) -> (Color32, Color32) {
    if dark {
        (
            Color32::from_rgb(0x13, 0x15, 0x1b),
            Color32::from_rgb(0xdf, 0xe6, 0xff),
        )
    } else {
        (Color32::from_rgb(0xfa, 0xfa, 0xfa), Color32::WHITE)
    }
}

fn title(dark: bool) -> impl Fn(Color32) -> Color32 {
    move |color| mix(color, panel(dark).0, 0.42)
}

fn menu(dark: bool) -> [(f32, Color32); 4] {
    let (tint, light) = panel(dark);
    [(0.0, 0.16), (0.46, 0.05), (0.64, 0.0), (1.0, 0.07)]
        .map(|(at, part)| (at, mix(tint, light, part)))
}

/// See-through, so the window's own gradient goes on below it.
fn card_glass(dark: bool) -> [(f32, Color32); 3] {
    let veil = if dark {
        Color32::from_rgba_unmultiplied(0x08, 0x09, 0x0c, 0x3d)
    } else {
        Color32::from_white_alpha(0x4d)
    };
    let light = panel(dark).1;
    [(0.0, 0.15), (0.7, 0.04), (1.0, 0.07)]
        .map(|(at, part)| (at, veil.blend(light.gamma_multiply(part))))
}

/// The one color that stands for each layer. A [`Theme`] has the first three.
pub struct Flat {
    pub window: Color32,
    pub sheet: Color32,
    pub menu: Color32,
    pub title: Color32,
    card: Color32,
}

pub fn flat(dark: bool) -> Flat {
    let window = window(dark)[1].1;
    Flat {
        window,
        sheet: sheet(dark)(window),
        menu: menu(dark)[1].1,
        title: title(dark)(window),
        card: window.blend(card_glass(dark)[1].1),
    }
}

/// Of the track of a switch that is on.
pub fn switch_on(theme: &Theme) -> Color32 {
    if theme.glass {
        mix(theme.accent, Color32::BLACK, 0.07)
    } else {
        theme.accent
    }
}

/// A raised pane for a group of things, if the theme has any.
pub fn card(theme: &Theme) -> Option<Frame> {
    theme.glass.then(|| {
        Frame::new()
            .fill(flat(theme.dark).card)
            .stroke(theme.rim())
            .corner_radius(theme.menu_radius.saturating_sub(2))
            .inner_margin(12)
    })
}

/// Whether windows are lit, for code that only has the context.
pub fn on(ctx: &egui::Context) -> bool {
    ctx.plugin_opt::<Glass>()
        .is_some_and(|glass| glass.lock().made_for.is_some())
}

/// The color at a position along the light. `stops` are positions and the color there.
fn at(stops: &[(f32, Color32)], position: f32) -> Color32 {
    let next = stops.iter().position(|(stop, _)| *stop >= position);
    let next = next.unwrap_or(stops.len() - 1).max(1);
    let ((from, a), (to, b)) = (stops[next - 1], stops[next]);
    mix(
        a,
        b,
        ((position - from) / (to - from).max(f32::EPSILON)).clamp(0.0, 1.0),
    )
}

/// A gradient in the direction of a CSS angle, on a rectangle `aspect` times as wide as high.
fn gradient(stops: &[(f32, Color32)], degrees: f32, aspect: f32) -> ColorImage {
    let (x, y) = degrees.to_radians().sin_cos();
    let (x, y) = (x * aspect, -y);
    let length = x.abs() + y.abs();
    let part = |i: usize| i as f32 / (SIDE - 1) as f32 - 0.5;
    let pixels = (0..SIDE * SIDE)
        .map(|i| {
            at(
                stops,
                (part(i % SIDE) * x + part(i / SIDE) * y) / length + 0.5,
            )
        })
        .collect();
    ColorImage::new([SIDE, SIDE], pixels)
}

struct Fill {
    /// The flat color to replace.
    color: Color32,
    /// What to multiply the texture with.
    tint: Color32,
    /// The gradient across one rectangle.
    brush: Arc<Brush>,
    /// It spans the window instead.
    across_window: bool,
    /// Thinner rectangles stay flat.
    thinnest: f32,
    /// The border, if it does not keep the one it has.
    border: Option<Color32>,
    /// Another border in place of one in this color.
    marked: Option<(Color32, Stroke)>,
    /// The line inside the upper border.
    top: Color32,
    /// The line this far inside the lower edge.
    bottom: (f32, Color32),
    /// Around the rectangle.
    glow: Color32,
}

impl Fill {
    fn new(color: Color32, brush: Arc<Brush>) -> Self {
        Self {
            color,
            tint: Color32::WHITE,
            brush,
            across_window: false,
            // egui draws the thinnest ones as lines, which have no texture.
            thinnest: 2.0,
            border: None,
            marked: None,
            top: Color32::TRANSPARENT,
            bottom: (0.0, Color32::TRANSPARENT),
            glow: Color32::TRANSPARENT,
        }
    }

    fn light(&self, rect: &RectShape, window: Rect) -> Shape {
        let mut stroke = rect.stroke;
        if let Some((color, marked)) = self.marked
            && stroke.color == color
        {
            stroke = marked;
        } else if let Some(color) = self.border {
            stroke = Stroke::new(1.0, color);
        }
        let mut shapes = Vec::new();
        if self.glow != Color32::TRANSPARENT {
            let shadow = Shadow {
                offset: [0, 2],
                blur: 8,
                spread: 0,
                color: self.glow,
            };
            shapes.push(shadow.as_shape(rect.rect, rect.corner_radius).into());
        }
        let mut lit = rect.clone();
        lit.stroke = Stroke::NONE;
        lit.fill = self.tint;
        lit.brush = Some(if self.across_window {
            Arc::new(Brush {
                fill_texture_id: self.brush.fill_texture_id,
                uv: Rect::from_min_max(uv(rect.rect.min, window), uv(rect.rect.max, window)),
            })
        } else {
            self.brush.clone()
        });
        shapes.push(lit.into());
        if !stroke.is_empty() {
            // egui can not draw a border on a texture, so that goes on top.
            let border = RectShape {
                fill: Color32::TRANSPARENT,
                stroke,
                ..rect.clone()
            };
            shapes.push(border.into());
        }
        let (inset, bottom) = self.bottom;
        for (inset, color, upper) in [(stroke.width + 0.5, self.top, true), (inset, bottom, false)]
        {
            if color != Color32::TRANSPARENT {
                shapes.push(edge(rect.rect, rect.corner_radius, inset, color, upper));
            }
        }
        if shapes.len() == 1 {
            shapes.remove(0)
        } else {
            Shape::Vec(shapes)
        }
    }
}

/// A line along the upper or lower edge that thins out around the corners, as the light on a
/// raised pane does.
fn edge(rect: Rect, corners: CornerRadius, inset: f32, color: Color32, upper: bool) -> Shape {
    const STEPS: usize = 6;
    let most = rect.size().min_elem() / 2.0;
    let rect = rect.shrink(inset);
    let (left, right, y, down) = if upper {
        (corners.nw, corners.ne, rect.top(), 1.0)
    } else {
        (corners.sw, corners.se, rect.bottom(), -1.0)
    };
    let radius = |corner: u8| (f32::from(corner).min(most) - inset).max(0.0);
    let (left, right) = (radius(left), radius(right));
    let corner = |x: f32, radius: f32, out: f32| {
        let steps = if radius > 0.0 { STEPS } else { 0 };
        (0..=steps).map(move |step| {
            let (sin, cos) = (FRAC_PI_2 * step as f32 / STEPS as f32).sin_cos();
            pos2(
                x + out * radius * (sin - 1.0),
                y + down * radius * (1.0 - cos),
            )
        })
    };
    let mut points: Vec<_> = corner(rect.left(), left, -1.0).collect();
    points.reverse();
    points.extend(corner(rect.right(), right, 1.0));
    let deepest = left.max(right).max(1.0);
    let stroke = PathStroke::new_uv(1.0, move |_, point| {
        color.gamma_multiply((1.0 - (point.y - y).abs() / deepest).clamp(0.0, 1.0))
    });
    PathShape::line(points, stroke).into()
}

#[derive(Default)]
struct Glass {
    /// What the rest was made for: dark or light, and the accent color.
    made_for: Option<(bool, Color32)>,
    fills: Vec<Fill>,
    /// How egui fills the part of a slider before its thumb, and what this makes of it.
    track: (Color32, Color32),
    /// How it draws the thumb.
    thumbs: Vec<(Color32, Stroke)>,
    /// Kept for the brushes, which only know their number.
    _textures: Vec<TextureHandle>,
}

/// Light the windows if the theme has `glass`.
pub fn apply(ctx: &egui::Context, theme: &Theme) {
    if !theme.glass {
        ctx.with_plugin(|glass: &mut Glass| *glass = Glass::default());
        return;
    }
    let glass = ctx.plugin_or_default::<Glass>();
    if glass.lock().made_for != Some((theme.dark, theme.accent)) {
        let new = Glass::new(ctx, theme);
        *glass.lock() = new;
    }
}

impl egui::Plugin for Glass {
    fn debug_name(&self) -> &'static str {
        "glass"
    }

    fn output_hook(&mut self, ctx: &egui::Context, output: &mut egui::FullOutput) {
        if self.fills.is_empty() {
            return;
        }
        let window = ctx.content_rect();
        for ClippedShape { shape, .. } in &mut output.shapes {
            self.light(shape, window);
        }
    }
}

impl Glass {
    fn new(ctx: &egui::Context, theme: &Theme) -> Self {
        let mut textures = Vec::new();
        let mut brush = |image, uv| {
            let texture = ctx.load_texture("glass", image, TextureOptions::LINEAR);
            let fill_texture_id = texture.id();
            textures.push(texture);
            Arc::new(Brush {
                fill_texture_id,
                uv,
            })
        };
        let whole = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
        let whole = Rect::from_min_max(uv(whole.min, whole), uv(whole.max, whole));
        let flat = flat(theme.dark);
        let style = ctx.style_of(egui::Theme::from_dark_mode(theme.dark));
        let widgets = &style.visuals.widgets;
        let white = |part: f32| Color32::WHITE.gamma_multiply(part);
        let black = |part: f32| Color32::BLACK.gamma_multiply(part);
        let across =
            |color, change: &dyn Fn(Color32) -> Color32, brush: &mut dyn FnMut(_, _) -> _| {
                let stops = window(theme.dark).map(|(at, color)| (at, change(color)));
                Fill {
                    across_window: true,
                    ..Fill::new(color, brush(gradient(&stops, 165.0, 1.5), whole))
                }
            };
        let mut fills = vec![
            across(flat.window, &|color| color, &mut brush),
            across(flat.sheet, &sheet(theme.dark), &mut brush),
            Fill {
                // The window's own outline gives the rest of its light.
                top: white(0.06),
                bottom: (0.5, theme.text.gamma_multiply(0.09)),
                ..across(flat.title, &title(theme.dark), &mut brush)
            },
        ];
        let mut inside = |color, stops: &[_], degrees, aspect| {
            Fill::new(color, brush(gradient(stops, degrees, aspect), whole))
        };
        fills.push(Fill {
            top: white(0.24),
            bottom: (1.5, white(0.05)),
            ..inside(flat.menu, &menu(theme.dark), 160.0, 0.7)
        });
        fills.push(Fill {
            top: white(0.16),
            ..inside(flat.card, &card_glass(theme.dark), 135.0, 1.5)
        });
        // Text fields lie in the shadow of their upper border.
        let field = style.visuals.text_edit_bg_color();
        let shade = [(0.0, 0.10), (0.18, 0.0), (1.0, 0.0)];
        fills.push(Fill {
            bottom: (-0.5, white(0.07)),
            marked: Some((
                theme.selection_text,
                Stroke::new(2.0, theme.accent.gamma_multiply(0.65)),
            )),
            ..inside(
                field,
                &shade.map(|(at, part)| (at, field.blend(black(part)))),
                180.0,
                1.0,
            )
        });
        let accent = theme.accent;
        let shaded = |part| mix(accent, Color32::BLACK, part);
        let bright = |part| mix(accent, Color32::WHITE, part);
        let button = [
            (0.0, bright(0.2)),
            (0.45, accent),
            (0.78, accent),
            (1.0, shaded(0.08)),
        ];
        fills.push(Fill {
            thinnest: 12.0,
            border: Some(shaded(0.08)),
            marked: Some((
                widgets.hovered.bg_stroke.color,
                Stroke::new(1.0, bright(0.42)),
            )),
            top: white(0.26),
            glow: accent.gamma_multiply(0.14),
            ..inside(accent, &button, 180.0, 1.0)
        });
        let switch = [(0.0, accent), (1.0, shaded(0.14))];
        fills.push(Fill {
            top: white(0.14),
            glow: accent.gamma_multiply(0.14),
            ..inside(switch_on(theme), &switch, 180.0, 1.0)
        });
        // Buttons keep their color, which fades toward the bottom.
        let fade = brush(
            ColorImage::new([1, 2], [255, 110].map(Color32::from_white_alpha).into()),
            Rect::from_min_max(pos2(0.5, 0.25), pos2(0.5, 0.75)),
        );
        fills.extend(
            [
                (&widgets.inactive, 0.15),
                (&widgets.hovered, 0.22),
                (&widgets.active, 0.0),
                (&widgets.open, 0.15),
            ]
            .map(|(widget, top)| Fill {
                tint: widget.weak_bg_fill,
                top: white(top),
                ..Fill::new(widget.weak_bg_fill, fade.clone())
            }),
        );
        Self {
            made_for: Some((theme.dark, accent)),
            fills,
            track: (theme.selection, accent),
            thumbs: [&widgets.inactive, &widgets.hovered, &widgets.active]
                .map(|look| (look.bg_fill, look.fg_stroke))
                .into(),
            _textures: textures,
        }
    }

    fn light(&self, shape: &mut Shape, window: Rect) {
        match shape {
            Shape::Vec(shapes) => shapes
                .iter_mut()
                .for_each(|shape| self.light(shape, window)),
            Shape::Circle(circle) if self.thumbs.contains(&(circle.fill, circle.stroke)) => {
                circle.fill = Color32::WHITE;
                circle.stroke = Stroke::new(1.0, Color32::from_black_alpha(31));
            }
            Shape::Rect(rect) if rect.fill == self.track.0 && rect.rect.height() < 10.0 => {
                rect.fill = self.track.1;
            }
            Shape::Rect(rect) if rect.brush.is_none() => {
                let size = rect.rect.size().min_elem();
                let mut fills = self.fills.iter();
                if let Some(fill) = fills.find(|f| f.color == rect.fill && size > f.thinnest) {
                    *shape = fill.light(rect, window);
                }
            }
            _ => {}
        }
    }
}

/// Where `point` of `whole` is in the texture, whose outer pixels lie on the edges of `whole`.
fn uv(point: Pos2, whole: Rect) -> Pos2 {
    let part = (point - whole.min) / whole.size().max(egui::Vec2::splat(1.0));
    let inside = (SIDE - 1) as f32 / SIDE as f32;
    let edge = 0.5 / SIDE as f32;
    pos2(edge + part.x * inside, edge + part.y * inside)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::vec2;

    #[test]
    fn a_gradient_runs_through_its_stops() {
        let stops = window(true);
        assert_eq!(at(&stops, 0.0), stops[0].1);
        assert_eq!(at(&stops, 0.46), stops[1].1);
        assert_eq!(at(&stops, 1.0), stops[2].1);
        let image = gradient(&stops, 165.0, 1.5);
        assert_eq!(image.pixels[0], stops[0].1);
        assert_eq!(image.pixels[SIDE * SIDE - 1], stops[2].1);
    }

    #[test]
    fn only_the_colors_of_the_theme_are_lit() {
        let ctx = egui::Context::default();
        let mut theme = Theme::system(true, Color32::BLUE);
        theme.take_layers();
        theme.glass = false;
        let brushes = |theme: &Theme| {
            apply(&ctx, theme);
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(200.0, 100.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                for (color, height) in [(theme.bg, 20.0), (Color32::RED, 20.0), (theme.bg, 1.0)] {
                    let size = vec2(50.0, height);
                    ui.painter()
                        .rect_filled(Rect::from_min_size(Pos2::ZERO, size), 0.0, color);
                }
            });
            output.textures_delta.clear();
            let shapes = output
                .shapes
                .into_iter()
                .filter_map(|shape| match shape.shape {
                    Shape::Rect(rect) => Some((rect.fill, rect.brush.is_some())),
                    _ => None,
                });
            shapes.collect::<Vec<_>>()
        };
        let flat = [(theme.bg, false), (Color32::RED, false), (theme.bg, false)];
        assert_eq!(brushes(&theme), flat);
        theme.glass = true;
        let lit = [(Color32::WHITE, true), flat[1], flat[2]];
        assert_eq!(brushes(&theme), lit);
        theme.glass = false;
        assert_eq!(brushes(&theme), flat);
    }

    #[test]
    fn every_layer_has_a_color_of_its_own() {
        for dark in [false, true] {
            let ctx = egui::Context::default();
            for accent in [[0xed, 0x5b, 0], [0x6f, 0x83, 0x96]] {
                let css = "/* Workspace */
                    :root { --theshell-panel-tint: light-dark(#fafafa, #13151b); }";
                let desktop = crate::desktop::DesktopSettings {
                    prefer_dark: Some(dark),
                    accent,
                    shell_theme: Some(crate::shell_theme::ShellTheme::parse(css)),
                    ..Default::default()
                };
                let accent = crate::ui::theme::apply(&ctx, &Default::default(), &desktop).accent;
                let glass = ctx.plugin::<Glass>();
                let glass = glass.lock();
                assert_eq!(glass.made_for, Some((dark, accent)));
                for (i, fill) in glass.fills.iter().enumerate() {
                    let first = glass.fills.iter().position(|f| f.color == fill.color);
                    assert_eq!(first, Some(i), "{dark} {accent:?}");
                }
            }
        }
    }

    #[test]
    fn an_edge_follows_the_corners_and_fades_there() {
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(100.0, 40.0));
        let corners = CornerRadius {
            nw: 10,
            ..CornerRadius::ZERO
        };
        let Shape::Path(path) = edge(rect, corners, 1.5, Color32::WHITE, true) else {
            panic!("not a line");
        };
        let points = &path.points;
        let near = |a: Pos2, b: Pos2| assert!((a - b).length() < 1e-3, "{a:?} {b:?}");
        near(points[0], pos2(1.5, 10.0));
        near(points[points.len() - 2], pos2(10.0, 1.5));
        near(points[points.len() - 1], pos2(98.5, 1.5));
        let egui::epaint::ColorMode::UV(color) = &path.stroke.color else {
            panic!("one color");
        };
        assert_eq!(color(rect, points[0]), Color32::TRANSPARENT);
        assert_eq!(color(rect, points[points.len() - 1]), Color32::WHITE);
    }

    #[test]
    fn a_lit_rectangle_keeps_its_border() {
        let ctx = egui::Context::default();
        let mut theme = Theme::system(true, Color32::BLUE);
        theme.take_layers();
        theme.glass = true;
        apply(&ctx, &theme);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let frame = Frame::new().fill(theme.popup).corner_radius(9);
            frame
                .stroke(Stroke::new(1.0, Color32::GREEN))
                .show(ui, |ui| {
                    ui.allocate_space(vec2(50.0, 20.0));
                });
        });
        output.textures_delta.clear();
        let meshes = ctx.tessellate(output.shapes, 1.0).into_iter();
        let meshes: Vec<_> = meshes
            .map(|mesh| match mesh.primitive {
                egui::epaint::Primitive::Mesh(mesh) => {
                    let green = |v: &egui::epaint::Vertex| v.color == Color32::GREEN;
                    let lit = mesh.texture_id != egui::TextureId::default();
                    (lit, mesh.vertices.iter().any(green))
                }
                egui::epaint::Primitive::Callback(_) => unreachable!(),
            })
            .collect();
        assert_eq!(meshes, [(true, false), (false, true)]);
    }

    #[test]
    fn a_window_gradient_continues_from_one_rectangle_to_the_next() {
        let window = Rect::from_min_size(Pos2::ZERO, vec2(100.0, 50.0));
        let edge = 0.5 / SIDE as f32;
        for (point, x, y) in [
            (window.min, edge, edge),
            (window.center(), 0.5, 0.5),
            (window.max, 1.0 - edge, 1.0 - edge),
        ] {
            assert!((uv(point, window) - pos2(x, y)).length() < 1e-5);
        }
    }
}
