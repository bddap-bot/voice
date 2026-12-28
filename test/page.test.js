import { speechFrame, wav } from './speech-fixture.js';
import assert from 'node:assert/strict';
import { readFile, stat } from 'node:fs/promises';
import { createServer } from 'node:http';
import test from 'node:test';
import { createHash } from 'node:crypto';
import { gzipSync } from 'node:zlib';
import { CLOSING, IDENTITY, INACTIVITY_MS, SIGN_OFF, WAKE_PHRASE } from '../docs/identity.js';
import { constants } from '../docs/own-core.js';
import { fixture } from './avatar-core.js';
import { HANG_MS, launchChromium, openPage, renderDom } from '../scripts/chromium.mjs';
import { transitions } from '../scripts/scenarios/layout.mjs';
import { assessSmoke, canvasAspectMatches, clipClearsStage, evidenceRegion, installSmokeMeasurements, smokeLimits, smokeStatusText, smokeViewports } from './smoke-measurements.js';

test('connection errors identify transport, authentication transport, and token rejection', async () => {
  const source = await readFile(new URL('../docs/main.js', import.meta.url), 'utf8');
  const dial = source.slice(source.indexOf('async function dial()'), source.indexOf('function waitForAnswer'));
  assert.match(dial, /relay transport failed:/);
  assert.match(dial, /authentication transport failed:/);
  assert.match(dial, /token rejected/);
  assert.doesNotMatch(dial, /wrong token/);
});

test('a layout run against the deployed backend poses the puppet instead of opening a conversation there', () => {
  assert.ok(transitions(true).every((step) => /^__smokeRuntime\.pose\(/.test(step)));
  assert.ok(transitions(false).every((step) => step.includes("'#puppet').click()")));
});

const zeros = (length) => Buffer.from(new Float32Array(length).buffer).toString('base64');
const { WINDOW, WIDTH } = { WINDOW: constants.wake.window, WIDTH: constants.wake.width };
const testWakeModel = { phrase: WAKE_PHRASE, threshold: 0.5, b2: 0, mean: zeros(WINDOW * WIDTH), scale: zeros(WINDOW * WIDTH), w1: zeros(WINDOW * WIDTH), b1: zeros(1), w2: zeros(1) };
const ASSETS = Object.fromEntries([
  ...['42', '43', '44'].map((id) => [id, Buffer.from([1, 2, Number(id) - 39])]),
  ...['sit.fbx', 'idle.fbx'].map((name) => [name, Buffer.from(JSON.stringify({ clip: name }))]),
].map(([name, bytes]) => [createHash('sha256').update(bytes).digest('hex'), { name, encoding: 'gzip', originalSize: bytes.length, sent: [...gzipSync(bytes)] }]));
const hashOf = (name) => Object.keys(ASSETS).find((hash) => ASSETS[hash].name === name);
const mockWasm = `
const assets = ${JSON.stringify(ASSETS)};
const testWakeModel = ${JSON.stringify(testWakeModel)};
const enc = new TextEncoder();
const dec = new TextDecoder();
const queued = [];
const waiting = [];
globalThis.testAssets = assets;
const hashOf = (name) => Object.keys(assets).find((hash) => assets[hash].name === name);
globalThis.puppetRequests = [];
globalThis.transferOrder = [];
globalThis.telemetryBatches = [];
globalThis.fleetLines = [];
let lost = false, authenticated = false, held = null;
function deliver(value) {
  if (lost) return;
  if (held) return held.push(value);
  const receiver = waiting.shift();
  if (receiver) receiver.resolve(value);
  else queued.push(value);
}
globalThis.deliverRelay = deliver;
globalThis.loseRelay = (error) => {
  lost = error;
  queued.length = 0;
  held = null;
  globalThis.answerAuth = undefined;
  for (const receiver of waiting.splice(0)) receiver.reject(error);
};
export default async function initWasm() {}
export async function init() {}
export async function connect() { lost = false; }
export async function send_only(bytes) {
  const frame = dec.decode(bytes);
  (globalThis.sentVerbs ??= []).push(frame.split('\\n', 1)[0]);
  if (globalThis.relayLatency) await new Promise((resolve) => setTimeout(resolve, relayLatency));
  if (frame.startsWith('{"auth"')) {
    if (!authenticated) return deliver(enc.encode(JSON.stringify({ ok: authenticated = true })));
    held = [];
    globalThis.answerAuth = (ok) => {
      const replies = held;
      held = null;
      globalThis.answerAuth = undefined;
      deliver(enc.encode(JSON.stringify({ ok })));
      if (ok) for (const reply of replies) deliver(reply);
    };
    return;
  }
  if (frame.startsWith('speech-cancel\\n')) (globalThis.cancelled ??= []).push(JSON.parse(frame.slice(14)).stamp);
  if (frame.startsWith('hub-ack\\n')) {
    (globalThis.hubAcks ??= []).push(JSON.parse(frame.slice(8)).stamp);
    (globalThis.hubAckFrames ??= []).push(JSON.parse(frame.slice(8)));
  }
  if (frame.startsWith('hub-heard\\n')) (globalThis.heardFrames ??= []).push(JSON.parse(frame.slice(10)));
  if (frame.startsWith('spans\\n')) (globalThis.spanBatches ??= []).push(JSON.parse(frame.slice(6)).spans);
  if (frame.startsWith('delegate\\n')) (globalThis.delegateFrames ??= []).push(JSON.parse(frame.slice(9)));
  if (frame.startsWith('draft\\n')) (globalThis.draftFrames ??= []).push(JSON.parse(frame.slice(6)).text);
  if (frame.startsWith('ended\\n')) (globalThis.endedFrames ??= []).push(JSON.parse(frame.slice(6)));
  if (frame.startsWith('usage-limit\\n')) (globalThis.usageLimitFrames ??= []).push(JSON.parse(frame.slice(12)));
  if (frame.startsWith('telemetry\\n')) {
    const batch = JSON.parse(frame.slice(frame.indexOf('\\n') + 1));
    if (globalThis.refuseTelemetry?.(batch)) {
      deliver(enc.encode('storage-error\\n' + JSON.stringify({ kind: 'telemetry', batch_id: batch.batch_id, message: 'telemetry queue full', retryable: true })));
      return;
    }
    globalThis.telemetryBatches.push(batch.events);
    globalThis.onTelemetry?.();
    for (const event of batch.events.filter((item) => item.kind === 'error')) globalThis.fleetLines.push('fleet-error: voice/page — ' + event.name + ': ' + event.message);
    deliver(enc.encode('telemetry-ack\\n' + JSON.stringify({ batch_id: batch.batch_id })));
  }
  else if (frame.startsWith('transcript\\n')) {
    const batch = JSON.parse(frame.slice(frame.indexOf('\\n') + 1));
    (globalThis.uploaded ??= []).push(...batch.turns);
    deliver(enc.encode('transcript-ack\\n' + JSON.stringify({ session_id: batch.session_id, seq: batch.seq })));
  }
  else if (frame.startsWith('audio\\n')) {
    const boundary = frame.indexOf('\\n', 6);
    const chunk = JSON.parse(frame.slice(6, boundary));
    deliver(enc.encode('audio-ack\\n' + JSON.stringify({ session_id: chunk.session_id, side: chunk.side, seq: chunk.seq })));
  }
  else if (frame === 'puppets') {
    const sendCatalog = () => deliver(enc.encode('puppets\\n' + JSON.stringify({ active: '42', avatars: ['42', '43', '44'].map((id) => ({ id, file: 'model-' + id + '.vrm', size: 3, contentHash: hashOf(id), creditLine: '', licenseFlags: { creditRequired: false } })) })));
    if (globalThis.holdPuppetCatalog) globalThis.releasePuppetCatalog = sendCatalog;
    else sendCatalog();
  }
  else if (frame === 'clips') deliver(enc.encode('clips\\n' + JSON.stringify({ clips: ['sit', 'idle'].map((action) => ({ action, name: action + '.fbx', format: 'fbx', contentHash: action, motion: { contentHash: hashOf(action + '.fbx') } })) })));
  else if (frame.startsWith('asset\\n')) {
    const { contentHash } = JSON.parse(frame.slice(6));
    const asset = assets[contentHash];
    if (!asset) return deliver(enc.encode('asset-error\\n' + JSON.stringify({ contentHash, message: 'no such asset' })));
    if (/^\\d+$/.test(asset.name)) globalThis.puppetRequests.push(asset.name);
    globalThis.transferOrder.push(asset.name);
    const sendAsset = () => {
      const { encoding, originalSize, sent } = asset;
      deliver(enc.encode('asset-start\\n' + JSON.stringify({ contentHash, size: sent.length, originalSize, encoding })));
      for (const part of [sent.slice(0, 20), sent.slice(20)]) deliver(Uint8Array.from([...enc.encode('asset-chunk\\n' + contentHash + '\\n'), ...part]));
      deliver(enc.encode('asset-end\\n' + contentHash));
    };
    if (globalThis.holdPuppet === asset.name) globalThis.releasePuppet = sendAsset;
    else sendAsset();
  } else if (frame.startsWith('puppet-select\\n')) {
    const id = JSON.parse(frame.slice(frame.indexOf('\\n') + 1)).id;
    deliver(enc.encode('puppet-selected\\n' + JSON.stringify({ id })));
  }
  else if (frame === 'wake-model') {
    const reply = () => deliver(enc.encode(globalThis.backendWakeModel === 'unreadable' ? 'wake-model-error\\n{"message":"wake model unreadable"}' : globalThis.backendWakeModel === null ? 'wake-model-none' : 'wake-model\\n' + JSON.stringify(globalThis.backendWakeModel ?? testWakeModel)));
    if (globalThis.backendWakeModel === 'unanswered') globalThis.releaseWakeModel = reply;
    else reply();
  }
  else if (frame.startsWith('offer\\n') || frame.startsWith('renew\\n')) {
    const offer = JSON.parse(frame.slice(6));
    globalThis.lastOffer = offer;
    (globalThis.offers ??= []).push({ verb: frame.slice(0, 5), ...offer });
    const sendAnswer = () => deliver(enc.encode('answer\\n' + JSON.stringify({ offer_id: offer.id, sdp: 'answer', context_turns: globalThis.contextTurns ?? 20 })));
    if (globalThis.holdAnswer) globalThis.releaseAnswer = sendAnswer;
    else sendAnswer();
  }
  else if (frame.startsWith('share\\n')) {
    const metadata = JSON.parse(frame.slice(6, frame.indexOf('\\n', 6)));
    globalThis.sentShare = { metadata, size: bytes.length };
    deliver(enc.encode((metadata.text === 'reject' ? 'share-error\\n' + JSON.stringify({ id: metadata.id, message: 'hub queue is full' }) : 'share-ok\\n' + JSON.stringify({ id: metadata.id, stamp: 'share_stamp', summary: 'A link arrived.' }))));
  }
}
export async function recv() {
  if (lost) throw lost;
  if (queued.length) return queued.shift();
  return new Promise((resolve, reject) => waiting.push({ resolve, reject }));
}
`;

const fakePuppet = `
export class PuppetRuntime {
  constructor(canvas) { this.canvas = canvas; this.calls = []; this.humanoidBone = 0; globalThis.testPuppet = this; }
  async load(bytes, valid, beforeCommit, stage) { await stage('select', beforeCommit); globalThis.firstVisible = { playable: 'Standing', order: [...transferOrder] }; const context = this.canvas.getContext('2d'); context.fillStyle = '#50c878'; context.fillRect(0, 0, this.canvas.width, this.canvas.height); return true; }
  async loadClips(entries) { const before = this.humanoidBone; this.humanoidBone += entries.length; globalThis.clipMovement = { before, after: this.humanoidBone, loaded: entries.map((entry) => [entry.action, JSON.parse(new TextDecoder().decode(entry.bytes))]) }; }
  pose(...args) { this.calls.push(['pose', ...args]); }
  gesture(...args) { this.calls.push(['gesture', ...args]); }
  mood(...args) { this.calls.push(['mood', ...args]); }
  waiting(...args) { this.calls.push(['waiting', ...args]); }
  asleep(...args) { this.calls.push(['asleep', ...args]); }
  touchMenu(act) { this.calls.push(['menu', act]); }
  speak(mouth) { this.calls.push(['speak', mouth]); }
  start() {}
  pause() {}
  clear() {}
  dispose() {}
}
`;

const browserSetup = `
const until = async (check) => { while (!check()) await new Promise((resolve) => setTimeout(resolve)); };
const nextTask = () => new Promise((resolve) => setTimeout(resolve));
const spans = () => (globalThis.spanBatches ?? []).flat();
globalThis.emitLive = (event) => testChannel.dispatchEvent(new MessageEvent('message', { data: JSON.stringify(event) }));
let liveItems = 0;
const liveItem = (type, text) => ({ id: 'item_' + ++liveItems, type, text });
globalThis.hear = (text) => emitLive({ type: 'input_transcript.added', item: liveItem('input_transcript', text) });
globalThis.say = (text, start_ms, end_ms) => emitLive({ type: 'output_transcript.added', item: liveItem('output_transcript', text), start_ms, end_ms });
globalThis.delegateTurn = (id) => emitLive({ type: 'delegation.created', item: { id, type: 'delegation', content: [{ type: 'input_text', text: 'Delegated turn.' }], handoff_id: 'handoff_' + id, target: 'client' } });
globalThis.told = (keep = () => true) => sentLiveEvents.filter(keep).map(({ type, channel, delegation_item_id, content }) => [type, channel, delegation_item_id ?? null, content[0].text]);
globalThis.closeLive = (reason = 'call ended', offer_id = globalThis.lastOffer?.id) => deliverRelay(new TextEncoder().encode('closed\\n' + JSON.stringify({ reason, offer_id })));
const relayFrame = (verb, body) => deliverRelay(new TextEncoder().encode(verb + '\\n' + JSON.stringify(body)));
const captions = () => testPuppet.calls.filter(([name]) => name === 'said').map(([, text]) => text).join('');
${wav}
${speechFrame}
const speech = (...args) => deliverRelay(new TextEncoder().encode(speechFrame(...args)));
const endSpeech = (id, stamp, status = 'complete') => relayFrame('speech-end', { id, stamp, status });
const playReply = async (id, stamp, text) => {
  replyFromHub(id, stamp, [text]);
  speech(id, stamp, text);
  endSpeech(id, stamp);
  await until(() => globalThis.heardFrames?.some(frame => frame.stamp === stamp));
};
globalThis.replyFromHub = (id, stamp, commentary = [], timing_ms = 5, extra = {}) => relayFrame('reply', { id, commentary, instructions: [], timing_ms, stamp, ...extra });
globalThis.testPicture = async (sent) => {
  const contentHash = [...new Uint8Array(await crypto.subtle.digest('SHA-256', sent))].map((byte) => byte.toString(16).padStart(2, '0')).join('');
  testAssets[contentHash] = { name: 'picture', encoding: 'identity', originalSize: sent.length, sent: [...sent] };
  return { mime: 'image/png', contentHash };
};
window.addEventListener('error', (event) => { document.body.dataset.browserError = event.message; });
window.addEventListener('unhandledrejection', (event) => { document.body.dataset.browserError = String(event.reason?.stack || event.reason); });
globalThis.__voiceLoadEmbedder = async () => async (texts) => texts.map((text) => {
  const labels = [/yes|correct|agree|ahead/, /know|either|preference/, /reason|consider|moment|think/, /hello|goodbye|welcome/, /disagree|reject|incorrect/, /laughing|laughed/, /clap|applaud/, /honor|respect/, /thumbs up|endorsement/, /stretch|loosen/, /around|surroundings/, /sorry|forgive|fault|mistake/, /unexpected|astonish|believe/, /hilarious|funny|joke|laugh/, /delight|excellent|wonderful/, /understand|confus|sense/, /convinced|doubt|question/, /considering|think|perhaps|approach/, /careful|warning|danger/, /exhaust|sleep|drowsy|rest/, /wonder|why|learn/];
  const lower = text.toLowerCase();
  const vector = labels.map((pattern) => pattern.test(lower) ? 1 : 0.001);
  return vector;
});
const puppetCache = new Map();
Object.defineProperty(globalThis, 'caches', { value: { delete: async () => { puppetCache.clear(); return true; }, open: async () => ({
  match: async (request) => puppetCache.get(request.url)?.clone(),
  put: async (request, response) => puppetCache.set(request.url, response.clone()),
}) } });
globalThis.microphoneOpens = 0;
const destination = AudioContext.prototype.createMediaStreamDestination;
globalThis.AudioContext = class extends AudioContext { constructor(options) { super(options); this.asked = options; } };
AudioContext.prototype.createMediaStreamDestination = function () {
  const output = destination.call(this);
  if (this.asked?.sampleRate !== 48000) globalThis.testMicrophoneOutput = output.stream.getAudioTracks()[0];
  return output;
};
Object.defineProperty(navigator, 'mediaDevices', { value: Object.assign(new EventTarget(), { getUserMedia: async () => {
  if (globalThis.microphoneMissing) throw new DOMException('Requested device not found', 'NotFoundError');
  if (globalThis.microphoneRefused) throw new DOMException('Permission denied', 'NotAllowedError');
  const stream = destination.call(new AudioContext()).stream;
  const track = stream.getAudioTracks()[0];
  globalThis.testMicrophoneTrack = track;
  microphoneOpens++;
  return stream;
} }) });
globalThis.endMicrophone = () => {
  testMicrophoneTrack.stop();
  testMicrophoneTrack.dispatchEvent(new Event('ended'));
};
class FakeMediaRecorder extends EventTarget {
  static isTypeSupported(type) { return type === 'audio/webm;codecs=opus'; }
  constructor(stream) { super(); this.stream = stream; this.state = 'inactive'; }
  start() {
    if (this.stream.getAudioTracks().every((track) => track.readyState === 'ended')) throw new DOMException("Failed to execute 'start' on 'MediaRecorder': There was an error starting the MediaRecorder.", 'NotSupportedError');
    this.state = 'recording';
  }
  stop() { this.state = 'inactive'; this.dispatchEvent(new Event('stop')); }
}
globalThis.MediaRecorder = FakeMediaRecorder;
class FakeChannel extends EventTarget {
  constructor() { super(); this.readyState = 'open'; }
  send(value) {
    const event = JSON.parse(value);
    (this.sent ??= []).push(event);
    try { checkClientEvent(event); } catch (error) { document.body.dataset.refusedLiveEvent = value; }
    globalThis.sentLiveEvents.push(event);
  }
  close() { this.readyState = 'closed'; }
}
class FakePeerConnection extends EventTarget {
  constructor() { super(); this.connectionState = 'new'; this.iceGatheringState = 'complete'; this.localDescription = { sdp: 'offer' }; }
  createDataChannel() { this.channel = new FakeChannel(); globalThis.testChannel = this.channel; return this.channel; }
  async createOffer() { return { type: 'offer', sdp: 'offer' }; }
  async setLocalDescription(description) { this.localDescription = description; }
  async setRemoteDescription() {
    const start = () => this.channel.dispatchEvent(new MessageEvent('message', { data: JSON.stringify({ type: 'session.started', session: { model: 'live-model', delegation: { type: 'client' } } }) }));
    if (globalThis.holdSessionStart) globalThis.heldSessionStart = start;
    else queueMicrotask(start);
  }
  addTrack(track) {
    (globalThis.sentTracks ??= []).push(track);
    return { replaceTrack: async (next) => { (globalThis.replacedTracks ??= []).push(next); } };
  }
  close() { this.connectionState = 'closed'; this.dispatchEvent(new Event('connectionstatechange')); }
  async getStats() { return new Map(); }
}
globalThis.RTCPeerConnection = FakePeerConnection;
globalThis.gateStarts = [];
const fakeSpeaker = (stream, voiceprint, heard) => {
  const track = Object.assign(new EventTarget(), { gated: true, enabled: true, readyState: 'live', stop() {} });
  const gate = { input: stream, voiceprint: voiceprint && [...voiceprint], heard, closed: 0, stream: { getTracks: () => [track], getAudioTracks: () => [track] }, close() { this.closed++; } };
  gateStarts.push(gate);
  return gate;
};
globalThis.speakerPrepared = 0;
globalThis.__voiceSpeaker = {
  prepareSpeaker: () => { speakerPrepared++; },
  startSpeakerGate: async (stream, voiceprint, heard) => fakeSpeaker(stream, voiceprint, heard),
  learnVoice: async (stream, heard) => { const gate = fakeSpeaker(stream, null, heard); return { close: () => gate.close() }; },
};
globalThis.turnTaps = [];
globalThis.__voiceTurn = {
  prepareTurn() {},
  listenForTurns: async (stream, heard) => { const tap = { stream, heard, closed: 0, close() { this.closed++; } }; turnTaps.push(tap); return tap; },
};
globalThis.spotterStarts = [];
globalThis.__voiceStartSpotter = async (stream, heard, model) => {
  spotterStarts.push({ muted: document.querySelector('#mic-mute').getAttribute('aria-pressed'), awake: document.querySelector('#puppet').getAttribute('aria-pressed') });
  globalThis.testSpotter = { stream, heard, model, closed: 0 };
  return { close() { testSpotter.closed++; } };
};
globalThis.sentLiveEvents = [];
import('/live.js').then((live) => { globalThis.checkClientEvent = live.checkedClientEvent; });
import('/core.js').then(({ Core }) => {
  const converse = Core.prototype.converse;
  let ahead = 0;
  // A held turn goes at once, as if the quiet after it had passed.
  Core.prototype.converse = function (act, samples) {
    const { now } = act.do === 'step' ? { now: Date.now() + ahead } : { now: Date.now() };
    const answer = converse.call(this, { ...act, now }, samples);
    ahead = answer.held && !globalThis.heldTurns && !globalThis.pageQuiet ? 4000 : 0;
    return ahead ? { ...answer, due: now } : answer;
  };
});
window.addEventListener('load', async () => {
  await import('/main.js');
  window.dispatchEvent(new Event('page-open'));
  const ready = () => { document.body.dataset.ready = ''; if (!globalThis.virtualTime) window.dispatchEvent(new Event('test-ready')); };
  if (localStorage.getItem('voice.token')) return;
  globalThis.statusTextWrites = [];
  new MutationObserver(() => statusTextWrites.push(document.querySelector('#status').textContent)).observe(document.querySelector('#status'), { childList: true, characterData: true, subtree: true });
  document.querySelector('#token').value = btoa(JSON.stringify({ endpoint_id: 'test', secret: 'test' }));
  document.querySelector('#connect').click();
  await until(() => document.querySelector('#puppet').getAttribute('aria-disabled') !== 'true');
  if (globalThis.skipTap) return ready();
  document.querySelector('#puppet').click();
  const status = () => document.querySelector('#status').textContent;
  await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true' || status().startsWith('conversation could not start:') || status() === 'no microphone found');
  document.body.dataset.startTest = status() || 'puppet';
  ready();
});
`;

const appendEntries = `
for (let index = 0; index < 10; index++) {
  hear('question ' + index);
  delegateTurn('scroll_' + index);
  await until(() => globalThis.delegateFrames?.length === index + 1);
}
`;

const ENTITIES = { quot: '"', lt: '<', gt: '>', amp: '&', nbsp: '\u00a0' };

async function dumpDom(url, args, { virtualTime = false } = {}) {
  const chrome = await launchChromium({ args: ['--headless=new', '--no-sandbox', '--autoplay-policy=no-user-gesture-required', ...args] });
  let timer;
  try {
    const rendered = renderDom(chrome, url, { done: "document.body?.hasAttribute('data-result')", virtualTime: virtualTime && { once: "document.body.hasAttribute('data-ready')", then: "window.dispatchEvent(new Event('test-ready'))" } });
    rendered.catch(() => {});
    const ceiling = new Promise((_, reject) => { timer = setTimeout(() => reject(new Error(`the page set no result within ${HANG_MS} ms: ${chrome.stderr}`)), HANG_MS); });
    const stdout = await Promise.race([rendered, ceiling]);
    const result = JSON.parse(/data-result="([^"]*)"/.exec(stdout)[1].replace(/&(quot|lt|gt|amp|nbsp);/g, (_, name) => ENTITIES[name]));
    return { result, stdout, stderr: chrome.stderr };
  } finally {
    clearTimeout(timer);
    await chrome.close();
  }
}

async function pageServer(testSetup, files = {}) {
  const index = (await readFile(new URL('../docs/index.html', import.meta.url), 'utf8'))
    .replace('</head>', '<script src="/test-setup.js"></script></head>');
  const setup = `${browserSetup}${testSetup}`;
  const main = (await readFile(new URL('../docs/main.js', import.meta.url), 'utf8'))
    .replace('./relay/botq_dash_wasm.js', '/botq_dash_wasm.js')
    .replace('./puppet.js', '/fake-puppet.js');
  const live = `${await readFile(new URL('../docs/live.js', import.meta.url), 'utf8')}
const { add } = TranscriptBatcher.prototype;
TranscriptBatcher.prototype.add = function (side, ...given) { if (side === 'model') globalThis.testPuppet?.calls.push(['said', given[0]]); return add.call(this, side, ...given); };`;
  const puppetClient = await readFile(new URL('../docs/puppet-client.js', import.meta.url));
  const requests = [];
  let destinations = 0, destinationArrived = () => {};
  const server = createServer(async (request, response) => {
    const { pathname: path, searchParams } = new URL(request.url, 'http://localhost');
    requests.push(path);
    if (path === '/panel-link-destination') { destinations++; destinationArrived(); response.writeHead(200, { 'content-type': 'text/html', 'cache-control': 'no-store' }); response.end('<!doctype html><script>window.close()</script>'); return; }
    if (path === '/panel-links-loaded') { while (destinations < Number(searchParams.get('count'))) await new Promise((resolve) => { destinationArrived = resolve; }); response.end(); return; }
    const served = files[path] ?? (path === '/test-setup.js' ? setup : path === '/main.js' ? main : path === '/botq_dash_wasm.js' ? mockWasm : path === '/fake-puppet.js' ? fakePuppet : path === '/puppet-client.js' ? puppetClient : path === '/live.js' ? live : path === '/' ? index : await readFile(new URL(`../docs${path}`, import.meta.url)).catch(() => null));
    if (served === null) { response.writeHead(404); response.end(); return; }
    response.writeHead(200, { 'content-type': path.endsWith('.js') ? 'text/javascript' : path.endsWith('.css') ? 'text/css' : path.endsWith('.woff2') ? 'font/woff2' : path.endsWith('.wasm') ? 'application/wasm' : 'text/html' });
    response.end(served);
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return { server, requests, url: `http://127.0.0.1:${server.address().port}/` };
}

async function runPage(testSetup, { virtualTime, scale = 1, size = '390,844', mobile = false } = {}) {
  const { server, requests, url } = await pageServer(`globalThis.virtualTime = ${Boolean(virtualTime)};${testSetup}`);
  try {
    const page = await dumpDom(url, [
      '--disable-gpu',
      '--autoplay-policy=no-user-gesture-required',
      '--disable-popup-blocking',
      '--disable-background-timer-throttling',
      '--disable-renderer-backgrounding',
      `--force-device-scale-factor=${scale}`,
      `--window-size=${size}`,
      ...(mobile ? ['--user-agent=Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 Chrome/140.0 Mobile Safari/537.36'] : []),
    ], { virtualTime });
    const refused = /data-refused-live-event="([^"]*)"/.exec(page.stdout)?.[1];
    assert.equal(refused, undefined, `the page sent a client event checkedClientEvent refuses: ${refused?.replace(/&(quot|lt|gt|amp|nbsp);/g, (_, name) => ENTITIES[name])}`);
    return { ...page, requests };
  } finally {
    if (server.listening) await new Promise((resolve) => server.close(resolve));
  }
}

async function driveLifecycle(testSetup, drive, { files, args = ['--disable-gpu'] } = {}) {
  const { server, url } = await pageServer(testSetup, files);
  const chrome = await launchChromium({ args: ['--headless=new', '--no-sandbox', ...args, '--autoplay-policy=no-user-gesture-required'] });
  const { listen, closed } = chrome.devtools;
  let fail, expectingCrash = false;
  const failure = new Promise(resolve => { fail = resolve; });
  closed.then(() => fail(new Error(`Chromium's browser process ended: ${chrome.stderr}`)));
  const call = (...args) => Promise.race([chrome.devtools.call(...args), failure.then(error => { throw error; })]);
  const events = [], contentLoaded = new Set(), checks = new Set();
  const within = (work, what) => {
    let timer;
    const ceiling = new Promise((_, reject) => { timer = setTimeout(() => reject(new Error(`no ${what} within ${HANG_MS} ms`)), HANG_MS); });
    return Promise.race([work, ceiling]).finally(() => clearTimeout(timer));
  };
  const settles = (check, what) => within(new Promise((resolve) => {
    const test = () => { if (check()) { checks.delete(test); resolve(); } };
    checks.add(test);
    test();
  }), what);
  const stop = listen(({ method, params }) => {
    if (method === 'Page.lifecycleEvent') {
      events.push(`lifecycle:${params.name}`);
      if (params.name === 'DOMContentLoaded') contentLoaded.add(params.loaderId);
    } else if (method === 'Page.frameNavigated' && !params.frame.parentId) events.push(`navigated:${params.type ?? 'Navigation'}`);
    else if (method === 'Inspector.targetCrashed') {
      events.push('crashed');
      if (!expectingCrash) fail(new Error(`Chromium renderer crashed: ${chrome.stderr}`));
    }
    for (const check of checks) check();
  });
  try {
    const { targetId, call: page, evaluate: unbounded } = await openPage(call);
    const evaluate = (expression) => within(unbounded(expression), expression);
    await page('Inspector.enable');
    await page('Page.enable');
    await page('Page.setLifecycleEventsEnabled', { enabled: true });
    const until = (expression) => evaluate(`until(() => ${expression}).then(() => true)`);
    const event = (name) => settles(() => events.includes(name), name);
    const expectCrash = async (work) => {
      expectingCrash = true;
      try { await work(); await event('crashed'); }
      finally { expectingCrash = false; }
    };
    const { loaderId } = await page('Page.navigate', { url });
    await settles(() => contentLoaded.has(loaderId), 'DOMContentLoaded');
    return await drive({ call, page, evaluate, until, event, events, targetId, expectCrash });
  } finally {
    stop();
    await chrome.close();
    await new Promise((resolve) => server.close(resolve));
  }
}

async function runPuppetPage(html, { scale = 1, size = '390,844', mobile = false } = {}) {
  const served = { '/puppet.js': 'text/javascript', '/figure-worker.js': 'text/javascript', '/figure.wasm': 'application/wasm' };
  const server = createServer(async (request, response) => {
    if (request.url === '/figure.vrm') return response.end(await readFile(new URL('../vr/golden/figure.vrm', import.meta.url)));
    const type = served[request.url];
    response.writeHead(200, { 'content-type': type ?? 'text/html' }).end(type ? await readFile(new URL(`../docs${request.url}`, import.meta.url)) : html);
  });
  try {
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
    return await dumpDom(`http://127.0.0.1:${server.address().port}/`, [
      '--use-angle=swiftshader',
      '--enable-unsafe-swiftshader',
      `--force-device-scale-factor=${scale}`,
      `--window-size=${size}`,
      ...(mobile ? ['--user-agent=Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 Chrome/140.0 Mobile Safari/537.36'] : []),
    ]);
  } finally {
    if (server.listening) await new Promise((resolve) => server.close(resolve));
  }
}

test('a new puppet runtime rests seated and asleep', async () => {
  const { result, stderr } = await runPuppetPage(`<!doctype html><canvas id="puppet"></canvas><script type="module">
import { PuppetRuntime } from '/puppet.js';
const runtime = new PuppetRuntime(document.querySelector('#puppet'));
document.body.dataset.result = JSON.stringify({ pose: runtime.poseName, asleep: runtime.sleeping });
runtime.dispose();
</script>`);
  assert.deepEqual(result, { pose: 'sit', asleep: true }, stderr);
});

test('headless Chromium draws a figure read in a worker before its clips arrive, and again once a lost context is restored', async () => {
  const { result, stderr } = await runPuppetPage(`<!doctype html><canvas id="puppet" style="width:390px;height:844px"></canvas><script type="module">
import { PuppetRuntime } from '/puppet.js';
const canvas = document.querySelector('#puppet');
const runtime = new PuppetRuntime(canvas);
runtime.pause();
const { gl } = runtime.picture;
const covered = () => {
  const pixels = new Uint8Array(4 * canvas.width * canvas.height);
  gl.readPixels(0, 0, canvas.width, canvas.height, gl.RGBA, gl.UNSIGNED_BYTE, pixels);
  let opaque = 0;
  for (let at = 3; at < pixels.length; at += 4) opaque += pixels[at] === 255;
  return opaque / (canvas.width * canvas.height);
};
const load = async () => {
  const drawn = await runtime.load(await (await fetch('/figure.vrm')).arrayBuffer()) && covered();
  return { drawn, error: gl.getError() };
};
const event = (name) => new Promise((resolve) => canvas.addEventListener(name, resolve, { once: true }));
try {
  runtime.animate(0);
  const empty = covered();
  const first = await load();
  const context = gl.getExtension('WEBGL_lose_context');
  const lost = event('webglcontextlost');
  context.loseContext();
  await lost;
  // A context may be restored only once its loss has been dispatched.
  await new Promise((resolve) => setTimeout(resolve));
  runtime.animate(0);
  const restored = event('webglcontextrestored');
  context.restoreContext();
  await restored;
  const second = await load();
  document.body.dataset.result = JSON.stringify({ empty, first, second });
} catch (error) { document.body.dataset.result = JSON.stringify({ error: String(error.stack) }); }
</script>`);
  assert.equal(result?.empty, 0, JSON.stringify(result) + stderr);
  assert.ok(result.first.drawn > 0.05 && result.first.drawn < 0.5, JSON.stringify(result));
  assert.equal(result.first.error, 0);
  assert.deepEqual(result.second, result.first);
});

test('a figure replaced, refused halfway or cleared leaves nothing of itself on the GPU, and a file that holds none says why', async () => {
  const { result, stderr } = await runPuppetPage(`<!doctype html><canvas id="puppet" style="width:39px;height:84px"></canvas><script type="module">
import { PuppetRuntime } from '/puppet.js';
const { prototype } = WebGL2RenderingContext;
const live = new Set();
for (const kind of ['Texture', 'Buffer', 'VertexArray', 'Program', 'Shader', 'Sampler', 'Framebuffer', 'Renderbuffer']) {
  const [create, remove] = [prototype['create' + kind], prototype['delete' + kind]];
  prototype['create' + kind] = function (...given) { const made = create.apply(this, given); live.add(made); return made; };
  prototype['delete' + kind] = function (made) { live.delete(made); return remove.call(this, made); };
}
const canvas = document.querySelector('#puppet');
const runtime = new PuppetRuntime(canvas);
runtime.pause();
const load = async (path) => runtime.load(await (await fetch(path)).arrayBuffer()).then(() => null, (error) => error.message);
const opaque = () => {
  const { gl } = runtime.picture;
  const pixels = new Uint8Array(4 * canvas.width * canvas.height);
  gl.readPixels(0, 0, canvas.width, canvas.height, gl.RGBA, gl.UNSIGNED_BYTE, pixels);
  return pixels.some((value) => value);
};
try {
  const counts = [live.size];
  const faults = [await load('/figure.vrm')];
  const drawn = opaque();
  counts.push(live.size);
  faults.push(await load('/figure.vrm'));
  counts.push(live.size);
  const { linkProgram } = prototype;
  let links = 0;
  prototype.linkProgram = function (program) { if (++links === 2) throw new Error('no room'); return linkProgram.call(this, program); };
  faults.push(await load('/figure.vrm'));
  prototype.linkProgram = linkProgram;
  counts.push(live.size);
  faults.push(await load('/'));
  counts.push(live.size);
  runtime.clear();
  counts.push(live.size);
  document.body.dataset.result = JSON.stringify({ counts, faults, drawn, cleared: !opaque() });
} catch (error) { document.body.dataset.result = JSON.stringify({ error: String(error.stack) }); }
</script>`);
  assert.ok(result?.counts, JSON.stringify(result) + stderr);
  const [bare, worn] = result.counts;
  assert.ok(worn > bare);
  assert.deepEqual(result.counts, [bare, worn, worn, worn, worn, bare]);
  assert.deepEqual(result.faults.slice(0, 3), [null, null, 'no room']);
  assert.match(result.faults[3], /\S{3,} \S+/);
  assert.doesNotMatch(result.faults[3], /unreachable/);
  assert.deepEqual([result.drawn, result.cleared], [true, true]);
});

async function runLayoutPage() {
  const index = await readFile(new URL('../docs/index.html', import.meta.url), 'utf8');
  const style = /<style>[\s\S]*?<\/style>/.exec(index)[0];
  const main = /<main[\s\S]*?<\/main>/.exec(index)[0].replace('class="hidden"', '');
  return runPuppetPage(`<!doctype html><html><head><meta name="viewport" content="width=device-width, initial-scale=1">${style}</head><body>${main}<script type="module">
import { PuppetRuntime } from '/puppet.js';
const canvas = document.querySelector('#puppet');
const runtime = new PuppetRuntime(canvas);
const heights = [canvas.clientHeight];
for (let tick = 0; tick < 4; tick++) {
  runtime.fit();
  heights.push(canvas.clientHeight);
}
runtime.dispose();
const settled = canvas.clientHeight;
canvas.width = 100;
canvas.height = 1000;
document.body.dataset.result = JSON.stringify({ heights, settled, afterBufferChange: canvas.clientHeight });
</script></body></html>`, { scale: 1.25, size: '1000,700' });
}

test('the puppet canvas keeps one layout height as the runtime fits its drawing buffer', async () => {
  const { result, stderr } = await runLayoutPage();
  assert.ok(result, stderr);
  assert.deepEqual(result.heights, result.heights.map(() => result.heights[0]), `heights across fits: ${result.heights.join(' ')}`);
  assert.equal(result.settled, result.heights[0], 'canvas must retain its projected height');
  assert.equal(result.afterBufferChange, result.settled, 'layout height must not follow the drawing buffer');
});

const layoutViewports = [
  ...smokeViewports,
  { name: 'minimum-phone', width: 320, height: 568, scale: 2, mobile: true },
  { name: 'minimum-phone-landscape', width: 568, height: 320, scale: 2, mobile: true },
];

test('smoke assessment rejects every measured browser failure and accepts a clean run', () => {
  const clean = { cls: smokeLimits.cumulativeLayoutShift, moves: [], overlaps: [], heights: [{ canvas: 100, stage: 200 }, { canvas: 101, stage: 201 }], aspects: [{ cssWidth: 300, cssHeight: 400, bufferWidth: 600, bufferHeight: 800 }], stages: [{ top: 100, bottom: 500, height: 400, viewportHeight: 500 }], blankFrames: [], errors: [], telemetryRejections: [] };
  assert.equal(assessSmoke(clean).pass, true);
  for (const frameGaps of [[67], [1000, 5000]]) {
    assert.deepEqual(assessSmoke({ ...clean, frameGaps }), assessSmoke(clean));
  }
  for (const mutation of [
    { cls: smokeLimits.cumulativeLayoutShift + 0.001 },
    { moves: [{}] }, { overlaps: [{}] },
    { heights: [{ canvas: 100, stage: 200 }, { canvas: 102, stage: 200 }] },
    { aspects: [{ cssWidth: 330, cssHeight: 400, bufferWidth: 600, bufferHeight: 800 }] },
    { stages: [{ top: 100, bottom: 501, height: 401, viewportHeight: 500 }] },
    { blankFrames: [1] }, { errors: ['fault'] }, { telemetryRejections: ['rejected'] },
  ]) assert.equal(assessSmoke({ ...clean, ...mutation }).pass, false, JSON.stringify(mutation));
});

test('canvas aspect comparison rejects either non-uniform stretch and accepts restoration', () => {
  const original = { cssWidth: 300, cssHeight: 400, bufferWidth: 600, bufferHeight: 800 };
  assert.equal(canvasAspectMatches(original), true);
  assert.equal(canvasAspectMatches({ ...original, cssWidth: 330 }), false);
  assert.equal(canvasAspectMatches({ ...original, cssHeight: 440 }), false);
  assert.equal(canvasAspectMatches(original), true);
});

test('smoke sampling rejects a stretched canvas and passes after browser geometry is restored', async () => {
  const { result: aspects, stdout, stderr } = await runPuppetPage(`<!doctype html><main><canvas id="puppet" width="600" height="800" style="width:300px;height:400px"></canvas></main><script>
  const smokeLimits = ${JSON.stringify(smokeLimits)};
  const canvasAspectMatches = ${canvasAspectMatches.toString()};
  const smoke = (${installSmokeMeasurements.toString()})();
  smoke.sample();
  const canvas = document.querySelector('#puppet');
  canvas.style.width = '330px';
  smoke.sample();
  canvas.style.width = '300px';
  canvas.style.height = '440px';
  smoke.sample();
  canvas.style.height = '400px';
  smoke.sample();
  document.body.dataset.result = JSON.stringify(smoke.state.aspects);
  </script></body>`, { size: '500,500' });
  assert.ok(aspects, `${stdout}\n${stderr}`);
  assert.deepEqual(aspects.map(canvasAspectMatches), [true, false, false, true]);
});

test('evidence crops follow the stage canvas rect and clear it at every smoke viewport', () => {
  for (const viewport of smokeViewports) {
    const page = { x: 0, y: 0, width: viewport.width, height: viewport.height };
    const canvas = { left: viewport.width * 0.32, right: viewport.width * 0.68, top: 0, bottom: viewport.height * 0.86 };
    const region = evidenceRegion({ neutralSilhouette: false, canvas, viewport: page });
    assert.ok(region.width > 0 && region.height > 0, viewport.name);
    assert.equal(clipClearsStage(region, canvas), true, `${viewport.name}: ${JSON.stringify(region)}`);
    const shifted = { ...canvas, left: canvas.left + 40, right: canvas.right + 40 };
    const shiftedRegion = evidenceRegion({ neutralSilhouette: false, canvas: shifted, viewport: page });
    assert.notDeepEqual(shiftedRegion, region, `${viewport.name}: crop must track the canvas, not a fixed width`);
    assert.equal(clipClearsStage(shiftedRegion, shifted), true, viewport.name);
  }
});

test('evidence crops stay within the visible band of a scrolled page', () => {
  const viewport = { x: 0, y: 900, width: 390, height: 844 };
  const canvas = { left: 19.5, right: 370.5, top: 930, bottom: 1600 };
  const region = evidenceRegion({ neutralSilhouette: false, canvas, viewport });
  assert.equal(clipClearsStage(region, canvas), true, JSON.stringify(region));
  assert.ok(region.x >= viewport.x && region.x + region.width <= viewport.x + viewport.width, JSON.stringify(region));
  assert.ok(region.y >= viewport.y && region.y + region.height <= viewport.y + viewport.height, JSON.stringify(region));
  const whole = { x: viewport.x, y: viewport.y, width: viewport.width, height: viewport.height };
  for (const offscreen of [{ left: 19.5, right: 370.5, top: 100, bottom: 200 }, { left: -500.5, right: -100.5, top: 930, bottom: 1600 }])
    assert.deepEqual(evidenceRegion({ neutralSilhouette: false, canvas: offscreen, viewport }), whole, JSON.stringify(offscreen));
});

test('a run that did not load the neutral silhouette refuses a full-bleed stage', () => {
  const viewport = { x: 0, y: 0, width: 1440, height: 900 };
  const canvas = { left: 0, right: 1440, top: 0, bottom: 900 };
  assert.throws(() => evidenceRegion({ neutralSilhouette: false, canvas, viewport }), /neutral silhouette/);
  assert.deepEqual(evidenceRegion({ neutralSilhouette: true, canvas, viewport }), viewport);
});

test('one card holds every control: minimized it shows only Mute mic, expanded the rest, and the page has no h1', async () => {
  const index = await readFile(new URL('../docs/index.html', import.meta.url), 'utf8');
  assert.doesNotMatch(index, /<h1\b/i);
  assert.doesNotMatch(index, /token-toggle/);
  const card = /<section id="controls"[\s\S]*?<\/section>\n<\/div>/.exec(index)[0];
  for (const id of ['mic-mute', 'card-toggle', 'voice-filter', 'voice-print', 'puppet-choice', 'share-text', 'share-target', 'share-file', 'share-remove', 'share-send', 'token', 'connect', 'reenter', 'forget']) assert.match(card, new RegExp(`id="${id}"`), id);
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', () => {
  const toggle = document.querySelector('#card-toggle');
  const shown = (selector) => document.querySelector(selector).getClientRects().length > 0;
  const state = () => ({ expanded: toggle.getAttribute('aria-expanded'), mute: shown('#mic-mute'), rest: ['#voice-print', '#puppet-choice', '#share-send', '#forget'].filter(shown).length });
  const states = [state()];
  toggle.click();
  states.push(state());
  document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }));
  states.push(state());
  toggle.click();
  toggle.click();
  states.push(state());
  document.body.dataset.result = JSON.stringify(states);
});
`);
  const closed = { expanded: 'false', mute: true, rest: 0 };
  assert.deepEqual(result, [closed, { expanded: 'true', mute: true, rest: 4 }, closed, closed], stderr);
});

test("a figure's menu takes the card's place, holds what is pressed until it is let go, and shows how each control stands", async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  const at = (selector) => document.querySelector(selector);
  const shown = (selector) => at(selector).getClientRects().length > 0;
  const acts = () => testPuppet.calls.splice(0).filter(([call]) => call === 'menu').map(([, act]) => act);
  const control = (name, kind, icon = null, strip = null, controls = []) => ({ name, kind, icon, strip, controls });
  const root = { open: true, path: [], standing: [[false, [0.5, 0.5]], [false, [0.5, 0.5]], [false, [0.25, 0.5]], [false, [0.5, 0.5]]] };
  const inner = { open: true, path: [3], standing: [[false, [0.02, 0.75]]] };
  const figure = { controls: [control('Hat', 'Toggle', 0), control('Wave', 'Button'), control('Hue', 'Radial', null, [[255, 0, 0, 255], [0, 0, 255, 255]]), control('More', 'Submenu', null, null, [control('Lean', 'TwoAxis')])], icons: [{ width: 1, height: 1, rgba: new Uint8Array([64, 0, 0, 128]) }] };
  const out = {};
  acts();
  testPuppet.menu = null;
  testPuppet.onMenu(null, undefined);
  document.querySelector('#card-toggle').click();
  out.without = shown('#menu-open');
  testPuppet.menu = root;
  testPuppet.onMenu({ ...root, open: false }, figure);
  out.offered = [shown('#menu-open'), shown('#figure-menu')];
  at('#menu-open').click();
  out.asked = acts();
  testPuppet.onMenu(root, figure);
  out.open = [shown('#menu-open'), shown('#puppet-choice'), shown('#figure-menu'), document.activeElement.getAttribute('aria-label')];
  out.icon = [...at('.menu-toggle canvas').getContext('2d').getImageData(0, 0, 1, 1).data];
  Element.prototype.setPointerCapture = () => {};
  const point = (element, type, pointerId, x, y) => { const box = element.getBoundingClientRect(); element.dispatchEvent(new PointerEvent(type, { pointerId, clientX: box.left + x * box.width, clientY: box.bottom - y * box.height, bubbles: true })); };
  const rounded = () => acts().map((act) => act.at ? { ...act, at: act.at.map((share) => Math.round(share * 100) / 100) } : act);
  at('.menu-toggle').click();
  out.toggle = acts();
  const wave = at('.menu-button');
  point(wave, 'pointerdown', 1, 0.5, 0.5);
  point(wave, 'pointermove', 1, 0.6, 0.5);
  point(at('.menu-radial'), 'pointerdown', 2, 0.5, 0.5);
  point(wave, 'pointerup', 1, 0.6, 0.5);
  point(wave, 'lostpointercapture', 1, 0.6, 0.5);
  out.button = rounded();
  const tap = (type, repeat = false) => wave.dispatchEvent(new KeyboardEvent(type, { key: 'Enter', repeat, bubbles: true }));
  tap('keydown');
  tap('keydown', true);
  wave.dispatchEvent(new FocusEvent('blur'));
  out.byKey = rounded();
  at('.menu-bar button:last-child').click();
  out.defaults = acts();
  const hue = at('.menu-radial');
  point(hue, 'pointermove', 1, 0.1, 0.5);
  point(hue, 'pointerdown', 1, 0.2, 0.5);
  point(hue, 'pointermove', 1, 0.7, 0.5);
  testPuppet.onMenu({ ...root, standing: [[true, [0.5, 0.5]], [false, [0.5, 0.5]], [false, [0.7, 0.5]], [false, [0.5, 0.5]]] }, figure);
  out.kept = at('.menu-radial') === hue;
  point(hue, 'pointercancel', 1, 0.7, 0.5);
  out.radial = rounded();
  const turn = (type, name) => hue.dispatchEvent(new KeyboardEvent(type, { key: name, bubbles: true }));
  turn('keydown', 'ArrowUp');
  turn('keyup', 'ArrowUp');
  out.turned = rounded();
  out.standing = [at('.menu-toggle').getAttribute('aria-pressed'), hue.getAttribute('aria-valuenow')];
  at('.menu-submenu').click();
  out.submenu = acts();
  point(wave, 'pointerdown', 5, 0.5, 0.5);
  testPuppet.onMenu(inner, figure);
  const lean = at('.menu-twoaxis');
  acts();
  point(lean, 'pointerdown', 6, 0.8, 0.9);
  point(lean, 'pointerup', 6, 0.8, 0.9);
  out.drag = rounded();
  const key = (type, name) => lean.dispatchEvent(new KeyboardEvent(type, { key: name, bubbles: true }));
  key('keydown', 'ArrowUp');
  key('keydown', 'ArrowLeft');
  key('keyup', 'ArrowLeft');
  out.pad = rounded();
  at('.menu-bar button').click();
  out.back = acts();
  document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }));
  out.closed = acts();
  testPuppet.onMenu({ ...root, open: false }, figure);
  out.rest = at('#figure-menu').childElementCount;
  document.body.dataset.result = JSON.stringify(out);
});
`);
  assert.deepEqual(result, {
    without: false,
    offered: [true, false],
    asked: [{ kind: 'open' }],
    open: [false, false, true, 'close menu'],
    icon: [128, 0, 0, 128],
    toggle: [{ kind: 'press', index: 0 }],
    button: [{ kind: 'press', index: 1, at: [0.5, 0.5] }, { kind: 'let-go' }],
    byKey: [{ kind: 'press', index: 1, at: [0.5, 0.5] }, { kind: 'let-go' }],
    defaults: [{ kind: 'defaults' }],
    kept: true,
    radial: [{ kind: 'press', index: 2, at: [0.2, 0.5] }, { kind: 'slide', at: [0.7, 0.5] }, { kind: 'slide', at: [0.25, 0.5] }, { kind: 'let-go' }],
    turned: [{ kind: 'press', index: 2, at: [0.75, 0.5] }, { kind: 'let-go' }],
    standing: ['true', '70'],
    submenu: [{ kind: 'press', index: 3 }],
    drag: [{ kind: 'press', index: 0, at: [0.8, 0.9] }, { kind: 'let-go' }],
    pad: [{ kind: 'press', index: 0, at: [0.02, 0.8] }, { kind: 'slide', at: [0, 0.75] }, { kind: 'let-go' }],
    back: [{ kind: 'back' }],
    closed: [{ kind: 'close' }],
    rest: 0,
  }, stderr);
});

test('a page with no token opens on its token field', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('page-open', () => {
  globalThis.fresh = { expanded: document.querySelector('#card-toggle').getAttribute('aria-expanded'), shown: document.querySelector('#token').getClientRects().length > 0, focused: document.activeElement.id };
});
window.addEventListener('test-ready', () => { document.body.dataset.result = JSON.stringify(fresh); });
`);
  assert.deepEqual(result, { expanded: 'true', shown: true, focused: 'token' }, stderr);
});

test('the live microphone can mute and resume without ending its session', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', () => {
  const button = document.querySelector('#mic-mute');
  const puppet = document.querySelector('#puppet');
  const states = [];
  const capture = () => states.push({ capture: testMicrophoneTrack.readyState, muted: button.getAttribute('aria-pressed'), label: button.textContent, live: puppet.getAttribute('aria-pressed'), channel: testChannel.readyState });
  capture();
  button.click();
  capture();
  button.click();
  capture();
  document.body.dataset.result = JSON.stringify(states);
});
`);
  assert.deepEqual(result, [
    { capture: 'live', muted: 'false', label: 'Mute mic', live: 'true', channel: 'open' },
    { capture: 'ended', muted: 'true', label: 'Unmute mic', live: 'true', channel: 'open' },
    { capture: 'live', muted: 'false', label: 'Mute mic', live: 'true', channel: 'open' },
  ], stderr);
});

const voiceprintSetup = (model = constants.speaker.sha256, off = false) => `localStorage.setItem('voice.token.voiceprint', JSON.stringify({ model: ${JSON.stringify(model)}, print: [0.5, 0.75]${off ? ', off: true' : ''} }));`;

test('without a voiceprint for the current model a conversation sends the microphone itself', async () => {
  const result = await runWakePage(`
    return { sent: sentTracks.at(-1) === testMicrophoneOutput, gates: gateStarts.length, prepared: speakerPrepared, label: document.querySelector('#voice-print').textContent, toggle: document.querySelector('#voice-filter').classList.contains('hidden') };
  `, { setup: voiceprintSetup('an earlier model') });
  assert.deepEqual(result, { sent: true, gates: 0, prepared: 0, label: 'Learn my voice', toggle: true });
});

test('voice ID switches a live session both ways, keeps the voiceprint, and off sends the microphone itself', async () => {
  const result = await runWakePage(`
    const toggle = document.querySelector('#voice-filter');
    const state = () => ({ label: toggle.textContent, pressed: toggle.getAttribute('aria-pressed'), hidden: toggle.classList.contains('hidden'), gates: gateStarts.length, closed: gateStarts.map((gate) => gate.closed), sent: (globalThis.replacedTracks ?? []).at(-1)?.gated ?? null, print: localStorage.getItem('voice.token.voiceprint') !== null, live: document.querySelector('#puppet').getAttribute('aria-pressed') });
    const on = { ...state(), sent: sentTracks.at(-1).gated === true };
    toggle.click();
    await until(() => (globalThis.replacedTracks ?? []).length === 1);
    const off = { ...state(), sent: replacedTracks.at(-1) === testMicrophoneOutput };
    toggle.click();
    await until(() => replacedTracks.length === 2);
    const back = state();
    toggle.click();
    await until(() => replacedTracks.length === 3);
    await sleepNow();
    document.querySelector('#puppet').click();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');
    const next = { gates: gateStarts.length, sent: sentTracks.at(-1) === testMicrophoneOutput, stored: JSON.parse(localStorage.getItem('voice.token.voiceprint')) };
    return { on, off, back, next };
  `, { setup: voiceprintSetup() });
  assert.deepEqual(result, {
    on: { label: 'Voice ID on', pressed: 'true', hidden: false, gates: 1, closed: [0], sent: true, print: true, live: 'true' },
    off: { label: 'Voice ID off', pressed: 'false', hidden: false, gates: 1, closed: [1], sent: true, print: true, live: 'true' },
    back: { label: 'Voice ID on', pressed: 'true', hidden: false, gates: 2, closed: [1, 0], sent: true, print: true, live: 'true' },
    next: { gates: 2, sent: true, stored: { model: constants.speaker.sha256, print: [0.5, 0.75], off: true } },
  });
});

test('a voice ID gate that starts late is closed unless it is still wanted, and never outlives its conversation', async () => {
  const result = await runWakePage(`
    const toggle = document.querySelector('#voice-filter');
    const start = __voiceSpeaker.startSpeakerGate;
    const pending = [];
    __voiceSpeaker.startSpeakerGate = (...args) => new Promise((resolve) => pending.push(() => resolve(start(...args))));
    const settle = async () => {
      pending.shift()();
      const gate = gateStarts.at(-1);
      await until(() => gate.closed || globalThis.replacedTracks?.includes(gate.stream.getAudioTracks()[0]));
    };
    toggle.click();
    await until(() => (globalThis.replacedTracks ?? []).length === 1);
    toggle.click();
    toggle.click();
    toggle.click();
    await settle();
    await settle();
    const settled = { closed: gateStarts.map((gate) => gate.closed), sent: replacedTracks.map((track) => track === testMicrophoneOutput ? 'mic' : gateStarts.findIndex((gate) => gate.stream.getAudioTracks()[0] === track)) };
    toggle.click();
    toggle.click();
    await sleepNow();
    await settle();
    return { settled, released: { closed: gateStarts.map((gate) => gate.closed), replaced: replacedTracks.length } };
  `, { setup: voiceprintSetup() });
  assert.deepEqual(result, {
    settled: { closed: [1, 0, 1], sent: ['mic', 'mic', 1] },
    released: { closed: [1, 1, 1, 1], replaced: 4 },
  });
});

test('forgetting the voice during a conversation stops filtering it at once', async () => {
  const result = await runWakePage(`
    document.querySelector('#voice-print').click();
    await until(() => (globalThis.replacedTracks ?? []).length === 1);
    return { closed: gateStarts[0].closed, sent: replacedTracks[0] === testMicrophoneOutput, hidden: document.querySelector('#voice-filter').classList.contains('hidden'), live: document.querySelector('#puppet').getAttribute('aria-pressed') };
  `, { setup: voiceprintSetup() });
  assert.deepEqual(result, { closed: 1, sent: true, hidden: true, live: 'true' });
});

test('voice ID off persists across reloads with no model loaded, and forgetting the voice clears it', async () => {
  const result = await runWakePage(`
    const toggle = document.querySelector('#voice-filter');
    const loaded = { label: toggle.textContent, gates: gateStarts.length, prepared: speakerPrepared, sent: sentTracks.at(-1) === testMicrophoneOutput };
    await sleepNow();
    document.querySelector('#voice-print').click();
    return { loaded, forgotten: { stored: localStorage.getItem('voice.token.voiceprint'), hidden: toggle.classList.contains('hidden'), label: toggle.textContent } };
  `, { setup: voiceprintSetup(constants.speaker.sha256, true) });
  assert.deepEqual(result, {
    loaded: { label: 'Voice ID off', gates: 0, prepared: 0, sent: true },
    forgotten: { stored: null, hidden: true, label: 'Voice ID on' },
  });
});

test('learning a voice happens between conversations, pauses wake listening and stores only the voiceprint', async () => {
  const result = await runWakePage(`
    document.querySelector('#voice-print').click();
    const refused = document.querySelector('#status').textContent;
    await sleepNow();
    await until(() => !testSpotter.closed);
    const spotter = testSpotter;
    const before = spotter.closed;
    document.querySelector('#voice-print').click();
    await until(() => gateStarts.length === 1);
    const learning = gateStarts[0];
    const paused = spotter.closed - before;
    learning.heard({ progress: 0.5 });
    const halfway = document.querySelector('#voice-print').textContent;
    learning.heard({ learned: [0.5, 0.75] });
    await until(() => testSpotter !== spotter);
    return { refused, input: learning.input.getAudioTracks()[0] === testMicrophoneOutput, learnedFrom: learning.voiceprint, paused, halfway, label: document.querySelector('#voice-print').textContent, closed: learning.closed, stored: JSON.parse(localStorage.getItem('voice.token.voiceprint')), status: document.querySelector('#status').textContent, keys: Object.keys(localStorage).sort() };
  `, { setup: voiceprintSetup('an earlier model', true) });
  assert.deepEqual(result, { refused: 'learn your voice between conversations', input: true, learnedFrom: null, paused: 1, halfway: 'Stop learning (50%)', label: 'Forget my voice', closed: 1, stored: { model: constants.speaker.sha256, print: [0.5, 0.75] }, status: 'voice learned: other voices are filtered out', keys: ['voice.token', 'voice.token.voiceprint'] });
});

test('a voiceprint filters each conversation, mute still silences the microphone, and a filter failure falls back to it', async () => {
  const result = await runWakePage(`
    const gate = gateStarts[0];
    const filtered = { prepared: speakerPrepared, input: gate.input.getAudioTracks()[0] === testMicrophoneOutput, voiceprint: gate.voiceprint, sent: sentTracks.at(-1).gated === true };
    document.querySelector('#mic-mute').click();
    const muted = testMicrophoneTrack.readyState;
    document.querySelector('#mic-mute').click();
    gate.heard({ score: { score: 0.75, from: 0, to: 16000, ms: 90 } });
    gate.heard({ error: 'Error: speaker model download failed: 404\\n    at modelBytes' });
    await until(() => (globalThis.replacedTracks ?? []).length && sessionEvents('speaker-score').length);
    const failed = { replaced: replacedTracks[0] === testMicrophoneOutput, closed: gate.closed, status: document.querySelector('#status').textContent, live: document.querySelector('#puppet').getAttribute('aria-pressed') };
    await sleepNow();
    document.querySelector('#puppet').click();
    await until(() => gateStarts.length === 2);
    return { filtered, muted, failed, scores: sessionEvents('speaker-score').map((event) => JSON.parse(event.detail)), next: gateStarts[1].voiceprint };
  `, { setup: voiceprintSetup() });
  assert.deepEqual(result, {
    filtered: { prepared: 1, input: true, voiceprint: [0.5, 0.75], sent: true },
    muted: 'ended',
    failed: { replaced: true, closed: 1, status: 'speaker filter off, hearing everyone: Error: speaker model download failed: 404', live: 'true' },
    scores: [{ score: 0.75, from: 0, to: 16000, ms: 90 }],
    next: [0.5, 0.75],
  });
});

test('forgetting the voice sends the unfiltered microphone from the next conversation', async () => {
  const result = await runWakePage(`
    await sleepNow();
    document.querySelector('#voice-print').click();
    const forgotten = { stored: localStorage.getItem('voice.token.voiceprint'), label: document.querySelector('#voice-print').textContent, status: document.querySelector('#status').textContent };
    document.querySelector('#puppet').click();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');
    return { ...forgotten, gates: gateStarts.length, sent: sentTracks.at(-1) === testMicrophoneOutput };
  `, { setup: voiceprintSetup() });
  assert.deepEqual(result, { stored: null, label: 'Learn my voice', status: 'voice forgotten: conversations hear everyone', gates: 1, sent: true });
});

test('the stage has no decorative wall occluders', async () => {
  const index = await readFile(new URL('../docs/index.html', import.meta.url), 'utf8');
  assert.doesNotMatch(index, /main::(?:before|after)/);
});

for (const viewport of layoutViewports) test(`stage UI stays outside the puppet projection at ${viewport.name} size`, async () => {
  const index = await readFile(new URL('../docs/index.html', import.meta.url), 'utf8');
  const style = /<style>[\s\S]*?<\/style>/.exec(index)[0];
  const header = /<header>[\s\S]*?<\/header>/.exec(index)[0];
  const main = /<main[\s\S]*?<\/main>/.exec(index)[0].replace('class="hidden"', '');
  const dock = /<div class="dock">[\s\S]*?\n<\/div>/.exec(index)[0];
  const { result, stderr } = await runPuppetPage(`<!doctype html><html><head><meta name="viewport" content="width=device-width, initial-scale=1">${style}</head><body>${header}${main}${dock}<script type="module">
  import { PuppetRuntime } from '/puppet.js';
  const stageHeight = Math.round(visualViewport?.height ?? innerHeight);
  document.querySelector('main').style.setProperty('--stage-height', stageHeight + 'px');
  const runtime = new PuppetRuntime(document.querySelector('#puppet'));
  runtime.pause();
  const { view } = runtime;
  // Clip space's Y runs down.
  const seen = (x) => ({ x: (view[0] * x + view[12]) / view[15], y: -view[13] / view[15] });
  const feet = seen(0);
  runtime.dispose();
  const rect = (element) => { const value = element.getBoundingClientRect(); return { left: value.left, right: value.right, top: value.top, bottom: value.bottom }; };
  const puppet = rect(document.querySelector('#puppet'));
  const reach = [-0.9, 0.9].map((x) => (seen(x).x + 1) / 2 * (puppet.right - puppet.left) + puppet.left);
  const figure = { left: reach[0], right: reach[1], top: puppet.top, bottom: puppet.top + (1 - feet.y) / 2 * (puppet.bottom - puppet.top) };
  const selectors = ['header', '#puppet-credit', '#controls', '.display', '.ledger', '.grip[data-pane="ledger"]', '.grip[data-pane="display"]'];
  const overlaps = (a, b) => a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top;
  const result = selectors.map((selector) => ({ selector, rect: rect(document.querySelector(selector)) })).filter((item) => overlaps(item.rect, figure));
  const regions = selectors.map((selector) => ({ selector, rect: rect(document.querySelector(selector)) })).filter(({ rect }) => rect.right > rect.left && rect.bottom > rect.top);
  const collisions = regions.flatMap((left, index) => regions.slice(index + 1).filter((right) => overlaps(left.rect, right.rect)).map((right) => ({ left, right })));
  const shown = [...document.querySelectorAll('#controls button, #controls select, #controls textarea')].filter((element) => element.getClientRects().length).map((element) => element.id);
  document.body.dataset.result = JSON.stringify({ puppet, figure, result, collisions, shown, display: rect(document.querySelector('#display')), ledger: rect(document.querySelector('.ledger')), column: rect(document.querySelector('.control')), controls: rect(document.querySelector('#controls')), stage: rect(document.querySelector('main')), pageHeight: document.documentElement.scrollHeight, viewportWidth: innerWidth, stageHeight });
  </script></body></html>`, { scale: viewport.scale, size: `${viewport.width},${viewport.height}`, mobile: viewport.mobile });
  assert.deepEqual(result?.result, [], `${viewport.name}: ${JSON.stringify(result)}\n${stderr}`);
  assert.deepEqual(result.collisions, [], `${viewport.name}: ${JSON.stringify(result.collisions)}`);
  assert.deepEqual(result.shown, ['mic-mute', 'card-toggle'], `${viewport.name} minimized card`);
  assert.ok(result.pageHeight <= viewport.height, `${viewport.name} must remain one screen: ${result.pageHeight}`);
  assert.ok(result.controls.left >= 0 && result.controls.right <= result.viewportWidth && result.controls.bottom <= result.stageHeight, `${viewport.name} card leaves the screen: ${JSON.stringify(result.controls)}`);
  assert.ok(result.figure.bottom > result.puppet.top + 0.8 * (result.puppet.bottom - result.puppet.top), `${viewport.name} projected feet must sit near the canvas bottom: ${JSON.stringify(result.figure)}`);
  for (const pane of [result.display, result.ledger]) assert.ok(pane.top >= result.stage.top && pane.bottom <= result.stage.bottom && pane.right - pane.left > 100 && pane.bottom - pane.top > 80, `${viewport.name} pane escapes the stage or collapses: ${JSON.stringify(pane)}`);
  if (!viewport.mobile) {
    assert.ok(result.controls.top >= result.puppet.bottom, `${viewport.name} card intersects the puppet canvas: ${JSON.stringify(result)}`);
    const wing = Math.min(result.ledger.right - result.ledger.left, result.display.right - result.display.left);
    assert.ok(result.puppet.left <= result.column.left - wing && result.puppet.right >= result.column.right + wing && Math.abs(result.puppet.left + result.puppet.right - result.column.left - result.column.right) <= 1, `${viewport.name} canvas must centre on the stage and reach the outer edge of the narrower pane: ${JSON.stringify(result)}`);
  }
});

for (const viewport of layoutViewports) test(`the status line stays stationary across status changes at ${viewport.name} size`, async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', () => {
  const status = document.querySelector('#status');
  const box = () => { const value = document.querySelector('header').getBoundingClientRect(); return [value.left, value.top, value.width, value.height]; };
  const boxes = {};
  for (const [name, text] of Object.entries({ empty: '', short: 'sent', long: ${JSON.stringify(smokeStatusText)}, longer: ${JSON.stringify(smokeStatusText.repeat(3))} })) { status.textContent = text; boxes[name] = box(); }
  document.body.dataset.result = JSON.stringify({ boxes, viewportWidth: innerWidth });
});
`, { scale: viewport.scale, size: `${viewport.width},${viewport.height}`, mobile: viewport.mobile });
  assert.ok(result, stderr);
  for (const [name, box] of Object.entries(result.boxes)) assert.ok(box[0] >= 0 && box[0] + box[2] <= result.viewportWidth, `${viewport.name} header overflows with ${name} status text: ${JSON.stringify(box)}`);
  for (const [name, box] of Object.entries(result.boxes)) assert.deepEqual(box, result.boxes.empty, `${viewport.name} status line moved with ${name} status text: ${JSON.stringify(result.boxes)}`);
});

for (const [size, axis, grows] of [['1440,900', 'width', { ledger: 'ArrowRight', display: 'ArrowLeft' }], ['390,844', 'height', { ledger: 'ArrowUp', display: 'ArrowUp' }]]) test(`each pane grip resizes its pane by ${axis}, saves the size, restores it on load and resets on double-click at ${size}`, async () => {
  const suffix = axis === 'width' ? 'w' : 'h';
  const { result, stderr } = await runPage(`
localStorage.setItem('voice.token.panes', JSON.stringify({ 'ledger-${suffix}': 130, 'display-${suffix}': 140 }));
window.addEventListener('test-ready', () => {
  const result = {};
  for (const [pane, key] of Object.entries(${JSON.stringify(grows)})) {
    const element = document.querySelector('#' + pane);
    const grip = document.querySelector('.grip[data-pane="' + pane + '"]');
    const size = () => Math.round(element.getBoundingClientRect().${axis});
    const restored = size();
    grip.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true }));
    result[pane] = { restored, grown: size(), saved: JSON.parse(localStorage.getItem('voice.token.panes'))[pane + '-${suffix}'] };
  }
  for (const grip of document.querySelectorAll('.grip')) grip.dispatchEvent(new MouseEvent('dblclick', { bubbles: true }));
  result.stored = localStorage.getItem('voice.token.panes');
  result.orientation = document.querySelector('.grip').getAttribute('aria-orientation');
  document.body.dataset.result = JSON.stringify(result);
});
`, { size });
  assert.deepEqual(result, { ledger: { restored: 130, grown: 154, saved: 154 }, display: { restored: 140, grown: 164, saved: 164 }, stored: '{}', orientation: axis === 'width' ? 'vertical' : 'horizontal' }, stderr);
});

for (const [width, height] of [[1440, 900], [390, 844]]) test(`a full display panel keeps its grip, selects text by drag or double-click, survives taps and touches, and leaves by dragging the grip back, back or Escape at ${width}x${height}`, async () => {
  const result = await driveLifecycle(`window.addEventListener('test-ready', () => { document.body.dataset.ready = 'yes'; });`, async ({ page, evaluate, until }) => {
    await page('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: 1, mobile: false });
    await until(`document.body?.dataset.ready === 'yes'`);
    await evaluate(`testPicture(Uint8Array.from(atob('iVBORw0KGgoAAAANSUhEUgAAAAQAAAADCAIAAAA7ljmRAAAAEElEQVR4nGM4kGAARww4OQA6Fg/BwfqvjwAAAABJRU5ErkJggg=='), (c) => c.charCodeAt(0))).then((image) => replyFromHub('unknown', 'display', [], 1, { display: { markdown: 'Pick these words\\n\\n| a | b |\\n|---|---|\\n| one | two |', image } }))`);
    await until(`document.querySelector('#display img')?.naturalWidth === 4`);
    await until(`document.querySelector('.grip').getAttribute('aria-orientation') === '${width < 720 ? 'horizontal' : 'vertical'}'`);
    await evaluate(`globalThis.popstates = 0; addEventListener('popstate', () => popstates++); 0`);
    const grip = '.grip[data-pane="display"]';
    const full = () => evaluate(`document.querySelector('#display').classList.contains('full')`);
    const box = (selector) => evaluate(`(() => { const box = document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect(); return { left: box.left, right: box.right, top: box.top, bottom: box.bottom, x: box.left + box.width / 2, y: box.top + box.height / 2 }; })()`);
    const mouse = (type, { x, y }, clickCount = 1) => page('Input.dispatchMouseEvent', { type, x, y, button: 'left', buttons: type === 'mouseReleased' ? 0 : 1, clickCount });
    const drag = async (from, to) => {
      await mouse('mousePressed', from);
      for (let step = 1; step <= 8; step++) await mouse('mouseMoved', { x: from.x + (to.x - from.x) * step / 8, y: from.y + (to.y - from.y) * step / 8 });
      await mouse('mouseReleased', to);
    };
    const enter = async () => {
      for (let pull = 0; pull < 3 && !await full(); pull++) {
        const from = await box(grip);
        await drag(from, width < 720 ? { x: from.x, y: 0 } : { x: 0, y: from.y });
      }
      return full();
    };
    const settle = () => evaluate('new Promise((resolve) => requestAnimationFrame(() => resolve(0)))');
    const selected = () => evaluate('getSelection().toString()');
    const dragSelect = async () => {
      await evaluate('getSelection().removeAllRanges()');
      const words = await box('.display-item p');
      await drag({ x: words.left + 1, y: words.y }, { x: words.right - 1, y: words.y });
      await settle();
      return [await selected(), await full()];
    };
    const doubleClick = async () => {
      await evaluate('getSelection().removeAllRanges()');
      const words = await box('.display-item p');
      const point = { x: words.left + 8, y: words.y };
      for (const count of [1, 2]) { await mouse('mousePressed', point, count); await mouse('mouseReleased', point, count); }
      await settle();
      return [await selected(), await full()];
    };
    const popped = async (action) => {
      const before = await evaluate('popstates');
      await action();
      await until(`popstates > ${before}`);
      return !await full();
    };
    const depth = await evaluate('history.length');
    const outcome = {};
    outcome.normalDrag = await dragSelect();
    outcome.normalDoubleClick = await doubleClick();
    outcome.entered = await enter();
    const [handle, pane] = [await box(grip), await box('#display')];
    outcome.gripShown = await evaluate(`document.elementFromPoint(${handle.x}, ${handle.y})?.closest('.grip') === document.querySelector(${JSON.stringify(grip)})`)
      && handle.left >= 0 && handle.top >= 0 && handle.right <= width && handle.bottom <= height
      && (width < 720 ? handle.bottom <= pane.top : handle.right <= pane.left);
    const image = await box('#display img');
    await mouse('mousePressed', image);
    await mouse('mouseReleased', image);
    await settle();
    outcome.tapStays = await full();
    outcome.fullDrag = await dragSelect();
    outcome.fullDoubleClick = await doubleClick();
    await page('Emulation.setTouchEmulationEnabled', { enabled: true, maxTouchPoints: 1 });
    const words = await box('.display-item p');
    await page('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x: words.left + 8, y: words.y }] });
    await page('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
    await settle();
    await page('Emulation.setTouchEmulationEnabled', { enabled: false });
    outcome.touchStays = await full();
    const back = await box(grip);
    outcome.dragLeft = await popped(() => drag(back, { x: width < 720 ? back.x : width / 2, y: width < 720 ? height / 2 : back.y }));
    outcome.dragState = await evaluate('JSON.stringify(history.state)');
    outcome.backEntered = await enter();
    outcome.backLeft = await popped(() => evaluate('history.back()'));
    await popped(() => evaluate('history.forward()'));
    outcome.forwardState = await evaluate(`JSON.stringify([document.querySelector('#display').classList.contains('full'), history.state])`);
    outcome.escapeEntered = await enter();
    outcome.escapeLeft = await popped(() => page('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27 }));
    outcome.historyGrew = await evaluate('history.length') - depth;
    outcome.stillFull = await full();
    return outcome;
  });
  const words = ['Pick these words', false];
  assert.deepEqual(result, { normalDrag: words, normalDoubleClick: ['Pick', false], entered: true, gripShown: true, tapStays: true, fullDrag: [words[0], true], fullDoubleClick: ['Pick', true], touchStays: true, dragLeft: true, dragState: 'null', backEntered: true, backLeft: true, forwardState: '[false,null]', escapeEntered: true, escapeLeft: true, historyGrew: 2, stillFull: false });
});

for (const stored of ['{', 'null', '{"ledger-w":"wide","display-w":99999}']) test(`stored pane sizes ${stored} neither break the page nor escape the pane limits`, async () => {
  const { result, stderr } = await runPage(`
localStorage.setItem('voice.token.panes', ${JSON.stringify(stored)});
window.addEventListener('test-ready', () => {
  const width = (selector) => Math.round(document.querySelector(selector).getBoundingClientRect().width);
  const measured = { ledger: width('#ledger'), display: width('#display'), stage: width('.control') };
  measured.limit = innerWidth - 36 - 32 - 200 - measured.ledger;
  document.querySelector('.grip[data-pane="display"]').dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowLeft', bubbles: true }));
  measured.saved = JSON.parse(localStorage.getItem('voice.token.panes'))['display-w'];
  measured.full = document.querySelector('#display').classList.contains('full');
  document.body.dataset.result = JSON.stringify(measured);
});
`, { size: '1440,900' });
  assert.ok(result, stderr);
  const huge = stored.includes('99999');
  assert.equal(result.ledger, Math.round(1440 * .22));
  assert.equal(result.display, huge ? result.limit : Math.round(1440 * .24));
  assert.ok(result.stage >= 200, JSON.stringify(result));
  assert.equal(result.saved, huge ? result.limit : Math.round(1440 * .24) + 24);
  assert.equal(result.full, false);
});

test('Android DPR 3 keeps the visual stage height stable and renders after sixty seconds', async () => {
  const { result, stderr } = await runPage(`
  const heights = [];
  window.addEventListener('page-open', () => new ResizeObserver(() => heights.push(document.querySelector('#puppet').clientHeight)).observe(document.querySelector('#puppet')));
  window.addEventListener('test-ready', () => {
    const initial = document.querySelector('#puppet').clientHeight;
  setTimeout(() => {
      const canvas = document.querySelector('#puppet');
      const pixel = canvas.getContext('2d').getImageData(Math.floor(canvas.width / 2), Math.floor(canvas.height / 2), 1, 1).data;
      document.body.dataset.result = JSON.stringify({ viewportHeight: Math.round(visualViewport.height), stageHeight: document.querySelector('#conversation').clientHeight, heights, initial, settled: canvas.clientHeight, loaded: testPuppet.humanoidBone > 0, visible: pixel[3] > 0 });
  }, 60000);
  });
  `, { scale: 3, size: '390,844', virtualTime: true, mobile: true });
  assert.ok(result?.loaded && result.visible, `${JSON.stringify(result)}\n${stderr}`);
  assert.equal(result.settled, result.initial);
  assert.ok(result.stageHeight > 0 && result.stageHeight <= result.viewportHeight);
  assert.deepEqual(result.heights, result.heights.map(() => result.settled));
});

test('tapping the puppet starts standing and tapping it again stops sitting', async () => {
  const { result, stdout, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  const poses = () => testPuppet.calls.filter(([name]) => name === 'pose').map(([, pose]) => pose);
  document.querySelector('#puppet').click();
  await until(() => poses().at(-1) === 'sit');
  document.body.dataset.result = JSON.stringify(poses());
});
`);
  const observed = /data-start-test="([^"]*)"/.exec(stdout)?.[1] ?? 'start path did not settle';
  assert.equal(observed, 'puppet', `${observed}\n${stderr}`);
  assert.deepEqual(result, ['stand', 'listen', 'sit'], stderr);
});

for (const viewport of layoutViewports) test(`puppet states have no duplicate text at ${viewport.name} size`, async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  const text = () => document.body.innerText;
  const listening = text();
  hear('Where is the report?');
  delegateTurn('state_1');
  await until(() => globalThis.delegateFrames?.length);
  const waiting = text();
  replyFromHub('state_1', 'state_stamp', ['On the display.'], 12);
  await until(() => globalThis.hubAcks?.includes('state_stamp'));
  const answered = text();
  document.querySelector('#puppet').click();
  await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'false');
  document.body.dataset.result = JSON.stringify({ states: { listening, waiting, answered, ended: text() }, statusTextWrites });
});
`, { scale: viewport.scale, size: `${viewport.width},${viewport.height}`, mobile: viewport.mobile });
  assert.ok(result, stderr);
  const states = result.states;
  const removed = ['ready', 'opening microphone', 'live', 'conversation off', 'session ended', 'listening', 'waiting for the hub', 'asleep', 'awake', 'sleep', 'woken'];
  for (const [state, text] of Object.entries(states)) {
    for (const value of removed) assert.equal(text.toLowerCase().includes(value.toLowerCase()), false, `${viewport.name} ${state} exposes ${value}: ${text}`);
  }
  for (const text of result.statusTextWrites) {
    for (const value of removed) assert.equal(text.toLowerCase().includes(value.toLowerCase()), false, `${viewport.name} header exposed ${value}: ${text}`);
  }
  assert.match(states.waiting, /sent to hub: Where is the report\?/);
  assert.match(states.waiting, /hub reply: waiting…/);
  assert.match(states.answered, /sent to hub: Where is the report\?[\s\S]*hub reply: On the display\./);
});

test('a forced page error reaches the fleet catcher line in headless Chromium', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  setTimeout(() => { throw new TypeError('forced page fault'); });
  await until(() => fleetLines.length);
  document.body.dataset.result = JSON.stringify(fleetLines);
});
`);
  assert.deepEqual(result, ['fleet-error: voice/page — TypeError: forced page fault'], stderr);
});

test('a forced page error carries browser and WebGPU identity', async () => {
  const { result: event, stderr } = await runPage(`
Object.defineProperty(navigator, 'gpu', { value: undefined });
window.addEventListener('test-ready', async () => {
  const fault = () => telemetryBatches.flat().find((event) => event.message === 'identified page fault');
  setTimeout(() => { throw new TypeError('identified page fault'); });
  await until(fault);
  document.body.dataset.result = JSON.stringify(fault());
});
`);
  assert.ok(event, stderr);
  assert.match(event.user_agent, /Chrome/);
  assert.equal(event.webgpu_adapter, false);
});

test('a page error is reported while the WebGPU probe is still pending', async () => {
  const { result: event, stderr } = await runPage(`
Object.defineProperty(navigator, 'gpu', { value: { requestAdapter: () => new Promise(() => {}) } });
window.addEventListener('test-ready', async () => {
  const fault = () => telemetryBatches.flat().find((event) => event.message === 'unprobed page fault');
  setTimeout(() => { throw new TypeError('unprobed page fault'); });
  await until(fault);
  document.body.dataset.result = JSON.stringify(fault());
});
`);
  assert.ok(event, stderr);
  assert.match(event.user_agent, /Chrome/);
  assert.equal(event.webgpu_adapter, null);
});

test('a resent telemetry batch keeps its batch id', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  const carriesFault = (events) => events.some((event) => event.message === 'resent page fault');
  const ids = [];
  globalThis.refuseTelemetry = (batch) => {
    if (!carriesFault(batch.events)) return false;
    ids.push(batch.batch_id);
    return ids.length === 1;
  };
  setTimeout(() => { throw new TypeError('resent page fault'); });
  await until(() => telemetryBatches.some(carriesFault));
  document.body.dataset.result = JSON.stringify({ ids, events: telemetryBatches.flat().filter((event) => event.message === 'resent page fault').length });
});
`);
  assert.ok(result, stderr);
  assert.equal(result.ids.length, 2, stderr);
  assert.equal(result.ids[0], result.ids[1]);
  assert.equal(result.events, 1);
});

test('session open and close arrive as two batched telemetry events', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', () => {
  document.querySelector('#puppet').click();
  globalThis.onTelemetry = () => {
    const names = telemetryBatches.flat().filter((event) => event.kind === 'session').map((event) => event.name);
    if (names.includes('close')) document.body.dataset.result = JSON.stringify(names);
  };
});
`);
  assert.deepEqual(result, ['live-config-sdp-answer', 'live-config-session-started', 'open', 'close'], stderr);
});

test('a fresh page shows the active puppet at rest before anything taps it', async () => {
  const { result, stderr } = await runPage(`
globalThis.skipTap = true;
window.addEventListener('test-ready', async () => {
  await until(() => globalThis.clipMovement);
  document.body.dataset.result = JSON.stringify({ requests: puppetRequests, prompt: !document.querySelector('#puppet-prompt').classList.contains('hidden'), pressed: document.querySelector('#puppet').getAttribute('aria-pressed'), calls: testPuppet.calls });
});
`);
  assert.deepEqual(result, { requests: ['42'], prompt: false, pressed: 'false', calls: [] }, stderr);
});

test('a late avatar catalog loads once after the voice session is already open', async () => {
  const { result, stderr } = await runPage(`
globalThis.holdPuppetCatalog = true;
window.addEventListener('test-ready', () => {
  const before = { pressed: document.querySelector('#puppet').getAttribute('aria-pressed'), transfers: [...transferOrder], spotter: Boolean(testSpotter) };
  releasePuppetCatalog();
  until(() => spans().some((span) => span.name === 'avatar-load')).then(() => {
    document.body.dataset.result = JSON.stringify({ before, requests: puppetRequests, pressed: document.querySelector('#puppet').getAttribute('aria-pressed') });
  });
});
`);
  assert.deepEqual(result, { before: { pressed: 'true', transfers: [], spotter: true }, requests: ['42'], pressed: 'true' }, stderr);
});

test('the page loads the active puppet and its clips without fetching inactive puppets', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  await until(() => spans().some((span) => span.name === 'avatar-load'));
  document.body.dataset.result = JSON.stringify({ requests: puppetRequests, cacheKeys: [...puppetCache.keys()].map((url) => new URL(url).pathname.split('/').at(-1)), clipMovement, firstVisible: { ...firstVisible, order: firstVisible.order.slice(0, 1) } });
});
`);
  assert.deepEqual(result, { requests: ['42'], cacheKeys: ['42', 'sit.fbx', 'idle.fbx'].map(hashOf), clipMovement: { before: 0, after: 2, loaded: [['sit', { clip: 'sit.fbx' }], ['idle', { clip: 'idle.fbx' }]] }, firstVisible: { playable: 'Standing', order: ['42'] } }, stderr);
});

test('a first switch to an unseen puppet sits right after its first render, with no relay traffic between, and the selector stays live', async () => {
  const { result, stderr } = await runPage(`
globalThis.relayLatency = 500;
window.addEventListener('test-ready', async () => {
  await until(() => globalThis.clipMovement);
  const choice = document.querySelector('#puppet-choice');
  let disabled = false;
  new MutationObserver(() => { disabled ||= choice.disabled; }).observe(choice, { attributes: true });
  const booted = firstVisible;
  const seated = clipMovement;
  choice.value = '43';
  choice.dispatchEvent(new Event('change'));
  let rendered;
  const poll = setInterval(() => {
    if (!rendered && firstVisible !== booted) rendered = { sent: sentVerbs.length };
    if (!rendered || clipMovement === seated) return;
    clearInterval(poll);
    document.body.dataset.result = JSON.stringify({ sentBetween: sentVerbs.slice(rendered.sent), disabled, selected: choice.value });
  }, 4);
});
`, { virtualTime: true });
  assert.ok(result, stderr);
  assert.deepEqual(result.sentBetween, [], stderr);
  assert.equal(result.disabled, false);
  assert.equal(result.selected, '43');
});

test('a drawing context lost and restored shows the avatar worn, or the one that was loading, even if it failed before the loss was announced', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  await until(() => globalThis.clipMovement);
  const choice = document.querySelector('#puppet-choice');
  const context = (event) => document.querySelector('#puppet').dispatchEvent(new Event('webglcontext' + event));
  const loads = () => spans().filter((span) => span.name === 'avatar-load').length;
  context('lost');
  context('restored');
  await until(() => loads() === 2);
  const worn = choice.value;
  globalThis.holdPuppet = '43';
  choice.value = '43';
  choice.dispatchEvent(new Event('change'));
  await until(() => globalThis.releasePuppet);
  context('lost');
  context('restored');
  releasePuppet();
  await until(() => loads() === 4);
  const second = choice.value;
  const { load } = testPuppet;
  Object.assign(testPuppet, { lost: true, load: async () => { throw new Error('no context'); } });
  choice.value = '44';
  choice.dispatchEvent(new Event('change'));
  await until(() => loads() === 5);
  await nextTask();
  context('lost');
  Object.assign(testPuppet, { lost: false, load });
  context('restored');
  await until(() => loads() === 6);
  document.body.dataset.result = JSON.stringify({ worn, then: second, last: choice.value, status: document.querySelector('#status').textContent });
});
`);
  assert.deepEqual(result, { worn: '42', then: '43', last: '44', status: '' }, stderr);
});

test('choosing again mid-load supersedes the pending puppet without an error', async () => {
  const { result, stderr } = await runPage(`
globalThis.holdPuppet = '43';
window.addEventListener('test-ready', async () => {
  await until(() => globalThis.clipMovement);
  const choice = document.querySelector('#puppet-choice');
  choice.value = '43';
  choice.dispatchEvent(new Event('change'));
  until(() => globalThis.releasePuppet).then(async () => {
    choice.value = '44';
    choice.dispatchEvent(new Event('change'));
    releasePuppet();
    await until(() => spans().filter((span) => span.name === 'avatar-load').length === 3);
    document.body.dataset.result = JSON.stringify({ selected: choice.value, status: document.querySelector('#status').textContent, requests: puppetRequests, seated: clipMovement.after });
  });
});
`);
  assert.deepEqual(result, { selected: '44', status: '', requests: ['42', '43', '44'], seated: 4 }, stderr);
});

test('each avatar load reaches the relay as one trace with a span per stage', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  await until(() => spans().some((span) => span.name === 'avatar-load'));
  document.body.dataset.result = JSON.stringify(spans());
});
`);
  const spans = result ?? [];
  const root = spans.find((span) => span.name === 'avatar-load');
  assert.ok(root, stderr);
  const attributes = (span) => Object.fromEntries(span.attributes.map(({ key, value }) => [key, value.stringValue]));
  assert.equal(attributes(root)['avatar.file'], 'model-42.vrm');
  assert.match(attributes(root)['user_agent.original'], /Chrome/);
  const stages = spans.filter((span) => span.parentSpanId === root.spanId);
  assert.deepEqual(stages.map((span) => span.name), ['bytes', 'select', 'clips', 'animate']);
  assert.deepEqual(stages.map(attributes), [{ 'puppet.bytes': '3' }, {}, { 'puppet.clips': '2' }, {}]);
  assert.ok(spans.every((span) => span.traceId === root.traceId && span.status === undefined && BigInt(span.endTimeUnixNano) >= BigInt(span.startTimeUnixNano)));
});

test('choosing an inactive puppet fetches only that puppet on demand', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  const loads = () => spans().filter((span) => span.name === 'avatar-load').length;
  await until(loads);
  const choice = document.querySelector('#puppet-choice');
  choice.value = '43';
  choice.dispatchEvent(new Event('change'));
  await until(() => loads() === 2);
  document.body.dataset.result = JSON.stringify({ requests: puppetRequests, selected: choice.value, disabled: choice.disabled, options: [...choice.options].map((option) => [option.value, option.textContent]) });
});
`);
  assert.deepEqual(result, { requests: ['42', '43'], selected: '43', disabled: false, options: [['42', 'model-42.vrm'], ['43', 'model-43.vrm'], ['44', 'model-44.vrm']] }, stderr);
});

test('authenticated text box sends a URL verbatim and informs an open Live session', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  document.querySelector('#share-text').value = 'https://example.test/a?q=one';
  document.querySelector('#share-send').click();
  await until(() => !['', 'sending…'].includes(document.querySelector('#status').textContent));
  document.body.dataset.result = JSON.stringify({ sent: globalThis.sentShare?.metadata?.text, status: document.querySelector('#status').textContent, notices: told(({ channel }) => channel === 'commentary') });
});
`);
  assert.deepEqual(result, { sent: 'https://example.test/a?q=one', status: 'sent', notices: [['session.context.append', 'commentary', null, 'A link arrived.']] }, stderr);
});

test('a rejected submission immediately restores its controls and reports the reason', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', () => {
  document.querySelector('#share-text').value = 'reject';
  document.querySelector('#share-send').click();
  until(() => !['', 'sending…'].includes(document.querySelector('#status').textContent)).then(() => {
    document.body.dataset.result = JSON.stringify({ status: document.querySelector('#status').textContent, disabled: document.querySelector('#share-send').disabled });
  });
});
`);
  assert.deepEqual(result, { status: 'hub queue is full', disabled: false }, stderr);
});

test('a display payload appears newest first without changing the puppet gesture while a plain hub reply adds nothing', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  const image = await testPicture(Uint8Array.from([137,80,78,71,13,10,26,10]));
  replyFromHub('unknown', 'display_1', [], 1, { display: { markdown: '**Result** details', link: 'https://example.test/result', image } });
  replyFromHub('unknown', 'display_2', [], 1, { display: { markdown: 'Newest' } });
  replyFromHub('unknown', 'plain', ['plain'], 1);
  until(() => globalThis.hubAcks?.length === 3 && document.querySelectorAll('.display-item').length === 2).then(() => {
    document.body.dataset.result = JSON.stringify({ count: document.querySelectorAll('.display-item').length, first: document.querySelector('.display-item')?.textContent, link: document.querySelector('.display-item:last-child a')?.href, image: Boolean(document.querySelector('.display-item:last-child img')), gestured: testPuppet.calls.some((call) => call[0] === 'gesture') });
  });
});
`);
  assert.deepEqual(result, { count: 2, first: 'Newest', link: 'https://example.test/result', image: true, gestured: false }, stderr);
});

test('a spoken reply asks for its picture only as its words start, and one that cannot be had says so beside the words', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  const png = Uint8Array.from(atob('iVBORw0KGgoAAAANSUhEUgAAAAQAAAADCAIAAAA7ljmRAAAAEElEQVR4nGM4kGAARww4OQA6Fg/BwfqvjwAAAABJRU5ErkJggg=='), (c) => c.charCodeAt(0));
  const image = await testPicture(png);
  const asked = () => sentVerbs.filter((verb) => verb === 'asset').length;
  await until(() => transferOrder.includes('idle.fbx'));
  const before = asked();
  replyFromHub('unknown', 'spoken', ['Here it is.'], 1, { display: { markdown: 'Shown', image } });
  await until(() => globalThis.hubAcks?.includes('spoken'));
  await new Promise((resolve) => setTimeout(resolve, 200));
  const early = asked() - before;
  speech('unknown', 'spoken', 'Here it is.');
  endSpeech('unknown', 'spoken');
  await until(() => document.querySelector('.display-item img')?.naturalWidth === 4);
  const bytes = new Uint8Array(await (await fetch(document.querySelector('.display-item img').src)).arrayBuffer());
  replyFromHub('unknown', 'lost', [], 1, { display: { markdown: 'Without', image: { mime: 'image/png', contentHash: 'f'.repeat(64) } } });
  await until(() => /unavailable/.test(document.querySelector('.display-item')?.textContent));
  document.body.dataset.result = JSON.stringify({ early, asked: asked() - before, items: [...document.querySelectorAll('.display-item')].map((item) => item.textContent), whole: bytes.length === png.length && bytes.every((byte, index) => byte === png[index]) });
});
`);
  assert.deepEqual(result, { early: 0, asked: 2, items: ['WithoutPicture unavailable: no such asset', 'Shown'], whole: true }, stderr);
});

for (const size of ['720,1280', '1440,900']) test(`the delegation log keeps its newest entry in view at ${size}`, async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  ${appendEntries}
  const log = document.querySelector('#log');
  log.dispatchEvent(new Event('scroll'));
  hear('newest');
  document.body.dataset.result = JSON.stringify({ overflow: log.scrollHeight - log.clientHeight, below: log.scrollHeight - log.scrollTop - log.clientHeight });
});
`, { size });
  assert.ok(result?.overflow > 1 && result.below <= 1, `${size}: ${JSON.stringify(result)}\n${stderr}`);
});

test('the delegation log renders every trace kind and delegation field', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  await playReply('prior', 'prior', 'I will inspect the fixture.');
  hear('Check the fixture stream.');
  delegateTurn('fixture');
  await until(() => globalThis.delegateFrames?.length);
  replyFromHub('fixture', 'fixture', ['The fixture is complete.'], 42);
  until(() => globalThis.hubAcks?.includes('fixture')).then(() => { document.body.dataset.result = JSON.stringify(document.querySelector('#log').innerText); });
});
`, { size: '1440,900' });
  const observed = result ?? '';
  const expected = ['HUB SPEECH', 'spoke: I will inspect the fixture.', 'MODEL HEARD', 'heard: Check the fixture stream.', 'DELEGATED', 'sent to hub: Check the fixture stream.', 'context sent: [{"speaker":"live","text":"I will inspect the fixture."}]', 'hub reply: The fixture is complete.', 'hub timing: 42 ms'];
  for (const value of expected) assert.ok(observed.includes(value), `${value}\n${observed}\n${stderr}`);
});

test('the delegation log does not move when an entry arrives after scrolling to the top', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  ${appendEntries}
  const log = document.querySelector('#log');
  log.scrollTop = 0;
  log.dispatchEvent(new Event('scroll'));
  const before = log.scrollTop;
  hear('newest');
  delegateTurn('scroll_newest');
  document.body.dataset.result = JSON.stringify(log.scrollTop === before);
});
`);
  assert.equal(result, true, stderr);
});

test('a delegated turn reaches the relay as one trace whose delegate span is its traceparent', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  hear('Check the weather.');
  delegateTurn('dlg');
  await until(() => globalThis.delegateFrames?.length);
  replyFromHub('dlg', 'stamp_1', ['Sunny.']);
  await until(() => globalThis.hubAcks?.includes('stamp_1'));
  speech('dlg', 'stamp_1', 'Sunny.');
  endSpeech('dlg', 'stamp_1');
  await until(() => spans().some((span) => span.name === 'turn'));
  document.body.dataset.result = JSON.stringify({ batches: globalThis.spanBatches ?? [], delegates: globalThis.delegateFrames ?? [] });
});
`);
  const { batches, delegates } = result ?? {};
  const traced = batches?.flat() ?? [];
  const spans = traced.filter((span) => span.traceId === traced.find((turn) => turn.name === 'turn')?.traceId);
  assert.deepEqual(spans.map((span) => span.name).sort(), ['await-speech', 'decide', 'delegate', 'hear', 'turn'], stderr);
  assert.ok(spans.every((span) => span.traceId === spans[0].traceId && span.status === undefined));
  const delegated = spans.find((span) => span.name === 'delegate');
  assert.deepEqual(delegates.map(({ id, traceparent }) => [id, traceparent]), [['dlg', `00-${delegated.traceId}-${delegated.spanId}-01`]]);
});

test('a client delegation hands the hub the exact transcript heard since the last delegation and the visible turns before it', async () => {
  const { result: frames, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  hear('Hello there.');
  delegateTurn('item_first');
  await until(() => globalThis.delegateFrames?.length === 1);
  say('Hi.', 0, 10);
  hear("What's in ");
  hear('the build ');
  hear('queue right now?');
  delegateTurn('item_exact');
  await until(() => globalThis.delegateFrames?.length === 2);
  document.body.dataset.result = JSON.stringify(globalThis.delegateFrames ?? []);
});
`);
  assert.ok(frames, stderr);
  assert.deepEqual(frames.map(({ id, text, context }) => ({ id, text, context })), [
    { id: 'item_first', text: 'Hello there.', context: [] },
    { id: 'item_exact', text: "What's in the build queue right now?", context: [{ speaker: 'user', text: 'Hello there.' }] },
  ]);
  assert.ok(frames.every((frame) => Number.isFinite(frame.duration_ms) && /^00-[0-9a-f]{32}-[0-9a-f]{16}-01$/.test(frame.traceparent)));
});

// Virtual time advances independently of the audio thread. Step completed frames on the test clock.
const renewalClock = `
const { LivePlayback } = await import('/live-playback.js');
LivePlayback.prototype.quiet = async () => {};
LivePlayback.prototype.attach = async function () {
  this.context = { close: async () => {} };
  let clears, count = 0;
  this.node = { disconnect() {}, port: { postMessage: data => {
    if ('clears' in data) [clears, count] = [data.clears, 0];
    if (data.samples) queueMicrotask(() => this.onPlayed({ clears, count: count += data.samples.length }));
  } } };
  return new MediaStream();
};
`;

test('a session past twice the window renews at a quiet moment, seeded with the last window, so the turns one call holds stay bounded', async () => {
  const { result, stderr } = await runPage(`
globalThis.contextTurns = 4;
window.addEventListener('test-ready', async () => {
  ${renewalClock}
  const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const channels = [testChannel];
  const held = [];
  let since = 0;
  const turn = (speak) => {
    if (testChannel !== channels.at(-1)) {
      held.push(since);
      channels.push(testChannel);
      since = 0;
    }
    speak();
    since++;
  };
  for (let index = 0; index < 24; index++) {
    turn(() => hear('goodbye ' + index));
    await wait(500);
    await playReply('reply', 'stamp' + index, 'answer ' + index);
    since++;
    await wait(6000);
  }
  held.push(since);
  document.body.dataset.result = JSON.stringify({
    offers: offers.map(({ verb, context, wake }) => ({ verb, context: context?.map(({ text }) => text), wake })),
    held,
    open: [...new Set([...channels, testChannel])].map((channel) => channel.readyState),
    pressed: document.querySelector('#puppet').getAttribute('aria-pressed'),
  });
});
`, { virtualTime: true });
  assert.ok(result, stderr);
  const [first, ...renewals] = result.offers;
  assert.equal(first.verb, 'offer');
  assert.ok(renewals.length >= 4, JSON.stringify(result.offers));
  assert.ok(renewals.every(({ verb, context, wake }) => verb === 'renew' && context.length === 4 && /continues the conversation/.test(wake)));
  assert.deepEqual(renewals[0].context, ['goodbye 2', 'answer 2', 'goodbye 3', 'answer 3']);
  assert.ok(result.held.every((turns, index) => (index ? 4 : 0) + turns <= 8), JSON.stringify(result.held));
  assert.deepEqual(result.open, [...result.open.slice(0, -1).map(() => 'closed'), 'open']);
  assert.equal(result.pressed, 'true');
});

test('a hub reply that arrives while a session renews is spoken on the renewed call', async () => {
  const { result, stderr } = await runPage(`
globalThis.contextTurns = 1;
window.addEventListener('test-ready', async () => {
  const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  ${renewalClock}
  const first = testChannel;
  globalThis.holdAnswer = true;
  hear('Hello there.');
  await wait(500);
  await playReply('prior', 'prior', 'Let me think.');
  await until(() => offers.length === 2);
  replyFromHub('item_late', 'late_1', ['The printer is idle.']);
  await until(() => globalThis.hubAcks?.includes('late_1'));
  await wait(2000);
  speech('item_late', 'late_1', 'The printer is idle.');
  endSpeech('item_late', 'late_1');
  const before = captions();
  releaseAnswer();
  await until(() => heardFrames.length === 2);
  document.body.dataset.result = JSON.stringify([before, captions(), first.readyState]);
});
`, { virtualTime: true });
  assert.deepEqual(result, ['Let me think.', 'Let me think. The printer is idle.', 'closed'], stderr);
});

test('a display-only push preserves the wait and neither a reply nor a failure sends speakable context', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  const spoken = () => told(({ channel }) => channel === 'speakable');
  const delegated = (id) => globalThis.delegateFrames?.some((frame) => frame.id === id);
  const acked = (stamp) => globalThis.hubAcks?.includes(stamp);
  hear('How many jobs are queued?');
  delegateTurn('slow');
  await until(() => delegated('slow'));
  const closed = spoken();
  replyFromHub('slow', 'push_1');
  await until(() => acked('push_1'));
  const pushed = { told: spoken().length - closed.length, waiting: testPuppet.calls.filter(([name]) => name === 'waiting').map(([, value]) => value) };
  replyFromHub('slow', 'reply_1', ['Four jobs are queued.'], 180000);
  await until(() => acked('reply_1'));
  deliverRelay(new TextEncoder().encode('hub-error\\n' + JSON.stringify({ id: 'slow', message: 'invalid hub reply' })));
  hear('Is the printer busy?');
  delegateTurn('lost');
  await until(() => delegated('lost'));
  deliverRelay(new TextEncoder().encode('hub-error\\n' + JSON.stringify({ id: 'lost', message: 'delegation queue is full' })));
  await until(() => document.querySelector('#log').innerText.includes('delegation queue is full'));
  document.body.dataset.result = JSON.stringify({ closed, pushed, told: spoken(), acks: globalThis.hubAcks ?? [], waiting: testPuppet.calls.filter(([name]) => name === 'waiting').map(([, value]) => value), log: document.querySelector('#log').innerText });
});
`);
  assert.ok(result, stderr);
  assert.deepEqual(result.closed, []);
  assert.deepEqual(result.pushed, { told: 0, waiting: [true] });
  assert.deepEqual(result.told, []);
  assert.match(result.log, /Is the printer busy\?[\s\S]*delegation queue is full/);
  assert.deepEqual(result.acks, ['push_1', 'reply_1']);
  assert.deepEqual(result.waiting, [true, false, true, false]);
  assert.match(result.log, /sent to hub: How many jobs are queued\?[\s\S]*hub reply: Four jobs are queued\./);
});

test('a request ended with the hand-off phrase goes to the hub without what earlier hand-offs carried, from the model within three seconds or else from the page', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const frames = () => (globalThis.delegateFrames ?? []).map(({ id, text }) => ({ id, text }));
  hear('Is the printer');
  delegateTurn('item_printer');
  await until(() => frames().length === 1);
  hear(' busy right now? Fly, Corvus.');
  await wait(1000);
  delegateTurn('item_complete');
  await wait(3100);
  const byModel = frames().length;
  hear('And the backup');
  delegateTurn('item_backup');
  await until(() => frames().length === 3);
  hear(' from last night. Fly, Corvus');
  await wait(1000);
  say('Okay.', 0, 10);
  await wait(1900);
  const beforeTimeout = frames().length;
  await wait(200);
  document.body.dataset.result = JSON.stringify({ byModel, beforeTimeout, frames: frames() });
});
`, { virtualTime: true });
  assert.ok(result, stderr);
  assert.deepEqual([result.byModel, result.beforeTimeout], [2, 3]);
  assert.deepEqual(result.frames.map(({ id, text }) => [id.startsWith('turn_') ? 'page' : id, text]), [
    ['item_printer', 'Is the printer'],
    ['item_complete', 'busy right now?'],
    ['item_backup', 'And the backup'],
    ['page', 'from last night.'],
  ]);
});

for (const duplicate of [false, true]) test(`a ${duplicate ? 'duplicate delegation' : 'second pending request'} leaves only the accepted reply audible`, async () => {
  const result = await runWakePage(`
    const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
    const turn = type => emitLive({ type: 'turn.' + type, turn: { role: 'assistant' } });
    globalThis.heldTurns = true;
    hear('Check the printer.');
    delegateTurn('printer');
    await until(() => count('delegate'));
    if (!${duplicate}) {
      hear('And the backup?');
      delegateTurn('backup');
      await until(() => count('delegate') === 2);
    }
    replyFromHub('printer', 'first', ['The printer is idle.']);
    await until(() => globalThis.hubAcks?.includes('first'));
    if (${duplicate}) delegateTurn('duplicate');
    await wait(900);
    turn('created');
    speech('printer', 'first', 'The printer is idle.');
    endSpeech('printer', 'first');
    await wait(350);
    turn('done');
    await wait(500);
    const answer = captions();
    turn('created');
    say('Still checking.');
    turn('done');
    await wait(3400);
    return { answer, spoken: captions(), heard: (globalThis.heardFrames ?? []).map(frame => frame.said), requests: count('delegate') };
  `);
  assert.deepEqual(result, { answer: 'The printer is idle.', spoken: 'The printer is idle.', heard: ['The printer is idle.'], requests: duplicate ? 1 : 2 });
});

test('a new delegation before its transcript cannot speak for an earlier unanswered turn', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  globalThis.heldTurns = true;
  hear('Check the printer.');
  delegateTurn('printer');
  await until(() => globalThis.delegateFrames?.length);
  replyFromHub('printer', 'first', ['The printer is idle.']);
  await until(() => globalThis.hubAcks?.includes('first'));
  delegateTurn('backup');
  await new Promise((resolve) => setTimeout(resolve, 20));
  say('One moment.');
  hear('And the backup?');
  say('Checking now.');
  await until(() => globalThis.delegateFrames.length === 2);
  document.body.dataset.result = JSON.stringify(testPuppet.calls.filter(([name]) => name === 'said'));
});
`, { virtualTime: true });
  assert.deepEqual(result, [], stderr);
});

for (const source of ['page', 'model', 'explicit', 'delegation-first']) test(`only relay words play when speech arrives mid-utterance and overlaps a second ${source} wait`, async () => {
  const result = await runWakePage(`
    if (${source === 'delegation-first'}) delegateTurn('printer');
    say('One moment.');
    hear('Check the printer.');
    if (${source !== 'delegation-first'}) delegateTurn('printer');
    await until(() => count('delegate'));
    globalThis.heldTurns = true;
    hear('And the backup');
    say('Sure, I will check.');
    emitLive({ type: 'turn.created', turn: { role: 'assistant' } });
    replyFromHub('printer', 'first', ['The printer is idle.']);
    await until(() => globalThis.hubAcks?.includes('first'));
    speech('printer', 'first', 'The printer is idle.');
    endSpeech('printer', 'first');
    await new Promise(resolve => setTimeout(resolve, 150));
    const early = captions();
    hear(' from yesterday?${source === 'explicit' ? ' Fly, Corvus.' : ''}');
    if (${source === 'model'}) delegateTurn('backup');
    turnTaps.at(-1).heard({ ended: true, speechEnd: Date.now() });
    await until(() => count('delegate') === 2);
    say('The printer is still idle.');
    await until(() => globalThis.heardFrames?.length);
    say('Still checking.');
    emitLive({ type: 'turn.done', turn: { role: 'assistant' } });
    const second = delegateFrames[1];
    await playReply(second.id, 'second', 'It finished.');
    return { early, sent: second.text, captions: captions(), heard: heardFrames.map(frame => frame.said),
      generated: told(({ channel }) => channel === 'speakable'), refused: hubAckFrames.filter(frame => frame.unspoken).length };
  `);
  assert.deepEqual(result, { early: '', sent: 'And the backup from yesterday?', captions: 'The printer is idle. It finished.',
    heard: ['The printer is idle.', 'It finished.'], generated: [], refused: 0 });
});

test('a hand-off waits for the turn to sound ended and the transcript to settle, joining later speech under the newest delegation, or for the quiet', async () => {
  const { result, stderr } = await runPage(`
globalThis.heldTurns = true;
window.addEventListener('test-ready', async () => {
  const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const frames = () => (globalThis.delegateFrames ?? []).map(({ id, text }) => ({ id, text }));
  const TURN = { quietMs: 3000, settleMs: 1000 };
  const ended = (value) => turnTaps[0].heard({ ended: value });
  const counts = [];
  hear('Okay. So');
  delegateTurn('item_so');
  await wait(TURN.quietMs - 100);
  counts.push(frames().length);
  hear(' I have an idea.');
  delegateTurn('item_idea');
  ended(true);
  await wait(TURN.settleMs - 10);
  counts.push(frames().length);
  await wait(10);
  counts.push(frames().length);
  ended(false);
  hear('Just need to figure out');
  delegateTurn('item_figure');
  await wait(TURN.quietMs - 120);
  counts.push(frames().length);
  await wait(120);
  counts.push(frames().length);
  hear('Is the printer busy? Fly, Corvus.');
  delegateTurn('item_printer');
  await wait(10);
  counts.push(frames().length);
  await wait(200);
  const tap = turnTaps[0];
  document.body.dataset.result = JSON.stringify({ counts, frames: frames(), tapped: tap?.stream.getAudioTracks()[0] === testMicrophoneOutput && tap.closed === 0 });
});
`, { virtualTime: true });
  assert.ok(result, stderr);
  assert.deepEqual(result.counts, [0, 0, 1, 1, 2, 3]);
  assert.deepEqual(result.frames, [
    { id: 'item_idea', text: 'Okay. So I have an idea.' },
    { id: 'item_figure', text: 'Just need to figure out' },
    { id: 'item_printer', text: 'Is the printer busy?' },
  ]);
  assert.equal(result.tapped, true);
});

test('while a delegation is pending, each further turn goes to the hub after the hold and replies stay off the model channel', async () => {
  const { result, stderr } = await runPage(`
globalThis.pageQuiet = true;
window.addEventListener('test-ready', async () => {
  const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const frames = () => (globalThis.delegateFrames ?? []).map(({ id, text }) => ({ id, text }));
  hear('Hello there.');
  await wait(3100);
  const nothingPending = frames().length;
  delegateTurn('item_first');
  await until(() => frames().length === 1);
  hear(' How are you?');
  await wait(1000);
  say('Fine.', 0, 10);
  await wait(2500);
  const afterSpeech = frames().length;
  hear(' Also, is the printer');
  await wait(2000);
  hear(' busy right now?');
  await wait(2900);
  const beforeTimeout = frames().length;
  await wait(200);
  const printer = frames().at(-1).id;
  hear(' And the backup?');
  await wait(1000);
  delegateTurn('item_backup');
  hear('?');
  hear(' ');
  await wait(3100);
  const afterModelDelegation = frames().length;
  replyFromHub(printer, 'printer', ['The printer is idle.']);
  hear(' Is the door locked?');
  await wait(3100);
  const door = frames().at(-1).id;
  deliverRelay(new TextEncoder().encode('hub-error\\n' + JSON.stringify({ id: door, message: 'delegation queue is full' })));
  const spoken = () => told(({ channel }) => channel === 'speakable');
  await until(() => document.querySelector('#log').innerText.includes('delegation queue is full'));
  document.body.dataset.result = JSON.stringify({ nothingPending, afterSpeech, beforeTimeout, afterModelDelegation, frames: frames(), told: spoken() });
});
`, { virtualTime: true });
  assert.ok(result, stderr);
  assert.deepEqual([result.nothingPending, result.afterSpeech, result.beforeTimeout, result.afterModelDelegation], [0, 2, 2, 4]);
  assert.deepEqual(result.frames.map(({ id, text }) => [id.startsWith('turn_') ? 'page' : id, text]), [
    ['item_first', 'Hello there.'],
    ['page', 'How are you?'],
    ['page', 'Also, is the printer busy right now?'],
    ['item_backup', 'And the backup??'],
    ['page', 'Is the door locked?'],
  ]);
  assert.deepEqual(result.told, []);
});

test("Live's late delegation of speech the page already handed off joins that hand-off instead of failing", async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const frames = () => (globalThis.delegateFrames ?? []).map(({ id, text }) => ({ id, text }));
  hear('Grow the trees.');
  delegateTurn('item_trees');
  await until(() => frames().length === 1);
  hear(' Also, is the printer busy?');
  await wait(3100);
  const printer = frames().at(-1).id;
  delegateTurn('item_printer');
  await wait(100);
  replyFromHub(printer, 'printer', ['The printer is idle.']);
  const spoken = () => told(({ channel }) => channel === 'speakable');
  await until(() => globalThis.hubAcks?.includes('printer'));
  document.body.dataset.result = JSON.stringify({ frames: frames(), told: spoken() });
});
`, { virtualTime: true });
  assert.ok(result, stderr);
  assert.deepEqual(result.frames.map(({ id, text }) => [id.startsWith('turn_') ? 'page' : id, text]), [
    ['item_trees', 'Grow the trees.'],
    ['page', 'Also, is the printer busy?'],
  ]);
  assert.deepEqual(result.told, []);
});

test("Live's delegation after the page's own hand-off was answered joins it, and the hub's failure is never told", async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const records = () => (globalThis.telemetryBatches ?? []).flat().filter(({ kind, name }) => kind === 'session' && name === 'delegation-joined').map(({ detail }) => JSON.parse(detail));
  hear('Is the printer busy?');
  await wait(3100);
  const printer = globalThis.delegateFrames[0].id;
  replyFromHub(printer, 'printer', ['The printer is idle.']);
  await until(() => globalThis.hubAcks?.includes('printer'));
  say('The printer is idle.');
  await nextTask();
  delegateTurn('item_late');
  await until(() => records().length);
  say('Hello.');
  const spoken = testPuppet.calls.filter(([name]) => name === 'said').map(([, text]) => text);
  document.body.dataset.result = JSON.stringify({ spoken, delegates: globalThis.delegateFrames.length, told: told(({ channel }) => channel === 'speakable'), joined: records().map(({ id, joined, answered }) => [id, joined === printer, answered]) });
});
`, { virtualTime: true });
  assert.ok(result, stderr);
  assert.equal(result.delegates, 1);
  assert.deepEqual(result.told, []);
  assert.deepEqual(result.joined, [['item_late', true, true]]);
  assert.deepEqual(result.spoken, []);
});

test('a goodbye the model answers without signing off is spent, so a two-word request after it goes to the hub at once', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const modelTurn = (type) => emitLive({ type, turn: { id: 'turn_model', role: 'assistant' } });
  hear('Okay, goodbye.');
  modelTurn('turn.created');
  say('Bye for now!');
  modelTurn('turn.done');
  hear('Check printer.');
  await wait(3100);
  document.body.dataset.result = JSON.stringify({ sent: (globalThis.delegateFrames ?? []).map(({ text }) => text), ended: globalThis.endedFrames?.length ?? 0 });
});
`, { virtualTime: true });
  assert.ok(result, stderr);
  assert.deepEqual(result, { sent: ['Check printer.'], ended: 0 });
});

test('relay speech drives mood and delegation drives the hub wait', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  hear('check it');
  delegateTurn('wait_1');
  await until(() => globalThis.delegateFrames?.length);
  await playReply('wait_1', 'mood', 'Sorry, that was my fault.');
  until(() => testPuppet.calls.some(([name]) => name === 'mood')).then(() => {
    document.body.dataset.result = JSON.stringify(testPuppet.calls.filter(([name]) => name === 'mood' || name === 'waiting' || name === 'said').map(([name, value]) => [name, value]));
  });
});
`);
  assert.deepEqual(result, [['waiting', true], ['waiting', false], ['said', 'Sorry,'], ['said', ' that'], ['said', ' was'], ['said', ' my'], ['said', ' fault.'], ['mood', 'apologetic']], stderr);
});

test('a reply opens the figure\'s mouth, which shuts as the call ends', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  const mouths = () => testPuppet.calls.filter(([name]) => name === 'speak').map(([, mouth]) => mouth);
  replyFromHub('spoken', 'spoken', ['The printer is idle.']);
  speech('spoken', 'spoken', 'The printer is idle.', { step: 4800 });
  await until(() => mouths().some(({ open }) => open > 0.5));
  closeLive();
  await until(() => mouths().at(-1).open === 0);
  document.body.dataset.result = JSON.stringify(mouths().at(-1));
});
`);
  assert.deepEqual(result, { open: 0, viseme: 0 }, stderr);
});

test('relay speech can reach a catalog clip action', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  await playReply('action', 'clip', 'Let us applaud that achievement.');
  until(() => testPuppet.calls.some(([name]) => name === 'gesture')).then(() => {
    document.body.dataset.result = JSON.stringify(testPuppet.calls.filter(([name]) => name === 'gesture'));
  });
});
`);
  assert.deepEqual(result, [['gesture', 'clap']], stderr);
});

async function libBytes(paths) {
  const sizes = await Promise.all(paths.filter((path) => path.startsWith('/lib/')).map(async (path) => (await stat(new URL(`../docs${path}`, import.meta.url))).size));
  return sizes.reduce((total, size) => total + size, 0);
}

test('a display renders a mermaid diagram, math and a chart, fetching each renderer only on first use', async () => {
  const markdown = [
    'Loss $L = \\sum_i (y_i - \\hat y_i)^2$ fell.',
    '$$',
    '\\frac{a}{b}',
    '$$',
    '```mermaid',
    'graph LR',
    '  A[hub] --> B[page]',
    '```',
    '```chart bar',
    'step,reward',
    '1,0.5',
    '2,0.9',
    '```',
  ].join('\n');
  const { result, stdout, stderr, requests } = await runPage(`
window.addEventListener('test-ready', () => {
  const enc = new TextEncoder();
  const before = performance.getEntriesByType('resource').map((entry) => new URL(entry.name).pathname);
  replyFromHub('unknown', 'display', [], 1, { display: { markdown: ${JSON.stringify(markdown)} } });
  const painted = (canvas) => { const pixels = canvas.getContext('2d').getImageData(0, 0, canvas.width, canvas.height).data; let count = 0; for (let index = 3; index < pixels.length; index += 4) if (pixels[index]) count++; return count; };
  const rendered = () => {
    const item = document.querySelector('.display-item');
    const canvas = item?.querySelector('.chart canvas');
    return {
      inline: item?.querySelector('p .math .katex') != null,
      block: item?.querySelector('.math-block .katex-display') != null,
      diagram: item?.querySelectorAll('.mermaid svg g').length > 0 && item.querySelector('.mermaid code') === null,
      chart: Boolean(canvas) && canvas.width > 0 && painted(canvas) > 100,
      stylesheet: [...document.styleSheets].some((sheet) => /katex-[A-Z0-9]{8}\\.css$/.test(sheet.href ?? '')),
    };
  };
  const failed = () => telemetryBatches.flat().some((event) => event.kind === 'error');
  until(() => failed() || Object.values(rendered()).every(Boolean)).then(() => {
    document.body.dataset.result = JSON.stringify({ before: before.filter((path) => path.startsWith('/lib/')), ...rendered() });
  });
});
`);
  const { before, ...rendered } = result ?? {};
  assert.deepEqual(rendered, { inline: true, block: true, diagram: true, chart: true, stylesheet: true }, stderr + stdout.slice(0, 2000));
  assert.ok(await libBytes(before) < 8192, before.join(' '));
  const lazy = requests.filter((path) => /^\/lib\/.+-[A-Z0-9]{8}\.(js|css)$/.test(path));
  assert.ok(lazy.some((path) => path.includes('mermaid')) && lazy.some((path) => path.includes('katex')) && lazy.some((path) => path.includes('auto-')), lazy.join(' '));
});

test('unknown inherited fence names remain code and Mermaid image sources do not load', async () => {
  const markdown = '```constructor\nplain text\n```\n```mermaid\nflowchart LR\nA@{ img: "https://example.invalid/tracker.png" }\n```';
  const { result, stderr, requests } = await runPage(`
window.mermaidImageRequests = [];
const NativeImage = window.Image;
window.Image = class extends NativeImage { set src(value) { window.mermaidImageRequests.push(value); super.src = value; } get src() { return super.src; } };
window.addEventListener('test-ready', () => {
  const enc = new TextEncoder();
  replyFromHub('unknown', 'display', [], 1, { display: { markdown: ${JSON.stringify(markdown)} } });
  until(() => telemetryBatches.flat().some((event) => event.message === 'mermaid image sources are not supported')).then(() => {
    document.body.dataset.result = JSON.stringify({ code: document.querySelector('.display-item pre code')?.textContent, diagram: document.querySelector('.display-item .mermaid')?.textContent, images: window.mermaidImageRequests });
  });
});`);
  assert.deepEqual(result, { code: 'plain text', diagram: 'flowchart LR\nA@{ img: "https://example.invalid/tracker.png" }', images: [] }, stderr);
  assert.equal(requests.some((path) => path.includes('tracker')), false);
});

test('a display without diagrams, math or charts fetches no renderer, and prose keeps its dollars and links its bare URLs', async () => {
  const { result, stderr, requests } = await runPage(`
window.addEventListener('test-ready', () => {
  const enc = new TextEncoder();
  replyFromHub('unknown', 'display', [], 1, { display: { markdown: 'Spent $9 on the pizza and $3 more, see https://example.test/receipt?id=1). Ended.' } });
  until(() => globalThis.hubAcks?.includes('display')).then(() => {
    const item = document.querySelector('.display-item');
    document.body.dataset.result = JSON.stringify({ text: item.textContent, links: [...item.querySelectorAll('a')].map((a) => [a.href, a.rel, a.target]), math: item.querySelectorAll('.math').length });
  });
});
`);
  assert.deepEqual(result, { text: 'Spent $9 on the pizza and $3 more, see https://example.test/receipt?id=1). Ended.', links: [['https://example.test/receipt?id=1', 'noopener noreferrer', '_blank']], math: 0 }, stderr);
  assert.ok(await libBytes(requests) < 8192, requests.join(' '));
});

test('panel links open in a new tab and leave the Live session running', async () => {
  const { result, stderr, requests } = await runPage(`
window.addEventListener('test-ready', () => {
  const url = location.origin + '/panel-link-destination';
  replyFromHub('unknown', 'display', [], 1, { display: { markdown: '[label](' + url + '#markdown) ' + url + '#bare', link: url + '#payload' } });
  until(() => globalThis.hubAcks?.includes('display')).then(async () => {
    const channel = testChannel;
    const links = [...document.querySelectorAll('.display-item a')];
    const attributes = links.map(link => [link.textContent === 'label' ? 'label' : new URL(link.href).hash, new URL(link.href).hash, link.getAttribute('target'), link.rel]);
    for (const link of links) link.click();
    await fetch('/panel-links-loaded?count=' + links.length);
    document.body.dataset.result = JSON.stringify({ attributes, href: location.href, active: document.querySelector('#puppet').getAttribute('aria-pressed'), sameSession: channel === testChannel && channel.readyState === 'open', cancels: sentVerbs.filter((verb) => verb === 'cancel').length });
  });
});`);
  assert.deepEqual({ ...result, href: new URL(result.href).pathname + new URL(result.href).hash }, {
    attributes: [['label', '#markdown'], ['#bare', '#bare'], ['#payload', '#payload']].map(([label, hash]) => [label, hash, '_blank', 'noopener noreferrer']),
    href: '/', active: 'true', sameSession: true, cancels: 0,
  }, stderr);
  assert.equal(requests.filter(path => path === '/panel-link-destination').length, 3, 'each link loads outside the Live page');
});

test('leaving the page mid-call cancels the call and keeps it marked open for a reload', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'hidden' });
  document.dispatchEvent(new Event('visibilitychange'));
  window.dispatchEvent(new PageTransitionEvent('pagehide', { persisted: false }));
  await until(() => sentVerbs.includes('cancel'));
  document.body.dataset.result = JSON.stringify({ cancels: sentVerbs.filter((verb) => verb === 'cancel').length, awake: JSON.parse(sessionStorage.getItem([...Array(sessionStorage.length).keys()].map((index) => sessionStorage.key(index)).find((key) => JSON.parse(sessionStorage.getItem(key))?.awake !== undefined)))?.awake });
});`);
  assert.deepEqual(result, { cancels: 1, awake: true }, stderr);
});

test('adopted renderer output loses scripts, handlers, remote references and unsafe links in both SVG and HTML', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  const { adopt } = await import('/lib/render.js');
  const svg = document.createElement('div');
  adopt(svg, '<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" onload="alert(1)"><script>alert(2)<\\/script><style>.a{fill:red}</style><a href="javascript:alert(3)"><text onclick="x()">t</text></a><a href="https://ok.test/"><text>k</text></a><use xlink:href="https://evil.test/x.svg#y"/><use href="#local"/><image href="https://evil.test/a.png"/><foreignObject><div onmouseover="y()">f</div></foreignObject></svg>', 'image/svg+xml');
  const html = document.createElement('div');
  adopt(html, '<span class="katex"><img src="x" onerror="alert(4)"><a href="https://ok.test/" target="_blank">k</a><a href="data:text/html,x">d</a><iframe srcdoc="x"></iframe></span>', 'text/html');
  let unparseable = false;
  try { adopt(document.createElement('div'), '<svg', 'image/svg+xml'); } catch { unparseable = true; }
  document.body.dataset.result = JSON.stringify({ svg: svg.innerHTML, html: html.innerHTML, unparseable });
});
`);
  assert.ok(result, stderr);
  assert.equal(result.unparseable, true);
  for (const forbidden of ['script', 'onload', 'onclick', 'onmouseover', 'onerror', 'javascript:', 'evil.test', '<image', '<iframe', 'srcdoc', 'data:']) assert.equal(result.svg.includes(forbidden) || result.html.includes(forbidden), false, forbidden + ': ' + result.svg + result.html);
  for (const kept of ['<style>.a{fill:red}</style>', 'href="https://ok.test/" target="_blank" rel="noopener noreferrer"', 'href="#local"', '<foreignObject><div>f</div></foreignObject>']) assert.ok(result.svg.includes(kept), kept + ': ' + result.svg);
  assert.ok(result.html.includes('href="https://ok.test/" target="_blank" rel="noopener noreferrer"') && result.html.includes('<img>'), result.html);
});

for (const [label, close] of [['the relay closed frame', 'closeLive()'], ['a data channel close', "testChannel.dispatchEvent(new Event('close'))"]]) test('provider close offers a fresh session: ' + label, async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  ${close};
  await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'false');
  const offered = document.querySelector('#status').textContent;
  document.querySelector('#puppet').click();
  await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');
  document.body.dataset.result = JSON.stringify({ offered, active: document.querySelector('#puppet').getAttribute('aria-pressed') });
});
`);
  assert.deepEqual(result, { offered: 'Session ended — tap to continue', active: 'true' }, stderr);
});

for (const [close, reason] of [["closeLive('transport_closed')", 'transport_closed'], ["testChannel.dispatchEvent(new Event('close'))", 'data channel closed']]) test('a dropped call is reported as a page error: ' + reason, async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  ${close};
  await until(() => fleetLines.length);
  document.body.dataset.result = JSON.stringify(fleetLines);
});
`);
  assert.deepEqual(result, ['fleet-error: voice/page — Error: Live session closed: ' + reason], stderr);
});

test('ending the call from the page reports no error', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  document.querySelector('#puppet').click();
  await until(() => telemetryBatches.flat().some((event) => event.kind === 'session' && event.name === 'close'));
  document.body.dataset.result = JSON.stringify(fleetLines);
});
`);
  assert.deepEqual(result, [], stderr);
});

test('a closed frame for an earlier call leaves the open conversation running', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  closeLive('call ended', 'an-earlier-offer');
  replyFromHub('after-close', 'after-close');
  await until(() => globalThis.hubAcks?.includes('after-close'));
  const marked = telemetryBatches.length;
  hear('');
  await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'false' || telemetryBatches.slice(marked).flat().some((event) => event.name === 'input_utterance'));
  document.body.dataset.result = JSON.stringify({ active: document.querySelector('#puppet').getAttribute('aria-pressed'), fleetLines });
});
`);
  assert.deepEqual(result, { active: 'true', fleetLines: [] }, stderr);
});

test('a usage limit reaches the relay once per call and the session line reports audio seconds', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  const usage = (usage_limit) => emitLive({ type: 'session.usage.updated', usage: { audio_duration_ms: 90000 }, usage_limit });
  usage(null);
  usage({ status: 'exhausted', reset_seconds: 120 });
  await until(() => globalThis.usageLimitFrames?.length);
  usage({ status: 'exhausted', reset_seconds: 60 });
  const cancels = sentVerbs.filter((verb) => verb === 'cancel').length;
  document.querySelector('#puppet').click();
  await until(() => sentVerbs.filter((verb) => verb === 'cancel').length > cancels);
  document.body.dataset.result = JSON.stringify({ frames: usageLimitFrames, line: document.querySelector('#log .usage').textContent });
});
`);
  assert.deepEqual(result, { frames: [{ status: 'exhausted', reset_seconds: 120 }], line: 'session: 90.0 s' }, stderr);
});

test('the harness fails a page that sends a client event checkedClientEvent refuses', async () => {
  await assert.rejects(runPage(`
window.addEventListener('test-ready', () => {
  testChannel.send(JSON.stringify({ type: 'response.create' }));
  document.body.dataset.result = 'true';
});
`), /refuses: \{"type":"response.create"\}/);
});

test('animation deltas and input utterances reach session telemetry', async () => {
  const { result: events, stderr } = await runPage(`
window.addEventListener('test-ready', () => {
  testPuppet.onAnimation({ clips: [{ name: 'sit', weight: 0.5 }], hip_height: 1.2 });
  hear('Please stand.');
  globalThis.onTelemetry = () => {
    const events = telemetryBatches.flat().filter((event) => ['animation', 'input_utterance'].includes(event.name));
    if (events.length >= 2) document.body.dataset.result = JSON.stringify(events);
  };
  onTelemetry();
});
`);
  assert.ok(events, stderr);
  assert.equal(events.length, 2);
  assert.deepEqual(JSON.parse(events.find((event) => event.name === 'animation').detail), { clips: [{ name: 'sit', weight: 0.5 }], hip_height: 1.2 });
  assert.equal(events.find((event) => event.name === 'input_utterance').detail, 'Please stand.');
  assert.ok(events.every((event) => event.session_id === events[0].session_id && event.at > 0));
});

test('display pipe tables preserve rows, inline links and pipes inside code', async () => {
  const markdown = '| Name | Value |\n| :--- | ---: |\n| First | one |\n| Second | two |\nAfter\n\n| Link | Code | Empty |\n| --- | :---: | --- |\n| [docs](https://example.test/docs) | `left|right` | |\n\n| ordinary | prose |\n| not a separator | text |';
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', () => {
  const enc = new TextEncoder();
  replyFromHub('unknown', 'display', [], 1, { display: { markdown: ${JSON.stringify(markdown)} } });
  until(() => globalThis.hubAcks?.includes('display')).then(() => {
    const item = document.querySelector('.display-item');
    document.body.dataset.result = JSON.stringify({
      tables: [...item.querySelectorAll('table')].map((table) => ({
        head: [...table.querySelectorAll('thead tr')].map((row) => [...row.querySelectorAll('th')].map((cell) => cell.textContent)),
        body: [...table.querySelectorAll('tbody tr')].map((row) => [...row.querySelectorAll('td')].map((cell) => cell.textContent)),
      })),
      link: [...item.querySelectorAll('td a')].map((link) => [link.textContent, link.href, link.rel, link.target]),
      code: [...item.querySelectorAll('td code')].map((code) => code.textContent),
      paragraphs: [...item.querySelectorAll('p')].map((paragraph) => paragraph.textContent),
    });
  });
});`);
  assert.deepEqual(result, {
    tables: [
      { head: [['Name', 'Value']], body: [['First', 'one'], ['Second', 'two']] },
      { head: [['Link', 'Code', 'Empty']], body: [['docs', 'left|right', '']] },
    ],
    link: [['docs', 'https://example.test/docs', 'noopener noreferrer', '_blank']],
    code: ['left|right'],
    paragraphs: ['After', '| ordinary | prose |', '| not a separator | text |'],
  }, stderr);
});

test('a wide display table wraps its cells within the card instead of scrolling sideways', async () => {
  const markdown = `| Job | State | Note |\n|---|---|---|\n| ${'reconfigure'.repeat(4)} | running | ${'a long explanation of what happened '.repeat(6)}${'https://example.test/' + 'x'.repeat(80)} |`;
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', () => {
  replyFromHub('unknown', 'display', [], 1, { display: { markdown: ${JSON.stringify(markdown)} } });
  until(() => globalThis.hubAcks?.includes('display')).then(() => {
    const items = document.querySelector('#display-items');
    const item = items.querySelector('.display-item');
    const table = item.querySelector('table');
    document.body.dataset.result = JSON.stringify({ cells: table.querySelectorAll('td').length, fits: table.getBoundingClientRect().right <= item.getBoundingClientRect().right, scrolls: items.scrollWidth > items.clientWidth });
  });
});`);
  assert.deepEqual(result, { cells: 3, fits: true, scrolls: false }, stderr);
});

const untilAsleep = `
const signOff = (text = ${JSON.stringify(SIGN_OFF)}) => say(text);
const count = (verb) => sentVerbs.filter((item) => item === verb).length;
const sessionEvents = (name) => telemetryBatches.flat().filter((event) => event.kind === 'session' && event.name === name);
const settled = async () => {
  const marks = sessionEvents('live-config-session-started').length;
  emitLive({ type: 'session.started', session: {} });
  await until(() => sessionEvents('live-config-session-started').length > marks);
};
const sleepNow = async () => {
  document.querySelector('#puppet').click();
  await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'false');
  testPuppet.calls.length = 0;
  sentLiveEvents.length = 0;
};
`;

async function runWakePage(script, { setup = '', ...options } = {}) {
  const { result, stderr } = await runPage(`${setup}${untilAsleep}
window.addEventListener('test-ready', async () => {
  try { document.body.dataset.result = JSON.stringify(await (async () => { ${script} })()); }
  catch (error) { document.body.dataset.result = JSON.stringify({ error: String(error?.stack ?? error) }); }
});
`, options);
  assert.ok(result && !result.error, `${result?.error}\n${stderr}`);
  return result;
}

test('while asleep, anything short of a wake opens no session, asks the hub nothing and speaks nothing', async () => {
  const result = await runWakePage(`
    await sleepNow();
    const offers = count('offer');
    for (const miss of [0.2, 0.4, 0.6]) testSpotter.heard({ miss });
    testSpotter.heard({ ready: true });
    await until(() => sessionEvents('wake-miss').length === 3);
    return { offers: count('offer') - offers, delegates: count('delegate'), pressed: document.querySelector('#puppet').getAttribute('aria-pressed'), wakes: sessionEvents('wake').length, spoken: testPuppet.calls.filter(([name]) => name === 'said').length, live: sentLiveEvents.length };
  `);
  assert.deepEqual(result, { offers: 0, delegates: 0, pressed: 'false', wakes: 0, spoken: 0, live: 0 });
});

test('the wake phrase carries earlier turns and a completed-sleep marker into one new session', async () => {
  const result = await runWakePage(`
    await playReply('old', 'old', 'The beacon is green.');
    hear('Goodnight, Corvus.');
    signOff();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'false');
    testPuppet.calls.length = 0;
    sentLiveEvents.length = 0;
    const offers = count('offer');
    testSpotter.heard({ wake: 0.93 });
    testSpotter.heard({ wake: 0.95 });
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');
    await until(() => sessionEvents('open').some((event) => event.session_id === lastOffer.id) && testPuppet.calls.some(([name, pose]) => name === 'pose' && pose === 'listen'));
    testSpotter.heard({ wake: 0.97 });
    await settled();
    return {
      offers: count('offer') - offers,
      offer: Object.keys(lastOffer),
      instructions: lastOffer.instructions,
      context: lastOffer.context,
      marker: lastOffer.wake,
      wakes: sessionEvents('wake').map((event) => event.detail),
      puppet: testPuppet.calls.filter(([name]) => name === 'asleep' || name === 'pose'),
      live: told(),
    };
  `);
  assert.equal(result.offers, 1);
  assert.deepEqual(result.offer, ['id', 'sdp', 'instructions', 'context', 'wake']);
  assert.deepEqual(result.instructions, [IDENTITY]);
  assert.equal(result.context.length, 1);
  assert.equal(result.context[0].speaker, 'user');
  assert.match(result.context[0].text, /^Context: Archived transcripts of completed conversations, oldest first/);
  const [conversation, ...others] = JSON.parse(result.context[0].text.split('\n').slice(1).join('\n'));
  assert.deepEqual(others, []);
  assert.deepEqual(conversation.turns, [{ speaker: 'live', text: 'The beacon is green.' }, { speaker: 'user', text: 'Goodnight, Corvus.' }]);
  assert.match(conversation.went_to_sleep, /^about \d+ seconds? ago$/);
  assert.match(result.marker, /^The previous conversation ended and you went to sleep about \d+ seconds? ago\. You have just been woken for a new conversation\. Any earlier goodbye or request to sleep was already completed\./);
  assert.deepEqual(result.wakes, ['0.930']);
  assert.deepEqual(result.puppet, [['asleep', false], ['pose', 'stand'], ['pose', 'listen']]);
  assert.deepEqual(result.live, [['session.context.append', 'developer', null, CLOSING]]);
});

for (const [label, endScript] of [['the sign-off', 'signOff()'], ['a tap', "document.querySelector('#puppet').click()"]]) test(`a tap as soon as ${label} seats the puppet opens a fresh session that hears the microphone`, async () => {
  const result = await runWakePage(`
    const ended = testChannel;
    testPuppet.calls.length = 0;
    ${endScript};
    await until(() => testPuppet.calls.some(([name, value]) => name === 'asleep' && value));
    const offers = count('offer');
    document.querySelector('#puppet').click();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');
    hear('Can you hear me?');
    await until(() => sessionEvents('input_utterance').some((event) => event.session_id === lastOffer.id));
    return { offers: count('offer') - offers, fresh: testChannel !== ended, microphone: sentTracks.at(-1).readyState, heard: sessionEvents('input_utterance').filter((event) => event.session_id === lastOffer.id).map((event) => event.detail) };
  `);
  assert.deepEqual(result, { offers: 1, fresh: true, microphone: 'live', heard: ['Can you hear me?'] });
});

test('a misheard wake phrase is a logged miss that leaves it asleep', async () => {
  const result = await runWakePage(`
    await sleepNow();
    const offers = count('offer');
    testSpotter.heard({ miss: 0.61 });
    await until(() => sessionEvents('wake-miss').length);
    return { offers: count('offer') - offers, pressed: document.querySelector('#puppet').getAttribute('aria-pressed'), misses: sessionEvents('wake-miss').map((event) => event.detail) };
  `);
  assert.deepEqual(result, { offers: 0, pressed: 'false', misses: ['0.610'] });
});

const demoModel = JSON.parse(await readFile(new URL('../scripts/wake-demo.json', import.meta.url), 'utf8'));
test('the spotter listens with the model the backend serves', async () => {
  const result = await runWakePage(`
    await until(() => globalThis.testSpotter);
    return { threshold: testSpotter.model.threshold, errors: telemetryBatches.flat().filter((event) => event.kind === 'error').map((event) => event.message) };
  `, { setup: `globalThis.backendWakeModel = ${JSON.stringify({ ...demoModel, threshold: 0.9 })};` });
  assert.deepEqual(result, { threshold: 0.9, errors: [] });
});

for (const [name, served, error] of [
  ['without a backend model', null, 'the backend has no wake model'],
  ['with a backend model for another phrase', { ...demoModel, phrase: 'another phrase' }, `the wake model listens for "another phrase", not "${WAKE_PHRASE}"`],
  ['with a backend model missing its weights', { phrase: WAKE_PHRASE, threshold: 0.9 }, 'invalid wake model: missing field `mean`'],
  ['when the backend cannot read its model', 'unreadable', 'wake model unreadable'],
]) test(`${name} the spotter stays off, says so without retrying, and a tap still opens a session`, async () => {
  const result = await runWakePage(`
    const errors = () => telemetryBatches.flat().filter((event) => event.kind === 'error').map((event) => event.message);
    await sleepNow();
    await until(() => errors().length);
    await new Promise((resolve) => setTimeout(resolve, 60000));
    const requests = count('wake-model');
    document.querySelector('#puppet').click();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');
    return { spotter: Boolean(globalThis.testSpotter), errors: [...new Set(errors().map((error) => error.replace(/ at line .*/, '')))], requests };
  `, { setup: `globalThis.backendWakeModel = ${JSON.stringify(served)};`, virtualTime: true });
  assert.deepEqual(result, { spotter: false, errors: [error], requests: 1 });
});

const startInFlight = `
const errors = () => telemetryBatches.flat().filter((event) => event.kind === 'error').map((event) => event.message);
await sleepNow();
globalThis.holdAnswer = true;
document.querySelector('#puppet').click();
await until(() => globalThis.releaseAnswer);
const opened = () => until(() => sessionEvents('open').some((event) => event.session_id === lastOffer.id));
`;

test('a generic error frame fails neither a conversation start nor a wake-model request in flight', async () => {
  const result = await runWakePage(`${startInFlight}
    deliverRelay(new TextEncoder().encode('error\\nunrelated failure'));
    await until(() => document.querySelector('#status').textContent === 'unrelated failure');
    globalThis.backendWakeModel = undefined;
    releaseWakeModel();
    releaseAnswer();
    await opened();
    await sleepNow();
    await until(() => globalThis.testSpotter);
    return { errors: errors() };
  `, { setup: "globalThis.backendWakeModel = 'unanswered';" });
  assert.deepEqual(result, { errors: [] });
});

test('an unreadable wake model fails only the wake-model request while a conversation start is in flight', async () => {
  const result = await runWakePage(`${startInFlight}
    globalThis.backendWakeModel = 'unreadable';
    releaseWakeModel();
    await until(() => errors().length);
    releaseAnswer();
    await opened();
    return { errors: errors() };
  `, { setup: "globalThis.backendWakeModel = 'unanswered';" });
  assert.deepEqual(result, { errors: ['wake model unreadable'] });
});

test('a wake model that arrives after a long wait still starts the spotter', async () => {
  const result = await runWakePage(`
    await sleepNow();
    await new Promise((resolve) => setTimeout(resolve, 60000));
    deliverRelay(new TextEncoder().encode('wake-model\\n' + ${JSON.stringify(JSON.stringify(testWakeModel))}));
    await until(() => globalThis.testSpotter);
    return { errors: telemetryBatches.flat().filter((event) => event.kind === 'error').map((event) => event.message) };
  `, { setup: "globalThis.backendWakeModel = 'unanswered';", virtualTime: true });
  assert.deepEqual(result, { errors: [] });
});

test('a relay lost before the wake model arrives leaves the spotter off and says why', async () => {
  const result = await runWakePage(`
    await sleepNow();
    loseRelay(new Error('relay closed'));
    await until(() => telemetryBatches.flat().some((event) => event.kind === 'error'));
    return { spotter: Boolean(globalThis.testSpotter), errors: telemetryBatches.flat().filter((event) => event.kind === 'error').map((event) => event.message) };
  `, { setup: "globalThis.backendWakeModel = 'unanswered';" });
  assert.deepEqual(result, { spotter: false, errors: ['relay closed'] });
});

test('a reconnect that fails asks for no wake model on a connection nobody reads', async () => {
  const result = await runWakePage(`
    await sleepNow();
    loseRelay(new Error('relay closed'));
    await until(() => telemetryBatches.flat().some((event) => event.kind === 'error'));
    const requests = count('wake-model');
    document.querySelector('#puppet').click();
    await until(() => globalThis.answerAuth);
    answerAuth(false);
    await until(() => document.querySelector('#status').textContent.includes('token rejected'));
    return { requests: count('wake-model') - requests };
  `, { setup: "globalThis.backendWakeModel = 'unanswered';" });
  assert.deepEqual(result, { requests: 0 });
});

test('a reconnect cancelled while it dials still listens for the wake phrase once it connects', async () => {
  const result = await runWakePage(`
    await sleepNow();
    loseRelay(new Error('relay closed'));
    await until(() => telemetryBatches.flat().some((event) => event.kind === 'error'));
    globalThis.backendWakeModel = undefined;
    const requests = count('wake-model');
    document.querySelector('#puppet').click();
    await until(() => globalThis.answerAuth);
    document.querySelector('#puppet').click();
    answerAuth(true);
    await until(() => globalThis.testSpotter);
    return { requests: count('wake-model') - requests };
  `, { setup: "globalThis.backendWakeModel = 'unanswered';" });
  assert.deepEqual(result, { requests: 1 });
});

test('the model speaking the sign-off ends the session once speech goes quiet and the puppet falls asleep listening again', async () => {
  const result = await runWakePage(`
    const { LivePlayback } = await import('/live-playback.js');
    let quiet;
    LivePlayback.prototype.quiet = () => new Promise((resolve) => { quiet = resolve; });
    hear('That will be all.');
    signOff('Goodnight. ' + ${JSON.stringify(SIGN_OFF.slice(0, 8).toUpperCase())});
    signOff(${JSON.stringify(SIGN_OFF.slice(8).replace(/\.$/, '!'))});
    await until(() => quiet);
    const speaking = document.querySelector('#puppet').getAttribute('aria-pressed');
    quiet?.();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'false' && sessionEvents('close').length);
    return {
      speaking,
      sleeps: sessionEvents('sleep').map((event) => event.detail),
      delegates: count('delegate'),
      live: told(),
      puppet: testPuppet.calls.filter(([name]) => name === 'asleep').at(-1),
      microphone: { enabled: testMicrophoneTrack.enabled, button: document.querySelector('#mic-mute').disabled },
      rewoken: await (async () => { testSpotter.heard({ wake: 0.9 }); await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true'); return true; })(),
    };
  `);
  assert.deepEqual(result, { speaking: 'true', sleeps: ['sign-off'], delegates: 0, live: [['session.context.append', 'developer', null, CLOSING]], puppet: ['asleep', true], microphone: { enabled: true, button: false }, rewoken: true });
});

test('a goodbye from the user or a partial sign-off keeps the session open', async () => {
  const result = await runWakePage(`
    const { LivePlayback } = await import('/live-playback.js');
    let quiets = 0;
    LivePlayback.prototype.quiet = () => { quiets++; return new Promise(() => {}); };
    hear('Goodnight, Corvus. Go to sleep.');
    signOff(${JSON.stringify(SIGN_OFF.split(' ').slice(0, -1).join(' ') + '.')});
    hear(' ${SIGN_OFF}');
    await settled();
    return { pressed: document.querySelector('#puppet').getAttribute('aria-pressed'), sleeps: sessionEvents('sleep').length, quiets };
  `);
  assert.deepEqual(result, { pressed: 'true', sleeps: 0, quiets: 0 });
});

test('a sign-off with a delegation outstanding ends the session and its late hub reply is never spoken', async () => {
  const result = await runWakePage(`
    const { LivePlayback } = await import('/live-playback.js');
    const quiets = [];
    LivePlayback.prototype.quiet = () => new Promise((resolve) => quiets.push(resolve));
    hear('Check the test beacon.');
    delegateTurn('pending');
    await until(() => count('delegate'));
    hear('Corvus, go to sleep.');
    signOff();
    await until(() => quiets.length === 1);
    hear(' Goodnight.');
    await new Promise((resolve) => setTimeout(resolve, 3100));
    replyFromHub('pending', 'late', ['The test beacon is amber.']);
    await until(() => globalThis.hubAcks?.length);
    quiets[0]();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'false' && sessionEvents('close').length);
    return { delegates: count('delegate'), sleeps: sessionEvents('sleep').map((event) => event.detail), appended: told().filter(([, , , text]) => text.includes('amber')).length, acks: hubAcks };
  `, { virtualTime: true });
  assert.deepEqual(result, { delegates: 1, sleeps: ['sign-off'], appended: 0, acks: ['late'] });
});

test('words heard after the last delegation reach the hub once as the session signs off', async () => {
  const result = await runWakePage(`
    hear('Check the test beacon.');
    delegateTurn('beacon');
    await until(() => count('delegate'));
    say('Checking.');
    hear('Also remember the filament order.');
    emitLive({ type: 'turn.created', turn: { role: 'assistant' } });
    signOff();
    await until(() => globalThis.endedFrames?.length);
    return { ended: endedFrames, delegates: count('delegate') };
  `);
  assert.equal(result.delegates, 1);
  assert.equal(result.ended.length, 1);
  assert.equal(result.ended[0].text, 'Also remember the filament order.');
  assert.deepEqual(result.ended[0].context, [{ speaker: 'user', text: 'Check the test beacon.' }]);
  assert.ok(Number.isFinite(result.ended[0].duration_ms));
});

test('a session that heard nothing after its last delegation sends the hub nothing as it signs off', async () => {
  const result = await runWakePage(`
    hear('Check the test beacon.');
    delegateTurn('beacon');
    await until(() => count('delegate'));
    hear(' ?');
    signOff();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'false' && sessionEvents('close').length);
    return { ended: count('ended'), delegates: count('delegate') };
  `);
  assert.deepEqual(result, { ended: 0, delegates: 1 });
});

test('a sign-off split by user speech still ends the session, and more speech after it sleeps only once', async () => {
  const result = await runWakePage(`
    signOff(${JSON.stringify(SIGN_OFF.slice(0, 8))});
    hear('Mm.');
    signOff(${JSON.stringify(SIGN_OFF.slice(8))});
    signOff(' Sleep well.');
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'false' && sessionEvents('close').length);
    return { sleeps: sessionEvents('sleep').map((event) => event.detail) };
  `);
  assert.deepEqual(result, { sleeps: ['sign-off'] });
});

test('a session woken after a sign-off stays awake through its greeting', async () => {
  const result = await runWakePage(`
    signOff();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'false' && sessionEvents('close').length);
    testSpotter.heard({ wake: 0.95 });
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');
    const { LivePlayback } = await import('/live-playback.js');
    let quiets = 0;
    LivePlayback.prototype.quiet = () => { quiets++; return new Promise(() => {}); };
    say('Hi, I am listening.');
    await settled();
    return { pressed: document.querySelector('#puppet').getAttribute('aria-pressed'), sleeps: sessionEvents('sleep').map((event) => event.detail), quiets };
  `);
  assert.deepEqual(result, { pressed: 'true', sleeps: ['sign-off'], quiets: 0 });
});

test('the screen stays on only while awake, and a lock the browser drops on hide returns with the page', async () => {
  const result = await runWakePage(`
    await until(() => held() === 1 && !document.querySelector('#puppet-choice').disabled);
    const awake = { held: held(), requests: screenLocks.length };
    showPage(false);
    await until(() => held() === 0);
    const hidden = { held: held(), requests: screenLocks.length };
    showPage(true);
    await until(() => held() === 1);
    const returned = { held: held(), requests: screenLocks.length };
    await sleepNow();
    await until(() => held() === 0);
    showPage(false);
    showPage(true);
    const asleep = { held: held(), requests: screenLocks.length };
    globalThis.holdSessionStart = true;
    document.querySelector('#puppet').click();
    await until(() => held() === 1 && globalThis.heldSessionStart);
    const starting = { held: held(), requests: screenLocks.length, pressed: document.querySelector('#puppet').getAttribute('aria-pressed') };
    globalThis.holdSessionStart = false;
    heldSessionStart();
    await sleepNow();
    holdScreenLock = true;
    document.querySelector('#puppet').click();
    await until(() => grantScreenLock);
    await sleepNow();
    grantScreenLock();
    await until(() => screenLocks.at(-1).released);
    return { awake, hidden, returned, asleep, starting, late: { held: held(), requests: screenLocks.length }, types: [...new Set(screenLocks.map((lock) => lock.type))] };
  `, { setup: `
    const screenLocks = [];
    let pageHidden = false;
    Object.defineProperty(document, 'hidden', { get: () => pageHidden });
    Object.defineProperty(document, 'visibilityState', { get: () => pageHidden ? 'hidden' : 'visible' });
    let holdScreenLock = false, grantScreenLock;
    Object.defineProperty(navigator, 'wakeLock', { value: { request: async (type) => {
      if (pageHidden) throw new DOMException('The requesting page is not visible', 'NotAllowedError');
      const lock = Object.assign(new EventTarget(), { type, released: false, async release() {
        if (lock.released) return;
        lock.released = true;
        lock.dispatchEvent(new Event('release'));
      } });
      screenLocks.push(lock);
      if (holdScreenLock) await new Promise((resolve) => { grantScreenLock = resolve; });
      return lock;
    } } });
    const held = () => screenLocks.filter((lock) => !lock.released).length;
    const showPage = (visible) => {
      pageHidden = !visible;
      if (!visible) for (const lock of screenLocks) lock.release();
      document.dispatchEvent(new Event('visibilitychange'));
    };
  ` });
  assert.deepEqual(result, {
    awake: { held: 1, requests: 1 },
    hidden: { held: 0, requests: 1 },
    returned: { held: 1, requests: 2 },
    asleep: { held: 0, requests: 2 },
    starting: { held: 1, requests: 3, pressed: 'false' },
    late: { held: 0, requests: 4 },
    types: ['screen'],
  });
});

test('inactivity sleeps after the generous window even while a hub request is pending', async () => {
  const result = await runWakePage(`
    hear('Take your time.');
    delegateTurn('slow');
    await new Promise((resolve) => setTimeout(resolve, ${INACTIVITY_MS - 60000}));
    const before = document.querySelector('#puppet').getAttribute('aria-pressed');
    await new Promise((resolve) => setTimeout(resolve, 65000));
    return { before, after: document.querySelector('#puppet').getAttribute('aria-pressed'), sleeps: sessionEvents('sleep').map((event) => event.detail) };
  `, { virtualTime: true });
  assert.deepEqual(result, { before: 'true', after: 'false', sleeps: ['inactivity'] });
});

test('muting the microphone persists while asleep and into the next session', async () => {
  const result = await runWakePage(`
    const state = () => ({ capture: testMicrophoneTrack.readyState, pressed: document.querySelector('#mic-mute').getAttribute('aria-pressed'), disabled: document.querySelector('#mic-mute').disabled, live: document.querySelector('#puppet').getAttribute('aria-pressed') });
    document.querySelector('#mic-mute').click();
    await sleepNow();
    const asleep = state();
    document.querySelector('#puppet').click();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');
    const awake = state();
    document.querySelector('#mic-mute').click();
    await until(() => testMicrophoneTrack.readyState === 'live');
    return { asleep, awake, unmuted: state() };
  `);
  assert.deepEqual(result, {
    asleep: { capture: 'ended', pressed: 'true', disabled: false, live: 'false' },
    awake: { capture: 'ended', pressed: 'true', disabled: false, live: 'true' },
    unmuted: { capture: 'live', pressed: 'false', disabled: false, live: 'true' },
  });
});


test('a muted microphone keeps sending silence while only relay PCM reaches the speaker', async () => {
  const timelineLive = `
const level = (frame) => { const samples = new Float32Array(frame.numberOfFrames); frame.copyTo(samples, { planeIndex: 0 }); return samples.reduce((peak, sample) => Math.max(peak, Math.abs(sample)), 0); };
// The default buffer keeps 10 frames and drops older ones, so a reader starved under load would miss a burst.
globalThis.measure = (track, sink) => { const reader = new MediaStreamTrackProcessor({ track, maxBufferSize: 10000 }).readable.getReader(); (async () => { for (;;) { const { value, done } = await reader.read(); if (done) return; sink.frames++; sink.last = level(value); sink.peak = Math.max(sink.peak, sink.last); value.close(); } })(); };
globalThis.sent = { frames: 0, peak: 0 };
navigator.mediaDevices.getUserMedia = async () => {
  const context = new AudioContext(), tone = context.createOscillator(), out = context.createMediaStreamDestination();
  tone.connect(out);
  tone.start();
  globalThis.testMicrophoneTrack = out.stream.getAudioTracks()[0];
  return out.stream;
};
const FakeLive = globalThis.RTCPeerConnection;
globalThis.RTCPeerConnection = class extends FakeLive {
  addTrack(track) {
    globalThis.sentTrack = track;
    measure(track, sent);
    const voice = new AudioContext(), output = voice.createMediaStreamDestination();
    const tone = voice.createOscillator();
    tone.connect(output);
    tone.start();
    queueMicrotask(() => this.ontrack?.({ track: output.stream.getAudioTracks()[0], streams: [output.stream] }));
    return super.addTrack(track);
  }
};
`;
  const result = await driveLifecycle(timelineLive, async ({ evaluate, until }) => {
    await until(`document.querySelector('#puppet').getAttribute('aria-pressed') === 'true' && document.querySelector('#speaker').srcObject`);
    return evaluate(`(async () => {
      const heard = { frames: 0, peak: 0 };
      measure(document.querySelector('#speaker').srcObject.getAudioTracks()[0], heard);
      await until(() => sent.peak > 0.1);
      const open = sent.peak;
      document.querySelector('#mic-mute').click();
      // Tone frames queued before the mute never reach a processor made after it, and any still rendering arrive before its first silent frame.
      const muted = { frames: 0, peak: 0 };
      measure(sentTrack, muted);
      await until(() => muted.last === 0);
      Object.assign(muted, { frames: 0, peak: 0 });
      await until(() => heard.frames > 40);
      const waitPeak = heard.peak;
      await playReply('pushed', 'pushed', 'The beacon is green.');
      await until(() => muted.frames > 50 && heard.peak > 0.1);
      return { waitPeak, open: open > 0.1, muted: document.querySelector('#mic-mute').getAttribute('aria-pressed'), capture: testMicrophoneTrack.readyState, sentFrames: muted.frames > 50, sentPeak: muted.peak, spoken: heard.peak > 0.1, live: document.querySelector('#puppet').getAttribute('aria-pressed') };
    })()`);
  });
  assert.deepEqual(result, { waitPeak: 0, open: true, muted: 'true', capture: 'ended', sentFrames: true, sentPeak: 0, spoken: true, live: 'true' });
});
test('a muted microphone runs no wake spotter, not even after a session ends, and unmuting starts one that hears the phrase', async () => {
  const result = await runWakePage(`
    await sleepNow();
    await until(() => !testSpotter.closed);
    const listening = testSpotter;
    const before = listening.closed;
    document.querySelector('#mic-mute').click();
    document.querySelector('#puppet').click();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');
    const closes = sessionEvents('close').length;
    await sleepNow();
    await until(() => sessionEvents('close').length > closes);
    const muted = { closed: listening.closed, replaced: testSpotter !== listening };
    document.querySelector('#mic-mute').click();
    await until(() => !testSpotter.closed);
    testSpotter.heard({ wake: 0.9 });
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true' && sessionEvents('wake').length);
    return { before, muted, startedMuted: spotterStarts.filter((start) => start.muted === 'true').length, wakes: sessionEvents('wake').map((event) => event.detail) };
  `);
  assert.deepEqual(result, { before: 0, muted: { closed: 1, replaced: false }, startedMuted: 0, wakes: ['0.900'] });
});

test('a provider close before the session opens is reported as a page error', async () => {
  const result = await runWakePage(`${startInFlight}
    closeLive('error', lastOffer.id);
    await until(() => fleetLines.length);
    return { fleetLines, active: document.querySelector('#puppet').getAttribute('aria-pressed') };
  `);
  assert.deepEqual(result, { fleetLines: ['fleet-error: voice/page — Error: Live session closed before it opened: error'], active: 'false' });
});

test('a relay lost mid-call is reported as a page error once the relay is back', async () => {
  const result = await runWakePage(`
    loseRelay(new Error('relay closed'));
    await until(() => document.querySelector('#status').textContent.includes('connection lost'));
    document.querySelector('#puppet').click();
    await until(() => globalThis.answerAuth);
    answerAuth(true);
    await until(() => fleetLines.length);
    return { fleetLines };
  `);
  assert.deepEqual(result, { fleetLines: ['fleet-error: voice/page — Error: Live session closed: connection lost'] });
});

test('a picture cut short by a lost relay is asked for again once the relay is back', async () => {
  const result = await runWakePage(`
    const image = await testPicture(Uint8Array.from(atob('iVBORw0KGgoAAAANSUhEUgAAAAQAAAADCAIAAAA7ljmRAAAAEElEQVR4nGM4kGAARww4OQA6Fg/BwfqvjwAAAABJRU5ErkJggg=='), (c) => c.charCodeAt(0)));
    globalThis.holdPuppet = 'picture';
    replyFromHub('unknown', 'cut', [], 1, { display: { markdown: 'Shown', image } });
    await until(() => globalThis.releasePuppet);
    loseRelay(new Error('relay closed'));
    await until(() => document.querySelector('#status').textContent.includes('connection lost'));
    globalThis.holdPuppet = null;
    const between = document.querySelector('.display-item').textContent;
    document.querySelector('#puppet').click();
    await until(() => globalThis.answerAuth);
    answerAuth(true);
    await until(() => document.querySelector('.display-item img')?.naturalWidth === 4);
    return { between, after: document.querySelector('.display-item').textContent };
  `);
  assert.deepEqual(result, { between: 'Shown', after: 'Shown' });
});

test('a relay lost while the page was hidden ends the call without a page error', async () => {
  const result = await runWakePage(`
    Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'hidden' });
    document.dispatchEvent(new Event('visibilitychange'));
    loseRelay(new Error('relay closed'));
    await until(() => document.querySelector('#status').textContent.includes('connection lost'));
    Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'visible' });
    document.dispatchEvent(new Event('visibilitychange'));
    document.querySelector('#puppet').click();
    await until(() => globalThis.answerAuth);
    answerAuth(true);
    await until(() => sessionEvents('close-while-hidden').length || fleetLines.length);
    return { fleetLines, hidden: sessionEvents('close-while-hidden').length };
  `);
  assert.deepEqual(result, { fleetLines: [], hidden: 1 });
});

test('a reconnect while the microphone is muted starts no wake spotter until unmute', async () => {
  const result = await runWakePage(`
    await sleepNow();
    document.querySelector('#mic-mute').click();
    loseRelay(new Error('relay closed'));
    await until(() => document.querySelector('#status').textContent.includes('connection lost'));
    document.querySelector('#puppet').click();
    await until(() => globalThis.answerAuth);
    document.querySelector('#puppet').click();
    answerAuth(true);
    await until(() => sessionEvents('reconnect').length);
    const spotter = !testSpotter.closed;
    document.querySelector('#mic-mute').click();
    await until(() => !testSpotter.closed);
    return { spotter, startedMuted: spotterStarts.filter((start) => start.muted === 'true').length };
  `);
  assert.deepEqual(result, { spotter: false, startedMuted: 0 });
});

test('the spotter stops throughout a conversation and restarts when it ends', async () => {
  const result = await runWakePage(`
    await sleepNow();
    await until(() => !testSpotter.closed);
    const asleep = testSpotter;
    document.querySelector('#puppet').click();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true' && asleep.closed);
    await settled();
    const mid = { closed: asleep.closed, replaced: testSpotter !== asleep, running: !testSpotter.closed };
    document.querySelector('#mic-mute').click();
    document.querySelector('#mic-mute').click();
    await until(() => testMicrophoneTrack.readyState === 'live');
    await settled();
    const unmuted = { closed: asleep.closed, replaced: testSpotter !== asleep, running: !testSpotter.closed };
    await sleepNow();
    await until(() => !testSpotter.closed);
    return { mid, unmuted, restarted: testSpotter !== asleep, startedAwake: spotterStarts.filter((start) => start.awake === 'true').length };
  `);
  assert.deepEqual(result, { mid: { closed: 1, replaced: false, running: false }, unmuted: { closed: 1, replaced: false, running: false }, restarted: true, startedAwake: 0 });
});

for (const [phase, enter, status] of [
  ['while asleep', '', ''],
  ['while a session starts', "globalThis.holdSessionStart = true; document.querySelector('#puppet').click(); await until(() => globalThis.heldSessionStart);", 'microphone lost'],
  ['during a session', "document.querySelector('#puppet').click(); await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');", 'microphone lost'],
]) test(`a microphone that ends ${phase} is reopened, and the next session sends and records the live one`, async () => {
  const result = await runWakePage(`
    await sleepNow();
    await until(() => globalThis.testSpotter && !testSpotter.closed);
    const spotter = testSpotter;
    const opens = microphoneOpens;
    ${enter}
    endMicrophone();
    await until(() => sessionEvents('microphone-ended').length && testSpotter !== spotter && !testSpotter.closed);
    const lost = { status: document.querySelector('#status').textContent, pressed: document.querySelector('#puppet').getAttribute('aria-pressed'), events: sessionEvents('microphone-ended').length, opens: microphoneOpens - opens, closed: spotter.closed, replaced: testSpotter !== spotter, running: !testSpotter.closed, hears: testSpotter.stream.getAudioTracks()[0].readyState };
    globalThis.holdSessionStart = false;
    const tracks = globalThis.sentTracks?.length ?? 0;
    document.querySelector('#puppet').click();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true' && sentTracks?.length > tracks);
    return { lost, sends: sentTracks.at(-1).readyState, errors: fleetLines };
  `);
  assert.deepEqual(result, { lost: { status, pressed: 'false', events: 1, opens: 1, closed: 1, replaced: true, running: true, hears: 'live' }, sends: 'live', errors: [] });
});

test('microphone audio that has never run is reported and shown, and a tapped conversation waits for it to start', async () => {
  const result = await runWakePage(`
    const status = () => document.querySelector('#status').textContent;
    const audio = () => sessionEvents('microphone-audio').map((event) => event.detail);
    document.querySelector('#puppet').click();
    await until(() => status() === 'tap to let me hear you' && audio().length);
    const held = { status: status(), events: audio(), offers: count('offer') };
    globalThis.audioHeld = false;
    heldAudio.dispatchEvent(new Event('statechange'));
    await until(() => count('offer') > 0 && audio().length > 1);
    return { held, started: { status: status(), events: audio() }, errors: fleetLines };
  `, { setup: `
    globalThis.skipTap = true;
    globalThis.audioHeld = true;
    const running = Object.getOwnPropertyDescriptor(BaseAudioContext.prototype, 'state').get;
    Object.defineProperty(BaseAudioContext.prototype, 'state', { configurable: true, get() { return globalThis.audioHeld && this === globalThis.heldAudio ? 'suspended' : running.call(this); } });
    const held = AudioContext.prototype.createMediaStreamDestination;
    AudioContext.prototype.createMediaStreamDestination = function () {
      globalThis.heldAudio ??= this;
      return held.call(this);
    };
  ` });
  assert.deepEqual(result, { held: { status: 'tap to let me hear you', events: ['suspended'], offers: 0 }, started: { status: '', events: ['suspended', 'running'] }, errors: [] });
});

test('a microphone that cannot reopen after it ends shows on the status line as a session event and no page error, and comes back on the next device change', async () => {
  const result = await runWakePage(`
    await sleepNow();
    await until(() => globalThis.testSpotter && !testSpotter.closed);
    const opens = microphoneOpens;
    globalThis.microphoneMissing = true;
    endMicrophone();
    await until(() => sessionEvents('microphone-missing').length && testSpotter.closed);
    const missing = { opens: microphoneOpens - opens, running: !testSpotter.closed, status: document.querySelector('#status').textContent, events: sessionEvents('microphone-missing').map((event) => event.detail) };
    globalThis.microphoneMissing = false;
    navigator.mediaDevices.dispatchEvent(new Event('devicechange'));
    await until(() => !testSpotter.closed);
    return { missing, returned: { opens: microphoneOpens - opens, running: !testSpotter.closed, hears: testSpotter.stream.getAudioTracks()[0].readyState, status: document.querySelector('#status').textContent }, errors: fleetLines };
  `);
  assert.deepEqual(result, { missing: { opens: 0, running: false, status: 'no microphone found', events: ['Requested device not found'] }, returned: { opens: 1, running: true, hears: 'live', status: '' }, errors: [] });
});

test('a refused microphone shows on the status line, asleep or tapped, as a session event and no page error, and clears once allowed', async () => {
  const result = await runWakePage(`
    await sleepNow();
    await until(() => globalThis.testSpotter && !testSpotter.closed);
    const status = () => document.querySelector('#status').textContent;
    globalThis.microphoneRefused = true;
    endMicrophone();
    await until(() => sessionEvents('microphone-refused').length && testSpotter.closed);
    const asleep = { status: status(), refusals: sessionEvents('microphone-refused').map((event) => event.detail), running: !testSpotter.closed };
    const refused = sessionEvents('microphone-refused').length;
    document.querySelector('#puppet').click();
    await until(() => sessionEvents('microphone-refused').length > refused);
    const tapped = { status: status(), pressed: document.querySelector('#puppet').getAttribute('aria-pressed') };
    globalThis.microphoneRefused = false;
    navigator.mediaDevices.dispatchEvent(new Event('devicechange'));
    await until(() => !testSpotter.closed);
    return { asleep, tapped, allowed: { status: status(), running: !testSpotter.closed, hears: testSpotter.stream.getAudioTracks()[0].readyState }, errors: fleetLines };
  `);
  const refused = "microphone not allowed — enable it in this site's settings";
  assert.deepEqual(result, { asleep: { status: refused, refusals: ['Permission denied'], running: false }, tapped: { status: refused, pressed: 'false' }, allowed: { status: '', running: true, hears: 'live' }, errors: [] });
});

test('with no microphone at load, mute is available at once and holds when a device arrives', async () => {
  const result = await runWakePage(`
    const button = document.querySelector('#mic-mute');
    const before = { opens: microphoneOpens, disabled: button.disabled };
    button.click();
    globalThis.microphoneMissing = false;
    navigator.mediaDevices.dispatchEvent(new Event('devicechange'));
    document.querySelector('#puppet').click();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');
    const arrived = { opens: microphoneOpens, pressed: button.getAttribute('aria-pressed') };
    return { before, arrived, sends: { state: sentTracks.at(-1).readyState, enabled: sentTracks.at(-1).enabled } };
  `, { setup: 'globalThis.microphoneMissing = true;' });
  assert.deepEqual(result, { before: { opens: 0, disabled: false }, arrived: { opens: 0, pressed: 'true' }, sends: { state: 'live', enabled: true } });
});

test('a mute set while no microphone is open holds, and the next session uses silent output without capture', async () => {
  const result = await runWakePage(`
    await sleepNow();
    await until(() => globalThis.testSpotter && !testSpotter.closed);
    const opens = microphoneOpens;
    globalThis.microphoneMissing = true;
    endMicrophone();
    await until(() => sessionEvents('microphone-missing').length && testSpotter.closed);
    document.querySelector('#mic-mute').click();
    globalThis.microphoneMissing = false;
    navigator.mediaDevices.dispatchEvent(new Event('devicechange'));
    const button = document.querySelector('#mic-mute');
    const muted = { running: !testSpotter.closed, pressed: button.getAttribute('aria-pressed'), disabled: button.disabled };
    document.querySelector('#puppet').click();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');
    return { muted: { opens: microphoneOpens - opens, ...muted }, startedMuted: spotterStarts.filter((start) => start.muted === 'true').length, sends: { state: sentTracks.at(-1).readyState, enabled: sentTracks.at(-1).enabled } };
  `);
  assert.deepEqual(result, { muted: { opens: 0, running: false, pressed: 'true', disabled: false }, startedMuted: 0, sends: { state: 'live', enabled: true } });
});

test('a running spotter survives relay loss and the wake phrase reconnects', async () => {
  const result = await runWakePage(`
    await sleepNow();
    await until(() => globalThis.testSpotter && !testSpotter.closed);
    const before = testSpotter;
    loseRelay(new Error('relay closed'));
    await until(() => document.querySelector('#status').textContent.includes('connection lost'));
    await nextTask();
    const afterLoss = { closed: before.closed, replaced: testSpotter !== before, running: !testSpotter.closed };
    const offers = count('offer');
    before.heard({ wake: 0.95 });
    await until(() => globalThis.answerAuth);
    answerAuth(true);
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');
    return { afterLoss, pressed: document.querySelector('#puppet').getAttribute('aria-pressed'), offers: count('offer') - offers };
  `);
  assert.deepEqual(result.afterLoss, { closed: 0, replaced: false, running: true });
  assert.equal(result.pressed, 'true');
  assert.equal(result.offers, 1);
});

for (const control of ['reenter', 'forget']) test(control + ' stops the spotter and disables mute before waiting for uploads', async () => {
  const result = await runWakePage(`
    await sleepNow();
    await until(() => !testSpotter.closed);
    await nextTask();
    const asleep = testSpotter;
    document.querySelector('#${control}').click();
    await Promise.resolve();
    return { closed: asleep.closed, replaced: testSpotter !== asleep, mute: document.querySelector('#mic-mute').disabled };
  `);
  assert.deepEqual(result, { closed: 1, replaced: false, mute: true });
});

test('relay loss during a conversation restarts the listener and its wake reconnects', async () => {
  const result = await runWakePage(`
    await sleepNow();
    await until(() => globalThis.testSpotter && !testSpotter.closed);
    const asleep = testSpotter;
    document.querySelector('#puppet').click();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true' && asleep.closed);
    await settled();
    const mid = { closed: asleep.closed, replaced: testSpotter !== asleep, running: !testSpotter.closed };
    loseRelay(new Error('relay closed'));
    await until(() => testSpotter !== asleep && !testSpotter.closed);
    const live = testSpotter;
    const afterLoss = { closed: live.closed, replaced: live !== asleep, running: !live.closed, status: document.querySelector('#status').textContent };
    const offers = count('offer');
    live.heard({ wake: 0.95 });
    await until(() => globalThis.answerAuth);
    answerAuth(true);
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');
    return { mid, afterLoss, pressed: document.querySelector('#puppet').getAttribute('aria-pressed'), offers: count('offer') - offers, startedAwake: spotterStarts.filter((start) => start.awake === 'true').length };
  `);
  assert.deepEqual(result.mid, { closed: 1, replaced: false, running: false });
  assert.equal(result.afterLoss.running, true);
  assert.equal(result.afterLoss.replaced, true);
  assert.equal(result.pressed, 'true');
  assert.equal(result.offers, 1);
  assert.equal(result.startedAwake, 0);
});

test('a failed wake reconnect restarts the listener for another wake', async () => {
  const result = await runWakePage(`
    await sleepNow();
    await until(() => globalThis.testSpotter && !testSpotter.closed);
    const asleep = testSpotter;
    loseRelay(new Error('relay closed'));
    await until(() => document.querySelector('#status').textContent.includes('connection lost'));
    await nextTask();
    const afterLoss = { closed: asleep.closed, replaced: testSpotter !== asleep, running: !testSpotter.closed };
    asleep.heard({ wake: 0.95 });
    await until(() => globalThis.answerAuth);
    loseRelay(new Error('relay still down'));
    await until(() => document.querySelector('#status').textContent.includes('could not start') && testSpotter !== asleep && !testSpotter.closed);
    const live = testSpotter;
    const afterFailedReconnect = { closed: live.closed, replaced: live !== asleep, running: !live.closed, status: document.querySelector('#status').textContent };
    const offers = count('offer');
    live.heard({ wake: 0.95 });
    await until(() => globalThis.answerAuth);
    answerAuth(true);
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');
    return { afterLoss, afterFailedReconnect, pressed: document.querySelector('#puppet').getAttribute('aria-pressed'), offers: count('offer') - offers };
  `);
  assert.deepEqual(result.afterLoss, { closed: 0, replaced: false, running: true });
  assert.equal(result.afterFailedReconnect.running, true);
  assert.equal(result.afterFailedReconnect.replaced, true);
  assert.equal(result.pressed, 'true');
  assert.equal(result.offers, 1);
});

for (const loseRefresh of [false, true]) test('a cached model remains wakeable during ' + (loseRefresh ? 'failed' : 'pending') + ' reconnect refresh', async () => {
  const result = await runWakePage(`
    await sleepNow();
    await until(() => globalThis.testSpotter && !testSpotter.closed);
    const model = testSpotter.model;
    loseRelay(new Error('relay closed'));
    await until(() => document.querySelector('#status').textContent.includes('connection lost'));
    globalThis.backendWakeModel = 'unanswered';
    testSpotter.heard({ wake: 0.95 });
    await until(() => globalThis.answerAuth);
    const requests = count('wake-model');
    answerAuth(true);
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true' && count('wake-model') > requests);
    if (${loseRefresh}) loseRelay(new Error('refresh lost'));
    else await sleepNow();
    await until(() => !testSpotter.closed);
    const cached = testSpotter.model === model;
    const refreshed = count('wake-model') - requests;
    if (!${loseRefresh}) {
      deliverRelay(new TextEncoder().encode('wake-model\\n' + JSON.stringify({ ...model, threshold: 0.9 })));
      await nextTask();
      document.querySelector('#mic-mute').click();
      document.querySelector('#mic-mute').click();
      await until(() => !testSpotter.closed && testSpotter.model.threshold === 0.9);
    }
    return { cached, refreshed, running: !testSpotter.closed, threshold: testSpotter.model.threshold };
  `);
  assert.deepEqual(result, { cached: true, refreshed: 1, running: true, threshold: loseRefresh ? 0.5 : 0.9 });
});

test('provider configuration reaches private telemetry with only allowlisted fields', async () => {
  const { result: events, stderr } = await runPage(`
window.addEventListener('test-ready', () => {
  emitLive({ type: 'session.started', session: { model: 'live-model', instructions: 'private instructions', delegation: { type: 'client' } } });
  emitLive({ type: 'delegation.created', item: { id: 'd', type: 'delegation', content: [{ type: 'input_text', text: 'private state' }], handoff_id: 'h', target: 'client' } });
  const events = () => telemetryBatches.flat().filter((event) => event.name?.startsWith('live-config-'));
  until(() => events().some((event) => event.name === 'live-config-delegation-created')).then(() => { document.body.dataset.result = JSON.stringify(events()); });
});
`);
  assert.ok(events, stderr);
  assert.ok(events.every((event) => event.session_id && /^[a-zA-Z0-9_-]+$/.test(event.name)));
  const records = Object.fromEntries(events.map((event) => [event.name, JSON.parse(event.detail)]));
  assert.deepEqual(records['live-config-sdp-answer'], {});
  assert.deepEqual(records['live-config-session-started'], { session: { model: 'live-model', delegation: { type: 'client' } } });
  assert.deepEqual(records['live-config-delegation-created'], {});
  assert.doesNotMatch(JSON.stringify(events), /private instructions|private state/);
});

test('the words of a request go out as drafts while spoken, and the hand-off still delegates them whole', async () => {
  const result = await runWakePage(`
    hear('Where did');
    hear(' job five end up?');
    hear(' ');
    await until(() => globalThis.draftFrames?.length >= 2);
    delegateTurn('asked');
    await until(() => count('delegate') > 0);
    return { drafts: draftFrames, sent: delegateFrames.at(-1).text };
  `);
  assert.deepEqual(result, { drafts: ['Where did', 'Where did job five end up?'], sent: 'Where did job five end up?' });
});

test('a woken session receives only the fresh hub reply', async () => {
  const result = await runWakePage(`
    await playReply('old', 'old', 'The test beacon is amber.');
    signOff();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'false');
    testSpotter.heard({ wake: 0.95 });
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');
    hear('Check the test beacon.');
    delegateTurn('fresh');
    await until(() => count('delegate') > 0);
    await playReply('fresh', 'fresh', 'The test beacon is violet.');
    await until(() => globalThis.heardFrames?.length === 2);
    return { sent: delegateFrames.at(-1).text, context: lastOffer.context, appended: told(({ channel, content }) => channel !== 'commentary') };
  `);
  assert.equal(result.sent, 'Check the test beacon.');
  assert.ok(result.context.some((turn) => turn.text.includes('amber')));
  assert.deepEqual(result.appended, Array(2).fill(['session.context.append', 'developer', null, CLOSING]));
});

test('word offsets drive captions, actions, displays and receipts through gaps and queued replies', async () => {
  const result = await runWakePage(`
    const actions = () => testPuppet.calls.filter(([name]) => name === 'gesture').map(([, name]) => name);
    const state = () => [captions(), actions(), document.querySelector('.display-item')?.textContent, globalThis.heardFrames?.length ?? 0];
    replyFromHub('item', 'a', ['Please applaud.', 'Now.'], 5, { display: { markdown: 'One' } });
    replyFromHub('item', 'b', ['Done.'], 5, { display: { markdown: 'Two' }, instructions: ['Direction.'] });
    await until(() => globalThis.hubAcks?.length === 2);
    const before = state();
    speech('item', 'a', 'Please');
    await until(() => captions());
    await new Promise(resolve => setTimeout(resolve, 200));
    const gap = state();
    speech('item', 'a', 'applaud. Now.');
    endSpeech('item', 'a');
    speech('item', 'b', 'Done.');
    endSpeech('item', 'b');
    const early = told().some(([, , , text]) => text === 'Direction.');
    await until(() => globalThis.heardFrames?.length === 2 && actions().length);
    await until(() => (globalThis.uploaded ?? []).some(turn => turn.text.includes('Done.')));
    return { before, gap, early, after: state(), receipts: heardFrames, dry: sessionEvents('speech-dry').length, last: told().at(-1)[3], stored: uploaded.map(turn => turn.text).join('') };
  `);
  assert.deepEqual(result, { before: ['', [], null, 0], gap: ['Please', [], 'One', 0], early: false, dry: 1,
    stored: 'Please applaud. Now. Done.', after: ['Please applaud. Now. Done.', ['clap'], 'Two', 2], last: 'Direction.',
    receipts: [{ id: 'item', stamp: 'a', heard: 'spoken', said: 'Please applaud. Now.' },
      { id: 'item', stamp: 'b', heard: 'spoken', said: 'Done.' }] });
});

test('onset pauses the sample clock, confirmed input cancels active and queued speech, stale frames stay silent', async () => {
  const result = await runWakePage(`
    replyFromHub('a', 'one', ['First. Later.']);
    replyFromHub('b', 'two', ['Queued.'], 5, { display: { markdown: 'Queued' } });
    speech('a', 'one', 'First. Later.', { step: 14000 });
    await until(() => captions());
    turnTaps.at(-1).heard({ onset: 1 });
    await until(() => sessionEvents('barge-pause').length);
    await new Promise(resolve => setTimeout(resolve, 750));
    hear('Stop.');
    await until(() => globalThis.heardFrames?.length === 2);
    speech('a', 'one', 'Stale.');
    endSpeech('a', 'one');
    speech('b', 'two', 'Queued.');
    endSpeech('b', 'two');
    await playReply('c', 'three', 'Fresh.');
    return { captions: captions(), receipts: heardFrames, cancelled, displays: document.querySelectorAll('.display-item').length };
  `);
  assert.deepEqual(result, { captions: 'First. Fresh.', displays: 0, cancelled: ['one', 'two'], receipts: [
    { id: 'a', stamp: 'one', heard: 'cut', said: 'First.', reason: 'barge-in' },
    { id: 'b', stamp: 'two', heard: 'dropped', reason: 'barge-in' },
    { id: 'c', stamp: 'three', heard: 'spoken', said: 'Fresh.' },
  ] });
});

test('speech that will not decode and a failed stream cannot adopt model speech or block the next reply', async () => {
  const result = await runWakePage(`
    replyFromHub('a', 'bad', ['Lost.']);
    say('Lost.');
    relayFrame('speech', { id: 'a', stamp: 'bad', words: [], audio: btoa('not audio') });
    replyFromHub('b', 'failed', ['Failed.']);
    endSpeech('b', 'failed', 'error');
    replyFromHub('c', 'ok', ['Recovered.']);
    speech('wrong', 'unknown', 'Unknown.');
    speech('c', 'ok', 'Recovered.');
    endSpeech('c', 'ok');
    await until(() => globalThis.heardFrames?.length === 3);
    return [captions(), heardFrames.map(frame => frame.heard)];
  `);
  assert.deepEqual(result, ['Recovered.', ['dropped', 'dropped', 'spoken']]);
});

test('a call past 600 s of audio renews at the next quiet moment and appends nothing to the call it leaves', async () => {
  const { result, stderr } = await runPage(`
window.addEventListener('test-ready', async () => {
  const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  ${renewalClock}
  const first = testChannel;
  const exchange = async (index, seconds) => {
    hear('Hello.');
    await wait(500);
    say('answer ' + index, 0, 10);
    emitLive({ type: 'session.usage.updated', usage: { audio_duration_ms: seconds * 1000 } });
    await wait(6000);
  };
  await exchange(0, 599);
  const early = offers.length;
  await exchange(1, 600);
  await until(() => offers.length === 2);
  document.body.dataset.result = JSON.stringify({
    early,
    offers: offers.map(({ verb, wake }) => ({ verb, wake })),
    left: (first.sent ?? []).filter(({ channel, content }) => channel !== 'commentary' && content[0].text !== ${JSON.stringify(CLOSING)}).map(({ channel, content }) => [channel, content[0].text]),
    renewed: testChannel !== first,
  });
});
`, { virtualTime: true });
  assert.ok(result, stderr);
  assert.equal(result.early, 1);
  assert.deepEqual(result.offers.map(({ verb }) => verb), ['offer', 'renew']);
  assert.match(result.offers[1].wake, /continues the conversation/);
  assert.deepEqual(result.left, []);
  assert.equal(result.renewed, true);
});

test('a restated hub direction is not appended again', async () => {
  const result = await runWakePage(`
    const told = () => globalThis.told(({ channel, content }) => channel !== 'commentary' && content[0].text !== ${JSON.stringify(CLOSING)}).map(([, channel, , text]) => [channel, text]);
    for (const id of ['a', 'b']) replyFromHub(id, id, [], 5, { instructions: ['Hum.'] });
    replyFromHub('c', 'c', [], 5, { instructions: ['Whistle.'] });
    await until(() => globalThis.hubAcks?.includes('c'));
    await settled();
    return told();
  `);
  assert.deepEqual(result, [['developer', 'Hum.'], ['developer', 'Whistle.']]);
});

test('a missing stream times out and releases standing instructions without model speech', async () => {
  const result = await runWakePage(`
    replyFromHub('a', 'missing', ['Reply.'], 5, { instructions: ['Direction.'] });
    await until(() => globalThis.heardFrames?.length);
    return [heardFrames[0], told().at(-1)[3], cancelled];
  `, { virtualTime: true });
  assert.deepEqual(result, [{ id: 'a', stamp: 'missing', heard: 'dropped', reason: 'speech timeout' }, 'Direction.', ['missing']]);
});

test('a spoken hub reply that reaches an asleep page is acknowledged as unspoken', async () => {
  const result = await runWakePage(`
    await sleepNow();
    replyFromHub('late', 'late_stamp', ['Too late.'], 5, { first: true });
    await until(() => globalThis.hubAckFrames?.length);
    return hubAckFrames;
  `);
  assert.deepEqual(result, [{ id: 'late', stamp: 'late_stamp', unspoken: 'Live is asleep' }]);
});

test('lifecycle waits propagate page evaluation failures', async () => {
  await assert.rejects(driveLifecycle('', async ({ until }) => {
    await until(`(() => { throw new Error('broken readiness'); })()`);
  }), /broken readiness/);
});

test('lifecycle waits fail when an unexpected renderer crash interrupts evaluation', async () => {
  await driveLifecycle('', async ({ call, evaluate }) => {
    const pending = evaluate('new Promise(() => {})');
    const crashed = assert.rejects(pending, /renderer crashed/);
    for (const { id, type } of (await call('SystemInfo.getProcessInfo')).processInfo) if (type === 'renderer') process.kill(id, 'SIGKILL');
    await crashed;
  });
});

test('leaving the app keeps the delegation log and whether Live was awake through a freeze, a discard-and-reload and a reload, but not a crash in view', async () => {
  const lifecycle = `for (const name of ['visibilitychange', 'freeze', 'resume', 'pagehide', 'pageshow']) document.addEventListener(name, () => sessionStorage.setItem('lifecycle', JSON.stringify([...JSON.parse(sessionStorage.getItem('lifecycle') ?? '[]'), name === 'visibilitychange' ? document.visibilityState : name])), true);`;
  const result = await driveLifecycle(untilAsleep + lifecycle, async ({ call, page, evaluate, until, event, events, targetId, expectCrash }) => {
    const { windowId } = await call('Browser.getWindowForTarget', { targetId });
    const state = () => evaluate(`({ log: document.querySelector('#log').innerText, pressed: document.querySelector('#puppet').getAttribute('aria-pressed') })`);
    const pressed = (value) => until(`document.querySelector('#puppet').getAttribute('aria-pressed') === '${value}'`);
    const tap = (value) => evaluate(`document.querySelector('#puppet').click(); 0`).then(() => pressed(value));
    const hide = async () => {
      await call('Browser.setWindowBounds', { windowId, bounds: { windowState: 'minimized' } });
      // The hidden page saves in its visibilitychange handler; seeing it hidden orders that save before any later kill.
      await until(`document.visibilityState === 'hidden'`);
    };
    const freeze = () => page('Page.setWebLifecycleState', { state: 'frozen' });
    const back = async () => {
      await page('Page.setWebLifecycleState', { state: 'active' });
      await call('Browser.setWindowBounds', { windowId, bounds: { windowState: 'normal' } });
      await until(`document.visibilityState === 'visible'`);
    };
    const reload = async () => {
      events.length = 0;
      await page('Page.reload');
      await event('lifecycle:load');
      await until(`document.querySelector('#puppet').getAttribute('aria-disabled') === 'false'`);
    };
    const discardAndReturn = async () => {
      events.length = 0;
      await expectCrash(async () => {
        for (const { id, type } of (await call('SystemInfo.getProcessInfo')).processInfo) if (type === 'renderer') process.kill(id, 'SIGKILL');
      });
      await call('Browser.setWindowBounds', { windowId, bounds: { windowState: 'normal' } });
      await reload();
    };
    const restores = () => evaluate(`sessionEvents('restore').map((event) => JSON.parse(event.detail).awake)`);
    const offers = () => evaluate(`count('offer')`);
    const memory = () => evaluate(`JSON.parse(lastOffer.context[0].text.split('\\n').slice(1).join('\\n')).flatMap((conversation) => conversation.turns.map((turn) => turn.text))`);
    await until(`document.body?.dataset.startTest === 'puppet'`);
    await evaluate(`hear('Good morning, Corvus.'); playReply('morning', 'morning', 'Morning, the beacon is green.')`);
    const awake = await state();
    events.length = 0;
    await hide();
    await freeze();
    await back();
    const frozen = { ...(await state()), lifecycle: await evaluate(`JSON.parse(sessionStorage.getItem('lifecycle'))`), navigated: events.filter((name) => name.startsWith('navigated')) };
    await hide();
    await evaluate(`hear('And the tower?'); 0`);
    await freeze();
    await discardAndReturn();
    await pressed('true');
    await until(`sessionEvents('restore').length === 1`);
    const reopened = { ...(await state()), memory: await memory(), restores: await restores() };
    await tap('false');
    const asleep = await state();
    await hide();
    await freeze();
    await discardAndReturn();
    await until(`sessionEvents('restore').length === 1 && globalThis.testSpotter?.closed === 0`);
    const slept = { ...(await state()), offers: await offers() };
    await hide();
    await evaluate(`testSpotter.heard({ wake: 0.9 }); 0`);
    await pressed('true');
    await freeze();
    await discardAndReturn();
    await pressed('true');
    await until(`sessionEvents('restore').length === 1`);
    const wokenHidden = await restores();
    await hide();
    await freeze();
    await back();
    await tap('false');
    const sleptInView = await state();
    await reload();
    await until(`sessionEvents('restore').length === 1 && globalThis.testSpotter?.closed === 0`);
    const reloadedInView = { ...(await state()), restores: await restores(), offers: await offers() };
    await tap('true');
    await hide();
    await freeze();
    await back();
    await tap('false');
    await discardAndReturn();
    await until(`globalThis.testSpotter?.closed === 0`);
    const killedInView = { ...(await state()), restores: await restores(), offers: await offers() };
    return { awake, frozen, reopened, asleep, slept, wokenHidden, sleptInView, reloadedInView, killedInView };
  });
  const log = /^MODEL HEARD\nheard: Good morning, Corvus\.\nHUB SPEECH\nspoke: Morning, the beacon is green\.\nMODEL HEARD\nheard: And the tower\?/;
  const withoutUsage = (text) => text.replaceAll(/\nsession: [^\n]*/g, '');
  assert.equal(result.awake.pressed, 'true');
  assert.deepEqual(result.frozen, { ...result.awake, lifecycle: ['hidden', 'freeze', 'resume', 'visible'], navigated: [] });
  assert.match(result.reopened.log, log);
  assert.deepEqual(result.reopened.memory, ['Good morning, Corvus.', 'Morning, the beacon is green.', 'And the tower?']);
  assert.deepEqual(result.reopened.restores, [true]);
  assert.equal(result.asleep.pressed, 'false');
  assert.deepEqual(result.slept, { log: withoutUsage(result.asleep.log), pressed: 'false', offers: 0 });
  assert.deepEqual(result.wokenHidden, [true]);
  assert.deepEqual(result.reloadedInView, { log: withoutUsage(result.sleptInView.log), pressed: 'false', restores: [false], offers: 0 });
  assert.deepEqual(result.killedInView, { log: '', pressed: 'false', restores: [], offers: 0 });
});

test('a start over a relay that died unnoticed redials once and opens the conversation', async () => {
  const result = await runWakePage(`${startInFlight}
    const stale = lastOffer.id, offers = count('offer');
    loseRelay(new Error('read frame failed'));
    await until(() => globalThis.answerAuth);
    globalThis.holdAnswer = false;
    answerAuth(true);
    await opened();
    await until(() => document.querySelector('#puppet').getAttribute('aria-pressed') === 'true');
    return { errors: errors(), reconnected: sessionEvents('reconnect').length > 0, offers: count('offer') - offers, fresh: lastOffer.id !== stale };
  `);
  assert.deepEqual(result, { errors: [], reconnected: true, offers: 1, fresh: true });
});

for (const [screenWidth, screenHeight] of [[390, 844], [844, 390]]) for (const [shape, width, height] of [['portrait', 600, 1000], ['landscape', 1000, 600]]) test(`a ${shape} hub image is whole in the display panel and a tap fills a ${screenWidth}x${screenHeight} phone with it`, async () => {
  const result = await driveLifecycle(`window.addEventListener('test-ready', () => { document.body.dataset.ready = 'yes'; });`, async ({ page, evaluate, until }) => {
    await page('Emulation.setDeviceMetricsOverride', { width: screenWidth, height: screenHeight, deviceScaleFactor: 1, mobile: true });
    await until(`document.body?.dataset.ready === 'yes'`);
    await evaluate(`(async () => {
      const canvas = Object.assign(document.createElement('canvas'), { width: ${width}, height: ${height} });
      const context = canvas.getContext('2d');
      context.fillStyle = '#3060e0'; context.fillRect(0, 0, ${width}, ${height});
      const bytes = new Uint8Array(await (await new Promise((resolve) => canvas.toBlob(resolve))).arrayBuffer());
      replyFromHub('unknown', 'display', [], 1, { display: { image: await testPicture(bytes) } });
      return 0;
    })()`);
    await until(`document.querySelector('#display img')?.naturalWidth === ${width}`);
    const fit = () => evaluate(`(() => {
      const image = document.querySelector('#display img'), box = image.getBoundingClientRect();
      const area = document.querySelector('#display-items').getBoundingClientRect();
      const scale = Math.min(box.width / image.naturalWidth, box.height / image.naturalHeight);
      const [shownWidth, shownHeight] = [image.naturalWidth * scale, image.naturalHeight * scale];
      const left = box.left + (box.width - shownWidth) / 2, top = box.top + (box.height - shownHeight) / 2;
      const whole = left >= area.left - 0.5 && top >= area.top - 0.5 && left + shownWidth <= area.right + 0.5 && top + shownHeight <= area.bottom + 0.5;
      const fills = shownWidth >= area.width - 30 || shownHeight >= area.height - 30;
      return { whole, fills, dockHidden: getComputedStyle(document.querySelector('#controls')).visibility === 'hidden', screen: area.width * area.height / (innerWidth * innerHeight) };
    })()`);
    const panel = await fit();
    const image = await evaluate(`(() => { const box = document.querySelector('#display img').getBoundingClientRect(); return { x: box.left + box.width / 2, y: box.top + box.height / 2 }; })()`);
    for (const type of ['mousePressed', 'mouseReleased']) await page('Input.dispatchMouseEvent', { type, ...image, button: 'left', buttons: type === 'mousePressed' ? 1 : 0, clickCount: 1 });
    await until(`document.querySelector('#display').classList.contains('full')`);
    await evaluate('new Promise((resolve) => requestAnimationFrame(() => resolve(0)))');
    return { panel: [panel.whole, panel.fills], full: await fit() };
  });
  assert.deepEqual(result.panel, [true, true], JSON.stringify(result));
  assert.deepEqual([result.full.whole, result.full.fills, result.full.dockHidden], [true, true, true], JSON.stringify(result));
  assert.ok(result.full.screen > 0.75, JSON.stringify(result));
});

test("a figure's saved choice in the page's menu survives a reload, another figure and a lost context, and an unsaved one does not; Defaults and forgetting the token clear it", async () => {
  const setup = `
globalThis.skipTap = true;
puppetCache.get = (url) => ({ clone: () => fetch(/^\\d+$/.test(testAssets[url.split('/').at(-1)].name) ? '/figure.glb' : '/clip.json') });
Element.prototype.setPointerCapture = () => {};
globalThis.at = (selector) => document.querySelector(selector);
globalThis.standing = () => at('.menu-toggle') && [at('.menu-toggle').getAttribute('aria-pressed'), at('[aria-label="Hue"]').getAttribute('aria-valuenow')].join();
globalThis.kept = () => Object.fromEntries(Object.entries(localStorage).filter(([key]) => key.startsWith('voice.token.figure.')).map(([key, value]) => [key.slice(19), JSON.parse(value).parameters.Hat]));
globalThis.worn = (id) => at('#puppet-choice').value === id && at('#menu-open').matches(':not(.hidden)');
globalThis.slide = (share) => {
  const { left, bottom, width, height } = at('[aria-label="Hue"]').getBoundingClientRect();
  for (const type of ['pointerdown', 'pointerup']) at('[aria-label="Hue"]').dispatchEvent(new PointerEvent(type, { pointerId: 1, clientX: left + share * width, clientY: bottom - height / 2, bubbles: true }));
};
`;
  const files = { '/fake-puppet.js': await readFile(new URL('../docs/puppet.js', import.meta.url)), '/figure.glb': await readFile(fixture('unity-synthetic')), '/clip.json': await readFile(new URL('../vr/golden/idle.json', import.meta.url)) };
  await driveLifecycle(setup, async ({ page, evaluate, until, event, events }) => {
    const open = async (id) => {
      await until(`worn('${id}')`);
      await evaluate(`at('#controls').classList.contains('open') || at('#card-toggle').click(); at('#menu-open').click(); 0`);
      await until('standing()');
      return evaluate('standing()');
    };
    const reload = async () => {
      events.length = 0;
      await page('Page.reload');
      await event('lifecycle:load');
    };
    const wear = async (id) => {
      // The menu button goes with the figure before.
      await evaluate(`new Promise((resolve) => {
        new MutationObserver(() => resolve(0)).observe(at('#menu-open'), { attributes: true });
        at('#puppet-choice').value = '${id}';
        at('#puppet-choice').dispatchEvent(new Event('change'));
      })`);
      return open(id);
    };
    const choose = async () => {
      await evaluate(`at('.menu-toggle').click(); slide(0.75); 0`);
      await until(`standing() === 'true,75'`);
    };
    assert.equal(await open('42'), 'false,25');
    await choose();
    await reload();
    assert.equal(await open('42'), 'true,25', 'reloaded');
    assert.equal(await wear('43'), 'false,25', 'another figure');
    assert.equal(await wear('42'), 'true,25', 'worn again');
    await evaluate(`at('.menu-toggle').click(); 0`);
    await until(`standing() === 'false,25'`);
    await choose();
    await evaluate(`new Promise((resolve) => {
      const canvas = at('#puppet');
      const context = canvas.getContext('webgl2').getExtension('WEBGL_lose_context');
      canvas.addEventListener('webglcontextlost', () => setTimeout(() => { context.restoreContext(); resolve(0); }), { once: true });
      context.loseContext();
    })`);
    await until('!standing()');
    assert.equal(await open('42'), 'true,25', 'its context lost');
    await evaluate(`at('.menu-bar button:last-child').click(); 0`);
    await until(`standing() === 'false,25'`);
    await reload();
    assert.equal(await open('42'), 'false,25', 'Defaults');
    await choose();
    await until('kept()[42] === 1');
    await evaluate(`localStorage.setItem('other', 'stays'); at('.menu-bar button').click(); at('#forget').click(); 0`);
    await until(`at('#status').textContent === 'token forgotten'`);
    assert.deepEqual(await evaluate(`[kept(), localStorage.getItem('other')]`), [{}, 'stays']);
  }, { files, args: ['--use-angle=swiftshader', '--enable-unsafe-swiftshader'] });
});
