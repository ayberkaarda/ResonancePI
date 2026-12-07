//! The switch toast: a small confirmation that appears when a global
//! shortcut changes the output device, or says why it did not.
//!
//! It is a layered window drawn with GDI, like the corner widget and for the
//! same reason (see ADR-0005): it must never bring up the overlay's rendering
//! stack. It never takes focus and lets every click fall through to whatever
//! is underneath — it is `WS_EX_NOACTIVATE | WS_EX_TRANSPARENT`, answers hit
//! tests with `HTTRANSPARENT` and refuses mouse activation — so pressing a
//! shortcut in the middle of typing never interrupts the typing.
//!
//! The window lives on its own thread, started the first time a toast is
//! shown and asleep in `GetMessageW` the rest of the time. Its picture is
//! composed on demand and copied into the window, so between toasts it holds
//! a hidden window handle and no bitmap of ours.

use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use resonance_core::messages::{EndpointId, ShortcutAction, Snapshot};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{FONT_WEIGHT, FW_NORMAL, FW_SEMIBOLD};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetWindowRect,
    IsWindowVisible, KillTimer, PeekMessageW, RegisterClassExW, SetTimer, SetWindowPos, ShowWindow,
    SystemParametersInfoW, TranslateMessage, UnregisterClassW, HTTRANSPARENT, HWND_TOPMOST,
    MA_NOACTIVATE, MSG, PM_NOREMOVE, SPI_GETCLIENTAREAANIMATION, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WINDOW_EX_STYLE,
    WM_APP, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::app::lock;
use crate::icon::Canvas;
use crate::layered::{measure_text, paint, rgba, set_opacity, work_area, Frame, TextRun};
use crate::pump::PumpThread;
use crate::switching::{SwitchTracker, Verdict, CONFIRM_TIMEOUT};
use crate::theme::{metrics, Palette};
use crate::SharedSettings;

const CLASS_NAME: PCWSTR = w!("ResonanceToast");

/// Every extended style the toast is created with. Layered, so its picture
/// carries per-pixel alpha; never activated and transparent to the mouse, so
/// it cannot take focus or swallow a click; a tool window, so it stays off
/// the taskbar and out of Alt+Tab; topmost, so a full-screen window does not
/// hide it.
pub(crate) const EX_STYLE: WINDOW_EX_STYLE = WINDOW_EX_STYLE(
    WS_EX_LAYERED.0
        | WS_EX_NOACTIVATE.0
        | WS_EX_TRANSPARENT.0
        | WS_EX_TOOLWINDOW.0
        | WS_EX_TOPMOST.0,
);

const HEIGHT: i32 = metrics::TOAST_HEIGHT;
const PAD: i32 = 16;
const MARK: i32 = metrics::TOAST_MARK;
const MARK_GAP: i32 = 12;
const RADIUS: f32 = metrics::RADIUS_PANEL as f32;
/// Room left between the toast and the corner widget.
const WIDGET_GAP: i32 = 10;
/// Room left above the bottom of the work area when there is no widget to
/// sit next to.
const BOTTOM_MARGIN: i32 = 48;

/// Asks the toast thread to show what is waiting in its slot.
const WM_TOAST_SHOW: u32 = WM_APP + 1;
/// Asks the toast thread to arm the deadline for a switch to be confirmed.
const WM_TOAST_AWAIT: u32 = WM_APP + 2;
const TIMER_HOLD: usize = 1;
const TIMER_FADE: usize = 2;
const TIMER_CONFIRM: usize = 3;

// --------------------------------------------------------------- content

/// How a toast reads: a confirmation, a refusal, or a plain note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    /// The device was switched to (or already was the default).
    Switched,
    /// The device asked for is not connected.
    Unavailable,
    /// Something to know: switching is off, or there is nothing to switch to.
    Note,
}

/// What one toast says: a small caption over a larger title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToastContent {
    pub(crate) caption: String,
    pub(crate) title: String,
    pub(crate) tone: Tone,
}

/// What a pressed shortcut comes to, decided from the newest snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    OpenPanel,
    /// Make `id` the default. `already` when every configured role is on it
    /// already, so nothing needs sending and the toast confirms it at once;
    /// otherwise the toast waits for Windows to confirm the switch.
    Switch {
        id: EndpointId,
        name: String,
        already: bool,
    },
    /// The device is not connected; nothing is switched.
    Unavailable {
        name: String,
    },
    /// Resonance cannot change the default on this machine.
    SwitchingOff,
    /// "Next device" with no device connected at all.
    NoDevice,
}

/// What `action` does, given the newest snapshot and — for a quick second
/// press of the cycle shortcut — the device a switch still waiting for
/// confirmation is heading for.
pub(crate) fn resolve(
    action: &ShortcutAction,
    snapshot: Option<&Snapshot>,
    pending_default: Option<&EndpointId>,
) -> Outcome {
    let target = match action {
        ShortcutAction::OpenPanel => return Outcome::OpenPanel,
        ShortcutAction::CycleDevice => None,
        ShortcutAction::SwitchTo(id) => Some(id),
    };
    let Some(snapshot) = snapshot else {
        // Nothing is known yet, right after startup.
        return match target {
            Some(_) => Outcome::Unavailable {
                name: "Output device".to_owned(),
            },
            None => Outcome::NoDevice,
        };
    };
    if !snapshot.switching_available {
        return Outcome::SwitchingOff;
    }
    let current = pending_default.or(snapshot.default_endpoint.as_ref());

    let id = match target {
        Some(id) => id.clone(),
        None => {
            let mut assumed = snapshot.clone();
            assumed.default_endpoint = current.cloned();
            match assumed.cycle_target() {
                Some(endpoint) => endpoint.id.clone(),
                None => return Outcome::NoDevice,
            }
        }
    };

    let name = snapshot
        .endpoint_name(&id)
        .map_or_else(|| "Output device".to_owned(), |name| name.to_string());
    if !snapshot.is_present(&id) {
        return Outcome::Unavailable { name };
    }
    Outcome::Switch {
        already: snapshot.roles_on(&id),
        id,
        name,
    }
}

/// The toast an outcome shows straight away, if any. Opening the panel shows
/// the panel; a switch still to be confirmed shows its toast once it is (see
/// [`verdict_content`]).
pub(crate) fn content_for(outcome: &Outcome) -> Option<ToastContent> {
    let (caption, title, tone) = match outcome {
        Outcome::OpenPanel | Outcome::Switch { already: false, .. } => return None,
        Outcome::Switch { name, .. } => ("Output device", name.as_str(), Tone::Switched),
        Outcome::Unavailable { name } => ("Not connected", name.as_str(), Tone::Unavailable),
        Outcome::SwitchingOff => ("Profile-only mode", "Switching is unavailable", Tone::Note),
        Outcome::NoDevice => ("Output device", "No device connected", Tone::Note),
    };
    Some(ToastContent {
        caption: caption.to_owned(),
        title: title.to_owned(),
        tone,
    })
}

/// The toast for how a pending switch ended. A failure does not name the
/// device: the switch never reached it.
pub(crate) fn verdict_content(verdict: &Verdict) -> ToastContent {
    let (caption, title, tone) = match verdict {
        Verdict::Confirmed { name } => ("Output device", name.as_str(), Tone::Switched),
        Verdict::Failed => (
            "Could not switch",
            "Output device unchanged",
            Tone::Unavailable,
        ),
    };
    ToastContent {
        caption: caption.to_owned(),
        title: title.to_owned(),
        tone,
    }
}

// ---------------------------------------------------------------- layout

/// Where everything inside the toast goes, for a given width.
#[derive(Debug, Clone, Copy)]
struct Layout {
    width: i32,
    mark: RECT,
    caption: RECT,
    title: RECT,
}

const CAPTION_WEIGHT: FONT_WEIGHT = FW_NORMAL;
const TITLE_WEIGHT: FONT_WEIGHT = FW_SEMIBOLD;
const CAPTION_LINE: i32 = 15;
const TITLE_LINE: i32 = 20;
const LINE_GAP: i32 = 1;

/// The toast's width for text this wide: the text plus the mark and the
/// padding, within the design's bounds. Text that will not fit is cut short
/// with an ellipsis rather than growing the toast past the maximum.
fn width_for(text_width: i32) -> i32 {
    (PAD + MARK + MARK_GAP + text_width.max(0) + PAD)
        .clamp(metrics::TOAST_MIN_WIDTH, metrics::TOAST_MAX_WIDTH)
}

fn layout(text_width: i32) -> Layout {
    let width = width_for(text_width);
    let text_left = PAD + MARK + MARK_GAP;
    let block = CAPTION_LINE + LINE_GAP + TITLE_LINE;
    let top = (HEIGHT - block) / 2;
    Layout {
        width,
        mark: RECT {
            left: PAD,
            top: (HEIGHT - MARK) / 2,
            right: PAD + MARK,
            bottom: (HEIGHT - MARK) / 2 + MARK,
        },
        caption: RECT {
            left: text_left,
            top,
            right: width - PAD,
            bottom: top + CAPTION_LINE,
        },
        title: RECT {
            left: text_left,
            top: top + CAPTION_LINE + LINE_GAP,
            right: width - PAD,
            bottom: top + block,
        },
    }
}

/// Where the toast goes: centred just above the corner widget when the
/// widget is on screen — below it, if there is no room above — and centred
/// near the bottom of the work area when it is not. Always kept inside the
/// work area.
fn place(size: (i32, i32), widget: Option<RECT>, area: Option<RECT>) -> (i32, i32) {
    let (width, height) = size;
    let (x, y) = match (widget, area) {
        (Some(widget), _) => {
            let x = (widget.left + widget.right) / 2 - width / 2;
            let above = widget.top - WIDGET_GAP - height;
            let top = area.map_or(0, |area| area.top);
            if above >= top {
                (x, above)
            } else {
                (x, widget.bottom + WIDGET_GAP)
            }
        }
        (None, Some(area)) => (
            (area.left + area.right) / 2 - width / 2,
            area.bottom - BOTTOM_MARGIN - height,
        ),
        (None, None) => (0, 0),
    };

    match area {
        Some(area) => (
            x.clamp(area.left, (area.right - width).max(area.left)),
            y.clamp(area.top, (area.bottom - height).max(area.top)),
        ),
        None => (x.max(0), y.max(0)),
    }
}

/// The colours one tone is drawn in: the mark's dot and waves, the caption
/// and the title.
fn inks(palette: &Palette, tone: Tone) -> [egui::Color32; 4] {
    match tone {
        Tone::Switched => [
            palette.accent,
            palette.ink_primary,
            palette.ink_secondary,
            palette.ink_primary,
        ],
        Tone::Unavailable => [
            palette.ink_disabled,
            palette.ink_disabled,
            palette.danger,
            palette.ink_secondary,
        ],
        Tone::Note => [
            palette.ink_secondary,
            palette.ink_disabled,
            palette.ink_secondary,
            palette.ink_primary,
        ],
    }
}

/// Composes the toast for `content`, `text_width` being the wider of its two
/// lines as GDI measures them. The position is filled in by the caller.
///
/// The ground is opaque, as the widget's panel is, so GDI's text comes out
/// exactly right on it.
fn compose(content: &ToastContent, palette: &Palette, text_width: i32) -> Frame {
    let layout = layout(text_width);
    let [dot, waves, caption, title] = inks(palette, content.tone);

    let mut canvas = Canvas::new(layout.width as u32, HEIGHT as u32);
    canvas.fill_rounded(RADIUS, rgba(palette.surface.to_opaque()));
    canvas.stroke_rounded_rect(
        0.5,
        0.5,
        layout.width as f32 - 1.0,
        HEIGHT as f32 - 1.0,
        RADIUS - 0.5,
        1.0,
        rgba(palette.hairline),
    );
    canvas.draw_brand(
        layout.mark.left as f32,
        layout.mark.top as f32,
        MARK as f32,
        rgba(dot),
        rgba(waves),
        1.6,
    );

    let texts = vec![
        TextRun::new(
            layout.caption,
            &content.caption,
            caption,
            metrics::TYPE_CAPTION,
        )
        .with_weight(CAPTION_WEIGHT),
        TextRun::new(layout.title, &content.title, title, metrics::TYPE_TITLE)
            .with_weight(TITLE_WEIGHT),
    ];

    Frame {
        canvas,
        texts,
        position: (0, 0),
    }
}

/// The wider of the toast's two lines, as GDI will draw them.
fn measure(content: &ToastContent) -> i32 {
    let caption = measure_text(&content.caption, metrics::TYPE_CAPTION, CAPTION_WEIGHT);
    let title = measure_text(&content.title, metrics::TYPE_TITLE, TITLE_WEIGHT);
    caption.into_iter().chain(title).max().unwrap_or(
        // Unmeasurable: assume a roughly average character width.
        content.caption.len().max(content.title.len()) as i32 * 8,
    )
}

/// The answer the window gives a message without looking at any state: it
/// is transparent to every hit test and refuses to be activated by a click.
/// `None` for everything else.
fn fixed_answer(message: u32) -> Option<LRESULT> {
    match message {
        WM_NCHITTEST => Some(LRESULT(HTTRANSPARENT as isize)),
        WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE as isize)),
        _ => None,
    }
}

// ---------------------------------------------------------------- handle

/// The toast. Showing one starts its thread the first time; dropping the
/// handle stops the thread and destroys the window.
pub(crate) struct Toast {
    shared: Arc<SharedSettings>,
    /// The corner widget's window, as a raw handle, or 0 when there is none.
    anchor: Arc<AtomicIsize>,
    /// What to show next. A second press before the thread gets to the first
    /// simply replaces it: only the newest toast is worth showing.
    pending: Arc<Mutex<Option<ToastContent>>>,
    /// The switch a shortcut asked for, until it is confirmed or fails.
    tracker: Arc<Mutex<SwitchTracker>>,
    thread: Mutex<Option<PumpThread>>,
}

impl Toast {
    pub(crate) fn new(shared: Arc<SharedSettings>) -> Arc<Self> {
        Arc::new(Self {
            shared,
            anchor: Arc::new(AtomicIsize::new(0)),
            pending: Arc::new(Mutex::new(None)),
            tracker: Arc::new(Mutex::new(SwitchTracker::default())),
            thread: Mutex::new(None),
        })
    }

    /// Positions later toasts next to `window` (the corner widget) while it
    /// is visible. 0 forgets it.
    pub(crate) fn set_anchor(&self, window: isize) {
        self.anchor.store(window, Ordering::Relaxed);
    }

    pub(crate) fn show(&self, content: ToastContent) {
        *lock(&self.pending) = Some(content);
        if !self.post(WM_TOAST_SHOW) {
            tracing::warn!("a toast could not be shown");
        }
    }

    /// The device a switch still waiting for confirmation is heading for.
    pub(crate) fn switch_in_flight(&self) -> Option<EndpointId> {
        lock(&self.tracker).in_flight(Instant::now())
    }

    /// Follows a switch a shortcut just asked for: its toast appears once a
    /// snapshot confirms it, or reports a failure if none does in time.
    pub(crate) fn await_switch(&self, target: EndpointId, name: String) {
        lock(&self.tracker).request(target, name, Instant::now());
        if !self.post(WM_TOAST_AWAIT) {
            // The next snapshot still settles it; only a switch that is never
            // followed by one goes unreported.
            tracing::warn!("the toast could not start waiting for a switch");
        }
    }

    /// Checks a new snapshot against a switch waiting for confirmation.
    pub(crate) fn observe(&self, snapshot: &Snapshot) {
        let verdict = lock(&self.tracker).observe(snapshot, Instant::now());
        if let Some(verdict) = verdict {
            self.show(verdict_content(&verdict));
        }
    }

    /// Posts `message` to the toast thread, starting it first if needed.
    fn post(&self, message: u32) -> bool {
        let mut thread = lock(&self.thread);
        if thread.is_none() {
            match spawn(ToastContext {
                shared: Arc::clone(&self.shared),
                anchor: Arc::clone(&self.anchor),
                pending: Arc::clone(&self.pending),
                tracker: Arc::clone(&self.tracker),
            }) {
                Ok(spawned) => *thread = Some(spawned),
                Err(err) => {
                    tracing::warn!(error = %err, "could not start the toast");
                    return false;
                }
            }
        }
        thread.as_ref().is_some_and(|thread| thread.post(message))
    }
}

// ---------------------------------------------------------------- thread

thread_local! {
    /// How opaque the toast is while it fades: 255 when fully shown.
    static OPACITY: Cell<u8> = const { Cell::new(0) };
}

/// What the toast thread shares with its handle.
struct ToastContext {
    shared: Arc<SharedSettings>,
    anchor: Arc<AtomicIsize>,
    pending: Arc<Mutex<Option<ToastContent>>>,
    tracker: Arc<Mutex<SwitchTracker>>,
}

impl ToastContext {
    fn show(&self, hwnd: HWND, content: &ToastContent) {
        show_now(
            hwnd,
            &self.shared,
            self.anchor.load(Ordering::Relaxed),
            content,
        );
    }

    /// The confirmation deadline passed: report a switch nothing confirmed,
    /// or wait a little longer for one still in time.
    fn on_confirm_timer(&self, hwnd: HWND) {
        // SAFETY: `hwnd` belongs to this thread.
        let _ = unsafe { KillTimer(Some(hwnd), TIMER_CONFIRM) };
        let now = Instant::now();
        let mut tracker = lock(&self.tracker);
        if let Some(verdict) = tracker.expire(now) {
            drop(tracker);
            self.show(hwnd, &verdict_content(&verdict));
        } else if tracker.in_flight(now).is_some() {
            drop(tracker);
            arm_confirm_timer(hwnd, CONFIRM_RECHECK);
        }
    }
}

/// How soon to look again when the deadline timer fires a little early.
const CONFIRM_RECHECK: Duration = Duration::from_millis(200);

/// Arms (or re-arms) the confirmation deadline. A timer Windows will not
/// create only loses the failure toast for a switch no snapshot follows; the
/// next snapshot still reports it.
fn arm_confirm_timer(hwnd: HWND, after: Duration) {
    let millis = u32::try_from(after.as_millis()).unwrap_or(u32::MAX);
    // SAFETY: `hwnd` belongs to this thread.
    if unsafe { SetTimer(Some(hwnd), TIMER_CONFIRM, millis, None) } == 0 {
        tracing::warn!("could not arm the switch confirmation timer");
    }
}

fn spawn(context: ToastContext) -> Result<PumpThread, String> {
    let (ready_tx, ready_rx) = crossbeam_channel::bounded::<Result<u32, String>>(1);
    let (exit_tx, exit_rx) = crossbeam_channel::bounded::<()>(0);
    let handle = std::thread::Builder::new()
        .name("resonance-toast".into())
        .spawn(move || {
            // Held for the thread's whole life; its drop tells the pump the
            // thread has ended.
            let _exit = exit_tx;
            // SAFETY: Reads the calling thread's own id.
            let thread_id = unsafe { GetCurrentThreadId() };
            let (instance, hwnd) = match build_window() {
                Ok(window) => window,
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            };
            // A thread has no queue until it first asks about one; peeking
            // creates it, so the show request posted right after the ready
            // signal is not lost.
            let mut msg = MSG::default();
            // SAFETY: `msg` is a live MSG; nothing is removed.
            let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
            if ready_tx.send(Ok(thread_id)).is_err() {
                destroy_window(instance, hwnd);
                return;
            }

            loop {
                // SAFETY: `msg` is a live, correctly aligned MSG; a null
                // window filter takes both the window's messages and the
                // thread's own.
                let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                if result.0 <= 0 {
                    break;
                }
                if msg.message == WM_TOAST_SHOW {
                    let content = lock(&context.pending).take();
                    if let Some(content) = content {
                        context.show(hwnd, &content);
                    }
                } else if msg.message == WM_TOAST_AWAIT {
                    // A little past the deadline, so the tracker agrees it has
                    // passed when the timer fires.
                    arm_confirm_timer(hwnd, CONFIRM_TIMEOUT + Duration::from_millis(50));
                } else if msg.message == WM_TIMER && msg.wParam.0 == TIMER_CONFIRM {
                    context.on_confirm_timer(hwnd);
                } else {
                    // SAFETY: `msg` was just filled in by GetMessageW and is
                    // owned by this thread.
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
            destroy_window(instance, hwnd);
        })
        .map_err(|e| e.to_string())?;

    match ready_rx.recv() {
        Ok(Ok(thread_id)) => Ok(PumpThread::new(thread_id, handle, exit_rx, "toast")),
        Ok(Err(err)) => {
            let _ = handle.join();
            Err(err)
        }
        Err(_) => {
            let _ = handle.join();
            Err("the toast thread stopped before it was ready".to_owned())
        }
    }
}

fn build_window() -> Result<(HINSTANCE, HWND), String> {
    // SAFETY: A null module name asks for this executable's own handle.
    let module = unsafe { GetModuleHandleW(None) }.map_err(|e| e.to_string())?;
    let instance = HINSTANCE::from(module);
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: CLASS_NAME,
        ..Default::default()
    };
    // SAFETY: `class` is fully initialised and every pointer in it is static.
    if unsafe { RegisterClassExW(&class) } == 0 {
        return Err("could not register the toast window class".to_owned());
    }
    // SAFETY: Static strings, no parent, menu or creation data; the window
    // is created on, and stays on, this thread. It starts hidden.
    unsafe {
        CreateWindowExW(
            EX_STYLE,
            CLASS_NAME,
            w!("Resonance"),
            WS_POPUP,
            0,
            0,
            HEIGHT,
            HEIGHT,
            None,
            None,
            Some(instance),
            None,
        )
    }
    .map(|hwnd| (instance, hwnd))
    .map_err(|e| {
        // SAFETY: Releasing the class registered just above, unused.
        let _ = unsafe { UnregisterClassW(CLASS_NAME, Some(instance)) };
        e.to_string()
    })
}

fn destroy_window(instance: HINSTANCE, hwnd: HWND) {
    // SAFETY: Destroying the window on the thread that created it, then
    // releasing its class.
    unsafe {
        let _ = DestroyWindow(hwnd);
        let _ = UnregisterClassW(CLASS_NAME, Some(instance));
    }
}

/// The corner widget's rectangle, if it is on screen.
fn anchor_rect(anchor: isize) -> Option<RECT> {
    if anchor == 0 {
        return None;
    }
    let hwnd = HWND(anchor as *mut core::ffi::c_void);
    // SAFETY: Both calls only read a window's state, which any thread may do;
    // a handle that no longer names a window makes them fail, not misbehave.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let mut rect = RECT::default();
        GetWindowRect(hwnd, &mut rect).ok().map(|()| rect)
    }
}

/// Whether Windows wants interface animations ("Animation effects" in its
/// accessibility settings). Assumed on if it will not say.
fn animations_enabled() -> bool {
    let mut enabled = windows::core::BOOL(1);
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes a BOOL through `pvparam`,
    // which points at a live local for the whole call.
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(std::ptr::from_mut(&mut enabled).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    read.is_err() || enabled.as_bool()
}

fn show_now(hwnd: HWND, shared: &SharedSettings, anchor: isize, content: &ToastContent) {
    let mut frame = compose(content, &shared.appearance.palette(), measure(content));
    frame.position = place(
        (frame.canvas.width as i32, frame.canvas.height as i32),
        anchor_rect(anchor),
        work_area(),
    );
    if let Err(err) = paint(hwnd, &frame) {
        tracing::warn!(error = %err, "could not draw the toast");
        return;
    }
    OPACITY.with(|opacity| opacity.set(0xFF));

    // SAFETY: `hwnd` belongs to this thread. Raised to the top of the
    // topmost band and shown, without being activated.
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_FADE);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
    // A toast already on screen starts its time again. Without a timer it
    // would never leave, so it is not shown at all.
    // SAFETY: `hwnd` belongs to this thread.
    if unsafe { SetTimer(Some(hwnd), TIMER_HOLD, metrics::TOAST_HOLD_MS, None) } == 0 {
        tracing::warn!("could not time the toast; hiding it");
        hide(hwnd);
    }
}

fn hide(hwnd: HWND) {
    // SAFETY: `hwnd` belongs to this thread.
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_FADE);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

fn on_timer(hwnd: HWND, id: usize) {
    match id {
        TIMER_HOLD => {
            // SAFETY: `hwnd` belongs to this thread.
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_HOLD) };
            // SAFETY: As above.
            let fading = animations_enabled()
                && unsafe { SetTimer(Some(hwnd), TIMER_FADE, metrics::TOAST_FADE_TICK_MS, None) }
                    != 0;
            if !fading {
                hide(hwnd);
            }
        }
        TIMER_FADE => {
            let step = 0xFF / metrics::TOAST_FADE_STEPS;
            let next = OPACITY.with(|opacity| {
                let next = opacity.get().saturating_sub(step);
                opacity.set(next);
                next
            });
            if next == 0 || set_opacity(hwnd, next).is_err() {
                hide(hwnd);
            }
        }
        _ => {}
    }
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(answer) = fixed_answer(message) {
        return answer;
    }
    if message == WM_TIMER {
        on_timer(hwnd, wparam.0);
        return LRESULT(0);
    }
    // SAFETY: Forwarding a message this procedure does not handle, with the
    // arguments it was called with.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::all_roles;
    use crate::theme::{preset_palette, resolve_palette, AccentId, ThemeId, Variant};
    use resonance_core::messages::{EndpointState, EndpointView};

    const SCREEN: RECT = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };

    fn content(tone: Tone) -> ToastContent {
        ToastContent {
            caption: "Output device".to_owned(),
            title: "Speakers".to_owned(),
            tone,
        }
    }

    fn inside(outer: RECT, inner: RECT) -> bool {
        inner.left >= outer.left
            && inner.top >= outer.top
            && inner.right <= outer.right
            && inner.bottom <= outer.bottom
    }

    #[test]
    fn the_toast_never_takes_focus_and_lets_clicks_through() {
        for flag in [
            WS_EX_LAYERED,
            WS_EX_NOACTIVATE,
            WS_EX_TRANSPARENT,
            WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST,
        ] {
            assert!(EX_STYLE.contains(flag), "{flag:?} is missing");
        }
        assert_eq!(
            fixed_answer(WM_NCHITTEST),
            Some(LRESULT(HTTRANSPARENT as isize)),
            "every point of it is transparent to the mouse"
        );
        assert_eq!(
            fixed_answer(WM_MOUSEACTIVATE),
            Some(LRESULT(MA_NOACTIVATE as isize))
        );
        assert_eq!(fixed_answer(WM_TIMER), None);
    }

    #[test]
    fn the_toast_sits_centred_above_the_widget() {
        let widget = RECT {
            left: 1800,
            top: 900,
            right: 1848,
            bottom: 948,
        };
        let (x, y) = place((240, HEIGHT), Some(widget), Some(SCREEN));
        assert_eq!(y, 900 - WIDGET_GAP - HEIGHT);
        // Centred on the badge would run off the right edge; it is pulled
        // back inside instead.
        assert_eq!(x, SCREEN.right - 240);

        let widget = RECT {
            left: 800,
            top: 500,
            right: 848,
            bottom: 548,
        };
        assert_eq!(
            place((240, HEIGHT), Some(widget), Some(SCREEN)),
            (824 - 120, 500 - WIDGET_GAP - HEIGHT)
        );
    }

    #[test]
    fn a_widget_at_the_top_of_the_screen_gets_the_toast_below_it() {
        let widget = RECT {
            left: 16,
            top: 16,
            right: 64,
            bottom: 64,
        };
        let (x, y) = place((240, HEIGHT), Some(widget), Some(SCREEN));
        assert_eq!(y, 64 + WIDGET_GAP);
        assert_eq!(x, 0, "kept inside the left edge");
    }

    #[test]
    fn without_the_widget_the_toast_is_centred_near_the_bottom() {
        let (x, y) = place((240, HEIGHT), None, Some(SCREEN));
        assert_eq!(x, (1920 - 240) / 2);
        assert_eq!(y, 1040 - BOTTOM_MARGIN - HEIGHT);
    }

    #[test]
    fn the_width_follows_the_text_within_the_designed_bounds() {
        assert_eq!(width_for(0), metrics::TOAST_MIN_WIDTH);
        assert_eq!(width_for(10_000), metrics::TOAST_MAX_WIDTH);
        assert_eq!(width_for(150), PAD + MARK + MARK_GAP + 150 + PAD);
    }

    #[test]
    fn the_mark_and_both_lines_fit_inside_the_toast() {
        for text in [0, 120, 400] {
            let layout = layout(text);
            let toast = RECT {
                left: 0,
                top: 0,
                right: layout.width,
                bottom: HEIGHT,
            };
            assert!(inside(toast, layout.mark));
            assert!(inside(toast, layout.caption));
            assert!(inside(toast, layout.title));
            assert!(layout.caption.bottom <= layout.title.top);
            assert!(layout.mark.right < layout.caption.left);
            // The text block is centred on the mark.
            let block = (layout.caption.top + layout.title.bottom) / 2;
            let mark = (layout.mark.top + layout.mark.bottom) / 2;
            assert!((block - mark).abs() <= 1);
        }
    }

    #[test]
    fn no_channel_of_a_composed_toast_exceeds_its_alpha() {
        let palette = preset_palette(ThemeId::Violet, Variant::Dark);
        let frame = compose(&content(Tone::Switched), palette, 120);
        let bgra = crate::layered::premultiplied_bgra(&frame.canvas.pixels);
        for pixel in bgra.as_chunks::<4>().0 {
            assert!(pixel[0] <= pixel[3] && pixel[1] <= pixel[3] && pixel[2] <= pixel[3]);
        }
        // The corners are cut away; the middle is solid.
        assert_eq!(frame.canvas.pixels[3], 0);
        let middle = ((HEIGHT / 2) as usize * frame.canvas.width as usize + 40) * 4;
        assert_eq!(frame.canvas.pixels[middle + 3], 0xFF);
    }

    #[test]
    fn the_toast_draws_in_the_active_preset_and_accent() {
        let palette = resolve_palette(ThemeId::Forest, Some(AccentId::Gold), Variant::Light);
        let frame = compose(&content(Tone::Switched), &palette, 120);
        let ground = ((HEIGHT / 2) as usize * frame.canvas.width as usize + 6) * 4;
        assert_eq!(
            &frame.canvas.pixels[ground..ground + 4],
            &rgba(palette.surface.to_opaque())
        );
        // The mark's dot is the accent.
        let dot = {
            let x = PAD as f32 + 6.0 * MARK as f32 / 20.0;
            let y = HEIGHT as f32 / 2.0;
            (y as usize * frame.canvas.width as usize + x as usize) * 4
        };
        assert_eq!(
            &frame.canvas.pixels[dot..dot + 3],
            &rgba(palette.accent)[..3]
        );
    }

    #[test]
    fn an_unavailable_device_reads_as_a_refusal() {
        let palette = preset_palette(ThemeId::Violet, Variant::Dark);
        let frame = compose(&content(Tone::Unavailable), palette, 120);
        assert_eq!(
            frame.texts[0].colour,
            crate::layered::colourref(palette.danger)
        );
        assert_eq!(
            frame.texts[1].colour,
            crate::layered::colourref(palette.ink_secondary)
        );
        let switched = compose(&content(Tone::Switched), palette, 120);
        assert_eq!(
            switched.texts[1].colour,
            crate::layered::colourref(palette.ink_primary)
        );
        assert_eq!(switched.texts[1].weight, FW_SEMIBOLD.0 as i32);
    }

    // ------------------------------------------------------ resolution

    fn endpoint(id: &str, name: &str, state: EndpointState) -> EndpointView {
        EndpointView {
            id: Arc::from(id),
            friendly_name: Arc::from(name),
            state,
            flow: Some(resonance_core::messages::DataFlow::Render),
        }
    }

    fn snapshot(default: Option<&str>) -> Snapshot {
        let present = vec![
            endpoint("a", "Speakers", EndpointState::Active),
            endpoint("b", "Headphones", EndpointState::Active),
        ];
        let mut known = present.clone();
        known.push(endpoint("z", "Dock", EndpointState::NotPresent));
        Snapshot {
            endpoints: present.into(),
            known_endpoints: known.into(),
            default_endpoint: default.map(Arc::from),
            role_defaults: all_roles(default),
            switch_roles: resonance_core::messages::RoleSet::all(),
            live_sessions: Arc::from(Vec::new()),
            saved: Arc::from(Vec::new()),
            switching_available: true,
            revision: 1,
        }
    }

    fn to(id: &str) -> ShortcutAction {
        ShortcutAction::SwitchTo(Arc::from(id))
    }

    #[test]
    fn a_device_shortcut_switches_to_a_present_device() {
        let snap = snapshot(Some("a"));
        assert_eq!(
            resolve(&to("b"), Some(&snap), None),
            Outcome::Switch {
                id: Arc::from("b"),
                name: "Headphones".to_owned(),
                already: false,
            }
        );
        assert!(matches!(
            resolve(&to("a"), Some(&snap), None),
            Outcome::Switch { already: true, .. }
        ));
    }

    /// Speakers have the multimedia role, a headset still has calls: with
    /// every role configured, the speakers shortcut still has work to do.
    #[test]
    fn already_default_means_every_configured_role_is_on_the_device() {
        let mut snap = snapshot(Some("a"));
        snap.role_defaults.communications = Some(Arc::from("b"));
        assert!(matches!(
            resolve(&to("a"), Some(&snap), None),
            Outcome::Switch { already: false, .. }
        ));

        snap.switch_roles.communications = false;
        assert!(matches!(
            resolve(&to("a"), Some(&snap), None),
            Outcome::Switch { already: true, .. }
        ));
    }

    /// The toast for a switch waits for Windows to confirm it, and a switch
    /// that fails never names the device it did not reach.
    #[test]
    fn a_switch_is_announced_only_once_confirmed() {
        let pending = Outcome::Switch {
            id: Arc::from("b"),
            name: "Headphones".to_owned(),
            already: false,
        };
        assert_eq!(content_for(&pending), None);

        let confirmed = verdict_content(&Verdict::Confirmed {
            name: "Headphones".to_owned(),
        });
        assert_eq!(confirmed.title, "Headphones");
        assert_eq!(confirmed.tone, Tone::Switched);

        let failed = verdict_content(&Verdict::Failed);
        assert!(!failed.title.contains("Headphones"));
        assert!(!failed.caption.contains("Headphones"));
        assert_eq!(failed.tone, Tone::Unavailable);
    }

    #[test]
    fn a_device_that_is_not_present_is_named_and_left_alone() {
        let snap = snapshot(Some("a"));
        assert_eq!(
            resolve(&to("z"), Some(&snap), None),
            Outcome::Unavailable {
                name: "Dock".to_owned()
            }
        );
        let toast = content_for(&resolve(&to("z"), Some(&snap), None)).expect("a toast");
        assert_eq!(toast.title, "Dock");
        assert_eq!(toast.tone, Tone::Unavailable);
    }

    #[test]
    fn cycling_follows_the_tabs_and_a_quick_second_press() {
        let snap = snapshot(Some("a"));
        let first = resolve(&ShortcutAction::CycleDevice, Some(&snap), None);
        assert!(matches!(&first, Outcome::Switch { id, .. } if &**id == "b"));

        // The snapshot still says "a": the second press goes on from "b".
        let pending: EndpointId = Arc::from("b");
        let second = resolve(&ShortcutAction::CycleDevice, Some(&snap), Some(&pending));
        assert!(matches!(&second, Outcome::Switch { id, .. } if &**id == "a"));
    }

    #[test]
    fn profile_only_mode_explains_instead_of_switching() {
        let mut snap = snapshot(Some("a"));
        snap.switching_available = false;
        for action in [ShortcutAction::CycleDevice, to("b"), to("z")] {
            assert_eq!(resolve(&action, Some(&snap), None), Outcome::SwitchingOff);
        }
        let toast = content_for(&Outcome::SwitchingOff).expect("a toast");
        assert_eq!(toast.title, "Switching is unavailable");
        assert_eq!(
            resolve(&ShortcutAction::OpenPanel, Some(&snap), None),
            Outcome::OpenPanel
        );
        assert_eq!(content_for(&Outcome::OpenPanel), None);
    }

    #[test]
    fn nothing_to_cycle_to_says_so() {
        let mut snap = snapshot(None);
        snap.endpoints = Arc::from(Vec::new());
        assert_eq!(
            resolve(&ShortcutAction::CycleDevice, Some(&snap), None),
            Outcome::NoDevice
        );
        assert_eq!(
            resolve(&ShortcutAction::CycleDevice, None, None),
            Outcome::NoDevice
        );
    }

    /// Renders every tone in a light and a dark preset to bitmaps for a
    /// person to look at. Off by default; run with
    /// `RESONANCE_PREVIEW_DIR=<dir> cargo test -p resonance-ui toast_previews -- --ignored`.
    #[test]
    #[ignore = "writes preview images; run by hand"]
    fn toast_previews() {
        let Some(dir) = std::env::var_os("RESONANCE_PREVIEW_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("preview directory");
        let cases = [
            ("switched", content(Tone::Switched)),
            (
                "switched-long",
                ToastContent {
                    caption: "Output device".to_owned(),
                    title: "Realtek(R) Audio Digital Output with a very long name".to_owned(),
                    tone: Tone::Switched,
                },
            ),
            (
                "unavailable",
                ToastContent {
                    caption: "Not connected".to_owned(),
                    title: "USB Dock".to_owned(),
                    tone: Tone::Unavailable,
                },
            ),
            ("profile-only", content_for(&Outcome::SwitchingOff).unwrap()),
        ];
        let palettes = [
            (
                "violet-dark",
                *preset_palette(ThemeId::Violet, Variant::Dark),
            ),
            (
                "violet-light",
                *preset_palette(ThemeId::Violet, Variant::Light),
            ),
            (
                "forest-gold-light",
                resolve_palette(ThemeId::Forest, Some(AccentId::Gold), Variant::Light),
            ),
            ("ember-dark", *preset_palette(ThemeId::Ember, Variant::Dark)),
        ];
        for (theme, palette) in &palettes {
            for (name, content) in &cases {
                let frame = compose(content, palette, measure(content));
                let pixels = crate::layered::render_offscreen(&frame).expect("rendered");
                let path = dir.join(format!("toast-{name}-{theme}.bmp"));
                // Over the palette's quietest ink, so the toast's edge shows.
                let [br, bg, bb, _] = rgba(palette.ink_disabled);
                crate::layered::write_bmp(
                    &path,
                    frame.canvas.width,
                    frame.canvas.height,
                    |x, y| {
                        let i = ((y * frame.canvas.width + x) * 4) as usize;
                        let a = u32::from(pixels[i + 3]);
                        let over = |src: u8, back: u8| {
                            (u32::from(src) + u32::from(back) * (255 - a) / 255).min(255) as u8
                        };
                        [
                            over(pixels[i + 2], br),
                            over(pixels[i + 1], bg),
                            over(pixels[i], bb),
                        ]
                    },
                );
            }
        }
    }
}
