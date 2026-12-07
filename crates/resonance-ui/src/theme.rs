//! The interface's visual language: colour tokens and shared metrics.
//!
//! Both renderers read from here — the `egui` overlay panel and the GDI corner
//! widget — so the two surfaces always agree on what a colour or a size means.
//!
//! # Tokens
//!
//! A theme is a [`ThemeTables`]: one [`Palette`] of thirteen named colour
//! tokens for the light variant and one for the dark variant. Drawing code
//! never names a raw colour; it asks the active palette for a token. Layout,
//! sizes and type never change with the theme, which is why [`metrics`] lives
//! outside the palette.
//!
//! Only the default Violet theme exists today. Further presets are additional
//! static tables reached through [`ThemeId`], so adding one does not touch any
//! drawing code.
//!
//! # Light or dark
//!
//! [`ThemeMode`] is the user's preference; [`resolve_variant`] turns it into
//! the [`Variant`] actually drawn, consulting Windows' own app-mode setting
//! when the preference is to follow the system. [`Appearance`] holds both,
//! shared between the overlay and the widget so they switch together.

use std::sync::atomic::{AtomicU8, Ordering};

use egui::style::{HandleShape, Selection, WidgetVisuals, Widgets};
use egui::{Color32, CornerRadius, FontFamily, FontId, Shadow, Stroke, TextStyle, Visuals};
use resonance_core::messages::ThemeMode;

// ----------------------------------------------------------------- tokens

/// The thirteen colour tokens every theme fills in.
///
/// The accent marks state only — the default device, a saved level, the
/// filled part of a slider — and never fills a large area. `danger` means
/// muted and nothing else; there are no warning colours for normal
/// conditions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Palette {
    /// The panel ground (painted at the opacity setting) and the widget's
    /// solid ground.
    pub(crate) surface: Color32,
    /// A selected tab, a settings card, a resting tile.
    pub(crate) surface_raised: Color32,
    /// Face of something under the pointer.
    pub(crate) fill_hover: Color32,
    /// Face of something being pressed.
    pub(crate) fill_pressed: Color32,
    /// Unfilled part of a slider and the off state of a switch.
    pub(crate) track: Color32,
    /// Every edge and rule.
    pub(crate) hairline: Color32,
    pub(crate) ink_primary: Color32,
    pub(crate) ink_secondary: Color32,
    pub(crate) ink_disabled: Color32,
    pub(crate) accent: Color32,
    /// The accent behind something selected or actionable.
    pub(crate) accent_tint: Color32,
    /// Ink drawn on top of a solid accent fill (a switch's knob when on).
    pub(crate) on_accent: Color32,
    pub(crate) danger: Color32,
}

impl Palette {
    /// [`Palette::danger`] as a faint wash behind a muted control, at about
    /// the weight [`Palette::accent_tint`] gives the accent.
    pub(crate) fn danger_tint(&self) -> Color32 {
        with_alpha(self.danger, 0.14)
    }

    /// The panel ground at a given opacity.
    pub(crate) fn surface_at(&self, alpha: u8) -> Color32 {
        let [r, g, b, _] = self.surface.to_srgba_unmultiplied();
        Color32::from_rgba_unmultiplied(r, g, b, alpha)
    }
}

/// `colour` with its alpha replaced by `alpha` (0.0..=1.0).
pub(crate) fn with_alpha(colour: Color32, alpha: f32) -> Color32 {
    let [r, g, b, _] = colour.to_srgba_unmultiplied();
    Color32::from_rgba_unmultiplied(r, g, b, (alpha.clamp(0.0, 1.0) * 255.0).round() as u8)
}

/// The face of a slider knob, which stays white on both variants so it reads
/// as a physical handle sitting on the rail rather than as part of it.
pub(crate) const KNOB: Color32 = Color32::WHITE;

/// Which of a theme's two tables is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Variant {
    Light,
    Dark,
}

/// A theme's light and dark tables.
pub(crate) struct ThemeTables {
    pub(crate) light: Palette,
    pub(crate) dark: Palette,
}

impl ThemeTables {
    pub(crate) fn variant(&self, variant: Variant) -> &Palette {
        match variant {
            Variant::Light => &self.light,
            Variant::Dark => &self.dark,
        }
    }
}

/// The themes that exist. Each one is a pair of static tables; see
/// [`ThemeId::tables`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ThemeId {
    #[default]
    Violet,
}

impl ThemeId {
    pub(crate) fn tables(self) -> &'static ThemeTables {
        match self {
            ThemeId::Violet => &VIOLET,
        }
    }

    pub(crate) fn palette(self, variant: Variant) -> &'static Palette {
        self.tables().variant(variant)
    }
}

const fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied_const(r, g, b, a)
}

/// The default theme: neutral greys with a violet accent.
static VIOLET: ThemeTables = ThemeTables {
    light: Palette {
        surface: rgb(0xF7F7F9),
        surface_raised: rgb(0xFFFFFF),
        // black 5%
        fill_hover: rgba(0, 0, 0, 13),
        // black 8%
        fill_pressed: rgba(0, 0, 0, 20),
        track: rgb(0xDADAE0),
        // black 8%
        hairline: rgba(0, 0, 0, 20),
        ink_primary: rgb(0x16161A),
        ink_secondary: rgb(0x5B5B66),
        ink_disabled: rgb(0x9A9AA4),
        accent: rgb(0x6B5BFF),
        // accent 12%
        accent_tint: rgba(0x6B, 0x5B, 0xFF, 31),
        on_accent: rgb(0xFFFFFF),
        danger: rgb(0xD93A40),
    },
    dark: Palette {
        surface: rgb(0x1C1C20),
        surface_raised: rgb(0x26262B),
        // white 7%
        fill_hover: rgba(255, 255, 255, 18),
        // white 11%
        fill_pressed: rgba(255, 255, 255, 28),
        track: rgb(0x3A3A42),
        // white 9%
        hairline: rgba(255, 255, 255, 23),
        ink_primary: rgb(0xF4F4F6),
        ink_secondary: rgb(0xA4A4B0),
        ink_disabled: rgb(0x6A6A74),
        accent: rgb(0x9A8CFF),
        // accent 18%
        accent_tint: rgba(0x9A, 0x8C, 0xFF, 46),
        on_accent: rgb(0x14121F),
        danger: rgb(0xFF7A7A),
    },
};

// ------------------------------------------------------------- resolution

/// Turns the user's preference into the variant to draw.
///
/// `system_prefers_light` is Windows' app-mode setting, or `None` when it
/// could not be read. Windows itself treats a missing value as light mode
/// (the out-of-box default), so that is what `None` resolves to as well.
pub(crate) fn resolve_variant(mode: ThemeMode, system_prefers_light: Option<bool>) -> Variant {
    match mode {
        ThemeMode::Light => Variant::Light,
        ThemeMode::Dark => Variant::Dark,
        ThemeMode::System => {
            if system_prefers_light.unwrap_or(true) {
                Variant::Light
            } else {
                Variant::Dark
            }
        }
    }
}

/// Reads Windows' app-mode setting: `Some(true)` for light, `Some(false)` for
/// dark, `None` if the value is missing or unreadable.
#[cfg(windows)]
pub(crate) fn system_prefers_light() -> Option<bool> {
    use windows::core::w;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};

    let mut value: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;

    // SAFETY: Both strings are static literals. `value` and `size` are live
    // locals for the whole call, `size` holds the byte length of `value`, and
    // RRF_RT_REG_DWORD restricts the read to a four-byte value, so the call
    // cannot write past `value`.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(std::ptr::from_mut(&mut value).cast()),
            Some(&mut size),
        )
    };

    status.is_ok().then_some(value != 0)
}

#[cfg(not(windows))]
pub(crate) fn system_prefers_light() -> Option<bool> {
    None
}

/// The current theme preference and the system's own light/dark setting,
/// shared between the overlay panel and the corner widget.
///
/// Both are plain atomics: the widget thread and the overlay thread each read
/// them when they draw, and either may update them (the overlay when the user
/// picks a mode, the widget when Windows broadcasts a settings change).
pub(crate) struct Appearance {
    mode: AtomicU8,
    /// 0 unknown, 1 light, 2 dark.
    system: AtomicU8,
}

impl Appearance {
    pub(crate) fn new(mode: ThemeMode) -> Self {
        let appearance = Self {
            mode: AtomicU8::new(encode_mode(mode)),
            system: AtomicU8::new(0),
        };
        appearance.refresh_system();
        appearance
    }

    pub(crate) fn mode(&self) -> ThemeMode {
        decode_mode(self.mode.load(Ordering::Relaxed))
    }

    pub(crate) fn set_mode(&self, mode: ThemeMode) {
        self.mode.store(encode_mode(mode), Ordering::Relaxed);
    }

    /// Re-reads the system setting. Returns whether it changed.
    pub(crate) fn refresh_system(&self) -> bool {
        let encoded = match system_prefers_light() {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        };
        self.system.swap(encoded, Ordering::Relaxed) != encoded
    }

    fn system(&self) -> Option<bool> {
        match self.system.load(Ordering::Relaxed) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        }
    }

    pub(crate) fn variant(&self) -> Variant {
        resolve_variant(self.mode(), self.system())
    }

    pub(crate) fn palette(&self) -> &'static Palette {
        ThemeId::default().palette(self.variant())
    }
}

fn encode_mode(mode: ThemeMode) -> u8 {
    match mode {
        ThemeMode::System => 0,
        ThemeMode::Light => 1,
        ThemeMode::Dark => 2,
    }
}

fn decode_mode(value: u8) -> ThemeMode {
    match value {
        1 => ThemeMode::Light,
        2 => ThemeMode::Dark,
        _ => ThemeMode::System,
    }
}

// ---------------------------------------------------------------- metrics

/// Sizes shared by every theme and by both renderers, in logical pixels.
pub(crate) mod metrics {
    // Radii.
    pub(crate) const RADIUS_PANEL: u8 = 12;
    pub(crate) const RADIUS_CARD: u8 = 8;
    pub(crate) const RADIUS_CONTROL: u8 = 6;
    /// An application's icon tile.
    pub(crate) const RADIUS_TILE: u8 = 5;

    // Spacing.
    pub(crate) const SPACE_ICON_GAP: f32 = 4.0;
    pub(crate) const SPACE_ROW_GAP: f32 = 8.0;
    pub(crate) const SPACE_CARD_PAD: f32 = 12.0;
    pub(crate) const SPACE_PANEL_PAD: f32 = 16.0;
    pub(crate) const SPACE_SECTION: f32 = 20.0;

    // Type scale. One font cut, so hierarchy comes from size and colour.
    pub(crate) const TYPE_DISPLAY: f32 = 20.0;
    pub(crate) const TYPE_TITLE: f32 = 15.0;
    pub(crate) const TYPE_BODY: f32 = 13.0;
    pub(crate) const TYPE_LABEL: f32 = 12.0;
    pub(crate) const TYPE_CAPTION: f32 = 11.0;

    // Overlay panel.
    pub(crate) const PANEL_WIDTH: f32 = 340.0;
    pub(crate) const PANEL_HEIGHT: f32 = 420.0;
    pub(crate) const TITLE_BAR: f32 = 40.0;
    pub(crate) const DEVICE_TAB: f32 = 28.0;
    pub(crate) const DEVICE_LINE: f32 = 32.0;
    pub(crate) const APP_ROW: f32 = 58.0;
    pub(crate) const APP_ICON: f32 = 20.0;
    pub(crate) const ICON_BUTTON: f32 = 28.0;
    /// The small square buttons inside an application row.
    pub(crate) const ROW_BUTTON: f32 = 24.0;
    pub(crate) const SWITCH_WIDTH: f32 = 32.0;
    pub(crate) const SWITCH_HEIGHT: f32 = 18.0;
    pub(crate) const FOOTER: f32 = 30.0;
    pub(crate) const SLIDER_TRACK: f32 = 4.0;
    pub(crate) const SLIDER_KNOB: f32 = 14.0;

    // Corner widget.
    pub(crate) const WIDGET_REST: i32 = 48;
    pub(crate) const WIDGET_WIDTH: i32 = 260;
    pub(crate) const WIDGET_ROW: i32 = 32;
    pub(crate) const WIDGET_HEADER: i32 = 26;
    pub(crate) const WIDGET_FOOTER: i32 = 30;

    // Motion.
    pub(crate) const WIDGET_GROW_STEPS: i32 = 5;
    pub(crate) const WIDGET_GROW_TICK_MS: u32 = 25;
}

// ------------------------------------------------------------ egui style

/// Builds the widget visuals for one interaction state.
fn widget(
    bg_fill: Color32,
    weak_bg_fill: Color32,
    bg_stroke: Color32,
    fg: Color32,
) -> WidgetVisuals {
    WidgetVisuals {
        bg_fill,
        weak_bg_fill,
        bg_stroke: Stroke::new(1.0, bg_stroke),
        corner_radius: CornerRadius::same(metrics::RADIUS_CONTROL),
        fg_stroke: Stroke::new(1.4, fg),
        // Widgets keep their size when hovered, so rows never shift.
        expansion: 0.0,
    }
}

fn text_styles() -> std::collections::BTreeMap<TextStyle, FontId> {
    use FontFamily::{Monospace, Proportional};

    [
        (
            TextStyle::Small,
            FontId::new(metrics::TYPE_CAPTION, Proportional),
        ),
        (
            TextStyle::Body,
            FontId::new(metrics::TYPE_BODY, Proportional),
        ),
        (
            TextStyle::Button,
            FontId::new(metrics::TYPE_LABEL, Proportional),
        ),
        (
            TextStyle::Heading,
            FontId::new(metrics::TYPE_TITLE, Proportional),
        ),
        (
            TextStyle::Monospace,
            FontId::new(metrics::TYPE_BODY, Monospace),
        ),
    ]
    .into()
}

/// Installs `palette` as the `egui` style, for the few stock pieces the
/// overlay still uses (tooltips, popups, scroll bars).
///
/// Called when the overlay window is created and again whenever the resolved
/// variant changes; the drawing code reads the same palette directly for
/// everything it paints itself, so the two always agree.
pub(crate) fn apply_style(ctx: &egui::Context, palette: &Palette, variant: Variant) {
    let mut visuals = match variant {
        Variant::Light => Visuals::light(),
        Variant::Dark => Visuals::dark(),
    };

    let p = palette;
    visuals.widgets = Widgets {
        noninteractive: widget(
            p.surface_raised,
            Color32::TRANSPARENT,
            p.hairline,
            p.ink_primary,
        ),
        inactive: widget(p.track, p.fill_hover, p.hairline, p.ink_primary),
        hovered: widget(p.ink_primary, p.fill_hover, p.hairline, p.ink_primary),
        active: widget(p.ink_primary, p.fill_pressed, p.hairline, p.ink_primary),
        open: widget(p.ink_primary, p.fill_hover, p.hairline, p.ink_primary),
    };
    visuals.selection = Selection {
        bg_fill: p.accent_tint,
        stroke: Stroke::new(1.0, p.ink_primary),
    };

    visuals.panel_fill = p.surface;
    visuals.window_fill = p.surface_raised;
    visuals.window_stroke = Stroke::new(1.0, p.hairline);
    visuals.window_corner_radius = CornerRadius::same(metrics::RADIUS_CARD);
    visuals.menu_corner_radius = CornerRadius::same(metrics::RADIUS_CARD);
    let popup_shadow = Shadow {
        offset: [0, 2],
        blur: 10,
        spread: 0,
        color: Color32::from_black_alpha(match variant {
            Variant::Light => 30,
            Variant::Dark => 70,
        }),
    };
    visuals.window_shadow = popup_shadow;
    visuals.popup_shadow = popup_shadow;
    visuals.faint_bg_color = p.fill_hover;
    visuals.extreme_bg_color = p.track;
    visuals.code_bg_color = p.fill_hover;
    visuals.hyperlink_color = p.accent;
    visuals.error_fg_color = p.danger;
    visuals.warn_fg_color = p.danger;
    visuals.weak_text_color = Some(p.ink_secondary);
    visuals.override_text_color = Some(p.ink_primary);
    visuals.handle_shape = HandleShape::Circle;
    visuals.striped = false;

    let mut style = egui::Style {
        visuals,
        text_styles: text_styles(),
        ..Default::default()
    };
    let spacing = &mut style.spacing;
    spacing.item_spacing = egui::vec2(metrics::SPACE_ROW_GAP, metrics::SPACE_ROW_GAP);
    spacing.button_padding = egui::vec2(8.0, 4.0);
    spacing.window_margin = egui::Margin::same(6);
    spacing.menu_margin = egui::Margin::same(4);
    spacing.interact_size = egui::vec2(24.0, 24.0);
    spacing.tooltip_width = 220.0;

    // Both of egui's slots get the same style and the preference is pinned:
    // the variant is decided here from the user's setting, not by egui
    // following the window system on its own.
    let style = std::sync::Arc::new(style);
    ctx.set_style_of(egui::Theme::Dark, style.clone());
    ctx.set_style_of(egui::Theme::Light, style);
    ctx.set_theme(match variant {
        Variant::Light => egui::ThemePreference::Light,
        Variant::Dark => egui::ThemePreference::Dark,
    });
}

// ------------------------------------------------------- legacy constants

/// The single dark palette the interface used before the token tables
/// above. Kept only while the overlay and the widget move onto
/// [`Palette`]; removed once nothing reads it.
#[allow(dead_code)]
pub(crate) mod legacy {
    use egui::style::{HandleShape, Selection, WidgetVisuals, Widgets};
    use egui::{Color32, CornerRadius, FontFamily, FontId, Shadow, Stroke, TextStyle, Visuals};

    // ---------------------------------------------------------------- palette

    /// The panel ground. Only its alpha changes with the opacity setting, so this
    /// is also what the surface is cleared to when the window is opaque.
    ///
    /// Near-black but not black: a true black panel reads as a hole punched in the
    /// desktop rather than as a pane laid over it.
    pub(crate) const SURFACE: Color32 = Color32::from_rgb(29, 29, 31);

    /// Primary text. Warm off-white rather than pure white, which glares against
    /// a dark translucent ground.
    pub(crate) const TEXT_PRIMARY: Color32 = Color32::from_rgb(245, 245, 243);

    /// Supporting text: section headings, readouts, hints.
    pub(crate) const TEXT_SECONDARY: Color32 = Color32::from_rgb(168, 168, 166);

    /// Text belonging to something that cannot be used right now.
    pub(crate) const TEXT_DISABLED: Color32 = Color32::from_rgb(110, 110, 108);

    /// The one accent. Reserved for state — the selected device, the filled part
    /// of a slider — and never used to fill a large area.
    pub(crate) const ACCENT: Color32 = Color32::from_rgb(94, 158, 255);

    /// The accent behind a selected row: enough to read as "this one", far too
    /// little to read as a coloured surface.
    pub(crate) const ACCENT_TINT: Color32 = Color32::from_rgba_unmultiplied_const(94, 158, 255, 40);

    /// The accent as a hairline around a selected row.
    pub(crate) const ACCENT_EDGE: Color32 =
        Color32::from_rgba_unmultiplied_const(94, 158, 255, 110);

    /// Desaturated red, used only to mark a muted session and to tint the hover
    /// state of the control that drops a saved entry.
    pub(crate) const DANGER: Color32 = Color32::from_rgb(255, 107, 107);

    /// [`DANGER`] behind a control that is being hovered, at the same weight as
    /// the neutral hover fill.
    pub(crate) const DANGER_TINT: Color32 =
        Color32::from_rgba_unmultiplied_const(255, 107, 107, 38);

    /// Edge of the panel and of the cards inside it. A single translucent
    /// hairline is what separates one surface from the next; there are no heavier
    /// borders anywhere.
    pub(crate) const HAIRLINE: Color32 = Color32::from_rgba_unmultiplied_const(255, 255, 255, 26);

    /// [`HAIRLINE`] for an edge that is being hovered.
    pub(crate) const HAIRLINE_STRONG: Color32 =
        Color32::from_rgba_unmultiplied_const(255, 255, 255, 40);

    /// Face of a card or a resting button: a barely-there lift off the ground.
    pub(crate) const FILL_RAISED: Color32 =
        Color32::from_rgba_unmultiplied_const(255, 255, 255, 13);

    /// Face of something under the pointer.
    pub(crate) const FILL_HOVER: Color32 = Color32::from_rgba_unmultiplied_const(255, 255, 255, 24);

    /// Face of something being pressed.
    pub(crate) const FILL_PRESSED: Color32 =
        Color32::from_rgba_unmultiplied_const(255, 255, 255, 38);

    /// Unfilled part of a slider rail and the off state of a switch.
    pub(crate) const FILL_TRACK: Color32 = Color32::from_rgba_unmultiplied_const(255, 255, 255, 56);

    // ---------------------------------------------------------------- metrics

    /// Corner radius of the panel itself.
    pub(crate) const RADIUS_PANEL: u8 = 12;

    /// Corner radius of the card-like groupings inside it — a device row, a
    /// session card. Rounded, but never a pill: a pill at this size reads as a
    /// button rather than as a surface.
    pub(crate) const RADIUS_CARD: u8 = 9;

    /// Corner radius of the small controls. Larger than half the height of a
    /// slider rail or a switch, which the renderer clamps, so those come out as
    /// true pills while buttons keep a soft rectangle.
    pub(crate) const RADIUS_CONTROL: u8 = 7;

    /// Inset between the panel edge and its contents.
    pub(crate) const PANEL_PADDING: f32 = 14.0;

    /// Transparent border left around the panel for its shadow to fall into.
    ///
    /// It has to be at least as wide as the shadow reaches, because nothing can be
    /// drawn outside the window: [`PANEL_SHADOW`] is sized to fit within it.
    pub(crate) const PANEL_MARGIN: f32 = 8.0;

    /// Inset between a card's edge and its contents. Typed as the margin unit
    /// `egui` uses so it can be handed straight to a frame.
    pub(crate) const CARD_PADDING: i8 = 10;

    /// One line weight for every icon the overlay draws, so a close cross, a gear
    /// and a marker dot all carry the same visual weight.
    pub(crate) const ICON_STROKE_WIDTH: f32 = 1.25;

    /// Optical size every painted icon is drawn within, regardless of how large
    /// the control around it is.
    pub(crate) const GLYPH_SIZE: f32 = 11.0;

    /// A single soft shadow under the panel, wide and very faint — enough to
    /// separate the overlay from a busy desktop, not enough to read as a drop
    /// shadow. Sized so `blur / 2 + offset` stays within [`PANEL_MARGIN`].
    pub(crate) const PANEL_SHADOW: Shadow = Shadow {
        offset: [0, 2],
        blur: 12,
        spread: 0,
        color: Color32::from_black_alpha(48),
    };

    /// The shadow under a tooltip, which floats above the panel rather than above
    /// the desktop and so needs less separation.
    const POPUP_SHADOW: Shadow = Shadow {
        offset: [0, 2],
        blur: 10,
        spread: 0,
        color: Color32::from_black_alpha(60),
    };

    /// The hairline used for every edge in the overlay.
    pub(crate) fn hairline() -> Stroke {
        Stroke::new(1.0, HAIRLINE)
    }

    // ----------------------------------------------------------------- style

    /// Text sizes. There is one font cut available, so the hierarchy is carried by
    /// size and colour alone; keeping the set small also keeps the glyph atlas
    /// small, which is the reason the overlay embeds a single face to begin with.
    fn text_styles() -> std::collections::BTreeMap<TextStyle, FontId> {
        use FontFamily::{Monospace, Proportional};

        [
            (TextStyle::Small, FontId::new(11.0, Proportional)),
            (TextStyle::Body, FontId::new(13.0, Proportional)),
            (TextStyle::Button, FontId::new(13.0, Proportional)),
            (TextStyle::Heading, FontId::new(15.0, Proportional)),
            (TextStyle::Monospace, FontId::new(13.0, Monospace)),
        ]
        .into()
    }

    /// Builds the widget visuals for one interaction state.
    fn widget(
        bg_fill: Color32,
        weak_bg_fill: Color32,
        bg_stroke: Color32,
        fg: Color32,
    ) -> WidgetVisuals {
        WidgetVisuals {
            bg_fill,
            weak_bg_fill,
            bg_stroke: Stroke::new(1.0, bg_stroke),
            corner_radius: CornerRadius::same(RADIUS_CONTROL),
            // The width matters only where this stroke is drawn as a line rather
            // than used as a text colour: the ring around a slider handle, and a
            // checkmark.
            fg_stroke: Stroke::new(1.4, fg),
            // Widgets keep their size when hovered. Growing them would break the
            // alignment of every row they sit in, which is what a list of
            // identically shaped cards is for.
            expansion: 0.0,
        }
    }

    /// Installs the palette above as the `egui` style.
    ///
    /// Applied once when the overlay window is created; the drawing code then
    /// reads colours either from this style (for stock widgets) or from the
    /// constants above (for the shapes it paints itself), and the two agree
    /// because they are the same values.
    pub(crate) fn apply_legacy_style(ctx: &egui::Context) {
        let mut visuals = Visuals::dark();

        visuals.widgets = Widgets {
            // Plain text and separators.
            noninteractive: widget(FILL_RAISED, Color32::TRANSPARENT, HAIRLINE, TEXT_PRIMARY),
            // At rest. `bg_fill` is both the unfilled slider rail and the resting
            // slider handle, which the slider widget takes from the same field;
            // the handle is told apart by the bright ring its `fg_stroke` draws.
            inactive: widget(FILL_TRACK, FILL_RAISED, HAIRLINE, TEXT_PRIMARY),
            // Under the pointer: button faces lift, and a slider handle goes from
            // a ring to a solid disc.
            hovered: widget(TEXT_PRIMARY, FILL_HOVER, HAIRLINE_STRONG, TEXT_PRIMARY),
            active: widget(TEXT_PRIMARY, FILL_PRESSED, HAIRLINE_STRONG, TEXT_PRIMARY),
            open: widget(TEXT_PRIMARY, FILL_HOVER, HAIRLINE_STRONG, TEXT_PRIMARY),
        };

        visuals.selection = Selection {
            bg_fill: ACCENT_TINT,
            stroke: Stroke::new(1.0, TEXT_PRIMARY),
        };

        visuals.panel_fill = SURFACE;
        visuals.window_fill = SURFACE;
        visuals.window_stroke = hairline();
        visuals.window_corner_radius = CornerRadius::same(RADIUS_CARD);
        visuals.menu_corner_radius = CornerRadius::same(RADIUS_CARD);
        visuals.window_shadow = POPUP_SHADOW;
        visuals.popup_shadow = POPUP_SHADOW;

        visuals.faint_bg_color = FILL_RAISED;
        visuals.extreme_bg_color = FILL_TRACK;
        visuals.code_bg_color = FILL_RAISED;
        visuals.hyperlink_color = ACCENT;
        visuals.error_fg_color = DANGER;
        visuals.warn_fg_color = DANGER;

        visuals.weak_text_color = Some(TEXT_SECONDARY);

        // The filled part of a rail carries the accent; the handle is a round
        // knob, which is what every rail-and-knob control on this desktop looks
        // like.
        visuals.slider_trailing_fill = true;
        visuals.handle_shape = HandleShape::Circle;
        visuals.striped = false;

        let mut style = egui::Style {
            visuals,
            text_styles: text_styles(),
            ..Default::default()
        };

        let spacing = &mut style.spacing;
        spacing.item_spacing = egui::vec2(8.0, 8.0);
        spacing.button_padding = egui::vec2(9.0, 4.0);
        spacing.window_margin = egui::Margin::same(CARD_PADDING);
        spacing.menu_margin = egui::Margin::same(CARD_PADDING);
        // Every clickable thing is at least this tall, which is what gives the
        // rows their unhurried spacing without padding each one by hand.
        spacing.interact_size = egui::vec2(24.0, 24.0);
        spacing.slider_rail_height = 5.0;
        spacing.icon_width = 16.0;
        spacing.icon_width_inner = 9.0;
        spacing.icon_spacing = 6.0;
        spacing.tooltip_width = 220.0;

        // The overlay is a dark pane whatever the desktop is set to, so the same
        // style is installed for both themes and the preference is pinned; that
        // way a system theme change cannot swap a palette out from under a window
        // whose every colour was chosen against this one ground.
        let style = std::sync::Arc::new(style);
        ctx.set_style_of(egui::Theme::Dark, style.clone());
        ctx.set_style_of(egui::Theme::Light, style);
        ctx.set_theme(egui::ThemePreference::Dark);
    }
}

pub(crate) use legacy::*;

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG relative luminance of an opaque colour.
    fn luminance(colour: Color32) -> f32 {
        let channel = |c: u8| {
            let c = f32::from(c) / 255.0;
            if c <= 0.039_28 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        let [r, g, b, _] = colour.to_srgba_unmultiplied();
        0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
    }

    fn contrast(a: Color32, b: Color32) -> f32 {
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    #[test]
    fn an_explicit_mode_ignores_the_system_setting() {
        for system in [None, Some(true), Some(false)] {
            assert_eq!(resolve_variant(ThemeMode::Light, system), Variant::Light);
            assert_eq!(resolve_variant(ThemeMode::Dark, system), Variant::Dark);
        }
    }

    #[test]
    fn following_the_system_uses_its_app_mode() {
        assert_eq!(
            resolve_variant(ThemeMode::System, Some(true)),
            Variant::Light
        );
        assert_eq!(
            resolve_variant(ThemeMode::System, Some(false)),
            Variant::Dark
        );
    }

    #[test]
    fn an_unreadable_system_setting_means_light_as_windows_does() {
        assert_eq!(resolve_variant(ThemeMode::System, None), Variant::Light);
    }

    #[test]
    fn the_shared_appearance_round_trips_every_mode() {
        let appearance = Appearance::new(ThemeMode::System);
        for mode in [ThemeMode::Light, ThemeMode::Dark, ThemeMode::System] {
            appearance.set_mode(mode);
            assert_eq!(appearance.mode(), mode);
        }

        appearance.set_mode(ThemeMode::Dark);
        assert_eq!(appearance.variant(), Variant::Dark);
        assert_eq!(appearance.palette(), ThemeId::Violet.palette(Variant::Dark));
    }

    #[test]
    fn the_two_variants_are_different_tables() {
        let light = ThemeId::Violet.palette(Variant::Light);
        let dark = ThemeId::Violet.palette(Variant::Dark);
        assert_ne!(light, dark);
        assert!(luminance(light.surface) > luminance(dark.surface));
    }

    /// Body and supporting text must stay readable on the panel ground and
    /// on a raised card, in both variants.
    #[test]
    fn text_tokens_meet_contrast_on_their_grounds() {
        for variant in [Variant::Light, Variant::Dark] {
            let p = ThemeId::Violet.palette(variant);
            for ground in [p.surface, p.surface_raised] {
                assert!(
                    contrast(p.ink_primary, ground) >= 7.0,
                    "{variant:?}: primary ink"
                );
                assert!(
                    contrast(p.ink_secondary, ground) >= 4.5,
                    "{variant:?}: secondary ink"
                );
            }
            assert!(
                contrast(p.on_accent, p.accent) >= 3.0,
                "{variant:?}: ink on the accent"
            );
            assert!(
                contrast(p.danger, p.surface) >= 3.0,
                "{variant:?}: the muted colour"
            );
        }
    }

    #[test]
    fn translucent_tokens_are_translucent_and_solid_ones_solid() {
        for variant in [Variant::Light, Variant::Dark] {
            let p = ThemeId::Violet.palette(variant);
            for solid in [
                p.surface,
                p.surface_raised,
                p.track,
                p.ink_primary,
                p.ink_secondary,
                p.ink_disabled,
                p.accent,
                p.on_accent,
                p.danger,
            ] {
                assert!(solid.is_opaque(), "{variant:?}: {solid:?}");
            }
            for wash in [p.fill_hover, p.fill_pressed, p.hairline, p.accent_tint] {
                assert!(wash.a() > 0 && wash.a() < 128, "{variant:?}: {wash:?}");
            }
            assert!(p.fill_pressed.a() > p.fill_hover.a());
        }
    }

    #[test]
    fn the_surface_keeps_its_colour_at_any_opacity() {
        let p = ThemeId::Violet.palette(Variant::Dark);
        assert_eq!(p.surface_at(255), p.surface);
        let [r, g, b, a] = p.surface_at(128).to_srgba_unmultiplied();
        let [sr, sg, sb, _] = p.surface.to_srgba_unmultiplied();
        assert_eq!((r, g, b, a), (sr, sg, sb, 128));
    }
}
