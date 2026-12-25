import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFile, rename, writeFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import ort from 'onnxruntime-node';
import { constants, core } from '../docs/own-core.js';

const { rate, speaker } = constants;
const ROUNDS = 8;
const joined = (vectors) => Float32Array.from(vectors.flatMap((vector) => [...vector]));
const voiceprint = (embeddings) => core.taken(core.give(joined(embeddings)).call('voiceprint', embeddings[0].length));
const similarity = (a, b) => core.give(joined([a, b])).call('similarity');

// Each recording weighs the same however long it runs, so a few long recordings of a television or a crowded
// room cannot outvote the user's many short conversations.
export function dominantVoice(recordings) {
  let print = voiceprint(recordings.filter((embeddings) => embeddings.length).map(voiceprint));
  let kept = [];
  for (let round = 0; round < ROUNDS; round++) {
    kept = recordings.map((embeddings) => embeddings.filter((embedding) => similarity(print, embedding) >= speaker.threshold));
    const voiced = kept.filter((embeddings) => embeddings.length);
    if (!voiced.length) throw new Error('no voice is shared across the recordings');
    print = voiceprint(voiced.map(voiceprint));
  }
  return { print, windows: kept.reduce((sum, embeddings) => sum + embeddings.length, 0), recordings: kept.filter((embeddings) => embeddings.length).length };
}

function decode(file) {
  return new Promise((resolve, reject) => {
    const child = spawn('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-i', file, '-ac', '1', '-ar', String(rate), '-f', 'f32le', 'pipe:1'], { stdio: ['ignore', 'pipe', 'inherit'] });
    const chunks = [];
    child.stdout.on('data', (chunk) => chunks.push(chunk));
    child.on('error', reject);
    child.on('close', (code) => {
      if (code !== 0) return reject(new Error(`ffmpeg ${file}: exit ${code}`));
      const bytes = Buffer.concat(chunks);
      resolve(new Float32Array(bytes.buffer, bytes.byteOffset, Math.floor(bytes.length / 4)));
    });
  });
}

async function main() {
  const args = process.argv.slice(2);
  const option = (name) => {
    const at = args.indexOf(name);
    return at < 0 ? undefined : args.splice(at, 2)[1];
  };
  const [modelFile, out] = [option('--model'), option('--out')];
  if (!modelFile || !out || !args.length) throw new Error('usage: speaker-print.mjs --model <onnx> --out <voiceprint.json> <recording>...');
  const bytes = await readFile(modelFile);
  if (createHash('sha256').update(bytes).digest('hex') !== speaker.sha256) throw new Error(`${modelFile}: not the pinned speaker model`);
  const session = await ort.InferenceSession.create(bytes, { intraOpNumThreads: 2, interOpNumThreads: 1 });
  const embed = async (frames) => Object.values(await session.run({ [session.inputNames[0]]: new ort.Tensor('float32', core.taken(frames * speaker.bins), [1, frames, speaker.bins]) }))[0].data;
  const recordings = [];
  for (const [index, file] of args.entries()) {
    const audio = await decode(file);
    const embeddings = [];
    core.call('speaker_learn', 0xffffffff);
    for (let at = 0; at < audio.length; at += speaker.chunk) {
      core.give(audio.subarray(at, at + speaker.chunk)).call('speaker_heard');
      for (let frames; (frames = core.call('speaker_wanted'));) {
        const embedding = await embed(frames);
        embeddings.push(voiceprint([embedding]));
        core.give(embedding).call('speaker_embedded', 0);
      }
    }
    recordings.push(embeddings);
    process.stderr.write(`${index + 1}/${args.length} recordings\r`);
  }
  const { print, windows, recordings: voiced } = dominantVoice(recordings);
  const temporary = `${out}.tmp`;
  await writeFile(temporary, JSON.stringify({ model: speaker.sha256, print: Array.from(print), off: false }));
  await rename(temporary, out);
  console.log(`voiceprint from ${windows} windows in ${voiced} of ${args.length} recordings`);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) await main();
