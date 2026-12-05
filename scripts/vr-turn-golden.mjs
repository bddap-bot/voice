import { mkdirSync, readFileSync, writeFileSync, existsSync } from 'node:fs';
import { createHash } from 'node:crypto';
import * as ort from 'onnxruntime-web';
import { GRAPH, RATE, TURN, WEIGHTS, turnStream, widen } from '../docs/turn.js';

const out = new URL('../vr/golden/turn.json', import.meta.url).pathname;
const cache = new URL('../node_modules/.cache/voice-turn/', import.meta.url).pathname;
const nix = readFileSync(new URL('../vr/default.nix', import.meta.url), 'utf8');
const [, base] = nix.match(/url = "(https:\/\/raw\.githubusercontent\.com\/csukuangfj\/sr-data\/[0-9a-f]+\/)\$\{path\}"/);
const clip = (name) => {
  const [, path, sha256] = nix.match(new RegExp(`${name} = \\{ path = "([^"]+)"; sha256 = "([0-9a-f]+)"; \\};`));
  return { url: base + path, sha256 };
};
// The published PyTorch inference's streaming session on the same clips: [clip, frame, P(speech) three frames back, P(the turn has ended)].
const REFERENCE = [
  ['leijun-test-sr-1', 103, 1.0, 0.0053], ['leijun-test-sr-1', 76, 0.0424, 0.9296], ['leijun-test-sr-1', 205, 0.7991, 0.8829],
  ['fangjun-test-sr-1', 114, 1.0, 0.0022], ['fangjun-test-sr-1', 128, 0.9976, 0.5045], ['fangjun-test-sr-1', 138, 0.8611, 0.3975],
  ['speaker2_a_en', 104, 1.0, 0.0008], ['speaker2_a_en', 176, 0.2742, 0.8404], ['speaker2_a_en', 194, 0.999, 0.0055],
];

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
      if (format.channels !== 1 || format.rate !== RATE || format.bits !== 16) throw new Error(`unexpected clip format ${JSON.stringify(format)}`);
      return Float32Array.from({ length: size / 2 }, (_, index) => view.getInt16(at + 8 + 2 * index, true) / 32768);
    }
    at += 8 + size + (size & 1);
  }
  throw new Error('clip has no data');
}

ort.env.wasm.numThreads = 1;
const model = await ort.InferenceSession.create(readFileSync(new URL(`../docs/turn/${GRAPH}`, import.meta.url)), { externalData: [{ path: WEIGHTS, data: widen(await pinned(TURN)) }] });
const clips = [];
for (const name of [...new Set(REFERENCE.map(([clip]) => clip))]) {
  const frames = await turnStream(ort, model).push(samples(await pinned(clip(name))));
  for (const [, frame, speech, turn] of REFERENCE.filter(([clip]) => clip === name)) {
    const ours = frames[frame];
    console.log(`${name} frame ${frame}: ${ours.speech.toFixed(4)} ${ours.turn.toFixed(4)}, reference ${speech} ${turn}`);
    if (Math.abs(ours.speech - speech) >= 0.01 || Math.abs(ours.turn - turn) >= 0.01) throw new Error(`${name} frame ${frame}: ${ours.speech} ${ours.turn} against the reference ${speech} ${turn}`);
  }
  clips.push({ name, frames: frames.map(({ speech, turn, ended }) => [+speech.toFixed(4), +turn.toFixed(4), +ended]) });
}
writeFileSync(out, JSON.stringify({
  about: 'docs/turn.js with onnxruntime-web on public speech clips, each 40 ms frame as [P(speech), P(turn ended), ended]: written by scripts/vr-turn-golden.mjs, compared by the overlay host build',
  clips,
}) + '\n');
