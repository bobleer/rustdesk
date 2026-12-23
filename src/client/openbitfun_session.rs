//! Defaults and overrides of the native OpenBitFun desktop session (`openbitfun-rd`).
//!
//! OpenBitFun passes explicit user settings through the environment. Stock RustDesk
//! sessions and the host-rendered web viewer never set `OPENBITFUN_RUSTDESK_SESSION`
//! and keep RustDesk's own defaults.

use base::message_proto::supported_decoding::PreferCodec;
use hbb_common::config::{keys, PeerConfig};

/// RustDesk's frame rate for every image quality preset.
pub const STOCK_FPS: i32 = 30;
const DEFAULT_FPS: i32 = 60;

/// `true` in the native session window OpenBitFun opened.
pub fn is_active() -> bool {
    std::env::var("OPENBITFUN_RUSTDESK_SESSION").ok().as_deref() == Some("1")
}

fn var(name: &str) -> Option<String> {
    if !is_active() {
        return None;
    }
    Some(
        std::env::var(name)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase(),
    )
}

/// `hardware_encoder` is `None` until the peer reported its encoders.
pub fn preset_fps(hardware_encoder: Option<bool>) -> i32 {
    resolve_fps(var("OPENBITFUN_RUSTDESK_FPS"), hardware_encoder)
}

fn resolve_fps(requested: Option<String>, hardware_encoder: Option<bool>) -> i32 {
    let Some(requested) = requested else {
        return STOCK_FPS;
    };
    match requested.parse::<i32>() {
        Ok(fps) if fps > 0 => fps.clamp(5, 120),
        // Software encoders cannot be assumed to keep up with 60 fps.
        _ if hardware_encoder == Some(false) => STOCK_FPS,
        _ => DEFAULT_FPS,
    }
}

/// Settings the user chose in OpenBitFun. They apply to this session only and never reach
/// the stored peer preferences; changing one inside the window drops its override.
#[derive(Debug, Default, PartialEq)]
pub struct SessionOverrides {
    pub image_quality: Option<String>,
    pub codec: Option<String>,
}

impl SessionOverrides {
    pub fn from_env() -> Self {
        Self::parse(
            var("OPENBITFUN_RUSTDESK_IMAGE_QUALITY"),
            var("OPENBITFUN_RUSTDESK_CODEC"),
        )
    }

    fn parse(image_quality: Option<String>, codec: Option<String>) -> Self {
        Self {
            image_quality: image_quality
                .filter(|quality| matches!(quality.as_str(), "best" | "balanced" | "low")),
            codec: codec.and_then(|codec| match codec.as_str() {
                "h264" | "av1" | "vp8" | "vp9" => Some(codec),
                "hevc" | "h265" => Some("h265".to_owned()),
                _ => None,
            }),
        }
    }

    pub fn apply(&self, config: &mut PeerConfig) {
        if let Some(quality) = &self.image_quality {
            config.image_quality = quality.clone();
        }
        if let Some(codec) = &self.codec {
            config
                .options
                .insert(keys::OPTION_CODEC_PREFERENCE.to_owned(), codec.clone());
        }
    }

    pub fn prefer_codec(&self) -> Option<PreferCodec> {
        match self.codec.as_deref()? {
            "h264" => Some(PreferCodec::H264),
            "h265" => Some(PreferCodec::H265),
            "av1" => Some(PreferCodec::AV1),
            "vp8" => Some(PreferCodec::VP8),
            "vp9" => Some(PreferCodec::VP9),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_rate_defaults_follow_the_session_kind_and_the_peer_encoder() {
        let native = |fps: &str| Some(fps.to_owned());
        assert_eq!(resolve_fps(None, Some(true)), 30);
        assert_eq!(resolve_fps(native(""), None), 60);
        assert_eq!(resolve_fps(native("0"), Some(true)), 60);
        assert_eq!(resolve_fps(native(""), Some(false)), 30);
        assert_eq!(resolve_fps(native("60"), Some(false)), 60);
        assert_eq!(resolve_fps(native("500"), None), 120);
        assert_eq!(resolve_fps(native("junk"), None), 60);
    }

    #[test]
    fn only_explicit_known_settings_override_peer_preferences() {
        let some = |v: &str| Some(v.to_owned());
        assert_eq!(SessionOverrides::parse(None, None), Default::default());
        assert_eq!(
            SessionOverrides::parse(some(""), some("bogus")),
            Default::default()
        );
        let mut config = PeerConfig {
            image_quality: "custom".to_owned(),
            ..Default::default()
        };
        SessionOverrides::default().apply(&mut config);
        assert_eq!(config.image_quality, "custom");

        let overrides = SessionOverrides::parse(some("best"), some("hevc"));
        overrides.apply(&mut config);
        assert_eq!(config.image_quality, "best");
        assert_eq!(config.options[keys::OPTION_CODEC_PREFERENCE], "h265");
        assert_eq!(overrides.prefer_codec(), Some(PreferCodec::H265));
    }
}
