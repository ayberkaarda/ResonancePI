//! The icon bitmaps: the notification-area icon and the corner widget's
//! drawings.
//!
//! Both are generated in code rather than decoded from an embedded file, so
//! the crate needs no image decoder. They share one mark — a dot and two sound
//! waves, the brand mark of the redesign — drawn from the design's 20-unit
//! icon grid with coverage-based anti-aliasing, so it stays crisp at the
//! tray's size and at the widget's.

use crate::theme::{metrics, Palette};

/// Tray icon edge length in pixels.
const SIZE: u32 = 32;

/// The brand mark for the notification area: the dot in `dot` and the waves
/// in `waves`. The tray passes the accent and the primary ink of the active
/// theme's table for the taskbar's own mode — light for a light taskbar, dark
/// otherwise — so the ink reads on it and the dot matches the rest of the
/// interface.
pub(crate) fn tray_icon_rgba(dot: egui::Color32, waves: egui::Color32) -> (Vec<u8>, u32, u32) {
    let mut canvas = Canvas::new(SIZE, SIZE);
    let (dot, waves) = (rgba(dot.to_opaque()), rgba(waves.to_opaque()));
    // A touch heavier than the design's stroke: the shell shows this at 16 or
    // 20 pixels, where a 1.6 unit line would thin out to almost nothing.
    canvas.draw_brand(0.0, 0.0, SIZE as f32, dot, waves, 2.2);
    (canvas.pixels, SIZE, SIZE)
}

fn rgba(colour: egui::Color32) -> [u8; 4] {
    colour.to_srgba_unmultiplied()
}

/// A straight-alpha RGBA image the widget composes its frames into.
///
/// Straight rather than premultiplied because text is drawn over it later by
/// GDI, which knows nothing about an alpha channel; premultiplying is the last
/// step before the pixels reach the window.
pub(crate) struct Canvas {
    pub(crate) pixels: Vec<u8>,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl Canvas {
    /// A fully transparent canvas.
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self {
            pixels: vec![0u8; (width * height * 4) as usize],
            width,
            height,
        }
    }

    fn index(&self, x: u32, y: u32) -> usize {
        ((y * self.width + x) * 4) as usize
    }

    /// Lays `colour` over one pixel, in straight alpha.
    fn blend(&mut self, x: u32, y: u32, colour: [u8; 4], coverage: f32) {
        if x >= self.width || y >= self.height {
            return;
        }

        let source_alpha = f32::from(colour[3]) / 255.0 * coverage.clamp(0.0, 1.0);
        if source_alpha <= 0.0 {
            return;
        }

        let idx = self.index(x, y);
        let under_alpha = f32::from(self.pixels[idx + 3]) / 255.0;

        // Straight-alpha "source over", which divides the weighted colours by
        // the combined alpha. Using the premultiplied form here instead would
        // darken every colour laid onto a transparent pixel towards black —
        // the backdrop would come out dimmer than the palette says it is.
        let combined = source_alpha + under_alpha * (1.0 - source_alpha);
        if combined <= 0.0 {
            return;
        }

        for (channel, over) in colour.iter().take(3).enumerate() {
            let under = f32::from(self.pixels[idx + channel]);
            let over = f32::from(*over);
            let mixed =
                (over * source_alpha + under * under_alpha * (1.0 - source_alpha)) / combined;
            self.pixels[idx + channel] = mixed.round().clamp(0.0, 255.0) as u8;
        }

        self.pixels[idx + 3] = (combined * 255.0).round().clamp(0.0, 255.0) as u8;
    }

    /// The alpha channel on its own.
    ///
    /// Drawing text with GDI does not preserve the alpha byte of a 32-bit
    /// bitmap — it writes colour and leaves the fourth byte to chance — so the
    /// shape is kept here and written back after the text has been drawn,
    /// rather than trusting whatever GDI left behind.
    pub(crate) fn alpha_mask(&self) -> Vec<u8> {
        self.pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|px| px[3])
            .collect()
    }

    /// Fills a rounded rectangle covering the whole canvas.
    ///
    /// One shape serves both states the widget has: at the resting size, a
    /// radius of half the edge length *is* a circle, so growing into the list
    /// is a continuous morph from badge to panel rather than a swap between
    /// two different drawings.
    pub(crate) fn fill_rounded(&mut self, radius: f32, colour: [u8; 4]) {
        let half_w = self.width as f32 / 2.0;
        let half_h = self.height as f32 / 2.0;
        let radius = radius.clamp(0.0, half_w.min(half_h));

        for y in 0..self.height {
            for x in 0..self.width {
                // Signed distance to a rounded rectangle: the distance to the
                // inner rectangle its corner arcs ride on, less the radius.
                let dx = ((x as f32 + 0.5) - half_w).abs() - (half_w - radius);
                let dy = ((y as f32 + 0.5) - half_h).abs() - (half_h - radius);
                let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
                let distance = outside + dx.max(dy).min(0.0) - radius;

                let coverage = (0.5 - distance).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    self.blend(x, y, colour, coverage);
                }
            }
        }
    }

    /// Lays a filled rounded rectangle over whatever is already there.
    pub(crate) fn fill_rounded_rect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        colour: [u8; 4],
    ) {
        let (cx, cy) = (x + w / 2.0, y + h / 2.0);
        let (hw, hh) = (w / 2.0, h / 2.0);
        let radius = radius.clamp(0.0, hw.min(hh));
        self.paint(
            (x - 1.0, y - 1.0, x + w + 1.0, y + h + 1.0),
            colour,
            |px, py| {
                let dx = (px - cx).abs() - (hw - radius);
                let dy = (py - cy).abs() - (hh - radius);
                let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
                let sdf = outside + dx.max(dy).min(0.0) - radius;
                (0.5 - sdf).clamp(0.0, 1.0)
            },
        );
    }

    /// Lays a flat rectangle over whatever is already there.
    pub(crate) fn fill_rect(&mut self, x: i32, y: i32, width: u32, height: u32, colour: [u8; 4]) {
        for row in 0..height {
            for column in 0..width {
                let px = x + column as i32;
                let py = y + row as i32;
                if px >= 0 && py >= 0 {
                    self.blend(px as u32, py as u32, colour, 1.0);
                }
            }
        }
    }

    /// Lays `colour` over every pixel of the box `(x0, y0)..(x1, y1)` by the
    /// coverage `shape` reports for the pixel's centre: 1 inside, 0 outside,
    /// a fraction across the anti-aliased edge.
    fn paint(
        &mut self,
        bounds: (f32, f32, f32, f32),
        colour: [u8; 4],
        shape: impl Fn(f32, f32) -> f32,
    ) {
        let (x0, y0, x1, y1) = bounds;
        let left = x0.floor().max(0.0) as u32;
        let top = y0.floor().max(0.0) as u32;
        let right = (x1.ceil().max(0.0) as u32).min(self.width);
        let bottom = (y1.ceil().max(0.0) as u32).min(self.height);
        for y in top..bottom {
            for x in left..right {
                let coverage = shape(x as f32 + 0.5, y as f32 + 0.5);
                if coverage > 0.0 {
                    self.blend(x, y, colour, coverage);
                }
            }
        }
    }

    /// A filled, anti-aliased disc.
    pub(crate) fn fill_circle(&mut self, cx: f32, cy: f32, radius: f32, colour: [u8; 4]) {
        let bounds = (
            cx - radius - 1.0,
            cy - radius - 1.0,
            cx + radius + 1.0,
            cy + radius + 1.0,
        );
        self.paint(bounds, colour, |x, y| {
            let distance = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
            (radius - distance + 0.5).clamp(0.0, 1.0)
        });
    }

    /// A stroked circular arc with round ends. Angles are in radians, measured
    /// clockwise on screen from the positive x axis, `from` below `to`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn stroke_arc(
        &mut self,
        cx: f32,
        cy: f32,
        radius: f32,
        from: f32,
        to: f32,
        width: f32,
        colour: [u8; 4],
    ) {
        let reach = radius + width;
        let bounds = (cx - reach, cy - reach, cx + reach, cy + reach);
        let ends = [
            (cx + radius * from.cos(), cy + radius * from.sin()),
            (cx + radius * to.cos(), cy + radius * to.sin()),
        ];
        let full = to - from >= std::f32::consts::TAU - 1e-3;
        self.paint(bounds, colour, |x, y| {
            let angle = (y - cy).atan2(x - cx);
            let within = full
                || [
                    angle,
                    angle + std::f32::consts::TAU,
                    angle - std::f32::consts::TAU,
                ]
                .iter()
                .any(|a| *a >= from && *a <= to);
            let distance = if within {
                (((x - cx).powi(2) + (y - cy).powi(2)).sqrt() - radius).abs()
            } else {
                ends.iter()
                    .map(|(ex, ey)| ((x - ex).powi(2) + (y - ey).powi(2)).sqrt())
                    .fold(f32::MAX, f32::min)
            };
            (width / 2.0 - distance + 0.5).clamp(0.0, 1.0)
        });
    }

    /// The outline of a rounded rectangle.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn stroke_rounded_rect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        width: f32,
        colour: [u8; 4],
    ) {
        let (cx, cy) = (x + w / 2.0, y + h / 2.0);
        let (hw, hh) = (w / 2.0, h / 2.0);
        let bounds = (x - width, y - width, x + w + width, y + h + width);
        self.paint(bounds, colour, |px, py| {
            let dx = (px - cx).abs() - (hw - radius);
            let dy = (py - cy).abs() - (hh - radius);
            let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
            let sdf = outside + dx.max(dy).min(0.0) - radius;
            (width / 2.0 - sdf.abs() + 0.5).clamp(0.0, 1.0)
        });
    }

    /// The brand mark — a dot and two sound waves — inside the square at
    /// `(x, y)` with edge `size`, drawn from the design's 20-unit grid.
    pub(crate) fn draw_brand(
        &mut self,
        x: f32,
        y: f32,
        size: f32,
        dot: [u8; 4],
        waves: [u8; 4],
        weight: f32,
    ) {
        let unit = size / 20.0;
        let at = |gx: f32, gy: f32| (x + gx * unit, y + gy * unit);
        let quarter = std::f32::consts::FRAC_PI_4;

        let (dx, dy) = at(6.0, 10.0);
        self.fill_circle(dx, dy, 2.4 * unit, dot);
        let (ax, ay) = at(6.6, 10.0);
        self.stroke_arc(ax, ay, 4.8 * unit, -quarter, quarter, weight * unit, waves);
        let (bx, by) = at(6.9, 10.0);
        self.stroke_arc(bx, by, 8.6 * unit, -quarter, quarter, weight * unit, waves);
    }

    /// A speaker cabinet: a rounded box with a cone and a tweeter, the glyph
    /// that marks each device in the widget's list.
    pub(crate) fn draw_device_glyph(&mut self, x: f32, y: f32, size: f32, colour: [u8; 4]) {
        let unit = size / 20.0;
        self.stroke_rounded_rect(
            x + 4.5 * unit,
            y + 2.5 * unit,
            11.0 * unit,
            15.0 * unit,
            2.0 * unit,
            1.4 * unit,
            colour,
        );
        self.stroke_arc(
            x + 10.0 * unit,
            y + 12.0 * unit,
            2.6 * unit,
            -std::f32::consts::PI,
            std::f32::consts::PI,
            1.4 * unit,
            colour,
        );
        self.fill_circle(x + 10.0 * unit, y + 6.0 * unit, 0.9 * unit, colour);
    }
}

/// The widget's backdrop at any point of its grow animation, with the brand
/// mark faded by `mark_opacity`.
///
/// At rest the backdrop is a circle (a rounded rectangle whose radius is half
/// its edge), so growing into the list is a continuous morph from badge to
/// panel rather than a swap between two drawings. The ground is the palette's
/// surface, solid: a layered GDI window cannot blur what is behind it, and a
/// solid ground is what lets GDI's text come out exactly right on the panel.
pub(crate) fn widget_badge(
    palette: &Palette,
    width: u32,
    height: u32,
    radius: f32,
    mark_opacity: f32,
    hover_ring: bool,
) -> Canvas {
    let mut canvas = Canvas::new(width, height);
    canvas.fill_rounded(radius, rgba(palette.surface.to_opaque()));

    // The hairline edge, so a dark badge still separates from a dark desktop
    // and a light one from a light desktop.
    let edge = rgba(palette.hairline);
    canvas.stroke_rounded_rect(
        0.5,
        0.5,
        width as f32 - 1.0,
        height as f32 - 1.0,
        (radius - 0.5).max(0.0),
        1.0,
        edge,
    );

    let rest = metrics::WIDGET_REST as f32;
    if hover_ring && width as f32 <= rest + 0.5 {
        // A quarter of the rim lit in the accent while the pointer rests on
        // the badge, ahead of the list opening.
        let r = rest / 2.0 - 1.5;
        canvas.stroke_arc(
            rest / 2.0,
            rest / 2.0,
            r,
            -std::f32::consts::FRAC_PI_2,
            0.0,
            2.0,
            rgba(palette.accent),
        );
    }

    if mark_opacity > 0.0 {
        let fade = |colour: egui::Color32| {
            let [r, g, b, a] = rgba(colour);
            [
                r,
                g,
                b,
                (f32::from(a) * mark_opacity.clamp(0.0, 1.0)).round() as u8,
            ]
        };
        let mark = 22.0;
        canvas.draw_brand(
            (width as f32 - mark) / 2.0,
            (height as f32 - mark) / 2.0,
            mark,
            fade(palette.accent),
            fade(palette.ink_primary),
            1.6,
        );
    }

    canvas
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{preset_palette, resolve_palette, AccentId, ThemeId, Variant};

    fn palette() -> &'static Palette {
        preset_palette(ThemeId::Violet, Variant::Dark)
    }

    /// The tray mark in a palette's accent and primary ink.
    fn mark(palette: &Palette) -> Vec<u8> {
        tray_icon_rgba(palette.accent, palette.ink_primary).0
    }

    fn rest() -> u32 {
        metrics::WIDGET_REST as u32
    }

    /// The badge exactly as the widget composes it when nothing is hovering
    /// it: the resting size, a radius of half that, the mark at full strength.
    fn resting_badge() -> Canvas {
        widget_badge(palette(), rest(), rest(), rest() as f32 / 2.0, 1.0, false)
    }

    fn alpha_at(canvas: &Canvas, x: u32, y: u32) -> u8 {
        canvas.pixels[canvas.index(x, y) + 3]
    }

    #[test]
    fn icon_has_one_rgba_quad_per_pixel() {
        for variant in [Variant::Dark, Variant::Light] {
            let p = preset_palette(ThemeId::Violet, variant);
            let (rgba, w, h) = tray_icon_rgba(p.accent, p.ink_primary);
            assert_eq!(rgba.len(), (w * h * 4) as usize);
            assert!(rgba.as_chunks::<4>().0.iter().any(|px| px[3] != 0));
        }
    }

    #[test]
    fn the_tray_mark_changes_ink_with_the_taskbar() {
        let dark = mark(preset_palette(ThemeId::Violet, Variant::Dark));
        let light = mark(preset_palette(ThemeId::Violet, Variant::Light));
        assert_ne!(dark, light);
    }

    #[test]
    fn the_tray_mark_follows_the_preset_and_the_accent() {
        let violet = mark(palette());
        let ember = mark(preset_palette(ThemeId::Ember, Variant::Dark));
        let sky = mark(&resolve_palette(
            ThemeId::Violet,
            Some(AccentId::Sky),
            Variant::Dark,
        ));
        assert_ne!(violet, ember);
        assert_ne!(violet, sky);

        // The default theme on a dark taskbar is the mark the tray has always
        // shown: the dark accent dot and near-white waves.
        let dot = palette().accent.to_srgba_unmultiplied();
        assert!(violet.as_chunks::<4>().0.contains(&dot));
    }

    #[test]
    fn the_resting_badge_is_the_designed_size() {
        let canvas = resting_badge();
        assert_eq!((canvas.width, canvas.height), (48, 48));
        assert_eq!(
            canvas.pixels.len(),
            (canvas.width * canvas.height * 4) as usize
        );
    }

    #[test]
    fn widget_icon_corners_are_clear_and_its_centre_is_not() {
        let canvas = resting_badge();
        let w = canvas.width;

        // Outside the circle: the window is the whole square, so the corners
        // have to be transparent or the widget shows as a box.
        assert_eq!(alpha_at(&canvas, 0, 0), 0);
        assert_eq!(alpha_at(&canvas, w - 1, 0), 0);
        assert_eq!(alpha_at(&canvas, 0, w - 1), 0);
        assert_eq!(alpha_at(&canvas, w - 1, w - 1), 0);

        // Inside it the ground is solid.
        assert_eq!(alpha_at(&canvas, w / 2, w / 2), 0xFF);
    }

    #[test]
    fn the_badge_carries_the_brand_mark_in_the_accent() {
        let canvas = resting_badge();
        let accent = palette().accent.to_srgba_unmultiplied();

        // The dot sits at (6, 10) of the mark's 20-unit grid; the 22 px mark
        // is centred in the 48 px badge.
        let unit = 22.0 / 20.0;
        let origin = (48.0 - 22.0) / 2.0;
        let x = (origin + 6.0 * unit) as u32;
        let y = (origin + 10.0 * unit) as u32;
        let idx = canvas.index(x, y);
        assert_eq!(&canvas.pixels[idx..idx + 3], &accent[..3]);
    }

    #[test]
    fn the_hover_ring_lights_only_part_of_the_rim() {
        let plain = resting_badge();
        let ringed = widget_badge(palette(), rest(), rest(), rest() as f32 / 2.0, 1.0, true);
        // The accent is far bluer than the dark surface, so the blue channel
        // alone tells a lit pixel from an unlit one.
        let blue = |c: &Canvas, x: u32, y: u32| c.pixels[c.index(x, y) + 2];

        let r = 48.0 / 2.0 - 1.5;
        let at = |angle: f32| {
            (
                (24.0 + r * angle.cos()).round() as u32,
                (24.0 + r * angle.sin()).round() as u32,
            )
        };

        // Lit in the top-right quarter of the rim...
        let (x, y) = at(-std::f32::consts::FRAC_PI_4);
        assert!(blue(&ringed, x, y) > 150);
        assert!(blue(&plain, x, y) < 100);

        // ...and nowhere in the bottom-left one.
        let (x, y) = at(3.0 * std::f32::consts::FRAC_PI_4);
        assert!(blue(&ringed, x, y) < 100);
    }

    #[test]
    fn a_small_radius_keeps_a_panel_shape() {
        let mut canvas = Canvas::new(200, 80);
        canvas.fill_rounded(12.0, [10, 10, 10, 0xFF]);

        assert_eq!(alpha_at(&canvas, 0, 0), 0, "the corner is rounded away");
        assert_eq!(alpha_at(&canvas, 100, 40), 0xFF, "the middle is solid");
        assert_eq!(alpha_at(&canvas, 100, 0), 0xFF, "the top edge is straight");
        assert_eq!(alpha_at(&canvas, 0, 40), 0xFF, "the left edge is straight");
    }

    #[test]
    fn an_arc_is_drawn_only_between_its_angles() {
        let mut canvas = Canvas::new(40, 40);
        canvas.stroke_arc(
            20.0,
            20.0,
            12.0,
            -std::f32::consts::FRAC_PI_4,
            std::f32::consts::FRAC_PI_4,
            2.0,
            [255, 255, 255, 255],
        );

        assert!(alpha_at(&canvas, 32, 20) > 200, "on the arc, at 0 degrees");
        assert_eq!(alpha_at(&canvas, 8, 20), 0, "the far side stays clear");
        assert_eq!(alpha_at(&canvas, 20, 20), 0, "the centre stays clear");
    }

    #[test]
    fn the_device_glyph_is_an_outline() {
        let mut canvas = Canvas::new(20, 20);
        canvas.draw_device_glyph(0.0, 0.0, 20.0, [255, 255, 255, 255]);

        assert!(alpha_at(&canvas, 4, 10) > 0, "the cabinet's left side");
        assert_eq!(alpha_at(&canvas, 7, 15), 0, "inside the cabinet is clear");
        assert!(alpha_at(&canvas, 10, 6) > 0, "the tweeter");
    }

    #[test]
    fn the_alpha_mask_matches_the_canvas_alpha_channel() {
        let canvas = resting_badge();
        let mask = canvas.alpha_mask();

        assert_eq!(mask.len(), (canvas.width * canvas.height) as usize);
        for (index, pixel) in canvas.pixels.as_chunks::<4>().0.iter().enumerate() {
            assert_eq!(mask[index], pixel[3]);
        }
    }
}
