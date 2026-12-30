use super::dialogs::Modal;
use super::*;
use crate::ui::options::{Kind, SETTINGS};
impl Filespace {
    pub(super) fn edit_setting(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cfg = &mut self.core.cfg;
        let value = match SETTINGS[index].kind {
            Kind::Bool(get, set) => {
                let value = !get(cfg);
                set(cfg, value);
                None
            }
            Kind::Choice(get, set, labels) => {
                let value = (get(cfg) + 1) % labels.len();
                set(cfg, value);
                None
            }
            Kind::Slider { get, .. } => Some(get(cfg).to_string()),
            Kind::Text { field, .. } => Some(field(cfg).clone()),
            Kind::Custom(_) => match SETTINGS[index].label {
                "Dark color scheme" | "Light color scheme" => {
                    let dark = SETTINGS[index].label.starts_with("Dark");
                    let names = crate::ui::theme::scheme_names_for(dark);
                    let field = if dark {
                        &mut cfg.dark_scheme
                    } else {
                        &mut cfg.light_scheme
                    };
                    let next = names
                        .iter()
                        .position(|x| x == field)
                        .map(|i| (i + 1) % names.len())
                        .unwrap_or(0);
                    if let Some(name) = names.get(next) {
                        *field = name.clone();
                    }
                    None
                }
                "Date format" => Some(cfg.date_format.clone()),
                label if label.contains("ignore") => Some(cfg.search_ignore.join(", ")),
                _ => {
                    self.modal = Some(Modal::Favorites);
                    cx.notify();
                    return;
                }
            },
        };
        if let Some(value) = value {
            self.modal = Some(Modal::Setting(index));
            self.input.update(cx, |s, cx| {
                s.set_value(value, window, cx);
                s.focus(window, cx);
            });
        }
        self.core.native_config_changed();
        self.tick(cx);
        cx.notify();
    }
    pub(super) fn save_setting(&mut self, index: usize, text: &str) -> Result<(), String> {
        match SETTINGS[index].kind {
            Kind::Slider { set, min, max, .. } => {
                let value = text
                    .parse::<f32>()
                    .map_err(|_| "Enter a number".to_owned())?;
                if !value.is_finite() || value < min || value > max {
                    return Err(format!("Enter a value between {min} and {max}"));
                }
                set(&mut self.core.cfg, value);
            }
            Kind::Text { field, .. } => *field(&mut self.core.cfg) = text.to_owned(),
            Kind::Custom(_) => {
                if SETTINGS[index].label == "Date format" {
                    if chrono::format::StrftimeItems::new(text)
                        .any(|x| matches!(x, chrono::format::Item::Error))
                    {
                        return Err("Invalid date format".into());
                    }
                    self.core.cfg.date_format = text.to_owned();
                } else {
                    self.core.cfg.search_ignore = text
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect();
                }
            }
            _ => {}
        }
        self.core.native_config_changed();
        Ok(())
    }
    pub(super) fn setting_value(&self, index: usize) -> String {
        let cfg = &self.core.cfg;
        match SETTINGS[index].kind {
            Kind::Bool(get, _) => {
                if get(cfg) {
                    "On".into()
                } else {
                    "Off".into()
                }
            }
            Kind::Choice(get, _, labels) => labels.get(get(cfg)).unwrap_or(&"Default").to_string(),
            Kind::Slider { get, suffix, .. } => format!("{}{}", get(cfg), suffix),
            Kind::Text { field, .. } => field(&mut cfg.clone()).clone(),
            Kind::Custom(_) => match SETTINGS[index].label {
                "Dark color scheme" => cfg.dark_scheme.clone(),
                "Light color scheme" => cfg.light_scheme.clone(),
                "Date format" => cfg.date_format.clone(),
                label if label.contains("ignore") => cfg.search_ignore.join(", "),
                _ => format!("{} favorites", cfg.favorite_commands.len()),
            },
        }
    }
}
