//! Cockpit's own folder icon in the accent color, or in a fixed one of the nine desktop
//! accents. The desktop icon theme's folder stays available as an option.
use egui::Color32;

/// The drawing. Only its two gradient colors change; `scripts/accent-icons.py` writes the
/// same variants to `assets/folders/`.
const SVG: &str = include_str!("../../assets/folder.svg");
const LIGHT: &str = "#ff8055";
const DEEP: &str = "#d21c01";

/// Accent name, and the gradient from lighter top left to a darker shade of the
/// same color bottom right.
const ACCENTS: [(&str, u32, u32); 9] = [
    ("blue", 0x48b7f6, 0x005db9),
    ("teal", 0x54c2c8, 0x026979),
    ("green", 0x86c06a, 0x006e25),
    ("yellow", 0xf7c948, 0xb26c02),
    ("orange", 0xff9e52, 0xc44002),
    ("red", 0xfe7886, 0xaf0025),
    ("pink", 0xfd93ab, 0xb42a75),
    ("purple", 0xc878e0, 0x6f0196),
    ("slate", 0x97abb9, 0x465c71),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FolderIcons {
    /// Cockpit's folder in the accent color.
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
    pub fn colors(self, accent: Color32) -> Option<[Color32; 2]> {
        let fixed = match self {
            Self::Desktop => return None,
            Self::Accent => ACCENTS.iter().find(|(name, ..)| {
                crate::desktop::gnome_accent(name)
                    .is_some_and(|[r, g, b]| Color32::from_rgb(r, g, b) == accent)
            }),
            _ => ACCENTS.get(self as usize - 1),
        };
        Some(match fixed {
            Some(&(_, light, deep)) => [light, deep].map(|c| {
                let [_, r, g, b] = c.to_be_bytes();
                Color32::from_rgb(r, g, b)
            }),
            // Any other accent: about the same step to lighter and darker around it.
            None => [
                accent.lerp_to_gamma(Color32::WHITE, 0.3),
                accent.lerp_to_gamma(Color32::BLACK, 0.28),
            ],
        })
    }
}

pub fn svg([light, deep]: [Color32; 2]) -> String {
    let hex = |c: Color32| format!("#{:02x}{:02x}{:02x}", c.r(), c.g(), c.b());
    SVG.replace(LIGHT, &hex(light)).replace(DEEP, &hex(deep))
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
        let [light, deep] = FolderIcons::Accent.colors(grey).unwrap();
        assert_ne!(light, deep, "another accent still gets a gradient");
    }
}
