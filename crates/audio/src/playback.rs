use crate::jitter::{AudioJitterReader, AudioJitterWriter, JitterConfig, create_jitter_buffer};
use crate::resample::{StereoResampler, mix_stereo_to_channels};
use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, SizedSample, Stream, StreamConfig};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::{info, warn};
use window_control_protocol::AUDIO_SAMPLE_RATE;

#[derive(Clone, Copy, Debug, Default)]
pub struct AudioStats {
    pub frames_written: u64,
    pub dropped_samples: u64,
    pub underruns: u64,
}

pub struct AudioPlayer {
    _stream: Stream,
    sample_rate: u32,
    channels: u16,
    writer: AudioJitterWriter,
    resampler: StereoResampler,
    stereo_scratch: Vec<f32>,
    underruns: Arc<AtomicU64>,
    dropped_samples: u64,
    frames_written: u64,
}

impl AudioPlayer {
    pub fn open_default() -> Result<Self> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .context("no default audio output device found")?;
        let supported = device
            .default_output_config()
            .context("query default audio output config")?;

        let sample_rate = supported.sample_rate();
        let channels = supported.channels();
        let sample_format = supported.sample_format();
        let stream_config: StreamConfig = supported.into();

        info!(
            device = %device,
            sample_rate,
            channels,
            ?sample_format,
            "opening client audio output device"
        );

        let underruns = Arc::new(AtomicU64::new(0));
        let (writer, reader) = create_jitter_buffer(
            JitterConfig::for_sample_rate(sample_rate),
            Arc::clone(&underruns),
        );

        let stream = match sample_format {
            SampleFormat::F32 => build_typed_stream::<f32>(&device, &stream_config, reader)?,
            SampleFormat::I16 => build_typed_stream::<i16>(&device, &stream_config, reader)?,
            SampleFormat::U16 => build_typed_stream::<u16>(&device, &stream_config, reader)?,
            SampleFormat::I32 => build_typed_stream::<i32>(&device, &stream_config, reader)?,
            other => bail!("unsupported cpal output sample format: {other:?}"),
        };

        stream.play().context("start audio playback stream")?;

        Ok(Self {
            _stream: stream,
            sample_rate,
            channels,
            writer,
            resampler: StereoResampler::new(AUDIO_SAMPLE_RATE, sample_rate),
            stereo_scratch: Vec::with_capacity(4096),
            underruns,
            dropped_samples: 0,
            frames_written: 0,
        })
    }

    pub fn device_sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn device_channels(&self) -> u16 {
        self.channels
    }

    /// Accepts interleaved 48 kHz stereo `f32` audio samples, resamples if needed,
    /// and pushes into the lock-free playback jitter buffer.
    pub fn push_48k_stereo(&mut self, pcm_interleaved: &[f32]) {
        self.resampler
            .process_interleaved(pcm_interleaved, &mut self.stereo_scratch);
        let dropped = self.writer.push_stereo(&self.stereo_scratch);
        self.dropped_samples += dropped as u64;
        self.frames_written += 1;
    }

    pub fn stats(&self) -> AudioStats {
        AudioStats {
            frames_written: self.frames_written,
            dropped_samples: self.dropped_samples,
            underruns: self.underruns.load(Ordering::Relaxed),
        }
    }
}

fn build_typed_stream<T>(
    device: &Device,
    config: &StreamConfig,
    mut reader: AudioJitterReader,
) -> Result<Stream>
where
    T: SizedSample + cpal::FromSample<f32>,
{
    let channels = config.channels.max(1) as usize;
    let mut stereo_buf = Vec::<f32>::new();
    let mut f32_out = Vec::<f32>::new();

    device
        .build_output_stream(
            *config,
            move |data: &mut [T], _| {
                let frames = data.len() / channels;
                if frames == 0 {
                    return;
                }
                stereo_buf.resize(frames * 2, 0.0);
                f32_out.resize(frames * channels, 0.0);
                reader.read_stereo(&mut stereo_buf);
                mix_stereo_to_channels(&stereo_buf, channels, &mut f32_out);
                for (dst, &src) in data.iter_mut().zip(&f32_out) {
                    *dst = T::from_sample(src);
                }
            },
            |err| {
                warn!(error = %err, "audio playback callback error");
            },
            None,
        )
        .context("build cpal output stream")
}
