import assert from 'node:assert/strict';
import test from 'node:test';
import { AckUploader, AudioChunker, EventBatcher, TranscriptBatcher, audioFrame, checkedClientEvent, contextEvent, errorEvent, formatElapsed, formatStartError, isOfferFor, usageLimit, shareFrame } from '../docs/live.js';
import { HAND_OFF_PHRASE, SIGN_OFF } from '../docs/identity.js';

test('start errors include their name and first stack frame', () => {
  const error = new TypeError('Illegal invocation');
  error.stack = 'TypeError: Illegal invocation\n    at SessionClock.start (live.js:42:23)\n    at later (index.html:1:1)';
  assert.equal(formatStartError(error), 'TypeError: Illegal invocation — at SessionClock.start (live.js:42:23)');
  error.stack = 'SessionClock.start@https://example.test/live.js:42:23\nlater@https://example.test/index.html:1:1';
  assert.equal(formatStartError(error), 'TypeError: Illegal invocation — SessionClock.start@https://example.test/live.js:42:23');
});

test('only the matching SDP answer can resolve a replacement attempt', () => {
  const waiter = { id: 'new_offer' };
  assert.equal(isOfferFor(waiter, { offer_id: 'old_offer' }), false);
  assert.equal(isOfferFor(waiter, { offer_id: 'new_offer' }), true);
  assert.equal(isOfferFor(waiter, { id: 'new_offer' }), true);
  assert.equal(isOfferFor({ offerId: 'new_offer' }, { offer_id: 'new_offer' }), true);
});

test('share frame preserves a URL and carries image bytes after metadata', () => {
  const frame = shareFrame({ id: 'share_1', text: 'https://example.test/a?q=one', mime: 'image/png', image: Uint8Array.of(137, 80, 78, 71) });
  const boundary = new TextDecoder().decode(frame).indexOf('\n', 6);
  assert.deepEqual(JSON.parse(new TextDecoder().decode(frame.subarray(6, boundary))), { id: 'share_1', text: 'https://example.test/a?q=one', mime: 'image/png' });
  assert.deepEqual([...frame.subarray(boundary + 1)], [137, 80, 78, 71]);
  assert.throws(() => shareFrame({ id: 'share_2', text: '', mime: 'image/svg+xml', image: Uint8Array.of(1) }), /PNG, JPEG, GIF, or WebP/);
  assert.throws(() => shareFrame({ id: 'share_3', text: 'x'.repeat(8193) }), /text is too large/);
});

test('page errors preserve failure and client identity', () => {
  const error = new TypeError('forced failure');
  error.stack = 'TypeError: forced failure\n at page.js:1:2';
  assert.deepEqual(errorEvent(error, 'session_1', 42, { userAgent: 'Test Browser/1.0', webgpuAdapter: true }), { kind: 'error', session_id: 'session_1', name: 'TypeError', message: 'forced failure', stack: error.stack, user_agent: 'Test Browser/1.0', webgpu_adapter: true, at: 42 });
  assert.equal(new TextEncoder().encode(errorEvent(new Error('x'.repeat(3000))).message).length, 2048);
  assert.equal(errorEvent(error).webgpu_adapter, null);
});

test('telemetry events flush together through one authenticated send', async () => {
  let flush;
  const sent = [];
  const batcher = new EventBatcher(async (events) => sent.push(events), { later: (fn) => { flush = fn; return 1; }, cancel: () => {} });
  batcher.add({ name: 'open' });
  batcher.add({ name: 'close' });
  flush();
  while (batcher.sending) await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(sent, [[{ name: 'open' }, { name: 'close' }]]);
});

test('acknowledged transcript and audio frames retain their sequence and bytes', async () => {
  const sent = [];
  let uploader;
  uploader = new AckUploader(async (frame) => {
    sent.push(frame);
    const text = new TextDecoder().decode(frame);
    const metadata = JSON.parse(text.slice(text.indexOf('\n') + 1, text.startsWith('audio\n') ? text.indexOf('\n', 6) : undefined));
    const key = text.startsWith('audio\n') ? `audio:${metadata.session_id}:${metadata.side}:${metadata.seq}` : `transcript:${metadata.session_id}:${metadata.seq}`;
    queueMicrotask(() => uploader.ack(key));
  });
  const transcript = new TranscriptBatcher('session_2', uploader);
  transcript.add('user', 'hello', 1);
  transcript.add('model', 'hi', 2);
  transcript.flush();
  const audio = audioFrame({ sessionId: 'session_2', side: 'mic', seq: 0, bytes: Uint8Array.of(1, 2, 3) });
  uploader.add('audio:session_2:mic:0', audio);
  while (uploader.running) await new Promise((resolve) => setImmediate(resolve));
  assert.equal(new TextDecoder().decode(sent[0]), 'transcript\n{"session_id":"session_2","seq":0,"turns":[{"at":1,"side":"user","text":"hello"},{"at":2,"side":"model","text":"hi"}]}');
  assert.deepEqual([...sent[1].slice(-3)], [1, 2, 3]);
});

test('audio chunks keep recorder order when blob conversion completes out of order', async () => {
  const frames = [];
  const uploader = { add: (key, frame) => { frames.push({ key, frame }); return true; } };
  let first;
  const chunker = new AudioChunker('session_3', 'model', uploader);
  const pending = chunker.add({ size: 1, arrayBuffer: () => new Promise((resolve) => { first = resolve; }) });
  chunker.add({ size: 1, arrayBuffer: async () => Uint8Array.of(2).buffer });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(frames.length, 0);
  first(Uint8Array.of(1).buffer);
  await pending;
  await chunker.tail;
  assert.deepEqual(frames.map(({ key, frame }) => [key, frame.at(-1)]), [
    ['audio:session_3:model:0', 1],
    ['audio:session_3:model:1', 2],
  ]);
});

test('large recorder blobs split below the relay limit without sequence gaps', async () => {
  const frames = [];
  const chunker = new AudioChunker('session_3', 'mic', { add: (key, frame) => { frames.push({ key, frame }); return true; } });
  await chunker.add(new Blob([new Uint8Array(1024 * 1024)]));
  assert.deepEqual(frames.map(({ key }) => key), [
    'audio:session_3:mic:0',
    'audio:session_3:mic:1',
    'audio:session_3:mic:2',
  ]);
  assert.ok(frames.every(({ frame }) => frame.byteLength < 512 * 1024));
});

test('a full upload queue retains transcript text and its sequence for retry', () => {
  let accepted = false;
  let retry;
  const frames = [];
  const transcript = new TranscriptBatcher('session_5', { add: (key, frame) => { frames.push({ key, frame }); return accepted; } }, { later: (fn) => { retry = fn; return 1; }, cancel: () => {} });
  transcript.add('user', 'keep me', 1);
  transcript.flush();
  accepted = true;
  retry();
  assert.deepEqual(frames.map(({ key }) => key), ['transcript:session_5:0', 'transcript:session_5:0']);
  assert.match(new TextDecoder().decode(frames[1].frame), /keep me/);
});

test('accepted transcript turns emit content-free telemetry', () => {
  const events = [];
  const transcript = new TranscriptBatcher('session_6', { add: () => true }, { onTurn: (side, at) => events.push({ side, at }) });
  transcript.add('user', 'private words', 7);
  transcript.add('model', 'private reply', 8);
  transcript.flush();
  assert.deepEqual(events, [{ side: 'user', at: 7 }, { side: 'model', at: 8 }]);
  assert.doesNotMatch(JSON.stringify(events), /private/);
});

test('retryable storage errors resend while permanent ones release only their matching frame', async () => {
  const sent = [];
  let uploader;
  uploader = new AckUploader(async () => {
    sent.push('sent');
    if (sent.length === 1) queueMicrotask(() => uploader.fail('transcript:session_4:0', true));
    else queueMicrotask(() => uploader.fail('transcript:session_4:0', false));
  }, { pause: async () => {}, timeout: 1000 });
  uploader.add('transcript:session_4:0', Uint8Array.of(1));
  while (uploader.running) await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(sent, ['sent', 'sent']);
});

test('a retryable rejection that arrives while its frame is still sending is retried without an unhandled rejection', async () => {
  const unhandled = [];
  const record = (reason) => unhandled.push(reason);
  process.on('unhandledRejection', record);
  let release;
  const sending = new Promise((resolve) => { release = resolve; });
  const sent = [];
  let uploader;
  uploader = new AckUploader(async () => {
    sent.push('sent');
    if (sent.length === 1) return sending;
    queueMicrotask(() => uploader.ack('transcript:session_5:0'));
  }, { pause: async () => {}, timeout: 1000 });
  uploader.add('transcript:session_5:0', Uint8Array.of(1));
  uploader.fail('transcript:session_5:0', true);
  await new Promise((resolve) => setImmediate(resolve));
  release();
  while (uploader.running) await new Promise((resolve) => setImmediate(resolve));
  process.off('unhandledRejection', record);
  assert.deepEqual(unhandled, []);
  assert.deepEqual(sent, ['sent', 'sent']);
});

test('a frame whose transfer outlasts the acknowledgment timeout settles on its acknowledgment instead of resending forever', async () => {
  const timers = [];
  let release;
  const sent = [];
  let uploader;
  uploader = new AckUploader(async () => {
    sent.push('sent');
    if (sent.length > 1) return new Promise(() => {});
    await new Promise((resolve) => { release = resolve; });
    queueMicrotask(() => uploader.ack('audio:session_6:mic:0'));
  }, { pause: async () => {}, timeout: 1000, later: (run) => timers.push(run), cancel: () => {} });
  uploader.add('audio:session_6:mic:0', Uint8Array.of(1));
  await new Promise((resolve) => setImmediate(resolve));
  for (const run of timers.splice(0)) run();
  assert.equal(timers.length, 0);
  release();
  for (let turn = 0; turn < 10; turn++) await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(sent, ['sent']);
  assert.equal(uploader.running, false);
});

const content = (text) => [{ type: 'input_text', text }];

test('session context appends on the commentary and developer channels', () => {
  for (const channel of ['commentary', 'developer']) assert.deepEqual(contextEvent(channel, 'Hello.'), { type: 'session.context.append', channel, content: content('Hello.') });
  assert.throws(() => contextEvent('instructions', 'Hello.'), /refused Live client event "session.context.append"/);
});

test('the page cannot ask Live to speak a reply', () => {
  assert.throws(() => contextEvent('speakable', 'Four jobs.'), /refused/);
  assert.throws(() => checkedClientEvent({ type: 'delegation.context.append', delegation_item_id: 'item_1', channel: 'speakable', content: content('Four jobs.') }), /refused/);
});

test('one invalid client event would close the call, so the allowlist refuses it before it is sent', () => {
  const valid = { type: 'session.context.append', channel: 'developer', content: content('Hello.') };
  assert.equal(checkedClientEvent(valid), valid);
  for (const type of ['session.instructions.append', 'session.commentary.append', 'response.create', 'session.update']) assert.throws(() => checkedClientEvent({ ...valid, type }), new RegExp(`refused Live client event "${type}"`));
  for (const event of [
    null,
    'session.context.append',
    { ...valid, event_id: 'hub_1' },
    { type: 'delegation.context.append', delegation_item_id: 'item_1', channel: 'speakable', content: content('Hello.'), delegation_id: 'item_1' },
    { type: 'session.context.append', channel: 'speakable' },
    { ...valid, content: content('') },
    { ...valid, content: content('   ') },
    { ...valid, content: 'Hello.' },
    { ...valid, content: [] },
    { ...valid, content: [...content('Hello.'), ...content('Again.')] },
    { ...valid, content: [{ type: 'output_text', text: 'Hello.' }] },
    { ...valid, content: [{ type: 'input_text', text: 'Hello.', extra: true }] },
    { ...valid, content: [{ type: 'input_text', text: 7 }] },
  ]) assert.throws(() => checkedClientEvent(event), /refused Live client event/, JSON.stringify(event));
  assert.throws(() => contextEvent('developer', ''), /refused/);
});

test('a usage limit is reported only when the server sets one', () => {
  for (const event of [{}, { usage_limit: null }, { usage_limit: {} }, { usage_limit: { status: null, reset_seconds: null } }, null]) assert.equal(usageLimit(event), null);
  assert.deepEqual(usageLimit({ usage: { audio_duration_ms: 1 }, usage_limit: { status: 'exhausted', reset_seconds: 120, extra: 1 } }), { status: 'exhausted', reset_seconds: 120 });
  assert.deepEqual(usageLimit({ usage_limit: { reset_seconds: 0 } }), { status: null, reset_seconds: 0 });
});
