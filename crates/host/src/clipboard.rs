use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, warn};
use window_control_protocol::{ClipboardData, MAX_CLIPBOARD_BYTES};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{CF_DIB, CF_UNICODETEXT};

pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Default)]
pub struct ClipboardSyncState {
    last_seq: u32,
    last_hash: Option<[u8; 32]>,
}

impl ClipboardSyncState {
    pub fn new(initial_seq: u32, initial_hash: Option<[u8; 32]>) -> Self {
        Self {
            last_seq: initial_seq,
            last_hash: initial_hash,
        }
    }

    pub fn hash_data(data: &ClipboardData) -> [u8; 32] {
        let mut hasher = Sha256::new();
        match data {
            ClipboardData::Text { text } => {
                hasher.update(b"text:");
                hasher.update(text.as_bytes());
            }
            ClipboardData::Dib { bytes } => {
                hasher.update(b"dib:");
                hasher.update(bytes);
            }
        }
        hasher.finalize().into()
    }

    pub fn check_local_change<F>(&mut self, seq: u32, read: F) -> Option<ClipboardData>
    where
        F: FnOnce() -> Option<ClipboardData>,
    {
        if seq == self.last_seq {
            return None;
        }
        self.last_seq = seq;
        let data = read()?;
        let hash = Self::hash_data(&data);
        if self.last_hash == Some(hash) {
            return None;
        }
        self.last_hash = Some(hash);
        Some(data)
    }

    pub fn mark_remote_applied(&mut self, seq: u32, data: &ClipboardData) {
        self.last_seq = seq;
        self.last_hash = Some(Self::hash_data(data));
    }
}

pub struct ClipboardWatcher {
    state: Arc<Mutex<ClipboardSyncState>>,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl ClipboardWatcher {
    pub fn start(stop: Arc<AtomicBool>, tx: mpsc::UnboundedSender<ClipboardData>) -> Self {
        let initial_seq = unsafe { GetClipboardSequenceNumber() };
        let initial_hash = read_clipboard().as_ref().map(ClipboardSyncState::hash_data);
        let state = Arc::new(Mutex::new(ClipboardSyncState::new(
            initial_seq,
            initial_hash,
        )));

        let state_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);
        let join = thread::Builder::new()
            .name("wc-clipboard".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    let seq = unsafe { GetClipboardSequenceNumber() };
                    let changed = {
                        let Ok(mut guard) = state_bg.lock() else {
                            break;
                        };
                        guard.check_local_change(seq, read_clipboard)
                    };
                    if let Some(data) = changed {
                        debug!("captured local host clipboard update");
                        if tx.send(data).is_err() {
                            break;
                        }
                    }
                    for _ in 0..4 {
                        if stop_bg.load(Ordering::Relaxed) {
                            return;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            })
            .ok();

        Self { state, stop, join }
    }

    pub fn apply_remote(&self, data: ClipboardData) -> Result<()> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("clipboard mutex poisoned"))?;
        write_clipboard(&data)?;
        let seq = unsafe { GetClipboardSequenceNumber() };
        guard.mark_remote_applied(seq, &data);
        debug!(seq, "applied remote clipboard update to host");
        Ok(())
    }

    pub fn shutdown(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for ClipboardWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

struct OpenClipboardGuard;

impl OpenClipboardGuard {
    fn open_with_retry() -> Result<Self> {
        let mut last_err = None;
        for attempt in 0..5 {
            match unsafe { OpenClipboard(None) } {
                Ok(()) => return Ok(Self),
                Err(err) => {
                    last_err = Some(err);
                    if attempt < 4 {
                        thread::sleep(Duration::from_millis(15));
                    }
                }
            }
        }
        Err(anyhow::anyhow!(
            "OpenClipboard failed after retries: {:?}",
            last_err
        ))
    }
}

impl Drop for OpenClipboardGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

pub fn read_clipboard() -> Option<ClipboardData> {
    let _guard = OpenClipboardGuard::open_with_retry().ok()?;

    if unsafe { IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT.0)) }.is_ok()
        && let Ok(handle) = unsafe { GetClipboardData(u32::from(CF_UNICODETEXT.0)) }
        && !handle.0.is_null()
    {
        let hmem = HGLOBAL(handle.0);
        let ptr = unsafe { GlobalLock(hmem) };
        if !ptr.is_null() {
            let byte_size = unsafe { GlobalSize(hmem) };
            let u16_len = (byte_size / 2).min((MAX_CLIPBOARD_TEXT_BYTES + 2) / 2);
            let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u16>(), u16_len) };
            let nul_pos = slice.iter().position(|&ch| ch == 0).unwrap_or(slice.len());
            let text = String::from_utf16_lossy(&slice[..nul_pos]);
            let _ = unsafe { GlobalUnlock(hmem) };
            if text.len() <= MAX_CLIPBOARD_TEXT_BYTES {
                return Some(ClipboardData::Text { text });
            }
        }
    }

    if unsafe { IsClipboardFormatAvailable(u32::from(CF_DIB.0)) }.is_ok()
        && let Ok(handle) = unsafe { GetClipboardData(u32::from(CF_DIB.0)) }
        && !handle.0.is_null()
    {
        let hmem = HGLOBAL(handle.0);
        let ptr = unsafe { GlobalLock(hmem) };
        if !ptr.is_null() {
            let byte_size = unsafe { GlobalSize(hmem) };
            let out = if (40..=MAX_CLIPBOARD_BYTES).contains(&byte_size) {
                let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), byte_size) };
                Some(ClipboardData::Dib {
                    bytes: bytes.to_vec(),
                })
            } else {
                None
            };
            let _ = unsafe { GlobalUnlock(hmem) };
            if out.is_some() {
                return out;
            }
        }
    }

    None
}

pub fn write_clipboard(data: &ClipboardData) -> Result<()> {
    let _guard = OpenClipboardGuard::open_with_retry()?;
    unsafe { EmptyClipboard() }.context("EmptyClipboard")?;

    let (format, raw_bytes): (u32, Vec<u8>) = match data {
        ClipboardData::Text { text } => {
            if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
                bail!("clipboard text too large: {} bytes", text.len());
            }
            let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            let mut buf = Vec::with_capacity(wide.len() * 2);
            for ch in wide {
                buf.extend_from_slice(&ch.to_le_bytes());
            }
            (u32::from(CF_UNICODETEXT.0), buf)
        }
        ClipboardData::Dib { bytes } => {
            if bytes.len() < 40 || bytes.len() > MAX_CLIPBOARD_BYTES {
                bail!("invalid clipboard DIB size: {} bytes", bytes.len());
            }
            (u32::from(CF_DIB.0), bytes.clone())
        }
    };

    let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, raw_bytes.len()) }.context("GlobalAlloc")?;
    let ptr = unsafe { GlobalLock(hmem) };
    if ptr.is_null() {
        let _ = unsafe { GlobalFree(Some(hmem)) };
        bail!("GlobalLock returned null");
    }
    unsafe {
        std::ptr::copy_nonoverlapping(raw_bytes.as_ptr(), ptr.cast::<u8>(), raw_bytes.len());
        let _ = GlobalUnlock(hmem);
    }

    if let Err(err) = unsafe { SetClipboardData(format, Some(HANDLE(hmem.0))) } {
        let _ = unsafe { GlobalFree(Some(hmem)) };
        warn!(?err, format, "SetClipboardData failed");
        return Err(err).context("SetClipboardData");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_dedup_prevents_echo_loop() {
        let mut state = ClipboardSyncState::new(10, None);
        let msg = ClipboardData::Text {
            text: "total commander".into(),
        };

        // Unchanged sequence number does not read/emit.
        assert_eq!(state.check_local_change(10, || Some(msg.clone())), None);

        // Apply remote clipboard data on seq=11.
        state.mark_remote_applied(11, &msg);

        // Poll at seq=11 -> suppressed.
        assert_eq!(state.check_local_change(11, || Some(msg.clone())), None);

        // Windows bumps sequence number again to 12 with identical content -> suppressed by hash.
        assert_eq!(state.check_local_change(12, || Some(msg.clone())), None);

        // Genuine new user copy at seq=13 -> emitted once.
        let next_msg = ClipboardData::Text {
            text: "copied file path".into(),
        };
        assert_eq!(
            state.check_local_change(13, || Some(next_msg.clone())),
            Some(next_msg)
        );
    }
}
