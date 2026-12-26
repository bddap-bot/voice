import { execFileSync } from 'node:child_process';
import { readFile, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { constants } from '../docs/own-core.js';
import { AUDIBLE, closedBy, framesOf, repliesSettled } from '../test/live-capture.js';
import { wav } from '../test/speech-fixture.js';
import { developmentConfig } from './dev.mjs';
import { drive, root, sleep } from './drive.mjs';
import { HELD_OUT, speechSpans, synthesize } from './wake.mjs';

// The page's session ended during the scenario, `by` its own record of why.
export class SessionEnded extends Error {
  constructor(by) { super(`the session ended by ${by ?? 'no recorded cause'}`); this.by = by; }
}

const [SPEAKER, HUB] = HELD_OUT;
const METER = `registerProcessor('rig-meter', class extends AudioWorkletProcessor {
  constructor({ processorOptions: { ms } }) { super(); this.window = Math.round(sampleRate * ms / 1000); this.sum = 0; this.count = 0; }
  process([input], [output]) {
    const samples = input[0];
    if (samples) for (const value of samples) this.sum += value * value;
    this.count += 128;
    output[0]?.fill(0);
    if (this.count >= this.window) { this.port.postMessage({ t: currentTime + 128 / sampleRate, rms: Math.sqrt(this.sum / this.count) }); this.sum = 0; this.count = 0; }
    return true;
  }
});`;
const encoded = (samples) => Buffer.from(samples.buffer, samples.byteOffset, samples.byteLength).toString('base64');
const clips = async (voice, texts) => Object.fromEntries((await synthesize(voice, 1, texts)).map((clip, index) => [texts[index], clip]));

// A reply as the server speaks it. Piper times no words, so each starts as far into the speech as into the text.
function spokenReply(text, clip) {
  const spans = speechSpans(clip, 0.5);
  const [start, end] = [spans[0].start, spans.at(-1).end].map((sample) => sample / constants.rate);
  return { words: [...text.matchAll(/\S+/g)].map(({ 0: word, index }) => ({ word, at: start + (end - start) * index / text.length })), audio: encoded(wav(Int16Array.from(clip, (sample) => Math.max(-1, Math.min(1, sample)) * 32767), constants.rate)) };
}

// Holds spoken conversations with the page against the development backend. `spoken` (key to text) and `recorded` (key to 16 kHz samples) are what the microphone can play, `replies` what the hub can answer. `room`, when given, plays `floor` under the microphone, adds the speaker's output to it at `echo` gain, and offers `sounds` beside the speech.
export async function converse({ output, captureFile = 'capture.json', spoken, recorded = {}, replies = [], room = null, levelMs = 20 }, scenario) {
  const said = await clips(SPEAKER, Object.values(spoken));
  const sounds = { ...Object.fromEntries(Object.entries(spoken).map(([key, text]) => [key, said[text]])), ...recorded, ...room?.sounds };
  const speech = Object.fromEntries(Object.entries(await clips(HUB, [...new Set(replies)])).map(([text, clip]) => [text, spokenReply(text, clip)]));
  const commit = execFileSync('git', ['describe', '--always', '--dirty', '--exclude=*', '--abbrev=40'], { cwd: root }).toString().trim();
  const relayModule = `/relay/${/import wbgInit,.*?from '\.\/relay\/([^']+)'/.exec(await readFile(path.join(root, 'docs/main.js'), 'utf8'))[1]}`;
  const t0 = Date.now();
  const now = () => Date.now() - t0;
  const log = (...parts) => console.log(`${(now() / 1000).toFixed(1).padStart(7)} ${parts.join(' ')}`);
  const capture = { t0, levelMs, events: [], frames: [], spotter: [], marks: [], levels: [], said: [] };
  const inject = `
  Object.assign(globalThis, { __events: [], __spotter: [], __levels: [], __said: [] });
  const room = ${JSON.stringify(room && { echo: room.echo, floor: encoded(room.floor) })};
  const sounds = ${JSON.stringify(Object.fromEntries(Object.entries(sounds).map(([key, samples]) => [key, encoded(samples)])))};
  const srcObject = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, 'srcObject');
  Object.defineProperty(HTMLMediaElement.prototype, 'srcObject', { ...srcObject, set(stream) {
    srcObject.set.call(this, stream);
    if (this.id !== 'speaker' || !stream) return;
    const context = new AudioContext();
    context.audioWorklet.addModule('/rig-meter.js').then(() => {
      const node = new AudioWorkletNode(context, 'rig-meter', { processorOptions: { ms: ${levelMs} } });
      // The render clock dates each window, so a busy main thread delays the report but not its time.
      node.port.onmessage = ({ data }) => {
        if (this.srcObject !== stream) { node.port.onmessage = null; context.close(); return; }
        __levels.push({ at: Date.now() - (context.currentTime - data.t) * 1000, rms: data.rms });
      };
      context.createMediaStreamSource(stream).connect(node).connect(context.destination);
    });
    if (room) {
      const echo = microphone.createGain();
      echo.gain.value = room.echo;
      microphone.createMediaStreamSource(stream).connect(echo).connect(destination);
    }
  } });
  const microphone = new AudioContext();
  const destination = microphone.createMediaStreamDestination();
  const silence = microphone.createConstantSource();
  silence.offset.value = 0;
  silence.connect(destination);
  silence.start();
  navigator.mediaDevices.getUserMedia = async () => destination.stream;
  const clip = (base64) => {
    const samples = new Float32Array(Uint8Array.from(atob(base64), (c) => c.charCodeAt(0)).buffer);
    const source = microphone.createBufferSource();
    source.buffer = microphone.createBuffer(1, samples.length, ${constants.rate});
    source.buffer.copyToChannel(samples, 0);
    source.connect(destination);
    return source;
  };
  if (room) {
    const floor = clip(room.floor);
    floor.loop = true;
    floor.start();
  }
  globalThis.__say = async (key) => {
    const source = clip(sounds[key]);
    const when = microphone.currentTime + 0.05;
    source.start(when);
    __said.push({ key, at: Date.now() + (when - microphone.currentTime) * 1000 });
    // A suspended audio context never ends the clip.
    await new Promise((resolve, reject) => { source.onended = resolve; setTimeout(() => reject(new Error('the microphone never finished ' + key)), source.buffer.duration * 1000 + 30000); });
  };
  const SpotterWorker = Worker;
  globalThis.Worker = class extends SpotterWorker {
    constructor(url, options) { super(url, options); if (String(url).endsWith('/wake-worker.js')) this.addEventListener('message', ({ data }) => __spotter.push({ ...data, at: Date.now() })); }
  };
  const Peer = RTCPeerConnection;
  globalThis.RTCPeerConnection = class extends Peer {
    createDataChannel(...args) {
      const channel = super.createDataChannel(...args);
      const log = (dir, data) => __events.push({ at: Date.now(), dir, event: JSON.parse(data) });
      channel.addEventListener('message', ({ data }) => log('in', data));
      const send = channel.send.bind(channel);
      channel.send = (data) => { log('out', data); return send(data); };
      return channel;
    }
  };`;

  let errors = [];
  const record = () => writeFile(path.join(output, captureFile), JSON.stringify({ commit, spoken, replies, capture, errors }, null, 2));
  async function hold({ evaluate, until, open, errors: seen }) {
    errors = seen;
    const drain = async () => {
      const taken = JSON.parse(await evaluate(`JSON.stringify({ ${['events', 'frames', 'spotter', 'levels', 'said'].map((key) => `${key}: __${key}.splice(0)`).join(', ')} })`));
      for (const [key, items] of Object.entries(taken)) capture[key].push(...items.map((item) => ({ ...item, at: item.at - t0 })));
    };
    const mark = (kind, data = {}) => { const at = now(); capture.marks.push({ at, kind, ...data }); log(kind, JSON.stringify(data)); return at; };
    // Whether `test` came to hold within `ms`.
    const within = async (ms, test) => {
      for (const deadline = now() + ms; ; await sleep(100)) {
        await drain();
        if (await test()) return true;
        if (now() > deadline) return false;
      }
    };
    const pressed = () => evaluate("document.querySelector('#puppet').getAttribute('aria-pressed') === 'true'");
    const speak = (key) => evaluate(`__say(${JSON.stringify(key)})`);
    const handedOff = (since, ms) => within(ms, () => framesOf(capture, 'delegate').some(({ at }) => at >= since));

    async function load() {
      const ready = capture.spotter.filter((message) => message.ready).length;
      await open();
      await evaluate(`Object.assign(__hub.speech, ${JSON.stringify(speech)}); undefined`);
      if (!await within(300000, () => {
        const failure = capture.spotter.find((message) => message.error);
        if (failure) throw new Error(`spotter: ${failure.error}`);
        return capture.spotter.filter((message) => message.ready).length > ready;
      })) throw new Error('the wake spotter was never ready');
      mark('ready');
    }
    let openedAt = 0;
    async function opened(since) {
      const refused = () => framesOf(capture, 'offer-error').find(({ at }) => at >= since);
      const started = await within(60000, async () => refused() || (await pressed() && capture.events.some(({ at, event }) => at >= since && event.type === 'session.started')));
      if (refused() || !started) throw new Error(`the session did not open: ${refused()?.message ?? await evaluate("document.querySelector('#status').textContent")}`);
      return openedAt = mark('opened');
    }
    const closed = async (ms) => {
      if (!await within(ms, async () => !await pressed())) return false;
      await until("document.querySelector('#puppet').getAttribute('aria-label') === 'start conversation'", 'the page asleep', 30000);
      // The page uploads its records one batch at a time, so the last can trail the session by several seconds.
      await within(60000, () => closedBy(capture, openedAt));
      await record();
      return true;
    };
    const tap = () => evaluate("document.querySelector('#puppet').click()");
    await load();
    try { await scenario({
      capture, now, log, mark, errors, evaluate, drain, within, pressed, speak, handedOff, opened, closed,
      async start() {
        const since = now();
        await tap();
        return opened(since);
      },
      // Ends the session if it is still open, and says what ended it.
      async finish() {
        if (await pressed()) await tap();
        if (!await closed(60000)) throw new Error('a tap did not end the session');
        return closedBy(capture, openedAt);
      },
      // The page saves its conversation as it unloads, so storage is cleared with saving disabled for the rest of that document.
      async forget() {
        await evaluate('sessionStorage.clear(); Storage.prototype.setItem = () => {}');
        await load();
        if (await evaluate('sessionStorage.length')) throw new Error('the page kept a conversation across forget()');
      },
      reply: (text, instructions) => evaluate(`__hub.reply(${JSON.stringify(text)}, ${JSON.stringify(instructions)})`),
      // Waits, as a listener would, until every reply has played or been dropped and neither side has said anything for `quietMs`; false if that took longer than `ms`.
      settle(quietMs = 3000, ms = 60000) {
        const since = now();
        return within(ms, async () => {
          if (!await pressed()) { await closed(0); throw new SessionEnded(closedBy(capture, openedAt)); }
          const last = Math.max(since, capture.levels.findLast(({ rms }) => rms > AUDIBLE)?.at ?? 0, capture.events.findLast(({ event }) => event.type === 'input_transcript.added')?.at ?? 0);
          return repliesSettled(capture) && now() - last > quietMs;
        });
      },
    }); } finally { await drain().catch(() => {}); }
  }
  const files = { [relayModule]: await readFile(path.join(root, 'scripts/live-relay.js')), '/relay/page-relay.js': await readFile(path.join(root, 'docs', relayModule)), '/rig-meter.js': METER };
  try { await drive({ config: developmentConfig(), files, inject }, hold); } finally { await record(); }
  return { capture, clips: sounds };
}
