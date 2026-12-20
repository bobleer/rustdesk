// Cross-platform multi-codec video decoder supporting HEVC, H.264, VP9, VP8, AV1
// via WebCodecs VideoDecoder, plus automatic JPEG raster decoding fallback.

import { decoderSupports } from './proto.js';

const CODEC_PROBES = {
  // Prefer hev1 (in-band VPS/SPS/PPS Annex-B) before hvc1 for WebCodecs compatibility.
  hevc: ['hev1.1.6.L123.B0', 'hvc1.1.6.L123.B0'],
  h264: ['avc1.640033', 'avc1.4D002A', 'avc1.42E01F'],
  vp9: ['vp09.00.41.08', 'vp09.00.31.08'],
  vp8: ['vp8'],
  av1: ['av01.0.08M.08', 'av01.0.04M.08'],
};

const MATCHED_CODEC_STRING = new Map();

const DECODER_LADDER = [
  { name: 'hw-lowlatency', optimizeForLatency: true, hardwareAcceleration: 'prefer-hardware' },
  { name: 'auto', optimizeForLatency: true },
  { name: 'sw', optimizeForLatency: true, hardwareAcceleration: 'prefer-software' },
];

const STALL_MS = 1800;

export async function probeViewerCodecs() {
  const supported = [];
  const hasWebCodecs = typeof globalThis.VideoDecoder !== 'undefined' && typeof globalThis.EncodedVideoChunk !== 'undefined';
  if (hasWebCodecs) {
    for (const [name, strings] of Object.entries(CODEC_PROBES)) {
      let matched = null;
      for (const codec of strings) {
        if (await decoderSupports(VideoDecoder, { codec, optimizeForLatency: true })) {
          matched = codec;
          break;
        }
      }
      if (matched) {
        MATCHED_CODEC_STRING.set(name, matched);
        supported.push(name);
      }
    }
  }
  supported.push('jpeg');
  return supported;
}

export function createRasterDecoder(budget = 1500) {
  const fallbackImage = new Set();
  return async (blob) => {
    if (globalThis.createImageBitmap && !fallbackImage.has(blob.type)) {
      let timer;
      let expired = false;
      try {
        const bm = await Promise.race([
          createImageBitmap(blob).then((v) => {
            if (!expired) return v;
            v.close?.();
            return undefined;
          }),
          new Promise((resolve) => { timer = setTimeout(resolve, budget); }),
        ]);
        clearTimeout(timer);
        expired = true;
        if (bm) return bm;
      } catch {
        clearTimeout(timer);
        expired = true;
      }
    }
    fallbackImage.add(blob.type);
    const img = new Image();
    const url = URL.createObjectURL(blob);
    let timer;
    try {
      img.src = url;
      await Promise.race([
        img.decode(),
        new Promise((_, reject) => { timer = setTimeout(() => reject(new Error('Image decode timeout')), budget * 2); }),
      ]);
      return img;
    } finally {
      clearTimeout(timer);
      URL.revokeObjectURL(url);
    }
  };
}

function webCodecsConfig(codec, width, height, i444, step) {
  const ladder = DECODER_LADDER[Math.min(step, DECODER_LADDER.length - 1)];
  let codecStr = MATCHED_CODEC_STRING.get(codec);
  if (!codecStr || i444) {
    switch (codec) {
      case 'hevc':
        codecStr = 'hev1.1.6.L123.B0';
        break;
      case 'h264':
        codecStr = 'avc1.640033';
        break;
      case 'vp9':
        codecStr = i444 ? 'vp09.01.41.08' : 'vp09.00.41.08';
        break;
      case 'vp8':
        codecStr = 'vp8';
        break;
      case 'av1':
        codecStr = i444 ? 'av01.1.08M.08' : 'av01.0.08M.08';
        break;
      default:
        return null;
    }
  }
  const cfg = {
    codec: codecStr,
    optimizeForLatency: ladder.optimizeForLatency,
  };
  if (width > 0 && height > 0) {
    cfg.codedWidth = width;
    cfg.codedHeight = height;
  }
  if (ladder.hardwareAcceleration) cfg.hardwareAcceleration = ladder.hardwareAcceleration;
  return cfg;
}

export class MultiCodecVideoStream {
  constructor(canvas, callbacks) {
    this.canvas = canvas;
    this.cb = callbacks;
    this.ctx = null;
    this.decoder = null;
    this.codec = null;
    this.i444 = false;
    this.codedW = 0;
    this.codedH = 0;
    this.ladderStep = 0;
    this.waitingForKey = true;
    this.pending = new Map(); // timestamp_us -> { frameId, submittedAt }
    this.lastOutputAt = 0;
    this.firstInFlightAt = 0;
    this.drawingRaster = false;
    this.rasterDecoder = createRasterDecoder();
    this.setCanvas(canvas);
  }

  setCanvas(canvas) {
    this.canvas = canvas;
    try {
      this.ctx = canvas.getContext('2d', { alpha: false, desynchronized: true, colorSpace: 'display-p3' });
    } catch {
      this.ctx = canvas.getContext('2d', { alpha: false, desynchronized: true });
    }
  }

  release() {
    if (this.decoder) {
      try { this.decoder.close(); } catch {}
      this.decoder = null;
    }
    this.pending.clear();
    this.waitingForKey = true;
    this.codec = null;
    this.codedW = 0;
    this.codedH = 0;
    this.firstInFlightAt = 0;
  }

  async onFrame(header, payload) {
    if (this.cb.paused?.()) {
      this.cb.ack?.(header.frameId, 0);
      return;
    }
    if (header.codec === 'jpeg') {
      await this.decodeJpeg(header, payload);
      return;
    }
    if (typeof globalThis.VideoDecoder === 'undefined') {
      this.cb.onDecoderFailed?.(header.codec);
      return;
    }

    const needsConfigure =
      !this.decoder ||
      this.decoder.state === 'closed' ||
      this.codec !== header.codec ||
      this.i444 !== header.i444 ||
      this.codedW !== header.width ||
      this.codedH !== header.height;

    if (needsConfigure) {
      if (this.codec !== header.codec) {
        this.ladderStep = 0;
      }
      if (!header.keyframe) {
        this.cb.requestKeyframe?.();
        return;
      }
      const ok = await this.configureDecoder(header.codec, header.width, header.height, header.i444);
      if (!ok) {
        this.cb.onDecoderFailed?.(header.codec);
        return;
      }
    }

    if (this.waitingForKey && !header.keyframe) {
      this.cb.requestKeyframe?.();
      return;
    }
    if (header.keyframe) this.waitingForKey = false;

    const now = performance.now();
    const ts = header.captureUs || Math.round(now * 1000);
    if (this.pending.size === 0) this.firstInFlightAt = now;
    this.pending.set(ts, { frameId: header.frameId, submittedAt: now });

    try {
      const chunk = new EncodedVideoChunk({
        type: header.keyframe ? 'key' : 'delta',
        timestamp: ts,
        data: payload,
      });
      this.decoder.decode(chunk);
    } catch {
      this.handleDecodeError(header.codec);
    }
  }

  async configureDecoder(codec, width, height, i444) {
    if (this.decoder) {
      try { this.decoder.close(); } catch {}
      this.decoder = null;
    }
    this.pending.clear();
    this.firstInFlightAt = 0;

    for (let step = this.ladderStep; step < DECODER_LADDER.length; step++) {
      const cfg = webCodecsConfig(codec, width, height, i444, step);
      if (!cfg) return false;
      const supported = await decoderSupports(VideoDecoder, cfg);
      if (!supported) continue;

      try {
        const decoder = new VideoDecoder({
          output: (frame) => this.drawVideoFrame(frame),
          error: () => this.handleDecodeError(codec),
        });
        decoder.configure(cfg);
        this.decoder = decoder;
        this.codec = codec;
        this.i444 = i444;
        this.codedW = width;
        this.codedH = height;
        this.ladderStep = step;
        this.waitingForKey = true;
        return true;
      } catch {
        continue;
      }
    }
    return false;
  }

  drawVideoFrame(frame) {
    const now = performance.now();
    this.lastOutputAt = now;
    const w = frame.displayWidth || frame.codedWidth;
    const h = frame.displayHeight || frame.codedHeight;
    if (this.canvas.width !== w || this.canvas.height !== h) {
      this.canvas.width = w;
      this.canvas.height = h;
      this.cb.onSize?.(w, h);
    }
    if (this.ctx) {
      this.ctx.drawImage(frame, 0, 0, w, h);
    }
    const meta = this.pending.get(frame.timestamp);
    if (meta) {
      this.pending.delete(frame.timestamp);
      this.cb.ack?.(meta.frameId, Math.max(0.1, now - meta.submittedAt));
    }
    if (this.pending.size === 0) this.firstInFlightAt = 0;
    frame.close();
    this.cb.onPainted?.(w, h, this.codec);
  }

  async decodeJpeg(header, payload) {
    if (this.drawingRaster) {
      this.cb.ack?.(header.frameId, 0);
      return;
    }
    this.drawingRaster = true;
    const start = performance.now();
    let img;
    try {
      const blob = new Blob([payload], { type: 'image/jpeg' });
      img = await this.rasterDecoder(blob);
      const w = img.width || header.width;
      const h = img.height || header.height;
      if (this.canvas.width !== w || this.canvas.height !== h) {
        this.canvas.width = w;
        this.canvas.height = h;
        this.cb.onSize?.(w, h);
      }
      this.ctx?.drawImage(img, 0, 0, w, h);
      this.codec = 'jpeg';
      this.cb.ack?.(header.frameId, Math.max(0.1, performance.now() - start));
      this.cb.onPainted?.(w, h, 'jpeg');
    } catch {
      this.cb.onDecoderFailed?.('jpeg');
    } finally {
      img?.close?.();
      this.drawingRaster = false;
    }
  }

  handleDecodeError(codec) {
    if (this.ladderStep + 1 < DECODER_LADDER.length) {
      this.ladderStep += 1;
      this.release();
      this.cb.requestKeyframe?.();
    } else {
      this.ladderStep = 0;
      this.release();
      this.cb.onDecoderFailed?.(codec);
    }
  }

  checkStall() {
    if (!this.decoder || !this.firstInFlightAt || this.pending.size === 0) return;
    if (performance.now() - this.firstInFlightAt > STALL_MS) {
      this.handleDecodeError(this.codec);
    }
  }
}
