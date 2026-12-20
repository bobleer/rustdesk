// WebCodecs Opus audio decoder + Web Audio output.

import { AUDIO_HEADER_LEN, decoderSupports, readAudioHeader } from './proto.js';

export async function decodesOpus() {
  if (typeof globalThis.AudioDecoder === 'undefined' || typeof globalThis.EncodedAudioChunk === 'undefined') {
    return false;
  }
  return decoderSupports(AudioDecoder, { codec: 'opus', sampleRate: 48000, numberOfChannels: 2 });
}

export function createSound(onNotice = () => {}) {
  let enabled = false;
  let ctx = null;
  let node = null;
  let decoder = null;
  let ready = false;
  let starting = false;

  async function ensureStarted() {
    if (ready || starting || !enabled) return;
    if (typeof globalThis.AudioDecoder === 'undefined' || typeof globalThis.AudioContext === 'undefined') {
      return;
    }
    starting = true;
    try {
      ctx = new AudioContext({ sampleRate: 48000, latencyHint: 'interactive' });
      await ctx.audioWorklet.addModule('/audio-worklet.js');
      node = new AudioWorkletNode(ctx, 'pcm-ring-processor', { outputChannelCount: [2] });
      node.connect(ctx.destination);
      decoder = new AudioDecoder({
        output: (audioData) => {
          if (!enabled || !node) {
            audioData.close();
            return;
          }
          const frames = audioData.numberOfFrames;
          const l = new Float32Array(frames);
          const r = new Float32Array(frames);
          try {
            audioData.copyTo(l, { planeIndex: 0, format: 'f32-planar' });
            audioData.copyTo(r, { planeIndex: audioData.numberOfChannels > 1 ? 1 : 0, format: 'f32-planar' });
            node.port.postMessage({ l, r }, [l.buffer, r.buffer]);
          } catch {}
          audioData.close();
        },
        error: () => {
          stop();
          onNotice('audio_unavailable');
        },
      });
      decoder.configure({ codec: 'opus', sampleRate: 48000, numberOfChannels: 2 });
      ready = true;
    } catch {
      stop();
    } finally {
      starting = false;
    }
  }

  function enable(on) {
    enabled = Boolean(on);
    if (!enabled) {
      if (ctx && ctx.state === 'running') ctx.suspend().catch(() => {});
      return;
    }
    if (ctx && ctx.state === 'suspended') {
      ctx.resume().catch(() => {});
    }
    void ensureStarted();
  }

  function receive(view, bytes) {
    if (!enabled || bytes.length <= AUDIO_HEADER_LEN) return;
    if (!ready) {
      void ensureStarted();
      return;
    }
    if (ctx && ctx.state === 'suspended') ctx.resume().catch(() => {});
    const header = readAudioHeader(view);
    const payload = bytes.subarray(AUDIO_HEADER_LEN);
    try {
      decoder.decode(new EncodedAudioChunk({
        type: 'key',
        timestamp: header.captureUs || Math.round(performance.now() * 1000),
        data: payload,
      }));
    } catch {}
  }

  function stop() {
    ready = false;
    starting = false;
    try { decoder?.close(); } catch {}
    decoder = null;
    try { node?.disconnect(); } catch {}
    node = null;
    try { ctx?.close(); } catch {}
    ctx = null;
  }

  return { enable, receive, stop };
}
