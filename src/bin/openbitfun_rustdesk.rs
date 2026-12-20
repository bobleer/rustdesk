//! Standalone AGPL-3.0 sidecar binary built from our RustDesk fork for OpenBitFun.
//!
//! Runs as an isolated external process communicating strictly over stdin/stdout
//! NDJSON and loopback TCP so OpenBitFun (MIT) links zero RustDesk code.

fn main() {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        if let Err(err) = librustdesk::openbitfun_bridge::run_cli() {
            eprintln!("openbitfun-rustdesk: {err}");
            std::process::exit(1);
        }
    }
}
