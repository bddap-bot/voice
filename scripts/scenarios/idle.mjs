import { readFile, readdir, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { HANG_MS, SWIFTSHADER } from '../chromium.mjs';
import { drive, root, sleep } from '../drive.mjs';

export const usage = 'OUTPUT [--seconds N] [--settle N] [--variants both,puppet,spotter,neither] [--phrase [--offline]]';
export const options = { seconds: { type: 'string', default: '20', least: 1 }, settle: { type: 'string', default: '6', least: 0 }, variants: { type: 'string', default: 'both,puppet,spotter,neither' }, phrase: { type: 'boolean', default: false }, offline: { type: 'boolean', default: false } };
const TICK = 100;

const harness = `<!doctype html><meta charset="utf-8"><style>body{margin:0;background:#111}canvas{width:100vw;height:100vh;display:block}</style><canvas id="puppet"></canvas>
<script>globalThis.__idle = { frames: 0, events: [], ready: false }; addEventListener('error', (event) => __idle.events.push({ error: String(event.message) })); addEventListener('unhandledrejection', (event) => __idle.events.push({ error: String(event.reason?.stack ?? event.reason) }));</script>
<script type="module">
import { PuppetRuntime } from './puppet.js';
import { constants } from './own-core.js';
import { listenForWake, startWakeSpotter } from './wake.js';
const options = new URLSearchParams(location.search);
if (options.has('puppet')) {
  const runtime = new PuppetRuntime(document.querySelector('#puppet'));
  const draw = runtime.picture.draw.bind(runtime.picture);
  runtime.picture.draw = (...args) => { __idle.frames++; return draw(...args); };
  const [figure, motion] = await Promise.all([fetch('/idle-figure.vrm').then((r) => r.arrayBuffer()), fetch('/idle-motion.json').then((r) => r.arrayBuffer())]);
  if (!await runtime.load(figure)) throw new Error('figure did not load');
  runtime.asleep(true);
  runtime.pose('sit');
  runtime.loadClips(['sit', 'sit-idle'].map((action) => ({ action, bytes: motion })));
}
if (options.has('spotter')) {
  const model = await fetch('/wake-demo.json').then((r) => r.json());
  const heard = (resolve) => (event) => { __idle.events.push(event); if (event.ready) resolve(); };
  if (options.has('phrase')) {
    const { audio } = await fetch('/wake-phrase.json').then((r) => r.json());
    const samples = Float32Array.from(new Int16Array(Uint8Array.from(atob(audio), (c) => c.charCodeAt(0)).buffer), (sample) => sample / 32767);
    const offline = options.has('offline');
    const context = offline ? new OfflineAudioContext(1, samples.length + constants.rate, constants.rate) : new AudioContext({ sampleRate: constants.rate });
    const buffer = context.createBuffer(1, samples.length + constants.rate, constants.rate);
    buffer.copyToChannel(samples, 0);
    const source = context.createBufferSource();
    source.buffer = buffer;
    if (offline) {
      await new Promise((resolve) => listenForWake(context, source, heard(resolve), model));
      source.start();
      context.startRendering();
    } else {
      source.loop = true;
      const destination = context.createMediaStreamDestination();
      source.connect(destination);
      await new Promise((resolve) => startWakeSpotter(destination.stream, heard(resolve), model));
      source.start();
    }
  } else {
    const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
    await new Promise((resolve) => startWakeSpotter(stream, heard(resolve), model));
  }
}
__idle.ready = true;
</script>`;

async function readOrNull(file) { try { return await readFile(file, 'utf8'); } catch { return null; } }

async function descendants(scratch) {
  const processes = [];
  for (const name of await readdir('/proc')) {
    if (!/^\d+$/.test(name)) continue;
    const [text, cmdline] = await Promise.all([readOrNull(`/proc/${name}/stat`), readOrNull(`/proc/${name}/cmdline`)]);
    if (!text || !cmdline) continue;
    processes.push({ pid: Number(name), ppid: Number(text.slice(text.lastIndexOf(')') + 2).split(' ')[1]), cmdline: cmdline.split(/[\0 ]/) });
  }
  const browser = processes.find((each) => each.cmdline.includes(`--user-data-dir=${scratch}`) && !each.cmdline.some((arg) => arg.startsWith('--type=')));
  const family = new Set([browser.pid]);
  for (let grew = true; grew;) {
    grew = false;
    for (const each of processes) if (!family.has(each.pid) && family.has(each.ppid)) { family.add(each.pid); grew = true; }
  }
  return processes.filter((each) => family.has(each.pid)).map((each) => {
    const type = each.cmdline.find((arg) => arg.startsWith('--type='))?.slice(7) ?? 'browser';
    const sub = each.cmdline.find((arg) => arg.startsWith('--utility-sub-type='))?.slice(19).split('.')[0];
    return { pid: each.pid, kind: sub ? `${type}:${sub}` : type };
  });
}

async function threadTicks(processes) {
  const ticks = new Map();
  for (const { pid, kind } of processes) {
    let tasks = [];
    try { tasks = await readdir(`/proc/${pid}/task`); } catch { continue; }
    for (const tid of tasks) {
      const [text, comm, status] = await Promise.all([readOrNull(`/proc/${pid}/task/${tid}/stat`), readOrNull(`/proc/${pid}/task/${tid}/comm`), readOrNull(`/proc/${pid}/task/${tid}/status`)]);
      if (!text || !comm || !status) continue;
      const fields = text.slice(text.lastIndexOf(')') + 2).split(' ');
      ticks.set(tid, { key: `${kind} ${Number(tid) === pid ? 'main' : comm.trim().replace(/\d+$/, '#')}`, cpu: Number(fields[11]) + Number(fields[12]), wakes: Number(/voluntary_ctxt_switches:\s*(\d+)/.exec(status)[1]) });
    }
  }
  return ticks;
}

// Opens the harness with `query` and waits until it is ready, or fails with what it reported.
async function harnessed(query, scenario) {
  const files = { '/idle.html': harness };
  for (const [url, file] of Object.entries({ '/idle-figure.vrm': 'vr/golden/figure.vrm', '/idle-motion.json': 'vr/golden/idle.json', '/wake-demo.json': 'scripts/wake-demo.json', '/wake-phrase.json': 'test/fixtures/wake-phrase.json' })) files[url] = await readFile(path.join(root, file));
  return drive({ files, viewport: { width: 412, height: 915 }, flags: SWIFTSHADER }, async ({ url, chrome, call, evaluate }) => {
    const until = async (expression, what) => {
      for (const deadline = Date.now() + HANG_MS; Date.now() < deadline; await sleep(200)) {
        const [value, error] = await evaluate(`[${expression}, globalThis.__idle?.events.find((event) => event.error)?.error]`).catch(() => []);
        if (error) throw new Error(error);
        if (value) return value;
      }
      throw new Error(`timeout: ${what}`);
    };
    await call('Page.navigate', { url: `${url}idle.html?${query}` });
    await until('globalThis.__idle?.ready', 'the harness ready');
    return scenario({ chrome, evaluate, until });
  });
}

const VARIANTS = { both: 'puppet&spotter', puppet: 'puppet', spotter: 'spotter', neither: '' };
const measure = (variant, seconds, settle) => harnessed(VARIANTS[variant], async ({ chrome, evaluate }) => {
  await sleep(settle * 1000);
  const processes = await descendants(chrome.scratch);
  const before = await threadTicks(processes);
  const framesBefore = await evaluate('__idle.frames');
  const started = performance.now();
  await sleep(seconds * 1000);
  const after = await threadTicks(processes);
  const elapsed = (performance.now() - started) / 1000;
  const frames = (await evaluate('__idle.frames')) - framesBefore;
  const errors = await evaluate('__idle.events.filter((event) => event.error).map((event) => event.error)');
  if (errors.length) throw new Error(`${variant}: ${errors.join('; ')}`);
  const threads = {};
  for (const [tid, { key, cpu, wakes }] of after) {
    const was = before.get(tid) ?? { cpu: 0, wakes: 0 };
    const total = threads[key] ?? { cpu: 0, wakes: 0 };
    threads[key] = { cpu: total.cpu + (cpu - was.cpu) * 1000 / TICK / elapsed, wakes: total.wakes + (wakes - was.wakes) / elapsed };
  }
  const groups = {
    main: (key) => key === 'renderer main',
    wakeWorker: (key) => key === 'renderer DedicatedWorker',
    audio: (key) => key.startsWith('utility:audio') || /^renderer (Realtime AudioW|AudioInputDevic|AudioOutputDevi)/.test(key),
    gpu: (key) => key.startsWith('gpu-process'),
    total: () => true,
  };
  const sum = (field) => Object.fromEntries(Object.entries(groups).map(([name, test]) => [name, Number(Object.entries(threads).filter(([key]) => test(key)).reduce((total, [, value]) => total + value[field], 0).toFixed(1))]));
  const cpuMsPerSecond = sum('cpu');
  return { variant, seconds: Number(elapsed.toFixed(1)), fps: Number((frames / elapsed).toFixed(1)), gpuMsPerFrame: frames ? Number((cpuMsPerSecond.gpu / (frames / elapsed)).toFixed(2)) : null, cpuMsPerSecond, wakesPerSecond: sum('wakes') };
});

const phraseHeard = (offline) => harnessed(offline ? 'spotter&phrase&offline' : 'puppet&spotter&phrase', async ({ until }) => {
  const started = performance.now();
  const wake = await until('globalThis.__idle.events.find((event) => event.wake)', 'the wake phrase');
  return { ...wake, seconds: Number(((performance.now() - started) / 1000).toFixed(1)) };
});

export async function run({ output, seconds, settle, variants, phrase, offline }) {
  const unknown = variants.split(',').find((variant) => !Object.hasOwn(VARIANTS, variant));
  if (unknown !== undefined) throw new Error(`no variant ${JSON.stringify(unknown)}`);
  if (offline && !phrase) throw new Error('--offline renders the phrase, so it needs --phrase');
  const rows = [];
  if (phrase) rows.push({ phrase: await phraseHeard(offline) });
  else for (const variant of variants.split(',')) rows.push(await measure(variant, seconds, settle));
  const lines = rows.map((row) => JSON.stringify(row)).join('\n');
  await writeFile(path.join(output, 'idle.jsonl'), `${lines}\n`);
  console.log(lines);
  return [];
}
