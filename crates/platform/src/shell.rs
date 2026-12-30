//! Shell integration: the user's real Pictures folder (follows OneDrive / folder redirection),
//! the native Save As dialog, and "show in folder".

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FDE_OVERWRITE_RESPONSE, FDE_SHAREVIOLATION_RESPONSE, FDEOR_DEFAULT, FDESVR_DEFAULT,
    FOLDERID_Pictures, FileSaveDialog, IFileDialog, IFileDialogEvents, IFileDialogEvents_Impl,
    IFileSaveDialog, IShellItem, KF_FLAG_DEFAULT, SHCreateItemFromParsingName,
    SHGetKnownFolderPath, SIGDN_FILESYSPATH,
};
use windows::core::{self as windows_core, HSTRING, PCWSTR, Ref, Result as WinResult, implement};

/// The Pictures known folder (e.g. `C:\Users\me\OneDrive\Pictures` when redirected).
pub fn pictures_dir() -> Option<PathBuf> {
    // SAFETY: SHGetKnownFolderPath returns a CoTaskMem string that is copied, then freed.
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_Pictures, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.filter(|s| !s.is_empty()).map(PathBuf::from)
    }
}

/// Where screenIt saves captures and recordings: `<Pictures>\screenIt`.
pub fn output_dir() -> PathBuf {
    pictures_dir()
        .or_else(|| std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("Pictures")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("screenIt")
}

/// Extensions listed in a dialog pattern such as `"*.jpg;*.jpeg"`.
fn pattern_exts(pattern: &str) -> Vec<&str> {
    pattern
        .split(';')
        .filter_map(|part| {
            let ext = part.trim().trim_start_matches("*.").trim_start_matches('.');
            if ext.is_empty() || ext.contains('*') {
                None
            } else {
                Some(ext)
            }
        })
        .collect()
}

/// If `path` does not already end in one of `pattern`'s extensions, give it the first one.
/// Picking JPEG for `capture.png` therefore saves `capture.jpg`.
pub fn with_chosen_extension(path: PathBuf, pattern: &str) -> PathBuf {
    let exts = pattern_exts(pattern);
    let Some(primary) = exts.first().copied() else {
        return path;
    };
    let current = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if exts.iter().any(|e| e.eq_ignore_ascii_case(current)) {
        return path;
    }
    let mut out = path;
    out.set_extension(primary);
    out
}

/// Keeps the Save As dialog's default extension and filename extension in sync when the user
/// switches the file-type dropdown (`IFileDialogEvents::OnTypeChange`).
#[implement(IFileDialogEvents)]
struct SaveDialogEvents {
    patterns: Vec<String>,
}

#[allow(non_snake_case)]
impl IFileDialogEvents_Impl for SaveDialogEvents_Impl {
    fn OnFileOk(&self, _pfd: Ref<'_, IFileDialog>) -> WinResult<()> {
        Ok(())
    }
    fn OnFolderChanging(
        &self,
        _pfd: Ref<'_, IFileDialog>,
        _psifolder: Ref<'_, IShellItem>,
    ) -> WinResult<()> {
        Ok(())
    }
    fn OnFolderChange(&self, _pfd: Ref<'_, IFileDialog>) -> WinResult<()> {
        Ok(())
    }
    fn OnSelectionChange(&self, _pfd: Ref<'_, IFileDialog>) -> WinResult<()> {
        Ok(())
    }
    fn OnShareViolation(
        &self,
        _pfd: Ref<'_, IFileDialog>,
        _psi: Ref<'_, IShellItem>,
    ) -> WinResult<FDE_SHAREVIOLATION_RESPONSE> {
        Ok(FDESVR_DEFAULT)
    }
    fn OnTypeChange(&self, pfd: Ref<'_, IFileDialog>) -> WinResult<()> {
        let Some(dlg) = pfd.as_ref() else {
            return Ok(());
        };
        // SAFETY: `dlg` is a live COM interface owned by the modal dialog during the callback;
        // returned CoTaskMem strings are copied and freed before returning.
        unsafe {
            let idx = dlg.GetFileTypeIndex().unwrap_or(1);
            let Some(pattern) = self.patterns.get(idx.saturating_sub(1) as usize) else {
                return Ok(());
            };
            if let Some(ext) = pattern_exts(pattern).first().copied() {
                let ext_h = HSTRING::from(ext);
                let _ = dlg.SetDefaultExtension(&ext_h);
            }
            if let Ok(pwstr) = dlg.GetFileName() {
                let name = pwstr.to_string().unwrap_or_default();
                CoTaskMemFree(Some(pwstr.0 as *const _));
                if !name.is_empty() {
                    let updated = with_chosen_extension(PathBuf::from(name), pattern);
                    let next = HSTRING::from(updated.as_os_str());
                    let _ = dlg.SetFileName(&next);
                }
            }
        }
        Ok(())
    }
    fn OnOverwrite(
        &self,
        _pfd: Ref<'_, IFileDialog>,
        _psi: Ref<'_, IShellItem>,
    ) -> WinResult<FDE_OVERWRITE_RESPONSE> {
        Ok(FDEOR_DEFAULT)
    }
}

/// Native Save As dialog. Each filter is (description, pattern), e.g. `("JPEG", "*.jpg;*.jpeg")`.
/// The chosen filter's extension is added when the typed name does not already use one of them.
/// Returns `None` when the user cancels, no filter is given, or the dialog cannot be shown.
pub fn save_dialog(
    title: &str,
    dir: &Path,
    file_name: &str,
    filters: &[(&str, &str)],
) -> Option<PathBuf> {
    let first = filters.first()?;
    let (title, name) = (HSTRING::from(title), HSTRING::from(file_name));
    let names: Vec<HSTRING> = filters.iter().map(|f| HSTRING::from(f.0)).collect();
    let specs: Vec<HSTRING> = filters.iter().map(|f| HSTRING::from(f.1)).collect();
    let default_ext = HSTRING::from(pattern_exts(first.1).first().copied().unwrap_or(""));
    let dir = HSTRING::from(dir.as_os_str());
    let owner = crate::window::main_hwnd_raw().map(|h| HWND(h as *mut _));
    let file_types: Vec<COMDLG_FILTERSPEC> = names
        .iter()
        .zip(specs.iter())
        .map(|(n, s)| COMDLG_FILTERSPEC {
            pszName: PCWSTR(n.as_ptr()),
            pszSpec: PCWSTR(s.as_ptr()),
        })
        .collect();
    let events: IFileDialogEvents = SaveDialogEvents {
        patterns: filters.iter().map(|f| f.1.to_string()).collect(),
    }
    .into();
    // SAFETY: standard IFileSaveDialog usage; every string outlives the calls that borrow it and
    // the returned path string is copied before being freed.
    let chosen = unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dlg: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let _ = dlg.SetTitle(&title);
        let _ = dlg.SetFileTypes(&file_types);
        let _ = dlg.SetFileTypeIndex(1);
        let _ = dlg.SetDefaultExtension(&default_ext);
        let _ = dlg.SetFileName(&name);
        if let Ok(folder) = SHCreateItemFromParsingName::<_, _, IShellItem>(&dir, None) {
            let _ = dlg.SetFolder(&folder);
        }
        let cookie = dlg.Advise(&events).ok();
        let shown = dlg.Show(owner);
        if let Some(c) = cookie {
            let _ = dlg.Unadvise(c);
        }
        shown.ok()?; // cancelled -> error
        let index = dlg.GetFileTypeIndex().unwrap_or(1);
        let item = dlg.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(|s| (PathBuf::from(s), index))
    }?;
    let pattern = filters
        .get(chosen.1.saturating_sub(1) as usize)
        .unwrap_or(first)
        .1;
    Some(with_chosen_extension(chosen.0, pattern))
}

/// True for a plain `https://` address with no quotes, shell metacharacters, or control chars.
pub fn https_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    !rest.is_empty()
        && rest.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '.' | '/' | '-' | '_' | '?' | '=' | '#' | ':' | '~' | '+')
        })
}

/// Open `url` in the default browser using `ShellExecuteW` (never `cmd.exe`), so shell
/// metacharacters like `&` or `%` cannot inject commands or expand environment variables.
/// Also accepts `ms-settings:regionlanguage` for the Windows language settings page.
pub fn open_url(url: &str) -> bool {
    if !https_url(url) && url != "ms-settings:regionlanguage" {
        return false;
    }
    shell_execute_open(url)
}

fn shell_execute_open(target: &str) -> bool {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let verb = wide("open");
    let file = wide(target);
    // SAFETY: `verb` and `file` are NUL-terminated UTF-16 strings that outlive the call;
    // null hwnd/parameters/directory are permitted by ShellExecuteW.
    let rc = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    (rc as isize) > 32
}

/// Open Explorer with `path` selected (or the folder itself if it is a directory).
pub fn reveal(path: &Path) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = std::process::Command::new("explorer.exe");
    if path.is_dir() {
        cmd.arg(path);
    } else {
        // Explorer wants `/select,"C:\path with spaces\file"` as a single raw argument.
        cmd.raw_arg(format!("/select,\"{}\"", path.display()));
    }
    let _ = cmd.creation_flags(CREATE_NO_WINDOW).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_url_accepts_the_repository_and_rejects_other_schemes() {
        assert!(https_url("https://github.com/Omarashraf1793/screenit"));
        assert!(!https_url("http://github.com/Omarashraf1793/screenit"));
        assert!(!https_url("https://evil.example/\" & calc"));
        assert!(!https_url("https://evil.example/?a=1&calc"));
        assert!(!https_url("https://evil.example/%TEMP%"));
        assert!(!https_url("https://"));
        assert!(!open_url("notepad.exe"));
    }

    #[test]
    fn chosen_filter_extension_replaces_a_different_one() {
        let png = PathBuf::from(r"C:\Pictures\screenIt\capture.png");
        assert_eq!(with_chosen_extension(png.clone(), "*.png"), png);
        assert_eq!(
            with_chosen_extension(png, "*.jpg;*.jpeg")
                .extension()
                .unwrap(),
            "jpg"
        );
        assert_eq!(
            with_chosen_extension(PathBuf::from("notes"), "*.pdf")
                .extension()
                .unwrap(),
            "pdf"
        );
        assert_eq!(
            with_chosen_extension(PathBuf::from("photo.jpeg"), "*.jpg;*.jpeg")
                .extension()
                .unwrap(),
            "jpeg"
        );
    }

    #[test]
    fn output_dir_is_inside_the_pictures_known_folder() {
        let out = output_dir();
        assert!(out.ends_with("screenIt"));
        if let Some(p) = pictures_dir() {
            assert_eq!(out.parent(), Some(p.as_path()));
        }
    }
}
