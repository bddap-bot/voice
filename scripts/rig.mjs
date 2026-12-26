import { mkdir } from 'node:fs/promises';
import path from 'node:path';
import { parseArgs } from 'node:util';

const SCENARIOS = ['layout', 'idle', 'wake', 'hand-off', 'dismissals', 'latency'];

const [name, ...args] = process.argv.slice(2);
if (!SCENARIOS.includes(name)) throw new Error(`usage: node scripts/rig.mjs ${SCENARIOS.join('|')} OUTPUT ...`);
// An option with a `least` is a whole number no smaller.
const { usage, options, run } = await import(`./scenarios/${name}.mjs`);
const { positionals, values } = parseArgs({ args, allowPositionals: true, options });
for (const [option, { least }] of Object.entries(options)) if (least !== undefined) values[option] = Number(values[option]);
if (positionals.length !== 1 || Object.entries(options).some(([option, { least }]) => least !== undefined && !(Number.isInteger(values[option]) && values[option] >= least))) throw new Error(`usage: node scripts/rig.mjs ${name} ${usage}`);
const output = path.resolve(positionals[0]);
await mkdir(output, { recursive: true });
const failures = await run({ output, ...values });
for (const failure of failures) console.log(`FAIL ${failure}`);
process.exitCode = failures.length ? 1 : 0;
