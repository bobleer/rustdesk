// Main RustDesk-for-OpenBitFun Web Viewer entrypoint.
// Connects to the local loopback RustDesk sidecar over WebSocket using the
// one-time 64-hex token from the URL fragment (stripped immediately from URL).

import {
  PKT_AUDIO_OPUS,
  PKT_VIDEO,
  VIDEO_HEADER_LEN,
  frameAck,
  isViewerMessage,
  keyframeRequest,
  readVideoHeader,
  redialDelay,
} from './proto.js';
import { MultiCodecVideoStream, probeViewerCodecs } from './video-stream.js';
import { createSound, decodesOpus } from './sound.js';
import { attachControls } from './controls.js';

const token = location.hash.replace(/^#(?:v2\.)?/i, '');
history.replaceState(null, '', '/');

let surface = document.getElementById('screen');
const remoteCursorEl = document.getElementById('remote-cursor');
const statLine = document.getElementById('stats');
const filesDrawer = document.getElementById('files-drawer');
const filesPathInput = document.getElementById('files-path');
const filesListEl = document.getElementById('files-list');
const filesStatusEl = document.getElementById('files-status');
const filesUploadInput = document.getElementById('files-upload-input');
let remoteDirPath = '';
const report = (type, fields = {}) =>
  window.nsh?.postMessage(JSON.stringify({ type, port: location.port, ...fields }));

function setFilesStatus(msg) {
  if (!filesStatusEl) return;
  filesStatusEl.textContent = msg || '';
  filesStatusEl.classList.toggle('hidden', !msg);
}

function requestFileList(dir = '') {
  sendJson({ type: 'fileList', path: dir, showHidden: false });
}

function openFilesDrawer(show) {
  if (!filesDrawer) return;
  const next = typeof show === 'boolean' ? show : filesDrawer.classList.contains('hidden');
  filesDrawer.classList.toggle('hidden', !next);
  if (next) requestFileList(remoteDirPath);
}

function renderFileList(path, entries) {
  remoteDirPath = path || '';
  if (filesPathInput) filesPathInput.value = remoteDirPath;
  if (!filesListEl) return;
  filesListEl.textContent = '';
  const sorted = [...(entries || [])].sort((a, b) => (b.isDir - a.isDir) || String(a.name).localeCompare(String(b.name)));
  for (const item of sorted) {
    const li = document.createElement('li');
    const nameSpan = document.createElement('span');
    nameSpan.className = 'fname';
    nameSpan.textContent = (item.isDir ? '📁 ' : '📄 ') + item.name;
    const fullPath = remoteDirPath
      ? remoteDirPath.replace(/[\\/]+$/, '') + '/' + item.name
      : item.name;
    nameSpan.addEventListener('click', () => {
      if (item.isDir) requestFileList(fullPath);
    });
    li.appendChild(nameSpan);
    if (!item.isDir) {
      const sz = document.createElement('span');
      sz.className = 'fsize';
      const bytes = Number(item.size) || 0;
      sz.textContent = bytes >= 1048576 ? (bytes / 1048576).toFixed(1) + ' MB' : bytes >= 1024 ? Math.round(bytes / 1024) + ' KB' : bytes + ' B';
      li.appendChild(sz);
      const dl = document.createElement('button');
      dl.type = 'button';
      dl.className = 'faction';
      dl.textContent = '⬇';
      dl.title = 'Download';
      dl.addEventListener('click', () => void downloadRemoteFile(fullPath, item.name));
      li.appendChild(dl);
    }
    filesListEl.appendChild(li);
  }
}

async function uploadLocalFile(file) {
  if (!file) return;
  setFilesStatus(`Uploading ${file.name}…`);
  try {
    const q = new URLSearchParams({ dir: remoteDirPath, name: file.name });
    const res = await fetch(`/api/files/upload?${q}`, {
      method: 'POST',
      headers: { 'X-Token': token },
      body: file,
    });
    if (!res.ok) throw new Error('upload_failed');
  } catch {
    setFilesStatus(`Upload failed: ${file.name}`);
  }
}

async function downloadRemoteFile(remotePath, filename) {
  setFilesStatus(`Downloading ${filename}…`);
  try {
    const q = new URLSearchParams({ path: remotePath });
    const res = await fetch(`/api/files/download?${q}`, {
      headers: { 'X-Token': token },
    });
    if (!res.ok) throw new Error('download_failed');
    const blob = await res.blob();
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = filename;
    a.click();
    setTimeout(() => URL.revokeObjectURL(url), 10000);
    setFilesStatus(`Downloaded ${filename}`);
  } catch {
    setFilesStatus(`Download failed: ${filename}`);
  }
}

document.getElementById('files-up')?.addEventListener('click', () => {
  const clean = remoteDirPath.replace(/[\\/]+$/, '');
  const idx = Math.max(clean.lastIndexOf('/'), clean.lastIndexOf('\\'));
  requestFileList(idx > 0 ? clean.slice(0, idx) : '/');
});
document.getElementById('files-refresh')?.addEventListener('click', () => requestFileList(remoteDirPath));
document.getElementById('files-close')?.addEventListener('click', () => openFilesDrawer(false));
filesPathInput?.addEventListener('keydown', (e) => {
  e.stopPropagation();
  if (e.key === 'Enter') requestFileList(filesPathInput.value.trim());
});
filesUploadInput?.addEventListener('change', () => {
  const file = filesUploadInput.files?.[0];
  filesUploadInput.value = '';
  if (file) void uploadLocalFile(file);
});

const sound = createSound((code) => report('notice', { code }));

let current = null;
let retryTimer = null;
let resizeTimer = null;
let closed = false;
let attempts = 0;
let deadline = null;
let audioPref = null;
let qualityPref = null;
let codecPref = null;
let displayPref = null;
let sessionCodecs = [];

// RustDesk native cursor cache: maps cursor id -> { dataUrl, css, hotx, hoty, width, height }.
const cursorCache = new Map();
let activeCursorId = null;
let cursorEmbedded = false;
let remoteCursorPos = null; // { x, y } normalized 0..1
let lastDesktopPointerMs = 0;

function activeCursorEntry() {
  return activeCursorId ? cursorCache.get(activeCursorId) || null : null;
}

function applySurfaceCursor() {
  if (!surface) return;
  const viewOnly = Boolean(current?.hello?.viewOnly);
  if (viewOnly || cursorEmbedded) {
    surface.style.cursor = 'default';
    return;
  }
  const entry = activeCursorEntry();
  surface.style.cursor = entry ? entry.css : 'default';
}

function renderRemoteCursorOverlay() {
  if (!remoteCursorEl) return;
  const viewOnly = Boolean(current?.hello?.viewOnly);
  const desktopActive = !viewOnly && lastDesktopPointerMs > 0 && performance.now() - lastDesktopPointerMs < 400;
  const trackpadActive = !viewOnly && controls.isTrackpad();
  const entry = activeCursorEntry();
  if (!current?.live || cursorEmbedded || desktopActive || trackpadActive || !remoteCursorPos || !entry) {
    remoteCursorEl.classList.add('hidden');
    return;
  }
  const pt = controls.normToClient(remoteCursorPos.x, remoteCursorPos.y);
  if (!pt) {
    remoteCursorEl.classList.add('hidden');
    return;
  }
  const maxDim = navigator.maxTouchPoints > 0 ? 32 : 64;
  const maxSide = Math.max(entry.width, entry.height);
  const scale = maxSide > maxDim ? maxDim / maxSide : 1;
  const drawW = Math.max(1, Math.round(entry.width * scale));
  const drawH = Math.max(1, Math.round(entry.height * scale));
  if (remoteCursorEl.src !== entry.dataUrl || remoteCursorEl.width !== drawW || remoteCursorEl.height !== drawH) {
    remoteCursorEl.src = entry.dataUrl;
    remoteCursorEl.width = drawW;
    remoteCursorEl.height = drawH;
  }
  remoteCursorEl.style.transform = `translate(${Math.round(pt.x - entry.hotx * scale)}px, ${Math.round(pt.y - entry.hoty * scale)}px)`;
  remoteCursorEl.classList.remove('hidden');
}

let barrier = false;
let pasteSeq = 0;
let awaitingPaste = null;

function finishPaste(ok) {
  const pending = awaitingPaste;
  if (!pending) return;
  clearTimeout(pending.timeout);
  awaitingPaste = null;
  pending.resolve(ok && pending.session === current && current?.live && !document.hidden);
}

let lastStats = null;
function renderStats(s) {
  if (!statLine.classList.contains('hidden') && s && s.width > 0 && s.height > 0) {
    const hw = s.hardwareEncoder ? 'HW' : 'SW';
    statLine.textContent =
      `${s.width}×${s.height}  ${String(s.codec || '').toUpperCase()} ${hw}  ` +
      `${Math.round(s.fps)} FPS  ${s.bitrateKbps}/${s.targetKbps} kbps  ${s.rttMs} ms RTT\n` +
      `↑ ${Math.round(s.encodeMs)} ms  ↓ ${Math.round(s.decodeMs)} ms  ` +
      `${s.framesDropped} / ${s.framesEncoded}  (RustDesk)`;
  }
}

function preparePaste() {
  if (!barrier) return true;
  if (!current?.live || document.hidden || awaitingPaste) return Promise.resolve(false);
  return new Promise((resolve) => {
    const id = ++pasteSeq;
    const timeout = setTimeout(() => {
      finishPaste(false);
      report('notice', { code: 'clipboard_not_ready' });
    }, 8000);
    awaitingPaste = { session: current, resolve, id, timeout };
    report('preparePaste', { id });
  });
}

function sendRaw(data) {
  const ws = current?.ws;
  if (!current?.accepted || !ws || ws.readyState !== WebSocket.OPEN) return;
  if (ws.bufferedAmount > 512 * 1024) {
    ws.close();
    return;
  }
  ws.send(data);
}

function sendJson(msg) {
  sendRaw(JSON.stringify(msg));
}

function pixels() {
  const dpr = Math.min(window.devicePixelRatio || 1, 2);
  return {
    width: Math.max(320, Math.round((window.innerWidth || surface.clientWidth) * dpr)),
    height: Math.max(240, Math.round((window.innerHeight || surface.clientHeight) * dpr)),
  };
}

function scheduleResize() {
  clearTimeout(resizeTimer);
  resizeTimer = setTimeout(() => sendJson({ type: 'viewport', ...pixels() }), 130);
}

const controls = attachControls({
  send: sendJson,
  report,
  resize: () => {
    scheduleResize();
    renderRemoteCursorOverlay();
  },
  preparePaste,
  hasPasteBarrier: () => barrier,
  cancelPaste: () => finishPaste(false),
  onDesktopPointer: () => {
    lastDesktopPointerMs = performance.now();
    if (remoteCursorEl) remoteCursorEl.classList.add('hidden');
  },
  onViewportChange: () => {
    renderRemoteCursorOverlay();
  },
});

function releaseSession(session) {
  if (!session || session !== current) return;
  finishPaste(false);
  controls.setLive(false);
  if (remoteCursorEl) remoteCursorEl.classList.add('hidden');
  if (surface) surface.style.cursor = 'default';
  session.video?.release();
  sound.stop();
  current = null;
  try { session.ws.close(); } catch {}
}

function end(code) {
  if (closed) return;
  closed = true;
  clearTimeout(retryTimer);
  clearTimeout(resizeTimer);
  clearInterval(watchdog);
  if (!code) {
    controls.release();
    sendJson({ type: 'close' });
  }
  releaseSession(current);
  if (code) report('error', { code });
}

function retry(session) {
  if (session !== current || closed) return;
  releaseSession(session);
  const now = performance.now();
  deadline ??= now + 24000;
  if (now >= deadline) return end('viewer_disconnected');
  report('reconnecting');
  retryTimer = setTimeout(connect, redialDelay(attempts++));
}

function markPainted(session, width, height, codec) {
  if (session !== current || document.hidden) return;
  const first = !session.live;
  session.live = true;
  session.codec = codec;
  attempts = 0;
  deadline = null;
  surface.style.visibility = '';
  controls.size(width, height);
  if (first) {
    controls.setLive(true);
    report('frame', { width, height, codec });
  }
}

function handleDecoderFailure(session, failedCodec) {
  if (session !== current || session.switching) return;
  if (failedCodec === 'jpeg') {
    end('decoder_unavailable');
    return;
  }
  session.switching = true;
  sessionCodecs = sessionCodecs.filter((c) => c !== failedCodec);
  sendJson({ type: 'fallback', failedCodec });
  report('notice', { code: 'decoder_fallback' });
}

function createVideo(session) {
  return new MultiCodecVideoStream(surface, {
    paused: () => document.hidden || current !== session,
    requestKeyframe: () => {
      if (current === session) sendRaw(keyframeRequest());
    },
    ack: (frameId, decodeMs) => {
      if (current === session) sendRaw(frameAck(frameId, decodeMs));
    },
    onSize: (w, h) => {
      controls.size(w, h);
      sendJson({ type: 'presented', width: w, height: h });
    },
    onPainted: (w, h, codec) => {
      session.switching = false;
      markPainted(session, w, h, codec);
    },
    onDecoderFailed: (codec) => handleDecoderFailure(session, codec),
  });
}

function onBinary(session, buffer) {
  if (!session.accepted || buffer.byteLength < 4) return;
  const bytes = new Uint8Array(buffer);
  const view = new DataView(buffer);
  if (bytes[0] === PKT_AUDIO_OPUS) {
    sound.receive(view, bytes);
    return;
  }
  if (bytes[0] === PKT_VIDEO && bytes.length > VIDEO_HEADER_LEN) {
    const header = readVideoHeader(view);
    const payload = bytes.subarray(VIDEO_HEADER_LEN);
    void session.video.onFrame(header, payload);
  }
}

function onText(session, msg) {
  switch (msg.type) {
    case 'hello':
      if (msg.protocol !== 2 || session.accepted) return end('unsupported_protocol');
      session.accepted = true;
      session.hello = msg;
      session.codec = msg.codec;
      cursorEmbedded = Boolean(msg.cursorEmbedded);
      session.video = createVideo(session);
      controls.setup(msg);
      applySurfaceCursor();
      sound.enable(Boolean(msg.audio) && (audioPref ?? true) && !document.hidden);
      if (qualityPref) sendJson(qualityPref);
      if (codecPref) sendJson({ type: 'codec', codec: codecPref });
      if (displayPref != null) sendJson({ type: 'display', id: displayPref });
      if (audioPref === false) sendJson({ type: 'audio', enabled: false });
      if (document.hidden) sendJson({ type: 'paused', paused: true });
      report('ready', {
        platform: msg.platform,
        viewOnly: Boolean(msg.viewOnly),
        audio: Boolean(msg.audio),
        nativeTouch: Boolean(msg.nativeTouch),
        engine: msg.engine || 'rustdesk',
        codecs: msg.codecs || [],
      });
      if (msg.layout) {
        report('layout', {
          active: msg.layout.active,
          displays: msg.layout.displays || [],
          missing: false,
        });
      }
      break;
    case 'layout':
      if (session.hello) {
        session.hello.layout = { active: msg.active, displays: msg.displays || [] };
        if (msg.platform) {
          session.hello.platform = msg.platform;
          controls.setHostPlatform(msg.platform);
          report('ready', {
            platform: msg.platform,
            viewOnly: Boolean(session.hello.viewOnly),
            audio: Boolean(session.hello.audio),
            nativeTouch: Boolean(session.hello.nativeTouch),
            engine: session.hello.engine || 'rustdesk',
            codecs: session.hello.codecs || [],
          });
        }
      }
      if (typeof msg.cursorEmbedded === 'boolean') {
        cursorEmbedded = msg.cursorEmbedded;
        applySurfaceCursor();
        renderRemoteCursorOverlay();
      }
      session.video?.release();
      report('layout', { active: msg.active, displays: msg.displays || [], missing: false });
      break;
    case 'cursorData': {
      if (msg.id && msg.pngBase64 && msg.width > 0 && msg.height > 0) {
        const id = String(msg.id);
        const width = Math.max(1, Math.round(Number(msg.width) || 1));
        const height = Math.max(1, Math.round(Number(msg.height) || 1));
        const hotx = Math.max(0, Math.min(width - 1, Math.round(Number(msg.hotx) || 0)));
        const hoty = Math.max(0, Math.min(height - 1, Math.round(Number(msg.hoty) || 0)));
        const dataUrl = `data:image/png;base64,${msg.pngBase64}`;
        cursorCache.set(id, {
          dataUrl,
          css: `url("${dataUrl}") ${hotx} ${hoty}, default`,
          hotx,
          hoty,
          width,
          height,
        });
        activeCursorId = id;
        applySurfaceCursor();
        renderRemoteCursorOverlay();
      }
      break;
    }
    case 'cursorId': {
      if (msg.id) {
        activeCursorId = String(msg.id);
        applySurfaceCursor();
        renderRemoteCursorOverlay();
      }
      break;
    }
    case 'cursorPos': {
      if (typeof msg.x === 'number' && typeof msg.y === 'number') {
        remoteCursorPos = { x: msg.x, y: msg.y };
        renderRemoteCursorOverlay();
      }
      break;
    }
    case 'stats': {
      lastStats = msg.stats;
      renderStats(lastStats);
      report('stats', { stats: lastStats });
      break;
    }
    case 'notice':
      if (msg.code === 'audio_unavailable') sound.enable(false);
      report('notice', { code: msg.code });
      break;
    case 'clipboard':
      report('clipboard', { text: msg.text, imagePngBase64: msg.imagePngBase64 });
      break;
    case 'fileList':
      renderFileList(msg.path, msg.entries);
      break;
    case 'fileProgress': {
      const kb = Math.round((Number(msg.finishedSize) || 0) / 1024);
      const spd = Math.round((Number(msg.speed) || 0) / 1024);
      setFilesStatus(`Transferring… ${kb} KB (${spd} KB/s)`);
      break;
    }
    case 'fileDone':
      setFilesStatus('Transfer complete');
      if (filesDrawer && !filesDrawer.classList.contains('hidden')) requestFileList(remoteDirPath);
      break;
    case 'fileError':
      setFilesStatus(`Transfer error: ${msg.error || 'failed'}`);
      break;
    case 'inputReset':
      finishPaste(false);
      controls.release();
      break;
    case 'error':
      if (['viewer_busy', 'send_timeout', 'viewer_disconnected'].includes(msg.code)) {
        retry(session);
      } else {
        end(msg.code);
      }
      break;
  }
}

function startupSample() {
  const entries = performance.getEntriesByType?.('resource')?.filter(
    (r) => r.name.startsWith(location.origin + '/') && r.encodedBodySize > 0 && r.responseStart > 0
  );
  if (!entries?.length) return {};
  const largest = entries.reduce((a, b) => (a.encodedBodySize > b.encodedBodySize ? a : b));
  return {
    loadedBytes: largest.encodedBodySize,
    loadedMs: Math.max(1, Math.round(largest.responseEnd - largest.responseStart)),
  };
}

function connect() {
  if (closed) return;
  if (deadline != null && performance.now() >= deadline) return end('viewer_disconnected');
  const ws = new WebSocket(`ws://${location.host}/stream`);
  ws.binaryType = 'arraybuffer';
  const session = (current = {
    ws,
    last: performance.now(),
    live: false,
    accepted: false,
    switching: false,
    codec: 'vp9',
    video: null,
    hello: null,
  });
  ws.onopen = () => {
    if (session !== current) return ws.close();
    ws.send(JSON.stringify({
      type: 'hello',
      protocol: 2,
      token,
      codecs: sessionCodecs,
      preferredCodec: codecPref || undefined,
      macKeyboard: /Macintosh|Mac OS X/.test(navigator.userAgent),
      nativeTouch: navigator.maxTouchPoints > 0,
      ...pixels(),
      ...startupSample(),
    }));
  };
  ws.onmessage = (event) => {
    if (session !== current) return;
    session.last = performance.now();
    if (typeof event.data === 'string') {
      try { onText(session, JSON.parse(event.data)); } catch {}
    } else {
      onBinary(session, event.data);
    }
  };
  ws.onclose = () => retry(session);
}

const watchdog = setInterval(() => {
  if (!current || closed) return;
  if (document.hidden && current.accepted && deadline == null) return;
  const now = performance.now();
  if (deadline != null && now >= deadline) return end('viewer_disconnected');
  if (now - current.last > 12000) return retry(current);
  current.video?.checkStall();
}, 400);

document.addEventListener('visibilitychange', () => {
  const paused = document.hidden;
  if (paused && current) {
    finishPaste(false);
    controls.setLive(false);
    current.live = false;
  }
  sound.enable(!paused && Boolean(current?.hello?.audio) && (audioPref ?? true));
  sendJson({ type: 'paused', paused });
  if (!paused) scheduleResize();
});

window.addEventListener('blur', () => finishPaste(false));
window.addEventListener('pagehide', () => end());

window.addEventListener('message', (event) => {
  if (!isViewerMessage(event, window)) return;
  let msg;
  try { msg = typeof event.data === 'string' ? JSON.parse(event.data) : event.data; } catch { return; }
  if (!msg || closed) return;
  switch (msg.type) {
    case 'pasteBarrier':
      if (barrier !== Boolean(msg.enabled)) finishPaste(false);
      barrier = Boolean(msg.enabled);
      break;
    case 'pasteReady':
      if (awaitingPaste && msg.id === awaitingPaste.id) {
        if (msg.ok !== true) report('notice', { code: 'clipboard_not_ready' });
        finishPaste(msg.ok === true);
      }
      break;
    case 'state':
      if (current?.hello) {
        report('ready', {
          platform: current.hello.platform,
          viewOnly: Boolean(current.hello.viewOnly),
          audio: Boolean(current.hello.audio),
          nativeTouch: Boolean(current.hello.nativeTouch),
          engine: current.hello.engine || 'rustdesk',
          codecs: current.hello.codecs || [],
        });
        if (current.hello.layout) {
          report('layout', {
            active: current.hello.layout.active,
            displays: current.hello.layout.displays || [],
            missing: false,
          });
        }
        if (current.live) {
          report('frame', { width: surface.width, height: surface.height, codec: current.codec });
        }
      }
      break;
    case 'stats':
      statLine.classList.toggle('hidden', !msg.enabled);
      if (msg.enabled && lastStats) renderStats(lastStats);
      break;
    case 'quality':
      qualityPref = msg;
      sendJson(msg);
      break;
    case 'codec':
      codecPref = msg.codec === 'auto' ? null : msg.codec;
      sendJson({ type: 'codec', codec: msg.codec });
      break;
    case 'audio':
      audioPref = Boolean(msg.enabled);
      sound.enable(audioPref && Boolean(current?.hello?.audio) && !document.hidden);
      sendJson({ type: 'audio', enabled: audioPref });
      break;
    case 'display':
      if (Number.isInteger(msg.id)) {
        displayPref = msg.id;
        sendJson({ type: 'display', id: msg.id });
      }
      break;
    case 'files':
      openFilesDrawer(msg.visible);
      break;
    case 'clipboard':
      sendJson({ type: 'clipboard', enabled: Boolean(msg.enabled) });
      break;
    case 'clipboardSet':
      sendJson({ type: 'clipboardSet', text: msg.text, imagePngBase64: msg.imagePngBase64 });
      break;
    case 'close':
      end();
      break;
    default:
      controls.command(msg);
  }
});

async function start() {
  if (!/^[a-f0-9]{64}$/i.test(token)) return end('invalid_viewer_token');
  const [codecs, opus] = await Promise.all([probeViewerCodecs(), decodesOpus()]);
  sessionCodecs = codecs;
  if (opus) sessionCodecs.push('opus');
  connect();
}

start().catch(() => {
  sessionCodecs = ['jpeg'];
  connect();
});
