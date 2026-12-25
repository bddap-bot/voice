import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import * as THREE from 'three';
import { Figure } from '../src/figure.js';
import { PuppetRuntime } from '../src/puppet.js';
import { fixture } from './avatar-core.js';

const read = async (path) => new Uint8Array(await readFile(new URL(path, import.meta.url)));
const module = await WebAssembly.compile(await read('../docs/figure.wasm'));
const file = await read('../vr/golden/figure.vrm');
const { nodes } = JSON.parse(new TextDecoder().decode(file.subarray(20, 20 + new DataView(file.buffer, file.byteOffset).getUint32(12, true))));
const node = (name) => nodes.findIndex((each) => each.name === name);
const placed = (figure, name) => new THREE.Vector3().setFromMatrixPosition(new THREE.Matrix4().fromArray(figure.worlds(), 16 * node(name)));
const quarter = new THREE.Quaternion().setFromAxisAngle(new THREE.Vector3(0, 0, 1), Math.PI / 2).toArray();

function runtimeOf(figure) {
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    module: async () => null, picture: { drawn: 0, dress() {}, finish() {}, draw() { this.drawn++; } },
    mixer: new THREE.AnimationMixer(new THREE.Group()), clips: new Map(), handovers: new Map(), poseName: 'stand', nextIdleAt: Infinity,
    mouthValues: { aa: 0, ih: 0, ou: 0, ee: 0, oh: 0 }, gazePoint: new THREE.Vector3(0, 1.25, 6.4),
  });
  return { runtime, load: (t, ...given) => { t.mock.method(Figure, 'load', async () => figure); return runtime.load(null, ...given); } };
}

test('a figure woken from what its reader left moves as the one read, holding fewer pages than its reading took', async () => {
  const first = await Figure.read(module, file);
  const still = first.still();
  const second = await Figure.wake(module, still);
  assert.ok(still.pages.reduce((sum, { bytes }) => sum + bytes.byteLength, 0) < still.size, 'the file and its decoding are left behind');
  const row = first.row({ elapsed: 1 / 60, mouth: 0.6, blink: 0.4, look: [1, 1, 5], rotations: { leftUpperArm: quarter } });
  for (let frame = 0; frame < 30; frame++) {
    for (const figure of [first, second]) figure.step(row);
    assert.deepEqual(second.worlds(), first.worlds());
    assert.deepEqual(second.weights(), first.weights());
  }
});

test("a figure follows where it looks and its blink, as fast at the page's resting frame rate as at its waking one", async () => {
  const stepped = async (given, elapsed = 1 / 60, frames = 12) => {
    const figure = await Figure.read(module, file);
    const row = figure.row({ elapsed, look: [0, 1.25, 6.4], rotations: Object.fromEntries(figure.bones.map((bone, at) => [bone, figure.standing[at]])), ...given });
    for (let frame = 0; frame < frames; frame++) figure.step(row);
    const head = new THREE.Vector3().setFromMatrixColumn(new THREE.Matrix4().fromArray(figure.worlds(), 16 * node('head')), 2).normalize();
    return { head, weights: [...figure.weights()] };
  };
  const [ahead, aside, slowly, closed] = await Promise.all([stepped({}), stepped({ look: [4, 1.25, 4] }), stepped({ look: [4, 1.25, 4] }, 1 / 15, 3), stepped({ faces: { blink: 1 } })]);
  assert.ok(aside.head.x > ahead.head.x + 0.1, `its head turns: ${ahead.head.toArray()} ${aside.head.toArray()}`);
  assert.ok(slowly.head.distanceTo(aside.head) < 0.01, `at either rate as far in as long: ${slowly.head.toArray()} ${aside.head.toArray()}`);
  assert.deepEqual([ahead.weights, closed.weights], [[0], [1]]);
});

test('each part of what the page shows is in its own place in the row', async (t) => {
  const figure = await Figure.read(module, file);
  const { runtime, load } = runtimeOf(figure);
  await load(t);
  let row;
  t.mock.method(figure, 'step', (given) => { row = [...given]; });
  runtime.gazePoint.set(1, 2, 3);
  runtime.rig.getObjectByName('hips').position.set(4, 5, 6);
  runtime.rig.getObjectByName('spine').quaternion.set(...quarter);
  Object.assign(runtime.mouthValues, { ih: 0.25, ou: 0.5 });
  Object.assign(runtime.faces, { blink: 0.75 });
  runtime.show(0.125);
  assert.deepEqual(row.slice(0, 11), [0.125, 0.5, 14, 0.75, 1, 2, 3, 1, 4, 5, 6]);
  assert.deepEqual(row.slice(19, 23), [...new Float32Array(quarter)], 'the spine is the second bone');
  assert.deepEqual(row.slice(15 + 4 * figure.bones.length), [0.75], 'its faces follow the bones');
});

test('a file that holds no figure is refused with why', async () => {
  await assert.rejects(Figure.read(module, new Uint8Array(64)), (error) => error.message.length > 10 && !/unreachable/.test(error.message));
});

test('a figure loads and is drawn standing before any clip exists', async (t) => {
  const figure = await Figure.read(module, file);
  const { runtime, load } = runtimeOf(figure);
  const stages = [];
  assert.equal(await load(t, undefined, undefined, async (name, work) => {
    const before = runtime.picture.drawn;
    const result = await work();
    stages.push([name, runtime.picture.drawn - before]);
    return result;
  }), true);
  assert.deepEqual(stages, [['parse', 0], ['select', 0], ['fit', 0], ['render', 1]]);
  assert.equal(runtime.clipAction, null);
  const [shoulder, hand] = [placed(figure, 'leftUpperArm'), placed(figure, 'leftHand')];
  assert.ok(shoulder.y - hand.y > 2 * Math.abs(shoulder.x - hand.x), `its arms hang: ${shoulder.toArray()} ${hand.toArray()}`);
});

test('a clip turns the limb it names and what hangs from it', async (t) => {
  const figure = await Figure.read(module, file);
  const { runtime, load } = runtimeOf(figure);
  await load(t);
  const before = placed(figure, 'leftHand');
  await runtime.loadClips([{ action: 'idle', data: { name: 'idle', duration: 1, tracks: [{ name: 'leftUpperArm.quaternion', times: [0, 1], values: [...quarter, ...quarter] }] } }]);
  runtime.mixer.update(0.5);
  runtime.show(1 / 60);
  const upper = placed(figure, 'leftLowerArm').sub(placed(figure, 'leftUpperArm'));
  assert.ok(upper.y > 0.95 * upper.length(), `the arm points up: ${upper.toArray()}`);
  assert.ok(placed(figure, 'leftHand').y > before.y + 0.5, 'the hand goes with it');
});

test('the feet anchor the figure through sitting and standing while its hips move', async (t) => {
  const figure = await Figure.read(module, file);
  const { runtime, load } = runtimeOf(figure);
  await load(t);
  const bend = (angle, sign) => new THREE.Quaternion().setFromEuler(new THREE.Euler(sign * angle, 0, 0)).toArray();
  const clip = (action, heights, offset, angles) => ({ action, data: {
    name: action, duration: 1, hipsHeight: 1, tracks: [
      { name: 'hips.position', times: [0, 0.5, 1], values: heights.flatMap((height, i) => [offset + i * 0.2, height, offset - i * 0.3]) },
      ...['left', 'right'].flatMap((side) => [
        { name: `${side}UpperLeg.quaternion`, times: [0, 1], values: angles.flatMap((angle) => bend(angle, -1)) },
        { name: `${side}LowerLeg.quaternion`, times: [0, 1], values: angles.flatMap((angle) => bend(angle, 1)) },
      ]),
    ],
  } });
  await runtime.loadClips([clip('idle', [1, 1.02, 1], 0.1, [0, 0.05]), clip('sit', [1, 0.7, 0.5], 0.4, [0, 1.5]), clip('sit-idle', [0.5, 0.52, 0.5], -0.2, [1.5, 1.45]), clip('stand', [0.5, 0.8, 1], -0.5, [1.5, 0])]);
  let time = 0;
  const spread = { hips: [Infinity, -Infinity], feet: 0 };
  const advance = (seconds) => {
    for (let frame = 0; frame < seconds * 60; frame++) {
      time += 1 / 60;
      runtime.mixer.update(1 / 60);
      runtime.updatePose(time * 1000);
      runtime.show(1 / 60);
      const [left, right] = [placed(figure, 'leftFoot'), placed(figure, 'rightFoot')];
      const middle = left.clone().add(right).divideScalar(2);
      spread.feet = Math.max(spread.feet, Math.abs(middle.x), Math.abs(middle.z), Math.abs(Math.min(left.y, right.y) - ground));
      const { y } = placed(figure, 'hips');
      spread.hips = [Math.min(spread.hips[0], y), Math.max(spread.hips[1], y)];
    }
  };
  const ground = Math.min(placed(figure, 'leftFoot').y, placed(figure, 'rightFoot').y);
  advance(1);
  runtime.pose('sit');
  advance(5);
  runtime.pose('stand');
  advance(5);
  assert.ok(spread.feet < 1e-3, `the feet part from their place by ${spread.feet}`);
  assert.ok(spread.hips[1] - spread.hips[0] > 0.3, `the hips sink: ${spread.hips}`);
});

test("a touch on the menu lasts a frame at least, and only a drag's last place counts", async (t) => {
  const figure = await Figure.read(module, file);
  const { runtime, load } = runtimeOf(figure);
  await load(t);
  const rows = [];
  t.mock.method(figure, 'step', (row) => { rows.push([...row.slice(11, 15)]); });
  for (const act of [{ kind: 'open' }, { kind: 'press', index: 3, at: [0.25, 0.5] }, { kind: 'slide', at: [0.5, 0.5] }, { kind: 'slide', at: [0.75, 1] }, { kind: 'let-go' }]) runtime.touchMenu(act);
  for (let frame = 0; frame < 5; frame++) runtime.show(1 / 60);
  assert.deepEqual(rows, [[1, 0, 0.5, 0.5], [5, 3, 0.25, 0.5], [6, 0, 0.75, 1], [7, 0, 0.5, 0.5], [0, 0, 0, 0]]);
});

test('the page hears of the menu after each act and while it is open, and of none once the figure goes', async (t) => {
  const figure = await Figure.read(module, file);
  const { runtime, load } = runtimeOf(figure);
  const heard = [];
  let open = false;
  t.mock.method(figure, 'menu', () => ({ open }));
  runtime.onMenu = (menu) => heard.push(menu?.open ?? null);
  await load(t);
  runtime.show(1 / 60);
  runtime.touchMenu({ kind: 'open' });
  open = true;
  runtime.sleeping = true;
  assert.equal(runtime.resting(), false, 'an act waits for no resting frame');
  for (let frame = 0; frame < 2; frame++) runtime.show(1 / 60);
  assert.equal(runtime.resting(), true);
  runtime.touchMenu({ kind: 'close' });
  open = false;
  for (let frame = 0; frame < 2; frame++) runtime.show(1 / 60);
  runtime.unrig();
  assert.deepEqual(heard, [false, true, true, false, null]);
});

test("a figure's saved parameters return when it is worn again and its unsaved ones do not, each change written once", async (t) => {
  const synthetic = await readFile(fixture('unity-synthetic'));
  const unsaved = /("name": ?"Wave", ?"default": ?\{"bool": ?false\}, ?"saved": ?)false/;
  assert.match(synthetic.toString('latin1'), unsaved);
  const saving = Buffer.from(synthetic.toString('latin1').replace(unsaved, '$1true '), 'latin1');
  const still = (await Figure.read(module, saving)).still();
  let written = [];
  const memory = { read: () => written.at(-1) ?? null, write: (kept) => written.push(kept) };
  let now = performance.now();
  t.mock.method(performance, 'now', () => now);
  const wear = async () => {
    const { runtime, load } = runtimeOf(await Figure.wake(module, still));
    Object.assign(runtime, { clock: { getDelta: () => 1 / 60 }, sleeping: true, nextSaccade: Infinity, gazeMode: 'camera', gazeDestination: new THREE.Vector3(), saccade: new THREE.Vector3() });
    await load(t, undefined, undefined, undefined, memory);
    const frames = (count) => { for (let frame = 0; frame < count; frame++) runtime.animate(now += 1000 / 60); };
    runtime.touchMenu({ kind: 'open' });
    frames(1);
    return { runtime, frames, standing: () => { const { standing } = runtime.figure.menu(); return [standing[HAT][0], standing[HUE][1][0]]; } };
  };
  const [HAT, WAVE, HUE] = [0, 3, 5];
  const hats = () => written.map((kept) => JSON.parse(kept).parameters.Hat);
  const first = await wear();
  first.frames(90);
  assert.deepEqual([first.standing(), written], [[false, 0.25], []], 'an untouched figure writes nothing');
  for (const act of [{ kind: 'press', index: HAT }, { kind: 'press', index: HUE, at: [0.75, 0.5] }, { kind: 'let-go' }]) first.runtime.touchMenu(act);
  first.frames(150);
  assert.deepEqual([first.standing(), hats()], [[true, 0.75], [1]]);

  const second = await wear();
  assert.deepEqual(second.standing(), [true, 0.25]);
  second.runtime.touchMenu({ kind: 'defaults' });
  second.frames(1);
  second.runtime.unrig();
  assert.deepEqual(hats(), [1, 0], 'a change is written as the figure goes');
  assert.deepEqual((await wear()).standing(), [false, 0.25], 'Defaults clears what was kept');

  written = ['{"parameters":{"Hat":1,"Hue":0.9,"Gone":1}}'];
  const third = await wear();
  assert.deepEqual(third.standing(), [true, 0.25], 'only what the figure still saves is restored');
  third.runtime.touchMenu({ kind: 'press', index: HAT });
  third.runtime.touchMenu({ kind: 'press', index: WAVE });
  third.frames(2);
  assert.equal(third.runtime.figure.menu().standing[WAVE][0], true);
  globalThis.cancelAnimationFrame = () => {};
  t.after(() => delete globalThis.cancelAnimationFrame);
  third.runtime.pause();
  const { Hat, Wave } = JSON.parse(written.at(-1)).parameters;
  assert.deepEqual([Hat, Wave], [0, 0], 'a button held as the page pauses is kept as letting go leaves it');

  written = [];
  const fourth = await wear();
  const reads = t.mock.method(fourth.runtime.figure, 'kept').mock;
  fourth.frames(150);
  assert.ok(reads.callCount() <= 3, `asked ${reads.callCount()} times in 2.5 s`);
  const replace = async (into) => {
    const figure = await Figure.wake(module, still);
    t.mock.method(Figure, 'load', async () => figure);
    await fourth.runtime.load(null, undefined, undefined, undefined, into);
    fourth.runtime.touchMenu({ kind: 'open' });
    fourth.frames(1);
  };
  const toggle = () => {
    fourth.runtime.touchMenu({ kind: 'press', index: HAT });
    fourth.frames(1);
  };
  toggle();
  await replace(memory);
  assert.equal(fourth.standing()[0], true, 'a change made as the same figure is loaded again returns');
  toggle();
  const others = [];
  await replace({ read: () => null, write: (kept) => others.push(kept) });
  assert.deepEqual([hats(), others], [[1, 0], []], 'and one made as another is loaded stays with its own');

  const warned = t.mock.method(console, 'warn', () => {}).mock;
  t.mock.method(fourth.runtime.figure, 'kept', () => { throw new Error('trapped'); });
  await replace({ read: () => null, write() { throw new Error('no room'); } });
  toggle();
  await replace(memory);
  assert.deepEqual(warned.calls.map(({ arguments: [, error] }) => error.message), ['trapped', 'no room'], 'a figure that cannot be kept can be replaced');

  written = ['not what it wrote'];
  assert.deepEqual((await wear()).standing(), [false, 0.25]);
});
