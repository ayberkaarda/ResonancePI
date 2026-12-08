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
//! Violet, the default, lives here; the other presets are the static tables
//! in `theme_presets`, all reached through [`tables`], so adding one does not
//! touch any drawing code.
//!
//! # Accent override
//!
//! The user may replace a theme's accent with one of the `ACCENTS` choices.
//! [`resolve_palette`] swaps the accent in and derives the two tokens that
//! depend on it: the tint (12% on light, 18% on dark, as every table does)
//! and the ink drawn on it, whichever of white and the theme's dark ink
//! stands out more.
//!
//! # Light or dark
//!
//! [`ThemeMode`] is the user's preference; [`resolve_variant`] turns it into
//! the [`Variant`] actually drawn, consulting Windows' own app-mode setting
//! when the preference is to follow the system. [`Appearance`] holds it with
//! the preset and the accent, shared between the overlay, the widget and the
//! tray icon so they switch together.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, PoisonError};

use egui::style::{HandleShape, Selection, WidgetVisuals, Widgets};
use egui::{Color32, CornerRadius, FontFamily, FontId, Shadow, Stroke, TextStyle, Visuals};
use resonance_core::messages::ThemeMode;
pub(crate) use resonance_core::messages::{AccentId, ThemeId};

use crate::theme_presets::{AccentChoice, ACCENTS, EMBER, FOREST, GRAPHITE, MIDNIGHT, SAKURA};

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

/// The pair of static tables behind a preset.
pub(crate) fn tables(theme: ThemeId) -> &'static ThemeTables {
    match theme {
        ThemeId::Violet => &VIOLET,
        ThemeId::Midnight => &MIDNIGHT,
        ThemeId::Graphite => &GRAPHITE,
        ThemeId::Sakura => &SAKURA,
        ThemeId::Ember => &EMBER,
        ThemeId::Forest => &FOREST,
    }
}

/// One of a preset's tables as written, without any accent override.
pub(crate) fn preset_palette(theme: ThemeId, variant: Variant) -> &'static Palette {
    tables(theme).variant(variant)
}

/// The colours behind an accent choice.
pub(crate) fn accent_choice(accent: AccentId) -> &'static AccentChoice {
    &ACCENTS[accent.index()]
}

/// An accent choice's colour for one variant.
pub(crate) fn accent_colour(accent: AccentId, variant: Variant) -> Color32 {
    let choice = accent_choice(accent);
    match variant {
        Variant::Light => choice.light,
        Variant::Dark => choice.dark,
    }
}

/// The palette to draw: the preset's table for `variant`, with its accent
/// replaced by `accent` when there is one.
pub(crate) fn resolve_palette(
    theme: ThemeId,
    accent: Option<AccentId>,
    variant: Variant,
) -> Palette {
    let tables = tables(theme);
    let mut palette = *tables.variant(variant);
    if let Some(accent) = accent {
        let colour = accent_colour(accent, variant);
        palette.accent = colour;
        palette.accent_tint = with_alpha(
            colour,
            match variant {
                Variant::Light => 0.12,
                Variant::Dark => 0.18,
            },
        );
        // The light table's primary ink is the theme's darkest ink, whatever
        // the variant being drawn.
        palette.on_accent = ink_on(colour, tables.light.ink_primary);
    }
    palette
}

/// Whichever of white and `dark_ink` reads better on `fill`.
pub(crate) fn ink_on(fill: Color32, dark_ink: Color32) -> Color32 {
    if contrast(Color32::WHITE, fill) >= contrast(dark_ink, fill) {
        Color32::WHITE
    } else {
        dark_ink
    }
}

/// WCAG relative luminance of an opaque colour.
pub(crate) fn luminance(colour: Color32) -> f32 {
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

/// WCAG contrast ratio between two opaque colours.
pub(crate) fn contrast(a: Color32, b: Color32) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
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

/// Reads one of the per-user light/dark flags Windows keeps under its
/// `Personalize` key: `Some(true)` for light, `Some(false)` for dark, `None`
/// if the value is missing or unreadable.
#[cfg(windows)]
fn personalize_flag(name: windows::core::PCWSTR) -> Option<bool> {
    use windows::core::w;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};

    let mut value: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;

    // SAFETY: The key path is a static literal and `name` is one too (see the
    // callers). `value` and `size` are live locals for the whole call, `size`
    // holds the byte length of `value`, and RRF_RT_REG_DWORD restricts the
    // read to a four-byte value, so the call cannot write past `value`.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            name,
            RRF_RT_REG_DWORD,
            None,
            Some(std::ptr::from_mut(&mut value).cast()),
            Some(&mut size),
        )
    };

    status.is_ok().then_some(value != 0)
}

/// Windows' app mode (`AppsUseLightTheme`): what "follow the system" follows.
#[cfg(windows)]
pub(crate) fn system_prefers_light() -> Option<bool> {
    personalize_flag(windows::core::w!("AppsUseLightTheme"))
}

/// Windows' system mode (`SystemUsesLightTheme`), which is what colours the
/// taskbar the tray icon sits on.
#[cfg(windows)]
pub(crate) fn taskbar_prefers_light() -> Option<bool> {
    personalize_flag(windows::core::w!("SystemUsesLightTheme"))
}

#[cfg(not(windows))]
pub(crate) fn system_prefers_light() -> Option<bool> {
    None
}

#[cfg(not(windows))]
pub(crate) fn taskbar_prefers_light() -> Option<bool> {
    None
}

/// Window message asking a window that draws with the theme (the corner
/// widget, the tray thread's listener) to draw again. See
/// [`Appearance::watch`].
#[cfg(windows)]
pub(crate) const WM_THEME_CHANGED: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 0x20;

/// The current theme preference, preset and accent, and the system's own
/// light/dark setting, shared between the overlay panel, the corner widget
/// and the tray icon.
///
/// The values are plain atomics: each thread reads them when it draws, and
/// either the overlay (when the user picks something) or the widget (when
/// Windows broadcasts a settings change) may update them.
pub(crate) struct Appearance {
    mode: AtomicU8,
    /// 0 unknown, 1 light, 2 dark.
    system: AtomicU8,
    /// Index into [`ThemeId::ALL`].
    theme: AtomicU8,
    /// 0 for the theme's own accent, else one past the index into
    /// [`AccentId::ALL`].
    accent: AtomicU8,
    /// Windows to tell when the user changes the theme, as raw handles; see
    /// [`Appearance::watch`].
    watchers: Mutex<Vec<isize>>,
}

impl Appearance {
    pub(crate) fn new(mode: ThemeMode, theme: ThemeId, accent: Option<AccentId>) -> Self {
        let appearance = Self {
            mode: AtomicU8::new(encode_mode(mode)),
            system: AtomicU8::new(0),
            theme: AtomicU8::new(encode_theme(theme)),
            accent: AtomicU8::new(encode_accent(accent)),
            watchers: Mutex::new(Vec::new()),
        };
        appearance.refresh_system();
        appearance
    }

    pub(crate) fn mode(&self) -> ThemeMode {
        decode_mode(self.mode.load(Ordering::Relaxed))
    }

    /// Returns whether the mode changed; picking the one in effect is a
    /// no-op that tells nobody.
    pub(crate) fn set_mode(&self, mode: ThemeMode) -> bool {
        self.store(&self.mode, encode_mode(mode))
    }

    pub(crate) fn theme(&self) -> ThemeId {
        decode_theme(self.theme.load(Ordering::Relaxed))
    }

    /// Returns whether the preset changed, as [`Appearance::set_mode`] does.
    pub(crate) fn set_theme(&self, theme: ThemeId) -> bool {
        self.store(&self.theme, encode_theme(theme))
    }

    pub(crate) fn accent(&self) -> Option<AccentId> {
        decode_accent(self.accent.load(Ordering::Relaxed))
    }

    /// Returns whether the accent changed, as [`Appearance::set_mode`] does.
    pub(crate) fn set_accent(&self, accent: Option<AccentId>) -> bool {
        self.store(&self.accent, encode_accent(accent))
    }

    /// Stores one encoded choice and tells the watchers if it changed.
    fn store(&self, slot: &AtomicU8, value: u8) -> bool {
        let changed = slot.swap(value, Ordering::Relaxed) != value;
        if changed {
            self.notify();
        }
        changed
    }

    /// Asks for [`WM_THEME_CHANGED`] to be posted to `window` whenever the
    /// mode, the preset or the accent changes, so a surface that is not the
    /// overlay redraws at once.
    ///
    /// A window message rather than a thread message: a modal loop — a
    /// context menu being open, say — dispatches messages addressed to a
    /// window but drops those addressed to the thread, and the change would
    /// be lost.
    ///
    /// The owner must call [`Appearance::unwatch`] before destroying the
    /// window. Posting happens under the same lock, so a handle is never
    /// posted to after it has been withdrawn, and so never to a window that
    /// has since reused it.
    pub(crate) fn watch(&self, window: isize) {
        self.watchers().push(window);
    }

    pub(crate) fn unwatch(&self, window: isize) {
        self.watchers().retain(|watched| *watched != window);
    }

    fn watchers(&self) -> std::sync::MutexGuard<'_, Vec<isize>> {
        self.watchers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn notify(&self) {
        #[cfg(windows)]
        for &window in self.watchers().iter() {
            use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

            // SAFETY: Posting a parameterless message to a window. The handle
            // is still registered, and its owner withdraws it under this same
            // lock before destroying the window, so it names a live window of
            // ours. No pointer crosses the call.
            let hwnd = HWND(window as *mut core::ffi::c_void);
            if unsafe { PostMessageW(Some(hwnd), WM_THEME_CHANGED, WPARAM(0), LPARAM(0)) }.is_err()
            {
                tracing::debug!("could not tell a window about a theme change");
            }
        }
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

    /// The palette to draw the overlay and the widget with.
    pub(crate) fn palette(&self) -> Palette {
        self.palette_for(self.variant())
    }

    /// The active preset and accent in a given variant, for a surface that
    /// picks its variant some other way (the tray icon follows the taskbar).
    pub(crate) fn palette_for(&self, variant: Variant) -> Palette {
        resolve_palette(self.theme(), self.accent(), variant)
    }
}

fn encode_theme(theme: ThemeId) -> u8 {
    ThemeId::ALL
        .iter()
        .position(|candidate| *candidate == theme)
        .unwrap_or(0) as u8
}

fn decode_theme(value: u8) -> ThemeId {
    ThemeId::ALL
        .get(usize::from(value))
        .copied()
        .unwrap_or_default()
}

fn encode_accent(accent: Option<AccentId>) -> u8 {
    accent.map_or(0, |accent| accent.index() as u8 + 1)
}

fn decode_accent(value: u8) -> Option<AccentId> {
    usize::from(value)
        .checked_sub(1)
        .and_then(|index| AccentId::ALL.get(index).copied())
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
///
/// The spacing and type scales are listed whole, as the design defines them,
/// even where no drawing code uses a step yet.
#[allow(dead_code)]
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

    // Switch toast.
    pub(crate) const TOAST_HEIGHT: i32 = 56;
    pub(crate) const TOAST_MIN_WIDTH: i32 = 200;
    pub(crate) const TOAST_MAX_WIDTH: i32 = 340;
    pub(crate) const TOAST_MARK: i32 = 24;

    // Motion.
    pub(crate) const WIDGET_GROW_STEPS: i32 = 5;
    pub(crate) const WIDGET_GROW_TICK_MS: u32 = 25;
    /// How long the toast stays fully visible before it fades.
    pub(crate) const TOAST_HOLD_MS: u32 = 1200;
    pub(crate) const TOAST_FADE_STEPS: u8 = 12;
    pub(crate) const TOAST_FADE_TICK_MS: u32 = 16;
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let appearance = Appearance::new(ThemeMode::System, ThemeId::Violet, None);
        for mode in [ThemeMode::Light, ThemeMode::Dark, ThemeMode::System] {
            appearance.set_mode(mode);
            assert_eq!(appearance.mode(), mode);
        }

        appearance.set_mode(ThemeMode::Dark);
        assert_eq!(appearance.variant(), Variant::Dark);
        assert_eq!(
            appearance.palette(),
            *preset_palette(ThemeId::Violet, Variant::Dark)
        );
    }

    #[test]
    fn the_two_variants_are_different_tables() {
        let light = preset_palette(ThemeId::Violet, Variant::Light);
        let dark = preset_palette(ThemeId::Violet, Variant::Dark);
        assert_ne!(light, dark);
        assert!(luminance(light.surface) > luminance(dark.surface));
    }

    /// Body and supporting text must stay readable on the panel ground and
    /// on a raised card, in both variants.
    #[test]
    fn text_tokens_meet_contrast_on_their_grounds() {
        for variant in [Variant::Light, Variant::Dark] {
            let p = preset_palette(ThemeId::Violet, variant);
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
            let p = preset_palette(ThemeId::Violet, variant);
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
        let p = preset_palette(ThemeId::Violet, Variant::Dark);
        assert_eq!(p.surface_at(255), p.surface);
        let [r, g, b, a] = p.surface_at(128).to_srgba_unmultiplied();
        let [sr, sg, sb, _] = p.surface.to_srgba_unmultiplied();
        assert_eq!((r, g, b, a), (sr, sg, sb, 128));
    }

    #[test]
    fn every_preset_resolves_to_its_own_tables() {
        for (i, a) in ThemeId::ALL.iter().enumerate() {
            for b in &ThemeId::ALL[i + 1..] {
                for variant in [Variant::Light, Variant::Dark] {
                    assert_ne!(
                        preset_palette(*a, variant),
                        preset_palette(*b, variant),
                        "{a:?} and {b:?} share a {variant:?} table"
                    );
                }
            }
            for variant in [Variant::Light, Variant::Dark] {
                assert_eq!(
                    resolve_palette(*a, None, variant),
                    *preset_palette(*a, variant),
                    "without an override a preset is drawn as written"
                );
            }
        }
    }

    #[test]
    fn the_accent_list_matches_the_accent_ids() {
        assert_eq!(ACCENTS.len(), AccentId::ALL.len());
        let colours: Vec<_> = AccentId::ALL
            .into_iter()
            .map(|accent| accent_colour(accent, Variant::Dark))
            .collect();
        for (index, colour) in colours.iter().enumerate() {
            assert!(
                !colours[..index].contains(colour),
                "{index} repeats a colour"
            );
        }
    }

    #[test]
    fn an_accent_override_replaces_the_accent_and_derives_its_partners() {
        for theme in ThemeId::ALL {
            for variant in [Variant::Light, Variant::Dark] {
                let base = preset_palette(theme, variant);
                for accent in AccentId::ALL {
                    let p = resolve_palette(theme, Some(accent), variant);
                    let colour = accent_colour(accent, variant);
                    assert_eq!(p.accent, colour);

                    // The tint is the accent at the weight every table uses,
                    // built the way the tables build theirs.
                    let [r, g, b, _] = colour.to_srgba_unmultiplied();
                    let alpha = match variant {
                        Variant::Light => 31,
                        Variant::Dark => 46,
                    };
                    assert_eq!(
                        p.accent_tint,
                        rgba(r, g, b, alpha),
                        "{theme:?} {variant:?} {accent:?}"
                    );

                    // The ink on it is the better of the two candidates and
                    // reads as text.
                    let dark_ink = tables(theme).light.ink_primary;
                    let best = contrast(Color32::WHITE, colour).max(contrast(dark_ink, colour));
                    assert_eq!(contrast(p.on_accent, colour), best);
                    assert!(best >= 4.5, "{theme:?} {variant:?} {accent:?}: {best}");

                    // The accent marks state on the theme's own grounds.
                    assert!(
                        contrast(colour, p.surface) >= 3.0,
                        "{theme:?} {variant:?} {accent:?} on the surface"
                    );

                    // Nothing else moves.
                    let restored = Palette {
                        accent: base.accent,
                        accent_tint: base.accent_tint,
                        on_accent: base.on_accent,
                        ..p
                    };
                    assert_eq!(restored, *base);
                }
            }
        }
    }

    #[test]
    fn ink_on_a_fill_picks_the_stronger_candidate() {
        let dark = Color32::from_rgb(0x16, 0x16, 0x1A);
        assert_eq!(
            ink_on(Color32::from_rgb(0x24, 0x24, 0x24), dark),
            Color32::WHITE
        );
        assert_eq!(ink_on(Color32::from_rgb(0xE8, 0xE8, 0xE8), dark), dark);
    }

    #[test]
    fn the_shared_appearance_round_trips_every_theme_and_accent() {
        let appearance = Appearance::new(ThemeMode::Dark, ThemeId::Violet, None);
        for theme in ThemeId::ALL {
            appearance.set_theme(theme);
            assert_eq!(appearance.theme(), theme);
            for accent in std::iter::once(None).chain(AccentId::ALL.map(Some)) {
                appearance.set_accent(accent);
                assert_eq!(appearance.accent(), accent);
                assert_eq!(
                    appearance.palette(),
                    resolve_palette(theme, accent, Variant::Dark)
                );
                assert_eq!(
                    appearance.palette_for(Variant::Light),
                    resolve_palette(theme, accent, Variant::Light)
                );
            }
        }
    }

    #[test]
    fn out_of_range_encodings_fall_back_to_the_defaults() {
        assert_eq!(decode_theme(200), ThemeId::Violet);
        assert_eq!(decode_accent(0), None);
        assert_eq!(decode_accent(200), None);
    }

    #[test]
    fn picking_what_is_already_in_effect_changes_nothing() {
        let appearance = Appearance::new(ThemeMode::Dark, ThemeId::Ember, Some(AccentId::Sky));
        assert!(!appearance.set_mode(ThemeMode::Dark));
        assert!(!appearance.set_theme(ThemeId::Ember));
        assert!(!appearance.set_accent(Some(AccentId::Sky)));
        assert!(appearance.set_theme(ThemeId::Forest));
        assert!(appearance.set_accent(None));
        assert!(!appearance.set_accent(None));
    }

    #[test]
    fn a_withdrawn_watcher_is_forgotten() {
        let appearance = Appearance::new(ThemeMode::System, ThemeId::Violet, None);
        appearance.watch(7);
        appearance.watch(9);
        appearance.unwatch(7);
        assert_eq!(*appearance.watchers(), vec![9]);
    }
}
