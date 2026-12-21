export const TURN = {
  // SAVA (Apache-2.0): P(speech) and P(the turn has ended) every 40 ms of 16 kHz audio; docs/turn/sava.onnx is its streaming step over these weights.
  url: 'https://huggingface.co/inworld/sava/resolve/1beae7c1dd0df6b0f92030644fc905eb087dc6a0/sava.safetensors',
  sha256: 'aa610ee9b5d3d1be96f70581a8a3affe7cf20d06816b4ada1efdd8ab6274be34',
  speech: 0.5,
  ended: 0.9,
  // Longer than the gap between two words of Live's transcript, 0.73 s at most in recorded sessions, so a hand-off carries the whole request.
  settleMs: 1000,
  // How much later than the latest of the last LAGS turns Live's last word of a turn may arrive after the speech ended: 0.2 s at most between turns of recorded sessions.
  marginMs: 300,
  lags: 8,
  // Longer than the pause between the sentences of one spoken request.
  quietMs: 3000,
  // Speech starting over Live's pauses it this long: longer than Live takes to transcribe the first words of an interruption, 1.6 s at most in recorded sessions, so a real one is discarded before it would play on.
  pauseMs: 2000,
  // Live's speech this recent, or queued, is being talked over; its loudest over about this long is what its echo is weighed against.
  overMs: 500,
  // Speech at the microphone quieter than this against Live's is taken for what echo cancellation left of Live's own voice.
  echoDb: 0,
  // The judge's P(speech) is for the frame three back, so the level of speech it hears start is read over the newest four.
  onsetFrames: 4,
};
export const RATE = 16000;
export const FRAME = 640;
export const GRAPH = 'sava.onnx';
export const WEIGHTS = 'sava.f32';

// The published weights are bf16, the top half of each f32; the graph reads them widened, which costs the runtimes nothing at load.
export function widen(safetensors) {
  const bytes = safetensors instanceof Uint8Array ? safetensors : new Uint8Array(safetensors);
  const body = bytes.subarray(8 + Number(new DataView(bytes.buffer, bytes.byteOffset, 8).getBigUint64(0, true)));
  const out = new Uint8Array(body.length * 2);
  for (let at = 0; at < body.length; at += 2) {
    out[2 * at + 2] = body[at];
    out[2 * at + 3] = body[at + 1];
  }
  return out;
}

export const next = (name) => `${name}_next`;

export class TurnEnd {
  constructor() {
    this.speaking = false;
    this.ended = false;
  }
  frame(speech, turn) {
    if (speech >= TURN.speech) Object.assign(this, { speaking: true, ended: false });
    else if (this.speaking && turn >= TURN.ended) Object.assign(this, { speaking: false, ended: true });
    return this.ended;
  }
}

export function turnStream(ort, session) {
  const inputs = session.inputMetadata.filter(({ name }) => name !== 'pcm');
  const zero = ({ name, type, shape }) => {
    const size = shape.reduce((product, length) => product * length, 1);
    return [name, type === 'int64' ? new ort.Tensor('int64', new BigInt64Array(size), shape) : new ort.Tensor(type, new Float32Array(size), shape)];
  };
  let state = Object.fromEntries(inputs.map(zero));
  const end = new TurnEnd();
  let pending = new Float32Array(0);
  return {
    async push(samples) {
      const joined = new Float32Array(pending.length + samples.length);
      joined.set(pending);
      joined.set(samples, pending.length);
      const frames = [];
      let at = 0;
      for (; at + FRAME <= joined.length; at += FRAME) {
        const output = await session.run({ pcm: new ort.Tensor('float32', joined.slice(at, at + FRAME), [1, FRAME]), ...state });
        state = Object.fromEntries(inputs.map(({ name }) => [name, output[next(name)]]));
        const speech = output.speech.data[0];
        const turn = output.turn.data[0];
        frames.push({ speech, turn, ended: end.frame(speech, turn) });
      }
      pending = joined.slice(at);
      return frames;
    },
  };
}

// Holds a hand-off until the turn sounds ended and Live's transcript holds all of it. Live's last word of a turn arrives a steady time after the speech ends, measured on each turn: once the judge says where the speech ended, the hand-off goes that long plus a margin after it, but never later than the settle after the last word, which decides alone before any turn has been measured, without that end, or after a word later than the lag; a turn never called ended goes after the quiet.
export class HandOffHold {
  constructor({ handOff, now = () => Date.now(), later = (...args) => globalThis.setTimeout(...args), cancel = (timer) => globalThis.clearTimeout(timer), log = () => {} }) {
    Object.assign(this, { handOff, now, later, cancel, log });
    this.held = null;
    this.heardAt = null;
    this.finished = false;
    this.speechEnd = null;
    this.lags = [];
    this.measured = null;
    this.timer = null;
  }
  due(id, owned) {
    if (this.held) {
      if (owned) this.held.id = id;
      return;
    }
    this.held = { id, since: this.now() };
    this.step();
  }
  heard() {
    this.heardAt = this.now();
    if (!this.held && this.speechEnd !== null && this.measured === this.speechEnd) this.measure();
    this.step();
  }
  ended(finished, speechEnd = null) {
    this.finished = finished;
    this.speechEnd = finished && Number.isFinite(speechEnd) ? speechEnd : null;
    this.step();
  }
  take() {
    const id = this.held?.id ?? null;
    this.clear();
    return id;
  }
  clear() {
    this.heardAt = null;
    this.held = null;
    this.cancel(this.timer);
    this.timer = null;
  }
  // A word arriving after the hand-off went, before the speech resumed, was still that turn's.
  measure() {
    if (this.speechEnd === null || !(this.heardAt > this.speechEnd)) return;
    const lag = this.heardAt - this.speechEnd;
    if (this.measured === this.speechEnd) this.lags[this.lags.length - 1] = Math.max(this.lags.at(-1), lag);
    else this.lags = [...this.lags, lag].slice(-TURN.lags);
    this.measured = this.speechEnd;
  }
  step() {
    this.cancel(this.timer);
    this.timer = null;
    const held = this.held;
    if (!held) return;
    const heard = this.heardAt ?? held.since;
    const lag = this.speechEnd !== null && this.lags.length ? this.speechEnd + Math.max(...this.lags) + TURN.marginMs : null;
    const settled = heard + TURN.settleMs;
    const at = !this.finished || this.heardAt === null ? heard + TURN.quietMs : lag === null || heard > lag ? settled : Math.min(lag, settled);
    this.timer = this.later(() => {
      this.measure();
      this.log('released', { id: held.id, ended: this.finished, lagged: at === lag });
      this.handOff(held.id);
    }, Math.max(0, at - this.now()));
  }
}

let worker;
let taps = 0;
const listeners = new Map();

function turnWorker() {
  if (worker) return worker;
  const started = worker = new Worker(new URL('./turn-worker.js', import.meta.url), { type: 'module' });
  started.onmessage = ({ data }) => listeners.get(data.tap)?.(data);
  started.onerror = (event) => {
    if (worker !== started) return;
    started.terminate();
    worker = undefined;
    for (const heard of listeners.values()) heard({ error: event.message || 'turn worker failed' });
  };
  return started;
}

export function prepareTurn() {
  turnWorker().postMessage({ load: true });
}

// `heard` receives `{ ended, speechEnd }` each time the speech so far starts or stops sounding like a finished turn, with the wall time its speech ended once ended, `{ onset }` with the RMS level of speech each time it starts, and `{ error }` when the judge fails.
export async function listenForTurns(stream, heard) {
  const context = new AudioContext({ sampleRate: RATE });
  try {
    await context.audioWorklet.addModule(new URL('./turn-worklet.js', import.meta.url));
    const node = new AudioWorkletNode(context, 'turn-tap', { numberOfOutputs: 0, channelCount: 1, channelCountMode: 'explicit' });
    const { port1, port2 } = new MessageChannel();
    const tap = ++taps;
    listeners.set(tap, heard);
    turnWorker().postMessage({ tap, audio: port1 }, [port1]);
    node.port.postMessage({ audio: port2 }, [port2]);
    const source = context.createMediaStreamSource(stream);
    source.connect(node);
    if (context.state === 'suspended') for (const type of ['pointerdown', 'keydown']) addEventListener(type, () => { if (context.state === 'suspended') context.resume(); }, { once: true });
    return {
      close() {
        listeners.delete(tap);
        source.disconnect();
        node.port.postMessage({ close: true });
        return context.close();
      },
    };
  } catch (error) {
    context.close();
    throw error;
  }
}
