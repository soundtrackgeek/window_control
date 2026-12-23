use anyhow::{Context, Result};
use std::fs;
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use tracing::warn;
use window_control_protocol::{
    AppIconEntry, default_app_icon, encode_rgba_to_ico, resolve_gui_sibling_exe,
};
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0, PropVariantClear,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize, IPersistFile,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{IShellLinkW, SetCurrentProcessExplicitAppUserModelID, ShellLink};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, Interface, PWSTR};

pub const TRAY_AUMID: &str = "WindowControl.Tray";

pub fn app_user_model_id(app_id: &str) -> String {
    let mut sanitized = String::with_capacity(app_id.len());
    for ch in app_id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' || ch == '_' {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
        }
    }
    let trimmed = sanitized.trim_matches('_');
    if trimmed.is_empty() {
        "WindowControl.App.app".to_string()
    } else {
        format!("WindowControl.App.{trimmed}")
    }
}

/// Per-window ID so unrelated ad-hoc windows get their own taskbar button instead of one shared group.
pub fn window_user_model_id(remote_hwnd: u64) -> String {
    format!("WindowControl.Window.{remote_hwnd:x}")
}

pub fn set_process_app_user_model_id(aumid: &str) {
    let h = HSTRING::from(aumid);
    if let Err(err) = unsafe { SetCurrentProcessExplicitAppUserModelID(&h) } {
        warn!(aumid, ?err, "SetCurrentProcessExplicitAppUserModelID failed");
    }
}

pub fn default_icons_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("window-control")
        .join("icons")
}

pub fn default_shortcuts_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("Window Control")
}

pub fn desktop_dir() -> Option<PathBuf> {
    dirs::desktop_dir()
}

pub fn sanitize_filename(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => out.push('_'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    let trimmed = out.trim().trim_matches('.');
    if trimmed.is_empty() {
        "Window Control App".to_string()
    } else {
        trimmed.to_string()
    }
}

struct StaComGuard {
    should_uninit: bool,
}

impl StaComGuard {
    fn enter() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            hr.ok().context("CoInitializeEx(COINIT_APARTMENTTHREADED)")?;
            Ok(Self {
                should_uninit: false,
            })
        }
    }
}

impl Drop for StaComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

#[derive(Clone, Debug)]
pub struct ShortcutParams {
    pub lnk_path: PathBuf,
    pub target_exe: PathBuf,
    pub arguments: String,
    pub working_dir: PathBuf,
    pub description: String,
    pub icon_path: PathBuf,
    pub app_user_model_id: String,
}

pub fn create_shortcut_lnk(params: &ShortcutParams) -> Result<()> {
    let _com = StaComGuard::enter()?;
    if let Some(parent) = params.lnk_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create shortcut directory {}", parent.display()))?;
    }

    let shell_link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }
        .context("CoCreateInstance(ShellLink)")?;

    unsafe {
        shell_link
            .SetPath(&HSTRING::from(params.target_exe.as_os_str()))
            .context("IShellLinkW::SetPath")?;
        shell_link
            .SetArguments(&HSTRING::from(&params.arguments))
            .context("IShellLinkW::SetArguments")?;
        shell_link
            .SetWorkingDirectory(&HSTRING::from(params.working_dir.as_os_str()))
            .context("IShellLinkW::SetWorkingDirectory")?;
        shell_link
            .SetDescription(&HSTRING::from(&params.description))
            .context("IShellLinkW::SetDescription")?;
        shell_link
            .SetIconLocation(&HSTRING::from(params.icon_path.as_os_str()), 0)
            .context("IShellLinkW::SetIconLocation")?;
        shell_link
            .SetShowCmd(SW_SHOWNORMAL)
            .context("IShellLinkW::SetShowCmd")?;
    }

    let prop_store: IPropertyStore = shell_link
        .cast()
        .context("cast IShellLinkW to IPropertyStore")?;

    let mut aumid_wide: Vec<u16> = params
        .app_user_model_id
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // Wrap in ManuallyDrop so Drop/PropVariantClear never frees Rust's Vec<u16>.
    let prop = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_LPWSTR,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    pwszVal: PWSTR(aumid_wide.as_mut_ptr()),
                },
            }),
        },
    });
    unsafe { prop_store.SetValue(&PKEY_AppUserModel_ID, &*prop) }
        .context("IPropertyStore::SetValue(PKEY_AppUserModel_ID)")?;
    unsafe { prop_store.Commit() }.context("IPropertyStore::Commit")?;

    let persist: IPersistFile = shell_link
        .cast()
        .context("cast IShellLinkW to IPersistFile")?;
    unsafe { persist.Save(&HSTRING::from(params.lnk_path.as_os_str()), true) }
        .with_context(|| format!("IPersistFile::Save({})", params.lnk_path.display()))?;

    Ok(())
}

#[derive(Clone, Debug)]
pub struct CreatedShortcut {
    pub label: String,
    pub lnk_path: PathBuf,
    pub icon_path: PathBuf,
    pub aumid: String,
}

#[derive(Clone, Debug)]
pub struct ShortcutSummary {
    pub created: Vec<CreatedShortcut>,
}

pub fn generate_app_shortcuts(
    apps: &[AppIconEntry],
    out_dir: &Path,
    also_desktop: bool,
    filter_app_id: Option<&str>,
    config_path: Option<&Path>,
    current_exe: &Path,
) -> Result<ShortcutSummary> {
    let icons_dir = default_icons_dir();
    fs::create_dir_all(&icons_dir)
        .with_context(|| format!("create icons dir {}", icons_dir.display()))?;
    fs::create_dir_all(out_dir)
        .with_context(|| format!("create shortcuts dir {}", out_dir.display()))?;

    let launch_exe = resolve_gui_sibling_exe(current_exe, "window-controlw.exe");
    let working_dir = launch_exe
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    let cfg_flag = config_path
        .map(|p| format!("--config \"{}\" ", p.display()))
        .unwrap_or_default();

    let mut created = Vec::new();
    let fallback_icon = default_app_icon();

    for app in apps {
        if let Some(filter) = filter_app_id
            && !app.id.eq_ignore_ascii_case(filter)
        {
            continue;
        }
        let icon = app.icon.as_ref().unwrap_or(&fallback_icon);
        let ico_bytes = encode_rgba_to_ico(icon.width, icon.height, &icon.rgba)
            .with_context(|| format!("encode ICO for '{}'", app.id))?;
        let icon_file_name = format!("{}.ico", sanitize_filename(&app.id));
        let icon_path = icons_dir.join(icon_file_name);
        fs::write(&icon_path, ico_bytes)
            .with_context(|| format!("write icon {}", icon_path.display()))?;

        let aumid = app_user_model_id(&app.id);
        let args = format!("{cfg_flag}open {}", app.id);
        let file_stem = sanitize_filename(&app.name);
        let lnk_path = out_dir.join(format!("{file_stem}.lnk"));

        create_shortcut_lnk(&ShortcutParams {
            lnk_path: lnk_path.clone(),
            target_exe: launch_exe.clone(),
            arguments: args.clone(),
            working_dir: working_dir.clone(),
            description: format!("Stream {} via Window Control", app.name),
            icon_path: icon_path.clone(),
            app_user_model_id: aumid.clone(),
        })?;
        created.push(CreatedShortcut {
            label: app.name.clone(),
            lnk_path: lnk_path.clone(),
            icon_path: icon_path.clone(),
            aumid: aumid.clone(),
        });

        if also_desktop && let Some(desk) = desktop_dir() {
            let desk_lnk = desk.join(format!("{file_stem}.lnk"));
            create_shortcut_lnk(&ShortcutParams {
                lnk_path: desk_lnk.clone(),
                target_exe: launch_exe.clone(),
                arguments: args,
                working_dir: working_dir.clone(),
                description: format!("Stream {} via Window Control", app.name),
                icon_path: icon_path.clone(),
                app_user_model_id: aumid.clone(),
            })?;
            created.push(CreatedShortcut {
                label: format!("{} (Desktop)", app.name),
                lnk_path: desk_lnk,
                icon_path,
                aumid,
            });
        }
    }

    if filter_app_id.is_none() {
        let tray_ico = encode_rgba_to_ico(
            fallback_icon.width,
            fallback_icon.height,
            &fallback_icon.rgba,
        )?;
        let tray_icon_path = icons_dir.join("window-control-tray.ico");
        fs::write(&tray_icon_path, tray_ico)
            .with_context(|| format!("write tray icon {}", tray_icon_path.display()))?;

        let tray_lnk = out_dir.join("Window Control Tray.lnk");
        let tray_args = format!("{cfg_flag}tray");
        create_shortcut_lnk(&ShortcutParams {
            lnk_path: tray_lnk.clone(),
            target_exe: launch_exe,
            arguments: tray_args,
            working_dir,
            description: "Launch Window Control system tray launcher".into(),
            icon_path: tray_icon_path.clone(),
            app_user_model_id: TRAY_AUMID.to_string(),
        })?;
        created.push(CreatedShortcut {
            label: "Window Control Tray".into(),
            lnk_path: tray_lnk,
            icon_path: tray_icon_path,
            aumid: TRAY_AUMID.to_string(),
        });
    }

    Ok(ShortcutSummary { created })
}

pub fn read_shortcut_metadata(lnk_path: &Path) -> Result<(String, String)> {
    let _com = StaComGuard::enter()?;
    let shell_link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }
        .context("CoCreateInstance(ShellLink)")?;
    let persist: IPersistFile = shell_link.cast().context("cast IPersistFile")?;
    unsafe {
        persist.Load(
            &HSTRING::from(lnk_path.as_os_str()),
            windows::Win32::System::Com::STGM_READ,
        )
    }
    .context("IPersistFile::Load")?;

    let mut args_buf = [0u16; 1024];
    unsafe { shell_link.GetArguments(&mut args_buf) }.context("IShellLinkW::GetArguments")?;
    let args_end = args_buf.iter().position(|&c| c == 0).unwrap_or(args_buf.len());
    let args = String::from_utf16_lossy(&args_buf[..args_end]);

    let prop_store: IPropertyStore = shell_link.cast().context("cast IPropertyStore")?;
    let mut prop = unsafe { prop_store.GetValue(&PKEY_AppUserModel_ID) }
        .context("IPropertyStore::GetValue(PKEY_AppUserModel_ID)")?;

    let aumid = unsafe {
        if prop.Anonymous.Anonymous.vt == VT_LPWSTR {
            prop.Anonymous
                .Anonymous
                .Anonymous
                .pwszVal
                .to_string()
                .unwrap_or_default()
        } else {
            String::new()
        }
    };
    let _ = unsafe { PropVariantClear(&mut prop) };
    Ok((args, aumid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyIcon, HICON, IMAGE_ICON, LR_LOADFROMFILE, LoadImageW,
    };

    #[test]
    fn app_user_model_id_sanitization() {
        assert_eq!(app_user_model_id("aurora"), "WindowControl.App.aurora");
        assert_eq!(app_user_model_id("aurora-ng"), "WindowControl.App.aurora-ng");
        assert_eq!(
            app_user_model_id("music library!"),
            "WindowControl.App.music_library"
        );
        assert_eq!(app_user_model_id("   "), "WindowControl.App.app");
    }

    #[test]
    fn ico_loads_via_win32_load_image() {
        let dir = std::env::temp_dir().join(format!("wc_ico_win32_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let icon = default_app_icon();
        let ico = encode_rgba_to_ico(icon.width, icon.height, &icon.rgba).expect("encode ico");
        let ico_path = dir.join("test.ico");
        fs::write(&ico_path, ico).expect("write test.ico");

        let handle = unsafe {
            LoadImageW(
                None,
                &HSTRING::from(ico_path.as_os_str()),
                IMAGE_ICON,
                32,
                32,
                LR_LOADFROMFILE,
            )
        }
        .expect("LoadImageW failed on generated .ico");
        assert!(!handle.0.is_null());
        let _ = unsafe { DestroyIcon(HICON(handle.0)) };

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn window_user_model_ids_are_distinct_per_window() {
        assert_eq!(window_user_model_id(0xf0b30), "WindowControl.Window.f0b30");
        assert_ne!(window_user_model_id(0xf0b30), window_user_model_id(0x1a2b));
    }

    #[test]
    fn create_and_read_back_lnk_with_aumid() {
        let dir = std::env::temp_dir().join(format!("wc_lnk_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let fake_exe = std::env::current_exe().expect("current_exe");
        let working_dir = fake_exe.parent().unwrap().to_path_buf();
        let ico_path = dir.join("aurora.ico");
        let icon = default_app_icon();
        let ico = encode_rgba_to_ico(icon.width, icon.height, &icon.rgba).expect("encode");
        fs::write(&ico_path, ico).expect("write ico");

        let lnk_path = dir.join("Aurora.lnk");
        let expected_aumid = app_user_model_id("aurora");
        let expected_args = "open aurora".to_string();

        create_shortcut_lnk(&ShortcutParams {
            lnk_path: lnk_path.clone(),
            target_exe: fake_exe,
            arguments: expected_args.clone(),
            working_dir,
            description: "Aurora shortcut test".into(),
            icon_path: ico_path,
            app_user_model_id: expected_aumid.clone(),
        })
        .expect("create_shortcut_lnk");

        assert!(lnk_path.is_file());
        let (read_args, read_aumid) = read_shortcut_metadata(&lnk_path).expect("read metadata");
        assert_eq!(read_args, expected_args);
        assert_eq!(read_aumid, expected_aumid);

        let _ = fs::remove_dir_all(&dir);
    }
}
