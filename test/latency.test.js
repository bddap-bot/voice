import assert from 'node:assert/strict';
import fs from 'node:fs';
import test from 'node:test';
import { HEARD_FOR_MS, assessLatency, audibleSpans, falseCuts, repliesHeard, summary, table, totals, wordErrors } from './latency-measurements.js';

test('word errors count substitutions, insertions and deletions over normalized words', () => {
  assert.deepEqual(wordErrors('HE HOPED THERE WOULD BE STEW', 'He hoped there would be stew.'), { errors: 0, words: 6 });
  assert.deepEqual(wordErrors('he hoped there would be stew', 'he hope there be stew for dinner'), { errors: 4, words: 6 });
  assert.deepEqual(wordErrors("don't stop", 'dont stop'), { errors: 0, words: 2 });
});

test('speaker levels join into spans across short gaps, split at long ones, and drop clicks', () => {
  const levels = [[20, 0.2], [40, 0.2], [60, 0.001], [500, 0.2], [520, 0.001], [2000, 0.2], [2020, 0.001], [3000, 0.2], [3020, 0.2], [3040, 0.2], [3060, 0.2], [3080, 0.2], [3100, 0.2]].map(([at, rms]) => ({ at, rms }));
  assert.deepEqual(audibleSpans(levels, 20), [{ start: 0, end: 500 }, { start: 2980, end: 3100 }]);
});

const heard = (ch, at, text) => ({ ch, at, dir: 'in', event: { type: 'input_transcript.added', item: { text } } });
const fixture = () => ({
  turns: [
    { ch: 0, key: 'hello', kind: 'alone', source: 'piper', text: 'Hello there', sayAt: 0, onsetAt: 100, offsetAt: 1000, untilAt: 5000 },
    { ch: 0, key: 'libri', kind: 'hub', source: 'librispeech', text: 'HE HOPED THERE WOULD BE STEW', sayAt: 5000, onsetAt: 5100, offsetAt: 7000, untilAt: 12000 },
    { ch: 0, key: 'stop', kind: 'barge', source: 'piper', text: 'Wait, hold on', sayAt: 12000, onsetAt: 12100, offsetAt: 13000, untilAt: 16000 },
  ],
  audible: [{ ch: 0, start: 1800, end: 3000 }, { ch: 0, start: 8500, end: 12700 }, { ch: 0, start: 14000, end: 15000 }],
  rt: [heard(0, 1200, 'Hello there.'), heard(0, 7300, 'He hoped there would be'), heard(0, 7400, ' stew.'), heard(0, 13300, 'Wait, hold on.')],
  frames: [{ at: 7900, dir: 'out', verb: 'delegate' }],
  playback: [{ at: 12400, type: 'held' }, { at: 12650, type: 'clear' }],
});

test('each turn reads its first audio, hand-off, barge-in stop and heard words from the capture', () => {
  const rows = assessLatency(fixture());
  assert.deepEqual(rows.map(({ firstAudioMs, stopMs, handOffMs, errors }) => ({ firstAudioMs, stopMs, handOffMs, errors })), [
    { firstAudioMs: 800, stopMs: undefined, handOffMs: null, errors: 0 },
    { firstAudioMs: 1500, stopMs: undefined, handOffMs: 900, errors: 0 },
    { firstAudioMs: undefined, stopMs: 600, handOffMs: null, errors: 0 },
  ]);
  const totals = summary(rows);
  assert.equal(totals.werRecorded.wer, 0);
  assert.equal(totals.firstAudioAlone.n, 1);
  assert.equal(totals.bargeInStop.median, 600);
});

test('a hand-off missing a word Live heard of its turn is counted', () => {
  const data = fixture();
  data.frames[0].text = 'He hoped there would be stew';
  assert.equal(summary(assessLatency(data)).leftOut, 0);
  data.frames[0].text = 'He hoped there would be';
  assert.deepEqual(assessLatency(data).map(({ leftOut }) => leftOut), [null, 1, null]);
  assert.equal(summary(assessLatency(data)).leftOut, 1);
});

test('a pleasantry the page hands to the hub counts as a relayed turn', () => {
  const data = fixture();
  data.frames.push({ at: 1500, dir: 'out', verb: 'delegate' });
  const totals = summary(assessLatency(data));
  assert.deepEqual([totals.firstAudioAlone.n, totals.firstAudioHub.n], [0, 2]);
});

test('a turn the speaker never answers, and a barge-in over silence, are reported missing rather than measured', () => {
  const data = fixture();
  data.audible = [{ ch: 0, start: 1800, end: 3000 }];
  const totals = summary(assessLatency(data));
  assert.deepEqual(totals.firstAudioHub, { n: 0, missing: 1 });
  assert.deepEqual(totals.bargeInStop, { n: 0, missing: 1 });
});

test('a stop of audible speech while no scripted turn is said or being heard is a false cut, and one inside a turn is not', () => {
  const data = fixture();
  assert.deepEqual(falseCuts(data), { count: 0, cuts: [], exposureMs: 2080 });
  data.audible.push({ ch: 0, start: 20000, end: 21000 });
  data.playback.push({ at: 20500, type: 'held' }, { at: 21050, type: 'clear' }, { at: 21200, type: 'clear' }, { at: 30000, type: 'clear' });
  const cuts = falseCuts(data);
  assert.deepEqual(cuts.cuts, [{ ch: 0, at: 20500, type: 'held' }], 'one cut per stretch of speech, and a stop over silence cuts nothing');
  assert.equal(cuts.exposureMs, 3080);
  data.turns.push({ ch: 0, key: 'late', kind: 'alone', source: 'piper', text: 'Hi', sayAt: 19000, onsetAt: 19000, offsetAt: 20500 - HEARD_FOR_MS, untilAt: 22000 });
  assert.equal(falseCuts(data).count, 1, 'the end of a turn\'s hearing still counts as heard');
  data.turns.at(-1).offsetAt = 21050 - HEARD_FOR_MS;
  assert.equal(falseCuts(data).count, 0);
});

test('the README table is the one the checked-in run computes', () => {
  const run = JSON.parse(fs.readFileSync(new URL('./fixtures/latency-run.json', import.meta.url), 'utf8'));
  assert.ok(fs.readFileSync(new URL('../README.md', import.meta.url), 'utf8').includes(table(totals(run))));
});

test('a hub reply is heard only when the model says one of its longer words before the next utterance', () => {
  const said = (at, text) => ({ ch: 0, at, dir: 'in', event: { type: 'output_transcript.added', item: { text } } });
  const hub = (at, id, text) => ({ at, dir: 'in', verb: 'hub-end', text: `hub-end\n${JSON.stringify({ id, commentary: [text] })}` });
  const capture = {
    frames: [hub(1000, 'turn_a', 'Noted.'), hub(5000, 'item_b', 'The printer is idle.'), hub(9000, 'turn_c', 'Noted.')],
    rt: [said(1500, ' Got it. Noted.'), said(5500, ' I will take a look.'), said(12500, ' Noted.')],
    said: [{ key: 'next', at: 3000 }, { key: 'later', at: 12000 }],
  };
  assert.deepEqual(repliesHeard(capture).map(({ id, heard }) => [id, heard]), [['turn_a', true], ['item_b', false], ['turn_c', false]]);
});

test('the README reply count is the one the checked-in run computes', () => {
  const replies = repliesHeard(JSON.parse(fs.readFileSync(new URL('./fixtures/latency-run.json', import.meta.url), 'utf8')));
  const page = replies.filter(({ id }) => id.startsWith('turn_'));
  assert.ok(page.every(({ heard }) => heard));
  assert.ok(fs.readFileSync(new URL('../README.md', import.meta.url), 'utf8').includes(`The model said ${replies.filter(({ heard }) => heard).length} of the ${replies.length} hub replies before the next utterance began, all ${page.length} that answered a turn the page handed off itself`));
});
