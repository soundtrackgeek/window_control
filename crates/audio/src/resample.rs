use std::collections::VecDeque;

/// Stateful linear stereo resampler converting `src_rate` Hz to `dst_rate` Hz.
#[derive(Debug)]
pub struct StereoResampler {
    src_rate: u32,
    dst_rate: u32,
    step: f64,
    phase: f64,
    pending_skip: usize,
    ring: VecDeque<[f32; 2]>,
}

impl StereoResampler {
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        let step = if src_rate == 0 || dst_rate == 0 {
            1.0
        } else {
            f64::from(src_rate) / f64::from(dst_rate)
        };
        Self {
            src_rate,
            dst_rate,
            step,
            phase: 0.0,
            pending_skip: 0,
            ring: VecDeque::with_capacity(2048),
        }
    }

    pub fn is_passthrough(&self) -> bool {
        self.src_rate == self.dst_rate
    }

    /// Resamples interleaved stereo `f32` samples from `src_rate` to `dst_rate`,
    /// appending interleaved stereo `f32` output to `out`.
    pub fn process_interleaved(&mut self, input_stereo: &[f32], out: &mut Vec<f32>) {
        out.clear();
        if self.src_rate == self.dst_rate {
            out.extend_from_slice(input_stereo);
            return;
        }

        for pair in input_stereo.chunks_exact(2) {
            self.ring.push_back([pair[0], pair[1]]);
        }

        while self.pending_skip > 0 && !self.ring.is_empty() {
            self.ring.pop_front();
            self.pending_skip -= 1;
        }

        if self.pending_skip > 0 {
            return;
        }

        let estimated = ((self.ring.len() as f64) / self.step).ceil() as usize;
        out.reserve(estimated * 2);

        while self.ring.len() >= 2 {
            let a = self.ring[0];
            let b = self.ring[1];
            let t = self.phase as f32;
            out.push(a[0] + (b[0] - a[0]) * t);
            out.push(a[1] + (b[1] - a[1]) * t);

            self.phase += self.step;
            let advance = self.phase.floor() as usize;
            self.phase -= advance as f64;

            let mut rem = advance;
            while rem > 0 && !self.ring.is_empty() {
                self.ring.pop_front();
                rem -= 1;
            }
            if rem > 0 {
                self.pending_skip = rem;
                break;
            }
        }
    }
}

/// Maps interleaved stereo `[l, r]` pairs into `dst_channels` interleaved output frames.
pub fn mix_stereo_to_channels(stereo: &[f32], dst_channels: usize, out: &mut [f32]) {
    let frames = stereo.len() / 2;
    match dst_channels {
        0 => {}
        1 => {
            for i in 0..frames {
                out[i] = 0.5 * (stereo[i * 2] + stereo[i * 2 + 1]);
            }
        }
        2 => {
            out[..frames * 2].copy_from_slice(&stereo[..frames * 2]);
        }
        ch => {
            for i in 0..frames {
                let base = i * ch;
                out[base] = stereo[i * 2];
                out[base + 1] = stereo[i * 2 + 1];
                for extra in 2..ch {
                    out[base + extra] = 0.0;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passthrough_48k_to_48k() {
        let mut r = StereoResampler::new(48_000, 48_000);
        assert!(r.is_passthrough());
        let input = vec![0.1, -0.2, 0.3, -0.4];
        let mut out = Vec::new();
        r.process_interleaved(&input, &mut out);
        assert_eq!(out, input);
    }

    #[test]
    fn downsample_48k_to_44100_counts_match() {
        let mut r = StereoResampler::new(48_000, 44_100);
        let mut total_out_frames = 0usize;
        let mut out = Vec::new();
        // Push 50 x 20ms frames = 1.0s of 48kHz audio.
        let chunk = vec![0.25f32; 960 * 2];
        for _ in 0..50 {
            r.process_interleaved(&chunk, &mut out);
            assert_eq!(out.len() % 2, 0);
            total_out_frames += out.len() / 2;
        }
        assert!(
            (44095..=44102).contains(&total_out_frames),
            "expected ~44100 frames, got {total_out_frames}"
        );
    }

    #[test]
    fn upsample_48k_to_96k_counts_match() {
        let mut r = StereoResampler::new(48_000, 96_000);
        let mut total_out_frames = 0usize;
        let mut out = Vec::new();
        let mut chunk = Vec::with_capacity(960 * 2);
        for i in 0..960 {
            let v = (i as f32) / 960.0;
            chunk.push(v);
            chunk.push(-v);
        }
        for _ in 0..50 {
            r.process_interleaved(&chunk, &mut out);
            total_out_frames += out.len() / 2;
        }
        assert!(
            (95995..=96002).contains(&total_out_frames),
            "expected ~96000 frames, got {total_out_frames}"
        );
    }

    #[test]
    fn channel_mixing_mono_and_surround() {
        let stereo = [0.6, -0.2, 0.4, 0.4];
        let mut mono = [0.0f32; 2];
        mix_stereo_to_channels(&stereo, 1, &mut mono);
        assert!((mono[0] - 0.2).abs() < 1e-6);
        assert!((mono[1] - 0.4).abs() < 1e-6);

        let mut surround = [1.0f32; 8];
        mix_stereo_to_channels(&stereo, 4, &mut surround);
        assert_eq!(surround, [0.6, -0.2, 0.0, 0.0, 0.4, 0.4, 0.0, 0.0]);
    }
}
