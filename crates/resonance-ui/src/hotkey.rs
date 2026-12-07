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

use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crossbeam_channel::Sender;
use resonance_core::messages::{HotkeyConfig, ShortcutAction, ShortcutConflict, ShortcutSet};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN, VIRTUAL_KEY, VK_0, VK_A, VK_BACK, VK_DELETE, VK_DOWN, VK_END, VK_F1,
    VK_HOME, VK_INSERT, VK_LEFT, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PeekMessageW, PostThreadMessageW, MSG, PM_NOREMOVE, WM_APP, WM_HOTKEY, WM_QUIT,
};

use crate::app::lock;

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
const NAMED_KEYS: [(egui::Key, VIRTUAL_KEY, &str); 14] = {
    use egui::Key as K;
    [
        (K::Space, VK_SPACE, "Space"),
        (K::Tab, VK_TAB, "Tab"),
        (K::Enter, VK_RETURN, "Enter"),
        (K::Backspace, VK_BACK, "Backspace"),
        (K::Insert, VK_INSERT, "Insert"),
        (K::Delete, VK_DELETE, "Delete"),
        (K::Home, VK_HOME, "Home"),
        (K::End, VK_END, "End"),
        (K::PageUp, VK_PRIOR, "Page Up"),
        (K::PageDown, VK_NEXT, "Page Down"),
        (K::ArrowLeft, VK_LEFT, "Left"),
        (K::ArrowRight, VK_RIGHT, "Right"),
        (K::ArrowUp, VK_UP, "Up"),
        (K::ArrowDown, VK_DOWN, "Down"),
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

/// Names one virtual-key code.
///
/// A code outside the set the recorder accepts is shown as its number rather
/// than dropped, so a shortcut saved by a later version is still described
/// honestly instead of appearing blank.
fn key_name(vk: u32) -> String {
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
        return (*name).to_owned();
    }

    format!("Key 0x{vk:02X}")
}

/// Writes a shortcut the way it is printed on a keyboard, e.g. `Ctrl+Alt+V`.
pub(crate) fn describe(config: HotkeyConfig) -> String {
    let mut text = String::new();

    for (held, name) in [
        (config.ctrl, "Ctrl"),
        (config.alt, "Alt"),
        (config.shift, "Shift"),
        (config.win, "Win"),
    ] {
        if held {
            text.push_str(name);
            text.push('+');
        }
    }

    text.push_str(&key_name(config.key));
    text
}

/// Whether the combination carries at least one modifier.
///
/// A shortcut without one takes that key away from every other application on
/// the desktop, so the recorder refuses to store it.
pub(crate) fn has_modifier(config: HotkeyConfig) -> bool {
    config.ctrl || config.alt || config.shift || config.win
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
/// newest request on its channel.
const WM_HOTKEY_SYNC: u32 = WM_APP + 1;

/// Highest id an application may give `RegisterHotKey`; ids above it belong
/// to shared libraries.
const MAX_HOTKEY_ID: i32 = 0xBFFF;

/// A combination and what pressing it does.
pub(crate) type Binding = (ShortcutAction, HotkeyConfig);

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
    fn sync(&mut self, wanted: &[Binding]) -> Vec<HotkeyConfig>;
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

/// The thread that owns every registration. `RegisterHotKey` delivers
/// `WM_HOTKEY` to the queue of the thread that registered the combination,
/// so registering and pumping have to happen on the same thread; it sleeps
/// in `GetMessageW` between presses and costs nothing while idle.
struct Listener {
    thread_id: u32,
    requests: Sender<SyncRequest>,
    handle: Option<JoinHandle<()>>,
}

impl Listener {
    fn spawn(on_press: OnPress) -> Option<Self> {
        let (ready_tx, ready_rx) = crossbeam_channel::bounded::<u32>(1);
        let (requests, request_rx) = crossbeam_channel::unbounded::<SyncRequest>();

        let handle = std::thread::Builder::new()
            .name("resonance-hotkey".into())
            .spawn(move || {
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
                        while let Ok(request) = request_rx.try_recv() {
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
                thread_id,
                requests,
                handle: Some(handle),
            }),
            Err(_) => {
                let _ = handle.join();
                None
            }
        }
    }

    /// Hands `wanted` to the thread and waits for its answer. Every
    /// combination counts as refused if the thread cannot be reached.
    fn sync(&self, wanted: &[Binding]) -> Vec<HotkeyConfig> {
        let all_refused = || wanted.iter().map(|(_, combo)| *combo).collect();
        let (reply, answer) = crossbeam_channel::bounded(1);
        let request = SyncRequest {
            wanted: wanted.to_vec(),
            reply,
        };
        if self.requests.send(request).is_err() {
            return all_refused();
        }

        // SAFETY: Posting a parameterless message to the listener thread's
        // queue. The id was captured on that thread, which is joined only in
        // `drop`, so it cannot have been recycled yet.
        let posted =
            unsafe { PostThreadMessageW(self.thread_id, WM_HOTKEY_SYNC, WPARAM(0), LPARAM(0)) };
        if posted.is_err() {
            tracing::warn!("could not reach the hotkey thread");
            return all_refused();
        }

        answer.recv().unwrap_or_else(|_| all_refused())
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // SAFETY: Posting WM_QUIT to the listener thread's queue. The id was
        // captured on that thread and the thread is still alive because we are
        // about to join it, so the id cannot have been recycled yet.
        let posted = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };

        if posted.is_err() {
            tracing::warn!("could not signal the hotkey thread to stop");
        }

        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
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

        let id = *next_id;
        *next_id = if id >= MAX_HOTKEY_ID { 1 } else { id + 1 };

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
                tracing::info!(error = %err, shortcut = %describe(*combo), "a shortcut is in use");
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

/// The real [`Registrar`]: starts the listener thread the first time there is
/// something to register, and stops it when dropped, which releases every
/// combination back to the system.
struct ThreadRegistrar {
    on_press: OnPress,
    listener: Option<Listener>,
}

impl Registrar for ThreadRegistrar {
    fn sync(&mut self, wanted: &[Binding]) -> Vec<HotkeyConfig> {
        if self.listener.is_none() {
            if wanted.is_empty() {
                return Vec::new();
            }
            self.listener = Listener::spawn(Arc::clone(&self.on_press));
        }
        match &self.listener {
            Some(listener) => listener.sync(wanted),
            None => {
                tracing::warn!("could not start the hotkey thread");
                wanted.iter().map(|(_, combo)| *combo).collect()
            }
        }
    }
}

// --------------------------------------------------------------- control

/// Why a shortcut could not be changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AssignError {
    /// Another of this application's shortcuts already uses the combination.
    Conflict(ShortcutAction),
    /// The system refused the combination: another application owns it.
    Unavailable,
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
}

impl Control {
    fn wanted(&self, shortcuts: &ShortcutSet) -> Vec<Binding> {
        if self.paused {
            Vec::new()
        } else {
            shortcuts.bindings()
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
}

impl HotkeyControl {
    /// Creates a control that holds no registration yet. Call
    /// [`HotkeyControl::start`] to register the shortcuts.
    pub(crate) fn new<F>(shortcuts: ShortcutSet, on_press: F) -> Arc<Self>
    where
        F: Fn(ShortcutAction) + Send + Sync + 'static,
    {
        Self::with_registrar(
            shortcuts,
            Box::new(ThreadRegistrar {
                on_press: Arc::new(on_press),
                listener: None,
            }),
        )
    }

    /// Creates a control that registers through `registrar`.
    pub(crate) fn with_registrar(
        shortcuts: ShortcutSet,
        registrar: Box<dyn Registrar>,
    ) -> Arc<Self> {
        Arc::new(Self {
            control: Mutex::new(Control {
                shortcuts,
                refused: Vec::new(),
                started: false,
                paused: false,
                registrar,
            }),
        })
    }

    /// Registers every shortcut. Returns the ones the system refused, which
    /// stay bound — and shown as unavailable — rather than being dropped.
    pub(crate) fn start(&self) -> Vec<ShortcutAction> {
        let mut control = lock(&self.control);
        let wanted = control.wanted(&control.shortcuts);
        control.refused = control.registrar.sync(&wanted);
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

    /// Whether any bound shortcut was refused by the system.
    pub(crate) fn any_refused(&self) -> bool {
        !lock(&self.control).refused.is_empty()
    }

    /// Binds `action` to `combo`, or with `None` unbinds it, and registers
    /// the result. Returns whether anything changed.
    ///
    /// A combination another shortcut uses is refused before anything is
    /// registered. A new combination the system refuses leaves every shortcut
    /// as it was — the old combination keeps working — so a shortcut that
    /// does not work is never bound. Either refusal leaves the shortcuts
    /// paused if they were; anything else resumes them.
    pub(crate) fn assign(
        &self,
        action: &ShortcutAction,
        combo: Option<HotkeyConfig>,
    ) -> Result<bool, AssignError> {
        let mut control = lock(&self.control);
        let mut next = control.shortcuts.clone();
        let changed = next.set(action, combo).map_err(|conflict| match conflict {
            ShortcutConflict::TakenBy(other) => AssignError::Conflict(other),
        })?;

        let resuming = control.paused || !control.started;
        if !changed && !resuming {
            return Ok(false);
        }

        let refused = control.registrar.sync(&next.bindings());
        if combo.is_some_and(|combo| refused.contains(&combo)) {
            let previous = control.wanted(&control.shortcuts);
            control.registrar.sync(&previous);
            return Err(AssignError::Unavailable);
        }

        control.shortcuts = next;
        control.refused = refused;
        control.started = true;
        control.paused = false;
        Ok(changed)
    }

    /// Releases every combination until [`HotkeyControl::resume`], so the
    /// recorder can hear one this application already uses.
    pub(crate) fn pause(&self) {
        let mut control = lock(&self.control);
        if control.paused {
            return;
        }
        control.paused = true;
        control.registrar.sync(&[]);
    }

    /// Takes every combination back after [`HotkeyControl::pause`]. Does
    /// nothing if the shortcuts are not paused.
    pub(crate) fn resume(&self) {
        let mut control = lock(&self.control);
        if !control.paused {
            return;
        }
        control.paused = false;
        let wanted = control.wanted(&control.shortcuts);
        control.refused = control.registrar.sync(&wanted);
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
                key_name(vk),
                format!("Key 0x{vk:02X}"),
                "{key:?} has a code but no name"
            );
        }
    }

    #[test]
    fn a_shortcut_reads_the_way_it_is_printed() {
        assert_eq!(describe(HotkeyConfig::default()), "Ctrl+Alt+V");
        assert_eq!(
            describe(HotkeyConfig {
                ctrl: false,
                alt: false,
                shift: true,
                win: true,
                key: 0x70,
            }),
            "Shift+Win+F1"
        );
    }

    #[test]
    fn an_unknown_key_is_shown_as_its_code() {
        assert_eq!(describe(config(0xFF)), "Ctrl+Alt+Key 0xFF");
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
}

#[cfg(test)]
impl Registrar for FakeRegistrar {
    fn sync(&mut self, wanted: &[Binding]) -> Vec<HotkeyConfig> {
        let mut state = lock(&self.state);
        state.syncs += 1;
        let (refused, accepted): (Vec<HotkeyConfig>, Vec<HotkeyConfig>) = wanted
            .iter()
            .map(|(_, combo)| *combo)
            .partition(|combo| state.refused.contains(combo));
        state.registered = accepted;
        refused
    }
}
