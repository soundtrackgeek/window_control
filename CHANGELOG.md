# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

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
