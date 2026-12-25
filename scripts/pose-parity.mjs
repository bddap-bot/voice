// Checks that the page poses a figure as the overlay does: both step the same 600 frames of input over the same file.
//
// usage: pose-parity.mjs [FIGURE...]
//
// Without FIGURE it takes the golden figure and avatar-core's fixture. The page is the one `npm run build` left in docs/;
// the overlay is the binary $VOICE_VR names, else the one vr/default.nix builds.
//
// For each figure it prints the largest difference over all frames: `millimetres` between a node's two places, `axes` between
// its two axes as a share of their length, `weights` between two blendshape weights, and `shown`, the frames in which only
// one shows a renderer.
//
// It fails past 1 mm or 0.001, with one allowance. A spring at the edge of a contact amplifies float rounding, so the overlay
// is then also stepped over the same input with each value but the time moved a float or two. `own` is how far that parts it
// from itself, and the page may stand twice as far.
import { execFileSync } from 'node:child_process';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { Figure } from '../src/figure.js';

const FRAMES = 600;
const built = (...given) => execFileSync('nix-build', [new URL('../vr/default.nix', import.meta.url).pathname, '--no-out-link', ...given], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'] }).trim();
const overlay = process.env.VOICE_VR ?? `${built()}/bin/voice-vr`;
const files = process.argv.length > 2 ? process.argv.slice(2) : [new URL('../vr/golden/figure.vrm', import.meta.url).pathname, `${built('-A', 'crates')}/avatar-core-0.1.0/fixtures/synthetic.glb`];
const scratch = await mkdtemp(path.join(tmpdir(), 'pose-parity-'));

const beside = (float, way) => {
  const value = new Float32Array([float]);
  // A whole number is a place or a switch.
  if (!Number.isInteger(float)) new Int32Array(value.buffer)[0] += way;
  return value[0];
};

const sample = (times, values, width, at) => {
  const next = times.findIndex((time) => time > at);
  const key = next < 0 ? times.length - 1 : Math.max(0, next - 1);
  return values.slice(key * width, key * width + width);
};

function inputs(figure, motion, frame) {
  const elapsed = 1 / 60;
  const at = (frame * elapsed) % motion.duration;
  const rotations = Object.fromEntries(figure.bones.map((bone, index) => [bone, figure.standing[index]]));
  let hips = null;
  for (const { name, times, values } of motion.tracks) {
    if (name === 'hips.position') hips = sample(times, values, 3, at).map((value) => value * Math.abs(figure.hips[1]) / motion.hipsHeight);
    else rotations[name.split('.')[0]] = sample(times, values, 4, at);
  }
  const mouth = Math.max(0, Math.sin(frame / 9));
  const blink = Math.max(0, Math.sin(frame / 23) * 5 - 4);
  const faces = Object.fromEntries(figure.faces.map((face, index) => [face, Math.max(0, Math.sin(frame / 40 + index))]));
  return { elapsed, mouth, viseme: Math.floor(frame / 12) % 15, blink, look: [Math.sin(frame / 50), 1.4, 6.4], hips, rotations, faces };
}

const motion = JSON.parse(await readFile(new URL('../vr/golden/idle.json', import.meta.url), 'utf8'));
const module = await WebAssembly.compile(await readFile(new URL('../docs/figure.wasm', import.meta.url)));
let parted = 0;
const scale = { millimetres: 1, axes: 1e-3, weights: 1e-3, shown: 0 };
for (const [index, file] of files.entries()) {
  const figure = await Figure.wake(module, (await Figure.read(module, await readFile(file))).still());
  const rows = Array.from({ length: FRAMES }, (_, frame) => figure.row(inputs(figure, motion, frame)));
  const pages = [];
  let spent = 0;
  for (const row of rows) {
    const started = performance.now();
    figure.step(row);
    spent += performance.now() - started;
    const shown = Float32Array.from({ length: figure.nodes }, (_, node) => figure.call('hidden', node));
    pages.push(Float32Array.from([...figure.worlds(), ...figure.weights(), ...shown]));
  }
  const at = path.join(scratch, String(index));
  const width = pages[0].length;
  const overlaid = async (steps) => {
    await writeFile(`${at}.rows`, Buffer.concat(steps.map((row) => Buffer.from(row.buffer))));
    execFileSync(overlay, ['poses', file, `${at}.rows`, `${at}.poses`], { stdio: ['ignore', 'inherit', 'inherit'] });
    const bytes = await readFile(`${at}.poses`);
    const poses = new Float32Array(bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.length));
    if (poses.length !== FRAMES * width) throw new Error(`${index}: the overlay wrote ${poses.length} values, the page ${FRAMES * width}`);
    return poses;
  };
  const poses = await overlaid(rows);
  const apart = (of) => {
    const far = { millimetres: 0, axes: 0, weights: 0, shown: 0 };
    for (let from = 0, frame = 0; frame < FRAMES; from += width, frame++) {
      const other = of(frame);
      const weights = 16 * figure.nodes;
      const shown = width - figure.nodes;
      const off = (offset) => Math.abs(other[offset] - poses[from + offset]);
      for (let node = 0; node < figure.nodes; node++) {
        const world = 16 * node;
        far.millimetres = Math.max(far.millimetres, 1000 * Math.hypot(off(world + 12), off(world + 13), off(world + 14)));
        for (const axis of [world, world + 4, world + 8]) {
          const long = Math.hypot(...poses.subarray(from + axis, from + axis + 3));
          far.axes = Math.max(far.axes, Math.hypot(off(axis), off(axis + 1), off(axis + 2)) / (long || 1));
        }
        far.shown += off(shown + node) !== 0;
      }
      for (let slot = weights; slot < shown; slot++) far.weights = Math.max(far.weights, off(slot));
    }
    if (!Object.values(far).every(Number.isFinite)) throw new Error(`${index}: a pose is not finite`);
    return far;
  };
  const far = apart((frame) => pages[frame]);
  const over = (allowed) => Object.keys(scale).some((name) => far[name] > allowed(name));
  let own;
  if (over((name) => scale[name])) {
    own = { millimetres: 0, axes: 0, weights: 0, shown: 0 };
    for (const way of [1, -1, 2, -2]) {
      const nudged = await overlaid(rows.map((row) => row.map((value, part) => part === 0 ? value : beside(value, way))));
      const drift = apart((frame) => nudged.subarray(frame * width, (frame + 1) * width));
      for (const name of Object.keys(own)) own[name] = Math.max(own[name], drift[name]);
    }
    parted += over((name) => Math.max(scale[name], 2 * own[name]));
  }
  console.log(JSON.stringify({ figure: index + 1, nodes: figure.nodes, stepMs: Number((spent / FRAMES).toFixed(3)), memoryMB: Math.round(figure.exports.memory.buffer.byteLength / 2 ** 20), ...far, own }));
}
await rm(scratch, { recursive: true });
if (parted) { console.error('the page and the overlay part'); process.exit(1); }
