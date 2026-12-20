// Ring-buffer AudioWorklet processor for low-latency decoded Opus audio playback.
class PcmRingProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this.cap = 48000;
    this.left = new Float32Array(this.cap);
    this.right = new Float32Array(this.cap);
    this.readPos = 0;
    this.writePos = 0;
    this.buffered = 0;
    this.port.onmessage = (e) => {
      const { l, r } = e.data || {};
      if (!l || !r) return;
      for (let i = 0; i < l.length; i++) {
        if (this.buffered >= this.cap) {
          this.readPos = (this.readPos + 1) % this.cap;
          this.buffered--;
        }
        this.left[this.writePos] = l[i];
        this.right[this.writePos] = r[i];
        this.writePos = (this.writePos + 1) % this.cap;
        this.buffered++;
      }
    };
  }

  process(_inputs, outputs) {
    const out = outputs[0];
    if (!out || !out.length) return true;
    const ch0 = out[0];
    const ch1 = out[1] || out[0];
    for (let i = 0; i < ch0.length; i++) {
      if (this.buffered > 0) {
        ch0[i] = this.left[this.readPos];
        ch1[i] = this.right[this.readPos];
        this.readPos = (this.readPos + 1) % this.cap;
        this.buffered--;
      } else {
        ch0[i] = 0;
        ch1[i] = 0;
      }
    }
    return true;
  }
}

registerProcessor('pcm-ring-processor', PcmRingProcessor);
