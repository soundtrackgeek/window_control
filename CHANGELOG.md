# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.11.0] - 2026-12-25

### Added

- Added FileSeek (`fileseek`) to the default configured host apps in `crates/host/src/config.rs` (`C:\Program Files\FileSeek\FileSeek.exe`, `capture_mode = "client"`), along with config and E2E `GetAppIcons` test assertions and updated `README.md` examples. An existing `host.toml` is not changed automatically; add the `[apps.fileseek]` section from the README and restart the host.

## [0.10.0] - 2026-12-25

### Added

- The tray's window menus and the `windows` / `list-windows` commands now show the app name before the window title, e.g. `Microsoft Edge: News`. Installed Edge/Chrome apps show as `Microsoft Edge app: Reddit`. Needs an updated host; with an older host only the title is shown.

### Fixed

- Fixed streaming one Edge window also opening its installed apps (Reddit, Google Chat) and other Edge windows. They all share one process, so the popup tracker treated them as popups. Main windows that were already open next to the streamed one, and other installed web apps, are now left out along with their menus and dialogs. This also applies to other apps with several main windows in one process, such as File Explorer. Dialogs, menus and windows opened during the stream are still mirrored.
- Clicks and key presses in a streamed window no longer go to another main window of the same process (e.g. a Reddit app in front of the streamed Edge window) when that one has focus on the host.
- A configured browser app no longer attaches to, reports as running because of, or gracefully closes web apps installed through that browser.

## [0.9.3] - 2026-12-25

### Fixed

- Fixed the mouse pointer disappearing in streamed windows such as Windows Terminal / PowerShell after typing. Windows Terminal hides the pointer while you type and only shows it again on real mouse input, which `SetCursorPos` does not generate, so the viewer kept its local pointer hidden too. `move_cursor_to_target` in `crates/host/src/input.rs` now injects a real `SendInput` move before calling `SetCursorPos`, which also lets terminal apps that track the mouse receive move events.

## [0.9.2] - 2026-12-25

### Added

- Added a test (`crates/protocol/tests/version_sync.rs`) that fails when the README "Features" heading or the latest CHANGELOG entry does not match the workspace version in `Cargo.toml`.

### Fixed

- Fixed the README "Features" heading, which still said v0.9.0 after the v0.9.1 release.

## [0.9.1] - 2026-12-23

### Fixed

- Fixed streamed windows looking squashed when they are maximized on a host monitor larger than the client's (e.g. 5120x1440 streamed to 1920x1080):
  - The viewer (`crates/client/src/viewer.rs`) now fits the remote window to its own size again whenever the remote window outgrows it, such as when it is maximized during a stream.
  - `resize_client_area` in `crates/host/src/window_mgr.rs` now un-maximizes the window first, so it gets the exact requested size.
  - Frames with a different aspect ratio than the viewer are letterboxed instead of stretched (`blit_fitted_xrgb` / `fit_rect` in `crates/video/src/color.rs`), with mouse and popup positions mapped to match.
- The host now logs a warning when resizing the remote window fails.

## [0.9.0] - 2026-12-23

### Added

- Added a blue broadcast badge on the taskbar button of every streamed window (`crates/client/src/streaming_badge.rs`, via `ITaskbarList3::SetOverlayIcon`) so streamed apps can be told apart from local ones. It works for configured apps and windows opened by HWND, and is reapplied if Explorer restarts.

### Fixed

- Fixed missing taskbar icon for windows opened outside the configured app list (tray `Open Windows` or `open <hwnd> --hwnd`, e.g. Notepad++). The viewer only set the small title-bar icon; `crates/client/src/viewer.rs` now also sets the large taskbar / Alt+Tab icon, falling back to the Window Control icon when the host cannot extract one.
- Gave each window opened by HWND its own `AppUserModelID` (`WindowControl.Window.<hwnd>`) so unrelated apps no longer collapse into a single taskbar group.

## [0.8.0] - 2026-12-23

### Added

- Added Waves (`waves`) to the default configured host apps in `crates/host/src/config.rs` (`C:\Users\jtill\AppData\Local\Programs\Waves\Waves.exe`, `capture_mode = "client"`), along with config and E2E `GetAppIcons` test assertions and updated `README.md` examples.

## [0.7.0] - 2026-12-21

### Added

- Added remote app and window closing across protocol, host, client CLI, and client tray (`ControlRequest::CloseApp` / `CloseWindow` and `ControlEvent::CloseResult` / `CloseResult` in `crates/protocol/src/messages.rs`).
- Added host elevation detection (`is_current_process_elevated`, `is_process_elevated` via `TokenElevation` / `TokenIntegrityLevel`), `find_windows_for_exe`, `find_pids_for_exe`, graceful `close_window_checked` / `close_windows_gracefully`, and process-tree `force_terminate_pids` in `crates/host/src/window_mgr.rs`. Protected Windows shell/system executables (`explorer.exe`, `dwm.exe`, `csrss.exe`, `wininit.exe`, `winlogon.exe`, `lsass.exe`, `services.exe`, `smss.exe`, `system`) and the host process itself are refused by force-terminate.
- Added `window-control close <target> [--hwnd] [--force]` CLI command (`crates/client/src/cli.rs`), `close_remote_app` / `close_remote_window` client helpers (`crates/client/src/connection.rs`), and a `Close Remote App` tray submenu with graceful close and nested `Force Close (Terminate)` items for running configured apps and open windows (`crates/client/src/tray.rs`).
- Added `elevated` fields on `AppEntry`/`WindowEntry` and `host_elevated` on `ControlEvent::Welcome`, surfacing `[admin]` tags in `window-control windows`, `running*` in `window-control list`, and `admin`/`non-elevated` host status + `[admin]` window/app tags in the tray menu.
- Added unit tests for `v5` close messages, protected executable checks, elevation helpers, and CLI `close` parsing, plus E2E loopback test `e2e_close_window_graceful_and_force` in `crates/host/tests/e2e_loopback.rs`.

### Changed

- Bumped workspace crate versions to `0.7.0` and wire `PROTOCOL_VERSION` from `4` to `5`.
- Updated `ClosePopup` and `CloseSession { close_remote_window: true }` in `crates/host/src/session.rs` to use `close_window_checked` and log `warn!` on UIPI/Win32 failure instead of silently discarding errors.
- Updated `describe_foreground_and_clip` in `crates/host/src/input.rs` to include `host_elevated` and foreground window `elevated` flags when `SetCursorPos` fails, making UIPI blocks against elevated foreground windows (such as Task Manager or CrystalDiskInfo) immediately identifiable in `host.log`.
- Updated `README.md` with remote close usage, `install-autostart --elevated`, protocol `v5`, and UIPI troubleshooting guidance.

## [0.6.0] - 2026-12-19

### Added

- Added Album Fixer (`album-fixer`), Flipside (`flipside`), and Forever (`forever`) to the default configured host apps in `crates/host/src/config.rs` (`C:\Users\jtill\AppData\Local\Album Fixer\album-fixer.exe`, `C:\Users\jtill\AppData\Local\Flipside\flipside.exe`, and `C:\Users\jtill\AppData\Local\Forever\forever.exe`, all `capture_mode = "client"`), along with config and E2E `GetAppIcons` test assertions and updated `README.md` examples.

## [0.5.1] - 2026-12-19

### Fixed

- Fixed right/bottom edges of streamed windows (e.g. GoodSync's top-right toolbar button) getting clipped/blanked after resizing or attaching near a monitor boundary: `resize_client_area` now shifts the window to keep its visible DWM frame inside the monitor's work area (`clamp_window_pos_to_bounds` / `GetMonitorInfoW`), and `start_window_stream` calls `ensure_window_on_monitor` on attach so already-offscreen windows are pulled back inside the monitor bounds (also keeping `SetCursorPos` able to click those controls).
- Increased `attach_or_launch_app` cold-launch window wait timeout from 12s to 30s and added host-side `info!`/`warn!` logging for launched apps and `AttachApp`/`AttachWindow` failures in `crates/host/src/window_mgr.rs` and `crates/host/src/session.rs`.

## [0.5.0] - 2026-12-19

### Added

- Added GoodSync (`goodsync`) to the default configured host apps in `crates/host/src/config.rs` (`C:\Program Files\Siber Systems\GoodSync\GoodSync.exe`, `capture_mode = "client"`), along with config and E2E `GetAppIcons` test assertions and updated `README.md` examples.

## [0.4.2] - 2026-12-12

### Fixed

- Fixed client tray self-restart failing after a Git update (`Updates -> Update Client` / `Update Both` or `window-control update --restart-tray`): `build_tray_restart_args` now places top-level `--config`, `--host`, `--token`, `--fingerprint`, and `--insecure` options **before** the `tray` subcommand so Clap accepts all forwarded options.
- Marked `--config` and `--insecure` as `global = true` in `crates/client/src/cli.rs` so existing `v0.4.0`/`v0.4.1` tray instances launching the updated `v0.4.2` binary with legacy `tray --wait-for-restart --config ...` argument order restart cleanly.
- Logged headless CLI parse errors to `%APPDATA%\window-control\client-error.log` / `host-error.log` via `Cli::try_parse()` before exiting.

## [0.4.1] - 2026-12-12

### Fixed

- Fixed WebView2/Tauri HTML `<select>` dropdowns (e.g. in Aurora) not appearing or not receiving clicks when streamed: `PopupTracker` now tracks the full process tree (`collect_process_tree_pids` via Toolhelp32 snapshots including child `msedgewebview2.exe` processes) plus owner-chain windows (`is_window_owned_by_root`), subscribes across `EVENT_OBJECT_CREATE..=EVENT_OBJECT_NAMECHANGE`, and sweeps every 150 ms.
- Updated `classify_popup_window` to mirror undecorated `WS_EX_TOOLWINDOW` popups when they are true `WS_POPUP`, `Chrome_WidgetWin_*`, `#32768`, `ComboLBox`, or `DropDown` windows while continuing to ignore click-through `WS_EX_TRANSPARENT` overlays and 16x16 helper windows.
- Updated `focus_window_with_app_pids` in `input.rs` and `CursorTracker::poll_if_targeting` in `cursor.rs` to treat all PIDs in the attached process tree as belonging to the app, preventing keyboard/focus events from stealing foreground focus away from open child-process dropdowns or menus.
- Added proportional scaling (`compute_popup_geometry`) for undecorated popup relative offsets and dimensions in `crates/client/src/viewer.rs` so dropdowns align accurately even when the client window scale differs from the host window size.

## [0.4.0] - 2026-12-06

### Added

- Added GUI-subsystem (`#![windows_subsystem = "windows"]`) companion binaries `window-controlw.exe` (`crates/client/src/bin/window-controlw.rs`) and `window-control-hostw.exe` (`crates/host/src/bin/window-control-hostw.rs`) sharing CLI logic via `cli.rs`, logging silently to `%APPDATA%\window-control\client.log` / `host.log` without spawning console windows.
- Added client system tray launcher (`crates/client/src/tray.rs`, `window-control tray`) showing connection/version status, live configured app status (`●`/`○`), `Open Windows` submenu, one-click Start Menu shortcut generation, and integrated Client/Host Git update controls.
- Added host notification-area tray icon (`crates/host/src/tray.rs`, enabled by default on `window-control-hostw.exe serve` or with `--tray`) featuring `Check for Updates`, `Update & Restart Host (from Git)`, `Copy Pairing Command`, `Open Config & Logs Folder`, and `Quit Host`.
- Added pure-Rust 32-bit BGRA `.ico` encoder (`crates/protocol/src/icon.rs`) and Win32 COM `.lnk` shortcut generator (`crates/client/src/shortcuts.rs`, `window-control create-shortcuts [--dir] [--desktop] [--app]`) that pulls configured app icons (`GetAppIcons` / `AppIcons`), sets `PKEY_AppUserModel_ID` (`WindowControl.App.<app_id>`), and applies matching `SetCurrentProcessExplicitAppUserModelID` before `EventLoop::build()` so streamed apps pin and group as independent taskbar icons.
- Added interactive Session-1 Task Scheduler logon auto-start support (`crates/protocol/src/autostart.rs` using UTF-16LE BOM Task 1.2 XML) via `install-autostart`, `uninstall-autostart`, and `autostart-status` on both `window-control-host` (`\WindowControlHost`) and `window-control` (`\WindowControlTray`).
- Added Git-based self-updater (`crates/protocol/src/updater.rs`, `crates/protocol/build.rs` compile-time `GIT_COMMIT`/`APP_VERSION` metadata, `window-control-host update`, and `window-control update [--check] [--host] [--all] [--clone] [--restart-tray]`) supporting safe live `.exe` `.old` rename-and-swap with rollback, startup `.old` cleanup, host speaker mute restoration prior to update restart, and remote host updates (`CheckUpdate` / `TriggerUpdate`).
- Added backwards-compatible `#[serde(default)]` `repo_dir`, `git_repo_url`, `git_branch` (Host & Client) and `auto_check_updates` (Client) configuration keys, plus unit tests covering `.ico` encoding/`LoadImageW` loading, `.lnk` `AppUserModelID` roundtrips, Task Scheduler XML generation, updater repo/cleanup helpers, and protocol v4 messages.

### Changed

- Bumped workspace crate versions to `0.4.0` and wire `PROTOCOL_VERSION` from `3` to `4` (extending `ControlEvent::Welcome` with `host_version`/`host_commit` and adding `GetAppIcons`/`AppIcons`, `CheckUpdate`/`UpdateStatus`, and `TriggerUpdate`/`UpdateResult`).
- Downscaled oversized extracted window/EXE icons to `48x48` instead of `32x32` in `window_mgr.rs` for sharper HiDPI taskbar/shortcut icons, and updated `e2e_quic_wgc_h264_loopback` to assert `Welcome` version fields and `GetAppIcons`.

## [0.3.0] - 2026-12-06

### Added

- Added multi-window popup, dialog, and menu mirroring (`crates/host/src/popup_tracker.rs` + `crates/client/src/viewer.rs`) using `SetWinEventHook` + 250 ms reconciliation sweeps scoped to the attached app's PID: each popup opens a dedicated `STREAM_KIND_POPUP_VIDEO` QUIC stream and an owned `winit` window on the client (borderless `AlwaysOnTop` non-activating windows via fast `PrintWindow` for menus like `#32768`, decorated client-cropped windows for dialogs/Lister, and per-HWND input/resize/close routing).
- Added cursor shape synchronization (`crates/host/src/cursor.rs`) mapping standard Windows `GetCursorInfo` cursor handles to `CursorShape` variants and applying native `winit::window::CursorIcon` / cursor visibility updates across primary and popup viewer windows.
- Added bidirectional clipboard synchronization (`crates/host/src/clipboard.rs` + `crates/client/src/clipboard.rs`) supporting UTF-8 text (`CF_UNICODETEXT`) and DIB images (`CF_DIB`) with sequence-number polling and SHA-256 content deduplication to prevent echo loops.
- Added `--no-clipboard` and `--no-popups` flags on `window-control open`, backwards-compatible `#[serde(default)]` `clipboard_sync`, `cursor_sync`, and `popup_mirroring` config keys, and unit tests for protocol serialization, popup stream framing, cursor polling, clipboard deduplication, and popup window classification.

### Changed

- Bumped workspace crate versions to `0.3.0` and wire `PROTOCOL_VERSION` from `2` to `3` (`RoutedInput`, `PopupInfo`, `CursorShape`, `ClipboardData`, and popup control events/requests).

## [0.2.3] - 2026-12-06

### Fixed

- Guarded `PrintWindow` in `capture.rs` with `is_window_responsive` (`IsHungAppWindow` + 200 ms `SendMessageTimeoutW(WM_NULL)`) so an unresponsive target app cannot freeze the capture thread indefinitely; added explicit attach-time `warn!` diagnostics when a target window is DWM-cloaked (`DWMWA_CLOAKED`) or hung.
- Added `get_window_cloaked` and `is_window_responsive` helpers in `window_mgr.rs`, prioritizing uncloaked and responsive windows in `find_window_for_exe`.
- Added `SendInput` absolute virtual-desktop mouse move fallback (`send_mouse_move_abs` / `screen_to_abs_virtual`) in `input.rs` when `SetCursorPos` fails, plus active foreground window and `GetClipCursor` diagnostics on warnings.

## [0.2.2] - 2026-12-06

### Fixed

- Added a 1.5-second no-frame watchdog on `Windows.Graphics.Capture` in `capture.rs`: if `StartCapture()` succeeds yet delivers zero frames within 1.5 seconds (such as on an inactive desktop or stalled capture session), the host tears down WGC cleanly and falls back to `PrintWindow` instead of leaving the client viewer blank.
- Upgraded `screensaver.rs` to actively dismiss windows on the `Screen-saver` desktop (`OpenDesktopW("Screen-saver")` + `EnumDesktopWindows` + `WM_CLOSE`) alongside a non-zero `SendInput` wiggle on session start, and added `diagnose_input_desktop()` (`OpenInputDesktop` / `GetThreadDesktop`) to warn immediately when the host desktop is locked, on UAC, or in a minimized RDP session.
- Rate-limited repeated `SetCursorPos` and `SendInput` warnings in `input.rs` to at most once every 5 seconds with suppressed-count and `desktop_status` diagnostics, eliminating ~125 Hz log spam when `SetCursorPos` fails with `HRESULT(0x00000000)`.
- Added first-frame info logs across capture (`capture.rs`), encode (`session.rs`), and decode (`connection.rs`) pipelines for clear end-to-end verification.

## [0.2.1] - 2026-12-06

### Fixed

- Fixed a Win32 deadlock in `focus_window` caused by calling `AttachThreadInput` and synchronous `SetWindowPos` / `ShowWindow` / `BringWindowToTop` from a message-pump-less Tokio blocking thread when attaching to an already-running background window (such as Aurora with child WebView2 threads).
- Switched window restore, focus lifting, and remote resize calls in `input.rs` and `window_mgr.rs` to non-blocking `ShowWindowAsync` and `SetWindowPos(..., SWP_ASYNCWINDOWPOS)`, with a 15 ms settle delay before injected mouse clicks.
- Bounded `WindowCapturer::start` initialization wait to 5 seconds instead of blocking indefinitely, ran capture initialization inside `spawn_blocking`, and added step-by-step attach diagnostics on both host and client.

## [0.2.0] - 2026-12-06

### Added

- Added `crates/audio` (`window-control-audio`) with pure-Rust Opus (`mousiki`, Music signal mode, default 256 kbps) and lossless 16-bit PCM (`Pcm16`) codecs, silence detection & PLC support, stateful `StereoResampler` + channel mixing, lock-free `rtrb` jitter buffer with prebuffering/overflow catch-up/underrun ramping, and `cpal` playback.
- Added host WASAPI Process Loopback capture (`crates/host/src/audio_capture.rs`) using `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` + `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE` bound to the attached window's PID, with automatic fallback to video-only if loopback initialization fails.
- Added `AudioMuteManager` / `AudioMuteGuard` (`crates/host/src/audio_mute.rs`) to mute active physical render endpoints (`IAudioEndpointVolume`) on the host while streaming app audio (tracking only previously unmuted endpoints) and restore them on session close or `Ctrl+C`.
- Added per-session client CLI options on `window-control open` (`--no-audio`, `--audio-codec <opus|pcm>`, `--audio-bitrate <kbps>`, `--keep-host-audio`) and backwards-compatible `#[serde(default)]` audio settings on both `HostConfig` and `ClientConfig`.
- Added unit tests for `AudioFrameHeader` / stream-kind framing, Opus & PCM16 roundtrips, `StereoResampler`, `AudioJitterBuffer`, `0.1.x` config backwards compatibility, and live `wasapi_process_loopback_activates_for_current_pid` activation, plus updated `e2e_quic_wgc_h264_loopback` to negotiate and receive both video and audio streams.

### Changed

- Bumped workspace crate versions to `0.2.0` and wire `PROTOCOL_VERSION` from `1` to `2` with `STREAM_KIND_VIDEO`/`STREAM_KIND_AUDIO` unidirectional stream multiplexing, `AudioConfig`, `AudioStreamInfo`, and 24-byte binary `AudioFrameHeader` framing.

## [0.1.1] - 2026-12-06

### Fixed

- Capped QUIC initial MTU to 1200 bytes and disabled MTU discovery (`quinn::TransportConfig`) to eliminate `quinn_udp` `WSAEMSGSIZE` (error `10040`) warnings over Tailscale's 1280-byte MTU.
- Split mouse positioning (`SetCursorPos`) from `SendInput` mouse button/wheel injection and upgraded `focus_window` (restore, brief `HWND_TOPMOST`/`HWND_NOTOPMOST` Z-order lift, `AttachThreadInput`, `SetForegroundWindow`) so clicks and keyboard events reliably activate and register in WebView2/Tauri apps and RDP sessions.
- Added dedicated host input worker thread, attach-time foreground focus, input-stream / `SendInput` failure diagnostics, and E2E input-stream loopback test coverage.

## [0.1.0] - 2026-12-06

### Added

- Scaffolded 4-crate Rust workspace (`crates/protocol`, `crates/video`, `crates/host`, `crates/client`).
- Implemented QUIC transport (`quinn` + `rustls` TLS 1.3) with self-signed host certificate generation, SHA-256 fingerprint pinning, TOFU pairing, length-prefixed JSON control/input framing, and binary H.264 video frame headers.
- Implemented BT.709 BGRA ↔ NV12 ↔ XRGB pixel conversion and Windows Media Foundation H.264 low-latency encoder/decoder (`CLSID_MSH264EncoderMFT` / `CLSID_MSH264DecoderMFT`) supporting odd dimensions and dynamic `MF_E_TRANSFORM_STREAM_CHANGE` resolution changes.
- Implemented `window-control-host` server (`serve`, `init-config`, `list-windows`, `print-pairing`) with launch-or-attach app management (`aurora`, `aurora-ng`, `music-library`, `totalcmd`), `Windows.Graphics.Capture` + `PrintWindow` fallback, DWM client-area cropping, icon extraction, multi-monitor `SendInput` mouse/scancode forwarding, and screensaver wake/keep-awake management.
- Implemented `window-control` client (`pair`, `list`, `windows`, `open`) with a `winit` + `softbuffer` native viewer window synchronized to remote title, icon, and size.
- Added unit tests across `protocol`, `video`, and `host`, plus cross-process loopback integration test (`e2e_quic_wgc_h264_loopback`).
