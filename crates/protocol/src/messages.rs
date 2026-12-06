use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const PROTOCOL_VERSION: u32 = 1;
pub const ALPN: &[u8] = b"window-control/1";
pub const DEFAULT_PORT: u16 = 7842;

pub const VIDEO_FLAG_KEYFRAME: u32 = 1 << 0;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppEntry {
    pub id: String,
    pub name: String,
    pub exe: String,
    pub running: bool,
    pub hwnd: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowEntry {
    pub hwnd: u64,
    pub pid: u32,
    pub title: String,
    pub exe: String,
    pub width: u32,
    pub height: u32,
    pub minimized: bool,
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
pub struct WindowMetadata {
    pub hwnd: u64,
    pub pid: u32,
    pub title: String,
    pub client_width: u32,
    pub client_height: u32,
    pub icon: Option<WindowIcon>,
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
    },
    AttachWindow {
        hwnd: u64,
        initial_width: Option<u32>,
        initial_height: Option<u32>,
    },
    Resize {
        width: u32,
        height: u32,
    },
    RequestKeyframe,
    CloseSession {
        close_remote_window: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlEvent {
    Welcome {
        protocol_version: u32,
        host_name: String,
    },
    AuthError {
        message: String,
    },
    AppsList {
        apps: Vec<AppEntry>,
    },
    WindowsList {
        windows: Vec<WindowEntry>,
    },
    Attached {
        metadata: WindowMetadata,
    },
    MetadataUpdated {
        title: String,
        client_width: u32,
        client_height: u32,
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
        };
        let json = serde_json::to_string(&event).expect("serialize");
        let parsed: ControlEvent = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, event);
    }
}
