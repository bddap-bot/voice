import { execFileSync } from 'node:child_process';

const vr = new URL('../vr/default.nix', import.meta.url).pathname;
// Where nix puts what it builds of `attributes`.
export const built = (...attributes) => execFileSync('nix-build', [...attributes, '--no-out-link'], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'] }).trim();
// The overlay's binary: the one $VOICE_VR names, else the one vr/default.nix builds.
export const overlay = () => process.env.VOICE_VR ?? `${built(vr)}/bin/voice-vr`;

// Where avatar-core keeps the fixture `name`. The first control of `unity-synthetic`'s menu toggles Hat, a saved parameter,
// off in the file; the fourth is a button for Wave and the sixth slides Hue, both unsaved, Hue at a quarter in the file.
export function fixture(name) {
  return `${built(vr, '-A', 'crates')}/avatar-core-0.1.0/fixtures/${name}.glb`;
}
