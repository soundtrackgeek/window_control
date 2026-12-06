use anyhow::{Context, Result, bail};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use window_control_audio::{AudioEncoder, SAMPLES_PER_FRAME, is_silence_frame};
use window_control_protocol::{
    AUDIO_CHANNELS, AUDIO_FLAG_SILENCE, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE, AudioCodec,
    AudioFrameHeader, AudioStreamInfo,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    BLOB, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{HRESULT, IUnknown, Interface, Ref};

/// Both `wc-audio-cap` and the COM WorkQueue callback run in the process-wide MTA
/// (`COINIT_MULTITHREADED`), so `IAudioClient` can be transferred directly without
/// `RoGetAgileReference` marshaling (which returns `REGDB_E_IIDNOTREG`).
struct SendAudioClient(IAudioClient);
unsafe impl Send for SendAudioClient {}

#[derive(Debug)]
pub struct EncodedAudioFrame {
    pub header: AudioFrameHeader,
    pub payload: Vec<u8>,
}

pub struct ProcessAudioCapturer {
    pub stream_info: AudioStreamInfo,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl ProcessAudioCapturer {
    pub fn start(
        pid: u32,
        codec: AudioCodec,
        bitrate_kbps: u32,
        tx: mpsc::Sender<EncodedAudioFrame>,
        stop: Arc<AtomicBool>,
    ) -> Result<Self> {
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        let thread_stop = Arc::clone(&stop);

        let join = std::thread::Builder::new()
            .name("wc-audio-cap".into())
            .spawn(move || {
                if let Err(err) =
                    run_capture_loop(pid, codec, bitrate_kbps, tx, thread_stop, init_tx)
                {
                    warn!(pid, ?err, "WASAPI process loopback audio loop exited with error");
                }
            })
            .context("spawn WASAPI audio capture thread")?;

        match init_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                stream_info: AudioStreamInfo {
                    codec,
                    sample_rate: AUDIO_SAMPLE_RATE,
                    channels: AUDIO_CHANNELS,
                    frame_samples: AUDIO_FRAME_SAMPLES,
                },
                stop,
                join: Some(join),
            }),
            Ok(Err(err)) => {
                stop.store(true, Ordering::SeqCst);
                let _ = join.join();
                Err(err)
            }
            Err(err) => {
                stop.store(true, Ordering::SeqCst);
                let _ = join.join();
                bail!("timed out initializing WASAPI process loopback for PID {pid}: {err}");
            }
        }
    }

    pub fn shutdown(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for ProcessAudioCapturer {
    fn drop(&mut self) {
        // Only signal stop here so dropping inside an async context cannot block on thread join;
        // explicit shutdown() joins when synchronous teardown is needed.
        self.stop.store(true, Ordering::SeqCst);
    }
}

struct MtaComGuard {
    should_uninit: bool,
}

impl MtaComGuard {
    fn enter() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            should_uninit: hr.is_ok(),
        }
    }
}

impl Drop for MtaComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

type ActivationResult = Arc<(Mutex<Option<Result<SendAudioClient, String>>>, Condvar)>;

#[windows_core::implement(IActivateAudioInterfaceCompletionHandler)]
struct ActivationHandler {
    done: ActivationResult,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        activate_operation: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let outcome = (|| -> Result<SendAudioClient, String> {
            let op = activate_operation
                .as_ref()
                .ok_or_else(|| "missing async activation operation".to_string())?;
            let mut hr = HRESULT(0);
            let mut unknown: Option<IUnknown> = None;
            unsafe { op.GetActivateResult(&mut hr, &mut unknown) }
                .map_err(|e| format!("GetActivateResult: {e:?}"))?;
            hr.ok()
                .map_err(|e| format!("ActivateAudioInterfaceAsync HRESULT: {e:?}"))?;
            let unk = unknown.ok_or_else(|| "activated interface was null".to_string())?;
            let client: IAudioClient = unk
                .cast()
                .map_err(|e| format!("cast IAudioClient: {e:?}"))?;
            Ok(SendAudioClient(client))
        })();

        let (lock, cv) = &*self.done;
        if let Ok(mut guard) = lock.lock() {
            *guard = Some(outcome);
            cv.notify_all();
        }
        Ok(())
    }
}

fn activate_process_loopback(pid: u32) -> Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };

    // Intentionally wrap outer PROPVARIANT in ManuallyDrop so PROPVARIANT::drop does NOT call
    // PropVariantClear / CoTaskMemFree on stack-borrowed `params`.
    let prop = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: (&mut params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast(),
                    },
                },
            }),
        },
    });

    let done = Arc::new((Mutex::new(None), Condvar::new()));
    let handler: IActivateAudioInterfaceCompletionHandler = ActivationHandler {
        done: Arc::clone(&done),
    }
    .into();

    let _op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*prop),
            &handler,
        )
    }
    .with_context(|| format!("ActivateAudioInterfaceAsync(PROCESS_LOOPBACK, pid={pid})"))?;

    let (lock, cv) = &*done;
    let mut guard = lock.lock().expect("activation mutex poisoned");
    let deadline = Instant::now() + Duration::from_secs(4);
    while guard.is_none() {
        let now = Instant::now();
        if now >= deadline {
            bail!("timed out waiting for ActivateCompleted for PID {pid}");
        }
        let (next, _) = cv
            .wait_timeout(guard, deadline - now)
            .expect("activation condvar poisoned");
        guard = next;
    }

    match guard.take().expect("checked Some") {
        Ok(SendAudioClient(client)) => Ok(client),
        Err(msg) => bail!("process loopback activation failed for PID {pid}: {msg}"),
    }
}

fn initialize_loopback_client(pid: u32) -> Result<(IAudioClient, IAudioCaptureClient)> {
    let client = activate_process_loopback(pid)?;

    let wfx = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: AUDIO_CHANNELS,
        nSamplesPerSec: AUDIO_SAMPLE_RATE,
        nAvgBytesPerSec: AUDIO_SAMPLE_RATE * u32::from(AUDIO_CHANNELS) * 4,
        nBlockAlign: AUDIO_CHANNELS * 4,
        wBitsPerSample: 32,
        cbSize: 0,
    };

    let stream_flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            stream_flags,
            1_000_000, // 100 ms in 100-ns units
            0,
            &wfx,
            None,
        )
    }
    .context("IAudioClient::Initialize for WASAPI process loopback")?;

    let capture: IAudioCaptureClient = unsafe { client.GetService() }
        .context("IAudioClient::GetService::<IAudioCaptureClient>")?;

    unsafe { client.Start() }.context("IAudioClient::Start")?;
    Ok((client, capture))
}

fn run_capture_loop(
    pid: u32,
    codec: AudioCodec,
    bitrate_kbps: u32,
    tx: mpsc::Sender<EncodedAudioFrame>,
    stop: Arc<AtomicBool>,
    init_tx: std::sync::mpsc::SyncSender<Result<()>>,
) -> Result<()> {
    let _com = MtaComGuard::enter();

    let (client, capture, mut encoder) = match (|| -> Result<_> {
        let (c, cap) = initialize_loopback_client(pid)?;
        let enc = AudioEncoder::new(codec, bitrate_kbps)?;
        Ok((c, cap, enc))
    })() {
        Ok(parts) => {
            let _ = init_tx.send(Ok(()));
            parts
        }
        Err(err) => {
            let msg = format!("{err:#}");
            let _ = init_tx.send(Err(anyhow::anyhow!(msg.clone())));
            bail!("{msg}");
        }
    };

    info!(
        pid,
        ?codec,
        bitrate_kbps,
        sample_rate = AUDIO_SAMPLE_RATE,
        channels = AUDIO_CHANNELS,
        "started WASAPI per-process loopback audio capture"
    );

    let start_instant = Instant::now();
    let mut staging: Vec<f32> = Vec::with_capacity(SAMPLES_PER_FRAME * 8);
    let mut payload_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut seq: u64 = 0;

    while !stop.load(Ordering::Relaxed) {
        let mut got_packets = false;

        loop {
            let packet_frames = match unsafe { capture.GetNextPacketSize() } {
                Ok(n) => n,
                Err(err) => {
                    warn!(?err, "IAudioCaptureClient::GetNextPacketSize failed");
                    break;
                }
            };
            if packet_frames == 0 {
                break;
            }
            got_packets = true;

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;
            if let Err(err) =
                unsafe { capture.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None) }
            {
                warn!(?err, "IAudioCaptureClient::GetBuffer failed");
                break;
            }

            let float_count = num_frames as usize * AUDIO_CHANNELS as usize;
            if float_count > 0 {
                if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null() {
                    staging.resize(staging.len() + float_count, 0.0);
                } else {
                    let samples = unsafe {
                        std::slice::from_raw_parts(data_ptr.cast::<f32>(), float_count)
                    };
                    staging.extend_from_slice(samples);
                }
            }

            if let Err(err) = unsafe { capture.ReleaseBuffer(num_frames) } {
                warn!(?err, "IAudioCaptureClient::ReleaseBuffer failed");
                break;
            }
        }

        let mut consumed = 0usize;
        while staging.len() - consumed >= SAMPLES_PER_FRAME {
            let frame_slice = &staging[consumed..consumed + SAMPLES_PER_FRAME];
            consumed += SAMPLES_PER_FRAME;

            seq += 1;
            let timestamp_us = start_instant.elapsed().as_micros() as u64;

            let msg = if is_silence_frame(frame_slice) {
                EncodedAudioFrame {
                    header: AudioFrameHeader {
                        seq,
                        timestamp_us,
                        flags: AUDIO_FLAG_SILENCE,
                        payload_len: 0,
                    },
                    payload: Vec::new(),
                }
            } else {
                encoder.encode_frame(frame_slice, &mut payload_buf)?;
                EncodedAudioFrame {
                    header: AudioFrameHeader {
                        seq,
                        timestamp_us,
                        flags: 0,
                        payload_len: payload_buf.len() as u32,
                    },
                    payload: payload_buf.clone(),
                }
            };

            if let Err(err) = tx.try_send(msg)
                && matches!(err, mpsc::error::TrySendError::Closed(_))
            {
                let _ = unsafe { client.Stop() };
                debug!("audio channel closed, stopping capture loop");
                return Ok(());
            }
        }
        if consumed > 0 {
            staging.drain(..consumed);
        }

        if !got_packets {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    let _ = unsafe { client.Stop() };
    debug!(pid, seq, "stopped WASAPI process loopback audio capture");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasapi_process_loopback_activates_for_current_pid() {
        let (tx, _rx) = mpsc::channel(16);
        let stop = Arc::new(AtomicBool::new(false));
        let capturer = ProcessAudioCapturer::start(
            std::process::id(),
            AudioCodec::Opus,
            256,
            tx,
            Arc::clone(&stop),
        )
        .expect("WASAPI process loopback should activate on Windows 10 20H1+/Windows 11");
        assert_eq!(capturer.stream_info.sample_rate, AUDIO_SAMPLE_RATE);
        assert_eq!(capturer.stream_info.channels, AUDIO_CHANNELS);
        assert_eq!(capturer.stream_info.frame_samples, AUDIO_FRAME_SAMPLES);
        capturer.shutdown();
    }
}
