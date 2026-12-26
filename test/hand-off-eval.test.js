import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import { scoreTrial, summarize } from './hand-off-measurements.js';

const REPLY = 'It starts soon.';
const frame = (at, verb, body) => ({ at, verb, text: `${verb}\n${JSON.stringify(body)}` });
const delegated = (at, text) => frame(at, 'delegate', { id: `item_${at}`, text });
const answered = [frame(9000, 'hub-end', { id: 'x', stamp: 's', commentary: [REPLY] }), frame(11000, 'hub-heard', { id: 'x', stamp: 's', heard: 'spoken', said: REPLY })];
const item = { name: 'whole', kind: 'whole', turns: ['Can you check on the backup job.', 'And tell me when it last finished.', 'Fly, Corvus.'] };
const levels = Array.from({ length: 50 }, (_, index) => ({ at: 9500 + index * 20, rms: 0.2 }));
const trial = (...frames) => scoreTrial({ capture: { t0: 0, levelMs: 20, frames, levels }, item, start: 1000, speechEnd: 7000, end: 12000 });

test('a trial is one whole request when one hand-off carries every turn, and its reply is judged by the receipt and the speaker', () => {
  const text = 'Can you check on the backup job\nAnd tell me when it last finished';
  assert.deepEqual(trial(delegated(500, 'An earlier trial'), delegated(7400, text), ...answered, delegated(9500, 'Later')), {
    name: 'whole', kind: 'whole', relays: 1, whole: true, relayMs: 400, signedOff: false, delegated: [text],
    reply: { heard: 'spoken', said: REPLY, reason: null, audibleMs: 1000, spoken: true },
  });
});

test('a split request, a missing turn, no hand-off and a sign-off are each told apart', () => {
  const split = trial(delegated(2000, 'Can you check on the backup job'), delegated(7600, 'And tell me when it last finished'), ...answered);
  assert.deepEqual([split.relays, split.whole, split.relayMs], [2, false, 600]);
  assert.equal(trial(delegated(7400, 'Can you check on the backup job'), ...answered).whole, false);
  assert.deepEqual([trial(answered[0]).reply.heard, trial({ ...answered[0], at: 500 }).reply, trial(delegated(12600, 'Too late')).relays], [null, null, 0], 'only what falls in the trial counts');
  const none = trial(frame(8000, 'telemetry', { batch_id: 'b', events: [{ kind: 'session', name: 'close', detail: 'sign-off', at: 7900 }] }));
  assert.deepEqual([none.relays, none.whole, none.relayMs, none.reply, none.signedOff], [0, false, null, null, true]);
});

test('the summary counts each rate per kind over its trials', () => {
  const row = (kind, relays, whole, relayMs, spoken) => ({ kind, relays, whole, relayMs, signedOff: relays === 0, reply: relays ? { spoken } : null });
  assert.deepEqual(summarize([row('whole', 1, true, 400, true), row('whole', 2, false, 900, false), row('whole', 0, false, null), row('fragment', 1, true, 5000, true)]), {
    whole: { trials: 3, relayed: '2/3', whole: '1/3', fragmented: '1/3', signedOff: '1/3', replySpoken: '1/2', medianRelayMs: 650 },
    fragment: { trials: 1, relayed: '1/1', whole: '1/1', fragmented: '0/1', signedOff: '0/1', replySpoken: '1/1', medianRelayMs: 5000 },
  });
});

test('every hand-off case names a kind and gives each turn and its reply words', async () => {
  const { cases } = JSON.parse(await readFile(new URL('../scripts/scenarios/hand-off-cases.json', import.meta.url), 'utf8'));
  assert.equal(new Set(cases.map(({ name }) => name)).size, cases.length);
  for (const { name, kind, turns, reply } of cases) {
    assert.ok(['vague', 'misheard', 'whole', 'fragment', 'stray'].includes(kind), name);
    assert.ok(turns.length && [...turns, reply].every((text) => /\w/.test(text)), name);
  }
});
