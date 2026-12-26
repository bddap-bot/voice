import { writeFile } from 'node:fs/promises';
import path from 'node:path';
import { NAME, WAKE_PHRASE } from '../../docs/identity.js';
import { closedBy, framesOf, hubReplies, pageErrors } from '../../test/live-capture.js';
import { sleep } from '../drive.mjs';
import { converse } from '../live.mjs';
import { HELD_OUT_SENTENCES } from '../wake.mjs';

export const usage = 'OUTPUT';
export const options = {};
const ORDINARY = Object.fromEntries(HELD_OUT_SENTENCES.slice(0, 8).map((text, index) => [`ordinary-${index}`, text]));
const SPOKEN = { ...ORDINARY, wake: WAKE_PHRASE, answered: 'Ask the hub for the current test beacon status.', unanswered: 'Now ask the hub how long the beacon has been running.', sleep: `${NAME}, go to sleep.` };
const REPLY = 'The test beacon is green and has seventeen readings waiting.';

export async function run({ output }) {
  const failures = [];
  await converse({ output, spoken: SPOKEN, replies: [REPLY] }, async ({ capture, now, mark, within, pressed, speak, errors, handedOff, opened, closed, reply, settle }) => {
    for (const key of Object.keys(ORDINARY)) { await speak(key); await sleep(1000); }
    await sleep(3000);
    const woken = now();
    if (await within(0, () => capture.spotter.some(({ wake }) => wake))) return failures.push('ordinary speech woke the page');
    for (let attempt = 1; !await pressed() && attempt <= 3; attempt++) {
      mark('wake', { attempt });
      await speak('wake');
      if (await within(6000, () => capture.spotter.some(({ wake, at }) => wake && at >= woken))) break;
    }
    if (!capture.spotter.some(({ wake, at }) => wake && at >= woken)) return failures.push('the wake phrase did not fire');
    await opened(woken);
    await settle(2000, 15000);

    const asked = mark('answered');
    await speak('answered');
    if (!await handedOff(asked, 30000)) return failures.push('the request never reached the hub');
    await reply(REPLY);
    await settle();
    const [heard] = hubReplies(capture);
    mark('reply', heard);
    if (!heard.spoken) failures.push(`the reply was not heard whole: ${JSON.stringify(heard)}`);

    const pending = mark('unanswered');
    await speak('unanswered');
    if (!await handedOff(pending, 30000)) return failures.push('the second request never reached the hub');
    await settle();
    const handOffs = framesOf(capture, 'delegate').length;
    const dismissed = mark('sleep');
    await speak('sleep');
    if (!await closed(60000)) return failures.push('the request to sleep left the session open');
    const cause = closedBy(capture, dismissed);
    if (cause !== 'sign-off') failures.push(`the request to sleep ended the session by ${cause}, not the sign-off`);
    if (framesOf(capture, 'delegate').length !== handOffs) failures.push('the request to sleep went to the hub');
    failures.push(...[...errors, ...pageErrors(capture)].map((error) => `page error: ${error}`));
  });
  await writeFile(path.join(output, 'verdict.json'), JSON.stringify({ failures }, null, 2));
  if (!failures.length) console.log('PASS: ordinary speech left the page asleep, the wake phrase opened a session, its request was answered aloud, and a request to sleep ended it on the sign-off');
  return failures;
}
