import { execFileSync } from 'node:child_process';

const vr = new URL('../vr/default.nix', import.meta.url).pathname;

// Where avatar-core keeps the fixture `name`. The first control of `unity-synthetic`'s menu toggles Hat, a saved parameter,
// off in the file; the fourth is a button for Wave and the sixth slides Hue, both unsaved, Hue at a quarter in the file.
export function fixture(name) {
  const crates = execFileSync('nix-build', [vr, '-A', 'crates', '--no-out-link'], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'] }).trim();
  return `${crates}/avatar-core-0.1.0/fixtures/${name}.glb`;
}
