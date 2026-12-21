//! Thin loopback HTTP + WebSocket bridge wrapping RustDesk's real
//! `client::Session<BridgeUi>` (`InvokeUiSession` + `FileManager`).
//!
//! Runs in two roles:
//! 1. Desktop controller (`--viewer`, `host_viewer = false`):
//!    Connects over OpenBitFun Link's loopback tunnel to the controlled host's
//!    real RustDesk server. RustDesk's native OS clipboard (`clipboard_listener`
//!    + `clipboard_file`), native audio (`audio_playback`), `FileManager`,
//!    `VideoQoS`, and `input_service` run natively end-to-end.
//! 2. Mobile / Browser controller (`--host` with `host_viewer = true`):
//!    Connects locally to the host's real RustDesk server and exposes the
//!    loopback Web Viewer over OpenBitFun Link with mobile virtual mouse,
//!    virtual keyboard, clipboard relay, and RustDesk FileManager upload/download.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    Arc, Mutex, RwLock,
};

use base::fs::JobType;
use base::message_proto::{
    key_event, supported_decoding::PreferCodec, video_frame, AudioFrame, Chroma, Clipboard,
    ClipboardFormat, CodecAbility, ControlKey, CursorData, CursorPosition,
    DisplayInfo as RdDisplayInfo, FileEntry, FileType, KeyEvent, KeyboardMode,
    Message, Misc, OptionMessage, PeerInfo, SupportedDecoding, SwitchDisplay,
    TerminalResponse, VideoFrame, WindowsSession,
};
use hbb_common::{
    anyhow::{anyhow, Result},
    base64::{engine::general_purpose::STANDARD as B64, Engine},
    futures_util::{SinkExt, StreamExt},
    rendezvous_proto::ConnType,
    tokio::{
        self,
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::{broadcast, mpsc, oneshot, watch, Notify},
    },
};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        handshake::server::{ErrorResponse, Request, Response},
        http::StatusCode,
        Message as WsMessage,
    },
};
use serde::Deserialize;
use serde_json::json;

use crate::client::{Data, FileManager, Interface, QualityStatus};
use crate::common::input::{
    MOUSE_BUTTON_BACK, MOUSE_BUTTON_FORWARD, MOUSE_BUTTON_LEFT, MOUSE_BUTTON_RIGHT,
    MOUSE_BUTTON_WHEEL, MOUSE_TYPE_DOWN, MOUSE_TYPE_MOVE, MOUSE_TYPE_MOVE_RELATIVE,
    MOUSE_TYPE_UP, MOUSE_TYPE_WHEEL,
};
use crate::openbitfun_bridge::{
    emit_event,
    probe::supported_codecs,
    protocol::{
        constant_time_eq, is_valid_token, pack_audio_opus, pack_video_frame, parse_frame_ack,
        CodecKind, DisplayInfo, Event, Telemetry, ViewerStart, ENGINE_NAME, PKT_FRAME_ACK,
        PKT_KEYFRAME_REQ, PROTOCOL,
    },
};
use crate::ui_session_interface::{io_loop, InvokeUiSession, Session};

const ASSET_INDEX_HTML: &str = include_str!("web/index.html");
const ASSET_VIEWER_CSS: &str = include_str!("web/viewer.css");
const ASSET_PROTO_JS: &str = include_str!("web/proto.js");
const ASSET_VIDEO_JS: &str = include_str!("web/video-stream.js");
const ASSET_SOUND_JS: &str = include_str!("web/sound.js");
const ASSET_WORKLET_JS: &str = include_str!("web/audio-worklet.js");
const ASSET_INPUT_JS: &str = include_str!("web/input.js");
const ASSET_CONTROLS_JS: &str = include_str!("web/controls.js");
const ASSET_VIEWER_JS: &str = include_str!("web/viewer.js");

#[derive(Clone)]
enum OutboundWs {
    Text(String),
    Binary(Vec<u8>),
}

#[derive(Clone)]
pub(crate) struct CachedCursor {
    pub(crate) id: String,
    pub(crate) hotx: i32,
    pub(crate) hoty: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) png_base64: String,
}

struct BridgeState {
    host_viewer: bool,
    view_only: bool,
    swap_cmd_ctrl: bool,
    controller_is_mac: AtomicBool,
    cursor_embedded: AtomicBool,
    passthrough_video: AtomicBool,
    frame_seq: AtomicU32,
    audio_seq: AtomicU32,
    frames_encoded: AtomicU64,
    frames_presented: AtomicU64,
    frames_dropped: AtomicU64,
    last_decode_ms: Mutex<f32>,

    displays: RwLock<Vec<DisplayInfo>>,
    active_display: AtomicU32,
    display_bounds: RwLock<(i32, i32, i32, i32, f64)>, // (x, y, w, h, scale)
    peer_platform: RwLock<String>,
    current_codec: RwLock<CodecKind>,
    viewer_codecs: RwLock<Vec<String>>,
    preferred_codec: RwLock<String>,
    last_stats: RwLock<Telemetry>,
    cursors: RwLock<HashMap<String, CachedCursor>>,
    current_cursor_id: RwLock<Option<String>>,
    cursor_pos: RwLock<Option<(f64, f64)>>,
    session_ref: RwLock<Option<Session<BridgeUi>>>,
    file_session_ref: RwLock<Option<Session<BridgeUi>>>,
    file_ready: AtomicBool,
    file_ready_notify: Notify,

    ws_tx: broadcast::Sender<OutboundWs>,
    /// Pending download waiters keyed by RustDesk FileManager job_id.
    download_waiters: Mutex<HashMap<i32, (std::path::PathBuf, oneshot::Sender<Result<std::path::PathBuf>>)>>,
    /// Active upload temp files cleaned up when RustDesk job finishes.
    upload_temps: Mutex<HashMap<i32, std::path::PathBuf>>,
    next_job_id: AtomicU32,
}

impl BridgeState {
    fn new(host_viewer: bool, view_only: bool, swap_cmd_ctrl: bool) -> Arc<Self> {
        let (ws_tx, _) = broadcast::channel(128);
        Arc::new(Self {
            host_viewer,
            view_only,
            swap_cmd_ctrl,
            controller_is_mac: AtomicBool::new(cfg!(target_os = "macos")),
            cursor_embedded: AtomicBool::new(false),
            passthrough_video: AtomicBool::new(true),
            frame_seq: AtomicU32::new(1),
            audio_seq: AtomicU32::new(1),
            frames_encoded: AtomicU64::new(0),
            frames_presented: AtomicU64::new(0),
            frames_dropped: AtomicU64::new(0),
            last_decode_ms: Mutex::new(0.0),
            displays: RwLock::new(Vec::new()),
            active_display: AtomicU32::new(0),
            display_bounds: RwLock::new((0, 0, 1920, 1080, 1.0)),
            peer_platform: RwLock::new(default_platform_name().to_string()),
            current_codec: RwLock::new(CodecKind::Vp9),
            viewer_codecs: RwLock::new(vec![
                "hevc".into(),
                "h264".into(),
                "vp9".into(),
                "vp8".into(),
                "av1".into(),
            ]),
            preferred_codec: RwLock::new("auto".into()),
            last_stats: RwLock::new(Telemetry::default()),
            cursors: RwLock::new(HashMap::new()),
            current_cursor_id: RwLock::new(None),
            cursor_pos: RwLock::new(None),
            session_ref: RwLock::new(None),
            file_session_ref: RwLock::new(None),
            file_ready: AtomicBool::new(false),
            file_ready_notify: Notify::new(),
            ws_tx,
            download_waiters: Mutex::new(HashMap::new()),
            upload_temps: Mutex::new(HashMap::new()),
            next_job_id: AtomicU32::new(100),
        })
    }

    fn alloc_job_id(&self) -> i32 {
        self.next_job_id.fetch_add(1, Ordering::Relaxed) as i32
    }

    fn send_json(&self, value: serde_json::Value) {
        if let Ok(text) = serde_json::to_string(&value) {
            let _ = self.ws_tx.send(OutboundWs::Text(text));
        }
    }

    fn send_binary(&self, bytes: Vec<u8>) {
        let _ = self.ws_tx.send(OutboundWs::Binary(bytes));
    }

    fn current_dimensions(&self) -> (u16, u16) {
        let (_, _, w, h, _) = *self.display_bounds.read().unwrap();
        (w.clamp(2, 16384) as u16, h.clamp(2, 16384) as u16)
    }
}

fn default_platform_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

fn normalize_peer_platform(raw: &str) -> String {
    let low = raw.to_ascii_lowercase();
    if low.contains("mac") {
        "macos".to_string()
    } else if low.contains("win") {
        "windows".to_string()
    } else if low.contains("linux") {
        "linux".to_string()
    } else {
        default_platform_name().to_string()
    }
}

#[derive(Clone)]
pub struct BridgeUi {
    state: Arc<BridgeState>,
    is_file: bool,
}

impl Default for BridgeUi {
    fn default() -> Self {
        Self {
            state: BridgeState::new(true, false, false),
            is_file: false,
        }
    }
}

impl InvokeUiSession for BridgeUi {
    fn set_cursor_data(&self, cd: CursorData) {
        if self.is_file {
            return;
        }
        let Some(cached) = encode_cursor_png(&cd) else {
            return;
        };
        let id = cached.id.clone();
        if let Ok(mut map) = self.state.cursors.write() {
            // Bound cache size so long-running sessions stay light on memory.
            if map.len() >= 128 && !map.contains_key(&id) {
                map.clear();
            }
            map.insert(id.clone(), cached.clone());
        }
        if let Ok(mut cur) = self.state.current_cursor_id.write() {
            *cur = Some(id.clone());
        }
        self.state.send_json(json!({
            "type": "cursorData",
            "id": cached.id,
            "hotx": cached.hotx,
            "hoty": cached.hoty,
            "width": cached.width,
            "height": cached.height,
            "pngBase64": cached.png_base64,
        }));
    }

    fn set_cursor_id(&self, id: String) {
        if self.is_file {
            return;
        }
        if let Ok(mut cur) = self.state.current_cursor_id.write() {
            *cur = Some(id.clone());
        }
        self.state.send_json(json!({
            "type": "cursorId",
            "id": id,
        }));
    }

    fn set_cursor_position(&self, cp: CursorPosition) {
        if self.is_file {
            return;
        }
        let (ox, oy, w, h, scale) = *self.state.display_bounds.read().unwrap();
        let platform = self
            .state
            .peer_platform
            .read()
            .map(|p| p.clone())
            .unwrap_or_default();
        let (nx, ny) = wire_cursor_to_norm(cp.x, cp.y, ox, oy, w, h, scale, &platform);
        if let Ok(mut pos) = self.state.cursor_pos.write() {
            *pos = Some((nx, ny));
        }
        self.state.send_json(json!({
            "type": "cursorPos",
            "x": nx,
            "y": ny,
        }));
    }

    fn set_display(&self, x: i32, y: i32, w: i32, h: i32, cursor_embedded: bool, scale: f64) {
        self.state
            .cursor_embedded
            .store(cursor_embedded, Ordering::Relaxed);
        if let Ok(mut b) = self.state.display_bounds.write() {
            *b = (x, y, w.max(2), h.max(2), scale.max(1.0));
        }
    }

    fn switch_display(&self, display: &SwitchDisplay) {
        let idx = display.display.max(0) as u32;
        self.state.active_display.store(idx, Ordering::Relaxed);
        self.state
            .cursor_embedded
            .store(display.cursor_embedded, Ordering::Relaxed);
        let displays = {
            let mut guard = self.state.displays.write().unwrap();
            if display.width > 0 && display.height > 0 {
                if let Some(entry) = guard.get_mut(idx as usize) {
                    entry.x = display.x;
                    entry.y = display.y;
                    entry.width = display.width as u32;
                    entry.height = display.height as u32;
                }
            }
            guard.clone()
        };
        if display.width > 0 && display.height > 0 {
            let next_scale = displays
                .get(idx as usize)
                .map(|d| (d.scale as f64).max(1.0))
                .unwrap_or(1.0);
            if let Ok(mut b) = self.state.display_bounds.write() {
                *b = (display.x, display.y, display.width, display.height, next_scale);
            }
        } else if let Some(d) = displays.get(idx as usize) {
            if let Ok(mut b) = self.state.display_bounds.write() {
                *b = (
                    d.x,
                    d.y,
                    (d.width as i32).max(2),
                    (d.height as i32).max(2),
                    (d.scale as f64).max(1.0),
                );
            }
        }
        let cursor_embedded = self.state.cursor_embedded.load(Ordering::Relaxed);
        self.state.send_json(json!({
            "type": "layout",
            "active": idx,
            "displays": displays,
            "cursorEmbedded": cursor_embedded,
        }));
        emit_event(&Event::Layout {
            active: idx,
            displays,
        });
    }

    fn set_peer_info(&self, peer_info: &PeerInfo) {
        if self.is_file {
            self.state.file_ready.store(true, Ordering::Release);
            self.state.file_ready_notify.notify_waiters();
            return;
        }
        let platform = normalize_peer_platform(&peer_info.platform);
        if let Ok(mut p) = self.state.peer_platform.write() {
            *p = platform.clone();
        }
        let displays: Vec<DisplayInfo> = peer_info
            .displays
            .iter()
            .enumerate()
            .map(|(i, d)| DisplayInfo {
                id: i as u32,
                width: d.width.max(0) as u32,
                height: d.height.max(0) as u32,
                x: d.x,
                y: d.y,
                scale: (d.scale as f32).max(1.0),
                primary: i as i32 == peer_info.current_display,
            })
            .collect();
        let active = peer_info.current_display.max(0) as u32;
        self.state.active_display.store(active, Ordering::Relaxed);
        if let Some(d) = peer_info.displays.get(active as usize) {
            self.set_display(d.x, d.y, d.width, d.height, d.cursor_embedded, d.scale);
        }
        if let Ok(mut list) = self.state.displays.write() {
            *list = displays.clone();
        }
        let cursor_embedded = self.state.cursor_embedded.load(Ordering::Relaxed);
        self.state.send_json(json!({
            "type": "layout",
            "active": active,
            "displays": displays,
            "platform": platform,
            "cursorEmbedded": cursor_embedded,
        }));
        emit_event(&Event::Layout { active, displays });
    }

    fn set_displays(&self, rd_displays: &Vec<RdDisplayInfo>) {
        let mut active = self.state.active_display.load(Ordering::Relaxed);
        if !rd_displays.is_empty() && (active as usize) >= rd_displays.len() {
            active = 0;
            self.state.active_display.store(0, Ordering::Relaxed);
        }
        if let Some(d) = rd_displays.get(active as usize) {
            self.set_display(d.x, d.y, d.width, d.height, d.cursor_embedded, d.scale);
        }
        let displays: Vec<DisplayInfo> = rd_displays
            .iter()
            .enumerate()
            .map(|(i, d)| DisplayInfo {
                id: i as u32,
                width: d.width.max(0) as u32,
                height: d.height.max(0) as u32,
                x: d.x,
                y: d.y,
                scale: (d.scale as f32).max(1.0),
                primary: i as u32 == active,
            })
            .collect();
        if let Ok(mut list) = self.state.displays.write() {
            *list = displays.clone();
        }
        let cursor_embedded = self.state.cursor_embedded.load(Ordering::Relaxed);
        self.state.send_json(json!({
            "type": "layout",
            "active": active,
            "displays": displays,
            "cursorEmbedded": cursor_embedded,
        }));
        emit_event(&Event::Layout { active, displays });
    }

    fn set_platform_additions(&self, _data: &str) {}
    fn on_connected(&self, _conn_type: ConnType) {
        if self.is_file {
            return;
        }
        if let Some(session) = self.state.session_ref.read().ok().and_then(|g| g.clone()) {
            send_supported_decoding(&session, &self.state);
        }
    }
    fn update_privacy_mode(&self) {}
    fn set_permission(&self, _name: &str, _value: bool) {}
    fn close_success(&self) {}

    fn update_quality_status(&self, qs: QualityStatus) {
        if self.is_file {
            return;
        }
        let active = self.state.active_display.load(Ordering::Relaxed) as usize;
        let fps = qs
            .fps
            .get(&active)
            .or_else(|| qs.fps.values().next())
            .copied()
            .unwrap_or(0) as f32;
        let kbps = qs
            .speed
            .as_deref()
            .and_then(|s| s.strip_suffix("kB/s"))
            .and_then(|n| n.trim().parse::<f32>().ok())
            .map(|kbs| (kbs * 8.0).round() as u32)
            .unwrap_or(0);
        let (w, h) = self.state.current_dimensions();
        let codec = qs
            .codec_format
            .map(CodecKind::from_scrap)
            .unwrap_or_else(|| *self.state.current_codec.read().unwrap());
        let hw = matches!(codec, CodecKind::H264 | CodecKind::Hevc);
        let decode_ms = *self.state.last_decode_ms.lock().unwrap();
        let mut stats = self.state.last_stats.write().unwrap();
        if fps > 0.0 {
            stats.fps = fps;
        }
        if kbps > 0 {
            stats.bitrate_kbps = kbps;
        }
        if let Some(target) = qs.target_bitrate {
            stats.target_kbps = target.max(0) as u32;
        }
        if let Some(delay) = qs.delay {
            stats.rtt_ms = delay.max(0) as u32;
        }
        stats.width = w as u32;
        stats.height = h as u32;
        stats.decode_ms = decode_ms;
        stats.frames_encoded = self.state.frames_encoded.load(Ordering::Relaxed);
        stats.frames_presented = self.state.frames_presented.load(Ordering::Relaxed);
        stats.frames_dropped = self.state.frames_dropped.load(Ordering::Relaxed);
        stats.codec = codec.as_str().to_string();
        stats.hardware_encoder = hw;
        stats.audio = true;
        let snapshot = stats.clone();
        drop(stats);

        self.state.send_json(json!({
            "type": "stats",
            "stats": snapshot,
        }));
        emit_event(&Event::Stats { stats: snapshot });
    }

    fn set_connection_type(&self, _is_secured: bool, _direct: bool, _stream_type: &str) {}
    fn set_fingerprint(&self, _fingerprint: String) {}

    fn job_error(&self, id: i32, err: String, _file_num: i32) {
        if let Some((_path, tx)) = self.state.download_waiters.lock().unwrap().remove(&id) {
            let _ = tx.send(Err(anyhow!(err.clone())));
        }
        if let Some(temp) = self.state.upload_temps.lock().unwrap().remove(&id) {
            let _ = std::fs::remove_file(temp);
        }
        self.state.send_json(json!({
            "type": "fileError",
            "id": id,
            "error": err,
        }));
    }

    fn job_done(&self, id: i32, file_num: i32) {
        if let Some((path, tx)) = self.state.download_waiters.lock().unwrap().remove(&id) {
            let _ = tx.send(Ok(path));
        }
        if let Some(temp) = self.state.upload_temps.lock().unwrap().remove(&id) {
            let _ = std::fs::remove_file(temp);
        }
        self.state.send_json(json!({
            "type": "fileDone",
            "id": id,
            "fileNum": file_num,
        }));
    }

    fn clear_all_jobs(&self) {}
    fn new_message(&self, _msg: String) {}
    fn update_transfer_list(&self) {}
    fn load_last_job(&self, _cnt: i32, _job_json: &str, _auto_start: bool) {}

    fn update_folder_files(
        &self,
        id: i32,
        entries: &Vec<FileEntry>,
        path: String,
        is_local: bool,
        _only_count: bool,
    ) {
        if is_local {
            return;
        }
        let items: Vec<serde_json::Value> = entries
            .iter()
            .map(|e| {
                let is_dir = matches!(
                    e.entry_type.enum_value(),
                    Ok(FileType::Dir) | Ok(FileType::DirLink) | Ok(FileType::DirDrive)
                );
                json!({
                    "name": e.name,
                    "isDir": is_dir,
                    "size": e.size,
                    "modified": e.modified_time,
                })
            })
            .collect();
        self.state.send_json(json!({
            "type": "fileList",
            "id": id,
            "path": path,
            "entries": items,
        }));
    }

    fn confirm_delete_files(&self, _id: i32, _i: i32, _name: String) {}
    fn override_file_confirm(
        &self,
        id: i32,
        file_num: i32,
        _to: String,
        is_upload: bool,
        _is_identical: bool,
    ) {
        if let Some(session) = self
            .state
            .file_session_ref
            .read()
            .ok()
            .and_then(|g| g.clone())
            .or_else(|| self.state.session_ref.read().ok().and_then(|g| g.clone()))
        {
            session.set_confirm_override_file(id, file_num, true, false, is_upload);
        }
    }
    fn update_block_input_state(&self, _on: bool) {}

    fn job_progress(&self, id: i32, file_num: i32, speed: f64, finished_size: f64) {
        self.state.send_json(json!({
            "type": "fileProgress",
            "id": id,
            "fileNum": file_num,
            "speed": speed,
            "finishedSize": finished_size,
        }));
    }

    fn adapt_size(&self) {}

    fn on_rgba(&self, _display: usize, rgba: &mut scrap::ImageRgb) {
        // Fallback path when viewer lacks WebCodecs: encode RustDesk's decoded RGBA frame to JPEG.
        if self.state.passthrough_video.load(Ordering::Relaxed) || rgba.w == 0 || rgba.h == 0 {
            return;
        }
        let w = rgba.w;
        let h = rgba.h;
        let raw = &rgba.raw;
        if raw.len() < w * h * 4 {
            return;
        }
        let mut rgb = vec![0u8; w * h * 3];
        for i in 0..(w * h) {
            rgb[i * 3] = raw[i * 4];
            rgb[i * 3 + 1] = raw[i * 4 + 1];
            rgb[i * 3 + 2] = raw[i * 4 + 2];
        }
        let mut out = Cursor::new(Vec::with_capacity(w * h / 4));
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 78);
        if enc
            .encode(&rgb, w as u32, h as u32, image::ColorType::Rgb8)
            .is_ok()
        {
            let fid = self.state.frame_seq.fetch_add(1, Ordering::Relaxed);
            self.state.frames_encoded.fetch_add(1, Ordering::Relaxed);
            let now_us = now_micros();
            let pkt = pack_video_frame(
                CodecKind::Jpeg,
                true,
                false,
                false,
                fid,
                w as u16,
                h as u16,
                now_us,
                &out.into_inner(),
            );
            self.state.send_binary(pkt);
        }
    }

    fn msgbox(&self, msgtype: &str, _title: &str, text: &str, _link: &str, _retry: bool) {
        if msgtype == "error" || msgtype == "custom-error" {
            self.state.send_json(json!({
                "type": "notice",
                "code": text,
            }));
        }
    }

    fn cancel_msgbox(&self, _tag: &str) {}
    fn switch_back(&self, _id: &str) {}
    fn portable_service_running(&self, _running: bool) {}
    fn on_voice_call_started(&self) {}
    fn on_voice_call_closed(&self, _reason: &str) {}
    fn on_voice_call_waiting(&self) {}
    fn on_voice_call_incoming(&self) {}
    fn get_rgba(&self, _display: usize) -> *const u8 {
        std::ptr::null()
    }
    fn next_rgba(&self, _display: usize) {}
    fn set_multiple_windows_session(&self, _sessions: Vec<WindowsSession>) {}
    fn set_current_display(&self, disp_idx: i32) {
        let idx = disp_idx.max(0) as u32;
        self.state.active_display.store(idx, Ordering::Relaxed);
        if let Some(d) = self
            .state
            .displays
            .read()
            .ok()
            .and_then(|list| list.get(idx as usize).cloned())
        {
            if d.width > 0 && d.height > 0 {
                if let Ok(mut b) = self.state.display_bounds.write() {
                    *b = (
                        d.x,
                        d.y,
                        (d.width as i32).max(2),
                        (d.height as i32).max(2),
                        (d.scale as f64).max(1.0),
                    );
                }
            }
        }
    }
    fn update_record_status(&self, _start: bool) {}
    fn printer_request(&self, _id: i32, _path: String) {}
    fn handle_screenshot_resp(&self, _sid: String, _msg: String) {}
    fn handle_terminal_response(&self, _response: TerminalResponse) {}

    fn on_encoded_video_frame(&self, _display: usize, vf: &VideoFrame) -> bool {
        if !self.state.passthrough_video.load(Ordering::Relaxed) {
            return false;
        }
        let (codec, frames, i444) = match &vf.union {
            Some(video_frame::Union::H265s(f)) => (CodecKind::Hevc, &f.frames, false),
            Some(video_frame::Union::H264s(f)) => (CodecKind::H264, &f.frames, false),
            Some(video_frame::Union::Vp9s(f)) => (CodecKind::Vp9, &f.frames, false),
            Some(video_frame::Union::Vp8s(f)) => (CodecKind::Vp8, &f.frames, false),
            Some(video_frame::Union::Av1s(f)) => (CodecKind::Av1, &f.frames, false),
            _ => return false,
        };
        if let Ok(mut c) = self.state.current_codec.write() {
            *c = codec;
        }
        let (w, h) = self.state.current_dimensions();
        let hw = matches!(codec, CodecKind::H264 | CodecKind::Hevc);
        for frame in frames {
            let fid = self.state.frame_seq.fetch_add(1, Ordering::Relaxed);
            self.state.frames_encoded.fetch_add(1, Ordering::Relaxed);
            let capture_us = if frame.pts > 0 {
                (frame.pts as u64) * 1000
            } else {
                now_micros()
            };
            let pkt = pack_video_frame(
                codec,
                frame.key,
                hw,
                i444,
                fid,
                w,
                h,
                capture_us,
                &frame.data,
            );
            self.state.send_binary(pkt);
        }
        true
    }

    fn on_encoded_audio_frame(&self, af: &AudioFrame) -> bool {
        // On desktop `--viewer` mode, let RustDesk's real native audio playback run.
        // On mobile/browser (`host_viewer`), forward Opus frames over WebSocket to WebView.
        if !self.state.host_viewer {
            return false;
        }
        let seq = self.state.audio_seq.fetch_add(1, Ordering::Relaxed);
        let pkt = pack_audio_opus(2, 48, seq, now_micros(), &af.data);
        self.state.send_binary(pkt);
        true
    }

    fn on_peer_clipboard(&self, cb: &Clipboard) -> bool {
        // On desktop `--viewer`, let RustDesk's real OS clipboard sync run natively!
        if !self.state.host_viewer {
            return false;
        }
        let raw = if cb.compress {
            hbb_common::compress::decompress(&cb.content)
        } else {
            cb.content.to_vec()
        };
        match cb.format.enum_value() {
            Ok(ClipboardFormat::Text) => {
                if let Ok(text) = String::from_utf8(raw) {
                    self.state.send_json(json!({
                        "type": "clipboard",
                        "text": text,
                    }));
                }
            }
            Ok(ClipboardFormat::ImagePng) => {
                self.state.send_json(json!({
                    "type": "clipboard",
                    "imagePngBase64": B64.encode(raw),
                }));
            }
            _ => {}
        }
        // Return true so host-side bridge does not echo clipboard back into host's own OS clipboard.
        true
    }
}

fn now_micros() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// Start the loopback HTTP + WebSocket server backed by a real RustDesk `Session<BridgeUi>`.
pub async fn spawn_viewer_bridge(
    cfg: ViewerStart,
    host_viewer: bool,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(u16, tokio::task::JoinHandle<()>)> {
    if !is_valid_token(&cfg.token) {
        return Err(anyhow!("invalid_viewer_token"));
    }
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let state = BridgeState::new(host_viewer, cfg.view_only, cfg.swap_cmd_ctrl);
    let session = Arc::new(Mutex::new(None::<Session<BridgeUi>>));
    let file_session = Arc::new(Mutex::new(None::<Session<BridgeUi>>));
    let cfg = Arc::new(cfg);

    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let _ = stream.set_nodelay(true);
                    let st = state.clone();
                    let sess = session.clone();
                    let fsess = file_session.clone();
                    let c = cfg.clone();
                    tokio::spawn(async move {
                        let _ = handle_http_or_ws(stream, st, sess, fsess, c, host_viewer).await;
                    });
                }
            }
        }
        if let Some(s) = session.lock().ok().and_then(|mut g| g.take()) {
            s.close();
        }
        if let Some(s) = file_session.lock().ok().and_then(|mut g| g.take()) {
            s.close();
        }
    });

    Ok((port, handle))
}

fn ensure_rustdesk_session(
    holder: &Arc<Mutex<Option<Session<BridgeUi>>>>,
    state: &Arc<BridgeState>,
    cfg: &ViewerStart,
) -> Session<BridgeUi> {
    let mut guard = holder.lock().unwrap();
    if let Some(existing) = guard.as_ref() {
        return existing.clone();
    }
    let mut session = Session::<BridgeUi>::default();
    session.ui_handler = BridgeUi {
        state: state.clone(),
        is_file: false,
    };
    session.password = cfg.password.clone();
    {
        let mut lc = session.lc.write().unwrap();
        let target = format!("127.0.0.1:{}", cfg.target_port);
        lc.initialize(
            target,
            ConnType::DEFAULT_CONN,
            None,
            false,
            None,
            Some(cfg.password.clone()),
            None,
            "",
        );
        if cfg.fps >= 5 {
            *lc.custom_fps.lock().unwrap() = Some(cfg.fps as usize);
        }
        if let Some(pref) = &cfg.preferred_codec {
            if !pref.is_empty() && pref != "auto" {
                let mapped = match pref.as_str() {
                    "hevc" => "h265",
                    other => other,
                };
                lc.set_option("codec-preference".into(), mapped.into());
            }
        }
    }
    if cfg.view_only && !session.get_toggle_option("view-only".to_string()) {
        session.toggle_option("view-only".to_string());
    }
    // Always subscribe to RustDesk's real cursor shape + position stream so remote
    // cursors render natively on Windows, macOS, and Linux (including view-only mode).
    if !session.get_toggle_option("show-remote-cursor".to_string()) {
        session.toggle_option("show-remote-cursor".to_string());
    }
    if !cfg.audio && !session.get_toggle_option("disable-audio".to_string()) {
        session.toggle_option("disable-audio".to_string());
    }
    if (!cfg.clipboard || cfg.view_only)
        && !session.get_toggle_option("disable-clipboard".to_string())
    {
        session.toggle_option("disable-clipboard".to_string());
    }
    let session_for_loop = session.clone();
    std::thread::Builder::new()
        .name("openbitfun-rustdesk-client".into())
        .spawn(move || {
            io_loop(session_for_loop, 0);
        })
        .ok();
    *guard = Some(session.clone());
    if let Ok(mut sr) = state.session_ref.write() {
        *sr = Some(session.clone());
    }
    session
}

async fn ensure_file_session(
    holder: &Arc<Mutex<Option<Session<BridgeUi>>>>,
    state: &Arc<BridgeState>,
    cfg: &ViewerStart,
) -> Result<Session<BridgeUi>> {
    let session = {
        let mut guard = holder.lock().unwrap();
        if let Some(existing) = guard.as_ref() {
            existing.clone()
        } else {
            let mut s = Session::<BridgeUi>::default();
            s.ui_handler = BridgeUi {
                state: state.clone(),
                is_file: true,
            };
            s.password = cfg.password.clone();
            {
                let mut lc = s.lc.write().unwrap();
                let target = format!("127.0.0.1:{}", cfg.target_port);
                lc.initialize(
                    target,
                    ConnType::FILE_TRANSFER,
                    None,
                    false,
                    None,
                    Some(cfg.password.clone()),
                    None,
                    "",
                );
            }
            let s_loop = s.clone();
            std::thread::Builder::new()
                .name("openbitfun-rustdesk-files".into())
                .spawn(move || {
                    io_loop(s_loop, 0);
                })
                .ok();
            *guard = Some(s.clone());
            if let Ok(mut sr) = state.file_session_ref.write() {
                *sr = Some(s.clone());
            }
            s
        }
    };
    if !state.file_ready.load(Ordering::Acquire) {
        let notified = state.file_ready_notify.notified();
        if !state.file_ready.load(Ordering::Acquire) {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), notified).await;
        }
    }
    Ok(session)
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum WsClientMsg {
    #[serde(rename_all = "camelCase")]
    Hello {
        protocol: u8,
        token: String,
        #[serde(default)]
        codecs: Vec<String>,
        #[serde(default)]
        preferred_codec: Option<String>,
        #[serde(default)]
        mac_keyboard: Option<bool>,
        #[serde(default)]
        width: u32,
        #[serde(default)]
        height: u32,
    },
    #[serde(rename_all = "camelCase")]
    Mouse {
        action: String,
        #[serde(default)]
        x: f64,
        #[serde(default)]
        y: f64,
        #[serde(default)]
        dx: f64,
        #[serde(default)]
        dy: f64,
        #[serde(default)]
        button: u8,
    },
    #[serde(rename_all = "camelCase")]
    Key {
        down: bool,
        code: String,
        #[serde(default)]
        key: Option<String>,
        #[serde(default)]
        ctrl: bool,
        #[serde(default)]
        shift: bool,
        #[serde(default)]
        alt: bool,
        #[serde(default)]
        meta: bool,
    },
    #[serde(rename_all = "camelCase")]
    Text { text: String },
    #[serde(rename_all = "camelCase")]
    Shortcut { action: String },
    #[serde(rename_all = "camelCase")]
    Touch {
        #[serde(default)]
        cancelled: bool,
        #[serde(default)]
        contacts: Vec<TouchPt>,
    },
    #[serde(rename_all = "camelCase")]
    Quality {
        max_width: u32,
        max_height: u32,
        target_fps: u32,
        bitrate_kbps: u32,
    },
    #[serde(rename_all = "camelCase")]
    Codec { codec: String },
    #[serde(rename_all = "camelCase")]
    Viewport { width: u32, height: u32 },
    #[serde(rename_all = "camelCase")]
    Display { id: u32 },
    #[serde(rename_all = "camelCase")]
    Audio { enabled: bool },
    #[serde(rename_all = "camelCase")]
    Clipboard { enabled: bool },
    #[serde(rename_all = "camelCase")]
    ClipboardSet {
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        image_png_base64: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    FileList {
        #[serde(default)]
        path: String,
        #[serde(default)]
        show_hidden: bool,
    },
    #[serde(rename_all = "camelCase")]
    FileMkdir { path: String },
    #[serde(rename_all = "camelCase")]
    FileRemove { path: String, is_dir: bool },
    #[serde(rename_all = "camelCase")]
    FileCancel { id: i32 },
    #[serde(rename_all = "camelCase")]
    Paused { paused: bool },
    #[serde(rename_all = "camelCase")]
    Fallback {
        #[serde(default)]
        failed_codec: Option<String>,
    },
    Release,
    #[serde(rename_all = "camelCase")]
    Presented {
        #[serde(default)]
        width: u32,
        #[serde(default)]
        height: u32,
    },
    Close,
}

#[derive(Deserialize)]
struct TouchPt {
    x: u16,
    y: u16,
}

fn is_loopback_host(val: &str) -> bool {
    let host = val
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .trim_start_matches("ws://")
        .trim_start_matches("wss://")
        .split('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

async fn handle_http_or_ws(
    mut stream: TcpStream,
    state: Arc<BridgeState>,
    session_holder: Arc<Mutex<Option<Session<BridgeUi>>>>,
    file_session_holder: Arc<Mutex<Option<Session<BridgeUi>>>>,
    cfg: Arc<ViewerStart>,
    host_viewer: bool,
) -> Result<()> {
    // Peek request line & headers to distinguish WebSocket upgrade vs static/API HTTP.
    let mut peek_buf = vec![0u8; 8192];
    let n = stream.peek(&mut peek_buf).await?;
    if n == 0 {
        return Ok(());
    }
    let header_str = String::from_utf8_lossy(&peek_buf[..n]);
    let first_line = header_str.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let is_ws = header_str
        .to_ascii_lowercase()
        .contains("upgrade: websocket");

    if is_ws && target.starts_with("/stream") {
        let ws = accept_hdr_async(stream, |req: &Request, resp: Response| {
            let host_ok = req
                .headers()
                .get("host")
                .and_then(|v| v.to_str().ok())
                .is_some_and(is_loopback_host);
            let origin_ok = req
                .headers()
                .get("origin")
                .and_then(|v| v.to_str().ok())
                .map_or(true, is_loopback_host);
            if !host_ok || !origin_ok {
                let mut err = ErrorResponse::new(Some("Forbidden".into()));
                *err.status_mut() = StatusCode::FORBIDDEN;
                return Err(err);
            }
            Ok(resp)
        })
        .await?;
        return handle_ws_client(ws, state, session_holder, file_session_holder, cfg, host_viewer).await;
    }

    // Consume HTTP headers from stream.
    let (req_headers, mut body_prefix) = read_http_request_head(&mut stream).await?;
    let host_ok = req_headers
        .get("host")
        .is_some_and(|h| is_loopback_host(h));
    if !host_ok {
        write_http(&mut stream, 403, "text/plain", b"Forbidden").await?;
        return Ok(());
    }

    let (path_only, query) = target.split_once('?').unwrap_or((target, ""));

    // Token-authenticated RustDesk FileManager HTTP endpoints for upload & download.
    if method == "POST" && path_only == "/api/files/upload" {
        let token = req_headers.get("x-token").map(String::as_str).unwrap_or("");
        if !constant_time_eq(token, &cfg.token) || state.view_only {
            write_http(&mut stream, 403, "application/json", br#"{"error":"forbidden"}"#).await?;
            return Ok(());
        }
        let content_len: usize = req_headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if content_len > 512 * 1024 * 1024 {
            write_http(&mut stream, 413, "application/json", br#"{"error":"file_too_large"}"#).await?;
            return Ok(());
        }
        let params = parse_query(query);
        let remote_dir = params.get("dir").cloned().unwrap_or_default();
        let raw_name = params.get("name").cloned().unwrap_or_else(|| "upload.bin".into());
        let safe_name = std::path::Path::new(&raw_name)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("upload.bin")
            .to_string();

        let temp_dir = std::env::temp_dir().join(format!("obf-rd-up-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&temp_dir)?;
        let temp_file = temp_dir.join(&safe_name);
        let mut f = tokio::fs::File::create(&temp_file).await?;
        let mut written = 0usize;
        if !body_prefix.is_empty() {
            let take = body_prefix.len().min(content_len);
            f.write_all(&body_prefix[..take]).await?;
            written += take;
            body_prefix.clear();
        }
        let mut chunk = vec![0u8; 64 * 1024];
        while written < content_len {
            let to_read = (content_len - written).min(chunk.len());
            let r = stream.read(&mut chunk[..to_read]).await?;
            if r == 0 {
                break;
            }
            f.write_all(&chunk[..r]).await?;
            written += r;
        }
        f.flush().await?;
        drop(f);

        let session = ensure_file_session(&file_session_holder, &state, &cfg).await?;
        let job_id = state.alloc_job_id();
        state
            .upload_temps
            .lock()
            .unwrap()
            .insert(job_id, temp_file.clone());
        let to_path = if remote_dir.is_empty() {
            safe_name.clone()
        } else {
            format!("{}/{}", remote_dir.trim_end_matches(['/', '\\']), safe_name)
        };
        session.send_files(
            job_id,
            JobType::Generic as i32,
            temp_file.to_string_lossy().to_string(),
            to_path,
            0,
            false,
            false, // Controller -> Host upload via real RustDesk FileManager!
        );
        let body = serde_json::to_vec(&json!({ "ok": true, "id": job_id, "bytes": written }))?;
        write_http(&mut stream, 200, "application/json", &body).await?;
        return Ok(());
    }

    if method == "GET" && path_only == "/api/files/download" {
        let token = req_headers.get("x-token").map(String::as_str).unwrap_or("");
        if !constant_time_eq(token, &cfg.token) || state.view_only {
            write_http(&mut stream, 403, "application/json", br#"{"error":"forbidden"}"#).await?;
            return Ok(());
        }
        let params = parse_query(query);
        let Some(remote_path) = params.get("path").cloned().filter(|p| !p.is_empty()) else {
            write_http(&mut stream, 400, "application/json", br#"{"error":"missing_path"}"#).await?;
            return Ok(());
        };
        let fname = std::path::Path::new(&remote_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("download.bin")
            .to_string();
        let temp_dir = std::env::temp_dir().join(format!("obf-rd-dl-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&temp_dir)?;
        let local_target = temp_dir.join(&fname);

        let session = ensure_file_session(&file_session_holder, &state, &cfg).await?;
        let job_id = state.alloc_job_id();
        let (tx, rx) = oneshot::channel();
        state
            .download_waiters
            .lock()
            .unwrap()
            .insert(job_id, (local_target.clone(), tx));
        session.send_files(
            job_id,
            JobType::Generic as i32,
            remote_path,
            local_target.to_string_lossy().to_string(),
            0,
            false,
            true, // Host -> Controller download via real RustDesk FileManager!
        );
        match tokio::time::timeout(std::time::Duration::from_secs(120), rx).await {
            Ok(Ok(Ok(path))) => {
                let data = tokio::fs::read(&path).await.unwrap_or_default();
                let _ = std::fs::remove_dir_all(&temp_dir);
                write_http_download(&mut stream, &fname, &data).await?;
            }
            _ => {
                let _ = std::fs::remove_dir_all(&temp_dir);
                write_http(&mut stream, 500, "application/json", br#"{"error":"download_failed"}"#).await?;
            }
        }
        return Ok(());
    }

    // Serve embedded static Web Viewer assets.
    let (content_type, body): (&str, &[u8]) = match path_only {
        "/" | "/index.html" => ("text/html; charset=utf-8", ASSET_INDEX_HTML.as_bytes()),
        "/viewer.css" => ("text/css; charset=utf-8", ASSET_VIEWER_CSS.as_bytes()),
        "/proto.js" => ("application/javascript; charset=utf-8", ASSET_PROTO_JS.as_bytes()),
        "/video-stream.js" => ("application/javascript; charset=utf-8", ASSET_VIDEO_JS.as_bytes()),
        "/sound.js" => ("application/javascript; charset=utf-8", ASSET_SOUND_JS.as_bytes()),
        "/audio-worklet.js" => ("application/javascript; charset=utf-8", ASSET_WORKLET_JS.as_bytes()),
        "/input.js" => ("application/javascript; charset=utf-8", ASSET_INPUT_JS.as_bytes()),
        "/controls.js" => ("application/javascript; charset=utf-8", ASSET_CONTROLS_JS.as_bytes()),
        "/viewer.js" => ("application/javascript; charset=utf-8", ASSET_VIEWER_JS.as_bytes()),
        "/favicon.ico" => {
            write_http(&mut stream, 204, "image/x-icon", b"").await?;
            return Ok(());
        }
        _ => {
            write_http(&mut stream, 404, "text/plain", b"Not Found").await?;
            return Ok(());
        }
    };
    write_http(&mut stream, 200, content_type, body).await?;
    Ok(())
}

async fn handle_ws_client(
    ws: tokio_tungstenite::WebSocketStream<TcpStream>,
    state: Arc<BridgeState>,
    session_holder: Arc<Mutex<Option<Session<BridgeUi>>>>,
    file_session_holder: Arc<Mutex<Option<Session<BridgeUi>>>>,
    cfg: Arc<ViewerStart>,
    host_viewer: bool,
) -> Result<()> {
    let (mut sink, mut source) = ws.split();

    // First message MUST be a valid authenticated Hello with the 64-hex token.
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), source.next())
        .await
        .map_err(|_| anyhow!("hello_timeout"))?
        .ok_or_else(|| anyhow!("closed_before_hello"))??;
    let WsMessage::Text(hello_text) = first else {
        return Ok(());
    };
    let Ok(WsClientMsg::Hello {
        protocol,
        token,
        codecs,
        preferred_codec,
        mac_keyboard,
        width: _,
        height: _,
    }) = serde_json::from_str::<WsClientMsg>(&hello_text)
    else {
        return Ok(());
    };
    if protocol != PROTOCOL || !constant_time_eq(&token, &cfg.token) {
        let _ = sink
            .send(WsMessage::Text(
                json!({ "type": "error", "code": "invalid_viewer_token" })
                    .to_string()
                    .into(),
            ))
            .await;
        return Ok(());
    }

    if let Some(is_mac) = mac_keyboard {
        state.controller_is_mac.store(is_mac, Ordering::Relaxed);
    }

    // Choose WebCodecs passthrough if viewer supports any video codec besides JPEG.
    let has_webcodecs = codecs.iter().any(|c| c != "jpeg" && c != "opus");
    state
        .passthrough_video
        .store(has_webcodecs, Ordering::Relaxed);
    if !codecs.is_empty() {
        if let Ok(mut vc) = state.viewer_codecs.write() {
            *vc = codecs.clone();
        }
    }
    let init_pref = preferred_codec
        .as_deref()
        .or(cfg.preferred_codec.as_deref())
        .unwrap_or("auto")
        .to_string();
    if let Ok(mut p) = state.preferred_codec.write() {
        *p = init_pref.clone();
    }

    let session = ensure_rustdesk_session(&session_holder, &state, &cfg);
    apply_codec_preference(&session, &state, &init_pref);

    let host_codecs: Vec<String> = supported_codecs()
        .into_iter()
        .map(|c| c.as_str().to_string())
        .collect();
    let displays = state.displays.read().unwrap().clone();
    let active = state.active_display.load(Ordering::Relaxed);
    let platform = state.peer_platform.read().unwrap().clone();
    let cur_codec = state.current_codec.read().unwrap().as_str().to_string();
    let cursor_embedded = state.cursor_embedded.load(Ordering::Relaxed);

    let hello_reply = json!({
        "type": "hello",
        "protocol": PROTOCOL,
        "engine": ENGINE_NAME,
        "platform": platform,
        "codec": cur_codec,
        "codecs": host_codecs,
        "audio": cfg.audio,
        "viewOnly": state.view_only,
        "nativeTouch": false,
        "hostViewer": host_viewer,
        "cursorEmbedded": cursor_embedded,
        "layout": {
            "active": active,
            "displays": displays,
        },
    });
    sink.send(WsMessage::Text(hello_reply.to_string().into())).await?;

    // Replay cached RustDesk cursor bitmaps and active cursor shape to the new viewer.
    let cached_cursors: Vec<CachedCursor> = state
        .cursors
        .read()
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default();
    for c in cached_cursors {
        let msg = json!({
            "type": "cursorData",
            "id": c.id,
            "hotx": c.hotx,
            "hoty": c.hoty,
            "width": c.width,
            "height": c.height,
            "pngBase64": c.png_base64,
        });
        let _ = sink.send(WsMessage::Text(msg.to_string().into())).await;
    }
    if let Some(cur_id) = state.current_cursor_id.read().ok().and_then(|g| g.clone()) {
        let _ = sink
            .send(WsMessage::Text(
                json!({ "type": "cursorId", "id": cur_id }).to_string().into(),
            ))
            .await;
    }
    if let Some((cx, cy)) = state.cursor_pos.read().ok().and_then(|g| *g) {
        let _ = sink
            .send(WsMessage::Text(
                json!({ "type": "cursorPos", "x": cx, "y": cy })
                    .to_string()
                    .into(),
            ))
            .await;
    }

    // Request a fresh keyframe immediately so the newly attached WebView renders at once.
    session.refresh_video(active as i32);

    let mut rx = state.ws_tx.subscribe();
    let (direct_tx, mut direct_rx) = mpsc::channel::<OutboundWs>(64);

    let writer = tokio::spawn(async move {
        loop {
            let next = tokio::select! {
                biased;
                msg = direct_rx.recv() => match msg {
                    Some(m) => m,
                    None => break,
                },
                msg = rx.recv() => match msg {
                    Ok(m) => m,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            };
            let ws_msg = match next {
                OutboundWs::Text(t) => WsMessage::Text(t.into()),
                OutboundWs::Binary(b) => WsMessage::Binary(b.into()),
            };
            if sink.send(ws_msg).await.is_err() {
                break;
            }
        }
    });

    let mut held_mods = ModState::default();
    while let Some(frame) = source.next().await {
        let Ok(msg) = frame else { break };
        match msg {
            WsMessage::Binary(bytes) => {
                if bytes.first() == Some(&PKT_KEYFRAME_REQ) {
                    session.refresh_video(state.active_display.load(Ordering::Relaxed) as i32);
                } else if bytes.first() == Some(&PKT_FRAME_ACK) {
                    if let Some((_fid, decode_ms)) = parse_frame_ack(&bytes) {
                        state.frames_presented.fetch_add(1, Ordering::Relaxed);
                        if decode_ms > 0.0 {
                            if let Ok(mut d) = state.last_decode_ms.lock() {
                                *d = if *d == 0.0 { decode_ms } else { *d * 0.75 + decode_ms * 0.25 };
                            }
                        }
                    }
                }
            }
            WsMessage::Text(text) => {
                let Ok(cmd) = serde_json::from_str::<WsClientMsg>(&text) else {
                    continue;
                };
                match cmd {
                    WsClientMsg::Mouse {
                        action,
                        x,
                        y,
                        dx,
                        dy,
                        button,
                    } if !state.view_only => {
                        forward_mouse(&session, &state, &action, x, y, dx, dy, button, &held_mods);
                    }
                    WsClientMsg::Key {
                        down,
                        code,
                        key,
                        ctrl,
                        shift,
                        alt,
                        meta,
                    } if !state.view_only => {
                        held_mods.update(&code, down);
                        let peer_is_mac = state.peer_platform.read().unwrap().as_str() == "macos";
                        let controller_is_mac = state.controller_is_mac.load(Ordering::Relaxed);
                        let effective_swap =
                            state.swap_cmd_ctrl && (controller_is_mac != peer_is_mac);
                        forward_key(
                            &session,
                            down,
                            &code,
                            key.as_deref(),
                            ctrl,
                            shift,
                            alt,
                            meta,
                            effective_swap,
                            peer_is_mac,
                        );
                    }
                    WsClientMsg::Text { text } if !state.view_only => {
                        if !text.is_empty() && text.len() <= 4096 {
                            let mut ke = KeyEvent::new();
                            ke.set_seq(text);
                            session.send_key_event(&ke);
                        }
                    }
                    WsClientMsg::Shortcut { action } if !state.view_only => {
                        let peer_is_mac = state.peer_platform.read().unwrap().as_str() == "macos";
                        forward_shortcut(&session, &action, peer_is_mac);
                    }
                    WsClientMsg::Touch {
                        cancelled,
                        contacts,
                    } if !state.view_only => {
                        if cancelled || contacts.is_empty() {
                            session.send_mouse(
                                (MOUSE_BUTTON_LEFT << 3) | MOUSE_TYPE_UP,
                                0,
                                0,
                                false,
                                false,
                                false,
                                false,
                            );
                        } else if let Some(pt) = contacts.first() {
                            let nx = (pt.x as f64) / 65535.0;
                            let ny = (pt.y as f64) / 65535.0;
                            forward_mouse(&session, &state, "move", nx, ny, 0.0, 0.0, 0, &held_mods);
                            forward_mouse(&session, &state, "down", nx, ny, 0.0, 0.0, 0, &held_mods);
                        }
                    }
                    WsClientMsg::Quality {
                        max_width: _,
                        max_height: _,
                        target_fps,
                        bitrate_kbps,
                    } => {
                        if target_fps >= 5 {
                            session.set_custom_fps(target_fps.clamp(5, 120) as i32);
                        } else {
                            // Reset to RustDesk's native default FPS ceiling (adaptive VideoQoS stays active).
                            session.set_custom_fps(crate::server::video_qos::FPS as i32);
                        }
                        let q_level = if bitrate_kbps == 0 {
                            "balanced"
                        } else if bitrate_kbps >= 15000 {
                            "best"
                        } else if bitrate_kbps <= 2500 {
                            "low"
                        } else {
                            "balanced"
                        };
                        session.save_image_quality(q_level.to_string());
                    }
                    WsClientMsg::Codec { codec } => {
                        apply_codec_preference(&session, &state, &codec);
                    }
                    WsClientMsg::Viewport { .. } => {
                        // Never silently clamp stream resolution to window viewport; let RustDesk
                        // VideoQoS adapt resolution/FPS/bitrate natively.
                    }
                    WsClientMsg::Display { id } => {
                        session.switch_display(id as i32);
                    }
                    WsClientMsg::Audio { enabled } => {
                        let currently_disabled =
                            session.get_toggle_option("disable-audio".to_string());
                        if currently_disabled == enabled {
                            session.toggle_option("disable-audio".to_string());
                        }
                    }
                    WsClientMsg::Clipboard { enabled } => {
                        let want_disabled = !enabled || state.view_only;
                        let currently_disabled =
                            session.get_toggle_option("disable-clipboard".to_string());
                        if currently_disabled != want_disabled {
                            session.toggle_option("disable-clipboard".to_string());
                        }
                    }
                    WsClientMsg::ClipboardSet {
                        text,
                        image_png_base64,
                    } if !state.view_only => {
                        if let Some(txt) = text {
                            let mut cb = Clipboard::new();
                            cb.format = ClipboardFormat::Text.into();
                            cb.content = txt.into_bytes().into();
                            let mut msg = Message::new();
                            msg.set_clipboard(cb);
                            session.send(Data::Message(msg));
                        } else if let Some(b64) = image_png_base64 {
                            if let Ok(png) = B64.decode(b64) {
                                let mut cb = Clipboard::new();
                                cb.format = ClipboardFormat::ImagePng.into();
                                cb.content = png.into();
                                let mut msg = Message::new();
                                msg.set_clipboard(cb);
                                session.send(Data::Message(msg));
                            }
                        }
                    }
                    WsClientMsg::FileList { path, show_hidden } if !state.view_only => {
                        if let Ok(fsess) = ensure_file_session(&file_session_holder, &state, &cfg).await {
                            fsess.read_remote_dir(path, show_hidden);
                        }
                    }
                    WsClientMsg::FileMkdir { path } if !state.view_only => {
                        if let Ok(fsess) = ensure_file_session(&file_session_holder, &state, &cfg).await {
                            let id = state.alloc_job_id();
                            fsess.create_dir(id, path, true);
                        }
                    }
                    WsClientMsg::FileRemove { path, is_dir } if !state.view_only => {
                        if let Ok(fsess) = ensure_file_session(&file_session_holder, &state, &cfg).await {
                            let id = state.alloc_job_id();
                            if is_dir {
                                fsess.remove_dir_all(id, path, true, true);
                            } else {
                                fsess.remove_file(id, path, 0, true);
                            }
                        }
                    }
                    WsClientMsg::FileCancel { id } if !state.view_only => {
                        if let Ok(fsess) = ensure_file_session(&file_session_holder, &state, &cfg).await {
                            fsess.cancel_job(id);
                        }
                    }
                    WsClientMsg::Fallback { failed_codec } => {
                        if failed_codec.as_deref() == Some("jpeg") {
                            let _ = direct_tx
                                .send(OutboundWs::Text(
                                    json!({ "type": "error", "code": "decoder_unavailable" })
                                        .to_string(),
                                ))
                                .await;
                        } else {
                            // Step down to VP9 -> VP8 -> decoded JPEG fallback.
                            let next = match failed_codec.as_deref() {
                                Some("hevc") | Some("h265") => "h264",
                                Some("h264") => "vp9",
                                Some("vp9") => "vp8",
                                _ => "jpeg",
                            };
                            apply_codec_preference(&session, &state, next);
                        }
                    }
                    WsClientMsg::Release => {
                        held_mods = ModState::default();
                        release_modifiers(&session);
                    }
                    WsClientMsg::Close => break,
                    _ => {}
                }
            }
            WsMessage::Close(_) => break,
            _ => {}
        }
    }

    release_modifiers(&session);
    emit_event(&Event::Detached);
    drop(direct_tx);
    writer.abort();
    Ok(())
}

fn send_supported_decoding(session: &Session<BridgeUi>, state: &Arc<BridgeState>) {
    let viewer_codecs = state
        .viewer_codecs
        .read()
        .map(|v| v.clone())
        .unwrap_or_default();
    let pref = state
        .preferred_codec
        .read()
        .map(|v| v.clone())
        .unwrap_or_else(|_| "auto".to_string());
    let passthrough = state.passthrough_video.load(Ordering::Relaxed);

    let has = |names: &[&str]| {
        if !passthrough {
            return true;
        }
        if viewer_codecs.is_empty() {
            return true;
        }
        viewer_codecs
            .iter()
            .any(|c| names.iter().any(|n| c.eq_ignore_ascii_case(n)))
    };

    let prefer = match pref.as_str() {
        "hevc" | "h265" => PreferCodec::H265,
        "h264" => PreferCodec::H264,
        "vp9" => PreferCodec::VP9,
        "vp8" => PreferCodec::VP8,
        "av1" => PreferCodec::AV1,
        _ => PreferCodec::Auto,
    };

    let decoding = SupportedDecoding {
        ability_vp8: if has(&["vp8"]) { 1 } else { 0 },
        ability_vp9: if has(&["vp9"]) { 1 } else { 0 },
        ability_av1: if has(&["av1"]) { 1 } else { 0 },
        ability_h264: if has(&["h264"]) { 1 } else { 0 },
        ability_h265: if has(&["hevc", "h265"]) { 1 } else { 0 },
        i444: hbb_common::protobuf::MessageField::some(CodecAbility {
            vp9: false,
            av1: false,
            ..Default::default()
        }),
        prefer: prefer.into(),
        prefer_chroma: Chroma::I420.into(),
        ..Default::default()
    };

    let mut misc = Misc::new();
    misc.set_option(OptionMessage {
        supported_decoding: hbb_common::protobuf::MessageField::some(decoding),
        ..Default::default()
    });
    let mut msg = Message::new();
    msg.set_misc(misc);
    session.send(Data::Message(msg));
}

fn apply_codec_preference(session: &Session<BridgeUi>, state: &Arc<BridgeState>, codec: &str) {
    let low = codec.trim().to_ascii_lowercase();
    if low == "jpeg" {
        state.passthrough_video.store(false, Ordering::Relaxed);
        if let Ok(mut p) = state.preferred_codec.write() {
            *p = "vp9".to_string();
        }
        send_supported_decoding(session, state);
        session.refresh_video(state.active_display.load(Ordering::Relaxed) as i32);
        return;
    }
    state.passthrough_video.store(true, Ordering::Relaxed);
    let rd_name = match low.as_str() {
        "hevc" | "h265" => "h265",
        "h264" => "h264",
        "vp9" => "vp9",
        "vp8" => "vp8",
        "av1" => "av1",
        _ => "auto",
    };
    if let Ok(mut p) = state.preferred_codec.write() {
        *p = rd_name.to_string();
    }
    session.set_option("codec-preference".to_string(), rd_name.to_string());
    send_supported_decoding(session, state);
    session.refresh_video(state.active_display.load(Ordering::Relaxed) as i32);
}

#[derive(Default)]
struct ModState {
    ctrl: bool,
    shift: bool,
    alt: bool,
    meta: bool,
}

impl ModState {
    fn update(&mut self, code: &str, down: bool) {
        match code {
            "ControlLeft" | "ControlRight" => self.ctrl = down,
            "ShiftLeft" | "ShiftRight" => self.shift = down,
            "AltLeft" | "AltRight" => self.alt = down,
            "MetaLeft" | "MetaRight" | "OSLeft" | "OSRight" => self.meta = down,
            _ => {}
        }
    }
}

pub(crate) fn encode_cursor_png(cd: &CursorData) -> Option<CachedCursor> {
    use image::ImageEncoder;
    let src_w = u32::try_from(cd.width).ok()?;
    let src_h = u32::try_from(cd.height).ok()?;
    if src_w == 0 || src_h == 0 || src_w > 512 || src_h > 512 {
        return None;
    }
    let expected = (src_w as usize).checked_mul(src_h as usize)?.checked_mul(4)?;
    if cd.colors.len() < expected {
        return None;
    }
    let rgba_buf = cd.colors[..expected].to_vec();
    let img = image::RgbaImage::from_raw(src_w, src_h, rgba_buf)?;

    // Browsers cap CSS `cursor: url(...)` images at 128px (and some WebViews at 64px).
    // Scale oversized HiDPI cursors cleanly down to <= 64px while preserving hotspot ratio.
    const MAX_CSS_CURSOR: u32 = 64;
    let (out_img, hotx, hoty) = if src_w > MAX_CSS_CURSOR || src_h > MAX_CSS_CURSOR {
        let ratio = (MAX_CSS_CURSOR as f64 / src_w.max(src_h) as f64).min(1.0);
        let dst_w = ((src_w as f64) * ratio).round().clamp(1.0, MAX_CSS_CURSOR as f64) as u32;
        let dst_h = ((src_h as f64) * ratio).round().clamp(1.0, MAX_CSS_CURSOR as f64) as u32;
        let resized = image::imageops::resize(
            &img,
            dst_w,
            dst_h,
            image::imageops::FilterType::Triangle,
        );
        let hx = ((cd.hotx as f64) * ratio)
            .round()
            .clamp(0.0, (dst_w.saturating_sub(1)) as f64) as i32;
        let hy = ((cd.hoty as f64) * ratio)
            .round()
            .clamp(0.0, (dst_h.saturating_sub(1)) as f64) as i32;
        (resized, hx, hy)
    } else {
        let hx = cd.hotx.clamp(0, src_w.saturating_sub(1) as i32);
        let hy = cd.hoty.clamp(0, src_h.saturating_sub(1) as i32);
        (img, hx, hy)
    };

    let mut png = Vec::with_capacity(2048);
    let enc = image::codecs::png::PngEncoder::new(&mut png);
    enc.write_image(
        out_img.as_raw(),
        out_img.width(),
        out_img.height(),
        image::ColorType::Rgba8,
    )
    .ok()?;

    Some(CachedCursor {
        id: cd.id.to_string(),
        hotx,
        hoty,
        width: out_img.width(),
        height: out_img.height(),
        png_base64: B64.encode(png),
    })
}

pub(crate) fn compute_input_bounds(
    ox: i32,
    oy: i32,
    w: i32,
    h: i32,
    scale: f64,
    peer_platform: &str,
) -> (i32, i32, f64, f64) {
    let eff_scale = if peer_platform == "linux" && scale > 1.0 {
        scale
    } else {
        1.0
    };
    let wire_w = ((w.max(2) as f64) / eff_scale).floor().max(1.0);
    let wire_h = ((h.max(2) as f64) / eff_scale).floor().max(1.0);
    (ox, oy, wire_w, wire_h)
}

pub(crate) fn norm_to_wire_mouse(
    nx: f64,
    ny: f64,
    ox: i32,
    oy: i32,
    w: i32,
    h: i32,
    scale: f64,
    peer_platform: &str,
) -> (i32, i32) {
    let (ox, oy, wire_w, wire_h) = compute_input_bounds(ox, oy, w, h, scale, peer_platform);
    // Match official RustDesk `input_model.dart`: Windows accepts `[0, width]` for edge snapping;
    // macOS / Linux use `[0, width - 1]` (and macOS server `Retina::on_mouse_event` requires
    // `x < d.x + d.width`, `y < d.y + d.height` before dividing by `d.scale`).
    let peer_is_windows = peer_platform == "windows";
    let max_x = if peer_is_windows {
        wire_w
    } else {
        (wire_w - 1.0).max(0.0)
    };
    let max_y = if peer_is_windows {
        wire_h
    } else {
        (wire_h - 1.0).max(0.0)
    };
    let px = ox + (nx.clamp(0.0, 1.0) * max_x).round() as i32;
    let py = oy + (ny.clamp(0.0, 1.0) * max_y).round() as i32;
    (px, py)
}

pub(crate) fn wire_cursor_to_norm(
    cx: i32,
    cy: i32,
    ox: i32,
    oy: i32,
    w: i32,
    h: i32,
    scale: f64,
    peer_platform: &str,
) -> (f64, f64) {
    let (ox, oy, wire_w, wire_h) = compute_input_bounds(ox, oy, w, h, scale, peer_platform);
    let peer_is_windows = peer_platform == "windows";
    let denom_x = if peer_is_windows {
        wire_w
    } else {
        (wire_w - 1.0).max(1.0)
    };
    let denom_y = if peer_is_windows {
        wire_h
    } else {
        (wire_h - 1.0).max(1.0)
    };
    let nx = ((cx - ox) as f64 / denom_x).clamp(0.0, 1.0);
    let ny = ((cy - oy) as f64 / denom_y).clamp(0.0, 1.0);
    (nx, ny)
}

fn forward_mouse(
    session: &Session<BridgeUi>,
    state: &Arc<BridgeState>,
    action: &str,
    x: f64,
    y: f64,
    dx: f64,
    dy: f64,
    button: u8,
    mods: &ModState,
) {
    let (ox, oy, w, h, scale) = *state.display_bounds.read().unwrap();
    let platform = state
        .peer_platform
        .read()
        .map(|p| p.clone())
        .unwrap_or_default();
    let (px, py) = norm_to_wire_mouse(x, y, ox, oy, w, h, scale, &platform);
    let btn_mask = match button {
        0 => MOUSE_BUTTON_LEFT,
        1 => MOUSE_BUTTON_WHEEL,
        2 => MOUSE_BUTTON_RIGHT,
        3 => MOUSE_BUTTON_BACK,
        4 => MOUSE_BUTTON_FORWARD,
        _ => MOUSE_BUTTON_LEFT,
    };
    match action {
        "move" => {
            session.send_mouse(MOUSE_TYPE_MOVE, px, py, mods.alt, mods.ctrl, mods.shift, mods.meta);
        }
        "moveBy" => {
            session.send_mouse(
                MOUSE_TYPE_MOVE_RELATIVE,
                dx.round() as i32,
                dy.round() as i32,
                mods.alt,
                mods.ctrl,
                mods.shift,
                mods.meta,
            );
        }
        "down" => {
            session.send_mouse(
                (btn_mask << 3) | MOUSE_TYPE_DOWN,
                px,
                py,
                mods.alt,
                mods.ctrl,
                mods.shift,
                mods.meta,
            );
        }
        "up" => {
            session.send_mouse(
                (btn_mask << 3) | MOUSE_TYPE_UP,
                px,
                py,
                mods.alt,
                mods.ctrl,
                mods.shift,
                mods.meta,
            );
        }
        "scroll" => {
            let sx = dx.round().clamp(-30.0, 30.0) as i32;
            let sy = dy.round().clamp(-30.0, 30.0) as i32;
            if sx != 0 || sy != 0 {
                session.send_mouse(
                    MOUSE_TYPE_WHEEL,
                    sx,
                    sy,
                    mods.alt,
                    mods.ctrl,
                    mods.shift,
                    mods.meta,
                );
            }
        }
        _ => {}
    }
}

fn forward_key(
    session: &Session<BridgeUi>,
    down: bool,
    code: &str,
    key_str: Option<&str>,
    ctrl: bool,
    shift: bool,
    alt: bool,
    meta: bool,
    swap_cmd_ctrl: bool,
    peer_is_mac: bool,
) {
    let mut ke = KeyEvent::new();
    ke.down = down;
    ke.mode = KeyboardMode::Legacy.into();

    let (eff_ctrl, eff_meta) = if swap_cmd_ctrl {
        (meta, ctrl)
    } else {
        (ctrl, meta)
    };
    if eff_ctrl {
        ke.modifiers.push(ControlKey::Control.into());
    }
    if shift {
        ke.modifiers.push(ControlKey::Shift.into());
    }
    if alt {
        ke.modifiers.push(ControlKey::Alt.into());
    }
    if eff_meta {
        ke.modifiers.push(ControlKey::Meta.into());
    }

    if let Some(mut ck) = dom_code_to_control_key(code) {
        if swap_cmd_ctrl {
            ck = match ck {
                ControlKey::Control => ControlKey::Meta,
                ControlKey::RControl => ControlKey::RWin,
                ControlKey::Meta => ControlKey::Control,
                ControlKey::RWin => ControlKey::RControl,
                other => other,
            };
        }
        ke.set_control_key(ck);
        session.send_key_event(&ke);
        return;
    }

    let is_hotkey = eff_ctrl || eff_meta || (alt && !peer_is_mac);
    if let Some(ch) = resolve_key_char(code, key_str, is_hotkey) {
        ke.set_chr(ch as u32);
        session.send_key_event(&ke);
    }
}

fn forward_shortcut(session: &Session<BridgeUi>, action: &str, peer_is_mac: bool) {
    match action {
        "ctrl_alt_del" => {
            session.ctrl_alt_del();
            return;
        }
        "lock_screen" => {
            session.lock_screen();
            return;
        }
        _ => {}
    }
    let cmd = if peer_is_mac {
        ControlKey::Meta
    } else {
        ControlKey::Control
    };
    let send_combo = |mods: &[ControlKey], target: key_event::Union| {
        for &m in mods {
            let mut d = KeyEvent::new();
            d.down = true;
            d.mode = KeyboardMode::Legacy.into();
            d.set_control_key(m);
            session.send_key_event(&d);
        }
        // `legacy_keyboard_mode` dispatches strictly on `down = true` / `down = false`
        // (ignoring `press`), so send both down and up to avoid leaving keys stuck.
        let mut key_down = KeyEvent::new();
        key_down.down = true;
        key_down.mode = KeyboardMode::Legacy.into();
        for &m in mods {
            key_down.modifiers.push(m.into());
        }
        key_down.union = Some(target.clone());
        session.send_key_event(&key_down);

        let mut key_up = KeyEvent::new();
        key_up.down = false;
        key_up.mode = KeyboardMode::Legacy.into();
        for &m in mods {
            key_up.modifiers.push(m.into());
        }
        key_up.union = Some(target);
        session.send_key_event(&key_up);

        for &m in mods.iter().rev() {
            let mut u = KeyEvent::new();
            u.down = false;
            u.mode = KeyboardMode::Legacy.into();
            u.set_control_key(m);
            session.send_key_event(&u);
        }
    };

    match action {
        "win" => {
            if peer_is_mac {
                send_combo(&[ControlKey::Control], key_event::Union::ControlKey(ControlKey::UpArrow.into()));
            } else {
                send_combo(&[], key_event::Union::ControlKey(ControlKey::Meta.into()));
            }
        }
        "task_manager" => {
            if peer_is_mac {
                send_combo(&[ControlKey::Meta, ControlKey::Alt], key_event::Union::ControlKey(ControlKey::Escape.into()));
            } else {
                send_combo(&[ControlKey::Control, ControlKey::Shift], key_event::Union::ControlKey(ControlKey::Escape.into()));
            }
        }
        "alt_tab" => {
            let m = if peer_is_mac { ControlKey::Meta } else { ControlKey::Alt };
            send_combo(&[m], key_event::Union::ControlKey(ControlKey::Tab.into()));
        }
        "print_screen" => {
            if peer_is_mac {
                send_combo(&[ControlKey::Meta, ControlKey::Shift], key_event::Union::Chr('3' as u32));
            } else {
                send_combo(&[], key_event::Union::ControlKey(ControlKey::Snapshot.into()));
            }
        }
        "desktop" => {
            if peer_is_mac {
                send_combo(&[], key_event::Union::ControlKey(ControlKey::F11.into()));
            } else {
                send_combo(&[ControlKey::Meta], key_event::Union::Chr('d' as u32));
            }
        }
        "run" => {
            if peer_is_mac {
                send_combo(&[ControlKey::Meta], key_event::Union::ControlKey(ControlKey::Space.into()));
            } else {
                send_combo(&[ControlKey::Meta], key_event::Union::Chr('r' as u32));
            }
        }
        "copy" => send_combo(&[cmd], key_event::Union::Chr('c' as u32)),
        "paste" => send_combo(&[cmd], key_event::Union::Chr('v' as u32)),
        "select_all" => send_combo(&[cmd], key_event::Union::Chr('a' as u32)),
        "undo" => send_combo(&[cmd], key_event::Union::Chr('z' as u32)),
        "escape" => send_combo(&[], key_event::Union::ControlKey(ControlKey::Escape.into())),
        "tab" => send_combo(&[], key_event::Union::ControlKey(ControlKey::Tab.into())),
        "delete" => send_combo(&[], key_event::Union::ControlKey(ControlKey::Delete.into())),
        _ => {}
    }
}

fn release_modifiers(session: &Session<BridgeUi>) {
    for ck in [
        ControlKey::Control,
        ControlKey::RControl,
        ControlKey::Shift,
        ControlKey::RShift,
        ControlKey::Alt,
        ControlKey::RAlt,
        ControlKey::Meta,
        ControlKey::RWin,
    ] {
        let mut ke = KeyEvent::new();
        ke.down = false;
        ke.mode = KeyboardMode::Legacy.into();
        ke.set_control_key(ck);
        session.send_key_event(&ke);
    }
}

pub(crate) fn dom_code_to_control_key(code: &str) -> Option<ControlKey> {
    let ck = match code {
        "Escape" => ControlKey::Escape,
        "Tab" => ControlKey::Tab,
        "Backspace" => ControlKey::Backspace,
        "Enter" => ControlKey::Return,
        "NumpadEnter" => ControlKey::NumpadEnter,
        "Space" => ControlKey::Space,
        "Delete" => ControlKey::Delete,
        "Insert" => ControlKey::Insert,
        "Home" => ControlKey::Home,
        "End" => ControlKey::End,
        "PageUp" => ControlKey::PageUp,
        "PageDown" => ControlKey::PageDown,
        "ArrowLeft" => ControlKey::LeftArrow,
        "ArrowRight" => ControlKey::RightArrow,
        "ArrowUp" => ControlKey::UpArrow,
        "ArrowDown" => ControlKey::DownArrow,
        "CapsLock" => ControlKey::CapsLock,
        "NumLock" => ControlKey::NumLock,
        "ScrollLock" => ControlKey::Scroll,
        "PrintScreen" => ControlKey::Snapshot,
        "Pause" => ControlKey::Pause,
        "ContextMenu" => ControlKey::Apps,
        "ShiftLeft" => ControlKey::Shift,
        "ShiftRight" => ControlKey::RShift,
        "ControlLeft" => ControlKey::Control,
        "ControlRight" => ControlKey::RControl,
        "AltLeft" => ControlKey::Alt,
        "AltRight" => ControlKey::RAlt,
        "MetaLeft" | "OSLeft" => ControlKey::Meta,
        "MetaRight" | "OSRight" => ControlKey::RWin,
        "F1" => ControlKey::F1,
        "F2" => ControlKey::F2,
        "F3" => ControlKey::F3,
        "F4" => ControlKey::F4,
        "F5" => ControlKey::F5,
        "F6" => ControlKey::F6,
        "F7" => ControlKey::F7,
        "F8" => ControlKey::F8,
        "F9" => ControlKey::F9,
        "F10" => ControlKey::F10,
        "F11" => ControlKey::F11,
        "F12" => ControlKey::F12,
        "Numpad0" => ControlKey::Numpad0,
        "Numpad1" => ControlKey::Numpad1,
        "Numpad2" => ControlKey::Numpad2,
        "Numpad3" => ControlKey::Numpad3,
        "Numpad4" => ControlKey::Numpad4,
        "Numpad5" => ControlKey::Numpad5,
        "Numpad6" => ControlKey::Numpad6,
        "Numpad7" => ControlKey::Numpad7,
        "Numpad8" => ControlKey::Numpad8,
        "Numpad9" => ControlKey::Numpad9,
        "NumpadMultiply" => ControlKey::Multiply,
        "NumpadAdd" => ControlKey::Add,
        "NumpadSubtract" => ControlKey::Subtract,
        "NumpadDecimal" => ControlKey::Decimal,
        "NumpadDivide" => ControlKey::Divide,
        "NumpadEqual" => ControlKey::Equals,
        _ => return None,
    };
    Some(ck)
}

/// Resolve the character to transmit in `KeyEvent::Chr`.
///
/// - For normal typing (`!is_hotkey`, including Shift/CapsLock/international layouts),
///   prefer the browser's resolved `key_str` (e.g. `'A'`, `'!'`, `'@'`, `'é'`) because
///   RustDesk's `legacy_keyboard_mode` types `Chr` directly via `enigo.key_sequence`
///   on Windows/macOS (which does not apply Shift to a lowercase `'a'`).
/// - For hotkey combinations (`is_hotkey`, e.g. `Ctrl+C`, `Cmd+Shift+Z`, `Alt+A`),
///   use the physical key's base ASCII letter/symbol so shortcuts remain layout-independent.
pub(crate) fn resolve_key_char(code: &str, key_str: Option<&str>, is_hotkey: bool) -> Option<char> {
    if !is_hotkey {
        if let Some(s) = key_str {
            let mut chars = s.chars();
            if let (Some(c), None) = (chars.next(), chars.next()) {
                if !c.is_control() {
                    return Some(c);
                }
            }
        }
    }
    dom_code_to_char(code, key_str)
}

pub(crate) fn dom_code_to_char(code: &str, key_str: Option<&str>) -> Option<char> {
    if let Some(ch) = code.strip_prefix("Key") {
        if ch.len() == 1 {
            return ch.chars().next().map(|c| c.to_ascii_lowercase());
        }
    }
    if let Some(d) = code.strip_prefix("Digit") {
        if d.len() == 1 {
            return d.chars().next();
        }
    }
    match code {
        "Minus" => Some('-'),
        "Equal" => Some('='),
        "BracketLeft" => Some('['),
        "BracketRight" => Some(']'),
        "Backslash" => Some('\\'),
        "Semicolon" => Some(';'),
        "Quote" => Some('\''),
        "Backquote" => Some('`'),
        "Comma" => Some(','),
        "Period" => Some('.'),
        "Slash" => Some('/'),
        _ => key_str.and_then(|s| {
            let mut chars = s.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Some(c),
                _ => None,
            }
        }),
    }
}

async fn read_http_request_head(stream: &mut TcpStream) -> Result<(HashMap<String, String>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let split_pos;
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(anyhow!("eof reading http headers"));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            split_pos = pos;
            break;
        }
        if buf.len() > 32 * 1024 {
            return Err(anyhow!("http headers too large"));
        }
    }
    let head = String::from_utf8_lossy(&buf[..split_pos]);
    let mut headers = HashMap::new();
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let remainder = buf[split_pos + 4..].to_vec();
    Ok((headers, remainder))
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(percent_decode(k), percent_decode(v));
        }
    }
    map
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn write_http(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) -> Result<()> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: default-src 'self'; connect-src 'self' ws://127.0.0.1:* ws://localhost:*; img-src 'self' blob: data:; style-src 'self' 'unsafe-inline'; script-src 'self'\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}

async fn write_http_download(stream: &mut TcpStream, filename: &str, body: &[u8]) -> Result<()> {
    let safe = filename.replace(['"', '\r', '\n', '\\'], "_");
    let head = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: application/octet-stream\r\n\
         Content-Disposition: attachment; filename=\"{safe}\"\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}
