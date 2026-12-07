//! The system's own Save and Open dialogs, for exporting and importing the
//! saved profiles.
//!
//! A dialog is modal and runs its own message loop until the user answers, so
//! it is always shown from a worker thread, never from the overlay's: the
//! panel keeps drawing while it is up. It is owned by the overlay's window,
//! which keeps it above the always-on-top panel and disables the panel until
//! it closes.
//!
//! Everything that uses a dialog goes through [`FileDialogs`], so the panel's
//! flows can be tested with a stand-in that answers at once and never shows
//! anything.

use std::path::PathBuf;

/// Shows the Save and Open dialogs.
pub(crate) trait FileDialogs: Send + Sync {
    /// Asks where to save, suggesting `file_name`. `Ok(None)` when the user
    /// cancelled.
    fn save_path(&self, owner: isize, file_name: &str) -> Result<Option<PathBuf>, String>;

    /// Asks which file to open. `Ok(None)` when the user cancelled.
    fn open_path(&self, owner: isize) -> Result<Option<PathBuf>, String>;
}

/// The common item dialogs (`IFileSaveDialog`, `IFileOpenDialog`), each
/// shown on the calling thread in its own single-threaded apartment.
pub(crate) struct NativeDialogs;

impl FileDialogs for NativeDialogs {
    fn save_path(&self, owner: isize, file_name: &str) -> Result<Option<PathBuf>, String> {
        native::show(owner, native::Kind::Save { file_name })
    }

    fn open_path(&self, owner: isize) -> Result<Option<PathBuf>, String> {
        native::show(owner, native::Kind::Open)
    }
}

mod native {
    use std::path::PathBuf;

    use windows::core::{w, HSTRING};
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

    pub(super) enum Kind<'a> {
        Save { file_name: &'a str },
        Open,
    }

    /// Enters a single-threaded apartment for the dialog and leaves it
    /// again, whatever the answer.
    pub(super) fn show(owner: isize, kind: Kind<'_>) -> Result<Option<PathBuf>, String> {
        // SAFETY: Called on a thread that is about to show a dialog and has
        // no other COM state; balanced below when it succeeded.
        let entered =
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }
                .is_ok();
        let result = run(owner, &kind);
        if entered {
            // SAFETY: Balances the successful CoInitializeEx above, on the
            // same thread, after every interface it created was released.
            unsafe { CoUninitialize() };
        }
        result.map_err(|err| err.message())
    }

    fn run(owner: isize, kind: &Kind<'_>) -> windows::core::Result<Option<PathBuf>> {
        let filters = [
            COMDLG_FILTERSPEC {
                pszName: w!("Resonance profiles (*.json)"),
                pszSpec: w!("*.json"),
            },
            COMDLG_FILTERSPEC {
                pszName: w!("All files (*.*)"),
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
                    save.SetTitle(w!("Export profiles"))?;
                    let options = save.GetOptions()?;
                    save.SetOptions(options | FOS_FORCEFILESYSTEM | FOS_OVERWRITEPROMPT)?;
                    save.into()
                }
                Kind::Open => {
                    let open: IFileOpenDialog =
                        CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
                    open.SetTitle(w!("Import profiles"))?;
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

            let owner = (owner != 0).then_some(HWND(owner as *mut core::ffi::c_void));
            if let Err(err) = dialog.Show(owner) {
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
    use std::path::PathBuf;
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
        fn save_path(&self, _owner: isize, file_name: &str) -> Result<Option<PathBuf>, String> {
            self.suggested.lock().unwrap().push(file_name.to_owned());
            self.next()
        }

        fn open_path(&self, _owner: isize) -> Result<Option<PathBuf>, String> {
            self.next()
        }
    }
}
