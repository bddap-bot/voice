import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { independentEmbedder, learnActions } from '../docs/embedder.js';
import { constants, core } from '../docs/own-core.js';

// What a keyword list finds, which the embeddings are weighed against.
const KEYWORDS = {
  apologetic: /sorry|fault|forgive/, surprised: /wow|unexpected|astonish/, amused: /funny|joke|laugh/,
  pleased: /great|excellent|wonderful/, puzzled: /confus|understand|sense/, skeptical: /doubt|convinced|question/,
  thinking: /think|consider|perhaps/, alert: /warning|careful|danger/, sleepy: /sleep|tired|drowsy/, curious: /wonder|why|how/,
};
const keywordMood = (text) => Object.keys(KEYWORDS).find((name) => KEYWORDS[name].test(text.toLowerCase()));

// Sentences and the action each should reach, by kind and name.
const evaluation = JSON.parse(readFileSync(new URL('./fixtures/action-sentences.json', import.meta.url), 'utf8'));

export async function evaluate(loadEmbedder) {
  const decide = await learnActions(core, loadEmbedder);
  const classify = (sentence) => decide({ epoch: 0, sentence });
  for (const [sentence, token] of [['Yes.', 'gesture:nod'], ['No idea.', 'gesture:shrug'], ['Hmm.', 'mood:thinking'], ['Happy.', 'mood:pleased'], ['Sad.', 'mood:sad'], ['Angry.', 'mood:angry'], ['Relaxed.', 'mood:relaxed'], ['Surprised.', 'mood:surprised'], ["I'm neutral.", 'mood:neutral'], ['I feel neutral.', 'mood:neutral'], ['My expression is neutral.', 'mood:neutral']]) {
    const result = await classify(sentence);
    assert.equal(`${result.kind}:${result.name}`, token, `short sentence ${sentence}`);
  }
  let before = 0;
  let after = 0;
  const rows = new Map(evaluation.map(([kind, name]) => [`${kind}:${name}`, { token: `${kind}:${name}`, examples: [], hits: 0 }]));
  for (const [kind, name, text] of evaluation) {
    const baseline = keywordMood(text);
    if (kind === 'mood' && baseline === name) before++;
    const result = await classify(text);
    const hit = result.kind === kind && result.name === name;
    if (hit) after++;
    const row = rows.get(`${kind}:${name}`);
    row.examples.push({ prior: ['We are reviewing the result.', 'Please continue.'], sentence: text, classified: `${result.kind}:${result.name}`, hit });
    if (hit) row.hits++;
  }
  for (const row of rows.values()) assert.ok(row.hits, `unreachable action token: ${row.token}`);
  return { total: evaluation.length, before, after, rows: [...rows.values()].map((row) => ({ ...row, hitRate: `${row.hits}/${row.examples.length}` })) };
}

if (process.argv[1] === new URL(import.meta.url).pathname) {
  const { pipeline } = await import('@huggingface/transformers');
  const extractor = await pipeline('feature-extraction', constants.action.model, { dtype: 'q8' });
  const embed = independentEmbedder(extractor);
  const texts = ['Yes.', 'It makes no difference to me.', evaluation[3][2]];
  const alone = await Promise.all(texts.map(async (text) => (await embed([text]))[0]));
  for (const batch of [
    texts,
    [...texts].reverse(),
    ['A much longer unrelated sentence about comparing several possible approaches to a complicated problem.', ...texts, 'Hi.'],
    [...constants.action.examples, ...texts],
  ]) {
    const vectors = await embed(batch);
    for (const [i, text] of texts.entries()) {
      assert.deepEqual(vectors[batch.indexOf(text)], alone[i], `batch-independent embedding: ${text}`);
    }
  }
  console.log('Batch independence: identical vectors alone, reordered, with unrelated texts, and with all labels.');
  const result = await evaluate(async () => embed);
  for (const sentence of [evaluation[3][2], 'It makes no difference to me.']) {
    const row = result.rows.flatMap(({ examples }) => examples).find((row) => row.sentence === sentence);
    console.log(JSON.stringify({ sentence, classified: row.classified }));
  }
  console.table(result.rows.map(({ token, hitRate }) => ({ token, hitRate })));
  console.log(JSON.stringify({ total: result.total, before: result.before, after: result.after }));
}
