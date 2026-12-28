# voice

Talk to an AI agent out loud and hear it answer, through an animated figure that listens, gestures and speaks.

- **Web page**, for a phone, laptop or TV. The figure sleeps until you say its wake phrase or tap it.
- **SteamVR overlay**. The figure stands on your left controller, or on the floor, over whatever you are playing.
- **[Android app](android/README.md)**, which keeps the page listening while the phone is locked.

The page sends each thing you say to a speech recogniser behind your server; the agent gets the words and its answer is read aloud. You can interrupt it. While the figure sleeps, no audio leaves your device.

The clients need a server, which is not published. [vr/PROTOCOL.md](vr/PROTOCOL.md) describes the protocol it must implement.

## Run

You need [Nix](https://nixos.org/download/), Node 22, Chromium, ffmpeg and jq.

```sh
npm ci --ignore-scripts

# Without a server: capture the page to screenshots and a GIF in smoke-artifacts/
npm run rig -- layout smoke-artifacts --viewport laptop

# The page at http://127.0.0.1:5173/ against your own server
VOICE_DEV_TOKEN=<your server's device token> npm run dev

# The SteamVR overlay
nix-build vr/default.nix
```

[vr/OVERLAY.md](vr/OVERLAY.md) covers installing the overlay in SteamVR.

## Test

```sh
npm test                    # the page
npm run smoke:ci            # its layout on phone, laptop and TV screens
nix-build vr/default.nix    # the overlay, whose tests run in the build
```

## Find your way

- `docs/` is the web page, `src/` the code that draws its figure, `vr/` the overlay. `vr/core` is the conversation logic both share.
- [scripts/README.md](scripts/README.md): spoken-conversation tests, wake phrase training and adding figures.
- [DESIGN.md](DESIGN.md): how the page is laid out.
- [AGENTS.md](AGENTS.md): rules for contributors.
