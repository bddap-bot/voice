class Tap extends AudioWorkletProcessor {
  constructor({ processorOptions }) {
    super();
    this.length = processorOptions.chunk;
    this.chunk = new Float32Array(this.length);
    this.filled = 0;
    this.port.onmessage = ({ data }) => {
      if (data.audio) this.audio = data.audio;
      if (data.close) this.audio = this.audio?.close();
    };
  }
  process([input]) {
    for (const sample of input[0] ?? []) {
      this.chunk[this.filled++] = sample;
      if (this.filled < this.length) continue;
      this.audio?.postMessage(this.chunk, [this.chunk.buffer]);
      this.chunk = new Float32Array(this.length);
      this.filled = 0;
    }
    return true;
  }
}
registerProcessor('tap', Tap);
