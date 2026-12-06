use anyhow::{Context, Result};
use std::sync::{Arc, Mutex};
use tracing::{info, warn};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IMMDeviceEnumerator, MMDeviceEnumerator, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::core::HSTRING;

#[derive(Default)]
struct MuteState {
    ref_count: usize,
    muted_endpoint_ids: Vec<String>,
}

/// Ref-counted manager that mutes active Windows render endpoints on the host while
/// streaming app audio, restoring only the endpoints it originally muted.
pub struct AudioMuteManager {
    state: Mutex<MuteState>,
}

impl AudioMuteManager {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MuteState::default()),
        })
    }

    pub fn acquire(self: &Arc<Self>) -> AudioMuteGuard {
        let mut guard = self.state.lock().expect("audio mute mutex poisoned");
        let prev = guard.ref_count;
        guard.ref_count += 1;
        if prev == 0 {
            match run_com_task(mute_unmuted_render_endpoints) {
                Ok(ids) => {
                    if !ids.is_empty() {
                        info!(count = ids.len(), "muted host render audio endpoints for streaming");
                    }
                    guard.muted_endpoint_ids = ids;
                }
                Err(err) => {
                    warn!(?err, "failed to mute host audio endpoints");
                }
            }
        }
        AudioMuteGuard {
            mgr: Arc::clone(self),
        }
    }

    /// Forces all endpoints muted by this manager back to unmuted (for example on Ctrl+C).
    pub fn restore_all(&self) {
        let ids = {
            let mut guard = self.state.lock().expect("audio mute mutex poisoned");
            guard.ref_count = 0;
            std::mem::take(&mut guard.muted_endpoint_ids)
        };
        if !ids.is_empty() {
            restore_endpoints(ids);
        }
    }

    fn release(&self) {
        let ids = {
            let mut guard = self.state.lock().expect("audio mute mutex poisoned");
            if guard.ref_count > 0 {
                guard.ref_count -= 1;
            }
            if guard.ref_count == 0 && !guard.muted_endpoint_ids.is_empty() {
                std::mem::take(&mut guard.muted_endpoint_ids)
            } else {
                Vec::new()
            }
        };
        if !ids.is_empty() {
            restore_endpoints(ids);
        }
    }
}

pub struct AudioMuteGuard {
    mgr: Arc<AudioMuteManager>,
}

impl Drop for AudioMuteGuard {
    fn drop(&mut self) {
        self.mgr.release();
    }
}

fn restore_endpoints(ids: Vec<String>) {
    let count = ids.len();
    match run_com_task(move || unmute_endpoint_ids(&ids)) {
        Ok(()) => info!(count, "restored host render audio endpoints"),
        Err(err) => warn!(?err, "failed restoring one or more host audio endpoints"),
    }
}

struct ComScope {
    should_uninit: bool,
}

impl ComScope {
    fn init_mta() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else {
            // RPC_E_CHANGED_MODE (0x80010106) means thread already has an apartment.
            Ok(Self {
                should_uninit: false,
            })
        }
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// Runs COM endpoint operations on an isolated OS thread so caller COM apartment state
/// (for example STA from window/capture threads) never interferes.
fn run_com_task<F, T>(f: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    std::thread::Builder::new()
        .name("wc-audio-mute".into())
        .spawn(move || {
            let _com = ComScope::init_mta()?;
            f()
        })
        .context("spawn host audio mute thread")?
        .join()
        .map_err(|_| anyhow::anyhow!("host audio mute thread panicked"))?
}

fn mute_unmuted_render_endpoints() -> Result<Vec<String>> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .context("CoCreateInstance MMDeviceEnumerator")?;
    let collection = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }
        .context("EnumAudioEndpoints(eRender, ACTIVE)")?;
    let count = unsafe { collection.GetCount() }.context("IMMDeviceCollection::GetCount")?;

    let mut muted_ids = Vec::new();
    for i in 0..count {
        let Ok(device) = (unsafe { collection.Item(i) }) else {
            continue;
        };
        let Ok(id_pwstr) = (unsafe { device.GetId() }) else {
            continue;
        };
        let id = unsafe { id_pwstr.to_string() }.unwrap_or_default();
        unsafe { CoTaskMemFree(Some(id_pwstr.as_ptr().cast())) };
        if id.is_empty() {
            continue;
        }
        let Ok(vol) = (unsafe { device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) }) else {
            continue;
        };
        let Ok(already_muted) = (unsafe { vol.GetMute() }) else {
            continue;
        };
        if !already_muted.as_bool() && unsafe { vol.SetMute(true, std::ptr::null()) }.is_ok() {
            muted_ids.push(id);
        }
    }
    Ok(muted_ids)
}

fn unmute_endpoint_ids(ids: &[String]) -> Result<()> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .context("CoCreateInstance MMDeviceEnumerator")?;
    for id in ids {
        let h_id = HSTRING::from(id);
        let Ok(device) = (unsafe { enumerator.GetDevice(&h_id) }) else {
            continue;
        };
        let Ok(vol) = (unsafe { device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) }) else {
            continue;
        };
        if let Err(err) = unsafe { vol.SetMute(false, std::ptr::null()) } {
            warn!(endpoint = %id, ?err, "failed to unmute host endpoint");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_all_when_empty_is_noop() {
        let mgr = AudioMuteManager::new();
        mgr.restore_all();
        assert_eq!(mgr.state.lock().expect("lock").ref_count, 0);
    }
}
