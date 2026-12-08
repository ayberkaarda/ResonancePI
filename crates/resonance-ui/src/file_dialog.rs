//! The system's own Save and Open dialogs, for exporting and importing the
//! saved profiles.
//!
//! A dialog is modal and runs its own message loop until the user answers, so
//! it is always shown from a worker thread, never from the overlay's: the
//! panel keeps drawing while it is up. It is owned by the overlay's window,
//! which keeps it above the always-on-top panel and disables the panel until
//! it closes.
//!
//! A window handle is only a number: once the window is destroyed, Windows
//! may give it to another window, of any process. A dialog shown with such
//! a handle would be owned by that window and disable it. So the dialog
//! *pins* its owner ([`DialogOwner::pin`]) before it reads the handle and
//! until `Show` returns, and the panel closes its window only after letting
//! it go ([`DialogOwner::release`]), which fails while a dialog holds it: a
//! close asked for meanwhile waits until the dialog has closed. A panel that
//! has already let its window go publishes none, and the dialog is shown
//! without an owner. The pinned handle is still checked (`IsWindow`, and
//! that it belongs to this process) right before `Show`, for a window that
//! went away by another path than the panel's own close (the process
//! ending, say); on any doubt the dialog has no owner. It may then open
//! behind the always-on-top panel, which is better than attaching it to a
//! window that is not ours.
//!
//! Everything that uses a dialog goes through [`FileDialogs`], so the panel's
//! flows can be tested with a stand-in that answers at once and never shows
//! anything.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use crate::i18n::Lang;

/// The overlay's window as the dialogs see it; shared with the worker so it
/// reads the owner as it is when the dialog is shown.
pub(crate) type OwnerWindow = std::sync::Arc<DialogOwner>;

/// The window that owns the file dialogs, and how many open dialogs it
/// owns. See the module documentation.
#[derive(Default)]
pub(crate) struct DialogOwner {
    state: Mutex<OwnerState>,
}

#[derive(Default)]
struct OwnerState {
    /// The overlay's window, zero when there is none to own a dialog.
    window: isize,
    /// The window of each dialog shown, or about to be, with it as owner:
    /// one entry per dialog. A dialog left open by a panel that is gone
    /// holds that panel's window only, never the next one's.
    pins: Vec<isize>,
}

impl DialogOwner {
    fn state(&self) -> MutexGuard<'_, OwnerState> {
        // Two plain numbers: nothing a panic could leave half-changed.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Records the overlay's window, or zero once it is gone.
    pub(crate) fn publish(&self, window: isize) {
        self.state().window = window;
    }

    /// Lets the window go so it can close, unless a dialog it owns is open;
    /// `false` then, and the window must be kept until the dialog closes.
    /// A window let go owns no new dialog.
    pub(crate) fn release(&self) -> bool {
        let mut state = self.state();
        if state.window != 0 && state.pins.contains(&state.window) {
            return false;
        }
        state.window = 0;
        true
    }

    /// Whether a dialog owned by the window in effect is open.
    pub(crate) fn is_pinned(&self) -> bool {
        let state = self.state();
        state.window != 0 && state.pins.contains(&state.window)
    }

    /// Takes the window as a dialog's owner until the pin is dropped, or
    /// `None` when there is none.
    pub(crate) fn pin(&self) -> Option<OwnerPin<'_>> {
        let mut state = self.state();
        if state.window == 0 {
            return None;
        }
        let window = state.window;
        state.pins.push(window);
        Some(OwnerPin {
            owner: self,
            window: state.window,
        })
    }
}

/// A window held as a dialog's owner; let go when dropped.
pub(crate) struct OwnerPin<'a> {
    owner: &'a DialogOwner,
    window: isize,
}

impl OwnerPin<'_> {
    pub(crate) fn window(&self) -> isize {
        self.window
    }
}

impl Drop for OwnerPin<'_> {
    fn drop(&mut self) {
        let mut state = self.owner.state();
        if let Some(at) = state.pins.iter().position(|w| *w == self.window) {
            state.pins.swap_remove(at);
        }
    }
}

/// Shows the Save and Open dialogs.
pub(crate) trait FileDialogs: Send + Sync {
    /// Asks where to save, suggesting `file_name`, with the dialog's title
    /// and file types in `lang`. `Ok(None)` when the user cancelled.
    fn save_path(
        &self,
        owner: &DialogOwner,
        file_name: &str,
        lang: Lang,
    ) -> Result<Option<PathBuf>, String>;

    /// Asks which file to open, likewise in `lang`. `Ok(None)` when the user
    /// cancelled.
    fn open_path(&self, owner: &DialogOwner, lang: Lang) -> Result<Option<PathBuf>, String>;
}

/// The common item dialogs (`IFileSaveDialog`, `IFileOpenDialog`), each
/// shown on the calling thread in its own single-threaded apartment.
pub(crate) struct NativeDialogs;

impl FileDialogs for NativeDialogs {
    fn save_path(
        &self,
        owner: &DialogOwner,
        file_name: &str,
        lang: Lang,
    ) -> Result<Option<PathBuf>, String> {
        native::show(owner, native::Kind::Save { file_name }, lang)
    }

    fn open_path(&self, owner: &DialogOwner, lang: Lang) -> Result<Option<PathBuf>, String> {
        native::show(owner, native::Kind::Open, lang)
    }
}

mod native {
    use std::path::PathBuf;

    use super::DialogOwner;

    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{
        FileOpenDialog, FileSaveDialog, IFileDialog, IFileOpenDialog, IFileSaveDialog,
        FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST,
        SIGDN_FILESYSPATH,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow};

    use crate::i18n::{self, Key, Lang};

    pub(super) enum Kind<'a> {
        Save { file_name: &'a str },
        Open,
    }

    /// Enters a single-threaded apartment for the dialog and leaves it
    /// again; a thread that cannot enter one shows nothing and says so.
    pub(super) fn show(
        owner: &DialogOwner,
        kind: Kind<'_>,
        lang: Lang,
    ) -> Result<Option<PathBuf>, String> {
        // SAFETY: Called on a thread that is about to show a dialog and has
        // no other COM state; balanced below when it succeeded.
        let entered =
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        if let Err(err) = entered.ok() {
            return Err(format!("COM could not be initialised: {}", err.message()));
        }
        let result = run(owner, &kind, lang);
        // SAFETY: Balances the successful CoInitializeEx above, on the same
        // thread, after every interface it created was released.
        unsafe { CoUninitialize() };
        result.map_err(|err| err.message())
    }

    /// The pinned window, if it still exists and is still this process's;
    /// `None` on any doubt, and the dialog is shown without an owner.
    fn live_owner(raw: isize) -> Option<HWND> {
        if raw == 0 {
            return None;
        }
        let hwnd = HWND(raw as *mut core::ffi::c_void);
        let mut process = 0u32;
        // SAFETY: Both only read the handle, whatever window it names now.
        let alive = unsafe { IsWindow(Some(hwnd)) }.as_bool()
            && unsafe { GetWindowThreadProcessId(hwnd, Some(&mut process)) } != 0;
        (alive && process == std::process::id()).then_some(hwnd)
    }

    fn run(
        owner: &DialogOwner,
        kind: &Kind<'_>,
        lang: Lang,
    ) -> windows::core::Result<Option<PathBuf>> {
        // Held until the dialog has closed: the filter names point into them.
        let profiles = HSTRING::from(i18n::tr(lang, Key::FilterProfiles));
        let all_files = HSTRING::from(i18n::tr(lang, Key::FilterAllFiles));
        let filters = [
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(profiles.as_ptr()),
                pszSpec: w!("*.json"),
            },
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(all_files.as_ptr()),
                pszSpec: w!("*.*"),
            },
        ];
        // SAFETY: Plain COM calls on interfaces created and released on this
        // thread, inside the apartment `show` entered.
        unsafe {
            let dialog: IFileDialog = match kind {
                Kind::Save { file_name } => {
                    let save: IFileSaveDialog =
                        CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
                    save.SetFileName(&HSTRING::from(*file_name))?;
                    save.SetTitle(&HSTRING::from(i18n::tr(lang, Key::ExportProfiles)))?;
                    let options = save.GetOptions()?;
                    save.SetOptions(options | FOS_FORCEFILESYSTEM | FOS_OVERWRITEPROMPT)?;
                    save.into()
                }
                Kind::Open => {
                    let open: IFileOpenDialog =
                        CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
                    open.SetTitle(&HSTRING::from(i18n::tr(lang, Key::ImportProfiles)))?;
                    let options = open.GetOptions()?;
                    open.SetOptions(
                        options | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST | FOS_PATHMUSTEXIST,
                    )?;
                    open.into()
                }
            };
            dialog.SetFileTypes(&filters)?;
            dialog.SetFileTypeIndex(1)?;
            dialog.SetDefaultExtension(w!("json"))?;

            // Pinned from before the handle is checked until the dialog has
            // closed, so the panel cannot close the window in between.
            let pin = owner.pin();
            let shown = dialog.Show(live_owner(pin.as_ref().map_or(0, |pin| pin.window())));
            drop(pin);
            if let Err(err) = shown {
                if err.code() == ERROR_CANCELLED.to_hresult() {
                    return Ok(None);
                }
                return Err(err);
            }
            let item = dialog.GetResult()?;
            let name = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = name.to_string();
            CoTaskMemFree(Some(name.0 as *const core::ffi::c_void));
            Ok(Some(PathBuf::from(path.map_err(|_| {
                windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL)
            })?)))
        }
    }
}

/// A stand-in that answers every dialog from a script and shows nothing.
#[cfg(test)]
pub(crate) mod fake {
    use crate::i18n::Lang;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use super::{DialogOwner, FileDialogs};

    /// What a scripted dialog answers.
    #[derive(Debug, Clone)]
    pub(crate) enum Answer {
        Path(PathBuf),
        Cancel,
        Fail(String),
    }

    #[derive(Default)]
    pub(crate) struct FakeDialogs {
        answers: Mutex<Vec<Answer>>,
        /// The file names the Save dialog suggested, in order.
        pub(crate) suggested: Mutex<Vec<String>>,
    }

    impl FakeDialogs {
        pub(crate) fn answering(answers: Vec<Answer>) -> Self {
            Self {
                answers: Mutex::new(answers),
                suggested: Mutex::new(Vec::new()),
            }
        }

        fn next(&self) -> Result<Option<PathBuf>, String> {
            let mut answers = self.answers.lock().unwrap();
            match (!answers.is_empty()).then(|| answers.remove(0)) {
                Some(Answer::Path(path)) => Ok(Some(path)),
                Some(Answer::Fail(err)) => Err(err),
                Some(Answer::Cancel) | None => Ok(None),
            }
        }
    }

    impl FileDialogs for FakeDialogs {
        fn save_path(
            &self,
            _owner: &DialogOwner,
            file_name: &str,
            _lang: Lang,
        ) -> Result<Option<PathBuf>, String> {
            self.suggested.lock().unwrap().push(file_name.to_owned());
            self.next()
        }

        fn open_path(&self, _owner: &DialogOwner, _lang: Lang) -> Result<Option<PathBuf>, String> {
            self.next()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::DialogOwner;

    /// A dialog pins its owner: the panel cannot let its window go while
    /// one is open, and a window that was let go owns no new dialog.
    #[test]
    fn a_window_that_owns_an_open_dialog_is_kept() {
        let owner = DialogOwner::default();
        assert!(owner.pin().is_none(), "no window, no owner");

        owner.publish(42);
        let pin = owner.pin().expect("the window is published");
        assert_eq!(pin.window(), 42);
        assert!(!owner.release(), "kept while the dialog is open");
        assert_eq!(owner.pin().map(|second| second.window()), Some(42));

        drop(pin);
        assert!(owner.release(), "free once the dialog has closed");
        assert!(owner.pin().is_none(), "a window let go owns no dialog");
    }

    /// A window that went away without being let go (the panel's state
    /// dropped) is withdrawn whatever is pinned.
    #[test]
    fn a_window_that_is_gone_is_withdrawn() {
        let owner = DialogOwner::default();
        owner.publish(7);
        let _pin = owner.pin().unwrap();
        owner.publish(0);
        assert!(owner.pin().is_none());
    }

    /// A dialog still open from a panel that is gone holds only that
    /// panel's window, never the next panel's.
    #[test]
    fn a_dialog_holds_only_its_own_window() {
        let owner = DialogOwner::default();
        owner.publish(1);
        let old = owner.pin().unwrap();
        owner.publish(0);
        owner.publish(2);
        assert!(!owner.is_pinned(), "the new window owns no dialog");
        assert!(
            owner.release(),
            "the old dialog does not hold the new window"
        );

        owner.publish(2);
        let new = owner.pin().unwrap();
        assert!(owner.is_pinned());
        assert!(!owner.release());
        drop(old);
        assert!(
            !owner.release(),
            "the new window's own dialog still holds it"
        );
        drop(new);
        assert!(owner.release());
    }
}
