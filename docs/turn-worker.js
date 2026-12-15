import * as ort from './lib/ort.js';
import { FRAME, GRAPH, RATE, TURN, WEIGHTS, turnStream, widen } from './turn.js';

const RECENT = TURN.onsetFrames * FRAME;
let loading;
let stream;
let queue = Promise.resolve();

async function weights() {
  const cache = await caches.open('voice-turn-model');
  const response = await cache.match(TURN.url) ?? await fetch(TURN.url);
  if (!response.ok) throw new Error(`turn model download failed: ${response.status}`);
  const bytes = await response.clone().arrayBuffer();
  const digest = [...new Uint8Array(await crypto.subtle.digest('SHA-256', bytes))].map((byte) => byte.toString(16).padStart(2, '0')).join('');
  if (digest !== TURN.sha256) {
    await cache.delete(TURN.url);
    throw new Error('turn model failed its integrity check');
  }
  await cache.put(TURN.url, response).catch(() => {});
  return widen(bytes);
}

async function graph() {
  const response = await fetch(new URL(`./turn/${GRAPH}`, import.meta.url));
  if (!response.ok) throw new Error(`turn graph download failed: ${response.status}`);
  return new Uint8Array(await response.arrayBuffer());
}

function session() {
  loading ??= Promise.all([graph(), weights()]).then(([model, data]) => ort.InferenceSession.create(model, { externalData: [{ path: WEIGHTS, data }] }));
  loading.catch(() => { loading = undefined; });
  return loading;
}

// `at` is when the last of `samples` was heard; the judge's P(speech) is for the frame three back, which ended two frames before the frame it came with.
async function hear(listener, samples, at) {
  const model = await session();
  listener.stream ??= turnStream(ort, model);
  listener.recent = Float32Array.from([...listener.recent, ...samples].slice(-RECENT));
  listener.received += samples.length;
  for (const { speech, ended } of await listener.stream.push(samples)) {
    const frame = listener.frames++;
    if (stream !== listener) continue;
    const voiced = speech >= TURN.speech;
    if (voiced) listener.voicedTo = Math.max(0, frame - 2) * FRAME;
    if (voiced && !listener.voiced) postMessage({ tap: listener.tap, onset: Math.sqrt(listener.recent.reduce((sum, sample) => sum + sample * sample, 0) / RECENT) });
    listener.voiced = voiced;
    if (ended === listener.ended) continue;
    listener.ended = ended;
    postMessage({ tap: listener.tap, ended, speechEnd: ended ? at - (listener.received - listener.voicedTo) * 1000 / RATE : null });
  }
}

onmessage = ({ data }) => {
  if (data.load) session().catch(() => {});
  else if (data.audio) {
    stream?.port.close();
    const listener = stream = { tap: data.tap, port: data.audio, stream: null, ended: false, voiced: false, recent: new Float32Array(RECENT), received: 0, frames: 0, voicedTo: 0, failed: false };
    postMessage({ tap: listener.tap, ended: false });
    listener.port.onmessage = ({ data: samples }) => {
      if (stream !== listener || listener.failed) return;
      const at = Date.now();
      queue = queue.then(() => listener.failed || hear(listener, samples, at)).catch((error) => {
        listener.failed = true;
        postMessage({ tap: listener.tap, error: String(error?.stack ?? error) });
      });
    };
  }
};
