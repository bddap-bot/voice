import { readFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { HANG_MS, launchChromium, livePageArgs, openPage } from './chromium.mjs';
import { servePage } from './dev.mjs';

export const root = path.resolve(fileURLToPath(new URL('..', import.meta.url)));
export const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// Serves this checkout's page, with `files` in place of or beside its own, to one headless Chromium and hands the open tab to `scenario`. `inject` runs before the page's scripts in every document. With `limit`, a run still going after that long fails and names the step it was in.
export async function drive({ config, files, viewport = { width: 1280, height: 800 }, flags = [], inject, limit }, scenario) {
  const server = await servePage({ config, files, port: 0 });
  const errors = [], failedLoads = [];
  let chrome, timer, doing = 'browser setup';
  try {
    chrome = await launchChromium({ args: [...livePageArgs(viewport), ...flags] });
    const { promise: broken, reject: fail } = Promise.withResolvers();
    broken.catch(() => {});
    chrome.exited.then(fail);
    if (limit) timer = setTimeout(() => fail(new Error(`never completed: ${doing}; ${chrome.stderr}`)), limit);
    const { sessionId, call, evaluate } = await openPage(chrome.devtools.call);
    chrome.devtools.listen(({ method, params, sessionId: from }) => {
      if (method === 'Inspector.targetCrashed' && from === sessionId) fail(new Error(`Chromium renderer crashed: ${chrome.stderr}`));
      else if (method === 'Runtime.exceptionThrown') errors.push(params.exceptionDetails.exception?.description ?? params.exceptionDetails.text);
      else if (method === 'Runtime.consoleAPICalled' && params.type === 'error') errors.push(params.args.map((value) => value.value ?? value.description).join(' '));
      else if (method === 'Network.responseReceived' && params.response.status >= 400) failedLoads.push(`${params.response.status} ${params.response.url}`);
    });
    for (const domain of ['Inspector', 'Page', 'Runtime', 'Network']) await call(`${domain}.enable`);
    if (inject) await call('Page.addScriptToEvaluateOnNewDocument', { source: inject });

    const until = async (expression, what, ms = HANG_MS) => {
      doing = what;
      for (const deadline = Date.now() + ms; Date.now() < deadline; await sleep(100)) if (await evaluate(expression).catch(() => false)) return;
      throw new Error(`timeout: ${what}`);
    };
    const initialStatus = /<span id="status">([^<]*)</.exec(await readFile(path.join(root, 'docs/index.html'), 'utf8'))[1];
    // Waits until a document no older than `since` has connected and can be tapped.
    const connected = async (since) => {
      doing = 'page readiness';
      for (;; await sleep(100)) {
        const shown = await evaluate(`({ fresh: performance.timeOrigin >= ${since}, ready: document.querySelector('#puppet')?.getAttribute('aria-disabled') === 'false', status: document.querySelector('#status')?.textContent, failed: document.querySelector('#status')?.classList.contains('err') })`).catch(() => ({}));
        const waited = Date.now() - since;
        if (waited > HANG_MS) throw new Error(`the page was not ready: ${shown.status}`);
        if (!shown.fresh) continue;
        if (shown.ready) return;
        if (shown.failed) throw new Error(`the page did not connect: ${shown.status}`);
        if (shown.status === initialStatus && waited > 30000) throw new Error(`the page's script never started; failed loads: ${failedLoads.join(', ') || 'none'}; page errors: ${errors.join(' | ') || 'none'}`);
      }
    };
    const open = async () => {
      const since = Date.now();
      failedLoads.length = 0;
      await call('Page.navigate', { url: server.url });
      await connected(since);
    };
    return await Promise.race([broken, scenario({ url: server.url, chrome, call, evaluate, until, connected, open, errors, doing: (what) => { doing = what; } })]);
  } finally {
    clearTimeout(timer);
    await chrome?.close();
    await server.close();
  }
}
