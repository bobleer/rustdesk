use base::platform::windows::is_windows_version_or_greater;

pub use super::win_topmost_window::PrivacyModeImpl;

pub(super) const PRIVACY_MODE_IMPL: &str = super::PRIVACY_MODE_IMPL_WIN_EXCLUDE_FROM_CAPTURE;

pub(super) fn is_supported() -> bool {
    // The standalone host does not embed the Flutter runner's supportedOS
    // manifest, so VerifyVersionInfoW can report Windows 8 on Windows 10/11.
    if std::env::var_os("OPENBITFUN_RUSTDESK_NO_CM").is_some() {
        use winreg::{enums::HKEY_LOCAL_MACHINE, RegKey};
        let build = RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
            .and_then(|key| key.get_value::<String, _>("CurrentBuildNumber"));
        if let Some(build) = build.ok().and_then(|s| s.parse::<u32>().ok()) {
            return build >= 19041;
        }
    }
    // https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowdisplayaffinity
    // https://en.wikipedia.org/wiki/Windows_10_version_history
    is_windows_version_or_greater(10, 0, 19041, 0, 0)
}
