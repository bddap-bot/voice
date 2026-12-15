import assert from 'node:assert/strict';
import test from 'node:test';
import { PlaybackBuffer } from '../docs/playback-buffer.js';
import { LivePlayback } from '../docs/live-playback.js';

test('audio plays in original order after its delay', () => {
  const buffer = new PlaybackBuffer(12, 2);
  const output = new Float32Array(4);
  buffer.process([1, 2, 3, 4], output);
  assert.deepEqual([...output], [1, 2, 0, 0]);
  buffer.process([5, 6, 7, 8], output);
  assert.deepEqual([...output], [3, 4, 5, 6]);
});

test('interruption discards old audio and overflow fails closed', () => {
  const buffer = new PlaybackBuffer(8, 2);
  const output = new Float32Array(4);
  buffer.process([1, 2, 3], output);
  assert.deepEqual([...output], [1, 0, 0, 0]);
  buffer.clear();
  buffer.process([7, 8, 9], output);
  assert.deepEqual([...output], [7, 0, 0, 0]);
  assert.throws(() => new PlaybackBuffer(4).process([1, 2, 3, 4, 5], output), /overflow/);
});

test('silence queued beyond the delay is skipped so speech keeps its latency', () => {
  const buffer = new PlaybackBuffer(24, 2);
  const output = new Float32Array(4);
  buffer.process(new Array(16).fill(0), output);
  assert.ok(buffer.size <= 6);
  buffer.process([1, 2, 3, 4], output);
  const spoken = [...output];
  buffer.process([0, 0, 0, 0], output);
  spoken.push(...output);
  assert.deepEqual(spoken.filter((value) => value !== 0), [1, 2, 3, 4]);
});

test('quiet waits for queued speech to play out and for a run of silence', async () => {
  const buffer = new PlaybackBuffer(64, 4);
  const output = new Float32Array(4);
  buffer.process([0.5, 0.5, 0.5, 0.5], output);
  assert.equal(buffer.quiet(4), false);
  buffer.process([0, 0, 0, 0], output);
  assert.deepEqual([...output], [0.5, 0.5, 0.5, 0.5]);
  assert.equal(buffer.quiet(4), true);
  assert.equal(buffer.quiet(8), false);
  buffer.process([0, 0, 0, 0], output);
  assert.equal(buffer.quiet(8), true);
  buffer.process([0, 0.5, 0, 0], output);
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

test('silenced, incoming audio is dropped with what was queued and counts as quiet, and playback resumes on the next audio after', () => {
  const buffer = new PlaybackBuffer(12, 0);
  const output = new Float32Array(2);
  buffer.process([1, 2, 3, 4], output);
  buffer.silence(true);
  buffer.process([5, 6], output);
  assert.deepEqual([...output], [0, 0]);
  assert.ok(buffer.quiet(2));
  buffer.silence(false);
  buffer.process([7, 8], output);
  assert.deepEqual([...output], [7, 8]);
});

test('silenced audio of the current turn is held, played on a release that replays it, and dropped otherwise', () => {
  const output = new Float32Array(2);
  const played = (buffer, rounds) => {
    const out = [];
    for (let i = 0; i < rounds; i++) { buffer.process([0, 0], output); out.push(...output); }
    return out.filter((value) => value !== 0);
  };
  const buffer = new PlaybackBuffer(16);
  buffer.silence(true);
  buffer.process([1, 2], output);
  buffer.turnStarted();
  buffer.process([3, 4], output);
  assert.deepEqual([...output], [0, 0]);
  buffer.replay();
  assert.deepEqual(played(buffer, 3), [3, 4]);
  buffer.silence(true);
  buffer.process([5, 6], output);
  buffer.silence(false);
  assert.deepEqual(played(buffer, 3), []);
});

test('a pause stops speech now playing, keeps what arrives and plays it on from where it stopped, unless a clear discards it', () => {
  const buffer = new PlaybackBuffer(64, 0, { recent: 2, window: 1, pause: 4, floor: 1 });
  const output = new Float32Array(2);
  assert.equal(buffer.pause(1), false, 'nothing plays, so nothing is paused');
  buffer.process([0.5, 0.5], output);
  assert.equal(buffer.pause(0.4), false, 'speech quieter than what plays is its echo');
  assert.equal(buffer.pause(0.6), true);
  assert.equal(buffer.pause(1), false, 'a running pause is not extended');
  buffer.process([0.3, 0.4], output);
  assert.deepEqual([...output], [0, 0]);
  buffer.process([0.5, 0.6], output);
  assert.deepEqual([...output], [0, 0]);
  buffer.process([0.7, 0.8], output);
  assert.deepEqual([...output].map((value) => +value.toFixed(1)), [0.3, 0.4]);
  assert.equal(buffer.pause(1), true);
  buffer.clear();
  buffer.process([0.9, 0.9], output);
  assert.deepEqual([...output].map((value) => +value.toFixed(1)), [0.9, 0.9]);
  buffer.process([0, 0], output);
  buffer.process([0, 0], output);
  assert.equal(buffer.pause(1), false, 'speech further back than the recent window is not talked over');
  buffer.process([0.2, 0], output);
  assert.equal(buffer.pause(1), true, 'speech within it is');
});

test('speech queued to play is talked over before it sounds', () => {
  const buffer = new PlaybackBuffer(64, 4, { recent: 2, window: 1, pause: 4, floor: 1 });
  const output = new Float32Array(2);
  buffer.process([0, 0], output);
  buffer.process([0, 0], output);
  assert.equal(buffer.pause(1), false);
  buffer.process([0.5, 0.5], output);
  assert.deepEqual([...output], [0, 0]);
  assert.equal(buffer.pause(1), true);
});

test('the echo floor is the level of what played, against the level of the speech', () => {
  const buffer = new PlaybackBuffer(64, 0, { recent: 8, window: 0.01, pause: 4, floor: 0.5 });
  const output = new Float32Array(2);
  buffer.process([0.4, 0.4], output);
  assert.equal(buffer.pause(0.19), false);
  assert.equal(buffer.pause(0.21), true);
});

test('the loudest of what recently played, not its latest, sets the echo floor', () => {
  const buffer = new PlaybackBuffer(64, 0, { recent: 8, window: 1, pause: 4, floor: 1 });
  const output = new Float32Array(2);
  buffer.process([0.8, 0.8], output);
  buffer.process([0.1, 0.1], output);
  assert.equal(buffer.pause(0.5), false);
  assert.equal(buffer.pause(0.8), true);
});
