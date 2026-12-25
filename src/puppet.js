import * as THREE from 'three';
import { Figure } from './figure.js';
import { Picture } from './picture.js';
import acting from '../docs/moods.json' with { type: 'json' };

const VISEMES = ['aa', 'ih', 'ou', 'ee', 'oh'];
const MOOD_EXPRESSIONS = ['happy', 'angry', 'sad', 'relaxed', 'surprised'];
// Each viseme's number among VRChat's, by which a figure without faces of its own is given its mouth.
const VRCHAT_VISEMES = { aa: 10, ih: 12, ou: 14, ee: 11, oh: 13 };

const CLIP_GESTURES = new Set(['nod', 'shrug', 'think', 'wave', 'no', 'laugh', 'clap', 'bow', 'thumbs-up', 'stretch', 'look-around']);
const ACTIVE_FPS = 60;
const RESTING_FPS = 15;
const FRAME_SLACK = 1;
const KEEP_MS = 1000;
const ease = (perFrame, delta) => 1 - (1 - perFrame) ** (delta * ACTIVE_FPS);
const IDLES = { stand: 'idle', sit: 'sit-idle' };

const clipFamily = (action) => action.replace(/-\d+$/, '');
const pick = (names) => names[Math.floor(Math.random() * names.length)];

const STILL = new THREE.Quaternion();

const GAZE_POINTS = {
  camera: [0, 1.25, 6.4],
  away: [-1.8, 1.8, 2.8],
};

function handoverFor(from, to) {
  const fromTracks = new Map((from.userData.poseTracks ?? []).map((track) => [track.name, track]));
  const pairs = (to.userData.poseTracks ?? []).flatMap((track) => track.valueSize === 4 && fromTracks.has(track.name) ? [[fromTracks.get(track.name), track]] : []);
  if (!pairs.length) return { offset: 0, duration: 1.5 };
  const samples = Math.max(2, Math.ceil(to.duration * 60));
  let best = { offset: 0, distance: Infinity };
  for (let sample = 0; sample < samples; sample++) {
    const offset = sample * to.duration / samples;
    let square = 0;
    for (const [left, right] of pairs) {
      const a = left.interpolant.evaluate(from.duration);
      const b = right.interpolant.evaluate(offset);
      square += new THREE.Quaternion().fromArray(a).angleTo(new THREE.Quaternion().fromArray(b)) ** 2;
    }
    const distance = Math.sqrt(square / pairs.length);
    if (distance < best.distance) best = { offset, distance };
  }
  return { offset: best.offset, duration: THREE.MathUtils.clamp(1.5 + best.distance * 4, 1.5, 2.5) };
}

// A motion as a clip of `rig`'s bones.
export function animationClip(data, rig) {
  if (!data || typeof data.name !== 'string' || !Number.isFinite(data.duration) || !Array.isArray(data.tracks)) throw new Error('invalid motion');
  const tracks = data.tracks.flatMap((track) => {
    if (typeof track?.name !== 'string' || !Array.isArray(track.times) || !Array.isArray(track.values)) throw new Error('invalid motion track');
    const [bone, property] = track.name.split('.');
    if (property !== 'quaternion' && track.name !== 'hips.position') throw new Error('invalid motion track');
    const node = rig.getObjectByName(bone);
    if (!node) return [];
    if (property === 'quaternion') return [new THREE.QuaternionKeyframeTrack(track.name, track.times, track.values)];
    if (!(data.hipsHeight > 0)) throw new Error('motion has no source hips height');
    const scale = Math.abs(node.userData.rest.y) / data.hipsHeight;
    return [new THREE.VectorKeyframeTrack(track.name, track.times, track.values.map((value) => value * scale))];
  });
  if (!tracks.some((track) => track.name.endsWith('.quaternion'))) throw new Error('animation has no rotation tracks');
  const clip = new THREE.AnimationClip(data.name, data.duration, tracks);
  clip.userData.poseTracks = tracks.map((track) => ({ name: track.name, valueSize: track.getValueSize(), interpolant: track.createInterpolant() }));
  return clip;
}

export const MOOD_TABLE = acting.moods;

const LETTER_VISEMES = { a: 'aa', i: 'ih', u: 'ou', e: 'ee', y: 'ee', o: 'oh', w: 'oh' };

export function transcriptVisemes(text) {
  return [...text.toLowerCase()].map((letter) => LETTER_VISEMES[letter] ?? null);
}

export function loudnessViseme(name, waveform) {
  const amount = THREE.MathUtils.smoothstep(audioEnergy(waveform), 0.018, 0.16) * 0.82;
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

// The bones the clips move, standing; the figure's own follow them.
export function rigOf({ bones, standing, hips }) {
  const rig = new THREE.Group();
  bones.forEach((name, at) => {
    const bone = new THREE.Object3D();
    bone.name = name;
    if (standing[at]) bone.quaternion.fromArray(standing[at]);
    if (name === 'hips' && hips) bone.position.fromArray(hips);
    bone.userData = { rest: bone.position.clone(), stands: standing[at] !== null };
    rig.add(bone);
  });
  return rig;
}

// What the camera sees as the figure is drawn by it: clip space's Y runs down and its depth from 0 to 1.
export function viewOf(camera) {
  camera.updateMatrixWorld();
  const clip = new THREE.Matrix4().set(1, 0, 0, 0, 0, -1, 0, 0, 0, 0, 0.5, 0.5, 0, 0, 0, 1);
  return clip.multiply(camera.projectionMatrix).multiply(camera.matrixWorldInverse).elements;
}

let compiled;
const figureModule = () => compiled ??= WebAssembly.compileStreaming(fetch(new URL('./figure.wasm', import.meta.url))).catch((error) => { compiled = undefined; throw error; });

export class PuppetRuntime {
  constructor(canvas, picture = new Picture(canvas), module = figureModule) {
    this.canvas = canvas;
    this.picture = picture;
    this.module = module;
    this.camera = new THREE.PerspectiveCamera(28, 1, 0.05, 30);
    this.camera.position.set(0, 1.25, 6.4);
    this.camera.lookAt(0, 1.25, 0);
    this.mixer = new THREE.AnimationMixer(new THREE.Group());
    this.animationActions = new Set();
    this.clips = new Map();
    this.handovers = new Map();
    this.clipAction = null;
    this.clipFallback = null;
    this.clipGesture = null;
    this.pendingGesture = null;
    this.idleClip = null;
    this.nextIdleAt = Infinity;
    this.clock = new THREE.Clock();
    this.poseName = 'sit';
    this.faces = {};
    this.acts = [];
    this.menu = null;
    this.saccade = new THREE.Vector3();
    this.gazePoint = new THREE.Vector3(...GAZE_POINTS.camera);
    this.gazeDestination = this.gazePoint.clone();
    this.gazeMode = 'camera';
    this.gazeUntil = 0;
    this.nextSaccade = 0;
    this.nextBlink = performance.now() + 1200;
    this.blinkStart = 0;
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
    this.unrig();
    this.figure = figure;
    this.memory = memory;
    const remembered = memory.read();
    if (remembered !== null) figure.restore(remembered);
    this.lastKept = figure.kept();
    this.keptAt = performance.now();
    this.rig = rigOf(figure);
    this.acts = [];
    this.faces = Object.fromEntries(figure.faces.map((name) => [name, 0]));
    this.clips.clear();
    this.clipAction = null;
    this.clipFallback = null;
    this.idleClip = null;
    this.pose(this.poseName);
    await stage('render', () => {
      this.show(0);
      this.showMenu(figure.menu());
      this.picture.finish();
    });
    return true;
  }
  async loadClips(entries) {
    for (const entry of entries) {
      const clip = animationClip(entry.data, this.rig);
      clip.userData.action = entry.action;
      this.clips.set(entry.action, clip);
    }
    this.prepareHandovers();
    if (this.poseName === 'sit') this.playClip('sit', 'sit-idle');
    else if (!this.clipAction) this.playIdle();
  }
  prepareHandovers() {
    this.handovers.clear();
    for (const [transition, family] of Object.entries(IDLES)) {
      const from = this.clips.get(transition);
      if (!from) continue;
      for (const idle of this.variants(family)) {
        const to = this.clips.get(idle);
        if (to) this.handovers.set(`${transition}:${idle}`, handoverFor(from, to));
      }
    }
  }
  variants(family) {
    return [...this.clips.keys()].filter((action) => clipFamily(action) === family);
  }
  get lost() {
    return this.picture.lost;
  }
  clear() {
    this.unrig();
    this.picture.undress();
  }
  unrig() {
    if (!this.rig) return;
    this.keep();
    for (const clip of this.clips.values()) this.mixer.existingAction(clip, this.rig)?.stop();
    this.mixer.uncacheRoot(this.rig);
    this.figure = null;
    this.rig = null;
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
    this.camera.aspect = width / height;
    this.camera.updateProjectionMatrix();
    this.view = viewOf(this.camera);
  }
  pose(name) {
    if (!['sit', 'stand', 'listen'].includes(name)) throw new Error(`unknown pose ${name}`);
    this.clipGesture = null;
    this.pendingGesture = null;
    const transition = (name === 'sit') !== (this.poseName === 'sit');
    this.poseName = name;
    if (transition) this.playClip(name === 'sit' ? 'sit' : 'stand', name === 'sit' ? 'sit-idle' : 'idle');
  }
  gesture(name) {
    if (!CLIP_GESTURES.has(name)) throw new Error(`unknown gesture ${name}`);
    if (name === 'think') this.setGaze('away', 1800);
    if (this.poseName === 'sit' && this.clipStance(name) === 'stand') {
      this.pose('stand');
      this.pendingGesture = { name };
      return true;
    }
    const variant = pick(this.variants(name));
    if (variant) this.playClip(variant, this.poseName === 'sit' ? 'sit-idle' : 'idle');
    this.clipGesture = name;
    return true;
  }
  clipStance(name) {
    const position = this.clips.get(this.variants(name)[0])?.tracks.find((track) => track.name.endsWith('.position'));
    const stand = this.clips.get('idle')?.tracks.find((track) => track.name.endsWith('.position'));
    const sit = this.clips.get('sit-idle')?.tracks.find((track) => track.name.endsWith('.position'));
    if (!position || !stand || !sit) return 'stand';
    const height = position.values[1];
    return Math.abs(height - sit.values[1]) < Math.abs(height - stand.values[1]) ? 'sit' : 'stand';
  }
  playIdle(now = performance.now()) {
    const pose = this.poseName === 'sit' ? 'sit' : 'stand';
    const available = this.variants(IDLES[pose]);
    const choices = available.filter((name) => name !== this.idleClip);
    const name = pick(choices) ?? available[0];
    if (!name) return;
    this.idleClip = name;
    this.nextIdleAt = available.length > 1 ? now + 7000 + Math.random() * 7000 : Infinity;
    this.playClip(name, name);
    if (Math.random() < acting.own.chance) this.showOwnExpression(now);
  }
  showOwnExpression(now = performance.now()) {
    const own = this.figure?.own ?? [];
    if (own.length) this.ownExpression = { name: pick(own), until: now + acting.own.seconds * 1000 };
  }
  playClip(name, fallback) {
    const clip = this.clips.get(name);
    if (!clip) return;
    const previous = this.clipAction;
    const handover = previous && this.handovers?.get(`${previous.getClip().userData.action}:${name}`);
    const duration = handover?.duration ?? (clipFamily(name) === IDLES.stand ? 0.6 : 0.18);
    const scheduled = [...this.clips.values()].map((loaded) => this.mixer.existingAction(loaded, this.rig)).filter((existing) => existing?.isScheduled());
    for (const outgoing of scheduled) outgoing.setEffectiveWeight(outgoing.getEffectiveWeight()).fadeOut(duration);
    const action = this.mixer.clipAction(clip, this.rig).reset().setEffectiveWeight(1);
    if (handover) action.time = handover.offset;
    if (scheduled.some((outgoing) => outgoing !== action && outgoing.getEffectiveWeight() > 0)) action.fadeIn(duration);
    action.play();
    (this.animationActions ??= new Set()).add(action);
    action.setLoop(name === fallback ? THREE.LoopRepeat : THREE.LoopOnce, name === fallback ? Infinity : 1);
    action.clampWhenFinished = name !== fallback;
    this.clipAction = action;
    this.clipFallback = fallback;
  }
  waiting(active) {
    const started = active && !this.waitingForHub;
    this.waitingForHub = active;
    if (started && !this.clipGesture && this.clips.has('think')) this.gesture('think');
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
    this.gazeDestination.fromArray(GAZE_POINTS[mode]);
  }
  asleep(value) {
    this.sleeping = value;
    this.mood(value ? 'sleepy' : null);
  }
  mood(name) {
    if (name !== null && !MOOD_TABLE[name]) throw new Error(`unknown mood ${name}`);
    if (this.moodName === name) return;
    this.moodName = name;
    const variant = name && this.poseName !== 'sit' && !this.clipGesture && pick(this.variants(name));
    if (!variant) return;
    this.playClip(variant, 'idle');
    this.clipGesture = name;
  }
  updatePose(now) {
    if (this.clipAction?.isRunning() && this.clipAction.getClip() === this.clips.get(this.idleClip) && now >= this.nextIdleAt) {
      this.playIdle(now);
      return;
    }
    if (this.clipAction && !this.clipAction.isRunning() && this.clipFallback) {
      this.clipFallback = null;
      this.clipGesture = null;
      if (this.pendingGesture) {
        const pending = this.pendingGesture;
        this.pendingGesture = null;
        this.gesture(pending.name);
        return;
      }
      this.playIdle(now);
    }
  }
  updateMood(now = performance.now(), delta = 1 / ACTIVE_FPS) {
    const mood = MOOD_TABLE[this.moodName];
    const own = this.ownExpression && now < this.ownExpression.until ? this.ownExpression.name : null;
    for (const name of this.figure.faces) {
      const wanted = this.figure.own.includes(name) ? Number(name === own) : MOOD_EXPRESSIONS.includes(name.toLowerCase()) ? own ? 0 : mood?.[name.toLowerCase()] ?? 0 : null;
      if (wanted !== null) this.faces[name] = THREE.MathUtils.lerp(this.faces[name], wanted, ease(0.12, delta));
    }
  }
  updateFace(now, delta = 1 / ACTIVE_FPS) {
    if (!this.sleeping && now >= this.nextBlink && !this.blinkStart) this.blinkStart = now;
    const phase = this.blinkStart ? (now - this.blinkStart) / 180 : 0;
    this.faces.blink = this.sleeping ? 1 : Math.sin(Math.min(1, phase) * Math.PI);
    if (phase >= 1) {
      this.blinkStart = 0;
      this.nextBlink = now + 2200 + Math.random() * 4200;
    }
    this.updateMood(now, delta);
    this.updateMouth(now, delta);
    this.updateGaze(now, delta);
  }
  updateGaze(now, delta = 1 / ACTIVE_FPS) {
    if (this.gazeMode !== 'camera' && now >= this.gazeUntil) {
      this.gazeMode = 'camera';
      this.nextSaccade = now;
    }
    if (this.gazeMode === 'camera') {
      if (now >= this.nextSaccade) {
        this.saccade.set((Math.random() - 0.5) * 0.24, (Math.random() - 0.5) * 0.12, 0);
        this.nextSaccade = now + 1800 + Math.random() * 3200;
      }
      this.gazeDestination.fromArray(GAZE_POINTS.camera).add(this.saccade);
    } else if (this.gazeMode !== 'camera') this.gazeDestination.fromArray(GAZE_POINTS[this.gazeMode]);
    this.gazePoint.lerp(this.gazeDestination, ease(0.08, delta));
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
    for (const name of VISEMES) {
      this.mouthValues[name] = THREE.MathUtils.lerp(this.mouthValues[name], targets?.[name] ?? 0, ease(0.65, delta));
      this.faces[name] = this.mouthValues[name];
    }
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
  // Steps the figure as its clips, faces and gaze stand, and draws it.
  show(elapsed) {
    const act = this.acts.shift();
    const rotations = {};
    for (const { name, quaternion, userData } of this.rig.children) if (userData.stands || !quaternion.equals(STILL)) rotations[name] = quaternion.toArray();
    const loudest = VISEMES.reduce((most, name) => this.mouthValues[name] > this.mouthValues[most] ? name : most);
    this.figure.step(this.figure.row({
      elapsed,
      mouth: this.mouthValues[loudest],
      viseme: VRCHAT_VISEMES[loudest],
      blink: this.faces.blink,
      look: this.gazePoint.toArray(),
      hips: this.figure.hips && this.rig.getObjectByName('hips').position.toArray(),
      rotations,
      faces: this.faces,
      act,
    }));
    this.picture.draw(this.view);
    if (act || this.menu?.open) this.showMenu(this.figure.menu());
  }
  recordAnimation() {
    if (!this.onAnimation) return;
    const clips = [];
    for (const action of this.animationActions ?? []) {
      if (action.getRoot() !== this.rig) {
        this.animationActions.delete(action);
        continue;
      }
      const weight = action.enabled && action.isScheduled() ? action.getEffectiveWeight() : 0;
      if (weight > 0) clips.push({ name: action.getClip().userData.action ?? action.getClip().name, weight: Number(weight.toFixed(4)) });
    }
    const state = JSON.stringify(clips);
    if (state === this.animationState) return;
    this.animationState = state;
    const height = this.figure?.hipsHeight();
    this.onAnimation({ clips, hip_height: height === undefined ? null : Number(height.toFixed(4)) });
  }
  resting() {
    return this.sleeping && !this.acts.length && (!this.clipAction || this.clipAction.getClip() === this.clips.get(this.idleClip));
  }
  tick(now) {
    this.frame = requestAnimationFrame(this.tick);
    const interval = 1000 / (this.resting() ? RESTING_FPS : ACTIVE_FPS);
    if (now < this.drawn + interval - FRAME_SLACK) return;
    this.drawn = Math.max(this.drawn + interval, now - interval);
    this.animate(now);
  }
  animate(now = performance.now()) {
    const delta = Math.min(this.clock.getDelta(), 0.1);
    this.updatePose(now);
    this.mixer.update(delta);
    if (this.figure) {
      this.updateFace(now, delta);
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
