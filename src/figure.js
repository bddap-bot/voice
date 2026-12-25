// The figure the page shows, moved by the overlay's own modules in figure.wasm (vr/src/page.rs).

const decoder = new TextDecoder();
const encoder = new TextEncoder();

// Where a step's row holds each part, as vr/src/mover.rs's `Row` reads it.
const MOUTH = 1;
const VISEME = 2;
const LOOK = 3;
const ACT = 6;
const MOUTHS = 10;

const PAGE = 65536;

// Copies out of `bytes` what each span of `made` names, whose memory lasts only while `made` is handed over.
const copied = (made, bytes) => JSON.parse(made, (_, value) => typeof value?.at === 'number' && typeof value.length === 'number' ? bytes(value.at, value.length).slice() : value);

export class Figure {
  // `module` is compiled once for every figure; each takes an instance of its own, whose memory goes with it.
  static async instance(module) {
    const figure = new Figure();
    const made = (at, length) => { figure.look = copied(figure.words(at, length), (from, size) => figure.bytes(from, size)); };
    const { exports } = await WebAssembly.instantiate(module, { page: { made, now: () => performance.now() } });
    figure.exports = exports;
    return figure;
  }
  // The figure `file` holds, with `look` what it is drawn from. Reading one takes seconds and many times
  // the memory it is left with, so the page has `figure-worker.js` read it.
  static async read(module, file) {
    const figure = await Figure.instance(module);
    const fault = figure.give('load', new Uint8Array(file));
    if (fault) throw new Error(figure.words(fault));
    figure.about = copied(figure.words(figure.call('describe')), (from, size) => figure.bytes(from, size));
    return Object.assign(figure, figure.about);
  }
  // The figure in `file` as `read` leaves it, read in a worker, which takes `file` with it.
  static async load(module, file) {
    const worker = new Worker(new URL('./figure-worker.js', import.meta.url), { type: 'module' });
    try {
      const { fault, still } = await new Promise((resolve, reject) => {
        worker.onmessage = ({ data }) => resolve(data);
        worker.onmessageerror = () => reject(new Error('the figure read was too large to hand over'));
        worker.onerror = (event) => reject(new Error(event.message || 'the figure reader did not start'));
        worker.postMessage({ module, file }, [file]);
      });
      if (fault) throw new Error(fault);
      return await Figure.wake(module, still);
    } finally { worker.terminate(); }
  }
  // All that a figure at rest is: its memory, but for the pages that hold nothing, and what it said of itself.
  still() {
    const { buffer } = this.exports.memory;
    const words = new BigUint64Array(buffer);
    const pages = [];
    for (let at = 0; at < buffer.byteLength; at += PAGE) {
      let word = at / 8;
      const end = word + PAGE / 8;
      while (word < end && !words[word]) word++;
      if (word === end) continue;
      const last = pages.at(-1);
      if (last?.end === at) last.end += PAGE;
      else pages.push({ at, end: at + PAGE });
    }
    return { size: buffer.byteLength, pages: pages.map(({ at, end }) => ({ at, bytes: buffer.slice(at, end) })), about: this.about, look: this.look };
  }
  static async wake(module, { size, pages, about, look }) {
    const figure = await Figure.instance(module);
    const { memory } = figure.exports;
    new Uint8Array(memory.buffer).fill(0);
    memory.grow((size - memory.buffer.byteLength) / PAGE);
    for (const { at, bytes } of pages) new Uint8Array(memory.buffer, at).set(new Uint8Array(bytes));
    return Object.assign(figure, { about, look }, about);
  }
  // WebAssembly's memory moves as it grows, so no view of it outlives a call. An address past 2 GiB comes back negative.
  floats(at, length) {
    return new Float32Array(this.exports.memory.buffer, at >>> 0, length);
  }
  words(at, length = this.exports.text_length()) {
    return decoder.decode(this.bytes(at, length));
  }
  numbers(at, length) {
    return new Uint32Array(this.exports.memory.buffer, at >>> 0, length / 4);
  }
  bytes(at, length) {
    return new Uint8Array(this.exports.memory.buffer, at >>> 0, length);
  }
  call(name, ...args) {
    try { return this.exports[name](...args); }
    catch (error) { throw new Error(`${name}: ${this.words(this.exports.text()) || error.message}`, { cause: error }); }
  }
  put(bytes) {
    const at = this.call('reserve', bytes.length);
    this.bytes(at, bytes.length).set(bytes);
    return [at, bytes.length];
  }
  give(name, ...each) {
    return this.call(name, ...each.flatMap((bytes) => this.put(typeof bytes === 'string' ? encoder.encode(bytes) : bytes)));
  }
  // `mouth` and `viseme` for a figure without faces of its own, `mouths` by VRM's names for one with; `act` what a touch
  // does to its menu: a `kind` of `acts`, a press's control by its `index` on the page shown, and `at`, the share across
  // and up it.
  row({ elapsed, mouth = 0, viseme = 0, look, mouths = {}, act = null }) {
    const row = new Float32Array(MOUTHS + this.mouths.length);
    if (act && !this.acts.includes(act.kind)) throw new Error(`no act ${act.kind}`);
    row[0] = elapsed;
    row[MOUTH] = mouth;
    row[VISEME] = viseme;
    row.set(look, LOOK);
    if (act) row.set([this.acts.indexOf(act.kind) + 1, act.index ?? 0, ...act.at ?? [0.5, 0.5]], ACT);
    row.set(this.mouths.map((name) => mouths[name] ?? 0), MOUTHS);
    return row;
  }
  // Plays `clips`, each a motion's file and the `action` it is, in place of those it had, its chances drawn from `seed`.
  learn(clips, seed) {
    for (const { action, bytes } of clips) {
      const fault = this.give('clip', action, new Uint8Array(bytes));
      if (fault) throw new Error(this.words(fault));
    }
    this.call('learn', seed);
  }
  sit(seated) {
    this.call('sit', seated);
  }
  seated() {
    return Boolean(this.call('seated'));
  }
  sleep(asleep) {
    this.call('sleep', asleep);
  }
  gesture(name) {
    return Boolean(this.give('gesture', name));
  }
  // Null for none.
  mood(name) {
    this.give('mood', name ?? '');
  }
  // Whether it plays no more than its idle.
  looping() {
    return Boolean(this.call('looping'));
  }
  // The clips that pose it, oldest first, each with its weight.
  playing() {
    return JSON.parse(this.words(this.call('playing')));
  }
  step(row) {
    this.floats(this.call('input'), row.length).set(row);
    this.call('step');
  }
  worlds() {
    return this.floats(this.call('worlds'), 16 * this.nodes);
  }
  // How high the last step left the hips.
  hipsHeight() {
    return this.hipsNode === null ? undefined : this.worlds()[16 * this.hipsNode + 13];
  }
  // How its menu stands, as vr/src/page.rs describes it.
  menu() {
    return JSON.parse(this.words(this.call('menu')));
  }
  kept() {
    return this.words(this.call('kept'));
  }
  restore(kept) {
    this.give('restore', kept);
  }
  parameters() {
    return this.floats(this.call('parameters'), this.call('parameters_length'));
  }
  weights() {
    return this.floats(this.call('weights'), this.call('weights_length'));
  }
  // What draws the figure as its last step left it, seen by `view`, as `Shown` in vr/src/webgl.rs orders it, good until
  // the next call. `view` is a view and projection of sixteen values in columns, as vr/src/webgl.rs takes one.
  shown(view) {
    this.floats(this.call('view'), 16).set(view);
    const [frame, frameLength, palette, paletteLength, draws, drawsLength, moved, movedLength, materials, materialsLength, verticesFrom, vertices, verticesLength, particleUniforms, particleUniformsLength, particleDraws, particleDrawsLength, instancesFrom, instances, instancesLength] = this.numbers(this.call('frame'), 80);
    return {
      frame: this.bytes(frame, frameLength),
      palette: this.floats(palette, paletteLength / 4),
      draws: this.numbers(draws, drawsLength),
      moved: this.numbers(moved, movedLength),
      materials: this.bytes(materials, materialsLength),
      verticesFrom,
      vertices: this.bytes(vertices, verticesLength),
      particleUniforms: this.bytes(particleUniforms, particleUniformsLength),
      particleDraws: this.numbers(particleDraws, particleDrawsLength),
      instancesFrom,
      instances: this.bytes(instances, instancesLength),
    };
  }
}
