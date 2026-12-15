import { mkdir, readFile, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { parseArgs } from 'node:util';
import { RATE } from '../docs/wake.js';
import { AUDIBLE, CUTS, assessLatency, audibleSpans, handOffs, repliesHeard, table, totals } from '../test/latency-measurements.js';
import { hubFrames, recordedRows } from '../test/live-capture.js';
import { rigSpeech, runRig } from './live-rig.mjs';
import { librispeechUtterances, noise, random, speechSpans } from './wake.mjs';

// A reply the page holds for the model's turn to end is not handed yet, so a reply waits from its arrival until the page records it spoken or not.
function unsettledReplies(capture, since) {
  const settled = new Set(capture.frames.flatMap(({ batch }) => batch?.events ?? []).filter(({ kind, name }) => kind === 'session' && /^hub-reply-(spoken|unspoken|dropped)$/.test(name)).map(({ detail }) => JSON.parse(detail).id));
  return hubFrames(capture).filter(({ at, id, commentary }) => at >= since && commentary.length && !settled.has(id)).length;
}

const { positionals: [outDir, ...inputs], values: { page, sessions, from, merge, force } } = parseArgs({ allowPositionals: true, options: { page: { type: 'string' }, sessions: { type: 'string', default: '3' }, from: { type: 'string', default: '0' }, merge: { type: 'boolean', default: false }, force: { type: 'boolean', default: false } } });
if (!outDir || !(Number(sessions) >= 1) || !(Number(from) >= 0) || (merge && !inputs.length)) throw new Error('usage: node scripts/latency-rig.mjs OUTPUT [SPEECH_JSON] [--page URL] [--sessions N>=1] [--from SESSION] [--force]\n       node scripts/latency-rig.mjs OUTPUT --merge RUN...');
const SESSIONS = Number(sessions);
const FROM = Number(from);
const RECORDED_PER_SESSION = 3;
const LEVEL_MS = 20;
const BARGE_AFTER_MS = 1000;
const CLOCK_PROBE_MS = 5000;
const MIN_AUDIO_CLOCK = 0.98;
const SPOKEN = {
  hello: 'Hello.',
  long: 'Ask the hub to read me the whole garden report.',
  stop: 'Wait, hold on a second.',
  listen: 'Now ask the hub for the full weather report.',
  thanks: 'Cool, great.',
};
const ECHO_DB = -30;
const ROOM = {
  echo: 10 ** (ECHO_DB / 20),
  floor: noise(10 * RATE, 0.002, random('room floor'), 'pink'),
  sounds: { clatter: noise(0.3 * RATE, 0.05, random('room clatter'), 'white'), swell: noise(RATE, 0.03, random('room swell'), 'brown') },
};
const SOUND_AFTER_MS = [2000, 5000];
const SHORT_REPLY = 'Noted.';
const LONG_REPLY_WORD = 'tomato';
const WEATHER_WORD = 'rain';
const WEATHER_REPLY = 'The weather report for the week: rain on Monday morning clearing by noon, a dry and windy Tuesday, fog on Wednesday until ten, then three warm days in a row with afternoon thunderstorms likely on Friday, and a cold front on Sunday that brings the first frost of the season to the low fields.';
const LONG_REPLY = 'The garden report is long this week. The tomatoes came in early and the vines are heavy with fruit, the basil bolted in the heat and has gone to seed, the squash has climbed over the north fence into the next yard, the beans need picking every second day, the compost pile is warm again after the rain, and the apple tree has dropped half its crop onto the path, so the wasps have found it.';

async function measure() {
  const speech = await rigSpeech(outDir, inputs[0], SPOKEN);
  const recorded = [];
  const seen = new Set();
  let skipped = 0;
  for (const utterance of await librispeechUtterances('test-clean')) {
    if (recorded.length === SESSIONS * RECORDED_PER_SESSION) break;
    const speaker = utterance.id.split('-')[0];
    if (seen.has(speaker)) continue;
    const audio = await utterance.audio();
    if (audio.length < 4 * RATE || audio.length > 9 * RATE) continue;
    seen.add(speaker);
    if (skipped++ < FROM * RECORDED_PER_SESSION) continue;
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
  const { capture } = await runRig({ outDir, speech, page, levelMs: LEVEL_MS, room: ROOM, extra: { spoken: SPOKEN, echoDb: ECHO_DB, recorded: recorded.map(({ key, text }) => ({ key, text })) } }, async ({ capture, now, sleep, mark, evaluate, drain, settle, quietRelay, tap, pressed }) => {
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
      await reply(WEATHER_REPLY);
      plan.push({ ch, key: 'listen', kind: 'hub', source: 'piper', text: SPOKEN.listen });
      const listened = mark('listen-start', { ch });
      await evaluate("__say('listen')");
      const until = now() + 60000;
      while (!speaking(ch, listened, WEATHER_WORD) && now() < until) { await drain(); await sleep(50); }
      const heard = now();
      for (const [index, key] of Object.keys(ROOM.sounds).entries()) {
        await sleep(heard + SOUND_AFTER_MS[index] - now());
        mark('sound', { ch, key });
        await evaluate(`__sound(${JSON.stringify(key)})`);
      }
      await settle(ch, now(), 3000, 60000);
      await repliesSettled();
      await quietFor(1500, 60000);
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

  const said = capture.said.filter(({ key }) => key in speech);
  const turns = plan.map((step) => {
    const at = said.shift();
    if (at?.key !== step.key) throw new Error(`microphone log out of step at ${step.key}`);
    return { ...step, sayAt: at.at, onsetAt: at.at + extent[step.key].onsetMs, offsetAt: at.at + extent[step.key].offsetMs };
  }).map((turn, index, all) => ({ ...turn, untilAt: all[index + 1]?.ch === turn.ch ? all[index + 1].sayAt : windows.find(({ ch }) => ch === turn.ch).end }));
  const audible = audibleSpans(capture.levels, LEVEL_MS).flatMap((span) => windows.filter(({ start, end }) => span.start >= start && span.start < end).map(({ ch }) => ({ ch, ...span })));
  return { levelMs: LEVEL_MS, echoDb: ECHO_DB, playback: capture.playback.filter(({ type }) => CUTS.includes(type)), threads: os.cpus().length, cpus: (await readFile('/proc/self/status', 'utf8')).match(/Cpus_allowed_list:\s*(\S+)/)[1], load, audioClock, signedOff, turns, audible, rt: recordedRows(capture.rt).filter(({ dir, event }) => dir === 'in' && ['input_transcript.added', 'output_transcript.added'].includes(event.type)), frames: [...handOffs(capture.frames), ...capture.frames.filter(({ verb }) => verb === 'hub').map(({ at, dir, verb, text }) => ({ at, dir, verb, text }))], said: capture.said.filter(({ key }) => key in speech), sessions: SESSIONS };
}

// Runs kept apart by the time limit on each, read as one: each run's sessions and times follow the last's.
const RUN_SPACING_MS = 1e7;
const TIMES = ['at', 'start', 'end', 'sayAt', 'onsetAt', 'offsetAt', 'untilAt'];
async function merged() {
  const runs = await Promise.all(inputs.map(async (dir) => JSON.parse(await readFile(path.join(dir, 'fixture.json'), 'utf8'))));
  let sessions = 0;
  const shifted = runs.map((run, index) => {
    const offset = sessions;
    sessions += run.sessions;
    const shift = (item) => ({ ...item, ...('ch' in item ? { ch: item.ch + offset } : {}), ...Object.fromEntries(TIMES.filter((key) => key in item).map((key) => [key, item[key] + index * RUN_SPACING_MS])) });
    return { ...run, signedOff: run.signedOff.map((ch) => ch + offset), ...Object.fromEntries(['playback', 'turns', 'audible', 'rt', 'frames', 'said'].map((key) => [key, run[key].map(shift)])) };
  });
  const joined = (key) => shifted.flatMap((run) => run[key]);
  const { levelMs, echoDb, threads, cpus } = runs[0];
  return { levelMs, echoDb, threads, cpus, sessions, ...Object.fromEntries(['playback', 'turns', 'audible', 'rt', 'frames', 'said', 'load', 'audioClock', 'signedOff'].map((key) => [key, joined(key)])) };
}

const fixture = merge ? await merged() : await measure();
await mkdir(outDir, { recursive: true });
await writeFile(path.join(outDir, 'fixture.json'), JSON.stringify(fixture, null, 2));
const rows = assessLatency(fixture);
const summary = totals(fixture);
const { signedOff, load, audioClock, sessions: sessionCount } = fixture;
const replies = repliesHeard(fixture);
const heard = (picked) => `${picked.filter((reply) => reply.heard).length} of ${picked.length}`;
await writeFile(path.join(outDir, 'results.json'), JSON.stringify({ rows, summary, replies, signedOff, load, audioClock, threads: fixture.threads, cpus: fixture.cpus }, null, 2));
const loads = [...load, ...audioClock].map(({ loadavg }) => loadavg[0]);
const rates = audioClock.map(({ rate }) => rate);
const markdown = `${table(summary)}\n\nOne-minute load average ${Math.min(...loads).toFixed(0)}–${Math.max(...loads).toFixed(0)} on ${fixture.threads} hardware threads (this process ran on CPUs ${fixture.cpus}); the page's audio clock ran at ${(Math.min(...rates) * 100).toFixed(1)}–${(Math.max(...rates) * 100).toFixed(1)}% of real time. The model said ${heard(replies)} hub replies before the next utterance began (${heard(replies.filter(({ id }) => id.startsWith('turn_')))} answering a turn the page handed off itself).${signedOff.length ? ` The model signed off unasked in ${signedOff.length} of ${sessionCount} sessions, ending their scripts early.` : ''}\n`;
await writeFile(path.join(outDir, 'results.md'), markdown);
console.log(markdown);
