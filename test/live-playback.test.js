import assert from 'node:assert/strict';
import test from 'node:test';
import { bytes } from '../docs/own-core.js';
import { LivePlayback } from '../docs/live-playback.js';

async function worklet() {
  let Processor;
  const events = [];
  globalThis.sampleRate = 48000;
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
  const played = () => events.flatMap(({ played }) => played ?? []);
  const pcm = [-32768, 1, 0, 32767, 0, 0, 0, 0, 128, -512];
  assert.deepEqual(render(), [0, 0, 0, 0]);
  send({ clears: 3 });
  send({ samples: Float32Array.from(pcm.slice(0, 3), (sample) => sample / 32768) });
  send({ samples: Float32Array.from(pcm.slice(3), (sample) => sample / 32768) });
  assert.deepEqual([...render(), ...render(), ...render()], [...pcm, 0, 0]);
  render();
  assert.deepEqual(played(), [{ clears: 3, count: 10 }]);
  send({ samples: new Float32Array(2000).fill(0.5) });
  render(959);
  render(1);
  assert.deepEqual(played().slice(1), [{ clears: 3, count: 970 }]);
  send({ clears: 4 });
  assert.deepEqual(render(), [0, 0, 0, 0]);
  assert.equal(played().length, 2);
});

test('speech at the microphone pauses playback until it is cleared or the pause runs out', async () => {
  const { events, send, render } = await worklet();
  const pauses = () => events.flatMap(({ paused }) => paused ?? []);
  send({ samples: new Float32Array(192000).fill(0.5) });
  render(960);
  send({ pause: 0.0001 });
  assert.deepEqual(pauses(), [], 'an echo');
  send({ pause: 1 });
  assert.deepEqual(pauses(), [true]);
  assert.ok(render(960).every((sample) => sample === 0));
  render(96000);
  assert.deepEqual(pauses(), [true, false]);
  assert.ok(render().every((sample) => sample === 16384));
});

test('quiet is reported once the silence asked for has played', async () => {
  const { events, send, render } = await worklet();
  send({ quiet: 10 });
  send({ samples: new Float32Array(480).fill(0.5) });
  render(480);
  render(479);
  assert.equal(events.some(({ quiet }) => quiet), false);
  render(1);
  render(960);
  assert.equal(events.filter(({ quiet }) => quiet).length, 1);
});

test('the mouth opens on speech as it plays, in the shape of a sound, and shuts after it', async () => {
  const { events, send, render } = await worklet();
  const mouths = () => events.splice(0).flatMap(({ mouth }) => mouth ?? []);
  render(9600);
  assert.deepEqual(mouths(), [], 'a mouth that keeps still is not reported');
  send({ samples: Float32Array.from({ length: 48000 }, (_, index) => 0.3 * (index * 150 / 48000 % 1 - 0.5)) });
  for (let quantum = 0; quantum < 200; quantum++) render(128);
  const open = mouths();
  assert.ok(open.at(-1).open > 0.1 && open.at(-1).viseme > 0, JSON.stringify(open.at(-1)));
  for (let quantum = 0; quantum < 400; quantum++) render(128);
  assert.deepEqual(mouths().at(-1), { open: 0, viseme: 0 });
  send({ samples: new Float32Array(48000).fill(0.5) });
  for (let quantum = 0; quantum < 20; quantum++) render(128);
  assert.ok(new Set(mouths().map(({ open }) => open)).size >= 10, 'each step of its opening is reported');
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

test('a mouth reaches the figure only while its audio runs, and closing playback leaves it shut', async (t) => {
  const context = { state: 'running', audioWorklet: { addModule: async () => {} }, createMediaStreamDestination: () => ({ stream: {} }), resume: async () => {}, close: async () => {} };
  const fakes = {
    AudioContext: function () { return context; },
    AudioWorkletNode: class { port = {}; connect() {} disconnect() {} },
    document: { addEventListener() {} },
    window: { addEventListener() {} },
  };
  for (const [name, fake] of Object.entries(fakes)) globalThis[name] = fake;
  t.after(() => { for (const name of Object.keys(fakes)) delete globalThis[name]; });
  const mouths = [];
  const playback = new LivePlayback(assert.fail, null, { onMouth: (mouth) => mouths.push(mouth) });
  await playback.attach();
  const [open, shut] = [{ open: 0.6, viseme: 10 }, { open: 0, viseme: 0 }];
  const report = () => playback.node.port.onmessage({ data: { mouth: open } });
  const turned = (state) => { context.state = state; context.onstatechange(); };
  report();
  turned('interrupted');
  report();
  turned('running');
  await playback.close();
  report();
  turned('closed');
  assert.deepEqual(mouths, [open, shut, shut, open, shut]);
});
