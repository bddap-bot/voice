import { bytes, constants } from './own-core.js';

const { rate, speaker } = constants;

let worker;
let graphs = 0;
const listeners = new Map();

function speakerWorker() {
  if (worker) return worker;
  const started = worker = new Worker(new URL('./speaker-worker.js', import.meta.url), { type: 'module' });
  started.onmessage = ({ data }) => listeners.get(data.id)?.(data);
  started.onerror = (event) => {
    if (worker !== started) return;
    started.terminate();
    worker = undefined;
    for (const [id, heard] of listeners) heard({ id, error: event.message || 'speaker worker failed' });
  };
  return started;
}

export function prepareSpeaker() {
  speakerWorker().postMessage({ load: true });
}

async function speakerGraph(stream, message, heard) {
  const id = ++graphs;
  const context = new AudioContext({ sampleRate: rate });
  try {
    await context.audioWorklet.addModule(new URL('./speaker-worklet.js', import.meta.url));
    const node = new AudioWorkletNode(context, 'speaker-gate', { outputChannelCount: [1], channelCount: 1, channelCountMode: 'explicit', processorOptions: { core: bytes, chunk: speaker.chunk } });
    const source = context.createMediaStreamSource(stream);
    const destination = context.createMediaStreamDestination();
    listeners.set(id, (data) => {
      if ('open' in data || 'close' in data) node.port.postMessage(data);
      heard(data);
    });
    speakerWorker().postMessage({ id, ...message });
    node.port.onmessage = ({ data }) => worker?.postMessage({ id, chunk: data }, [data.buffer]);
    source.connect(node).connect(destination);
    if (context.state === 'suspended') for (const type of ['pointerdown', 'keydown']) addEventListener(type, () => { if (context.state === 'suspended') context.resume(); }, { once: true });
    return {
      stream: destination.stream,
      close() {
        listeners.delete(id);
        worker?.postMessage({ id, stop: true });
        source.disconnect();
        return context.close();
      },
    };
  } catch (error) {
    listeners.delete(id);
    context.close();
    throw error;
  }
}

export async function startSpeakerGate(stream, voiceprint, heard) {
  return speakerGraph(stream, { voiceprint }, heard);
}

export async function learnVoice(stream, heard) {
  const { close } = await speakerGraph(stream, { enroll: true }, heard);
  return { close };
}
