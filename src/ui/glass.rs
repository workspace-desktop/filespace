//! The light on the windows of the Workspace desktop's default theme: one gradient across the
//! whole window, lit menus, and buttons that are brighter at the top.
//!
//! Widgets draw rectangles in the flat colors of the [`Theme`] as always. Before a frame goes
//! to the screen, the rectangles in those colors get a small gradient texture.
use crate::ui::Theme;
use crate::ui::theme::mix;
use egui::epaint::{Brush, ClippedShape};
use egui::{Color32, ColorImage, Pos2, Rect, Shape, TextureHandle, TextureOptions, pos2};
use std::sync::Arc;

/// Pixels along each side of a texture. The screen blends between them.
const SIDE: usize = 12;

/// Positions along the light and the color there.
type Stops = [(f32, Color32); 4];

/// From the CSS of Workspace's default theme (`config/themes/workspace.css`).
fn window(dark: bool) -> Stops {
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
    [(0.0, start), (0.46, middle), (1.0, end), (1.0, end)]
}

/// The sidebar and the bars are a thin sheet of glass on the window.
fn sheet(dark: bool) -> impl Fn(Color32) -> Color32 {
    let glass = if dark {
        Color32::from_rgb(0x8f, 0xa3, 0xd8)
    } else {
        Color32::WHITE
    };
    move |color| mix(color, glass, 0.09)
}

fn menu(dark: bool) -> Stops {
    let (tint, light) = if dark {
        (
            Color32::from_rgb(0x13, 0x15, 0x1b),
            Color32::from_rgb(0xdf, 0xe6, 0xff),
        )
    } else {
        (Color32::from_rgb(0xfa, 0xfa, 0xfa), Color32::WHITE)
    };
    [(0.0, 0.16), (0.46, 0.05), (0.64, 0.0), (1.0, 0.07)]
        .map(|(at, part)| (at, mix(tint, light, part)))
}

/// The one color that stands for each gradient in a [`Theme`]: window, bars and menus.
pub fn flat(dark: bool) -> (Color32, Color32, Color32) {
    let middle = window(dark)[1].1;
    (middle, sheet(dark)(middle), menu(dark)[1].1)
}

fn at(stops: &Stops, position: f32) -> Color32 {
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
fn gradient(stops: &Stops, degrees: f32, aspect: f32) -> ColorImage {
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
    texture: TextureHandle,
    /// The gradient spans the window, not the rectangle.
    across_window: bool,
}

/// Does nothing until [`apply`] is called with a theme that has `glass`.
#[derive(Default)]
struct Glass(Vec<Fill>);

pub fn apply(ctx: &egui::Context, theme: &Theme) {
    let mut fills = Vec::new();
    if theme.glass {
        let load = |image| ctx.load_texture("glass", image, TextureOptions::LINEAR);
        let mut add = |color, image, across_window| {
            fills.push(Fill {
                color,
                tint: Color32::WHITE,
                texture: load(image),
                across_window,
            });
        };
        let window = window(theme.dark);
        let sheet = sheet(theme.dark);
        let bars = window.map(|(at, color)| (at, sheet(color)));
        add(theme.bg, gradient(&window, 165.0, 1.5), true);
        add(theme.surface, gradient(&bars, 165.0, 1.5), true);
        add(theme.popup, gradient(&menu(theme.dark), 160.0, 0.7), false);
        // Buttons keep their color, which fades toward the bottom.
        let fade = [(0.0, 255), (1.0, 110), (1.0, 110), (1.0, 110)];
        let fade = fade.map(|(at, alpha)| (at, Color32::from_white_alpha(alpha)));
        let texture = load(gradient(&fade, 180.0, 1.0));
        let widgets = &ctx
            .style_of(egui::Theme::from_dark_mode(theme.dark))
            .visuals
            .widgets;
        for widget in [
            &widgets.inactive,
            &widgets.hovered,
            &widgets.active,
            &widgets.open,
        ] {
            fills.push(Fill {
                color: widget.weak_bg_fill,
                tint: widget.weak_bg_fill,
                texture: texture.clone(),
                across_window: false,
            });
        }
    }
    ctx.plugin_or_default::<Glass>().lock().0 = fills;
}

impl egui::Plugin for Glass {
    fn debug_name(&self) -> &'static str {
        "glass"
    }

    fn output_hook(&mut self, ctx: &egui::Context, output: &mut egui::FullOutput) {
        if self.0.is_empty() {
            return;
        }
        let window = ctx.content_rect();
        for ClippedShape { shape, .. } in &mut output.shapes {
            self.light(shape, window);
        }
    }
}

impl Glass {
    fn light(&self, shape: &mut Shape, window: Rect) {
        match shape {
            Shape::Vec(shapes) => shapes
                .iter_mut()
                .for_each(|shape| self.light(shape, window)),
            Shape::Rect(rect) if rect.brush.is_none() => {
                let Some(fill) = self.0.iter().find(|fill| fill.color == rect.fill) else {
                    return;
                };
                let whole = if fill.across_window {
                    window
                } else {
                    rect.rect
                };
                rect.fill = fill.tint;
                rect.brush = Some(Arc::new(Brush {
                    fill_texture_id: fill.texture.id(),
                    uv: Rect::from_min_max(uv(rect.rect.min, whole), uv(rect.rect.max, whole)),
                }));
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
    use egui::{Frame, vec2};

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
        (theme.bg, theme.surface, theme.popup) = flat(true);
        let brushes = |theme: &Theme| {
            apply(&ctx, theme);
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(200.0, 100.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                for color in [theme.bg, Color32::RED] {
                    Frame::new()
                        .fill(color)
                        .show(ui, |ui| ui.allocate_space(vec2(50.0, 20.0)));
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
        assert_eq!(brushes(&theme), [(theme.bg, false), (Color32::RED, false)]);
        theme.glass = true;
        assert_eq!(
            brushes(&theme),
            [(Color32::WHITE, true), (Color32::RED, false)]
        );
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
