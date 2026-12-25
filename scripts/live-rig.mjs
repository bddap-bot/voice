import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { constants } from '../docs/own-core.js';
import { launchChromium, livePageArgs, openPage } from './chromium.mjs';
import { developmentConfig, serveDevelopment } from './dev.mjs';

const root = path.resolve(new URL('..', import.meta.url).pathname);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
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
const sha256 = (bytes) => createHash('sha256').update(bytes).digest('hex');
const encoded = (samples) => Buffer.from(samples.buffer, samples.byteOffset, samples.byteLength).toString('base64');

export async function rigSpeech(outDir, speechFile, spoken) {
  await mkdir(outDir, { recursive: true });
  let speech;
  if (speechFile) speech = JSON.parse(await readFile(speechFile, 'utf8'));
  else {
    const { heldOutSpeech } = await import('./wake.mjs');
    const audio = await heldOutSpeech(Object.values(spoken));
    speech = Object.fromEntries(Object.entries(spoken).map(([key, text], index) => [key, { text, audio: audio[index] }]));
    await writeFile(path.join(outDir, 'speech.json'), JSON.stringify(speech));
  }
  for (const [key, text] of Object.entries(spoken)) if (speech[key]?.text !== text || !speech[key].audio) throw new Error('missing speech: ' + key);
  return speech;
}

// A telemetry batch with its events on the capture's clock; a batch cut short by the capture's size limit is marked unread.
function telemetryBatch(text, t0) {
  try {
    const { batch_id, events } = JSON.parse(text.slice(text.indexOf('\n') + 1));
    return { id: batch_id, events: events.map((event) => ({ ...event, at: event.at - t0 })) };
  } catch { return { id: null, events: [], unread: true }; }
}

// `room`, when given, plays `floor` (16 kHz samples, looped) under the microphone, adds the speaker's output to it at `echo` gain, and makes `sounds` playable by `__sound(key)`.
export async function runRig({ outDir, speech, page, extra = {}, captureFile = 'capture.json', levelMs = 50, room = null }, scenario) {
  const t0 = Date.now();
  const now = () => Date.now() - t0;
  const say = (...parts) => console.log(`${(now() / 1000).toFixed(1).padStart(7)} ${parts.join(' ')}`);
  const relayModule = /import wbgInit,.*?from '([^']+)'/.exec(await readFile(path.join(root, 'docs/main.js'), 'utf8'))?.[1];
  if (!relayModule) throw new Error('page relay module was not found');
  const relayFixture = await readFile(path.join(root, 'test/fixtures/wake-reply/botq_dash_wasm.js'));
  const commit = execFileSync('git', ['describe', '--always', '--dirty', '--exclude=*', '--abbrev=40'], { cwd: root }).toString().trim();
  const config = developmentConfig();
  const sourceHashes = { 'test/fixtures/wake-reply/botq_dash_wasm.js': sha256(relayFixture) };
  const capture = { rt: [], frames: [], heard: [], marks: [], levels: [], said: [], playback: [] };
  const consoleErrors = [];
  const failedLoads = [];
  const initialStatus = /<span id="status">([^<]*)</.exec(await readFile(path.join(root, 'docs/index.html'), 'utf8'))[1];
  let server, pageUrl, chrome;
  const record = () => writeFile(path.join(outDir, captureFile), JSON.stringify({ ...extra, commit, page: pageUrl, sourceHashes, capture, consoleErrors }, null, 2));
  let drain = async () => {};

  async function run() {
    const relayUrl = new URL(relayModule, pageUrl).href;
    const meterUrl = new URL('rig-meter.js', pageUrl).href;
    const pageFiles = execFileSync('git', ['ls-files', 'docs/*.html', 'docs/*.js', 'docs/relay/*'], { cwd: root }).toString().split('\n').filter((file) => /^docs\/(relay\/)?[^/]+$/.test(file) && !['docs/config.js', 'docs/sw.js'].includes(file));
    for (const file of pageFiles) {
      const response = await fetch(new URL(file.slice(5), pageUrl), { cache: 'no-store' });
      sourceHashes[file] = sha256(await readFile(path.join(root, file)));
      if (!response.ok || sha256(Buffer.from(await response.arrayBuffer())) !== sourceHashes[file]) throw new Error(`${pageUrl} does not serve this checkout's ${file}`);
    }
    say('serving', commit, pageUrl);
    const { call, evaluate } = await openPage(chrome.devtools.call);
    chrome.devtools.listen((m) => {
      if (m.method === 'Fetch.requestPaused') {
        const { requestId, request } = m.params;
        const body = request.url === relayUrl ? relayFixture : request.url === meterUrl ? Buffer.from(METER) : null;
        chrome.devtools.call(body ? 'Fetch.fulfillRequest' : 'Fetch.continueRequest', body ? { requestId, responseCode: 200, responseHeaders: [{ name: 'Content-Type', value: 'text/javascript' }], body: body.toString('base64') } : { requestId }, m.sessionId).catch(() => {});
      }
      else if (m.method === 'Runtime.exceptionThrown') consoleErrors.push({ at: now(), text: m.params.exceptionDetails.exception?.description ?? m.params.exceptionDetails.text });
      else if (m.method === 'Network.responseReceived' && m.params.response.status >= 400) failedLoads.push(`${m.params.response.status} ${m.params.response.url}`);
      else if (m.method === 'Runtime.consoleAPICalled' && ['error', 'warning'].includes(m.params.type)) consoleErrors.push({ at: now(), text: m.params.args.map((v) => v.value ?? v.description).join(' ') });
    });
    await call('Page.enable'); await call('Runtime.enable'); await call('Network.enable');
    await call('Fetch.enable', { patterns: [{ urlPattern: `${relayUrl}*` }, { urlPattern: meterUrl }] });
    await call('Page.addScriptToEvaluateOnNewDocument', { source: `
  localStorage.setItem('voice.token', ${JSON.stringify(config.token)});
  globalThis.__wakeReplyRelayModule = ${JSON.stringify(`${relayUrl}?relay`)};
  globalThis.__rt = [];
  globalThis.__frames ??= [];
  globalThis.__heard = [];
  globalThis.__levels = [];
  globalThis.__said = [];
  globalThis.__playback = [];
  globalThis.__meterUrl = ${JSON.stringify(meterUrl)};
  const srcObject = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, 'srcObject');
  Object.defineProperty(HTMLMediaElement.prototype, 'srcObject', { ...srcObject, set(stream) {
    srcObject.set.call(this, stream);
    if (this.id !== 'speaker' || !stream) return;
    const context = new AudioContext();
    context.audioWorklet.addModule(__meterUrl).then(() => {
      const node = new AudioWorkletNode(context, 'rig-meter', { processorOptions: { ms: ${levelMs} } });
      // The render clock dates each window, so a busy main thread delays the report but not its time.
      node.port.onmessage = ({ data }) => {
        if (this.srcObject !== stream) { node.port.onmessage = null; context.close(); return; }
        const at = Date.now() - (context.currentTime - data.t) * 1000;
        __levels.push({ at, rms: data.rms });
      };
      context.createMediaStreamSource(stream).connect(node).connect(context.destination);
    });
    if (__room) {
      const echo = microphone.createGain();
      echo.gain.value = __room.echo;
      microphone.createMediaStreamSource(stream).connect(echo).connect(destination);
    }
  } });
  const Worklet = AudioWorkletNode;
  globalThis.AudioWorkletNode = class extends Worklet {
    constructor(context, name, ...rest) {
      super(context, name, ...rest);
      if (name !== 'live-playback') return;
      const post = this.port.postMessage.bind(this.port);
      this.port.postMessage = (message, ...transfer) => { __playback.push({ at: Date.now(), type: message?.type, on: message?.on }); return post(message, ...transfer); };
      this.port.addEventListener('message', ({ data }) => { if ('paused' in data) __playback.push({ at: Date.now(), type: data.paused ? 'held' : 'released' }); });
    }
  };
  globalThis.__speech = ${JSON.stringify(Object.fromEntries(Object.entries(speech).map(([k, v]) => [k, v.audio])))};
  const __room = ${JSON.stringify(room && { echo: room.echo, floor: encoded(room.floor), sounds: Object.fromEntries(Object.entries(room.sounds).map(([key, samples]) => [key, encoded(samples)])) })};
  const microphone = new AudioContext();
  const destination = microphone.createMediaStreamDestination();
  const floor = microphone.createConstantSource();
  floor.offset.value = 0;
  floor.connect(destination);
  floor.start();
  navigator.mediaDevices.getUserMedia = async () => destination.stream;
  const clip = (base64) => {
    const samples = new Float32Array(Uint8Array.from(atob(base64), (c) => c.charCodeAt(0)).buffer);
    const source = microphone.createBufferSource();
    source.buffer = microphone.createBuffer(1, samples.length, ${constants.rate});
    source.buffer.copyToChannel(samples, 0);
    source.connect(destination);
    return source;
  };
  if (__room) {
    const bed = clip(__room.floor);
    bed.loop = true;
    bed.start();
  }
  const play = async (base64, key, log) => {
    const source = clip(base64);
    const when = microphone.currentTime + 0.05;
    source.start(when);
    log.push({ key, at: Date.now() + (when - microphone.currentTime) * 1000, ms: source.buffer.duration * 1000 });
    await new Promise((resolve) => { source.onended = resolve; });
  };
  globalThis.__say = (key) => play(__speech[key], key, __said);
  globalThis.__sound = (key) => play(__room.sounds[key], key, __said);
  const SpotterWorker = Worker;
  globalThis.Worker = class extends SpotterWorker {
    constructor(...args) { super(...args); this.addEventListener('message', ({ data }) => __heard.push({ ...data, at: Date.now() })); }
  };
  let channels = 0; globalThis.__peers = [];
  const Peer = RTCPeerConnection;
  globalThis.RTCPeerConnection = class extends Peer {
    createDataChannel(...a) {
      const ch = super.createDataChannel(...a); __peers.push(this);
      const index = channels++;
      ch.addEventListener('open', () => __rt.push({ at: Date.now(), ch: index, dir: 'state', data: 'open' }));
      ch.addEventListener('close', () => __rt.push({ at: Date.now(), ch: index, dir: 'state', data: 'close' }));
      ch.addEventListener('message', ({ data }) => { __rt.push({ at: Date.now(), ch: index, dir: 'in', data: String(data).slice(0, 30000) }); });
      const send = ch.send.bind(ch);
      ch.send = (d) => { __rt.push({ at: Date.now(), ch: index, dir: 'out', data: String(d).slice(0, 30000) }); return send(d); };
      return ch;
    }
  };
` });

    const state = () => evaluate("JSON.stringify({ pressed: document.querySelector('#puppet')?.getAttribute('aria-pressed'), status: document.querySelector('#status')?.textContent })").then(JSON.parse);
    const until = async (expr, ms, what) => { const dl = Date.now() + ms; while (Date.now() < dl) { try { if (await evaluate(expr)) return true; } catch {} await sleep(100); } throw new Error(`timeout: ${what}`); };
    drain = async () => {
      const got = JSON.parse(await evaluate('JSON.stringify({ rt: __rt.splice(0), frames: __frames.splice(0), heard: __heard.splice(0), levels: __levels.splice(0), said: __said.splice(0), playback: __playback.splice(0) })'));
      for (const it of got.rt) { let event; try { event = JSON.parse(it.data); } catch { event = { raw: it.data }; } capture.rt.push({ at: it.at - t0, ch: it.ch, dir: it.dir, event }); }
      capture.frames.push(...got.frames.map((frame) => ({ ...frame, at: frame.at - t0, ...(frame.verb === 'telemetry' ? { batch: telemetryBatch(frame.text, t0) } : {}) })));
      capture.levels.push(...got.levels.map((level) => ({ ...level, at: level.at - t0 })));
      capture.heard.push(...got.heard.map((message) => ({ ...message, at: message.at - t0 })));
      capture.said.push(...got.said.map((said) => ({ ...said, at: said.at - t0 })));
      capture.playback.push(...got.playback.map((command) => ({ ...command, at: command.at - t0 })));
    };
    const mark = (kind, data = {}) => { const at = now(); capture.marks.push({ at, kind, ...data }); say(kind, JSON.stringify(data).slice(0, 200)); return at; };
    const readyCount = () => capture.heard.filter((m) => m.ready).length;
    const started = (ch) => capture.rt.find((c) => c.ch === ch && c.dir === 'in' && c.event.type === 'session.started');
    const offerErrors = () => capture.frames.filter((f) => f.verb === 'offer-error');
    const lastActivity = (ch) => capture.rt.filter((c) => c.ch === ch && c.dir === 'in' && ['output_transcript.added', 'delegation.created', 'input_transcript.added'].includes(c.event.type)).at(-1)?.at ?? 0;
    const pressed = async () => (await state()).pressed === 'true';
    const waitPressed = async (want, ms) => { const dl = Date.now() + ms; while (Date.now() < dl) { await drain(); if ((await pressed()) === want) return true; await sleep(150); } return false; };

    async function load(url) {
      const ready = readyCount();
      const navigated = Date.now();
      const since = now();
      failedLoads.length = 0;
      await call('Page.navigate', { url });
      for (;;) {
        const shown = await evaluate(`JSON.stringify({ fresh: performance.timeOrigin >= ${navigated}, ready: document.querySelector('#puppet')?.getAttribute('aria-disabled') === 'false', status: document.querySelector('#status')?.textContent, failed: document.querySelector('#status')?.classList.contains('err') })`).then(JSON.parse, () => ({}));
        const waited = Date.now() - navigated;
        if (waited > 240000) throw new Error(`the page was not ready after 240 s: ${shown.status}`);
        if (!shown.fresh) { await sleep(100); continue; }
        if (shown.ready) break;
        if (shown.failed) throw new Error(`the page did not connect: ${shown.status}`);
        if (shown.status === initialStatus && waited > 30000) throw new Error(`the page's script never started; failed loads: ${failedLoads.join(', ') || 'none'}; page errors: ${consoleErrors.filter((error) => error.at >= since).map((error) => error.text).join(' | ') || 'none'}`);
        await sleep(100);
      }
      mark('page-ready');
      const dl = Date.now() + 300000;
      while (readyCount() <= ready) { await drain(); const failure = capture.heard.find((m) => m.error); if (failure) throw new Error(`spotter: ${failure.error}`); if (Date.now() > dl) throw new Error('spotter never ready'); await sleep(200); }
      mark('spotter-ready', { n: readyCount() });
    }
    const wakes = () => capture.heard.filter((m) => m.wake).length;
    async function wake(label, ch) {
      for (let attempt = 1; attempt <= 3; attempt++) {
        const errors = offerErrors().length;
        const before = wakes();
        await evaluate("__say('wake')");
        mark('said', { label, key: 'wake', attempt });
        const dl = Date.now() + 6000;
        while (wakes() === before && Date.now() < dl) { await drain(); await sleep(150); }
        if (wakes() === before) { mark('no-wake', { label, attempt }); await sleep(2000); continue; }
        const opened = await waitPressed(true, 60000);
        await drain();
        if (offerErrors().length > errors) throw new Error(`offer refused: ${offerErrors().at(-1).text}`);
        if (opened && started(ch)) { mark('opened', { label, ch }); return; }
        throw new Error(`the wake fired but ${label} did not start`);
      }
      throw new Error(`wake phrase did not fire for ${label}`);
    }
    async function tap(label, ch, open) {
      await evaluate("document.querySelector('#puppet').click()");
      if (!await waitPressed(open, 60000)) throw new Error(`tapping did not ${open ? 'open' : 'close'} ${label}`);
      await drain();
      if (open && !started(ch)) throw new Error(`${label} did not start`);
      mark(open ? 'opened' : 'closed', { label, ch });
      if (open) return;
      await until("document.querySelector('#puppet')?.getAttribute('aria-label') === 'start conversation'", 30000, 'tappable');
      await sleep(2000);
      await drain();
      await record();
    }
    async function settle(ch, since, quietMs, maxMs) {
      const dl = Date.now() + maxMs;
      while (Date.now() < dl) {
        await drain();
        if (!(await pressed())) throw new Error(`session ${ch} ended itself`);
        const spoke = capture.rt.some((c) => c.ch === ch && c.dir === 'in' && c.at >= since && c.event.type === 'output_transcript.added');
        if (spoke && now() - lastActivity(ch) > quietMs) return;
        await sleep(200);
      }
    }
    async function quietRelay() {
      const since = now();
      await until('Date.now() - (globalThis.__relayAt ?? 0) > 5000', 600000, 'quiet relay');
      mark('relay-quiet', { waited: now() - since });
    }
    async function ask(ch, key, maxMs) {
      const since = mark(`${key}-start`, { ch });
      await evaluate(`__say(${JSON.stringify(key)})`);
      await settle(ch, since, 3000, maxMs);
      return since;
    }
    async function askToSleep(ch) {
      mark('sleep-start', { ch });
      await evaluate("__say('sleep')");
      if (!await waitPressed(false, 60000)) throw new Error(`session ${ch} did not sign off when asked to sleep`);
      await until("document.querySelector('#puppet')?.getAttribute('aria-label') === 'start conversation'", 30000, 'wakeable');
      await sleep(2000);
      await drain();
      await record();
    }
    // The page saves its conversation as it unloads, so storage is cleared with saving disabled for the rest of that document.
    async function forget() {
      await evaluate('sessionStorage.clear(); Storage.prototype.setItem = () => {}');
      await load(pageUrl);
      if (await evaluate('sessionStorage.length')) throw new Error('the page kept a conversation across forget()');
    }
    await load(pageUrl);
    await scenario({ capture, now, say, sleep, mark, evaluate, drain, settle, quietRelay, wake, tap, ask, askToSleep, forget, pressed });
  }

  try {
    server = page ? null : await serveDevelopment({ config, port: 0 });
    pageUrl = page ?? server.url;
    chrome = await launchChromium({ args: livePageArgs({ width: 1280, height: 800 }) });
    await Promise.race([chrome.exited.then((error) => { throw error; }), run()]);
  } finally {
    await drain().catch(() => {});
    await record();
    await chrome?.close();
    await server?.close();
  }
  return { commit, page: pageUrl, sourceHashes, capture };
}
