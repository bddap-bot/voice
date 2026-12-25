import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import * as ort from 'onnxruntime-web';
import { constants } from '../docs/own-core.js';
import { turnStream, widen } from '../docs/turn-model.js';

const { rate, turn } = constants;
const cache = new URL('../node_modules/.cache/voice-turn/', import.meta.url).pathname;
const nix = readFileSync(new URL('../vr/default.nix', import.meta.url), 'utf8');
const [, base] = nix.match(/url = "(https:\/\/raw\.githubusercontent\.com\/csukuangfj\/sr-data\/[0-9a-f]+\/)\$\{path\}"/);
const clip = (name) => {
  const [, path, sha256] = nix.match(new RegExp(`${name} = \\{ path = "([^"]+)"; sha256 = "([0-9a-f]+)"; \\};`));
  return { url: base + path, sha256 };
};

async function pinned({ url, sha256 }) {
  const file = cache + sha256;
  if (existsSync(file)) return readFileSync(file);
  const response = await fetch(url, { signal: AbortSignal.timeout(120000) });
  if (!response.ok) throw new Error(`${url}: ${response.status}`);
  const bytes = Buffer.from(await response.arrayBuffer());
  if (createHash('sha256').update(bytes).digest('hex') !== sha256) throw new Error(`${url} failed its integrity check`);
  mkdirSync(cache, { recursive: true });
  writeFileSync(file, bytes);
  return bytes;
}

function samples(wav) {
  const view = new DataView(wav.buffer, wav.byteOffset, wav.byteLength);
  let at = 12;
  let format;
  while (at < wav.length) {
    const id = wav.toString('ascii', at, at + 4);
    const size = view.getUint32(at + 4, true);
    if (id === 'fmt ') format = { channels: view.getUint16(at + 10, true), rate: view.getUint32(at + 12, true), bits: view.getUint16(at + 22, true) };
    if (id === 'data') {
      if (format.channels !== 1 || format.rate !== rate || format.bits !== 16) throw new Error(`unexpected clip format ${JSON.stringify(format)}`);
      return Float32Array.from({ length: size / 2 }, (_, index) => view.getInt16(at + 8 + 2 * index, true) / 32768);
    }
    at += 8 + size + (size & 1);
  }
  throw new Error('clip has no data');
}

ort.env.wasm.numThreads = 1;
const model = await ort.InferenceSession.create(readFileSync(new URL(`../docs/turn/${turn.graph}`, import.meta.url)), { externalData: [{ path: turn.weights, data: widen(await pinned(turn)) }] });
const { clips } = JSON.parse(readFileSync(new URL('../vr/golden/turn.json', import.meta.url), 'utf8'));
for (const [name, published] of Object.entries(clips)) {
  const audio = samples(await pinned(clip(name)));
  const hear = turnStream(ort, model);
  const frames = [];
  for (let at = 0; at + turn.frame <= audio.length; at += turn.frame) frames.push(await hear(audio.subarray(at, at + turn.frame)));
  for (const [frame, ...reference] of published) {
    const said = `${name} frame ${frame}: ${frames[frame].map((value) => value.toFixed(4)).join(' ')}, published ${reference.join(' ')}`;
    if (frames[frame].some((value, index) => Math.abs(value - reference[index]) >= 0.01)) throw new Error(said);
    console.log(said);
  }
}
