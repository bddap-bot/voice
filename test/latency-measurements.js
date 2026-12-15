import { eventText, hubFrames } from './live-capture.js';

export const AUDIBLE = 0.01;
export const SPAN_GAP_MS = 600;
export const MIN_SPAN_MS = 100;
// What stops the speaker: the page discarding what plays, or its playback confirming a hold.
export const CUTS = ['clear', 'held'];
// How long after a turn's speech ends the page may still act on it, as Live's transcript of its last words arrives.
export const HEARD_FOR_MS = 3000;
// How far a stretch of speech may end before a stop and still count as cut by it.
const CUT_REACH_MS = 100;

export function audibleSpans(levels, levelMs) {
  const spans = [];
  for (const { at, rms } of levels) {
    if (rms <= AUDIBLE) continue;
    const last = spans.at(-1);
    if (last && at - levelMs - last.end <= SPAN_GAP_MS) last.end = at;
    else spans.push({ start: at - levelMs, end: at });
  }
  return spans.filter(({ start, end }) => end - start >= MIN_SPAN_MS);
}

const words = (text) => text.toLowerCase().replace(/[’']/g, '').replace(/-/g, ' ').match(/[a-z0-9]+/g) ?? [];

export function wordErrors(reference, hypothesis) {
  const ref = words(reference);
  const hyp = words(hypothesis);
  let row = Array.from({ length: hyp.length + 1 }, (_, j) => j);
  for (let i = 1; i <= ref.length; i++) {
    const next = [i];
    for (let j = 1; j <= hyp.length; j++) next[j] = Math.min(row[j] + 1, next[j - 1] + 1, row[j - 1] + (ref[i - 1] === hyp[j - 1] ? 0 : 1));
    row = next;
  }
  return { errors: row[hyp.length], words: ref.length };
}

// The hand-offs among a capture's frames, with the words each carried.
export const handOffs = (frames) => frames.filter(({ verb, dir }) => verb === 'delegate' && dir === 'out').map(({ at, dir, verb, text }) => ({ at, dir, verb, text: JSON.parse(text.slice(text.indexOf('\n') + 1)).text }));

export function assessLatency({ turns, audible, rt, frames }) {
  return turns.map((turn) => {
    const until = turn.untilAt;
    const spans = audible.filter((span) => span.ch === turn.ch);
    const heard = rt.filter((row) => row.ch === turn.ch && row.dir === 'in' && row.event.type === 'input_transcript.added' && row.at >= turn.sayAt && row.at < until).map(({ event }) => eventText(event)).join('').trim();
    const handed = frames.find((frame) => frame.verb === 'delegate' && frame.dir === 'out' && frame.at >= turn.onsetAt && frame.at < until);
    const carried = new Set(words(handed?.text ?? ''));
    const row = { ch: turn.ch, key: turn.key, planned: turn.kind, kind: turn.kind === 'barge' ? 'barge' : handed ? 'hub' : 'alone', source: turn.source, text: turn.text, heard, ...wordErrors(turn.text, heard), handOffMs: handed ? handed.at - turn.offsetAt : null, leftOut: handed ? words(heard).filter((word) => !carried.has(word)).length : null };
    if (turn.kind === 'barge') {
      const playing = spans.find((span) => span.start < turn.onsetAt && span.end > turn.onsetAt);
      return { ...row, stopMs: playing ? playing.end - turn.onsetAt : null };
    }
    const first = spans.find((span) => span.start > turn.onsetAt && span.start < until);
    return { ...row, firstAudioMs: first ? first.start - turn.offsetAt : null };
  });
}

// A stop of audible speech while no scripted turn was being said or heard: what the speaker hears as being cut off by nobody.
export function falseCuts({ turns, audible, playback }) {
  const spoken = (ch, at) => turns.some((turn) => turn.ch === ch && at >= turn.onsetAt && at <= turn.offsetAt + HEARD_FOR_MS);
  const cuts = [];
  for (const { start, end, ch } of audible) {
    const stop = playback.find(({ at }) => at >= start && at <= end + CUT_REACH_MS && !spoken(ch, at));
    if (stop) cuts.push({ ch, at: stop.at, type: stop.type });
  }
  const exposureMs = audible.reduce((sum, { ch, start, end }) => {
    let free = 0;
    for (let at = start; at < end; at += 20) if (!spoken(ch, at)) free += 20;
    return sum + free;
  }, 0);
  return { count: cuts.length, cuts, exposureMs };
}

export const totals = (fixture) => ({ ...summary(assessLatency(fixture)), falseCuts: falseCuts(fixture) });

const median = (values) => {
  const sorted = [...values].sort((a, b) => a - b);
  const mid = sorted.length >> 1;
  return sorted.length % 2 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
};

export function summarize(values) {
  const present = values.filter((value) => value !== null);
  if (!present.length) return { n: 0, missing: values.length };
  return { n: present.length, missing: values.length - present.length, median: median(present), min: Math.min(...present), max: Math.max(...present) };
}

export function summary(rows) {
  const of = (filter, field) => summarize(rows.filter(filter).map((row) => row[field]));
  const wer = (filter) => {
    const picked = rows.filter(filter);
    const words = picked.reduce((sum, row) => sum + row.words, 0);
    return { utterances: picked.length, words, errors: picked.reduce((sum, row) => sum + row.errors, 0), wer: words ? picked.reduce((sum, row) => sum + row.errors, 0) / words : null };
  };
  return {
    firstAudioAlone: of((row) => row.kind === 'alone', 'firstAudioMs'),
    firstAudioHub: of((row) => row.kind === 'hub', 'firstAudioMs'),
    handOff: of((row) => row.planned === 'hub', 'handOffMs'),
    leftOut: rows.filter((row) => row.planned === 'hub' && row.leftOut).length,
    bargeInStop: of((row) => row.kind === 'barge', 'stopMs'),
    werRecorded: wer((row) => row.source === 'librispeech'),
    werSynthesized: wer((row) => row.source === 'piper'),
  };
}

const seconds = (ms) => (ms / 1000).toFixed(2);
const spread = ({ n, missing, median, min, max }, unmeasured = 'with no audio before the next turn') => `${n ? `${seconds(median)} s (${seconds(min)}–${seconds(max)}), n=${n}` : 'none measured'}${missing ? `; ${missing} ${unmeasured}` : ''}`;
const rate = ({ wer, errors, words, utterances }) => `${(wer * 100).toFixed(1)}% (${errors}/${words} words, ${utterances} utterances)`;

export function table(totals) {
  const { count, exposureMs } = totals.falseCuts;
  return [
    '| measure | median (range), count |',
    '|---|---|',
    `| speech end → first audio, turn the model answers alone | ${spread(totals.firstAudioAlone)} |`,
    `| speech end → first audio, turn relayed to an instant hub | ${spread(totals.firstAudioHub)} |`,
    `| speech end → hand-off to the hub | ${spread(totals.handOff, 'never handed off')} |`,
    `| hand-offs missing a word Live heard of their turn | ${totals.leftOut} of ${totals.handOff.n} |`,
    `| barge-in onset → speaker silent | ${spread(totals.bargeInStop, 'with the speaker already quiet at the onset')} |`,
    `| speaker stopped with no one speaking | ${count} in ${seconds(exposureMs)} s of speech played with no one speaking |`,
    `| WER, recorded read speech (LibriSpeech test-clean) | ${rate(totals.werRecorded)} |`,
    `| WER, synthesized scripted lines | ${rate(totals.werSynthesized)} |`,
  ].join('\n');
}

const REPLY_WINDOW_MS = 25000;

// A hub reply is heard when the model, after the reply reaches the page and before the microphone plays the next utterance, says one of the reply's words of five letters or more.
export function repliesHeard(capture) {
  const output = capture.rt.filter(({ dir, event }) => dir === 'in' && event.type === 'output_transcript.added');
  return hubFrames(capture).filter(({ commentary }) => commentary.length).map((hub) => {
    const marks = words(hub.commentary.join(' ')).filter((word) => word.length >= 5);
    const until = Math.min(capture.said.find(({ at }) => at > hub.at)?.at ?? Infinity, hub.at + REPLY_WINDOW_MS);
    const spoken = output.filter(({ at }) => at > hub.at && at < until).map(({ event }) => eventText(event)).join('');
    return { id: hub.id, reply: hub.commentary[0], heard: words(spoken).some((word) => marks.includes(word)), spoken };
  });
}
