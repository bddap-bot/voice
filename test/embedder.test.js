import assert from 'node:assert/strict';
import test from 'node:test';
import { learnActions } from '../docs/embedder.js';
import { openCore } from '../docs/core.js';

const vectors = { yes: [1, 0], agree: [1, 0], sorry: [0, 1], mistake: [0, 1] };
const loadEmbedder = async () => async (texts) => texts.map((text) => {
  const words = text.toLowerCase().match(/[a-z]+/g) ?? [];
  return words.reduce((sum, word) => sum.map((value, i) => value + (vectors[word]?.[i] ?? 0)), [0.01, 0.01]);
});

test('a sentence the figure speaks is decided on by its embedding and acted on at the next step', async () => {
  const core = await openCore();
  const decide = await learnActions(core, loadEmbedder);
  let now = 1_000_000;
  const converse = (act, samples) => core.converse({ now, audio_seconds: 0, ...act }, samples);
  converse({ do: 'connect', name: 'test' });
  converse({ do: 'opened', window: 4, seeded: 0 });
  converse({ do: 'reply', shows: false, reply: { id: 'a', stamp: 'a', commentary: ['Yes. Sorry.'], instructions: [], timing_ms: 1 } });
  const { play } = converse({ do: 'speech', id: 'a', stamp: 'a', words: [{ word: 'Yes, I agree.', at: 0 }, { word: 'Sorry for the mistake.', at: 0.001 }] }, new Float32Array(48));
  const { asked } = converse({ do: 'played', clears: 1, count: play.length });
  assert.deepEqual(asked.map(({ sentence }) => sentence), ['Yes, I agree.', 'Sorry for the mistake.']);
  for (const sentence of asked) await decide(sentence);
  const first = converse({ do: 'step' });
  assert.deepEqual([first.action.kind, first.action.name], ['gesture', 'nod']);
  assert.equal(first.due > now, true);
  now = first.due;
  const { action } = converse({ do: 'step' });
  assert.deepEqual([action.kind, action.name, action.sentence], ['mood', 'apologetic', 'Sorry for the mistake.']);
});

for (const outcome of ['missing', 'null', 'reject', 'throw', 'available']) {
  test('WebGPU probe explains CPU fallback once: ' + outcome, async (t) => {
    let probes = 0;
    const adapter = {};
    const original = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
    t.after(() => Object.defineProperty(globalThis, 'navigator', original));
    Object.defineProperty(globalThis, 'navigator', { configurable: true, value: { gpu: outcome === 'missing' ? undefined : { requestAdapter() {
      probes++;
      if (outcome === 'throw') throw new Error('unavailable');
      if (outcome === 'reject') return Promise.reject(new Error('unavailable'));
      return Promise.resolve(outcome === 'available' ? adapter : null);
    } } } });
    const { webGpuAdapter } = await import('../docs/embedder.js?probe=' + outcome);
    const info = t.mock.method(console, 'info', () => {});
    assert.deepEqual(await Promise.all([webGpuAdapter(), webGpuAdapter()]), outcome === 'available' ? [adapter, adapter] : [null, null]);
    assert.equal(probes, outcome === 'missing' ? 0 : 1);
    assert.equal(info.mock.callCount(), outcome === 'available' ? 0 : 1);
    if (outcome !== 'available') assert.match(info.mock.calls[0].arguments[0], /WebAssembly CPU fallback/);
  });
}
