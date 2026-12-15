import { Microphone } from './microphone.js';
import wbgInit, { init as wasmInit, connect, send_only, recv } from './relay/botq_dash_wasm.js';
import { AckUploader, AudioChunker, ConversationTrace, EventBatcher, ReplyWatch, heardReceipt, SessionClock, TranscriptBatcher, closes, contextEvent, errorEvent, forHub, includesPhrase, modelToolFields, formatElapsed, formatStartError, isOfferFor, shareFrame, usageLimit } from './live.js';
import { PuppetChannel } from './puppet-client.js';
import { TranscriptActionDriver, webGpuAdapter } from './puppet-drivers.js';
import { StageTrace, traceStages } from './stage-trace.js';
import { LivePlayback } from './live-playback.js';
import { audioDiagnostics } from './audio-diagnostics.js';
audioDiagnostics();
import { PuppetRuntime } from './puppet.js';
import { CLOSING, IDENTITY, INACTIVITY_MS, SIGN_OFF, UNDELEGATED_REPLY, WAKE_PHRASE, WOKEN } from './identity.js';
import { loadHead, startWakeSpotter } from './wake.js';
import { MODEL, learnVoice, prepareSpeaker, startSpeakerGate } from './speaker.js';
import { HandOffHold, listenForTurns, prepareTurn } from './turn.js';
import { disposeRenderer, renderChart, renderMath, renderMermaid } from './lib/render.js';

import config, { configuredToken } from './config.js';

const KEY = config.storageKey;
const PAGE_KEY = `${KEY}.page`;
const FORMER_ORIGIN_CLEARED = `${KEY}.formerOriginCleared`;
const FORMER_ORIGIN_RETURN = '#former-origin-cleared';
const ALPN = 'voice-web/1';
const UNANSWERED_MS = 3000;
const HUB_TURN_START_MS = 20000;
const HUB_TURN_QUIET_MS = 1500;
const RENEW_AUDIO_S = 600;
const RENEW_QUIET_MS = 4000;
const $ = (id) => document.getElementById(id);
const enc = new TextEncoder();
const dec = new TextDecoder();
function syncVisualViewport() {
  const height = Math.round(window.visualViewport?.height ?? window.innerHeight);
  $('conversation').style.setProperty('--stage-height', `${height}px`);
}
syncVisualViewport();
window.visualViewport?.addEventListener('resize', syncVisualViewport);
let token;
let wasm;
let generation = 0;
let listener;
let sendQueue = Promise.resolve();
let answerWaiter;
let conversation;
let usageSeconds = 0;
let connected = false;
let relayHeardAt = 0;
let hiddenAt = -1;
let everConnected = false;
let starting;
let screenLock;
let recorderFlush = Promise.resolve();
let puppetCatalog;
let puppetLoadTail = Promise.resolve();
let puppetEpoch = 0;
let puppetRequest;
let puppetLoading = false;
let puppetMotions;
let puppetActive;
let puppetScope;
let puppetRuntime;
let selectedImage;
let sharing = false;
let microphoneMuted = false;
let microphone;
let listening = false;
let spotter;
let wakeModelWaiter;
let listeningModel;
let inactivity;
let renewal;
let requestEnd;
let callQuiet = null;
let modelTurnOpen = false;
// Appended mid-turn, this model takes a reply into the turn it is speaking and never says it.
let undelegated = null;
const startSpotter = globalThis.__voiceStartSpotter ?? startWakeSpotter;
const speaker = globalThis.__voiceSpeaker ?? { learnVoice, prepareSpeaker, startSpeakerGate };
const turns = globalThis.__voiceTurn ?? { listenForTurns, prepareTurn };
const hold = new HandOffHold({
  handOff: (id) => handOff(id),
  log: (name, detail) => { if (name === 'released') recordSession('turn-hold-released', JSON.stringify(detail)); },
});
const replyWatch = new ReplyWatch({ record: (name, detail) => recordSession(name, JSON.stringify(detail)), limitMs: HUB_TURN_START_MS });
const VOICEPRINT = `${config.storageKey}.voiceprint`;
let learning;
const shareWaiters = new Map();
function applyTranscriptAction(action, timing) {
  const pose = puppetRuntime?.poseName ?? null;
  let outcome = action.kind === 'none' ? 'ignored' : puppetRuntime ? 'played' : 'refused';
  if (outcome === 'played' && action.kind === 'mood') puppetRuntime.mood(action.name);
  else if (outcome === 'played' && action.kind === 'gesture') {
    if (!puppetRuntime.gesture(action.name)) outcome = 'refused';
  }
  recordSession('transcript-action', JSON.stringify({ sentence: timing.sentence, action: `${action.kind}:${action.name}`, score: action.score, pose, outcome, playAtMinusNow: timing.playAtMinusNow }));
}
const actionDriver = new TranscriptActionDriver(applyTranscriptAction);
const hubWaiting = new Set();
const joined = new Map();
let lastHandOff;
let lastDraft;
const hubReplies = [];
let cuedDisplay = null;
let hubTurn = null;
let stageTrace;
const traces = new EventBatcher((spans) => sendFrame(`spans\n${JSON.stringify({ spans })}`));
const puppetChannel = new PuppetChannel(sendFrame, caches, () => token?.endpoint_id ?? '', config.transferTimeout);
const telemetryUploads = new AckUploader(sendBytes);
const telemetry = new EventBatcher((events) => { const id = crypto.randomUUID(); telemetryUploads.add(id, enc.encode(`telemetry\n${JSON.stringify({ batch_id: id, events })}`)); return telemetryUploads.idle(); });
const persistenceUploads = new AckUploader(sendBytes, { maximumBytes: 128 * 1024 * 1024, onOverflow: () => recordPageError(new Error('session upload queue is full')) });

function sessionId() { return conversation?.id ?? starting?.offerId ?? null; }
let webGpuAdapterFound = null;
webGpuAdapter().then((adapter) => { webGpuAdapterFound = Boolean(adapter); });
const microphoneUnavailable = new Map([
  ['NotAllowedError', { event: 'microphone-refused', error: new Error("microphone not allowed — enable it in this site's settings") }],
  ['NotFoundError', { event: 'microphone-missing', error: new Error('no microphone found') }],
]);
const isMicrophoneUnavailable = error => [...microphoneUnavailable.values()].some(reason => reason.error === error);
function recordPageError(error, id = sessionId()) { if (!isMicrophoneUnavailable(error)) telemetry.add(errorEvent(error, id, Date.now(), { userAgent: navigator.userAgent, webgpuAdapter: webGpuAdapterFound })); }
function recordSession(name, detail = '', id = sessionId()) { telemetry.add({ kind: 'session', session_id: id, name, detail: String(detail).slice(0, 2048), at: Date.now() }); }
window.addEventListener('error', (event) => recordPageError(event.error || Object.assign(new Error(event.message), { stack: `${event.filename || ''}:${event.lineno || 0}:${event.colno || 0}` })));
window.addEventListener('unhandledrejection', (event) => recordPageError(event.reason));

function setStatus(text = '', kind = '') { $('status').textContent = text; $('status').title = text; $('status').className = kind; }
function setCard(open) {
  $('controls').classList.toggle('open', open);
  $('card-toggle').setAttribute('aria-expanded', String(open));
}
const PANES_KEY = `${KEY}.panes`;
const PANE_SIZES = ['ledger-w', 'display-w', 'ledger-h', 'display-h'];
const stacked = matchMedia('(max-width: 720px) and (orientation: portrait)');
const grips = document.querySelectorAll('.grip');
const paneSizes = storedPaneSizes();
function storedPaneSizes() {
  try {
    return Object.fromEntries(Object.entries(JSON.parse(localStorage.getItem(PANES_KEY)) ?? {}).filter(([name, size]) => PANE_SIZES.includes(name) && Number.isFinite(size)));
  } catch { return {}; }
}
function applyPanes() {
  for (const name of PANE_SIZES) {
    if (name in paneSizes) document.documentElement.style.setProperty(`--${name}`, `${paneSizes[name]}px`);
    else document.documentElement.style.removeProperty(`--${name}`);
  }
  for (const grip of grips) grip.setAttribute('aria-orientation', stacked.matches ? 'horizontal' : 'vertical');
}
const paneKey = (grip) => `${grip.dataset.pane}-${stacked.matches ? 'h' : 'w'}`;
function paneSize(grip) {
  const pane = $(grip.dataset.pane);
  const full = pane.classList.contains('full');
  pane.classList.remove('full');
  const rect = pane.getBoundingClientRect();
  pane.classList.toggle('full', full);
  return stacked.matches ? rect.height : rect.width;
}
const growth = (grip) => stacked.matches || grip.dataset.pane === 'display' ? -1 : 1;
const FULL_PULL = 64;
let fullPane;
function setFull(pane) {
  fullPane = pane;
  for (const grip of grips) for (const element of [grip, $(grip.dataset.pane)]) element.classList.toggle('full', grip.dataset.pane === pane);
}
function syncFullHistory() {
  if (fullPane && !history.state?.full) history.pushState({ full: true }, '');
  else if (!fullPane && history.state?.full) {
    history.replaceState(null, '');
    history.back();
  }
}
function leaveFull() {
  setFull();
  syncFullHistory();
}
function sizePane(grip, size) {
  paneSizes[paneKey(grip)] = Math.round(size);
  applyPanes();
  setFull(size - paneSize(grip) > FULL_PULL ? grip.dataset.pane : undefined);
}
function savePanes(grip) {
  if (grip) {
    paneSizes[paneKey(grip)] = Math.round(paneSize(grip));
    applyPanes();
  }
  localStorage.setItem(PANES_KEY, JSON.stringify(paneSizes));
  syncFullHistory();
}
applyPanes();
if (history.state?.full) history.replaceState(null, '');
addEventListener('popstate', () => { setFull(); if (history.state?.full) history.replaceState(null, ''); });
stacked.addEventListener('change', applyPanes);
for (const grip of grips) {
  grip.addEventListener('pointerdown', (event) => {
    if (event.button !== 0) return;
    event.preventDefault();
    const axis = stacked.matches ? 'clientY' : 'clientX';
    const start = paneSize(grip), from = event[axis], sign = growth(grip);
    const drag = new AbortController();
    grip.setPointerCapture(event.pointerId);
    grip.classList.add('dragging');
    let moved = false;
    grip.addEventListener('pointermove', (step) => {
      if (step.pointerId !== event.pointerId || step[axis] === from) return;
      moved = true;
      sizePane(grip, start + sign * (step[axis] - from));
    }, { signal: drag.signal });
    grip.addEventListener('lostpointercapture', (end) => {
      if (end.pointerId !== event.pointerId) return;
      drag.abort();
      grip.classList.remove('dragging');
      if (moved) savePanes(grip);
    }, { signal: drag.signal });
  });
  grip.addEventListener('keydown', (event) => {
    const delta = { ArrowLeft: -24, ArrowUp: -24, ArrowRight: 24, ArrowDown: 24 }[event.key];
    if (!delta || (fullPane && fullPane !== grip.dataset.pane)) return;
    event.preventDefault();
    const step = growth(grip) * delta, before = paneSize(grip), pane = grip.dataset.pane;
    if (step < 0 && fullPane === pane) leaveFull();
    else sizePane(grip, before + step);
    savePanes(grip);
  });
  grip.addEventListener('dblclick', () => { delete paneSizes[paneKey(grip)]; leaveFull(); applyPanes(); savePanes(); });
}
function savedState(saved) {
  $('entry').classList.toggle('hidden', saved);
  $('saved').classList.toggle('hidden', !saved);
  $('conversation').classList.toggle('hidden', !saved);
  setCard(!saved);
  if (saved && !document.hidden) puppetRuntime?.start();
  else puppetRuntime?.pause();
  listening = saved;
  if (saved) setMicrophoneMuted(microphoneMuted);
  else stopListening();
  syncPuppetUi();
}
function syncPuppetUi() {
  const active = Boolean(conversation);
  const disabled = !listening && !active && !starting;
  $('puppet-prompt').classList.toggle('hidden', Boolean(puppetActive) || active || Boolean(starting));
  $('puppet').setAttribute('aria-disabled', String(disabled));
  $('puppet').setAttribute('aria-pressed', String(active));
  $('puppet').setAttribute('aria-label', active || starting ? 'stop conversation' : 'start conversation');
  syncScreenLock();
  keepPage();
}
function syncScreenLock() {
  const awake = Boolean(conversation || starting);
  if (!awake && screenLock) {
    const held = screenLock;
    screenLock = null;
    held.then((sentinel) => sentinel.release()).catch(() => {});
  }
  if (!awake || screenLock || document.visibilityState !== 'visible' || !navigator.wakeLock) return;
  const request = screenLock = navigator.wakeLock.request('screen');
  request.then((sentinel) => {
    if (screenLock !== request) return sentinel.release();
    sentinel.addEventListener('release', () => { if (screenLock === request) screenLock = null; });
  }, (error) => {
    if (screenLock === request) screenLock = null;
    recordSession('screen-lock', `refused: ${error.message}`);
  });
}
function setMicrophoneMuted(muted) {
  microphoneMuted = muted;
  if (muted) {
    microphone?.release();
    stopLearning();
  } else if (listening) acquireMicrophone().catch(recordPageError);
  $('mic-mute').disabled = !listening;
  $('mic-mute').textContent = microphoneMuted ? 'Unmute mic' : 'Mute mic';
  $('mic-mute').setAttribute('aria-pressed', String(microphoneMuted));
  globalThis.VoiceMute?.changed(microphoneMuted);
  syncSpotter();
}
function resetPuppetConnection(error = new Error('connection replaced'), clearAppearance = false) {
  puppetEpoch++;
  puppetRequest = Symbol('cancelled puppet request');
  puppetLoadTail = Promise.resolve();
  puppetLoading = false;
  puppetMotions = undefined;
  puppetCatalog = undefined;
  if (clearAppearance) {
    puppetActive = undefined;
    puppetScope = undefined;
    puppetRuntime?.clear();
    $('puppet-choice').replaceChildren();
    $('puppet-credit').textContent = '';
  }
  puppetChannel.fail(error);
  syncPuppetUi();
}
function decodeToken(raw) {
  let value = raw.trim().replace(/-/g, '+').replace(/_/g, '/');
  while (value.length % 4) value += '=';
  return JSON.parse(dec.decode(Uint8Array.from(atob(value), (char) => char.charCodeAt(0))));
}
function sendFrame(value) {
  return sendBytes(enc.encode(value));
}
function sendBytes(value) {
  const mine = generation;
  const next = sendQueue.then(() => mine === generation ? send_only(value) : Promise.reject(new Error('connection replaced')));
  sendQueue = next.catch(() => {});
  return next;
}
let logNodes = new WeakMap();
let following = true;
function updateFollowing() {
  following = $('log').scrollHeight - $('log').scrollTop - $('log').clientHeight <= 1;
}
$('log').addEventListener('scroll', updateFollowing);
function render(entries) {
  if (!entries.length) {
    $('log').replaceChildren();
    logNodes = new WeakMap();
    updateFollowing();
    return;
  }
  for (const entry of entries) {
    let record = logNodes.get(entry);
    if (!record) {
    const node = document.createElement('article');
    node.className = 'turn';
    const tag = document.createElement('div');
      const body = document.createElement('div');
    node.append(tag);
      node.append(body);
      $('log').append(node);
      record = { node, tag, body };
      logNodes.set(entry, record);
    }
    const name = entry.kind === 'heard' ? 'model heard' : entry.kind === 'spoken' ? entry.source : 'delegated';
    record.tag.className = `tag${name === 'model alone' ? ' alone' : ''}`;
    record.tag.textContent = name;
    const lines = entry.kind === 'heard' ? [['heard', entry.text]]
      : entry.kind === 'spoken' ? [['spoke', entry.text]]
      : [['sent to hub', entry.sent], ['context sent', JSON.stringify(entry.context)], ...(entry.timing === null && !entry.failed ? [['hub reply', 'waiting…']] : (entry.reply ? [['hub reply', entry.reply]] : [])), ['hub timing', entry.timing === null ? 'waiting…' : `${entry.timing} ms`]];
    record.body.replaceChildren(...lines.map(([key, value]) => {
      const line = document.createElement('div');
      line.className = 'line';
      const label = document.createElement('span');
      label.className = 'key';
      label.textContent = `${key}: `;
      line.append(label, document.createTextNode(value));
      return line;
    }));
  }
  if (following) $('log').scrollTop = $('log').scrollHeight;
  keepPage();
}
const restored = JSON.parse(sessionStorage.getItem(PAGE_KEY));
let trace = new ConversationTrace(render, restored?.trace);
if (restored?.awake) trace.slept(restored.at);
render(trace.entries);
try {
  puppetRuntime = new PuppetRuntime($('puppet'));
  puppetRuntime.onAnimation = (state) => recordSession('animation', JSON.stringify(state));
  puppetRuntime.pause();
} catch (error) {
  console.warn('puppet:', error);
  syncPuppetUi();
}
function keepPage() {
  const awake = Boolean(conversation || starting);
  if (document.visibilityState === 'hidden' && (awake || trace.entries.length)) sessionStorage.setItem(PAGE_KEY, JSON.stringify({ trace: trace.snapshot(), awake, at: Date.now() }));
  else sessionStorage.removeItem(PAGE_KEY);
}

// A hub reply rides the relay's bulk lane, its display as hub-chunk frames, so an answer can overtake it.
function joinHub(line, chunks) {
  const head = enc.encode(`hub\n${dec.decode(line)}${chunks.length ? '\n' : ''}`);
  const joined = new Uint8Array(chunks.reduce((total, chunk) => total + chunk.length, head.length));
  joined.set(head);
  chunks.reduce((offset, chunk) => { joined.set(chunk, offset); return offset + chunk.length; }, head.length);
  return joined;
}

async function listen(mine) {
  let chunks = [];
  try {
    for (;;) {
      const raw = await recv();
      if (mine !== generation) return;
      relayHeardAt = performance.now();
      if (await puppetChannel.receive(raw)) continue;
      const at = raw.indexOf(10);
      const verb = dec.decode(at < 0 ? raw : raw.subarray(0, at));
      if (verb === 'hub-chunk') {
        chunks.push(raw.slice(at + 1));
        continue;
      }
      if (verb === 'hub-end') {
        receiveHub(joinHub(raw.subarray(at + 1), chunks)).catch(recordPageError);
        chunks = [];
        continue;
      }
      const body = at < 0 ? '' : dec.decode(raw.subarray(at + 1));
      if (verb === 'hub') receiveHub(raw).catch(recordPageError);
      else if (verb === 'answer') {
        const answer = JSON.parse(body);
        if (isOfferFor(answerWaiter, answer)) answerWaiter.resolve(answer);
      }
      else if (verb === 'closed') liveClosed(JSON.parse(body));
      else if (verb === 'offer-error') {
        const failure = JSON.parse(body);
        if (isOfferFor(answerWaiter, failure)) answerWaiter.reject(new Error(failure.message));
      }
      else if (verb === 'wake-model') wakeModelWaiter?.resolve(JSON.parse(body));
      else if (verb === 'wake-model-none') wakeModelWaiter?.resolve(null);
      else if (verb === 'wake-model-error') wakeModelWaiter?.reject(new Error(JSON.parse(body).message));
      else if (verb === 'hub-error') {
        const failure = JSON.parse(body);
        hubFailed(failure.id, failure.message);
      }
      else if (verb === 'share-ok') receiveShare(JSON.parse(body));
      else if (verb === 'share-error') receiveShareError(JSON.parse(body));
      else if (verb === 'transcript-ack') {
        const result = JSON.parse(body);
        persistenceUploads.ack(`transcript:${result.session_id}:${result.seq}`);
      }
      else if (verb === 'audio-ack') {
        const result = JSON.parse(body);
        persistenceUploads.ack(`audio:${result.session_id}:${result.side}:${result.seq}`);
      }
      else if (verb === 'telemetry-ack') {
        const result = JSON.parse(body);
        telemetryUploads.ack(result.batch_id);
      }
      else if (verb === 'storage-error') {
        const result = JSON.parse(body);
        const key = result.kind === 'transcript' ? `transcript:${result.session_id}:${result.seq}`
          : result.kind === 'audio' ? `audio:${result.session_id}:${result.side}:${result.seq}` : null;
        if (result.kind === 'telemetry') telemetryUploads.fail(result.batch_id, result.retryable !== false);
        else if (key) {
          persistenceUploads.fail(key, result.retryable !== false);
          if (result.retryable === false) recordPageError(new Error(result.message));
        }
      }
      else if (verb === 'error') setStatus(body, 'err');
    }
  } catch (error) {
    if (mine !== generation) return;
    failShares(error);
    answerWaiter?.reject(error);
    answerWaiter = null;
    wakeModelWaiter?.reject(error);
    puppetChannel.fail(error);
    connected = false;
    audioDiagnostics()?.record('relay', { state: 'disconnected' });
    if (!conversation) setStatus('connection lost', 'err');
    // A hidden page is frozen by the OS (Android WebView), which kills the relay; that drop is the user leaving, not a fault.
    else if (hiddenAt > relayHeardAt) {
      recordSession('close-while-hidden', `connection lost ${Math.round((performance.now() - hiddenAt) / 1000)}s after hiding`);
      stopConversation('connection lost');
    }
    else callDropped('connection lost', 'connection lost');
  }
}
function appendUrl(parent, url, label = url) {
  const link = document.createElement('a');
  link.href = url; link.textContent = label; link.rel = 'noopener noreferrer'; link.target = '_blank';
  parent.append(link);
}
function appendMath(parent, source, display) {
  const node = document.createElement(display ? 'div' : 'span');
  node.className = display ? 'math-block' : 'math';
  node.textContent = source;
  parent.append(node);
  renderMath(node, source, display).catch(recordPageError);
}
function appendInline(parent, text) {
  const pattern = /(\[([^\]]+)\]\((https?:\/\/[^\s)]+)\)|\*\*([^*]+)\*\*|\*([^*]+)\*|`([^`]+)`|\$\$([^$]+?)\$\$|\$(\S(?:[^$\n]*?\S)?)\$(?!\d)|https?:\/\/[^\s<>]*[^\s<>.,;:!?'")\]])/g;
  let offset = 0;
  for (const match of text.matchAll(pattern)) {
    parent.append(document.createTextNode(text.slice(offset, match.index)));
    offset = match.index + match[0].length;
    if (match[7] !== undefined || match[8] !== undefined) { appendMath(parent, match[7] ?? match[8], match[7] !== undefined); continue; }
    if (!match[2] && !match[4] && !match[5] && !match[6]) { appendUrl(parent, match[0]); continue; }
    if (match[2]) { appendUrl(parent, match[3], match[2]); continue; }
    const node = document.createElement(match[4] ? 'strong' : match[5] ? 'em' : 'code');
    node.textContent = match[4] || match[5] || match[6];
    parent.append(node);
  }
  parent.append(document.createTextNode(text.slice(offset)));
}
const FENCES = { mermaid: (node, source) => renderMermaid(node, source), chart: (node, source, kind) => renderChart(node, source, kind) };
function appendFence(parent, info, source) {
  const [kind, argument] = info.split(/\s+/);
  const renderer = Object.hasOwn(FENCES, kind) ? FENCES[kind] : null;
  const node = document.createElement(renderer ? 'div' : 'pre');
  const content = document.createElement('code');
  content.textContent = source;
  node.append(content);
  parent.append(node);
  if (!renderer) return;
  node.className = kind;
  renderer(node, source, argument).catch((error) => { node.replaceChildren(content); recordPageError(error); });
}
function appendMarkdown(parent, markdown) {
  const lines = markdown.split('\n');
  for (let index = 0; index < lines.length;) {
    const line = lines[index];
    if (!line.trim()) { index++; continue; }
    const fence = line.startsWith('```') ? '```' : line.trim() === '$$' ? '$$' : null;
    if (fence) {
      const body = [];
      for (index++; index < lines.length && lines[index].trim() !== fence && !(fence === '```' && lines[index].startsWith(fence)); index++) body.push(lines[index]);
      index += index < lines.length ? 1 : 0;
      if (fence === '$$') appendMath(parent, body.join('\n'), true);
      else appendFence(parent, line.slice(3).trim(), body.join('\n'));
      continue;
    }
    if (line.startsWith('|') && /^\|?\s*:?-+:?\s*(\|\s*:?-+:?\s*)*\|?$/.test(lines[index + 1] ?? '')) {
      const table = document.createElement('table');
      const head = document.createElement('thead');
      const body = document.createElement('tbody');
      while (index < lines.length && lines[index].startsWith('|')) {
        const header = !head.childNodes.length;
        const row = document.createElement('tr');
        const source = lines[index].slice(1).trimEnd().replace(/\|$/, '') + '|';
        for (const match of source.matchAll(/((?:`[^`]+`|[^|])*)\|/g)) { const cell = document.createElement(header ? 'th' : 'td'); appendInline(cell, match[1].trim()); row.append(cell); }
        (header ? head : body).append(row); index += header ? 2 : 1;
      }
      table.append(head, body); parent.append(table); continue;
    }
    if (/^[-*] /.test(line)) {
      const list = document.createElement('ul');
      while (index < lines.length && /^[-*] /.test(lines[index])) { const entry = document.createElement('li'); appendInline(entry, lines[index].slice(2)); list.append(entry); index++; }
      parent.append(list); continue;
    }
    const heading = /^(#{1,6})\s+(.+)$/.exec(line);
    const block = document.createElement(heading ? `h${Math.min(heading[1].length + 2, 6)}` : 'p');
    appendInline(block, heading ? heading[2] : line); parent.append(block); index++;
  }
}
function showDisplay(payload, bytes) {
  if (!payload || typeof payload !== 'object') return;
  const item = document.createElement('article');
  item.className = 'display-item';
  if (typeof payload.markdown === 'string') appendMarkdown(item, payload.markdown);
  if (typeof payload.link === 'string' && /^https?:\/\//i.test(payload.link)) appendUrl(item, payload.link);
  if (['image/png', 'image/jpeg', 'image/gif', 'image/webp'].includes(payload.image?.mime) && bytes?.length && bytes.length <= 8 * 1024 * 1024) {
    const url = URL.createObjectURL(new Blob([bytes], { type: payload.image.mime }));
    const image = document.createElement('img');
    image.src = url; image.alt = typeof payload.markdown === 'string' ? payload.markdown.slice(0, 160) : 'Hub image';
    image.addEventListener('click', () => { if (fullPane !== 'display') { setFull('display'); syncFullHistory(); } });
    item.append(image);
    item.imageUrl = url;
  }
  if (!item.childNodes.length) return;
  $('display-items').prepend(item);
  while ($('display-items').childNodes.length > 20) { const removed = $('display-items').lastChild; if (removed.imageUrl) URL.revokeObjectURL(removed.imageUrl); for (const renderer of removed.querySelectorAll('.chart')) disposeRenderer(renderer); removed.remove(); }
}
function receiveShare(result) {
  const waiter = shareWaiters.get(result.id);
  if (!waiter) return;
  shareWaiters.delete(result.id);
  trace.shared(result.id, waiter.text || 'image');
  waiter.resolve(result);
}
function failShares(error) {
  for (const waiter of shareWaiters.values()) waiter.reject(error);
  shareWaiters.clear();
}
function receiveShareError(result) {
  trace.failed(result.id, result.message);
  const waiter = shareWaiters.get(result.id);
  if (waiter) {
    shareWaiters.delete(result.id);
    waiter.reject(new Error(result.message));
  } else setStatus(result.message, 'err');
}
function chooseImage(file) {
  if (sharing) throw new Error('send in progress');
  if (!file) {
    selectedImage = undefined;
    $('share-image').textContent = 'No image selected';
    $('share-remove').classList.add('hidden');
    return;
  }
  if (!['image/png', 'image/jpeg', 'image/gif', 'image/webp'].includes(file.type)) throw new Error('choose a PNG, JPEG, GIF, or WebP image');
  if (file.size > 8 * 1024 * 1024) throw new Error('image is too large');
  selectedImage = file;
  $('share-remove').classList.remove('hidden');
  $('share-image').textContent = `${file.name || 'pasted image'} · ${(file.size / 1024).toFixed(0)} KB`;
}
async function submitShare() {
  const id = crypto.randomUUID();
  const image = selectedImage ? new Uint8Array(await selectedImage.arrayBuffer()) : new Uint8Array();
  const frame = shareFrame({ id, text: $('share-text').value, mime: selectedImage?.type, image });
  $('share-send').disabled = true;
  $('share-remove').disabled = true;
  $('share-text').disabled = true;
  $('share-file').disabled = true;
  sharing = true;
  setStatus('sending…');
  try {
    const accepted = new Promise((resolve, reject) => {
      const timer = setTimeout(() => { shareWaiters.delete(id); reject(new Error('send timed out')); }, 15000);
      shareWaiters.set(id, { text: $('share-text').value, resolve: (value) => { clearTimeout(timer); resolve(value); }, reject: (error) => { clearTimeout(timer); reject(error); } });
    });
    sendBytes(frame).catch((error) => shareWaiters.get(id)?.reject(error));
    const result = await accepted;
    $('share-text').value = '';
    $('share-file').value = '';
    sharing = false;
    chooseImage();
    tell(conversation?.audioOwner, 'commentary', result.summary);
    setStatus('sent', 'ok');
  } finally {
    sharing = false;
    $('share-send').disabled = false;
    $('share-remove').disabled = false;
    $('share-text').disabled = false;
    $('share-file').disabled = false;
  }
}
async function dial() {
  const reconnecting = everConnected;
  connected = false;
  audioDiagnostics()?.record('relay', { state: 'connecting' });
  resetPuppetConnection(new Error('connection replaced'), Boolean(puppetScope && puppetScope !== token.endpoint_id));
  const mine = ++generation;
  try {
    await connect(token.relay_url ? `${token.endpoint_id}@${token.relay_url}` : token.endpoint_id, ALPN);
  } catch (error) {
    audioDiagnostics()?.record('relay', { state: 'transport-failed' });
    throw new Error(`relay transport failed: ${error.message}`);
  }
  let reply;
  try {
    await sendFrame(JSON.stringify({ auth: token.secret }));
    reply = JSON.parse(dec.decode(await recv()));
  } catch (error) {
    audioDiagnostics()?.record('relay', { state: 'authentication-transport-failed' });
    throw new Error(`authentication transport failed: ${error.message}`);
  }
  if (!reply.ok) {
    audioDiagnostics()?.record('relay', { state: 'rejected' });
    throw new Error('token rejected');
  }
  if (config.relayTag) await sendFrame(`route\n${JSON.stringify({ tag: config.relayTag })}`);
  connected = true;
  audioDiagnostics()?.record('relay', { state: 'connected' });
  everConnected = true;
  listener = listen(generation);
  wakeModel().then((model) => {
    if (mine !== generation) return;
    listeningModel = model;
    syncSpotter();
  }).catch(recordPageError);
  syncSpotter();
  if (reconnecting) recordSession('reconnect');
}
function waitForAnswer(id) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      answerWaiter = null;
      reject(new Error('SDP exchange timed out'));
    }, 30000);
    answerWaiter = {
      id,
      resolve: (value) => { clearTimeout(timer); resolve(value); },
      reject: (error) => { clearTimeout(timer); reject(error); },
    };
  });
}
function waitIce(pc, attempt) {
  if (pc.iceGatheringState === 'complete') return Promise.resolve();
  return new Promise((resolve) => {
    const finish = () => {
      pc.removeEventListener('icegatheringstatechange', onChange);
      attempt.cancelIce = null;
      resolve();
    };
    const onChange = () => { if (pc.iceGatheringState === 'complete') finish(); };
    attempt.cancelIce = finish;
    pc.addEventListener('icegatheringstatechange', onChange);
  });
}
const MICROPHONE_PAUSED = 'tap to let me hear you';
let microphonePaused = false;
function acquireMicrophone() {
  microphone ??= new Microphone({ track: track => audioDiagnostics()?.track(track), ended: microphoneEnded, state: microphoneState });
  const current = microphone;
  return current.open(() => !microphoneMuted).then(stream => {
    if (microphone !== current) throw new Error('microphone released while opening');
    if ([...microphoneUnavailable.values()].some(reason => reason.error.message === $('status').textContent)) setStatus();
    return stream;
  }, error => {
    const unavailable = microphoneUnavailable.get(error?.name);
    if (!unavailable) throw error;
    recordSession(unavailable.event, error.message);
    setStatus(unavailable.error.message, 'err');
    throw unavailable.error;
  });
}
function microphoneState(state) {
  const paused = state !== 'running' && state !== 'closed';
  if (paused) setStatus(MICROPHONE_PAUSED, 'err');
  else if ($('status').textContent === MICROPHONE_PAUSED) setStatus();
  if (paused === microphonePaused) return;
  microphonePaused = paused;
  recordSession('microphone-audio', state);
}
function microphoneEnded(stream) {
  if (microphone?.output.stream !== stream) return;
  microphone?.close();
  microphone = undefined;
  recordSession('microphone-ended');
  stopLearning('voice learning stopped: microphone lost', 'err');
  closeSpotter();
  if (conversation?.audioOwner.stream === stream) stopConversation('microphone lost');
  else if (starting?.stream === stream) cancelStarting('microphone lost');
  syncSpotter();
}
function wakeable() {
  return listening && !microphoneMuted && !conversation && !starting && !learning;
}
function storedVoice() {
  try {
    const { model, print, off = false } = JSON.parse(localStorage.getItem(VOICEPRINT));
    return model === MODEL.sha256 ? { print: Float32Array.from(print), off } : null;
  } catch {
    return null;
  }
}
function activeVoiceprint() {
  const voice = storedVoice();
  return voice && !voice.off ? voice.print : null;
}
function prepareVoice() {
  try { if (activeVoiceprint()) speaker.prepareSpeaker(); } catch (error) { recordPageError(error); }
}
function syncVoiceprint() {
  const voice = storedVoice();
  $('voice-print').textContent = learning ? `Stop learning (${Math.round(learning.progress * 100)}%)` : voice ? 'Forget my voice' : 'Learn my voice';
  $('voice-filter').classList.toggle('hidden', !voice);
  $('voice-filter').textContent = voice?.off ? 'Voice ID off' : 'Voice ID on';
  $('voice-filter').setAttribute('aria-pressed', String(!voice?.off));
}
function toggleVoiceFilter() {
  const voice = storedVoice();
  if (!voice) return;
  localStorage.setItem(VOICEPRINT, JSON.stringify({ model: MODEL.sha256, print: [...voice.print], off: !voice.off }));
  prepareVoice();
  syncVoiceprint();
  const attempt = refilter();
  setStatus(attempt?.notice || (voice.off ? 'voice ID on: other voices are filtered out' : 'voice ID off: conversations hear everyone'), attempt?.notice ? 'err' : 'ok');
}
function refilter() {
  const attempt = conversation?.audioOwner ?? starting;
  if (attempt?.stream) applyVoiceFilter(attempt).catch(recordPageError);
  return attempt;
}
async function toggleVoiceprint() {
  if (learning) return stopLearning('voice learning stopped');
  if (storedVoice()) {
    localStorage.removeItem(VOICEPRINT);
    syncVoiceprint();
    refilter();
    return setStatus('voice forgotten: conversations hear everyone', 'ok');
  }
  if (conversation || starting) return setStatus('learn your voice between conversations', 'err');
  if (microphoneMuted) return setStatus('unmute the microphone to learn your voice', 'err');
  const current = learning = { progress: 0 };
  syncSpotter();
  syncVoiceprint();
  setStatus('learning your voice: talk normally for about ten seconds');
  try {
    const gate = await speaker.learnVoice(await acquireMicrophone(), (event) => learned(current, event));
    if (learning === current) current.gate = gate;
    else gate.close();
  } catch (error) {
    if (learning === current) learned(current, { error: error.message });
  }
}
function learned(current, { progress, voiceprint, error }) {
  if (learning !== current) return;
  if (error) {
    recordPageError(new Error(error));
    return stopLearning(`could not learn your voice: ${error.split('\n')[0]}`, 'err');
  }
  if (progress) {
    current.progress = progress;
    syncVoiceprint();
  }
  if (!voiceprint) return;
  localStorage.setItem(VOICEPRINT, JSON.stringify({ model: MODEL.sha256, print: [...voiceprint] }));
  stopLearning('voice learned: other voices are filtered out', 'ok');
}
function stopLearning(message = '', kind = '') {
  const current = learning;
  learning = undefined;
  current?.gate?.close();
  syncVoiceprint();
  syncSpotter();
  if (current && message) setStatus(message, kind);
}
async function applyVoiceFilter(attempt) {
  const voiceprint = attempt.notice || attempt.released ? null : activeVoiceprint();
  if (!voiceprint) {
    attempt.gate?.close();
    attempt.gate = null;
  } else if (!attempt.gate) {
    let gate;
    try {
      gate = await speaker.startSpeakerGate(attempt.stream, voiceprint, (event) => {
        if (event.error) speakerFilterFailed(attempt, new Error(event.error));
        else if ('score' in event) recordSession('speaker-score', JSON.stringify(event), attempt.offerId ?? null);
      });
    } catch (error) {
      if (!attempt.gate && activeVoiceprint()) speakerFilterFailed(attempt, error);
      return;
    }
    if (attempt.gate || attempt.cancelled || attempt.released || attempt.notice || !activeVoiceprint()) return gate.close();
    attempt.gate = gate;
  }
  if (!attempt.released) await attempt.sender?.replaceTrack((attempt.gate?.stream ?? attempt.stream).getAudioTracks()[0]);
  tapTurns(attempt);
}
function turnHeard({ ended, speechEnd, onset, error }) {
  if (error) {
    hold.ended(false);
    return recordPageError(new Error(error));
  }
  if (onset !== undefined) return conversation?.audioOwner?.playback?.pause(onset);
  recordSession('turn-ended', JSON.stringify({ ended }));
  hold.ended(ended, speechEnd);
}
function tapTurns(attempt) {
  const heard = attempt.released ? null : attempt.gate?.stream ?? attempt.stream;
  if (attempt.turnStream === heard) return;
  attempt.turnStream = heard;
  const previous = attempt.turnTap;
  attempt.turnTap = heard && turns.listenForTurns(heard, turnHeard).catch((error) => { hold.ended(false); recordPageError(error, attempt.offerId ?? null); return null; });
  previous?.then((tap) => tap?.close()).catch(recordPageError);
}
function speakerFilterFailed(attempt, error) {
  if (attempt.cancelled || attempt.released || attempt.notice) return;
  recordPageError(error, attempt.offerId ?? null);
  attempt.notice = `speaker filter off, hearing everyone: ${error.message.split('\n')[0]}`;
  setStatus(attempt.notice, 'err');
  applyVoiceFilter(attempt).catch(recordPageError);
}
async function wakeModel() {
  const model = await new Promise((resolve, reject) => {
    wakeModelWaiter = { resolve, reject };
    sendFrame('wake-model').catch(reject);
  });
  if (!model) throw new Error('the backend has no wake model');
  loadHead(model);
  if (model.phrase !== WAKE_PHRASE) throw new Error(`the backend wake model listens for another phrase: ${model.phrase}`);
  return model;
}
function syncSpotter() {
  if (!wakeable()) return closeSpotter();
  if (spotter || !listeningModel) return;
  const current = spotter = Promise.all([acquireMicrophone(), listeningModel]).then(([stream, model]) => spotter === current && wakeable() ? startSpotter(stream, heard, model) : null);
  current.catch((error) => {
    if (spotter === current) spotter = undefined;
    recordPageError(error);
  });
}
function closeSpotter() {
  spotter?.then((running) => running?.close()).catch(() => {});
  spotter = undefined;
}
function stopListening() {
  stopLearning();
  listening = false;
  listeningModel = undefined;
  syncSpotter();
  microphone?.close();
  microphone = undefined;
  setMicrophoneMuted(false);
}
function heard({ wake, miss, error }) {
  if (error) {
    recordPageError(new Error(error));
    closeSpotter();
    return;
  }
  if (!wakeable()) return;
  if (wake) {
    recordSession('wake', wake.toFixed(3));
    toggleConversation();
  } else if (miss) recordSession('wake-miss', miss.toFixed(3));
}
function stayAwake() {
  clearTimeout(inactivity);
  if (!conversation) return;
  inactivity = setTimeout(() => {
    recordSession('sleep', 'inactivity');
    stopConversation();
  }, INACTIVITY_MS);
  clearTimeout(renewal);
  renewal = setTimeout(renew, RENEW_QUIET_MS);
}
function renewable(current) {
  return conversation === current && !starting && !callQuiet && !current.sleeping && !current.replyUnspoken && !undelegated && !current.settling && !current.pendingStanding && !hubTurn && !hubReplies.length && !hubWaiting.size && !hold.held;
}
async function renew() {
  const current = conversation;
  const scheduled = renewal;
  if (!current || !(trace.overWindow() || usageSeconds >= RENEW_AUDIO_S) || !renewable(current)) return;
  await current.audioOwner.playback.quiet(HUB_TURN_QUIET_MS);
  if (renewal !== scheduled || !renewable(current)) return;
  recordSession('renew', String(trace.sessionTurns()), current.id);
  current.renewing = true;
  try { await startConversation(false, current); }
  catch (error) {
    if (conversation === current) callDropped(`renewal failed: ${error.message}`);
  }
}
function openMicrophone(attempt) {
  let rejectCancellation;
  const cancelled = new Promise((_, reject) => { rejectCancellation = reject; });
  attempt.cancelMic = () => rejectCancellation(new Error('conversation start cancelled'));
  return Promise.race([acquireMicrophone(), cancelled]).finally(() => { attempt.cancelMic = null; });
}
function recordAudio(stream, side, id) {
  if (!globalThis.MediaRecorder?.isTypeSupported?.('audio/webm;codecs=opus')) {
    recordPageError(new Error('Opus/WebM recording is unavailable'));
    return null;
  }
  let recorder;
  try {
    recorder = new MediaRecorder(stream, { mimeType: 'audio/webm;codecs=opus', audioBitsPerSecond: 32000 });
  } catch (error) {
    recordPageError(error);
    return null;
  }
  const chunks = new AudioChunker(id, side, persistenceUploads, {
    onCap: () => {
      if (recorder.state !== 'inactive') recorder.stop();
      recordPageError(new Error(`${side} audio recording reached its size cap`));
    },
    onError: recordPageError,
  });
  recorder.addEventListener('dataavailable', (event) => {
    chunks.add(event.data).then((stored) => {
      if (stored === false && recorder.state !== 'inactive') recorder.stop();
    });
  });
  recorder.addEventListener('error', (event) => recordPageError(event.error || new Error(`${side} audio recording failed`)));
  recorder.voiceChunks = chunks;
  try {
    recorder.start(2000);
  } catch (error) {
    recordPageError(error);
    return null;
  }
  return recorder;
}
function startRecorders(attempt, id) {
  attempt.recorders ??= [];
  if (!attempt.recorders.some((item) => item.side === 'mic')) attempt.recorders.push({ side: 'mic', recorder: recordAudio(attempt.stream, 'mic', id) });
  if (attempt.outputStream && !attempt.recorders.some((item) => item.side === 'model')) attempt.recorders.push({ side: 'model', recorder: recordAudio(attempt.outputStream, 'model', id) });
}
async function stopRecorders(attempt) {
  await Promise.all((attempt?.recorders ?? []).map(async (item) => {
    if (!item.recorder) return;
    if (item.recorder.state !== 'inactive') {
      const stopped = new Promise((resolve) => item.recorder.addEventListener('stop', resolve, { once: true }));
      item.recorder.stop();
      await stopped;
    }
    await item.recorder.voiceChunks?.tail;
  }));
}
function waitData(channel, predicate, timeout, attempt) {
  return new Promise((resolve, reject) => {
    let settled = false;
    const finish = (action, value) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      channel.removeEventListener('message', onMessage);
      attempt.cancelData = null;
      action(value);
    };
    const timer = setTimeout(() => finish(reject, new Error('Live session timed out')), timeout);
    const onMessage = (message) => {
      let event;
      try { event = JSON.parse(message.data); } catch { return; }
      if (!predicate(event)) return;
      finish(resolve, event);
    };
    attempt.cancelData = () => finish(reject, new Error('conversation start cancelled'));
    channel.addEventListener('message', onMessage);
  });
}
function onLiveEvent(message, source) {
  if (source !== conversation?.channel && source !== starting?.channel) return;
  let event;
  try { event = JSON.parse(message.data); } catch { return; }
  if (['session.started', 'delegation.created'].includes(event.type)) {
    recordSession(`live-config-${event.type.replaceAll('.', '-')}`, JSON.stringify(modelToolFields(event)));
  }
  if (event.type === 'error') {
    recordPageError(new Error(event.error?.message ?? 'Live protocol error'));
    stopConversation('Live protocol error');
    return;
  }
  const owner = source === starting?.channel ? starting : conversation?.audioOwner;
  if (event.type === 'session.started') modelTurnOpen = false;
  if (event.turn?.role === 'assistant' && ['turn.created', 'turn.done'].includes(event.type)) {
    modelTurnOpen = event.type === 'turn.created';
    if (modelTurnOpen) {
      owner?.playback?.turnStarted();
      if (callQuiet) callQuiet.turnText = '';
    }
    if (!modelTurnOpen && callQuiet?.ending) endCallQuiet(callQuiet.ending);
    if (!modelTurnOpen) {
      if (!hold.held && !conversation?.sleeping && trace.spendClosing()) clearTimeout(requestEnd);
      nudgeReply();
      hubTurn?.turnDone();
    }
  }
  if (event.type === 'delegation.created') delegate(event.item?.id, owner);
  else if (event.type === 'input_transcript.added') {
    const delta = event.item?.text ?? '';
    const cutAt = owner?.playback?.pausedAt ?? speakerMs();
    owner?.playback?.interrupt();
    if (hubTurn?.started) interruptHubReplies('barge-in', cutAt);
    recordSession('input_utterance', delta);
    stageTrace?.inputTranscript();
    stayAwake();
    trace.heard(delta, Date.now(), event.start_ms);
    clearTimeout(requestEnd);
    // A request already held goes at once; otherwise the model has three seconds to delegate it under its own id.
    if (trace.endsRequest() && !conversation?.sleeping) requestEnd = setTimeout(() => handOff(hold.take() ?? `turn_${crypto.randomUUID()}`), hold.held ? 0 : UNANSWERED_MS);
    conversation?.transcript?.add('user', delta);
    if (!conversation?.sleeping) sendDraft();
    if (/[\p{L}\p{N}]/u.test(delta)) {
      replyWatch.missed('user spoke');
      if (undelegated) undelegated.prompted = false;
      hold.heard();
      if (conversation?.sleeping) endCallQuiet('user spoke');
      else relayTurn(owner);
    }
  }
  else if (event.type === 'output_transcript.added') presentTranscript({ delta: event.item?.text ?? '', start_ms: event.start_ms, end_ms: event.end_ms });
  else if (event.type === 'session.usage.updated') {
    usageSeconds = Number(event.usage?.audio_duration_ms ?? usageSeconds * 1000) / 1000;
    const limit = usageLimit(event);
    if (limit && owner && !owner.limitReported) {
      owner.limitReported = true;
      recordPageError(new Error(`Live usage limit: ${JSON.stringify(limit)}`));
      sendFrame(`usage-limit\n${JSON.stringify(limit)}`).catch(recordPageError);
    }
  }
}
// Only a page still running reports a dropped call, so one that navigated away raises nothing.
function callDropped(reason, status = 'Session ended — tap to continue') {
  recordPageError(new Error(`Live session closed: ${reason}`));
  stopConversation(status);
}
function liveClosed(payload) {
  if (isOfferFor(conversation, payload)) callDropped(payload.reason);
  else if (isOfferFor(starting, payload)) {
    recordPageError(new Error(`Live session closed before it opened: ${payload.reason}`));
    cancelStarting();
  }
}
// The page relays every user turn but a pleasantry, a closing or a stray sound, held until the speech finishes its thought: this model answers a turn meant for the hub with a question or advice of its own, whatever it is told. Unless the hub owes a reply, which the model fills the wait for or speaks, none of the model's speech is played meanwhile, until the model delegates the turn itself, or, after a request closed with the hand-off phrase or a near sound of it (which this model hears as an order to go quiet, and says so), until the hub's reply reaches it and the model's turn then in progress ends.
function relayTurn(owner) {
  const request = trace.beforeNameCall();
  if (request !== null && (request || hold.held || hubWaiting.size)) return quietAfter(owner, 'call');
  // A closing arrives in pieces, so it is judged on everything said since the last hand-off; it drops a hand-off only the page holds.
  if (closes(trace.pending().sent)) {
    if (hold.held && !owner?.delegations.has(hold.held.id)) hold.clear();
    return endCallQuiet('user spoke');
  }
  // A turn joining a held hand-off needs no words of its own; while the hub owes a reply, one word is a turn.
  if (!forHub(trace.newestTurn(), hold.held ? 0 : hubWaiting.size ? 1 : undefined)) return endCallQuiet('user spoke');
  hold.due(`turn_${crypto.randomUUID()}`, false);
  if (hubTurn || hubWaiting.size) endCallQuiet('user spoke');
  else if (!owner?.delegations.has(hold.held?.id)) quietAfter(owner, 'turn');
}
function quietAfter(owner, kind) {
  if (callQuiet) return Object.assign(callQuiet, { kind: callQuiet.kind === 'call' ? 'call' : kind, ending: null });
  if (!owner?.playback) return;
  const quiet = callQuiet = { owner, kind, unheard: 0, turnText: '', ending: null };
  quiet.timer = setTimeout(() => { if (callQuiet === quiet && !hold.held && !hubWaiting.size && !trace.endsRequest()) endCallQuiet('no request'); }, UNANSWERED_MS);
  owner.playback.silence(true);
  recordSession('hand-off-quiet', JSON.stringify({ on: true }));
}
function releaseCallQuiet(reason) {
  if (callQuiet && modelTurnOpen) callQuiet.ending = reason;
  else endCallQuiet(reason);
}
function endCallQuiet(reason) {
  if (!callQuiet) return;
  const { owner, unheard, timer } = callQuiet;
  callQuiet = null;
  clearTimeout(timer);
  if (reason === 'sign-off') owner.playback?.replay();
  else owner.playback?.silence(false);
  recordSession('hand-off-quiet', JSON.stringify({ on: false, reason, unheard_chars: unheard }));
}
function presentTranscript(event) {
    stayAwake();
    const delta = event.delta ?? '';
    const said = (conversation?.said ?? '') + delta;
    if (conversation) conversation.said = said.slice(-4 * SIGN_OFF.length);
    const signedOff = includesPhrase(said, SIGN_OFF);
    conversation?.transcript?.add('model', delta);
    const heldWords = signedOff && callQuiet ? callQuiet.turnText : null;
    if (heldWords !== null) endCallQuiet('sign-off');
    if (callQuiet) {
      callQuiet.unheard += [...delta].length;
      callQuiet.turnText += delta;
      return;
    }
    const played = heldWords === null ? event : { delta: heldWords + delta, end_ms: event.end_ms };
    const text = played.delta;
    showCuedDisplay();
    // Speech while a reply waits for the model's turn to end is not speech of that reply.
    if (undelegated?.id !== hubTurn?.id) hubTurn?.spoke({ text, start_ms: played.start_ms, end_ms: played.end_ms });
    replyWatch.spoke();
    const audioNow = speakerMs();
    const delay = Math.max(0, (played.start_ms ?? audioNow) - audioNow);
    stageTrace?.outputTranscript(delay);
    const playAt = performance.now() + delay;
    actionDriver.push(text, playAt);
    trace.spoke(text, played.start_ms, played.end_ms);
    puppetRuntime?.speak(text, playAt);
    if (conversation) conversation.replyUnspoken = false;
    if (conversation?.pendingStanding && !conversation.settling) {
      const current = conversation;
      current.settling = true;
      current.audioOwner.playback.quiet(HUB_TURN_QUIET_MS).then(() => { current.settling = false; applyStanding(); });
    }
    if (signedOff) fallAsleep();
}
function nudgeReply() {
  const reply = undelegated;
  const owner = conversation?.audioOwner;
  undelegated = null;
  if (!reply || !owner) return;
  replyWatch.handed(reply.id);
  reply.parts.forEach((content) => tell(owner, 'speakable', content));
  if (reply.prompted) tell(owner, 'developer', [UNDELEGATED_REPLY, ...reply.parts].join('\n'));
}
function tell(owner, channel, content, delegationItemId = null) {
  if (owner?.channel?.readyState === 'open') owner.channel.send(JSON.stringify(contextEvent(channel, content, delegationItemId)));
}
// Only the hand-off makes the words a request; a draft lets the server start the reads it will need.
function sendDraft() {
  const text = trace.pending().sent;
  if (!text || text === lastDraft) return;
  lastDraft = text;
  sendFrame(`draft\n${JSON.stringify({ text })}`).catch(recordPageError);
}
function delegate(id, owner) {
  if (!owner || typeof id !== 'string') return;
  owner.delegations.add(id);
  if (callQuiet?.kind === 'turn') endCallQuiet('delegated');
  if (trace.endsRequest()) handOff(id);
  else hold.due(id, true);
}
function handOff(id) {
  hold.clear();
  lastDraft = undefined;
  clearTimeout(requestEnd);
  if (!trace.pending().sent && lastHandOff !== undefined) {
    if ([starting, conversation?.audioOwner].some((owner) => owner?.delegations.has(id))) joined.set(lastHandOff, id);
    return recordSession('delegation-joined', JSON.stringify({ id, joined: lastHandOff, answered: !hubWaiting.has(lastHandOff) }));
  }
  const turn = trace.delegated(id);
  hubWaiting.add(id);
  puppetRuntime?.waiting(true);
  const traceparent = stageTrace?.delegationCreated(id);
  if (!turn.sent) return hubFailed(id, 'no transcript before the delegation');
  lastHandOff = id;
  sendFrame(`delegate\n${JSON.stringify({ id, text: turn.sent, context: turn.context, duration_ms: turn.duration_ms, traceparent })}`).catch((error) => hubFailed(id, error.message));
}
function hubFailed(id, message) {
  if (!hubWaiting.has(id)) return;
  finishHubWait(id);
  trace.failed(id, message);
  stageTrace?.hubReplied(id, String(message).slice(0, 256) || 'failed');
  const voiced = joined.get(id) ?? id;
  const owner = starting?.delegations.has(voiced) ? starting : conversation?.audioOwner;
  releaseCallQuiet('hub failed');
  tell(owner, 'speakable', 'The hub request failed.', owner?.delegations.has(voiced) ? voiced : null);
}
function fallAsleep() {
  const current = conversation;
  if (!current || current.sleeping) return;
  current.sleeping = true;
  hold.clear();
  undelegated = null;
  recordSession('sleep', 'sign-off');
  current.audioOwner.playback.quiet().then(() => { if (conversation === current) stopConversation(); });
}
function finishHubWait(id) {
  hubWaiting.delete(id);
  if (!hubWaiting.size) puppetRuntime?.waiting(false);
}
async function receiveHub(raw) {
  const start = 'hub\n'.length;
  let boundary = start;
  while (boundary < raw.length && raw[boundary] !== 10) boundary++;
  const result = JSON.parse(dec.decode(raw.slice(start, boundary)));
  const reply = { result, image: boundary < raw.length ? raw.slice(boundary + 1) : null };
  const unspoken = result.commentary.length && (!conversation || conversation.sleeping) ? 'Live is asleep' : undefined;
  // Acknowledged before it is played, so the broker knows the reply before any report of what was heard of it.
  const acknowledged = sendFrame(`hub-ack\n${JSON.stringify({ id: result.id, stamp: result.stamp, unspoken })}`);
  if (result.first && hubTurn && !result.instructions.length && !conversation?.pendingStanding) presentHubReply(reply);
  else {
    hubReplies.push(reply);
    playHubReplies().catch(recordPageError);
  }
  if (result.instructions.length) standBy(result.instructions);
  await acknowledged;
}
function showCuedDisplay() {
  const show = cuedDisplay;
  cuedDisplay = null;
  show?.();
}
function presentHubReply({ result, image }) {
  const current = conversation;
  const spoken = result.commentary.length && current && !current.sleeping;
  if (result.display) {
    const show = () => showDisplay(result.display, image);
    if (spoken) cuedDisplay = show;
    else show();
  }
  if (!result.commentary.length && !result.instructions.length) return null;
  finishHubWait(result.id);
  releaseCallQuiet('hub reply');
  trace.hub(result.id, result.commentary, result.timing_ms);
  stageTrace?.hubReplied(result.id);
  if (!spoken) return null;
  const owner = current.audioOwner;
  const voiced = joined.get(result.id) ?? result.id;
  const delegation = owner.delegations.has(voiced) ? voiced : null;
  current.replyUnspoken = true;
  if (delegation !== null) {
    replyWatch.handed(result.id);
    result.commentary.forEach((content) => tell(owner, 'speakable', content, delegation));
  }
  else {
    undelegated = { id: undelegated?.id ?? result.id, parts: [...(undelegated?.parts ?? []), ...result.commentary], prompted: true };
    if (!modelTurnOpen) nudgeReply();
  }
  return owner;
}
async function playHubReplies() {
  if (hubTurn || conversation?.renewing) return;
  try {
    while (hubReplies.length) {
      let owner;
      const reply = hubReplies.shift();
      const said = [];
      const turn = new Promise((resolve) => {
        const timer = setTimeout(() => { showCuedDisplay(); resolve({ reason: 'no speech' }); }, HUB_TURN_START_MS);
        hubTurn = {
          id: reply.result.id,
          started: false,
          spoke(part) {
            said.push(part);
            if (this.started) return;
            this.started = true;
            clearTimeout(timer);
            this.settle();
          },
          // The model can pause longer than the quiet mid-reply, so the reply ends once its turn has too.
          settle() { owner.playback.quiet(HUB_TURN_QUIET_MS).then(() => { if (modelTurnOpen) this.unsettled = true; else resolve({}); }); },
          turnDone() {
            if (!this.unsettled) return;
            this.unsettled = false;
            this.settle();
          },
          end(ending) { clearTimeout(timer); resolve(ending); },
        };
      });
      try { owner = presentHubReply(reply); }
      catch (error) { recordPageError(error); }
      if (owner) reportHeard(reply.result, said, await turn);
      else {
        hubTurn.end();
        reportHeard(reply.result, [], { reason: 'not played' });
      }
    }
  } finally { hubTurn = null; }
  applyStanding();
}
function standBy(instructions) {
  if (!conversation || conversation.sleeping || sameInstructions(instructions, conversation.pendingStanding ?? conversation.standing)) return;
  conversation.pendingStanding = instructions;
  applyStanding();
}
const sameInstructions = (a, b) => a.length === b.length && a.every((text, index) => text === b[index]);
function applyStanding() {
  const current = conversation;
  if (!current?.pendingStanding || current.sleeping || current.renewing || current.replyUnspoken || current.settling || hubTurn || hubReplies.length) return;
  const instructions = current.pendingStanding;
  current.pendingStanding = null;
  current.standing = instructions;
  instructions.forEach((content) => tell(current.audioOwner, 'developer', content));
}
function interruptHubReplies(reason, at_ms = speakerMs()) {
  for (const { result } of hubReplies.splice(0)) {
    recordSession('hub-reply-dropped', JSON.stringify({ id: result.id, stamp: result.stamp, reason }));
    reportHeard(result, [], { reason });
  }
  hubTurn?.end({ reason, at_ms, speaking: modelTurnOpen });
}
function reportHeard(result, said, ending) {
  if (!result.commentary.length) return;
  sendFrame(`hub-heard\n${JSON.stringify(heardReceipt(result, said, ending))}`).catch(recordPageError);
}
const speakerMs = () => $('speaker').currentTime * 1000;
function paintOff() {
  syncSpotter();
  hubWaiting.clear();
  joined.clear();
  lastHandOff = undefined;
  hold.clear();
  undelegated = null;
  clearTimeout(requestEnd);
  interruptHubReplies('conversation ended');
  cuedDisplay = null;
  actionDriver.reset();
  clearTimeout(inactivity);
  clearTimeout(renewal);
  puppetRuntime?.waiting(false);
  puppetRuntime?.pose('sit');
  puppetRuntime?.asleep(true);
  $('elapsed').textContent = '00:00';
  syncPuppetUi();
}
function cancelOffer(attempt) {
  if (!attempt?.offered || attempt.cancelSent) return;
  attempt.cancelSent = true;
  sendFrame('cancel').catch(() => {});
}
function cancelStarting(reason = '') {
  if (!starting) return;
  const attempt = starting;
  starting = null;
  attempt.cancelled = true;
  attempt.playback?.close();
  attempt.cancelMic?.();
  attempt.cancelData?.();
  attempt.channel?.close();
  attempt.pc?.close();
  attempt.cancelIce?.();
  answerWaiter?.reject(new Error('conversation start cancelled'));
  answerWaiter = null;
  cancelOffer(attempt);
  paintOff();
  setStatus(reason, reason ? 'err' : '');
}
async function startConversation(redialed = false, renewing = null) {
  stopLearning();
  try { turns.prepareTurn(); } catch (error) { recordPageError(error); }
  const reusedRelay = connected;
  let redial = false;
  const attempt = { cancelled: false, offered: false, cancelSent: false, cancelMic: null, cancelIce: null, cancelData: null, stream: null, gate: null, sender: null, notice: '', outputStream: null, recorders: [], pc: null, channel: null, delegations: new Set() };
  attempt.playback = new LivePlayback((error) => {
    if (attempt.cancelled || (starting !== attempt && conversation?.audioOwner !== attempt)) return;
    recordPageError(error);
    stopConversation('Live playback failed');
  }, $('speaker'), (paused) => recordSession(paused ? 'barge-pause' : 'barge-resume', '', attempt.offerId ?? null));
  starting = attempt;
  syncSpotter();
  if (!renewing) {
    puppetRuntime?.asleep(false);
    puppetRuntime?.pose('stand');
  }
  syncPuppetUi();
  try {
    if (!connected) {
      await dial();
      loadPrivatePuppets().catch(reportPuppetError);
    }
    if (attempt.cancelled) return;

    render(trace.entries);
    if (!renewing) usageSeconds = 0;
    setStatus();
    attempt.stream = await openMicrophone(attempt);
    if (attempt.cancelled) return;
    attempt.pc = new RTCPeerConnection();
    audioDiagnostics()?.peer(attempt.pc);
    attempt.channel = attempt.pc.createDataChannel('oai-events');
    stageTrace?.sessionEnded();
    stageTrace = new StageTrace((span) => traces.add(span));
    const started = waitData(attempt.channel, (event) => event.type === 'session.started', 30000, attempt);
    started.catch(() => {});
    attempt.channel.addEventListener('close', () => { if (attempt.channel === conversation?.channel) callDropped('data channel closed'); });
    attempt.channel.addEventListener('message', (event) => onLiveEvent(event, attempt.channel));
    attempt.pc.ontrack = async (event) => {
      try {
      attempt.outputStream = await attempt.playback.attach(event.streams[0] ?? new MediaStream([event.track]));
      if (!attempt.outputStream || attempt.cancelled) return;
      $('speaker').srcObject = attempt.outputStream;
      puppetRuntime?.attachAudio(attempt.outputStream, attempt).catch((error) => setStatus(`mouth unavailable: ${error.message}`, 'err'));
      if (conversation?.audioOwner === attempt) startRecorders(attempt, conversation.id);
      } catch (error) {
        if (attempt.cancelled || (starting !== attempt && conversation?.audioOwner !== attempt)) return;
        recordPageError(error);
        stopConversation('Live playback failed');
      }
    };
    await applyVoiceFilter(attempt);
    if (attempt.cancelled) return;
    const sent = attempt.gate?.stream ?? attempt.stream;
    for (const track of sent.getTracks()) attempt.sender = attempt.pc.addTrack(track, sent);
    tapTurns(attempt);
    await attempt.pc.setLocalDescription(await attempt.pc.createOffer());
    await waitIce(attempt.pc, attempt);
    if (attempt.cancelled) return;
    attempt.offerId = crypto.randomUUID();
    const answerPromise = waitForAnswer(attempt.offerId);
    attempt.offered = true;
    const offered = renewing ? trace.continuation() : trace.wake();
    await sendFrame(`${renewing ? 'renew' : 'offer'}\n${JSON.stringify({ id: attempt.offerId, sdp: attempt.pc.localDescription.sdp, instructions: [IDENTITY], ...offered })}`);
    if (attempt.cancelled) {
      cancelOffer(attempt);
      return;
    }
    const answer = await answerPromise;
    answerWaiter = null;
    if (attempt.cancelled) return;
    recordSession('live-config-sdp-answer', JSON.stringify(modelToolFields(answer)), attempt.offerId);
    if (!Number.isSafeInteger(answer.context_turns) || answer.context_turns < 1) throw new Error('the answer names no context window');
    trace.window = answer.context_turns;
    await attempt.pc.setRemoteDescription({ type: 'answer', sdp: answer.sdp });
    await started;
    if (attempt.cancelled) return;
    trace.opened(offered.context?.length ?? 0);
    const transcript = new TranscriptBatcher(attempt.offerId, persistenceUploads, { onTurn: (side, at) => telemetry.add({ kind: 'transcript', session_id: attempt.offerId, name: side, at }) });
    tell(attempt, 'developer', CLOSING);
    if (renewing) {
      const previous = renewing.audioOwner;
      recordSession('close', 'renewed', renewing.id);
      renewing.transcript.flush();
      Object.assign(renewing, { pc: attempt.pc, channel: attempt.channel, id: attempt.offerId, audioOwner: attempt, transcript, renewing: false });
      usageSeconds = 0;
      recorderFlush = Promise.all([recorderFlush, release(previous)]).then(() => {});
      startRecorders(attempt, attempt.offerId);
      recordSession('open', 'renewed', attempt.offerId);
      playHubReplies().catch(recordPageError);
      return;
    }
    tell(attempt, 'commentary', WOKEN);
    const clock = new SessionClock({ onTick: (seconds) => { $('elapsed').textContent = formatElapsed(seconds); } });
    conversation = { pc: attempt.pc, channel: attempt.channel, clock, id: attempt.offerId, audioOwner: attempt, said: '', standing: [], transcript };
    startRecorders(attempt, attempt.offerId);
    clock.start();
    puppetRuntime?.pose('listen');
    stayAwake();
    syncPuppetUi();
    setStatus(attempt.notice, attempt.notice ? 'err' : '');
    recordSession('open', '', attempt.offerId);
  } catch (error) {
    if (attempt.cancelled) throw new Error('conversation start cancelled');
    // A page frozen in the background misses the relay closing (a backend restart); the tap meets the dead connection.
    redial = !redialed && reusedRelay && !connected;
    if (!redial) {
      recordPageError(error, attempt.offerId ?? null);
      throw error;
    }
  } finally {
    if (conversation?.pc !== attempt.pc) {
      cancelOffer(attempt);
      release(attempt);
    }
    if (starting === attempt) starting = null;
  }
  if (redial) await startConversation(true, renewing);
}
function release(attempt) {
  attempt.released = true;
  tapTurns(attempt);
  const flushed = stopRecorders(attempt);
  attempt.gate?.close();
  attempt.channel?.close();
  attempt.pc?.close();
  puppetRuntime?.detachAudio(attempt).catch(recordPageError);
  attempt.playback?.close().catch(recordPageError);
  return flushed;
}
function sendUnrelayed() {
  const { sent, context, duration_ms } = trace.pending();
  if (/[\p{L}\p{N}]/u.test(sent)) sendFrame(`ended\n${JSON.stringify({ text: sent, context, duration_ms })}`).catch(() => {});
}
function stopConversation(reason = '') {
  if (starting) cancelStarting();
  const current = conversation;
  if (!current) return;
  replyWatch.missed('session ended');
  endCallQuiet('session ended');
  conversation = null;
  recorderFlush = Promise.all([recorderFlush, release(current.audioOwner)]).then(() => {});
  recordSession('close', reason, current.id);
  sendFrame('cancel').catch(() => {});
  sendUnrelayed();
  current.clock.stop();
  stageTrace?.sessionEnded();
  stageTrace = null;
  current.transcript.flush();
  trace.slept();
  paintOff();
  $('speaker').srcObject = null;
  const item = document.createElement('div');
  item.className = 'usage';
  item.textContent = `session: ${usageSeconds.toFixed(1)} s`;
  $('log').append(item);
  if (following) $('log').scrollTop = $('log').scrollHeight;
  setStatus(reason, reason ? 'err' : '');
}
async function toggleConversation() {
  if ($('puppet').getAttribute('aria-disabled') === 'true') return;
  try {
    if (conversation) stopConversation();
    else if (starting) cancelStarting();
    else await startConversation();
  } catch (error) {
    if (error.message === 'conversation start cancelled') return;
    if (conversation) stopConversation('conversation could not start');
    else paintOff();
    console.warn('voice:', error);
    if (!isMicrophoneUnavailable(error)) setStatus(`conversation could not start: ${formatStartError(error)}`, 'err');
  }
}
async function start(raw) {
  raw = configuredToken(config, raw);
  setStatus('decoding token…');
  try { token = decodeToken(raw); } catch { return setStatus('that does not look like a token', 'err'); }
  if (!token.endpoint_id || !token.secret) return setStatus('that token is missing pieces', 'err');
  stopListening();
  setStatus('loading…');
  wasm ??= wbgInit().then(() => wasmInit());
  await wasm;
  await dial();
  localStorage.setItem(KEY, raw.trim());
  $('token').value = '';
  savedState(true);
  setStatus();
  loadPrivatePuppets().catch(reportPuppetError);
}

function showPuppet(id) {
  const epoch = puppetEpoch;
  const request = Symbol('puppet request');
  puppetRequest = request;
  puppetLoading = true;
  syncPuppetUi();
  const operation = puppetLoadTail.then(() => traceStages((span) => traces.add(span), 'avatar-load', { 'avatar.file': puppetCatalog?.avatars.find((item) => item.id === id)?.file ?? '', 'user_agent.original': navigator.userAgent }, (stage) => loadPuppet(id, epoch, request, stage))).catch((error) => {
    throw puppetRequest === request ? error : new Error('puppet load replaced');
  });
  puppetLoadTail = operation.catch(() => {});
  return operation.finally(() => {
    if (puppetRequest !== request) return;
    puppetLoading = false;
    syncPuppetUi();
  });
}

async function loadPuppet(id, epoch, request, stage) {
  const current = () => epoch === puppetEpoch && request === puppetRequest;
  if (!current()) throw new Error('puppet load replaced');
  const avatar = puppetCatalog.avatars.find((item) => item.id === id);
  if (!avatar) throw new Error('puppet is unavailable');
  const puppetBytes = stage('bytes', () => puppetChannel.bytes(id, avatar.contentHash), (loaded) => ({ 'puppet.bytes': loaded.byteLength }));
  const motions = clipMotions();
  const bytes = await puppetBytes;
  if (!current()) throw new Error('puppet load replaced');
  if (!puppetRuntime) throw new Error('puppet renderer unavailable');
  const loaded = await puppetRuntime.load(bytes, current, () => puppetChannel.select(id), stage);
  if (!loaded) throw new Error('puppet load replaced');
  $('puppet-credit').textContent = avatar.licenseFlags.creditRequired ? avatar.creditLine : '';
  if (current()) $('puppet-choice').value = id;
  puppetActive = id;
  puppetScope = token.endpoint_id;
  syncPuppetUi();
  try {
    const clips = await stage('clips', () => motions, (loaded) => ({ 'puppet.clips': loaded.length }));
    if (epoch !== puppetEpoch) throw new Error('puppet load replaced');
    await stage('animate', () => puppetRuntime.loadClips(clips));
  } catch (error) {
    if (puppetActive === id) puppetActive = undefined;
    throw error;
  }
}

function clipMotions() {
  const motions = puppetMotions ??= puppetChannel.clips().then(async (catalog) => {
    const clips = [];
    for (const entry of catalog.clips) clips.push(['fbx', 'motion'].includes(entry.format) ? { ...entry, format: 'motion', data: JSON.parse(dec.decode(await puppetChannel.motionBytes(entry))) } : { ...entry, data: await puppetChannel.clipBytes(entry) });
    return clips;
  });
  motions.catch(() => { if (puppetMotions === motions) puppetMotions = undefined; });
  return motions;
}

function reportPuppetError(error) {
  if (connected && error.message !== 'puppet load replaced') setStatus(`puppet unavailable: ${error.message}`, 'err');
}

async function loadPrivatePuppets() {
  const epoch = puppetEpoch;
  puppetCatalog = await puppetChannel.catalog();
  if (epoch !== puppetEpoch) throw new Error('puppet catalog replaced');
  $('puppet-choice').replaceChildren(...puppetCatalog.avatars.map((avatar) => {
    const option = document.createElement('option');
    option.value = avatar.id;
    option.textContent = avatar.file;
    return option;
  }));
  $('puppet-choice').value = puppetActive ?? puppetCatalog.active;
  if (puppetActive !== puppetCatalog.active && !puppetLoading) await showPuppet(puppetCatalog.active);
}

$('puppet').addEventListener('click', toggleConversation);
$('reset').addEventListener('click', () => {
  stopConversation();
  interruptHubReplies('reset');
  paintOff();
  trace = new ConversationTrace(render);
  render(trace.entries);
  sendFrame('forget').catch((error) => setStatus(`reset incomplete: ${error.message}`, 'err'));
});
$('puppet').addEventListener('keydown', (event) => {
  if (event.key !== 'Enter' && event.key !== ' ') return;
  event.preventDefault();
  toggleConversation();
});
$('share-file').addEventListener('change', () => { try { chooseImage($('share-file').files[0]); } catch (error) { chooseImage(); setStatus(error.message, 'err'); } });
$('share-remove').addEventListener('click', () => { $('share-file').value = ''; chooseImage(); });
$('share-text').addEventListener('paste', (event) => {
  const image = [...event.clipboardData.files].find((file) => file.type.startsWith('image/'));
  if (image) try { chooseImage(image); } catch (error) { setStatus(error.message, 'err'); }
});
for (const name of ['dragenter', 'dragover']) $('share-target').addEventListener(name, (event) => { event.preventDefault(); $('share-target').classList.add('over'); });
for (const name of ['dragleave', 'drop']) $('share-target').addEventListener(name, (event) => { event.preventDefault(); $('share-target').classList.remove('over'); });
$('share-target').addEventListener('drop', (event) => { try { chooseImage([...event.dataTransfer.files].find((file) => file.type.startsWith('image/'))); } catch (error) { setStatus(error.message, 'err'); } });
$('share-send').addEventListener('click', () => submitShare().catch((error) => setStatus(error.message, 'err')));
$('puppet-choice').addEventListener('change', () => showPuppet($('puppet-choice').value).catch((error) => {
  if (error.message === 'puppet load replaced') return;
  if (puppetActive) $('puppet-choice').value = puppetActive;
  reportPuppetError(error);
}));
$('connect').addEventListener('click', () => start($('token').value).catch((error) => setStatus(error.message, 'err')));
$('card-toggle').addEventListener('click', () => setCard(!$('controls').classList.contains('open')));
document.addEventListener('keydown', (event) => {
  if (event.key !== 'Escape') return;
  if ($('controls').classList.contains('open') && $('entry').classList.contains('hidden')) setCard(false);
  else if (fullPane) leaveFull();
});
$('mic-mute').addEventListener('click', () => setMicrophoneMuted(!microphoneMuted));
globalThis.VoiceMute?.changed(microphoneMuted);
$('voice-print').addEventListener('click', toggleVoiceprint);
$('voice-filter').addEventListener('click', toggleVoiceFilter);
syncVoiceprint();
prepareVoice();
$('reenter').addEventListener('click', async () => { listening = false; setMicrophoneMuted(microphoneMuted); stopConversation(); await recorderFlush; setStatus('finishing private uploads…'); await persistenceUploads.idle(); await telemetry.idle(); savedState(false); $('token').focus(); });
$('forget').addEventListener('click', async () => { listening = false; setMicrophoneMuted(microphoneMuted); stopConversation(); await recorderFlush; stopLearning(); localStorage.removeItem(KEY); localStorage.removeItem(VOICEPRINT); syncVoiceprint(); setStatus('finishing private uploads…'); await persistenceUploads.idle(); await telemetry.idle(); await sendFrame('bye').catch(() => {}); generation++; connected = false; resetPuppetConnection(new Error('connection replaced'), true); await puppetChannel.clearCache().catch(() => {}); savedState(false); setStatus('token forgotten'); });
navigator.mediaDevices?.addEventListener('devicechange', syncSpotter);
document.addEventListener('visibilitychange', () => { if (document.visibilityState === 'hidden') hiddenAt = performance.now(); syncScreenLock(); keepPage(); if (document.hidden) puppetRuntime?.pause(); else if (!$('conversation').classList.contains('hidden')) puppetRuntime?.start(); });
window.addEventListener('beforeunload', () => puppetRuntime?.dispose());
// Not stopConversation: the hidden-page save already recorded Live as open, so a reload resumes it.
window.addEventListener('pagehide', (event) => { if (!event.persisted && conversation) { sendFrame('cancel').catch(() => {}); sendUnrelayed(); } });
if (location.hash === FORMER_ORIGIN_RETURN) { localStorage.setItem(FORMER_ORIGIN_CLEARED, '1'); history.replaceState(null, '', location.pathname + location.search); }
const leavingForFormerOrigin = location.origin === config.origin && !localStorage.getItem(FORMER_ORIGIN_CLEARED);
if (leavingForFormerOrigin) location.replace(config.formerOrigin);
const saved = configuredToken(config, localStorage.getItem(KEY));
if (saved && !leavingForFormerOrigin) { setCard(false); start(saved).then(() => {
  if (!restored) return;
  recordSession('restore', JSON.stringify({ discarded: Boolean(document.wasDiscarded), awake: restored.awake, away_ms: Date.now() - restored.at }), null);
  if (restored.awake && Date.now() - restored.at < INACTIVITY_MS) toggleConversation();
}, (error) => { localStorage.removeItem(KEY); savedState(false); setStatus(error.message, 'err'); }); }
else if (!leavingForFormerOrigin) { savedState(false); $('token').focus(); }
if (config.serviceWorker && 'serviceWorker' in navigator) navigator.serviceWorker.register('sw.js').catch(() => {});
