import assert from 'node:assert/strict';
import test from 'node:test';
import { HandOffHold, TURN, TurnEnd } from '../docs/turn.js';

test('a turn ends once speech has been heard and the model calls it ended, and opens again on speech', () => {
  const end = new TurnEnd();
  assert.equal(end.frame(0.1, 0.99), false, 'no turn ends before any speech');
  assert.equal(end.frame(0.9, 0.1), false);
  assert.equal(end.frame(0.2, TURN.ended - 0.01), false, 'a pause the model hears as unfinished keeps the turn open');
  assert.equal(end.frame(0.2, TURN.ended), true);
  assert.equal(end.frame(0.2, 0.1), true, 'an ended turn stays ended through the quiet');
  assert.equal(end.frame(TURN.speech, 0.1), false);
});

function fixture() {
  const timers = new Set();
  const f = {
    now: 0,
    sent: [],
    hold: null,
    wait(ms) {
      const end = f.now + ms;
      for (;;) {
        const next = [...timers].filter((timer) => timer.at <= end).sort((a, b) => a.at - b.at)[0];
        if (!next) break;
        timers.delete(next);
        f.now = next.at;
        next.run();
      }
      f.now = end;
    },
  };
  f.hold = new HandOffHold({
    handOff: (id) => { f.hold.clear(); f.sent.push(id); },
    now: () => f.now,
    later: (run, ms) => { const timer = { at: f.now + ms, run }; timers.add(timer); return timer; },
    cancel: (timer) => timers.delete(timer),
  });
  return f;
}

test('an ended turn goes once the transcript settles', () => {
  const f = fixture();
  f.hold.heard();
  f.hold.due('item_size', true);
  f.hold.ended(true);
  f.wait(TURN.settleMs - 1);
  assert.deepEqual(f.sent, []);
  f.wait(1);
  assert.deepEqual(f.sent, ['item_size']);
});

test('a word of the transcript arriving after the turn ended pushes the hand-off back by the settle', () => {
  const f = fixture();
  f.hold.heard();
  f.hold.ended(true);
  f.hold.due('item_check', true);
  f.wait(TURN.settleMs - 200);
  f.hold.heard();
  f.wait(TURN.settleMs - 1);
  assert.deepEqual(f.sent, []);
  f.wait(1);
  assert.deepEqual(f.sent, ['item_check']);
});

test('a turn the model never calls ended goes after the quiet', () => {
  const f = fixture();
  f.hold.heard();
  f.hold.due('item_figure', true);
  f.wait(TURN.quietMs - 1);
  assert.deepEqual(f.sent, []);
  f.wait(1);
  assert.deepEqual(f.sent, ['item_figure']);
});

test('speech resuming before the settle keeps one request under the newest delegation', () => {
  const f = fixture();
  f.hold.heard();
  f.hold.due('item_so', true);
  f.hold.ended(true);
  f.wait(TURN.settleMs - 100);
  f.hold.ended(false);
  f.hold.heard();
  f.hold.due('item_idea', true);
  f.wait(TURN.quietMs - 1);
  assert.deepEqual(f.sent, []);
  f.hold.ended(true);
  f.wait(0);
  assert.deepEqual(f.sent, ['item_idea'], 'the transcript has been quiet past the settle already');
});

test('the page\'s own turn id never replaces a delegation id', () => {
  const f = fixture();
  f.hold.due('item_a', true);
  f.hold.due('turn_b', false);
  f.wait(TURN.quietMs);
  assert.deepEqual(f.sent, ['item_a']);
});

test('the quiet counts from the last word heard before the hand-off came due', () => {
  const f = fixture();
  f.hold.heard();
  f.wait(TURN.quietMs - 1);
  f.hold.due('turn_late', false);
  assert.deepEqual(f.sent, []);
  f.wait(1);
  assert.deepEqual(f.sent, ['turn_late']);
});

test('once a turn\'s lag has been measured, an ended turn goes that long and the margin after its speech ended, and a word later than that waits for the settle', () => {
  const f = fixture();
  f.hold.heard();
  f.hold.due('item_first', true);
  f.hold.ended(true, f.now);
  f.wait(800);
  f.hold.heard();
  f.wait(TURN.settleMs - 1);
  assert.deepEqual(f.sent, [], 'before any measured turn the settle decides');
  f.wait(1);
  assert.deepEqual(f.sent, ['item_first']);
  f.hold.ended(false);
  f.hold.heard();
  f.hold.due('item_second', true);
  const end = f.now;
  f.hold.ended(true, end);
  f.wait(500);
  f.hold.heard();
  f.wait(800 + TURN.marginMs - 500 - 1);
  assert.deepEqual(f.sent, ['item_first'], 'the measured lag and margin have not passed');
  f.wait(1);
  assert.deepEqual(f.sent, ['item_first', 'item_second'], 'well before the settle after the last word');
  f.hold.ended(false);
  f.hold.heard();
  f.hold.due('item_third', true);
  const late = f.now;
  f.wait(800 + TURN.marginMs + 50);
  f.hold.heard();
  f.wait(50);
  f.hold.ended(true, late);
  f.wait(TURN.settleMs - 50 - 1);
  assert.deepEqual(f.sent, ['item_first', 'item_second'], 'a word later than the lag waits for the settle');
  f.wait(1);
  assert.deepEqual(f.sent, ['item_first', 'item_second', 'item_third']);
  f.wait(100);
  f.hold.heard();
  assert.deepEqual(f.hold.lags, [800, 500, f.now - late], 'a word after the hand-off went, before the speech resumed, lengthens its turn\'s lag');
  f.hold.due('item_open', true);
  f.hold.ended(false, null);
  f.hold.heard();
  f.wait(TURN.quietMs - 1);
  assert.deepEqual(f.sent.length, 3, 'a turn not called ended waits for the quiet');
  f.wait(1);
  assert.deepEqual(f.sent.length, 4);
  f.hold.lags = [TURN.settleMs * 3];
  f.hold.heard();
  f.hold.due('item_outlier', true);
  f.hold.ended(true, f.now);
  f.wait(TURN.settleMs - 1);
  assert.deepEqual(f.sent.length, 4);
  f.wait(1);
  assert.deepEqual(f.sent.length, 5, 'a long measured lag never waits past the settle');
});

test('a delegation without words cannot inherit the preceding turn’s deadline', () => {
  const f = fixture();
  f.hold.lags = [TURN.settleMs + 800];
  f.hold.heard();
  f.hold.due('first', true);
  f.hold.ended(true, f.now);
  f.wait(TURN.settleMs + 800 + TURN.marginMs - 1);
  f.hold.due('second', true);
  f.wait(20);
  assert.deepEqual(f.sent, ['first']);
});
