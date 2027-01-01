//! The window about Filespace: its version, where to read and ask more, and the license.

use crate::commands::{Action, CommandId};
use crate::fs::web::Address;
use crate::launch_args::version;
use crate::ui::sysicons::OwnIcon;
use crate::ui::{Shared, chrome, dialogs, menu::Row, palette, tips::Tip};
use egui::{Id, Key, RichText, Sense, TextStyle, vec2};
use egui_phosphor::regular as ph;
use std::sync::OnceLock;

pub const WHAT: &str = "A fast, keyboard- and mouse-friendly file manager for Linux";
/// Whoever has the program has to learn from it whose it is, and that there is no warranty (GPL 3, section 5).
pub const LICENSE: &str = "© 2026 Silas Vogt. Free software under the GNU General Public License, \
                           version 3, without any warranty.";

const LINKS: [(&str, &str, &str); 4] = [
    (
        ph::GLOBE,
        "Website",
        "https://workspacedesktop.org/filespace",
    ),
    (
        ph::CHATS,
        "Ask or report a problem",
        "https://github.com/workspace-desktop/filespace/discussions",
    ),
    (
        ph::CODE,
        "Source code",
        "https://github.com/workspace-desktop/filespace",
    ),
    (
        ph::SCALES,
        "License",
        "https://github.com/workspace-desktop/filespace/blob/main/LICENSE",
    ),
];

/// The name of the system from the text of `/etc/os-release`.
fn system_name(text: &str) -> Option<String> {
    let name = text
        .lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="))?;
    let name = name.trim().trim_matches(['"', '\'']);
    (!name.is_empty()).then(|| name.to_owned())
}

/// Such as "Fedora Linux 44 (KDE Plasma)" and "Wayland".
fn system() -> &'static [String; 2] {
    static SYSTEM: OnceLock<[String; 2]> = OnceLock::new();
    SYSTEM.get_or_init(|| {
        let files = ["/etc/os-release", "/usr/lib/os-release"].into_iter();
        let mut texts = files.filter_map(|file| std::fs::read_to_string(file).ok());
        let name = texts.find_map(|text| system_name(&text));
        let screen = if chrome::on_wayland() {
            "Wayland"
        } else {
            "X11"
        };
        [name.unwrap_or_else(|| "Linux".into()), screen.into()]
    })
}

/// What a report about a problem needs.
pub fn details() -> String {
    let [name, screen] = system();
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let desktop = if desktop.is_empty() {
        "unknown"
    } else {
        &desktop
    };
    let version = version();
    format!("Filespace {version}\nSystem: {name}\nDesktop: {desktop} ({screen})")
}

/// Returns false when the window should close.
pub fn show(ctx: &egui::Context, sh: &mut Shared, copied: &mut bool) -> bool {
    // (Tab leads to a button, which Enter is for then)
    let is_free = ctx.memory(|m| m.focused().is_none());
    if !palette::take_key(ctx, Key::Escape).is_empty()
        || is_free && !palette::take_key(ctx, Key::Enter).is_empty()
    {
        return false;
    }
    let theme = sh.theme.clone();
    let mut close = false;
    let id = Id::new("filespace_about");
    let (_, outside) = palette::dialog_shell(ctx, id, &theme, 430.0, |ui| {
        // (the buttons stay in view, however low the window is)
        let room = palette::ListRoom::new(ctx, id);
        let area = egui::ScrollArea::vertical().auto_shrink([false, true]);
        let area = area
            .max_height(room.height)
            .min_scrolled_height(room.height);
        let texts = area.show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(6.0);
                let (place, _) = ui.allocate_exact_size(vec2(88.0, 88.0), Sense::hover());
                if let Some(icon) = sh.assets.icons.own(OwnIcon::App, place.width()) {
                    let whole = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
                    ui.painter()
                        .image(icon.id(), place, whole, egui::Color32::WHITE);
                }
                ui.add_space(4.0);
                ui.label(RichText::new("Filespace").size(24.0).color(theme.text));
                ui.label(RichText::new(format!("Version {}", version())).color(theme.text));
                let [name, screen] = system();
                let system =
                    dialogs::no_lone_word_in(ui, &format!("{name} · {screen}"), TextStyle::Small);
                ui.label(RichText::new(system).small().color(theme.text_dim));
                ui.add_space(8.0);
                ui.label(dialogs::even_text(ui, WHAT, TextStyle::Body, theme.text));
            });
            ui.add_space(10.0);
            for (icon, label, url) in LINKS {
                let row = Row::new(icon, label).trailing(ph::ARROW_SQUARE_OUT);
                let row = ui.add(row.tip(url));
                if palette::answered(&row)
                    && let Some(address) = Address::parse(url)
                {
                    sh.act(Action::OpenInBrowser(address));
                }
            }
            let keys = Row::new(ph::KEYBOARD, CommandId::KeyboardShortcuts.label());
            let keys = keys.trailing(sh.shortcut(CommandId::KeyboardShortcuts));
            if palette::answered(&ui.add(keys)) {
                sh.run(CommandId::KeyboardShortcuts);
                close = true;
            }
            ui.add_space(8.0);
            ui.vertical_centered(|ui| {
                let license = dialogs::even_text(ui, LICENSE, TextStyle::Small, theme.text_dim);
                ui.label(license);
            });
        });
        ui.add_space(12.0);
        dialogs::button_row(ui, |ui| {
            let button = dialogs::accent_button("Close", theme.accent, theme.on_accent);
            close |= ui.add(button).clicked();
            let (icon, name) = match *copied {
                true => (ph::CHECK, "Copied"),
                false => (ph::COPY, "Copy Details"),
            };
            let button = egui::Button::new(format!("{icon} {name}")).min_size(vec2(112.0, 26.0));
            let button = ui.add(button).called(name);
            let about = "The version and your system, for a report about a problem";
            if button.described(about).tip(about).clicked() {
                ctx.copy_text(details());
                *copied = true;
            }
        });
        // (`inner_rect` is from before it was made smaller for a short text)
        let height = texts.inner_rect.height().min(texts.content_size.y);
        room.measure(ui, height);
    });
    !(close || outside)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::palette::smoke::Env;
    use egui::{Event, Modifiers};

    #[test]
    fn the_system_has_a_name() {
        let file =
            "NAME=\"Fedora Linux\"\nPRETTY_NAME=\"Fedora Linux 44 (KDE Plasma)\"\nID=fedora\n";
        assert_eq!(system_name(file).unwrap(), "Fedora Linux 44 (KDE Plasma)");
        assert_eq!(system_name("PRETTY_NAME=Void\n").unwrap(), "Void");
        assert_eq!(system_name("NAME=x\nPRETTY_NAME=\"\"\n"), None);
        assert!(details().starts_with(&format!("Filespace {}\nSystem: ", version())));
    }

    #[test]
    fn enter_opens_the_link_that_tab_leads_to() {
        let mut env = Env::new(std::path::Path::new("/"));
        let mut copied = false;
        let mut send = |key: Option<Key>, pressed| {
            let event = key.map(|key| Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
            let events = event.into_iter().collect();
            let stays = env.frame(events, |ctx, sh, _| show(ctx, sh, &mut copied));
            (stays, std::mem::take(&mut env.actions))
        };
        send(None, true);
        for (_, _, url) in LINKS {
            assert!(send(Some(Key::Tab), true).0);
            let (stays, actions) = send(Some(Key::Enter), true);
            assert!(stays);
            assert!(
                matches!(&actions[..], [Action::OpenInBrowser(to)] if to.as_str() == url),
                "{url}: {actions:?}"
            );
            // (as long as it is held, and when it is let go)
            for pressed in [true, true, false] {
                let (stays, actions) = send(Some(Key::Enter), pressed);
                assert!(stays && actions.is_empty(), "{url}: {actions:?}");
            }
        }
        let mut press = |key| send(key, true);
        press(Some(Key::Tab));
        let (stays, actions) = press(Some(Key::Enter));
        assert!(!stays, "the other window opens instead");
        let keys = CommandId::KeyboardShortcuts;
        assert!(matches!(&actions[..], [Action::Run(id)] if *id == keys));
        assert!(!press(Some(Key::Escape)).0);
    }

    #[test]
    fn the_last_line_is_never_a_single_word() {
        let mut env = Env::new(std::path::Path::new("/"));
        let mut lines = std::collections::BTreeSet::new();
        for width in (160..620).step_by(7) {
            env.frame(vec![], |ctx, _, _| {
                egui::Area::new(Id::new("texts")).show(ctx, |ui| {
                    ui.set_width(width as f32);
                    for text in [WHAT, LICENSE] {
                        let color = egui::Color32::WHITE;
                        let even = dialogs::even_text(ui, text, TextStyle::Body, color);
                        let last = even.rows.last().unwrap().text();
                        let words = last.split_whitespace().count();
                        assert!(words > 1, "{width}: {last:?}");
                        lines.insert(even.rows.len());
                    }
                })
            });
        }
        assert!(
            lines.contains(&1) && lines.contains(&2) && lines.contains(&5),
            "{lines:?}"
        );
    }

    #[test]
    fn it_fits_into_a_low_window_with_any_font() {
        for (font, height) in [(13.0, 800.0), (13.0, 480.0), (13.0, 300.0), (32.0, 480.0)] {
            let mut env = Env::new(std::path::Path::new("/"));
            env.use_font(font);
            env.screen = vec2(800.0, height);
            for _ in 0..5 {
                env.frame(vec![], |ctx, sh, _| show(ctx, sh, &mut false));
            }
            let area = env.ctx.memory(|m| m.area_rect("filespace_about")).unwrap();
            assert!(
                area.top() >= 0.0 && area.bottom() <= height,
                "{font} {height}: {area}"
            );
        }
    }

    #[test]
    fn enter_closes_it_at_once() {
        let mut env = Env::new(std::path::Path::new("/"));
        let enter = Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        for (events, stays) in [(vec![], true), (vec![enter], false)] {
            let shown = env.frame(events, |ctx, sh, _| show(ctx, sh, &mut false));
            assert_eq!(shown, stays);
        }
    }
}
