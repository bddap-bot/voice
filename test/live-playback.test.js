import assert from 'node:assert/strict';
import test from 'node:test';
import { PlaybackBuffer } from '../docs/playback-buffer.js';
import { LivePlayback } from '../docs/live-playback.js';

const play = (buffer, samples, output) => { buffer.queue(samples); buffer.process(output); };

test('speech preserves every sample including silence and ignores generated audio', async () => {
  let Processor;
  globalThis.sampleRate = 22050;
  globalThis.AudioWorkletProcessor = class {
    port = { postMessage: data => events.push(data) };
  };
  globalThis.registerProcessor = (_, processor) => { Processor = processor; };
  await import('../docs/playback-worklet.js');
  const events = [];
  const processor = new Processor();
  const send = data => processor.port.onmessage({ data });
  const render = () => {
    const output = new Float32Array(4);
    processor.process([], [[output]]);
    return [...output].map(sample => sample * 32768);
  };
  assert.deepEqual(render(), [0, 0, 0, 0]);
  const pcm = [-32768, 1, 0, 32767, 0, 0, 0, 0, 128, -512];
  const speech = (samples, words) => send({ type: 'speech', stamp: 'a', samples: Float32Array.from(samples, sample => sample / 32768), words });
  speech(pcm.slice(0, 3), [{ word: 'Only', at: 0 }]);
  speech(pcm.slice(3), [{ word: 'this.', at: 5 / 22050 }]);
  send({ type: 'finish', stamp: 'a' });
  const first = [...render(), ...render()];
  assert.deepEqual(events, [{ stamp: 'a', word: 'Only' }]);
  assert.deepEqual([...first, ...render()], [...pcm, 0, 0], 'phrases join without a gap');
  assert.deepEqual(events.slice(1), [{ stamp: 'a', word: 'this.' }, { stamp: 'a', done: true }]);
  assert.deepEqual(render(), [0, 0, 0, 0]);
  events.length = 0;
  speech([1, 2, 3, 4], []);
  for (let block = 0; block < 3; block++) render();
  speech([5], []);
  assert.deepEqual(events, [{ stamp: 'a', dry: Math.round(8000 / 22050) }], 'a reply that runs dry says for how long');
});

test('quiet waits for the queue to drain and a run of silence', async () => {
  const buffer = new PlaybackBuffer();
  const output = new Float32Array(4);
  play(buffer, [0.5, 0.5, 0.5, 0.5], output);
  assert.equal(buffer.quiet(4), false);
  buffer.process(output);
  assert.equal(buffer.quiet(4), true);
  buffer.queue([0, 0, 0, 0, 1]);
  buffer.process(output);
  assert.equal(buffer.quiet(4), false);
  await new LivePlayback(assert.fail).quiet();
});

test('closing playback releases quiet waiters so delayed replies can be discarded', async () => {
  const playback = new LivePlayback(assert.fail);
  playback.node = { port: { postMessage() {} }, disconnect() {} };
  const quiet = playback.quiet();
  await playback.close();
  await quiet;
  assert.equal(playback.quietWaiters.length, 0);
  await playback.quiet();
  assert.equal(playback.quietWaiters.length, 0);
});

test('a pause stops speech now playing, keeps what arrives and plays it on from where it stopped, unless a clear discards it', () => {
  const buffer = new PlaybackBuffer({ recent: 2, window: 1, pause: 4, floor: 1 });
  const output = new Float32Array(2);
  assert.equal(buffer.pause(1), false, 'nothing plays, so nothing is paused');
  play(buffer, [0.5, 0.5], output);
  assert.equal(buffer.pause(0.4), false, 'speech quieter than what plays is its echo');
  assert.equal(buffer.pause(0.6), true);
  assert.equal(buffer.pause(1), false, 'a running pause is not extended');
  play(buffer, [0.3, 0.4], output);
  assert.deepEqual([...output], [0, 0]);
  play(buffer, [0.5, 0.6], output);
  assert.deepEqual([...output], [0, 0]);
  play(buffer, [0.7, 0.8], output);
  assert.deepEqual([...output].map((value) => +value.toFixed(1)), [0.3, 0.4]);
  assert.equal(buffer.pause(1), true);
  buffer.clear();
  play(buffer, [0.9, 0.9], output);
  assert.deepEqual([...output].map((value) => +value.toFixed(1)), [0.9, 0.9]);
  play(buffer, [0, 0], output);
  play(buffer, [0, 0], output);
  assert.equal(buffer.pause(1), false, 'speech further back than the recent window is not talked over');
  play(buffer, [0.2, 0], output);
  assert.equal(buffer.pause(1), true, 'speech within it is');
});

test('speech queued to play is talked over before it sounds', () => {
  const buffer = new PlaybackBuffer({ recent: 2, window: 1, pause: 4, floor: 1 });
  const output = new Float32Array(2);
  play(buffer, [0, 0], output);
  play(buffer, [0, 0], output);
  assert.equal(buffer.pause(1), false);
  buffer.queue([0.5, 0.5]);
  assert.equal(buffer.pause(1), true);
});

test('the echo floor is the level of what played, against the level of the speech', () => {
  const buffer = new PlaybackBuffer({ recent: 8, window: 0.01, pause: 4, floor: 0.5 });
  const output = new Float32Array(2);
  play(buffer, [0.4, 0.4], output);
  assert.equal(buffer.pause(0.19), false);
  assert.equal(buffer.pause(0.21), true);
});

test('the loudest of what recently played, not its latest, sets the echo floor', () => {
  const buffer = new PlaybackBuffer({ recent: 8, window: 1, pause: 4, floor: 1 });
  const output = new Float32Array(2);
  play(buffer, [0.8, 0.8], output);
  play(buffer, [0.1, 0.1], output);
  assert.equal(buffer.pause(0.5), false);
  assert.equal(buffer.pause(0.8), true);
});
