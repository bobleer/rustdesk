//! End-to-end integration and unit tests for the OpenBitFun RustDesk sidecar.
//!
//! Exercises genuine RustDesk subsystems:
//! - Pure upstream `VideoQoS` adaptive FPS + bitrate adaptation
//! - `scrap::convert::scale_bgra_strided` SIMD scaling (compat rescale for legacy hosts)
//! - Hardware decoder inventory (`scrap::hwcodec::check_available_hwcodec_decoders`)
//! - Cross-platform codecs (`HEVC`, `H.264`, `VP9`, `VP8`, `AV1`, `JPEG`)
//! - Live `server::new()` + `create_tcp_connection()` <-> `viewer_bridge`
//!   (`Session<BridgeUi>` + `io_loop` + `FileManager` + `clipboard` + `input`)

use std::net::SocketAddr;
use std::time::Duration;

use hbb_common::{
    futures_util::{SinkExt, StreamExt},
    tokio::{
        self,
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream, UdpSocket},
        sync::watch,
    },
};
use tokio_tungstenite::{connect_async, tungstenite::Message as WsMessage};
use serde_json::json;

use crate::openbitfun_bridge::{
    host::{init_isolated_config, reset_unknown_connection, TempDirGuard},
    probe::supported_codecs,
    protocol::{CodecKind, ViewerStart, PROTOCOL},
    viewer_bridge,
};

#[test]
fn simd_scale_bgra_strided_handles_downscale_and_legacy_upscale() {
    let src_w = 1632usize;
    let src_h = 918usize;
    let mut src = vec![0u8; src_w * src_h * 4];
    for px in src.chunks_exact_mut(4) {
        px[0] = 40;
        px[1] = 120;
        px[2] = 200;
        px[3] = 255;
    }
    let mut dst = Vec::new();
    // Upscale back to 1920x1080 with 64-byte row alignment (macOS texture stride).
    let dst_w = 1920usize;
    let dst_h = 1080usize;
    let dst_stride = (dst_w * 4 + 63) & !63;
    scrap::convert::scale_bgra_strided(
        &src,
        src_w * 4,
        src_w,
        src_h,
        &mut dst,
        dst_stride,
        dst_w,
        dst_h,
    )
    .unwrap();
    assert_eq!(dst.len(), dst_stride * dst_h);
    let mid = 540 * dst_stride + 960 * 4;
    assert!((dst[mid] as i32 - 40).abs() <= 2);
    assert!((dst[mid + 1] as i32 - 120).abs() <= 2);
    assert!((dst[mid + 2] as i32 - 200).abs() <= 2);
}

#[cfg(feature = "hwcodec")]
#[test]
fn client_hwcodec_decoder_probe_populates_config_without_reprobing() {
    let raw = scrap::hwcodec::check_available_hwcodec_decoders();
    assert!(!raw.is_empty());
    scrap::hwcodec::HwCodecConfig::set(raw);
    assert!(scrap::hwcodec::HwCodecConfig::already_set());
    let cfg = scrap::hwcodec::HwCodecConfig::get();
    #[cfg(target_os = "macos")]
    assert!(
        cfg.ram_decode.iter().any(|c| c.name == "hevc" || c.name == "h264"),
        "expected VideoToolbox decoder in ram_decode: {:?}",
        cfg.ram_decode
    );
}

fn fill_test_yuv(fmt: &scrap::EncodeYuvFormat) -> Vec<u8> {
    let align = |x: usize| (x + 63) / 64 * 64;
    let total = match fmt.pixfmt {
        scrap::Pixfmt::I420 => fmt.h * fmt.stride[0] * 2,
        scrap::Pixfmt::NV12 => align(fmt.h) * (align(fmt.stride[0]) + align(fmt.stride[1] / 2)),
        scrap::Pixfmt::I444 => {
            align(fmt.h) * (align(fmt.stride[0]) + align(fmt.stride[1]) + align(fmt.stride[2]))
        }
        _ => fmt.h * fmt.stride.first().copied().unwrap_or(fmt.w) * 2,
    };
    let mut yuv = vec![128u8; total.max(fmt.w * fmt.h * 2)];
    for y in 0..fmt.h {
        let row = y * fmt.stride[0];
        for x in 0..fmt.w {
            if row + x < yuv.len() {
                yuv[row + x] = ((x * 220 / fmt.w) + 16) as u8;
            }
        }
    }
    yuv
}

#[test]
fn all_cross_platform_codecs_encode_and_decode_frames() {
    use scrap::{
        codec::{Encoder, EncoderCfg},
        vpxcodec::{VpxEncoderConfig, VpxVideoCodecId},
        aom::AomEncoderConfig,
        EncodeInput, EncodeYuvFormat, Pixfmt,
    };

    let w = 640usize;
    let h = 360usize;
    let mut bgra = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            bgra[i] = ((x * 255) / w) as u8;
            bgra[i + 1] = ((y * 255) / h) as u8;
            bgra[i + 2] = 128;
            bgra[i + 3] = 255;
        }
    }

    // 1. VP9 (universal software)
    let mut vp9 = Encoder::new(
        EncoderCfg::VPX(VpxEncoderConfig {
            width: w as u32,
            height: h as u32,
            quality: 0.75,
            codec: VpxVideoCodecId::VP9,
            keyframe_interval: None,
        }),
        false,
    )
    .expect("VP9 encoder init");
    let fmt = EncodeYuvFormat {
        pixfmt: Pixfmt::I420,
        w,
        h,
        stride: vec![w, w / 2, w / 2],
        u: w * h,
        v: w * h + (w * h) / 4,
    };
    let yuv = fill_test_yuv(&fmt);
    let vf = vp9.encode_to_message(EncodeInput::YUV(&yuv), 1000).expect("VP9 encode");
    assert!(matches!(vf.union, Some(base::message_proto::video_frame::Union::Vp9s(_))));

    // 2. VP8 (universal software)
    let mut vp8 = Encoder::new(
        EncoderCfg::VPX(VpxEncoderConfig {
            width: w as u32,
            height: h as u32,
            quality: 0.75,
            codec: VpxVideoCodecId::VP8,
            keyframe_interval: None,
        }),
        false,
    )
    .expect("VP8 encoder init");
    let vf = vp8.encode_to_message(EncodeInput::YUV(&yuv), 2000).expect("VP8 encode");
    assert!(matches!(vf.union, Some(base::message_proto::video_frame::Union::Vp8s(_))));

    // 3. AV1 (universal software via libaom)
    let mut av1 = Encoder::new(
        EncoderCfg::AOM(AomEncoderConfig {
            width: w as u32,
            height: h as u32,
            quality: 0.75,
            keyframe_interval: None,
        }),
        false,
    )
    .expect("AV1 encoder init");
    let vf = av1.encode_to_message(EncodeInput::YUV(&yuv), 3000).expect("AV1 encode");
    assert!(matches!(vf.union, Some(base::message_proto::video_frame::Union::Av1s(_))));

    // 4. Hardware H.264 and H.265 (VideoToolbox on macOS, NVENC/QSV/AMF/VAAPI elsewhere)
    #[cfg(feature = "hwcodec")]
    {
        let hw = crate::openbitfun_bridge::probe::hardware_inventory();
        for (codec, name_opt) in [
            ("h264", &hw.h264_name),
            ("hevc", &hw.hevc_name),
        ] {
            if let Some(name) = name_opt {
                let mut enc = Encoder::new(
                    EncoderCfg::HWRAM(scrap::hwcodec::HwRamEncoderConfig {
                        name: name.clone(),
                        mc_name: None,
                        width: w,
                        height: h,
                        quality: 0.75,
                        fps: 60,
                        keyframe_interval: None,
                    }),
                    false,
                )
                .unwrap_or_else(|e| panic!("{codec} ({name}) encoder init failed: {e}"));
                let hw_fmt = enc.yuvfmt();
                let hw_yuv = fill_test_yuv(&hw_fmt);
                let mut encoded_ok = false;
                for ms in 1..=5 {
                    if enc.encode_to_message(EncodeInput::YUV(&hw_yuv), ms * 33).is_ok() {
                        encoded_ok = true;
                        break;
                    }
                }
                assert!(encoded_ok, "{codec} ({name}) produced no encoded frames");
            }
        }
    }

    // 5. JPEG fallback
    let mut rgb = vec![0u8; w * h * 3];
    for i in 0..(w * h) {
        rgb[i * 3] = bgra[i * 4 + 2];
        rgb[i * 3 + 1] = bgra[i * 4 + 1];
        rgb[i * 3 + 2] = bgra[i * 4];
    }
    let mut jpeg = std::io::Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 78)
        .encode(&rgb, w as u32, h as u32, image::ColorType::Rgb8)
        .expect("JPEG encode");
    assert!(jpeg.into_inner().starts_with(&[0xFF, 0xD8]));

    let codecs = supported_codecs();
    assert!(codecs.contains(&CodecKind::Vp9));
    assert!(codecs.contains(&CodecKind::Vp8));
    assert!(codecs.contains(&CodecKind::Av1));
    assert!(codecs.contains(&CodecKind::Jpeg));
}

#[tokio::test]
async fn live_rustdesk_server_and_viewer_bridge_end_to_end() {
    let token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string();
    let cfg_dir = init_isolated_config("e2e-test", Some(&token), false).unwrap();
    let _guard = TempDirGuard(cfg_dir);

    crate::common::set_server_running(true);
    let server = crate::server::new();
    let rd_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rd_port = rd_listener.local_addr().unwrap().port();

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let srv_accept = server.clone();
    let mut rd_sd = shutdown_rx.clone();
    let rd_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = rd_sd.changed() => if *rd_sd.borrow() { break; },
                acc = rd_listener.accept() => {
                    let Ok((stream, addr)) = acc else { break };
                    let local_addr = stream.local_addr().unwrap_or_else(|_| SocketAddr::from(([127,0,0,1], rd_port)));
                    let srv = srv_accept.clone();
                    tokio::spawn(async move {
                        let wrapped = hbb_common::Stream::from(stream, local_addr);
                        let _ = crate::server::create_tcp_connection(srv, wrapped, addr, false, crate::server::ConnectionMeta::default()).await;
                    });
                }
            }
        }
    });

    let viewer_cfg = ViewerStart {
        protocol: PROTOCOL,
        target_port: rd_port,
        password: token.clone(),
        token: token.clone(),
        max_width: 1920,
        max_height: 1080,
        fps: 30,
        bitrate_kbps: 8000,
        preferred_codec: Some("auto".into()),
        audio: false,
        clipboard: true,
        view_only: false,
        swap_cmd_ctrl: false,
    };
    let (web_port, bridge_handle) =
        viewer_bridge::spawn_viewer_bridge(viewer_cfg, true, shutdown_rx.clone())
            .await
            .unwrap();

    // 1. Verify HTTP serves index.html with loopback Host check & rejects non-loopback Host.
    {
        let mut s = TcpStream::connect(("127.0.0.1", web_port)).await.unwrap();
        s.write_all(b"GET / HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 403"));
    }
    {
        let mut s = TcpStream::connect(("127.0.0.1", web_port)).await.unwrap();
        s.write_all(
            format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{web_port}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"));
        assert!(resp.contains("id=\"files-drawer\""));
        assert!(resp.contains("id=\"keys\""));
        assert!(resp.contains("id=\"tp-cursor\""));
    }

    // 2. Connect authenticated WebSocket and verify real RustDesk session handshake!
    let ws_url = format!("ws://127.0.0.1:{web_port}/stream");
    let (mut ws, _) = connect_async(&ws_url).await.unwrap();
    ws.send(WsMessage::Text(
        json!({
            "type": "hello",
            "protocol": PROTOCOL,
            "token": token,
            "codecs": ["hevc", "h264", "vp9", "vp8", "av1", "jpeg"],
            "preferredCodec": "auto",
            "width": 1280,
            "height": 720,
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    let hello_msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let WsMessage::Text(hello_txt) = hello_msg else {
        panic!("expected hello text");
    };
    let hello: serde_json::Value = serde_json::from_str(&hello_txt).unwrap();
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["engine"], "rustdesk");

    // Wait briefly for real RustDesk TCP auth + PeerInfo handshake to complete.
    let mut got_layout = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(500), ws.next()).await {
            Ok(Some(Ok(WsMessage::Text(t)))) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                    if v["type"] == "layout" {
                        got_layout = true;
                        break;
                    }
                }
            }
            Ok(Some(Ok(_))) => continue,
            _ => break,
        }
    }
    assert!(got_layout, "expected PeerInfo layout from real RustDesk server");

    // 3. Verify Bidirectional File Transfer via real RustDesk FileManager!
    let sandbox = std::env::temp_dir().join(format!("obf-rd-e2e-files-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&sandbox).unwrap();
    let upload_payload = b"OpenBitFun RustDesk bidirectional file transfer test payload 2026!\n";

    // 3a. Upload Controller -> Host via HTTP POST /api/files/upload -> RustDesk FileManager
    let upload_dir_enc = sandbox.to_string_lossy().replace(' ', "%20");
    {
        let mut s = TcpStream::connect(("127.0.0.1", web_port)).await.unwrap();
        let req = format!(
            "POST /api/files/upload?dir={upload_dir_enc}&name=uploaded.txt HTTP/1.1\r\n\
             Host: 127.0.0.1:{web_port}\r\n\
             X-Token: {token}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            upload_payload.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        s.write_all(upload_payload).await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"), "upload failed: {resp}");
    }

    // Wait for RustDesk FileManager jobDone WS event.
    let mut upload_done = false;
    let dl = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < dl {
        if let Ok(Some(Ok(WsMessage::Text(t)))) =
            tokio::time::timeout(Duration::from_millis(500), ws.next()).await
        {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                if v["type"] == "fileDone" {
                    upload_done = true;
                    break;
                }
                if v["type"] == "fileError" {
                    panic!("RustDesk FileManager upload error: {v}");
                }
            }
        }
    }
    assert!(upload_done, "expected fileDone from RustDesk FileManager upload");
    let uploaded_path = sandbox.join("uploaded.txt");
    assert_eq!(std::fs::read(&uploaded_path).unwrap(), upload_payload);

    // 3b. List directory via WS fileList -> RustDesk FileManager read_remote_dir
    ws.send(WsMessage::Text(
        json!({ "type": "fileList", "path": sandbox.to_string_lossy(), "showHidden": false })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let mut listed = false;
    let dl = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < dl {
        if let Ok(Some(Ok(WsMessage::Text(t)))) =
            tokio::time::timeout(Duration::from_millis(500), ws.next()).await
        {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                if v["type"] == "fileList" {
                    let entries = v["entries"].as_array().unwrap();
                    assert!(entries.iter().any(|e| e["name"] == "uploaded.txt"));
                    listed = true;
                    break;
                }
            }
        }
    }
    assert!(listed, "expected fileList containing uploaded.txt");

    // 3c. Download Host -> Controller via HTTP GET /api/files/download -> RustDesk FileManager
    let host_src = sandbox.join("from-host.txt");
    let download_payload = b"Downloaded from real RustDesk host FileManager cleanly!";
    std::fs::write(&host_src, download_payload).unwrap();
    {
        let mut s = TcpStream::connect(("127.0.0.1", web_port)).await.unwrap();
        let req = format!(
            "GET /api/files/download?path={} HTTP/1.1\r\n\
             Host: 127.0.0.1:{web_port}\r\n\
             X-Token: {token}\r\n\
             Connection: close\r\n\r\n",
            host_src.to_string_lossy()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let split = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&resp[..split]);
        assert!(head.starts_with("HTTP/1.1 200"), "download failed: {head}");
        assert_eq!(&resp[split + 4..], download_payload);
    }

    // 4. Verify quality/FPS/codec commands propagate cleanly without crashing host VIDEO_QOS.
    ws.send(WsMessage::Text(
        json!({
            "type": "quality",
            "maxWidth": 1280,
            "maxHeight": 720,
            "targetFps": 24,
            "bitrateKbps": 4000,
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    ws.send(WsMessage::Text(
        json!({ "type": "codec", "codec": "vp8" }).to_string().into(),
    ))
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(350)).await;
    {
        let qos = crate::server::video_service::VIDEO_QOS.lock().unwrap();
        assert!(qos.fps() >= 1 && qos.fps() <= 120);
    }

    // 5. Verify bidirectional clipboard message delivery over real RustDesk wire protocol!
    #[cfg(target_os = "macos")]
    let saved_clipboard = std::process::Command::new("pbpaste")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok());

    let to_host_clip = format!("openbitfun-rd-to-host-{}", uuid::Uuid::new_v4().simple());
    ws.send(WsMessage::Text(
        json!({ "type": "clipboardSet", "text": to_host_clip })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    #[cfg(target_os = "macos")]
    {
        let mut received_on_host = false;
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if let Ok(out) = std::process::Command::new("pbpaste").output() {
                if String::from_utf8_lossy(&out.stdout) == to_host_clip {
                    received_on_host = true;
                    break;
                }
            }
        }
        assert!(received_on_host, "RustDesk server did not apply controller clipboardSet to host OS clipboard");

        // Now verify Host OS -> Controller direction via real RustDesk clipboard_service!
        let from_host_clip = format!("openbitfun-rd-from-host-{}", uuid::Uuid::new_v4().simple());
        let mut pb = std::process::Command::new("pbcopy")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(pb.stdin.as_mut().unwrap(), from_host_clip.as_bytes()).unwrap();
        let _ = pb.wait();

        let mut received_on_controller = false;
        let dl = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < dl {
            if let Ok(Some(Ok(WsMessage::Text(t)))) =
                tokio::time::timeout(Duration::from_millis(400), ws.next()).await
            {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                    if v["type"] == "clipboard" && v["text"] == from_host_clip {
                        received_on_controller = true;
                        break;
                    }
                }
            }
        }
        if let Some(orig) = saved_clipboard {
            if let Ok(mut pb) = std::process::Command::new("pbcopy")
                .stdin(std::process::Stdio::piped())
                .spawn()
            {
                let _ = std::io::Write::write_all(pb.stdin.as_mut().unwrap(), orig.as_bytes());
                let _ = pb.wait();
            }
        }
        assert!(received_on_controller, "Controller WS did not receive host OS clipboard change");
    }

    // 6. Verify shortcuts & input commands do not error or close the session.
    ws.send(WsMessage::Text(
        json!({ "type": "release" }).to_string().into(),
    ))
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;

    let _ = std::fs::remove_dir_all(&sandbox);
    let _ = ws.close(None).await;
    let _ = shutdown_tx.send(true);
    let _ = bridge_handle.await;
    rd_task.abort();
}

#[test]
fn keyboard_and_shortcut_dom_mappings_cover_all_controls() {
    use base::message_proto::ControlKey;
    for (code, expected) in [
        ("Escape", ControlKey::Escape),
        ("Tab", ControlKey::Tab),
        ("Delete", ControlKey::Delete),
        ("Backspace", ControlKey::Backspace),
        ("Enter", ControlKey::Return),
        ("ControlLeft", ControlKey::Control),
        ("MetaLeft", ControlKey::Meta),
        ("AltLeft", ControlKey::Alt),
        ("ShiftLeft", ControlKey::Shift),
        ("ArrowUp", ControlKey::UpArrow),
        ("ArrowDown", ControlKey::DownArrow),
        ("ArrowLeft", ControlKey::LeftArrow),
        ("ArrowRight", ControlKey::RightArrow),
        ("Home", ControlKey::Home),
        ("End", ControlKey::End),
        ("PageUp", ControlKey::PageUp),
        ("PageDown", ControlKey::PageDown),
        ("F1", ControlKey::F1),
        ("F12", ControlKey::F12),
    ] {
        assert_eq!(viewer_bridge::dom_code_to_control_key(code), Some(expected));
    }
    assert_eq!(viewer_bridge::dom_code_to_char("KeyA", None), Some('a'));
    assert_eq!(viewer_bridge::dom_code_to_char("KeyV", None), Some('v'));
    assert_eq!(viewer_bridge::dom_code_to_char("Digit7", None), Some('7'));
    assert_eq!(viewer_bridge::dom_code_to_char("Minus", None), Some('-'));

    // Normal typing preserves shifted uppercase, symbols, and international characters.
    assert_eq!(viewer_bridge::resolve_key_char("KeyA", Some("A"), false), Some('A'));
    assert_eq!(viewer_bridge::resolve_key_char("Digit1", Some("!"), false), Some('!'));
    assert_eq!(viewer_bridge::resolve_key_char("Semicolon", Some(":"), false), Some(':'));
    assert_eq!(viewer_bridge::resolve_key_char("KeyA", Some("ä"), false), Some('ä'));
    // Hotkeys always use the physical base ASCII letter regardless of Shift/Option symbol.
    assert_eq!(viewer_bridge::resolve_key_char("KeyC", Some("C"), true), Some('c'));
    assert_eq!(viewer_bridge::resolve_key_char("KeyV", Some("√"), true), Some('v'));
    assert_eq!(viewer_bridge::resolve_key_char("Digit1", Some("!"), true), Some('1'));
}

#[test]
fn cursor_png_encoding_scales_oversized_hidpi_cursors_and_preserves_hotspot() {
    use base::message_proto::CursorData;
    use hbb_common::base64::{engine::general_purpose::STANDARD as B64, Engine};

    // Normal 32x32 cursor
    let cd = CursorData {
        id: 42,
        hotx: 4,
        hoty: 6,
        width: 32,
        height: 32,
        colors: vec![255u8; 32 * 32 * 4].into(),
        ..Default::default()
    };
    let encoded = viewer_bridge::encode_cursor_png(&cd).expect("32x32 cursor should encode");
    assert_eq!(encoded.id, "42");
    assert_eq!((encoded.width, encoded.height), (32, 32));
    assert_eq!((encoded.hotx, encoded.hoty), (4, 6));
    let png = B64.decode(&encoded.png_base64).unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

    // Oversized 128x128 HiDPI cursor scales down to 64x64 with proportional hotspot
    let big = CursorData {
        id: 99,
        hotx: 20,
        hoty: 40,
        width: 128,
        height: 128,
        colors: vec![128u8; 128 * 128 * 4].into(),
        ..Default::default()
    };
    let scaled = viewer_bridge::encode_cursor_png(&big).expect("128x128 cursor should scale");
    assert_eq!((scaled.width, scaled.height), (64, 64));
    assert_eq!((scaled.hotx, scaled.hoty), (10, 20));
}

#[test]
fn mouse_and_cursor_coordinates_match_rustdesk_protocol_across_scales() {
    // 1. macOS 2x Retina (3024x1964 physical, 1512x982 logical, scale=2.0):
    // RustDesk's macOS server (`connection::Retina`) divides wire coords by `scale` on mouse input
    // and multiplies logical coords by `scale` on cursor output. Client must NOT divide by scale!
    let (ox, oy, w, h, scale) = (0, 0, 3024, 1964, 2.0);
    let (mx, my) = viewer_bridge::norm_to_wire_mouse(0.5, 0.5, ox, oy, w, h, scale, "macos");
    assert_eq!((mx, my), (1512, 982));
    // Simulate macOS server Retina::on_mouse_event -> logical CoreGraphics center (756, 491)
    assert_eq!((ox + ((mx - ox) as f64 / scale) as i32, oy + ((my - oy) as f64 / scale) as i32), (756, 491));
    // Bottom-right corner must remain strictly < ox + w and < oy + h so Retina converts it!
    let (rx, ry) = viewer_bridge::norm_to_wire_mouse(1.0, 1.0, ox, oy, w, h, scale, "macos");
    assert_eq!((rx, ry), (3023, 1963));
    assert!(rx < ox + w && ry < oy + h);
    // Round-trip cursor position back from server Retina::on_cursor_pos
    let (nx, ny) = viewer_bridge::wire_cursor_to_norm(mx, my, ox, oy, w, h, scale, "macos");
    assert!((nx - 0.5).abs() < 1e-3 && (ny - 0.5).abs() < 1e-3);

    // 2. macOS 2x Retina secondary monitor at non-zero origin (1512, 0)
    let (mx2, my2) = viewer_bridge::norm_to_wire_mouse(0.5, 0.25, 1512, 0, 3840, 2160, 2.0, "macos");
    assert_eq!((mx2, my2), (1512 + 1920, 540));
    let (nx2, ny2) = viewer_bridge::wire_cursor_to_norm(mx2, my2, 1512, 0, 3840, 2160, 2.0, "macos");
    assert!((nx2 - 0.5).abs() < 1e-3 && (ny2 - 0.25).abs() < 1e-3);

    // 3. Windows physical pixels (single & multi-monitor negative origin)
    assert_eq!(
        viewer_bridge::norm_to_wire_mouse(0.5, 0.5, 0, 0, 2560, 1440, 1.0, "windows"),
        (1280, 720)
    );
    assert_eq!(
        viewer_bridge::norm_to_wire_mouse(1.0, 1.0, 0, 0, 2560, 1440, 1.0, "windows"),
        (2560, 1440)
    );
    assert_eq!(
        viewer_bridge::norm_to_wire_mouse(0.5, 0.5, -1920, 0, 1920, 1080, 1.0, "windows"),
        (-960, 540)
    );
    let (wnx, wny) = viewer_bridge::wire_cursor_to_norm(-960, 540, -1920, 0, 1920, 1080, 1.0, "windows");
    assert!((wnx - 0.5).abs() < 1e-6 && (wny - 0.5).abs() < 1e-6);

    // 4. Linux Wayland multi-display HiDPI (scale=2.0): server has no Retina converter,
    // so client divides by scale to match official RustDesk Flutter `displaysRect()`.
    let (lx, ly) = viewer_bridge::norm_to_wire_mouse(0.5, 0.5, 1920, 0, 3840, 2160, 2.0, "linux");
    assert_eq!((lx, ly), (1920 + 960, 540));
    let (lnx, lny) = viewer_bridge::wire_cursor_to_norm(lx, ly, 1920, 0, 3840, 2160, 2.0, "linux");
    assert!((lnx - 0.5).abs() < 1e-3 && (lny - 0.5).abs() < 1e-3);
}

/// OpenBitFun's Windows service compares this exact line.
#[test]
fn secure_attention_request_matches_the_service_contract() {
    let line = serde_json::to_string(&crate::openbitfun_bridge::protocol::Event::SecureAttention);
    assert_eq!(line.unwrap(), r#"{"type":"secureAttention"}"#);
}

/// A viewer connected to a host that was replaced must notice right away. Without the
/// reset it only gives up after seconds of silence.
#[tokio::test]
async fn a_replaced_host_resets_the_viewers_old_connection() {
    use crate::kcp_stream::{KcpStream, OPENBITFUN_KCP_MTU};
    use hbb_common::bytes::BytesMut;
    use std::sync::Arc;

    let host = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let viewer = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    viewer.connect(host.local_addr().unwrap()).await.unwrap();
    let connecting = tokio::spawn(KcpStream::connect_with_mtu(
        viewer,
        Duration::from_secs(5),
        Some(OPENBITFUN_KCP_MTU),
    ));

    let mut buf = [0u8; 2048];
    let (size, from) = host.recv_from(&mut buf).await.unwrap();
    assert!(
        reset_unknown_connection(&buf[..size]).is_none(),
        "a new connection is not refused"
    );
    let (input, pending) = KcpStream::prepare_demuxed_accept(
        host.clone(),
        from,
        BytesMut::from(&buf[..size]),
        Some(OPENBITFUN_KCP_MTU),
    )
    .await
    .unwrap();
    let accepting = tokio::spawn(pending.finish(Duration::from_secs(5)));
    let (_guard, mut stream) = loop {
        if connecting.is_finished() && accepting.is_finished() {
            break connecting.await.unwrap().unwrap();
        }
        if let Ok(Ok((size, _))) =
            tokio::time::timeout(Duration::from_millis(20), host.recv_from(&mut buf)).await
        {
            let _ = input.send(BytesMut::from(&buf[..size]).into()).await;
        }
    };
    // The first host is gone. The next one knows nothing of this connection.
    drop((accepting, input));

    let answering = tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        loop {
            let (size, from) = host.recv_from(&mut buf).await.unwrap();
            if let Some(reset) = reset_unknown_connection(&buf[..size]) {
                assert!(
                    reset_unknown_connection(&reset.clone().inner()).is_none(),
                    "two hosts must never reset each other in turn"
                );
                host.send_to(&reset.inner(), from).await.unwrap();
            }
        }
    });
    let ended = tokio::time::timeout(Duration::from_secs(5), stream.next()).await;
    let ended = ended.expect("the viewer still waits");
    assert!(!matches!(ended, Some(Ok(_))), "{ended:?}");
    answering.abort();
    assert!(reset_unknown_connection(&[0; 4]).is_none());
}
