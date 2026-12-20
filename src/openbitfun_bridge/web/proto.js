// Binary and control wire helpers matching src/openbitfun_bridge/protocol.rs.

export const PKT_VIDEO = 0x01;
export const PKT_AUDIO_OPUS = 0x02;
export const PKT_KEYFRAME_REQ = 0x04;
export const PKT_FRAME_ACK = 0x08;

export const VIDEO_HEADER_LEN = 20;
export const AUDIO_HEADER_LEN = 16;

export const VIDEO_FLAG_KEYFRAME = 1 << 0;
export const VIDEO_FLAG_HARDWARE = 1 << 1;
export const VIDEO_FLAG_I444 = 1 << 2;

export const CODEC_BY_ID = ['h264', 'hevc', 'vp9', 'vp8', 'av1', 'jpeg'];

export function readVideoHeader(view) {
  const codecId = view.getUint8(1);
  const flags = view.getUint8(2);
  return {
    codec: CODEC_BY_ID[codecId] || 'jpeg',
    keyframe: (flags & VIDEO_FLAG_KEYFRAME) !== 0,
    hardware: (flags & VIDEO_FLAG_HARDWARE) !== 0,
    i444: (flags & VIDEO_FLAG_I444) !== 0,
    frameId: view.getUint32(4, true),
    width: view.getUint16(8, true),
    height: view.getUint16(10, true),
    captureUs: Number(view.getBigUint64(12, true)),
  };
}

export function readAudioHeader(view) {
  return {
    channels: view.getUint8(1),
    sampleRateKhz: view.getUint16(2, true),
    seq: view.getUint32(4, true),
    captureUs: Number(view.getBigUint64(8, true)),
  };
}

export function frameAck(frameId, decodeMs = 0) {
  const buf = new ArrayBuffer(8);
  const view = new DataView(buf);
  view.setUint8(0, PKT_FRAME_ACK);
  view.setUint8(1, 0);
  const tenths = Math.min(0xffff, Math.max(0, Math.round(decodeMs * 10)));
  view.setUint16(2, tenths, true);
  view.setUint32(4, frameId >>> 0, true);
  return new Uint8Array(buf);
}

export function keyframeRequest() {
  return Uint8Array.of(PKT_KEYFRAME_REQ, 0);
}

/** Validate messages injected by native NSH WebView bridge or same-origin window. */
export function isViewerMessage(event, target) {
  if (event.source === null) {
    return event.isTrusted === false && event.origin === '' && typeof event.data === 'string';
  }
  return event.source === target && event.origin !== 'null' && event.origin === target.location.origin;
}

export function redialDelay(attempt) {
  return Math.min(3000, 250 * Math.pow(1.6, Math.min(attempt, 6)));
}

export async function decoderSupports(Decoder, config) {
  if (!Decoder || typeof Decoder.isConfigSupported !== 'function') return false;
  try {
    const res = await Decoder.isConfigSupported(config);
    return res?.supported === true;
  } catch {
    return false;
  }
}
