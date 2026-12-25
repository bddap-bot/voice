import assert from 'node:assert/strict';
import test from 'node:test';
import { bytes } from '../docs/own-core.js';
import { LivePlayback } from '../docs/live-playback.js';

async function worklet() {
  let Processor;
  const events = [];
  globalThis.sampleRate = 24000;
  globalThis.AudioWorkletProcessor = class {
    port = { postMessage: (data) => events.push(data) };
  };
  globalThis.registerProcessor = (_, processor) => { Processor = processor; };
  await import(`../docs/playback-worklet.js?${Math.random()}`);
  const processor = new Processor({ processorOptions: { core: bytes } });
  return {
    events,
    send: (data) => processor.port.onmessage({ data }),
    render(length = 4) {
      const output = new Float32Array(length);
      processor.process([], [[output]]);
      return [...output].map((sample) => sample * 32768);
    },
  };
}

test('speech plays every sample including silence without a gap, and what has played is reported as it empties and every 20 ms', async () => {
  const { events, send, render } = await worklet();
  const pcm = [-32768, 1, 0, 32767, 0, 0, 0, 0, 128, -512];
  assert.deepEqual(render(), [0, 0, 0, 0]);
  send({ clears: 3 });
  send({ samples: Float32Array.from(pcm.slice(0, 3), (sample) => sample / 32768) });
  send({ samples: Float32Array.from(pcm.slice(3), (sample) => sample / 32768) });
  assert.deepEqual([...render(), ...render(), ...render()], [...pcm, 0, 0]);
  render();
  assert.deepEqual(events, [{ played: { clears: 3, count: 10 } }]);
  send({ samples: new Float32Array(1000).fill(0.5) });
  render(479);
  render(1);
  assert.deepEqual(events.slice(1), [{ played: { clears: 3, count: 490 } }]);
  send({ clears: 4 });
  assert.deepEqual(render(), [0, 0, 0, 0]);
  assert.equal(events.length, 2);
});

test('speech at the microphone pauses playback until it is cleared or the pause runs out', async () => {
  const { events, send, render } = await worklet();
  send({ samples: new Float32Array(96000).fill(0.5) });
  render(480);
  send({ pause: 0.0001 });
  assert.equal(events.some(({ paused }) => paused), false, 'an echo');
  send({ pause: 1 });
  assert.deepEqual(events.at(-1), { paused: true });
  assert.ok(render(480).every((sample) => sample === 0));
  render(48000);
  assert.deepEqual(events.at(-1), { paused: false });
  assert.ok(render().every((sample) => sample === 16384));
});

test('quiet is reported once the silence asked for has played', async () => {
  const { events, send, render } = await worklet();
  send({ quiet: 10 });
  send({ samples: new Float32Array(240).fill(0.5) });
  render(240);
  render(239);
  assert.equal(events.some(({ quiet }) => quiet), false);
  render(1);
  render(480);
  assert.equal(events.filter(({ quiet }) => quiet).length, 1);
});

test('closing playback releases quiet waiters', async () => {
  const playback = new LivePlayback(assert.fail);
  await playback.quiet(2000);
  playback.node = { port: { postMessage() {} }, disconnect() {} };
  const quiet = playback.quiet(2000);
  await playback.close();
  await quiet;
  assert.equal(playback.quietWaiters.length, 0);
  await playback.quiet(2000);
  assert.equal(playback.quietWaiters.length, 0);
});
