# The SteamVR overlay

`voice-vr` is the overlay: it draws the figure and holds the conversation. [PROTOCOL.md](PROTOCOL.md) describes how it talks to the server.

## Install

`nix-build vr/default.nix` builds it. With SteamVR closed, add the path of `result/share/voice-vr/voice-vr.vrmanifest` to `manifest_paths` in SteamVR's `appconfig.json`. It then appears under Settings › Startup › Choose Startup Overlay Apps.

For a standalone AArch64 SteamOS headset, `nix-build vr/default.nix -A bundle` makes a directory to copy anywhere on it. Register it from SteamVR's `bin/linuxarm64` with `vrcmd --appmanifest <bundle>/voice-vr.vrmanifest`.

| File | Holds |
| --- | --- |
| `$XDG_CONFIG_HOME/voice-vr/token` | The device token. Required. |
| `$XDG_CONFIG_HOME/voice-vr/environment` | Shell assignments the launcher reads, such as `OTEL_EXPORTER_OTLP_ENDPOINT`, which exports logs and traces. |
| `$XDG_STATE_HOME/voice-vr/gesture.json` | `peak_speed_min` and at least two recorded `templates` of the gesture that wakes the figure, each 32 points of both hands relative to the head (`vr/src/gesture.rs`). Required. Private movement data; nothing here records it. |
| `$XDG_STATE_HOME/voice-vr/assets/puppet.json` | `{"id": "<catalog id>"}`, the figure worn at start. Required; create it yourself. |
| `$XDG_STATE_HOME/voice-vr/wake.json` | The model for `VR_WAKE_PHRASE` in `docs/identity.js`, made by [`scripts/wake.mjs`](../scripts/README.md#wake-phrase). Without it only the gesture wakes the figure. |
| `$XDG_STATE_HOME/voice-vr/voiceprint.json` | The voice the filter lets through, learned with **Learn my voice** or made by `scripts/speaker-print.mjs`. |
| `$XDG_STATE_HOME/voice-vr/menus.json` | Saved settings from each figure's own menu. |
| `$XDG_STATE_HOME/voice-vr/crashes/` | Crash reports, deleted once exported. |

## Use

The figure is hidden until the gesture or the wake phrase. Turn the left controller over for the buttons and press them with the right controller's tip. After you press **Set down**, the figure stays wherever your left hand is five seconds later; brought near the floor before then, it stands there full size. To choose another figure, hold the right controller's tip inside the small figure for three seconds. The choice lasts until the overlay restarts.

## Without a headset

`voice-vr` with a command runs once and exits. `run` in `vr/src/main.rs` lists the commands; each one's doc comment gives its arguments and what it writes.

| Command | Does |
| --- | --- |
| `stage` | Draws catalog figures in SteamVR as the overlay draws them, small, full size and swapping, with no controller or call; its meters go to the log. |
| `wear` | Wears catalog figures through idles, gestures and touches; writes pictures, clips and frame times. |
| `menu`, `sweep` | Work a figure's own menu; write pictures. |
| `walk`, `poses`, `reference` | Write a figure's poses, to compare with another runtime's. |
| `arms` | Measures how far a figure's arms must turn out to clear its body, which `scripts/publish-avatar.py` stores in the file. |
| `load` | Times loading catalog figures. |
| `shape` | Prints the balls a controller drawn as each given render model (`.obj`) touches the figure with. |
| `touch` | Strokes figures with such a controller; prints how often its touches flicker and how long a step takes. |
| `object` | Runs one 3D object against its time, instruction and memory budgets. |
| `session` | Holds a conversation. |
| `card` | Shows one display. |
| `mouth` | Prints how the mouth moves to a phrase of speech. |
| `turn` | Finds where turns end in a recording. |
| `replay` | Runs the gesture recognizer over recorded movement. |

`nix-build vr/default.nix -A harness` builds `vrh`, a headless SteamVR with simulated controllers, for testing the overlay as SteamVR runs it. The comments at the top of `vr/harness/vrh` and `vrh-quit` say how to use it.

The overlay's tests compare their render with `vr/golden/`, the page's render of a synthetic figure. `nix-shell -p libwebp chromium --run 'node scripts/vr-golden.mjs'` regenerates it. `vr/visemes/train.sh` retrains the lip-sync network.
