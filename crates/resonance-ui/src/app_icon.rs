//! Application icons for the overlay's rows.
//!
//! Each row shows the icon of the program that owns the session: the shell's
//! own logo for a packaged (Store) application, the executable's embedded
//! icon otherwise. The lookup touches the process table, the shell and GDI,
//! any of which can take a noticeable moment, so it never runs on the thread
//! that draws: an [`IconLoader`] owns a worker thread for as long as the
//! overlay window exists, hands it process ids, and turns whatever comes back
//! into textures on the next frame. Until then — and for good when nothing can
//! be extracted (a protected or elevated process) — the row shows its initial
//! tile instead.
//!
//! Textures are cached by executable path, so several sessions of one program
//! share one texture, and the cache belongs to the overlay window: it is
//! dropped with it, which keeps the memory the panel holds bounded by what it
//! actually showed.
//!
//! Every GDI and icon handle created here is released on the path that
//! created it; nothing crosses the thread boundary except plain pixels.

use std::collections::{HashMap, HashSet};

use crossbeam_channel::{Receiver, Sender};

use crate::{wake, Waker};

/// Pixels of one icon, straight (not premultiplied) RGBA, top row first.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct IconPixels {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgba: Vec<u8>,
}

/// How the alpha of a 32-bit icon or shell bitmap is to be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AlphaSource {
    /// The colour bitmap's own alpha, colours not premultiplied (icon colour
    /// bitmaps).
    Straight,
    /// The colour bitmap's own alpha, colours premultiplied (shell images).
    Premultiplied,
}

/// Converts top-down BGRA rows as `GetDIBits` returns them into straight RGBA.
///
/// An icon drawn before per-pixel alpha existed carries an all-zero alpha
/// channel and describes its shape with a separate AND mask instead: a mask
/// pixel that is white is transparent, black is opaque. `mask` is that mask
/// read back as 32-bit BGRA rows of the same size; it is consulted only when
/// the colour bitmap has no alpha at all, because a modern icon's mask is a
/// coarse leftover that would cut its soft edges hard.
pub(crate) fn bgra_to_rgba(bgra: &[u8], mask: Option<&[u8]>, alpha: AlphaSource) -> Vec<u8> {
    let has_alpha = bgra.as_chunks::<4>().0.iter().any(|px| px[3] != 0);
    let mut rgba = Vec::with_capacity(bgra.len());

    for (index, px) in bgra.as_chunks::<4>().0.iter().enumerate() {
        let (b, g, r) = (px[0], px[1], px[2]);

        let a = if has_alpha {
            px[3]
        } else {
            match mask.and_then(|mask| mask.get(index * 4..index * 4 + 3)) {
                // Any lit channel in the mask means "keep the screen", which
                // is transparent for our purposes.
                Some(m) if m.iter().any(|c| *c != 0) => 0,
                Some(_) => 0xFF,
                // No mask to go by: an opaque square beats an invisible one.
                None => 0xFF,
            }
        };

        let (r, g, b) = if has_alpha && alpha == AlphaSource::Premultiplied {
            (
                unpremultiply(r, a),
                unpremultiply(g, a),
                unpremultiply(b, a),
            )
        } else {
            (r, g, b)
        };

        if a == 0 {
            rgba.extend_from_slice(&[0, 0, 0, 0]);
        } else {
            rgba.extend_from_slice(&[r, g, b, a]);
        }
    }

    rgba
}

fn unpremultiply(channel: u8, alpha: u8) -> u8 {
    if alpha == 0 {
        return 0;
    }
    ((u32::from(channel) * 255 + u32::from(alpha) / 2) / u32::from(alpha)).min(255) as u8
}

// ---------------------------------------------------------------- loader

struct Request {
    pid: u32,
    size: u32,
}

struct Loaded {
    pid: u32,
    /// The executable the pid resolved to, if it could be read.
    path: Option<String>,
    /// Pixels, the first time a given path is extracted. Later sessions of the
    /// same program come back with only the path, which is all the cache needs.
    pixels: Option<IconPixels>,
}

enum Slot {
    Pending,
    Path(String),
    Missing,
}

/// Owns the icon worker and the textures it produced, for one overlay window.
pub(crate) struct IconLoader {
    requests: Sender<Request>,
    results: Receiver<Loaded>,
    by_pid: HashMap<u32, Slot>,
    textures: HashMap<String, egui::TextureHandle>,
    /// Edge length in physical pixels the textures were extracted at. A change
    /// of display scale starts the cache over at the new size.
    size: u32,
}

impl IconLoader {
    /// Starts the worker. `waker` is how a finished extraction asks the
    /// overlay to repaint; the worker never holds the drawing context itself.
    pub(crate) fn new(waker: Waker) -> Self {
        let (request_tx, request_rx) = crossbeam_channel::unbounded::<Request>();
        let (result_tx, result_rx) = crossbeam_channel::unbounded::<Loaded>();

        let spawned = std::thread::Builder::new()
            .name("resonance-icons".into())
            .spawn(move || worker(request_rx, result_tx, waker));
        if spawned.is_err() {
            tracing::warn!("could not start the icon worker; rows will show initials");
        }

        Self {
            requests: request_tx,
            results: result_rx,
            by_pid: HashMap::new(),
            textures: HashMap::new(),
            size: 0,
        }
    }

    /// Folds in whatever the worker finished since the last frame.
    pub(crate) fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(loaded) = self.results.try_recv() {
            let slot = match (&loaded.path, &loaded.pixels) {
                (Some(path), Some(pixels)) => {
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [pixels.width as usize, pixels.height as usize],
                        &pixels.rgba,
                    );
                    let texture = ctx.load_texture(
                        format!("app-icon:{path}"),
                        image,
                        egui::TextureOptions::LINEAR,
                    );
                    self.textures.insert(path.clone(), texture);
                    Slot::Path(path.clone())
                }
                (Some(path), None) => Slot::Path(path.clone()),
                (None, _) => Slot::Missing,
            };
            self.by_pid.insert(loaded.pid, slot);
        }
    }

    /// The icon for a session's process, asking for it if it has not been
    /// asked for yet. `None` means "draw the initial tile", either for now or
    /// for good.
    pub(crate) fn icon(
        &mut self,
        pid: u32,
        pixels_per_point: f32,
        points: f32,
    ) -> Option<egui::TextureId> {
        // The system sounds session reports pid 0, which has no image.
        if pid == 0 {
            return None;
        }

        let size = (points * pixels_per_point).round().clamp(16.0, 256.0) as u32;
        if size != self.size {
            self.size = size;
            self.by_pid.clear();
            self.textures.clear();
        }

        match self.by_pid.get(&pid) {
            Some(Slot::Path(path)) => self.textures.get(path).map(egui::TextureHandle::id),
            Some(Slot::Pending | Slot::Missing) => None,
            None => {
                self.by_pid.insert(pid, Slot::Pending);
                if self.requests.send(Request { pid, size }).is_err() {
                    self.by_pid.insert(pid, Slot::Missing);
                }
                None
            }
        }
    }
}

/// Runs until the loader is dropped, which disconnects `requests`.
fn worker(requests: Receiver<Request>, results: Sender<Loaded>, waker: Waker) {
    let _com = platform::ComApartment::enter();
    let mut extracted: HashSet<String> = HashSet::new();

    for Request { pid, size } in requests.iter() {
        let identity = platform::process_identity(pid);

        let loaded = match identity {
            None => Loaded {
                pid,
                path: None,
                pixels: None,
            },
            Some(identity) if extracted.contains(&identity.path) => Loaded {
                pid,
                path: Some(identity.path),
                pixels: None,
            },
            Some(identity) => match platform::extract(&identity, size) {
                Some(pixels) => {
                    extracted.insert(identity.path.clone());
                    Loaded {
                        pid,
                        path: Some(identity.path),
                        pixels: Some(pixels),
                    }
                }
                None => Loaded {
                    pid,
                    path: None,
                    pixels: None,
                },
            },
        };

        if results.send(loaded).is_err() {
            break;
        }
        wake(&waker);
    }
}

// -------------------------------------------------------------- platform

mod platform {
    use windows::core::{HSTRING, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, SIZE};
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
    };
    use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_ICONONLY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyIcon, GetIconInfo, PrivateExtractIconsW, HICON, ICONINFO,
    };

    use super::{bgra_to_rgba, AlphaSource, IconPixels};

    /// Holds a single-threaded COM apartment for the worker's lifetime; the
    /// shell's image factory expects one.
    pub(super) struct ComApartment(bool);

    impl ComApartment {
        pub(super) fn enter() -> Self {
            // SAFETY: Called once at the top of the worker thread, before any
            // COM object is created on it; balanced by the drop below.
            let entered = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
            Self(entered)
        }
    }

    impl Drop for ComApartment {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: Balances the successful CoInitializeEx above, on the
                // same thread, after every COM object it created is released.
                unsafe { CoUninitialize() };
            }
        }
    }

    /// What a running process is, as far as finding its icon goes.
    pub(super) struct Identity {
        pub(super) path: String,
        /// Set for a packaged application; its logo lives in the shell's
        /// application folder rather than in the executable.
        pub(super) app_user_model_id: Option<String>,
    }

    struct ProcessHandle(HANDLE);

    impl Drop for ProcessHandle {
        fn drop(&mut self) {
            // SAFETY: The handle was returned by OpenProcess and is closed
            // exactly once, here.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    pub(super) fn process_identity(pid: u32) -> Option<Identity> {
        // SAFETY: Opening with the least access that can read an image name;
        // the handle is owned by the guard below and closed on every path.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
        let handle = ProcessHandle(handle);

        let mut buffer = vec![0u16; 1024];
        let mut length = buffer.len() as u32;
        // SAFETY: `buffer` is writable for `length` UTF-16 units, and the call
        // updates `length` to what it wrote.
        unsafe {
            QueryFullProcessImageNameW(
                handle.0,
                PROCESS_NAME_WIN32,
                PWSTR(buffer.as_mut_ptr()),
                &mut length,
            )
        }
        .ok()?;
        let path = String::from_utf16_lossy(&buffer[..length as usize]);

        let mut id = vec![0u16; 256];
        let mut id_length = id.len() as u32;
        // SAFETY: `id` is writable for `id_length` units, including the
        // terminator, which is what the length counts.
        let status = unsafe {
            GetApplicationUserModelId(handle.0, &mut id_length, Some(PWSTR(id.as_mut_ptr())))
        };
        let app_user_model_id = (status == ERROR_SUCCESS && id_length > 1)
            .then(|| String::from_utf16_lossy(&id[..id_length as usize - 1]));

        Some(Identity {
            path,
            app_user_model_id,
        })
    }

    pub(super) fn extract(identity: &Identity, size: u32) -> Option<IconPixels> {
        if let Some(id) = &identity.app_user_model_id {
            if let Some(pixels) = shell_image(&format!("shell:AppsFolder\\{id}"), size) {
                return Some(pixels);
            }
        }

        executable_icon(&identity.path, size).or_else(|| shell_image(&identity.path, size))
    }

    /// The icon embedded in an executable, at exactly `size` pixels.
    fn executable_icon(path: &str, size: u32) -> Option<IconPixels> {
        let mut name = [0u16; 260];
        let wide: Vec<u16> = path.encode_utf16().collect();
        if wide.len() >= name.len() {
            return None;
        }
        name[..wide.len()].copy_from_slice(&wide);

        let mut icons = [HICON::default()];
        // SAFETY: `name` is a null-terminated path in a buffer of the size the
        // binding requires, and `icons` has room for the one icon asked for.
        let count = unsafe {
            PrivateExtractIconsW(
                &name,
                0,
                size as i32,
                size as i32,
                Some(&mut icons),
                None,
                0,
            )
        };
        if count == 0 || count == u32::MAX || icons[0].is_invalid() {
            return None;
        }

        let pixels = icon_pixels(icons[0]);
        // SAFETY: The icon was created by the call above for this thread and
        // is destroyed exactly once.
        let _ = unsafe { DestroyIcon(icons[0]) };
        pixels
    }

    /// The shell's picture of an item: a packaged application's logo through
    /// its application folder entry, or a file's icon.
    fn shell_image(parsing_name: &str, size: u32) -> Option<IconPixels> {
        let name = HSTRING::from(parsing_name);
        // SAFETY: `name` outlives the call; no bind context is passed.
        let factory: IShellItemImageFactory =
            unsafe { SHCreateItemFromParsingName(&name, None) }.ok()?;

        let requested = SIZE {
            cx: size as i32,
            cy: size as i32,
        };
        // SAFETY: The factory is live on this thread's apartment; the bitmap
        // it returns is ours and deleted below.
        let bitmap = unsafe { factory.GetImage(requested, SIIGBF_ICONONLY) }.ok()?;
        let pixels = bitmap_pixels(bitmap, None, AlphaSource::Premultiplied);
        delete_bitmap(bitmap);
        pixels
    }

    /// Converts an icon handle into pixels. The caller still owns `icon`.
    pub(super) fn icon_pixels(icon: HICON) -> Option<IconPixels> {
        let mut info = ICONINFO::default();
        // SAFETY: `info` is a live ICONINFO; on success the two bitmaps it
        // receives are ours and both deleted below.
        unsafe { GetIconInfo(icon, &mut info) }.ok()?;

        // A monochrome icon has no colour bitmap at all (its mask holds both
        // halves); there is nothing worth showing in that case.
        let pixels = if info.hbmColor.is_invalid() {
            None
        } else {
            bitmap_pixels(info.hbmColor, Some(info.hbmMask), AlphaSource::Straight)
        };

        delete_bitmap(info.hbmColor);
        delete_bitmap(info.hbmMask);
        pixels
    }

    fn delete_bitmap(bitmap: HBITMAP) {
        if !bitmap.is_invalid() {
            // SAFETY: The bitmap belongs to us and is not selected into any
            // device context.
            let _ = unsafe { DeleteObject(HGDIOBJ::from(bitmap)) };
        }
    }

    fn bitmap_size(bitmap: HBITMAP) -> Option<(u32, u32)> {
        let mut info = BITMAP::default();
        // SAFETY: `info` is a live BITMAP and its exact size is passed.
        let written = unsafe {
            GetObjectW(
                HGDIOBJ::from(bitmap),
                std::mem::size_of::<BITMAP>() as i32,
                Some(std::ptr::from_mut(&mut info).cast()),
            )
        };
        (written != 0 && info.bmWidth > 0 && info.bmHeight != 0)
            .then(|| (info.bmWidth as u32, info.bmHeight.unsigned_abs()))
    }

    /// Reads a bitmap back as top-down 32-bit BGRA rows.
    fn read_bgra(bitmap: HBITMAP, width: u32, height: u32) -> Option<Vec<u8>> {
        // SAFETY: A memory DC compatible with the screen, deleted below.
        let dc = unsafe { CreateCompatibleDC(None) };
        if dc.is_invalid() {
            return None;
        }

        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Negative: rows top down.
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bgra = vec![0u8; (width * height * 4) as usize];

        // SAFETY: `bgra` holds exactly `height` rows of `width` 32-bit pixels,
        // which is what `info` asks for; the bitmap is not selected anywhere.
        let lines = unsafe {
            GetDIBits(
                dc,
                bitmap,
                0,
                height,
                Some(bgra.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS,
            )
        };

        // SAFETY: Deleting the DC created above.
        let _ = unsafe { DeleteDC(dc) };

        (lines == height as i32).then_some(bgra)
    }

    pub(super) fn bitmap_pixels(
        colour: HBITMAP,
        mask: Option<HBITMAP>,
        alpha: AlphaSource,
    ) -> Option<IconPixels> {
        let (width, height) = bitmap_size(colour)?;
        let bgra = read_bgra(colour, width, height)?;

        // The mask is only read when it can matter: a colour bitmap without
        // any alpha.
        let needs_mask = !bgra.as_chunks::<4>().0.iter().any(|px| px[3] != 0);
        let mask = match mask {
            Some(mask) if needs_mask && !mask.is_invalid() => read_bgra(mask, width, height),
            _ => None,
        };

        Some(IconPixels {
            width,
            height,
            rgba: bgra_to_rgba(&bgra, mask.as_deref(), alpha),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn straight_alpha_only_swaps_the_channel_order() {
        // One half-transparent orange pixel, stored blue first.
        let rgba = bgra_to_rgba(&[0x10, 0x80, 0xF0, 0x80], None, AlphaSource::Straight);
        assert_eq!(rgba, vec![0xF0, 0x80, 0x10, 0x80]);
    }

    #[test]
    fn premultiplied_colours_are_restored_to_straight() {
        // White at half alpha is stored premultiplied as mid grey.
        let rgba = bgra_to_rgba(&[0x80, 0x80, 0x80, 0x80], None, AlphaSource::Premultiplied);
        assert_eq!(rgba, vec![0xFF, 0xFF, 0xFF, 0x80]);
    }

    #[test]
    fn a_legacy_icon_takes_its_shape_from_the_mask() {
        // Two opaque-looking pixels with no alpha at all; the mask says the
        // first is shape (black) and the second is background (white).
        let colour = [0x00, 0x00, 0xFF, 0x00, 0x00, 0xFF, 0x00, 0x00];
        let mask = [0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x00];
        let rgba = bgra_to_rgba(&colour, Some(&mask), AlphaSource::Straight);
        assert_eq!(rgba, vec![0xFF, 0x00, 0x00, 0xFF, 0x00, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn the_mask_is_ignored_when_the_colour_has_alpha() {
        let colour = [0x00, 0x00, 0xFF, 0xFF, 0x00, 0xFF, 0x00, 0x40];
        let mask = [0xFF; 8];
        let rgba = bgra_to_rgba(&colour, Some(&mask), AlphaSource::Straight);
        assert_eq!(rgba, vec![0xFF, 0x00, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0x40]);
    }

    #[test]
    fn fully_transparent_pixels_carry_no_colour() {
        let rgba = bgra_to_rgba(
            &[0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00],
            None,
            AlphaSource::Straight,
        );
        assert_eq!(&rgba[4..], &[0, 0, 0, 0]);
    }

    /// Builds a real icon handle from known pixels and reads it back through
    /// the same GDI path the worker uses.
    #[test]
    fn an_icon_handle_round_trips_to_rgba() {
        use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject, HGDIOBJ};
        use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, DestroyIcon, ICONINFO};

        // 2x2, top-down BGRA: opaque red, half green, transparent, opaque blue.
        let colour: [u8; 16] = [
            0x00, 0x00, 0xFF, 0xFF, //
            0x00, 0xFF, 0x00, 0x80, //
            0x00, 0x00, 0x00, 0x00, //
            0xFF, 0x00, 0x00, 0xFF, //
        ];
        // A 1-bit mask, rows padded to 16 bits, all zero (no AND bits).
        let mask: [u8; 4] = [0; 4];

        // SAFETY: Both buffers outlive the calls that read them; every handle
        // created here is destroyed before the test ends.
        unsafe {
            let colour_bitmap = CreateBitmap(2, 2, 1, 32, Some(colour.as_ptr().cast()));
            let mask_bitmap = CreateBitmap(2, 2, 1, 1, Some(mask.as_ptr().cast()));
            assert!(!colour_bitmap.is_invalid() && !mask_bitmap.is_invalid());

            let info = ICONINFO {
                fIcon: true.into(),
                xHotspot: 0,
                yHotspot: 0,
                hbmMask: mask_bitmap,
                hbmColor: colour_bitmap,
            };
            let icon = CreateIconIndirect(&info).expect("icon");
            let _ = DeleteObject(HGDIOBJ::from(colour_bitmap));
            let _ = DeleteObject(HGDIOBJ::from(mask_bitmap));

            let pixels = platform::icon_pixels(icon).expect("pixels");
            let _ = DestroyIcon(icon);

            assert_eq!((pixels.width, pixels.height), (2, 2));
            assert_eq!(&pixels.rgba[0..4], &[0xFF, 0x00, 0x00, 0xFF]);
            assert_eq!(&pixels.rgba[4..8], &[0x00, 0xFF, 0x00, 0x80]);
            assert_eq!(&pixels.rgba[8..12], &[0, 0, 0, 0]);
            assert_eq!(&pixels.rgba[12..16], &[0x00, 0x00, 0xFF, 0xFF]);
        }
    }
}
