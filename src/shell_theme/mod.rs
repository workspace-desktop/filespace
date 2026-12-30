//! The theme of the Workspace desktop, `~/.config/theshell/theme.css`.
//!
//! It is written for the parts of Workspace's own windows, by a contract that [`contract`]
//! reads. Filespace's parts take the look of those in Workspace's Settings, its menus and its
//! launcher. What a theme leaves out has the colors that Workspace gives GTK and Qt apps
//! (`appPalette` in its `app-styles.js`).
mod contract;

use crate::ui::Theme;
use crate::ui::theme::mix;
use contract::{Contract, Sheet};
pub use contract::{EDGE, Look, NO_BORDER, Rgba, SIDE};
use egui::{Color32, Stroke};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

/// The parts of the contract that Filespace's take after.
const WINDOW: &str = "window.theshell-settings";
const TITLE: &str = "window.theshell-settings > headerbar.titlebar";
const SIDEBAR: &str = "window.theshell-settings > box.settings-sidebar";
const CARD: &str = "window.theshell-settings > box.settings-card";
const MENU: &str = "popover.theshell-menu";
const LAUNCHER_ROW: &str = "window.theshell-launcher > list > row:hover";

/// How many times as wide as high the gradients of a part are drawn, whatever its size: what is checked here
/// has to be what is seen.
fn aspect(part: &str) -> f32 {
    let (_, last) = part.rsplit_once(" > ").unwrap_or(("", part));
    let widget = last.split(['.', ':']).next().unwrap_or(last);
    match (part, widget) {
        (TITLE, _) => 20.0,
        (SIDEBAR, _) => 0.3,
        (MENU, _) => 0.7,
        (WINDOW | CARD, _) => 1.5,
        (_, "entry") => 8.0,
        (_, "button") => 3.0,
        (_, "switch") => 2.0,
        _ => 1.0,
    }
}

/// Tenths of the usual color for what is chosen. With less it could hardly be seen.
const FAINTEST: u8 = 2;

/// The least contrast of what is chosen to what is below it.
const SEEN: f32 = 1.05;

/// How those look before a theme changes them, like the style sheets of Workspace's programs.
/// Filespace gives the names with `--filespace` their values.
static STOCK: LazyLock<Sheet> = LazyLock::new(|| {
    Sheet::parse(
        "
.theshell-settings { background: var(--filespace-view); color: var(--filespace-text); }
.titlebar, .settings-sidebar { background: var(--filespace-surface); }
.titlebar { border-bottom: 1px solid alpha(currentColor, 0.08); }
.settings-sidebar row:hover { background: alpha(currentColor, 0.06); }
.settings-sidebar row:selected { background: alpha(currentColor, 0.18); }
.settings-split-sep { background: alpha(currentColor, 0.12); }
.settings-card {
  background: alpha(currentColor, 0.06);
  border: 1px solid alpha(currentColor, 0.07);
  border-radius: 14px;
}
.theshell-settings button {
  background: alpha(currentColor, 0.09);
  border: 1px solid alpha(currentColor, 0.06);
  border-radius: 6px;
}
.theshell-settings button:hover { background: alpha(currentColor, 0.15); }
.theshell-settings button:active { background: alpha(currentColor, 0.22); }
.theshell-settings button.suggested-action {
  background: var(--theshell-accent);
  color: var(--theshell-accent-fg);
  border: none;
}
.theshell-settings entry {
  background: alpha(currentColor, 0.08);
  border: 1px solid alpha(currentColor, 0.08);
  border-radius: 8px;
}
.theshell-settings switch {
  background: alpha(currentColor, 0.2);
  border: 1px solid alpha(currentColor, 0.16);
}
.theshell-settings switch:checked {
  background: var(--theshell-accent);
  background-clip: padding-box;
  border-color: shade(var(--theshell-accent), 0.8);
}
.switch-thumb, .scale-thumb { background: #ffffff; }
.scale-fill { background: var(--theshell-accent); }
.theshell-menu {
  background: var(--filespace-popup);
  color: var(--filespace-text);
  border: 1px solid alpha(currentColor, 0.12);
  border-radius: 12px;
}
.theshell-menu button:hover { background: alpha(currentColor, 0.12); }
.theshell-menu separator { background: alpha(currentColor, 0.12); }
.theshell-launcher { color: var(--filespace-text); }
.theshell-launcher row:hover { background: alpha(currentColor, 0.06); }
",
    )
});

#[derive(Clone, Debug, PartialEq)]
pub struct ShellTheme(Arc<Sheet>);

/// One part of Filespace's windows as the theme has it.
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    /// The color that widgets draw it in, which no other part has. [`crate::ui::glass`] finds
    /// it by that and gives it its light.
    pub flat: Color32,
    /// The border that goes all around.
    pub border: Stroke,
    pub look: Look,
}

impl Part {
    fn new(flat: Color32, look: Look) -> Self {
        let (width, color) = look.border_around();
        Self {
            flat,
            border: Stroke::new(width, color32(color)),
            look,
        }
    }

    /// The radius of its corners, within reason: a pill has more than it could use.
    pub fn radius(&self) -> u8 {
        self.look.radius.clamp(0.0, 18.0) as u8
    }
}

/// Every part that has more than one flat color, or can have.
#[derive(Clone, Debug, PartialEq)]
pub struct Parts {
    pub window: Part,
    pub title: Part,
    pub sidebar: Part,
    /// Other things that are raised a little. They have the color of the sidebar, but no edges.
    pub surface: Part,
    /// Settings that belong together.
    pub card: Part,
    pub menu: Part,
    pub field: Part,
    pub button: Part,
    pub button_hovered: Part,
    pub button_pressed: Part,
    /// The border of the field that has the keyboard.
    pub focus: Color32,
    /// The button that is meant to be pressed, in the accent color.
    pub main: Part,
    pub main_hovered: Part,
    pub switch: Part,
    pub switch_on: Part,
    pub switch_thumb: Color32,
    /// Of a slider, before its thumb.
    pub slider: Color32,
    pub slider_thumb: Color32,
    pub sidebar_row_hovered: Color32,
    pub sidebar_row_chosen: Color32,
    pub menu_row_hovered: Color32,
    pub menu_line: Color32,
    /// Of text, also in a field. Files that are chosen can have a stronger color.
    pub chosen_text: Color32,
}

pub fn path(config_home: &Path) -> PathBuf {
    std::env::var_os("THESHELL_THEME")
        .filter(|path| !path.is_empty())
        .map_or_else(|| config_home.join("theshell/theme.css"), PathBuf::from)
}

/// How long a theme may be, in bytes. Those that Workspace comes with have less than 15,000.
const MOST: usize = 1 << 20;

/// The text of a file, unless it is longer than any theme needs.
fn read(path: &Path) -> Option<String> {
    let mut text = String::new();
    let file = std::fs::File::open(path).ok()?;
    file.take(MOST as u64 + 1).read_to_string(&mut text).ok()?;
    (text.len() <= MOST).then_some(text)
}

/// `css`, or the theme that Workspace ships now if it is an old copy of that. Workspace knows
/// those by their checksums, and lets a copy that nobody edited follow its updates.
fn current(css: &str, workspace: &Path) -> Option<String> {
    let sum = Sha256::digest(css.as_bytes());
    let sum: String = sum.iter().map(|byte| format!("{byte:02x}")).collect();
    let list = read(&workspace.join("the-theme/bundled.js"))?;
    let (before, _) = list.split_once(&format!("'{sum}'"))?;
    let (before, _) = before.rsplit_once("': [")?;
    let (_, file) = before.rsplit_once('\'')?;
    read(&workspace.join("config").join(file))
}

impl ShellTheme {
    pub fn load(path: &Path) -> Self {
        let css = read(path).unwrap_or_default();
        let workspace = std::env::var_os("THESHELL_ROOT").map(PathBuf::from);
        let current = workspace.and_then(|workspace| current(&css, &workspace));
        Self::parse(&current.unwrap_or(css))
    }

    pub fn parse(css: &str) -> Self {
        Self(Arc::new(Sheet::parse(css)))
    }

    /// The theme in dark or in light mode. Its window has the last word, as in Workspace: that
    /// of Plan 9 is light in dark mode too.
    pub fn theme(&self, dark: bool, accent: Color32) -> Theme {
        let (theme, fits) = self.on(dark, dark, accent);
        if fits {
            return theme;
        }
        let (other, fits) = self.on(!dark, dark, accent);
        if fits { other } else { theme }
    }

    /// The theme in this mode, whatever its window looks like.
    pub fn theme_in(&self, dark: bool, accent: Color32) -> Theme {
        self.on(dark, dark, accent).0
    }

    /// The theme on a dark or a light window, and whether its own window is that. `mode` is the
    /// one it chooses its colors for: dark or not.
    fn on(&self, dark: bool, mode: bool, accent: Color32) -> (Theme, bool) {
        let look = self.look(dark, mode, accent);
        look.unwrap_or_else(|| Self::parse("").on(dark, mode, accent))
    }

    /// None if this theme is too much to do.
    fn look(&self, dark: bool, mode: bool, accent: Color32) -> Option<(Theme, bool)> {
        let rgb = Color32::from_rgb;
        let own = Contract::new(vec![&self.0], mode);
        let token = |name: &str| own.named(name).filter(|c| c.0[3] == 1.0).map(color32);
        // The colors that Workspace gives apps. It uses a dark theme such as Nord only in dark
        // mode. In light mode apps get no more than its accent.
        let (plain, grey) = if dark {
            (Color32::WHITE, rgb(0x22, 0x22, 0x26))
        } else {
            (rgb(0x20, 0x20, 0x24), rgb(0xfa, 0xfa, 0xfb))
        };
        let tint = token("--theshell-panel-tint").or_else(|| token("--theshell-surface-tint"));
        let tint = tint.filter(|tint| is_dark(*tint) == dark && contrast(plain, *tint) >= 7.0);
        let base = tint.unwrap_or(grey);
        let text = token("--theshell-panel-fg").filter(|text| contrast(*text, base) >= 7.0);
        let text = text.unwrap_or(plain);
        let mut accent = token("--theshell-accent").unwrap_or(accent);
        if contrast(accent, base) < 2.0 {
            accent = readable(accent, &[base], text);
        }
        let (view, surface, popup) = if dark {
            (
                mix(base, Color32::BLACK, 0.18),
                mix(base, text, 0.05),
                mix(base, text, 0.1),
            )
        } else {
            (
                mix(base, Color32::WHITE, 0.7),
                mix(base, text, 0.055),
                mix(base, Color32::WHITE, 0.85),
            )
        };

        // What Workspace itself defines below a theme. Nothing is blurred behind Filespace, so its
        // panels have their full color.
        let mut below = Sheet::default();
        for (name, color) in [
            ("--filespace-view", view),
            ("--filespace-surface", surface),
            ("--filespace-popup", popup),
            ("--filespace-text", text),
            ("--theshell-surface-tint", base),
            ("--theshell-panel-tint", base),
            ("--theshell-backdrop-tint", base),
            ("--theshell-panel-fg", text),
            ("--theshell-accent-fg", label(accent, 3.0)),
            ("--theshell-accent-text", label(accent, 4.5)),
        ] {
            below.name(name, &hex(color));
        }
        for name in ["surface", "panel", "backdrop"] {
            for end in ["bg", "glass"] {
                let tint = format!("var(--theshell-{name}-tint)");
                below.name(&format!("--theshell-{name}-{end}"), &tint);
            }
        }
        let mut above = Sheet::default();
        above.name("--theshell-accent", &hex(accent));
        let stock = Contract::new(vec![&STOCK, &below, &above], mode);
        let themed = Contract::new(vec![&STOCK, &below, &self.0, &above], mode);

        // What is chosen has this color, or a fainter one where that would hide the text.
        let chosen = Theme::system(dark, accent).selection;
        let share = |color: Color32, tenths: u8| color.gamma_multiply(f32::from(tenths) / 10.0);

        // Text has to be read on a surface, also when it is chosen there, and on a button of the
        // stock look that is on it.
        let button = |name: &str| format!("{CARD} > box.settings-row > {name}");
        let stock_button = stock.look(&button("button.text-button")).flat();
        let stock_card = stock.look(CARD).flat();
        let can_be_chosen = |text, below| {
            let when_chosen = on(rgba(share(chosen, FAINTEST)), below);
            let both = [below, when_chosen];
            both.iter().all(|below| contrast(text, *below) >= 4.5)
        };
        let carries = |text, surface: Color32| {
            can_be_chosen(text, surface) && contrast(text, on(stock_button, surface)) >= 4.5
        };
        // The window has cards on it, and so do dialogs, which look like menus.
        let carries_cards =
            |text, surface| carries(text, surface) && carries(text, on(stock_card, surface));

        // All else here is for a dark or a light window, so it has to be that.
        let window = themed.look(WINDOW);
        let back = on(window.flat(), view);
        // Text that one can see through is as strong as it looks.
        let front = on(window.color, back);
        let hard = hardest(front, &window, view);
        let fits =
            is_dark(back) == dark && contrast(front, back) >= 7.0 && carries_cards(front, hard);
        let windows = if fits { &themed } else { &stock };
        // The desktop is not to be seen through the window, nor the window through a menu.
        let window = windows.look(WINDOW).over(rgba(view));
        // Its edges are those of the real window, which are not drawn here.
        let window = window.without_edges();
        let back = color32(window.flat());
        let text = on(window.color, back);
        let hard = hardest(text, &window, view);

        // Filespace has one color of text for all, so a part that hides it stays as it was. If that
        // hides it too, the part gets the color of the window.
        let surface = |theme: &Contract, part: &str, fits: &dyn Fn(&Look) -> bool| {
            let mut looks = [theme, &stock].into_iter().map(|theme| theme.look(part));
            let look = looks.find(fits);
            look.unwrap_or_else(|| stock.look(part).plain(rgba(back)))
        };
        let on_window = |look: &Look| carries(text, hardest(text, look, hard));
        let mut title = surface(windows, TITLE, &on_window);
        // It is as wide as the window, so nothing is drawn at its sides.
        let [top, _, bottom, _] = title.border;
        title.border = [top, NO_BORDER, bottom, NO_BORDER];
        let sidebar = surface(windows, SIDEBAR, &on_window);
        let menu = surface(&themed, MENU, &|look| {
            carries_cards(text, hardest(text, look, base))
        });
        let menu = menu.over(rgba(base));
        let sidebar_back = hardest(text, &sidebar, hard);
        let menu_back = hardest(text, &menu, base);
        let card = surface(windows, CARD, &|look| {
            on_window(look) && carries(text, hardest(text, look, menu_back))
        });
        // All that a button or a field can be on.
        let ranges = {
            let [window_range, menu_range] = [range(&window, [view; 2]), range(&menu, [base; 2])];
            [
                window_range,
                range(&title, window_range),
                range(&sidebar, window_range),
                menu_range,
                range(&card, window_range),
                range(&card, menu_range),
            ]
        };
        let surfaces = ranges.map(|colors| hardest_of(text, colors));
        let look = |theme: &Contract, part: &str, below: &[Color32], least: f32| {
            let look = theme.look(part);
            let on_it = |below| contrast(text, hardest(text, &look, below)) >= least;
            if below.iter().all(|below| on_it(*below)) {
                look
            } else {
                stock.look(part)
            }
        };
        let control = |name: &str, least| look(windows, &button(name), &surfaces, least);
        let field = surface(windows, &button("entry"), &|look| {
            let on_it = |below: &Color32| can_be_chosen(text, hardest(text, look, *below));
            surfaces.iter().all(on_it)
        });
        let field_backs = surfaces.map(|below| hardest(text, &field, below));
        let all_backs = [surfaces, field_backs].concat();
        // As much of a color as lets the text be read on it, whatever of `below` it is on.
        let faint = |color: Color32, below: &[Color32]| {
            let can_be_read = |color: &Color32| {
                let on_it = |below| contrast(text, on(rgba(*color), below)) >= 4.5;
                below.iter().all(|below| on_it(*below))
            };
            let mut shares = (FAINTEST..=10).rev().map(|tenths| share(color, tenths));
            let strongest = shares.find(can_be_read);
            strongest.ok_or_else(|| share(color, FAINTEST))
        };
        // All the colors that something can be on, wherever a part is on another.
        let window_colors = colors_on(&window, &[view]);
        let menu_colors = colors_on(&menu, &[base]);
        let sidebar_colors = colors_on(&sidebar, &window_colors);
        let mut seen_on = [
            colors_on(&title, &window_colors),
            colors_on(&card, &window_colors),
            colors_on(&card, &menu_colors),
            sidebar_colors.clone(),
            window_colors,
            menu_colors.clone(),
        ]
        .concat();
        seen_on.extend(colors_on(&field, &seen_on));
        // What is chosen has the color of the accent, unless a part has that too: then it is darker or lighter there.
        // The text has to be read on it. That it is seen can be too much to ask, such as on a gradient from black to
        // white.
        let mark = |own: Color32, below: &[Color32], seen_on: &[Color32]| {
            let is_seen = |color: &Color32| {
                let on_it = |below: &Color32| contrast(on(rgba(*color), *below), *below) >= SEEN;
                seen_on.iter().all(on_it)
            };
            let away = if dark { Color32::BLACK } else { Color32::WHITE };
            let others = [away, text].map(|color| color.gamma_multiply(0.3));
            // (these hide what is below them, so they can be told from more than one color)
            let [r, g, b, _] = own.to_srgba_unmultiplied();
            let solid = [Color32::from_rgb(r, g, b), text].map(|color| {
                let steps = (1..=10).map(move |step| step as f32 / 10.0);
                steps.map(move |step| mix(color, away, step))
            });
            let colors = [own].into_iter().chain(others);
            let colors = colors.chain(solid.into_iter().flatten());
            let mut readable = colors.filter_map(|color| faint(color, below).ok());
            let first = readable.next();
            let color = first.into_iter().chain(readable).find(is_seen);
            color.or(first).unwrap_or_else(|| share(own, FAINTEST))
        };
        // Much is drawn flat in a share of the text color.
        const SHARES: usize = 100;
        let shares = (1..=SHARES).map(|percent| text.gamma_multiply(percent as f32 / 100.0));
        let mut taken: Vec<_> = shares.chain([accent]).collect();
        let mut part = |look: Look, below: Option<Color32>| {
            let flat = look.flat();
            let flat = below.map_or_else(|| color32(flat), |below| on(flat, below));
            Part::new(unlike(flat, &mut taken), look)
        };
        // Even the row of the stock look can hide the text on a part that the theme has changed.
        let row = |theme: &Contract, part: &str, below: &[Color32]| {
            let color = color32(look(theme, part, below, 4.5).flat());
            faint(color, below).unwrap_or_else(|faintest| faintest)
        };
        // The text on a main button may differ, as long as it can be read there.
        let main = |theme: &Contract| {
            let main = button("button.text-button.suggested-action");
            [theme.look(&main), theme.look(&format!("{main}:hover"))]
        };
        let (main, on_accent) = [windows, &stock]
            .into_iter()
            .find_map(|theme| {
                let looks = main(theme);
                let own = on(looks[0].color, on(looks[0].flat(), back));
                let label = [own, Color32::WHITE, Color32::BLACK]
                    .into_iter()
                    .find(|&label| {
                        looks.iter().all(|look| {
                            let on_it = |below| hardest_of(label, range(look, below));
                            ranges
                                .iter()
                                .all(|below| contrast(label, on_it(*below)) >= 3.0)
                        })
                    })?;
                Some((looks, label))
            })
            .unwrap_or_else(|| (main(&stock), label(accent, 3.0)));
        let [main, main_hovered] = main.map(|look| Part::new(accent, look));
        let sidebar_row_chosen = {
            // The list of pages in the options has it too.
            let below = [sidebar_back, menu_back];
            let own = row(windows, &format!("{SIDEBAR} > list > row:selected"), &below);
            mark(own, &below, &[sidebar_colors, menu_colors].concat())
        };
        let mut parts = Parts {
            window: part(window, None),
            surface: part(sidebar.clone().without_edges(), Some(back)),
            sidebar: part(sidebar, Some(back)),
            title: part(title, Some(back)),
            card: part(card, Some(back)),
            field: part(field, None),
            button: part(control("button.text-button", 4.5), None),
            // These last for a moment, and even those of the stock look can have less than 4.5.
            button_hovered: part(control("button.text-button:hover", 3.0), None),
            button_pressed: part(control("button.text-button:hover:active", 3.0), None),
            focus: {
                let border = |color: Color32| color.gamma_multiply(0.65);
                let is_seen = |below: &Color32| contrast(on(rgba(border(accent)), *below), *below);
                let is_seen = field_backs.iter().all(|below| is_seen(below) >= 1.1);
                border(if is_seen { accent } else { text })
            },
            main,
            main_hovered,
            switch: part(windows.look(&button("switch")), None),
            switch_on: part(windows.look(&button("switch:checked")), Some(back)),
            switch_thumb: color32(windows.look(&button("switch > slider.switch-thumb")).flat()),
            slider: color32(windows.look(&button("scale > highlight.scale-fill")).flat()),
            slider_thumb: color32(windows.look(&button("scale > slider.scale-thumb")).flat()),
            sidebar_row_hovered: row(
                windows,
                &format!("{SIDEBAR} > list > row:hover"),
                &[sidebar_back],
            ),
            sidebar_row_chosen,
            menu_row_hovered: row(
                &themed,
                &format!("{MENU} > button.menu-item:hover"),
                &[menu_back],
            ),
            menu_line: color32(themed.look(&format!("{MENU} > separator")).flat()),
            chosen_text: mark(chosen, &all_backs, &seen_on),
            menu: part(menu, None),
        };
        // Its border tells a button in the accent color that the pointer is on it.
        let border = &mut parts.button_hovered.border.color;
        let mut others = vec![parts.button.border.color, Color32::TRANSPARENT];
        if others.contains(border) {
            let faint = Color32::from_rgba_premultiplied(0, 0, 1, 1);
            *border = unlike(border.blend(faint), &mut others);
        }

        let mut borders = vec![parts.field.border.color, parts.button_hovered.border.color];
        let mut theme = Theme::system(dark, accent);
        theme.bg = parts.window.flat;
        theme.surface = parts.surface.flat;
        theme.popup = parts.menu.flat;
        theme.text = text;
        // It is also the border of the field that has the keyboard, which tells it from others.
        theme.selection_text = unlike(text, &mut borders);
        theme.text_dim = readable(mix(text, back, 0.45), &all_backs, text);
        theme.hover = row(&themed, LAUNCHER_ROW, &surfaces);
        theme.selection = mark(chosen, &surfaces, &seen_on);
        if seen_on.iter().any(|below| contrast(accent, *below) < 1.2) {
            theme.cursor = text;
        }
        let line = windows.look(&format!("{WINDOW} > separator.settings-split-sep"));
        theme.separator = on(line.flat(), back);
        theme.on_accent = on_accent;
        // The light goes by colors, so what stays flat must not have that of a part.
        taken.drain(..SHARES);
        for flat in [
            &mut parts.switch_thumb,
            &mut parts.sidebar_row_hovered,
            &mut parts.sidebar_row_chosen,
            &mut parts.menu_row_hovered,
            &mut parts.chosen_text,
            &mut theme.hover,
            &mut theme.alt_row,
            &mut theme.selection,
            &mut theme.separator,
            // (the button of a question about something that can't be undone)
            &mut theme.error,
        ] {
            if taken.contains(flat) {
                *flat = unlike(*flat, &mut taken);
            }
        }
        while taken.contains(&theme.weaker_selection()) {
            theme.selection = unlike(theme.selection, &mut taken);
        }
        let usual = f32::from(theme.corner_radius);
        let menu = parts.menu.radius();
        (theme.menu_radius, theme.dialog_radius) = (menu, menu);
        theme.corner_radius = parts.button.radius();
        if menu == 0 {
            theme.corner_radius = 0;
        }
        theme.rounding = f32::from(theme.corner_radius) / usual;
        theme.parts = Some(Arc::new(parts));
        let too_much = own.was_too_much() || themed.was_too_much();
        (!too_much).then_some((theme, fits))
    }
}

pub fn color32(Rgba([r, g, b, a]): Rgba) -> Color32 {
    let [r, g, b, a] = [r, g, b, a].map(|channel| (channel * 255.0).round() as u8);
    Color32::from_rgba_unmultiplied(r, g, b, a)
}

fn rgba(color: Color32) -> Rgba {
    let channels = color.to_srgba_unmultiplied();
    Rgba(channels.map(|channel| f32::from(channel) / 255.0))
}

/// `color` on top of an opaque one.
fn on(color: Rgba, below: Color32) -> Color32 {
    color32(color.over(rgba(below)))
}

/// The colors of `look` on each of those `below`.
fn colors_on(look: &Look, below: &[Color32]) -> Vec<Color32> {
    // More than this take too long, and differ too little.
    const MOST: usize = 100;
    let own = few(look.colors().map(color32).collect(), MOST);
    let below = few(below.to_vec(), MOST);
    let all = own
        .iter()
        .flat_map(|own| below.iter().map(|below| on(rgba(*own), *below)));
    few(all.collect(), MOST)
}

/// All different colors, or as many of them from the darkest to the lightest.
fn few(mut colors: Vec<Color32>, most: usize) -> Vec<Color32> {
    colors.sort_unstable_by_key(|color| color.to_array());
    colors.dedup();
    if colors.len() > most {
        colors.sort_by(|a, b| luminance(*a).total_cmp(&luminance(*b)));
        let last = colors.len() - 1;
        colors = (0..most).map(|i| colors[i * last / (most - 1)]).collect();
    }
    colors
}

/// `color`, or one close to it that is not taken.
fn unlike(color: Color32, taken: &mut Vec<Color32>) -> Color32 {
    let [r, g, b, a] = color.to_array();
    // A part that has no color still can have a border.
    let a = a.max(1);
    // Blue is seen the least. There is little of it in a color that can hardly be seen, so that
    // may have to become stronger.
    let near = (a..=255).flat_map(|a| {
        let blues = (0..=b).rev().chain(b..=a);
        blues.map(move |b| Color32::from_rgba_premultiplied(r, g, b, a))
    });
    let color = near.into_iter().find(|near| !taken.contains(near));
    let color = color.expect("there are more colors than parts");
    taken.push(color);
    color
}

/// The least and the most red, green and blue of `look` on everything between the two colors of `below`,
/// wherever each of them is.
fn range(look: &Look, below: [Color32; 2]) -> [Color32; 2] {
    let (mut least, mut most) = ([u8::MAX; 3], [0; 3]);
    for color in look.colors() {
        for below in below {
            let [r, g, b, _] = on(color, below).to_array();
            for (i, channel) in [r, g, b].into_iter().enumerate() {
                least[i] = least[i].min(channel);
                most[i] = most[i].max(channel);
            }
        }
    }
    [least, most].map(|[r, g, b]| Color32::from_rgb(r, g, b))
}

/// A color that makes `text` at least as hard to read as `look` on `below` does anywhere, also with something
/// see-through on both. So it has the most (or the least) red, green and blue of a gradient, wherever each of
/// them is: with green on it, another place can be the hardest than without.
fn hardest(text: Color32, look: &Look, below: Color32) -> Color32 {
    hardest_of(text, range(look, [below; 2]))
}

/// The same for a [`range`]. Nothing can be told of what is on top of it if the text is as bright as something
/// in there, so another part needs the range itself.
fn hardest_of(text: Color32, [least, most]: [Color32; 2]) -> Color32 {
    if luminance(text) >= luminance(most) {
        most
    } else if luminance(text) <= luminance(least) {
        least
    } else {
        // (it may be as bright as the text somewhere)
        text
    }
}

fn hex(color: Color32) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r(), color.g(), color.b())
}

fn is_dark(color: Color32) -> bool {
    luminance(color) < 0.18
}

/// White on `accent`, or black where that has less contrast.
fn label(accent: Color32, least: f32) -> Color32 {
    if contrast(Color32::WHITE, accent) >= least {
        Color32::WHITE
    } else {
        Color32::BLACK
    }
}

fn luminance(color: Color32) -> f32 {
    let [r, g, b] = [color.r(), color.g(), color.b()].map(egui::ecolor::linear_f32_from_gamma_u8);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// WCAG contrast, 1 to 21.
pub fn contrast(a: Color32, b: Color32) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// `color` moved toward `text` until it can be read on all of `below`.
fn readable(color: Color32, below: &[Color32], text: Color32) -> Color32 {
    (0..10)
        .map(|step| mix(color, text, step as f32 / 10.0))
        .find(|color| below.iter().all(|below| contrast(*color, *below) >= 4.5))
        .unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::theme::parse_hex;

    const BLUE: Color32 = Color32::from_rgb(0x35, 0x84, 0xe4);
    const ACCENTS: [&str; 9] = [
        "blue", "teal", "green", "yellow", "orange", "red", "pink", "purple", "slate",
    ];

    /// Expected colors are from Workspace's own `appPalette`.
    #[test]
    fn colors_are_those_of_other_apps() {
        let nord = ShellTheme::parse(
            "/* Nord: arctic blues */
            :root { --theshell-surface-tint: #2e3440; }
            :root { --theshell-panel-tint: #2e3440; }
            .theshell-menu, .toast { border-radius: 14px; }",
        );
        let dark = nord.theme(true, BLUE);
        assert_eq!(hex(dark.bg), "#262b34");
        assert_eq!(hex(dark.popup), "#434853");
        assert_eq!(hex(dark.surface), "#383e4a");
        assert_eq!(
            (dark.corner_radius, dark.menu_radius, dark.dialog_radius),
            (6, 14, 14)
        );
        assert_eq!(dark.round(8.0), 8.0);
        // Too dark for light mode, which keeps a light background.
        let light = nord.theme(false, BLUE);
        assert_eq!(hex(light.bg), "#fefefe");
        assert_eq!(light.accent, BLUE);
    }

    #[test]
    fn values_can_come_from_other_names_and_the_last_one_counts() {
        let bg = |css: &str| hex(ShellTheme::parse(css).theme(true, BLUE).bg);
        let expected = bg(":root { --theshell-panel-tint: #1a2030; }");
        for css in [
            ":root { --night: #1a2030; --theshell-panel-tint: var(--night); }",
            ":root { --theshell-surface-tint: #1a2030; --theshell-panel-tint: var(--theshell-surface-tint); }",
            ":root { --theshell-panel-tint: #301a20; } :root { --theshell-panel-tint: #1a2030; }",
            ":root { --theshell-panel-tint: light-dark(#ffffff, #1a2030); }",
            "@define-color night #1a2030; @define-color theshell_panel_tint @night;",
            ":root { --theshell-panel-tint: var(--unknown, #1a2030); }",
            "/* :root { --theshell-panel-tint: #111111; } */ :root { --theshell-surface-tint: #1a2030; }",
        ] {
            assert_eq!(bg(css), expected, "{css}");
        }
        let accent = ShellTheme::parse(
            ":root { --theshell-panel-fg: #ffd080; --theshell-accent: var(--theshell-panel-fg); }",
        );
        assert_eq!(hex(accent.theme(true, BLUE).accent), "#ffd080");
    }

    #[test]
    fn parts_look_as_in_the_settings_of_workspace() {
        let css = "
            .theshell-monitor, .theshell-settings {
              background-color: #16181d;
              background-image: linear-gradient(165deg, #22252c, #191b21 46%, #121419);
              color: #ededed;
            }
            .theshell-settings .titlebar { background: alpha(#13151b, 0.42); border-bottom: 2px solid #ff0000; }
            .settings-card { background: #202020; border-color: #00ff00; border-radius: 10px; }
            .settings-card button:not(.flat):not(.suggested-action) { background: #303030; border-radius: 99px; }
            .settings-card button:not(.flat):not(.suggested-action):hover { background: #404040; }
            button.suggested-action { color: #101010; }
            .settings-sidebar row:selected { background: alpha(var(--theshell-accent), 0.12); }
            .theshell-menu .menu-item:hover { background: #505050; }
            .settings-split-sep { background: #606060; }
            .theshell-menu separator { background: #707070; }
            .theshell-menu > contents { background: #181818; }";
        let theme = ShellTheme::parse(css).theme(true, BLUE);
        let parts = theme.parts.as_ref().unwrap();
        assert_eq!(hex(theme.bg), "#181a20");
        assert_eq!(theme.bg, parts.window.flat);
        assert_eq!(
            color32(parts.window.look.at(0.0, 0.0)),
            parse_hex("#22252c").unwrap()
        );
        assert_eq!(hex(theme.text), "#ededed");
        assert_eq!(
            parts.title.look.border[2],
            (2.0, Rgba([1.0, 0.0, 0.0, 1.0]))
        );
        assert_eq!(parts.title.border.width, 0.0);
        assert_eq!(parts.card.flat, parse_hex("#202020").unwrap());
        // The width is from the stock look.
        assert_eq!(parts.card.border, Stroke::new(1.0, Color32::GREEN));
        assert_eq!(parts.button.flat, parse_hex("#303030").unwrap());
        assert_eq!(parts.button_hovered.flat, parse_hex("#404040").unwrap());
        assert_eq!(theme.corner_radius, 18);
        assert_eq!(hex(theme.on_accent), "#101010");
        assert_eq!(
            theme.chosen_row(),
            Color32::from_rgba_unmultiplied(0x35, 0x84, 0xe4, 31)
        );
        assert_eq!(hex(parts.menu_row_hovered), "#505050");
        assert_eq!(hex(theme.separator), "#606060");
        assert_eq!(hex(parts.menu_line), "#707070");
        assert_eq!(hex(theme.popup), "#181818");
    }

    #[test]
    fn faint_text_counts_as_what_is_seen_of_it() {
        let theme = |part: &str, back: &str, alpha: f32| {
            let look = format!("background: {back}; color: rgba(0, 0, 0, {alpha});");
            ShellTheme::parse(&format!("{part} {{ {look} }}")).theme(false, BLUE)
        };
        let stock = ShellTheme::parse("").theme(false, BLUE);
        let window = |alpha| theme(".theshell-settings", "#ffffff", alpha);
        assert_eq!(window(0.01), stock);
        assert_eq!(hex(window(0.8).text), "#333333");
        let label = |alpha| theme("button.suggested-action", "#ffff00", alpha).on_accent;
        assert_eq!(label(0.01), Color32::BLACK);
        assert_eq!(hex(label(0.8)), "#333300");
    }

    #[test]
    fn a_part_that_hides_the_text_stays_as_it_was() {
        let css = "
            .theshell-settings { background: #ffffea; color: #000000; }
            .settings-card { background: #101010; }
            .theshell-menu { background: #101010; color: #ffffff; }";
        let theme = ShellTheme::parse(css);
        let stock = ShellTheme::parse("");
        let light = theme.theme(false, BLUE);
        assert_eq!(hex(light.bg), "#ffffea");
        let menu = |theme: &Theme| theme.parts.as_ref().unwrap().menu.look.flat();
        assert_eq!(menu(&light), menu(&stock.theme(false, BLUE)));
        assert_ne!(hex(light.parts.unwrap().card.flat), "#101010");
        // Readable in the middle, but not everywhere.
        for (color, stops) in [
            ("#ffffff", "#ffffff 40%, #000000 45%"),
            ("#ffffff", "#000 44%, #fff 45%, #fff 46%, #000 47%"),
            (
                "#ffffff",
                "90deg, #000 45%, #fff 45%, #fff 45.2%, #000 45.2%",
            ),
            ("#ffffff", "20deg, #000 44%, #fff 45%, #fff 46%, #000 47%"),
            // Only right after a stop, and only right before one.
            ("#ffffff", "#000 45%, #787878 45%, #000 46%"),
            ("#ffffff", "#000 44%, #787878 45%, #000 45%"),
            // The colors at both ends are light enough, but not what is between them.
            ("#000000", "90deg, #ff30ff 44%, #00c000 49%"),
        ] {
            for part in [".theshell-settings", ".theshell-menu", ".settings-card"] {
                let look = format!("background: linear-gradient({stops}); color: {color};");
                let theme = ShellTheme::parse(&format!("{part} {{ {look} }}"));
                let dark = color == "#ffffff";
                let [parts, stock] = [&theme, &stock].map(|t| t.theme(dark, BLUE).parts.unwrap());
                for (part, stock) in [
                    (&parts.window, &stock.window),
                    (&parts.menu, &stock.menu),
                    (&parts.card, &stock.card),
                ] {
                    assert_eq!(part.look, stock.look, "{look}");
                }
            }
        }
        let theme = ShellTheme::parse(css);
        // This window is for light mode only.
        let dark = theme.theme_in(true, BLUE);
        assert_eq!(dark.bg, stock.theme(true, BLUE).bg);
        assert_eq!(hex(dark.popup), "#101010");
    }

    /// The window alone would be dark enough for it.
    #[test]
    fn the_window_of_the_theme_decides_between_light_and_dark() {
        let paper = ".theshell-settings { background: #ffffea; color: #000000; }";
        let night = ".theshell-settings { background: #101820; color: #ffffff; }";
        let mode = ":root { --theshell-accent: light-dark(#d05050, #5080d0); }";
        for (css, dark, bg) in [(paper, false, "#ffffea"), (night, true, "#101820")] {
            let theme = ShellTheme::parse(&format!("{css} {mode}"));
            for scheme in [true, false] {
                let followed = theme.theme(scheme, BLUE);
                assert_eq!((followed.dark, hex(followed.bg).as_str()), (dark, bg));
                // Its other colors stay those for the mode that is set.
                let accent = if scheme { "#5080d0" } else { "#d05050" };
                assert_eq!(hex(followed.accent), accent);
                // Unless Filespace itself is set to one of them.
                assert_eq!(theme.theme_in(scheme, BLUE).dark, scheme);
            }
        }
        // These say nothing about the window, or nothing that can be read.
        for css in [
            "",
            ":root { --theshell-panel-tint: #ffffea; }",
            ".theshell-menu { background: #ffffea; color: #000000; }",
            ".theshell-settings { background: #ffffea; color: #ffff00; }",
            ".theshell-settings { background: light-dark(#ffffea, #101820); color: light-dark(#000000, #ffffff); }",
        ] {
            for scheme in [true, false] {
                let theme = ShellTheme::parse(css).theme(scheme, BLUE);
                assert_eq!(theme.dark, scheme, "{css}");
            }
        }
    }

    #[test]
    fn a_field_has_to_be_readable_on_cards_too() {
        let field = |card: &str| {
            let css = format!(
                ".theshell-settings {{ background: #000000; color: #ffffff; }}
                .theshell-menu, .titlebar, .settings-sidebar {{ background: #000000; }}
                .settings-card {{ background: {card}; }}
                entry {{ background: alpha(#ffffff, 0.4); }}"
            );
            let theme = ShellTheme::parse(&css).theme(true, BLUE);
            let (parts, card) = (theme.parts.unwrap(), parse_hex(card).unwrap());
            assert_eq!(parts.card.look.flat(), rgba(card));
            // The descriptions of settings are there.
            assert!(contrast(theme.text_dim, card) >= 4.5);
            parts.field.look.flat().0[3]
        };
        assert_eq!(field("#101010"), 0.4);
        assert!(field("#505050") < 0.1);
    }

    /// Those look like menus, and have cards, fields and rows like the window.
    #[test]
    fn text_has_to_be_readable_in_dialogs_too() {
        let alpha = |part: &str, menu: &str| {
            let css = format!(
                ".theshell-settings, .titlebar, .settings-sidebar {{ background: #000000; }}
                .theshell-settings {{ color: #ffffff; }}
                .theshell-menu {{ background: {menu}; }}
                {part} {{ background: alpha(#ffffff, 0.4); }}"
            );
            let theme = ShellTheme::parse(&css).theme(true, BLUE);
            let parts = theme.parts.as_ref().unwrap();
            assert_eq!(hex(color32(parts.menu.look.flat())), menu);
            let color = match part {
                ".settings-card" => parts.card.look.flat(),
                "entry" => parts.field.look.flat(),
                ".settings-sidebar row:selected" => rgba(parts.sidebar_row_chosen),
                _ => rgba(theme.hover),
            };
            let back = on(color, color32(parts.menu.look.flat()));
            assert!(contrast(Color32::WHITE, back) >= 4.5, "{part}");
            color.0[3]
        };
        for part in [
            ".settings-card",
            "entry",
            ".settings-sidebar row:selected",
            ".theshell-launcher row:hover",
        ] {
            assert!(alpha(part, "#000000") > 0.39, "{part}");
            assert!(alpha(part, "#505050") < 0.19, "{part}");
        }
    }

    /// Text can be read on all of these, but not always on the rows that the stock look has there.
    #[test]
    fn the_rows_of_the_stock_look_have_to_be_readable_too() {
        let window = ".theshell-settings { background: #000000; color: #ffffff; }";
        for (css, sidebar, menu, stays) in [
            ("", "#101010", "#101010", true),
            ("", "#686868", "#101010", false),
            ("", "#101010", "#5e5e5e", false),
            // These come from the stock look themselves.
            (":root { --theshell-panel-tint: #595959; }", "", "", false),
        ] {
            let css = if css.is_empty() {
                format!(
                    "{window}
                    .titlebar {{ background: #000000; }}
                    .settings-sidebar {{ background: {sidebar}; }}
                    .theshell-menu {{ background: {menu}; }}"
                )
            } else {
                css.to_owned()
            };
            let theme = ShellTheme::parse(&css).theme(true, Color32::WHITE);
            let parts = theme.parts.as_ref().unwrap();
            let backs = [&parts.sidebar, &parts.menu].map(|part| color32(part.look.flat()));
            for (back, expected) in backs.iter().zip([sidebar, menu]) {
                assert!(expected.is_empty() || hex(*back) == expected, "{back:?}");
            }
            let [sidebar, menu] = backs;
            for (row, back) in [
                (parts.sidebar_row_hovered, sidebar),
                (parts.sidebar_row_chosen, sidebar),
                (parts.sidebar_row_chosen, menu),
                (parts.menu_row_hovered, menu),
                (theme.hover, sidebar),
                (theme.hover, menu),
            ] {
                let row = on(rgba(row), back);
                assert!(contrast(theme.text, row) >= 4.5, "{row:?} on {back:?}");
                assert!(contrast(row, back) > 1.05, "{row:?} on {back:?} is seen");
            }
            let share = f32::from(parts.sidebar_row_chosen.a()) / 255.0;
            assert_eq!((share - 0.18).abs() < 0.01, stays, "{css}: {share}");
        }
    }

    /// The menu of the stock look is too light for this text.
    #[test]
    fn a_part_that_no_look_fits_has_the_color_of_the_window() {
        let css = ".theshell-settings { background: #000000; color: #959595; }";
        let menu = |more: &str| {
            let theme = ShellTheme::parse(&format!("{css} {more}")).theme(true, BLUE);
            assert_eq!(hex(theme.text), "#959595");
            hex(color32(theme.parts.unwrap().menu.look.flat()))
        };
        assert_eq!(menu(""), "#000000");
        assert_eq!(menu(".theshell-menu { background: #0a0a0a; }"), "#0a0a0a");
    }

    #[test]
    fn nothing_is_seen_through_a_window_or_a_menu() {
        for css in [
            ".theshell-settings, .theshell-menu { background: alpha(#202020, 0.5); }",
            ".theshell-settings, .theshell-menu { background: linear-gradient(transparent, #202020); }",
            ".theshell-settings, .theshell-menu { background: none; }",
        ] {
            let theme = ShellTheme::parse(css).theme(true, BLUE);
            let parts = theme.parts.unwrap();
            for part in [&parts.window, &parts.menu] {
                for at in [0.0, 0.5, 1.0] {
                    assert_eq!(part.look.at(at, at).0[3], 1.0, "{css}");
                }
                assert_eq!(part.flat.a(), 255);
            }
        }
    }

    #[test]
    fn names_of_chosen_files_can_be_read() {
        let stock = ShellTheme::parse("");
        for name in ACCENTS {
            let [r, g, b] = crate::desktop::gnome_accent(name).unwrap();
            let accent = Color32::from_rgb(r, g, b);
            for dark in [true, false] {
                let usual = Theme::system(dark, accent).selection;
                let theme = stock.theme(dark, accent);
                assert_eq!(theme.selection, usual, "{name}");
                assert_eq!(theme.chosen_text(), usual, "{name}");
            }
        }
        // The accent is lighter than the text, or just as light.
        for (window, text) in [("#000000", "#959595"), ("#404040", "#ffffff")] {
            let css = format!(".theshell-settings {{ background: {window}; color: {text}; }}");
            let theme = ShellTheme::parse(&css).theme(true, Color32::WHITE);
            let chosen = |selection| on(rgba(selection), theme.bg);
            let usual = chosen(Theme::system(true, Color32::WHITE).selection);
            assert!(contrast(theme.selection_text, usual) < 4.5);
            let chosen = chosen(theme.selection);
            assert!(contrast(theme.selection_text, chosen) >= 4.5, "{chosen:?}");
            assert!(contrast(chosen, theme.bg) > 1.2, "{chosen:?} is seen");
        }
    }

    #[test]
    fn chosen_text_in_a_field_can_be_read() {
        let usual = Theme::system(true, Color32::WHITE).selection;
        // Text can be read on the last one, but not when it is chosen.
        for (back, stays, fainter) in [
            ("#101010", true, false),
            ("#606060", true, true),
            ("#707070", false, false),
        ] {
            let css = format!(
                ".theshell-settings {{ background: #000000; color: #ffffff; }}
                .theshell-menu, .titlebar, .settings-sidebar {{ background: #000000; }}
                entry {{ background: {back}; }}"
            );
            let theme = ShellTheme::parse(&css).theme(true, Color32::WHITE);
            let field = on(theme.parts.as_ref().unwrap().field.look.flat(), theme.bg);
            assert_eq!(hex(field) == back, stays);
            let chosen = on(rgba(theme.chosen_text()), field);
            assert!(contrast(theme.text, chosen) >= 4.5, "{back}: {chosen:?}");
            assert!(contrast(chosen, field) > 1.05, "{back}: {chosen:?} is seen");
            // The files are not in a field.
            assert_eq!(theme.selection, usual);
            assert_eq!(theme.chosen_text() != usual, fainter, "{back}");
        }
        // Text can be read on this card, and on a button there. In a field of the stock look it could
        // just not be read when it is chosen, so that has the color of the window.
        let css = ".theshell-settings, .theshell-menu { background: #000000; color: #ffffff; }
            .settings-card { background: #686868; }";
        let theme = ShellTheme::parse(css).theme(true, Color32::WHITE);
        let parts = theme.parts.as_ref().unwrap();
        let card = Color32::from_gray(0x68);
        assert_eq!(parts.card.look.flat(), rgba(card));
        assert_eq!(parts.field.look.flat(), rgba(Color32::BLACK));
        for below in [Color32::BLACK, card] {
            let chosen = on(rgba(theme.chosen_text()), below);
            assert!(contrast(theme.text, chosen) >= 4.5, "{chosen:?}");
            assert!(contrast(chosen, below) > 1.05, "{chosen:?} is seen");
        }
    }

    /// With the selection on it, another place of a gradient can be the hardest to read.
    #[test]
    fn chosen_text_can_be_read_all_over_a_gradient() {
        // (white text is harder to read on the first color, but not with the accent on it)
        let gradients = [
            ("#00ff00", "#e60000", "#008000"),
            ("#00ffff", "#a818f0", "#007878"),
            // (dark enough to stay)
            ("#00ff00", "#600000", "#003000"),
        ];
        let parts = ["entry", ".theshell-menu", ".theshell-settings"];
        for (part, (accent, from, to)) in parts.iter().flat_map(|part| gradients.map(|g| (part, g)))
        {
            let css = format!(
                ":root {{ --theshell-accent: {accent}; }}
                .theshell-settings {{ color: #ffffff; }}
                .theshell-settings {part}, {part} {{
                    background: linear-gradient(to right, {from} 10%, {to} 30%);
                }}"
            );
            let theme = ShellTheme::parse(&css).theme(true, BLUE);
            let parts = theme.parts.as_ref().unwrap();
            if from == "#600000" {
                let look = [&parts.field, &parts.menu, &parts.window]
                    .into_iter()
                    .zip(["entry", ".theshell-menu", ".theshell-settings"])
                    .find_map(|(own, name)| (name == *part).then_some(&own.look));
                assert!(!look.unwrap().is_flat(), "{css}");
            }
            for part in [&parts.window, &parts.menu, &parts.card] {
                let backs = part.look.colors().map(|color| on(color, theme.bg));
                for back in backs.collect::<Vec<_>>() {
                    let chosen = on(rgba(theme.selection), back);
                    assert!(contrast(theme.text, chosen) >= 4.5, "{chosen:?}, {css}");
                    for field in parts.field.look.colors() {
                        let field = on(field, back);
                        let chosen = on(rgba(theme.chosen_text()), field);
                        assert!(contrast(theme.text, chosen) >= 4.5, "{chosen:?}, {css}");
                    }
                }
            }
        }
    }

    #[test]
    fn what_is_chosen_is_seen_on_the_color_of_the_accent() {
        for (dark, accent, text, others) in [
            (true, "#555555", "#ffffff", ""),
            (true, "#555555", "#ffffff", "entry { background: #000000; }"),
            (false, "#aaaaaa", "#000000", ""),
            (
                false,
                "#aaaaaa",
                "#000000",
                "entry { background: #ffffff; }",
            ),
        ] {
            let css = format!(
                ":root {{ --theshell-accent: {accent}; }}
                .theshell-settings, .settings-sidebar, entry {{ background: {accent}; color: {text}; }}
                .settings-sidebar > list > row:selected {{ background: {accent}; }}
                {others}"
            );
            let theme = ShellTheme::parse(&css).theme(dark, BLUE);
            assert_eq!(hex(theme.accent), accent);
            assert!(contrast(theme.bg, theme.accent) < 1.02);
            let side = theme.parts.as_ref().unwrap().sidebar.look.flat();
            let side = on(side, theme.bg);
            let row = on(rgba(theme.chosen_row()), side);
            assert!(contrast(row, side) >= SEEN && contrast(theme.text, row) >= 4.5);
            let field = theme.parts.as_ref().unwrap().field.look.flat();
            let field = on(field, theme.bg);
            for (chosen, back) in [(theme.selection, theme.bg), (theme.chosen_text(), field)] {
                let chosen = on(rgba(chosen), back);
                assert!(contrast(chosen, back) >= SEEN, "{chosen:?}, {css}");
                assert!(contrast(theme.text, chosen) >= 4.5, "{chosen:?}, {css}");
            }
            for back in [theme.bg, field] {
                assert!(contrast(theme.cursor, back) >= 1.2, "{css}");
            }
            assert!(contrast(theme.cursor_label(), theme.cursor) >= 4.5, "{css}");
        }
        // Usually, it all has that color.
        for (dark, name) in [true, false]
            .into_iter()
            .flat_map(|dark| ACCENTS.map(|name| (dark, name)))
        {
            let [r, g, b] = crate::desktop::gnome_accent(name).unwrap();
            let theme = ShellTheme::parse("").theme(dark, Color32::from_rgb(r, g, b));
            assert_eq!(theme.cursor, theme.accent, "{name}");
            assert_eq!(theme.cursor_label(), theme.on_accent, "{name}");
        }
    }

    /// The colors of a part as [`crate::ui::glass`] draws it on `below`.
    fn drawn(part: &Part, below: &[Color32]) -> Vec<Color32> {
        let at = |i: usize| i as f32 / (SIDE - 1) as f32;
        let own = (0..SIDE * SIDE).map(|i| part.look.at(at(i % SIDE), at(i / SIDE)));
        let mut own: Vec<_> = own.map(color32).collect();
        own.sort_unstable_by_key(|color| color.to_array());
        own.dedup();
        let own = own.iter();
        own.flat_map(|own| below.iter().map(|below| on(rgba(*own), *below)))
            .collect()
    }

    /// Everywhere, text can be read, also when it is chosen. Returns where a mark can't be told from what is
    /// below it.
    fn hidden_marks(theme: &Theme, css: &str) -> Vec<String> {
        let parts = theme.parts.as_ref().unwrap();
        let window = drawn(&parts.window, &[theme.bg]);
        let menu = drawn(&parts.menu, &[theme.popup]);
        let sidebar = drawn(&parts.sidebar, &window);
        let cards = [drawn(&parts.card, &window), drawn(&parts.card, &menu)].concat();
        let rows = [sidebar.clone(), menu.clone()].concat();
        let surfaces = [
            window.clone(),
            drawn(&parts.title, &window),
            rows.clone(),
            cards,
        ]
        .concat();
        let fields = drawn(&parts.field, &surfaces);
        for part in [&parts.main, &parts.main_hovered] {
            for below in drawn(part, &surfaces) {
                let is_read = contrast(theme.on_accent, below) >= 2.9;
                assert!(is_read, "the main button's label on {below:?}, {css}");
            }
        }
        let mut hidden = Vec::new();
        for (what, mark, on_all) in [
            ("files", theme.selection, &surfaces),
            ("text", theme.chosen_text(), &fields),
            ("text", theme.chosen_text(), &surfaces),
            ("row", theme.chosen_row(), &rows),
            ("cursor", theme.cursor, &surfaces),
        ] {
            for below in on_all {
                assert!(
                    contrast(theme.text, *below) >= 4.4,
                    "{what} on {below:?}, {css}"
                );
                let mark = on(rgba(mark), *below);
                let is_read = what == "cursor" || contrast(theme.text, mark) >= 4.4;
                assert!(is_read, "{what} chosen on {below:?}, {css}");
                if contrast(mark, *below) < SEEN - 0.01 {
                    hidden.push(format!("{what} on {below:?}"));
                }
            }
        }
        hidden.dedup();
        hidden
    }

    #[test]
    fn themes_that_hid_something_do_so_no_more() {
        for (css, stays) in [
            // All black if it is as wide as high, but a field is drawn wider, and then its left side was white.
            (
                ".theshell-settings entry { background:
                    linear-gradient(315deg, #000 76%, transparent 77%),
                    linear-gradient(225deg, #000 76%, #fff 77%); }",
                "",
            ),
            // The field has the color of the accent on the left of the menu only.
            (
                ":root { --theshell-accent: #555555; }
                .theshell-menu { background: linear-gradient(to right, #000 40%, #202020 50%); }
                .theshell-settings entry { background: #ffffff55; }",
                "field",
            ),
            // The accent is not seen on the field, and black not on the window.
            (
                ":root { --theshell-accent: #757575; }
                .theshell-settings { background: #000; color: #fff; }
                .theshell-settings entry { background: #757575; }",
                "",
            ),
            // The row is seen on the sidebar, but not in the options.
            (
                ".theshell-menu { background: #505050; }
                .settings-sidebar row:selected { background: alpha(#505050, 0.5); }",
                "menu",
            ),
            // Of all colors for a chosen text, only black is seen everywhere.
            (
                ":root { --theshell-accent: #636342; }
                .theshell-settings { color: #ffffff; background:
                    linear-gradient(197deg, #2d0a17, #110a08 46%, #1e2f30); }
                .settings-card { background: linear-gradient(135deg, #ffffff20, #ffffff08); }
                .theshell-menu { background: #43431b; }
                entry { background: alpha(#ffffff, 0.17); }",
                "",
            ),
            // The black label can be read on the upper side of the window only.
            (
                ".theshell-settings, .theshell-menu, .titlebar, .settings-sidebar {
                    background: linear-gradient(#5c5c5c 10%, #000 30%); }
                button.suggested-action { color: #000; background:
                    linear-gradient(to right, transparent 83%, #fff 84%),
                    linear-gradient(45deg, transparent 89%, #000 90%); }",
                "",
            ),
            (
                ".theshell-settings, .theshell-menu, .titlebar, .settings-sidebar {
                    background: linear-gradient(#5c5c5c 10%, #000 30%); }
                button.suggested-action { color: #000; background: transparent; }",
                "",
            ),
            // The label is brighter than one end of the window and darker than the other.
            (
                ".theshell-settings, .theshell-menu, .titlebar, .settings-sidebar {
                    background: linear-gradient(#00f 10%, #000 30%); }
                button.suggested-action { color: #444; background: alpha(#fff, 0.4); }",
                "",
            ),
        ] {
            let theme = ShellTheme::parse(css).theme(true, BLUE);
            let parts = theme.parts.as_ref().unwrap();
            match stays {
                "field" => assert_eq!(color32(parts.field.look.flat()).a(), 0x55),
                "menu" => assert_eq!(hex(color32(parts.menu.look.flat())), "#505050"),
                _ => {}
            }
            assert_eq!(hidden_marks(&theme, css), [""; 0], "{css}");
        }
    }

    /// Of flat and see-through colors, sharp gradients in two layers, and the accent's own color.
    #[test]
    fn random_themes_hide_nothing() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = move |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as usize % below
        };
        let mut gradients = 0;
        for _ in 0..120 {
            let dark = random(2) == 0;
            let color = |random: &mut dyn FnMut(usize) -> usize| {
                let level = if dark { random(110) } else { 160 + random(96) };
                format!("#{level:02x}{level:02x}{level:02x}")
            };
            let accent = color(&mut random);
            let mut css = format!(":root {{ --theshell-accent: {accent}; }}");
            for part in [
                ".theshell-settings",
                ".titlebar",
                ".settings-sidebar",
                ".settings-card",
                ".theshell-menu",
                "entry",
                ".settings-sidebar row:selected",
            ] {
                let (a, b) = (color(&mut random), color(&mut random));
                let (kind, angle, at) = (random(5), random(360), 20 + random(60));
                let back = match kind {
                    0 => continue,
                    1 => accent.clone(),
                    2 => format!("alpha({a}, 0.{})", 1 + random(9)),
                    3 => a,
                    _ => format!(
                        "linear-gradient({angle}deg, {a} {at}%, transparent {at}%),
                        linear-gradient({}deg, {b} {at}%, {a} {at}%)",
                        random(360)
                    ),
                };
                css += &format!("{part} {{ background: {back}; }}");
            }
            if random(2) == 0 {
                let (label, back) = (random(256), random(256));
                let see_through = random(100);
                css += &format!(
                    "button.suggested-action {{ color: #{label:02x}{label:02x}{label:02x}; background:
                    alpha(#{back:02x}{back:02x}{back:02x}, 0.{see_through:02}); }}"
                );
            }
            let theme = ShellTheme::parse(&css).theme(dark, BLUE);
            let parts = theme.parts.as_ref().unwrap();
            for part in [&parts.window, &parts.menu, &parts.field, &parts.card] {
                gradients += usize::from(!part.look.is_flat());
            }
            assert_eq!(hidden_marks(&theme, &css), [""; 0], "{css}");
        }
        assert!(gradients > 50, "{gradients}");
    }

    /// The label is a little further away than one end of the window, and the button turns that round.
    #[test]
    fn a_see_through_main_button_has_a_label_that_can_be_read() {
        for (dark, window, label, button) in [
            (true, "#5c5c5c 10%, #000 30%", "#5d5d5d", "#fff, 0.51"),
            (false, "#9c9c9c 10%, #fff 30%", "#989898", "#000, 0.52"),
        ] {
            let css = format!(
                ".theshell-settings, .theshell-menu, .titlebar, .settings-sidebar {{
                    background: linear-gradient({window}); }}
                button.suggested-action {{ color: {label}; background: alpha({button}); }}"
            );
            let theme = ShellTheme::parse(&css).theme(dark, BLUE);
            assert!(!theme.parts.as_ref().unwrap().window.look.is_flat());
            hidden_marks(&theme, &css);
        }
    }

    /// See-through ones, on gradients that can have the color of the label somewhere.
    #[test]
    fn the_label_of_a_random_main_button_can_be_read() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = move |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) % below
        };
        let mut own_labels = 0;
        for _ in 0..400 {
            let [from, label, back] = [0; 3].map(|_| random(1 << 24));
            // (a dark one, as the text is white)
            let from = from & 0x3f_3fff;
            let css = format!(
                ".theshell-settings, .theshell-menu, .titlebar, .settings-sidebar {{
                    background: linear-gradient(#{from:06x} 10%, #000 30%); }}
                button.suggested-action {{ color: #{label:06x};
                    background: alpha(#{back:06x}, 0.{:02}); }}",
                random(100)
            );
            let theme = ShellTheme::parse(&css).theme(true, BLUE);
            own_labels += usize::from(hex(theme.on_accent) == format!("#{label:06x}"));
            hidden_marks(&theme, &css);
        }
        assert!(own_labels > 50, "{own_labels}");
    }

    #[test]
    fn a_field_with_the_keyboard_is_told_from_others() {
        let css = "entry, .settings-card button:hover { border: 1px solid currentColor; }";
        let theme = ShellTheme::parse(css);
        for dark in [true, false] {
            let theme = theme.theme(dark, BLUE);
            let parts = theme.parts.unwrap();
            for part in [&parts.field, &parts.button_hovered] {
                assert_eq!(part.border.color, theme.text);
                assert_ne!(part.border.color, theme.selection_text);
            }
        }
    }

    /// It has the color of the accent, unless the field has that too.
    #[test]
    fn the_border_of_the_field_with_the_keyboard_is_seen() {
        let mut hidden = 0;
        for name in ACCENTS {
            let [r, g, b] = crate::desktop::gnome_accent(name).unwrap();
            let accent = Color32::from_rgb(r, g, b);
            for (css, dark) in [
                ("", true),
                ("", false),
                ("entry { background: var(--theshell-accent); }", true),
                ("entry { background: var(--theshell-accent); }", false),
            ] {
                let theme = ShellTheme::parse(css).theme(dark, accent);
                let parts = theme.parts.unwrap();
                let field = parts.field.look.flat();
                for below in [&parts.window, &parts.sidebar, &parts.card, &parts.menu] {
                    let field = on(field, below.flat);
                    let border = on(rgba(parts.focus), field);
                    assert!(contrast(border, field) >= 1.1, "{name} {dark} {css}");
                }
                let is_accent = parts.focus == theme.accent.gamma_multiply(0.65);
                assert!(is_accent || !css.is_empty(), "{name} {dark}");
                hidden += usize::from(!is_accent);
            }
        }
        assert!(hidden > 0, "no field had the color of the accent");
    }

    #[test]
    fn there_is_a_color_for_every_part() {
        for [level, alpha] in [[0, 0], [0, 1], [255, 1], [0, 2], [0, 255], [255, 255]] {
            let start = Color32::from_rgba_unmultiplied(level, level, level, alpha);
            let mut taken = Vec::new();
            for _ in 0..30 {
                let color = unlike(start, &mut taken);
                assert_eq!(taken.iter().filter(|other| **other == color).count(), 1);
                assert!(color.a().abs_diff(start.a()) < 8, "{color:?}");
            }
        }
        let faint = ShellTheme::parse(".theshell-settings button { background: #00000001; }");
        faint.theme(true, BLUE);
    }

    #[test]
    fn labels_on_the_accent_can_be_read() {
        let on = |css: &str, accent: &str| {
            let accent = parse_hex(accent).unwrap();
            let theme = ShellTheme::parse(css).theme(true, accent);
            assert_eq!(theme.accent, accent);
            theme.on_accent
        };
        // For small labels, which need more contrast.
        let glass = ":root { --theshell-accent-fg: var(--theshell-accent-text); }";
        let nord = ":root { --theshell-panel-tint: #2e3440; }";
        for (css, accent, label) in [
            (nord, "#88c0d0", Color32::BLACK),
            (nord, "#ffff00", Color32::BLACK),
            (nord, "#3584e4", Color32::WHITE),
            (glass, "#3584e4", Color32::BLACK),
            (glass, "#1c71d8", Color32::WHITE),
            // It is on the button, whatever the accent is.
            (
                "button.suggested-action { background: #000000; color: #ffffff; }",
                "#ffff00",
                Color32::WHITE,
            ),
            (
                "button.suggested-action { background: #000000; color: #101010; }",
                "#ffff00",
                Color32::WHITE,
            ),
        ] {
            assert_eq!(on(css, accent), label, "{accent}");
        }
        // Nothing can be read on both of these.
        let css = "
            button.suggested-action { background: #000000; }
            button.suggested-action:hover { background: #ffffff; }";
        let accent = parse_hex("#3584e4").unwrap();
        let [theme, stock] = [css, ""].map(|css| ShellTheme::parse(css).theme(true, accent));
        assert_eq!(theme.on_accent, stock.on_accent);
        let main = |theme: &Theme| theme.parts.as_ref().unwrap().main.look.flat();
        assert_eq!(main(&theme), main(&stock));
    }

    #[test]
    fn a_missing_or_broken_file_gives_plain_colors() {
        for css in [
            "",
            "/*",
            "}}{",
            ":root { --theshell-panel-tint",
            "é*/ü{",
            ":root { --theshell-panel-tint: var(--theshell-panel-tint); }",
            "@define-color a @b; @define-color b @a; .theshell-settings { background: @a; }",
        ] {
            let theme = ShellTheme::parse(css).theme(true, Color32::BLACK);
            assert_eq!(hex(theme.bg), "#1c1c1f", "{css}");
            assert!(contrast(theme.accent, theme.bg) >= 4.5);
        }
    }

    /// Small files, but each use of a name is replaced by its long value.
    #[test]
    fn a_theme_that_is_too_much_to_do_gives_plain_colors() {
        let plain = ShellTheme::parse("").theme(true, BLUE);
        let long = format!("{}{}", "var(--e)".repeat(64), "x".repeat(3400));
        let colors = "a: var(--b);".repeat(100_000);
        let long = format!(":root {{ --e:; --b: {long}; }} * {{ color: #ff0000; {colors} }}");
        let words = format!(":root {{ --b: {}; }}", "red ".repeat(1000));
        let words = format!("{words} * {{ {} }}", "border: var(--b);".repeat(10_000));
        for css in [long, words] {
            assert_eq!(ShellTheme::parse(&css).theme(true, BLUE), plain);
        }
    }

    #[test]
    fn a_file_that_is_too_long_gives_plain_colors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("theme.css");
        let css = ":root { --theshell-panel-tint: #2e3440; }";
        let bg = |length: usize| {
            std::fs::write(&path, css.to_owned() + &" ".repeat(length - css.len())).unwrap();
            hex(ShellTheme::load(&path).theme(true, BLUE).bg)
        };
        let [theme, plain] = [css, ""].map(|css| hex(ShellTheme::parse(css).theme(true, BLUE).bg));
        assert_ne!(theme, plain);
        assert_eq!([bg(MOST), bg(MOST + 1)], [theme, plain]);
    }

    #[test]
    fn an_old_copy_of_a_shipped_theme_follows_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        // The checksum of "old".
        let sum = "cba06b5736faf67e54b07b561eae94395e774c517a7d910a54369e1263ccfbd4";
        let list = format!(
            "export const BUNDLED = {{
    'theme.example.css': [
        '0000',
    ],
    'themes/nord.css': [
        '1111',
        '{sum}',
    ],
}};"
        );
        file("the-theme/bundled.js", &list);
        assert_eq!(current("old", dir.path()), None);
        file("config/themes/nord.css", "new");
        assert_eq!(current("old", dir.path()).as_deref(), Some("new"));
        assert_eq!(current("edited", dir.path()), None);
        assert_eq!(current("old", Path::new("/nowhere")), None);
    }
}
