// One instance of the conversation's logic, vr/core built for WebAssembly. Samples and text go in with `give` and `tell`, a call runs on them, and `taken`, `text` and `json` read what it handed back.
export class Core {
  constructor(module) {
    this.calls = new WebAssembly.Instance(module).exports;
  }
  call(name, ...args) {
    try {
      return this.calls[name](...args);
    } catch (error) {
      throw globalThis.TextDecoder && this.calls.text_length() ? new Error(this.text(), { cause: error }) : error;
    }
  }
  give(samples) {
    const at = this.calls.samples(samples.length);
    new Float32Array(this.calls.memory.buffer, at, samples.length).set(samples);
    return this;
  }
  tell(value) {
    const bytes = new TextEncoder().encode(JSON.stringify(value));
    const at = this.calls.words(bytes.length);
    new Uint8Array(this.calls.memory.buffer, at, bytes.length).set(bytes);
    return this;
  }
  taken(length) {
    return new Float32Array(this.calls.memory.buffer, this.calls.given(), length).slice();
  }
  text() {
    return new TextDecoder().decode(new Uint8Array(this.calls.memory.buffer, this.calls.text(), this.calls.text_length()));
  }
  json() {
    return JSON.parse(this.text());
  }
  // Does an act of the conversation; the answer says what follows, with the samples to play.
  converse(act, samples = []) {
    const count = this.give(samples).tell(act).call('converse');
    return { ...this.json(), play: this.taken(count) };
  }
  includesPhrase(text, phrase) {
    return Boolean(this.tell([text, phrase]).call('includes_phrase'));
  }
  constants() {
    this.call('constants');
    return this.json();
  }
}

export async function coreBytes() {
  const file = new URL('./core.wasm', import.meta.url);
  if (file.protocol === 'file:') return globalThis.process.getBuiltinModule('node:fs').readFileSync(file);
  const response = await fetch(file);
  if (!response.ok) throw new Error(`core download failed: ${response.status}`);
  return response.arrayBuffer();
}

export const openCore = async (bytes) => new Core(await WebAssembly.compile(bytes ?? await coreBytes()));
