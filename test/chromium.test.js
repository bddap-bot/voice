import assert from 'node:assert/strict';
import { execFile, spawn } from 'node:child_process';
import { once } from 'node:events';
import { access, readdir } from 'node:fs/promises';
import { createServer } from 'node:http';
import { join } from 'node:path';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { promisify } from 'node:util';
import { HANG_MS, launchChromium, renderDom } from '../scripts/chromium.mjs';

const execute = promisify(execFile);

async function running(pid, { zombie = false } = {}) {
  const { stdout } = await execute('ps', ['-eo', 'pid=,stat=']);
  return stdout.trim().split('\n').some(line => {
    const [id, state] = line.trim().split(/\s+/);
    return Number(id) === pid && (zombie || !state.startsWith('Z'));
  });
}

async function launchFake(browser) {
  const chrome = await launchChromium({ executable: process.execPath, args: ['-e', browser, '--'] });
  let ended = false;
  chrome.exited.then(() => { ended = true; });
  while (!chrome.stderr.includes('\n')) {
    if (ended) {
      const failure = await chrome.exited;
      await chrome.close();
      throw failure;
    }
    await delay(10);
  }
  return chrome;
}

test('Chromium cleanup waits for every process holding the browser output, even outside its session, then removes its scratch directory', async () => {
  const writer = `
    const fs = require('node:fs'), os = require('node:os'), path = require('node:path');
    const browser = process.ppid, temporary = path.join(os.tmpdir(), 'writer');
    fs.writeFileSync(temporary, 'active');
    let file = 0;
    setInterval(() => { try { fs.writeFileSync(process.argv[1] + '/' + file++, 'active'); } catch {} }, 1);
    process.stderr.write(process.pid + ' ' + browser + ' ' + temporary + '\\n');
    const watch = setInterval(() => { if (process.ppid !== browser) { clearInterval(watch); process.stderr.write('orphaned\\n'); } }, 5);
  `;
  const chrome = await launchFake(`
    require('node:child_process').spawn(process.execPath, ['-e', ${JSON.stringify(writer)}, process.argv[1].split('=')[1]], { detached: true, stdio: ['ignore', 'ignore', 'inherit'] });
    setInterval(() => {}, 1000);
  `);
  let child, released = false, exited = false;
  chrome.exited.then(() => { exited = true; });
  try {
    const [, pid, browser, temporary] = /^(\d+) (\d+) (.+)$/m.exec(chrome.stderr);
    child = Number(pid);
    const closing = chrome.close().then(() => released);
    while (!chrome.stderr.includes('orphaned') || await running(Number(browser), { zombie: true })) await delay(10);
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(exited, false, 'the browser output closed while the writer still held it');
    released = true;
    process.kill(child, 'SIGKILL');
    child = undefined;
    assert.equal(await closing, true, 'cleanup finished while the writer still ran');
    for (const path of [chrome.scratch, temporary]) await assert.rejects(access(path), { code: 'ENOENT' });
  } finally {
    if (child) process.kill(child, 'SIGKILL');
    await chrome.close();
  }
});

test('Chromium shares the launcher process group, so an interrupt reaches it', async () => {
  const chrome = await launchFake(`process.stderr.write(process.pid + '\\n'); setInterval(() => {}, 1000);`);
  const group = async pid => Number((await execute('ps', ['-o', 'pgid=', '-p', String(pid)])).stdout);
  try {
    assert.equal(await group(Number(chrome.stderr)), await group(process.pid));
  } finally {
    await chrome.close();
  }
});

test('Chromium keeps its config, cache and crash database in its own scratch and loads only software Vulkan, so no other browser\'s locks or a gated GPU driver can stall it', async () => {
  const chrome = await launchFake(`const { HOME, XDG_CONFIG_HOME, XDG_CACHE_HOME, TMPDIR, VK_LOADER_DRIVERS_SELECT } = process.env; process.stderr.write(JSON.stringify({ HOME, XDG_CONFIG_HOME, XDG_CACHE_HOME, TMPDIR, VK_LOADER_DRIVERS_SELECT }) + '\\n'); setInterval(() => {}, 1000);`);
  try {
    const { scratch } = chrome;
    assert.deepEqual(JSON.parse(chrome.stderr), { HOME: scratch, XDG_CONFIG_HOME: scratch, XDG_CACHE_HOME: scratch, TMPDIR: scratch, VK_LOADER_DRIVERS_SELECT: '*swiftshader*' });
  } finally {
    await chrome.close();
  }
});

test('Chromium launches past the host-wide slot bound wait until a running browser closes', { timeout: HANG_MS }, async () => {
  const script = `
    import { launchChromium } from ${JSON.stringify(new URL('../scripts/chromium.mjs', import.meta.url).href)};
    import { once } from 'node:events';
    const fake = () => launchChromium({ executable: process.execPath, args: ['-e', 'setInterval(() => {}, 1000)', '--'] });
    const first = await fake();
    process.stderr.write('first launched\\n');
    let second, firstClosed = false, afterFirst;
    const launching = fake().then(chrome => { second = chrome; afterFirst = firstClosed; process.stderr.write('second launched\\n'); });
    await once(process.stdin, 'data');
    const waited = second === undefined;
    await first.close();
    firstClosed = true;
    await launching;
    await second.close();
    process.stdout.write(JSON.stringify({ waited, afterFirst }));
  `;
  const child = spawn(process.execPath, ['--input-type=module', '-e', script], { env: { ...process.env, VOICE_CHROMIUM_SLOTS: '1' }, stdio: ['pipe', 'pipe', 'pipe'] });
  let stdout = '', stderr = '';
  child.stdout.on('data', chunk => { stdout += chunk; });
  child.stderr.on('data', chunk => {
    stderr += chunk;
    if (!child.stdin.writableEnded && /first launched\n[^]*(waiting for one of|second launched)/.test(stderr)) child.stdin.end('waiting\n');
  });
  const [code] = await once(child, 'close');
  assert.equal(code, 0, stderr);
  assert.deepEqual(JSON.parse(stdout), { waited: true, afterFirst: true });
});

test('Chromium cleanup removes the profile when spawning fails', async () => {
  const browser = await launchChromium({ executable: join(process.cwd(), 'missing-chromium') });
  assert.equal((await browser.exited).code, 'ENOENT');
  await browser.close();
  await assert.rejects(access(browser.scratch), { code: 'ENOENT' });
});

async function renderTicking(t, tick) {
  let chrome, server;
  const processes = [];
  const record = async () => { processes.push(...(await chrome.devtools.call('SystemInfo.getProcessInfo')).processInfo); };
  try {
    server = createServer(async (request, response) => {
      if (request.url !== '/tick') return response.end(`<!doctype html><script>addEventListener('load', async () => { for (let ticks = 1; ; ticks++) { await new Promise(resolve => setTimeout(resolve, 1000)); await fetch('/tick'); document.body.dataset.ticks = ticks; } });</script>`);
      await record().catch(() => {});
      tick(response, processes);
    });
    await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
    chrome = await launchChromium({ args: ['--headless=new', '--no-sandbox'] });
    t.mock.timers.enable({ apis: ['setTimeout'] });
    await record();
    const stdout = await renderDom(chrome, `http://127.0.0.1:${server.address().port}/`, { done: 'document.body.dataset.ticks >= 7', virtualTime: { once: 'true', then: '' } });
    assert.ok((await readdir(chrome.scratch)).some(name => /^\.?(org\.chromium\.Chromium|com\.google\.Chrome)\./.test(name)), 'Chromium keeps its temporary files in its scratch directory');
    return { stdout };
  } catch (error) {
    return { error };
  } finally {
    server?.closeAllConnections();
    server?.close();
    if (chrome) {
      await chrome.close();
      await assert.rejects(chrome.devtools.call('Browser.getVersion'), /Chromium closed DevTools/);
      for (const { id } of processes) assert.equal(await running(id), false, `Chromium process ${id} outlives cleanup`);
      await assert.rejects(access(chrome.scratch), { code: 'ENOENT' });
    }
  }
}

test('a page completes its virtual work regardless of elapsed host time between fetches', async (t) => {
  const { stdout, error } = await renderTicking(t, response => { t.mock.timers.tick(600000); response.end(); });
  assert.ifError(error);
  assert.ok(Number(/data-ticks="(\d+)"/.exec(stdout)?.[1]) >= 7, stdout);
});

for (const victim of ['renderer', 'browser']) test(`a page run fails when its ${victim} process dies`, async (t) => {
  const { error } = await renderTicking(t, (response, processes) => {
    for (const { type, id } of processes) if (type === victim) try { process.kill(id, 'SIGKILL'); } catch {}
    response.end();
  });
  assert.match(error?.message, victim === 'renderer' ? /renderer crashed/ : /browser process ended/);
});
