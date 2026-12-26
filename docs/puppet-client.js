const decoder = new TextDecoder();

function line(bytes, start = 0) {
  const end = bytes.indexOf(10, start);
  return end < 0 ? [decoder.decode(bytes.subarray(start)), bytes.length] : [decoder.decode(bytes.subarray(start, end)), end + 1];
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  // Awaited only once the send settles; handled now so an earlier rejection is not reported as unhandled.
  promise.catch(() => {});
  return { promise, resolve, reject };
}

export const CACHE = 'voice-assets';
const ENCODINGS = ['br', 'gzip'].filter((encoding) => {
  try { new DecompressionStream(encoding); return true; } catch { return false; }
});

export class PuppetChannel {
  constructor(send, cache = caches, cacheScope = () => '', transferTimeout = 30000) {
    this.send = send;
    this.cacheStorage = cache;
    this.cacheScope = cacheScope;
    this.transferTimeout = transferTimeout;
    this.catalogWaiter = null;
    this.clipCatalogWaiter = null;
    this.selectionWaiter = null;
    this.transfers = new Map();
    this.transferTail = Promise.resolve();
    this.epoch = 0;
  }
  async catalog() {
    if (this.catalogWaiter) return this.catalogWaiter.promise;
    const waiter = deferred();
    this.catalogWaiter = waiter;
    try {
      await this.send('puppets');
      return await waiter.promise;
    } finally {
      if (this.catalogWaiter === waiter) this.catalogWaiter = null;
    }
  }
  async select(id) {
    const waiter = { ...deferred(), id };
    if (this.selectionWaiter) throw new Error('another puppet selection is pending');
    this.selectionWaiter = waiter;
    try {
      await this.send(`puppet-select\n${JSON.stringify({ id })}`);
      return await waiter.promise;
    }
    finally { if (this.selectionWaiter === waiter) this.selectionWaiter = null; }
  }
  async clips() {
    if (this.clipCatalogWaiter) return this.clipCatalogWaiter.promise;
    const waiter = deferred();
    this.clipCatalogWaiter = waiter;
    try {
      await this.send('clips');
      return await waiter.promise;
    } finally {
      if (this.clipCatalogWaiter === waiter) this.clipCatalogWaiter = null;
    }
  }
  motionBytes({ motion }) {
    return this.kept(motion.contentHash);
  }
  // The file the overlay wears an avatar from: its exporter file where the catalog serves one.
  avatarBytes({ contentHash, exporter }) {
    return this.kept(exporter?.contentHash ?? contentHash);
  }
  // An asset the device keeps, fetched after those asked for before it.
  kept(contentHash) {
    const epoch = this.epoch;
    const operation = this.transferTail.then(async () => {
      const cache = await this.cacheStorage.open(CACHE);
      const request = new Request(new URL(`.private-assets/${encodeURIComponent(this.cacheScope())}/${contentHash}`, location.href));
      const saved = await cache.match(request);
      if (epoch !== this.epoch) throw new Error('connection replaced');
      if (saved) return saved.arrayBuffer();
      const bytes = await this.asset(contentHash);
      cache.put(request, new Response(bytes)).catch(() => {});
      return bytes;
    });
    this.transferTail = operation.catch(() => {});
    return operation;
  }
  async asset(contentHash) {
    const underway = this.transfers.get(contentHash);
    if (underway) return underway.waiting.promise;
    const waiting = deferred();
    const transfer = { contentHash, start: null, total: 0, chunks: [], waiting, timer: null };
    transfer.progress = () => {
      clearTimeout(transfer.timer);
      transfer.timer = setTimeout(() => waiting.reject(new Error('asset transfer timed out')), this.transferTimeout);
    };
    this.transfers.set(contentHash, transfer);
    transfer.progress();
    try {
      await this.send(`asset\n${JSON.stringify({ contentHash, encodings: ENCODINGS })}`);
      return await waiting.promise;
    } catch (error) {
      waiting.reject(error);
      throw error;
    } finally {
      this.finish(transfer);
    }
  }
  finish(transfer) {
    clearTimeout(transfer.timer);
    if (this.transfers.get(transfer.contentHash) === transfer) this.transfers.delete(transfer.contentHash);
  }
  abandon(transfer, message) {
    this.finish(transfer);
    transfer.waiting.reject(new Error(message));
  }
  receiveAsset(step, bytes, offset) {
    const [head, body] = line(bytes, offset);
    const value = step === 'start' || step === 'error' ? JSON.parse(head) : { contentHash: head };
    const transfer = this.transfers.get(value.contentHash);
    if (!transfer) return;
    if (step === 'error') return this.abandon(transfer, value.message);
    if (step === 'start') {
      if (transfer.start || ![value.size, value.originalSize].every((size) => Number.isSafeInteger(size) && size > 0) || !['identity', ...ENCODINGS].includes(value.encoding)) return this.abandon(transfer, 'invalid asset transfer');
      transfer.start = value;
      return transfer.progress();
    }
    // Left from a transfer of the same asset given up here before; the server sends it again after these.
    if (!transfer.start) return transfer.progress();
    const { size, originalSize, encoding } = transfer.start;
    if (step === 'chunk') {
      const chunk = bytes.slice(body);
      transfer.total += chunk.length;
      if (transfer.total > size) return this.abandon(transfer, 'asset exceeds its advertised size');
      transfer.chunks.push(chunk);
      return transfer.progress();
    }
    if (transfer.total !== size) return this.abandon(transfer, 'incomplete asset transfer');
    this.finish(transfer);
    const whole = async () => {
      const sent = new Blob(transfer.chunks);
      const decoded = await (encoding === 'identity' ? sent : new Response(sent.stream().pipeThrough(new DecompressionStream(encoding)))).arrayBuffer();
      const hash = Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256', decoded)), (byte) => byte.toString(16).padStart(2, '0')).join('');
      if (decoded.byteLength !== originalSize || hash !== transfer.contentHash) throw new Error('the asset is not the one asked for');
      return decoded;
    };
    transfer.waiting.resolve(whole());
  }
  async receive(raw) {
    const bytes = raw instanceof Uint8Array ? raw : new Uint8Array(raw);
    const [verb, offset] = line(bytes);
    const step = /^asset-(start|chunk|end|error)$/.exec(verb)?.[1];
    if (step) {
      this.receiveAsset(step, bytes, offset);
      return true;
    }
    if (!verb.startsWith('puppet') && !verb.startsWith('clips')) return false;
    if (verb === 'clips') {
      const waiter = this.clipCatalogWaiter;
      this.clipCatalogWaiter = null;
      waiter?.resolve(JSON.parse(decoder.decode(bytes.subarray(offset))));
      return true;
    }
    if (verb === 'clips-error') {
      const waiter = this.clipCatalogWaiter;
      this.clipCatalogWaiter = null;
      waiter?.reject(new Error(JSON.parse(decoder.decode(bytes.subarray(offset))).message));
      return true;
    }
    if (verb === 'puppets') {
      const waiter = this.catalogWaiter;
      this.catalogWaiter = null;
      waiter?.resolve(JSON.parse(decoder.decode(bytes.subarray(offset))));
      return true;
    }
    if (verb === 'puppets-error') {
      const waiter = this.catalogWaiter;
      this.catalogWaiter = null;
      waiter?.reject(new Error(JSON.parse(decoder.decode(bytes.subarray(offset))).message));
      return true;
    }
    if (verb === 'puppet-selected' || verb === 'puppet-select-error') {
      const value = JSON.parse(decoder.decode(bytes.subarray(offset)));
      if (verb === 'puppet-selected' && value.id === this.selectionWaiter?.id) this.selectionWaiter.resolve(value.id);
      else if (verb === 'puppet-selected') this.selectionWaiter?.reject(new Error('puppet selection did not match'));
      else this.selectionWaiter?.reject(new Error(value.message));
      return true;
    }
    return true;
  }
  fail(error) {
    this.epoch++;
    this.catalogWaiter?.reject(error);
    this.clipCatalogWaiter?.reject(error);
    this.selectionWaiter?.reject(error);
    for (const transfer of this.transfers.values()) transfer.waiting.reject(error);
    this.transfers.clear();
    this.catalogWaiter = null;
    this.clipCatalogWaiter = null;
    this.selectionWaiter = null;
  }
  clearCache() {
    return this.cacheStorage.delete(CACHE);
  }
}
