const VOCALIZATION = /\[[a-z]+\]/g;
const EVENTS = new Set(['session.started', 'input_transcript.added', 'output_transcript.added', 'delegation.created', 'session.context.append', 'session.context.appended', 'delegation.context.append', 'delegation.context.appended']);
const FIELDS = new Set(['type', 'raw', 'channel', 'delegation_item_id', 'content', 'start_ms', 'end_ms']);

export const eventText = (event) => event.item?.text ?? event.content?.map(({ text }) => text).join('') ?? '';

export function recordedRows(rt) {
  return rt.filter(({ dir, event }) => dir === 'state' || EVENTS.has(event.type)).map((row) => {
    const event = Object.fromEntries(Object.entries(row.event).filter(([key]) => FIELDS.has(key)));
    if (row.event.item) event.item = Object.fromEntries(Object.entries(row.event.item).filter(([key]) => ['id', 'text'].includes(key)));
    return { ...row, event };
  });
}

export const hubFrames = (capture) => capture.frames.filter((frame) => frame.verb === 'hub-end').map((frame) => ({ at: frame.at, ...JSON.parse(frame.text.slice(8)) }));

export function spokenBetween(capture, ch, from, to) {
  return capture.rt.filter((row) => row.ch === ch && row.dir === 'in' && row.at >= from && row.at <= to && row.event.type === 'output_transcript.added').map(({ event }) => eventText(event)).join('').replace(VOCALIZATION, '').replace(/\s{2,}/g, ' ').trim();
}
