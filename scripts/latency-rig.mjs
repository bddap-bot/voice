import { readFile, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { parseArgs } from 'node:util';
import { RATE } from '../docs/wake.js';
import { AUDIBLE, assessLatency, audibleSpans, repliesHeard, summary, table } from '../test/latency-measurements.js';
import { hubFrames, recordedRows } from '../test/live-capture.js';
import { rigSpeech, runRig } from './live-rig.mjs';
import { librispeechUtterances, speechSpans } from './wake.mjs';

// A reply the page holds for the model's turn to end is not handed yet, so a reply waits from its arrival until the page records it spoken or not.
function unsettledReplies(capture, since) {
  const settled = new Set(capture.frames.flatMap(({ batch }) => batch?.events ?? []).filter(({ kind, name }) => kind === 'session' && /^hub-reply-(spoken|unspoken|dropped)$/.test(name)).map(({ detail }) => JSON.parse(detail).id));
  return hubFrames(capture).filter(({ at, id, commentary }) => at >= since && commentary.length && !settled.has(id)).length;
}

const { positionals: [outDir, speechFile], values: { page, sessions, force } } = parseArgs({ allowPositionals: true, options: { page: { type: 'string' }, sessions: { type: 'string', default: '3' }, force: { type: 'boolean', default: false } } });
if (!outDir || !(Number(sessions) >= 1)) throw new Error('usage: node scripts/latency-rig.mjs OUTPUT [SPEECH_JSON] [--page URL] [--sessions N>=1] [--force]');
const SESSIONS = Number(sessions);
const RECORDED_PER_SESSION = 3;
const LEVEL_MS = 20;
const BARGE_AFTER_MS = 1000;
const CLOCK_PROBE_MS = 5000;
const MIN_AUDIO_CLOCK = 0.98;
const SPOKEN = {
  hello: 'Hello.',
  long: 'Ask the hub to read me the whole garden report.',
  stop: 'Wait, hold on a second.',
  thanks: 'Cool, great.',
};
const SHORT_REPLY = 'Noted.';
const LONG_REPLY_WORD = 'tomato';
const LONG_REPLY = 'The garden report is long this week. The tomatoes came in early and the vines are heavy with fruit, the basil bolted in the heat and has gone to seed, the squash has climbed over the north fence into the next yard, the beans need picking every second day, the compost pile is warm again after the rain, and the apple tree has dropped half its crop onto the path, so the wasps have found it.';

const speech = await rigSpeech(outDir, speechFile, SPOKEN);
const recorded = [];
const seen = new Set();
for (const utterance of await librispeechUtterances('test-clean')) {
  if (recorded.length === SESSIONS * RECORDED_PER_SESSION) break;
  const speaker = utterance.id.split('-')[0];
  if (seen.has(speaker)) continue;
  const audio = await utterance.audio();
  if (audio.length < 4 * RATE || audio.length > 9 * RATE) continue;
  seen.add(speaker);
  recorded.push({ key: `libri-${utterance.id}`, text: utterance.text, audio });
  speech[`libri-${utterance.id}`] = { text: utterance.text, audio: Buffer.from(audio.buffer, audio.byteOffset, audio.byteLength).toString('base64') };
}
if (recorded.length < SESSIONS * RECORDED_PER_SESSION) throw new Error('not enough LibriSpeech utterances');

// Where speech sits inside each clip, so onset and offset are the voice's own, not the clip's padding.
const extent = Object.fromEntries(Object.entries(speech).map(([key, { audio }]) => {
  const bytes = Buffer.from(audio, 'base64');
  const spans = speechSpans(new Float32Array(bytes.buffer, bytes.byteOffset, bytes.byteLength / 4), 0.5);
  return [key, { onsetMs: spans[0].start / RATE * 1000, offsetMs: spans.at(-1).end / RATE * 1000 }];
}));

const plan = [];
const load = [];
const windows = [];
const audioClock = [];
const signedOff = [];
const { capture } = await runRig({ outDir, speech, page, levelMs: LEVEL_MS, extra: { spoken: SPOKEN, recorded: recorded.map(({ key, text }) => ({ key, text })) } }, async ({ capture, now, sleep, mark, evaluate, drain, settle, quietRelay, tap, pressed }) => {
  const speaking = (ch, since, word) => capture.rt.some(({ at, ch: c, dir, event }) => c === ch && dir === 'in' && at >= since && event.type === 'output_transcript.added' && event.item?.text?.toLowerCase().includes(word));
  const quietFor = async (ms, max) => {
    const dl = now() + max;
    while (now() < dl) {
      await drain();
      const last = capture.levels.findLast(({ rms }) => rms > AUDIBLE)?.at ?? 0;
      if (now() - last > ms) return;
      await sleep(100);
    }
  };
  async function probeClock() {
    const rate = await evaluate(`(async () => { const context = new AudioContext(); await context.resume(); const wall = performance.now(), audio = context.currentTime; await new Promise((resolve) => setTimeout(resolve, ${CLOCK_PROBE_MS})); const rate = (context.currentTime - audio) * 1000 / (performance.now() - wall); await context.close(); return rate; })()`);
    audioClock.push({ at: now(), rate, loadavg: os.loadavg() });
    mark('audio-clock', { rate });
    if (rate < MIN_AUDIO_CLOCK && !force) throw new Error(`the page's audio clock ran at ${(rate * 100).toFixed(0)}% of real time; the host is too busy for the figures to mean anything (--force runs anyway)`);
  }
  const reply = (text) => evaluate(`globalThis.__autoReply = ${JSON.stringify(text)}`);
  // A listener waits for an answer before speaking again; the page settles each reply it hands the model as spoken or not within 20 s.
  const repliesSettled = async () => {
    const dl = now() + 25000;
    while (now() < dl && unsettledReplies(capture, dl - 50000)) { await drain(); await sleep(100); }
  };
  await evaluate(`{ let seen = null; setInterval(() => { const request = globalThis.__lastHubRequest; if (request && request !== seen && globalThis.__autoReply) { seen = request; __deliverHubReply(globalThis.__autoReply, 'auto-' + Date.now()); } }, 10); }`);
  async function turn(ch, key, kind, source) {
    load.push({ at: now(), loadavg: os.loadavg() });
    plan.push({ ch, key, kind, source, text: speech[key].text });
    const start = mark(`${key}-start`, { ch });
    await evaluate(`__say(${JSON.stringify(key)})`);
    await settle(ch, start, 3000, 30000);
    await repliesSettled();
    await quietFor(1500, 30000);
  }
  async function session(ch) {
    await reply(SHORT_REPLY);
    await turn(ch, 'hello', 'alone', 'piper');
    for (const { key } of recorded.slice(ch * RECORDED_PER_SESSION, (ch + 1) * RECORDED_PER_SESSION)) await turn(ch, key, 'hub', 'librispeech');
    await reply(LONG_REPLY);
    plan.push({ ch, key: 'long', kind: 'hub', source: 'piper', text: SPOKEN.long });
    const asked = mark('long-start', { ch });
    await evaluate("__say('long')");
    const dl = now() + 60000;
    while (!speaking(ch, asked, LONG_REPLY_WORD) && now() < dl) { await drain(); await sleep(50); }
    const read = now();
    while (!capture.levels.some(({ at, rms }) => at >= read && rms > AUDIBLE) && now() < read + 5000) { await drain(); await sleep(50); }
    mark('reading', { ch, transcript: read < dl, audible: capture.levels.some(({ at, rms }) => at >= read && rms > AUDIBLE) });
    await sleep(BARGE_AFTER_MS);
    await reply(SHORT_REPLY);
    plan.push({ ch, key: 'stop', kind: 'barge', source: 'piper', text: SPOKEN.stop });
    mark('stop-start', { ch });
    await evaluate("__say('stop')");
    await settle(ch, now(), 3000, 30000);
    await repliesSettled();
    await quietFor(1500, 30000);
    await turn(ch, 'thanks', 'alone', 'piper');
  }
  for (let ch = 0; ch < SESSIONS; ch++) {
    await probeClock();
    await quietRelay();
    await tap(`session-${ch}`, ch, true);
    const opened = now();
    await settle(ch, 0, 3000, 15000);
    await quietFor(1500, 30000);
    // The model ends a session on its own sign-off, sometimes unasked; that ends this session's script, not the run.
    try { await session(ch); } catch (error) { if (!/ended itself/.test(error.message)) throw error; signedOff.push(ch); mark('signed-off', { ch }); }
    if (await pressed()) await tap(`session-${ch}`, ch, false);
    else await quietFor(1500, 30000);
    windows.push({ ch, start: opened, end: now() });
  }
  await probeClock();
  load.push({ at: now(), loadavg: os.loadavg() });
});

const said = [...capture.said];
const turns = plan.map((step) => {
  const at = said.shift();
  if (at?.key !== step.key) throw new Error(`microphone log out of step at ${step.key}`);
  return { ...step, sayAt: at.at, onsetAt: at.at + extent[step.key].onsetMs, offsetAt: at.at + extent[step.key].offsetMs };
}).map((turn, index, all) => ({ ...turn, untilAt: all[index + 1]?.ch === turn.ch ? all[index + 1].sayAt : windows.find(({ ch }) => ch === turn.ch).end }));
const audible = audibleSpans(capture.levels, LEVEL_MS).flatMap((span) => windows.filter(({ start, end }) => span.start >= start && span.start < end).map(({ ch }) => ({ ch, ...span })));
const fixture = { levelMs: LEVEL_MS, threads: os.cpus().length, cpus: (await readFile('/proc/self/status', 'utf8')).match(/Cpus_allowed_list:\s*(\S+)/)[1], load, audioClock, signedOff, turns, audible, rt: recordedRows(capture.rt).filter(({ dir, event }) => dir === 'in' && ['input_transcript.added', 'output_transcript.added'].includes(event.type)), frames: capture.frames.filter(({ verb }) => ['delegate', 'hub'].includes(verb)).map(({ at, dir, verb, text }) => ({ at, dir, verb, ...(verb === 'hub' ? { text } : {}) })), said: capture.said };
await writeFile(path.join(outDir, 'fixture.json'), JSON.stringify(fixture, null, 2));
const replies = repliesHeard(fixture);
const heard = (picked) => `${picked.filter((reply) => reply.heard).length} of ${picked.length}`;
const rows = assessLatency(fixture);
const totals = summary(rows);
await writeFile(path.join(outDir, 'results.json'), JSON.stringify({ rows, summary: totals, replies, signedOff, load, audioClock, threads: fixture.threads, cpus: fixture.cpus }, null, 2));
const loads = [...load, ...audioClock].map(({ loadavg }) => loadavg[0]);
const rates = audioClock.map(({ rate }) => rate);
const markdown = `${table(totals)}\n\nOne-minute load average ${Math.min(...loads).toFixed(0)}–${Math.max(...loads).toFixed(0)} on ${fixture.threads} hardware threads (this process ran on CPUs ${fixture.cpus}); the page's audio clock ran at ${(Math.min(...rates) * 100).toFixed(1)}–${(Math.max(...rates) * 100).toFixed(1)}% of real time. The model said ${heard(replies)} hub replies before the next utterance began (${heard(replies.filter(({ id }) => id.startsWith('turn_')))} answering a turn the page handed off itself).${signedOff.length ? ` The model signed off unasked in ${signedOff.length} of ${SESSIONS} sessions, ending their scripts early.` : ''}\n`;
await writeFile(path.join(outDir, 'results.md'), markdown);
console.log(markdown);
