//! The light on Filespace's windows on the Workspace desktop: gradients, borders and shadows as
//! its theme has them for each part. See [`crate::shell_theme`].
//!
//! Widgets draw rectangles in flat colors as always. Before a frame goes to the screen, the
//! rectangles in the color of a part get its light: a small gradient texture and thin lines.
use crate::shell_theme::{EDGE, Look, Part, Parts, Rgba, SIDE, color32};
use crate::ui::Theme;
use egui::epaint::{
    Brush, ClippedShape, PathShape, PathStroke, RectShape, shape_transform::adjust_colors,
};
use egui::layers::{GraphicLayers, ShapeIdx};
use egui::{
    Color32, ColorImage, CornerRadius, Frame, Pos2, Rect, Shadow, Shape, Stroke, TextureHandle,
    TextureOptions, Ui, pos2,
};
use std::f32::consts::FRAC_PI_2;
use std::sync::Arc;

/// A raised pane for a group of things, if the theme has any.
pub fn card(theme: &Theme) -> Option<Frame> {
    let card = &theme.parts.as_ref()?.card;
    Some(
        Frame::new()
            .fill(card.flat)
            .stroke(card.border)
            .corner_radius(card.radius().min(theme.menu_radius))
            .inner_margin(12),
    )
}

/// What the theme makes of each part, for code that only has the context.
pub fn parts(ctx: &egui::Context) -> Option<Arc<Parts>> {
    ctx.plugin_opt::<Glass>()?.lock().made_for.clone()
}

/// Give shapes their light that don't go to the screen with the others.
pub fn light(ctx: &egui::Context, shapes: &mut [ClippedShape]) {
    if let Some(glass) = ctx.plugin_opt::<Glass>() {
        let (glass, window) = (glass.lock(), ctx.content_rect());
        for ClippedShape { shape, .. } in shapes {
            glass.light(shape, window);
        }
    }
}

/// The background of a part. The screen blends between the pixels.
fn texture(look: &Look) -> ColorImage {
    let part = |i: usize| i as f32 / (SIDE - 1) as f32;
    let pixels = (0..SIDE * SIDE).map(|i| color32(look.at(part(i % SIDE), part(i / SIDE))));
    ColorImage::new([SIDE, SIDE], pixels.collect())
}

/// One layer of color on a rectangle.
#[derive(Clone)]
struct Coat {
    color: Color32,
    /// Instead of the color.
    gradient: Option<Arc<Brush>>,
    /// The gradient spans the window, not the rectangle.
    across_window: bool,
    /// How much smaller this is than the rectangle: at the top, and at the other sides.
    inset: (f32, f32),
}

impl Coat {
    fn shape(&self, rect: &RectShape, window: Rect) -> Shape {
        let mut shape = rect.clone();
        let (top, sides) = self.inset;
        shape.rect = shape.rect.shrink(sides);
        shape.rect.min.y += top - sides;
        shape.stroke = Stroke::NONE;
        shape.fill = self.color;
        if let Some(brush) = &self.gradient {
            shape.fill = Color32::WHITE;
            shape.brush = Some(if self.across_window {
                let corners = [rect.rect.min, rect.rect.max].map(|corner| uv(corner, window));
                Arc::new(Brush {
                    fill_texture_id: brush.fill_texture_id,
                    uv: Rect::from_min_max(corners[0], corners[1]),
                })
            } else {
                brush.clone()
            });
        }
        shape.into()
    }
}

/// Places in [`Look::border`].
const TOP: usize = 0;
const RIGHT: usize = 1;
const BOTTOM: usize = 2;
const LEFT: usize = 3;

/// A line along an edge.
#[derive(Debug, PartialEq)]
struct Line {
    /// In the order of [`Look::border`].
    side: usize,
    /// From the edge to the middle of the line, inward.
    inset: f32,
    stroke: Stroke,
}

impl Line {
    /// Nothing if it can not be seen.
    fn new(side: usize, inset: f32, stroke: Stroke) -> Option<Self> {
        (!stroke.is_empty() && stroke.color.a() > 1).then_some(Self {
            side,
            inset,
            stroke,
        })
    }
}

struct Fill {
    /// The flat color to replace.
    color: Color32,
    /// Only with a border in this color.
    marked: Option<Color32>,
    /// Thinner rectangles stay flat.
    thinnest: f32,
    coats: Vec<Coat>,
    /// Instead of the border that the rectangle has.
    border: Option<Stroke>,
    /// The border that the rectangle has if it is the theme's.
    usual: Stroke,
    around: (f32, Rgba),
    /// Those of the theme for each side.
    borders: [(f32, Rgba); 4],
    lines: Vec<Line>,
    /// A border inside of the border.
    ring: Stroke,
    /// Around the rectangle, and how much smaller it is than that.
    glow: Option<(Shadow, f32)>,
}

impl Fill {
    fn new(part: &Part, coats: Vec<Coat>) -> Self {
        let mut new = Self {
            color: part.flat,
            marked: None,
            // egui draws the thinnest ones as lines, which have no texture.
            thinnest: 2.0,
            coats,
            border: None,
            usual: part.border,
            around: part.look.border_around(),
            borders: part.look.border,
            lines: Vec::new(),
            ring: Stroke::NONE,
            glow: None,
        };
        let hides_all = part.look.colors().all(|color| color32(color).a() == 255);
        for shadow in &part.look.shadows {
            let color = |part: f32| {
                let mut color = shadow.color;
                color.0[3] *= part;
                color32(color)
            };
            let (near, far) = if shadow.y > 0.0 {
                (TOP, BOTTOM)
            } else {
                (BOTTOM, TOP)
            };
            let deep = shadow.y.abs() + shadow.spread;
            // What is inside goes on from the border.
            let within = part.look.border[near].0;
            let deep = deep.min(if shadow.inset { EDGE - within } else { EDGE });
            if shadow.inset && shadow.y == 0.0 {
                new.ring = Stroke::new(deep.max(0.0), color(1.0));
            } else if shadow.inset {
                let blur = shadow.blur.min(EDGE);
                for line in 0..(deep + blur).max(0.0).ceil() as usize {
                    let at = line as f32 + 0.5;
                    let stroke = Stroke::new(1.0, color(faded(deep, blur, at)));
                    new.lines.extend(Line::new(near, within + at, stroke));
                }
            } else if shadow.blur == 0.0 {
                let stroke = Stroke::new(deep.max(0.0), color(1.0));
                new.lines.extend(Line::new(far, -deep / 2.0, stroke));
            } else if hides_all {
                // CSS has no shadow under a part that is see-through somewhere, and egui would draw it.
                let glow = Shadow {
                    offset: [shadow.x as i8, shadow.y as i8],
                    blur: shadow.blur as u8,
                    spread: 0,
                    color: color(1.0),
                };
                new.glow = Some((glow, -shadow.spread));
            }
        }
        new
    }

    /// What the sides have beyond the border that goes all around.
    fn edges(&self, around: Stroke) -> Vec<Line> {
        // Another border says something, such as where the keyboard is.
        if !around.is_empty() && around != self.usual {
            return Vec::new();
        }
        let (within, below) = self.around;
        let edges = self.borders.into_iter().enumerate();
        let edges = edges.filter(|(_, edge)| *edge != self.around);
        let lines = edges.flat_map(|(side, (width, color))| {
            let on_it = color.on_top_of(below);
            // One line if it can be, as two would show where they meet.
            let within = if on_it == color {
                0.0
            } else {
                within.min(width)
            };
            [(0.0, within, on_it), (within, width, color)].map(|(from, to, color)| {
                let stroke = Stroke::new(to - from, color32(color));
                Line::new(side, (from + to) / 2.0, stroke)
            })
        });
        lines.flatten().collect()
    }

    fn light(&self, rect: &RectShape, window: Rect) -> Shape {
        let stroke = self.border.unwrap_or(rect.stroke);
        let mut shapes = Vec::new();
        if let Some((glow, smaller)) = &self.glow {
            let around = rect.rect.shrink(*smaller);
            shapes.push(glow.as_shape(around, rect.corner_radius).into());
        }
        shapes.extend(self.coats.iter().map(|coat| coat.shape(rect, window)));
        // egui can not draw a border on a texture, so that goes on top.
        for (stroke, smaller) in [(stroke, 0.0), (self.ring, stroke.width)] {
            if !stroke.is_empty() {
                let border = RectShape {
                    rect: rect.rect.shrink(smaller),
                    fill: Color32::TRANSPARENT,
                    stroke,
                    ..rect.clone()
                };
                shapes.push(border.into());
            }
        }
        for line in self.edges(stroke).iter().chain(&self.lines) {
            shapes.push(edge(rect.rect, rect.corner_radius, line));
        }
        if shapes.len() == 1 {
            shapes.remove(0)
        } else {
            Shape::Vec(shapes)
        }
    }
}

/// The first one of shapes that are not to get their light again.
const HAS_LIGHT: Shape = Shape::Noop;

/// Dims a part of the window, as [`Ui::multiply_opacity`] does. That changes each color before it
/// is painted, and so the one that tells a part of the theme. This gives the parts their light first.
pub struct Dimmed {
    opacity: f32,
    /// The first shape in the layer that is still to be dimmed.
    from: Option<ShapeIdx>,
}

impl Dimmed {
    pub fn start(ui: &mut Ui, opacity: f32) -> Self {
        let from = parts(ui.ctx()).map(|_| {
            let layer = ui.layer_id();
            let list = |layers: &mut GraphicLayers| layers.entry(layer).next_idx();
            ui.ctx().graphics_mut(list)
        });
        let from = from.filter(|_| opacity < 1.0);
        if from.is_none() {
            ui.multiply_opacity(opacity);
        }
        Self { opacity, from }
    }

    pub fn finish(self, ui: &Ui) {
        let (Some(from), Some(glass)) = (self.from, ui.ctx().plugin_opt::<Glass>()) else {
            return;
        };
        let (glass, window, opacity) = (glass.lock(), ui.ctx().content_rect(), self.opacity);
        ui.ctx().graphics_mut(|layers| {
            let list = layers.entry(ui.layer_id());
            for shape in from.0..list.next_idx().0 {
                list.mutate_shape(ShapeIdx(shape), |ClippedShape { shape, .. }| {
                    glass.light(shape, window);
                    adjust_colors(shape, move |color| {
                        if *color != Color32::PLACEHOLDER {
                            *color = color.gamma_multiply(opacity);
                        }
                    });
                    if matches!(shape, Shape::Rect(_) | Shape::Circle(_) | Shape::Vec(_)) {
                        *shape = Shape::Vec(vec![HAS_LIGHT, std::mem::replace(shape, HAS_LIGHT)]);
                    }
                });
            }
        });
    }
}

/// How much of a shadow that ends `deep` inside is left at a distance from the edge.
fn faded(deep: f32, blur: f32, at: f32) -> f32 {
    if blur == 0.0 {
        return (deep + 0.5 - at).clamp(0.0, 1.0);
    }
    let part = ((deep + blur - at) / (2.0 * blur)).clamp(0.0, 1.0);
    part * part * (3.0 - 2.0 * part)
}

/// A line along an edge that thins out around the corners, as the light on a raised pane does.
fn edge(rect: Rect, corners: CornerRadius, line: &Line) -> Shape {
    const STEPS: usize = 6;
    let (inset, color) = (line.inset, line.stroke.color);
    let most = rect.size().min_elem() / 2.0;
    // The edges at the sides are the upper and the lower one with x and y swapped.
    let sideways = matches!(line.side, RIGHT | LEFT);
    let turned = move |point: Pos2| {
        if sideways {
            pos2(point.y, point.x)
        } else {
            point
        }
    };
    let rect = Rect::from_min_max(turned(rect.min), turned(rect.max)).shrink(inset);
    let (left, right) = match line.side {
        TOP => (corners.nw, corners.ne),
        RIGHT => (corners.ne, corners.se),
        BOTTOM => (corners.sw, corners.se),
        _ => (corners.nw, corners.sw),
    };
    let (y, down) = if matches!(line.side, TOP | LEFT) {
        (rect.top(), 1.0)
    } else {
        (rect.bottom(), -1.0)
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
    let points = points.into_iter().map(turned).collect();
    let deepest = left.max(right).max(1.0);
    let stroke = PathStroke::new_uv(line.stroke.width, move |_, point| {
        color.gamma_multiply((1.0 - (turned(point).y - y).abs() / deepest).clamp(0.0, 1.0))
    });
    PathShape::line(points, stroke).into()
}

#[derive(Default)]
struct Glass {
    made_for: Option<Arc<Parts>>,
    fills: Vec<Fill>,
    /// How egui fills the part of a slider before its thumb, and what this makes of it.
    track: (Color32, Color32),
    /// How it draws the thumb, and what this makes of it.
    thumbs: (Vec<(Color32, Stroke)>, Color32),
    /// Kept for the brushes, which only know their number.
    _textures: Vec<TextureHandle>,
}

/// Light the windows if the theme has parts that are.
pub fn apply(ctx: &egui::Context, theme: &Theme) {
    let Some(parts) = &theme.parts else {
        ctx.with_plugin(|glass: &mut Glass| *glass = Glass::default());
        return;
    };
    let glass = ctx.plugin_or_default::<Glass>();
    if glass.lock().made_for.as_ref() != Some(parts) {
        let new = Glass::new(ctx, theme, parts.clone());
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
    fn new(ctx: &egui::Context, theme: &Theme, parts: Arc<Parts>) -> Self {
        let mut textures = Vec::new();
        let whole = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
        let whole = Rect::from_min_max(uv(whole.min, whole), uv(whole.max, whole));
        let mut coat = |look: &Look| Coat {
            color: color32(look.flat()),
            gradient: (!look.is_flat()).then(|| {
                let image = texture(look);
                let texture = ctx.load_texture("glass", image, TextureOptions::LINEAR);
                let fill_texture_id = texture.id();
                textures.push(texture);
                Arc::new(Brush {
                    fill_texture_id,
                    uv: whole,
                })
            }),
            across_window: false,
            inset: match look.border {
                [_, (width, _), ..] if look.inside_border => (width, width),
                // CSS lets a gradient start inside of the border, where it was at its end.
                [(top, _), ..] if !look.is_flat() => (top, 0.0),
                _ => (0.0, 0.0),
            },
        };
        let style = ctx.style_of(egui::Theme::from_dark_mode(theme.dark));
        let widgets = &style.visuals.widgets;
        let window = Coat {
            across_window: true,
            ..coat(&parts.window.look)
        };
        let below = |part: &Part, own: Coat| {
            // The window's own gradient goes on below a see-through part.
            if part.look.flat().0[3] < 1.0 {
                vec![window.clone(), own]
            } else {
                vec![own]
            }
        };
        let title = below(&parts.title, coat(&parts.title.look));
        let sidebar = below(&parts.sidebar, coat(&parts.sidebar.look));
        let surface = below(&parts.surface, coat(&parts.surface.look));
        let field = vec![coat(&parts.field.look)];
        let mut fills = vec![
            // Those with a mark first: the others would take their rectangles.
            Fill {
                marked: Some(theme.selection_text),
                border: Some(Stroke::new(2.0, parts.focus)),
                ..Fill::new(&parts.field, field.clone())
            },
            Fill {
                marked: Some(widgets.hovered.bg_stroke.color),
                thinnest: 12.0,
                border: Some(parts.main_hovered.border),
                ..Fill::new(&parts.main_hovered, vec![coat(&parts.main_hovered.look)])
            },
            Fill {
                thinnest: 12.0,
                border: Some(parts.main.border),
                ..Fill::new(&parts.main, vec![coat(&parts.main.look)])
            },
            Fill::new(&parts.window, vec![window.clone()]),
            Fill::new(&parts.title, title),
            Fill::new(&parts.surface, surface),
            Fill::new(&parts.sidebar, sidebar),
            Fill {
                // egui gives it that of a button.
                border: Some(parts.field.border),
                ..Fill::new(&parts.field, field)
            },
        ];
        fills.push(Fill {
            border: Some(parts.menu.border),
            ..Fill::new(&parts.menu, vec![coat(&parts.menu.look)])
        });
        fills.extend(
            [
                &parts.card,
                &parts.button,
                &parts.button_hovered,
                &parts.button_pressed,
                &parts.switch,
                &parts.switch_on,
            ]
            .map(|part| Fill::new(part, vec![coat(&part.look)])),
        );
        Self {
            fills,
            track: (theme.chosen_text(), parts.slider),
            thumbs: (
                [&widgets.inactive, &widgets.hovered, &widgets.active]
                    .map(|look| (look.bg_fill, look.fg_stroke))
                    .into(),
                parts.slider_thumb,
            ),
            made_for: Some(parts),
            _textures: textures,
        }
    }

    fn light(&self, shape: &mut Shape, window: Rect) {
        match shape {
            Shape::Vec(shapes) if shapes.first() == Some(&HAS_LIGHT) => {}
            Shape::Vec(shapes) => shapes
                .iter_mut()
                .for_each(|shape| self.light(shape, window)),
            Shape::Circle(circle) if self.thumbs.0.contains(&(circle.fill, circle.stroke)) => {
                circle.fill = self.thumbs.1;
                circle.stroke = Stroke::new(1.0, Color32::from_black_alpha(31));
            }
            Shape::Rect(rect) if rect.fill == self.track.0 && rect.rect.height() < 10.0 => {
                rect.fill = self.track.1;
                // egui lets it end as far behind the middle of the thumb as corners are round,
                // which can be more than the thumb covers.
                let beyond = f32::from(rect.corner_radius.ne) - rect.rect.height();
                rect.rect.max.x -= beyond.max(0.0);
            }
            Shape::Rect(rect) if rect.brush.is_none() => {
                let size = rect.rect.size().min_elem();
                let fill = self.fills.iter().find(|fill| {
                    fill.color == rect.fill
                        && size > fill.thinnest
                        && fill.marked.is_none_or(|mark| rect.stroke.color == mark)
                });
                if let Some(fill) = fill {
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

    /// A theme with a gradient on each part.
    const LIT: &str = "
        .theshell-settings { background: linear-gradient(165deg, #22252c, #121419); }
        .titlebar, .settings-sidebar { background: alpha(#8fa3d8, 0.09); }
        .titlebar { border-bottom: 1px solid #ffffff20; }
        .settings-card, .theshell-menu, .settings-card button, entry {
          background: linear-gradient(135deg, #ffffff20, #ffffff08);
          box-shadow: inset 0 1px 1px #ffffff40;
        }
        button.suggested-action { background: linear-gradient(#ff0000, #00ff00); }";

    fn theme(css: &str, dark: bool, accent: Color32) -> Theme {
        crate::shell_theme::ShellTheme::parse(css).theme(dark, accent)
    }

    #[test]
    fn a_texture_has_the_colors_of_the_theme() {
        let theme = theme(LIT, true, Color32::BLUE);
        let image = texture(&theme.parts.unwrap().window.look);
        let ends = [0, SIDE * SIDE - 1].map(|i| image.pixels[i]);
        let (start, end) = (
            Color32::from_rgb(0x22, 0x25, 0x2c),
            Color32::from_rgb(0x12, 0x14, 0x19),
        );
        assert_eq!(ends, [start, end]);
    }

    #[test]
    fn a_shadow_fades_away_from_the_edge() {
        assert_eq!([0.5, 1.5].map(|at| faded(1.0, 0.0, at)), [1.0, 0.0]);
        let soft = [0.5, 1.5, 2.5, 3.5, 4.5, 5.5].map(|at| faded(2.0, 4.0, at));
        assert!(soft.is_sorted_by(|a, b| a > b), "{soft:?}");
        assert!(soft[0] > 0.7 && soft[5] < 0.02, "{soft:?}");
    }

    #[test]
    fn only_the_colors_of_the_theme_are_lit() {
        let ctx = egui::Context::default();
        let mut theme = theme(LIT, true, Color32::BLUE);
        let parts = theme.parts.take();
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
        theme.parts = parts;
        let lit = [(Color32::WHITE, true), flat[1], flat[2]];
        assert_eq!(brushes(&theme), lit);
        theme.parts = None;
        assert_eq!(brushes(&theme), flat);
    }

    #[test]
    fn a_dimmed_part_keeps_its_light() {
        let ctx = egui::Context::default();
        let theme = theme(LIT, true, Color32::BLUE);
        let button = theme.parts.as_ref().unwrap().button.flat;
        let drawn = |glass: bool, opacity: Option<f32>| {
            let mut theme = theme.clone();
            theme.parts = theme.parts.filter(|_| glass);
            apply(&ctx, &theme);
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(200.0, 100.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let rect = Rect::from_min_size(Pos2::ZERO, vec2(50.0, 20.0));
                ui.scope(|ui| {
                    let dimmed = opacity.map(|opacity| Dimmed::start(ui, opacity));
                    ui.painter().rect_filled(rect, 0.0, button);
                    if let Some(dimmed) = dimmed {
                        dimmed.finish(ui);
                    }
                });
                // This one is not a part of it.
                ui.painter().rect_filled(rect, 0.0, Color32::RED);
            });
            output.textures_delta.clear();
            let shapes: Vec<_> = output.shapes.into_iter().map(|s| s.shape).collect();
            let red = |shape: &Shape| matches!(shape, Shape::Rect(r) if r.fill == Color32::RED);
            let after = shapes.iter().position(red).unwrap();
            shapes[after - 1].clone()
        };
        let half = |color: &mut Color32| *color = color.gamma_multiply(0.5);
        for glass in [true, false] {
            let mut expected = drawn(glass, None);
            assert_eq!(matches!(expected, Shape::Vec(_)), glass);
            adjust_colors(&mut expected, half);
            let dimmed = drawn(glass, Some(0.5));
            let [dimmed, expected] = [dimmed, expected].map(|shape| {
                let mut shapes = match shape {
                    Shape::Vec(mut shapes) if shapes.first() == Some(&HAS_LIGHT) => {
                        match shapes.remove(1) {
                            Shape::Vec(shapes) => shapes,
                            shape => vec![shape],
                        }
                    }
                    Shape::Vec(shapes) => shapes,
                    shape => vec![shape],
                };
                // Lines have a function for their color, which is never the same.
                shapes.retain(|shape| matches!(shape, Shape::Rect(_)));
                shapes
            });
            assert!(!dimmed.is_empty());
            assert_eq!(dimmed, expected);
        }
    }

    /// The color of its background may be the one that tells another part.
    #[test]
    fn a_part_gets_its_light_once() {
        let css = "entry, .settings-card button { background: #303030; } entry { border-bottom: 3px solid #ff0000; }";
        let theme = theme(css, true, Color32::BLUE);
        let parts = theme.parts.as_ref().unwrap();
        assert_eq!(parts.field.flat, color32(parts.button.look.flat()));
        let ctx = egui::Context::default();
        apply(&ctx, &theme);
        for opacity in [1.0, 0.999, 0.5] {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let dimmed = Dimmed::start(ui, opacity);
                let rect = Rect::from_min_size(Pos2::ZERO, vec2(50.0, 20.0));
                ui.painter().rect_filled(rect, 0.0, parts.button.flat);
                dimmed.finish(ui);
            });
            output.textures_delta.clear();
            fn lines(shape: &Shape) -> usize {
                match shape {
                    Shape::Vec(shapes) => shapes.iter().map(lines).sum(),
                    Shape::Path(_) => 1,
                    _ => 0,
                }
            }
            let lines: usize = output.shapes.iter().map(|s| lines(&s.shape)).sum();
            assert_eq!(lines, 0, "{opacity}");
        }
    }

    /// Nor if the panel has not got the keyboard, which makes the color weaker.
    #[test]
    fn chosen_files_are_not_taken_for_a_part() {
        let css = "
            :root { --theshell-accent: #555555; }
            .theshell-settings, .titlebar, .settings-sidebar, .settings-card { background: #404040; }
            .theshell-menu { background: linear-gradient(to right, #222 40%, #404040 50%); }
            entry { background: #ffffff3b; }
            switch { background: linear-gradient(#fff 49%, #00000036 50%, #fff 51%); }";
        let theme = theme(css, true, Color32::BLUE);
        let ctx = egui::Context::default();
        apply(&ctx, &theme);
        let glass = ctx.plugin::<Glass>();
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(300.0, 24.0));
        for fill in [theme.selection, theme.weaker_selection()] {
            let mut shape = Shape::rect_filled(rect, 6.0, fill);
            glass.lock().light(&mut shape, rect);
            assert_eq!(shape, Shape::rect_filled(rect, 6.0, fill));
        }
    }

    /// Also where a theme gives all of them the same one, or none. And what stays flat is not
    /// taken for one of them.
    #[test]
    fn every_part_has_a_color_of_its_own() {
        let same = "window, headerbar, box, popover, button, entry, switch { background: #202020; color: #ffffff; }";
        let none = "headerbar, box, button, entry, switch { background: none; border-color: transparent; }";
        let no_border = "button { border: none; }";
        let flat = |button: &str, flat: &str| {
            format!(
                ":root {{ --theshell-accent: #1c71d8; }}
                .settings-card button:not(.suggested-action) {{ background: {button}; }}
                .settings-card switch > slider, .settings-sidebar row:hover,
                .settings-sidebar row:selected, .theshell-menu .menu-item:hover,
                .theshell-launcher row:hover, .settings-split-sep {{ background: {flat}; }}"
            )
        };
        let like_a_button = flat("#303030", "#303030");
        let like_a_main_button = flat("#303030", "#1c71d8");
        let like_every_second_row = flat("alpha(#ffffff, 0.02)", "#303030");
        let like_a_chosen_row = flat("alpha(#1c71d8, 0.3)", "#303030");
        // The thumb of a switch is white.
        let white = ":root { --theshell-accent: #ffffff; }
            button.suggested-action { background: #000000; color: #ffffff; }";
        for (css, dark) in [
            ("", false),
            ("", true),
            (LIT, true),
            (same, true),
            (none, true),
            (none, false),
            (no_border, true),
            (&like_a_button, true),
            (&like_a_main_button, true),
            (&like_every_second_row, true),
            (&like_a_chosen_row, true),
            (white, true),
        ] {
            for accent in [[0xed, 0x5b, 0], [0x6f, 0x83, 0x96]] {
                let ctx = egui::Context::default();
                let desktop = crate::desktop::DesktopSettings {
                    prefer_dark: Some(dark),
                    accent,
                    shell_theme: Some(crate::shell_theme::ShellTheme::parse(css)),
                    ..Default::default()
                };
                let theme = crate::ui::theme::apply(&ctx, &Default::default(), &desktop);
                assert_eq!(parts(&ctx), theme.parts);
                let visuals = &ctx.global_style().visuals;
                assert_eq!(visuals.selection.bg_fill, theme.chosen_text());
                let widgets = &visuals.widgets;
                assert_ne!(
                    widgets.hovered.bg_stroke.color,
                    widgets.inactive.bg_stroke.color
                );
                // Rectangles without a border have this one.
                assert_ne!(widgets.hovered.bg_stroke.color, Color32::TRANSPARENT);
                let glass = ctx.plugin::<Glass>();
                let glass = glass.lock();
                for (i, fill) in glass.fills.iter().enumerate() {
                    assert_ne!(fill.color, Color32::TRANSPARENT);
                    let first = glass
                        .fills
                        .iter()
                        .position(|f| f.color == fill.color && f.marked == fill.marked);
                    assert_eq!(first, Some(i), "{css} {dark} {accent:?}");
                }
                let parts = theme.parts.as_ref().unwrap();
                for flat in [
                    parts.switch_thumb,
                    parts.sidebar_row_hovered,
                    parts.sidebar_row_chosen,
                    parts.menu_row_hovered,
                    parts.chosen_text,
                    theme.hover,
                    theme.alt_row,
                    theme.selection,
                    theme.separator,
                    theme.error,
                    theme.text.gamma_multiply(0.08),
                ] {
                    let part = glass.fills.iter().position(|fill| fill.color == flat);
                    assert_eq!(part, None, "{flat:?} {css}");
                }
            }
        }
    }

    #[test]
    fn each_edge_has_its_own_border() {
        let fill = |css: &str| {
            let css = format!(".settings-card {{ {css} }}");
            let parts = theme(&css, true, Color32::BLUE).parts.unwrap();
            (Fill::new(&parts.card, Vec::new()), parts.card.border)
        };
        let line = |side, width: f32, color| {
            Line::new(side, width / 2.0, Stroke::new(width, color)).unwrap()
        };
        let (white, black) = (Color32::WHITE, Color32::BLACK);
        let (card, border) = fill("border: 1px solid #000; border-top: 3px solid #fff;");
        assert_eq!(border, Stroke::new(1.0, black));
        assert_eq!(card.edges(border), [line(TOP, 3.0, white)]);
        assert_eq!(card.edges(Stroke::new(2.0, Color32::BLUE)), []);
        let (card, border) = fill("border: 1px solid #ffffff20;");
        for border in [border, Stroke::NONE] {
            assert_eq!(card.edges(border), []);
        }
        // Sides that differ are drawn one by one.
        let red = Color32::RED;
        let (card, border) = fill("border: none; border-left: 3px solid #ff0000;");
        assert!(border.is_empty());
        assert_eq!(card.edges(border), [line(LEFT, 3.0, red)]);
        let (card, border) = fill("border: 1px solid #000; border-top: none;");
        assert!(border.is_empty());
        let three = [RIGHT, BOTTOM, LEFT].map(|side| line(side, 1.0, black));
        assert_eq!(card.edges(border), three);
        // The part of a wide one that is beyond the sides has nothing below it.
        let (card, border) =
            fill("border: 1px solid #ffffff20; border-bottom: 3px solid #ffffff40;");
        let edges = card.edges(border);
        let places: Vec<_> = edges
            .iter()
            .map(|l| (l.side, l.inset, l.stroke.width))
            .collect();
        assert_eq!(places, [(BOTTOM, 0.5, 1.0), (BOTTOM, 2.0, 2.0)]);
        assert!(edges[0].stroke.color.a() < 0x40 && edges[1].stroke.color.a() == 0x40);
    }

    /// Text starts a little further in.
    #[test]
    fn nothing_covers_the_text_of_a_part() {
        for border in ["99px", "1px"] {
            let css = format!(
                ".settings-card {{
                  border: {border} solid #ff0000;
                  box-shadow: inset 0 0 0 99px #ffffff, inset 0 99px #ffffff, inset 0 -99px 99px #ffffff;
                }}"
            );
            let parts = theme(&css, true, Color32::BLUE).parts.unwrap();
            let fill = Fill::new(&parts.card, Vec::new());
            let border = parts.card.border.width;
            assert!(border <= EDGE);
            assert_eq!(border + fill.ring.width, EDGE);
            for line in &fill.lines {
                let end = line.inset + line.stroke.width / 2.0;
                let is_solid = line.stroke.color.a() > 0x80;
                assert!(end <= if is_solid { EDGE } else { 2.0 * EDGE }, "{line:?}");
            }
        }
    }

    /// egui fills it, so it would be seen through the part, and could have the color of the text.
    #[test]
    fn no_glow_is_below_a_see_through_part() {
        for (back, glows) in [
            ("#000", true),
            ("linear-gradient(to right, #111, #000)", true),
            ("#000000fe", false),
            // (only the middle hides what is below)
            (
                "linear-gradient(to right, transparent 10%, #000 40%)",
                false,
            ),
            (
                "linear-gradient(to right, transparent 30%, #000 40%),
                linear-gradient(45deg, transparent 54%, #fff 60%)",
                false,
            ),
        ] {
            let css = format!("entry {{ background: {back}; box-shadow: 0 0 1px #fff; }}");
            let parts = theme(&css, true, Color32::BLUE).parts.unwrap();
            assert_eq!(parts.field.look.is_flat(), !back.contains("gradient"));
            let fill = Fill::new(&parts.field, Vec::new());
            assert_eq!(fill.glow.is_some(), glows, "{css}");
        }
    }

    #[test]
    fn some_parts_have_no_edges() {
        let ctx = egui::Context::default();
        let css = "
            window, .titlebar { border: 1px solid #ff0000; box-shadow: 0 2px 9px #ff0000; }
            .settings-sidebar { border-right: 1px solid #ff0000; box-shadow: inset 0 1px #ff0000; }
            window, .titlebar, .settings-sidebar { background-clip: padding-box; }";
        let theme = theme(css, true, Color32::BLUE);
        apply(&ctx, &theme);
        let glass = ctx.plugin::<Glass>();
        let glass = glass.lock();
        let fill = |color| glass.fills.iter().find(|fill| fill.color == color).unwrap();
        let parts = theme.parts.as_ref().unwrap();
        // A title bar is as wide as the window.
        let title = fill(parts.title.flat);
        let line = |side| Line::new(side, 0.5, Stroke::new(1.0, Color32::RED)).unwrap();
        assert_eq!(title.edges(Stroke::NONE), [line(TOP), line(BOTTOM)]);
        let sidebar = fill(parts.sidebar.flat);
        assert_eq!(sidebar.edges(Stroke::NONE), [line(RIGHT)]);
        assert_eq!(sidebar.lines, [line(TOP)]);
        // The background goes up to where an edge would be.
        let inset = |fill: &Fill| fill.coats.last().unwrap().inset;
        assert_eq!((inset(title), inset(sidebar)), ((0.0, 0.0), (1.0, 1.0)));
        // Those of the window would be around everything inside of it, and those of the sidebar around
        // whatever else has its color.
        for color in [theme.bg, theme.surface] {
            let fill = fill(color);
            assert_eq!(fill.edges(Stroke::NONE), []);
            assert!(fill.lines.is_empty() && fill.glow.is_none());
            assert_eq!(inset(fill), (0.0, 0.0));
        }
    }

    #[test]
    fn a_see_through_part_shows_the_window_below_it() {
        let coats = |css: &str| {
            let ctx = egui::Context::default();
            let theme = theme(css, true, Color32::BLUE);
            apply(&ctx, &theme);
            let glass = ctx.plugin::<Glass>();
            let glass = glass.lock();
            let sidebar = theme.parts.unwrap().sidebar.flat;
            let fill = glass.fills.iter().find(|fill| fill.color == sidebar);
            let coats = &fill.unwrap().coats;
            coats
                .iter()
                .map(|coat| coat.across_window)
                .collect::<Vec<_>>()
        };
        assert_eq!(coats(LIT), [true, false]);
        assert_eq!(coats(".settings-sidebar { background: #303030; }"), [false]);
    }

    #[test]
    fn an_edge_follows_the_corners_and_fades_there() {
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(100.0, 40.0));
        let corners = CornerRadius {
            nw: 10,
            ..CornerRadius::ZERO
        };
        let path = |side| {
            let line = Line::new(side, 1.5, Stroke::new(1.0, Color32::WHITE)).unwrap();
            match edge(rect, corners, &line) {
                Shape::Path(path) => path,
                _ => panic!("not a line"),
            }
        };
        let ends = |side| {
            let points = path(side).points;
            [points[0], points[points.len() - 1]]
        };
        assert_eq!(ends(RIGHT), [pos2(98.5, 1.5), pos2(98.5, 38.5)]);
        assert_eq!(ends(BOTTOM), [pos2(1.5, 38.5), pos2(98.5, 38.5)]);
        let path = path(TOP);
        let points = &path.points;
        let near = |a: Pos2, b: Pos2| assert!((a - b).length() < 1e-3, "{a:?} {b:?}");
        near(points[0], pos2(1.5, 10.0));
        near(points[points.len() - 2], pos2(10.0, 1.5));
        near(points[points.len() - 1], pos2(98.5, 1.5));
        let [start, end] = ends(LEFT);
        near(start, pos2(10.0, 1.5));
        near(end, pos2(1.5, 38.5));
        let egui::epaint::ColorMode::UV(color) = &path.stroke.color else {
            panic!("one color");
        };
        assert_eq!(color(rect, points[0]), Color32::TRANSPARENT);
        assert_eq!(color(rect, points[points.len() - 1]), Color32::WHITE);
    }

    /// A menu takes the border of the theme instead.
    #[test]
    fn a_lit_rectangle_keeps_its_border() {
        let ctx = egui::Context::default();
        let css = "
            .settings-card { background: linear-gradient(#202020, #303030); }
            .theshell-menu { background: linear-gradient(#303030, #202020); border: 1px solid #ff0000; }";
        let theme = theme(css, true, Color32::BLUE);
        apply(&ctx, &theme);
        let parts = theme.parts.unwrap();
        for (part, border) in [(&parts.card, Color32::GREEN), (&parts.menu, Color32::RED)] {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let frame = Frame::new().fill(part.flat).corner_radius(9);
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
                        let has = |color| mesh.vertices.iter().any(|v| v.color == color);
                        let lit = mesh.texture_id != egui::TextureId::default();
                        (lit, [Color32::GREEN, Color32::RED].map(has))
                    }
                    egui::epaint::Primitive::Callback(_) => unreachable!(),
                })
                .collect();
            let drawn = [Color32::GREEN, Color32::RED].map(|color| color == border);
            assert_eq!(meshes, [(true, [false; 2]), (false, drawn)]);
        }
    }

    /// egui draws a text field with the border of a button.
    #[test]
    fn a_field_has_its_own_border() {
        let css = "
            .settings-card button { border: 1px solid #ff0000; }
            .settings-card button:hover { border: 1px solid #ffff00; }
            entry { border: 1px solid #00ff00; border-bottom: 3px solid #0000ff; }";
        let ctx = egui::Context::default();
        let desktop = crate::desktop::DesktopSettings {
            shell_theme: Some(crate::shell_theme::ShellTheme::parse(css)),
            ..Default::default()
        };
        crate::ui::theme::apply(&ctx, &Default::default(), &desktop);
        // the pointer isn't on it, and then it is
        for (frame, events) in [vec![], vec![egui::Event::PointerMoved(pos2(20.0, 20.0))]]
            .into_iter()
            .enumerate()
        {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(300.0, 100.0))),
                time: Some(frame as f64),
                events,
                ..Default::default()
            };
            let mut hovered = false;
            let mut output = ctx.run_ui(input, |ui| {
                hovered = ui.text_edit_singleline(&mut String::new()).hovered();
            });
            output.textures_delta.clear();
            assert_eq!(hovered, frame == 1);
            let mut borders = Vec::new();
            fn collect(shape: &Shape, borders: &mut Vec<Color32>) {
                match shape {
                    Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, borders)),
                    Shape::Rect(rect) if !rect.stroke.is_empty() => borders.push(rect.stroke.color),
                    // the line below it, which is beyond the border around it
                    Shape::Path(_) => borders.push(Color32::BLUE),
                    _ => {}
                }
            }
            output
                .shapes
                .iter()
                .for_each(|shape| collect(&shape.shape, &mut borders));
            assert!(borders.contains(&Color32::GREEN), "{borders:?}");
            assert!(borders.contains(&Color32::BLUE), "{borders:?}");
            assert!(!borders.contains(&Color32::RED) && !borders.contains(&Color32::YELLOW));
        }
    }

    #[test]
    fn a_search_field_is_told_from_others_only_with_the_keyboard() {
        let ctx = egui::Context::default();
        let css = "entry { border: 1px solid #00ff00; }";
        let desktop = crate::desktop::DesktopSettings {
            shell_theme: Some(crate::shell_theme::ShellTheme::parse(css)),
            ..Default::default()
        };
        let theme = crate::ui::theme::apply(&ctx, &Default::default(), &desktop);
        let focus = theme.parts.as_ref().unwrap().focus;
        let [search, other] = ["search", "other"].map(egui::Id::new);
        let mut borders = Vec::new();
        for has_it in [true, true, false, false] {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let mut text = String::new();
                crate::ui::palette::search_field(ui, &theme, search, &mut text, "", has_it);
                let other = ui.interact(Rect::NOTHING, other, egui::Sense::click());
                if !has_it {
                    other.request_focus();
                }
            });
            output.textures_delta.clear();
            let border = output.shapes.iter().find_map(|shape| match &shape.shape {
                Shape::Rect(rect) => Some(rect.stroke.color),
                Shape::Vec(shapes) => shapes.iter().find_map(|shape| match shape {
                    Shape::Rect(rect) if !rect.stroke.is_empty() => Some(rect.stroke.color),
                    _ => None,
                }),
                _ => None,
            });
            borders.push(border);
        }
        assert_eq!([borders[1], borders[3]], [focus, Color32::GREEN].map(Some));
    }

    /// The button of a question about something that can't be undone is red, also if the accent is that red.
    #[test]
    fn a_red_button_is_not_a_main_button() {
        for (dark, main) in [
            (true, "background: #ffffff; color: #000000;"),
            (false, "background: #000000; color: #ffffff;"),
        ] {
            let ctx = egui::Context::default();
            let css = format!("button.suggested-action {{ {main} }}");
            let [r, g, b, _] = Theme::system(dark, Color32::RED).error.to_array();
            let desktop = crate::desktop::DesktopSettings {
                accent: [r, g, b],
                prefer_dark: Some(dark),
                shell_theme: Some(crate::shell_theme::ShellTheme::parse(&css)),
                ..Default::default()
            };
            let theme = crate::ui::theme::apply(&ctx, &Default::default(), &desktop);
            assert_eq!(theme.accent, Color32::from_rgb(r, g, b));
            for (fill, is_main) in [(theme.accent, true), (theme.error, false)] {
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    ui.add(egui::Button::new("Delete").fill(fill));
                });
                output.textures_delta.clear();
                let mut fills = Vec::new();
                fn collect(shape: &Shape, fills: &mut Vec<Color32>) {
                    match shape {
                        Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect(shape, fills)),
                        Shape::Rect(rect) => fills.push(rect.fill),
                        _ => {}
                    }
                }
                for shape in &output.shapes {
                    collect(&shape.shape, &mut fills);
                }
                assert_eq!(fills.contains(&fill), !is_main, "{dark}: {fills:?}");
            }
        }
    }

    #[test]
    fn a_slider_is_not_filled_behind_its_thumb() {
        // egui fills it with the color behind chosen text, which isn't always the one behind files.
        let other = ".theshell-settings { background: #000000; color: #ffffff; }
            .theshell-menu, .titlebar, .settings-sidebar { background: #000000; }
            entry { background: #606060; }";
        let blue = crate::desktop::DesktopSettings::default().accent;
        for (css, accent, same) in [
            (".settings-card button { border-radius: 99px; }", blue, true),
            (other, [255; 3], false),
        ] {
            let ctx = egui::Context::default();
            let desktop = crate::desktop::DesktopSettings {
                accent,
                prefer_dark: Some(true),
                shell_theme: Some(crate::shell_theme::ShellTheme::parse(css)),
                ..Default::default()
            };
            let theme = crate::ui::theme::apply(&ctx, &Default::default(), &desktop);
            assert_eq!(theme.chosen_text() == theme.selection, same);
            let slider = theme.parts.unwrap().slider;
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.add(egui::Slider::new(&mut 0.5, 0.0..=1.0).show_value(false));
            });
            output.textures_delta.clear();
            let (mut end, mut thumb) = (None, None);
            for shape in output.shapes {
                match shape.shape {
                    Shape::Rect(rect) if rect.fill == slider => end = Some(rect.rect.right()),
                    Shape::Circle(circle) => thumb = Some((circle.center.x, circle.radius)),
                    _ => {}
                }
            }
            let (end, (middle, radius)) = (end.unwrap(), thumb.unwrap());
            assert!(
                (middle..middle + radius).contains(&end),
                "{end} {middle} {radius}"
            );
        }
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
