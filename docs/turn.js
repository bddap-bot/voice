import { constants } from './own-core.js';
import { keepRunning } from './microphone.js';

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

// `heard` receives, in the order it happened, `{ onset }` with the RMS level of speech each time it starts, `{ ended: false }` as a turn opens, `{ speech }` with its next samples, `{ ended: true, speechEnd }` as it ends, with the wall time its speech did, and `{ error }` when the judge fails. Settles once the judge has loaded; what is said before then waits for it.
export async function listenForTurns(stream, heard) {
  const tap = ++taps;
  const context = new AudioContext({ sampleRate: rate });
  try {
    await context.audioWorklet.addModule(new URL('./tap-worklet.js', import.meta.url));
    const node = new AudioWorkletNode(context, 'tap', { numberOfOutputs: 0, channelCount: 1, channelCountMode: 'explicit', processorOptions: { chunk: CHUNK } });
    const { port1, port2 } = new MessageChannel();
    const ready = new Promise((resolve) => listeners.set(tap, (event) => {
      if (event.ready || event.error) resolve();
      if (!event.ready) heard(event);
    }));
    turnWorker().postMessage({ tap, audio: port1 }, [port1]);
    node.port.postMessage({ audio: port2 }, [port2]);
    const source = context.createMediaStreamSource(stream);
    source.connect(node);
    keepRunning(context);
    await ready;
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
