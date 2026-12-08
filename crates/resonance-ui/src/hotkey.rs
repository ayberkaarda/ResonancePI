//! System-wide keyboard shortcuts: the one that toggles the overlay, the one
//! that moves to the next output device, and one per device.
//!
//! `RegisterHotKey` delivers `WM_HOTKEY` to the message queue of the thread
//! that registered it, so the registrations and the message pump have to live
//! on the same thread. That thread is dedicated to this task and does nothing
//! else; it is woken only when a shortcut is pressed or changed, so it costs
//! no CPU while idle. Every shortcut is registered on that one thread, each
//! under its own id.
//!
//! Which combinations are registered is a user setting, so this module also
//! owns the two translations that setting needs: from an `egui` key press to
//! the virtual-key code a shortcut is stored as, and from a stored shortcut
//! back to a line of text the settings panel can show.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};
use resonance_core::messages::{HotkeyConfig, ShortcutAction, ShortcutConflict, ShortcutSet};

use crate::i18n::{self, Key, Lang};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN, VIRTUAL_KEY, VK_0, VK_A, VK_BACK, VK_DELETE, VK_DOWN, VK_END, VK_F1,
    VK_HOME, VK_INSERT, VK_LEFT, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PeekMessageW, MSG, PM_NOREMOVE, WM_APP, WM_HOTKEY,
};

use crate::app::lock;
use crate::pump::PumpThread;

// ------------------------------------------------------------ key naming

/// `egui` keys for the letters, in the order their virtual-key codes run.
const LETTER_KEYS: [egui::Key; 26] = {
    use egui::Key as K;
    [
        K::A,
        K::B,
        K::C,
        K::D,
        K::E,
        K::F,
        K::G,
        K::H,
        K::I,
        K::J,
        K::K,
        K::L,
        K::M,
        K::N,
        K::O,
        K::P,
        K::Q,
        K::R,
        K::S,
        K::T,
        K::U,
        K::V,
        K::W,
        K::X,
        K::Y,
        K::Z,
    ]
};

/// `egui` keys for the digits, in the order their virtual-key codes run.
const DIGIT_KEYS: [egui::Key; 10] = {
    use egui::Key as K;
    [
        K::Num0,
        K::Num1,
        K::Num2,
        K::Num3,
        K::Num4,
        K::Num5,
        K::Num6,
        K::Num7,
        K::Num8,
        K::Num9,
    ]
};

/// `egui` keys for the function keys, in the order their virtual-key codes
/// run. Windows numbers them up to F24, but no common keyboard carries more
/// than twelve.
const FUNCTION_KEYS: [egui::Key; 12] = {
    use egui::Key as K;
    [
        K::F1,
        K::F2,
        K::F3,
        K::F4,
        K::F5,
        K::F6,
        K::F7,
        K::F8,
        K::F9,
        K::F10,
        K::F11,
        K::F12,
    ]
};

/// Keys written as a word rather than as the character they produce.
///
/// One table serves both directions — recording a shortcut and writing one
/// out — so the two can never disagree about which code a name belongs to.
const NAMED_KEYS: [(egui::Key, VIRTUAL_KEY, Key); 14] = {
    use egui::Key as K;
    [
        (K::Space, VK_SPACE, Key::Space),
        (K::Tab, VK_TAB, Key::Tab),
        (K::Enter, VK_RETURN, Key::Enter),
        (K::Backspace, VK_BACK, Key::Backspace),
        (K::Insert, VK_INSERT, Key::Insert),
        (K::Delete, VK_DELETE, Key::Delete),
        (K::Home, VK_HOME, Key::Home),
        (K::End, VK_END, Key::End),
        (K::PageUp, VK_PRIOR, Key::PageUp),
        (K::PageDown, VK_NEXT, Key::PageDown),
        (K::ArrowLeft, VK_LEFT, Key::ArrowLeft),
        (K::ArrowRight, VK_RIGHT, Key::ArrowRight),
        (K::ArrowUp, VK_UP, Key::ArrowUp),
        (K::ArrowDown, VK_DOWN, Key::ArrowDown),
    ]
};

/// The virtual-key code a key press should be stored as, or `None` for a key
/// this product does not accept in a shortcut.
///
/// Modifier keys never reach this function: `egui` has no key variants for
/// them, so holding one only changes the modifiers carried by the next real
/// key press, which is exactly the shape a shortcut is recorded in.
pub(crate) fn egui_key_to_vk(key: egui::Key) -> Option<u32> {
    if let Some(index) = LETTER_KEYS.iter().position(|candidate| *candidate == key) {
        return Some(u32::from(VK_A.0) + index as u32);
    }
    if let Some(index) = DIGIT_KEYS.iter().position(|candidate| *candidate == key) {
        return Some(u32::from(VK_0.0) + index as u32);
    }
    if let Some(index) = FUNCTION_KEYS.iter().position(|candidate| *candidate == key) {
        return Some(u32::from(VK_F1.0) + index as u32);
    }

    NAMED_KEYS
        .iter()
        .find(|(candidate, _, _)| *candidate == key)
        .map(|(_, vk, _)| u32::from(vk.0))
}

/// Names one virtual-key code in `lang`: letters, digits and function keys
/// as printed, the rest by the names that language's keyboards use.
///
/// A code outside the set the recorder accepts is shown as its number rather
/// than dropped, so a shortcut saved by a later version is still described
/// honestly instead of appearing blank.
fn key_name(lang: Lang, vk: u32) -> String {
    let letters = u32::from(VK_A.0);
    if let Some(offset) = vk.checked_sub(letters).filter(|o| *o < 26) {
        return char::from(b'A' + offset as u8).to_string();
    }

    let digits = u32::from(VK_0.0);
    if let Some(offset) = vk.checked_sub(digits).filter(|o| *o < 10) {
        return char::from(b'0' + offset as u8).to_string();
    }

    let functions = u32::from(VK_F1.0);
    if let Some(offset) = vk
        .checked_sub(functions)
        .filter(|o| (*o as usize) < FUNCTION_KEYS.len())
    {
        return format!("F{}", offset + 1);
    }

    if let Some((_, _, name)) = NAMED_KEYS
        .iter()
        .find(|(_, code, _)| u32::from(code.0) == vk)
    {
        return i18n::tr(lang, *name).to_owned();
    }

    i18n::fmt(lang, Key::UnknownKeyCode, &[&format!("{vk:02X}")])
}

/// Writes a shortcut the way it is printed on a keyboard, e.g. `Ctrl+Alt+V`,
/// or `Strg+Alt+V` in German.
pub(crate) fn describe(lang: Lang, config: HotkeyConfig) -> String {
    let mut text = String::new();

    for (held, name) in [
        (config.ctrl, Key::Ctrl),
        (config.alt, Key::Alt),
        (config.shift, Key::Shift),
        (config.win, Key::Win),
    ] {
        if held {
            text.push_str(i18n::tr(lang, name));
            text.push('+');
        }
    }

    text.push_str(&key_name(lang, config.key));
    text
}

/// Whether the combination carries at least one modifier.
///
/// A shortcut without one takes that key away from every other application on
/// the desktop, so the recorder refuses to store it.
pub(crate) fn has_modifier(config: HotkeyConfig) -> bool {
    config.has_modifier()
}

/// The modifier flags `RegisterHotKey` expects.
///
/// `MOD_NOREPEAT` is always included: holding the combination down should
/// toggle the overlay once, not once per key repeat.
fn modifier_flags(config: HotkeyConfig) -> HOT_KEY_MODIFIERS {
    [
        (config.ctrl, MOD_CONTROL),
        (config.alt, MOD_ALT),
        (config.shift, MOD_SHIFT),
        (config.win, MOD_WIN),
    ]
    .into_iter()
    .filter(|(held, _)| *held)
    .fold(MOD_NOREPEAT, |flags, (_, flag)| flags | flag)
}

// -------------------------------------------------------------- listener

/// Asks the listener thread to bring its registrations in line with the
/// request waiting in its slot.
const WM_HOTKEY_SYNC: u32 = WM_APP + 1;

/// Highest id an application may give `RegisterHotKey`; ids above it belong
/// to shared libraries.
const MAX_HOTKEY_ID: i32 = 0xBFFF;

/// How long a change waits for the listener thread to take it before it is
/// withdrawn. The thread answers in microseconds unless something is wrong.
const SYNC_TIMEOUT: Duration = Duration::from_secs(2);

/// How much longer a change the thread has taken is waited for. Past this the
/// interface stops waiting — it never blocks for good — and the change may
/// still land.
const APPLY_TIMEOUT: Duration = Duration::from_secs(2);

/// A combination and what pressing it does.
pub(crate) type Binding = (ShortcutAction, HotkeyConfig);

/// A change the listener thread did not confirm in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SyncFailed {
    /// The thread took the change and may still apply it, late. What is
    /// registered is then unknown until the wanted state is queued again
    /// behind it.
    pub(crate) may_apply: bool,
}

impl SyncFailed {
    /// The change was never taken, and never will be.
    pub(crate) const WITHDRAWN: Self = Self { may_apply: false };
}

/// Takes combinations from the system and gives them back.
///
/// The real one does this on its own thread through `RegisterHotKey`; tests
/// stand in one that never touches the machine's hotkey table.
pub(crate) trait Registrar: Send {
    /// Makes the registered combinations exactly those in `wanted`, and
    /// returns the ones the system refused — almost always because another
    /// application already owns them.
    ///
    /// A combination registered before and still wanted is kept as it is
    /// rather than released and taken again, so it never lapses.
    fn sync(&mut self, wanted: &[Binding]) -> Result<Vec<HotkeyConfig>, SyncFailed>;

    /// Hands `wanted` over without waiting for it, to be applied after
    /// whatever the thread is applying now. Used to put things right behind
    /// a change that may still land late.
    fn queue(&mut self, wanted: &[Binding]);
}

/// One registration on the listener thread.
struct Entry {
    id: i32,
    combo: HotkeyConfig,
    action: ShortcutAction,
}

/// A request for the listener thread, with where to send its answer.
struct SyncRequest {
    wanted: Vec<Binding>,
    reply: Sender<Vec<HotkeyConfig>>,
}

/// Where a request waits for the listener thread. One slot rather than a
/// queue: a request the thread could not be woken for is taken back out,
/// so it can never be applied later, out of turn.
type Slot = Arc<Mutex<Option<SyncRequest>>>;

/// The thread that owns every registration. `RegisterHotKey` delivers
/// `WM_HOTKEY` to the queue of the thread that registered the combination,
/// so registering and pumping have to happen on the same thread; it sleeps
/// in `GetMessageW` between presses and costs nothing while idle.
struct Listener {
    pump: PumpThread,
    slot: Slot,
}

impl Listener {
    fn spawn(on_press: OnPress) -> Option<Self> {
        let (ready_tx, ready_rx) = crossbeam_channel::bounded::<u32>(1);
        let (exit_tx, exit_rx) = crossbeam_channel::bounded::<()>(0);
        let slot: Slot = Arc::new(Mutex::new(None));
        let thread_slot = Arc::clone(&slot);

        let handle = std::thread::Builder::new()
            .name("resonance-hotkey".into())
            .spawn(move || {
                // Held for the thread's whole life; its drop tells the pump
                // the thread has ended.
                let _exit = exit_tx;
                // SAFETY: GetCurrentThreadId reads the calling thread's own id
                // and cannot fail or touch memory we own.
                let thread_id = unsafe { GetCurrentThreadId() };

                // A thread has no message queue until it first asks about one;
                // peeking creates it, so a request posted the moment this
                // thread reports ready is not lost.
                let mut msg = MSG::default();
                // SAFETY: `msg` is a live, correctly aligned MSG; nothing is
                // removed from the queue.
                let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };

                if ready_tx.send(thread_id).is_err() {
                    return;
                }

                let mut table: Vec<Entry> = Vec::new();
                let mut next_id = 1;
                loop {
                    // SAFETY: `msg` is a live, correctly aligned MSG for the
                    // duration of the call. A null window filter asks for
                    // messages posted to this thread, which is where both
                    // WM_HOTKEY and our own requests arrive.
                    let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };

                    // Zero means WM_QUIT was received; -1 means the queue
                    // broke. Either way this thread is done.
                    if result.0 <= 0 {
                        break;
                    }

                    if msg.message == WM_HOTKEY {
                        let id = msg.wParam.0 as i32;
                        if let Some(entry) = table.iter().find(|entry| entry.id == id) {
                            on_press(entry.action.clone());
                        }
                    } else if msg.message == WM_HOTKEY_SYNC {
                        let request = lock(&thread_slot).take();
                        if let Some(request) = request {
                            let refused = sync_table(&mut table, &mut next_id, &request.wanted);
                            let _ = request.reply.send(refused);
                        }
                    }
                }

                // Releasing every combination on the thread that registered
                // it, before the thread exits.
                sync_table(&mut table, &mut next_id, &[]);
            })
            .ok()?;

        match ready_rx.recv() {
            Ok(thread_id) => Some(Self {
                pump: PumpThread::new(thread_id, handle, exit_rx, "hotkey"),
                slot,
            }),
            Err(_) => {
                let _ = handle.join();
                None
            }
        }
    }

    /// Hands `wanted` to the thread and waits, a bounded time, for its
    /// answer.
    fn sync(&self, wanted: &[Binding]) -> Result<Vec<HotkeyConfig>, SyncFailed> {
        let (reply, answer) = crossbeam_channel::bounded(1);
        *lock(&self.slot) = Some(SyncRequest {
            wanted: wanted.to_vec(),
            reply,
        });

        if !self.pump.post(WM_HOTKEY_SYNC) && lock(&self.slot).take().is_some() {
            // Never woken, and the request is withdrawn before it could be
            // applied. (If the thread took it anyway, its answer is awaited
            // as usual.)
            return Err(SyncFailed::WITHDRAWN);
        }

        await_answer(&self.slot, &answer, SYNC_TIMEOUT, APPLY_TIMEOUT)
    }

    fn queue(&self, wanted: &[Binding]) {
        // Nobody waits for the answer; the thread's reply goes nowhere.
        let (reply, _) = crossbeam_channel::bounded(1);
        *lock(&self.slot) = Some(SyncRequest {
            wanted: wanted.to_vec(),
            reply,
        });
        if !self.pump.post(WM_HOTKEY_SYNC) {
            tracing::warn!("could not queue a correction for the hotkey thread");
        }
    }
}

/// Waits for the listener's answer to the request placed in `slot`.
///
/// A request still waiting in the slot after `timeout` is withdrawn, so it
/// can never be applied later — a pause applied after it was given up on
/// would leave every shortcut released with nothing to take them back. One
/// the thread has already taken is being applied right now, and its answer
/// is waited for a further `apply` — but no longer: past that the answer is
/// given up on and reported as one that may still land.
fn await_answer(
    slot: &Slot,
    answer: &Receiver<Vec<HotkeyConfig>>,
    take: Duration,
    apply: Duration,
) -> Result<Vec<HotkeyConfig>, SyncFailed> {
    if let Ok(refused) = answer.recv_timeout(take) {
        return Ok(refused);
    }
    if lock(slot).take().is_some() {
        tracing::warn!("the hotkey thread did not take a change in time; withdrawn");
        return Err(SyncFailed::WITHDRAWN);
    }
    answer.recv_timeout(apply).map_err(|_| {
        tracing::warn!("the hotkey thread is still applying a change; not waiting longer");
        SyncFailed { may_apply: true }
    })
}

/// The next id not held by a live registration, starting at `*next` and
/// wrapping within the application range. `None` only if every id is taken.
fn next_free_id(table: &[Entry], next: &mut i32) -> Option<i32> {
    for _ in 0..MAX_HOTKEY_ID {
        let id = *next;
        *next = if id >= MAX_HOTKEY_ID { 1 } else { id + 1 };
        if table.iter().all(|entry| entry.id != id) {
            return Some(id);
        }
    }
    None
}

/// Brings the listener thread's registrations in line with `wanted`, on that
/// thread. Returns the combinations the system refused.
///
/// A combination already registered keeps its registration and only takes
/// the action it is now wanted for. New ones are registered before the ones
/// no longer wanted are released, so a change never leaves a gap.
fn sync_table(table: &mut Vec<Entry>, next_id: &mut i32, wanted: &[Binding]) -> Vec<HotkeyConfig> {
    let mut refused = Vec::new();

    for (action, combo) in wanted {
        if let Some(entry) = table.iter_mut().find(|entry| entry.combo == *combo) {
            entry.action = action.clone();
            continue;
        }

        let Some(id) = next_free_id(table, next_id) else {
            refused.push(*combo);
            continue;
        };

        // SAFETY: A null owner window registers the combination against this
        // thread's message queue, which is where the listener's loop pumps
        // from. The modifier and key values are plain integers, so no pointer
        // outlives the call.
        match unsafe { RegisterHotKey(None, id, modifier_flags(*combo), combo.key) } {
            Ok(()) => table.push(Entry {
                id,
                combo: *combo,
                action: action.clone(),
            }),
            Err(err) => {
                tracing::info!(error = %err, shortcut = %describe(Lang::En, *combo), "a shortcut is in use");
                refused.push(*combo);
            }
        }
    }

    table.retain(|entry| {
        let keep = wanted.iter().any(|(_, combo)| *combo == entry.combo);
        if !keep {
            // SAFETY: The registration was made on this same thread, so this
            // id is valid to release here.
            let _ = unsafe { UnregisterHotKey(None, entry.id) };
        }
        keep
    });

    refused
}

/// What a press does, called on the listener thread.
type OnPress = Arc<dyn Fn(ShortcutAction) + Send + Sync + 'static>;

/// `on_press`, ignoring every press while `suspended` is set.
fn guarded<F>(suspended: Arc<AtomicBool>, on_press: F) -> OnPress
where
    F: Fn(ShortcutAction) + Send + Sync + 'static,
{
    Arc::new(move |action| {
        if !suspended.load(Ordering::Acquire) {
            on_press(action);
        }
    })
}

/// The real [`Registrar`]: starts the listener thread the first time there is
/// something to register, and stops it when dropped, which releases every
/// combination back to the system.
struct ThreadRegistrar {
    on_press: OnPress,
    listener: Option<Listener>,
}

impl Registrar for ThreadRegistrar {
    fn sync(&mut self, wanted: &[Binding]) -> Result<Vec<HotkeyConfig>, SyncFailed> {
        if self.listener.is_none() {
            if wanted.is_empty() {
                return Ok(Vec::new());
            }
            self.listener = Listener::spawn(Arc::clone(&self.on_press));
        }
        match &self.listener {
            Some(listener) => listener.sync(wanted),
            None => {
                tracing::warn!("could not start the hotkey thread");
                Err(SyncFailed::WITHDRAWN)
            }
        }
    }

    fn queue(&mut self, wanted: &[Binding]) {
        if let Some(listener) = &self.listener {
            listener.queue(wanted);
        }
    }
}

// --------------------------------------------------------------- control

/// Why a shortcut could not be changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AssignError {
    /// Another of this application's shortcuts already uses the combination.
    Conflict(ShortcutAction),
    /// The combination has no modifier key.
    NoModifier,
    /// The system refused the combination: another application owns it.
    Unavailable,
    /// The shortcut thread could not be reached; nothing changed.
    Failed,
}

/// Whether one shortcut is working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    /// No combination is bound to it.
    Unbound,
    /// Bound and registered: pressing it works.
    Active,
    /// Bound, but the system refused the combination.
    Refused,
    /// Bound, and not registered for the moment: the shortcuts are paused
    /// while a new combination is being recorded, or were never started.
    Idle,
}

struct Control {
    shortcuts: ShortcutSet,
    /// The combinations of `shortcuts` the system refused at the last sync.
    refused: Vec<HotkeyConfig>,
    /// Whether the shortcuts have been handed to the system at all.
    started: bool,
    /// Every combination is released while the settings panel records a new
    /// one, so a combination this application already uses reaches the
    /// recorder — where it is reported as a conflict — instead of firing.
    paused: bool,
    registrar: Box<dyn Registrar>,
    /// A change was given up on but may still land; see [`Control::settle`].
    unsettled: bool,
}

impl Control {
    fn wanted(&self, shortcuts: &ShortcutSet) -> Vec<Binding> {
        if self.paused {
            Vec::new()
        } else {
            shortcuts.bindings()
        }
    }

    /// Registers what is wanted now, recording what was refused. A thread
    /// that cannot be reached counts as refusing everything: nothing is known
    /// to work.
    fn sync_current(&mut self) {
        let wanted = self.wanted(&self.shortcuts);
        self.refused = match self.sync(&wanted) {
            Ok(refused) => refused,
            Err(_) => wanted.iter().map(|(_, combo)| *combo).collect(),
        };
        self.settle();
    }

    /// Asks the registrar for `wanted`, remembering when a change it gave up
    /// on may still land.
    fn sync(&mut self, wanted: &[Binding]) -> Result<Vec<HotkeyConfig>, SyncFailed> {
        let outcome = self.registrar.sync(wanted);
        if let Err(SyncFailed { may_apply: true }) = outcome {
            self.unsettled = true;
        }
        outcome
    }

    /// After a change that may still land late, queues the state actually
    /// wanted behind it, so the late change can never be the last word — a
    /// late pause would otherwise leave every shortcut released.
    fn settle(&mut self) {
        if std::mem::take(&mut self.unsettled) {
            let wanted = self.wanted(&self.shortcuts);
            self.registrar.queue(&wanted);
        }
    }
}

/// Owns every global shortcut and what pressing each one does, so they can
/// be changed while the program runs.
///
/// The settings panel, the tray menu, the corner widget and the loop that
/// waits for the overlay all hold one of these; every registration is
/// released when the last of them goes away.
pub(crate) struct HotkeyControl {
    control: Mutex<Control>,
    /// Set while paused. Presses are ignored while it is, as a second guard
    /// in case a combination could not be released in time.
    suspended: Arc<AtomicBool>,
}

impl HotkeyControl {
    /// Creates a control that holds no registration yet. Call
    /// [`HotkeyControl::start`] to register the shortcuts.
    pub(crate) fn new<F>(shortcuts: ShortcutSet, on_press: F) -> Arc<Self>
    where
        F: Fn(ShortcutAction) + Send + Sync + 'static,
    {
        let suspended = Arc::new(AtomicBool::new(false));
        let on_press = guarded(Arc::clone(&suspended), on_press);
        Self::build(
            shortcuts,
            Box::new(ThreadRegistrar {
                on_press,
                listener: None,
            }),
            suspended,
        )
    }

    /// Creates a control that registers through `registrar`.
    #[cfg(test)]
    pub(crate) fn with_registrar(
        shortcuts: ShortcutSet,
        registrar: Box<dyn Registrar>,
    ) -> Arc<Self> {
        Self::build(shortcuts, registrar, Arc::new(AtomicBool::new(false)))
    }

    fn build(
        shortcuts: ShortcutSet,
        registrar: Box<dyn Registrar>,
        suspended: Arc<AtomicBool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            control: Mutex::new(Control {
                shortcuts,
                refused: Vec::new(),
                started: false,
                paused: false,
                registrar,
                unsettled: false,
            }),
            suspended,
        })
    }

    /// Registers every shortcut. Returns the ones that are not working —
    /// refused by the system, usually — which stay bound and are shown as
    /// unavailable rather than being dropped.
    pub(crate) fn start(&self) -> Vec<ShortcutAction> {
        let mut control = lock(&self.control);
        control.sync_current();
        control.started = true;
        control
            .shortcuts
            .bindings()
            .into_iter()
            .filter(|(_, combo)| control.refused.contains(combo))
            .map(|(action, _)| action)
            .collect()
    }

    /// Every shortcut, as bound now.
    pub(crate) fn shortcuts(&self) -> ShortcutSet {
        lock(&self.control).shortcuts.clone()
    }

    /// The panel's combination.
    pub(crate) fn config(&self) -> HotkeyConfig {
        lock(&self.control).shortcuts.open_panel
    }

    /// Whether the panel's shortcut works right now.
    pub(crate) fn is_registered(&self) -> bool {
        self.status(&ShortcutAction::OpenPanel) == Status::Active
    }

    pub(crate) fn status(&self, action: &ShortcutAction) -> Status {
        let control = lock(&self.control);
        match control.shortcuts.get(action) {
            None => Status::Unbound,
            Some(combo) if control.refused.contains(&combo) => Status::Refused,
            Some(_) if !control.started || control.paused => Status::Idle,
            Some(_) => Status::Active,
        }
    }

    /// Whether any bound shortcut is not working.
    pub(crate) fn any_refused(&self) -> bool {
        !lock(&self.control).refused.is_empty()
    }

    /// Binds `action` to `combo`, or with `None` unbinds it, and registers
    /// the result. Returns whether anything changed.
    ///
    /// A combination another shortcut uses, or one without a modifier, is
    /// refused before anything is registered. A new combination the system
    /// refuses — or a change the shortcut thread cannot be reached for —
    /// leaves every shortcut as it was, the old combination still working, so
    /// a shortcut that does not work is never bound. Any refusal leaves the
    /// shortcuts paused if they were; anything else resumes them.
    pub(crate) fn assign(
        &self,
        action: &ShortcutAction,
        combo: Option<HotkeyConfig>,
    ) -> Result<bool, AssignError> {
        let mut control = lock(&self.control);
        let mut next = control.shortcuts.clone();
        let changed = next.set(action, combo).map_err(|conflict| match conflict {
            ShortcutConflict::TakenBy(other) => AssignError::Conflict(other),
            ShortcutConflict::NoModifier => AssignError::NoModifier,
        })?;

        let resuming = control.paused || !control.started;
        if !changed && !resuming {
            return Ok(false);
        }

        let outcome = control.sync(&next.bindings());
        let refused = match outcome {
            Ok(refused) if !combo.is_some_and(|combo| refused.contains(&combo)) => refused,
            failed => {
                let previous = control.wanted(&control.shortcuts);
                if control.sync(&previous).is_err() {
                    tracing::warn!("could not restore the shortcuts after a failed change");
                }
                control.settle();
                return Err(match failed {
                    Err(_) => AssignError::Failed,
                    Ok(_) => AssignError::Unavailable,
                });
            }
        };

        control.shortcuts = next;
        control.refused = refused;
        control.started = true;
        control.paused = false;
        self.suspended.store(false, Ordering::Release);
        Ok(changed)
    }

    /// Puts a whole set of shortcuts in effect at once, as an import of the
    /// settings does: each stays bound whether or not the system takes it,
    /// and one it refuses is shown as unavailable, as at startup. The set
    /// has already been checked for conflicts by the backend.
    pub(crate) fn replace(&self, shortcuts: ShortcutSet) {
        let mut control = lock(&self.control);
        control.shortcuts = shortcuts;
        control.paused = false;
        self.suspended.store(false, Ordering::Release);
        control.sync_current();
        control.started = true;
    }

    /// Releases every combination until [`HotkeyControl::resume`], so the
    /// recorder can hear one this application already uses. Returns whether
    /// they were released; when they could not be, nothing is paused.
    pub(crate) fn pause(&self) -> bool {
        let mut control = lock(&self.control);
        if control.paused {
            return true;
        }
        self.suspended.store(true, Ordering::Release);
        if control.sync(&[]).is_err() {
            tracing::warn!("could not release the shortcuts for recording");
            self.suspended.store(false, Ordering::Release);
            // Not paused: if the release still lands, the shortcuts are
            // queued to be taken back right behind it.
            control.settle();
            return false;
        }
        control.paused = true;
        true
    }

    /// Takes every combination back after [`HotkeyControl::pause`]. Does
    /// nothing if the shortcuts are not paused.
    pub(crate) fn resume(&self) {
        let mut control = lock(&self.control);
        if !control.paused {
            return;
        }
        control.paused = false;
        self.suspended.store(false, Ordering::Release);
        control.sync_current();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(key: u32) -> HotkeyConfig {
        HotkeyConfig {
            ctrl: true,
            alt: true,
            shift: false,
            win: false,
            key,
        }
    }

    #[test]
    fn letters_map_to_their_ascii_codes() {
        assert_eq!(egui_key_to_vk(egui::Key::A), Some(0x41));
        assert_eq!(egui_key_to_vk(egui::Key::V), Some(0x56));
        assert_eq!(egui_key_to_vk(egui::Key::Z), Some(0x5A));
    }

    #[test]
    fn digits_map_to_their_ascii_codes() {
        assert_eq!(egui_key_to_vk(egui::Key::Num0), Some(0x30));
        assert_eq!(egui_key_to_vk(egui::Key::Num9), Some(0x39));
    }

    #[test]
    fn function_keys_run_from_the_f1_code() {
        assert_eq!(egui_key_to_vk(egui::Key::F1), Some(0x70));
        assert_eq!(egui_key_to_vk(egui::Key::F12), Some(0x7B));
    }

    #[test]
    fn named_keys_map_to_their_own_codes() {
        assert_eq!(egui_key_to_vk(egui::Key::Space), Some(0x20));
        assert_eq!(egui_key_to_vk(egui::Key::ArrowUp), Some(0x26));
    }

    #[test]
    fn a_key_outside_the_accepted_set_is_refused() {
        assert_eq!(egui_key_to_vk(egui::Key::Escape), None);
        assert_eq!(egui_key_to_vk(egui::Key::Backtick), None);
    }

    #[test]
    fn every_accepted_key_survives_the_round_trip() {
        let keys = LETTER_KEYS
            .iter()
            .chain(DIGIT_KEYS.iter())
            .chain(FUNCTION_KEYS.iter())
            .copied()
            .chain(NAMED_KEYS.iter().map(|(key, _, _)| *key));

        for key in keys {
            let vk = egui_key_to_vk(key).expect("an accepted key has a code");
            assert_ne!(
                key_name(Lang::En, vk),
                format!("Key 0x{vk:02X}"),
                "{key:?} has a code but no name"
            );
        }
    }

    #[test]
    fn a_shortcut_reads_the_way_it_is_printed() {
        assert_eq!(describe(Lang::En, HotkeyConfig::default()), "Ctrl+Alt+V");
        assert_eq!(
            describe(
                Lang::En,
                HotkeyConfig {
                    ctrl: false,
                    alt: false,
                    shift: true,
                    win: true,
                    key: 0x70,
                }
            ),
            "Shift+Win+F1"
        );
    }

    /// Keys are written the way each language's keyboards and Windows'
    /// own menus print them.
    #[test]
    fn a_shortcut_reads_the_way_each_language_prints_it() {
        let combo = HotkeyConfig {
            ctrl: true,
            alt: false,
            shift: true,
            win: false,
            key: u32::from(VK_SPACE.0),
        };
        assert_eq!(describe(Lang::En, combo), "Ctrl+Shift+Space");
        assert_eq!(describe(Lang::De, combo), "Strg+Umschalt+Leertaste");
        assert_eq!(describe(Lang::Fr, combo), "Ctrl+Maj+Espace");
        assert_eq!(describe(Lang::Es, combo), "Ctrl+Mayús+Espacio");
        assert_eq!(describe(Lang::Tr, combo), "Ctrl+Shift+Boşluk");
        assert_eq!(describe(Lang::Tr, HotkeyConfig::default()), "Ctrl+Alt+V");
        assert_eq!(describe(Lang::De, config(0xFF)), "Strg+Alt+Taste 0xFF");
    }

    #[test]
    fn an_unknown_key_is_shown_as_its_code() {
        assert_eq!(describe(Lang::En, config(0xFF)), "Ctrl+Alt+Key 0xFF");
    }

    #[test]
    fn a_combination_without_a_modifier_is_rejected() {
        assert!(has_modifier(HotkeyConfig::default()));
        assert!(!has_modifier(HotkeyConfig {
            ctrl: false,
            alt: false,
            shift: false,
            win: false,
            key: 0x56,
        }));
    }

    #[test]
    fn modifier_flags_always_include_no_repeat() {
        let flags = modifier_flags(HotkeyConfig::default());
        assert!(flags.contains(MOD_NOREPEAT));
        assert!(flags.contains(MOD_CONTROL));
        assert!(flags.contains(MOD_ALT));
        assert!(!flags.contains(MOD_SHIFT));
        assert!(!flags.contains(MOD_WIN));
    }

    fn device(id: &str) -> ShortcutAction {
        ShortcutAction::SwitchTo(Arc::from(id))
    }

    #[test]
    fn a_fresh_control_holds_no_registration() {
        let fake = FakeRegistrar::default();
        let control = HotkeyControl::with_registrar(ShortcutSet::default(), Box::new(fake.clone()));

        assert!(!control.is_registered());
        assert_eq!(control.status(&ShortcutAction::OpenPanel), Status::Idle);
        assert_eq!(control.config(), HotkeyConfig::default());
        assert!(fake.registered().is_empty());
    }

    #[test]
    fn starting_registers_every_shortcut_and_reports_the_refused_ones() {
        let fake = FakeRegistrar::default();
        fake.refuse(config(0x32));
        let mut shortcuts = ShortcutSet::default();
        shortcuts
            .set(&device("a"), Some(config(0x31)))
            .expect("free");
        shortcuts
            .set(&device("b"), Some(config(0x32)))
            .expect("free");
        let control = HotkeyControl::with_registrar(shortcuts, Box::new(fake.clone()));

        assert_eq!(control.start(), vec![device("b")]);
        assert_eq!(
            fake.registered(),
            vec![HotkeyConfig::default(), config(0x31)]
        );
        assert!(control.is_registered());
        assert_eq!(control.status(&device("a")), Status::Active);
        assert_eq!(control.status(&device("b")), Status::Refused);
        assert_eq!(
            control.status(&ShortcutAction::CycleDevice),
            Status::Unbound
        );
        assert!(control.any_refused());
    }

    #[test]
    fn assigning_registers_the_new_combination_and_releases_the_old() {
        let fake = FakeRegistrar::default();
        let control = HotkeyControl::with_registrar(ShortcutSet::default(), Box::new(fake.clone()));
        control.start();

        assert_eq!(control.assign(&device("a"), Some(config(0x31))), Ok(true));
        assert_eq!(control.assign(&device("a"), Some(config(0x33))), Ok(true));
        assert_eq!(
            fake.registered(),
            vec![HotkeyConfig::default(), config(0x33)]
        );

        assert_eq!(control.assign(&device("a"), None), Ok(true));
        assert_eq!(fake.registered(), vec![HotkeyConfig::default()]);
        assert_eq!(control.assign(&device("a"), None), Ok(false));
    }

    #[test]
    fn a_combination_another_shortcut_uses_is_refused_before_registering() {
        let fake = FakeRegistrar::default();
        let control = HotkeyControl::with_registrar(ShortcutSet::default(), Box::new(fake.clone()));
        control.start();
        let syncs = fake.syncs();

        assert_eq!(
            control.assign(&device("a"), Some(HotkeyConfig::default())),
            Err(AssignError::Conflict(ShortcutAction::OpenPanel))
        );
        assert_eq!(fake.syncs(), syncs, "the system was not asked");
        assert_eq!(control.status(&device("a")), Status::Unbound);
    }

    /// A combination another application owns is never bound, and the
    /// shortcut it was meant to replace keeps working.
    #[test]
    fn a_combination_the_system_refuses_leaves_the_old_one_working() {
        let fake = FakeRegistrar::default();
        fake.refuse(config(0x39));
        let control = HotkeyControl::with_registrar(ShortcutSet::default(), Box::new(fake.clone()));
        control.start();

        assert_eq!(
            control.assign(&ShortcutAction::OpenPanel, Some(config(0x39))),
            Err(AssignError::Unavailable)
        );
        assert_eq!(control.config(), HotkeyConfig::default());
        assert!(control.is_registered());
        assert_eq!(fake.registered(), vec![HotkeyConfig::default()]);
    }

    /// A shortcut thread that cannot be reached never passes for one that
    /// did what it was asked.
    #[test]
    fn an_unreachable_thread_is_reported_and_changes_nothing() {
        let fake = FakeRegistrar::default();
        fake.set_unreachable(true);
        let control = HotkeyControl::with_registrar(ShortcutSet::default(), Box::new(fake.clone()));

        assert_eq!(control.start(), vec![ShortcutAction::OpenPanel]);
        assert_eq!(control.status(&ShortcutAction::OpenPanel), Status::Refused);
        assert_eq!(
            control.assign(&device("a"), Some(config(0x31))),
            Err(AssignError::Failed)
        );
        assert_eq!(control.status(&device("a")), Status::Unbound);
        assert!(
            !control.pause(),
            "a pause that released nothing is not a pause"
        );

        fake.set_unreachable(false);
        control.resume();
        assert!(control.pause());
        assert!(fake.registered().is_empty());
        control.resume();
        assert_eq!(fake.registered(), vec![HotkeyConfig::default()]);
        assert!(control.is_registered());
    }

    #[test]
    fn presses_are_ignored_while_suspended() {
        let pressed = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&pressed);
        let suspended = Arc::new(AtomicBool::new(false));
        let on_press = guarded(Arc::clone(&suspended), move |action| {
            lock(&seen).push(action);
        });

        on_press(ShortcutAction::CycleDevice);
        suspended.store(true, Ordering::Release);
        on_press(ShortcutAction::OpenPanel);
        assert_eq!(*lock(&pressed), vec![ShortcutAction::CycleDevice]);
    }

    fn request(slot: &Slot) -> Receiver<Vec<HotkeyConfig>> {
        let (reply, answer) = crossbeam_channel::bounded(1);
        *lock(slot) = Some(SyncRequest {
            wanted: Vec::new(),
            reply,
        });
        answer
    }

    /// A request the thread never took is withdrawn at the deadline, so it
    /// cannot be applied once it has been given up on.
    #[test]
    fn a_request_never_taken_is_withdrawn() {
        let slot: Slot = Arc::new(Mutex::new(None));
        let answer = request(&slot);

        let outcome = await_answer(
            &slot,
            &answer,
            Duration::from_millis(10),
            Duration::from_millis(10),
        );

        assert_eq!(outcome, Err(SyncFailed::WITHDRAWN));
        assert!(
            lock(&slot).is_none(),
            "nothing is left for the thread to apply"
        );
    }

    /// A request the thread took before the deadline but answers after it is
    /// being applied: its answer is waited for rather than given up on.
    #[test]
    fn a_request_taken_but_answered_late_is_waited_for() {
        let slot: Slot = Arc::new(Mutex::new(None));
        let answer = request(&slot);
        let taken = lock(&slot).take().expect("the request");
        let (taken_tx, taken_rx) = crossbeam_channel::bounded::<()>(1);
        let listener = std::thread::spawn(move || {
            let _ = taken_tx.send(());
            std::thread::sleep(Duration::from_millis(100));
            let _ = taken.reply.send(vec![config(0x31)]);
        });
        taken_rx.recv().expect("taken");

        let outcome = await_answer(
            &slot,
            &answer,
            Duration::from_millis(10),
            Duration::from_secs(10),
        );

        assert_eq!(outcome, Ok(vec![config(0x31)]));
        listener.join().expect("listener");
    }

    /// A request the thread took and then stalled on is not waited for
    /// forever: the wait ends, reporting that the change may still land.
    #[test]
    fn a_stalled_request_ends_the_wait_at_its_deadline() {
        let slot: Slot = Arc::new(Mutex::new(None));
        let answer = request(&slot);
        // Taken, and never answered while the test waits.
        let taken = lock(&slot).take().expect("the request");

        let started = std::time::Instant::now();
        let outcome = await_answer(
            &slot,
            &answer,
            Duration::from_millis(10),
            Duration::from_millis(20),
        );

        assert_eq!(outcome, Err(SyncFailed { may_apply: true }));
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(taken);
    }

    /// A pause given up on that may still land is followed by the state
    /// actually wanted, so a late release can never be the last word.
    #[test]
    fn a_late_pause_is_followed_by_the_shortcuts_being_queued_back() {
        let fake = FakeRegistrar::default();
        let control = HotkeyControl::with_registrar(ShortcutSet::default(), Box::new(fake.clone()));
        control.start();
        fake.set_late(true);

        assert!(!control.pause());

        assert_eq!(fake.queued(), vec![vec![HotkeyConfig::default()]]);
        assert_eq!(control.status(&ShortcutAction::OpenPanel), Status::Active);
    }

    #[test]
    fn a_new_id_never_reuses_a_live_one() {
        let entry = |id| Entry {
            id,
            combo: config(0x31),
            action: ShortcutAction::OpenPanel,
        };
        let table = vec![entry(1), entry(2), entry(MAX_HOTKEY_ID)];

        let mut next = MAX_HOTKEY_ID;
        assert_eq!(
            next_free_id(&table, &mut next),
            Some(3),
            "wraps past the live ones"
        );
        assert_eq!(next, 4);

        let mut next = 2;
        assert_eq!(next_free_id(&table, &mut next), Some(3));
    }

    #[test]
    fn pausing_releases_everything_until_resumed_or_assigned() {
        let fake = FakeRegistrar::default();
        let control = HotkeyControl::with_registrar(ShortcutSet::default(), Box::new(fake.clone()));
        control.start();
        control
            .assign(&device("a"), Some(config(0x31)))
            .expect("free");

        control.pause();
        assert!(fake.registered().is_empty());
        assert_eq!(control.status(&device("a")), Status::Idle);
        control.resume();
        assert_eq!(
            fake.registered(),
            vec![HotkeyConfig::default(), config(0x31)]
        );

        // A refused recording stays paused; a stored one resumes.
        fake.refuse(config(0x39));
        control.pause();
        assert_eq!(
            control.assign(&device("b"), Some(config(0x39))),
            Err(AssignError::Unavailable)
        );
        assert!(fake.registered().is_empty(), "still recording");
        assert_eq!(control.assign(&device("b"), Some(config(0x32))), Ok(true));
        assert_eq!(
            fake.registered(),
            vec![HotkeyConfig::default(), config(0x31), config(0x32)]
        );

        // Recording the combination already bound resumes too.
        control.pause();
        assert_eq!(control.assign(&device("b"), Some(config(0x32))), Ok(false));
        assert_eq!(fake.registered().len(), 3);
    }
}

/// A [`Registrar`] that never touches the machine's hotkey table: it accepts
/// every combination except the ones it is told to refuse, and remembers
/// what is registered.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct FakeRegistrar {
    state: Arc<Mutex<FakeState>>,
}

#[cfg(test)]
#[derive(Default)]
struct FakeState {
    refused: Vec<HotkeyConfig>,
    registered: Vec<HotkeyConfig>,
    syncs: usize,
    /// Every sync fails as if the thread could not be reached.
    unreachable: bool,
    /// Every sync fails as if the thread took it and stalled.
    late: bool,
    /// What was queued without waiting, in order.
    queued: Vec<Vec<HotkeyConfig>>,
}

#[cfg(test)]
impl FakeRegistrar {
    pub(crate) fn refuse(&self, combo: HotkeyConfig) {
        lock(&self.state).refused.push(combo);
    }

    pub(crate) fn registered(&self) -> Vec<HotkeyConfig> {
        lock(&self.state).registered.clone()
    }

    pub(crate) fn syncs(&self) -> usize {
        lock(&self.state).syncs
    }

    pub(crate) fn set_unreachable(&self, unreachable: bool) {
        lock(&self.state).unreachable = unreachable;
    }

    pub(crate) fn set_late(&self, late: bool) {
        lock(&self.state).late = late;
    }

    pub(crate) fn queued(&self) -> Vec<Vec<HotkeyConfig>> {
        lock(&self.state).queued.clone()
    }
}

#[cfg(test)]
impl Registrar for FakeRegistrar {
    fn sync(&mut self, wanted: &[Binding]) -> Result<Vec<HotkeyConfig>, SyncFailed> {
        let mut state = lock(&self.state);
        state.syncs += 1;
        if state.unreachable {
            return Err(SyncFailed::WITHDRAWN);
        }
        if state.late {
            return Err(SyncFailed { may_apply: true });
        }
        let (refused, accepted): (Vec<HotkeyConfig>, Vec<HotkeyConfig>) = wanted
            .iter()
            .map(|(_, combo)| *combo)
            .partition(|combo| state.refused.contains(combo));
        state.registered = accepted;
        Ok(refused)
    }

    fn queue(&mut self, wanted: &[Binding]) {
        let combos: Vec<HotkeyConfig> = wanted.iter().map(|(_, combo)| *combo).collect();
        let mut state = lock(&self.state);
        state.queued.push(combos.clone());
        state.registered = combos;
    }
}
