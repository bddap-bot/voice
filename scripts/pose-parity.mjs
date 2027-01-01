// Checks that the page poses a figure as the overlay does: both step the same frames of input over the same file, 1500 or as
// many as its menu takes. Over them its animator is given the postures, gestures and moods of `CUES`, and every control of the
// figure's own menu is worked, on the page as a touch there works it and on the overlay by a fingertip on its board.
//
// usage: pose-parity.mjs [FIGURE...]
//
// Without FIGURE it takes the golden figure and avatar-core's fixtures. The page is the one `npm run build` left in docs/;
// the overlay is the binary $VOICE_VR names, else the one vr/default.nix builds.
//
// For each figure it prints the largest difference over all frames: `millimetres` between a node's two places, `axes` between
// its two axes as a share of their length, `weights` between two blendshape weights, `parameters`
// between two values of an animator parameter, and `shown`, the frames in which only one shows a renderer. `controls` counts
// its menu's by kind, and how many of each moved a parameter the rest of the input leaves alone. Without FIGURE it fails where no control of a kind did.
// It fails where a clip never posed the figure.
//
// It fails past 1 mm or 0.001, with one allowance. A spring at the edge of a contact amplifies float rounding, so the overlay
// is then also stepped over the same input with each value but the time and whole numbers, those of the clips too, moved a float or two, up to
// `NUDGINGS` times or until the page is within the allowance: each node, weight and parameter of the page may stand twice as far
// as the furthest those `nudgings` parted that one of the overlay's from itself. `own` is the largest of each kind, for `shown` the sum.
import { execFileSync } from 'node:child_process';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { Figure } from '../src/figure.js';
import { fixture, overlay } from '../test/avatar-core.js';

const FRAMES = 1500;
const SEED = 0.4;
// A bone may take one of two ways at a contact, and most nudgings leave it on the overlay's.
const NUDGINGS = 32;
// What the animator is told, and before which frame. Between them the idle standing is left long enough to change.
const CUES = [
  [0, { sit: true }], [0, { sleep: true }], [0, { mood: 'sleepy' }],
  [200, { sleep: false }], [200, { mood: null }],
  [210, { gesture: 'nod' }],
  [290, { gesture: 'wave' }],
  [400, { gesture: 'wave' }], [410, { gesture: 'wave' }],
  [500, { mood: 'sad' }],
  [600, { mood: 'pleased' }],
  [1300, { sit: true }], [1320, { sit: false }], [1330, { gesture: 'wave' }], [1340, { sit: true }],
];
const voice = overlay();
const files = process.argv.length > 2 ? process.argv.slice(2) : [new URL('../vr/golden/figure.vrm', import.meta.url).pathname, ...['synthetic', 'unity-synthetic', 'sps'].map(fixture)];
const scratch = await mkdtemp(path.join(tmpdir(), 'pose-parity-'));

// The acts that work every control of the menu `figure` shows, one a frame, null for a frame without one.
// `driven` are the parameters the other input moves.
function* worked(figure, moved, driven) {
  // Past a transition of the animator.
  const wait = function* () { for (let frame = 0; frame < 20; frame++) yield null; };
  const page = function* (controls) {
    for (const [index, { kind, controls: inner }] of controls.entries()) {
      const before = figure.parameters().slice();
      const changed = () => figure.parameters().some((value, at) => !driven.has(at) && value !== before[at]);
      yield { kind: 'press', index, at: [0.3, 0.8] };
      let moves = changed();
      yield* wait();
      if (kind === 'Submenu') {
        yield* page(inner);
        yield { kind: 'back' };
      } else if (kind !== 'Toggle') {
        const to = kind === 'Button' ? [] : [[0, 0], [0.45, 1], [1, 0.4], [0.7, 0.15]];
        for (const at of to) {
          yield { kind: 'slide', at };
          moves ||= changed();
          const across = figure.menu().standing[index][1][0];
          // One of a parameter the animator lacks stays at 0.
          if (kind === 'Radial' && across && Math.abs(across - at[0]) > 1e-6) throw new Error(`a radial held at ${at[0]} shows ${across}`);
          yield* wait();
        }
        yield { kind: 'let-go' };
      }
      const count = moved[kind] ??= [0, 0];
      count[0]++;
      count[1] += moves;
      yield* wait();
    }
  };
  if (!figure.menu()) return;
  yield { kind: 'open' };
  yield* page(figure.controls);
  yield { kind: 'defaults' };
  yield* wait();
  yield { kind: 'close' };
}

const beside = (float, way) => {
  const value = new Float32Array([float]);
  // A whole number is a place or a switch.
  if (!Number.isInteger(float)) new Int32Array(value.buffer)[0] += way;
  return value[0];
};

// Moves each value by a float or two, either way, the same in every run.
function nudging(seed) {
  let state = seed;
  return (value) => {
    state = Math.imul(state, 1103515245) + 12345 >>> 0;
    return beside(value, [-2, -1, 1, 2][state >>> 30]);
  };
}

// The clips the cues reach: `motion` as long as `seconds`, each bone turned by `share` of how far it turns it and a little more,
// its hips at `height` of their own. The little more differs by clip: between two alike, a handover is timed by the angle of
// rounding alone. A figure held quite straight stands where the synthetic one's head, aimed at its hips, may
// turn either way.
function clips(motion) {
  const LEAN = 0.08;
  const made = { idle: [1.5, 1, 1], 'idle-2': [2, 0.3, 1], 'sit-idle': [1.7, 0.8, 0.5], sit: [0.8, 0.4, 0.9], stand: [0.7, 0.5, 0.6], nod: [0.6, 1.3, 0.5], wave: [0.9, 1.2, 1], sad: [1.1, 0.6, 0.95] };
  const turned = (values, share) => {
    const [x, y, z] = values.slice(4, 7);
    return values.flatMap((w, at) => {
      if (at % 4 !== 3) return [];
      const half = Math.acos(w) * share + LEAN * (1 + share);
      return [...[x, y, z].map((axis) => axis / Math.hypot(x, y, z) * Math.sin(half)), Math.cos(half)];
    });
  };
  return Object.fromEntries(Object.entries(made).map(([name, [seconds, share, height]]) => [name, { ...motion, name, duration: seconds, tracks: motion.tracks.map(({ name, times, values }) => ({
    name,
    times: times.map((at) => at * seconds / motion.duration),
    values: name === 'hips.position' ? values.map((value) => value * height) : turned(values, share),
  })) }]));
}

const nudged = (clips, nudge) => Object.fromEntries(Object.entries(clips).map(([name, clip]) => [name, { ...clip, tracks: clip.tracks.map((track) => ({ ...track, values: track.values.map((value) => nudge(Math.fround(value))) })) }]));

function inputs(frame, act) {
  const mouth = Math.max(0, Math.sin(frame / 9));
  return { elapsed: 1 / 60, mouth, viseme: Math.floor(frame / 12) % 15, look: [Math.sin(frame / 50), 1.4, 6.4], act };
}

function cue(figure, frame) {
  for (const [at, told] of CUES) {
    if (at !== frame) continue;
    const [[does, what]] = Object.entries(told);
    if (figure[does](what) === false) throw new Error(`no ${what}`);
  }
}

const played = clips(JSON.parse(await readFile(new URL('../vr/golden/idle.json', import.meta.url), 'utf8')));
const motions = Object.entries(played).map(([action, clip]) => ({ action, bytes: Buffer.from(JSON.stringify(clip)) }));
const module = await WebAssembly.compile(await readFile(new URL('../docs/figure.wasm', import.meta.url)));
let parted = 0;
const kinds = Object.fromEntries(['Toggle', 'Button', 'Submenu', 'Radial', 'TwoAxis', 'FourAxis'].map((kind) => [kind, 0]));
const scale = { millimetres: 1, axes: 1e-3, weights: 1e-3, parameters: 1e-3, shown: 0 };
for (const [index, file] of files.entries()) {
  const still = (await Figure.read(module, await readFile(file))).still();
  const untouched = await Figure.wake(module, still);
  const driven = new Set();
  const standing = untouched.parameters().slice();
  untouched.learn(motions, SEED);
  for (let frame = 0; frame < FRAMES; frame++) {
    cue(untouched, frame);
    untouched.step(untouched.row(inputs(frame, null)));
    untouched.parameters().forEach((value, at) => { if (value !== standing[at]) driven.add(at); });
  }
  const figure = await Figure.wake(module, still);
  figure.learn(motions, SEED);
  const unplayed = new Set(Object.keys(played));
  const rows = [];
  const pages = [];
  const controls = {};
  const acts = worked(figure, controls, driven);
  let spent = 0;
  for (let act = acts.next(); rows.length < FRAMES || !act.done; act = acts.next()) {
    cue(figure, rows.length);
    const row = figure.row(inputs(rows.length, act.value));
    rows.push(row);
    const started = performance.now();
    figure.step(row);
    spent += performance.now() - started;
    for (const { name } of figure.playing()) unplayed.delete(name);
    const shown = Float32Array.from({ length: figure.nodes }, (_, node) => figure.call('hidden', node));
    pages.push(Float32Array.from([...figure.worlds(), ...figure.weights(), ...shown, ...figure.parameters()]));
  }
  if (unplayed.size) throw new Error(`${index}: ${[...unplayed].join(' and ')} never played`);
  const at = path.join(scratch, String(index));
  const width = pages[0].length;
  const parameters = figure.parameters().length;
  const overlaid = async (steps, clips) => {
    await writeFile(`${at}.rows`, Buffer.concat(steps.map((row) => Buffer.from(row.buffer))));
    await writeFile(`${at}.json`, JSON.stringify({ clips, seed: SEED, cues: CUES }));
    execFileSync(voice, ['poses', file, `${at}.rows`, `${at}.json`, `${at}.poses`], { stdio: 'pipe' });
    const bytes = await readFile(`${at}.poses`);
    const poses = new Float32Array(bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.length));
    if (poses.length !== rows.length * width) throw new Error(`${index}: the overlay wrote ${poses.length} values, the page ${rows.length * width}`);
    return poses;
  };
  const poses = await overlaid(rows, played);
  // The largest difference of each node's place and axes, each weight, each parameter and each node's showing.
  const apart = (of) => {
    const weights = 16 * figure.nodes;
    const valued = width - parameters;
    const shown = valued - figure.nodes;
    const far = { millimetres: new Float64Array(figure.nodes), axes: new Float64Array(figure.nodes), weights: new Float64Array(shown - weights), parameters: new Float64Array(parameters), shown: new Float64Array(figure.nodes) };
    const widen = (name, at, by) => {
      if (!Number.isFinite(by)) throw new Error(`${index}: a pose is not finite`);
      if (by > far[name][at]) far[name][at] = by;
    };
    for (let from = 0, frame = 0; frame < rows.length; from += width, frame++) {
      const other = of(frame);
      const off = (offset) => Math.abs(other[offset] - poses[from + offset]);
      for (let node = 0; node < figure.nodes; node++) {
        const world = 16 * node;
        widen('millimetres', node, 1000 * Math.hypot(off(world + 12), off(world + 13), off(world + 14)));
        for (const axis of [world, world + 4, world + 8]) {
          const long = Math.hypot(...poses.subarray(from + axis, from + axis + 3));
          widen('axes', node, Math.hypot(off(axis), off(axis + 1), off(axis + 2)) / (long || 1));
        }
        far.shown[node] += off(shown + node) !== 0;
      }
      for (let slot = weights; slot < shown; slot++) widen('weights', slot - weights, off(slot));
      for (let slot = valued; slot < width; slot++) widen('parameters', slot - valued, off(slot));
    }
    return far;
  };
  const names = Object.keys(scale);
  const most = (each) => Object.fromEntries(names.map((name) => [name, each[name].reduce((a, b) => name === 'shown' ? a + b : Math.max(a, b), 0)]));
  const far = apart((frame) => pages[frame]);
  const own = Object.fromEntries(names.map((name) => [name, new Float64Array(far[name].length)]));
  const over = () => names.some((name) => far[name].some((value, at) => value > Math.max(scale[name], 2 * own[name][at])));
  let nudgings = 0;
  while (over() && nudgings < NUDGINGS) {
    const nudge = nudging(++nudgings);
    const moved = await overlaid(rows.map((row) => row.map((value, part) => part === 0 ? value : nudge(value))), nudged(played, nudge));
    const drift = apart((frame) => moved.subarray(frame * width, (frame + 1) * width));
    for (const name of names) drift[name].forEach((value, at) => { own[name][at] = Math.max(own[name][at], value); });
  }
  parted += over();
  console.log(JSON.stringify({ figure: index + 1, nodes: figure.nodes, stepMs: Number((spent / rows.length).toFixed(3)), memoryMB: Math.round(figure.exports.memory.buffer.byteLength / 2 ** 20), ...most(far), nudgings, own: nudgings ? most(own) : undefined, frames: rows.length, controls }));
  for (const [kind, [, moves]] of Object.entries(controls)) kinds[kind] += moves;
}
await rm(scratch, { recursive: true });
if (parted) console.error('the page and the overlay part');
const idle = process.argv.length > 2 ? [] : Object.keys(kinds).filter((kind) => !kinds[kind]);
if (idle.length) console.error(`no ${idle.join(' or ')} control moved a parameter`);
if (parted || idle.length) process.exit(1);
