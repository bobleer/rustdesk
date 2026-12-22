//! OpenBitFun private pipe protocol for the isolated RustDesk sidecar.
//!
//! All remote desktop logic (capture, encoding, VideoQoS, input, shortcuts,
//! clipboard, file transfer, audio) runs inside RustDesk's real `server` and
//! `client::Session`. This file defines only the small stdin/stdout bootstrap
//! messages exchanged with OpenBitFun and the binary media framing for the
//! loopback WebView bridge.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const PROTOCOL: u8 = 2;
pub const ENGINE_NAME: &str = "rustdesk";
pub const TOKEN_LEN: usize = 64;

/// Binary Server -> WebView packet kinds.
pub const PKT_VIDEO: u8 = 0x01;
pub const PKT_AUDIO_OPUS: u8 = 0x02;

/// Binary WebView -> Bridge packet kinds.
pub const PKT_KEYFRAME_REQ: u8 = 0x04;
pub const PKT_FRAME_ACK: u8 = 0x08;

pub const VIDEO_HEADER_LEN: usize = 20;
pub const AUDIO_HEADER_LEN: usize = 16;

pub const VIDEO_FLAG_KEYFRAME: u8 = 1 << 0;
pub const VIDEO_FLAG_HARDWARE: u8 = 1 << 1;
pub const VIDEO_FLAG_I444: u8 = 1 << 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodecKind {
    H264,
    Hevc,
    Vp9,
    Vp8,
    Av1,
    Jpeg,
}

impl CodecKind {
    pub fn wire_id(self) -> u8 {
        match self {
            Self::H264 => 0,
            Self::Hevc => 1,
            Self::Vp9 => 2,
            Self::Vp8 => 3,
            Self::Av1 => 4,
            Self::Jpeg => 5,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Vp9 => "vp9",
            Self::Vp8 => "vp8",
            Self::Av1 => "av1",
            Self::Jpeg => "jpeg",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "h264" | "avc" => Some(Self::H264),
            "hevc" | "h265" => Some(Self::Hevc),
            "vp9" => Some(Self::Vp9),
            "vp8" => Some(Self::Vp8),
            "av1" => Some(Self::Av1),
            "jpeg" | "mjpeg" => Some(Self::Jpeg),
            _ => None,
        }
    }

    pub fn from_scrap(fmt: scrap::CodecFormat) -> Self {
        match fmt {
            scrap::CodecFormat::H264 => Self::H264,
            scrap::CodecFormat::H265 => Self::Hevc,
            scrap::CodecFormat::VP9 => Self::Vp9,
            scrap::CodecFormat::VP8 => Self::Vp8,
            scrap::CodecFormat::AV1 => Self::Av1,
            scrap::CodecFormat::Unknown => Self::Vp9,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Probe {
    pub protocol: u8,
    pub input: bool,
    pub screen: bool,
    pub portal: bool,
    pub hevc: bool,
    #[serde(default)]
    pub engine: String,
    #[serde(default)]
    pub codecs: Vec<String>,
    #[serde(default)]
    pub hardware_codecs: Vec<String>,
}

/// Bootstrap JSON delivered on stdin for `--host` mode.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Start {
    pub protocol: u8,
    pub token: String,
    #[serde(default)]
    pub viewer_dir: PathBuf,
    #[serde(default)]
    pub display_id: Option<u32>,
    #[serde(default = "default_max_width")]
    pub max_width: u32,
    #[serde(default = "default_max_height")]
    pub max_height: u32,
    #[serde(default = "default_fps")]
    pub fps: u32,
    #[serde(default = "default_bitrate_kbps")]
    pub bitrate_kbps: u32,
    #[serde(default)]
    pub prefer_hevc: bool,
    #[serde(default)]
    pub preferred_codec: Option<String>,
    #[serde(default)]
    pub chroma_444: bool,
    #[serde(default)]
    pub audio: bool,
    #[serde(default)]
    pub view_only: bool,
    #[serde(default)]
    pub swap_cmd_ctrl: bool,
    /// When `true`, the host sidecar also serves the RustDesk Web Viewer directly
    /// (used for mobile / browser controllers that cannot run a local viewer binary).
    #[serde(default = "default_true")]
    pub host_viewer: bool,
}

/// Bootstrap JSON delivered on stdin for `--viewer` mode (Desktop controller).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewerStart {
    pub protocol: u8,
    /// Loopback TCP port tunneled over OpenBitFun Link to the controlled host's RustDesk server.
    pub target_port: u16,
    /// One-time session password authenticating to the host's RustDesk server.
    pub password: String,
    /// 64-hex token protecting the local loopback WebView HTTP+WS server.
    pub token: String,
    #[serde(default = "default_max_width")]
    pub max_width: u32,
    #[serde(default = "default_max_height")]
    pub max_height: u32,
    #[serde(default = "default_fps")]
    pub fps: u32,
    #[serde(default = "default_bitrate_kbps")]
    pub bitrate_kbps: u32,
    #[serde(default)]
    pub preferred_codec: Option<String>,
    #[serde(default = "default_true")]
    pub audio: bool,
    #[serde(default = "default_true")]
    pub clipboard: bool,
    #[serde(default)]
    pub view_only: bool,
    #[serde(default)]
    pub swap_cmd_ctrl: bool,
}

fn default_max_width() -> u32 {
    0
}
fn default_max_height() -> u32 {
    0
}
fn default_fps() -> u32 {
    0
}
fn default_bitrate_kbps() -> u32 {
    0
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct DisplayInfo {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub scale: f32,
    pub primary: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Telemetry {
    pub fps: f32,
    pub bitrate_kbps: u32,
    pub target_kbps: u32,
    pub rtt_ms: u32,
    pub width: u32,
    pub height: u32,
    pub encode_ms: f32,
    pub decode_ms: f32,
    pub frames_encoded: u64,
    pub frames_presented: u64,
    pub frames_dropped: u64,
    pub codec: String,
    pub hardware_encoder: bool,
    pub audio: bool,
}

/// NDJSON events written to stdout for the parent OpenBitFun supervisor.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Event {
    Ready {
        /// Loopback HTTP+WS viewer port (or raw RustDesk port if `host_viewer == false`).
        port: u16,
        /// Direct RustDesk protocol TCP port on loopback (for legacy/WebView bridge).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rustdesk_port: Option<u16>,
        /// Direct RustDesk protocol KCP-over-UDP port on loopback (for Link UDP desktop tunneling).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rustdesk_udp_port: Option<u16>,
        protocol: u8,
        input: bool,
        hevc: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        codecs: Vec<String>,
    },
    Layout {
        active: u32,
        displays: Vec<DisplayInfo>,
    },
    Stats {
        stats: Telemetry,
    },
    Detached,
    /// For the OpenBitFun service that started a Windows host as LocalSystem: press
    /// Ctrl+Alt+Delete. The service handles it and does not pass it on.
    SecureAttention,
    Error {
        code: String,
    },
}

pub fn pack_video_frame(
    codec: CodecKind,
    keyframe: bool,
    hardware: bool,
    i444: bool,
    frame_id: u32,
    width: u16,
    height: u16,
    capture_us: u64,
    payload: &[u8],
) -> Vec<u8> {
    let mut flags = 0u8;
    if keyframe {
        flags |= VIDEO_FLAG_KEYFRAME;
    }
    if hardware {
        flags |= VIDEO_FLAG_HARDWARE;
    }
    if i444 {
        flags |= VIDEO_FLAG_I444;
    }
    let mut out = Vec::with_capacity(VIDEO_HEADER_LEN + payload.len());
    out.push(PKT_VIDEO);
    out.push(codec.wire_id());
    out.push(flags);
    out.push(0);
    out.extend_from_slice(&frame_id.to_le_bytes());
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&capture_us.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn pack_audio_opus(
    channels: u8,
    sample_rate_khz: u16,
    seq: u32,
    capture_us: u64,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(AUDIO_HEADER_LEN + payload.len());
    out.push(PKT_AUDIO_OPUS);
    out.push(channels);
    out.extend_from_slice(&sample_rate_khz.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&capture_us.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn parse_frame_ack(bytes: &[u8]) -> Option<(u32, f32)> {
    if bytes.len() < 8 || bytes[0] != PKT_FRAME_ACK {
        return None;
    }
    let tenths_ms = u16::from_le_bytes([bytes[2], bytes[3]]);
    let frame_id = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    Some((frame_id, (tenths_ms as f32) * 0.1))
}

pub fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn is_valid_token(token: &str) -> bool {
    token.len() == TOKEN_LEN && token.bytes().all(|c| c.is_ascii_hexdigit())
}
