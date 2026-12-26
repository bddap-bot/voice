import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { mkdir, mkdtemp, readFile, rm, utimes, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import test from 'node:test';
import { WAKE_PHRASE } from '../docs/identity.js';
import { constants, core } from '../docs/own-core.js';
import { holdHead, wakeStream } from '../docs/wake-model.js';
import { ingest, speechSpans } from '../scripts/wake.mjs';

const { rate: RATE, wake: { chunk: CHUNK, width: WIDTH, window: WINDOW } } = constants;

test('repetitions separated by pauses become one span each and a pause inside a repetition does not split it', () => {
  const tone = (seconds) => Float32Array.from({ length: Math.round(seconds * RATE) }, (_, index) => 0.3 * Math.sin(index / 7));
  const quiet = (seconds) => new Float32Array(Math.round(seconds * RATE));
  const audio = Float32Array.from([...quiet(0.5), ...tone(0.6), ...quiet(0.3), ...tone(0.5), ...quiet(1.5), ...tone(1), ...quiet(1.5), ...tone(0.8), ...quiet(0.5)]);
  const spans = speechSpans(audio, 0.9);
  assert.equal(spans.length, 3);
  assert.equal(speechSpans(audio, 0.2).length, 4);
  assert.ok(Math.abs(spans[0].start / RATE - 0.5) < 0.03 && Math.abs(spans[0].end / RATE - 1.9) < 0.03);
});

test('ingestion splits clips into sessions by time and holds the latest session out for evaluation', async () => {
  const scratch = await mkdtemp(path.join(os.tmpdir(), 'wake-ingest-'));
  try {
    const clips = path.join(scratch, 'clips');
    const corpus = path.join(scratch, 'corpus');
    await mkdir(clips);
    const start = Date.parse('2030-01-01T00:00:00Z');
    for (const [name, minutes] of [['a.ogg', 0], ['b.ogg', 2], ['c.ogg', 90], ['d.ogg', 200], ['e.ogg', 203]]) {
      await writeFile(path.join(clips, name), name);
      await utimes(path.join(clips, name), new Date(start + minutes * 60000), new Date(start + minutes * 60000));
    }
    await ingest(clips, { corpus, phrase: WAKE_PHRASE, ordinary: false });
    const manifest = JSON.parse(await readFile(path.join(corpus, 'manifest.json'), 'utf8'));
    assert.deepEqual(manifest.clips.map(({ file, split }) => [path.basename(file), split]), [['a.ogg', 'train'], ['b.ogg', 'train'], ['c.ogg', 'train'], ['d.ogg', 'eval'], ['e.ogg', 'eval']]);
    assert.equal(new Set(manifest.clips.map(({ session }) => session)).size, 3);
    assert.ok(manifest.clips.every(({ phrase }) => phrase === WAKE_PHRASE));
    await assert.rejects(ingest(clips, { corpus: path.join(process.cwd(), 'corpus'), phrase: WAKE_PHRASE, ordinary: false }), /outside the repository/);
  } finally {
    await rm(scratch, { recursive: true, force: true });
  }
});

test('the demo model listens for the configured phrase, carries its measurements, and stays asleep in silence and noise', async () => {
  const model = JSON.parse(await readFile(new URL('../scripts/wake-demo.json', import.meta.url), 'utf8'));
  assert.equal(model.phrase, WAKE_PHRASE);
  holdHead(core, model, WAKE_PHRASE);
  assert.ok(Object.keys(model.metrics.recall).length && Object.keys(model.metrics.falseAccepts).length);
  const ort = (await import('onnxruntime-node')).default;
  const load = (name) => ort.InferenceSession.create(fileURLToPath(new URL(`../docs/wake/${name}.onnx`, import.meta.url)));
  let seed = 3;
  const noise = () => { seed = (seed * 1103515245 + 12345) % 2147483648; return seed / 2147483648 - 0.5; };
  for (const audio of [new Float32Array(CHUNK * 80), Float32Array.from({ length: CHUNK * 80 }, () => 0.01 * noise()), Float32Array.from({ length: CHUNK * 80 }, () => 0.3 * noise())]) {
    const hear = await wakeStream(ort, load, core);
    core.call('wake_decisions', model.threshold);
    let scored = 0;
    for (let at = 0; at < audio.length; at += CHUNK) {
      const { window } = await hear(audio.subarray(at, at + CHUNK));
      if (!window) continue;
      scored++;
      assert.ok(core.call('wake_decide', core.give(window).call('wake_score')) <= 0);
    }
    assert.ok(scored > 50);
  }
});

test('a model with missing or mismatched weights is refused', () => {
  const encoded = (length) => Buffer.from(new Float32Array(length).buffer).toString('base64');
  const inputs = WINDOW * WIDTH;
  const valid = { phrase: WAKE_PHRASE, threshold: 0.9, b2: 0, mean: encoded(inputs), scale: encoded(inputs), w1: encoded(inputs * 2), b1: encoded(2), w2: encoded(2) };
  assert.doesNotThrow(() => holdHead(core, valid, WAKE_PHRASE));
  for (const broken of [{ ...valid, w1: encoded(inputs) }, { ...valid, w2: encoded(3) }, { ...valid, threshold: 1 }, { ...valid, b2: undefined }, { ...valid, mean: encoded(10) }, { ...valid, scale: undefined }, { ...valid, b1: 'not base64!' }]) assert.throws(() => holdHead(core, broken, WAKE_PHRASE), /invalid wake model/);
});

test('the wake phrase fires through the page spotter\'s worklet, worker and model', async () => {
  const output = await mkdtemp(path.join(os.tmpdir(), 'idle-'));
  try {
    await promisify(execFile)(process.execPath, [fileURLToPath(new URL('../scripts/rig.mjs', import.meta.url)), 'idle', output, '--phrase', '--offline']);
    const result = await readFile(path.join(output, 'idle.jsonl'), 'utf8');
    assert.ok(JSON.parse(result).phrase.wake >= 0.999, result);
  } finally { await rm(output, { recursive: true, force: true }); }
});
