//! Tells apart windows that share one executable (browser windows vs. installed web apps) and
//! resolves human-readable app names.

use crate::window_mgr::{get_process_exe, get_window_pid};
use windows::Win32::Foundation::{HWND, PROPERTYKEY};
use windows::Win32::Storage::EnhancedStorage::{
    PKEY_AppUserModel_ID, PKEY_AppUserModel_RelaunchCommand,
};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::core::{HSTRING, PCWSTR};

/// File name without its extension.
fn exe_stem(exe_path: &str) -> &str {
    let name = exe_path.rsplit(['\\', '/']).next().unwrap_or(exe_path);
    name.rsplit_once('.').map_or(name, |(stem, _)| stem).trim()
}

fn is_chromium_browser_exe(exe_path: &str) -> bool {
    matches!(
        exe_stem(exe_path).to_ascii_lowercase().as_str(),
        "msedge" | "chrome" | "chromium" | "brave" | "vivaldi" | "opera"
    )
}

/// Identity a window reports to the taskbar. Fields are empty when the window sets none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TaskbarIdentity {
    app_user_model_id: String,
    relaunch_command: String,
}

impl TaskbarIdentity {
    fn of_window(hwnd: HWND) -> Self {
        let com_ready = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        let identity = unsafe { SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) }
            .map(|store| Self {
                app_user_model_id: read_string(&store, &PKEY_AppUserModel_ID),
                relaunch_command: read_string(&store, &PKEY_AppUserModel_RelaunchCommand),
            })
            .unwrap_or_default();
        if com_ready {
            unsafe { CoUninitialize() };
        }
        identity
    }

    /// Whether a browser window with this identity hosts an installed web app.
    fn is_web_app(&self) -> bool {
        let id = self.app_user_model_id.to_ascii_lowercase();
        let packaged_web_app = id.contains('!') && !id.starts_with("microsoft.microsoftedge");
        // Installed apps carry `_crx_<app id>`; apps launched by URL carry the site address,
        // e.g. `MSEdge.example.com_/`.
        id.contains("_crx_")
            || id.contains('/')
            || packaged_web_app
            || self.relaunch_command.contains("--app-id=")
            || self.relaunch_command.contains("--app=")
    }
}

fn read_string(store: &IPropertyStore, key: &PROPERTYKEY) -> String {
    unsafe { store.GetValue(key) }
        .map(|value| value.to_string())
        .unwrap_or_default()
}

/// Whether `hwnd` is an installed web app (e.g. an Edge app) rather than a normal browser window.
pub fn is_web_app_window(hwnd: HWND, exe_path: &str) -> bool {
    is_chromium_browser_exe(exe_path) && TaskbarIdentity::of_window(hwnd).is_web_app()
}

/// Whether `hwnd` is an installed web app other than the one `primary` belongs to.
pub fn is_other_web_app(hwnd: HWND, primary: HWND) -> bool {
    if !is_chromium_browser_exe(&get_process_exe(get_window_pid(hwnd))) {
        return false;
    }
    let identity = TaskbarIdentity::of_window(hwnd);
    identity.is_web_app()
        && identity.app_user_model_id != TaskbarIdentity::of_window(primary).app_user_model_id
}

/// Whether launch arguments start a web app instead of the browser itself.
pub fn launches_web_app(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg.starts_with("--app-id=") || arg.starts_with("--app="))
}

/// App name for an executable, e.g. `Microsoft Edge`. Empty when the executable only hosts
/// other apps' windows, so its own name would be misleading.
pub fn app_display_name(exe_path: &str) -> String {
    let stem = exe_stem(exe_path);
    match stem.to_ascii_lowercase().as_str() {
        "applicationframehost" => String::new(),
        "explorer" => "File Explorer".into(),
        "windowsterminal" => "Windows Terminal".into(),
        _ => file_description(exe_path).unwrap_or_else(|| stem.to_owned()),
    }
}

/// Reads `FileDescription` from the executable's version resource.
fn file_description(exe_path: &str) -> Option<String> {
    let path = HSTRING::from(exe_path);
    let size = unsafe { GetFileVersionInfoSizeW(&path, None) };
    if size == 0 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    unsafe { GetFileVersionInfoW(&path, None, size, data.as_mut_ptr().cast()) }.ok()?;

    let (translation, bytes) = query_version_value(&data, r"\VarFileInfo\Translation")?;
    if bytes < 4 {
        return None;
    }
    // SAFETY: the value lies inside `data` and holds at least one (language, code page) pair.
    let [language, code_page] = unsafe { translation.cast::<[u16; 2]>().read_unaligned() };

    let key = format!(r"\StringFileInfo\{language:04x}{code_page:04x}\FileDescription");
    let (text, chars) = query_version_value(&data, &key)?;
    // SAFETY: for string values the reported length is in UTF-16 units, all inside `data`.
    let text = unsafe { std::slice::from_raw_parts(text.cast::<u16>(), chars as usize) };
    let text = String::from_utf16_lossy(text);
    let text = text.trim_end_matches('\0').trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Returns a pointer into `data` and the length reported for `key`.
fn query_version_value(data: &[u8], key: &str) -> Option<(*const u8, u32)> {
    let key = HSTRING::from(key);
    let mut value = std::ptr::null_mut();
    let mut len = 0u32;
    let found = unsafe {
        VerQueryValueW(
            data.as_ptr().cast(),
            PCWSTR(key.as_ptr()),
            &mut value,
            &mut len,
        )
    }
    .as_bool();
    (found && !value.is_null() && len > 0).then_some((value.cast_const().cast(), len))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(id: &str, relaunch: &str) -> TaskbarIdentity {
        TaskbarIdentity {
            app_user_model_id: id.into(),
            relaunch_command: relaunch.into(),
        }
    }

    #[test]
    fn web_apps_are_told_apart_from_browser_windows() {
        assert!(!identity("", "").is_web_app());
        assert!(!identity("MSEdge", "").is_web_app());
        assert!(
            !identity(
                "MSEdge.UserData.Profile1",
                "msedge.exe --profile-directory=\"Profile 1\""
            )
            .is_web_app()
        );
        assert!(!identity("Microsoft.MicrosoftEdge.Stable_8wekyb3d8bbwe!App", "").is_web_app());

        assert!(identity("Chrome._crx_abcdefgh", "").is_web_app());
        assert!(identity("MSEdge.example.com_/.Default", "").is_web_app());
        assert!(identity("www.reddit.com-12345678_abcdefgh!App", "").is_web_app());
        assert!(identity("Other", "msedge_proxy.exe --app-id=abcdefgh").is_web_app());
    }

    #[test]
    fn web_app_launch_args_are_recognized() {
        assert!(launches_web_app(&["--app-id=abc".into()]));
        assert!(!launches_web_app(&["--profile-directory=Default".into()]));
    }

    #[test]
    fn app_names_come_from_version_info_with_fallbacks() {
        let cmd = std::env::var("SystemRoot").unwrap() + r"\System32\cmd.exe";
        assert_eq!(app_display_name(&cmd), "Windows Command Processor");
        assert_eq!(app_display_name(r"C:\Windows\explorer.exe"), "File Explorer");
        assert_eq!(app_display_name(r"C:\Windows\System32\ApplicationFrameHost.exe"), "");
        assert_eq!(app_display_name(r"C:\missing\Tool.exe"), "Tool");
    }
}
