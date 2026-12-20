//! Controlled-host runner backed 100% by RustDesk's real `server::new()`
//! and `server::create_tcp_connection()`.
//!
//! Zero public rendezvous/relay servers are contacted. All configuration lives
//! in an isolated ephemeral directory (`RUSTDESK_CONFIG_DIR`) cleaned up on exit.

use std::net::SocketAddr;
use std::sync::Arc;

use hbb_common::{
    anyhow::{anyhow, Result},
    config::Config,
    log,
    tokio::{self, net::TcpListener, sync::watch},
};

use crate::openbitfun_bridge::{
    emit_event,
    probe::{hardware_inventory, run_probe, supported_codecs},
    protocol::{Event, Start, ViewerStart, ENGINE_NAME, PROTOCOL},
    viewer_bridge,
};

/// Configure an isolated ephemeral RustDesk runtime config for one session.
pub fn init_isolated_config(role: &str, password: Option<&str>, view_only: bool) -> Result<std::path::PathBuf> {
    let app_name = format!(
        "openbitfun-rd-{role}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    if let Ok(mut name) = hbb_common::config::APP_NAME.write() {
        *name = app_name;
    }
    let dir = Config::path("");
    std::fs::create_dir_all(&dir)?;
    std::env::set_var("OPENBITFUN_RUSTDESK_NO_CM", "1");

    Config::set_option("direct-server".to_string(), "Y".to_string());
    Config::set_option(
        "verification-method".to_string(),
        "use-permanent-password".to_string(),
    );
    Config::set_option("approve-mode".to_string(), "password".to_string());
    // Disable public rendezvous / relay traffic completely; OpenBitFun Link owns transport.
    Config::set_option("custom-rendezvous-server".to_string(), "127.0.0.1".to_string());
    Config::set_option("enable-lan-discovery".to_string(), "N".to_string());
    Config::set_option("enable-record-session".to_string(), "N".to_string());
    Config::set_option("enable-file-transfer".to_string(), if view_only { "N" } else { "Y" }.to_string());
    Config::set_option("enable-clipboard".to_string(), if view_only { "N" } else { "Y" }.to_string());
    Config::set_option("enable-keyboard".to_string(), if view_only { "N" } else { "Y" }.to_string());
    Config::set_option("enable-audio".to_string(), "Y".to_string());
    Config::set_option("enable-abr".to_string(), "Y".to_string());
    Config::set_option("enable-hwcodec".to_string(), "Y".to_string());
    Config::set_option("allow-hide-cm".to_string(), "Y".to_string());

    if let Some(pwd) = password {
        Config::set_permanent_password(pwd);
    }

    Ok(dir)
}

pub async fn run_host(start: Start, mut shutdown: watch::Receiver<bool>) -> Result<()> {
    let config_dir = init_isolated_config("host", Some(&start.token), start.view_only)?;
    let _cleanup = TempDirGuard(config_dir);

    let probe = run_probe(false, false);
    if !probe.screen && !probe.portal {
        emit_event(&Event::Error {
            code: "screen_recording_required".into(),
        });
        return Err(anyhow!("screen_recording_required"));
    }
    if !probe.input && !start.view_only && !probe.portal {
        emit_event(&Event::Error {
            code: "input_permission_required".into(),
        });
        return Err(anyhow!("input_permission_required"));
    }

    // Apply initial adaptive resolution ceiling on RustDesk's real VideoQoS.
    if start.max_width >= 640 && start.max_height >= 360 {
        if let Ok(mut qos) = crate::server::video_service::VIDEO_QOS.lock() {
            qos.set_max_resolution(start.max_width as usize, start.max_height as usize);
        }
    }

    // Warm hardware codec inventory so RustDesk's real video_service sees VideoToolbox/NVENC/QSV/AMF/VAAPI.
    let _ = hardware_inventory();
    #[cfg(feature = "hwcodec")]
    {
        std::thread::spawn(|| {
            scrap::hwcodec::check_available_hwcodec();
        });
    }

    // Start RustDesk's real stuck-key watchdog and server registry.
    crate::common::set_server_running(true);
    crate::server::input_service::fix_key_down_timeout_loop();
    let server = crate::server::new();

    // Bind loopback TCP listener for real RustDesk protocol connections.
    let rd_listener = TcpListener::bind("127.0.0.1:0").await?;
    let rd_port = rd_listener.local_addr()?.port();
    log::info!("openbitfun-rustdesk host listening on 127.0.0.1:{rd_port}");

    let server_for_accept = server.clone();
    let mut rd_shutdown = shutdown.clone();
    let rd_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = rd_shutdown.changed() => {
                    if *rd_shutdown.borrow() {
                        break;
                    }
                }
                accepted = rd_listener.accept() => {
                    let Ok((stream, addr)) = accepted else { break };
                    let _ = stream.set_nodelay(true);
                    let local_addr = stream
                        .local_addr()
                        .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], rd_port)));
                    let srv = server_for_accept.clone();
                    tokio::spawn(async move {
                        let wrapped = hbb_common::Stream::from(stream, local_addr);
                        // Direct loopback connection (OpenBitFun Link encrypts the inter-device tunnel).
                        let meta = crate::server::ConnectionMeta::default();
                        if let Err(err) = crate::server::create_tcp_connection(
                            srv,
                            wrapped,
                            addr,
                            false,
                            meta,
                        )
                        .await
                        {
                            log::debug!("rustdesk host connection ended: {err}");
                        }
                    });
                }
            }
        }
    });

    // Optional built-in RustDesk Web Viewer bridge (used by mobile / browser controllers).
    let (primary_port, bridge_handle) = if start.host_viewer {
        let viewer_cfg = ViewerStart {
            protocol: PROTOCOL,
            target_port: rd_port,
            password: start.token.clone(),
            token: start.token.clone(),
            max_width: start.max_width,
            max_height: start.max_height,
            fps: start.fps,
            bitrate_kbps: start.bitrate_kbps,
            preferred_codec: start.preferred_codec.clone(),
            audio: start.audio,
            clipboard: !start.view_only,
            view_only: start.view_only,
            swap_cmd_ctrl: start.swap_cmd_ctrl,
        };
        let (web_port, handle) =
            viewer_bridge::spawn_viewer_bridge(viewer_cfg, true, shutdown.clone()).await?;
        (web_port, Some(handle))
    } else {
        (rd_port, None)
    };

    let codecs: Vec<String> = supported_codecs()
        .into_iter()
        .map(|c| c.as_str().to_string())
        .collect();

    emit_event(&Event::Ready {
        port: primary_port,
        rustdesk_port: Some(rd_port),
        protocol: PROTOCOL,
        input: probe.input,
        hevc: probe.hevc,
        engine: Some(ENGINE_NAME.to_string()),
        codecs,
    });

    // Wait until parent closes stdin or signals shutdown.
    while !*shutdown.borrow() {
        if shutdown.changed().await.is_err() {
            break;
        }
    }

    if let Some(handle) = bridge_handle {
        let _ = handle.await;
    }
    rd_task.abort();
    // Release any held keys on the host cleanly before process exit.
    crate::server::input_service::fix_key_down_timeout(true);
    let _ = Arc::strong_count(&server);
    Ok(())
}

pub struct TempDirGuard(pub std::path::PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
