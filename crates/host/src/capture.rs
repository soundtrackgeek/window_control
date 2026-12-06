use crate::config::CaptureMode;
use crate::window_mgr::{
    compute_client_crop, get_client_rect_screen, hwnd_from_u64, is_window_responsive,
    is_window_valid,
};
use anyhow::{Context, Result, anyhow};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, RECT, RPC_E_CHANGED_MODE, S_FALSE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GdiFlush, HBITMAP, HDC, HGDIOBJ, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PW_CLIENTONLY, PrintWindow};
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic};
use windows::core::{IInspectable, Interface};

static MTA_INIT: Once = Once::new();
const PW_RENDERFULLCONTENT_FLAG: u32 = 2;

#[derive(Clone, Debug)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub timestamp_us: u64,
}

#[derive(Default)]
pub struct LatestFrameSlot {
    inner: Mutex<Option<CapturedFrame>>,
    cv: Condvar,
}

impl LatestFrameSlot {
    pub fn push(&self, frame: CapturedFrame) {
        if let Ok(mut guard) = self.inner.lock() {
            *guard = Some(frame);
            self.cv.notify_one();
        }
    }

    pub fn take_wait(&self, timeout: Duration, stop: &AtomicBool, closed: &AtomicBool) -> Option<CapturedFrame> {
        let mut guard = self.inner.lock().ok()?;
        let deadline = Instant::now() + timeout;
        while guard.is_none() {
            if stop.load(Ordering::Relaxed) || closed.load(Ordering::Relaxed) {
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (next_guard, wait_res) = self.cv.wait_timeout(guard, remaining).ok()?;
            guard = next_guard;
            if wait_res.timed_out() {
                break;
            }
        }
        guard.take()
    }

    pub fn wake(&self) {
        self.cv.notify_all();
    }
}

struct CaptureState {
    d3d_device: ID3D11Device,
    d3d_context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    pool_size: SizeInt32,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    last_captured_at: Option<Instant>,
    started_at: Instant,
}

// All fields live in an MTA apartment (`RO_INIT_MULTITHREADED`) and are accessed
// strictly under the `Mutex<CaptureState>`.
unsafe impl Send for CaptureState {}

pub struct WindowCapturer {
    pub slot: Arc<LatestFrameSlot>,
    pub stop: Arc<AtomicBool>,
    pub closed: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl WindowCapturer {
    pub fn start(hwnd_raw: u64, capture_mode: CaptureMode, max_fps: u32) -> Result<Self> {
        Self::start_with_backend(hwnd_raw, capture_mode, max_fps, false)
    }

    pub fn start_with_backend(
        hwnd_raw: u64,
        capture_mode: CaptureMode,
        max_fps: u32,
        prefer_print_window: bool,
    ) -> Result<Self> {
        let hwnd = hwnd_from_u64(hwnd_raw);
        if !is_window_valid(hwnd) {
            return Err(anyhow!("target HWND 0x{hwnd_raw:x} is not a valid window"));
        }

        let slot = Arc::new(LatestFrameSlot::default());
        let stop = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));

        let (init_tx, init_rx) = mpsc::sync_channel::<Result<()>>(1);
        let slot_bg = Arc::clone(&slot);
        let stop_bg = Arc::clone(&stop);
        let closed_bg = Arc::clone(&closed);

        let thread = thread::Builder::new()
            .name(format!("wc-capture-{hwnd_raw:x}"))
            .spawn(move || {
                if let Err(err) = run_capture_loop(
                    hwnd_raw,
                    capture_mode,
                    max_fps.max(1),
                    prefer_print_window,
                    slot_bg,
                    stop_bg,
                    closed_bg,
                    init_tx,
                ) {
                    warn!(?err, "window capture thread exited with error");
                }
            })
            .context("spawn capture thread")?;

        match init_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                stop.store(true, Ordering::SeqCst);
                let _ = thread.join();
                return Err(err);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                stop.store(true, Ordering::SeqCst);
                return Err(anyhow!(
                    "timed out waiting 5s for window capture initialization (HWND 0x{hwnd_raw:x})"
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stop.store(true, Ordering::SeqCst);
                let _ = thread.join();
                return Err(anyhow!("capture thread exited during initialization"));
            }
        }

        Ok(Self {
            slot,
            stop,
            closed,
            thread: Some(thread),
        })
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.slot.wake();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WindowCapturer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn create_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    let levels = [D3D_FEATURE_LEVEL_11_0];
    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut device = None;
        let mut ctx = None;
        let res = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                Default::default(),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
        };
        if res.is_ok()
            && let (Some(d), Some(c)) = (device, ctx)
        {
            return Ok((d, c));
        }
    }
    Err(anyhow!("failed to create D3D11 device (hardware and WARP)"))
}

#[allow(clippy::too_many_arguments)]
fn run_capture_loop(
    hwnd_raw: u64,
    capture_mode: CaptureMode,
    max_fps: u32,
    prefer_print_window: bool,
    slot: Arc<LatestFrameSlot>,
    stop: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    init_tx: mpsc::SyncSender<Result<()>>,
) -> Result<()> {
    if prefer_print_window {
        let _ = init_tx.send(Ok(()));
        return run_print_window_loop(hwnd_raw, capture_mode, max_fps, slot, stop, closed);
    }

    MTA_INIT.call_once(|| {
        let _ = unsafe { CoIncrementMTAUsage() };
    });

    let ro_res = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    let wgc_ready = if let Err(err) = ro_res
        && err.code() != S_FALSE
        && err.code() != RPC_E_CHANGED_MODE
    {
        Err(anyhow!("RoInitialize failed: {err}"))
    } else {
        (|| -> Result<(
            GraphicsCaptureItem,
            Direct3D11CaptureFramePool,
            GraphicsCaptureSession,
            Arc<Mutex<CaptureState>>,
        )> {
            let (d3d_device, d3d_context) = create_d3d11_device()?;
            let dxgi_device: IDXGIDevice = d3d_device.cast().context("cast IDXGIDevice")?;
            let winrt_inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
                .context("CreateDirect3D11DeviceFromDXGIDevice")?;
            let winrt_device: IDirect3DDevice =
                winrt_inspectable.cast().context("cast IDirect3DDevice")?;

            let interop =
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                    .context("IGraphicsCaptureItemInterop factory")?;
            let hwnd = hwnd_from_u64(hwnd_raw);
            let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }
                .with_context(|| format!("CreateForWindow(0x{hwnd_raw:x})"))?;

            let raw_size = item.Size().context("GraphicsCaptureItem::Size")?;
            let initial_size = SizeInt32 {
                Width: raw_size.Width.max(1),
                Height: raw_size.Height.max(1),
            };
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                initial_size,
            )
            .context("CreateFreeThreaded")?;
            let session = pool
                .CreateCaptureSession(&item)
                .context("CreateCaptureSession")?;
            let _ = session.SetIsCursorCaptureEnabled(false);
            let _ = session.SetIsBorderRequired(false);

            let state = Arc::new(Mutex::new(CaptureState {
                d3d_device,
                d3d_context,
                winrt_device,
                pool_size: initial_size,
                staging: None,
                last_captured_at: None,
                started_at: Instant::now(),
            }));
            Ok((item, pool, session, state))
        })()
    };

    let (item, pool, session, state) = match wgc_ready {
        Ok(v) => v,
        Err(err) => {
            warn!(
                ?err,
                hwnd = format_args!("0x{hwnd_raw:x}"),
                "Windows.Graphics.Capture unavailable; falling back to PrintWindow"
            );
            let _ = init_tx.send(Ok(()));
            return run_print_window_loop(hwnd_raw, capture_mode, max_fps, slot, stop, closed);
        }
    };

    let closed_flag = Arc::clone(&closed);
    let slot_closed = Arc::clone(&slot);
    let closed_token = item
        .Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(
            move |_, _| {
                closed_flag.store(true, Ordering::SeqCst);
                slot_closed.wake();
                Ok(())
            },
        ))
        .context("attach GraphicsCaptureItem::Closed handler")?;

    let min_interval = Duration::from_secs_f64(1.0 / max_fps as f64);
    let stop_cb = Arc::clone(&stop);
    let closed_cb = Arc::clone(&closed);
    let state_cb = Arc::clone(&state);
    let slot_cb = Arc::clone(&slot);
    let frames_delivered = Arc::new(AtomicU64::new(0));
    let frames_cb = Arc::clone(&frames_delivered);

    let frame_token = pool
        .FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
            move |sender, _| {
                if stop_cb.load(Ordering::Relaxed) || closed_cb.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let Some(pool_ref) = sender.as_ref() else {
                    return Ok(());
                };
                // Drain to the latest available frame so capture stays real-time.
                let mut latest = match pool_ref.TryGetNextFrame() {
                    Ok(f) => f,
                    Err(_) => return Ok(()),
                };
                while let Ok(newer) = pool_ref.TryGetNextFrame() {
                    latest = newer;
                }

                match process_captured_frame(
                    hwnd_from_u64(hwnd_raw),
                    capture_mode,
                    min_interval,
                    pool_ref,
                    &latest,
                    &state_cb,
                    &slot_cb,
                ) {
                    Ok(true) => {
                        if frames_cb.fetch_add(1, Ordering::Relaxed) == 0 {
                            info!(
                                hwnd = format_args!("0x{hwnd_raw:x}"),
                                "received first Windows.Graphics.Capture frame"
                            );
                        }
                    }
                    Ok(false) => {}
                    Err(err) => {
                        debug!(?err, "skipping captured frame");
                    }
                }
                Ok(())
            },
        ))
        .context("attach FrameArrived handler")?;

    if let Err(err) = session.StartCapture() {
        let _ = pool.RemoveFrameArrived(frame_token);
        let _ = item.RemoveClosed(closed_token);
        let _ = session.Close();
        let _ = pool.Close();
        warn!(
            ?err,
            hwnd = format_args!("0x{hwnd_raw:x}"),
            "Windows.Graphics.Capture StartCapture failed; falling back to PrintWindow"
        );
        let _ = init_tx.send(Ok(()));
        return run_print_window_loop(hwnd_raw, capture_mode, max_fps, slot, stop, closed);
    }

    let _ = init_tx.send(Ok(()));
    let wgc_started = Instant::now();

    while !stop.load(Ordering::Relaxed) && !closed.load(Ordering::Relaxed) {
        if frames_delivered.load(Ordering::Relaxed) == 0
            && wgc_started.elapsed() >= Duration::from_millis(1500)
        {
            warn!(
                hwnd = format_args!("0x{hwnd_raw:x}"),
                "Windows.Graphics.Capture delivered 0 frames within 1.5s; falling back to PrintWindow"
            );
            let _ = pool.RemoveFrameArrived(frame_token);
            let _ = item.RemoveClosed(closed_token);
            let _ = session.Close();
            let _ = pool.Close();
            return run_print_window_loop(hwnd_raw, capture_mode, max_fps, slot, stop, closed);
        }
        if !is_window_valid(hwnd_from_u64(hwnd_raw)) {
            closed.store(true, Ordering::SeqCst);
            slot.wake();
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    let _ = pool.RemoveFrameArrived(frame_token);
    let _ = item.RemoveClosed(closed_token);
    let _ = session.Close();
    let _ = pool.Close();
    Ok(())
}

struct GdiDibBuffer {
    mem_dc: HDC,
    bmp: HBITMAP,
    prev_obj: HGDIOBJ,
    bits: *const u8,
    width: u32,
    height: u32,
}

impl GdiDibBuffer {
    fn create(width: u32, height: u32) -> Result<Self> {
        let mem_dc = unsafe { CreateCompatibleDC(None) };
        if mem_dc.0.is_null() {
            return Err(anyhow!("CreateCompatibleDC returned null"));
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let bmp = match unsafe {
            CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
        } {
            Ok(b) if !b.0.is_null() && !bits_ptr.is_null() => b,
            Ok(_) => {
                let _ = unsafe { DeleteDC(mem_dc) };
                return Err(anyhow!("CreateDIBSection returned null"));
            }
            Err(err) => {
                let _ = unsafe { DeleteDC(mem_dc) };
                return Err(anyhow!("CreateDIBSection failed: {err}"));
            }
        };
        let prev_obj = unsafe { SelectObject(mem_dc, HGDIOBJ(bmp.0)) };
        Ok(Self {
            mem_dc,
            bmp,
            prev_obj,
            bits: bits_ptr.cast::<u8>(),
            width,
            height,
        })
    }
}

impl Drop for GdiDibBuffer {
    fn drop(&mut self) {
        if !self.prev_obj.0.is_null() {
            unsafe { SelectObject(self.mem_dc, self.prev_obj) };
        }
        let _ = unsafe { DeleteObject(HGDIOBJ(self.bmp.0)) };
        let _ = unsafe { DeleteDC(self.mem_dc) };
    }
}

fn target_capture_size(hwnd: HWND, capture_mode: CaptureMode) -> Option<(u32, u32)> {
    if unsafe { IsIconic(hwnd) }.as_bool() {
        return None;
    }
    match capture_mode {
        CaptureMode::Client => {
            let (_, _, w, h) = get_client_rect_screen(hwnd)?;
            if w >= 16 && h >= 16 { Some((w, h)) } else { None }
        }
        CaptureMode::Window => {
            let mut rect = RECT::default();
            unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
            let w = (rect.right - rect.left).max(0) as u32;
            let h = (rect.bottom - rect.top).max(0) as u32;
            if w >= 16 && h >= 16 { Some((w, h)) } else { None }
        }
    }
}

fn run_print_window_loop(
    hwnd_raw: u64,
    capture_mode: CaptureMode,
    max_fps: u32,
    slot: Arc<LatestFrameSlot>,
    stop: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
) -> Result<()> {
    info!(
        hwnd = format_args!("0x{hwnd_raw:x}"),
        "capturing window via PrintWindow fallback"
    );
    let hwnd = hwnd_from_u64(hwnd_raw);
    let interval = Duration::from_secs_f64(1.0 / max_fps.max(1) as f64);
    let started_at = Instant::now();
    let mut dib: Option<GdiDibBuffer> = None;
    let mut logged_first = false;
    let mut last_hung_warn: Option<Instant> = None;

    let (primary_flags, fallback_flags) = match capture_mode {
        CaptureMode::Client => (
            PRINT_WINDOW_FLAGS(PW_CLIENTONLY.0 | PW_RENDERFULLCONTENT_FLAG),
            PW_CLIENTONLY,
        ),
        CaptureMode::Window => (
            PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT_FLAG),
            PRINT_WINDOW_FLAGS(0),
        ),
    };

    while !stop.load(Ordering::Relaxed) && !closed.load(Ordering::Relaxed) {
        let tick_start = Instant::now();
        if !is_window_valid(hwnd) {
            closed.store(true, Ordering::SeqCst);
            slot.wake();
            break;
        }
        if !is_window_responsive(hwnd, 200) {
            let now = Instant::now();
            if last_hung_warn
                .is_none_or(|prev| now.saturating_duration_since(prev) >= Duration::from_secs(5))
            {
                last_hung_warn = Some(now);
                warn!(
                    hwnd = format_args!("0x{hwnd_raw:x}"),
                    "skipping PrintWindow because target window is not responding (hung); restart the target app on the host"
                );
            }
            thread::sleep(Duration::from_millis(100));
            continue;
        }

        if let Some((w, h)) = target_capture_size(hwnd, capture_mode) {
            let need_recreate = match &dib {
                Some(b) => b.width != w || b.height != h,
                None => true,
            };
            if need_recreate {
                drop(dib.take());
                dib = Some(GdiDibBuffer::create(w, h)?);
            }
            let buf = dib.as_ref().expect("DIB created");
            let mut ok = unsafe { PrintWindow(hwnd, buf.mem_dc, primary_flags) }.as_bool();
            if !ok {
                ok = unsafe { PrintWindow(hwnd, buf.mem_dc, fallback_flags) }.as_bool();
            }
            if ok {
                let _ = unsafe { GdiFlush() };
                let len = (w as usize) * (h as usize) * 4;
                let bgra = unsafe { std::slice::from_raw_parts(buf.bits, len) }.to_vec();
                let timestamp_us = tick_start.saturating_duration_since(started_at).as_micros() as u64;
                slot.push(CapturedFrame {
                    width: w,
                    height: h,
                    bgra,
                    timestamp_us,
                });
                if !logged_first {
                    logged_first = true;
                    info!(
                        hwnd = format_args!("0x{hwnd_raw:x}"),
                        width = w,
                        height = h,
                        "captured first PrintWindow frame"
                    );
                }
            }
        }

        let elapsed = tick_start.elapsed();
        if elapsed < interval {
            thread::sleep(interval - elapsed);
        }
    }

    Ok(())
}

fn process_captured_frame(
    hwnd: HWND,
    capture_mode: CaptureMode,
    min_interval: Duration,
    pool: &Direct3D11CaptureFramePool,
    frame: &windows::Graphics::Capture::Direct3D11CaptureFrame,
    state_mutex: &Mutex<CaptureState>,
    slot: &LatestFrameSlot,
) -> Result<bool> {
    let mut state = state_mutex.lock().map_err(|_| anyhow!("capture mutex poisoned"))?;

    let content_size = frame.ContentSize()?;
    if content_size.Width > 0
        && content_size.Height > 0
        && (content_size.Width != state.pool_size.Width
            || content_size.Height != state.pool_size.Height)
    {
        state.pool_size = content_size;
        state.staging = None;
        let _ = pool.Recreate(
            &state.winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            content_size,
        );
    }

    let now = Instant::now();
    if let Some(last) = state.last_captured_at
        && now.saturating_duration_since(last) < min_interval
    {
        return Ok(false);
    }

    let surface = frame.Surface()?;
    let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
    let src_tex: ID3D11Texture2D = unsafe { access.GetInterface() }?;

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { src_tex.GetDesc(&mut desc) };
    if desc.Width == 0 || desc.Height == 0 {
        return Ok(false);
    }

    let crop = compute_client_crop(hwnd, desc.Width, desc.Height, capture_mode);
    if crop.width == 0 || crop.height == 0 {
        return Ok(false);
    }

    let need_new_staging = match &state.staging {
        Some((_, w, h)) => *w != crop.width || *h != crop.height,
        None => true,
    };
    if need_new_staging {
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: crop.width,
            Height: crop.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging_tex = None;
        unsafe { state.d3d_device.CreateTexture2D(&staging_desc, None, Some(&mut staging_tex)) }?;
        let staging_tex = staging_tex.ok_or_else(|| anyhow!("CreateTexture2D returned None"))?;
        state.staging = Some((staging_tex, crop.width, crop.height));
    }

    let staging_tex = state.staging.as_ref().expect("staging created").0.clone();
    let src_box = D3D11_BOX {
        left: crop.x,
        top: crop.y,
        front: 0,
        right: crop.x + crop.width,
        bottom: crop.y + crop.height,
        back: 1,
    };

    unsafe {
        state.d3d_context.CopySubresourceRegion(
            &staging_tex,
            0,
            0,
            0,
            0,
            &src_tex,
            0,
            Some(&src_box),
        );
    }

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        state
            .d3d_context
            .Map(&staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
    }?;

    let row_bytes = (crop.width as usize) * 4;
    let mut bgra = vec![0u8; row_bytes * (crop.height as usize)];
    let src_pitch = mapped.RowPitch as usize;
    let src_ptr = mapped.pData as *const u8;
    for y in 0..(crop.height as usize) {
        let src_row = unsafe { std::slice::from_raw_parts(src_ptr.add(y * src_pitch), row_bytes) };
        bgra[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src_row);
    }
    unsafe { state.d3d_context.Unmap(&staging_tex, 0) };

    state.last_captured_at = Some(now);
    let timestamp_us = now.saturating_duration_since(state.started_at).as_micros() as u64;
    slot.push(CapturedFrame {
        width: crop.width,
        height: crop.height,
        bgra,
        timestamp_us,
    });
    Ok(true)
}
