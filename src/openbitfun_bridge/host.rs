//! Controlled-host runner backed 100% by RustDesk's real `server::new()`
//! and `server::create_tcp_connection()`.
//!
//! Zero public rendezvous/relay servers are contacted. All configuration lives
//! in an isolated ephemeral directory (`RUSTDESK_CONFIG_DIR`) cleaned up on exit.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hbb_common::{
    anyhow::{anyhow, Result},
    bytes::BytesMut,
    config::Config,
    log,
    tokio::{
        self,
        net::{TcpListener, UdpSocket},
        sync::{mpsc, watch},
    },
};
use kcp_sys::packet_def::{KcpPacket, KcpPacketHeader};

use crate::kcp_stream::{KcpStream, OPENBITFUN_KCP_MTU};
use crate::openbitfun_bridge::{
    emit_event,
    probe::{run_probe, supported_codecs},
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
    Config::set_option(
        base::config::keys::OPTION_ENABLE_PRIVACY_MODE.to_owned(),
        if view_only { "N" } else { "Y" }.to_owned(),
    );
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
    // Run permission + hardware codec probe first using the persistent `openbitfun-rd-host`
    // `_hwcodec.toml` cache, before switching APP_NAME to the isolated ephemeral session dir.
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

    let config_dir = init_isolated_config("host", Some(&start.token), start.view_only)?;
    let _cleanup = TempDirGuard(config_dir);

    // A LocalSystem host hands files, clipboard and terminals to the signed-in
    // user. Without that process it must not serve the session as SYSTEM.
    #[cfg(windows)]
    if let Err(err) = crate::openbitfun_bridge::user_agent::activate(start.view_only) {
        emit_event(&Event::Error {
            code: "user_agent_unavailable".into(),
        });
        return Err(err);
    }

    if start.max_width == 0 && start.max_height == 0 {
        std::env::set_var("OPENBITFUN_RUSTDESK_AUTO_1080P", "1");
    } else {
        std::env::remove_var("OPENBITFUN_RUSTDESK_AUTO_1080P");
    }

    // Start RustDesk's real stuck-key watchdog and server registry.
    crate::common::set_server_running(true);
    crate::server::input_service::fix_key_down_timeout_loop();
    let server = crate::server::new();

    // Bind loopback TCP listener (used by mobile/browser WebView bridge and local tests).
    let rd_listener = TcpListener::bind("127.0.0.1:0").await?;
    let rd_port = rd_listener.local_addr()?.port();
    log::info!("openbitfun-rustdesk host TCP listening on 127.0.0.1:{rd_port}");

    // Bind loopback UDP listener for RustDesk native KCP connections over OpenBitFun Link UDP.
    let rd_udp = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let rd_udp_port = rd_udp.local_addr()?.port();
    log::info!("openbitfun-rustdesk host KCP UDP listening on 127.0.0.1:{rd_udp_port}");

    let server_for_tcp = server.clone();
    let mut rd_tcp_shutdown = shutdown.clone();
    let rd_tcp_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = rd_tcp_shutdown.changed() => {
                    if *rd_tcp_shutdown.borrow() {
                        break;
                    }
                }
                accepted = rd_listener.accept() => {
                    let Ok((stream, addr)) = accepted else { break };
                    let _ = stream.set_nodelay(true);
                    let local_addr = stream
                        .local_addr()
                        .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], rd_port)));
                    let srv = server_for_tcp.clone();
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
                            log::debug!("rustdesk host TCP connection ended: {err}");
                        }
                    });
                }
            }
        }
    });

    let server_for_kcp = server.clone();
    let mut rd_kcp_shutdown = shutdown.clone();
    let rd_kcp_task = tokio::spawn(async move {
        let sessions: Arc<Mutex<HashMap<(SocketAddr, u32), mpsc::Sender<KcpPacket>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let mut buf = vec![0u8; 2048];
        loop {
            let received = tokio::select! {
                biased;
                _ = rd_kcp_shutdown.changed() => {
                    if *rd_kcp_shutdown.borrow() {
                        break;
                    }
                    continue;
                }
                res = rd_udp.recv_from(&mut buf) => res,
            };
            let (size, peer_addr) = match received {
                Ok(v) => v,
                Err(err) => {
                    // On Windows, ICMP Port Unreachable for any closed loopback peer
                    // (e.g. after closing a file-transfer sub-window or reconnecting)
                    // surfaces as WSAECONNRESET (10054) on the shared UDP listener.
                    // Never exit the demux loop on transient datagram errors.
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::Interrupted
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                    ) {
                        log::debug!("openbitfun-rustdesk KCP UDP transient recv error: {err}");
                        continue;
                    }
                    log::warn!("openbitfun-rustdesk KCP UDP recv error: {err}");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                }
            };
            if size < std::mem::size_of::<KcpPacketHeader>() {
                continue;
            }
            let raw = BytesMut::from(&buf[..size]);
            let pkt: KcpPacket = raw.clone().into();
            // RustDesk's `KcpStream::connect` sets `src_session_id = 0` and assigns a
            // random 32-bit `conv` per connection; key by `(peer_addr, conv)` so
            // reconnects or concurrent streams reusing a loopback port never collide.
            let key = (peer_addr, pkt.header().conv());
            let is_syn = pkt.header().is_syn();

            let existing = sessions.lock().ok().and_then(|map| map.get(&key).cloned());
            if let Some(tx) = existing {
                match tx.try_send(pkt) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => continue,
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        if let Ok(mut map) = sessions.lock() {
                            map.remove(&key);
                        }
                    }
                }
            }

            if !is_syn {
                if let Some(reset) = reset_unknown_connection(&raw) {
                    let _ = rd_udp.send_to(&reset.inner(), peer_addr).await;
                }
                continue;
            }

            // Prune closed channels and cap concurrent unauthenticated/active KCP sessions on loopback.
            if let Ok(mut map) = sessions.lock() {
                map.retain(|_, tx| !tx.is_closed());
                if map.len() >= 16 {
                    log::warn!("openbitfun-rustdesk KCP session limit reached; ignoring SYN from {peer_addr}");
                    continue;
                }
            }

            match KcpStream::prepare_demuxed_accept(
                rd_udp.clone(),
                peer_addr,
                raw,
                Some(OPENBITFUN_KCP_MTU),
            )
            .await
            {
                Ok((tx, pending)) => {
                    if let Ok(mut map) = sessions.lock() {
                        map.insert(key, tx);
                    }
                    let srv = server_for_kcp.clone();
                    let sessions_bg = Arc::clone(&sessions);
                    tokio::spawn(async move {
                        match pending.finish(Duration::from_secs(12)).await {
                            Ok((_kcp_guard, stream)) => {
                                let meta = crate::server::ConnectionMeta {
                                    is_kcp: true,
                                    ..Default::default()
                                };
                                if let Err(err) = crate::server::create_tcp_connection(
                                    srv,
                                    stream,
                                    peer_addr,
                                    false,
                                    meta,
                                )
                                .await
                                {
                                    log::debug!("rustdesk host KCP connection ended: {err}");
                                }
                            }
                            Err(err) => {
                                log::debug!("rustdesk host KCP accept from {peer_addr} failed: {err}");
                            }
                        }
                        if let Ok(mut map) = sessions_bg.lock() {
                            map.remove(&key);
                        }
                    });
                }
                Err(err) => {
                    log::debug!("Failed to prepare demuxed KCP accept from {peer_addr}: {err}");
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
        rustdesk_udp_port: Some(rd_udp_port),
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
    rd_tcp_task.abort();
    rd_kcp_task.abort();
    // Always restore any auto-switched or user-changed display resolution before exiting.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    crate::server::display_service::restore_resolutions();
    // Release any held keys on the host cleanly before process exit.
    crate::server::input_service::fix_key_down_timeout(true);
    let _ = Arc::strong_count(&server);
    Ok(())
}

/// Answer to a packet of a connection this host does not have.
///
/// OpenBitFun's service replaces the host when Windows moves the user to another
/// session. The reset lets the viewer reconnect at once instead of waiting until it
/// takes the silent connection for lost.
pub(crate) fn reset_unknown_connection(datagram: &[u8]) -> Option<KcpPacket> {
    if datagram.len() < std::mem::size_of::<KcpPacketHeader>() {
        return None;
    }
    let received: KcpPacket = BytesMut::from(datagram).into();
    let header = received.header();
    if header.is_syn() || header.is_rst() {
        return None;
    }
    let mut reset = KcpPacket::new(0);
    reset
        .mut_header()
        .set_conv(header.conv())
        .set_src_session_id(header.src_session_id())
        .set_dst_session_id(header.dst_session_id())
        .set_rst(true);
    Some(reset)
}

pub struct TempDirGuard(pub std::path::PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
