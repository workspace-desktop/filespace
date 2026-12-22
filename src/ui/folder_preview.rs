//! Folder content previews: up to three thumbnails of a folder's children drawn as a small
//! fanned stack of photo cards tucked into the folder icon ("folder containing these"), in
//! the spirit of Dolphin's folder previews and macOS stacks.
//!
//! Usage from a view, after drawing the normal folder icon into `icon_rect`:
//! ```ignore
//! let preview = sh.assets.folder_preview(&e.path, e.modified);
//! folder_preview::paint_folder_preview(&painter, icon_rect, &preview, Front::Own(&tex), theme);
//! ```

use crate::ui::Theme;
use crate::ui::assets::FolderPreview;
use egui::emath::Rot2;
use egui::{Color32, Mesh, Pos2, Rect, Shape, Stroke, TextureHandle, pos2, vec2};

/// Below this icon size (points) no previews are drawn: they would be unreadable.
#[allow(dead_code)]
pub const MIN_PREVIEW_ICON: f32 = 48.0;
/// At most this many cards are fanned out.
const MAX_CARDS: usize = 3;

/// The folder icon the cards go into. Its front is drawn again over them, so they appear to
/// sit inside the folder.
#[derive(Clone, Copy)]
pub enum Front<'a> {
    /// Cockpit's own icon: the cards stand behind its front panel.
    Own(&'a TextureHandle),
    /// An icon of the desktop theme, whose shape is unknown: the cards go into a slit below
    /// its middle.
    Theme(&'a TextureHandle),
    /// A glyph, which gets a front panel in `theme.folder`.
    Glyph,
}

impl Front<'_> {
    /// Where the front starts and where the cards are centered, in fractions of the height.
    fn layout(self) -> (f32, f32) {
        match self {
            // The gap above the panel spans 48..56 of the drawing's 128 units.
            Self::Own(_) => (52.0 / 128.0, 0.30),
            _ => (0.60, 0.44),
        }
    }
}

/// Draw `preview` over a folder icon that the caller already painted into `rect` (pass the
/// exact rect the icon was drawn into). Draws nothing — and returns `false` —
/// when the preview is not ready, has no thumbnails, or `rect` is smaller than
/// [`MIN_PREVIEW_ICON`].
#[allow(dead_code)] // consumed by the views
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
    let card = w * if n == 1 { 0.50 } else { 0.44 };
    // (dx, dy) in icon fractions, rotation in degrees; the front card is last
    let layout: &[(f32, f32, f32)] = match n {
        1 => &[(0.0, 0.0, 0.0)],
        2 => &[(0.09, 0.01, 7.0), (-0.09, 0.0, -4.0)],
        _ => &[(0.16, 0.03, 10.0), (-0.16, 0.03, -10.0), (0.0, 0.0, 0.0)],
    };
    let (top, cards) = front.layout();
    let anchor = pos2(rect.center().x, rect.top() + h * cards);
    // thumbs[0] is the most relevant item: draw it in front (last)
    for (i, (dx, dy, deg)) in layout.iter().enumerate() {
        let tex = &thumbs[n - 1 - i];
        let center = anchor + vec2(dx * w, dy * h);
        paint_card(painter, tex, center, card, deg.to_radians(), w, theme);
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
    let aspect = (tw.max(1) as f32 / th.max(1) as f32).clamp(0.75, 1.34);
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
    let rot = Rot2::from_angle(angle);

    let shadow_off = vec2(0.0, (icon_w * 0.012).max(1.0));
    let shadow = rounded_rect_points(
        outer.expand(0.5).translate(shadow_off),
        radius + 0.5,
        rot,
        center + shadow_off,
    );
    let shadow_alpha = if theme.dark { 110 } else { 60 };
    painter.add(Shape::convex_polygon(
        shadow,
        Color32::from_black_alpha(shadow_alpha),
        Stroke::NONE,
    ));

    let frame = if theme.dark {
        Color32::from_gray(236)
    } else {
        Color32::WHITE
    };
    let edge = Stroke::new(
        0.6,
        Color32::from_black_alpha(if theme.dark { 90 } else { 45 }),
    );
    painter.add(Shape::convex_polygon(
        rounded_rect_points(outer, radius, rot, center),
        frame,
        edge,
    ));

    let mut mesh = Mesh::with_texture(tex.id());
    mesh.add_rect_with_uv(Rect::from_center_size(center, size), uv, Color32::WHITE);
    mesh.rotate(rot, center);
    painter.add(Shape::mesh(mesh));
}

/// Outline of a rounded rectangle (clockwise), rotated by `rot` around `origin`.
fn rounded_rect_points(r: Rect, radius: f32, rot: Rot2, origin: Pos2) -> Vec<Pos2> {
    let radius = radius.min(r.width() / 2.0).min(r.height() / 2.0).max(0.0);
    const SEGS: usize = 4;
    let corners = [
        (pos2(r.right() - radius, r.top() + radius), -90.0f32),
        (pos2(r.right() - radius, r.bottom() - radius), 0.0),
        (pos2(r.left() + radius, r.bottom() - radius), 90.0),
        (pos2(r.left() + radius, r.top() + radius), 180.0),
    ];
    let mut pts = Vec::with_capacity(4 * (SEGS + 1));
    for (c, start) in corners {
        for s in 0..=SEGS {
            let a = (start + 90.0 * s as f32 / SEGS as f32).to_radians();
            let p = c + vec2(a.cos(), a.sin()) * radius;
            pts.push(origin + rot * (p - origin));
        }
    }
    pts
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
            painter.image(tex.id(), screen, uv, Color32::WHITE);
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
    fn rounded_rect_outline_is_closed_and_rotated() {
        let r = Rect::from_center_size(pos2(50.0, 50.0), vec2(40.0, 20.0));
        let pts = rounded_rect_points(r, 4.0, Rot2::IDENTITY, r.center());
        assert_eq!(pts.len(), 20);
        for p in &pts {
            assert!(r.expand(0.01).contains(*p), "{p:?}");
        }
        let rot = rounded_rect_points(
            r,
            4.0,
            Rot2::from_angle(std::f32::consts::FRAC_PI_2),
            r.center(),
        );
        // rotated 90°: the outline becomes tall instead of wide
        let (min_x, max_x) = rot
            .iter()
            .fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.x), b.max(p.x)));
        assert!((max_x - min_x - 20.0).abs() < 0.01);
    }

    #[test]
    fn skips_small_or_empty_previews() {
        let ctx = egui::Context::default();
        let theme = Theme::cockpit_dark();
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
                thumbs: vec![tex.clone(); 4],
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
            for front in [glyph, Front::Own(&tex), Front::Theme(&tex)] {
                assert!(paint_folder_preview(p, big, &ready, front, &theme));
            }
        });
        out.textures_delta.clear();
    }
}
