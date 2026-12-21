//! Standalone AGPL-3.0 sidecar binary built from our RustDesk fork for OpenBitFun.
//!
//! Runs as an isolated external process communicating strictly over stdin/stdout
//! NDJSON and loopback TCP so OpenBitFun (MIT) links zero RustDesk code.

fn main() {
    #[cfg(windows)]
    unsafe {
        // Match RustDesk's main binary (`src/main.rs`): opt into Per-Monitor DPI awareness
        // before any Win32/DXGI/enigo call so `GetSystemMetrics(SM_*VIRTUALSCREEN)` and
        // `GetCursorPos()` use the same physical pixel coordinate space as DXGI capture.
        // Without this, Windows 125%/150%/200% scaling mis-scales and shifts pointer input.
        winapi::um::shellscalingapi::SetProcessDpiAwareness(2);
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        if let Err(err) = librustdesk::openbitfun_bridge::run_cli() {
            eprintln!("openbitfun-rustdesk: {err}");
            std::process::exit(1);
        }
    }
}
