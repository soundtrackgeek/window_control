use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Jitter buffer parameters measured in device-rate frames.
#[derive(Clone, Copy, Debug)]
pub struct JitterConfig {
    pub sample_rate: u32,
    pub prebuffer_ms: u32,
    pub target_ms: u32,
    pub max_latency_ms: u32,
    pub capacity_ms: u32,
}

impl JitterConfig {
    pub fn for_sample_rate(sample_rate: u32) -> Self {
        Self {
            sample_rate,
            prebuffer_ms: 60,
            target_ms: 80,
            max_latency_ms: 200,
            capacity_ms: 350,
        }
    }

    fn stereo_floats_for_ms(self, ms: u32) -> usize {
        let frames = (u64::from(self.sample_rate) * u64::from(ms) / 1000) as usize;
        frames.max(1) * 2
    }
}

pub struct AudioJitterWriter {
    prod: Producer<f32>,
}

pub struct AudioJitterReader {
    cons: Consumer<f32>,
    prebuffer_floats: usize,
    target_floats: usize,
    max_latency_floats: usize,
    prebuffered: bool,
    last_l: f32,
    last_r: f32,
    underruns: Arc<AtomicU64>,
}

pub fn create_jitter_buffer(
    config: JitterConfig,
    underruns: Arc<AtomicU64>,
) -> (AudioJitterWriter, AudioJitterReader) {
    let capacity_floats = config.stereo_floats_for_ms(config.capacity_ms).max(1024);
    let prebuffer_floats = config.stereo_floats_for_ms(config.prebuffer_ms);
    let target_floats = config.stereo_floats_for_ms(config.target_ms);
    let max_latency_floats = config.stereo_floats_for_ms(config.max_latency_ms);
    let (prod, cons) = RingBuffer::new(capacity_floats);
    (
        AudioJitterWriter { prod },
        AudioJitterReader {
            cons,
            prebuffer_floats,
            target_floats,
            max_latency_floats,
            prebuffered: false,
            last_l: 0.0,
            last_r: 0.0,
            underruns,
        },
    )
}

impl AudioJitterWriter {
    /// Pushes interleaved stereo `f32` samples (even length). Returns number of floats dropped
    /// if the ring buffer is completely full.
    pub fn push_stereo(&mut self, samples: &[f32]) -> usize {
        let even_len = samples.len() & !1;
        if even_len == 0 {
            return 0;
        }
        let avail = self.prod.slots() & !1;
        let to_write = avail.min(even_len);
        if to_write > 0
            && let Ok(mut chunk) = self.prod.write_chunk_uninit(to_write)
        {
            let (first, second) = chunk.as_mut_slices();
            let first_len = first.len();
            for (dst, &src) in first.iter_mut().zip(&samples[..first_len]) {
                dst.write(src);
            }
            for (dst, &src) in second.iter_mut().zip(&samples[first_len..to_write]) {
                dst.write(src);
            }
            // SAFETY: Every element in both slices was initialized above.
            unsafe {
                chunk.commit_all();
            }
        }
        even_len - to_write
    }
}

impl AudioJitterReader {
    /// Reads `frames` stereo frames (`frames * 2` floats) into `out_stereo`,
    /// handling initial prebuffering, overflow catch-up, and smooth fade-to-zero on underrun.
    pub fn read_stereo(&mut self, out_stereo: &mut [f32]) {
        let wanted = out_stereo.len() & !1;
        if wanted == 0 {
            return;
        }

        let queued = self.cons.slots() & !1;
        if !self.prebuffered {
            if queued < self.prebuffer_floats {
                out_stereo[..wanted].fill(0.0);
                self.last_l = 0.0;
                self.last_r = 0.0;
                return;
            }
            self.prebuffered = true;
        }

        // Discard excess queued audio if latency grows above max_latency_floats.
        let mut available = self.cons.slots() & !1;
        if available > self.max_latency_floats {
            let excess = (available - self.target_floats) & !1;
            if excess > 0
                && let Ok(chunk) = self.cons.read_chunk(excess)
            {
                chunk.commit_all();
                available = self.cons.slots() & !1;
            }
        }

        let to_read = available.min(wanted);
        if to_read > 0
            && let Ok(chunk) = self.cons.read_chunk(to_read)
        {
            let (first, second) = chunk.as_slices();
            let n1 = first.len();
            out_stereo[..n1].copy_from_slice(first);
            if !second.is_empty() {
                out_stereo[n1..to_read].copy_from_slice(second);
            }
            chunk.commit_all();
            self.last_l = out_stereo[to_read - 2];
            self.last_r = out_stereo[to_read - 1];
        }

        if to_read < wanted {
            // Smooth ramp down to zero to avoid audible clicks on underrun.
            let missing_frames = (wanted - to_read) / 2;
            let ramp_frames = missing_frames.min(64);
            for f in 0..missing_frames {
                let base = to_read + f * 2;
                if f < ramp_frames {
                    let gain = 1.0 - (f as f32 + 1.0) / (ramp_frames as f32);
                    out_stereo[base] = self.last_l * gain;
                    out_stereo[base + 1] = self.last_r * gain;
                } else {
                    out_stereo[base] = 0.0;
                    out_stereo[base + 1] = 0.0;
                }
            }
            self.last_l = 0.0;
            self.last_r = 0.0;
            self.underruns.fetch_add(1, Ordering::Relaxed);
            if to_read == 0 {
                self.prebuffered = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_prebuffer_playback_and_underrun() {
        let underruns = Arc::new(AtomicU64::new(0));
        let cfg = JitterConfig {
            sample_rate: 48_000,
            prebuffer_ms: 40,
            target_ms: 40,
            max_latency_ms: 100,
            capacity_ms: 200,
        };
        let (mut writer, mut reader) = create_jitter_buffer(cfg, Arc::clone(&underruns));

        // Push 20ms (< 40ms prebuffer): reader should stay silent with 0 underruns.
        let one_frame = vec![0.5f32; 960 * 2];
        assert_eq!(writer.push_stereo(&one_frame), 0);

        let mut out = vec![99.0f32; 480 * 2];
        reader.read_stereo(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(underruns.load(Ordering::Relaxed), 0);

        // Push another 20ms -> crosses 40ms threshold, audio starts playing.
        assert_eq!(writer.push_stereo(&one_frame), 0);
        reader.read_stereo(&mut out);
        assert!(out.iter().all(|&s| (s - 0.5).abs() < 1e-6));

        // Drain rest, then verify underrun triggers re-arm without panic.
        reader.read_stereo(&mut out);
        reader.read_stereo(&mut out);
        reader.read_stereo(&mut out);
        reader.read_stereo(&mut out);
        assert!(underruns.load(Ordering::Relaxed) >= 1);
    }

    #[test]
    fn jitter_overflow_caps_latency_with_even_alignment() {
        let underruns = Arc::new(AtomicU64::new(0));
        let cfg = JitterConfig {
            sample_rate: 48_000,
            prebuffer_ms: 20,
            target_ms: 40,
            max_latency_ms: 60,
            capacity_ms: 200,
        };
        let (mut writer, mut reader) = create_jitter_buffer(cfg, underruns);

        // Encode L=+0.25, R=-0.25 pairs across 120ms (6 x 20ms) to verify L/R never swaps.
        let mut frame = Vec::with_capacity(960 * 2);
        for _ in 0..960 {
            frame.push(0.25);
            frame.push(-0.25);
        }
        for _ in 0..6 {
            writer.push_stereo(&frame);
        }

        let mut out = vec![0.0f32; 960 * 2];
        reader.read_stereo(&mut out);
        for pair in out.chunks_exact(2) {
            assert!((pair[0] - 0.25).abs() < 1e-6);
            assert!((pair[1] + 0.25).abs() < 1e-6);
        }
    }
}
