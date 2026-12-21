// Desktop mouse/keyboard + Mobile virtual mouse (direct touch, trackpad with virtual cursor,
// pinch-zoom, tablet multi-touch) + Mobile IME keyboard input controller.

const LONG_PRESS_MS = 500;
const TAP_SLOP_PX = 10;
const TAP_MAX_MS = 450;
const DOUBLE_TAP_MS = 320;
const DOUBLE_TAP_SLOP_PX = 40;
const TRACKPAD_GAIN = 1.25;
const TRACKPAD_ACCEL = 1.1;
const TRACKPAD_ACCEL_MAX = 2.2;
const MAX_ZOOM = 5;
const PINCH_THRESHOLD = 0.08;

export function attachInput({
  screens,
  keySink,
  cursorEl,
  send,
  onPaste,
  hasPasteBarrier = () => false,
  onReleaseLocal,
  onDesktopPointer = () => {},
  onZoom = () => {},
  onResize = () => {},
  modifiers = new Map(),
}) {
  let canvas = screens.querySelector('#screen');
  let hostPlatform = 'macos';
  let live = false;
  let viewOnly = true;
  let trackpad = false;
  let tablet = false;
  let videoW = 1920;
  let videoH = 1080;
  let canvasLaidOut = false;
  let wheelAccX = 0;
  let wheelAccY = 0;
  let wheelLastMs = 0;

  // Virtual cursor normalized position (0..1) for mobile trackpad mode.
  let curX = 0.5;
  let curY = 0.5;
  let zoomScale = 1;
  let panX = 0;
  let panY = 0;
  let visibleArea = null;

  const heldKeys = new Set();
  const heldButtons = new Set();

  // Touch state
  const touches = new Map();
  let touchMode = null; // 'tap' | 'drag' | 'scroll' | 'pinch' | 'tp-move' | 'tp-drag' | 'tp-scroll'
  let longPressTimer = null;
  let lastTap = null;
  let pinchStartDist = 0;
  let pinchStartScale = 1;
  let pinchMidX = 0;
  let pinchMidY = 0;
  let scrollLastY = 0;
  let scrollLastX = 0;

  function layoutCanvas() {
    if (!canvas || !screens) return;
    const cw = screens.clientWidth;
    const ch = screens.clientHeight;
    if (!cw || !ch || !videoW || !videoH) return;
    const scale = Math.min(cw / videoW, ch / videoH);
    const w = videoW * scale;
    const h = videoH * scale;
    canvas.style.left = `${(cw - w) / 2}px`;
    canvas.style.top = `${(ch - h) / 2}px`;
    canvas.style.width = `${w}px`;
    canvas.style.height = `${h}px`;
    canvasLaidOut = true;
  }

  const resizeObserver = new ResizeObserver(() => {
    layoutCanvas();
    refreshCursor();
    onResize();
  });
  resizeObserver.observe(screens);

  function containRect() {
    if (!canvas) return null;
    const r = canvas.getBoundingClientRect();
    if (!r.width || !r.height || !videoW || !videoH) return null;
    const scale = Math.min(r.width / videoW, r.height / videoH);
    const w = videoW * scale;
    const h = videoH * scale;
    return {
      left: r.left + (r.width - w) / 2,
      top: r.top + (r.height - h) / 2,
      width: w,
      height: h,
    };
  }

  function clientToNorm(clientX, clientY) {
    const r = containRect();
    if (!r || !r.width || !r.height) return null;
    return {
      x: Math.min(1, Math.max(0, (clientX - r.left) / r.width)),
      y: Math.min(1, Math.max(0, (clientY - r.top) / r.height)),
      outside: clientX < r.left || clientY < r.top || clientX > r.left + r.width || clientY > r.top + r.height,
    };
  }

  function normToClient(nx, ny) {
    const r = containRect();
    if (!r || !r.width || !r.height) return null;
    return {
      x: r.left + Math.min(1, Math.max(0, nx)) * r.width,
      y: r.top + Math.min(1, Math.max(0, ny)) * r.height,
    };
  }

  function applyTransform() {
    if (zoomScale <= 1.001) {
      zoomScale = 1;
      panX = 0;
      panY = 0;
      screens.style.transform = '';
    } else {
      const maxPanX = Math.max(0, screens.clientWidth * (zoomScale - 1));
      const maxPanY = Math.max(0, screens.clientHeight * (zoomScale - 1));
      panX = Math.min(0, Math.max(-maxPanX, panX));
      panY = Math.min(0, Math.max(-maxPanY, panY));
      screens.style.transform = `translate(${panX}px, ${panY}px) scale(${zoomScale})`;
    }
    onZoom(zoomScale);
    refreshCursor();
  }

  function resetZoom() {
    zoomScale = 1;
    panX = 0;
    panY = 0;
    applyTransform();
  }

  function refreshCursor() {
    if (!cursorEl) return;
    if (!trackpad || !live || viewOnly) {
      cursorEl.classList.add('hidden');
      return;
    }
    const r = containRect();
    if (!r) return;
    cursorEl.classList.remove('hidden');
    const px = r.left + curX * r.width;
    const py = r.top + curY * r.height;
    cursorEl.style.transform = `translate(${px}px, ${py}px)`;
    cursorEl.classList.toggle('down', heldButtons.size > 0);
  }

  function emitMouse(payload) {
    if (!live || viewOnly) return;
    send({ type: 'mouse', ...payload });
  }

  function moveAbs(nx, ny) {
    curX = Math.min(1, Math.max(0, nx));
    curY = Math.min(1, Math.max(0, ny));
    emitMouse({ action: 'move', x: curX, y: curY });
    refreshCursor();
  }

  function mouseDown(button) {
    heldButtons.add(button);
    emitMouse({ action: 'down', button, x: curX, y: curY });
    refreshCursor();
  }

  function mouseUp(button) {
    heldButtons.delete(button);
    emitMouse({ action: 'up', button, x: curX, y: curY });
    refreshCursor();
  }

  function scroll(dx, dy) {
    emitMouse({ action: 'scroll', dx, dy });
  }

  function keyDown(code, key, mods = {}) {
    if (!live || viewOnly) return;
    heldKeys.add(code);
    send({
      type: 'key',
      down: true,
      code,
      key: key || undefined,
      ctrl: Boolean(mods.ctrl),
      shift: Boolean(mods.shift),
      alt: Boolean(mods.alt),
      meta: Boolean(mods.meta),
    });
  }

  function keyUp(code, key, mods = {}) {
    if (!live || viewOnly) return;
    heldKeys.delete(code);
    send({
      type: 'key',
      down: false,
      code,
      key: key || undefined,
      ctrl: Boolean(mods.ctrl),
      shift: Boolean(mods.shift),
      alt: Boolean(mods.alt),
      meta: Boolean(mods.meta),
    });
  }

  function sendCombo(codes) {
    if (!live || viewOnly || !codes?.length) return;
    const pressed = [];
    for (const code of codes) {
      if (!heldKeys.has(code) && !modifiers.has(code)) {
        keyDown(code);
        pressed.push(code);
      }
    }
    for (let i = pressed.length - 1; i >= 0; i--) {
      keyUp(pressed[i]);
    }
  }

  function sendText(text) {
    if (!live || viewOnly || !text) return;
    send({ type: 'text', text });
  }

  function clearLongPress() {
    if (longPressTimer) {
      clearTimeout(longPressTimer);
      longPressTimer = null;
    }
  }

  // ---- Desktop Pointer Events (RustDesk native absolute positioning) ----
  screens.addEventListener('pointermove', (e) => {
    if (!live || viewOnly) return;
    if (e.pointerType === 'touch') {
      handleTouchMove(e);
      return;
    }
    const p = clientToNorm(e.clientX, e.clientY);
    if (p && !p.outside) {
      onDesktopPointer();
      moveAbs(p.x, p.y);
    }
  }, { passive: true });

  screens.addEventListener('pointerdown', (e) => {
    if (!live || viewOnly) return;
    e.preventDefault();
    if (e.pointerType === 'touch') {
      handleTouchDown(e);
      return;
    }
    if (e.button < 0 || e.button > 4) return;
    const p = clientToNorm(e.clientX, e.clientY);
    if (!p || p.outside) return;
    onDesktopPointer();
    // Keep hidden IME sink focused on desktop so local CJK/IME composition works seamlessly.
    if (keySink && document.activeElement !== keySink) {
      prepareSink();
      keySink.focus({ preventScroll: true });
    }
    try { screens.setPointerCapture(e.pointerId); } catch {}
    moveAbs(p.x, p.y);
    mouseDown(e.button);
  });

  screens.addEventListener('pointerup', (e) => {
    if (!live || viewOnly) return;
    e.preventDefault();
    if (e.pointerType === 'touch') {
      handleTouchUp(e);
      return;
    }
    const p = clientToNorm(e.clientX, e.clientY);
    if (p) {
      curX = p.x;
      curY = p.y;
    }
    mouseUp(e.button);
  });

  screens.addEventListener('pointercancel', (e) => {
    if (e.pointerType === 'touch') {
      handleTouchUp(e, true);
    }
  });

  screens.addEventListener('contextmenu', (e) => e.preventDefault());

  screens.addEventListener('wheel', (e) => {
    if (!live || viewOnly) return;
    e.preventDefault();
    const now = performance.now();
    if (now - wheelLastMs > 180) {
      wheelAccX = 0;
      wheelAccY = 0;
    }
    wheelLastMs = now;
    // Normalize DOM wheel deltas into RustDesk wheel notch units:
    // ~100px (1 standard mouse click) = 1 notch, while fractional trackpad gestures accumulate smoothly.
    const unit = e.deltaMode === 1 ? 1 / 3 : e.deltaMode === 2 ? 3 : 1 / 100;
    wheelAccX += -e.deltaX * unit;
    wheelAccY += -e.deltaY * unit;

    const takeSteps = (acc) => {
      if (Math.abs(acc) >= 1) {
        return Math.trunc(acc);
      }
      if (Math.abs(acc) >= 0.3) {
        return acc > 0 ? 1 : -1;
      }
      return 0;
    };
    const sx = takeSteps(wheelAccX);
    const sy = takeSteps(wheelAccY);
    if (sx !== 0) wheelAccX = Math.abs(wheelAccX) >= 1 ? wheelAccX - sx : 0;
    if (sy !== 0) wheelAccY = Math.abs(wheelAccY) >= 1 ? wheelAccY - sy : 0;
    if (sx !== 0 || sy !== 0) {
      scroll(Math.max(-12, Math.min(12, sx)), Math.max(-12, Math.min(12, sy)));
    }
  }, { passive: false });

  // ---- Mobile Virtual Mouse / Touch Handling ----
  function emitTabletContacts(cancelled = false) {
    const contacts = [];
    let idx = 0;
    for (const t of touches.values()) {
      const p = clientToNorm(t.x, t.y);
      if (!p) continue;
      contacts.push({
        id: idx++,
        x: Math.round(p.x * 65535),
        y: Math.round(p.y * 65535),
      });
    }
    send({ type: 'touch', cancelled, contacts });
  }

  function handleTouchDown(e) {
    try { screens.setPointerCapture(e.pointerId); } catch {}
    const now = performance.now();
    touches.set(e.pointerId, {
      id: e.pointerId,
      startX: e.clientX,
      startY: e.clientY,
      x: e.clientX,
      y: e.clientY,
      prevX: e.clientX,
      prevY: e.clientY,
      time: now,
      moved: false,
    });

    if (tablet) {
      emitTabletContacts(false);
      return;
    }

    clearLongPress();
    if (touches.size === 2) {
      const [a, b] = [...touches.values()];
      pinchStartDist = Math.hypot(b.x - a.x, b.y - a.y) || 1;
      pinchStartScale = zoomScale;
      pinchMidX = (a.x + b.x) / 2;
      pinchMidY = (a.y + b.y) / 2;
      scrollLastX = pinchMidX;
      scrollLastY = pinchMidY;
      touchMode = trackpad ? 'tp-scroll' : 'scroll';
      return;
    }

    if (touches.size === 1) {
      if (trackpad) {
        // Double-tap-and-hold initiates drag in trackpad mode.
        if (lastTap && now - lastTap.time <= DOUBLE_TAP_MS &&
            Math.hypot(e.clientX - lastTap.x, e.clientY - lastTap.y) <= DOUBLE_TAP_SLOP_PX) {
          touchMode = 'tp-drag';
          mouseDown(0);
          lastTap = null;
        } else {
          touchMode = 'tp-move';
        }
        refreshCursor();
      } else {
        // Direct touch mode (`pointAndDrag`): tap = click, drag = move+drag, long-press = right click.
        const p = clientToNorm(e.clientX, e.clientY);
        if (p && !p.outside) {
          moveAbs(p.x, p.y);
          touchMode = 'tap';
          longPressTimer = setTimeout(() => {
            if (touchMode === 'tap' && touches.size === 1) {
              touchMode = 'right-clicked';
              mouseDown(2);
              setTimeout(() => mouseUp(2), 40);
            }
          }, LONG_PRESS_MS);
        }
      }
    }
  }

  function handleTouchMove(e) {
    const t = touches.get(e.pointerId);
    if (!t) return;
    t.prevX = t.x;
    t.prevY = t.y;
    t.x = e.clientX;
    t.y = e.clientY;
    const distFromStart = Math.hypot(t.x - t.startX, t.y - t.startY);
    if (distFromStart > TAP_SLOP_PX) {
      t.moved = true;
      clearLongPress();
    }

    if (tablet) {
      emitTabletContacts(false);
      return;
    }

    if (touches.size === 2) {
      const [a, b] = [...touches.values()];
      const dist = Math.hypot(b.x - a.x, b.y - a.y) || 1;
      const midX = (a.x + b.x) / 2;
      const midY = (a.y + b.y) / 2;
      const ratio = dist / pinchStartDist;
      if (touchMode !== 'pinch' && Math.abs(ratio - 1) > PINCH_THRESHOLD) {
        touchMode = 'pinch';
      }
      if (touchMode === 'pinch') {
        const nextScale = Math.min(MAX_ZOOM, Math.max(1, pinchStartScale * ratio));
        const ds = nextScale / zoomScale;
        panX = midX - (midX - panX) * ds + (midX - scrollLastX);
        panY = midY - (midY - panY) * ds + (midY - scrollLastY);
        zoomScale = nextScale;
        applyTransform();
      } else {
        const dx = (midX - scrollLastX) * 0.25;
        const dy = (midY - scrollLastY) * 0.25;
        if (Math.abs(dx) > 0.1 || Math.abs(dy) > 0.1) scroll(dx, dy);
      }
      scrollLastX = midX;
      scrollLastY = midY;
      return;
    }

    if (touches.size === 1) {
      if (trackpad) {
        const r = containRect();
        if (!r || !r.width || !r.height) return;
        const rawDx = t.x - t.prevX;
        const rawDy = t.y - t.prevY;
        const speed = Math.hypot(rawDx, rawDy) / 16;
        const gain = TRACKPAD_GAIN * (1 + Math.min(TRACKPAD_ACCEL_MAX, speed * TRACKPAD_ACCEL));
        moveAbs(curX + (rawDx * gain) / r.width, curY + (rawDy * gain) / r.height);
      } else if (touchMode === 'tap' && t.moved) {
        touchMode = 'drag';
        mouseDown(0);
        const p = clientToNorm(t.x, t.y);
        if (p) moveAbs(p.x, p.y);
      } else if (touchMode === 'drag') {
        const p = clientToNorm(t.x, t.y);
        if (p) moveAbs(p.x, p.y);
      }
    }
  }

  function handleTouchUp(e, cancelled = false) {
    const t = touches.get(e.pointerId);
    touches.delete(e.pointerId);
    clearLongPress();

    if (tablet) {
      emitTabletContacts(cancelled);
      return;
    }

    if (cancelled) {
      if (heldButtons.has(0)) mouseUp(0);
      touchMode = null;
      return;
    }

    const now = performance.now();
    if (touchMode === 'tp-drag' && touches.size === 0) {
      mouseUp(0);
    } else if (touchMode === 'drag' && touches.size === 0) {
      mouseUp(0);
    } else if (touchMode === 'tp-move' && t && !t.moved && now - t.time <= TAP_MAX_MS) {
      // Single tap in trackpad mode = left click at virtual cursor.
      mouseDown(0);
      setTimeout(() => mouseUp(0), 30);
      lastTap = { time: now, x: t.x, y: t.y };
    } else if (touchMode === 'tap' && t && !t.moved && now - t.time <= TAP_MAX_MS) {
      const p = clientToNorm(t.x, t.y);
      if (p && !p.outside) {
        moveAbs(p.x, p.y);
        mouseDown(0);
        setTimeout(() => mouseUp(0), 30);
      }
    } else if ((touchMode === 'scroll' || touchMode === 'tp-scroll') && touches.size === 0 && t && !t.moved && now - t.time <= TAP_MAX_MS) {
      // Two-finger tap = right click.
      mouseDown(2);
      setTimeout(() => mouseUp(2), 35);
    }

    if (touches.size === 0) {
      touchMode = null;
    }
  }

  // ---- Desktop Hardware Keyboard & IME Text ----
  function isPasteShortcut(e) {
    const isV = e.code === 'KeyV' || e.key === 'v' || e.key === 'V';
    if (!isV || e.altKey) return false;
    return hostPlatform === 'macos' ? (e.metaKey || e.ctrlKey) : (e.ctrlKey || e.metaKey);
  }

  function handleKeyEvent(e, down) {
    if (!live || viewOnly) return;
    if (e.target && typeof e.target.closest === 'function' && e.target.closest('#files-drawer')) return;
    if (e.isComposing || e.key === 'Process') return;
    if (down && e.ctrlKey && e.altKey && e.code === 'Escape') {
      e.preventDefault();
      onReleaseLocal?.();
      return;
    }
    if (down && hasPasteBarrier() && isPasteShortcut(e) && !e.shiftKey) {
      e.preventDefault();
      // Release any locally pressed modifier keys before synthesizing the remote paste shortcut.
      for (const code of [...heldKeys]) {
        if (/^(Control|Meta|OS|Alt|Shift)/.test(code)) keyUp(code);
      }
      void onPaste?.();
      return;
    }
    // Let hidden IME textarea handle mobile soft keyboard text input when focused.
    if (e.target === keySink && e.key === 'Unidentified') return;
    if (!e.code) return;
    e.preventDefault();
    const mods = { ctrl: e.ctrlKey, shift: e.shiftKey, alt: e.altKey, meta: e.metaKey };
    if (down) keyDown(e.code, e.key, mods);
    else keyUp(e.code, e.key, mods);
  }

  window.addEventListener('keydown', (e) => handleKeyEvent(e, true));
  window.addEventListener('keyup', (e) => handleKeyEvent(e, false));

  // Hidden textarea (`#key-sink`) drives mobile iOS/Android/HarmonyOS IME + CJK composition.
  function prepareSink() {
    keySink.value = '\u200b';
    try { keySink.setSelectionRange(1, 1); } catch {}
  }

  let composing = false;
  keySink.addEventListener('compositionstart', () => { composing = true; });
  keySink.addEventListener('compositionend', (e) => {
    composing = false;
    const text = (e.data || '').replace(/\u200b/g, '');
    if (text) sendText(text);
    prepareSink();
  });

  keySink.addEventListener('beforeinput', (e) => {
    if (!live || viewOnly || composing) return;
    if (e.inputType === 'deleteContentBackward') {
      e.preventDefault();
      sendCombo(['Backspace']);
      prepareSink();
    } else if (e.inputType === 'insertLineBreak' || e.inputType === 'insertParagraph') {
      e.preventDefault();
      sendCombo(['Enter']);
      prepareSink();
    } else if (e.inputType === 'insertText' && e.data) {
      e.preventDefault();
      if (modifiers.size > 0 && e.data.length === 1) {
        const ch = e.data.toUpperCase();
        const code = ch >= 'A' && ch <= 'Z' ? 'Key' + ch : ch >= '0' && ch <= '9' ? 'Digit' + ch : '';
        if (code) sendCombo([code]);
        else sendText(e.data);
      } else {
        sendText(e.data);
      }
      prepareSink();
    }
  });

  keySink.addEventListener('input', () => {
    if (composing) return;
    const clean = keySink.value.replace(/\u200b/g, '');
    if (clean) sendText(clean);
    prepareSink();
  });

  function focusKeys() {
    if (document.activeElement === keySink) {
      composing = false;
      keySink.blur();
    }
    keySink.inputMode = 'text';
    prepareSink();
    keySink.focus({ preventScroll: true });
  }

  function release() {
    clearLongPress();
    touches.clear();
    touchMode = null;
    for (const btn of [...heldButtons]) mouseUp(btn);
    for (const code of [...heldKeys]) keyUp(code);
    refreshCursor();
  }

  return {
    setLive(on) {
      live = Boolean(on);
      if (!live) release();
      refreshCursor();
    },
    setHost({ platform, viewOnly: ro }) {
      hostPlatform = platform || 'macos';
      viewOnly = Boolean(ro);
      refreshCursor();
    },
    setVideoSize(w, h) {
      if (w > 0 && h > 0) {
        const changed = !canvasLaidOut || videoW !== w || videoH !== h;
        videoW = w;
        videoH = h;
        if (changed) {
          layoutCanvas();
          refreshCursor();
        }
      }
    },
    setTrackpad(on) {
      trackpad = Boolean(on);
      if (trackpad) tablet = false;
      refreshCursor();
    },
    setTablet(on) {
      tablet = Boolean(on);
      if (tablet) trackpad = false;
      refreshCursor();
    },
    setVisible(area) {
      visibleArea = area;
      void visibleArea;
    },
    normToClient,
    setCanvas(nextCanvas) {
      canvas = nextCanvas;
      canvasLaidOut = false;
      layoutCanvas();
      refreshCursor();
    },
    isHeld(code) {
      return heldKeys.has(code);
    },
    keyDown,
    keyUp,
    mouseDown,
    mouseUp,
    scroll,
    sendCombo,
    sendText,
    focusKeys,
    resetZoom,
    refreshCursor,
    release,
  };
}
