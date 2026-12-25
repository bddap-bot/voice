import { constants } from './own-core.js';

const { rate, wake } = constants;

export async function listenForWake(context, source, heard, model) {
  await context.audioWorklet.addModule(new URL('./tap-worklet.js', import.meta.url));
  const worker = new Worker(new URL('./wake-worker.js', import.meta.url), { type: 'module' });
  const chunks = new MessageChannel();
  worker.postMessage({ model, chunks: chunks.port2 }, [chunks.port2]);
  const capture = new AudioWorkletNode(context, 'tap', { numberOfOutputs: 0, processorOptions: { chunk: wake.chunk } });
  capture.port.postMessage({ audio: chunks.port1 }, [chunks.port1]);
  source.connect(capture);
  worker.onmessage = ({ data }) => heard(data);
  worker.onerror = (event) => heard({ error: event.message || 'wake worker failed' });
  return worker;
}

export async function startWakeSpotter(stream, heard, model) {
  const context = new AudioContext({ sampleRate: rate });
  const source = context.createMediaStreamSource(stream);
  const worker = await listenForWake(context, source, heard, model);
  if (context.state === 'suspended') for (const type of ['pointerdown', 'keydown']) addEventListener(type, () => { if (context.state === 'suspended') context.resume(); }, { once: true });
  return {
    close() {
      source.disconnect();
      worker.terminate();
      return context.close();
    },
  };
}
