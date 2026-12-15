import { PlaybackBuffer } from './playback-buffer.js';
import { FRAME, RATE, TURN } from './turn.js';

class LivePlaybackProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this.buffer = new PlaybackBuffer(sampleRate * 180, Math.ceil(sampleRate * 0.15), { recent: sampleRate * TURN.overMs / 1000, window: sampleRate * TURN.onsetFrames * FRAME / RATE, pause: Math.round(sampleRate * TURN.pauseMs / 1000), floor: 10 ** (TURN.echoDb / 20) });
    this.failed = false;
    this.quiet = null;
    this.port.onmessage = ({ data }) => {
      if (data.type === 'clear') this.buffer.clear();
      if (data.type === 'silence') this.buffer.silence(data.on);
      if (data.type === 'replay') this.buffer.replay();
      if (data.type === 'turn-started') this.buffer.turnStarted();
      if (data.type === 'pause' && this.buffer.pause(data.level)) this.port.postMessage({ paused: true });
      if (data.type === 'quiet') {
        this.quiet = Math.round(sampleRate * data.ms / 1000);
        this.buffer.silentRun = 0;
      }
    };
  }
  process(inputs, outputs) {
    const output = outputs[0][0];
    if (this.failed) { output.fill(0); return true; }
    const paused = this.buffer.paused;
    try { this.buffer.process(inputs[0]?.[0] ?? new Float32Array(output.length), output); }
    catch (error) { this.failed = true; output.fill(0); this.port.postMessage({ error: error.message }); }
    if (paused && !this.buffer.paused) this.port.postMessage({ paused: false });
    if (this.quiet !== null && this.buffer.quiet(this.quiet)) {
      this.quiet = null;
      this.port.postMessage({ quiet: true });
    }
    return true;
  }
}
registerProcessor('live-playback', LivePlaybackProcessor);
