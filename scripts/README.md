# Tools

## Driving the page

`npm run rig -- SCENARIO OUTPUT` drives the page in headless Chromium, writes what it saw to `OUTPUT` and exits nonzero if a check fails. `idle`, `hand-off` and `latency` report measurements and check nothing. A scenario's usage prints when its arguments are wrong.

| Scenario | Needs a server | Does |
| --- | --- | --- |
| `layout` | only with `--private` | Checks the layout at each screen size. |
| `idle` | no | Measures the sleeping page's CPU time and wakeups; `--phrase` times its wake. |
| `wake` | yes | Sleeps through ordinary speech, wakes on the phrase, relays a request, and sleeps when asked to. |
| `hand-off` | yes | Counts how the requests in `scenarios/hand-off-cases.json` reach the hub. A rerun into the same directory fills in what is missing. |
| `dismissals` | yes | Replays recorded conversations and checks that each ends when dismissed. |
| `latency` | yes | Times replies and interruptions in spoken conversations. |

- The last four need `VOICE_DEV_TOKEN` set and run inside `nix-shell -p piper-tts ffmpeg`. Run one at a time: the server holds one Live call.
- The rig plays the hub and the server's voice, so its times exclude both, and a real device's audio delay.
- The scripted voice has no word timings, so where an interrupted reply stopped is approximate.
- `layout --private` shows a deployed server's figures, with a credential from `voice-web token`, the server's own command. `dismissals` reads real conversations. Keep the files of both outside the repository.
- `dismissals --recorded` takes a list of `{ name, standing, turns: [{ say, reply, at }], dismissal: { say, reply, at } }`, `at` in milliseconds from the start and `standing` the instructions sent with each reply.

`node scripts/pose-parity.mjs` fails if the page and the overlay pose a figure differently, `node scripts/picture-parity.mjs` if they draw it differently, and `node scripts/mouth-parity.mjs` if they move its mouth differently to speech. `node test/action-evaluation.js` scores the choice of gestures and moods.

`jq -rn -f scripts/avatar-load.jq otlp-voice.jsonl*` prints how long each stage of loading a figure took, by kind of device, from the OTLP JSON a collector wrote.

## Wake phrase

`nix-shell -p piper-tts espeak-ng flite ffmpeg --run 'node scripts/wake.mjs train --phrase <text> --out <file>'` trains a model. `scripts/wake-demo.json` is a test fixture that wakes too easily for real use.

`wake.mjs ingest <clips> --corpus <dir> --phrase <text>` adds recordings of the phrase to a corpus, and `--ordinary` in place of `--phrase` adds other speech. `train --corpus <dir>` uses it. `train --acav <megabytes>` adds negatives licensed CC BY-NC-SA. Recordings, and a model trained with either, stay outside the repository.

`speaker-print.mjs` makes the overlay's `voiceprint.json` from recordings, run under `nix-shell -p ffmpeg`. It keeps the voice most of them share, so give it only recordings where the user speaks most.

## Figures

1. Pack a new `.vrm`: `nix-shell -p python3 imagemagick libwebp oxipng --run 'python3 scripts/pack-puppets.py model.vrm'`. It rewrites the file in place and refuses a figure whose arms do not rest in a T-pose, which the motions assume.
2. Install it: `python3 scripts/publish-avatar.py model.vrm catalog/model.vrm --converter <checkout>`, the checkout of the repository that converted the file. The script's opening text gives its checks and overrides. Never copy a file into the catalog by hand: the overlay refuses a figure whose arm spread this script has not measured.
3. For a VRChat avatar, also install the `.glb` that [Avatar Workshop](https://github.com/bddap-bot/avatar-workshop)'s Unity exporter wrote: `python3 scripts/publish-avatar.py avatar.glb catalog/model.glb --core <Avatar Workshop checkout>`. The clients wear it in place of the `.vrm`.
