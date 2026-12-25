import { bytes, constants } from './own-core.js';

const { rate } = constants.playback;

export async function decodeSpeech(audio) {
  const file = Uint8Array.from(atob(audio), (char) => char.charCodeAt(0));
  const decoded = await new OfflineAudioContext(1, 1, rate).decodeAudioData(file.buffer);
  return decoded.getChannelData(0).slice();
}

export class LivePlayback {
  constructor(onError, speaker = null, { onPause = () => {}, onPlayed = () => {} } = {}) {
    this.onError = onError;
    this.onPause = onPause;
    this.onPlayed = onPlayed;
    this.speaker = speaker;
    this.quietWaiters = [];
    this.closed = false;
  }
  async attach() {
    const context = this.context = new AudioContext({ sampleRate: rate });
    await context.audioWorklet.addModule(new URL('./playback-worklet.js', import.meta.url));
    if (this.closed) return null;
    this.node = new AudioWorkletNode(context, 'live-playback', { outputChannelCount: [1], numberOfInputs: 0, processorOptions: { core: bytes } });
    this.node.port.onmessage = ({ data }) => {
      if ('paused' in data) this.onPause(data.paused);
      if (data.played) this.onPlayed(data.played);
      if (data.quiet) for (const resolve of this.quietWaiters.splice(0)) resolve();
    };
    const destination = context.createMediaStreamDestination();
    this.node.connect(destination);
    this.outputStream = destination.stream;
    this.lifecycle = new AbortController();
    const options = { signal: this.lifecycle.signal };
    const recover = () => this.recover();
    document.addEventListener('visibilitychange', recover, options);
    for (const event of ['focus', 'pageshow', 'pointerdown', 'keydown']) window.addEventListener(event, recover, options);
    await context.resume();
    return this.closed ? null : this.outputStream;
  }
  recover() {
    if (this.closed || document.hidden || !this.context) return;
    // Resume each stage together: awaiting resume first can lose user activation.
    const pending = [];
    if (this.context.state !== 'running') pending.push(this.context.resume());
    if (this.speaker?.srcObject?.id === this.outputStream.id && this.speaker.paused) pending.push(this.speaker.play());
    Promise.all(pending).catch((error) => {
      // A browser may require a gesture after an interruption. Keep the session
      // and retry on the next pointer/key event instead of discarding its audio.
      if (!this.closed && error.name !== 'NotAllowedError' && error.name !== 'AbortError') this.onError(error);
    });
  }
  play(samples) {
    this.node?.port.postMessage({ samples }, [samples.buffer]);
  }
  // Drops what is queued; what plays from here on is reported under `clears`.
  clear(clears) {
    this.node?.port.postMessage({ clears });
  }
  pause(level) {
    this.node?.port.postMessage({ pause: level });
  }
  quiet(ms) {
    if (!this.node || this.closed) return Promise.resolve();
    return new Promise((resolve) => {
      this.quietWaiters.push(resolve);
      this.node.port.postMessage({ quiet: ms });
    });
  }
  async close() {
    this.closed = true;
    for (const resolve of this.quietWaiters.splice(0)) resolve();
    this.lifecycle?.abort();
    this.node?.disconnect();
    await this.context?.close().catch(() => {});
  }
}
