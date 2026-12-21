import { CLOSINGS, HAND_OFF_PHRASE, HAND_OFF_SOUNDS, NAME, NOISE, PLEASANTRIES, RENEWED, REQUEST_WORDS } from './identity.js';

export function modelToolFields(value) {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return {};
  const result = {};
  if (typeof value.model === 'string') result.model = value.model;
  if (Array.isArray(value.tools)) {
    result.tools = value.tools.flatMap((tool) => {
      const name = tool?.name ?? tool?.function?.name ?? (tool?.type === 'web_search' ? 'web_search' : undefined);
      return typeof name === 'string' ? [name] : [];
    });
  }
  if (value.delegation && typeof value.delegation === 'object') {
    const delegation = modelToolFields({ model: value.delegation.model, tools: value.delegation.tools, responses: value.delegation.responses });
    for (const key of ['type', 'target']) {
      if (typeof value.delegation[key] === 'string') delegation[key] = value.delegation[key];
    }
    result.delegation = delegation;
  }
  for (const key of ['session', 'responses']) {
    if (value[key] && typeof value[key] === 'object') result[key] = modelToolFields(value[key]);
  }
  return result;
}

const CONTEXT_CHANNELS = ['speakable', 'commentary', 'developer'];
const sameKeys = (value, keys) => Object.keys(value).length === keys.length && keys.every((key) => Object.hasOwn(value, key));
const isContent = (content) => Array.isArray(content) && content.length === 1 && sameKeys(content[0], ['type', 'text']) && content[0].type === 'input_text' && typeof content[0].text === 'string' && content[0].text.trim() !== '';

// The realtime server closes the call on one event it rejects, so nothing outside these shapes is sent.
export function checkedClientEvent(event) {
  const valid = event && typeof event === 'object' && (
    event.type === 'session.context.append' && sameKeys(event, ['type', 'channel', 'content']) && CONTEXT_CHANNELS.includes(event.channel) && isContent(event.content)
    || event.type === 'delegation.context.append' && sameKeys(event, ['type', 'delegation_item_id', 'channel', 'content']) && typeof event.delegation_item_id === 'string' && event.delegation_item_id !== '' && event.channel === 'speakable' && isContent(event.content)
  );
  if (!valid) throw new Error(`refused Live client event ${JSON.stringify(event?.type ?? null)}`);
  return event;
}

export function contextEvent(channel, text, delegationItemId = null) {
  const content = [{ type: 'input_text', text }];
  return checkedClientEvent(delegationItemId === null ? { type: 'session.context.append', channel, content } : { type: 'delegation.context.append', delegation_item_id: delegationItemId, channel, content });
}

export function usageLimit(event) {
  const limit = event?.usage_limit;
  return limit && (limit.status != null || limit.reset_seconds != null) ? { status: limit.status ?? null, reset_seconds: limit.reset_seconds ?? null } : null;
}

export const phraseKey = (text) => text.toLowerCase().replace(/[^\p{L}\p{N}]/gu, '');

export function includesPhrase(text, phrase) {
  return phraseKey(text).includes(phraseKey(phrase));
}

const NAME_SOUNDS = [phraseKey(NAME), phraseKey(NAME).replace(/^c/, 'k')];
const CALL_SOUNDS = [withoutTrailingPhrase(HAND_OFF_PHRASE, NAME), ...HAND_OFF_SOUNDS.split(', ')].map(phraseKey);

// Text that ends with the hand-off phrase or a near sound of it, said as its own phrase and not asked, without the phrase; otherwise null.
export function beforeNameCall(text) {
  const call = /(?:^|[.,!?;:\n])[ \t]*([\p{L}\p{N}']+)[^\p{L}\p{N}']+([\p{L}\p{N}']+)[^\p{L}\p{N}'?]*$/du.exec(text);
  return call && CALL_SOUNDS.includes(phraseKey(call[1])) && NAME_SOUNDS.includes(phraseKey(call[2])) ? text.slice(0, call.indices[1][0]).replace(/[\s,]+$/u, '') : null;
}

const wordsOf = (text) => text.toLowerCase().replaceAll('\u2019', "'").match(/[\p{L}\p{N}']+/gu) ?? [];
const PLEASANTRY_WORDS = PLEASANTRIES.split(', ').map(wordsOf);
const CLOSING_WORDS = CLOSINGS.split(', ').map(wordsOf);
const NOISE_WORDS = new Set(NOISE.split(', '));

// The words of a turn by the rule beside PLEASANTRIES, and whether it held a closing.
function requestWords(text) {
  const words = wordsOf(text).filter((word) => !NAME_SOUNDS.includes(phraseKey(word)) && !CALL_SOUNDS.includes(phraseKey(word)) && !NOISE_WORDS.has(word));
  const strip = (phrase) => {
    let found = false;
    for (let start; (start = words.findIndex((_, at) => phrase.every((word, offset) => words[at + offset] === word))) >= 0; found = true) words.splice(start, phrase.length);
    return found;
  };
  const closed = CLOSING_WORDS.map(strip).some(Boolean);
  PLEASANTRY_WORDS.forEach(strip);
  return { count: words.length, closed };
}

// Whether the user is signing off: a closing with no more than REQUEST_WORDS words beside it.
export function closes(text) {
  const { count, closed } = requestWords(text);
  return closed && count <= REQUEST_WORDS;
}

// Whether the page relays a turn to the hub itself; `least` lowers the words a turn needs while the hub owes a reply or a hand-off is held.
export function forHub(text, least = REQUEST_WORDS) {
  const { count, closed } = requestWords(text);
  return closed ? count > REQUEST_WORDS : count >= least;
}

export function withoutTrailingPhrase(text, phrase) {
  let key = phraseKey(phrase);
  let at = text.length;
  while (key) {
    if (!at) return text;
    const letter = phraseKey(text[--at]);
    if (!letter) continue;
    if (!key.endsWith(letter)) return text;
    key = key.slice(0, -letter.length);
  }
  return text.slice(0, at).replace(/[\s,]+$/u, '');
}


export function formatElapsed(seconds) {
  const whole = Math.max(0, Math.floor(seconds));
  return `${String(Math.floor(whole / 60)).padStart(2, '0')}:${String(whole % 60).padStart(2, '0')}`;
}

export function isOfferFor(waiter, payload) {
  return Boolean(waiter && (waiter.id ?? waiter.offerId) === (payload.offer_id ?? payload.id));
}

export function formatStartError(error) {
  const name = error?.name || 'Error';
  const message = error?.message || String(error);
  const summary = message.startsWith(`${name}:`) ? message : `${name}: ${message}`;
  const headers = new Set([name, message, `${name}: ${message}`]);
  const frame = String(error?.stack ?? '').split('\n').map((line) => line.trim()).find((line) => line && !headers.has(line));
  return frame ? `${summary} — ${frame}` : summary;
}

export function shareFrame({ id, text, mime = null, image = new Uint8Array() }) {
  const encoder = new TextEncoder();
  const cleanText = String(text ?? '');
  const bytes = image instanceof Uint8Array ? image : new Uint8Array(image);
  if (!cleanText.trim() && !bytes.length) throw new Error('add text or an image');
  if (encoder.encode(cleanText).length > 8192) throw new Error('text is too large');
  if (bytes.length > 8 * 1024 * 1024) throw new Error('image is too large');
  if (bytes.length && !['image/png', 'image/jpeg', 'image/gif', 'image/webp'].includes(mime)) throw new Error('choose a PNG, JPEG, GIF, or WebP image');
  const header = encoder.encode(`share\n${JSON.stringify({ id, text: cleanText, mime: bytes.length ? mime : null })}\n`);
  const frame = new Uint8Array(header.length + bytes.length);
  frame.set(header);
  frame.set(bytes, header.length);
  return frame;
}

export function errorEvent(error, sessionId = null, at = Date.now(), { userAgent = '', webgpuAdapter = null } = {}) {
  const value = error && typeof error === 'object' ? error : new Error(String(error));
  return {
    kind: 'error',
    session_id: sessionId,
    name: boundedValue(value.name || 'Error', 160),
    message: boundedValue(value.message || error || 'unknown page error', 2048),
    stack: boundedValue(value.stack || '', 16384),
    user_agent: boundedValue(userAgent, 2048),
    webgpu_adapter: webgpuAdapter === null ? null : Boolean(webgpuAdapter),
    at,
  };
}

export function audioFrame({ sessionId, side, seq, bytes }) {
  const body = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
  const header = new TextEncoder().encode(`audio\n${JSON.stringify({ session_id: sessionId, side, seq, mime: 'audio/webm;codecs=opus' })}\n`);
  const frame = new Uint8Array(header.length + body.length);
  frame.set(header);
  frame.set(body, header.length);
  return frame;
}

export function transcriptFrame({ sessionId, seq, turns }) {
  return new TextEncoder().encode(`transcript\n${JSON.stringify({ session_id: sessionId, seq, turns })}`);
}

export class TranscriptBatcher {
  constructor(sessionId, uploader, { delay = 100, maximum = 50, later = (...args) => globalThis.setTimeout(...args), cancel = (timer) => globalThis.clearTimeout(timer), onTurn = () => {} } = {}) {
    this.sessionId = sessionId;
    this.uploader = uploader;
    this.delay = delay;
    this.maximum = maximum;
    this.later = later;
    this.cancel = cancel;
    this.onTurn = onTurn;
    this.turns = [];
    this.sequence = 0;
    this.timer = null;
  }
  add(side, text, at = Date.now()) {
    if (!text) return;
    const previous = this.turns.at(-1);
    if (previous?.side === side && new TextEncoder().encode(previous.text + text).length <= 65536) previous.text += text;
    else this.turns.push({ at, side, text });
    if (this.turns.length >= this.maximum) this.flush();
    else if (this.timer === null) this.timer = this.later(() => this.flush(), this.delay);
  }
  flush() {
    if (this.timer !== null) this.cancel(this.timer);
    this.timer = null;
    if (!this.turns.length) return;
    const seq = this.sequence;
    const frame = transcriptFrame({ sessionId: this.sessionId, seq, turns: this.turns });
    if (this.uploader.add(`transcript:${this.sessionId}:${seq}`, frame)) {
      for (const turn of this.turns) this.onTurn(turn.side, turn.at);
      this.sequence++;
      this.turns.splice(0);
    } else {
      this.timer = this.later(() => this.flush(), this.delay);
    }
  }
}

export class EventBatcher {
  constructor(send, { delay = 100, maximum = 50, maximumRetained = 1000, later = (...args) => globalThis.setTimeout(...args), cancel = (timer) => globalThis.clearTimeout(timer), pause = (ms) => new Promise((resolve) => globalThis.setTimeout(resolve, ms)) } = {}) {
    this.send = send;
    this.delay = delay;
    this.maximum = maximum;
    this.maximumRetained = maximumRetained;
    this.later = later;
    this.cancel = cancel;
    this.pause = pause;
    this.events = [];
    this.timer = null;
    this.sending = false;
    this.idleWaiters = [];
  }
  add(event) {
    if (this.events.length >= this.maximumRetained) this.events.shift();
    this.events.push(event);
    if (this.events.length >= this.maximum) this.flush();
    else if (this.timer === null) this.timer = this.later(() => this.flush(), this.delay);
  }
  flush() {
    if (this.timer !== null) this.cancel(this.timer);
    this.timer = null;
    if (!this.sending) this.pump();
  }
  async pump() {
    this.sending = true;
    let retry = 250;
    while (this.events.length) {
      const batch = this.events.splice(0, this.maximum);
      try {
        await this.send(batch);
        retry = 250;
      } catch {
        this.events.unshift(...batch);
        await this.pause(retry);
        retry = Math.min(retry * 2, 10000);
      }
    }
    this.sending = false;
    for (const resolve of this.idleWaiters.splice(0)) resolve();
  }
  idle() {
    this.flush();
    if (!this.sending && !this.events.length) return Promise.resolve();
    return new Promise((resolve) => this.idleWaiters.push(resolve));
  }
}

export class AckUploader {
  constructor(send, { maximumBytes = 32 * 1024 * 1024, timeout = 5000, later = (...args) => globalThis.setTimeout(...args), cancel = (timer) => globalThis.clearTimeout(timer), pause = (ms) => new Promise((resolve) => globalThis.setTimeout(resolve, ms)), onOverflow = () => {} } = {}) {
    this.send = send;
    this.maximumBytes = maximumBytes;
    this.timeout = timeout;
    this.later = later;
    this.cancel = cancel;
    this.pause = pause;
    this.onOverflow = onOverflow;
    this.bytes = 0;
    this.queue = [];
    this.current = null;
    this.running = false;
    this.idleWaiters = [];
  }
  add(key, frame) {
    if (this.bytes + frame.byteLength > this.maximumBytes) {
      this.onOverflow();
      return false;
    }
    this.bytes += frame.byteLength;
    this.queue.push({ key, frame });
    if (!this.running) this.pump();
    return true;
  }
  ack(key) {
    if (this.current?.item.key === key) this.current.resolve();
  }
  fail(key, retryable) {
    if (this.current?.item.key !== key) return;
    if (retryable) this.current.reject(new Error('persistence rejected upload'));
    else this.current.resolve();
  }
  async pump() {
    this.running = true;
    while (this.queue.length) {
      const item = this.queue[0];
      let retry = 250;
      for (;;) {
        let timer;
        try {
          const acknowledged = new Promise((resolve, reject) => { this.current = { item, resolve, reject }; });
          // Awaited only once the send settles; handled now so an earlier rejection is not reported as unhandled.
          acknowledged.catch(() => {});
          await this.send(item.frame);
          // Timed from the end of the send: a slow transfer is not a lost acknowledgment.
          timer = this.later(() => this.current?.reject(new Error('persistence acknowledgment timed out')), this.timeout);
          await acknowledged;
          break;
        } catch {
          this.current = null;
          await this.pause(retry);
          retry = Math.min(retry * 2, 10000);
        } finally {
          this.cancel(timer);
        }
      }
      this.current = null;
      this.queue.shift();
      this.bytes -= item.frame.byteLength;
    }
    this.running = false;
    for (const resolve of this.idleWaiters.splice(0)) resolve();
  }
  idle() {
    if (!this.running && !this.queue.length) return Promise.resolve();
    return new Promise((resolve) => this.idleWaiters.push(resolve));
  }
}

export class AudioChunker {
  constructor(sessionId, side, uploader, { maximumBytes = 60 * 1024 * 1024, onCap = () => {}, onError = () => {} } = {}) {
    this.sessionId = sessionId;
    this.side = side;
    this.uploader = uploader;
    this.maximumBytes = maximumBytes;
    this.onCap = onCap;
    this.onError = onError;
    this.sequence = 0;
    this.bytes = 0;
    this.tail = Promise.resolve();
  }
  add(blob) {
    if (!blob?.size) return this.tail;
    this.tail = this.tail.then(async () => {
      const bytes = new Uint8Array(await blob.arrayBuffer());
      this.bytes += bytes.byteLength;
      if (this.bytes > this.maximumBytes) {
        this.onCap();
        return false;
      }
      for (let offset = 0; offset < bytes.byteLength; offset += 480 * 1024) {
        const sequence = this.sequence;
        const accepted = this.uploader.add(
          `audio:${this.sessionId}:${this.side}:${sequence}`,
          audioFrame({ sessionId: this.sessionId, side: this.side, seq: sequence, bytes: bytes.subarray(offset, offset + 480 * 1024) }),
        );
        if (!accepted) return false;
        this.sequence++;
      }
      return true;
    }).catch((error) => {
      this.onError(error);
      return false;
    });
    return this.tail;
  }
}

function boundedValue(value, maximum) {
  const bytes = new TextEncoder().encode(String(value));
  if (bytes.length <= maximum) return String(value);
  let end = maximum;
  while (end && (bytes[end] & 0xc0) === 0x80) end--;
  return new TextDecoder().decode(bytes.subarray(0, end));
}

function boundedText(parts, maximum) {
  const encoder = new TextEncoder();
  while (parts.length > 1 && encoder.encode(parts.join('\n')).length > maximum) parts.shift();
  const bytes = encoder.encode(parts.join('\n'));
  if (bytes.length <= maximum) return new TextDecoder().decode(bytes);
  let start = bytes.length - maximum;
  while ((bytes[start] & 0xc0) === 0x80) start++;
  return new TextDecoder().decode(bytes.subarray(start));
}

export class SessionClock {
  constructor({ now = () => Date.now(), every = (...args) => globalThis.setInterval(...args), cancel = (timer) => globalThis.clearInterval(timer), onTick }) {
    this.now = now;
    this.every = every;
    this.cancel = cancel;
    this.onTick = onTick;
    this.started = null;
    this.timer = null;
  }
  start() {
    this.stop();
    this.started = this.now();
    this.onTick(0);
    this.timer = this.every(() => this.tick(), 250);
  }
  tick() {
    if (this.started === null) return;
    const elapsed = (this.now() - this.started) / 1000;
    this.onTick(elapsed);
  }
  stop() {
    if (this.timer !== null) this.cancel(this.timer);
    this.timer = null;
    this.started = null;
  }
}

const spokenTurn = (item) => ({ speaker: item.kind === 'heard' ? 'user' : 'live', text: item.text });

function elapsed(ms) {
  const seconds = Math.max(0, Math.round(ms / 1000));
  const [unit, size] = [['day', 86400], ['hour', 3600], ['minute', 60]].find(([, size]) => seconds >= 2 * size) ?? ['second', 1];
  const count = Math.round(seconds / size);
  return `${count} ${unit}${count === 1 ? '' : 's'}`;
}

const heardText = (turns) => boundedText(turns.map((text) => text.trim()).filter(Boolean), 8192);

export class ConversationTrace {
  constructor(onChange = () => {}, { entries = [], sleeps = [] } = {}) {
    this.onChange = onChange;
    this.entries = entries;
    this.pendingTurns = [];
    this.pendingEntries = new Set();
    this.heardAt = 0;
    this.nextSpeechSource = 'model alone';
    this.activeSpeechSource = null;
    this.lastOutputEnd = null;
    this.forceNewSpeech = false;
    this.sleeps = sleeps;
    this.window = null;
    this.sessionFrom = entries.length;
    this.seeded = 0;
  }
  snapshot(limit = 1 << 18) {
    let start = this.entries.length;
    for (let size = 0; start && (size += JSON.stringify(this.entries[start - 1]).length) <= limit;) start--;
    return { entries: this.entries.slice(start), sleeps: this.sleeps.filter(({ index }) => index >= start).map(({ index, at }) => ({ index: index - start, at })) };
  }
  heard(delta, now = Date.now(), startMs = null) {
    if (this.activeSpeechSource === 'model after hub reply' && Number.isFinite(startMs) && Number.isFinite(this.lastOutputEnd) && startMs >= this.lastOutputEnd) this.activeSpeechSource = null;
    if (!this.pendingTurns.length) this.heardAt = now;
    let entry = this.entries.at(-1);
    if (entry?.kind !== 'heard' || this.atSleep()) {
      entry = { kind: 'heard', text: '' };
      this.entries.push(entry);
      this.pendingEntries.add(entry);
      this.pendingTurns.push('');
    }
    entry.text += delta;
    this.pendingTurns[this.pendingTurns.length - 1] += delta;
    this.onChange(this.entries);
    return entry;
  }
  atSleep() {
    return this.entries.length === this.sleeps.at(-1)?.index;
  }
  wake(now = Date.now()) {
    const last = this.sleeps.at(-1);
    if (!last) return {};
    const conversations = this.sleeps.map(({ index, at }, i) => ({ turns: this.entries.slice(this.sleeps[i - 1]?.index ?? 0, index).filter((item) => item.kind !== 'delegation').map(spokenTurn), went_to_sleep: `about ${elapsed(now - at)} ago` })).filter(({ turns }) => turns.length);
    const memory = () => [{ speaker: 'user', text: 'Context: Archived transcripts of completed conversations, oldest first, for memory only. Each ended when you went to sleep. These utterances already happened; do not repeat or continue them.\n' + JSON.stringify(conversations) }];
    while (conversations.length && new TextEncoder().encode(JSON.stringify(memory())).length > 8192) {
      conversations[0].turns.shift();
      if (!conversations[0].turns.length) conversations.shift();
    }
    return { context: conversations.length ? memory() : [], wake: `The previous conversation ended and you went to sleep about ${elapsed(now - last.at)} ago. You have just been woken for a new conversation. Any earlier goodbye or request to sleep was already completed. Keep the earlier conversations as memory; greet briefly and listen for a new request.` };
  }
  opened(seeded) {
    this.sessionFrom = this.entries.length;
    this.seeded = seeded;
  }
  sessionTurns() {
    return this.seeded + this.entries.slice(this.sessionFrom).filter((item) => item.kind !== 'delegation').length;
  }
  overWindow() {
    return this.sessionTurns() >= 2 * this.window;
  }
  continuation() {
    return { context: this.context(), wake: RENEWED };
  }
  context(excluded = new Set()) {
    const context = this.entries.filter((item) => item.kind !== 'delegation' && !excluded.has(item)).slice(-this.window).map(spokenTurn);
    while (context.length && new TextEncoder().encode(JSON.stringify(context)).length > 8192) context.shift();
    return context;
  }
  endsRequest() {
    const sent = heardText(this.pendingTurns);
    return withoutTrailingPhrase(sent, HAND_OFF_PHRASE) !== sent;
  }
  spendClosing() {
    const spent = this.entries.at(-1)?.kind === 'spoken' && closes(heardText(this.pendingTurns));
    if (spent) this.clearPending();
    return spent;
  }
  clearPending() {
    this.pendingTurns = [];
    this.pendingEntries.clear();
    this.heardAt = 0;
  }
  newestTurn() {
    return this.pendingTurns.at(-1) ?? '';
  }
  beforeNameCall() {
    return beforeNameCall(heardText(this.pendingTurns));
  }
  pending(now = Date.now()) {
    const heard = heardText(this.pendingTurns);
    return { sent: withoutTrailingPhrase(heard, HAND_OFF_PHRASE) || heard, context: this.context(this.pendingEntries), duration_ms: this.heardAt ? now - this.heardAt : 0 };
  }
  delegated(id, now = Date.now()) {
    const entry = { kind: 'delegation', id, ...this.pending(now), reply: '', timing: null };
    this.entries.push(entry);
    this.clearPending();
    this.onChange(this.entries);
    return entry;
  }
  shared(id, sent) {
    const entry = { kind: 'delegation', id, sent, context: [], reply: '', timing: null, shared: true };
    this.entries.push(entry);
    this.onChange(this.entries);
    return entry;
  }
  hub(id, commentary, timing) {
    const entry = this.entries.find((item) => item.kind === 'delegation' && item.id === id);
    if (!entry) return false;
    entry.reply = [entry.timing === null ? '' : entry.reply, ...commentary].filter(Boolean).join(' ');
    entry.timing ??= timing;
    this.nextSpeechSource = 'model after hub reply';
    this.activeSpeechSource = null;
    this.forceNewSpeech = true;
    this.onChange(this.entries);
    return true;
  }
  failed(id, message) {
    const entry = this.entries.find((item) => item.kind === 'delegation' && item.id === id);
    if (!entry) return false;
    entry.reply = message;
    entry.failed = true;
    this.onChange(this.entries);
    return true;
  }
  slept(now = Date.now()) {
    this.sleeps.push({ index: this.entries.length, at: now });
    for (const entry of this.entries) {
      if (entry.kind === 'delegation' && !entry.shared && entry.timing === null && !entry.failed) {
        entry.reply = 'cancelled';
        entry.failed = true;
      }
    }
    this.clearPending();
    this.activeSpeechSource = null;
    this.nextSpeechSource = 'model alone';
    this.onChange(this.entries);
  }
  spoke(delta, startMs = null, endMs = null) {
    let entry = this.entries.at(-1);
    if (entry?.kind !== 'spoken' || this.forceNewSpeech || this.atSleep()) {
      this.activeSpeechSource ??= this.nextSpeechSource;
      entry = { kind: 'spoken', source: this.activeSpeechSource, text: '' };
      this.entries.push(entry);
      this.nextSpeechSource = 'model alone';
      this.forceNewSpeech = false;
    }
    entry.text += delta;
    if (Number.isFinite(endMs)) this.lastOutputEnd = Math.max(this.lastOutputEnd ?? endMs, endMs);
    this.onChange(this.entries);
    return entry;
  }
}

// Whether speech followed a hub reply handed to the model, as events and times without its words.
export class ReplyWatch {
  constructor({ record, limitMs, now = () => Date.now(), later = (...args) => globalThis.setTimeout(...args), cancel = (timer) => globalThis.clearTimeout(timer) }) {
    Object.assign(this, { record, limitMs, now, later, cancel, pending: null });
  }
  handed(id) {
    this.missed('another reply');
    const pending = this.pending = { id, at: this.now(), timer: null };
    pending.timer = this.later(() => { if (this.pending === pending) this.missed('no speech'); }, this.limitMs);
    this.record('hub-reply-handed', { id });
  }
  spoke() {
    this.settle('hub-reply-spoken', {});
  }
  missed(reason) {
    this.settle('hub-reply-unspoken', { reason });
  }
  settle(name, detail) {
    const pending = this.pending;
    if (!pending) return;
    this.pending = null;
    this.cancel(pending.timer);
    this.record(name, { id: pending.id, after_ms: this.now() - pending.at, ...detail });
  }
}

// What the listener heard of a hub follow-up handed to the model: `said` is its spoken transcript as { text, start_ms, end_ms }, and an `ending` without a reason is the quiet after it was spoken. A cut at a known audio time keeps only the words whose audio began before it.
export function heardReceipt({ id, stamp }, said, { reason, at_ms: at = null, speaking = false } = {}) {
  const text = (parts) => boundedValue(parts.map((part) => part.text).join('').trim(), 8192);
  if (!said.length) return { id, stamp, heard: 'dropped', reason: reason ?? 'no speech' };
  if (!reason) return { id, stamp, heard: 'spoken', said: text(said) };
  const known = (ms) => Number.isFinite(ms) && Number.isFinite(at);
  if (!speaking && said.every(({ end_ms }) => !known(end_ms) || end_ms <= at)) return { id, stamp, heard: 'spoken', said: text(said) };
  const before = text(said.filter(({ start_ms }) => !known(start_ms) || start_ms < at));
  return before ? { id, stamp, heard: 'cut', said: before, reason } : { id, stamp, heard: 'dropped', reason };
}
