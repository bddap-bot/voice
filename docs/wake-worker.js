import * as ort from './lib/ort.js';
import { openCore } from './core.js';
import { holdHead, wakeStream } from './wake-model.js';

let queue = Promise.resolve();
const fail = (error) => postMessage({ error: String(error?.stack ?? error) });

async function start(model) {
  const core = await openCore();
  holdHead(core, model, model.phrase);
  const hear = await wakeStream(ort, (name) => ort.InferenceSession.create(new URL(`./wake/${name}.onnx`, import.meta.url).href), core);
  postMessage({ ready: true });
  return async (chunk) => {
    const { window } = await hear(chunk);
    const verdict = window ? core.call('wake_decide', core.give(window).call('wake_score')) : 0;
    if (verdict) postMessage(verdict > 0 ? { wake: verdict } : { miss: -verdict });
  };
}

onmessage = ({ data }) => {
  let detect;
  start(data.model).then((started) => { detect = started; }).catch(fail);
  data.chunks.onmessage = ({ data }) => queue = queue.then(() => detect?.(data)).catch(fail);
};
