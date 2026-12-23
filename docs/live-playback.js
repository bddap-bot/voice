const RATE = 24000;

export async function decodeSpeech(audio) {
  const bytes = Uint8Array.from(atob(audio), (char) => char.charCodeAt(0));
  const decoded = await new OfflineAudioContext(1, 1, RATE).decodeAudioData(bytes.buffer);
  return decoded.getChannelData(0).slice();
}

export class LivePlayback {
  constructor(onError, speaker = null, onPause = () => {}) {
    this.onError = onError;
    this.onPause = onPause;
    this.speaker = speaker;
    this.quietWaiters = [];
    this.closed = false;
  }
  async attach() {
    const context = this.context = new AudioContext({ sampleRate: RATE });
    await context.audioWorklet.addModule(new URL('./playback-worklet.js', import.meta.url));
    if (this.closed) return null;
    this.node = new AudioWorkletNode(context, 'live-playback', { outputChannelCount: [1], numberOfInputs: 0 });
    this.node.port.onmessage = ({ data }) => {
      if ('paused' in data) this.onPause(data.paused);
      if (this.reply && data.stamp === this.reply.stamp) {
        const reply = this.reply;
        if (data.done) this.reply = null;
        reply.played(data);
      }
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
  play(reply, { samples, words }) {
    this.reply = reply;
    this.node.port.postMessage({ type: 'speech', stamp: reply.stamp, samples, words }, [samples.buffer]);
  }
  finish(reply) {
    this.reply = reply;
    this.node.port.postMessage({ type: 'finish', stamp: reply.stamp });
  }
  interrupt() {
    this.reply = null;
    this.node?.port.postMessage({ type: 'clear' });
  }
  pause(level) {
    this.node?.port.postMessage({ type: 'pause', level });
  }
  quiet(ms = 2000) {
    if (!this.node || this.closed) return Promise.resolve();
    return new Promise((resolve) => {
      this.quietWaiters.push(resolve);
      this.node.port.postMessage({ type: 'quiet', ms });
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
