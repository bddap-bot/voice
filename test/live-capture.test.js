import assert from 'node:assert/strict';
import test from 'node:test';
import { dismissalFailure } from './dismissal-measurements.js';
import { closedBy, hubReplies, pageErrors, repliesSettled, sessionRecords } from './live-capture.js';

const frame = (at, verb, body) => ({ at, verb, text: `${verb}\n${JSON.stringify(body)}` });
const reply = (at, stamp, text) => frame(at, 'hub-end', { id: `item_${stamp}`, stamp, commentary: [text] });
const receipt = (at, stamp, heard, said, reason) => frame(at, 'hub-heard', { id: `item_${stamp}`, stamp, heard, said, reason });
const records = (id, ...events) => frame(0, 'telemetry', { batch_id: id, events: events.map(([at, name, detail]) => ({ kind: 'session', name, detail, at: at + 50000 })) });
const playing = (from, to, rms = 0.2) => Array.from({ length: (to - from) / 20 }, (_, index) => ({ at: from + (index + 1) * 20, rms }));
const capture = (frames, levels = [], events = []) => ({ t0: 50000, levelMs: 20, frames, levels, events });
const TEXT = 'The printer is idle.';
const outcome = (frames, levels, events) => hubReplies(capture(frames, levels, events)).map(({ heard, audibleMs, spoken }) => [heard, audibleMs, spoken]);

test('a reply is spoken only when its receipt says so for every word and the speaker was audible while it played', () => {
  const whole = [reply(1000, 'a', TEXT), receipt(2500, 'a', 'spoken', TEXT)];
  assert.deepEqual(outcome(whole, playing(1200, 2400)), [['spoken', 1200, true]]);
  assert.deepEqual(outcome(whole, playing(1200, 2400, 0.001)), [['spoken', 0, false]], 'a receipt over a silent speaker');
  assert.deepEqual(outcome(whole, playing(1200, 1600)), [['spoken', 400, true]], 'a tenth of a second a word');
  assert.deepEqual(outcome(whole, playing(1200, 1580)), [['spoken', 380, false]]);
  assert.deepEqual(outcome(whole, playing(1200, 3500)), [['spoken', 1320, true]], 'sound from after the receipt');
  assert.deepEqual(outcome(whole, playing(200, 1000)), [['spoken', 0, false]], 'sound from before the reply arrived');
  assert.deepEqual(outcome([whole[0], receipt(2500, 'a', 'spoken', 'The printer')], playing(1200, 2400)), [['spoken', 1200, false]]);
  assert.deepEqual(outcome([whole[0], receipt(2500, 'a', 'cut', TEXT, 'barge-in')], playing(1200, 2400)), [['cut', 1200, false]]);
  assert.deepEqual(outcome([whole[0]], playing(1200, 2400)), [[null, 0, false]], 'sound with no receipt');
  assert.deepEqual(outcome([whole[0], frame(1100, 'hub-ack', { id: 'item_a', stamp: 'a', unspoken: 'asleep' })]), [['unspoken', 0, false]]);
});

test("what the model's transcript says of a reply changes nothing", () => {
  const said = [{ at: 1500, dir: 'in', event: { type: 'output_transcript.added', item: { text: TEXT } } }];
  assert.deepEqual(outcome([reply(1000, 'a', TEXT), receipt(2500, 'a', 'dropped', undefined, 'speech timeout')], [], said), [['dropped', 0, false]]);
});

test('a reply queued behind another is not credited with the other\'s sound', () => {
  const frames = [reply(1000, 'a', TEXT), reply(1100, 'b', TEXT), receipt(2500, 'a', 'spoken', TEXT), receipt(4000, 'b', 'spoken', TEXT)];
  assert.deepEqual(outcome(frames, playing(1200, 2400)), [['spoken', 1200, true], ['spoken', 0, false]]);
});

test('replies are settled once each has a receipt or was declined', () => {
  const settled = (...frames) => repliesSettled(capture(frames));
  assert.equal(settled(reply(1000, 'a', TEXT), frame(1100, 'hub-ack', { stamp: 'a' })), false);
  assert.equal(settled(reply(1000, 'a', TEXT), frame(1100, 'hub-ack', { stamp: 'a', unspoken: 'asleep' })), true);
  assert.equal(settled(reply(1000, 'a', TEXT), reply(1200, 'b', TEXT), receipt(2500, 'a', 'cut', 'The')), false);
});

test("a page's batch counts once however often it is sent, and its errors are told from its records", () => {
  const sleep = records('one', [6000, 'sleep', 'sign-off']);
  const error = frame(0, 'telemetry', { batch_id: 'two', events: [{ kind: 'error', name: 'Error', message: 'no microphone', at: 56100 }] });
  assert.deepEqual(sessionRecords(capture([sleep, sleep, error])), [{ name: 'sleep', detail: 'sign-off', at: 6000 }]);
  assert.deepEqual(pageErrors(capture([sleep, error, error])), ['no microphone']);
});

test('a dismissal passes only when the page records the sign-off and speaks no reply after it', () => {
  const signedOff = records('one', [5000, 'sleep', 'sign-off'], [7000, 'close', 'sign-off']);
  const failure = (...frames) => dismissalFailure(capture(frames), 4000, 9000);
  assert.equal(failure(signedOff), null);
  assert.equal(failure(signedOff, reply(4500, 'a', TEXT), receipt(6000, 'a', 'spoken', TEXT)), null, 'a reply already due finishes');
  assert.match(failure(signedOff, reply(5500, 'a', TEXT), receipt(6900, 'a', 'spoken', TEXT)), /after the sign-off/);
  assert.match(failure(signedOff, reply(5500, 'a', TEXT), receipt(6900, 'a', 'cut', 'The')), /after the sign-off/);
  assert.equal(failure(records('zero', [3000, 'sleep', 'sign-off'], [4200, 'sleep', 'inactivity']), signedOff, reply(4500, 'a', TEXT), receipt(6000, 'a', 'spoken', TEXT)), null, 'only this session\'s sign-off counts');
  assert.equal(failure(records('zero', [4500, 'close', 'renewed']), signedOff), null, 'a renewal closes a call, not the session');
  assert.match(failure(records('two', [9500, 'close', 'sign-off'])), /no recorded cause/);
  assert.equal(failure(signedOff, reply(5500, 'a', TEXT), frame(5600, 'hub-ack', { stamp: 'a', unspoken: 'asleep' })), null);
  assert.match(failure(records('two', [7000, 'close', 'tap'])), /left the session open/);
  assert.match(failure(records('two', [7000, 'close', 'connection lost'])), /connection lost, not the sign-off/);
  assert.match(failure(records('two', [3000, 'close', 'sign-off'])), /no recorded cause/, 'an earlier session\'s sign-off');
});

test('a page\'s record is read on the capture\'s clock', () => {
  assert.equal(closedBy(capture([records('one', [7000, 'close', 'sign-off'])]), 6999, 7000), 'sign-off');
  assert.equal(closedBy(capture([records('one', [7000, 'close', 'sign-off'])]), 7001), null);
});
