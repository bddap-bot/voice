import { PlaybackBuffer } from './playback-buffer.js';
import { FRAME, RATE, TURN } from './turn.js';

class LivePlaybackProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this.buffer = new PlaybackBuffer(sampleRate * 180, { recent: sampleRate * TURN.overMs / 1000, window: sampleRate * TURN.onsetFrames * FRAME / RATE, pause: Math.round(sampleRate * TURN.pauseMs / 1000), floor: 10 ** (TURN.echoDb / 20) });
    this.reset();
    this.quiet = null;
    this.port.onmessage = ({ data }) => {
      if (data.type === 'clear') this.reset();
      if (data.type === 'speech') {
        this.stamp = data.stamp;
        for (const word of data.words) this.words.push(word);
        try { this.buffer.queue(data.samples, 1 / 32768); }
        catch (error) { this.reset(); this.port.postMessage({ error: error.message }); }
      }
      if (data.type === 'finish') this.finished = true;
      if (data.type === 'pause' && this.buffer.pause(data.level)) this.port.postMessage({ paused: true });
      if (data.type === 'quiet') {
        this.quiet = Math.round(sampleRate * data.ms / 1000);
        this.buffer.silentRun = 0;
      }
    };
  }
  reset() {
    this.buffer.clear();
    this.words = [];
    this.cursor = 0;
    this.finished = false;
    this.stamp = null;
  }
  process(inputs, outputs) {
    const paused = this.buffer.paused;
    const queued = this.buffer.size;
    this.buffer.process([], outputs[0][0]);
    this.cursor += queued - this.buffer.size;
    while (this.words.length && this.words[0].start < this.cursor) {
      this.port.postMessage({ stamp: this.stamp, word: this.words.shift().word });
    }
    if (this.finished && !this.buffer.size) {
      this.port.postMessage({ stamp: this.stamp, done: true });
      this.reset();
    }
    if (paused && !this.buffer.paused) this.port.postMessage({ paused: false });
    if (this.quiet !== null && this.buffer.quiet(this.quiet)) {
      this.quiet = null;
      this.port.postMessage({ quiet: true });
    }
    return true;
  }
}
registerProcessor('live-playback', LivePlaybackProcessor);
