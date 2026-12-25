use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const PROTOCOL_VERSION: u32 = 5;
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const GIT_COMMIT: &str = env!("WC_GIT_COMMIT");
pub const GIT_FULL_COMMIT: &str = env!("WC_GIT_FULL_COMMIT");
pub const ALPN: &[u8] = b"window-control/1";
pub const DEFAULT_PORT: u16 = 7842;

pub fn version_display() -> String {
    format!("v{APP_VERSION} ({GIT_COMMIT})")
}

pub const STREAM_KIND_VIDEO: u8 = 1;
pub const STREAM_KIND_AUDIO: u8 = 2;
pub const STREAM_KIND_POPUP_VIDEO: u8 = 3;

pub const VIDEO_FLAG_KEYFRAME: u32 = 1 << 0;

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;
pub const AUDIO_FRAME_SAMPLES: u32 = 960;
pub const AUDIO_FLAG_SILENCE: u32 = 1 << 0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    #[default]
    Opus,
    Pcm16,
}

fn default_audio_enabled() -> bool {
    true
}

fn default_audio_bitrate_kbps() -> u32 {
    256
}

fn default_mute_host() -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioConfig {
    #[serde(default = "default_audio_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub codec: AudioCodec,
    #[serde(default = "default_audio_bitrate_kbps")]
    pub bitrate_kbps: u32,
    #[serde(default = "default_mute_host")]
    pub mute_host: bool,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            codec: AudioCodec::Opus,
            bitrate_kbps: 256,
            mute_host: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioStreamInfo {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u16,
    pub frame_samples: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppEntry {
    pub id: String,
    pub name: String,
    pub exe: String,
    pub running: bool,
    pub hwnd: Option<u64>,
    #[serde(default)]
    pub elevated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowEntry {
    pub hwnd: u64,
    pub pid: u32,
    pub title: String,
    pub exe: String,
    /// Empty when unknown, or when sent by a host older than v0.10.0.
    #[serde(default)]
    pub app_name: String,
    pub width: u32,
    pub height: u32,
    pub minimized: bool,
    #[serde(default)]
    pub elevated: bool,
}

impl WindowEntry {
    /// Label in the form `App: window title`, without repeating an app name the title ends with.
    pub fn label(&self) -> String {
        // Edge puts a zero-width space inside "Microsoft Edge" in its titles.
        let title = self.title.replace('\u{200b}', "");
        let title = title.trim();
        let app = self.app_name.trim();
        if app.is_empty() || title == app {
            return title.to_owned();
        }
        let window_name = title
            .strip_suffix(app)
            .and_then(|rest| {
                [" - ", " \u{2013} ", " \u{2014} "]
                    .iter()
                    .find_map(|separator| rest.strip_suffix(separator))
            })
            .unwrap_or(title);
        format!("{app}: {window_name}")
    }
}

mod base64_bytes {
    use super::*;

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        STANDARD.decode(encoded).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowIcon {
    pub width: u32,
    pub height: u32,
    #[serde(with = "base64_bytes")]
    pub rgba: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppIconEntry {
    pub id: String,
    pub name: String,
    pub icon: Option<WindowIcon>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatus {
    pub current_version: String,
    pub current_commit: String,
    pub local_head: String,
    pub remote_head: String,
    pub branch: String,
    pub commits_behind: u32,
    pub update_available: bool,
    pub dirty_worktree: bool,
    pub repo_dir: String,
    #[serde(default)]
    pub recent_commits: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateResult {
    pub updated: bool,
    pub restarting: bool,
    pub previous_commit: String,
    pub new_commit: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseResult {
    pub closed_count: u32,
    pub forced: bool,
    #[serde(default)]
    pub still_open: bool,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowMetadata {
    pub hwnd: u64,
    pub pid: u32,
    pub title: String,
    pub client_width: u32,
    pub client_height: u32,
    pub icon: Option<WindowIcon>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorShape {
    #[default]
    Default,
    Text,
    Pointer,
    Crosshair,
    Wait,
    Progress,
    NotAllowed,
    Move,
    EwResize,
    NsResize,
    NwseResize,
    NeswResize,
    Help,
    Hidden,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClipboardData {
    Text {
        text: String,
    },
    Dib {
        #[serde(with = "base64_bytes")]
        bytes: Vec<u8>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PopupInfo {
    pub hwnd: u64,
    pub title: String,
    pub rel_x: i32,
    pub rel_y: i32,
    pub width: u32,
    pub height: u32,
    pub decorated: bool,
    pub skip_taskbar: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoutedInput {
    #[serde(default)]
    pub hwnd: Option<u64>,
    pub event: InputEvent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlRequest {
    Hello {
        protocol_version: u32,
        auth_token: String,
        client_name: String,
    },
    ListApps,
    ListWindows,
    AttachApp {
        app_id: String,
        initial_width: Option<u32>,
        initial_height: Option<u32>,
        #[serde(default)]
        audio: Option<AudioConfig>,
        #[serde(default)]
        clipboard: Option<bool>,
        #[serde(default)]
        popups: Option<bool>,
    },
    AttachWindow {
        hwnd: u64,
        initial_width: Option<u32>,
        initial_height: Option<u32>,
        #[serde(default)]
        audio: Option<AudioConfig>,
        #[serde(default)]
        clipboard: Option<bool>,
        #[serde(default)]
        popups: Option<bool>,
    },
    Resize {
        width: u32,
        height: u32,
    },
    ClosePopup {
        hwnd: u64,
    },
    ResizePopup {
        hwnd: u64,
        width: u32,
        height: u32,
    },
    SetClipboard {
        data: ClipboardData,
    },
    RequestKeyframe,
    CloseSession {
        close_remote_window: bool,
    },
    GetAppIcons,
    CheckUpdate,
    TriggerUpdate {
        #[serde(default)]
        force: bool,
    },
    CloseApp {
        app_id: String,
        #[serde(default)]
        force: bool,
    },
    CloseWindow {
        hwnd: u64,
        #[serde(default)]
        force: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlEvent {
    Welcome {
        protocol_version: u32,
        host_name: String,
        #[serde(default)]
        host_version: Option<String>,
        #[serde(default)]
        host_commit: Option<String>,
        #[serde(default)]
        host_elevated: Option<bool>,
    },
    AuthError {
        message: String,
    },
    AppsList {
        apps: Vec<AppEntry>,
    },
    AppIcons {
        apps: Vec<AppIconEntry>,
    },
    WindowsList {
        windows: Vec<WindowEntry>,
    },
    UpdateStatus {
        status: UpdateStatus,
    },
    UpdateResult {
        result: UpdateResult,
    },
    CloseResult {
        result: CloseResult,
    },
    Attached {
        metadata: WindowMetadata,
        #[serde(default)]
        audio: Option<AudioStreamInfo>,
    },
    MetadataUpdated {
        title: String,
        client_width: u32,
        client_height: u32,
    },
    PopupOpened {
        popup: PopupInfo,
    },
    PopupUpdated {
        popup: PopupInfo,
    },
    PopupClosed {
        hwnd: u64,
    },
    CursorChanged {
        shape: CursorShape,
    },
    ClipboardUpdated {
        data: ClipboardData,
    },
    RemoteClosed {
        reason: String,
    },
    Error {
        message: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputEvent {
    MouseMove {
        nx: f32,
        ny: f32,
    },
    MouseButton {
        button: MouseButton,
        pressed: bool,
        nx: f32,
        ny: f32,
    },
    MouseWheel {
        delta_x: i32,
        delta_y: i32,
        nx: f32,
        ny: f32,
    },
    Key {
        scancode: u32,
        pressed: bool,
    },
    FocusChanged {
        focused: bool,
    },
    ReleaseAllKeys,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoFrameHeader {
    pub seq: u64,
    pub timestamp_us: u64,
    pub width: u32,
    pub height: u32,
    pub flags: u32,
    pub payload_len: u32,
}

impl VideoFrameHeader {
    pub const SIZE: usize = 32;

    pub fn is_keyframe(&self) -> bool {
        (self.flags & VIDEO_FLAG_KEYFRAME) != 0
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.seq.to_be_bytes());
        out[8..16].copy_from_slice(&self.timestamp_us.to_be_bytes());
        out[16..20].copy_from_slice(&self.width.to_be_bytes());
        out[20..24].copy_from_slice(&self.height.to_be_bytes());
        out[24..28].copy_from_slice(&self.flags.to_be_bytes());
        out[28..32].copy_from_slice(&self.payload_len.to_be_bytes());
        out
    }

    pub fn from_bytes(buf: [u8; Self::SIZE]) -> Self {
        Self {
            seq: u64::from_be_bytes(buf[0..8].try_into().expect("8 bytes")),
            timestamp_us: u64::from_be_bytes(buf[8..16].try_into().expect("8 bytes")),
            width: u32::from_be_bytes(buf[16..20].try_into().expect("4 bytes")),
            height: u32::from_be_bytes(buf[20..24].try_into().expect("4 bytes")),
            flags: u32::from_be_bytes(buf[24..28].try_into().expect("4 bytes")),
            payload_len: u32::from_be_bytes(buf[28..32].try_into().expect("4 bytes")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFrameHeader {
    pub seq: u64,
    pub timestamp_us: u64,
    pub flags: u32,
    pub payload_len: u32,
}

impl AudioFrameHeader {
    pub const SIZE: usize = 24;

    pub fn is_silence(&self) -> bool {
        (self.flags & AUDIO_FLAG_SILENCE) != 0
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.seq.to_be_bytes());
        out[8..16].copy_from_slice(&self.timestamp_us.to_be_bytes());
        out[16..20].copy_from_slice(&self.flags.to_be_bytes());
        out[20..24].copy_from_slice(&self.payload_len.to_be_bytes());
        out
    }

    pub fn from_bytes(buf: [u8; Self::SIZE]) -> Self {
        Self {
            seq: u64::from_be_bytes(buf[0..8].try_into().expect("8 bytes")),
            timestamp_us: u64::from_be_bytes(buf[8..16].try_into().expect("8 bytes")),
            flags: u32::from_be_bytes(buf[16..20].try_into().expect("4 bytes")),
            payload_len: u32::from_be_bytes(buf[20..24].try_into().expect("4 bytes")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_frame_header_roundtrip() {
        let header = VideoFrameHeader {
            seq: 42,
            timestamp_us: 1_234_567_890,
            width: 1440,
            height: 900,
            flags: VIDEO_FLAG_KEYFRAME,
            payload_len: 65_536,
        };
        let bytes = header.to_bytes();
        let decoded = VideoFrameHeader::from_bytes(bytes);
        assert_eq!(decoded, header);
        assert!(decoded.is_keyframe());
    }

    #[test]
    fn audio_frame_header_roundtrip() {
        let header = AudioFrameHeader {
            seq: 99,
            timestamp_us: 2_000_000,
            flags: AUDIO_FLAG_SILENCE,
            payload_len: 0,
        };
        let bytes = header.to_bytes();
        let decoded = AudioFrameHeader::from_bytes(bytes);
        assert_eq!(decoded, header);
        assert!(decoded.is_silence());
    }

    #[test]
    fn control_message_icon_roundtrip() {
        let event = ControlEvent::Attached {
            metadata: WindowMetadata {
                hwnd: 0x12345,
                pid: 999,
                title: "Aurora".into(),
                client_width: 1440,
                client_height: 900,
                icon: Some(WindowIcon {
                    width: 2,
                    height: 1,
                    rgba: vec![255, 0, 128, 255, 0, 255, 64, 255],
                }),
            },
            audio: Some(AudioStreamInfo {
                codec: AudioCodec::Opus,
                sample_rate: AUDIO_SAMPLE_RATE,
                channels: AUDIO_CHANNELS,
                frame_samples: AUDIO_FRAME_SAMPLES,
            }),
        };
        let json = serde_json::to_string(&event).expect("serialize");
        let parsed: ControlEvent = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, event);
    }

    #[test]
    fn audio_config_serde_defaults() {
        let cfg: AudioConfig = serde_json::from_str("{}").expect("empty json parses");
        assert_eq!(cfg, AudioConfig::default());
        assert!(cfg.enabled);
        assert_eq!(cfg.codec, AudioCodec::Opus);
        assert_eq!(cfg.bitrate_kbps, 256);
        assert!(cfg.mute_host);
    }

    #[test]
    fn milestone3_messages_roundtrip() {
        let routed = RoutedInput {
            hwnd: Some(0xABCD),
            event: InputEvent::Key {
                scancode: 0x1C,
                pressed: true,
            },
        };
        let r_json = serde_json::to_string(&routed).expect("serialize routed input");
        let r_back: RoutedInput = serde_json::from_str(&r_json).expect("deserialize routed input");
        assert_eq!(r_back, routed);

        // Ensure missing hwnd deserializes cleanly via #[serde(default)].
        let legacy: RoutedInput =
            serde_json::from_str(r#"{"event":{"type":"release_all_keys"}}"#).expect("legacy routed");
        assert_eq!(legacy.hwnd, None);
        assert_eq!(legacy.event, InputEvent::ReleaseAllKeys);

        let events = [
            ControlEvent::PopupOpened {
                popup: PopupInfo {
                    hwnd: 0x2222,
                    title: "Copy".into(),
                    rel_x: 120,
                    rel_y: 80,
                    width: 480,
                    height: 220,
                    decorated: true,
                    skip_taskbar: true,
                },
            },
            ControlEvent::CursorChanged {
                shape: CursorShape::EwResize,
            },
            ControlEvent::ClipboardUpdated {
                data: ClipboardData::Text {
                    text: "hello 🌍".into(),
                },
            },
            ControlEvent::ClipboardUpdated {
                data: ClipboardData::Dib {
                    bytes: vec![40, 0, 0, 0, 1, 2, 3, 4],
                },
            },
        ];
        for ev in events {
            let s = serde_json::to_string(&ev).expect("serialize");
            let p: ControlEvent = serde_json::from_str(&s).expect("deserialize");
            assert_eq!(p, ev);
        }
    }

    #[test]
    fn milestone4_messages_roundtrip() {
        let requests = [
            ControlRequest::GetAppIcons,
            ControlRequest::CheckUpdate,
            ControlRequest::TriggerUpdate { force: false },
            ControlRequest::TriggerUpdate { force: true },
        ];
        for req in requests {
            let s = serde_json::to_string(&req).expect("serialize request");
            let back: ControlRequest = serde_json::from_str(&s).expect("deserialize request");
            assert_eq!(back, req);
        }

        let force_default: ControlRequest =
            serde_json::from_str(r#"{"type":"trigger_update"}"#).expect("default force");
        assert_eq!(force_default, ControlRequest::TriggerUpdate { force: false });

        let welcome_legacy: ControlEvent =
            serde_json::from_str(r#"{"type":"welcome","protocol_version":4,"host_name":"HostA"}"#)
                .expect("legacy welcome without version");
        assert_eq!(
            welcome_legacy,
            ControlEvent::Welcome {
                protocol_version: 4,
                host_name: "HostA".into(),
                host_version: None,
                host_commit: None,
                host_elevated: None,
            }
        );

        let events = [
            ControlEvent::Welcome {
                protocol_version: PROTOCOL_VERSION,
                host_name: "JornComputer".into(),
                host_version: Some(APP_VERSION.into()),
                host_commit: Some(GIT_COMMIT.into()),
                host_elevated: Some(true),
            },
            ControlEvent::AppIcons {
                apps: vec![AppIconEntry {
                    id: "aurora".into(),
                    name: "Aurora".into(),
                    icon: Some(WindowIcon {
                        width: 1,
                        height: 1,
                        rgba: vec![1, 2, 3, 255],
                    }),
                }],
            },
            ControlEvent::UpdateStatus {
                status: UpdateStatus {
                    current_version: "0.4.0".into(),
                    current_commit: "abc12345".into(),
                    local_head: "abc12345deadbeef".into(),
                    remote_head: "fedcba9876543210".into(),
                    branch: "master".into(),
                    commits_behind: 2,
                    update_available: true,
                    dirty_worktree: false,
                    repo_dir: r"C:\_code\window_control".into(),
                    recent_commits: vec!["fedcba9 feat: update".into()],
                },
            },
            ControlEvent::UpdateResult {
                result: UpdateResult {
                    updated: true,
                    restarting: true,
                    previous_commit: "abc12345".into(),
                    new_commit: "fedcba98".into(),
                    message: "Updated and restarting".into(),
                },
            },
        ];
        for ev in events {
            let s = serde_json::to_string(&ev).expect("serialize event");
            let back: ControlEvent = serde_json::from_str(&s).expect("deserialize event");
            assert_eq!(back, ev);
        }
    }

    #[test]
    fn milestone5_close_messages_roundtrip() {
        let requests = [
            ControlRequest::CloseApp {
                app_id: "aurora".into(),
                force: false,
            },
            ControlRequest::CloseApp {
                app_id: "totalcmd".into(),
                force: true,
            },
            ControlRequest::CloseWindow {
                hwnd: 0x1234_5678,
                force: false,
            },
            ControlRequest::CloseWindow {
                hwnd: 0x1234_5678,
                force: true,
            },
        ];
        for req in requests {
            let s = serde_json::to_string(&req).expect("serialize close request");
            let back: ControlRequest = serde_json::from_str(&s).expect("deserialize close request");
            assert_eq!(back, req);
        }

        let default_force: ControlRequest =
            serde_json::from_str(r#"{"type":"close_app","app_id":"aurora"}"#)
                .expect("default force false");
        assert_eq!(
            default_force,
            ControlRequest::CloseApp {
                app_id: "aurora".into(),
                force: false,
            }
        );

        let ev = ControlEvent::CloseResult {
            result: CloseResult {
                closed_count: 1,
                forced: true,
                still_open: false,
                message: "Force-closed Task Manager".into(),
            },
        };
        let s = serde_json::to_string(&ev).expect("serialize close result");
        let back: ControlEvent = serde_json::from_str(&s).expect("deserialize close result");
        assert_eq!(back, ev);
    }

    #[test]
    fn window_label_puts_app_name_first() {
        let label = |app_name: &str, title: &str| {
            WindowEntry {
                hwnd: 1,
                pid: 1,
                title: title.into(),
                exe: String::new(),
                app_name: app_name.into(),
                width: 100,
                height: 100,
                minimized: false,
                elevated: false,
            }
            .label()
        };
        assert_eq!(
            label("Microsoft Edge", "News - Microsoft\u{200b} Edge"),
            "Microsoft Edge: News"
        );
        assert_eq!(label("Microsoft Edge app", "Reddit"), "Microsoft Edge app: Reddit");
        assert_eq!(label("Notepad++", "*new 294 - Notepad++"), "Notepad++: *new 294");
        assert_eq!(label("Aurora", "Aurora"), "Aurora");
        assert_eq!(label("", "Calculator"), "Calculator");
    }

    #[test]
    fn window_entry_from_older_host_has_no_app_name() {
        let entry: WindowEntry = serde_json::from_str(
            r#"{"hwnd":1,"pid":2,"title":"T","exe":"a.exe","width":3,"height":4,"minimized":false}"#,
        )
        .expect("deserialize entry without app_name");
        assert_eq!(entry.label(), "T");
    }
}
