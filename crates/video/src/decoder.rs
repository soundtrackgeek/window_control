use crate::color::nv12_to_xrgb_u32;
use crate::{ensure_com_initialized, ensure_mf_started, unpack_u64, variant_bool};
use anyhow::{Context, Result, anyhow};
use std::mem::ManuallyDrop;
use tracing::{debug, warn};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer, IMFSample,
    IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFVideoFormat_H264,
    MFVideoFormat_NV12,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::Interface;

#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub xrgb: Vec<u32>,
}

pub struct MfH264Decoder {
    mft: IMFTransform,
    coded_w: u32,
    coded_h: u32,
    stride: usize,
    provides_samples: bool,
    min_out_buf: u32,
}

impl MfH264Decoder {
    pub fn new() -> Result<Self> {
        ensure_mf_started()?;
        let mft: IMFTransform =
            unsafe { CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
                .context("instantiate CLSID_MSH264DecoderMFT")?;

        if let Ok(api) = mft.cast::<ICodecAPI>() {
            let low_lat = variant_bool(true);
            let _ = unsafe { api.SetValue(&CODECAPI_AVLowLatencyMode, &low_lat) };
        }
        if let Ok(attrs) = unsafe { mft.GetAttributes() } {
            let _ = unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) };
        }

        // CRITICAL: Input type MUST be set BEFORE Output type on CLSID_MSH264DecoderMFT.
        let in_type = unsafe { MFCreateMediaType() }.context("MFCreateMediaType decoder input")?;
        unsafe {
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            mft.SetInputType(0, &in_type, 0)
                .context("decoder SetInputType H264")?;
        }

        let (coded_w, coded_h, stride, provides_samples, min_out_buf) =
            Self::configure_nv12_output(&mft)?;

        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .context("decoder BEGIN_STREAMING")?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("decoder START_OF_STREAM")?;
        }

        debug!(coded_w, coded_h, stride, provides_samples, "initialized H264 decoder");
        Ok(Self {
            mft,
            coded_w,
            coded_h,
            stride,
            provides_samples,
            min_out_buf,
        })
    }

    fn configure_nv12_output(mft: &IMFTransform) -> Result<(u32, u32, usize, bool, u32)> {
        let mut idx = 0u32;
        loop {
            let out_type = match unsafe { mft.GetOutputAvailableType(0, idx) } {
                Ok(t) => t,
                Err(err) => {
                    return Err(anyhow!(
                        "no NV12 output type available from H264 decoder (idx={idx}): {err}"
                    ));
                }
            };
            let subtype = unsafe { out_type.GetGUID(&MF_MT_SUBTYPE) };
            if subtype == Ok(MFVideoFormat_NV12) {
                unsafe { mft.SetOutputType(0, &out_type, 0) }
                    .context("decoder SetOutputType NV12")?;

                let (coded_w, coded_h) = unsafe { out_type.GetUINT64(&MF_MT_FRAME_SIZE) }
                    .map(unpack_u64)
                    .unwrap_or((64, 64));
                let stride = unsafe { out_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
                    .map(|s| s as i32 as isize)
                    .ok()
                    .filter(|&s| s > 0)
                    .map(|s| s as usize)
                    .unwrap_or(coded_w as usize);

                let out_info =
                    unsafe { mft.GetOutputStreamInfo(0) }.context("decoder GetOutputStreamInfo")?;
                let provides_samples = (out_info.dwFlags
                    & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                    != 0;
                let min_buf = out_info
                    .cbSize
                    .max(((stride as u32) * coded_h * 3 / 2).max(64 * 1024));
                return Ok((coded_w, coded_h, stride, provides_samples, min_buf));
            }
            idx += 1;
        }
    }

    pub fn decode(
        &mut self,
        annex_b: &[u8],
        display_w: u32,
        display_h: u32,
    ) -> Result<Vec<DecodedFrame>> {
        ensure_com_initialized()?;
        if annex_b.is_empty() {
            return Ok(Vec::new());
        }

        let in_sample = unsafe {
            let sample = MFCreateSample().context("MFCreateSample decoder input")?;
            let buffer = MFCreateMemoryBuffer(annex_b.len() as u32)
                .context("MFCreateMemoryBuffer decoder input")?;
            let mut ptr = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(annex_b.as_ptr(), ptr, annex_b.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(annex_b.len() as u32)?;
            sample.AddBuffer(&buffer)?;
            sample
        };

        unsafe { self.mft.ProcessInput(0, &in_sample, 0) }.context("decoder ProcessInput")?;

        let mut frames = Vec::new();
        loop {
            let allocated_sample: Option<IMFSample> = if self.provides_samples {
                None
            } else {
                let s = unsafe { MFCreateSample() }?;
                let b = unsafe { MFCreateMemoryBuffer(self.min_out_buf) }?;
                unsafe { s.AddBuffer(&b)? };
                Some(s)
            };

            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(allocated_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let res = unsafe { self.mft.ProcessOutput(0, &mut out_buf, &mut status) };

            let out_sample = unsafe { ManuallyDrop::into_inner(std::ptr::read(&out_buf[0].pSample)) };
            let _out_events =
                unsafe { ManuallyDrop::into_inner(std::ptr::read(&out_buf[0].pEvents)) };

            match res {
                Ok(()) => {
                    if let Some(sample) = out_sample
                        && let Some(frame) =
                            self.extract_xrgb_frame(&sample, display_w, display_h)?
                    {
                        frames.push(frame);
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let (cw, ch, stride, ps, min_buf) = Self::configure_nv12_output(&self.mft)?;
                    debug!(
                        old_w = self.coded_w,
                        old_h = self.coded_h,
                        new_w = cw,
                        new_h = ch,
                        stride,
                        "H264 decoder stream format changed"
                    );
                    self.coded_w = cw;
                    self.coded_h = ch;
                    self.stride = stride;
                    self.provides_samples = ps;
                    self.min_out_buf = min_buf;
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(err) => return Err(err).context("decoder ProcessOutput"),
            }
        }

        Ok(frames)
    }

    fn extract_xrgb_frame(
        &self,
        sample: &IMFSample,
        display_w: u32,
        display_h: u32,
    ) -> Result<Option<DecodedFrame>> {
        let vis_w = display_w.min(self.coded_w);
        let vis_h = display_h.min(self.coded_h);
        if vis_w == 0 || vis_h == 0 {
            return Ok(None);
        }

        let buffer = unsafe { sample.ConvertToContiguousBuffer()? };
        if let Ok(buf_2d) = buffer.cast::<IMF2DBuffer>() {
            let mut scanline0 = std::ptr::null_mut();
            let mut pitch = 0i32;
            if unsafe { buf_2d.Lock2D(&mut scanline0, &mut pitch) }.is_ok() {
                let mut xrgb = Vec::new();
                if pitch > 0 && !scanline0.is_null() {
                    let stride = pitch as usize;
                    let total_len = unsafe { buf_2d.GetContiguousLength() }
                        .unwrap_or((stride * (self.coded_h as usize) * 3 / 2) as u32)
                        as usize;
                    let coded_h = (self.coded_h as usize)
                        .min((total_len * 2 / 3) / stride.max(1));
                    let slice = unsafe {
                        std::slice::from_raw_parts(scanline0, stride * coded_h * 3 / 2)
                    };
                    nv12_to_xrgb_u32(slice, stride, coded_h, vis_w, vis_h, &mut xrgb);
                } else {
                    warn!(pitch, "unexpected non-positive IMF2DBuffer pitch");
                }
                let _ = unsafe { buf_2d.Unlock2D() };
                if !xrgb.is_empty() {
                    return Ok(Some(DecodedFrame {
                        width: vis_w,
                        height: vis_h,
                        xrgb,
                    }));
                }
            }
        }

        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        unsafe { buffer.Lock(&mut ptr, None, Some(&mut len))? };
        let mut xrgb = Vec::new();
        let stride = self.stride.max(self.coded_w as usize);
        let coded_h = (self.coded_h as usize).min((len as usize * 2 / 3) / stride.max(1));
        if coded_h > 0 && !ptr.is_null() {
            let slice = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
            nv12_to_xrgb_u32(slice, stride, coded_h, vis_w, vis_h, &mut xrgb);
        }
        unsafe { buffer.Unlock()? };

        if xrgb.is_empty() {
            Ok(None)
        } else {
            Ok(Some(DecodedFrame {
                width: vis_w,
                height: vis_h,
                xrgb,
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::MfH264Encoder;

    fn solid_bgra(w: u32, h: u32, b: u8, g: u8, r: u8) -> Vec<u8> {
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        for px in buf.chunks_exact_mut(4) {
            px[0] = b;
            px[1] = g;
            px[2] = r;
            px[3] = 255;
        }
        buf
    }

    fn avg_channel_diff(xrgb: &[u32], expected_r: u8, expected_g: u8, expected_b: u8) -> f64 {
        let mut sum = 0u64;
        for &px in xrgb {
            let r = ((px >> 16) & 0xff) as i32;
            let g = ((px >> 8) & 0xff) as i32;
            let b = (px & 0xff) as i32;
            sum += ((r - expected_r as i32).abs()
                + (g - expected_g as i32).abs()
                + (b - expected_b as i32).abs()) as u64;
        }
        sum as f64 / (xrgb.len() as f64 * 3.0)
    }

    #[test]
    fn h264_encode_decode_low_latency_and_dynamic_resize() {
        let mut encoder = MfH264Encoder::new(640, 480, 60, 8_000_000).expect("create encoder");
        let mut decoder = MfH264Decoder::new().expect("create decoder");

        // Frame 0: verify immediate low-latency output on 640x480 blue frame.
        let blue = solid_bgra(640, 480, 220, 40, 30);
        let encoded0 = encoder
            .encode_bgra(&blue, 640, 480, 640 * 4, true)
            .expect("encode frame 0");
        assert!(!encoded0.is_empty(), "low-latency encoder should emit frame 0 immediately");
        assert!(encoded0[0].is_keyframe);

        let mut decoded_count = 0usize;
        for ef in &encoded0 {
            let decoded = decoder
                .decode(&ef.annex_b, ef.width, ef.height)
                .expect("decode frame 0");
            for df in decoded {
                assert_eq!((df.width, df.height), (640, 480));
                let diff = avg_channel_diff(&df.xrgb, 30, 40, 220);
                assert!(diff < 8.0, "decoded pixel diff too high: {diff}");
                decoded_count += 1;
            }
        }
        assert!(decoded_count >= 1, "low-latency decoder should emit frame 0 immediately");

        // Odd dimensions (641x481 -> padded 642x482, cropped back to 641x481)
        let green_odd = solid_bgra(641, 481, 30, 200, 50);
        let encoded_odd = encoder
            .encode_bgra(&green_odd, 641, 481, 641 * 4, true)
            .expect("encode odd frame");
        assert!(!encoded_odd.is_empty());
        let mut odd_decoded = 0usize;
        for ef in &encoded_odd {
            for df in decoder.decode(&ef.annex_b, ef.width, ef.height).expect("decode odd") {
                assert_eq!((df.width, df.height), (641, 481));
                let diff = avg_channel_diff(&df.xrgb, 50, 200, 30);
                assert!(diff < 8.0, "odd frame pixel diff too high: {diff}");
                odd_decoded += 1;
            }
        }
        assert!(odd_decoded >= 1);

        // Dynamic resize to 800x600 (triggers MF_E_TRANSFORM_STREAM_CHANGE)
        let red_big = solid_bgra(800, 600, 20, 30, 210);
        let encoded_big = encoder
            .encode_bgra(&red_big, 800, 600, 800 * 4, false)
            .expect("encode resized frame");
        assert!(!encoded_big.is_empty());
        let mut big_decoded = 0usize;
        for ef in &encoded_big {
            for df in decoder.decode(&ef.annex_b, ef.width, ef.height).expect("decode resized") {
                assert_eq!((df.width, df.height), (800, 600));
                let diff = avg_channel_diff(&df.xrgb, 210, 30, 20);
                assert!(diff < 8.0, "resized frame pixel diff too high: {diff}");
                big_decoded += 1;
            }
        }
        assert!(big_decoded >= 1);
    }
}
