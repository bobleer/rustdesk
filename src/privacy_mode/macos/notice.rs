//! The macOS sidecar excludes its own windows from the display stream. The
//! default CGDisplayStream capturer is still used when gamma blackout is active.
use super::{PrivacyModeState, PRIVACY_MODE_IMPL};
use hbb_common::{anyhow::anyhow, ResultType};
use scrap::{Display, Frame, PixelBuffer, Pixfmt, TraitCapturer};
use std::{ffi::c_void, io, ptr::NonNull, time::Duration};

extern "C" {
    fn OBFSetPrivacyOwner(
        owner: i32,
        logo: *const u8,
        length: usize,
        lost: extern "C" fn(i32),
    ) -> bool;
    fn OBFPrivacyActive() -> bool;
    fn OBFNewPrivacyStream(display: u32, width: usize, height: usize) -> *mut c_void;
    fn OBFReadPrivacyFrame(stream: *mut c_void, bytes: *mut u8, length: usize) -> i32;
    fn OBFClosePrivacyStream(stream: *mut c_void);
}

pub(super) fn set_owner(owner: i32) -> bool {
    const MARK: &[u8] = include_bytes!("../openbitfun-mark.png");
    unsafe { OBFSetPrivacyOwner(owner, MARK.as_ptr(), MARK.len(), lost) }
}

// The main queue must never wait for the Rust lock while a toggle holds it
// and waits for AppKit. The native side calls this on a background queue.
extern "C" fn lost(owner: i32) {
    let mut guard = super::super::PRIVACY_MODE.lock().unwrap();
    if let Some(mode) = guard.as_mut() {
        if mode.pre_conn_id() == owner && !unsafe { OBFPrivacyActive() } {
            mode.clear();
            super::super::notify_openbitfun_owner(
                owner,
                PrivacyModeState::OffUnknown,
                PRIVACY_MODE_IMPL,
            );
        }
    }
}

struct PrivacyStream {
    handle: NonNull<c_void>,
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

pub(crate) fn capturer(display: &Display) -> ResultType<Option<Box<dyn TraitCapturer>>> {
    if !unsafe { OBFPrivacyActive() } {
        return Ok(None);
    }
    let (width, height) = (display.width(), display.height());
    let size = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| anyhow!("Invalid privacy capture dimensions"))?;
    let id = display.name().parse()?;
    let Some(handle) = NonNull::new(unsafe { OBFNewPrivacyStream(id, width, height) }) else {
        return Ok(None);
    };
    Ok(Some(Box::new(PrivacyStream {
        handle,
        width,
        height,
        pixels: vec![0; size],
    })))
}

impl TraitCapturer for PrivacyStream {
    fn frame(&mut self, _timeout: Duration) -> io::Result<Frame<'_>> {
        let result = unsafe {
            OBFReadPrivacyFrame(
                self.handle.as_ptr(),
                self.pixels.as_mut_ptr(),
                self.pixels.len(),
            )
        };
        match result {
            1 => Ok(Frame::PixelBuffer(PixelBuffer::new(
                &self.pixels,
                Pixfmt::BGRA,
                self.width,
                self.height,
            ))),
            0 => Err(io::ErrorKind::WouldBlock.into()),
            _ => Err(io::Error::other("Privacy screen capture stopped")),
        }
    }
}

impl Drop for PrivacyStream {
    fn drop(&mut self) {
        unsafe { OBFClosePrivacyStream(self.handle.as_ptr()) }
    }
}
