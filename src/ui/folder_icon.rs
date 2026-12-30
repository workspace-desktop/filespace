//! Filespace's own folder icon in the accent color, or in a fixed one of the nine desktop
//! accents. The desktop icon theme's folder stays available as an option.
use egui::Color32;

/// The drawing. Only its four gradient colors change; `scripts/accent-icons.py` writes the
/// same variants to `assets/folders/`.
const SVG: &str = include_str!("../../assets/folder.svg");
/// The colors in the drawing, in the order of [`Colors`].
const DRAWN: [&str; 4] = ["#ff8055", "#d21c01", "#e13019", "#a11200"];

/// The front panel from left to right, then the darker back panel. Each fades to a darker
/// shade of its own color.
pub type Colors = [Color32; 4];

/// Accent name and [`Colors`].
const ACCENTS: [(&str, [u32; 4]); 9] = [
    ("blue", [0x48b7f6, 0x005db9, 0x1769c6, 0x004288]),
    ("teal", [0x54c2c8, 0x026979, 0x1b7585, 0x034b57]),
    ("green", [0x86c06a, 0x006e25, 0x197a31, 0x004e18]),
    ("yellow", [0xf7c948, 0xb26c02, 0xbf781d, 0x8b5301]),
    ("orange", [0xff9e52, 0xc44002, 0xd24d1a, 0x962f01]),
    ("red", [0xfe7886, 0xaf0025, 0xbd1d31, 0x7f0018]),
    ("pink", [0xfd93ab, 0xb42a75, 0xc23981, 0x8f0158]),
    ("purple", [0xc878e0, 0x6f0196, 0x7b1aa3, 0x4a0066]),
    ("slate", [0x97abb9, 0x465c71, 0x51677d, 0x2c4154]),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FolderIcons {
    /// Filespace's folder in the accent color.
    #[default]
    Accent,
    Blue,
    Teal,
    Green,
    Yellow,
    Orange,
    Red,
    Pink,
    Purple,
    Slate,
    /// The folder of the desktop's icon theme.
    Desktop,
}

impl FolderIcons {
    /// In the order of [`Self::LABELS`].
    pub const ALL: [Self; 11] = [
        Self::Accent,
        Self::Blue,
        Self::Teal,
        Self::Green,
        Self::Yellow,
        Self::Orange,
        Self::Red,
        Self::Pink,
        Self::Purple,
        Self::Slate,
        Self::Desktop,
    ];
    pub const LABELS: &[&str] = &[
        "Accent color",
        "Blue",
        "Teal",
        "Green",
        "Yellow",
        "Orange",
        "Red",
        "Pink",
        "Purple",
        "Slate",
        "Desktop icon theme",
    ];

    /// The gradient to draw with. `None` asks for the desktop's icon.
    pub fn colors(self, accent: Color32) -> Option<Colors> {
        let fixed = match self {
            Self::Desktop => return None,
            Self::Accent => ACCENTS.iter().find(|(name, ..)| {
                crate::desktop::gnome_accent(name)
                    .is_some_and(|[r, g, b]| Color32::from_rgb(r, g, b) == accent)
            }),
            _ => ACCENTS.get(self as usize - 1),
        };
        Some(match fixed {
            Some((_, colors)) => colors.map(|c| {
                let [_, r, g, b] = c.to_be_bytes();
                Color32::from_rgb(r, g, b)
            }),
            // Any other accent: about the same steps to lighter and darker around it.
            None => [
                accent.lerp_to_gamma(Color32::WHITE, 0.3),
                accent.lerp_to_gamma(Color32::BLACK, 0.28),
                accent.lerp_to_gamma(Color32::BLACK, 0.2),
                accent.lerp_to_gamma(Color32::BLACK, 0.5),
            ],
        })
    }
}

pub fn svg(colors: Colors) -> String {
    let mut svg = SVG.to_owned();
    for (drawn, c) in DRAWN.iter().zip(colors) {
        svg = svg.replace(drawn, &format!("#{:02x}{:02x}{:02x}", c.r(), c.g(), c.b()));
    }
    svg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_accent_has_its_own_folder_and_matches_the_exported_file() {
        assert_eq!(FolderIcons::ALL.len(), FolderIcons::LABELS.len());
        let grey = Color32::from_rgb(1, 2, 3);
        for (i, (name, ..)) in ACCENTS.iter().enumerate() {
            let choice = FolderIcons::ALL[i + 1];
            assert_eq!(FolderIcons::LABELS[i + 1].to_lowercase(), *name);
            let colors = choice.colors(grey).unwrap();
            let [r, g, b] = crate::desktop::gnome_accent(name).unwrap();
            let accent = Color32::from_rgb(r, g, b);
            assert_eq!(FolderIcons::Accent.colors(accent), Some(colors), "{name}");
            let file = format!(
                "{}/assets/folders/folder-{name}.svg",
                env!("CARGO_MANIFEST_DIR")
            );
            // Out of date? Run scripts/accent-icons.py.
            assert_eq!(std::fs::read_to_string(file).unwrap(), svg(colors));
        }
        assert_eq!(FolderIcons::Desktop.colors(grey), None);
        let [light, deep, ..] = FolderIcons::Accent.colors(grey).unwrap();
        assert_ne!(light, deep, "another accent still gets a gradient");
    }
}
