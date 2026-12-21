//! Passive OS permission and cross-platform codec probe.
//!
//! `--probe` MUST remain non-interactive: it never triggers macOS TCC prompts
//! or Wayland portal dialogs. `--request-screen` and `--request-input` are
//! invoked solely by the user from local Device Settings on macOS.

use crate::openbitfun_bridge::protocol::{CodecKind, Probe, ENGINE_NAME, PROTOCOL};
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct HardwareEncoderInventory {
    pub hevc_name: Option<String>,
    pub h264_name: Option<String>,
}

static HW_INVENTORY: OnceLock<HardwareEncoderInventory> = OnceLock::new();

/// Persistent app namespace storing only the host hardware-codec cache (`_hwcodec.toml`),
/// isolated from standalone RustDesk installs and free of session credentials.
const HOST_CACHE_APP_NAME: &str = "openbitfun-rd-host";

pub fn hardware_inventory() -> &'static HardwareEncoderInventory {
    HW_INVENTORY.get_or_init(detect_hardware_encoders)
}

/// Ensures the persistent host `_hwcodec.toml` namespace is selected before warming the
/// hardware codec inventory. Must be called before `init_isolated_config` switches to an
/// ephemeral per-session directory so subsequent launches reuse the cached GPU inventory
/// instead of repeating the ~2s cold encoder/decoder probe.
pub fn warm_hardware_inventory_with_cache() -> &'static HardwareEncoderInventory {
    if let Some(hw) = HW_INVENTORY.get() {
        return hw;
    }
    let prev = hbb_common::config::APP_NAME
        .read()
        .ok()
        .map(|n| n.clone());
    if let Ok(mut name) = hbb_common::config::APP_NAME.write() {
        *name = HOST_CACHE_APP_NAME.to_string();
    }
    let dir = hbb_common::config::Config::path("");
    let _ = std::fs::create_dir_all(&dir);
    let hw = hardware_inventory();
    if let Some(prev) = prev {
        if let Ok(mut name) = hbb_common::config::APP_NAME.write() {
            *name = prev;
        }
    }
    hw
}

#[cfg(feature = "hwcodec")]
fn detect_hardware_encoders() -> HardwareEncoderInventory {
    use scrap::hwcodec::{check_available_hwcodec, HwCodecConfig, HwRamEncoder};
    use scrap::CodecFormat;

    if HwCodecConfig::try_load_cached().is_none() {
        let raw = check_available_hwcodec();
        if !raw.is_empty() {
            HwCodecConfig::set(raw);
        }
    }
    let hevc_name = HwRamEncoder::try_get(CodecFormat::H265).map(|c| c.name);
    let h264_name = HwRamEncoder::try_get(CodecFormat::H264).map(|c| c.name);
    HardwareEncoderInventory {
        hevc_name,
        h264_name,
    }
}

#[cfg(not(feature = "hwcodec"))]
fn detect_hardware_encoders() -> HardwareEncoderInventory {
    HardwareEncoderInventory {
        hevc_name: None,
        h264_name: None,
    }
}

/// Ordered list of all codecs this host can encode (hardware first, then
/// universal cross-platform software VP9/VP8/AV1/JPEG).
pub fn supported_codecs() -> Vec<CodecKind> {
    let hw = hardware_inventory();
    let mut list = Vec::with_capacity(6);
    if hw.hevc_name.is_some() {
        list.push(CodecKind::Hevc);
    }
    if hw.h264_name.is_some() {
        list.push(CodecKind::H264);
    }
    // Always available across macOS, Windows, and Linux via RustDesk `scrap` (libvpx/libaom) + JPEG.
    list.push(CodecKind::Vp9);
    list.push(CodecKind::Vp8);
    list.push(CodecKind::Av1);
    list.push(CodecKind::Jpeg);
    list
}

pub fn run_probe(request_screen: bool, request_input: bool) -> Probe {
    let (screen, input, portal) = check_permissions(request_screen, request_input);
    let hw = warm_hardware_inventory_with_cache();
    let mut hardware_codecs = Vec::new();
    if hw.hevc_name.is_some() {
        hardware_codecs.push("hevc".to_string());
    }
    if hw.h264_name.is_some() {
        hardware_codecs.push("h264".to_string());
    }
    let codecs = supported_codecs()
        .into_iter()
        .map(|c| c.as_str().to_string())
        .collect();

    Probe {
        protocol: PROTOCOL,
        input,
        screen,
        portal,
        hevc: hw.hevc_name.is_some(),
        engine: ENGINE_NAME.to_string(),
        codecs,
        hardware_codecs,
    }
}

#[cfg(target_os = "macos")]
fn check_permissions(request_screen: bool, request_input: bool) -> (bool, bool, bool) {
    let screen = crate::platform::macos::is_can_screen_recording(request_screen);
    let input = crate::platform::macos::is_process_trusted(request_input);
    (screen, input, false)
}

#[cfg(target_os = "windows")]
fn check_permissions(_request_screen: bool, _request_input: bool) -> (bool, bool, bool) {
    let has_display = scrap::Display::all()
        .map(|d| !d.is_empty())
        .unwrap_or(true);
    (has_display, true, false)
}

#[cfg(target_os = "linux")]
fn check_permissions(_request_screen: bool, _request_input: bool) -> (bool, bool, bool) {
    let is_wayland = !crate::platform::linux::is_x11();
    if is_wayland {
        // Wayland uses xdg-desktop-portal consent when a capture stream attaches.
        return (true, true, true);
    }
    let has_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
        && scrap::Display::all()
            .map(|d| !d.is_empty())
            .unwrap_or(false);
    (has_display, has_display, false)
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn check_permissions(_request_screen: bool, _request_input: bool) -> (bool, bool, bool) {
    (false, false, false)
}
