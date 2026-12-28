import { Core } from './core.js';

const REPORT_SECONDS = 0.02;

// Plays what it is given and reports how much of it, since the newest clear, has played, and how the mouth that speaks it moves.
class LivePlaybackProcessor extends AudioWorkletProcessor {
  constructor({ processorOptions: { core } }) {
    super();
    this.core = new Core(new WebAssembly.Module(core));
    this.core.call('playback_start');
    this.clear(0);
    this.quiet = null;
    this.mouth = { open: 0, viseme: 0 };
    this.port.onmessage = ({ data }) => {
      if ('clears' in data) {
        this.core.call('playback_clear');
        this.clear(data.clears);
      }
      if (data.samples) this.core.give(data.samples).call('playback_push');
      if ('pause' in data && this.core.call('playback_pause', data.pause)) this.port.postMessage({ paused: true });
      if ('quiet' in data) {
        this.core.call('playback_listen_for_quiet');
        this.quiet = data.quiet;
      }
    };
  }
  clear(clears) {
    Object.assign(this, { clears, count: 0, reported: 0 });
  }
  process(inputs, [[output]]) {
    const paused = this.core.call('playback_paused');
    this.count += this.core.call('playback_pull', output.length);
    output.set(this.core.taken(output.length));
    const [open, viseme] = [this.core.call('playback_mouth'), this.core.call('playback_viseme')];
    if (open !== this.mouth.open || viseme !== this.mouth.viseme) this.port.postMessage({ mouth: this.mouth = { open, viseme } });
    const unreported = this.count - this.reported;
    if (unreported >= REPORT_SECONDS * sampleRate || unreported && !this.core.call('playback_queued')) {
      this.reported = this.count;
      this.port.postMessage({ played: { clears: this.clears, count: this.count } });
    }
    if (paused && !this.core.call('playback_paused')) this.port.postMessage({ paused: false });
    if (this.quiet !== null && this.core.call('playback_quiet', this.quiet)) {
      this.quiet = null;
      this.port.postMessage({ quiet: true });
    }
    return true;
  }
}
registerProcessor('live-playback', LivePlaybackProcessor);
