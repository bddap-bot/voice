import { Core } from './core.js';

class SpeakerGateProcessor extends AudioWorkletProcessor {
  constructor({ processorOptions: { core, chunk } }) {
    super();
    this.core = new Core(new WebAssembly.Module(core));
    this.core.call('granted_start');
    this.chunk = new Float32Array(chunk);
    this.filled = 0;
    this.port.onmessage = ({ data }) => ('open' in data ? this.core.call('granted_open', data.open) : this.core.call('granted_close', data.close));
  }
  process([input], [output]) {
    const samples = input[0] ?? new Float32Array(output[0].length);
    for (const sample of samples) {
      this.chunk[this.filled++] = sample;
      if (this.filled < this.chunk.length) continue;
      const { length } = this.chunk;
      this.port.postMessage(this.chunk, [this.chunk.buffer]);
      this.chunk = new Float32Array(length);
      this.filled = 0;
    }
    output[0].set(this.core.taken(this.core.give(samples).call('granted_heard')));
    return true;
  }
}
registerProcessor('speaker-gate', SpeakerGateProcessor);
