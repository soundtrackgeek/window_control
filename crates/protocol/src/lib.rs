//! Shared wire protocol, framing, and TLS helpers for `window_control`.

pub mod framing;
pub mod messages;
pub mod tls;

pub use framing::{
    MAX_AUDIO_FRAME_BYTES, MAX_CLIPBOARD_BYTES, MAX_JSON_FRAME_BYTES, MAX_VIDEO_FRAME_BYTES,
    read_audio_frame, read_json_message, read_popup_stream_hwnd, read_stream_kind,
    read_video_frame, write_audio_frame, write_json_message, write_popup_stream_header,
    write_stream_kind, write_video_frame,
};
pub use messages::{
    ALPN, AUDIO_CHANNELS, AUDIO_FLAG_SILENCE, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE, AppEntry,
    AudioCodec, AudioConfig, AudioFrameHeader, AudioStreamInfo, ClipboardData, ControlEvent,
    ControlRequest, CursorShape, DEFAULT_PORT, InputEvent, MouseButton, PROTOCOL_VERSION,
    PopupInfo, RoutedInput, STREAM_KIND_AUDIO, STREAM_KIND_POPUP_VIDEO, STREAM_KIND_VIDEO,
    VIDEO_FLAG_KEYFRAME, VideoFrameHeader, WindowEntry, WindowIcon, WindowMetadata,
};
pub use tls::{
    build_client_config, build_server_config, cert_fingerprint_sha256, install_crypto_provider,
    load_or_generate_host_cert, normalize_fingerprint,
};
