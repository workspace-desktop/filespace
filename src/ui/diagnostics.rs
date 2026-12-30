//! Low-frequency diagnostics. RSS is measured per process (main app + preload/media helpers);
//! content cache is an explicitly labeled estimate.
use std::time::{Duration, Instant};
#[derive(Debug)]
pub struct Diagnostics {
    since: Instant,
    frames: u64,
    pub fps: f64,
    pub rss: Option<u64>,
    pub preload_rss: Option<u64>,
    pub media_rss: Option<u64>,
    pub content: u64,
}
impl Default for Diagnostics {
    fn default() -> Self {
        Self {
            since: Instant::now(),
            frames: 0,
            fps: 0.,
            rss: None,
            preload_rss: None,
            media_rss: None,
            content: 0,
        }
    }
}
impl Diagnostics {
    pub fn frame(&mut self) {
        self.frames += 1;
    }
    pub fn due(&self) -> bool {
        self.since.elapsed() >= Duration::from_secs(1) || self.rss.is_none()
    }
    pub fn sample(&mut self, content: u64) {
        let seconds = self.since.elapsed().as_secs_f64();
        self.fps = if seconds >= 0.25 {
            self.frames as f64 / seconds
        } else {
            0.
        };
        self.frames = 0;
        self.since = Instant::now();
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        self.rss = read_proc_rss("/proc/self/statm", page_size);
        self.preload_rss = crate::ui::preload::helper_pid()
            .and_then(|pid| read_proc_rss(&format!("/proc/{pid}/statm"), page_size));
        let media_sum: u64 = crate::ui::media::helper_pids()
            .into_iter()
            .filter_map(|pid| read_proc_rss(&format!("/proc/{pid}/statm"), page_size))
            .sum();
        self.media_rss = (media_sum > 0).then_some(media_sum);
        self.content = content.saturating_add(crate::ui::preload::cached_bytes());
    }
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(5);
        out.push(format!(
            "RAM (filespace)  {}",
            self.rss.map(mib).unwrap_or_else(|| "unavailable".into())
        ));
        if let Some(rss) = self.preload_rss {
            out.push(format!("filespace-preload  {}", mib(rss)));
        }
        if let Some(rss) = self.media_rss {
            out.push(format!("filespace-media  {}", mib(rss)));
        }
        out.push(format!("Content/cache ≈ {}", mib(self.content)));
        out.push(format!("FPS (rendered)  {:.1}", self.fps));
        out
    }
}
fn read_proc_rss(path: &str, page_size: i64) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    rss_from_statm(&text, page_size)
}
fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / 1048576.)
}
fn rss_from_statm(text: &str, page_size: i64) -> Option<u64> {
    let pages = text.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    if page_size <= 0 {
        return None;
    }
    pages.checked_mul(page_size as u64)
}
pub const EXPLANATION: &str = "RAM (filespace) is the file manager's own resident RAM. filespace-preload holds decoded thumbnails, previews and audio visuals; filespace-media runs active media playback. Content/cache estimates cached textures, helper-cached previews, file metadata and preview text. Idle FPS is deliberately low.";
pub fn entries_bytes(entries: &[crate::model::Entry]) -> u64 {
    entries
        .iter()
        .map(|e| {
            (std::mem::size_of::<crate::model::Entry>()
                + e.name.capacity()
                + e.path.as_os_str().len()
                + e.link_target.as_ref().map_or(0, |p| p.as_os_str().len())
                + e.rel_parent.as_ref().map_or(0, String::capacity)) as u64
        })
        .sum()
}
pub fn content_bytes(ws: &crate::workspace::Workspace, ctx: &egui::Context) -> u64 {
    let textures: u64 = ctx
        .tex_manager()
        .read()
        .allocated()
        .filter(|(id, _)| **id != egui::TextureId::Managed(0))
        .map(|(_, meta)| meta.bytes_used() as u64)
        .sum();
    let mut seen = std::collections::HashSet::new();
    let mut total = textures;
    for tab in ws.all_tabs() {
        for entries in std::iter::once(&tab.listing.entries)
            .chain(tab.tree_children.values().map(|l| &l.entries))
            .chain(
                tab.column_ancestors
                    .iter()
                    .chain(tab.column_current.iter())
                    .chain(tab.column_preview.iter())
                    .flat_map(|c| [&c.entries, &c.source.listing.entries]),
            )
        {
            if seen.insert(std::sync::Arc::as_ptr(entries)) {
                total += entries_bytes(entries);
            }
        }
    }
    total
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rss_uses_resident_not_virtual_pages() {
        assert_eq!(rss_from_statm("999 12 4 0", 4096), Some(49152));
    }
    #[test]
    fn invalid_proc_data_is_unavailable() {
        assert_eq!(rss_from_statm("bad", 4096), None);
        assert_eq!(rss_from_statm("1 2", -1), None);
    }
}
