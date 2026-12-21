//! Shared wire protocol, framing, TLS, icon encoding, autostart, and updater helpers for `window_control`.

pub mod autostart;
pub mod framing;
pub mod icon;
pub mod messages;
pub mod tls;
pub mod updater;

pub use autostart::{
    AutostartSpec, CLIENT_TASK_NAME, HOST_TASK_NAME, build_task_xml, current_windows_user_id,
    encode_utf16le_bom, install_logon_task, query_logon_task, resolve_gui_sibling_exe,
    uninstall_logon_task, xml_escape,
};
pub use framing::{
    MAX_AUDIO_FRAME_BYTES, MAX_CLIPBOARD_BYTES, MAX_JSON_FRAME_BYTES, MAX_VIDEO_FRAME_BYTES,
    read_audio_frame, read_json_message, read_popup_stream_hwnd, read_stream_kind,
    read_video_frame, write_audio_frame, write_json_message, write_popup_stream_header,
    write_stream_kind, write_video_frame,
};
pub use icon::{default_app_icon, encode_rgba_to_ico};
pub use messages::{
    ALPN, APP_VERSION, AUDIO_CHANNELS, AUDIO_FLAG_SILENCE, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE,
    AppEntry, AppIconEntry, AudioCodec, AudioConfig, AudioFrameHeader, AudioStreamInfo,
    ClipboardData, CloseResult, ControlEvent, ControlRequest, CursorShape, DEFAULT_PORT,
    GIT_COMMIT, GIT_FULL_COMMIT, InputEvent, MouseButton, PROTOCOL_VERSION, PopupInfo,
    RoutedInput, STREAM_KIND_AUDIO, STREAM_KIND_POPUP_VIDEO, STREAM_KIND_VIDEO, UpdateResult,
    UpdateStatus, VIDEO_FLAG_KEYFRAME, VideoFrameHeader, WindowEntry, WindowIcon, WindowMetadata,
    version_display,
};
pub use tls::{
    build_client_config, build_server_config, cert_fingerprint_sha256, install_crypto_provider,
    load_or_generate_host_cert, normalize_fingerprint,
};
pub use updater::{
    CLIENT_UPDATE_TARGET, DEFAULT_GIT_BRANCH, DEFAULT_GIT_REPO_URL, HOST_UPDATE_TARGET,
    UpdateTarget, apply_git_update, build_old_backup_path, check_git_update, cleanup_old_binaries,
    cleanup_old_binaries_in_dir, detect_repo_dir, ensure_repo_dir, find_cargo_exe, find_git_exe,
    hidden_command, is_git_cargo_repo, is_valid_sha, spawn_restarted_exe,
};
