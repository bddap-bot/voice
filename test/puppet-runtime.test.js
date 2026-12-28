import assert from 'node:assert/strict';
import test from 'node:test';
import { PuppetRuntime } from '../src/puppet.js';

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
