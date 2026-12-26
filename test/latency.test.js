import assert from 'node:assert/strict';
import test from 'node:test';
import { HEARD_FOR_MS, assessLatency, audibleSpans, falseCuts, summary, table, totals, wordErrors } from './latency-measurements.js';

test('word errors count substitutions, insertions and deletions over normalized words', () => {
  assert.deepEqual(wordErrors('HE HOPED THERE WOULD BE STEW', 'He hoped there would be stew.'), { errors: 0, words: 6 });
  assert.deepEqual(wordErrors('he hoped there would be stew', 'he hope there be stew for dinner'), { errors: 4, words: 6 });
  assert.deepEqual(wordErrors("don't stop", 'dont stop'), { errors: 0, words: 2 });
});

test('speaker levels join into spans across short gaps, split at long ones, and drop clicks', () => {
  const levels = [[20, 0.2], [40, 0.2], [60, 0.001], [500, 0.2], [520, 0.001], [2000, 0.2], [2020, 0.001], [3000, 0.2], [3020, 0.2], [3040, 0.2], [3060, 0.2], [3080, 0.2], [3100, 0.2]].map(([at, rms]) => ({ at, rms }));
  assert.deepEqual(audibleSpans(levels, 20), [{ start: 0, end: 500 }, { start: 2980, end: 3100 }]);
});

const fixture = () => ({
  turns: [
    { ch: 0, key: 'hello', kind: 'alone', source: 'piper', text: 'Hello there', sayAt: 0, onsetAt: 100, offsetAt: 1000, untilAt: 5000 },
    { ch: 0, key: 'libri', kind: 'hub', source: 'librispeech', text: 'HE HOPED THERE WOULD BE STEW', sayAt: 5000, onsetAt: 5100, offsetAt: 7000, untilAt: 12000 },
    { ch: 0, key: 'stop', kind: 'barge', source: 'piper', text: 'Wait, hold on', sayAt: 12000, onsetAt: 12100, offsetAt: 13000, untilAt: 16000 },
  ],
  audible: [{ ch: 0, start: 1800, end: 3000 }, { ch: 0, start: 8500, end: 12700 }, { ch: 0, start: 14000, end: 15000 }],
  transcript: [{ at: 1200, text: 'Hello there.' }, { at: 7300, text: 'He hoped there would be' }, { at: 7400, text: ' stew.' }, { at: 13300, text: 'Wait, hold on.' }],
  handOffs: [{ at: 7900, text: 'He hoped there would be stew' }],
  stops: [{ at: 12400, type: 'pause' }, { at: 12650, type: 'cancel' }],
  replies: [{ heard: 'spoken', spoken: true }, { heard: 'cut', spoken: false }, { heard: 'spoken', spoken: false }],
});

test('each turn reads its first audio, hand-off, barge-in stop and heard words from the capture', () => {
  const rows = assessLatency(fixture());
  assert.deepEqual(rows.map(({ firstAudioMs, stopMs, handOffMs, errors }) => ({ firstAudioMs, stopMs, handOffMs, errors })), [
    { firstAudioMs: null, stopMs: undefined, handOffMs: null, errors: 0 },
    { firstAudioMs: 1500, stopMs: undefined, handOffMs: 900, errors: 0 },
    { firstAudioMs: undefined, stopMs: 600, handOffMs: null, errors: 0 },
  ]);
  const totals = summary(rows);
  assert.equal(totals.werRecorded.wer, 0);
  assert.deepEqual(totals.firstAudio, { n: 1, missing: 0, median: 1500, min: 1500, max: 1500 });
  assert.deepEqual(totals.pleasantries, { handed: 0, n: 1 });
  assert.equal(totals.bargeInStop.median, 600);
});

test('a hand-off missing a word Live heard of its turn is counted', () => {
  const data = fixture();
  assert.equal(summary(assessLatency(data)).leftOut, 0);
  data.handOffs[0].text = 'He hoped there would be';
  assert.deepEqual(assessLatency(data).map(({ leftOut }) => leftOut), [null, 1, null]);
  assert.equal(summary(assessLatency(data)).leftOut, 1);
});

test('a pleasantry the page hands to the hub counts as a relayed turn', () => {
  const data = fixture();
  data.handOffs.push({ at: 1500, text: 'Hello there.' });
  const totals = summary(assessLatency(data));
  assert.deepEqual([totals.firstAudio.n, totals.pleasantries.handed], [2, 1]);
});

test('a turn the speaker never answers, and a barge-in over silence, are reported missing rather than measured', () => {
  const data = fixture();
  data.audible = [{ ch: 0, start: 1800, end: 3000 }];
  const totals = summary(assessLatency(data));
  assert.deepEqual(totals.firstAudio, { n: 0, missing: 1 });
  assert.deepEqual(totals.bargeInStop, { n: 0, missing: 1 });
});

test('the first audio of a turn follows its hand-off, on its own session, and a barge-in needs speech already playing', () => {
  const data = fixture();
  data.audible = [{ ch: 1, start: 7950, end: 12700 }, { ch: 0, start: 7200, end: 7700 }, { ch: 0, start: 12500, end: 12900 }];
  const rows = assessLatency(data);
  assert.deepEqual([rows[1].firstAudioMs, rows[2].stopMs], [null, null]);
});

test('the summary keeps medians, missing counts and word error rates apart by turn', () => {
  const row = (values) => ({ kind: 'hub', planned: 'hub', source: 'piper', errors: 1, words: 4, leftOut: 0, handOffMs: 100, ...values });
  const { firstAudio, handOff, leftOut, pleasantries, werRecorded, werSynthesized } = summary([...[900, 100, 300, 500].map((firstAudioMs) => row({ firstAudioMs })), row({ kind: 'alone', handOffMs: null, firstAudioMs: null }), row({ planned: 'alone', firstAudioMs: null, leftOut: 2, source: 'librispeech', errors: 2 })]);
  assert.deepEqual(firstAudio, { n: 4, missing: 1, median: 400, min: 100, max: 900 });
  assert.deepEqual([handOff.missing, leftOut, pleasantries.handed, werRecorded.wer, werSynthesized.wer], [1, 0, 1, 0.5, 0.25]);
});

test('a stop of audible speech while no scripted turn is said or being heard is a false cut, and one inside a turn is not', () => {
  const data = fixture();
  assert.deepEqual(falseCuts(data), { count: 0, cuts: [], exposureMs: 2080 });
  data.audible.push({ ch: 0, start: 20000, end: 21000 });
  data.stops.push({ at: 20500, type: 'pause' }, { at: 21050, type: 'cancel' }, { at: 21200, type: 'cancel' }, { at: 30000, type: 'cancel' });
  const cuts = falseCuts(data);
  assert.deepEqual(cuts.cuts, [{ ch: 0, at: 20500, type: 'pause' }], 'one cut per stretch of speech, and a stop over silence cuts nothing');
  assert.equal(cuts.exposureMs, 3080);
  data.turns.push({ ch: 0, key: 'late', kind: 'alone', source: 'piper', text: 'Hi', sayAt: 19000, onsetAt: 19000, offsetAt: 20500 - HEARD_FOR_MS, untilAt: 22000 });
  assert.equal(falseCuts(data).count, 1, 'the end of a turn\'s hearing still counts as heard');
  data.turns.at(-1).offsetAt = 21050 - HEARD_FOR_MS;
  assert.equal(falseCuts(data).count, 0);
});

test('the table counts the replies heard whole and those cut short', () => {
  assert.match(table(totals(fixture())), /hub replies heard whole \| 1 of 3; 1 cut short \|/);
});
