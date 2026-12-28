// Checks that the page's mouth stands as the overlay's does at every 75th of a second of one phrase of speech, a `speech`
// frame's as the server sends it: the page decodes it and plays it through its worklet a quantum at a time, and takes the
// row it steps a figure by.
//
// usage: mouth-parity.mjs [FRAME.json]
//
// The page is the one `npm run build` left in docs/; the overlay is the binary $VOICE_VR names, else the one vr/default.nix
// builds. It prints the visemes heard, the steps at which they part and the furthest two openings part, and fails past
// 0.001 or where a viseme parts.
import { execFileSync } from 'node:child_process';
import { readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import path from 'node:path';
import { launchChromium, openPage } from './chromium.mjs';
import { overlay } from '../test/avatar-core.js';

const QUANTUM = 128;
const STEP = 640;
const here = (name) => new URL(`../${name}`, import.meta.url).pathname;
const file = process.argv[2] ?? here('vr/golden/speech.json');
const native = JSON.parse(execFileSync(overlay(), ['mouth', file], { encoding: 'utf8' }));

const server = createServer(async (request, response) => {
  const type = { '.js': 'text/javascript', '.wasm': 'application/wasm', '.json': 'application/json' }[path.extname(request.url)] ?? 'text/html';
  response.setHeader('content-type', type);
  if (request.url === '/') return response.end('<!doctype html>');
  try { response.end(await readFile(request.url === '/speech.json' ? file : here(`docs${request.url}`))); } catch { response.writeHead(404).end(); }
});
await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
let page;
const chrome = await launchChromium({ args: ['--headless=new', '--no-sandbox'] });
try {
  const { call, evaluate } = await openPage(chrome.devtools.call);
  await call('Page.navigate', { url: `http://127.0.0.1:${server.address().port}/` });
  while (!await evaluate(`location.protocol === 'http:' && document.readyState === 'complete'`));
  page = await evaluate(`(async () => {
    const { decodeSpeech, LivePlayback } = await import('/live-playback.js');
    const { bytes } = await import('/own-core.js');
    const { PuppetRuntime } = await import('/puppet.js');
    const samples = await decodeSpeech((await (await fetch('/speech.json')).json()).audio);
    let row, worklet, processor;
    const runtime = Object.assign(Object.create(PuppetRuntime.prototype), {
      acts: [], gazePoint: [0, 0, 0], picture: { draw() {} }, figure: { row: (given) => given, step: (given) => { row = given; } },
    });
    globalThis.sampleRate = 48000;
    globalThis.AudioWorkletProcessor = class { port = { postMessage: (data) => playback.node.port.onmessage({ data }) }; };
    globalThis.registerProcessor = (_, processor) => { worklet = processor; };
    await import('/playback-worklet.js');
    const playback = new LivePlayback((error) => { throw error; }, null, { onMouth: (mouth) => runtime.speak(mouth) });
    // The window has the one thread, so the worklet runs on it.
    globalThis.AudioContext = class {
      state = 'running';
      audioWorklet = { addModule: async () => {} };
      createMediaStreamDestination() { return { stream: null }; }
      async resume() {}
    };
    globalThis.AudioWorkletNode = class {
      port = { postMessage: (data) => processor.port.onmessage({ data }) };
      constructor(context, name, options) { processor = new worklet(options); }
      connect() {}
    };
    runtime.mouth = { open: 0, viseme: 0 };
    await playback.attach();
    playback.play(samples);
    const output = new Float32Array(${QUANTUM});
    const stood = [];
    for (let at = 0; at < Math.floor((samples.length + 48000) / ${STEP}); at++) {
      for (let played = 0; played < ${STEP}; played += ${QUANTUM}) processor.process([], [[output]]);
      runtime.show(0);
      stood.push([row.mouth, row.viseme]);
    }
    return stood;
  })()`);
} finally {
  await chrome.close();
  server.close();
}
if (page.length !== native.length) throw new Error(`the page takes ${page.length} steps, the overlay ${native.length}`);
const parted = native.flatMap(([, viseme], at) => viseme === page[at][1] ? [] : [[at, viseme, page[at][1]]]);
const furthest = Math.max(...native.map(([open], at) => Math.abs(open - page[at][0])));
const visemes = [...new Set(native.map(([, viseme]) => viseme))].sort((a, b) => a - b);
console.log(JSON.stringify({ steps: native.length, visemes, widest: Math.max(...native.map(([open]) => open)), parted, furthest }));
if (parted.length || !(furthest <= 1e-3)) {
  console.error('the page and the overlay part');
  process.exit(1);
}
