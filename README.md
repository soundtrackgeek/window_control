# window_control

Stream and control a single Windows application window from one Windows PC (`JornComputer`) to another (`Keiya`) over your LAN or Tailscale using QUIC, `Windows.Graphics.Capture`, and hardware/Media Foundation H.264.

Instead of pulling over your entire desktop with RDP or locking your active console session, `window-control` attaches directly to a live window (or launches the app if it isn't running yet) and renders just that window locally with native title, icon, resizing, and input forwarding.

---

## Features (v0.3.0)

- **QUIC Transport & Pinned TLS:** Built on `quinn` + `rustls` (TLS 1.3). First run generates a self-signed host certificate and 32-char auth token; clients verify the host's SHA-256 certificate fingerprint (with optional Trust-On-First-Use pairing).
- **Single-Window Capture (`Windows.Graphics.Capture` + `PrintWindow` fallback):** Captures just the target window (`CreateForWindow`) with DWM client-area cropping (`DWMWA_EXTENDED_FRAME_BOUNDS` + `ClientToScreen`), automatically falling back to `PrintWindow` if WGC is unavailable or delivers zero frames within 1.5s.
- **PID Popup, Dialog & Menu Mirroring:** Tracks secondary top-level dialogs, tool windows, Lister viewers, and right-click context menus owned by the attached app's PID via `SetWinEventHook` + periodic reconciliation, opening dedicated `STREAM_KIND_POPUP_VIDEO` QUIC streams and local owned `winit` windows (with borderless no-focus rendering for `#32768` menus and per-HWND input/resize/close routing).
- **Cursor Shape Sync:** Mirrors the host cursor shape (`GetCursorInfo`) — arrow, I-beam, hand pointer, resize arrows, wait/progress, crosshair, hidden, etc. — directly onto Keiya's local windows.
- **Bidirectional Clipboard Sync:** Syncs UTF-8 text (`CF_UNICODETEXT`) and DIB images (`CF_DIB`) between `JornComputer` and `Keiya` using sequence-number polling and SHA-256 content deduplication to prevent echo loops.
- **Low-Latency Media Foundation H.264:** Converts BGRA to BT.709 NV12 and encodes/decodes with `CLSID_MSH264EncoderMFT` / `CLSID_MSH264DecoderMFT` in low-latency zero-B-frame mode, handling odd window dimensions and dynamic resize (`MF_E_TRANSFORM_STREAM_CHANGE`).
- **Per-App WASAPI Music Audio:** Captures only the attached application's process tree on Windows 10 20H1+/Windows 11 (`VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` + `INCLUDE_TARGET_PROCESS_TREE`), encodes 48 kHz stereo audio with pure-Rust **Opus (256 kbps Music mode)** or optional **lossless 16-bit PCM**, and streams over a dedicated QUIC audio stream alongside video.
- **Host Auto-Mute & Safe Restore:** Mutes active physical render endpoints (`IAudioEndpointVolume`) on `JornComputer` while streaming app audio — tracking and restoring only endpoints it muted — on session close, error, or `Ctrl+C`.
- **Adaptive Client Playback:** Plays decoded audio via `cpal` and a lock-free `rtrb` jitter buffer with stateful stereo resampling, channel mixing, silence suppression handling, and PLC/ramp-to-zero underrun smoothing.
- **Launch-or-Attach Semantics:** Looking up an `app_id` attaches to an already-open window (restoring it if minimized) without restarting it, or launches the executable and waits for its window if closed.
- **Native Input & Resizing:** Forwards mouse moves, clicks (`Left`/`Right`/`Middle`/`X1`/`X2`), vertical & horizontal wheel events, and hardware scan-code keyboard events (including extended keys) across multi-monitor virtual-desktop coordinates (`SetCursorPos` with `SendInput` `MOUSEEVENTF_VIRTUALDESK` fallback). Resizing the local viewer window resizes the remote client area (`SetWindowPos`).
- **Screensaver Handling:** Wakes an active screensaver and holds `SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED)` on a dedicated keep-awake thread while a stream is active, releasing it when the session ends.

---

## Workspace Structure

| Crate | Purpose |
|---|---|
| [`crates/protocol`](crates/protocol) | Wire messages (`ControlRequest`, `ControlEvent`, `RoutedInput`, `PopupInfo`, `CursorShape`, `ClipboardData`, frame headers), stream-kind multiplexing, async framing, and TLS fingerprint pinning |
| [`crates/video`](crates/video) | BT.709 BGRA ↔ NV12 ↔ XRGB conversion and Media Foundation H.264 encoder/decoder |
| [`crates/audio`](crates/audio) | Pure-Rust Opus (`mousiki`) / PCM16 codecs, stateful stereo resampler, lock-free `rtrb` jitter buffer, and `cpal` playback |
| [`crates/host`](crates/host) | `window-control-host.exe` server, config, window/popup tracking (`SetWinEventHook`), WGC/`PrintWindow` capture, WASAPI process loopback audio, endpoint auto-mute, cursor/clipboard sync, `SendInput`, screensaver guard |
| [`crates/client`](crates/client) | `window-control.exe` CLI (`pair`, `list`, `windows`, `open`), audio playback pipeline, clipboard/cursor sync, and multi-window `winit` + `softbuffer` native viewer |

---

## Building

Requires Rust 1.95+ on Windows (`x86_64-pc-windows-msvc`):

```powershell
cargo build --release --workspace
```

Outputs:
- `target\release\window-control-host.exe` (run on the host PC, e.g. `JornComputer`)
- `target\release\window-control.exe` (copy to or build on the client PC, e.g. `Keiya`)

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
```

### 2. On the Client (`Keiya`)

Pair once using the host's LAN/Tailscale hostname (or IP), auth token, and SHA-256 fingerprint:

```powershell
window-control.exe pair --host jorncomputer:7842 --token <AUTH_TOKEN> --fingerprint <CERT_SHA256>
```

List configured apps or currently open windows on the host:

```powershell
window-control.exe list
window-control.exe windows
```

Open a configured app (attaches if running, or launches if stopped):

```powershell
window-control.exe open aurora
window-control.exe open aurora-ng
window-control.exe open music-library
window-control.exe open totalcmd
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
```

- `capture_mode = "client"` (default): crops out the remote Windows titlebar/borders so the local window frame hosts the app content seamlessly.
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
```

All `audio_*`, `mute_host_during_stream`, `clipboard_sync`, `cursor_sync`, and `popup_mirroring` fields default cleanly when loading existing `0.1.x`/`0.2.x` config files (`#[serde(default)]`). Wire protocol `v3` (`PROTOCOL_VERSION = 3`) requires matching `0.3.0` host and client binaries.

---

## Troubleshooting

- **Tailscale MTU (`WSAEMSGSIZE` / error 10040):** QUIC sets `initial_mtu(1200)` with MTU discovery disabled so UDP datagrams remain below Tailscale's 1280-byte TUN MTU.
- **Firewall:** Ensure Windows Firewall allows inbound UDP port `7842` on Private and Tailscale networks on the host PC (`JornComputer`).
- **RDP sessions:** If the host PC is currently viewed through Remote Desktop (`mstsc.exe`), do **not** minimize the RDP window while sending input — Windows suspends RDP session GUI input when the RDP client window is minimized. Either keep the RDP window unminimized or disconnect RDP and let the host remain on its console/virtual display.
- **Blank viewer / `SetCursorPos failed ... HRESULT(0x00000000)`:** This occurs when Windows' active input desktop is not the unlocked desktop (for example, Lock Screen, a UAC prompt, an active screensaver, or a minimized RDP window). Keep the host unlocked with no minimized RDP window; `v0.2.2` also dismisses `Screen-saver` desktop windows on connect and automatically falls back from `Windows.Graphics.Capture` to `PrintWindow` after 1.5 seconds if WGC delivers zero frames.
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

---

## Roadmap

- **Milestone 1 — Core Window Streaming & Input (Complete in v0.1.x):** QUIC + pinned TLS, single-window WGC/`PrintWindow` capture, Media Foundation H.264, native resizing, multi-monitor `SendInput`, and screensaver keep-awake.
- **Milestone 2 — Per-App Music Audio (Complete in v0.2.0):** Windows 10 20H1+/Windows 11 WASAPI Process Loopback (`INCLUDE_TARGET_PROCESS_TREE`) → pure-Rust Opus 256 kbps Music / lossless PCM16, lock-free `rtrb` jitter-buffered `cpal` playback, and automatic host speaker mute/restore.
- **Milestone 3 — Multi-Window & Desktop Integration (Complete in v0.3.0):** PID popup/dialog/menu mirroring (`SetWinEventHook`) for apps like Total Commander, cursor shape sync, and bidirectional clipboard sync (`CF_UNICODETEXT` + `CF_DIB`).
- **Milestone 4 — Launcher, Taskbar Shortcuts & Auto-Start:** Tray launcher UI on `Keiya`, `.lnk` shortcut generator with extracted `.ico` icons and per-app `AppUserModelID`s for separate taskbar pinning, and Windows logon Scheduled Task installer for `JornComputer`.
