import { constants } from './own-core.js';

const { rate } = constants;
const CHUNK = 1600;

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
  const context = new AudioContext({ sampleRate: rate });
  try {
    await context.audioWorklet.addModule(new URL('./tap-worklet.js', import.meta.url));
    const node = new AudioWorkletNode(context, 'tap', { numberOfOutputs: 0, channelCount: 1, channelCountMode: 'explicit', processorOptions: { chunk: CHUNK } });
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
