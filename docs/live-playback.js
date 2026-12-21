import { audioDiagnostics } from './audio-diagnostics.js';
export class LivePlayback {
  constructor(onError, speaker = null, onPause = () => {}) {
    this.onError = onError;
    this.onPause = onPause;
    this.speaker = speaker;
    this.quietWaiters = [];
    this.closed = false;
  }
  async attach() {
    const context = this.context = new AudioContext({ sampleRate: 22050 });
    audioDiagnostics()?.context(context, 'playback-context');
    await context.audioWorklet.addModule(new URL('./playback-worklet.js', import.meta.url));
    if (this.closed) return null;
    this.node = new AudioWorkletNode(context, 'live-playback', { outputChannelCount: [1], numberOfInputs: 0 });
    this.node.port.onmessage = ({ data }) => {
      if (data.error) this.onError(new Error(data.error));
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
  push(reply, { pcm, words, rate, offset, part }) {
    if (rate !== this.context.sampleRate || offset !== reply.samples || !Array.isArray(words) ||
        (words.length ? offset !== reply.wordEnd : part !== reply.expected[reply.next - 1]?.part)) throw new Error('Invalid speech sequence');
    const bytes = Uint8Array.from(atob(pcm), c => c.charCodeAt(0));
    const samples = new Int16Array(bytes.buffer);
    if (!samples.length) throw new Error('Empty speech frame');
    for (const { word, start, end } of words) {
      const expected = reply.expected[reply.next++];
      if (!expected || expected.part !== part || expected.word !== word || !Number.isSafeInteger(start) || !Number.isSafeInteger(end) ||
          start < Math.max(offset, reply.wordEnd) || end <= start) throw new Error('Invalid word timing');
      reply.wordEnd = end;
    }
    reply.samples += samples.length;
    if (reply.samples > reply.wordEnd) throw new Error('Missing word timing');
    this.reply = reply;
    this.node.port.postMessage({ type: 'speech', stamp: reply.stamp, samples, words }, [bytes.buffer]);
  }
  finish() {
    this.node.port.postMessage({ type: 'finish' });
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
