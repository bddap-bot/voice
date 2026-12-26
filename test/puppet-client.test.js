import assert from 'node:assert/strict';
import test from 'node:test';
import { createHash } from 'node:crypto';
import { gzipSync } from 'node:zlib';
import { readFileSync } from 'node:fs';
import { CACHE, PuppetChannel } from '../docs/puppet-client.js';

globalThis.location = new URL('https://example.test/voice/');
const encoder = new TextEncoder();
const settle = () => new Promise(setImmediate);
const puppetFrame = (verb, body = '') => encoder.encode(`${verb}\n${body}`);

function cacheStorage() {
  const entries = new Map();
  return {
    entries,
    async open() {
      return {
        async match(request) { return entries.get(request.url)?.clone(); },
        async put(request, response) { entries.set(request.url, response.clone()); },
      };
    },
    async delete() { entries.clear(); return true; },
  };
}

const hashed = (bytes) => createHash('sha256').update(bytes).digest('hex');
const started = (contentHash, sent, originalSize, encoding) => puppetFrame('asset-start', JSON.stringify({ contentHash, size: sent.length, originalSize, encoding }));
const chunkOf = (contentHash, bytes) => Buffer.concat([encoder.encode(`asset-chunk\n${contentHash}\n`), bytes]);
const request = (contentHash) => `asset\n${JSON.stringify({ contentHash, encodings: ['gzip'] })}`;

async function deliver(channel, bytes, { contentHash = hashed(bytes), encoding = 'gzip' } = {}) {
  const sent = encoding === 'gzip' ? gzipSync(bytes) : bytes;
  await channel.receive(started(contentHash, sent, bytes.length, encoding));
  await channel.receive(chunkOf(contentHash, sent));
  await channel.receive(puppetFrame('asset-end', contentHash));
}

const [ONE, TWO] = [Uint8Array.of(0, 128, 255, 1, 2, 3), Uint8Array.of(9)];
const avatar = (bytes) => ({ id: '42', contentHash: hashed(bytes) });

test('private avatar bytes are checked, cached, and selected separately', async () => {
  const sent = [];
  const channel = new PuppetChannel(async (value) => sent.push(value), cacheStorage());
  const catalogPromise = channel.catalog();
  assert.deepEqual(sent, ['puppets']);
  await channel.receive(puppetFrame('puppets', JSON.stringify({ active: '42', avatars: [{ id: '42' }] })));
  assert.deepEqual(await catalogPromise, { active: '42', avatars: [{ id: '42' }] });
  const bytes = channel.avatarBytes(avatar(ONE));
  await settle();
  assert.equal(sent.at(-1), request(hashed(ONE)));
  await deliver(channel, ONE);
  assert.deepEqual(new Uint8Array(await bytes), ONE);
  await settle();
  assert.deepEqual(new Uint8Array(await channel.avatarBytes(avatar(ONE))), ONE);
  assert.equal(sent.length, 2);
});

test('the device keeps assets apart by authenticated endpoint', async () => {
  const cache = cacheStorage();
  let scope = 'first';
  const channel = new PuppetChannel(async () => {}, cache, () => scope);
  for (scope of ['first', 'second']) {
    const bytes = channel.avatarBytes(avatar(ONE));
    await settle();
    await deliver(channel, ONE);
    await bytes;
    await settle();
  }
  assert.equal(cache.entries.size, 2);
});

test('an avatar comes from its exporter file where the catalog serves one, and a clip from its motion', async () => {
  const sent = [];
  const channel = new PuppetChannel(async (value) => sent.push(value), cacheStorage());
  const figure = channel.avatarBytes({ ...avatar(TWO), exporter: { contentHash: hashed(ONE) } });
  const motion = channel.motionBytes({ name: 'idle.fbx', contentHash: 'authored', motion: { contentHash: hashed(TWO) } });
  await settle();
  assert.deepEqual(sent, [request(hashed(ONE))], 'one kept asset is fetched at a time');
  await deliver(channel, ONE, { encoding: 'identity' });
  assert.deepEqual(new Uint8Array(await figure), ONE);
  await settle();
  await deliver(channel, TWO);
  assert.deepEqual(new Uint8Array(await motion), TWO);
});

test('a picture asked for beside a kept asset arrives first, once for two who ask, and is not kept', async () => {
  const sent = [];
  const cache = cacheStorage();
  const channel = new PuppetChannel(async (value) => sent.push(value), cache);
  const figure = channel.avatarBytes(avatar(ONE));
  await settle();
  await channel.receive(started(hashed(ONE), ONE, ONE.length, 'identity'));
  const pictures = [channel.asset(hashed(TWO)), channel.asset(hashed(TWO))];
  await deliver(channel, TWO, { encoding: 'identity' });
  for (const picture of pictures) assert.deepEqual(new Uint8Array(await picture), TWO);
  assert.deepEqual(sent, [request(hashed(ONE)), request(hashed(TWO))]);
  assert.equal(cache.entries.size, 0);
  await channel.receive(chunkOf(hashed(ONE), ONE));
  await channel.receive(puppetFrame('asset-end', hashed(ONE)));
  assert.deepEqual(new Uint8Array(await figure), ONE);
});

test('a faulty or refused transfer fails only itself and is never kept', async () => {
  const cache = cacheStorage();
  const channel = new PuppetChannel(async () => {}, cache);
  const hash = hashed(ONE);
  const start = started(hash, ONE, ONE.length, 'identity');
  const end = puppetFrame('asset-end', hash);
  for (const [frames, fault] of [
    [[start, chunkOf(hash, ONE.subarray(1)), end], /incomplete/],
    [[start, chunkOf(hash, ONE), chunkOf(hash, TWO)], /exceeds its advertised size/],
    [[start, chunkOf(hash, Uint8Array.from(ONE).reverse()), end], /not the one asked for/],
    [[started(hash, ONE, ONE.length, 'gzip'), chunkOf(hash, ONE), end], Error],
    [[chunkOf(hash, TWO), end, start, chunkOf(hash, TWO), chunkOf(hash, ONE)], /exceeds its advertised size/],
    [[start, start], /invalid asset transfer/],
    [[started(hash, ONE, ONE.length, 'zstd')], /invalid asset transfer/],
    [[puppetFrame('asset-error', JSON.stringify({ contentHash: hash, message: 'no such asset' }))], /no such asset/],
  ]) {
    const refused = assert.rejects(channel.avatarBytes(avatar(ONE)), fault);
    await settle();
    for (const frame of frames) assert.equal(await channel.receive(frame), true);
    await refused;
  }
  assert.equal(cache.entries.size, 0);
  const whole = channel.avatarBytes(avatar(ONE));
  await settle();
  await deliver(channel, ONE);
  assert.deepEqual(new Uint8Array(await whole), ONE);
});

test('a slow transfer that keeps arriving outlives the stall timeout, and one that stalls frees the next', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const channel = new PuppetChannel(async () => {}, cacheStorage(), () => '', 20);
  const slow = channel.avatarBytes(avatar(ONE));
  await settle();
  await channel.receive(started(hashed(ONE), ONE, ONE.length, 'identity'));
  for (const byte of ONE) {
    t.mock.timers.tick(12);
    await channel.receive(chunkOf(hashed(ONE), Uint8Array.of(byte)));
  }
  await channel.receive(puppetFrame('asset-end', hashed(ONE)));
  assert.deepEqual(new Uint8Array(await slow), ONE);
  const stalled = assert.rejects(channel.avatarBytes(avatar(TWO)), /asset transfer timed out/);
  await settle();
  t.mock.timers.tick(20);
  await stalled;
  await deliver(channel, TWO);
  const next = channel.avatarBytes(avatar(TWO));
  await settle();
  await deliver(channel, TWO);
  assert.deepEqual(new Uint8Array(await next), TWO);
});

test('the service worker keeps the assets the device keeps', () => {
  assert.match(readFileSync(new URL('../docs/sw.js', import.meta.url), 'utf8'), new RegExp(`^const KEPT = .*'${CACHE}'`, 'm'));
});

test('selection acknowledges the requested puppet and rejects overlap', async () => {
  const sent = [];
  const channel = new PuppetChannel(async (value) => sent.push(value), cacheStorage());
  const first = channel.select('1');
  await settle();
  assert.deepEqual(sent, ['puppet-select\n{"id":"1"}']);
  await assert.rejects(channel.select('2'), /another puppet selection is pending/);
  await channel.receive(puppetFrame('puppet-selected', '{"id":"1"}'));
  assert.equal(await first, '1');
});

test('failed sends release each request slot', async () => {
  const channel = new PuppetChannel(async () => { throw new Error('offline'); }, cacheStorage());
  await assert.rejects(channel.catalog(), /offline/);
  await assert.rejects(channel.catalog(), /offline/);
  await assert.rejects(channel.avatarBytes(avatar(TWO)), /offline/);
  await assert.rejects(channel.avatarBytes(avatar(TWO)), /offline/);
  await assert.rejects(channel.select('8'), /offline/);
  await assert.rejects(channel.select('8'), /offline/);
});

test('a cache quota failure still returns the verified download', async () => {
  const cache = { open: async () => ({ match: async () => null, put: async () => { throw new Error('quota'); } }) };
  const sent = [];
  const channel = new PuppetChannel(async (value) => sent.push(value), cache);
  const result = channel.avatarBytes(avatar(TWO));
  await settle();
  await deliver(channel, TWO);
  assert.deepEqual(new Uint8Array(await result), Uint8Array.of(9));
});

test('connection replacement cancels a download before its delayed cache lookup can send', async () => {
  let release;
  const delayed = new Promise((resolve) => { release = resolve; });
  const sent = [];
  const cache = { open: async () => ({ match: async () => { await delayed; return null; } }) };
  const channel = new PuppetChannel(async (value) => sent.push(value), cache);
  const result = channel.avatarBytes(avatar(ONE));
  await settle();
  channel.fail(new Error('connection replaced'));
  release();
  await assert.rejects(result, /connection replaced/);
  assert.deepEqual(sent, []);
});

test('connection replacement cancels a transfer waiting in the queue', async () => {
  const sent = [];
  const channel = new PuppetChannel(async (value) => sent.push(value), cacheStorage());
  const first = channel.avatarBytes(avatar(ONE));
  const second = channel.avatarBytes(avatar(TWO));
  await settle();
  channel.fail(new Error('connection replaced'));
  await assert.rejects(first, /connection replaced/);
  await assert.rejects(second, /connection replaced/);
  assert.deepEqual(sent, [request(hashed(ONE))]);
});

test('a connection lost while a request is still sending rejects it without an unhandled rejection', async () => {
  const unhandled = [];
  const record = (reason) => unhandled.push(reason);
  process.on('unhandledRejection', record);
  let release;
  const sending = new Promise((resolve) => { release = resolve; });
  const channel = new PuppetChannel(() => sending, cacheStorage());
  const rejected = [channel.catalog(), channel.select('1'), channel.clips(), channel.avatarBytes(avatar(ONE))].map((request) => assert.rejects(request, /relay closed/));
  await settle();
  channel.fail(new Error('relay closed'));
  await settle();
  release();
  await Promise.all(rejected);
  process.off('unhandledRejection', record);
  assert.deepEqual(unhandled, []);
});
