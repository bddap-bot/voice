import * as ort from './lib/ort.js';
import { openCore } from './core.js';
import { turnStream, widen } from './turn-model.js';

let loading;
let stream;
let queue = Promise.resolve();

async function weights({ url, sha256 }) {
  const cache = await caches.open('voice-turn-model');
  const response = await cache.match(url) ?? await fetch(url);
  if (!response.ok) throw new Error(`turn model download failed: ${response.status}`);
  const bytes = await response.clone().arrayBuffer();
  const digest = [...new Uint8Array(await crypto.subtle.digest('SHA-256', bytes))].map((byte) => byte.toString(16).padStart(2, '0')).join('');
  if (digest !== sha256) {
    await cache.delete(url);
    throw new Error('turn model failed its integrity check');
  }
  await cache.put(url, response).catch(() => {});
  return widen(bytes);
}

async function graph(name) {
  const response = await fetch(new URL(`./turn/${name}`, import.meta.url));
  if (!response.ok) throw new Error(`turn graph download failed: ${response.status}`);
  return new Uint8Array(await response.arrayBuffer());
}

async function load() {
  const core = await openCore();
  const { turn } = core.constants();
  const [model, data] = await Promise.all([graph(turn.graph), weights(turn)]);
  return { core, session: await ort.InferenceSession.create(model, { externalData: [{ path: turn.weights, data }] }) };
}

function loaded() {
  loading ??= load();
  loading.catch(() => { loading = undefined; });
  return loading;
}

// `at` is when the last of `samples` was heard.
async function hear(listener, samples, at) {
  const { core, session } = await loaded();
  if (stream !== listener) return;
  if (!listener.run) {
    listener.run = turnStream(ort, session);
    core.call('turn_start');
  }
  core.give(samples).call('turn_heard', at);
  for (let length; (length = core.call('turn_frame'));) {
    const verdict = await listener.run(core.taken(length));
    if (stream !== listener) return;
    const speech = core.taken(core.call('turn_verdict', ...verdict));
    const calls = core.json();
    const ended = calls.at(-1)?.ended ? calls.pop() : null;
    for (const call of calls) postMessage({ tap: listener.tap, ...call });
    if (speech.length) postMessage({ tap: listener.tap, speech }, [speech.buffer]);
    if (ended) postMessage({ tap: listener.tap, ...ended });
  }
}

function fail(listener, error) {
  if (listener.failed) return;
  listener.failed = true;
  postMessage({ tap: listener.tap, error: String(error?.stack ?? error) });
}

onmessage = ({ data }) => {
  if (data.load) loaded().catch(() => {});
  else if (data.audio) {
    const listener = { tap: data.tap, port: data.audio, run: null, failed: false };
    loaded().then(() => postMessage({ tap: listener.tap, ready: true }), (error) => fail(listener, error));
    // Two taps opened together may arrive in either order.
    if (stream?.tap > listener.tap) return listener.port.close();
    stream?.port.close();
    stream = listener;
    listener.port.onmessage = ({ data: samples }) => {
      if (stream !== listener || listener.failed) return;
      const at = Date.now();
      queue = queue.then(() => listener.failed || hear(listener, samples, at)).catch((error) => fail(listener, error));
    };
  }
};
