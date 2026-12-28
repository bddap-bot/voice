// A touch counts as a gesture only as it lifts.
const GESTURES = ['pointerdown', 'pointerup', 'keydown'];

// Resumes `context` until it closes, whatever else stops it: at once, or at the next gesture where a browser asks for one.
export function keepRunning(context) {
  const resume = () => {
    if (context.state === 'closed') for (const type of GESTURES) removeEventListener(type, resume);
    else if (context.state !== 'running') context.resume().catch(() => {});
  };
  for (const type of GESTURES) addEventListener(type, resume);
  context.addEventListener('statechange', resume);
  resume();
}

export class Microphone {
  constructor({ ended, state }) {
    this.context = new AudioContext();
    this.output = this.context.createMediaStreamDestination();
    // An unconnected destination emits no frames, and a turn ends only on the quiet that is heard after it.
    this.silence = this.context.createConstantSource();
    this.silence.offset.value = 0;
    this.silence.connect(this.output);
    this.silence.start();
    this.context.addEventListener('statechange', () => this.state(this.context.state));
    keepRunning(this.context);
    this.ended = ended;
    this.state = state;
  }
  running() {
    return new Promise(resolve => {
      const settle = () => {
        if (this.context.state !== 'running' && this.context.state !== 'closed') return;
        this.context.removeEventListener('statechange', settle);
        resolve();
      };
      this.context.addEventListener('statechange', settle);
      settle();
      if (this.context.state !== 'running') this.state(this.context.state);
      if (this.context.state === 'suspended') this.context.resume().catch(() => {});
    });
  }
  async open(capture) {
    if (capture() && !this.opening) {
      const opening = this.opening = navigator.mediaDevices.getUserMedia({ audio: true }).then(stream => {
        if (this.opening !== opening) {
          stream.getTracks().forEach(track => track.stop());
          return;
        }
        this.input = stream;
        this.source = this.context.createMediaStreamSource(stream);
        this.source.connect(this.output);
        for (const track of stream.getAudioTracks()) {
          track.addEventListener('ended', () => {
            if (this.input === stream) this.ended(this.output.stream);
          });
        }
      }, error => {
        if (this.opening !== opening) return;
        this.opening = undefined;
        throw error;
      });
    }
    await this.opening;
    await this.running();
    return this.output.stream;
  }
  release() {
    this.opening = undefined;
    this.source?.disconnect();
    this.source = undefined;
    this.input?.getTracks().forEach(track => track.stop());
    this.input = undefined;
  }
  close() {
    this.release();
    this.output.stream.getTracks().forEach(track => track.stop());
    this.context.close();
  }
}
