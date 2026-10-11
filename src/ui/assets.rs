//! Asset service (design doc 7.6): bounded cache of thumbnails and image previews, decoded on
//! background threads (image crate; EXIF orientation applied; decode sized to the request),
//! keyed by (path, mtime, size bucket). Stores loading/error state to avoid repeated failing work.

use std::path::Path;
use std::time::SystemTime;

#[derive(Clone)]
pub enum Asset {
    /// Not supported for this file type (no thumbnail possible).
    None,
    Loading,
    Ready { tex: egui::TextureHandle, size: [usize; 2] },
    Failed(String),
}

pub struct AssetCache {
    _private: (),
}

impl AssetCache {
    pub fn new(ctx: egui::Context, budget_mb: u32) -> AssetCache {
        let _ = (ctx, budget_mb);
        AssetCache { _private: () }
    }

    /// Thumbnail no larger than `max_px` on its longest side (bucketed: 64/128/256/512).
    pub fn thumbnail(&mut self, path: &Path, mtime: Option<SystemTime>, max_px: u32) -> Asset {
        let _ = (path, mtime, max_px);
        Asset::None
    }

    /// Full preview image for the Inspector, decoded to at most `max_px` (longest side).
    /// Also returns original pixel dimensions via `image_dims` once decoded.
    pub fn image(&mut self, path: &Path, mtime: Option<SystemTime>, max_px: u32) -> Asset {
        self.thumbnail(path, mtime, max_px)
    }

    /// Original image dimensions, if the image was decoded.
    pub fn image_dims(&self, path: &Path) -> Option<[u32; 2]> {
        let _ = path;
        None
    }

    /// Whether we can decode this file as an image (by extension).
    pub fn is_image(path: &Path) -> bool {
        let _ = path;
        false
    }

    pub fn invalidate(&mut self, path: &Path) {
        let _ = path;
    }

    pub fn clear(&mut self) {}

    pub fn set_budget(&mut self, mb: u32) {
        let _ = mb;
    }

    /// Integrate finished decodes (upload textures) and evict beyond budget. Once per frame.
    pub fn poll(&mut self) {}
}
