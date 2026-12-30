//! Folder content previews: up to three thumbnails of a folder's children drawn as a small
//! fanned stack of photo cards tucked into the folder icon ("folder containing these"), in
//! the spirit of Dolphin's folder previews and macOS stacks.
//!
//! Usage from a view, after drawing the normal folder icon into `icon_rect`:
//! ```ignore
//! let preview = sh.assets.folder_preview(&e.path, e.modified, folder_preview::picture_px(size));
//! folder_preview::paint_folder_preview(&painter, icon_rect, &preview, front, theme);
//! ```

use crate::ui::Theme;
use crate::ui::assets::FolderPreview;
use egui::emath::{RectTransform, Rot2};
use egui::epaint::{RectShape, Vertex};
use egui::{Color32, Mesh, Pos2, Rect, Stroke, StrokeKind, TextureHandle, TextureId, pos2, vec2};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;

/// Below this icon size (points) no previews are drawn: they would be unreadable.
pub const MIN_PREVIEW_ICON: f32 = 48.0;
/// At most this many cards are fanned out.
pub const MAX_CARDS: usize = 3;

/// Widest card, as width by height. Wider pictures are cropped.
const WIDEST: f32 = 1.34;

/// The folder icon the cards go into. Its front is drawn again over them, so they appear to
/// sit inside the folder.
#[derive(Clone, Copy)]
pub enum Front {
    /// Filespace's own icon: the cards stand behind its front panel.
    Own(TextureId),
    /// An icon of the desktop theme, whose shape is unknown: the cards go into a slit below
    /// its middle.
    Theme(TextureId),
    /// A glyph, which gets a front panel in `theme.folder`.
    Glyph,
}

impl Front {
    /// Where the front starts and where the cards are centered, in fractions of the height.
    fn layout(self) -> (f32, f32) {
        match self {
            // The gap above the panel spans 48..56 of the drawing's 128 units.
            Self::Own(_) => (52.0 / 128.0, 0.30),
            _ => (0.60, 0.46),
        }
    }
}

/// How crooked the card of a file lies, from -1 to 1 and never quite straight. It comes from
/// the file's name, so a picture keeps its angle.
pub fn tilt(path: &Path) -> f32 {
    let mut hasher = DefaultHasher::new();
    path.file_name().hash(&mut hasher);
    let part = (hasher.finish() % 1024) as f32 / 1023.0;
    let turn = 2.0 * part - 1.0;
    turn.signum() * (0.25 + 0.75 * turn.abs())
}

/// Where each of `n` cards lies: offset in icon fractions, base angle and how far its tilt
/// turns it, in degrees. The front card is last.
fn layout(n: usize) -> &'static [(f32, f32, f32, f32)] {
    match n {
        1 => &[(0.0, 0.0, 0.0, 8.0)],
        2 => &[(0.09, 0.01, 8.0, 4.0), (-0.09, 0.0, 0.0, 7.0)],
        _ => &[
            (0.16, 0.03, 10.0, 4.0),
            (-0.16, 0.03, -10.0, 4.0),
            (0.0, 0.0, 0.0, 6.0),
        ],
    }
}

/// Longest side of a card, in icon fractions.
fn card_side(n: usize) -> f32 {
    if n == 1 { 0.50 } else { 0.44 }
}

/// Pixels that the pictures need in a folder icon of `icon` pixels.
pub fn picture_px(icon: f32) -> u32 {
    (icon * card_side(1)).ceil() as u32
}

/// Draw `preview` over a folder icon that the caller already painted into `rect` (pass the
/// exact rect the icon was drawn into). Draws nothing — and returns `false` —
/// when the preview is not ready, has no thumbnails, or `rect` is smaller than
/// [`MIN_PREVIEW_ICON`].
pub fn paint_folder_preview(
    painter: &egui::Painter,
    rect: Rect,
    preview: &FolderPreview,
    front: Front,
    theme: &Theme,
) -> bool {
    let FolderPreview::Ready { thumbs, .. } = preview else {
        return false;
    };
    if thumbs.is_empty() || rect.width().min(rect.height()) < MIN_PREVIEW_ICON {
        return false;
    }
    let n = thumbs.len().min(MAX_CARDS);
    let (w, h) = (rect.width(), rect.height());
    let card = w * card_side(n);
    let (top, cards) = front.layout();
    let anchor = pos2(rect.center().x, rect.top() + h * cards);
    // thumbs[0] is the most relevant item: draw it in front (last)
    for (i, (dx, dy, base, turn)) in layout(n).iter().enumerate() {
        let (tex, tilt) = &thumbs[n - 1 - i];
        let center = anchor + vec2(dx * w, dy * h);
        let angle = (base + turn * tilt).to_radians();
        paint_card(painter, tex, center, card, angle, w, theme);
    }
    paint_pocket(painter, rect, front, top, theme);
    true
}

/// One photo card: soft shadow, light rounded frame, the thumbnail (center-cropped to a
/// moderate aspect ratio) inset in it, all rotated by `angle` around `center`.
fn paint_card(
    painter: &egui::Painter,
    tex: &TextureHandle,
    center: Pos2,
    max_side: f32,
    angle: f32,
    icon_w: f32,
    theme: &Theme,
) {
    let [tw, th] = tex.size();
    let aspect = (tw.max(1) as f32 / th.max(1) as f32).clamp(0.75, WIDEST);
    // crop the texture to `aspect`
    let tex_aspect = tw.max(1) as f32 / th.max(1) as f32;
    let uv = if tex_aspect > aspect {
        let f = aspect / tex_aspect;
        Rect::from_min_max(pos2(0.5 - f / 2.0, 0.0), pos2(0.5 + f / 2.0, 1.0))
    } else {
        let f = tex_aspect / aspect;
        Rect::from_min_max(pos2(0.0, 0.5 - f / 2.0), pos2(1.0, 0.5 + f / 2.0))
    };
    let size = if aspect >= 1.0 {
        vec2(max_side, max_side / aspect)
    } else {
        vec2(max_side * aspect, max_side)
    };
    let border = (icon_w * 0.022).clamp(1.5, 5.0);
    let radius = (icon_w * 0.03).clamp(1.5, 6.0);
    let outer = Rect::from_center_size(center, size + vec2(2.0 * border, 2.0 * border));

    let turned = |rect: Rect, fill: Color32, radius: f32| {
        RectShape::filled(rect, radius, fill)
            .with_round_to_pixels(false)
            .with_angle(angle)
    };
    let drop = vec2(0.0, (icon_w * 0.012).max(1.0));
    let shadow = Color32::from_black_alpha(if theme.dark { 110 } else { 60 });
    painter.add(turned(outer.expand(0.5).translate(drop), shadow, radius));

    let frame = if theme.dark {
        Color32::from_gray(236)
    } else {
        Color32::WHITE
    };
    let edge = Color32::from_black_alpha(if theme.dark { 90 } else { 45 });
    painter.add(RectShape {
        stroke: Stroke::new(0.6, edge),
        stroke_kind: StrokeKind::Middle,
        ..turned(outer, frame, radius)
    });

    let pixel = 1.0 / painter.pixels_per_point();
    let picture = Rect::from_center_size(center, size);
    painter.add(picture_mesh(tex.id(), picture, uv, angle, pixel));
}

/// A picture turned by `angle` whose edges fade out over one physical `pixel`, as those of
/// egui's own shapes do. A plain mesh has stair steps there, and a textured [`RectShape`] turns
/// its outline but not the picture in it.
fn picture_mesh(tex: TextureId, rect: Rect, uv: Rect, angle: f32, pixel: f32) -> Mesh {
    let mut mesh = Mesh::with_texture(tex);
    let rot = Rot2::from_angle(angle);
    let center = rect.center();
    let to_uv = RectTransform::from_to(rect, uv);
    for (ring, color) in [
        (rect.shrink(pixel / 2.0), Color32::WHITE),
        (rect.expand(pixel / 2.0), Color32::TRANSPARENT),
    ] {
        for corner in [
            ring.left_top(),
            ring.right_top(),
            ring.right_bottom(),
            ring.left_bottom(),
        ] {
            mesh.vertices.push(Vertex {
                pos: center + rot * (corner - center),
                uv: to_uv * corner,
                color,
            });
        }
    }
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    for i in 0..4 {
        let next = (i + 1) % 4;
        mesh.add_triangle(i, next, next + 4);
        mesh.add_triangle(i, next + 4, i + 4);
    }
    mesh
}

/// The folder's front, drawn over the lower part of the cards.
fn paint_pocket(painter: &egui::Painter, rect: Rect, front: Front, from: f32, theme: &Theme) {
    let top = rect.top() + rect.height() * from;
    match front {
        Front::Own(tex) | Front::Theme(tex) => {
            // redraw the bottom slice of the icon itself: same pixels, so the seam is invisible
            // except where it covers the cards
            let screen = Rect::from_min_max(pos2(rect.left(), top), rect.max);
            let uv = Rect::from_min_max(pos2(0.0, from), pos2(1.0, 1.0));
            painter.image(tex, screen, uv, Color32::WHITE);
        }
        Front::Glyph => {
            let w = rect.width();
            let front = Rect::from_min_max(
                pos2(rect.left() + w * 0.09, top),
                pos2(rect.right() - w * 0.09, rect.top() + rect.height() * 0.82),
            );
            let radius = (w * 0.05).clamp(2.0, 10.0);
            painter.rect_filled(front, radius, theme.folder);
            // a lighter lip along the top edge
            painter.line_segment(
                [
                    front.left_top() + vec2(radius, 0.0),
                    front.right_top() - vec2(radius, 0.0),
                ],
                Stroke::new((w * 0.012).max(1.0), Color32::from_white_alpha(70)),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turned_picture_fades_out_at_its_edges() {
        let rect = Rect::from_center_size(pos2(50.0, 50.0), vec2(40.0, 20.0));
        let uv = Rect::from_min_max(pos2(0.25, 0.0), pos2(0.75, 1.0));
        let quarter = std::f32::consts::FRAC_PI_2;
        let mesh = picture_mesh(TextureId::default(), rect, uv, quarter, 1.0);
        assert!(mesh.is_valid());
        // Two rings of four corners each, one pixel apart, that are now tall instead of wide.
        let ring = |of: std::ops::Range<usize>| {
            let mut size = Rect::NOTHING;
            mesh.vertices[of]
                .iter()
                .for_each(|v| size.extend_with(v.pos));
            size.size()
        };
        assert!((ring(0..4) - vec2(19.0, 39.0)).length() < 0.01);
        assert!((ring(4..8) - vec2(21.0, 41.0)).length() < 0.01);
        let colors: Vec<Color32> = mesh.vertices.iter().map(|v| v.color).collect();
        assert_eq!(colors[..4], [Color32::WHITE; 4]);
        assert_eq!(colors[4..], [Color32::TRANSPARENT; 4]);
        // The picture turns along: its top left corner is at the top right.
        let v = mesh.vertices[0];
        assert!(v.pos.x > 59.0 && v.pos.y < 31.0, "{:?}", v.pos);
        assert!(v.uv.x < 0.3 && v.uv.y < 0.05, "{:?}", v.uv);
    }

    #[test]
    fn a_name_always_lies_at_the_same_crooked_angle() {
        let tilts: Vec<f32> = (0..500)
            .map(|i| tilt(Path::new(&format!("/a/IMG_{i}.jpg"))))
            .collect();
        assert!(tilts.iter().all(|t| (0.25..=1.0).contains(&t.abs())));
        let left = tilts.iter().filter(|t| **t < 0.0).count();
        assert!((150..350).contains(&left), "{left} of 500 lean left");
        // The folder does not matter: moving it leaves its pictures as they are.
        assert_eq!(
            tilt(Path::new("/a/cat.png")),
            tilt(Path::new("/b/c/cat.png"))
        );
        assert_ne!(tilt(Path::new("cat.png")), tilt(Path::new("dog.png")));
    }

    #[test]
    fn a_tilted_card_stays_tucked_in() {
        let ctx = egui::Context::default();
        let tex = ctx.load_texture(
            "t",
            egui::ColorImage::filled([4, 4], Color32::RED),
            Default::default(),
        );
        for front in [Front::Glyph, Front::Own(tex.id()), Front::Theme(tex.id())] {
            let (pocket, cards) = front.layout();
            for n in 1..=MAX_CARDS {
                // The widest card has the shallowest bottom corners.
                let half = vec2(card_side(n), card_side(n) / WIDEST) / 2.0;
                for (_, dy, base, turn) in layout(n) {
                    for tilt in [-1.0, 1.0] {
                        let rot = Rot2::from_angle((base + turn * tilt).to_radians());
                        for x in [-half.x, half.x] {
                            let corner = cards + dy + (rot * vec2(x, half.y)).y;
                            assert!(corner > pocket - 0.022, "{n} cards: {corner} < {pocket}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn skips_small_or_empty_previews() {
        let ctx = egui::Context::default();
        let theme = Theme::filespace_dark();
        let tex = ctx.load_texture(
            "t",
            egui::ColorImage::filled([4, 4], Color32::RED),
            Default::default(),
        );
        let mut out = ctx.run_ui(Default::default(), |ui| {
            let p = ui.painter();
            let big = Rect::from_min_size(Pos2::ZERO, vec2(96.0, 96.0));
            let small = Rect::from_min_size(Pos2::ZERO, vec2(32.0, 32.0));
            let ready = FolderPreview::Ready {
                thumbs: vec![(tex.clone(), 0.5); 4],
                count: 9,
            };
            assert!(!paint_folder_preview(
                p,
                big,
                &FolderPreview::Loading,
                Front::Glyph,
                &theme
            ));
            assert!(!paint_folder_preview(
                p,
                big,
                &FolderPreview::Ready {
                    thumbs: vec![],
                    count: 3
                },
                Front::Glyph,
                &theme
            ));
            let glyph = Front::Glyph;
            assert!(!paint_folder_preview(p, small, &ready, glyph, &theme));
            for front in [glyph, Front::Own(tex.id()), Front::Theme(tex.id())] {
                assert!(paint_folder_preview(p, big, &ready, front, &theme));
            }
        });
        out.textures_delta.clear();
    }
}
