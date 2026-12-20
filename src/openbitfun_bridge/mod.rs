//! Isolated OpenBitFun sidecar entrypoint backed 100% by RustDesk's real
//! `server` and `client::Session` engines.

pub mod host;
pub mod probe;
pub mod protocol;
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
    match args.first().map(String::as_str) {
        Some("--version") => {
            println!("openbitfun-rustdesk {} ({})", crate::VERSION, ENGINE_NAME);
            return Ok(());
        }
        Some("--probe") => {
            let result = probe::run_probe(false, false);
            println!("{}", serde_json::to_string(&result)?);
            return Ok(());
        }
        Some("--request-screen") => {
            let result = probe::run_probe(true, false);
            println!("{}", serde_json::to_string(&result)?);
            return Ok(());
        }
        Some("--request-input") => {
            let result = probe::run_probe(false, true);
            println!("{}", serde_json::to_string(&result)?);
            return Ok(());
        }
        Some("--viewer") => return run_viewer_mode(),
        _ => {}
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

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(host::run_host(start, shutdown_rx))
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
