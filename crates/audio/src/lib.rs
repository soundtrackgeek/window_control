//! Opus/PCM audio codecs, resampling, jitter buffering, and playback for `window_control`.

pub mod codec;
pub mod jitter;
pub mod playback;
pub mod resample;

pub use codec::{AudioDecoder, AudioEncoder, SAMPLES_PER_FRAME, is_silence_frame};
pub use jitter::{AudioJitterReader, AudioJitterWriter, JitterConfig, create_jitter_buffer};
pub use playback::{AudioPlayer, AudioStats};
pub use resample::{StereoResampler, mix_stereo_to_channels};
