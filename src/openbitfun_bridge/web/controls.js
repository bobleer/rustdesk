// Virtual keyboard key strip (sticky modifiers, Copy/Paste, Esc/Tab/Del/Arrows/F1-F12),
// virtual mouse thumb bar (L / wheel-drag / R), shortcut dispatcher, and paste barrier.

import { attachInput } from './input.js';

export function attachControls({ send, report, resize, preparePaste, cancelPaste }) {
  const screens = document.getElementById('screens');
  const keySink = document.getElementById('key-sink');
  const cursorEl = document.getElementById('tp-cursor');
  const inputBar = document.getElementById('input-bar');
  const keyboard = document.getElementById('keys');
  const mouseBar = document.getElementById('mouse');
  const captureBtn = document.getElementById('capture');
  let screen = document.getElementById('screen');

  let hostPlatform = 'macos';
  let live = false;
  let viewOnly = true;
  let trackpad = false;
  let mouseMode = 'follow';
  let keyboardInset = 0;
  let aspect = 0;
  let zoomed = false;
  let launcherVisible = false;
  let pendingPaste = null;

  const modifiers = new Map(); // code -> button element
  const mouseButtons = new Map(); // buttonId -> active

  const keyStrip = document.createElement('div');
  keyStrip.id = 'key-strip';

  function abortPaste() {
    if (!pendingPaste) return;
    pendingPaste = null;
    cancelPaste();
  }

  async function paste() {
    if (!live || viewOnly || pendingPaste) return;
    const immediate = preparePaste();
    if (immediate === true) {
      send({ type: 'shortcut', action: 'paste' });
      return;
    }
    const req = {};
    pendingPaste = req;
    let ok = false;
    try {
      ok = await immediate;
    } catch {
      if (pendingPaste === req) report('notice', { code: 'clipboard_not_ready' });
    }
    if (pendingPaste !== req) return;
    pendingPaste = null;
    if (ok === true && live && !viewOnly) {
      send({ type: 'shortcut', action: 'paste' });
    }
  }

  function shortcut(action) {
    if (!live || viewOnly) return;
    if (action === 'paste') {
      void paste();
      return;
    }
    send({ type: 'shortcut', action });
  }

  const input = attachInput({
    screens,
    keySink,
    cursorEl,
    send: (msg) => {
      if (pendingPaste && (msg.type === 'mouse' && msg.action === 'down' || msg.type === 'key' && msg.down || msg.type === 'text')) {
        abortPaste();
      }
      send(msg);
    },
    onPaste: paste,
    onReleaseLocal: () => release(),
    onZoom: (scale) => {
      const next = scale > 1.01;
      if (zoomed !== next) {
        zoomed = next;
        syncLauncher();
      }
    },
    onResize: () => {
      resize();
      syncLauncher();
    },
    modifiers,
  });

  function makeBtn(parent, label, ariaLabel) {
    const el = document.createElement('button');
    el.type = 'button';
    el.textContent = label;
    if (ariaLabel) el.setAttribute('aria-label', ariaLabel);
    el.addEventListener('pointerdown', (e) => e.preventDefault());
    parent.appendChild(el);
    return el;
  }

  // ---- Mobile Virtual Keyboard Launcher & Collapsible Key Strip ----
  const launcher = makeBtn(inputBar, '⌨︎', 'Keyboard');
  launcher.id = 'keyboard-launcher';
  launcher.hidden = true;
  if (/Android/i.test(navigator.userAgent)) inputBar.classList.add('android');
  launcher.addEventListener('click', () => { if (!launcher.hidden) setKeysOpen(true); });

  makeBtn(keyboard, '⌄', 'Hide keyboard').addEventListener('click', () => setKeysOpen(false));
  makeBtn(keyboard, '⌨︎', 'Open IME keyboard').addEventListener('click', () => input.focusKeys());
  keyboard.appendChild(keyStrip);

  const keyPage = makeBtn(keyboard, '›', 'More keys');
  keyPage.id = 'key-page';
  keyPage.setAttribute('aria-controls', keyStrip.id);

  function pinModifiers() {
    if (!modifiers.size || !keyStrip.clientWidth) return;
    const held = keyStrip.querySelectorAll('button[aria-pressed="true"]');
    const gap = parseFloat(getComputedStyle(keyStrip).columnGap) || 4;
    const firstW = keyStrip.firstElementChild?.offsetWidth || 42;
    const step = firstW + gap;
    const width = Math.max(30, Math.min(step, Math.floor((keyStrip.clientWidth - step) / held.length)));
    held.forEach((btn, idx) => {
      btn.style.setProperty('--held-width', (width - gap) + 'px');
      btn.style.left = (idx * width) + 'px';
      btn.style.right = ((held.length - idx - 1) * width) + 'px';
    });
  }

  function syncKeyPage() {
    if (!keyStrip.clientWidth) return;
    const max = keyStrip.scrollWidth - keyStrip.clientWidth;
    keyPage.hidden = max <= 1;
    const glyph = keyStrip.scrollLeft >= max - 1 ? '↤' : '›';
    if (keyPage.textContent !== glyph) keyPage.textContent = glyph;
  }
  keyStrip.addEventListener('scroll', syncKeyPage);
  keyPage.addEventListener('click', () => {
    const max = keyStrip.scrollWidth - keyStrip.clientWidth;
    if (keyStrip.scrollLeft >= max - 1) keyStrip.scrollLeft = 0;
    else keyStrip.scrollLeft = Math.min(max, keyStrip.scrollLeft + Math.max(120, keyStrip.clientWidth - 60));
    syncKeyPage();
  });

  let copyBtn;
  let pasteBtn;
  let metaBtn;
  const STICKY_MODS = new Set(['ControlLeft', 'AltLeft', 'ShiftLeft', 'MetaLeft']);
  const STRIP_KEYS = [
    ['Esc', 'Escape'],
    ['Ctrl', 'ControlLeft'],
    ['Tab', 'Tab'],
    ['Alt', 'AltLeft'],
    ['⇧', 'ShiftLeft'],
    ['⊞', 'MetaLeft'],
    ['←', 'ArrowLeft'],
    ['↑', 'ArrowUp'],
    ['↓', 'ArrowDown'],
    ['→', 'ArrowRight'],
    ['Del', 'Delete'],
    ['Home', 'Home'],
    ['End', 'End'],
    ['PgUp', 'PageUp'],
    ['PgDn', 'PageDown'],
    ...Array.from({ length: 12 }, (_, i) => ['F' + (i + 1), 'F' + (i + 1)]),
  ];

  for (const [label, code] of STRIP_KEYS) {
    const el = makeBtn(keyStrip, label, code);
    if (code === 'ControlLeft') {
      copyBtn = makeBtn(keyStrip, 'Ctrl+C', 'Copy');
      pasteBtn = makeBtn(keyStrip, 'Ctrl+V', 'Paste');
      copyBtn.addEventListener('click', () => shortcut('copy'));
      pasteBtn.addEventListener('click', () => shortcut('paste'));
    }
    if (code === 'MetaLeft') metaBtn = el;
    const sticky = STICKY_MODS.has(code);
    if (sticky) el.setAttribute('aria-pressed', 'false');
    el.addEventListener('click', () => {
      if (!live || viewOnly) return;
      if (!sticky) {
        input.sendCombo([code]);
        return;
      }
      const nextDown = !modifiers.has(code);
      if (nextDown) modifiers.set(code, el);
      else modifiers.delete(code);
      el.setAttribute('aria-pressed', String(nextDown));
      pinModifiers();
      if (nextDown) input.keyDown(code);
      else input.keyUp(code);
    });
  }

  // ---- Mobile Virtual Mouse Thumb Bar (L / Scroll-Wheel / R) ----
  function makeThumbButton(label, buttonId, ariaLabel) {
    const el = makeBtn(mouseBar, label, ariaLabel);
    el.addEventListener('pointerdown', (e) => {
      if (!live || viewOnly) return;
      e.preventDefault();
      try { el.setPointerCapture(e.pointerId); } catch {}
      mouseButtons.set(buttonId, true);
      el.setAttribute('aria-pressed', 'true');
      input.mouseDown(buttonId);
    });
    const up = (e) => {
      if (!mouseButtons.has(buttonId)) return;
      e.preventDefault();
      mouseButtons.delete(buttonId);
      el.setAttribute('aria-pressed', 'false');
      input.mouseUp(buttonId);
    };
    el.addEventListener('pointerup', up);
    el.addEventListener('pointercancel', up);
    return el;
  }

  makeThumbButton('L', 0, 'Left mouse button');
  const wheelBtn = makeBtn(mouseBar, '↕', 'Scroll wheel');
  let wheelDrag = null;
  wheelBtn.addEventListener('pointerdown', (e) => {
    if (!live || viewOnly) return;
    e.preventDefault();
    try { wheelBtn.setPointerCapture(e.pointerId); } catch {}
    wheelDrag = { id: e.pointerId, x: e.clientX, y: e.clientY };
    wheelBtn.setAttribute('aria-pressed', 'true');
  });
  wheelBtn.addEventListener('pointermove', (e) => {
    if (!wheelDrag || wheelDrag.id !== e.pointerId) return;
    const dx = (e.clientX - wheelDrag.x) * 0.28;
    const dy = (e.clientY - wheelDrag.y) * 0.28;
    wheelDrag.x = e.clientX;
    wheelDrag.y = e.clientY;
    input.scroll(dx, dy);
  });
  const endWheel = (e) => {
    if (!wheelDrag || wheelDrag.id !== e.pointerId) return;
    wheelDrag = null;
    wheelBtn.setAttribute('aria-pressed', 'false');
  };
  wheelBtn.addEventListener('pointerup', endWheel);
  wheelBtn.addEventListener('pointercancel', endWheel);
  makeThumbButton('R', 2, 'Right mouse button');

  captureBtn.addEventListener('click', () => {
    if (live && !viewOnly) input.lockPointer();
  });

  function syncLauncher() {
    if (!navigator.maxTouchPoints) return;
    const open = !keyboard.classList.contains('hidden');
    const spare = aspect && !zoomed && (window.innerHeight - window.innerWidth / aspect) / 2 >= 64;
    launcher.hidden = !live || viewOnly || open || !(trackpad || spare);
    const visible = live && !viewOnly && (open || !launcher.hidden);
    if (launcherVisible !== visible) {
      launcherVisible = visible;
      report('keyboardLauncher', { visible });
    }
  }

  function adjust() {
    const vp = window.visualViewport;
    const top = vp?.offsetTop || 0;
    const bottom = Math.min(top + (vp?.height || window.innerHeight), window.innerHeight - keyboardInset);
    inputBar.style.setProperty('--keyboard-bottom', (Math.max(0, window.innerHeight - bottom) + 6) + 'px');
    input.refreshCursor();
    syncLauncher();
    const covered = !keyboard.classList.contains('hidden') || !mouseBar.classList.contains('hidden');
    const barTop = window.innerHeight - (parseFloat(getComputedStyle(inputBar).bottom) || 0) - inputBar.offsetHeight;
    const available = Math.max(top, covered ? Math.min(bottom, barTop) : bottom);
    document.body.classList.toggle('compact-input', available - top < 100 && bottom < window.innerHeight);
    input.setVisible(available < window.innerHeight ? { top, bottom: available } : null);
    pinModifiers();
    syncKeyPage();
  }

  function setKeysOpen(on) {
    if (on && viewOnly) return;
    keyboard.classList.toggle('hidden', !on);
    if (on) {
      keyStrip.scrollLeft = 0;
      input.focusKeys();
    } else {
      release();
      keySink.blur();
      keySink.inputMode = 'none';
    }
    adjust();
  }

  function syncChrome() {
    mouseBar.classList.toggle('hidden', !live || viewOnly || !trackpad);
    captureBtn.classList.toggle('hidden', !live || viewOnly || mouseMode !== 'relative');
    screen.classList.toggle('local', mouseMode === 'localCursor' || viewOnly);
    adjust();
  }

  function release() {
    abortPaste();
    input.release();
    for (const [btnId] of mouseButtons) input.mouseUp(btnId);
    mouseButtons.clear();
    for (const [code, el] of modifiers) {
      el.setAttribute('aria-pressed', 'false');
      input.keyUp(code);
    }
    modifiers.clear();
    if (live && !viewOnly) send({ type: 'release' });
    input.unlockPointer();
  }

  window.visualViewport?.addEventListener('resize', adjust);
  window.visualViewport?.addEventListener('scroll', adjust);
  window.addEventListener('resize', adjust);

  return {
    setup(hello) {
      hostPlatform = hello.platform || 'macos';
      viewOnly = Boolean(hello.viewOnly);
      input.setHost({ platform: hostPlatform, viewOnly });
      const mac = hostPlatform === 'macos';
      if (copyBtn) copyBtn.textContent = mac ? '⌘C' : 'Ctrl+C';
      if (pasteBtn) pasteBtn.textContent = mac ? '⌘V' : 'Ctrl+V';
      if (metaBtn) metaBtn.textContent = mac ? '⌘' : '⊞';
      syncChrome();
    },
    setLive(on) {
      live = Boolean(on);
      input.setLive(live);
      syncChrome();
    },
    size(w, h) {
      if (w > 0 && h > 0) {
        aspect = w / h;
        input.setVideoSize(w, h);
        adjust();
      }
    },
    replaceCanvas() {
      const next = document.createElement('canvas');
      next.id = 'screen';
      next.dataset.stream = '0';
      screen.replaceWith(next);
      screen = next;
      input.setCanvas(next);
      syncChrome();
      return next;
    },
    release,
    command(msg) {
      switch (msg.type) {
        case 'mouse':
          mouseMode = msg.mode || 'follow';
          if (mouseMode === 'relative') input.lockPointer();
          else input.unlockPointer();
          syncChrome();
          break;
        case 'touch':
          trackpad = msg.mode === 'mouseRelative';
          input.setTrackpad(trackpad);
          input.setTablet(msg.mode === 'tablet');
          syncChrome();
          break;
        case 'keyboard':
          setKeysOpen(typeof msg.visible === 'boolean' ? msg.visible : keyboard.classList.contains('hidden'));
          break;
        case 'keyboardInset':
          keyboardInset = Math.max(0, Number(msg.bottom) || 0);
          adjust();
          break;
        case 'hardwareKey':
          if (!live || viewOnly) break;
          if (msg.down) {
            input.keyDown(msg.code, msg.key, {
              ctrl: msg.ctrlKey, shift: msg.shiftKey, alt: msg.altKey, meta: msg.metaKey,
            });
          } else {
            input.keyUp(msg.code, msg.key, {
              ctrl: msg.ctrlKey, shift: msg.shiftKey, alt: msg.altKey, meta: msg.metaKey,
            });
          }
          break;
        case 'shortcut':
          shortcut(msg.action);
          break;
        case 'lock':
          input.lockPointer();
          break;
        case 'release':
          release();
          break;
        case 'resetZoom':
          input.resetZoom();
          break;
      }
    },
  };
}
