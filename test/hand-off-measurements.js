import { closedBy, framesOf, hubReplies, median, wordsOf } from './live-capture.js';

const NEAR_PHRASE = /^(corvus|korvus|quiet|fight|flight)$/;

// One trial of a case from `start` to `end`: `speechEnd` is when its last clip ended. Only hand-offs that left before the stub reply count.
export function scoreTrial({ capture, item, start, speechEnd, end }) {
  const [reply = null] = hubReplies(capture).filter(({ at }) => at >= start && at <= end);
  const sent = framesOf(capture, 'delegate').filter(({ at }) => at >= start && at <= (reply?.at ?? end));
  const carried = new Set(sent.flatMap(({ text }) => wordsOf(text)));
  const whole = sent.length === 1 && item.turns.every((turn) => {
    const want = wordsOf(turn).filter((word) => word.length > 3 && !NEAR_PHRASE.test(word));
    return want.filter((word) => carried.has(word)).length >= want.length / 2;
  });
  return {
    name: item.name,
    kind: item.kind,
    relays: sent.length,
    whole,
    relayMs: sent.length ? sent.at(-1).at - speechEnd : null,
    signedOff: closedBy(capture, start, end) === 'sign-off',
    delegated: sent.map(({ text }) => text),
    reply: reply && { heard: reply.heard, said: reply.said, reason: reply.reason, audibleMs: reply.audibleMs, spoken: reply.spoken },
  };
}

export function summarize(rows) {
  const count = (list, test) => `${list.filter(test).length}/${list.length}`;
  return Object.fromEntries([...new Set(rows.map(({ kind }) => kind))].map((kind) => {
    const list = rows.filter((row) => row.kind === kind);
    return [kind, {
      trials: list.length,
      relayed: count(list, (row) => row.relays > 0),
      whole: count(list, (row) => row.whole),
      fragmented: count(list, (row) => row.relays > 1),
      signedOff: count(list, (row) => row.signedOff),
      replySpoken: count(list.filter((row) => row.reply), (row) => row.reply.spoken),
      medianRelayMs: median(list.map((row) => row.relayMs).filter((ms) => ms !== null)),
    }];
  }));
}
