import * as ort from './lib/ort.js';
import { GRAPH, TURN, WEIGHTS, turnStream, widen } from './turn.js';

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

async function hear(listener, samples) {
  const model = await session();
  listener.stream ??= turnStream(ort, model);
  for (const { ended } of await listener.stream.push(samples)) {
    if (ended === listener.ended || stream !== listener) continue;
    listener.ended = ended;
    postMessage({ tap: listener.tap, ended });
  }
}

onmessage = ({ data }) => {
  if (data.load) session().catch(() => {});
  else if (data.audio) {
    stream?.port.close();
    const listener = stream = { tap: data.tap, port: data.audio, stream: null, ended: false, failed: false };
    postMessage({ tap: listener.tap, ended: false });
    listener.port.onmessage = ({ data: samples }) => {
      if (stream !== listener || listener.failed) return;
      queue = queue.then(() => listener.failed || hear(listener, samples)).catch((error) => {
        listener.failed = true;
        postMessage({ tap: listener.tap, error: String(error?.stack ?? error) });
      });
    };
  }
};
