//! The system's own Save and Open dialogs, for exporting and importing the
//! saved profiles.
//!
//! A dialog is modal and runs its own message loop until the user answers, so
//! it is always shown from a worker thread, never from the overlay's: the
//! panel keeps drawing while it is up. It is owned by the overlay's window,
//! which keeps it above the always-on-top panel and disables the panel until
//! it closes. The owner is read and checked right before the dialog is
//! shown: the panel may have closed since the worker started, and a handle
//! it left behind may name another window by then.
//!
//! Everything that uses a dialog goes through [`FileDialogs`], so the panel's
//! flows can be tested with a stand-in that answers at once and never shows
//! anything.

use std::path::PathBuf;
use std::sync::atomic::AtomicIsize;

use crate::i18n::Lang;

/// The overlay's window while it exists, zero otherwise; shared with the
/// worker so it reads the owner as it is when the dialog is shown.
pub(crate) type OwnerWindow = std::sync::Arc<AtomicIsize>;

/// Shows the Save and Open dialogs.
pub(crate) trait FileDialogs: Send + Sync {
    /// Asks where to save, suggesting `file_name`, with the dialog's title
    /// and file types in `lang`. `Ok(None)` when the user cancelled.
    fn save_path(
        &self,
        owner: &AtomicIsize,
        file_name: &str,
        lang: Lang,
    ) -> Result<Option<PathBuf>, String>;

    /// Asks which file to open, likewise in `lang`. `Ok(None)` when the user
    /// cancelled.
    fn open_path(&self, owner: &AtomicIsize, lang: Lang) -> Result<Option<PathBuf>, String>;
}

/// The common item dialogs (`IFileSaveDialog`, `IFileOpenDialog`), each
/// shown on the calling thread in its own single-threaded apartment.
pub(crate) struct NativeDialogs;

impl FileDialogs for NativeDialogs {
    fn save_path(
        &self,
        owner: &AtomicIsize,
        file_name: &str,
        lang: Lang,
    ) -> Result<Option<PathBuf>, String> {
        native::show(owner, native::Kind::Save { file_name }, lang)
    }

    fn open_path(&self, owner: &AtomicIsize, lang: Lang) -> Result<Option<PathBuf>, String> {
        native::show(owner, native::Kind::Open, lang)
    }
}

mod native {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicIsize, Ordering};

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
        owner: &AtomicIsize,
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

    /// The overlay's window, if it still exists and is still this process's:
    /// a handle the panel left behind may have been reused by now.
    fn live_owner(owner: &AtomicIsize) -> Option<HWND> {
        let raw = owner.load(Ordering::Acquire);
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
        owner: &AtomicIsize,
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

            if let Err(err) = dialog.Show(live_owner(owner)) {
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
    use std::sync::atomic::AtomicIsize;
    use std::sync::Mutex;

    use super::FileDialogs;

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
            _owner: &AtomicIsize,
            file_name: &str,
            _lang: Lang,
        ) -> Result<Option<PathBuf>, String> {
            self.suggested.lock().unwrap().push(file_name.to_owned());
            self.next()
        }

        fn open_path(&self, _owner: &AtomicIsize, _lang: Lang) -> Result<Option<PathBuf>, String> {
            self.next()
        }
    }
}
