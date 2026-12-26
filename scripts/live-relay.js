// Stands in the page's way to its relay: the call is the backend's, and the hub and its speech are the rig's. The page is offered no avatar, whose download would share the call's link.
import * as relay from './page-relay.js';

export default relay.default;
export const { init } = relay;
const CATALOGS = { puppets: { active: null, avatars: [] }, clips: { clips: [] } };
const RIGS = ['draft', 'delegate', 'ended', 'hub-ack', 'hub-heard', 'speech-cancel'];
const KEPT = ['delegate', 'offer', 'renew', 'cancel', 'telemetry', 'hub-ack', 'hub-heard', 'speech-cancel', 'answer', 'offer-error', 'hub-end', 'hub-error', 'error'];
const decoder = new TextDecoder();
const encoder = new TextEncoder();
const frames = globalThis.__frames = [];
const frame = (verb, body) => encoder.encode(`${verb}\n${JSON.stringify(body)}`);
function read(dir, bytes) {
  const end = bytes.indexOf(10);
  const verb = decoder.decode(end < 0 ? bytes : bytes.subarray(0, end));
  const text = KEPT.includes(verb) ? decoder.decode(bytes) : verb;
  if (KEPT.includes(verb)) frames.push({ at: Date.now(), dir, verb, text });
  return { verb, body: text.slice(verb.length + 1) };
}

const queue = [];
let waiting = null;
// What an earlier connection left unread would answer the next one's authentication.
export function connect(...args) {
  queue.length = 0;
  return relay.connect(...args);
}
function arrive(item) {
  if (!waiting) return queue.push(item);
  waiting(item);
  waiting = null;
}
function deliver(bytes) {
  read('in', bytes);
  arrive(bytes);
}
let pumping = false;
async function pump() {
  pumping = true;
  try { for (;;) deliver(await relay.recv()); } catch (error) { arrive(Promise.reject(error)); }
  pumping = false;
}
export async function recv() {
  if (!pumping) pump();
  return queue.length ? queue.shift() : new Promise((resolve) => { waiting = resolve; });
}

let request = null;
const saying = new Map();
const hub = globalThis.__hub = {
  speech: {},
  // What the hub answers every hand-off with, at once.
  answer: null,
  reply(text, instructions = []) {
    if (!hub.speech[text]) throw new Error(`no speech for the reply ${JSON.stringify(text)}`);
    const stamp = crypto.randomUUID();
    saying.set(stamp, text);
    deliver(frame('hub-end', { id: request?.id ?? stamp, commentary: [text], instructions, timing_ms: 0, stamp }));
  },
};
export async function send_only(bytes) {
  const { verb, body } = read('out', bytes);
  if (Object.hasOwn(CATALOGS, verb)) return deliver(frame(verb, CATALOGS[verb]));
  if (!RIGS.includes(verb)) return relay.send_only(bytes);
  if (verb === 'delegate') {
    request = JSON.parse(body);
    if (hub.answer) hub.reply(hub.answer);
  } else if (verb === 'hub-ack') {
    const { id, stamp, unspoken } = JSON.parse(body);
    if (unspoken) return;
    deliver(frame('speech', { id, stamp, ...hub.speech[saying.get(stamp)] }));
    deliver(frame('speech-end', { id, stamp, status: 'complete' }));
  }
}
