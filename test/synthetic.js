import { execFileSync } from 'node:child_process';
import { readFile } from 'node:fs/promises';

// avatar-core's synthetic figure from Unity. The first control of its menu toggles Hat, a saved parameter, off in the file;
// the fourth is a button for Wave and the sixth slides Hue, both unsaved, Hue at a quarter in the file.
export async function syntheticFigure() {
  const crates = execFileSync('nix-build', [new URL('../vr/default.nix', import.meta.url).pathname, '-A', 'crates', '--no-out-link'], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim();
  return readFile(`${crates}/avatar-core-0.1.0/fixtures/unity-synthetic.glb`);
}
