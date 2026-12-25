import assert from 'node:assert/strict';
import test from 'node:test';
import { PuppetRuntime, audioEnergy, loudnessViseme, transcriptVisemes } from '../src/puppet.js';

function waveform(amplitude) {
  return Uint8Array.from({ length: 256 }, (_, index) => 128 + Math.round(Math.sin(index / 3) * amplitude));
}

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
  });
  runtime.updateMouth(150);
  assert.ok(runtime.mouthValues.aa > 0.4);
  assert.deepEqual(Object.keys(runtime.mouthValues).filter((name) => name !== 'aa' && runtime.mouthValues[name]), []);
});

test('audio energy distinguishes silence from a speech beat', () => {
  assert.equal(audioEnergy(new Uint8Array(32).fill(128)), 0);
  assert.ok(audioEnergy(Uint8Array.from({ length: 32 }, (_, index) => index % 2 ? 180 : 76)) > 0.35);
});

test('the puppet draws at most 60 frames a second, and 15 while it rests asleep in an idle', () => {
  let looping = true;
  let draws = 0;
  const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
    sleeping: false, acts: [], drawn: -Infinity, figure: { looping: () => looping },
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
    looping = false;
    assert.equal(second(120), 60, 'asleep while sitting down');
    looping = true;
    second(120);
    runtime.sleeping = false;
    draws = 0;
    runtime.tick(time += 1000 / 60);
    assert.equal(draws, 1, 'waking draws on the next display frame');
  } finally { globalThis.requestAnimationFrame = frame; }
});
