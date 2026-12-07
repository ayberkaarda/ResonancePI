//! Additional overlay palettes and accent choices.

use egui::Color32;

use crate::theme::{Palette, ThemeTables};

const fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied_const(r, g, b, a)
}

pub(crate) static MIDNIGHT: ThemeTables = ThemeTables {
    light: Palette {
        surface: rgb(0xEFF6FA),
        surface_raised: rgb(0xF8FCFF),
        // black 5%
        fill_hover: rgba(0, 0, 0, 13),
        // black 8%
        fill_pressed: rgba(0, 0, 0, 20),
        track: rgb(0xD2E0EA),
        // black 8%
        hairline: rgba(0, 0, 0, 20),
        ink_primary: rgb(0x132235),
        ink_secondary: rgb(0x496176),
        ink_disabled: rgb(0x8296A7),
        accent: rgb(0x00677A),
        // accent 12%
        accent_tint: rgba(0x00, 0x67, 0x7A, 31),
        on_accent: rgb(0xF5FCFF),
        danger: rgb(0xB53B54),
    },
    dark: Palette {
        surface: rgb(0x111D2D),
        surface_raised: rgb(0x192839),
        // white 7%
        fill_hover: rgba(255, 255, 255, 18),
        // white 11%
        fill_pressed: rgba(255, 255, 255, 28),
        track: rgb(0x304458),
        // white 9%
        hairline: rgba(255, 255, 255, 23),
        ink_primary: rgb(0xEDF6FF),
        ink_secondary: rgb(0xA0B7CC),
        ink_disabled: rgb(0x617A91),
        accent: rgb(0x3FD0E8),
        // accent 18%
        accent_tint: rgba(0x3F, 0xD0, 0xE8, 46),
        on_accent: rgb(0x0A202A),
        danger: rgb(0xFF8099),
    },
};

pub(crate) static GRAPHITE: ThemeTables = ThemeTables {
    light: Palette {
        surface: rgb(0xF5F5F5),
        surface_raised: rgb(0xFFFFFF),
        // black 5%
        fill_hover: rgba(0, 0, 0, 13),
        // black 8%
        fill_pressed: rgba(0, 0, 0, 20),
        track: rgb(0xDCDCDC),
        // black 8%
        hairline: rgba(0, 0, 0, 20),
        ink_primary: rgb(0x171717),
        ink_secondary: rgb(0x595959),
        ink_disabled: rgb(0x949494),
        accent: rgb(0x242424),
        // accent 12%
        accent_tint: rgba(0x24, 0x24, 0x24, 31),
        on_accent: rgb(0xFFFFFF),
        danger: rgb(0xBB3449),
    },
    dark: Palette {
        surface: rgb(0x1D1D1D),
        surface_raised: rgb(0x282828),
        // white 7%
        fill_hover: rgba(255, 255, 255, 18),
        // white 11%
        fill_pressed: rgba(255, 255, 255, 28),
        track: rgb(0x3E3E3E),
        // white 9%
        hairline: rgba(255, 255, 255, 23),
        ink_primary: rgb(0xF5F5F5),
        ink_secondary: rgb(0xA9A9A9),
        ink_disabled: rgb(0x737373),
        accent: rgb(0xE8E8E8),
        // accent 18%
        accent_tint: rgba(0xE8, 0xE8, 0xE8, 46),
        on_accent: rgb(0x1A1A1A),
        danger: rgb(0xFF7F90),
    },
};

pub(crate) static SAKURA: ThemeTables = ThemeTables {
    light: Palette {
        surface: rgb(0xFFF5F8),
        surface_raised: rgb(0xFFFAFC),
        // black 5%
        fill_hover: rgba(0, 0, 0, 13),
        // black 8%
        fill_pressed: rgba(0, 0, 0, 20),
        track: rgb(0xEED6E0),
        // black 8%
        hairline: rgba(0, 0, 0, 20),
        ink_primary: rgb(0x321B28),
        ink_secondary: rgb(0x744C60),
        ink_disabled: rgb(0xA98395),
        accent: rgb(0xC93A6E),
        // accent 12%
        accent_tint: rgba(0xC9, 0x3A, 0x6E, 31),
        on_accent: rgb(0xFFFFFF),
        danger: rgb(0xAC302B),
    },
    dark: Palette {
        surface: rgb(0x2A1923),
        surface_raised: rgb(0x36222E),
        // white 7%
        fill_hover: rgba(255, 255, 255, 18),
        // white 11%
        fill_pressed: rgba(255, 255, 255, 28),
        track: rgb(0x523746),
        // white 9%
        hairline: rgba(255, 255, 255, 23),
        ink_primary: rgb(0xFFF0F7),
        ink_secondary: rgb(0xCCABBE),
        ink_disabled: rgb(0x8A6579),
        accent: rgb(0xF58BB4),
        // accent 18%
        accent_tint: rgba(0xF5, 0x8B, 0xB4, 46),
        on_accent: rgb(0x321625),
        danger: rgb(0xFF887F),
    },
};

pub(crate) static EMBER: ThemeTables = ThemeTables {
    light: Palette {
        surface: rgb(0xF5F2EF),
        surface_raised: rgb(0xFFF9F5),
        // black 5%
        fill_hover: rgba(0, 0, 0, 13),
        // black 8%
        fill_pressed: rgba(0, 0, 0, 20),
        track: rgb(0xE2D8D1),
        // black 8%
        hairline: rgba(0, 0, 0, 20),
        ink_primary: rgb(0x29211E),
        ink_secondary: rgb(0x67544C),
        ink_disabled: rgb(0xA39288),
        accent: rgb(0xA3430C),
        // accent 12%
        accent_tint: rgba(0xA3, 0x43, 0x0C, 31),
        on_accent: rgb(0xFFF9F5),
        danger: rgb(0xB32D62),
    },
    dark: Palette {
        surface: rgb(0x211F1F),
        surface_raised: rgb(0x2E2927),
        // white 7%
        fill_hover: rgba(255, 255, 255, 18),
        // white 11%
        fill_pressed: rgba(255, 255, 255, 28),
        track: rgb(0x483D38),
        // white 9%
        hairline: rgba(255, 255, 255, 23),
        ink_primary: rgb(0xFAEFE9),
        ink_secondary: rgb(0xC0ACA2),
        ink_disabled: rgb(0x806E65),
        accent: rgb(0xFF8A3D),
        // accent 18%
        accent_tint: rgba(0xFF, 0x8A, 0x3D, 46),
        on_accent: rgb(0x301A0E),
        danger: rgb(0xFF6B8B),
    },
};

pub(crate) static FOREST: ThemeTables = ThemeTables {
    light: Palette {
        surface: rgb(0xEFF7F1),
        surface_raised: rgb(0xF8FDF9),
        // black 5%
        fill_hover: rgba(0, 0, 0, 13),
        // black 8%
        fill_pressed: rgba(0, 0, 0, 20),
        track: rgb(0xD2E3D8),
        // black 8%
        hairline: rgba(0, 0, 0, 20),
        ink_primary: rgb(0x182C22),
        ink_secondary: rgb(0x476254),
        ink_disabled: rgb(0x81998A),
        accent: rgb(0x176E51),
        // accent 12%
        accent_tint: rgba(0x17, 0x6E, 0x51, 31),
        on_accent: rgb(0xF5FFF9),
        danger: rgb(0xB43852),
    },
    dark: Palette {
        surface: rgb(0x13251D),
        surface_raised: rgb(0x1B3227),
        // white 7%
        fill_hover: rgba(255, 255, 255, 18),
        // white 11%
        fill_pressed: rgba(255, 255, 255, 28),
        track: rgb(0x30483A),
        // white 9%
        hairline: rgba(255, 255, 255, 23),
        ink_primary: rgb(0xEDF8F1),
        ink_secondary: rgb(0xA5C2B0),
        ink_disabled: rgb(0x637F6F),
        accent: rgb(0x6FE3B0),
        // accent 18%
        accent_tint: rgba(0x6F, 0xE3, 0xB0, 46),
        on_accent: rgb(0x102A21),
        danger: rgb(0xFF8296),
    },
};

pub(crate) struct AccentChoice {
    pub(crate) name: &'static str,
    pub(crate) light: Color32,
    pub(crate) dark: Color32,
}

pub(crate) static ACCENTS: [AccentChoice; 7] = [
    AccentChoice {
        name: "Violet",
        light: rgb(0x6B5BFF),
        dark: rgb(0x9A8CFF),
    },
    AccentChoice {
        name: "Cyan",
        light: rgb(0x00677A),
        dark: rgb(0x3FD0E8),
    },
    AccentChoice {
        name: "Mint",
        light: rgb(0x176E51),
        dark: rgb(0x6FE3B0),
    },
    AccentChoice {
        name: "Orange",
        light: rgb(0xA3430C),
        dark: rgb(0xFF8A3D),
    },
    AccentChoice {
        name: "Rose",
        light: rgb(0xC93A6E),
        dark: rgb(0xF58BB4),
    },
    AccentChoice {
        name: "Gold",
        light: rgb(0x886100),
        dark: rgb(0xF1C76D),
    },
    AccentChoice {
        name: "Sky",
        light: rgb(0x2168A0),
        dark: rgb(0x83C6FF),
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG relative luminance of an opaque sRGB colour.
    fn luminance(colour: Color32) -> f64 {
        let linear = |channel: u8| {
            let srgb = f64::from(channel) / 255.0;
            if srgb <= 0.040_45 {
                srgb / 12.92
            } else {
                ((srgb + 0.055) / 1.055).powf(2.4)
            }
        };
        let [r, g, b, _] = colour.to_srgba_unmultiplied();
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    }

    fn contrast(foreground: Color32, background: Color32) -> f64 {
        let foreground = luminance(foreground);
        let background = luminance(background);
        (foreground.max(background) + 0.05) / (foreground.min(background) + 0.05)
    }

    #[test]
    fn palette_tokens_meet_contrast_requirements() {
        for (theme, tables) in [
            ("Midnight", &MIDNIGHT),
            ("Graphite", &GRAPHITE),
            ("Sakura", &SAKURA),
            ("Ember", &EMBER),
            ("Forest", &FOREST),
        ] {
            for (variant, p) in [("light", &tables.light), ("dark", &tables.dark)] {
                for (token, foreground, background, minimum) in [
                    ("ink_primary", p.ink_primary, p.surface, 7.0),
                    ("ink_secondary", p.ink_secondary, p.surface, 4.5),
                    ("accent", p.accent, p.surface, 3.0),
                    ("danger", p.danger, p.surface, 3.0),
                    ("on_accent", p.on_accent, p.accent, 4.5),
                ] {
                    let ratio = contrast(foreground, background);
                    assert!(
                        ratio >= minimum,
                        "{theme} {variant} {token} contrast is {ratio:.3}, expected at least {minimum}"
                    );
                }
            }
        }
    }

    #[test]
    fn accent_choices_meet_contrast_on_reference_surfaces() {
        for accent in &ACCENTS {
            for (variant, colour, surface) in [
                ("light", accent.light, rgb(0xF7F7F9)),
                ("dark", accent.dark, rgb(0x1C1C20)),
            ] {
                let ratio = contrast(colour, surface);
                assert!(
                    ratio >= 3.0,
                    "{} {variant} accent contrast is {ratio:.3}, expected at least 3",
                    accent.name
                );
            }
        }
    }
}
