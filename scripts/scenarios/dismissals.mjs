import { readFile, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { framesOf, hubReplies } from '../../test/live-capture.js';
import { dismissalFailure } from '../../test/dismissal-measurements.js';
import { sleep } from '../drive.mjs';
import { SessionEnded, converse } from '../live.mjs';

export const usage = 'OUTPUT --recorded SESSIONS_JSON';
export const options = { recorded: { type: 'string' } };

export async function run({ output, recorded }) {
  if (!recorded) throw new Error('name the recorded conversations with --recorded');
  const sessions = JSON.parse(await readFile(recorded, 'utf8'));
  const spoken = Object.fromEntries(sessions.flatMap(({ name, turns, dismissal }) => [...turns.map(({ say }, index) => [`${name}-${index}`, say]), [`${name}-dismissal`, dismissal.say]]));
  const replies = sessions.flatMap(({ turns, dismissal }) => [...turns, dismissal].map(({ reply }) => reply)).filter(Boolean);
  const rows = [];
  await converse({ output, spoken, replies }, async ({ capture, now, log, mark, pressed, speak, within, handedOff, start, finish, reply, settle }) => {
    for (const { name, standing, turns, dismissal } of sessions) {
      const opened = await start();
      let failure = null;
      let handOffs = 0;
      for (const [index, turn] of turns.entries()) {
        await sleep(Math.max(0, opened + turn.at - now()));
        const asked = now();
        await speak(`${name}-${index}`);
        if (await handedOff(asked, 20000)) {
          handOffs++;
          await reply(turn.reply, standing);
        }
        try { await settle(); } catch (error) { if (!(error instanceof SessionEnded)) throw error; failure = `ended before the dismissal, after turn ${index}: ${error.message}`; break; }
      }
      let delegated = false;
      if (!failure) {
        await sleep(Math.max(0, opened + dismissal.at - now()));
        const since = mark('dismissal', { name });
        await speak(`${name}-dismissal`);
        await within(30000, async () => {
          if (!delegated && framesOf(capture, 'delegate').some(({ at }) => at >= since)) {
            delegated = true;
            if (dismissal.reply) await reply(dismissal.reply, standing);
          }
          return !await pressed();
        });
        await finish();
        failure = dismissalFailure(capture, since, now());
      }
      const heard = hubReplies(capture).filter(({ at }) => at >= opened);
      const row = { name, minutes: Math.round((now() - opened) / 600) / 100, turns: turns.length, handOffs, delegated, repliesHeard: heard.filter(({ spoken }) => spoken).length, replies: heard.length, failure };
      log('ROW', JSON.stringify(row));
      rows.push(row);
    }
  });
  await writeFile(path.join(output, 'verdict.json'), JSON.stringify({ rows }, null, 2));
  const failures = rows.filter(({ failure }) => failure).map(({ name, failure }) => `${name}: ${failure}`);
  if (!failures.length) console.log(`PASS: all ${rows.length} recorded dismissals ended their session through the sign-off`);
  return failures;
}
