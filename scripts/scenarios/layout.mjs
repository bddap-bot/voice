import { execFile } from 'node:child_process';
import { readFile, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { promisify } from 'node:util';
import { assessSmoke, clipClearsStage, evidenceRegion, installSmokeMeasurements, smokeLimits, smokeStatusText, smokeViewports } from '../../test/smoke-measurements.js';
import { speechFrame, wav } from '../../test/speech-fixture.js';
import { HANG_MS } from '../chromium.mjs';
import { drive, sleep } from '../drive.mjs';

const execute = promisify(execFile);

export const usage = 'OUTPUT [--private] [--viewport NAME] [--duration SECONDS] [--baseline FILE]';
export const options = { private: { type: 'boolean', default: false }, viewport: { type: 'string' }, duration: { type: 'string', default: '30', least: 1 }, baseline: { type: 'string' } };

const mockWasm = `
const enc = new TextEncoder(); const dec = new TextDecoder(); const queue = [enc.encode('{"ok":true}')]; const waiting = [];
const push = (value) => { const resolve = waiting.shift(); if (resolve) resolve(value); else queue.push(value); };
export default async function wbgInit() {} export async function init() {} export async function connect() {}
${wav}
${speechFrame}
export async function recv() { if (queue.length) return queue.shift(); return new Promise((resolve) => waiting.push(resolve)); }
export async function send_only(bytes) {
  const value = dec.decode(bytes);
  if (value === 'puppets') push(enc.encode('puppets\\n'+JSON.stringify({active:'neutral',avatars:[{id:'neutral',size:1,contentHash:'neutral',creditLine:'',licenseFlags:{creditRequired:false}}]})));
  else if (value === 'clips') push(enc.encode('clips\\n'+JSON.stringify({clips:[{action:'idle',name:'idle.fbx',format:'fbx',contentHash:'idle'},{action:'sit',name:'sit.fbx',format:'fbx',contentHash:'sit'}]})));
  else if (value.startsWith('puppet\\n')) { const zipped = new Uint8Array(await new Response(new Blob([new Uint8Array([1])]).stream().pipeThrough(new CompressionStream('gzip'))).arrayBuffer()); const id='neutral'; push(enc.encode('puppet-start\\n'+JSON.stringify({id,size:zipped.length,originalSize:1,contentHash:'neutral',encoding:'gzip'}))); const prefix=enc.encode('puppet-chunk\\n'+id+'\\n'); const chunk=new Uint8Array(prefix.length+zipped.length); chunk.set(prefix); chunk.set(zipped,prefix.length); push(chunk); push(enc.encode('puppet-end\\n'+id)); }
  else if (value.startsWith('motion\\n')) { const request=JSON.parse(value.slice(value.indexOf('\\n')+1)); const motion=enc.encode(JSON.stringify({name:request.id,duration:1,hipsHeight:1,tracks:[{name:'hips.quaternion',times:[0],values:[0,0,0,1]}]})); const zipped=new Uint8Array(await new Response(new Blob([motion]).stream().pipeThrough(new CompressionStream('gzip'))).arrayBuffer()); push(enc.encode('motion-start\\n'+JSON.stringify({id:request.id,size:zipped.length,originalSize:motion.length,contentHash:request.clipHash,encoding:'gzip'}))); const prefix=enc.encode('motion-chunk\\n'+request.id+'\\n'); const chunk=new Uint8Array(prefix.length+zipped.length); chunk.set(prefix); chunk.set(zipped,prefix.length); push(chunk); push(enc.encode('motion-end\\n'+request.id)); }
  else if (value.startsWith('puppet-select\\n')) { const request=JSON.parse(value.slice(value.indexOf('\\n')+1)); push(enc.encode('puppet-selected\\n'+JSON.stringify({id:request.id}))); }
  else if (value === 'wake-model') push(enc.encode('wake-model-none'));
  else if (value.startsWith('offer\\n')) { const offer=JSON.parse(value.slice(6)); push(enc.encode('answer\\n'+JSON.stringify({offer_id:offer.id,sdp:'answer',context_turns:20}))); }
  else if (value.startsWith('delegate\\n')) { const request=JSON.parse(value.slice(value.indexOf('\\n')+1)); push(enc.encode('hub-end\\n'+JSON.stringify({id:request.id,commentary:['The fixture is complete.'],instructions:[],timing_ms:42,stamp:'fixture'}))); }
  else if (value.startsWith('hub-ack\\n')) {
    const { id, stamp } = JSON.parse(value.slice(8));
    push(enc.encode(speechFrame(id, stamp, 'The fixture is complete.', { level: 0 })));
    push(enc.encode('speech-end\\n' + JSON.stringify({ id, stamp, status: 'complete' })));
  }
  else if (value.startsWith('hub-heard\\n')) globalThis.__smokeReceipt = JSON.parse(value.slice(10));
  else if (value.startsWith('telemetry\\n')) { const batch=JSON.parse(value.slice(value.indexOf('\\n')+1)); push(enc.encode('telemetry-ack\\n'+JSON.stringify({batch_id:batch.batch_id}))); }
}`;

const neutralSilhouettePuppet = `
export class PuppetRuntime {
  constructor(canvas) { this.canvas=canvas; this.poseName='sit'; globalThis.__smokeRuntime=this; }
  async load(bytes, valid, beforeCommit, stage) { await stage('select', beforeCommit); this.draw(false); return valid(); }
  async loadClips() {} start() {} pause() {} clear() {} dispose() {} async attachAudio() {} async detachAudio() {}
  draw(standing) { const c=this.canvas, width=Math.max(1,c.clientWidth), height=Math.max(1,c.clientHeight); if(c.width!==width)c.width=width;if(c.height!==height)c.height=height;const x=c.getContext('2d'); x.clearRect(0,0,c.width,c.height); x.fillStyle='#b9bdc7'; const cx=c.width/2, head=c.height*.2; x.beginPath(); x.arc(cx,head,c.height*.055,0,Math.PI*2); x.fill(); x.lineWidth=Math.max(8,c.width*.025); x.strokeStyle='#b9bdc7'; x.beginPath(); x.moveTo(cx,head+c.height*.06); x.lineTo(cx,standing?c.height*.58:c.height*.52); x.moveTo(cx,head+c.height*.15); x.lineTo(cx-c.width*.1,c.height*.42); x.moveTo(cx,head+c.height*.15); x.lineTo(cx+c.width*.1,c.height*.42); x.moveTo(cx,standing?c.height*.58:c.height*.52); x.lineTo(cx-c.width*.07,standing?c.height*.82:c.height*.65); x.moveTo(cx,standing?c.height*.58:c.height*.52); x.lineTo(cx+c.width*.07,standing?c.height*.82:c.height*.65); x.stroke(); }
  pose(name) { this.poseName=name; this.draw(name!=='sit'); } gesture() { return true; } mood() {} waiting() {} speak() {} asleep() {}
}`;

const browserMocks = `
Object.defineProperty(navigator,'mediaDevices',{value:Object.assign(new EventTarget(),{getUserMedia:async()=>new AudioContext().createMediaStreamDestination().stream})});
class Recorder extends EventTarget { static isTypeSupported(){return true} start(){this.state='recording'} stop(){this.state='inactive';this.dispatchEvent(new Event('stop'))} } globalThis.MediaRecorder=Recorder;
class Channel extends EventTarget { constructor(){super();this.readyState='open';this.sent=[]} send(data){this.sent.push(JSON.parse(data))} close(){this.readyState='closed'} }
class Peer extends EventTarget { constructor(){super();this.connectionState='new';this.iceGatheringState='complete';this.localDescription={sdp:'offer'}} createDataChannel(){this.channel=new Channel();globalThis.__smokeChannel=this.channel;return this.channel}async createOffer(){return {type:'offer',sdp:'offer'}}async setLocalDescription(v){this.localDescription=v}async setRemoteDescription(){queueMicrotask(()=>this.channel.dispatchEvent(new MessageEvent('message',{data:JSON.stringify({type:'session.started',session:{model:'live-model',delegation:{type:'client'}}})})))}addTrack(){}async getStats(){return new Map()}close(){this.connectionState='closed';this.dispatchEvent(new Event('connectionstatechange'))} } globalThis.RTCPeerConnection=Peer;
globalThis.__voiceStartSpotter=async()=>({close(){}});
globalThis.__voiceTurn={prepareTurn(){},listenForTurns:async()=>({close(){}})};
globalThis.__voiceLoadEmbedder=async()=>async(texts)=>texts.map(()=>[1]);
const cache=new Map();Object.defineProperty(globalThis,'caches',{value:{open:async()=>({match:async(r)=>cache.get(r.url)?.clone(),put:async(r,v)=>cache.set(r.url,v.clone())})}});
`;

// What the page is put through between samples. A run against the deployed backend poses the puppet itself, since a conversation would open a Live session there from a browser without a microphone.
export const transitions = (onDeployed) => onDeployed
  ? ["__smokeRuntime.pose('stand')", "__smokeRuntime.pose('sit')"]
  : ["document.querySelector('#puppet').click()", "document.querySelector('#puppet').click()"];

const CONVERSATION = `(async()=>{while(!globalThis.__smokeChannel){if(document.querySelector('#status').classList.contains('err'))throw new Error('fixture session did not open: '+document.querySelector('#status').textContent);await new Promise(done=>setTimeout(done,10))}const emit=(event)=>__smokeChannel.dispatchEvent(new MessageEvent('message',{data:JSON.stringify(event)}));emit({type:'output_transcript.added',item:{id:'fixture_out',type:'output_transcript',text:'I will inspect the fixture.'},start_ms:0,end_ms:20});emit({type:'input_transcript.added',item:{id:'fixture_in',type:'input_transcript',text:'Check the fixture stream.'}});emit({type:'delegation.created',item:{id:'fixture',type:'delegation',content:[{type:'input_text',text:'Check the fixture stream.'}],handoff_id:'fixture_handoff',target:'client'}});while(!globalThis.__smokeReceipt)await new Promise(resolve=>setTimeout(resolve,10));if (__smokeReceipt.said !== "The fixture is complete.") throw new Error("wrong speech receipt")})()`;

async function setup(onDeployed) {
  const saved = (token) => `localStorage.setItem('voice.token', ${JSON.stringify(token)});`;
  if (!onDeployed) return {
    files: { '/relay/botq_dash_wasm.js': mockWasm, '/puppet.js': neutralSilhouettePuppet },
    inject: browserMocks + saved(Buffer.from(JSON.stringify({ endpoint_id: 'smoke', secret: 'smoke' })).toString('base64url')),
  };
  const { stdout } = await execute('voice-web', ['token']);
  return { inject: `${saved(stdout.trim())}
    import(location.origin + '/puppet.js').then(({ PuppetRuntime }) => {
      const load = PuppetRuntime.prototype.load;
      PuppetRuntime.prototype.load = function (...args) { globalThis.__smokeRuntime = this; return load.apply(this, args); };
    });` };
}

// Loads the page, then again under its service worker, whose cache lookup is held until the reloaded page has consumed its responses, exposing a late clone.
async function openUnderWorker({ url, chrome, call, evaluate, until, connected, errors }) {
  let worker;
  chrome.devtools.listen(({ method, params }) => {
    if (method === 'Target.attachedToTarget' && params.targetInfo.type === 'service_worker') worker = params.sessionId;
    else if (method === 'ServiceWorker.workerErrorReported') errors.push('service-worker: ' + params.errorMessage.errorMessage);
  });
  await call('ServiceWorker.enable');
  await call('Target.setAutoAttach', { autoAttach: true, waitForDebuggerOnStart: false, flatten: true });
  await call('Page.navigate', { url });
  await until('Boolean(navigator.serviceWorker.controller)', 'service worker control');
  if (!worker) throw new Error('service worker was not observed');
  const held = await chrome.devtools.call('Runtime.evaluate', { expression: 'const gate = new Promise(resolve => { self.__smokeReleaseCache = resolve; }); const open = caches.open.bind(caches); caches.open = async (...args) => { await gate; return open(...args); };' }, worker);
  if (held.exceptionDetails) throw new Error('could not hold service-worker cache lookup: ' + JSON.stringify(held.exceptionDetails));
  const reloaded = Date.now();
  await evaluate('globalThis.__smokeBeforeReload = true');
  await call('Page.reload');
  await until('!globalThis.__smokeBeforeReload && document.readyState === "complete"', 'controlled reload');
  await chrome.devtools.call('Runtime.evaluate', { expression: 'self.__smokeReleaseCache()' }, worker);
  await connected(reloaded);
}

async function measure({ viewport, output, duration, onDeployed }) {
  return drive({ ...await setup(onDeployed), viewport, limit: HANG_MS }, async (tab) => {
    const { call, evaluate, until, doing, errors } = tab;
    await call('Emulation.setDeviceMetricsOverride', { width: viewport.width, height: viewport.height, deviceScaleFactor: viewport.scale, mobile: viewport.mobile });
    await openUnderWorker(tab);
    await until("document.querySelector('#puppet-choice').options.length > 0", 'avatar list');
    await evaluate("document.querySelector('#puppet-choice').dispatchEvent(new Event('change'))");
    await until("!document.querySelector('#puppet-choice').disabled && document.querySelector('#puppet-prompt').classList.contains('hidden')", 'avatar selection');
    await evaluate(`const smokeLimits = ${JSON.stringify(smokeLimits)}; globalThis.__smoke = (${installSmokeMeasurements.toString()})()`);
    const stageGeometry = async () => evaluate("(() => { const box = document.querySelector('#puppet').getBoundingClientRect(); return { canvas: { left: box.left + scrollX, right: box.right + scrollX, top: box.top + scrollY, bottom: box.bottom + scrollY }, viewport: { x: scrollX, y: scrollY, width: innerWidth, height: innerHeight } }; })()");
    const region = evidenceRegion({ neutralSilhouette: !onDeployed, ...await stageGeometry() });
    const [begin, end] = transitions(onDeployed);
    for (let second = 0; second < duration; second++) {
      doing(`sample ${second}`);
      if (second === 1) {
        await evaluate(begin);
        if (!onDeployed) await evaluate(CONVERSATION);
      }
      if (second === 3) await evaluate(`document.querySelector('#status').textContent = ${JSON.stringify(smokeStatusText)}`);
      if (second === Math.max(8, duration - 6)) await evaluate(end);
      await evaluate('__smoke.sample()');
      if (onDeployed && !clipClearsStage(region, (await stageGeometry()).canvas)) throw new Error(`the stage canvas reached the evidence crop at second ${second}; this run did not load the neutral silhouette`);
      const shot = await call('Page.captureScreenshot', { format: 'png', captureBeyondViewport: false, clip: { ...region, scale: 1 } });
      await writeFile(path.join(output, `${viewport.name}-${String(second).padStart(3, '0')}.png`), Buffer.from(shot.data, 'base64'));
      await sleep(1000);
    }
    const state = await evaluate('__smoke.state');
    state.errors.push(...errors);
    const report = { viewport: viewport.name, ...assessSmoke(state), state };
    await writeFile(path.join(output, `${viewport.name}.json`), JSON.stringify(report, null, 2));
    doing('evidence encoding');
    await execute('ffmpeg', ['-y', '-framerate', '2', '-i', path.join(output, `${viewport.name}-%03d.png`), '-vf', 'scale=iw/2:ih/2:flags=lanczos', '-t', '8', path.join(output, `${viewport.name}.gif`)], { timeout: 120000, maxBuffer: 1024 * 1024 * 10 });
    return report;
  }).catch((error) => { throw new Error(`viewport ${viewport.name}: ${error.message}`, { cause: error }); });
}

export async function run({ output, private: onDeployed, viewport, duration, baseline }) {
  const known = baseline ? JSON.parse(await readFile(baseline, 'utf8')) : {};
  const viewports = smokeViewports.filter(({ name }) => !viewport || name === viewport);
  if (!viewports.length) throw new Error(`no viewport named ${viewport}`);
  const settled = await Promise.allSettled(viewports.map((each) => measure({ viewport: each, output, duration, onDeployed })));
  const broken = settled.find(({ status }) => status === 'rejected');
  if (broken) throw broken.reason;
  const reports = settled.map(({ value }) => value);
  const unexpected = reports.flatMap((report) => report.failures.filter((failure) => !(known[report.viewport] ?? []).includes(failure)).map((failure) => `${report.viewport}: ${failure}`));
  await writeFile(path.join(output, 'report.json'), JSON.stringify({ mode: onDeployed ? 'private' : 'public', createdAt: new Date().toISOString(), reports, unexpected }, null, 2));
  console.log('| viewport | result | failures | CLS | canvas drift |');
  console.log('|---|---|---|---:|---:|');
  for (const report of reports) console.log(`| ${report.viewport} | ${report.pass ? 'PASS' : 'FAIL'} | ${report.failures.join(', ') || 'none'} | ${report.metrics.cumulativeLayoutShift.toFixed(3)} | ${report.metrics.canvasHeightDrift} |`);
  return unexpected;
}
