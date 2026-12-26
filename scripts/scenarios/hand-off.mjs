import { existsSync } from 'node:fs';
import { appendFile, readFile, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { scoreTrial, summarize } from '../../test/hand-off-measurements.js';
import { framesOf } from '../../test/live-capture.js';
import { sleep } from '../drive.mjs';
import { SessionEnded, converse } from '../live.mjs';

export const usage = 'OUTPUT [--cases FILE] [--trials N] [--only KIND,...]';
export const options = { cases: { type: 'string', default: new URL('hand-off-cases.json', import.meta.url).pathname }, trials: { type: 'string', default: '3', least: 1 }, only: { type: 'string' } };

export async function run({ output, cases: casesFile, trials, only }) {
  const { cases: all } = JSON.parse(await readFile(casesFile, 'utf8'));
  const kinds = only?.split(',') ?? [];
  const unknown = kinds.find((kind) => !all.some((item) => item.kind === kind));
  if (unknown !== undefined) throw new Error(`no case of kind ${JSON.stringify(unknown)}`);
  const cases = only ? all.filter(({ kind }) => kinds.includes(kind)) : all;
  const rowsFile = path.join(output, 'rows.jsonl');
  const readRows = async () => (existsSync(rowsFile) ? (await readFile(rowsFile, 'utf8')).split('\n').filter(Boolean).map((line) => JSON.parse(line)) : []);
  const done = new Set((await readRows()).map(({ name, trial }) => `${name}#${trial}`));
  const runs = Array.from({ length: trials }, (_, trial) => cases.map((item) => ({ ...item, trial }))).flat().filter(({ name, trial }) => !done.has(`${name}#${trial}`));
  const spoken = Object.fromEntries(runs.flatMap(({ name, turns }) => turns.map((text, index) => [`${name}-${index}`, text])));

  // Each run keeps its own capture, so a resumed run never overwrites the raw events of the trials before it.
  if (runs.length) await converse({ output, captureFile: `capture-${Date.now()}.json`, spoken, replies: runs.map(({ reply }) => reply) }, async ({ capture, now, log, mark, speak, handedOff, forget, start, finish, reply, settle }) => {
    for (const [index, item] of runs.entries()) {
      // Each trial starts from a page with no memory, so one trial's words never steer the next.
      if (index) await forget();
      await start();
      try { await settle(2000, 10000); } catch (error) {
        if (error.by !== 'sign-off') throw error;
        // Live ended the call before the case was said, which says nothing of the case.
        log(`skipped ${item.name}#${item.trial}: ${error.message}`);
        continue;
      }
      const since = mark('case', { name: item.name, trial: item.trial });
      for (const turn of item.turns.keys()) {
        if (turn) await sleep(item.gap_ms ?? 2500);
        await speak(`${item.name}-${turn}`);
      }
      const speechEnd = now();
      if (await handedOff(since, 20000)) {
        // A request sent in pieces sends its next one within this.
        await sleep(Math.max(0, Math.max(speechEnd, framesOf(capture, 'delegate').find(({ at }) => at >= since).at) + 6000 - now()));
        await reply(item.reply);
        try { await settle(); } catch (error) { if (error.by !== 'sign-off') throw error; }
      }
      const by = await finish();
      if (!['tap', 'sign-off'].includes(by)) throw new SessionEnded(by);
      const row = { ...scoreTrial({ capture, item, start: since, speechEnd, end: now() }), trial: item.trial };
      log('ROW', JSON.stringify(row));
      await appendFile(rowsFile, JSON.stringify(row) + '\n');
    }
  });
  const summary = summarize(await readRows());
  await writeFile(path.join(output, 'summary.json'), JSON.stringify(summary, null, 2));
  console.log(JSON.stringify(summary, null, 2));
  return [];
}
