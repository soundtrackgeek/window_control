//! Shared wire protocol, framing, and TLS helpers for `window_control`.

pub mod framing;
pub mod messages;
pub mod tls;

pub use framing::{
    MAX_JSON_FRAME_BYTES, MAX_VIDEO_FRAME_BYTES, read_json_message, read_video_frame,
    write_json_message, write_video_frame,
};
pub use messages::{
    ALPN, AppEntry, ControlEvent, ControlRequest, DEFAULT_PORT, InputEvent, MouseButton,
    PROTOCOL_VERSION, VIDEO_FLAG_KEYFRAME, VideoFrameHeader, WindowEntry, WindowIcon,
    WindowMetadata,
};
pub use tls::{
    build_client_config, build_server_config, cert_fingerprint_sha256, install_crypto_provider,
    load_or_generate_host_cert, normalize_fingerprint,
};
