//! Isolated OpenBitFun sidecar entrypoint backed 100% by RustDesk's real
//! `server` and `client::Session` engines.

pub mod host;
pub mod probe;
pub mod protocol;
pub(crate) mod user_agent;
pub mod viewer_bridge;

#[cfg(test)]
mod tests;

use std::io::{self, BufRead, Write};

use hbb_common::{
    anyhow::{anyhow, Result},
    tokio::{self, sync::watch},
};

use protocol::{Event, Start, ViewerStart, ENGINE_NAME, PROTOCOL};

pub fn emit_event(event: &Event) {
    if let Ok(line) = serde_json::to_string(event) {
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

pub fn run_cli() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has_flag = |flag: &str| args.iter().any(|a| a == flag);
    if has_flag("--version") {
        println!("openbitfun-rustdesk {} ({})", crate::VERSION, ENGINE_NAME);
        return Ok(());
    }
    if has_flag("--probe") || has_flag("--request-screen") || has_flag("--request-input") {
        let result = probe::run_probe(has_flag("--request-screen"), has_flag("--request-input"));
        println!("{}", serde_json::to_string(&result)?);
        return Ok(());
    }
    if has_flag("--viewer") {
        return run_viewer_mode();
    }
    if has_flag(user_agent::AGENT_FLAG) {
        return user_agent::run(&args);
    }
    // ConPTY cannot be created across users, so a SYSTEM host starts this
    // executable once more with the signed-in user's token for each terminal.
    #[cfg(windows)]
    if args.first().is_some_and(|arg| arg == "--terminal-helper") {
        return crate::server::terminal_helper::run_terminal_helper(&args[1..]);
    }
    // Never mistake an unknown mode for a host waiting on stdin.
    if let Some(unknown) = args.iter().find(|arg| *arg != "--host") {
        return Err(anyhow!("unsupported argument: {unknown}"));
    }

    run_host_mode()
}

fn spawn_stdin_eof_watcher(shutdown_tx: watch::Sender<bool>) {
    std::thread::Builder::new()
        .name("openbitfun-rd-stdin".into())
        .spawn(move || {
            let mut line = String::new();
            let stdin = io::stdin();
            let mut lock = stdin.lock();
            loop {
                line.clear();
                match lock.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        let _ = shutdown_tx.send(true);
                        break;
                    }
                    Ok(_) => {}
                }
            }
        })
        .ok();
}

fn run_host_mode() -> Result<()> {
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let start: Start = serde_json::from_str(line.trim())
        .map_err(|e| anyhow!("invalid start bootstrap JSON: {e}"))?;
    if start.protocol != PROTOCOL || !protocol::is_valid_token(&start.token) {
        emit_event(&Event::Error {
            code: "unsupported_protocol".into(),
        });
        return Err(anyhow!("unsupported_protocol"));
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    spawn_stdin_eof_watcher(shutdown_tx);

    #[cfg(target_os = "macos")]
    {
        run_host_with_macos_main_loop(start, shutdown_rx)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        let result = rt.block_on(host::run_host(start, shutdown_rx));
        #[cfg(windows)]
        {
            drop(rt);
            release_host_privacy();
        }
        result
    }
}

// Parent EOF can cancel a connection before its normal cleanup. Drop the
// runtime's connection tasks and locks before stopping the privacy worker.
#[cfg(any(windows, target_os = "macos"))]
fn release_host_privacy() {
    if std::env::var_os("OPENBITFUN_RUSTDESK_NO_CM").is_none() {
        return;
    }
    let Some(owner) = crate::privacy_mode::get_privacy_mode_conn_id() else {
        return;
    };
    if owner != crate::privacy_mode::INVALID_PRIVACY_MODE_CONN_ID {
        if let Some(Err(err)) = crate::privacy_mode::turn_off_privacy(owner, None) {
            hbb_common::log::error!("Failed to restore the display on host shutdown: {err}");
        }
    }
}

/// On macOS, RustDesk's `input_service` dispatches all `handle_mouse` and
/// `handle_key` events onto `dispatch::Queue::main()`, and `get_cursor_data`
/// queries AppKit's `[NSCursor currentSystemCursor]`. Keep the OS main thread
/// pumping `CFRunLoopRun()` (which drains GCD's main queue) with a headless
/// `NSApplicationActivationPolicyProhibited` app while Tokio runs on a worker thread.
#[cfg(target_os = "macos")]
fn run_host_with_macos_main_loop(start: Start, shutdown_rx: watch::Receiver<bool>) -> Result<()> {
    use cocoa::appkit::{NSApp, NSApplication, NSApplicationActivationPolicy};
    use core_foundation::base::TCFType;
    use core_foundation::runloop::{
        kCFRunLoopCommonModes, CFRunLoop, CFRunLoopAddTimer, CFRunLoopRun, CFRunLoopTimer,
    };
    use std::sync::{Arc, Mutex};

    unsafe {
        let app = NSApp();
        app.setActivationPolicy_(
            NSApplicationActivationPolicy::NSApplicationActivationPolicyProhibited,
        );
    }

    // Keep the main CFRunLoop alive even before any timers/sources attach so
    // `CFRunLoopRun()` never exits early while waiting for GCD main-queue work.
    extern "C" fn noop_timer(
        _timer: core_foundation::runloop::CFRunLoopTimerRef,
        _info: *mut std::ffi::c_void,
    ) {
    }
    let keepalive_timer = CFRunLoopTimer::new(
        f64::MAX / 2.0,
        3600.0,
        0,
        0,
        noop_timer,
        std::ptr::null_mut(),
    );
    let main_rl = CFRunLoop::get_main();
    unsafe {
        CFRunLoopAddTimer(
            main_rl.as_concrete_TypeRef(),
            keepalive_timer.as_concrete_TypeRef(),
            kCFRunLoopCommonModes,
        );
    }

    let result_slot: Arc<Mutex<Option<Result<()>>>> = Arc::new(Mutex::new(None));
    let result_for_worker = Arc::clone(&result_slot);
    let worker = std::thread::Builder::new()
        .name("openbitfun-rd-runtime".into())
        .spawn(move || {
            let res = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(Into::into)
                .and_then(|rt| rt.block_on(host::run_host(start, shutdown_rx)));
            // AppKit teardown still needs the main run loop while it runs.
            release_host_privacy();
            if let Ok(mut guard) = result_for_worker.lock() {
                *guard = Some(res);
            }
            CFRunLoop::get_main().stop();
        })?;

    unsafe {
        CFRunLoopRun();
    }
    drop(keepalive_timer);
    let _ = worker.join();
    match result_slot.lock().ok().and_then(|mut g| g.take()) {
        Some(res) => res,
        None => Ok(()),
    }
}

fn run_viewer_mode() -> Result<()> {
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let cfg: ViewerStart = serde_json::from_str(line.trim())
        .map_err(|e| anyhow!("invalid viewer bootstrap JSON: {e}"))?;
    if cfg.protocol != PROTOCOL || !protocol::is_valid_token(&cfg.token) {
        emit_event(&Event::Error {
            code: "unsupported_protocol".into(),
        });
        return Err(anyhow!("unsupported_protocol"));
    }

    let config_dir = host::init_isolated_config("viewer", None, cfg.view_only)?;
    let _cleanup = host::TempDirGuard(config_dir);

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    spawn_stdin_eof_watcher(shutdown_tx);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let (web_port, handle) =
            viewer_bridge::spawn_viewer_bridge(cfg, false, shutdown_rx.clone()).await?;
        emit_event(&Event::Ready {
            port: web_port,
            rustdesk_port: None,
            rustdesk_udp_port: None,
            protocol: PROTOCOL,
            input: true,
            hevc: true,
            engine: Some(ENGINE_NAME.to_string()),
            codecs: probe::supported_codecs()
                .into_iter()
                .map(|c| c.as_str().to_string())
                .collect(),
        });
        while !*shutdown_rx.borrow() {
            if shutdown_rx.changed().await.is_err() {
                break;
            }
        }
        let _ = handle.await;
        Ok(())
    })
}
