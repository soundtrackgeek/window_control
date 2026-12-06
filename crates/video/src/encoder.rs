use crate::color::{bgra_to_nv12, even_dim};
use crate::{ensure_com_initialized, ensure_mf_started, pack_u64, variant_bool, variant_u32};
use anyhow::{Context, Result, anyhow};
use std::mem::ManuallyDrop;
use tracing::{debug, warn};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264EncoderMFT, CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFSample,
    IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSampleExtension_CleanPoint,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    eAVEncCommonRateControlMode_Quality, eAVEncCommonRateControlMode_UnconstrainedVBR,
    eAVEncH264VProfile_High, eAVEncH264VProfile_Main,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::Interface;

#[derive(Clone, Debug)]
pub struct EncodedFrame {
    pub annex_b: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub is_keyframe: bool,
    pub timestamp_us: u64,
}

pub struct MfH264Encoder {
    mft: IMFTransform,
    codec_api: Option<ICodecAPI>,
    enc_w: u32,
    enc_h: u32,
    fps: u32,
    bitrate_bps: u32,
    frame_index: u64,
    nv12_buf: Vec<u8>,
    provides_samples: bool,
    min_out_buf: u32,
}

impl MfH264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self> {
        ensure_mf_started()?;
        let enc_w = even_dim(width);
        let enc_h = even_dim(height);
        let fps = fps.max(1);

        let mft: IMFTransform =
            unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) }
                .context("instantiate CLSID_MSH264EncoderMFT")?;

        let codec_api = mft.cast::<ICodecAPI>().ok();
        if let Some(api) = &codec_api {
            let low_lat = variant_bool(true);
            let _ = unsafe { api.SetValue(&CODECAPI_AVLowLatencyMode, &low_lat) };

            let bframes = variant_u32(0);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &bframes) };

            let gop = variant_u32(fps.saturating_mul(2));
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncMPVGOPSize, &gop) };

            let rc_vbr = variant_u32(eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32);
            if unsafe { api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &rc_vbr) }.is_err() {
                let rc_q = variant_u32(eAVEncCommonRateControlMode_Quality.0 as u32);
                let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &rc_q) };
            }

            let mean_br = variant_u32(bitrate_bps);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &mean_br) };
        }

        // CRITICAL: Output type MUST be set BEFORE Input type on CLSID_MSH264EncoderMFT.
        Self::set_output_type(&mft, enc_w, enc_h, fps, bitrate_bps)?;
        Self::set_input_type(&mft, enc_w, enc_h, fps)?;

        let out_info = unsafe { mft.GetOutputStreamInfo(0) }.context("GetOutputStreamInfo")?;
        let provides_samples = (out_info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
            != 0;

        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .context("MFT_MESSAGE_NOTIFY_BEGIN_STREAMING")?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("MFT_MESSAGE_NOTIFY_START_OF_STREAM")?;
        }

        debug!(enc_w, enc_h, fps, bitrate_bps, provides_samples, "initialized H264 encoder");
        Ok(Self {
            mft,
            codec_api,
            enc_w,
            enc_h,
            fps,
            bitrate_bps,
            frame_index: 0,
            nv12_buf: Vec::new(),
            provides_samples,
            min_out_buf: out_info.cbSize.max(64 * 1024),
        })
    }

    fn set_output_type(
        mft: &IMFTransform,
        enc_w: u32,
        enc_h: u32,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<()> {
        for profile in [eAVEncH264VProfile_High.0 as u32, eAVEncH264VProfile_Main.0 as u32] {
            let out_type = unsafe { MFCreateMediaType() }.context("MFCreateMediaType output")?;
            unsafe {
                out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
                out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(enc_w, enc_h))?;
                out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
                out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
                if let Err(err) = mft.SetOutputType(0, &out_type, 0) {
                    warn!(profile, ?err, "H264 SetOutputType rejected profile, retrying");
                    continue;
                }
            }
            return Ok(());
        }
        Err(anyhow!("CLSID_MSH264EncoderMFT rejected all H.264 output profiles"))
    }

    fn set_input_type(mft: &IMFTransform, enc_w: u32, enc_h: u32, fps: u32) -> Result<()> {
        let in_type = unsafe { MFCreateMediaType() }.context("MFCreateMediaType input")?;
        unsafe {
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(enc_w, enc_h))?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
            in_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, enc_w)?;
            mft.SetInputType(0, &in_type, 0)
                .context("SetInputType NV12")?;
        }
        Ok(())
    }

    pub fn force_keyframe(&self) {
        if let Some(api) = &self.codec_api {
            let v = variant_u32(1);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &v) };
        }
    }

    pub fn encoded_size(&self) -> (u32, u32) {
        (self.enc_w, self.enc_h)
    }

    pub fn encode_bgra(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        stride: usize,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedFrame>> {
        ensure_com_initialized()?;
        let target_w = even_dim(width);
        let target_h = even_dim(height);
        let mut want_idr = force_keyframe;
        if target_w != self.enc_w || target_h != self.enc_h {
            debug!(
                old_w = self.enc_w,
                old_h = self.enc_h,
                new_w = target_w,
                new_h = target_h,
                "recreating H264 encoder for dimension change"
            );
            let next_index = self.frame_index;
            *self = Self::new(width, height, self.fps, self.bitrate_bps)?;
            self.frame_index = next_index;
            want_idr = true;
        }

        bgra_to_nv12(bgra, width, height, stride, &mut self.nv12_buf);
        if want_idr || self.frame_index == 0 {
            self.force_keyframe();
        }

        let duration_100ns = (10_000_000i64 / self.fps as i64).max(1);
        let sample_time = (self.frame_index as i64) * duration_100ns;
        let timestamp_us = (sample_time / 10) as u64;
        self.frame_index += 1;

        let in_sample = unsafe {
            let sample = MFCreateSample().context("MFCreateSample encoder input")?;
            let buffer = MFCreateMemoryBuffer(self.nv12_buf.len() as u32)
                .context("MFCreateMemoryBuffer encoder input")?;
            let mut ptr = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(self.nv12_buf.as_ptr(), ptr, self.nv12_buf.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(self.nv12_buf.len() as u32)?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(sample_time)?;
            sample.SetSampleDuration(duration_100ns)?;
            sample
        };

        unsafe { self.mft.ProcessInput(0, &in_sample, 0) }.context("encoder ProcessInput")?;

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
                    if let Some(sample) = out_sample {
                        let bytes = unsafe { read_sample_bytes(&sample)? };
                        if !bytes.is_empty() {
                            let clean_point = unsafe {
                                sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0
                            };
                            let is_keyframe = clean_point || contains_idr_nal(&bytes);
                            let out_ts_us = unsafe { sample.GetSampleTime() }
                                .map(|t| (t.max(0) / 10) as u64)
                                .unwrap_or(timestamp_us);
                            frames.push(EncodedFrame {
                                annex_b: bytes,
                                width,
                                height,
                                is_keyframe,
                                timestamp_us: out_ts_us,
                            });
                        }
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(err) => return Err(err).context("encoder ProcessOutput"),
            }
        }

        Ok(frames)
    }
}

unsafe fn read_sample_bytes(sample: &IMFSample) -> Result<Vec<u8>> {
    let buffer = unsafe { sample.ConvertToContiguousBuffer()? };
    let mut ptr = std::ptr::null_mut();
    let mut len = 0u32;
    unsafe { buffer.Lock(&mut ptr, None, Some(&mut len))? };
    let slice = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    let out = slice.to_vec();
    unsafe { buffer.Unlock()? };
    Ok(out)
}

fn contains_idr_nal(annex_b: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 3 < annex_b.len() {
        let start_code_len = if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            Some(3)
        } else if i + 4 < annex_b.len()
            && annex_b[i] == 0
            && annex_b[i + 1] == 0
            && annex_b[i + 2] == 0
            && annex_b[i + 3] == 1
        {
            Some(4)
        } else {
            None
        };
        if let Some(sc_len) = start_code_len {
            let nal_idx = i + sc_len;
            if nal_idx < annex_b.len() {
                let nal_type = annex_b[nal_idx] & 0x1F;
                if nal_type == 5 || nal_type == 7 {
                    return true;
                }
            }
            i = nal_idx + 1;
        } else {
            i += 1;
        }
    }
    false
}
