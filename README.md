# window_control

Stream and control a single Windows application window from one Windows PC (`JornComputer`) to another (`Keiya`) over your LAN or Tailscale using QUIC, `Windows.Graphics.Capture`, and hardware/Media Foundation H.264.

Instead of pulling over your entire desktop with RDP or locking your active console session, `window-control` attaches directly to a live window (or launches the app if it isn't running yet) and renders just that window locally with native title, icon, resizing, and input forwarding.

---

## Features (v0.11.0)

- **Streaming Badge:** Every streamed window shows a small blue broadcast badge on its taskbar button, so remote apps are easy to tell apart from local ones. If it is missing, turn on **Show badges on taskbar apps** in Windows taskbar settings.
- **System Tray Launcher (`window-control tray` / `window-controlw.exe`):** Persistent Windows notification-area launcher on `Keiya` with zero console window, live configured-app status (`●` running / `○` stopped), host elevation status (`admin` / `non-elevated`), `Open Windows` submenu listing each window as `App: window title` (e.g. `Microsoft Edge: News`; installed Edge/Chrome apps show as `Microsoft Edge app: Reddit`), **`Close Remote App` submenu** (graceful `WM_CLOSE` + nested `Force Close (Terminate)` for running configured apps and open windows, including `[admin]` badges for elevated windows), Start Menu shortcut creation, and integrated Git updates for both Client and Host. Host also supports a companion tray icon via `window-control-hostw.exe serve` (or `--tray`).
- **Remote App & Elevated Window Closing (`window-control close`):** Gracefully sends `WM_CLOSE` (`close <app-id | hwnd> [--hwnd]`) or force-terminates the target process tree (`--force`) on the host from the client CLI or tray menu—refusing to force-kill critical Windows/shell processes (`explorer.exe`, `dwm.exe`, `csrss.exe`, etc.) or the host itself. When the host runs elevated (`install-autostart --elevated`), it can also close, focus, and click past elevated windows (such as Task Manager or CrystalDiskInfo); if non-elevated, UIPI denials return an explicit actionable error pointing to `install-autostart --elevated`.
- **Taskbar `.lnk` Shortcuts & Per-App Grouping (`window-control create-shortcuts`):** Extracts app icons on the host even for stopped apps (`GetAppIcons`), writes 32-bit BGRA `.ico` files into `%APPDATA%\window-control\icons\`, and generates `.lnk` shortcuts (`IShellLinkW` + `IPropertyStore` `PKEY_AppUserModel_ID`) targeting `window-controlw.exe`. Setting `WindowControl.App.<app_id>` via `SetCurrentProcessExplicitAppUserModelID` before window creation lets Windows pin and group Album Fixer, Aurora, Aurora NG, FileSeek, Flipside, Forever, GoodSync, Music Library, Total Commander, and Waves as separate taskbar icons. Windows opened by HWND (tray **Open Windows** or `open <hwnd> --hwnd`) also show the remote app's icon and get their own taskbar button, without needing a configured app or shortcut.
- **Interactive Logon Auto-Start (`install-autostart` / `uninstall-autostart` / `autostart-status`):** Configures Task Scheduler `LogonTrigger` (`InteractiveToken` in Session 1, no idle or execution timeout, auto-restart on failure) running `window-control-hostw.exe serve` (`\WindowControlHost`) on `JornComputer` and `window-controlw.exe tray` (`\WindowControlTray`) on `Keiya`, logging to `%APPDATA%\window-control\host.log` and `client.log`.
- **Git Self-Updating & Safe Live Binary Restart (`update`):** Checks `git fetch` / commit delta against `origin/master`, pulls fast-forward commits (`--ff-only`), rebuilds release binaries with `cargo build --release`, swaps running/locked `.exe` binaries safely via `.old` rename + rollback (cleaned up on startup), and cleanly shuts down and restarts host/tray (`--host` / `--all` supported directly from `Keiya` — Host updates before Client).
- **QUIC Transport & Pinned TLS:** Built on `quinn` + `rustls` (TLS 1.3). First run generates a self-signed host certificate and 32-char auth token; clients verify the host's SHA-256 certificate fingerprint (with optional Trust-On-First-Use pairing).
- **Single-Window Capture (`Windows.Graphics.Capture` + `PrintWindow` fallback):** Captures just the target window (`CreateForWindow`) with DWM client-area cropping (`DWMWA_EXTENDED_FRAME_BOUNDS` + `ClientToScreen`), automatically falling back to `PrintWindow` if WGC is unavailable or delivers zero frames within 1.5s.
- **Process-Tree Popup, Dropdown & Menu Mirroring:** Tracks secondary top-level dialogs, tool windows, Lister viewers, right-click context menus, and WebView2/Chromium `<select>` dropdowns (`Chrome_WidgetWin_*` / `ComboLBox` / `#32768`) across the entire attached process tree (including child `msedgewebview2.exe` processes) and owner chains via `SetWinEventHook` + 150 ms reconciliation sweeps, preserving popup focus and scaling undecorated popup coordinates and sizes proportionally on the client viewer. Other main windows of the same app that were already open (e.g. a second Edge or File Explorer window) and installed Edge/Chrome apps are not opened along with the streamed window.
- **Cursor Shape Sync:** Mirrors the host cursor shape (`GetCursorInfo`) — arrow, I-beam, hand pointer, resize arrows, wait/progress, crosshair, hidden, etc. — directly onto Keiya's local windows.
- **Bidirectional Clipboard Sync:** Syncs UTF-8 text (`CF_UNICODETEXT`) and DIB images (`CF_DIB`) between `JornComputer` and `Keiya` using sequence-number polling and SHA-256 content deduplication to prevent echo loops.
- **Low-Latency Media Foundation H.264:** Converts BGRA to BT.709 NV12 and encodes/decodes with `CLSID_MSH264EncoderMFT` / `CLSID_MSH264DecoderMFT` in low-latency zero-B-frame mode, handling odd window dimensions and dynamic resize (`MF_E_TRANSFORM_STREAM_CHANGE`).
- **Per-App WASAPI Music Audio:** Captures only the attached application's process tree on Windows 10 20H1+/Windows 11 (`VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` + `INCLUDE_TARGET_PROCESS_TREE`), encodes 48 kHz stereo audio with pure-Rust **Opus (256 kbps Music mode)** or optional **lossless 16-bit PCM**, and streams over a dedicated QUIC audio stream alongside video.
- **Host Auto-Mute & Safe Restore:** Mutes active physical render endpoints (`IAudioEndpointVolume`) on `JornComputer` while streaming app audio — tracking and restoring only endpoints it muted — on session close, error, or `Ctrl+C`.
- **Adaptive Client Playback:** Plays decoded audio via `cpal` and a lock-free `rtrb` jitter buffer with stateful stereo resampling, channel mixing, silence suppression handling, and PLC/ramp-to-zero underrun smoothing.
- **Launch-or-Attach Semantics:** Looking up an `app_id` attaches to an already-open window (restoring it if minimized) without restarting it, or launches the executable and waits for its window if closed.
- **Native Input & Resizing:** Forwards mouse moves, clicks (`Left`/`Right`/`Middle`/`X1`/`X2`), vertical & horizontal wheel events, and hardware scan-code keyboard events (including extended keys) across multi-monitor virtual-desktop coordinates (`SendInput` `MOUSEEVENTF_VIRTUALDESK` moves, pinned to the exact pixel with `SetCursorPos`). Resizing the local viewer window resizes the remote client area (`SetWindowPos`) while keeping the visible DWM frame clamped inside the monitor's work area so offscreen edges are never clipped. A remote window that is maximized on a larger host monitor is un-maximized and fitted to the viewer, and anything that cannot be resized is letterboxed instead of stretched.
- **Screensaver Handling:** Wakes an active screensaver and holds `SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED)` on a dedicated keep-awake thread while a stream is active, releasing it when the session ends.

---

## Workspace Structure

| Crate | Purpose |
|---|---|
| [`crates/protocol`](crates/protocol) | Wire messages (`ControlRequest`, `ControlEvent`, `RoutedInput`, `PopupInfo`, `CursorShape`, `ClipboardData`, `UpdateStatus`/`UpdateResult`, frame headers), pure-Rust `.ico` encoder, Git self-updater, Task Scheduler XML installer, framing, and TLS fingerprint pinning |
| [`crates/video`](crates/video) | BT.709 BGRA ↔ NV12 ↔ XRGB conversion and Media Foundation H.264 encoder/decoder |
| [`crates/audio`](crates/audio) | Pure-Rust Opus (`mousiki`) / PCM16 codecs, stateful stereo resampler, lock-free `rtrb` jitter buffer, and `cpal` playback |
| [`crates/host`](crates/host) | `window-control-host.exe` + `window-control-hostw.exe` servers, config, window/popup tracking (`SetWinEventHook`), WGC/`PrintWindow` capture, WASAPI process loopback audio, mute guard, cursor/clipboard sync, `SendInput`, screensaver guard, host tray, autostart, and self-updater |
| [`crates/client`](crates/client) | `window-control.exe` + `window-controlw.exe` clients (`pair`, `list`, `windows`, `open`, `tray`, `create-shortcuts`, `install-autostart`, `update`), audio playback, `.lnk`/`.ico` generator, AUMID taskbar grouping, tray launcher, and multi-window `winit` + `softbuffer` native viewer |

---

## Building

Requires Rust 1.95+ on Windows (`x86_64-pc-windows-msvc`):

```powershell
cargo build --release --workspace
```

Outputs:
- `target\release\window-control-host.exe` & `window-control-hostw.exe` (console CLI + windowless tray/autostart host on `JornComputer`)
- `target\release\window-control.exe` & `window-controlw.exe` (console CLI + windowless tray/shortcut client on `Keiya`)

---

## Quick Start

### 1. On the Host (`JornComputer`)

Initialize `%APPDATA%\window-control\host.toml` and generate the TLS certificate:

```powershell
.\target\release\window-control-host.exe init-config
```

This prints your host's SHA-256 certificate fingerprint, generated `auth_token`, and the exact `pair` command to run on `Keiya`. Start listening on UDP port `7842` (make sure Windows Firewall allows inbound UDP `7842` on Private/Tailscale networks):

```powershell
.\target\release\window-control-host.exe serve
```

Other host commands:

```powershell
.\target\release\window-control-host.exe list-windows
.\target\release\window-control-host.exe print-pairing
.\target\release\window-control-host.exe install-autostart   # logon Session-1 task (\WindowControlHost)
.\target\release\window-control-host.exe install-autostart --elevated   # run as HighestAvailable (needed for elevated apps)
.\target\release\window-control-host.exe autostart-status
.\target\release\window-control-host.exe uninstall-autostart
.\target\release\window-control-host.exe update --check      # check origin/master for new commits
.\target\release\window-control-host.exe update              # pull + rebuild + swap binaries
```

You can also launch `.\target\release\window-control-hostw.exe serve` directly for a console-free host with a notification-area icon (`Check for Updates`, `Update & Restart`, `Copy Pairing Command`, `Quit Host`).

### 2. On the Client (`Keiya`)

Pair once using the host's LAN/Tailscale hostname (or IP), auth token, and SHA-256 fingerprint:

```powershell
window-control.exe pair --host jorncomputer:7842 --token <AUTH_TOKEN> --fingerprint <CERT_SHA256>
```

Launch the persistent system tray menu (or use `window-controlw.exe tray`), generate Start Menu / Desktop `.lnk` taskbar shortcuts, and configure logon auto-start:

```powershell
window-controlw.exe tray
window-control.exe create-shortcuts --desktop
window-control.exe install-autostart                         # logon task (\WindowControlTray)
window-control.exe autostart-status
```

Check for or install updates from Git (pass `--clone` on first update if `Keiya` doesn't have the Git repo checked out locally yet):

```powershell
window-control.exe update --all --check                      # check both Host and Client
window-control.exe update --all --restart-tray               # update Host first, then Client + tray
window-control.exe update --host                             # trigger remote update + restart on Host
```

List configured apps or currently open windows on the host:

```powershell
window-control.exe list
window-control.exe windows
```

Close a running configured app or open window on the host (graceful `WM_CLOSE`, or `--force` to terminate the process tree):

```powershell
window-control.exe close album-fixer
window-control.exe close album-fixer --force
window-control.exe close 0x1a0b2c --hwnd
window-control.exe close 0x1a0b2c --hwnd --force
```

Open a configured app (attaches if running, or launches if stopped):

```powershell
window-control.exe open album-fixer
window-control.exe open aurora
window-control.exe open aurora-ng
window-control.exe open fileseek
window-control.exe open flipside
window-control.exe open forever
window-control.exe open goodsync
window-control.exe open music-library
window-control.exe open totalcmd
window-control.exe open waves
```

Or attach directly to any open window by HWND:

```powershell
window-control.exe open 0x1a0b2c --hwnd
```

Optional flags on `open`:
- `--width <px>` / `--height <px>`: resize the remote window's client area on attach
- `--close-remote-on-exit`: send `WM_CLOSE` to the remote window when you close the local viewer (by default, closing the local viewer leaves the remote app running)
- `--no-audio`: disable per-app audio streaming for this session (video-only)
- `--audio-codec <opus|pcm>`: select `opus` (default, 256 kbps Music mode) or lossless 16-bit `pcm`
- `--audio-bitrate <kbps>`: Opus bitrate in kbps (default `256`)
- `--keep-host-audio`: keep the host PC's speakers unmuted while streaming audio
- `--no-clipboard`: disable bidirectional clipboard sync for this session
- `--no-popups`: disable popup/dialog/menu window mirroring for this session
- `--host`, `--token`, `--fingerprint`, `--config <path>`, `--insecure`: per-invocation connection overrides

---

## Configuration

### Host (`%APPDATA%\window-control\host.toml`)

Created automatically on first run of `init-config` or `serve`:

```toml
bind_addr = "0.0.0.0:7842"
auth_token = "<auto-generated-32-hex>"
cert_path = "C:\\Users\\...\\AppData\\Roaming\\window-control\\host-cert.der"
key_path = "C:\\Users\\...\\AppData\\Roaming\\window-control\\host-key.der"
fps = 60
bitrate_kbps = 12000
audio_enabled = true
audio_codec = "opus"
audio_bitrate_kbps = 256
mute_host_during_stream = true
clipboard_sync = true
cursor_sync = true
popup_mirroring = true
# Optional Git updater overrides (auto-detected from current exe or %LOCALAPPDATA%\window-control\repo):
# repo_dir = "C:\\_code\\window_control"
git_repo_url = "https://github.com/soundtrackgeek/window_control.git"
git_branch = "master"

[apps.album-fixer]
name = "Album Fixer"
exe = "C:\\Users\\jtill\\AppData\\Local\\Album Fixer\\album-fixer.exe"
args = []
capture_mode = "client"

[apps.aurora]
name = "Aurora"
exe = "C:\\Users\\jtill\\AppData\\Local\\Aurora\\aurora.exe"
args = []
capture_mode = "client"

[apps.aurora-ng]
name = "Aurora NG"
exe = "C:\\Users\\jtill\\AppData\\Local\\Programs\\Aurora NG\\Aurora NG.exe"
args = []
capture_mode = "client"

[apps.fileseek]
name = "FileSeek"
exe = "C:\\Program Files\\FileSeek\\FileSeek.exe"
args = []
capture_mode = "client"

[apps.flipside]
name = "Flipside"
exe = "C:\\Users\\jtill\\AppData\\Local\\Flipside\\flipside.exe"
args = []
capture_mode = "client"

[apps.forever]
name = "Forever"
exe = "C:\\Users\\jtill\\AppData\\Local\\Forever\\forever.exe"
args = []
capture_mode = "client"

[apps.goodsync]
name = "GoodSync"
exe = "C:\\Program Files\\Siber Systems\\GoodSync\\GoodSync.exe"
args = []
capture_mode = "client"

[apps.music-library]
name = "Music Library"
exe = "C:\\Users\\jtill\\AppData\\Local\\Music Library\\music-library.exe"
args = []
capture_mode = "client"

[apps.totalcmd]
name = "Total Commander"
exe = "C:\\Program Files\\totalcmd\\TOTALCMD64.EXE"
args = []
capture_mode = "client"

[apps.waves]
name = "Waves"
exe = "C:\\Users\\jtill\\AppData\\Local\\Programs\\Waves\\Waves.exe"
args = []
capture_mode = "client"
```

- `capture_mode = "client"` (default): crops out the remote Windows titlebar/borders so the local window frame hosts the app content seamlessly.
- Browser entries (e.g. `msedge.exe`) only match normal browser windows, not web apps installed through the browser, unless `args` contains `--app-id=` or `--app=`. Force-closing a browser still ends its web apps too, because they share its processes.
- `capture_mode = "window"`: streams the full DWM window bounds including the remote frame.

### Client (`%APPDATA%\window-control\client.toml`)

```toml
host = "jorncomputer:7842"
auth_token = "<auto-generated-32-hex>"
cert_fingerprint = "aa:bb:cc:..."
trust_on_first_use = true
audio_enabled = true
audio_codec = "opus"
audio_bitrate_kbps = 256
mute_host_during_stream = true
clipboard_sync = true
popup_mirroring = true
auto_check_updates = true
# Optional Git updater overrides:
# repo_dir = "C:\\_code\\window_control"
git_repo_url = "https://github.com/soundtrackgeek/window_control.git"
git_branch = "master"
```

All `audio_*`, `mute_host_during_stream`, `clipboard_sync`, `cursor_sync`, `popup_mirroring`, `repo_dir`, `git_*`, and `auto_check_updates` fields default cleanly when loading existing `0.1.x`–`0.3.x` config files (`#[serde(default)]`). Wire protocol `v5` (`PROTOCOL_VERSION = 5`) expects matching `0.7.x`–`0.8.x` host and client binaries.

---

## Troubleshooting

- **Tailscale MTU (`WSAEMSGSIZE` / error 10040):** QUIC sets `initial_mtu(1200)` with MTU discovery disabled so UDP datagrams remain below Tailscale's 1280-byte TUN MTU.
- **Firewall:** Ensure Windows Firewall allows inbound UDP port `7842` on Private and Tailscale networks on the host PC (`JornComputer`).
- **RDP sessions:** If the host PC is currently viewed through Remote Desktop (`mstsc.exe`), do **not** minimize the RDP window while sending input — Windows suspends RDP session GUI input when the RDP client window is minimized. Either keep the RDP window unminimized or disconnect RDP and let the host remain on its console/virtual display.
- **Blank viewer / `SetCursorPos failed ... HRESULT(0x00000000)`:** This occurs either when Windows' active input desktop is not the unlocked desktop (Lock Screen, UAC prompt, active screensaver, or minimized RDP window) **or** when an **elevated (`High` integrity) window** such as Task Manager (`Taskmgr.exe`) or CrystalDiskInfo (`DiskInfo64.exe`) holds foreground focus while `window-control-hostw.exe` runs non-elevated (`Medium` integrity). Under Windows UIPI, `SetCursorPos` fails with `HRESULT(0x00000000)`, `SetForegroundWindow` cannot pull focus away from the elevated window, and `SendInput` returns `> 0` while events are silently dropped. Host warnings now log `host_elevated` and foreground `elevated` status to make this immediately visible. Close/unfocus the elevated window, or reinstall `\WindowControlHost` from an elevated PowerShell with `window-control-host.exe install-autostart --elevated` and restart it (note: apps cold-launched directly by an elevated host inherit elevation).
- **Per-app audio:** Per-process audio loopback requires Windows 10 build 19041 (20H1) or Windows 11 and works with shared-mode audio apps (such as Aurora, Aurora NG, and Music Library). If loopback initialization fails, the host logs a warning and falls back to video-only streaming. Host speaker mute tracks and restores only endpoints it muted (on detach or `Ctrl+C`), or pass `--keep-host-audio` to disable muting.
- **Input diagnostics:** Run the host with debug logging to inspect accepted input streams and mouse/keyboard events:

  ```powershell
  $env:RUST_LOG = "debug"
  .\target\release\window-control-host.exe serve
  ```

---

## Development & Verification

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

`cargo test` also checks that the version in the "Features" heading above and the latest `CHANGELOG.md` entry match `Cargo.toml`.

---

## Roadmap

- **Milestone 1 — Core Window Streaming & Input (Complete in v0.1.x):** QUIC + pinned TLS, single-window WGC/`PrintWindow` capture, Media Foundation H.264, native resizing, multi-monitor `SendInput`, and screensaver keep-awake.
- **Milestone 2 — Per-App Music Audio (Complete in v0.2.0):** Windows 10 20H1+/Windows 11 WASAPI Process Loopback (`INCLUDE_TARGET_PROCESS_TREE`) → pure-Rust Opus 256 kbps Music / lossless PCM16, lock-free `rtrb` jitter-buffered `cpal` playback, and automatic host speaker mute/restore.
- **Milestone 3 — Multi-Window & Desktop Integration (Complete in v0.3.0):** PID popup/dialog/menu mirroring (`SetWinEventHook`) for apps like Total Commander, cursor shape sync, and bidirectional clipboard sync (`CF_UNICODETEXT` + `CF_DIB`).
- **Milestone 4 — Launcher, Taskbar Shortcuts, Auto-Start & Git Self-Updater (Complete in v0.4.0):** GUI-subsystem companion binaries (`window-controlw.exe` / `window-control-hostw.exe`), system tray launchers on `Keiya` and `JornComputer`, `.lnk` shortcut generator with extracted `.ico` icons and per-app `AppUserModelID`s (`PKEY_AppUserModel_ID` + `SetCurrentProcessExplicitAppUserModelID`) for separate taskbar pinning, interactive Session-1 Task Scheduler logon installers, and Git-based local & remote self-updating with safe live binary swap and clean restart.
