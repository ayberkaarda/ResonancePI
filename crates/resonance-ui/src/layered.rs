//! Painting into a layered window with GDI, shared by the corner widget and
//! the switch toast.
//!
//! Both are plain Win32 layered windows rather than `eframe` viewports (see
//! ADR-0005): a frame is composed on the CPU into a [`Canvas`], GDI draws the
//! text over it, and `UpdateLayeredWindow` copies the result into the window.
//! Nothing allocated for a frame outlives the call that pushes it.

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW, GdiFlush,
    GetDC, ReleaseDC, SelectObject, SetBkMode, SetTextColor, AC_SRC_ALPHA, AC_SRC_OVER,
    ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, DIB_RGB_COLORS, DRAW_TEXT_FORMAT, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX,
    DT_SINGLELINE, DT_VCENTER, FW_NORMAL, HDC, HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, UpdateLayeredWindow, SPI_GETWORKAREA,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, ULW_ALPHA,
};

use crate::icon::Canvas;

/// The primary monitor's work area, or `None` if the system will not say.
///
/// The work area rather than the whole screen, so nothing is placed
/// underneath the taskbar.
pub(crate) fn work_area() -> Option<RECT> {
    let mut area = RECT::default();

    // SAFETY: SPI_GETWORKAREA writes a RECT through `pvparam`; `area` is a
    // live, correctly sized RECT owned by this frame for the whole call, and
    // nothing is being changed, so no update flags are needed.
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(std::ptr::from_mut(&mut area).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };

    if read.is_err() {
        tracing::warn!("could not read the desktop work area");
        return None;
    }

    Some(area)
}

// -------------------------------------------------------------- painting

/// A piece of text for GDI to draw, once the bitmap underneath it is in place.
pub(crate) struct TextRun {
    pub(crate) rect: RECT,
    pub(crate) text: Vec<u16>,
    pub(crate) colour: COLORREF,
    /// Character height in pixels.
    pub(crate) size: i32,
    pub(crate) format: DRAW_TEXT_FORMAT,
}

impl TextRun {
    pub(crate) fn new(rect: RECT, text: &str, colour: egui::Color32, size: f32) -> Self {
        Self {
            rect,
            text: text.encode_utf16().collect(),
            colour: colourref(colour),
            size: size.round() as i32,
            format: DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        }
    }

    pub(crate) fn with_format(mut self, format: DRAW_TEXT_FORMAT) -> Self {
        self.format = format;
        self
    }
}

/// One composed frame: the pixels, the text still to be drawn over them, and
/// where the window should be when it appears.
pub(crate) struct Frame {
    pub(crate) canvas: Canvas,
    pub(crate) texts: Vec<TextRun>,
    pub(crate) position: (i32, i32),
}

pub(crate) fn colourref(colour: egui::Color32) -> COLORREF {
    let [r, g, b, _] = colour.to_srgba_unmultiplied();
    COLORREF(u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16))
}

pub(crate) fn rgba(colour: egui::Color32) -> [u8; 4] {
    colour.to_srgba_unmultiplied()
}

/// Pushes a frame into the layered window, resizing and moving it to match.
///
/// `UpdateLayeredWindow` takes its pixels from a device context holding a
/// top-down 32-bit DIB section, and — with `ULW_ALPHA` and an `AC_SRC_ALPHA`
/// blend — expects those pixels premultiplied. It copies them into the window's
/// own surface, so everything allocated here is released again before
/// returning; the window keeps its picture with no bitmap of ours alive. Given
/// a position and a size it also moves and resizes the window, which is what
/// makes each animation step one atomic change rather than a resize the user
/// could catch mid-repaint.
pub(crate) fn paint(hwnd: HWND, frame: &Frame) -> Result<(), String> {
    // SAFETY: A null window asks for a device context for the whole screen,
    // which is only used here as the format reference for the memory context
    // and the blend below; it is released at the end of this function.
    let screen_dc = unsafe { GetDC(None) };
    if screen_dc.is_invalid() {
        return Err("could not obtain a screen device context".to_owned());
    }

    let result = paint_into(hwnd, screen_dc, frame);

    // SAFETY: Releasing the context obtained above, with the same null window
    // it was obtained for, on the thread that obtained it.
    unsafe { ReleaseDC(None, screen_dc) };

    result
}

fn paint_into(hwnd: HWND, screen_dc: HDC, frame: &Frame) -> Result<(), String> {
    let width = frame.canvas.width;
    let height = frame.canvas.height;
    let pixels = premultiplied_bgra(&frame.canvas.pixels);
    let alpha_mask = frame.canvas.alpha_mask();

    // SAFETY: `screen_dc` is a valid context obtained by the caller and stays
    // valid for this whole call; the memory context returned is deleted below.
    let memory_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
    if memory_dc.is_invalid() {
        return Err("could not create a memory device context".to_owned());
    }

    // A negative height is what makes the rows run top down, matching the
    // order the canvas is generated in. 32 bits per pixel with no compression
    // is the only format `UpdateLayeredWindow` blends per pixel.
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();

    // SAFETY: `info` describes the bitmap being asked for and outlives the
    // call; `bits` receives a pointer to memory the bitmap owns, valid until
    // the bitmap is deleted below. No file mapping is involved.
    let bitmap = match unsafe {
        CreateDIBSection(Some(memory_dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
    } {
        Ok(bitmap) => bitmap,
        Err(err) => {
            // SAFETY: Deleting the memory context created above, which nothing
            // has been selected into yet.
            let _ = unsafe { DeleteDC(memory_dc) };
            return Err(err.to_string());
        }
    };

    let expected = (width as usize) * (height as usize) * 4;
    if bits.is_null() || pixels.len() != expected {
        // SAFETY: Releasing the two objects created above, neither of which is
        // selected anywhere.
        unsafe {
            let _ = DeleteObject(HGDIOBJ::from(bitmap));
            let _ = DeleteDC(memory_dc);
        }
        return Err("the layered bitmap came back the wrong size".to_owned());
    }

    // SAFETY: `bits` points at the bitmap's own pixel buffer, which
    // CreateDIBSection sized at exactly `expected` bytes for the header above
    // (32 bits per pixel, so every row is already a multiple of four bytes and
    // carries no padding). `pixels` holds exactly that many bytes, checked
    // just above, and the two regions belong to separate allocations.
    unsafe { std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u8>(), expected) };

    // SAFETY: Selecting the bitmap into the memory context we just created it
    // for; the previous object is kept so it can be put back before the
    // bitmap is deleted, which is what makes the bitmap safe to delete.
    let previous = unsafe { SelectObject(memory_dc, HGDIOBJ::from(bitmap)) };

    draw_texts(memory_dc, &frame.texts);

    // SAFETY: GDI batches its drawing; flushing makes every call made above
    // land in the bitmap before its bytes are touched directly below.
    let _ = unsafe { GdiFlush() };

    // SAFETY: `bits` is the bitmap's own buffer, still alive and still
    // selected into `memory_dc`, and `expected` is its exact length as
    // established above. Nothing else aliases it on this thread, and the
    // borrow ends before the bitmap is released.
    let dib = unsafe { std::slice::from_raw_parts_mut(bits.cast::<u8>(), expected) };
    restore_alpha(dib, &alpha_mask);

    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        // The per-pixel alpha carries the whole shape; nothing further is
        // applied on top of it.
        SourceConstantAlpha: 0xFF,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };

    let size = SIZE {
        cx: width as i32,
        cy: height as i32,
    };
    let destination = POINT {
        x: frame.position.0,
        y: frame.position.1,
    };
    let source = POINT { x: 0, y: 0 };

    // SAFETY: Every pointer passed in refers to a local that outlives the
    // call. The source context holds the bitmap selected above, and the colour
    // key is unused because the blend is per-pixel alpha.
    let updated = unsafe {
        UpdateLayeredWindow(
            hwnd,
            Some(screen_dc),
            Some(&destination),
            Some(&size),
            Some(memory_dc),
            Some(&source),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        )
    };

    // SAFETY: Putting the original object back before deleting ours, then
    // deleting the bitmap and the context in that order. Both handles were
    // created here and neither is selected anywhere else.
    unsafe {
        SelectObject(memory_dc, previous);
        let _ = DeleteObject(HGDIOBJ::from(bitmap));
        let _ = DeleteDC(memory_dc);
    }

    updated.map_err(|e| e.to_string())
}

/// The face layered windows draw their text in: Segoe UI Variable where Windows
/// ships it, Segoe UI otherwise — the same choice the overlay panel makes.
pub(crate) fn font_face() -> PCWSTR {
    // Looked up once: the answer cannot change while the process runs.
    static HAS_VARIABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let has_variable = *HAS_VARIABLE.get_or_init(|| {
        std::env::var_os("WINDIR").is_some_and(|windows| {
            std::path::Path::new(&windows)
                .join("Fonts")
                .join("SegUIVar.ttf")
                .exists()
        })
    });
    if has_variable {
        w!("Segoe UI Variable Text")
    } else {
        w!("Segoe UI")
    }
}

pub(crate) fn create_font(size: i32, face: PCWSTR) -> HFONT {
    // Grayscale antialiasing rather than subpixel: the panel is composed off
    // screen, so there is no known subpixel geometry to match. A negative
    // height asks for a character height rather than a cell height.
    // SAFETY: Every argument is a plain integer or one of this crate's
    // constants, and the face name is a static literal the call only reads.
    unsafe {
        CreateFontW(
            -size,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            face,
        )
    }
}

/// Records what a `SelectObject` call replaced, keeping the first successful
/// selection's previous object as the one to restore. Returns whether the
/// selection succeeded: a null result means nothing was selected, and must
/// never become the object put back afterwards — restoring it would fail and
/// leave our font selected while it is being deleted.
fn note_selection(previous: &mut Option<HGDIOBJ>, replaced: HGDIOBJ) -> bool {
    if replaced.is_invalid() {
        return false;
    }
    previous.get_or_insert(replaced);
    true
}

/// Draws the frame's text onto the bitmap already selected into `dc`.
fn draw_texts(dc: HDC, texts: &[TextRun]) {
    if texts.is_empty() {
        return;
    }

    let face = font_face();
    // A handful of sizes at most; each font is created once per frame.
    let mut fonts: Vec<(i32, HFONT)> = Vec::new();
    let mut previous_font: Option<HGDIOBJ> = None;

    // SAFETY: `dc` is a live memory context owned by this thread; asking for
    // text to be drawn over the bitmap rather than filling the cell behind
    // each glyph, which would punch a rectangle through the panel.
    unsafe { SetBkMode(dc, TRANSPARENT) };

    for run in texts {
        let font = match fonts.iter().find(|(size, _)| *size == run.size) {
            Some((_, font)) => *font,
            None => {
                let font = create_font(run.size, face);
                if font.is_invalid() {
                    tracing::warn!("could not create a layered window's font; a label is skipped");
                    continue;
                }
                fonts.push((run.size, font));
                font
            }
        };

        // SAFETY: Selecting a font created above into the caller's context;
        // the first successful selection's previous object is kept to
        // restore below.
        let replaced = unsafe { SelectObject(dc, HGDIOBJ::from(font)) };
        if !note_selection(&mut previous_font, replaced) {
            // Drawing now would use whatever font is selected, at the wrong
            // size; the label is skipped instead.
            tracing::warn!("could not select a layered window's font; a label is skipped");
            continue;
        }

        let mut rect = run.rect;
        let mut text = run.text.clone();

        // SAFETY: `dc` is live, `text` and `rect` are locals that outlive the
        // call, and the length of the slice is what tells DrawTextW how much
        // to read — the buffer is deliberately not null terminated.
        unsafe {
            SetTextColor(dc, run.colour);
            DrawTextW(dc, &mut text, &mut rect, run.format);
        }
    }

    // SAFETY: Putting the original font back before deleting ours; a font
    // still selected into a context cannot be deleted.
    unsafe {
        if let Some(previous) = previous_font {
            SelectObject(dc, previous);
        }
        for (_, font) in fonts {
            let _ = DeleteObject(HGDIOBJ::from(font));
        }
    }
}

/// Writes the composed alpha channel back over the bitmap.
///
/// GDI's text drawing writes colour into a 32-bit bitmap without preserving
/// the fourth byte, so by this point the alpha under every label is whatever
/// GDI happened to leave. The shape was computed before the text was drawn and
/// is simply restored here; wherever text landed the alpha is fully opaque, so
/// the colour GDI wrote is already the correct premultiplied value.
fn restore_alpha(pixels: &mut [u8], mask: &[u8]) {
    if pixels.len() != mask.len() * 4 {
        return;
    }

    for (index, alpha) in mask.iter().enumerate() {
        pixels[index * 4 + 3] = *alpha;
    }
}

/// Converts the composed straight-alpha RGBA to the premultiplied BGRA a
/// layered window blends.
///
/// Two changes at once, and both matter: the channels are stored blue first,
/// and each colour channel is scaled by its own alpha. Skipping the
/// multiplication does not fail — it draws, with a bright halo around every
/// soft edge — which is why it is a separate, tested function rather than a
/// loop inside the painting code.
pub(crate) fn premultiplied_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut bgra = Vec::with_capacity(rgba.len());

    for pixel in rgba.as_chunks::<4>().0 {
        let alpha = pixel[3];
        bgra.push(premultiply(pixel[2], alpha));
        bgra.push(premultiply(pixel[1], alpha));
        bgra.push(premultiply(pixel[0], alpha));
        bgra.push(alpha);
    }

    bgra
}

/// One channel scaled by an alpha, rounded to nearest rather than truncated so
/// that a fully opaque pixel comes back unchanged.
fn premultiply(channel: u8, alpha: u8) -> u8 {
    ((u32::from(channel) * u32::from(alpha) + 127) / 255) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_opaque_pixel_only_changes_channel_order() {
        let bgra = premultiplied_bgra(&[0xFF, 0x00, 0x00, 0xFF]);
        assert_eq!(bgra, vec![0x00, 0x00, 0xFF, 0xFF]);

        let bgra = premultiplied_bgra(&[0x10, 0x20, 0x30, 0xFF]);
        assert_eq!(bgra, vec![0x30, 0x20, 0x10, 0xFF]);
    }

    #[test]
    fn a_transparent_pixel_loses_its_colour_entirely() {
        let bgra = premultiplied_bgra(&[0xFF, 0xFF, 0xFF, 0x00]);
        assert_eq!(bgra, vec![0x00, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn a_partly_transparent_pixel_is_scaled_by_its_alpha() {
        let bgra = premultiplied_bgra(&[0xFF, 0xFF, 0xFF, 0x80]);
        assert_eq!(bgra, vec![0x80, 0x80, 0x80, 0x80]);

        let bgra = premultiplied_bgra(&[0x00, 0x00, 0xFF, 0x40]);
        assert_eq!(bgra, vec![0x40, 0x00, 0x00, 0x40]);
    }

    #[test]
    fn a_failed_font_selection_is_never_restored() {
        let stock = HGDIOBJ(0x1234 as *mut core::ffi::c_void);
        let ours = HGDIOBJ(0x5678 as *mut core::ffi::c_void);
        let mut previous = None;

        // The first selection fails: nothing is recorded.
        assert!(!note_selection(&mut previous, HGDIOBJ::default()));
        assert_eq!(previous, None);

        // The next one succeeds and replaces the context's own font, which is
        // what gets put back; later selections replace only our own fonts.
        assert!(note_selection(&mut previous, stock));
        assert!(note_selection(&mut previous, ours));
        assert_eq!(previous, Some(stock));
    }
}
