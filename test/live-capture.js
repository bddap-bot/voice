export const AUDIBLE = 0.01;
// Speech holds a word at least this long, so a reply the page reports spoken over less sound was not heard.
const AUDIBLE_PER_WORD_MS = 100;

export const wordsOf = (text) => text.toLowerCase().replace(/[’']/g, '').replace(/-/g, ' ').match(/[a-z0-9]+/g) ?? [];
export function median(values) {
  if (!values.length) return null;
  const sorted = [...values].sort((a, b) => a - b);
  const middle = sorted.length >> 1;
  return sorted.length % 2 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2;
}
const body = ({ text }) => JSON.parse(text.slice(text.indexOf('\n') + 1));

// The bodies of a capture's frames of one verb, each with the time it passed.
export const framesOf = (capture, verb) => capture.frames.filter((frame) => frame.verb === verb).map((frame) => ({ ...body(frame), at: frame.at }));

// What the page itself recorded, as it sent it to the relay, each resent batch counted once.
function telemetry(capture, wanted) {
  const batches = new Map(framesOf(capture, 'telemetry').map(({ batch_id, events }) => [batch_id, events]));
  return [...batches.values()].flat().filter(({ kind }) => kind === wanted);
}
export const sessionRecords = (capture) => telemetry(capture, 'session').map(({ name, detail, at }) => ({ name, detail, at: at - capture.t0 }));
export const pageErrors = (capture) => telemetry(capture, 'error').map(({ message }) => message);

// Why the page ended its session in a window, by its own record; null while it has not. A renewal closes a call, not the session.
export const closedBy = (capture, from, to = Infinity) => sessionRecords(capture).find(({ name, detail, at }) => name === 'close' && detail !== 'renewed' && at >= from && at <= to)?.detail ?? null;

// Whether every reply sent has been played, dropped or declined.
export function repliesSettled(capture) {
  const settled = new Set([...framesOf(capture, 'hub-heard'), ...framesOf(capture, 'hub-ack').filter(({ unspoken }) => unspoken)].map(({ stamp }) => stamp));
  return framesOf(capture, 'hub-end').every(({ stamp, commentary }) => !commentary.length || settled.has(stamp));
}

// Each hub reply and what became of it: the page's receipt, and how long the speaker was audible between the reply's turn to play and that receipt. `spoken` needs both.
export function hubReplies(capture) {
  const receipts = framesOf(capture, 'hub-heard');
  const acks = framesOf(capture, 'hub-ack');
  return framesOf(capture, 'hub-end').filter(({ commentary }) => commentary.length).map(({ at, id, stamp, commentary }) => {
    const text = commentary.join(' ');
    const receipt = receipts.find((heard) => heard.stamp === stamp);
    const unspoken = acks.find((ack) => ack.stamp === stamp)?.unspoken;
    const from = Math.max(at, ...receipts.filter((heard) => heard.at < receipt?.at).map((heard) => heard.at));
    const audibleMs = receipt ? capture.levels.filter((level) => level.rms > AUDIBLE && level.at > from && level.at <= receipt.at + capture.levelMs).length * capture.levelMs : 0;
    const said = receipt?.said ?? '';
    const whole = receipt?.heard === 'spoken' && wordsOf(said).join(' ') === wordsOf(text).join(' ');
    return { id, at, text, heard: receipt?.heard ?? (unspoken ? 'unspoken' : null), said, reason: receipt?.reason ?? unspoken ?? null, audibleMs, spoken: whole && audibleMs >= wordsOf(text).length * AUDIBLE_PER_WORD_MS };
  });
}
