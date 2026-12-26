# Client and server

The page (`docs/main.js`) and the overlay (`vr/src/session.rs`, `vr/src/voice.rs`) use this protocol with a server that is not in this repository. `vr/core/src/hub.rs` holds the conversation logic for both.

- **Live** is the realtime speech model that hears the user.
- The **hub** is the agent behind the server, which answers requests.
- The figure is called `puppet` or `avatar` in names.

## Connection

The device token is base64url JSON: `endpoint_id`, `relay_url`, `secret`. A client dials the endpoint over [iroh](https://iroh.computer) with ALPN `voice-web/1` and opens one bidirectional stream. Every frame on it starts with its length as a little-endian u32, at most 32 MiB.

The client sends `{"auth": secret}` and waits for `{"ok": true}`. Every later frame is a verb, a newline and a body, which is JSON unless said otherwise.

`docs/relay/` is a vendored browser build of iroh; an update replaces the `.js` and the `.wasm` together.

On its first visit a browser is sent once through `formerOrigin` in `docs/config.js`, which clears what the page stored at that address and sends it back.

## Frames a client sends

| Verb | Body | Meaning |
| --- | --- | --- |
| `route` | `tag` | Page only, first, when `relayTag` is configured: pins the connection to one backend. |
| `offer`, `renew` | `id`, `sdp`, `instructions`, `context`, `wake` | Opens a Live call, or replaces the open one. `context` is earlier turns, `wake` a note on why the call opens. |
| `cancel` | none | Ends the call. |
| `draft` | `text` | What the user has said so far, so the server can start read-only lookups. Only `delegate` is a request. |
| `delegate` | `id`, `text`, `context`, `duration_ms` | A request for the hub, the agent behind the server. The page adds `traceparent`. |
| `ended` | `text`, `context`, `duration_ms` | Words spoken but not delegated before the session ended. They cannot be answered by voice. |
| `hub-ack` | `id`, `stamp`, `unspoken`? | A reply arrived; `stamp` names it, since one request can have several. `unspoken` tells the server not to synthesize it. |
| `hub-heard` | `id`, `stamp`, `heard`, `said`?, `reason`? | How much of a reply the user heard: `spoken`, `cut` or `dropped`, the words `said`, and the `reason` it was cut. |
| `speech-cancel` | `stamp` | Stop synthesizing this reply. |
| `asset` | `contentHash`, `encodings` | Asks for a figure, motion, picture or object by the hash the catalog or reply names. |
| `puppets`, `clips` | none | Asks for the figure and motion catalogs. |
| `puppet-select` | `id` | Page only: keeps the chosen figure on the server. |
| `wake-model` | none | Page only: asks for the wake phrase's model. |
| `share` | JSON line, then image bytes | Page only: text or an image for the hub. |
| `transcript`, `audio`, `telemetry` | batches | Page only: the server stores and acknowledges each batch. The page resends one that is not acknowledged, unless `storage-error` says `"retryable": false`. |
| `spans` | `spans` | Page only: traces, unacknowledged. |
| `usage-limit` | `status`, `reset_seconds` | Live reported a usage limit. |
| `forget` | none | Reset was pressed. |

## Frames the server sends

| Verb | Body | Meaning |
| --- | --- | --- |
| `answer`, `offer-error` | `offer_id`, then `sdp` and `context_turns`, or `message` | The WebRTC answer, or why there is none. `context_turns`, at least 1, is how many turns a client may send as context. |
| `closed` | `offer_id`, `reason` | The call ended. A client ignores this and the two above unless `offer_id` is its offer's `id`. |
| `reply` | `id`, `stamp`, `commentary`, `instructions`, `timing_ms`, `display`? | The hub's reply: `commentary` is spoken, `instructions` go to Live. |
| `speech` | `id`, `stamp`, `audio`, `words` | One phrase: base64 Ogg Opus, and each `word` with the time in seconds `at` which it starts. |
| `speech-end` | `id`, `stamp`, `status` | The reply's speech is `complete`, or why it stopped. |
| `hub-error` | `id`, `message` | The request failed. |
| `asset-start`, `asset-chunk`, `asset-end`, `asset-error` | a JSON or hash line, then bytes | One asset. The server holds chunks back while a reply is owed or spoken, so a slow link carries speech first. |
| `storage-error` | `kind`, `message`, `retryable`, and the batch's ids | A `transcript`, `audio` or `telemetry` batch was not stored. |
| `error` | plain text | Shown to the user. |

`puppets`, `clips` and `wake-model` are answered under their own name, `share` and `forget` with `-ok`, stored batches with `-ack`, and `puppet-select` with `puppet-selected`. No wake model is `wake-model-none`. A failure appends `-error`.

A reply's `display` holds `markdown`, a `link`, and an `image` or an `object`. An image names its `contentHash` and `mime`: PNG, JPEG, GIF or WebP. [OBJECTS.md](OBJECTS.md) covers objects, which the page ignores. A client fetches either once the reply shows. In markdown the page renders `mermaid` fences, TeX between `$…$` or `$$…$$`, and `chart` fences: Chart.js JSON, or CSV with a header row and a label column, drawn as lines unless the fence says `chart bar` or `chart scatter`. The overlay shows markdown as plain text.

## The Live call

The call is a WebRTC session in the realtime v3 dialect, over the data channel `oai-events`.

- The provider closes the call on any client event it rejects, so the page sends everything through `checkedClientEvent` in `docs/live.js`, and the overlay sends only one kind of event.
- Live's own voice is never played: asked to read a reply aloud, it changes or drops words. Only the server's speech is heard.
- Live cannot be trusted to hand turns to the hub, whatever it is told. The client delegates every turn itself except greetings, closings and stray sounds, by the rule in `docs/identity.js`.
- A call's conversation cannot be trimmed, and Live follows its opening instructions less as it grows. `renew` replaces a long call at a quiet moment.
- Never restate instructions into an open call. Live takes it as a user turn, makes up a request and delegates it.
- A reply's `instructions` hold for later turns, and the server puts them in later sessions too.

## Privacy

- Asleep, a client's microphone reaches only its own wake phrase spotter.
- The optional voice filter sends Live only speech that matches the learned voice. It is not authentication: a similar voice or a recording gets through.
- The server stores each page session's transcript, microphone audio and model audio. The recording includes speech the voice filter kept from Live.
