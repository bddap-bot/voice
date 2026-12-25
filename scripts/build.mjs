import { build } from 'esbuild';
import { execFileSync } from 'node:child_process';
import { copyFile, rm } from 'node:fs/promises';
import { basename } from 'node:path';

const shared = { bundle: true, minify: true, legalComments: 'none', format: 'esm', logLevel: 'warning' };

await build({ ...shared, entryPoints: ['src/puppet.js', 'src/figure-worker.js'], outdir: 'docs' });

const built = execFileSync('nix-build', ['vr/default.nix', '-A', 'page', '--no-out-link'], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'] }).trim();
// Written over, not into: the store's file is read-only, and so is a copy of it.
for (const file of ['figure.wasm', 'core.wasm']) {
  await rm(`docs/${file}`, { force: true });
  await copyFile(`${built}/${file}`, `docs/${file}`);
}

await rm('docs/lib', { recursive: true, force: true });
const css = await build({
  ...shared,
  entryPoints: ['node_modules/katex/dist/katex.css'],
  outdir: 'docs/lib',
  entryNames: '[name]-[hash]',
  assetNames: '[name]-[hash]',
  loader: { '.woff2': 'file' },
  external: ['*.woff', '*.ttf'],
  metafile: true,
});
const katexCss = basename(Object.keys(css.metafile.outputs).find((name) => name.endsWith('.css')));

await build({
  ...shared,
  entryPoints: ['src/render.js', 'src/ort.js', 'src/transformers.js'],
  outdir: 'docs/lib',
  splitting: true,
  chunkNames: '[name]-[hash]',
  assetNames: '[name]-[hash]',
  loader: { '.wasm': 'file' },
  alias: { katex: './node_modules/katex/dist/katex.mjs' },
  define: { KATEX_CSS: JSON.stringify(katexCss) },
});
