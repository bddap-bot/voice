import { Figure } from './figure.js';
import { Picture } from './picture.js';

const VISEMES = ['aa', 'ih', 'ou', 'ee', 'oh'];
// Each viseme's number among VRChat's, by which a figure without faces of its own is given its mouth.
const VRCHAT_VISEMES = { aa: 10, ih: 12, ou: 14, ee: 11, oh: 13 };

const ACTIVE_FPS = 60;
const RESTING_FPS = 15;
const FRAME_SLACK = 1;
const KEEP_MS = 1000;
const toward = (from, to, share) => from + (to - from) * share;
const ease = (perFrame, delta) => 1 - (1 - perFrame) ** (delta * ACTIVE_FPS);

// The camera's angle from top to bottom, and how near and far it sees.
const EYE = { up: 28 * Math.PI / 180, near: 0.05, far: 30 };
const GAZE_POINTS = {
  camera: [0, 1.25, 6.4],
  away: [-1.8, 1.8, 2.8],
};

const LETTER_VISEMES = { a: 'aa', i: 'ih', u: 'ou', e: 'ee', y: 'ee', o: 'oh', w: 'oh' };

export function transcriptVisemes(text) {
  return [...text.toLowerCase()].map((letter) => LETTER_VISEMES[letter] ?? null);
}

export function loudnessViseme(name, waveform) {
  const loud = Math.min(1, Math.max(0, (audioEnergy(waveform) - 0.018) / (0.16 - 0.018)));
  const amount = loud * loud * (3 - 2 * loud) * 0.82;
  return Object.fromEntries(VISEMES.map((viseme) => [viseme, viseme === name ? amount : 0]));
}

export function audioEnergy(waveform) {
  let square = 0;
  for (const sample of waveform) {
    const centered = (sample - 128) / 128;
    square += centered * centered;
  }
  return Math.sqrt(square / waveform.length);
}

// What an eye at `x`, `y`, `z` looking along -Z sees between `sides` of the plane `near` before it, as the figure is drawn by
// it: clip space's Y runs down and its depth from 0 to 1.
export function viewFrom([x, y, z], { left, right, bottom, top }, near, far) {
  const [across, up] = [2 * near / (right - left), -2 * near / (top - bottom)];
  const [aside, above] = [(right + left) / (right - left), -(top + bottom) / (top - bottom)];
  const depth = -far / (far - near);
  return [
    across, 0, 0, 0,
    0, up, 0, 0,
    aside, above, depth, -1,
    -across * x - aside * z, -up * y - above * z, depth * (near - z), z,
  ];
}

let compiled;
const figureModule = () => compiled ??= WebAssembly.compileStreaming(fetch(new URL('./figure.wasm', import.meta.url))).catch((error) => { compiled = undefined; throw error; });

export class PuppetRuntime {
  constructor(canvas, picture = new Picture(canvas), module = figureModule) {
    this.canvas = canvas;
    this.picture = picture;
    this.module = module;
    this.stepped = performance.now();
    this.poseName = 'sit';
    this.acts = [];
    this.menu = null;
    this.saccade = [0, 0, 0];
    this.gazePoint = GAZE_POINTS.camera;
    this.gazeDestination = this.gazePoint;
    this.gazeMode = 'camera';
    this.gazeUntil = 0;
    this.nextSaccade = 0;
    this.audio = null;
    this.audioEpoch = 0;
    this.speech = [];
    this.speechUntil = 0;
    this.mouthValues = Object.fromEntries(VISEMES.map((name) => [name, 0]));
    this.moodName = 'sleepy';
    this.sleeping = true;
    this.waitingForHub = false;
    this.resize = new ResizeObserver(() => this.fit());
    this.resize.observe(canvas);
    this.fit();
    this.tick = this.tick.bind(this);
    this.frame = 0;
    this.drawn = -Infinity;
    this.start();
  }
  start() {
    if (!this.frame) this.frame = requestAnimationFrame(this.tick);
  }
  pause() {
    this.keep();
    cancelAnimationFrame(this.frame);
    this.frame = 0;
  }
  // `memory` holds what the figure's saved parameters were last kept as, null for none, and takes them as they change.
  async load(bytes, valid = () => true, beforeCommit = async () => {}, stage = (name, work) => work(), memory = { read: () => null, write() {} }) {
    const module = await this.module();
    const figure = await stage('parse', () => Figure.load(module, bytes));
    if (!valid()) return false;
    await stage('select', beforeCommit);
    await stage('fit', () => this.picture.dress(figure));
    this.takeOff();
    this.figure = figure;
    this.memory = memory;
    const remembered = memory.read();
    if (remembered !== null) figure.restore(remembered);
    this.lastKept = figure.kept();
    this.keptAt = performance.now();
    this.acts = [];
    figure.sit(this.poseName === 'sit');
    figure.sleep(this.sleeping);
    figure.mood(this.moodName);
    await stage('render', () => {
      this.show(0);
      this.showMenu(figure.menu());
      this.picture.finish();
    });
    return true;
  }
  // `clips` are motions by action, each the bytes of its file.
  loadClips(clips) {
    this.figure.learn(clips, Math.random());
  }
  get lost() {
    return this.picture.lost;
  }
  clear() {
    this.takeOff();
    this.picture.undress();
  }
  takeOff() {
    if (!this.figure) return;
    this.keep();
    this.figure = null;
    this.showMenu(null);
  }
  async attachAudio(stream, owner = stream) {
    const epoch = ++this.audioEpoch;
    const previous = this.audio;
    this.audio = null;
    previous?.source.disconnect();
    previous?.context.close().catch(() => {});
    const Context = globalThis.AudioContext ?? globalThis.webkitAudioContext;
    if (!Context) throw new Error('Web Audio is unavailable');
    const context = new Context();
    let source;
    try {
      const analyser = context.createAnalyser();
      analyser.fftSize = 256;
      analyser.smoothingTimeConstant = 0.25;
      source = context.createMediaStreamSource(stream);
      source.connect(analyser);
      const audio = {
        context,
        source,
        analyser,
        owner,
        waveform: new Uint8Array(analyser.fftSize),
      };
      this.audio = audio;
      await context.resume();
      if (epoch !== this.audioEpoch) {
        if (this.audio === audio) this.audio = null;
        source.disconnect();
        await context.close().catch(() => {});
        return false;
      }
      return true;
    } catch (error) {
      if (this.audio?.context === context) this.audio = null;
      source?.disconnect();
      await context.close().catch(() => {});
      throw error;
    }
  }
  async detachAudio(owner) {
    if (owner && this.audio?.owner !== owner) return;
    this.audioEpoch++;
    const audio = this.audio;
    this.audio = null;
    this.speech = [];
    this.speechUntil = 0;
    audio?.source.disconnect();
    for (const name of VISEMES) this.mouthValues[name] = 0;
    await audio?.context.close().catch(() => {});
  }
  fit() {
    const width = Math.max(1, this.canvas.clientWidth);
    const height = Math.max(1, this.canvas.clientHeight);
    const scale = Math.min(devicePixelRatio, 2);
    [this.canvas.width, this.canvas.height] = [Math.floor(width * scale), Math.floor(height * scale)];
    const top = EYE.near * Math.tan(EYE.up / 2);
    const right = top * width / height;
    this.view = viewFrom(GAZE_POINTS.camera, { left: -right, right, bottom: -top, top }, EYE.near, EYE.far);
  }
  pose(name) {
    if (!['sit', 'stand', 'listen'].includes(name)) throw new Error(`unknown pose ${name}`);
    this.poseName = name;
    this.figure?.sit(name === 'sit');
  }
  // False without a clip of it.
  gesture(name) {
    if (name === 'think') this.setGaze('away', 1800);
    if (!this.figure?.gesture(name)) return false;
    if (this.poseName === 'sit' && !this.figure.seated()) this.poseName = 'stand';
    return true;
  }
  waiting(active) {
    const started = active && !this.waitingForHub;
    this.waitingForHub = active;
    if (started && this.figure?.looping()) this.gesture('think');
  }
  speak(text, playAt = performance.now()) {
    if (playAt > this.speechUntil) this.speech = [];
    const start = Math.max(playAt, this.speechUntil);
    const cadence = 72;
    this.speech.push(...transcriptVisemes(text).map((name, index) => ({ name, at: start + index * cadence })));
    this.speechUntil = start + text.length * cadence;
  }
  setGaze(mode, duration, now = performance.now()) {
    this.gazeMode = mode;
    this.gazeUntil = now + duration;
    this.gazeDestination = GAZE_POINTS[mode];
  }
  asleep(value) {
    this.sleeping = value;
    this.figure?.sleep(value);
    this.mood(value ? 'sleepy' : null);
  }
  mood(name) {
    this.moodName = name;
    this.figure?.mood(name);
  }
  updateGaze(now, delta = 1 / ACTIVE_FPS) {
    if (this.gazeMode !== 'camera' && now >= this.gazeUntil) {
      this.gazeMode = 'camera';
      this.nextSaccade = now;
    }
    if (this.gazeMode === 'camera') {
      if (now >= this.nextSaccade) {
        this.saccade = [(Math.random() - 0.5) * 0.24, (Math.random() - 0.5) * 0.12, 0];
        this.nextSaccade = now + 1800 + Math.random() * 3200;
      }
      this.gazeDestination = GAZE_POINTS.camera.map((value, axis) => value + this.saccade[axis]);
    }
    this.gazePoint = this.gazePoint.map((value, axis) => toward(value, this.gazeDestination[axis], ease(0.08, delta)));
  }
  updateMouth(now = performance.now(), delta = 1 / ACTIVE_FPS) {
    let targets;
    if (this.audio) {
      this.audio.analyser.getByteTimeDomainData(this.audio.waveform);
      while (this.speech[1]?.at <= now) this.speech.shift();
      const speaking = this.speech[0]?.at <= now && now < this.speechUntil;
      const name = speaking ? this.speech[0].name ?? 'aa' : 'aa';
      targets = loudnessViseme(name, this.audio.waveform);
    }
    for (const name of VISEMES) this.mouthValues[name] = toward(this.mouthValues[name], targets?.[name] ?? 0, ease(0.65, delta));
  }
  // Writes only a change of its own, so that two pages showing one figure do not undo each other's.
  keep() {
    if (!this.figure) return;
    try {
      const kept = this.figure.kept();
      if (kept === this.lastKept) return;
      this.memory.write(kept);
      this.lastKept = kept;
    } catch (error) { console.warn('menu settings not kept:', error); }
  }
  showMenu(menu) {
    this.menu = menu;
    this.onMenu?.(menu, this.figure);
  }
  // Works `act`, as `Figure.row` takes one, on the figure's menu: one a frame, so what is pressed stays so for a frame at least.
  touchMenu(act) {
    if (act.kind === 'slide' && this.acts.at(-1)?.kind === 'slide') this.acts.pop();
    this.acts.push(act);
  }
  // Steps the figure as its mouth and gaze stand, and draws it.
  show(elapsed) {
    const act = this.acts.shift();
    const loudest = VISEMES.reduce((most, name) => this.mouthValues[name] > this.mouthValues[most] ? name : most);
    this.figure.step(this.figure.row({
      elapsed,
      mouth: this.mouthValues[loudest],
      viseme: VRCHAT_VISEMES[loudest],
      look: this.gazePoint,
      mouths: this.mouthValues,
      act,
    }));
    this.picture.draw(this.view);
    if (act || this.menu?.open) this.showMenu(this.figure.menu());
  }
  recordAnimation() {
    if (!this.onAnimation) return;
    const clips = (this.figure?.playing() ?? []).map(({ name, weight }) => ({ name, weight: Number(weight.toFixed(4)) }));
    const state = JSON.stringify(clips);
    if (state === this.animationState) return;
    this.animationState = state;
    const height = this.figure?.hipsHeight();
    this.onAnimation({ clips, hip_height: height === undefined ? null : Number(height.toFixed(4)) });
  }
  resting() {
    return this.sleeping && !this.acts.length && (!this.figure || this.figure.looping());
  }
  tick(now) {
    this.frame = requestAnimationFrame(this.tick);
    const interval = 1000 / (this.resting() ? RESTING_FPS : ACTIVE_FPS);
    if (now < this.drawn + interval - FRAME_SLACK) return;
    this.drawn = Math.max(this.drawn + interval, now - interval);
    this.animate(now);
  }
  animate(now = performance.now()) {
    const delta = Math.min(Math.max(0, now - this.stepped) / 1000, 0.1);
    this.stepped = now;
    if (this.figure) {
      this.updateMouth(now, delta);
      this.updateGaze(now, delta);
      this.show(delta);
      if (now >= this.keptAt + KEEP_MS) {
        this.keptAt = now;
        this.keep();
      }
    }
    this.recordAnimation();
  }
  dispose() {
    this.pause();
    this.resize.disconnect();
    this.detachAudio();
    this.clear();
    this.picture.dispose();
  }
}
