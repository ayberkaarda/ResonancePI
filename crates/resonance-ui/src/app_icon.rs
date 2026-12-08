//! Application icons for the overlay's rows.
//!
//! Each row shows the icon of the program that owns the session: the shell's
//! own logo for a packaged (Store) application, the executable's embedded
//! icon otherwise. The lookup touches the process table, the shell and GDI,
//! any of which can take a noticeable moment, so it never runs on the thread
//! that draws: an [`IconLoader`] hands process ids to the process's single
//! icon worker thread and turns whatever comes back into textures on the next
//! frame. Until then — and for good when nothing can
//! be extracted (a protected or elevated process) — the row shows its initial
//! tile instead.
//!
//! Textures are cached by executable path (or package identity), so several
//! sessions of one program share one texture. The cache belongs to the
//! overlay window and is dropped with it, and while the window is open the
//! textures of programs whose sessions have ended are released, so the
//! memory held stays bounded by what the panel can currently show.
//!
//! Every GDI and icon handle created here is released on the path that
//! created it; nothing crosses the thread boundary except plain pixels.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crossbeam_channel::{Receiver, Sender, TrySendError};
use resonance_core::messages::SessionInstanceId;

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

/// The edge length of the largest image an icon group directory lists, as
/// an executable's `RT_GROUP_ICON` resource holds it: a six-byte header whose
/// last field is the entry count, then fourteen bytes per image starting with
/// its width and height, where 0 stands for 256.
fn largest_in_group(directory: &[u8]) -> Option<u32> {
    let count = u16::from_le_bytes([*directory.get(4)?, *directory.get(5)?]);
    (0..usize::from(count))
        .filter_map(|index| directory.get(6 + index * 14..6 + index * 14 + 2))
        .map(|edge| {
            let side = |byte: u8| if byte == 0 { 256 } else { u32::from(byte) };
            side(edge[0]).max(side(edge[1]))
        })
        .max()
}

/// The edge length to extract an executable's icon at for a row `size`
/// pixels wide, given the largest image the file holds.
///
/// Asked for a size the file does not hold, Windows stretches the nearest
/// image itself and averages the colours of edge pixels with the transparent
/// black around them, which leaves a dark rim on a light background. So the
/// largest image is taken as it is and [`scale_down`] does the shrinking.
/// When even that image is smaller than the row, it is still taken as it is
/// and the panel stretches the texture: egui samples it with premultiplied
/// alpha, which is as sharp as Windows' stretch and leaves no rim. Only when
/// the file's images cannot be read is Windows asked for `size` itself.
fn extract_size(size: u32, largest: Option<u32>) -> u32 {
    largest.unwrap_or(size)
}

/// The light an sRGB byte stands for, from 0 to 1, read from a table built
/// once.
fn srgb_to_linear(value: u8) -> f32 {
    static TABLE: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        std::array::from_fn(|index| {
            let c = index as f64 / 255.0;
            let linear = if c <= 0.040_45 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            };
            linear as f32
        })
    })[usize::from(value)]
}

/// The sRGB byte for an amount of light from 0 to 1. It runs once per
/// channel of each scaled pixel, a few thousand times per icon, so it is
/// computed rather than tabled.
fn linear_to_srgb(linear: f32) -> u8 {
    let linear = f64::from(linear.clamp(0.0, 1.0));
    let c = if linear <= 0.003_130_8 {
        linear * 12.92
    } else {
        1.055 * linear.powf(1.0 / 2.4) - 0.055
    };
    (c * 255.0).round().clamp(0.0, 255.0) as u8
}

/// `pixels` scaled down to `size` square: each target pixel the average of
/// the source area it covers, in linear light and weighted by alpha, so that
/// thin strokes keep their weight and transparent pixels lend an edge none
/// of their colour. An image no larger than `size` is
/// returned as it is; the larger one is dropped once scaled.
pub(crate) fn scale_down(pixels: IconPixels, size: u32) -> IconPixels {
    // How much of each source index along an axis of `from` pixels falls
    // into each of `to` target pixels.
    fn weights(from: u32, to: u32) -> Vec<Vec<(usize, f64)>> {
        let step = f64::from(from) / f64::from(to);
        (0..to)
            .map(|target| {
                let (start, end) = (f64::from(target) * step, f64::from(target + 1) * step);
                (start.floor() as usize..(end.ceil() as usize).min(from as usize))
                    .map(|source| {
                        let lo = start.max(source as f64);
                        let hi = end.min(source as f64 + 1.0);
                        (source, (hi - lo).max(0.0))
                    })
                    .collect()
            })
            .collect()
    }

    if pixels.width <= size && pixels.height <= size {
        return pixels;
    }

    let (columns, rows) = (weights(pixels.width, size), weights(pixels.height, size));
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for row in &rows {
        for column in &columns {
            let mut sum = [0.0f64; 4];
            let mut area = 0.0;
            for &(y, wy) in row {
                for &(x, wx) in column {
                    let at = (y * pixels.width as usize + x) * 4;
                    let px = &pixels.rgba[at..at + 4];
                    let weight = wx * wy;
                    let alpha = f64::from(px[3]) * weight;
                    for (channel, value) in sum.iter_mut().zip(&px[..3]) {
                        *channel += f64::from(srgb_to_linear(*value)) * alpha;
                    }
                    sum[3] += alpha;
                    area += weight;
                }
            }
            if sum[3] <= 0.0 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            let straight = |channel: f64| linear_to_srgb((channel / sum[3]) as f32);
            rgba.extend_from_slice(&[
                straight(sum[0]),
                straight(sum[1]),
                straight(sum[2]),
                (sum[3] / area).round().clamp(0.0, 255.0) as u8,
            ]);
        }
    }
    IconPixels {
        width: size,
        height: size,
        rgba,
    }
}

// ---------------------------------------------------------------- loader

/// The cache key for an application's icon: the package identity for a
/// packaged application — one executable can serve several packages, each
/// with its own logo — and the lower-cased executable path otherwise.
fn cache_key(path: &str, app_user_model_id: Option<&str>) -> String {
    match app_user_model_id {
        Some(id) => format!("app:{id}"),
        None => format!("exe:{}", path.to_lowercase()),
    }
}

/// The key for an extraction at one pixel size.
fn sized_key(key: &str, size: u32) -> String {
    format!("{size}:{key}")
}

/// The edge length in physical pixels an icon drawn `points` wide is
/// extracted at.
pub(crate) fn pixel_size(points: f32, pixels_per_point: f32) -> u32 {
    (points * pixels_per_point).round().clamp(16.0, 256.0) as u32
}

/// One audio session the loader is asked about: its process id, used for the
/// lookup, and its session instance id, which is what identifies it. A pid
/// that Windows hands to another program comes with a new session, so it is
/// looked up afresh whatever that program is called.
type Session = (u32, SessionInstanceId);

/// How many requests may wait for the worker. While a stalled shell icon
/// provider holds it up, further requests are not queued behind it but asked
/// again on a later frame, so reopening the panel cannot pile them up.
const QUEUE_LIMIT: usize = 64;

struct Request {
    session: Session,
    size: u32,
    reply: Sender<Loaded>,
    waker: Waker,
    /// Cleared when the loader that asked is dropped, so a closed panel's
    /// queued requests are skipped instead of extracted.
    alive: Arc<AtomicBool>,
    /// Sized keys the asking loader holds a texture for, so the worker can
    /// skip extracting them again. Only the loader writes it.
    known: Arc<Mutex<HashSet<String>>>,
}

struct Loaded {
    session: Session,
    size: u32,
    /// What the session resolved to, if it could be read.
    key: Option<String>,
    /// Pixels, unless the loader already held a texture for the key.
    pixels: Option<IconPixels>,
}

enum Slot {
    Pending,
    Key(String),
    Missing,
}

/// The queue of the one icon worker of the process, once it runs.
static WORKER: Mutex<Option<Sender<Request>>> = Mutex::new(None);

/// The one icon worker of the process, started on first use.
///
/// One thread serves every overlay window in turn: a shell icon provider that
/// stalls can hold up icons, but it cannot make each reopened panel start
/// another thread behind it. A failed start is not remembered, so a later
/// request tries again.
fn worker() -> Option<Sender<Request>> {
    ensure_worker(&WORKER, || {
        let (request_tx, request_rx) = crossbeam_channel::bounded::<Request>(QUEUE_LIMIT);
        std::thread::Builder::new()
            .name("resonance-icons".into())
            .spawn(move || run_worker(request_rx))
            .map_err(|_| tracing::warn!("could not start the icon worker; rows show initials"))
            .ok()
            .map(|_| request_tx)
    })
}

/// The sender in `slot`, starting a worker with `start` when there is none.
fn ensure_worker(
    slot: &Mutex<Option<Sender<Request>>>,
    start: impl FnOnce() -> Option<Sender<Request>>,
) -> Option<Sender<Request>> {
    let mut slot = crate::app::lock(slot);
    if slot.is_none() {
        *slot = start();
    }
    slot.clone()
}

/// Forgets the worker, so the next request starts a new one. Its queue is
/// only ever disconnected if it has ended.
fn forget_worker() {
    *crate::app::lock(&WORKER) = None;
}

/// Asks for icons and holds the textures they became, for one overlay window.
pub(crate) struct IconLoader {
    reply_tx: Sender<Loaded>,
    results: Receiver<Loaded>,
    waker: Waker,
    alive: Arc<AtomicBool>,
    known: Arc<Mutex<HashSet<String>>>,
    sessions: HashMap<Session, Slot>,
    textures: HashMap<String, egui::TextureHandle>,
    /// Edge length in physical pixels the textures were extracted at. A change
    /// of display scale starts the cache over at the new size.
    size: u32,
    /// Snapshot revision the cache was last trimmed against; the set of live
    /// sessions only changes with a new snapshot.
    trimmed_revision: Option<u64>,
    /// Set once a preview holds icons of its own: the loader then never asks
    /// the worker, which would look up whatever real process has a sample's
    /// pid, and a panel asking for another size is an error in the preview.
    #[cfg(test)]
    held_only: bool,
}

impl IconLoader {
    /// `waker` is how a finished extraction asks the overlay to repaint; the
    /// worker never holds the drawing context itself.
    pub(crate) fn new(waker: Waker) -> Self {
        let (reply_tx, results) = crossbeam_channel::unbounded::<Loaded>();
        Self {
            reply_tx,
            results,
            waker,
            alive: Arc::new(AtomicBool::new(true)),
            known: Arc::new(Mutex::new(HashSet::new())),
            sessions: HashMap::new(),
            textures: HashMap::new(),
            size: 0,
            trimmed_revision: None,
            #[cfg(test)]
            held_only: false,
        }
    }

    /// The snapshot revision the cache was last trimmed against.
    pub(crate) fn trimmed_revision(&self) -> Option<u64> {
        self.trimmed_revision
    }

    /// Folds in whatever the worker finished since the last frame.
    pub(crate) fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(loaded) = self.results.try_recv() {
            self.accept(ctx, loaded);
        }
    }

    fn accept(&mut self, ctx: &egui::Context, loaded: Loaded) {
        // Extracted at a size this window no longer draws at; the session is
        // asked for again at the current one.
        if loaded.size != self.size {
            return;
        }
        // The session ended while its icon was being extracted. Nothing is
        // recorded for it, so a later session of the same program extracts
        // the icon again rather than being told it is already held.
        if !self.sessions.contains_key(&loaded.session) {
            return;
        }

        match (loaded.key, loaded.pixels) {
            (Some(key), Some(pixels)) => {
                let image = egui::ColorImage::from_rgba_unmultiplied(
                    [pixels.width as usize, pixels.height as usize],
                    &pixels.rgba,
                );
                let texture = ctx.load_texture(
                    format!("app-icon:{key}"),
                    image,
                    egui::TextureOptions::LINEAR,
                );
                self.textures.insert(key.clone(), texture);
                crate::app::lock(&self.known).insert(sized_key(&key, self.size));
                self.sessions.insert(loaded.session, Slot::Key(key));
            }
            // Another session of the same program brought the icon.
            (Some(key), None) if self.textures.contains_key(&key) => {
                self.sessions.insert(loaded.session, Slot::Key(key));
            }
            // Answered "already held", but the texture went in the meantime:
            // forget both, so the next frame extracts it again.
            (Some(key), None) => {
                crate::app::lock(&self.known).remove(&sized_key(&key, self.size));
                self.sessions.remove(&loaded.session);
            }
            (None, _) => {
                self.sessions.insert(loaded.session, Slot::Missing);
            }
        }
    }

    /// Drops everything that belongs to sessions no longer live, so the
    /// textures held stay bounded by what the panel can currently show.
    ///
    /// The live set only changes with a new snapshot, so this does nothing
    /// for a revision it has already trimmed against.
    pub(crate) fn retain<'a>(
        &mut self,
        revision: u64,
        live: impl IntoIterator<Item = (u32, &'a SessionInstanceId)>,
    ) {
        if self.trimmed_revision == Some(revision) {
            return;
        }
        self.trimmed_revision = Some(revision);

        let live: HashSet<(u32, &SessionInstanceId)> = live.into_iter().collect();
        self.sessions
            .retain(|(pid, instance), _| live.contains(&(*pid, instance)));

        let used: HashSet<&String> = self
            .sessions
            .values()
            .filter_map(|slot| match slot {
                Slot::Key(key) => Some(key),
                Slot::Pending | Slot::Missing => None,
            })
            .collect();
        let dropped: Vec<String> = self
            .textures
            .keys()
            .filter(|key| !used.contains(key))
            .cloned()
            .collect();

        let mut known = crate::app::lock(&self.known);
        for key in dropped {
            self.textures.remove(&key);
            known.remove(&sized_key(&key, self.size));
        }
    }

    /// Starts the cache over when icons are wanted at a new pixel size.
    fn resize(&mut self, size: u32) {
        if size != self.size {
            self.size = size;
            self.sessions.clear();
            self.textures.clear();
            crate::app::lock(&self.known).clear();
        }
    }

    /// The icon for a session's process, asking for it if it has not been
    /// asked for yet. `None` means "draw the initial tile", either for now or
    /// for good.
    pub(crate) fn icon(
        &mut self,
        pid: u32,
        instance: &SessionInstanceId,
        pixels_per_point: f32,
        points: f32,
    ) -> Option<egui::TextureId> {
        // The system sounds session reports pid 0, which has no image.
        if pid == 0 {
            return None;
        }

        let size = pixel_size(points, pixels_per_point);
        #[cfg(test)]
        if self.held_only {
            assert_eq!(
                size, self.size,
                "icons are held at {} pixels, but the panel asks for {size}",
                self.size
            );
        }
        self.resize(size);

        let session = (pid, instance.clone());
        match self.sessions.get(&session) {
            Some(Slot::Key(key)) => self.textures.get(key).map(egui::TextureHandle::id),
            Some(Slot::Pending | Slot::Missing) => None,
            None => {
                #[cfg(test)]
                if self.held_only {
                    return None;
                }
                let Some(worker) = worker() else {
                    self.sessions.insert(session, Slot::Missing);
                    return None;
                };
                let request = Request {
                    session: session.clone(),
                    size,
                    reply: self.reply_tx.clone(),
                    waker: self.waker.clone(),
                    alive: Arc::clone(&self.alive),
                    known: Arc::clone(&self.known),
                };
                match worker.try_send(request) {
                    Ok(()) => {
                        self.sessions.insert(session, Slot::Pending);
                    }
                    // The worker is busy; nothing is recorded, so a later
                    // frame asks again.
                    Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => forget_worker(),
                }
                None
            }
        }
    }
}

#[cfg(test)]
impl IconLoader {
    /// Holds `pixels` as the icon of a session, extracted for `path` at `size`
    /// pixels, as if the worker had brought it; without pixels the session is
    /// recorded as having none and keeps its initial tile. From then on the
    /// loader never asks the worker for anything.
    pub(crate) fn hold(
        &mut self,
        ctx: &egui::Context,
        session: (u32, SessionInstanceId),
        path: &str,
        size: u32,
        pixels: Option<IconPixels>,
    ) {
        self.held_only = true;
        self.resize(size);
        let Some(pixels) = pixels else {
            self.sessions.insert(session, Slot::Missing);
            return;
        };
        self.sessions.insert(session.clone(), Slot::Pending);
        self.accept(
            ctx,
            Loaded {
                session,
                size,
                key: Some(cache_key(path, None)),
                pixels: Some(pixels),
            },
        );
    }
}

/// Where a program's icon is read from: an executable, or a packaged
/// application's identity.
#[cfg(test)]
pub(crate) enum Install {
    Executable(String),
    Packaged(&'static str),
}

/// The icon of an installed program at `size` pixels, extracted on the
/// calling thread the way the worker extracts a running program's. A
/// packaged application is only looked for by its identity, so one that is
/// not installed yields nothing rather than some other item's picture.
#[cfg(test)]
pub(crate) fn installed_icon(install: &Install, size: u32) -> Option<IconPixels> {
    let _com = platform::ComApartment::enter();
    match install {
        Install::Executable(path) => platform::extract(
            &platform::Identity {
                path: path.clone(),
                app_user_model_id: None,
            },
            size,
        ),
        Install::Packaged(id) => platform::shell_image(&format!("shell:AppsFolder\\{id}"), size),
    }
}

impl Drop for IconLoader {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
    }
}

/// Serves requests until its queue is dropped, one at a time.
fn run_worker(requests: Receiver<Request>) {
    let _com = platform::ComApartment::enter();

    for request in requests.iter() {
        if !request.alive.load(Ordering::Relaxed) {
            continue;
        }

        let Request {
            session,
            size,
            reply,
            waker,
            known,
            ..
        } = request;

        let identity = platform::process_identity(session.0);
        let mut loaded = Loaded {
            session,
            size,
            key: None,
            pixels: None,
        };

        if let Some(identity) = identity {
            let key = cache_key(&identity.path, identity.app_user_model_id.as_deref());
            let held = crate::app::lock(&known).contains(&sized_key(&key, size));
            if held {
                loaded.key = Some(key);
            } else if let Some(pixels) = platform::extract(&identity, size) {
                loaded.key = Some(key);
                loaded.pixels = Some(pixels);
            }
        }

        // A loader that has gone away simply does not receive it.
        if reply.send(loaded).is_ok() {
            wake(&waker);
        }
    }
}

// -------------------------------------------------------------- platform

mod platform {
    use windows::core::{BOOL, HSTRING, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, FreeLibrary, ERROR_SUCCESS, HANDLE, HMODULE, SIZE,
    };
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
    };
    use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::LibraryLoader::{
        EnumResourceNamesW, FindResourceW, LoadLibraryExW, LoadResource, LockResource,
        SizeofResource, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyIcon, GetIconInfo, PrivateExtractIconsW, HICON, ICONINFO, RT_GROUP_ICON,
    };

    use super::{
        bgra_to_rgba, extract_size, largest_in_group, scale_down, AlphaSource, IconPixels,
    };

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

    /// The icon embedded in an executable, at exactly `size` pixels: its
    /// largest image, scaled down here rather than by Windows.
    fn executable_icon(path: &str, size: u32) -> Option<IconPixels> {
        let extract = extract_size(size, largest_icon(path));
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
                extract as i32,
                extract as i32,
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
        pixels.map(|pixels| scale_down(pixels, size))
    }

    struct Module(HMODULE);

    impl Drop for Module {
        fn drop(&mut self) {
            // SAFETY: The module was loaded by LoadLibraryExW and is freed
            // exactly once, here.
            let _ = unsafe { FreeLibrary(self.0) };
        }
    }

    /// The edge length of the largest image in an executable's first icon
    /// group, the one PrivateExtractIconsW takes as index 0.
    fn largest_icon(path: &str) -> Option<u32> {
        let name = HSTRING::from(path);
        // SAFETY: Loaded as data only, so none of its code runs; the guard
        // frees it on every path.
        let module = unsafe {
            LoadLibraryExW(
                &name,
                None,
                LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE,
            )
        }
        .ok()?;
        let module = Module(module);

        let mut largest: Option<u32> = None;
        // SAFETY: The callback only runs during this call, while `largest`
        // is alive, and is the only code that reads the pointer passed.
        let _ = unsafe {
            EnumResourceNamesW(
                Some(module.0),
                RT_GROUP_ICON,
                Some(first_group),
                std::ptr::from_mut(&mut largest) as isize,
            )
        };
        largest
    }

    /// Reads the first icon group and stops the enumeration.
    unsafe extern "system" fn first_group(
        module: HMODULE,
        kind: PCWSTR,
        name: PCWSTR,
        largest: isize,
    ) -> BOOL {
        // SAFETY: `name` and `kind` are valid for this callback; the resource
        // data stays mapped while the module is loaded, and is read only
        // within its reported size.
        let found = unsafe {
            let resource = FindResourceW(Some(module), name, kind);
            if resource.is_invalid() {
                None
            } else {
                let size = SizeofResource(Some(module), resource) as usize;
                LoadResource(Some(module), resource)
                    .ok()
                    .map(|data| LockResource(data).cast::<u8>())
                    .filter(|data| !data.is_null())
                    .and_then(|data| largest_in_group(std::slice::from_raw_parts(data, size)))
            }
        };
        // SAFETY: `largest` is the pointer `largest_icon` passed, to its own
        // live local.
        unsafe { *(largest as *mut Option<u32>) = found };
        false.into()
    }

    /// The shell's picture of an item: a packaged application's logo through
    /// its application folder entry, or a file's icon.
    ///
    /// The shell is allowed to return a larger image than asked for, which
    /// it does rather than stretch one with GDI, and [`scale_down`] shrinks
    /// it the way an executable's icon is shrunk.
    pub(super) fn shell_image(parsing_name: &str, size: u32) -> Option<IconPixels> {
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
        let bitmap =
            unsafe { factory.GetImage(requested, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK) }.ok()?;
        let pixels = bitmap_pixels(bitmap, None, AlphaSource::Premultiplied);
        delete_bitmap(bitmap);
        pixels.map(|pixels| scale_down(pixels, size))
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

    #[test]
    fn scaling_down_keeps_transparent_black_out_of_the_edges() {
        let green = [0x20, 0xD0, 0x60];
        let px = |alpha: u8| [green[0], green[1], green[2], alpha];
        let clear = [0u8; 4];

        // Opaque green beside a half-transparent green edge, over a row of
        // nothing: the average keeps the edge's own colour, not a darker one.
        let source = IconPixels {
            width: 2,
            height: 2,
            rgba: [px(0xFF), px(0x80), clear, clear].concat(),
        };
        assert_eq!(scale_down(source, 1).rgba, px(0x60).to_vec());

        // A half-transparent edge pixel alone among transparent ones only
        // grows more transparent.
        let edge = IconPixels {
            width: 2,
            height: 2,
            rgba: [px(0x80), clear, clear, clear].concat(),
        };
        assert_eq!(scale_down(edge, 1).rgba, px(0x20).to_vec());
    }

    /// An icon group directory listing images of the given edge lengths.
    fn group(sides: &[u8]) -> Vec<u8> {
        let mut directory = vec![0, 0, 1, 0];
        directory.extend_from_slice(&(sides.len() as u16).to_le_bytes());
        for &side in sides {
            directory.extend_from_slice(&[side, side, 0, 0, 1, 0, 32, 0]);
            directory.extend_from_slice(&[0; 6]);
        }
        directory
    }

    #[test]
    fn the_largest_image_of_a_group_is_found() {
        assert_eq!(largest_in_group(&group(&[16, 48, 32])), Some(48));
        // A width of 0 stands for 256.
        assert_eq!(largest_in_group(&group(&[32, 0, 24])), Some(256));
        assert_eq!(largest_in_group(&group(&[])), None);
        // A directory cut short counts only the entries it holds.
        let mut cut = group(&[16, 64]);
        cut.truncate(6 + 14 + 1);
        assert_eq!(largest_in_group(&cut), Some(16));
        assert_eq!(largest_in_group(&[0, 0]), None);
    }

    #[test]
    fn icons_are_extracted_at_the_largest_size_the_file_holds() {
        // A file with a 256 pixel image is shrunk from that image, not by
        // Windows.
        assert_eq!(extract_size(40, Some(256)), 256);
        // A file whose largest image is 48 pixels is never stretched to 256
        // by Windows first, at any row size.
        assert_eq!(extract_size(20, Some(48)), 48);
        assert_eq!(extract_size(64, Some(48)), 48);
        // Nothing readable: Windows is asked for the row's size, as before.
        assert_eq!(extract_size(40, None), 40);
    }

    #[test]
    fn colours_are_averaged_in_linear_light() {
        // Black and white, opaque, in a checkerboard: half the light is a
        // mid grey of about 188 in sRGB, not the 128 a byte average gives.
        let (black, white) = ([0, 0, 0, 0xFF], [0xFF, 0xFF, 0xFF, 0xFF]);
        let checker = IconPixels {
            width: 2,
            height: 2,
            rgba: [black, white, white, black].concat(),
        };
        assert_eq!(scale_down(checker, 1).rgba, vec![188, 188, 188, 0xFF]);

        // Every byte value survives the trip to linear light and back.
        for value in 0..=255u8 {
            assert_eq!(linear_to_srgb(srgb_to_linear(value)), value);
        }
    }

    #[test]
    fn an_icon_already_small_enough_is_not_scaled() {
        let small = IconPixels {
            width: 2,
            height: 2,
            rgba: vec![7; 16],
        };
        assert_eq!(scale_down(small.clone(), 20), small);
    }

    fn pixels() -> IconPixels {
        IconPixels {
            width: 1,
            height: 1,
            rgba: vec![255, 0, 0, 255],
        }
    }

    fn loader_at(size: u32) -> IconLoader {
        let mut loader = IconLoader::new(Arc::new(Mutex::new(None)));
        loader.size = size;
        loader
    }

    fn pending(loader: &mut IconLoader, pid: u32, instance: &str) -> Session {
        let session = (pid, SessionInstanceId::from(instance));
        loader.sessions.insert(session.clone(), Slot::Pending);
        session
    }

    fn loaded(session: &Session, size: u32, key: &str, with_pixels: bool) -> Loaded {
        Loaded {
            session: session.clone(),
            size,
            key: Some(key.to_owned()),
            pixels: with_pixels.then(pixels),
        }
    }

    fn known(loader: &IconLoader, key: &str) -> bool {
        crate::app::lock(&loader.known).contains(&sized_key(key, loader.size))
    }

    #[test]
    fn packaged_apps_are_keyed_by_identity_not_by_executable() {
        let a = cache_key("C:/Apps/host.exe", Some("Vendor.MusicApp_abc!App"));
        let b = cache_key("C:/Apps/host.exe", Some("Vendor.VideoApp_abc!App"));
        assert_ne!(a, b);
        assert_eq!(
            cache_key("C:/Apps/Player.EXE", None),
            cache_key("c:/apps/player.exe", None)
        );
        assert_ne!(sized_key(&a, 20), sized_key(&a, 30));
    }

    #[test]
    fn textures_of_ended_sessions_are_released() {
        let ctx = egui::Context::default();
        let mut loader = loader_at(20);
        let player = pending(&mut loader, 10, "s-player");
        let browser = pending(&mut loader, 11, "s-browser");
        loader.accept(&ctx, loaded(&player, 20, "exe:player", true));
        loader.accept(&ctx, loaded(&browser, 20, "exe:browser", true));
        assert_eq!(loader.textures.len(), 2);
        assert!(known(&loader, "exe:player"));

        // Only the browser is still playing.
        let still = SessionInstanceId::from("s-browser");
        loader.retain(2, [(11, &still)]);

        assert_eq!(loader.textures.len(), 1);
        assert!(loader.textures.contains_key("exe:browser"));
        assert!(!known(&loader, "exe:player"));
    }

    #[test]
    fn trimming_is_skipped_while_the_revision_is_unchanged() {
        let ctx = egui::Context::default();
        let mut loader = loader_at(20);
        let player = pending(&mut loader, 10, "s-player");
        loader.accept(&ctx, loaded(&player, 20, "exe:player", true));

        let live = SessionInstanceId::from("s-player");
        loader.retain(5, [(10, &live)]);
        // Same revision, even with a different list: nothing is rebuilt.
        loader.retain(5, std::iter::empty());
        assert_eq!(loader.textures.len(), 1);

        loader.retain(6, std::iter::empty());
        assert!(loader.textures.is_empty());
    }

    #[test]
    fn an_icon_finished_after_its_session_ended_is_extracted_again_later() {
        let ctx = egui::Context::default();
        let mut loader = loader_at(20);
        let first = pending(&mut loader, 10, "s-first");
        // The session ends while the worker is extracting.
        loader.retain(1, std::iter::empty());
        loader.accept(&ctx, loaded(&first, 20, "exe:player", true));

        // Nothing was recorded, so the next session of the program is not
        // told the icon is already held.
        assert!(loader.textures.is_empty());
        assert!(!known(&loader, "exe:player"));
    }

    #[test]
    fn a_held_answer_without_a_texture_is_asked_for_again() {
        let ctx = egui::Context::default();
        let mut loader = loader_at(20);
        let session = pending(&mut loader, 5, "s-player");
        crate::app::lock(&loader.known).insert(sized_key("exe:player", 20));

        // The worker answered "already held", but no texture is.
        loader.accept(&ctx, loaded(&session, 20, "exe:player", false));

        assert!(
            !loader.sessions.contains_key(&session),
            "asked again next frame"
        );
        assert!(
            !known(&loader, "exe:player"),
            "and extracted, not answered from the set"
        );
    }

    #[test]
    fn a_reused_pid_is_a_new_session() {
        let ctx = egui::Context::default();
        let mut loader = loader_at(20);
        let old = pending(&mut loader, 42, "s-old");
        loader.accept(&ctx, loaded(&old, 20, "exe:player", true));

        // The same pid, for a new audio session — even of a program with the
        // same file name — is looked up afresh.
        let reused = (42, SessionInstanceId::from("s-new"));
        assert!(!loader.sessions.contains_key(&reused));
    }

    #[test]
    fn results_extracted_at_an_old_scale_are_ignored() {
        let ctx = egui::Context::default();
        let mut loader = loader_at(30);
        let session = pending(&mut loader, 7, "s-player");

        loader.accept(&ctx, loaded(&session, 20, "exe:player", true));
        assert!(loader.textures.is_empty());
        assert!(matches!(loader.sessions.get(&session), Some(Slot::Pending)));

        loader.accept(&ctx, loaded(&session, 30, "exe:player", true));
        assert_eq!(loader.textures.len(), 1);
    }

    #[test]
    fn a_loader_holding_icons_never_asks_the_worker() {
        let ctx = egui::Context::default();
        let mut loader = IconLoader::new(Arc::new(Mutex::new(None)));
        let held = SessionInstanceId::from("s-held");
        loader.hold(&ctx, (10, held.clone()), "player.exe", 40, Some(pixels()));
        assert!(loader.icon(10, &held, 2.0, 20.0).is_some());

        // A session it holds nothing for keeps its tile, and nothing is
        // queued for a real process that may own that pid.
        let other = SessionInstanceId::from("s-other");
        assert!(loader.icon(11, &other, 2.0, 20.0).is_none());
        assert!(!loader.sessions.contains_key(&(11, other)));
    }

    #[test]
    #[should_panic(expected = "icons are held at 40 pixels, but the panel asks for 20")]
    fn a_loader_holding_icons_refuses_another_size() {
        let ctx = egui::Context::default();
        let mut loader = IconLoader::new(Arc::new(Mutex::new(None)));
        let held = SessionInstanceId::from("s-held");
        loader.hold(&ctx, (10, held.clone()), "player.exe", 40, Some(pixels()));
        loader.icon(10, &held, 1.0, 20.0);
    }

    #[test]
    fn a_failed_worker_start_is_tried_again() {
        let slot: Mutex<Option<Sender<Request>>> = Mutex::new(None);
        assert!(ensure_worker(&slot, || None).is_none());

        let (tx, _rx) = crossbeam_channel::bounded::<Request>(1);
        assert!(ensure_worker(&slot, || Some(tx)).is_some());
        // Once running, it is not started again.
        assert!(ensure_worker(&slot, || panic!("started twice")).is_some());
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
