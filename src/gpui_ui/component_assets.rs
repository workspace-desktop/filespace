//! Small native control glyph set used by gpui-component's menus and input controls.
use gpui::{AssetSource, SharedString};
use std::borrow::Cow;
pub struct Assets;
impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        let geometry = match path {
            "icons/chevron-right.svg" => "<path d='m9 6 6 6-6 6'/>",
            "icons/chevron-left.svg" => "<path d='m15 6-6 6 6 6'/>",
            "icons/chevron-down.svg" => "<path d='m6 9 6 6 6-6'/>",
            "icons/chevron-up.svg" => "<path d='m6 15 6-6 6 6'/>",
            "icons/check.svg" => "<path d='m5 12 4 4 10-10'/>",
            "icons/x.svg" | "icons/close.svg" => "<path d='m6 6 12 12M6 18 18 6'/>",
            "icons/circle-x.svg" => "<circle cx='12' cy='12' r='9'/><path d='m9 9 6 6m-6 0 6-6'/>",
            "icons/search.svg" => "<circle cx='10' cy='10' r='6'/><path d='m15 15 5 5'/>",
            "icons/copy.svg" => {
                "<rect x='8' y='8' width='12' height='12' rx='2'/><path d='M16 8V4H4v12h4'/>"
            }
            "icons/loader-circle.svg" | "icons/loader.svg" => "<path d='M20 12a8 8 0 1 1-8-8'/>",
            _ => return Ok(None),
        };
        Ok(Some(Cow::Owned(format!("<svg xmlns='http://www.w3.org/2000/svg' width='24' height='24' viewBox='0 0 24 24' fill='none' stroke='black' stroke-width='2' stroke-linecap='round' stroke-linejoin='round'>{geometry}</svg>").into_bytes())))
    }
    fn list(&self, _: &str) -> anyhow::Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}
