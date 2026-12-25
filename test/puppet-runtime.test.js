import assert from 'node:assert/strict';
import test from 'node:test';
import * as THREE from 'three';
import { Figure } from '../src/figure.js';
import { MOOD_TABLE, PuppetRuntime, animationClip, audioEnergy, loudnessViseme, rigOf, transcriptVisemes } from '../src/puppet.js';

function waveform(amplitude) {
  return Uint8Array.from({ length: 256 }, (_, index) => 128 + Math.round(Math.sin(index / 3) * amplitude));
}

const settled = (runtime, now) => { for (let i = 0; i < 120; i++) runtime.updateMood(now); };

test('silence closes every transcript-selected viseme', () => {
  const values = loudnessViseme('aa', waveform(0));
  assert.deepEqual(values, { aa: 0, ih: 0, ou: 0, ee: 0, oh: 0 });
});

test('transcript vowels select all five VRM visemes over the loudness envelope', () => {
  assert.deepEqual(transcriptVisemes('A I U E O'), ['aa', null, 'ih', null, 'ou', null, 'ee', null, 'oh']);
  for (const name of ['aa', 'ih', 'ou', 'ee', 'oh']) {
    const values = loudnessViseme(name, waveform(32));
    assert.ok(values[name] > 0.7);
    assert.equal(Object.values(values).filter(Boolean).length, 1);
  }
});

test('speech deltas queue text shapes at their audio time and preserve chunk order', () => {
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), { speech: [], speechUntil: 0 });
  runtime.speak('ai', 100);
  runtime.speak('u', 120);
  assert.deepEqual(runtime.speech, [{ name: 'aa', at: 100 }, { name: 'ih', at: 172 }, { name: 'ou', at: 244 }]);
  assert.equal(runtime.speechUntil, 316);
  runtime.speak('e', 500);
  assert.deepEqual(runtime.speech, [{ name: 'ee', at: 500 }]);
});

test('live amplitude opens the mouth between transcript vowels', () => {
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    audio: { analyser: { getByteTimeDomainData: (data) => data.set(waveform(32)) }, waveform: new Uint8Array(256) },
    speech: [{ name: null, at: 100 }], speechUntil: 200,
    mouthValues: { aa: 0, ih: 0, ou: 0, ee: 0, oh: 0 },
    waitingForHub: true, faces: {},
  });
  runtime.updateMouth(150);
  assert.ok(runtime.faces.aa > 0.4);
  assert.deepEqual(Object.keys(runtime.faces).filter((name) => name !== 'aa' && runtime.faces[name]), []);
});

test('moods are bounded expression weights, with an empty neutral target', () => {
  assert.deepEqual(Object.keys(MOOD_TABLE), ['neutral', 'curious', 'amused', 'puzzled', 'thinking', 'pleased', 'sad', 'angry', 'apologetic', 'alert', 'sleepy', 'relaxed', 'surprised', 'skeptical']);
  assert.deepEqual(MOOD_TABLE.neutral, {});
  for (const mood of Object.values(MOOD_TABLE)) assert.ok(Object.values(mood).every((value) => value >= 0 && value <= 1));
});

test('audio energy distinguishes silence from a speech beat', () => {
  assert.equal(audioEnergy(new Uint8Array(32).fill(128)), 0);
  assert.ok(audioEnergy(Uint8Array.from({ length: 32 }, (_, index) => index % 2 ? 180 : 76)) > 0.35);
});

test('named clip gestures play during a pending hub wait', () => {
  const played = [];
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    waitingForHub: true,
    clips: new Map([['wave', {}]]), clipGesture: null, pendingGesture: null, poseName: 'stand',
    playClip: (name) => played.push(name),
  });
  assert.equal(runtime.gesture('wave'), true);
  assert.deepEqual(played, ['wave']);
  assert.equal(runtime.clipGesture, 'wave');
});

test('a gesture plays one of its numbered variants, and a mood with a body clip plays it once while standing', () => {
  const played = [];
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    clips: new Map(['wave', 'wave-2', 'wave-3', 'waved', 'sad', 'idle'].map((name) => [name, {}])), clipGesture: null, pendingGesture: null, poseName: 'stand', moodName: null,
    playClip: (name, fallback) => played.push([name, fallback]),
  });
  const random = Math.random;
  try {
    for (const draw of [0, 0.5, 0.99]) {
      Math.random = () => draw;
      runtime.clipGesture = null;
      runtime.gesture('wave');
    }
    assert.deepEqual(played.map(([name]) => name), ['wave', 'wave-2', 'wave-3']);
    played.length = 0;
    runtime.clipGesture = null;
    runtime.mood('sad');
    runtime.mood('sad');
    assert.deepEqual(played, [['sad', 'idle']]);
    assert.equal(runtime.clipGesture, 'sad');
    runtime.clipGesture = null;
    runtime.mood('pleased');
    runtime.poseName = 'sit';
    runtime.mood('sad');
    assert.deepEqual(played, [['sad', 'idle']], 'a mood without a clip, or a seated puppet, plays no body clip');
  } finally { Math.random = random; }
});

test("an idle switch sometimes shows one of the avatar's own expressions in place of the mood", () => {
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    moodName: 'pleased', figure: { faces: ['happy', 'smug'], own: ['smug'] }, faces: { happy: 0, smug: 0 }, clips: new Map([['idle', {}], ['idle-2', {}]]), poseName: 'stand',
    playClip: () => {},
  });
  const random = Math.random;
  try {
    Math.random = () => 0;
    runtime.playIdle(1000);
  } finally { Math.random = random; }
  settled(runtime, 1000);
  assert.ok(runtime.faces.smug > 0.95 && runtime.faces.happy < 0.05, JSON.stringify(runtime.faces));
  settled(runtime, 1000 + 60000);
  assert.ok(runtime.faces.smug < 0.05 && runtime.faces.happy > 0.7, JSON.stringify(runtime.faces));
});

test('a standing gesture requested while seated stands first and then plays', () => {
  const clip = (name, height) => new THREE.AnimationClip(name, 1, [new THREE.NumberKeyframeTrack('.position[y]', [0], [height])]);
  const played = [];
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    waitingForHub: false,
    clips: new Map([['idle', clip('idle', 1)], ['sit-idle', clip('sit-idle', 0.5)], ['stand', clip('stand', 0.5)], ['clap', clip('clap', 0.95)]]),
    clipGesture: null,
    pendingGesture: null,
    poseName: 'sit',
    playClip(name, fallback) { played.push(name); this.clipAction = { isRunning: () => false }; this.clipFallback = fallback; },
    idleClip: null,
  });
  assert.equal(runtime.gesture('clap'), true);
  assert.deepEqual(played, ['stand']);
  assert.equal(runtime.poseName, 'stand');
  runtime.updatePose(1000);
  assert.deepEqual(played, ['stand', 'clap']);
  assert.equal(runtime.clipGesture, 'clap');
});

test('idle variants use random dwell and never repeat consecutively', () => {
  const played = [];
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    clips: new Map(['idle', 'idle-2', 'idle-3'].map((name) => [name, {}])),
    poseName: 'stand',
    idleClip: 'idle',
    playClip: (name) => played.push(name),
  });
  const random = Math.random;
  Math.random = () => 0;
  try {
    runtime.playIdle(1000);
    const firstDeadline = runtime.nextIdleAt;
    runtime.playIdle(firstDeadline);
  } finally {
    Math.random = random;
  }
  assert.deepEqual(played, ['idle-2', 'idle']);
  assert.equal(runtime.nextIdleAt, 15000);
});

test("sit and stand transitions keep the head's velocity bounded", () => {
  const model = new THREE.Group();
  const hips = new THREE.Bone();
  const head = new THREE.Bone();
  head.position.y = 1;
  hips.add(head);
  model.add(hips);
  const clip = (name, times, angles) => new THREE.AnimationClip(name, times.at(-1), [
    new THREE.QuaternionKeyframeTrack(`${hips.uuid}.quaternion`, times, angles.flatMap((angle) => new THREE.Quaternion().setFromEuler(new THREE.Euler(angle, 0, 0)).toArray())),
    new THREE.VectorKeyframeTrack(`${hips.uuid}.position`, times, times.flatMap(() => [0, 1, 0])),
  ]);
  const clips = new Map([
    ['idle', clip('idle', [0, 0.35, 1], [0.12, 0.04, 0.12])],
    ['sit-idle', clip('sit-idle', [0, 0.6, 1], [1.42, 1.32, 1.42])],
    ['sit', clip('sit', [0, 0.5, 0.8], [0, 1.3, 1.3])],
    ['stand', clip('stand', [0, 0.5, 0.8], [1.3, 0, 0])],
  ]);
  for (const [name, clip] of clips) {
    clip.userData.action = name;
    clip.userData.poseTracks = clip.tracks.map((track) => ({ name: track.name, valueSize: track.getValueSize(), interpolant: track.createInterpolant() }));
  }
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    rig: model,
    mixer: new THREE.AnimationMixer(model),
    clips,
    clipAction: null,
    clipFallback: null,
    clipGesture: null,
    poseName: 'stand',
    idleClip: 'idle',
    nextIdleAt: Infinity,
    handovers: new Map(),
  });
  runtime.prepareHandovers();
  const headPosition = new THREE.Vector3();
  const previousHead = new THREE.Vector3();
  const handoverVelocities = [];
  runtime.playClip('idle', 'idle');
  for (let frame = 0; frame < 15; frame++) runtime.mixer.update(1 / 60);
  head.getWorldPosition(previousHead);
  for (const pose of ['sit', 'stand']) {
    runtime.pose(pose);
    for (let frame = 0; frame < 60; frame++) {
      runtime.mixer.update(1 / 60);
      runtime.updatePose(frame * 1000 / 60);
      head.getWorldPosition(headPosition);
      if (frame >= 30) handoverVelocities.push(headPosition.distanceTo(previousHead) * 60);
      previousHead.copy(headPosition);
    }
  }
  assert.ok(Math.max(...handoverVelocities) < 0.3, `peak head velocity ${Math.max(...handoverVelocities)}`);
  assert.ok(runtime.handovers.get('sit:sit-idle').offset > 0.3, JSON.stringify(runtime.handovers.get('sit:sit-idle')));
  assert.ok(runtime.handovers.get('stand:idle').offset > 0.3, JSON.stringify(runtime.handovers.get('stand:idle')));
  assert.ok(runtime.handovers.get('sit:sit-idle').duration > 1.5);
  assert.ok(runtime.handovers.get('stand:idle').duration > runtime.handovers.get('sit:sit-idle').duration);
});

test('a motion binds to the bones a figure stands on, its hips scaled to their height', () => {
  const motion = { name: 'Idle', duration: 1, hipsHeight: 100, tracks: [
    { name: 'hips.quaternion', times: [0, 1], values: [0.1, 0.2, 0.3, 0.9, 0, 0, 0, 1] },
    { name: 'hips.position', times: [0], values: [10, 100, 20] },
    { name: 'leftToes.quaternion', times: [0], values: [0, 0, 0, 1] },
  ] };
  const rig = rigOf({ bones: ['hips'], standing: [[0, 0, 0, 1]], hips: [0.5, 0.9, 0.25] });
  const clip = animationClip(motion, rig);
  assert.deepEqual(clip.tracks.map((track) => track.name), ['hips.quaternion', 'hips.position']);
  assert.deepEqual(Array.from(clip.tracks[0].values), [0.1, 0.2, 0.3, 0.9, 0, 0, 0, 1].map(Math.fround));
  assert.deepEqual(Array.from(clip.tracks[1].values), [10 * 0.009, 0.9, 20 * 0.009].map(Math.fround));
  assert.equal(clip.userData.poseTracks[0].valueSize, 4);
  assert.throws(() => animationClip({ ...motion, tracks: [...motion.tracks, { name: 'rightHand.position', times: [0], values: [1, 2, 3] }] }, rig), /invalid motion track/);
  assert.throws(() => animationClip({ ...motion, hipsHeight: 0 }, rig), /no source hips height/);
});

test('every loaded puppet shows its first clip at full weight on its first frame, and telemetry records only changed weights and hip height', () => {
  const events = [];
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    mixer: new THREE.AnimationMixer(new THREE.Group()),
    handovers: new Map([['idle:sit', { offset: 0, duration: 0.36 }]]),
    onAnimation: (state) => events.push(state),
  });
  const showPuppet = (height) => {
    const scene = new THREE.Group();
    const hips = new THREE.Bone();
    scene.position.y = height;
    scene.add(hips);
    const clip = (name, y) => {
      const value = new THREE.AnimationClip(name, 1, [new THREE.NumberKeyframeTrack(`${hips.uuid}.position[y]`, [0], [y])]);
      value.userData.action = name;
      return [name, value];
    };
    Object.assign(runtime, { rig: scene, figure: { hipsHeight: () => hips.getWorldPosition(new THREE.Vector3()).y }, clips: new Map([clip('idle', 1), clip('sit', 0)]) });
    runtime.playClip('idle', 'idle');
    runtime.mixer.update(1 / 60);
    runtime.recordAnimation();
  };
  showPuppet(2);
  assert.deepEqual(events[0], { clips: [{ name: 'idle', weight: 1 }], hip_height: 3 });
  for (let frame = 0; frame < 60; frame++) {
    runtime.mixer.update(1 / 60);
    runtime.recordAnimation();
  }
  assert.equal(events.length, 1);
  runtime.playClip('sit', 'sit');
  runtime.mixer.update(0.18);
  runtime.recordAnimation();
  assert.deepEqual(events[1], { clips: [{ name: 'idle', weight: 0.5 }, { name: 'sit', weight: 0.5 }], hip_height: 2.5 });
  runtime.mixer.update(0.2);
  runtime.playClip('sit', 'sit');
  runtime.mixer.update(1 / 60);
  runtime.recordAnimation();
  assert.deepEqual(events[2], { clips: [{ name: 'sit', weight: 1 }], hip_height: 2 }, 'replaying the only visible clip must not blend in the rest pose');
  showPuppet(4);
  assert.deepEqual(events[3], { clips: [{ name: 'idle', weight: 1 }], hip_height: 5 });
});

test('expired idle dwell cannot interrupt a clip gesture or retain its gesture marker', () => {
  const scene = new THREE.Group();
  const clip = (name) => new THREE.AnimationClip(name, 1, [new THREE.NumberKeyframeTrack('.position[y]', [0], [1])]);
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    rig: scene, mixer: new THREE.AnimationMixer(scene),
    clips: new Map(['idle', 'idle-2', 'nod'].map((name) => [name, clip(name)])),
    poseName: 'stand', idleClip: 'idle', nextIdleAt: 0,
  });
  runtime.playClip('idle', 'idle');
  runtime.mixer.update(0.2);
  runtime.gesture('nod');
  runtime.mixer.update(0.2);
  runtime.updatePose(1000);
  assert.equal(runtime.clipAction.getClip().name, 'nod', 'expired idle dwell must not replace a running nod');
  assert.equal(runtime.clipGesture, 'nod');
  runtime.mixer.update(1);
  runtime.updatePose(2000);
  assert.equal(runtime.clipGesture, null, 'completed nod must release its gesture marker');
  assert.equal(runtime.clipAction.getClip().name, 'idle-2');
  runtime.nextIdleAt = 2000;
  runtime.updatePose(2001);
  assert.equal(runtime.clipAction.getClip().name, 'idle', 'actual idle clips must still rotate');
});

test('interrupting a long seated fade removes every seated contribution by the new fade deadline', () => {
  const scene = new THREE.Group();
  scene.position.y = 1;
  const clip = (name, height) => {
    const value = new THREE.AnimationClip(name, 1, [new THREE.NumberKeyframeTrack('.position[y]', [0], [height])]);
    value.userData.action = name;
    return value;
  };
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    rig: scene, mixer: new THREE.AnimationMixer(scene),
    clips: new Map([['sit', clip('sit', 0.5)], ['sit-idle', clip('sit-idle', 0.5)], ['stand', clip('stand', 1)]]),
    handovers: new Map([['sit:sit-idle', { duration: 2, offset: 0 }]]), poseName: 'sit',
  });
  runtime.playClip('sit', 'sit');
  runtime.mixer.update(0.3);
  const seated = runtime.clipAction;
  runtime.playClip('sit-idle', 'sit-idle');
  runtime.mixer.update(0.1);
  const seatedIdle = runtime.clipAction;
  const before = [seated.getEffectiveWeight(), seatedIdle.getEffectiveWeight()];
  runtime.pose('listen');
  runtime.mixer.update(0.001);
  const interruptedWeight = seatedIdle.getEffectiveWeight();
  runtime.mixer.update(0.2);
  assert.equal(seated.getEffectiveWeight(), 0, 'older seated action must finish fading at the new deadline');
  assert.equal(seatedIdle.getEffectiveWeight(), 0);
  assert.ok(interruptedWeight <= before[1], 'interrupting a fade must not increase an outgoing action weight');
  assert.equal(runtime.poseName, 'listen');
  assert.ok(Math.abs(scene.position.y - 1) < 1e-6, 'rendered height must contain no remaining seated contribution');
  runtime.pose('sit');
  runtime.mixer.update(0.2);
  assert.equal(runtime.clipAction.getEffectiveWeight(), 1, 'reused actions must recover full weight');
  assert.ok(Math.abs(scene.position.y - 0.5) < 1e-6);
});

test('a posture already held never replays or restarts a clip, so the hips hold their idle', async () => {
  const model = new THREE.Group();
  const hips = new THREE.Bone();
  hips.position.y = 1.6;
  model.add(hips);
  const clip = (name, times, heights) => {
    const value = new THREE.AnimationClip(name, times.at(-1), [new THREE.VectorKeyframeTrack(`${hips.uuid}.position`, times, heights.flatMap((height) => [0, height, 0]))]);
    value.userData.action = name;
    return [name, value];
  };
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    rig: model, mixer: new THREE.AnimationMixer(model), handovers: new Map(), poseName: 'sit',
    clips: new Map([clip('idle', [0, 1], [1.4, 1.4]), clip('sit-idle', [0, 1], [0.75, 0.75]), clip('sit', [0, 0.5, 0.8], [1.4, 0.75, 0.75]), clip('stand', [0, 0.5, 0.8], [0.75, 1.4, 1.4])]),
  });
  const hipHeights = (seconds) => Array.from({ length: seconds * 60 }, (_, frame) => {
    runtime.mixer.update(1 / 60);
    runtime.updatePose(frame * 1000 / 60);
    return hips.position.y;
  });
  runtime.playClip('idle', 'idle');
  await runtime.loadClips([]);
  assert.equal(runtime.clipAction.getClip().name, 'sit', 'a seated puppet sits down from the standing idle it loads in');
  hipHeights(3);
  runtime.pose('stand');
  hipHeights(3);
  for (const [request, repeat] of [['stand', () => runtime.pose('stand')], ['listen', () => runtime.pose('listen')], ['clip reload', () => runtime.loadClips([])]]) {
    repeat();
    assert.ok(hipHeights(2).every((height) => Math.abs(height - 1.4) < 0.01), `${request} while standing must hold the standing idle`);
  }
  runtime.pose('sit');
  hipHeights(3);
  runtime.pose('sit');
  assert.ok(hipHeights(2).every((height) => Math.abs(height - 0.75) < 0.01), 'sit while seated must hold the seated idle');
});

test('asleep holds the eyes shut and waking reopens them', () => {
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    moodName: null, sleeping: false, nextBlink: Infinity, blinkStart: 0,
    mouthValues: { aa: 0, ih: 0, ou: 0, ee: 0, oh: 0 }, audio: null,
    figure: { faces: [], own: [] }, faces: {},
    gazeMode: 'camera', nextSaccade: Infinity, gazePoint: new THREE.Vector3(), gazeDestination: new THREE.Vector3(), saccade: new THREE.Vector3(),
    clips: new Map(), poseName: 'sit',
  });
  runtime.asleep(true);
  for (const now of [1000, 9000]) {
    runtime.nextBlink = now - 1;
    runtime.updateFace(now);
    assert.equal(runtime.faces.blink, 1);
  }
  assert.equal(runtime.moodName, 'sleepy');
  runtime.asleep(false);
  runtime.nextBlink = Infinity;
  runtime.updateFace(1000);
  assert.equal(runtime.faces.blink, 0);
  assert.equal(runtime.moodName, null);
});

for (const name of ['surprised', 'Surprised', 'SURPRISED']) test(`mood actions reach ${name} and neutral clears weights`, () => {
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), { moodName: null, clips: new Map(), figure: { faces: [name, 'angry'], own: [] }, faces: { [name]: 0, angry: 0 } });
  runtime.mood('surprised');
  settled(runtime);
  assert.ok(runtime.faces[name] > 0.89, `${name} must move the face`);
  runtime.mood('angry');
  settled(runtime);
  assert.ok(runtime.faces.angry > 0.77);
  runtime.mood('neutral');
  settled(runtime);
  assert.ok(Object.values(runtime.faces).every((value) => value < 1e-6));
  assert.throws(() => runtime.mood('unknown'), /unknown mood/);
});

function gestureRuntime() {
  const clips = new Map(['idle', 'idle-2', 'sit-idle', 'sit', 'stand', 'wave', 'nod'].map((name) => {
    const clip = new THREE.AnimationClip(name, 1, [new THREE.VectorKeyframeTrack('.position', [0, 1], [0, 0, 0, 0, 0, 0])]);
    clip.userData.action = name;
    return [name, clip];
  }));
  return Object.assign(Object.create(PuppetRuntime.prototype), {
    rig: new THREE.Group(), clips, mixer: new THREE.AnimationMixer(new THREE.Group()),
    module: async () => null, picture: { dress() {}, draw() {}, finish() {} },
    handovers: new Map(), poseName: 'stand', idleClip: null,
    mouthValues: { aa: 0, ih: 0, ou: 0, ee: 0, oh: 0 }, gazePoint: new THREE.Vector3(),
    nextIdleAt: Infinity, clipGesture: null, pendingGesture: null,
  });
}

function advanceGesture(runtime, seconds) {
  for (let frame = 0; frame < seconds * 60; frame++) {
    runtime.mixer.update(1 / 60);
    runtime.updatePose(runtime.mixer.time * 1000);
  }
}

test('a hub wait plays the thinking clip once as it begins, never over a running gesture', () => {
  const runtime = gestureRuntime();
  runtime.clips.set('think', runtime.clips.get('nod'));
  runtime.gazeDestination = new THREE.Vector3();
  const fired = [];
  runtime.playClip = (name) => fired.push(name);
  runtime.waiting(true);
  runtime.waiting(true);
  assert.deepEqual(fired, ['think']);
  runtime.waiting(false);
  runtime.clipGesture = 'wave';
  runtime.waiting(true);
  assert.deepEqual(fired, ['think']);
});

test('the paintOff pose cancels a queued standing gesture before the stand completes', () => {
  for (const cancel of [false, true]) {
    const runtime = gestureRuntime();
    runtime.poseName = 'sit';
    runtime.playIdle(0);
    const fired = [];
    const playClip = runtime.playClip.bind(runtime);
    runtime.playClip = (name, fallback) => { fired.push(name); playClip(name, fallback); };
    runtime.gesture('wave');
    assert.equal(runtime.clipAction.getClip().name, 'stand');
    advanceGesture(runtime, 0.2);
    if (cancel) runtime.pose('sit');
    advanceGesture(runtime, 3);
    assert.equal(fired.includes('wave'), !cancel);
    assert.equal(runtime.pendingGesture, null);
    assert.equal(runtime.poseName, cancel ? 'sit' : 'stand');
  }
});

test('model reload drops clip and queued gestures and resumes idle rotation', async (t) => {
  const runtime = gestureRuntime();
  const replacement = gestureRuntime();
  t.mock.method(Figure, 'load', async () => ({ bones: [], standing: [], hips: null, faces: [], own: [], row: () => [], step() {}, menu: () => null, kept: () => 'null' }));
  for (const queued of [false, true]) {
    runtime.poseName = queued ? 'sit' : 'stand';
    runtime.playIdle(0);
    runtime.gesture(queued ? 'wave' : 'nod');
    advanceGesture(runtime, 0.2);
    assert.ok(queued ? runtime.pendingGesture : runtime.clipGesture);
    await runtime.load(new Uint8Array());
    runtime.clips = new Map(replacement.clips);
    await runtime.loadClips([]);
    const fired = [];
    const playClip = runtime.playClip.bind(runtime);
    runtime.playClip = (name, fallback) => { fired.push(name); playClip(name, fallback); };
    advanceGesture(runtime, 3);
    assert.equal(runtime.clipGesture, null);
    assert.equal(runtime.pendingGesture, null);
    assert.ok(!fired.includes('nod') && !fired.includes('wave'));
    const idle = runtime.clipAction.getClip().name;
    runtime.updatePose(runtime.nextIdleAt + 1);
    assert.notEqual(runtime.clipAction.getClip().name, idle);
    assert.ok(Number.isFinite(runtime.nextIdleAt));
  }
});

test('a replaced puppet leaves no actions or bindings in the shared mixer', () => {
  const root = new THREE.Group();
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    mixer: new THREE.AnimationMixer(root), clips: new Map(), handovers: new Map(),
  });
  const track = (name) => new THREE.AnimationClip(name, 1, [new THREE.VectorKeyframeTrack('.position', [0, 1], [0, 0, 0, 0, 1, 0])]);
  runtime.mixer.clipAction(track('base')).play();
  for (let puppet = 0; puppet < 4; puppet++) {
    runtime.unrig();
    runtime.rig = new THREE.Group();
    runtime.clips = new Map(['idle', 'wave'].map((name) => {
      const clip = track(name);
      clip.userData.action = name;
      return [name, clip];
    }));
    runtime.clipAction = null;
    runtime.playClip('idle', 'idle');
    runtime.mixer.update(0.1);
    runtime.playClip('wave', 'idle');
    runtime.mixer.update(0.1);
  }
  assert.equal(runtime.mixer.stats.actions.inUse, 3);
  assert.equal(runtime.mixer.stats.bindings.inUse, 2);
  assert.equal(runtime.mixer.stats.controlInterpolants.inUse, 2);
});

test('each animation event reports the weights its frame rendered across a gesture handover', () => {
  const scene = new THREE.Group();
  const hips = new THREE.Bone();
  scene.add(hips);
  const clip = (name, y) => {
    const value = new THREE.AnimationClip(name, 0.3, [new THREE.NumberKeyframeTrack(`${hips.uuid}.position[y]`, [0], [y])]);
    value.userData.action = name;
    return [name, value];
  };
  const events = [];
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    rig: scene, figure: { hipsHeight: () => hips.position.y },
    mixer: new THREE.AnimationMixer(scene),
    clips: new Map([clip('idle', 1), clip('nod', 0)]),
    poseName: 'stand', idleClip: 'idle', nextIdleAt: Infinity,
    clock: { getDelta: () => 1 / 60 },
    show() {}, updateFace() {},
    onAnimation: (state) => events.push(state),
  });
  runtime.playClip('idle', 'idle');
  runtime.gesture('nod');
  for (let step = 0; step < 90; step++) runtime.animate(step * 1000 / 60);
  assert.equal(runtime.clipAction.getClip().name, 'idle', 'the nod must have handed over to idle');
  assert.ok(events.length > 10);
  for (const { clips, hip_height } of events) {
    const total = clips.reduce((sum, { weight }) => sum + weight, 0);
    const idle = clips.find(({ name }) => name === 'idle')?.weight ?? 0;
    assert.ok(Math.abs(total - 1) < 1e-3, `weights ${JSON.stringify(clips)} must sum to the rendered blend`);
    assert.ok(Math.abs(hip_height - idle) < 1e-3, `reported ${JSON.stringify(clips)} but rendered hip height ${hip_height}`);
  }
});

test('the puppet draws at most 60 frames a second, and 15 while it rests asleep in an idle', () => {
  const idle = new THREE.AnimationClip('sit-idle', 1, []);
  const sit = new THREE.AnimationClip('sit', 1, []);
  let draws = 0;
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    sleeping: false, acts: [], drawn: -Infinity, clips: new Map([['sit', sit], ['sit-idle', idle]]), idleClip: 'sit-idle',
    clipAction: { getClip: () => idle },
    animate() { draws++; },
  });
  const frame = globalThis.requestAnimationFrame;
  globalThis.requestAnimationFrame = () => 1;
  let time = 0;
  const second = (hz) => {
    for (let step = 0; step < hz; step++) runtime.tick(time += 1000 / hz);
    draws = 0;
    for (let step = 0; step < hz; step++) runtime.tick(time += 1000 / hz);
    return draws;
  };
  try {
    for (const hz of [60, 90, 120, 144]) assert.equal(second(hz), 60, `${hz} Hz awake`);
    runtime.sleeping = true;
    assert.equal(second(120), 15, 'asleep in its idle');
    runtime.clipAction = { getClip: () => sit };
    assert.equal(second(120), 60, 'asleep while sitting down');
    runtime.clipAction = { getClip: () => idle };
    second(120);
    runtime.sleeping = false;
    draws = 0;
    runtime.tick(time += 1000 / 60);
    assert.equal(draws, 1, 'waking draws on the next display frame');
  } finally { globalThis.requestAnimationFrame = frame; }
});
