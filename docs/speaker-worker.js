import * as ort from './lib/ort.js';
import { openCore } from './core.js';

let loading;
let current;
let listener;
let queue = Promise.resolve();

async function modelBytes({ url, sha256 }) {
  const cache = await caches.open('voice-speaker-model');
  const response = await cache.match(url) ?? await fetch(url);
  if (!response.ok) throw new Error(`speaker model download failed: ${response.status}`);
  const bytes = await response.clone().arrayBuffer();
  const digest = [...new Uint8Array(await crypto.subtle.digest('SHA-256', bytes))].map((byte) => byte.toString(16).padStart(2, '0')).join('');
  if (digest !== sha256) {
    await cache.delete(url);
    throw new Error('speaker model failed its integrity check');
  }
  await cache.put(url, response).catch(() => {});
  return bytes;
}

async function load() {
  const core = await openCore();
  const { speaker } = core.constants();
  return { core, speaker, session: await ort.InferenceSession.create(await modelBytes(speaker)) };
}

function loaded() {
  loading ??= load();
  loading.catch(() => { loading = undefined; });
  return loading;
}

async function start({ id, voiceprint, enroll }) {
  const { core, speaker, session } = await loaded();
  current = id;
  if (enroll) core.call('speaker_learn', speaker.windows);
  else core.give(voiceprint).call('speaker_gate');
  let embedding = false;
  const report = () => {
    core.call('speaker_reports');
    for (const event of core.json()) postMessage({ id, ...event });
  };
  // The stream goes on while a span is embedded, so a slow model delays decisions without queueing them.
  const embed = async () => {
    if (embedding) return;
    embedding = true;
    for (let frames; current === id && (frames = core.call('speaker_wanted'));) {
      const started = performance.now();
      const output = await session.run({ [session.inputNames[0]]: new ort.Tensor('float32', core.taken(frames * speaker.bins), [1, frames, speaker.bins]) });
      if (current !== id) return;
      core.give(output[session.outputNames[0]].data).call('speaker_embedded', performance.now() - started);
      report();
    }
    embedding = false;
  };
  listener = (chunk) => {
    core.give(chunk).call('speaker_heard');
    report();
    embed().catch((error) => postMessage({ id, error: String(error?.stack ?? error) }));
  };
}

onmessage = ({ data }) => {
  if (data.load) loaded().catch(() => {});
  else if (data.stop) queue = queue.then(() => { if (current === data.id) current = listener = undefined; });
  else if (data.chunk) queue = queue.then(() => current === data.id && listener(data.chunk)).catch((error) => postMessage({ id: data.id, error: String(error?.stack ?? error) }));
  else queue = queue.then(() => start(data)).catch((error) => postMessage({ id: data.id, error: String(error?.stack ?? error) }));
};
