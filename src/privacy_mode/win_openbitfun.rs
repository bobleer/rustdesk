//! The standalone OpenBitFun host already runs on the interactive desktop.
//! Own its windows here so they disappear with the host, without a DLL/broker.

use super::{
    win_input,
    win_topmost_window::{get_monitor_rects, rect_covers, PRIVACY_WINDOW_NAME},
    PrivacyMode, PrivacyModeState, INVALID_PRIVACY_MODE_CONN_ID,
    PRIVACY_MODE_IMPL_WIN_EXCLUDE_FROM_CAPTURE,
};
use hbb_common::{allow_err, anyhow::anyhow, bail, log, ResultType};
use std::{
    io::Error,
    mem::{size_of, zeroed},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    sync::{mpsc, Arc, OnceLock},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use winapi::{
    shared::{
        minwindef::{FALSE, LPARAM, LRESULT, TRUE, UINT, WPARAM},
        windef::{HDC, HWND, RECT},
    },
    um::{
        libloaderapi::GetModuleHandleW,
        processthreadsapi::GetCurrentThreadId,
        synchapi::{CreateEventW, SetEvent},
        winbase::{WAIT_FAILED, WAIT_OBJECT_0},
        wingdi::*,
        winuser::*,
    },
};

const EXCLUDE_FROM_CAPTURE: u32 = 0x11;
const RECONFIGURE: u32 = WM_APP + 1;

pub(super) struct PrivacyModeImpl {
    key: String,
    worker: Option<Worker>,
}

struct Worker {
    owner: i32,
    stop: Arc<OwnedHandle>,
    thread: JoinHandle<()>,
}

impl PrivacyModeImpl {
    pub(super) fn new(key: &str) -> Self {
        Self {
            key: key.to_owned(),
            worker: None,
        }
    }
}

impl PrivacyMode for PrivacyModeImpl {
    fn is_async_privacy_mode(&self) -> bool {
        true
    }

    fn init(&self) -> ResultType<()> {
        Ok(())
    }

    fn clear(&mut self) {
        allow_err!(self.turn_off_privacy(INVALID_PRIVACY_MODE_CONN_ID, None));
    }

    fn turn_on_privacy(&mut self, owner: i32) -> ResultType<bool> {
        if self.check_on_conn_id(owner)? {
            return Ok(true);
        }
        self.clear();
        let event = unsafe { CreateEventW(null_mut(), TRUE, FALSE, null()) };
        if event.is_null() {
            bail!(
                "Cannot create privacy stop event: {}",
                Error::last_os_error()
            );
        }
        let stop = Arc::new(unsafe { OwnedHandle::from_raw_handle(event.cast()) });
        let signal = Arc::clone(&stop);
        // If startup times out, the worker must never keep a screen or input
        // hook alive without an owner to signal it.
        let (tx, rx) = mpsc::sync_channel(0);
        let key = self.key.clone();
        let thread = thread::Builder::new()
            .name("privacy-windows".into())
            .spawn(move || {
                let mut windows = match Windows::start(&key) {
                    Ok(windows) => windows,
                    Err(err) => {
                        let _ = tx.send(Err(err));
                        return;
                    }
                };
                if tx.send(Ok(())).is_ok() {
                    if let Err(err) = windows.run(&signal) {
                        hbb_common::throttled_log!(
                            Duration::from_secs(30),
                            error,
                            "Lost privacy screen: {}",
                            err
                        );
                        super::notify_openbitfun_owner(owner, PrivacyModeState::OffUnknown, &key);
                    }
                }
            })?;
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|e| anyhow!("Starting privacy screen: {e}"))??;
        self.worker = Some(Worker {
            owner,
            stop,
            thread,
        });
        Ok(true)
    }

    fn turn_off_privacy(&mut self, owner: i32, state: Option<PrivacyModeState>) -> ResultType<()> {
        self.check_off_conn_id(owner)?;
        if let Some(worker) = self.worker.take() {
            if unsafe { SetEvent(worker.stop.as_raw_handle().cast()) } == FALSE {
                self.worker = Some(worker);
                bail!("Cannot stop privacy screen: {}", Error::last_os_error());
            }
            worker
                .thread
                .join()
                .map_err(|_| anyhow!("Privacy screen thread failed"))?;
            if let Some(state) = state {
                super::notify_openbitfun_owner(worker.owner, state, &self.key);
            }
        }
        Ok(())
    }

    fn pre_conn_id(&self) -> i32 {
        match &self.worker {
            Some(worker) if !worker.thread.is_finished() => worker.owner,
            _ => INVALID_PRIVACY_MODE_CONN_ID,
        }
    }

    fn get_impl_key(&self) -> &str {
        &self.key
    }
}

impl Drop for PrivacyModeImpl {
    fn drop(&mut self) {
        self.clear();
    }
}

struct Window(HWND);

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.0);
        }
    }
}

struct Windows {
    screens: Vec<Window>,
    exclude: bool,
}

impl Drop for Windows {
    fn drop(&mut self) {
        allow_err!(win_input::unhook());
    }
}

impl Windows {
    fn start(key: &str) -> ResultType<Self> {
        if crate::platform::windows::desktop_changed() {
            bail!("Privacy mode requires the signed-in Windows desktop");
        }
        register_class()?;
        let exclude = key == PRIVACY_MODE_IMPL_WIN_EXCLUDE_FROM_CAPTURE;
        let screens = cover_displays(exclude)?;
        win_input::hook()?;
        Ok(Self { screens, exclude })
    }

    fn run(&mut self, stop: &OwnedHandle) -> ResultType<()> {
        let signal = stop.as_raw_handle().cast();
        let mut last_check = Instant::now();
        loop {
            unsafe {
                match MsgWaitForMultipleObjects(1, &signal, FALSE, 1_000, QS_ALLINPUT) {
                    WAIT_OBJECT_0 => return Ok(()),
                    WAIT_FAILED => bail!("Privacy wait failed: {}", Error::last_os_error()),
                    _ => {}
                }
                let mut msg: MSG = zeroed();
                let mut changed = false;
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != FALSE {
                    match msg.message {
                        WM_QUIT => bail!("Privacy window closed"),
                        RECONFIGURE => changed = true,
                        _ => {
                            DispatchMessageW(&msg);
                        }
                    }
                }
                if changed || last_check.elapsed() >= Duration::from_secs(1) {
                    if crate::platform::windows::desktop_changed() {
                        bail!("The Windows input desktop changed during privacy mode");
                    }
                    let rects = get_monitor_rects()?;
                    if changed
                        || rects.len() != self.screens.len()
                        || !rects
                            .iter()
                            .all(|r| self.screens.iter().any(|w| w.covers(r, self.exclude)))
                    {
                        // Keep the old covers until the entire replacement set is ready.
                        self.screens = cover_displays(self.exclude)?;
                    }
                    // An application can put another topmost window in front of us.
                    for screen in &self.screens {
                        if SetWindowPos(
                            screen.0,
                            HWND_TOPMOST,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                        ) == FALSE
                        {
                            bail!("Raise privacy window: {}", Error::last_os_error());
                        }
                    }
                    last_check = Instant::now();
                }
            }
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

const CLASS: &str = "OpenBitFunPrivacyScreen";

fn register_class() -> ResultType<()> {
    let name = wide(CLASS);
    unsafe {
        let instance = GetModuleHandleW(null());
        let mut wc: WNDCLASSW = zeroed();
        if GetClassInfoW(instance, name.as_ptr(), &mut wc) == FALSE {
            wc.lpfnWndProc = Some(window_proc);
            wc.hInstance = instance;
            wc.hbrBackground = GetStockObject(BLACK_BRUSH as _) as _;
            wc.lpszClassName = name.as_ptr();
            if RegisterClassW(&wc) == 0 {
                bail!("Register privacy window: {}", Error::last_os_error());
            }
        }
    }
    Ok(())
}

fn cover_displays(exclude: bool) -> ResultType<Vec<Window>> {
    let rects = get_monitor_rects()?;
    if rects.is_empty() {
        bail!("No displays to cover");
    }
    let mut screens = Vec::with_capacity(rects.len());
    for r in rects {
        unsafe {
            // Layered + transparent passes *remote* pointer input through to the
            // underlying app. The existing input hooks still block physical input.
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT,
                wide(CLASS).as_ptr(),
                wide(PRIVACY_WINDOW_NAME).as_ptr(),
                WS_POPUP,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null_mut(),
            );
            if hwnd.is_null() {
                bail!("Create privacy window: {}", Error::last_os_error());
            }
            let window = Window(hwnd);
            if SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) == FALSE {
                bail!("Set privacy window opacity: {}", Error::last_os_error());
            }
            // Older builds use the existing Magnifier filter by window name.
            if exclude && SetWindowDisplayAffinity(hwnd, EXCLUDE_FROM_CAPTURE) == FALSE {
                bail!(
                    "Exclude privacy window from capture: {}",
                    Error::last_os_error()
                );
            }
            if SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            ) == FALSE
            {
                bail!("Show privacy window: {}", Error::last_os_error());
            }
            UpdateWindow(hwnd);
            if !window.covers(&r, exclude) {
                bail!("Could not verify privacy screen coverage and capture exclusion");
            }
            screens.push(window);
        }
    }
    Ok(screens)
}

impl Window {
    unsafe fn covers(&self, monitor: &RECT, exclude: bool) -> bool {
        let mut rect: RECT = zeroed();
        let mut affinity = 0;
        IsWindowVisible(self.0) != FALSE
            && GetWindowRect(self.0, &mut rect) != FALSE
            && rect_covers(&rect, monitor)
            && (!exclude
                || (GetWindowDisplayAffinity(self.0, &mut affinity) != FALSE
                    && affinity == EXCLUDE_FROM_CAPTURE))
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: UINT, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            if SetTimer(hwnd, 1, 15_000, None) == 0 {
                return -1;
            }
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            PostThreadMessageW(GetCurrentThreadId(), RECONFIGURE, 0, 0);
        }
        WM_TIMER => {
            let phase = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (phase + 1) % 101);
            InvalidateRect(hwnd, null(), FALSE);
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut rect: RECT = zeroed();
            GetClientRect(hwnd, &mut rect);
            FillRect(dc, &rect, GetStockObject(BLACK_BRUSH as _) as _);
            paint_notice(hwnd, dc, rect.right, rect.bottom);
            EndPaint(hwnd, &ps);
        }
        WM_CLOSE | WM_ERASEBKGND => return 1,
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}

unsafe fn paint_notice(hwnd: HWND, dc: HDC, width: i32, height: i32) {
    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let dpi = super::win_virtual_display::monitor_dpi(monitor).unwrap_or(96);
    let scale = (dpi as f64 / 96.)
        .min(width as f64 / 340.)
        .min(height as f64 / 180.);
    let px = |points: i32| (points as f64 * scale).round() as i32;
    let step = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as i32;
    let x = width / 2 + (width - px(320)) * ((step * 39 + 50) % 101 - 50) / 120;
    let y = height / 2 - px(70) + (height - px(150)) * ((step * 27 + 50) % 101 - 50) / 120;

    static MARK: OnceLock<Option<image::RgbaImage>> = OnceLock::new();
    if let Some(mark) = MARK.get_or_init(|| {
        let mut image = image::load_from_memory(include_bytes!("openbitfun-mark.png"))
            .ok()?
            .to_rgba8();
        // Composite the monochrome mark on black before the opaque GDI blit.
        for pixel in image.pixels_mut() {
            let v = (pixel[0] as u16 * pixel[3] as u16 / 255) as u8;
            pixel.0 = [v, v, v, 0];
        }
        Some(image)
    }) {
        let mut info: BITMAPINFO = zeroed();
        let header = &mut info.bmiHeader;
        header.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        header.biWidth = mark.width() as i32;
        header.biHeight = -(mark.height() as i32);
        header.biPlanes = 1;
        header.biBitCount = 32;
        SetStretchBltMode(dc, HALFTONE);
        SetBrushOrgEx(dc, 0, 0, null_mut());
        StretchDIBits(
            dc,
            x - px(32),
            y,
            px(64),
            px(64),
            0,
            0,
            header.biWidth,
            -header.biHeight,
            mark.as_ptr().cast(),
            &info,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    }
    let (font, subtitle) = if sys_locale::get_locale().is_some_and(|s| s.starts_with("zh")) {
        ("Microsoft YaHei UI", "正在通过远程桌面控制此设备")
    } else {
        ("Segoe UI", "This device is under remote control.")
    };
    SetBkMode(dc, TRANSPARENT as _);
    SetTextAlign(dc, TA_TOP | TA_CENTER);
    for (text, face, weight, size, top, color) in [
        ("OpenBitFun", "Segoe UI", FW_SEMIBOLD, 24, 80, 0xf0f0f0),
        (subtitle, font, FW_NORMAL, 16, 120, 0xb5b5b5),
    ] {
        let font = CreateFontW(
            -px(size),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            0,
            0,
            ANTIALIASED_QUALITY,
            0,
            wide(face).as_ptr(),
        );
        let old = SelectObject(dc, font.cast());
        let text = wide(text);
        SetTextColor(dc, color);
        TextOutW(dc, x, y + px(top), text.as_ptr(), (text.len() - 1) as _);
        SelectObject(dc, old);
        DeleteObject(font.cast());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a disposable interactive Windows desktop; blocks physical input"]
    fn standalone_host_covers_displays_without_a_broker() {
        let exe = std::env::current_exe().unwrap();
        assert!(!exe.with_file_name("WindowInjection.dll").exists());
        std::env::set_var("OPENBITFUN_RUSTDESK_NO_CM", "1");
        assert!(super::super::win_exclude_from_capture::is_supported());
        let mut mode = super::super::windows_overlay(PRIVACY_MODE_IMPL_WIN_EXCLUDE_FROM_CAPTURE);
        let class = wide(CLASS);
        let window = || unsafe { FindWindowW(class.as_ptr(), null()) };
        assert!(mode.turn_on_privacy(42).unwrap());
        assert!(mode.turn_off_privacy(43, None).is_err());
        let hwnd = window();
        assert!(!hwnd.is_null());
        unsafe {
            let mut affinity = 0;
            assert_ne!(IsWindowVisible(hwnd), FALSE);
            assert_ne!(GetWindowDisplayAffinity(hwnd, &mut affinity), FALSE);
            assert_eq!(affinity, EXCLUDE_FROM_CAPTURE);
        }
        mode.turn_off_privacy(42, None).unwrap();
        assert!(window().is_null());
    }
}
