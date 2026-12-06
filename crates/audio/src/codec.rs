use anyhow::{Result, bail};
use mousiki::{Application, Bitrate, Channels, Decoder, Encoder, Signal};
use window_control_protocol::{
    AUDIO_CHANNELS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE, AudioCodec, AudioStreamInfo,
};

pub const SAMPLES_PER_FRAME: usize = AUDIO_FRAME_SAMPLES as usize * AUDIO_CHANNELS as usize;
const MAX_OPUS_PACKET_BYTES: usize = 4000;
const SILENCE_PEAK_THRESHOLD: f32 = 1e-5;

pub fn is_silence_frame(pcm_interleaved: &[f32]) -> bool {
    pcm_interleaved
        .iter()
        .all(|&sample| sample.abs() < SILENCE_PEAK_THRESHOLD)
}

pub enum AudioEncoder {
    Opus(Box<Encoder>),
    Pcm16,
}

impl AudioEncoder {
    pub fn new(codec: AudioCodec, bitrate_kbps: u32) -> Result<Self> {
        match codec {
            AudioCodec::Opus => {
                let mut enc = Encoder::new(AUDIO_SAMPLE_RATE, Channels::Stereo, Application::Audio)
                    .map_err(|e| anyhow::anyhow!("create Opus encoder: {e:?}"))?;
                let clamped_kbps = bitrate_kbps.clamp(16, 510) as i32;
                enc.set_bitrate(Bitrate::Bits(clamped_kbps * 1000))
                    .map_err(|e| anyhow::anyhow!("set Opus bitrate: {e:?}"))?;
                enc.set_signal(Signal::Music)
                    .map_err(|e| anyhow::anyhow!("set Opus signal mode: {e:?}"))?;
                Ok(Self::Opus(Box::new(enc)))
            }
            AudioCodec::Pcm16 => Ok(Self::Pcm16),
        }
    }

    pub fn encode_frame(&mut self, pcm_interleaved: &[f32], out: &mut Vec<u8>) -> Result<()> {
        if pcm_interleaved.len() != SAMPLES_PER_FRAME {
            bail!(
                "expected {SAMPLES_PER_FRAME} interleaved f32 samples per 20 ms frame, got {}",
                pcm_interleaved.len()
            );
        }
        match self {
            Self::Opus(enc) => {
                out.resize(MAX_OPUS_PACKET_BYTES, 0);
                let len = enc
                    .encode_float(pcm_interleaved, out)
                    .map_err(|e| anyhow::anyhow!("Opus encode_float failed: {e:?}"))?;
                out.truncate(len);
                Ok(())
            }
            Self::Pcm16 => {
                out.clear();
                out.reserve(SAMPLES_PER_FRAME * 2);
                for &sample in pcm_interleaved {
                    let scaled = (sample.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                    out.extend_from_slice(&scaled.to_le_bytes());
                }
                Ok(())
            }
        }
    }
}

pub enum AudioDecoder {
    Opus(Box<Decoder>),
    Pcm16,
}

impl AudioDecoder {
    pub fn new(info: &AudioStreamInfo) -> Result<Self> {
        if info.sample_rate != AUDIO_SAMPLE_RATE
            || info.channels != AUDIO_CHANNELS
            || info.frame_samples != AUDIO_FRAME_SAMPLES
        {
            bail!(
                "unsupported audio stream format: {} Hz {} ch {} samples/frame",
                info.sample_rate,
                info.channels,
                info.frame_samples
            );
        }
        match info.codec {
            AudioCodec::Opus => {
                let dec = Decoder::new(AUDIO_SAMPLE_RATE, Channels::Stereo)
                    .map_err(|e| anyhow::anyhow!("create Opus decoder: {e:?}"))?;
                Ok(Self::Opus(Box::new(dec)))
            }
            AudioCodec::Pcm16 => Ok(Self::Pcm16),
        }
    }

    pub fn decode_frame(&mut self, payload: &[u8], out_pcm: &mut Vec<f32>) -> Result<()> {
        match self {
            Self::Opus(dec) => {
                out_pcm.resize(SAMPLES_PER_FRAME, 0.0);
                let per_channel = dec
                    .decode_float(payload, out_pcm, false)
                    .map_err(|e| anyhow::anyhow!("Opus decode_float failed: {e:?}"))?;
                out_pcm.truncate(per_channel * AUDIO_CHANNELS as usize);
                Ok(())
            }
            Self::Pcm16 => {
                let expected_bytes = SAMPLES_PER_FRAME * 2;
                if payload.len() != expected_bytes {
                    bail!(
                        "unexpected PCM16 frame size: {} bytes (expected {expected_bytes})",
                        payload.len()
                    );
                }
                out_pcm.clear();
                out_pcm.reserve(SAMPLES_PER_FRAME);
                for chunk in payload.chunks_exact(2) {
                    let s = i16::from_le_bytes([chunk[0], chunk[1]]);
                    out_pcm.push(f32::from(s) / 32768.0);
                }
                Ok(())
            }
        }
    }

    pub fn decode_silence(&self, out_pcm: &mut Vec<f32>) {
        out_pcm.resize(SAMPLES_PER_FRAME, 0.0);
        out_pcm.fill(0.0);
    }

    pub fn decode_plc(&mut self, out_pcm: &mut Vec<f32>) -> Result<()> {
        match self {
            Self::Opus(dec) => {
                out_pcm.resize(SAMPLES_PER_FRAME, 0.0);
                let per_channel = dec
                    .decode_float(&[], out_pcm, false)
                    .map_err(|e| anyhow::anyhow!("Opus PLC decode failed: {e:?}"))?;
                out_pcm.truncate(per_channel * AUDIO_CHANNELS as usize);
                Ok(())
            }
            Self::Pcm16 => {
                self.decode_silence(out_pcm);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn music_like_frame(phase_start: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(SAMPLES_PER_FRAME);
        for i in 0..AUDIO_FRAME_SAMPLES as usize {
            let t = (phase_start + i) as f32 / AUDIO_SAMPLE_RATE as f32;
            let l = 0.4 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            let r = 0.35 * (2.0 * std::f32::consts::PI * 660.0 * t).sin();
            out.push(l);
            out.push(r);
        }
        out
    }

    #[test]
    fn opus_music_roundtrip_and_plc() {
        let mut enc = AudioEncoder::new(AudioCodec::Opus, 256).expect("encoder");
        let info = AudioStreamInfo {
            codec: AudioCodec::Opus,
            sample_rate: AUDIO_SAMPLE_RATE,
            channels: AUDIO_CHANNELS,
            frame_samples: AUDIO_FRAME_SAMPLES,
        };
        let mut dec = AudioDecoder::new(&info).expect("decoder");

        let mut encoded = Vec::new();
        let mut decoded = Vec::new();
        for frame_idx in 0..5 {
            let input = music_like_frame(frame_idx * AUDIO_FRAME_SAMPLES as usize);
            enc.encode_frame(&input, &mut encoded).expect("encode");
            assert!(!encoded.is_empty());
            assert!(encoded.len() < SAMPLES_PER_FRAME * 2);

            dec.decode_frame(&encoded, &mut decoded).expect("decode");
            assert_eq!(decoded.len(), SAMPLES_PER_FRAME);
            let peak = decoded.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
            assert!(peak > 0.1, "expected non-silent decoded Opus audio, peak={peak}");
        }

        dec.decode_plc(&mut decoded).expect("plc");
        assert_eq!(decoded.len(), SAMPLES_PER_FRAME);
    }

    #[test]
    fn pcm16_roundtrip_is_accurate() {
        let mut enc = AudioEncoder::new(AudioCodec::Pcm16, 0).expect("encoder");
        let info = AudioStreamInfo {
            codec: AudioCodec::Pcm16,
            sample_rate: AUDIO_SAMPLE_RATE,
            channels: AUDIO_CHANNELS,
            frame_samples: AUDIO_FRAME_SAMPLES,
        };
        let mut dec = AudioDecoder::new(&info).expect("decoder");

        let input = music_like_frame(0);
        let mut encoded = Vec::new();
        let mut decoded = Vec::new();
        enc.encode_frame(&input, &mut encoded).expect("encode");
        assert_eq!(encoded.len(), SAMPLES_PER_FRAME * 2);

        dec.decode_frame(&encoded, &mut decoded).expect("decode");
        assert_eq!(decoded.len(), SAMPLES_PER_FRAME);
        for (&a, &b) in input.iter().zip(decoded.iter()) {
            assert!((a - b).abs() < 1e-4, "mismatch {a} vs {b}");
        }
    }

    #[test]
    fn silence_detector() {
        let zeros = vec![0.0f32; SAMPLES_PER_FRAME];
        assert!(is_silence_frame(&zeros));
        let tiny = vec![1e-6f32; SAMPLES_PER_FRAME];
        assert!(is_silence_frame(&tiny));
        let signal = music_like_frame(0);
        assert!(!is_silence_frame(&signal));
    }
}
