import { readFile, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { constants } from '../../docs/own-core.js';
import { assessLatency, audibleSpans, table, totals } from '../../test/latency-measurements.js';
import { AUDIBLE, framesOf, hubReplies, sessionRecords } from '../../test/live-capture.js';
import { sleep } from '../drive.mjs';
import { converse } from '../live.mjs';
import { librispeechUtterances, noise, random, speechSpans } from '../wake.mjs';

export const usage = 'OUTPUT [--sessions N] [--from SESSION] [--force]\n       node scripts/rig.mjs latency OUTPUT --merge RUN [--merge RUN]...';
export const options = { sessions: { type: 'string', default: '3', least: 1 }, from: { type: 'string', default: '0', least: 0 }, merge: { type: 'string', multiple: true }, force: { type: 'boolean', default: false } };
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
  floor: noise(10 * constants.rate, 0.002, random('room floor'), 'pink'),
  sounds: { clatter: noise(0.3 * constants.rate, 0.05, random('room clatter'), 'white'), swell: noise(constants.rate, 0.03, random('room swell'), 'brown') },
};
const SOUND_AFTER_MS = [2000, 5000];
const SHORT_REPLY = 'Noted.';
const WEATHER_REPLY = 'The weather report for the week: rain on Monday morning clearing by noon, a dry and windy Tuesday, fog on Wednesday until ten, then three warm days in a row with afternoon thunderstorms likely on Friday, and a cold front on Sunday that brings the first frost of the season to the low fields.';
const LONG_REPLY = 'The garden report is long this week. The tomatoes came in early and the vines are heavy with fruit, the basil bolted in the heat and has gone to seed, the squash has climbed over the north fence into the next yard, the beans need picking every second day, the compost pile is warm again after the rain, and the apple tree has dropped half its crop onto the path, so the wasps have found it.';

async function measure({ output, sessions, from, force }) {
  const recorded = [];
  const speakers = new Set();
  let skipped = 0;
  for (const utterance of await librispeechUtterances('test-clean')) {
    if (recorded.length === sessions * RECORDED_PER_SESSION) break;
    const speaker = utterance.id.split('-')[0];
    if (speakers.has(speaker)) continue;
    const audio = await utterance.audio();
    if (audio.length < 4 * constants.rate || audio.length > 9 * constants.rate) continue;
    speakers.add(speaker);
    if (skipped++ < from * RECORDED_PER_SESSION) continue;
    recorded.push({ key: `libri-${utterance.id}`, text: utterance.text, audio });
  }
  if (recorded.length < sessions * RECORDED_PER_SESSION) throw new Error('not enough LibriSpeech utterances');

  const plan = [];
  const load = [];
  const windows = [];
  const audioClock = [];
  const signedOff = [];
  const { capture, clips } = await converse({ output, levelMs: LEVEL_MS, room: ROOM, spoken: SPOKEN, recorded: Object.fromEntries(recorded.map(({ key, audio }) => [key, audio])), replies: [SHORT_REPLY, LONG_REPLY, WEATHER_REPLY] }, async ({ capture, now, mark, evaluate, within, speak, handedOff, start, finish, settle }) => {
    async function probeClock() {
      const rate = await evaluate(`(async () => { const context = new AudioContext(); await context.resume(); const wall = performance.now(), audio = context.currentTime; await new Promise((resolve) => setTimeout(resolve, ${CLOCK_PROBE_MS})); const rate = (context.currentTime - audio) * 1000 / (performance.now() - wall); await context.close(); return rate; })()`);
      audioClock.push({ rate, loadavg: os.loadavg() });
      mark('audio-clock', { rate });
      if (rate < MIN_AUDIO_CLOCK && !force) throw new Error(`the page's audio clock ran at ${(rate * 100).toFixed(0)}% of real time; the host is too busy for the figures to mean anything (--force runs anyway)`);
    }
    const answer = (text) => evaluate(`__hub.answer = ${JSON.stringify(text)}`);
    async function utter(ch, key, kind, source, text) {
      load.push({ loadavg: os.loadavg() });
      plan.push({ ch, key, kind, source, text });
      const since = mark(key, { ch });
      await speak(key);
      return since;
    }
    async function turn(...step) {
      const since = await utter(...step);
      if (step[2] === 'hub') await handedOff(since, 30000);
      await settle();
    }
    // Asks for a long report and returns once the speaker is audible reading it, or never was.
    async function report(ch, key, text) {
      await answer(text);
      const since = await utter(ch, key, 'hub', 'piper', SPOKEN[key]);
      const reading = () => framesOf(capture, 'hub-end').findLast(({ at }) => at >= since);
      await within(60000, () => reading() && capture.levels.some(({ at, rms }) => at > reading().at && rms > AUDIBLE));
      await answer(SHORT_REPLY);
    }
    async function session(ch) {
      await answer(SHORT_REPLY);
      await turn(ch, 'hello', 'alone', 'piper', SPOKEN.hello);
      for (const { key, text } of recorded.slice(ch * RECORDED_PER_SESSION, (ch + 1) * RECORDED_PER_SESSION)) await turn(ch, key, 'hub', 'librispeech', text);
      await report(ch, 'long', LONG_REPLY);
      await sleep(BARGE_AFTER_MS);
      await turn(ch, 'stop', 'barge', 'piper', SPOKEN.stop);
      await report(ch, 'listen', WEATHER_REPLY);
      const reading = now();
      for (const [index, key] of Object.keys(ROOM.sounds).entries()) {
        await sleep(reading + SOUND_AFTER_MS[index] - now());
        mark('sound', { ch, key });
        await speak(key);
      }
      await settle();
      await turn(ch, 'thanks', 'alone', 'piper', SPOKEN.thanks);
    }
    for (let ch = 0; ch < sessions; ch++) {
      await probeClock();
      const opened = await start();
      // The model ends a session on its own sign-off, sometimes unasked; that ends this session's script, not the run.
      try { await settle(2000, 10000); await session(ch); } catch (error) { if (error.by !== 'sign-off') throw error; signedOff.push(ch); mark('signed-off', { ch }); }
      await finish();
      windows.push({ ch, start: opened, end: now() });
    }
    await probeClock();
  });

  // Where speech sits inside each clip, so onset and offset are the voice's own, not the clip's padding.
  const extent = (key) => {
    const spans = speechSpans(clips[key], 0.5);
    return { onsetMs: spans[0].start / constants.rate * 1000, offsetMs: spans.at(-1).end / constants.rate * 1000 };
  };
  const said = capture.said.filter(({ key }) => !(key in ROOM.sounds));
  const turns = plan.map((step, index) => {
    if (said[index]?.key !== step.key) throw new Error(`microphone log out of step at ${step.key}`);
    const { at } = said[index];
    const { onsetMs, offsetMs } = extent(step.key);
    return { ...step, sayAt: at, onsetAt: at + onsetMs, offsetAt: at + offsetMs };
  }).map((turn, index, all) => ({ ...turn, untilAt: all[index + 1]?.ch === turn.ch ? all[index + 1].sayAt : windows.find(({ ch }) => ch === turn.ch).end }));
  const audible = audibleSpans(capture.levels, LEVEL_MS).flatMap((span) => windows.filter(({ start, end }) => span.start >= start && span.start < end).map(({ ch }) => ({ ch, ...span })));
  // What stops the speaker: the page dropping a reply, or its playback confirming a hold.
  const stops = [...framesOf(capture, 'speech-cancel').map(({ at }) => ({ at, type: 'cancel' })), ...sessionRecords(capture).filter(({ name }) => name === 'barge-pause').map(({ at }) => ({ at, type: 'pause' }))].sort((a, b) => a.at - b.at);
  return {
    sessions, echoDb: ECHO_DB, threads: os.cpus().length, cpus: (await readFile('/proc/self/status', 'utf8')).match(/Cpus_allowed_list:\s*(\S+)/)[1], load, audioClock, signedOff,
    turns, audible, stops, replies: hubReplies(capture),
    transcript: capture.events.filter(({ dir, event }) => dir === 'in' && event.type === 'input_transcript.added').map(({ at, event }) => ({ at, text: event.item.text })),
    handOffs: framesOf(capture, 'delegate').map(({ at, text }) => ({ at, text })),
  };
}

// Runs kept apart by the time limit on each, read as one: each run's sessions and times follow the last's.
const RUN_SPACING_MS = 1e7;
const TIMES = ['at', 'start', 'end', 'sayAt', 'onsetAt', 'offsetAt', 'untilAt'];
async function merged(directories) {
  const runs = await Promise.all(directories.map(async (directory) => JSON.parse(await readFile(path.join(directory, 'fixture.json'), 'utf8'))));
  let sessions = 0;
  const shifted = runs.map((run, index) => {
    const offset = sessions;
    sessions += run.sessions;
    const shift = (item) => ({ ...item, ...('ch' in item ? { ch: item.ch + offset } : {}), ...Object.fromEntries(TIMES.filter((key) => key in item).map((key) => [key, item[key] + index * RUN_SPACING_MS])) });
    return { ...run, signedOff: run.signedOff.map((ch) => ch + offset), ...Object.fromEntries(['turns', 'audible', 'stops', 'replies', 'transcript', 'handOffs'].map((key) => [key, run[key].map(shift)])) };
  });
  return { ...runs[0], sessions, ...Object.fromEntries(['turns', 'audible', 'stops', 'replies', 'transcript', 'handOffs', 'load', 'audioClock', 'signedOff'].map((key) => [key, shifted.flatMap((run) => run[key])])) };
}

export async function run({ output, merge, ...run }) {
  const fixture = merge ? await merged(merge) : await measure({ output, ...run });
  await writeFile(path.join(output, 'fixture.json'), JSON.stringify(fixture, null, 2));
  const summary = totals(fixture);
  const { signedOff, load, audioClock, threads, cpus } = fixture;
  await writeFile(path.join(output, 'results.json'), JSON.stringify({ rows: assessLatency(fixture), summary, signedOff, load, audioClock, threads, cpus }, null, 2));
  const loads = [...load, ...audioClock].map(({ loadavg }) => loadavg[0]);
  const rates = audioClock.map(({ rate }) => rate * 100);
  const markdown = `${table(summary)}\n\nOne-minute load average ${Math.min(...loads).toFixed(0)}–${Math.max(...loads).toFixed(0)} on ${threads} hardware threads (this process ran on CPUs ${cpus}); the page's audio clock ran at ${Math.min(...rates).toFixed(1)}–${Math.max(...rates).toFixed(1)}% of real time.${signedOff.length ? ` The model signed off unasked in ${signedOff.length} of ${fixture.sessions} sessions, ending their scripts early.` : ''}\n`;
  await writeFile(path.join(output, 'results.md'), markdown);
  console.log(markdown);
  return [];
}
