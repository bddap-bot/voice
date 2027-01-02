// Checks that the page draws a figure as the overlay does: both step it by the same frames and draw the last one, seen from
// where the page's camera stands.
//
// usage: picture-parity.mjs [--out DIRECTORY] [FIGURE...]
//
// Without FIGURE it takes the golden figure, stood on a slab its root carries beside a lamp behind glass, avatar-core's fixtures
// and one of them beside an eye that shows through a fringe. The page is the one `npm run build` left in docs/; the overlay is
// the binary $VOICE_VR names, else the one vr/default.nix builds. DIRECTORY takes both drawings of each figure, premultiplied
// RGBA with the top row first.
//
// For each figure it prints how far the two drawings part, as `apart` counts, and for the slab how many pixels to the side of
// the feet each draws it, and whether each shows the eye.
import { execFileSync } from 'node:child_process';
import { createReadStream } from 'node:fs';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { build } from 'esbuild';
import { SWIFTSHADER, launchChromium, openPage } from './chromium.mjs';
import { built, fixture, overlay } from '../test/avatar-core.js';

const SIZE = 512;
// The idle sways the hips furthest to the side here, which is where ground hung from a moved root lies furthest aside.
const FRAMES = 60;
const SEED = 0.4;
// The most a figure's drawings may part by, as `apart` counts, and how many pixels to a side the ground may lie.
const [MEAN, FAR, ASIDE] = [0.5, 0.01, 2];
// The pixel the middle of the eye is drawn at.
const EYE = [386, 238];
const square = [[-1, -1], [1, -1], [1, 1], [-1, 1]];
const upright = (half, z) => square.map(([x, y]) => [0.75 + x * half, 1.25 + y * half, z]);
const args = process.argv.slice(2);
const out = args[0] === '--out' ? args.splice(0, 2)[1] : null;
const here = (name) => new URL(`../${name}`, import.meta.url).pathname;
const voice = overlay();
// The rasteriser Chromium draws with too, so that what parts is the renderers and not two drivers' coverage and filtering.
const swiftshader = `${built('<nixpkgs>', '-A', 'swiftshader')}/share/vulkan/icd.d/vk_swiftshader_icd.json`;
const idle = await readFile(here('vr/golden/idle.json'), 'utf8');
const scratch = await mkdtemp(path.join(tmpdir(), 'picture-parity-'));
const grounded = path.join(scratch, 'grounded.vrm');
await writeFile(grounded, ground(await readFile(here('vr/golden/figure.vrm'))));
const fringed = path.join(scratch, 'fringed.glb');
await writeFile(fringed, fringe(await readFile(fixture('unity-synthetic'))));
const files = args.length ? args : [grounded, fringed, ...['synthetic', 'unity-synthetic', 'unity-panel', 'sps'].map(fixture)];

// `figure`, a binary glTF, with the slabs `lay` lays about its root, the file's first node, by their name, corners, normal and
// material.
function slabbed(figure, lay) {
  const length = figure.readUInt32LE(12);
  const json = JSON.parse(figure.toString('utf8', 20, 20 + length));
  const parts = [figure.subarray(28 + length)];
  const buffer = json.buffers[0];
  buffer.byteLength = parts[0].length;
  const accessor = (data, componentType, type, bounds) => {
    const bytes = Buffer.from(data.buffer);
    const view = json.bufferViews.push({ buffer: 0, byteOffset: buffer.byteLength, byteLength: bytes.length }) - 1;
    parts.push(bytes);
    buffer.byteLength += bytes.length;
    return json.accessors.push({ bufferView: view, componentType, count: data.length / { VEC3: 3, SCALAR: 1 }[type], type, ...bounds }) - 1;
  };
  const slab = (name, corners, normal, material) => {
    const [min, max] = [Math.min, Math.max].map((most) => [0, 1, 2].map((axis) => most(...corners.map((corner) => corner[axis]))));
    const attributes = { POSITION: accessor(new Float32Array(corners.flat()), 5126, 'VEC3', { min, max }), NORMAL: accessor(new Float32Array(corners.flatMap(() => normal)), 5126, 'VEC3') };
    const indices = accessor(new Uint32Array([0, 1, 2, 0, 2, 3]), 5125, 'SCALAR');
    const mesh = json.meshes.push({ primitives: [{ attributes, indices, material: json.materials.push({ name, ...material }) - 1 }] }) - 1;
    json.nodes[0].children.push(json.nodes.push({ name, mesh }) - 1);
  };
  lay(slab, json);
  const text = Buffer.from(JSON.stringify(json));
  const words = Buffer.concat([text, Buffer.alloc((4 - text.length % 4) % 4, 0x20)]);
  const chunk = (kind, bytes) => { const head = Buffer.alloc(8); head.writeUInt32LE(bytes.length); head.write(kind, 4, 'latin1'); return [head, bytes]; };
  const body = Buffer.concat([...chunk('JSON', words), ...chunk('BIN\0', Buffer.concat(parts))]);
  const head = Buffer.from(figure.subarray(0, 12));
  head.writeUInt32LE(12 + body.length, 8);
  return Buffer.concat([head, body]);
}

// `figure` on a green slab, and beside it a lamp behind black glass that lets half of it through, bright enough that the
// page's light leaves it above white there.
function ground(figure) {
  return slabbed(figure, (slab) => {
    slab('Ground', square.map(([x, z]) => [x * 0.5, 0.01, -z * 0.3]), [0, 1, 0], { pbrMetallicRoughness: { baseColorFactor: [0, 1, 0, 1] } });
    slab('Lamp', upright(0.3, 0), [0, 0, 1], { pbrMetallicRoughness: { baseColorFactor: [100, 100, 100, 1] } });
    slab('Glass', upright(0.4, 0.1), [0, 0, 1], { alphaMode: 'BLEND', pbrMetallicRoughness: { baseColorFactor: [0, 0, 0, 0.5] } });
  });
}

// `figure`, an exporter file, and beside it a green eye that writes the stencil behind a red fringe, drawn whole where the
// stencil does not hold the eye's value and half clear where it does.
function fringe(figure) {
  return slabbed(figure, (slab, { extensions: { AW_avatar: avatar }, nodes, materials }) => {
    const toon = (name, half, z, color, renderQueue, stencil, state) => {
      slab(name, upright(half, z), [0, 0, 1], {});
      avatar.nodes.push({ active: true });
      avatar.renderers.push({ node: nodes.length - 1, enabled: true, materials: [materials.length - 1] });
      const floats = Object.entries({ _LightingMode: 5, _StencilRef: 150, ...stencil }).map(([property, float]) => [property, { float }]);
      avatar.materials.push({ shader: 'poiyomi', shaderName: '.poiyomi/Poiyomi Toon', properties: {}, declared: { _Color: { color }, ...Object.fromEntries(floats) }, keywords: [], renderQueue, cull: 'back', depthWrite: true, depthTest: 'lessEqual', ...state });
    };
    const clear = { depthWrite: false, blend: { srcColor: 'srcAlpha', dstColor: 'oneMinusSrcAlpha', srcAlpha: 'one', dstAlpha: 'one', colorOp: 'add', alphaOp: 'max' } };
    toon('Fringe', 0.4, 0.1, [1, 0, 0, 1], 2460, { _StencilCompareFunction: 5 });
    toon('Clear fringe', 0.4, 0.1, [1, 0, 0, 0.5], 3000, { _StencilCompareFunction: 3 }, clear);
    toon('Eye', 0.2, 0, [0, 1, 0, 1], 2450, { _StencilPassOp: 2 });
  });
}

// Whether the eye's green and the fringe's red are both drawn at the middle of the eye.
function eyeShown(pixels) {
  const at = 4 * (EYE[1] * SIZE + EYE[0]);
  return pixels[at] > 100 && pixels[at + 1] > 100;
}

// How many pixels to the right of the figure's feet, which the camera faces, the middle of the slab is drawn.
function slabAside(pixels) {
  let [left, right] = [SIZE, 0];
  for (let at = 0; at < pixels.length; at += 4) {
    if (pixels[at + 1] < 2 * Math.max(pixels[at], pixels[at + 2], 40)) continue;
    const x = at / 4 % SIZE;
    left = Math.min(left, x);
    right = Math.max(right, x + 1);
  }
  if (left > right) throw new Error('no ground is drawn');
  return (left + right - SIZE) / 2;
}

const { outputFiles: [{ contents: script }] } = await build({
  stdin: {
    resolveDir: here('scripts'),
    contents: `
      import { Figure } from '../src/figure.js';
      import { Picture } from '../src/picture.js';
      import { viewFrom } from '../src/puppet.js';
      const words = (bytes) => { let text = ''; for (let at = 0; at < bytes.length; at += 32768) text += String.fromCharCode(...bytes.subarray(at, at + 32768)); return btoa(text); };
      export const drawn = async (index, size, frames, seed, idle) => {
        const canvas = document.createElement('canvas');
        canvas.width = canvas.height = size;
        const module = await WebAssembly.compileStreaming(fetch('/figure.wasm'));
        const figure = await Figure.load(module, await (await fetch('/figures/' + index)).arrayBuffer());
        const picture = new Picture(canvas);
        picture.dress(figure);
        figure.learn([{ action: 'idle', bytes: new TextEncoder().encode(idle) }], seed);
        const top = 0.05 * Math.tan(14 * Math.PI / 180);
        const view = viewFrom([0, 1.25, 6.4], { left: -top, right: top, bottom: -top, top }, 0.05, 30);
        const row = figure.row({ elapsed: 1 / 60, look: [0, 1.25, 6.4] });
        const { gl } = picture;
        // Each frame uploads only what moved, so all are drawn, and only the last needs its pixels.
        gl.enable(gl.RASTERIZER_DISCARD);
        for (let frame = 1; frame <= frames; frame++) {
          figure.step(row);
          if (frame === frames) gl.disable(gl.RASTERIZER_DISCARD);
          picture.draw(view);
        }
        const pixels = new Uint8Array(size * size * 4);
        gl.readPixels(0, 0, size, size, gl.RGBA, gl.UNSIGNED_BYTE, pixels);
        return { view, row: [...row], pixels: words(pixels), error: gl.getError() };
      };`,
  },
  bundle: true, format: 'esm', write: false, logLevel: 'error',
});

const server = createServer((request, response) => {
  const figure = request.url.match(/^\/figures\/(\d+)$/);
  const type = { '.js': 'text/javascript', '.wasm': 'application/wasm' }[path.extname(request.url)] ?? 'text/html';
  response.setHeader('content-type', figure ? 'application/octet-stream' : type);
  if (request.url === '/') response.end('<!doctype html>');
  else if (request.url === '/parity.js') response.end(script);
  else if (figure) createReadStream(files[figure[1]]).pipe(response);
  else if (['/figure.wasm', '/figure-worker.js'].includes(request.url)) createReadStream(here(`docs${request.url}`)).pipe(response);
  else response.writeHead(404).end();
});
await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));

// How far the page's drawing is from the overlay's over the pixels either covers: `mean`, a channel's difference of 255, and
// `far`, the share of the pixels a channel of which differs by more than 16. A pixel is held to the nearest its channel comes
// within one pixel around it, since a rounding decides which samples an edge covers.
function apart(page, native) {
  let [covered, sum, far] = [0, 0, 0];
  for (let y = 1; y < SIZE - 1; y++) for (let x = 1; x < SIZE - 1; x++) {
    const at = 4 * (y * SIZE + x);
    if (!native[at + 3] && !page[at + 3]) continue;
    covered++;
    let most = 0;
    for (let channel = at; channel < at + 4; channel++) {
      let [low, high] = [255, 0];
      for (const row of [-4 * SIZE, 0, 4 * SIZE]) for (const column of [-4, 0, 4]) {
        const value = native[channel + row + column];
        low = Math.min(low, value);
        high = Math.max(high, value);
      }
      const off = Math.max(low - page[channel], page[channel] - high, 0);
      sum += off / 4;
      most = Math.max(most, off);
    }
    far += most > 16;
  }
  if (!covered) throw new Error('nothing is drawn');
  return { covered, mean: sum / covered, far: far / covered };
}

const flipped = (pixels) => Buffer.concat(Array.from({ length: SIZE }, (_, row) => pixels.subarray((SIZE - 1 - row) * SIZE * 4, (SIZE - row) * SIZE * 4)));
if (out) await mkdir(out, { recursive: true });
const chrome = await launchChromium({ args: ['--headless=new', '--no-sandbox', ...SWIFTSHADER] });
let failed = false;
try {
  for (const [index, file] of files.entries()) {
    const { evaluate, call } = await openPage(chrome.devtools.call);
    await call('Page.navigate', { url: `http://127.0.0.1:${server.address().port}/` });
    const { view, row, pixels, error } = await evaluate(`import('/parity.js').then(({ drawn }) => drawn(${index}, ${SIZE}, ${FRAMES}, ${SEED}, ${JSON.stringify(idle)}))`);
    await call('Page.close');
    if (error) throw new Error(`${index}: WebGL error ${error}`);
    const page = flipped(Buffer.from(pixels, 'base64'));
    const at = path.join(scratch, String(index));
    await writeFile(`${at}.rows`, Buffer.concat(Array(FRAMES).fill(Buffer.from(new Float32Array(row).buffer))));
    await writeFile(`${at}.json`, JSON.stringify({ clips: { idle: JSON.parse(idle) }, seed: SEED, cues: [], picture: { size: SIZE, view, path: `${at}.rgba` } }));
    execFileSync(voice, ['poses', file, `${at}.rows`, `${at}.json`, `${at}.poses`], { stdio: 'pipe', env: { ...process.env, VK_ICD_FILENAMES: swiftshader } });
    const native = await readFile(`${at}.rgba`);
    const { covered, mean, far } = apart(page, native);
    const parted = mean > MEAN || far > FAR;
    const aside = file === grounded ? [page, native].map(slabAside) : undefined;
    const eye = file === fringed ? [page, native].map(eyeShown) : undefined;
    failed ||= parted || aside?.some((pixels) => Math.abs(pixels) > ASIDE) || eye?.includes(false);
    console.log(JSON.stringify({ figure: index + 1, covered, mean: Number(mean.toFixed(3)), far: Number(far.toFixed(4)), aside, eye }));
    if (out) for (const [name, image] of [['page', page], ['overlay', native]]) await writeFile(path.join(out, `${index + 1}-${name}.rgba`), image);
  }
} finally {
  await chrome.close();
  server.close();
  await rm(scratch, { recursive: true });
}
if (failed) { console.error('the page and the overlay draw a figure apart, the ground from under its feet, or no eye through its fringe'); process.exit(1); }
