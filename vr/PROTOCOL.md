# Client and server

The page (`docs/main.js`) and the overlay (`vr/src/session.rs`, `vr/src/voice.rs`) use this protocol with a server that is not in this repository. `vr/core/src/hub.rs` holds the conversation logic for both.

- The **listener** is the speech recogniser behind the server.
- The **hub** is the agent behind the server, which answers requests.
- The figure is called `puppet` or `avatar` in names.

## Connection

The device token is base64url JSON: `endpoint_id`, `relay_url`, `secret`. A client dials the endpoint over [iroh](https://iroh.computer) with ALPN `voice-web/1` and opens one bidirectional stream. Every frame on it starts with its length as a little-endian u32, at most 32 MiB.

The client sends `{"auth": secret}` and waits for `{"ok": true}`. Every later frame is a verb, a newline and a body, which is JSON unless said otherwise. A frame without a body is the verb alone, with no newline.

The overlay opens several connections with one token. After a conversation it sends that conversation's `hub-heard` and `speech-cancel` on a new one, and `forget` too, so these and owed replies belong to the token, not the connection.

A `contentHash` is a SHA-256 in lowercase hex.

`docs/relay/` is a vendored browser build of iroh; an update replaces the `.js` and the `.wasm` together.

On its first visit a browser is sent once through `formerOrigin` in `docs/config.js`, which clears what the page stored at that address and sends it back.

## Frames a client sends

| Verb | Body | Meaning |
| --- | --- | --- |
| `route` | `tag` | Page only, first, when `relayTag` is configured: pins the connection to one backend. |
| `listen` | `id`, `context` | Opens a conversation. `context` is the newest turns before it, at most 8 KiB of JSON, which help the listener tell what is said. |
| `speaking` | none | A turn of the user's speech begins. |
| `microphone` | 16-bit little-endian mono samples at 16 kHz | The turn's next samples, from 0.6 s before its speech. |
| `spoken` | none | The turn sounded finished. If the user goes on, the next `speaking` opens another, or continues this one if its `heard` is still to come. |
| `cancel` | none | Ends the conversation. A turn whose `heard` was not yet sent still reaches the hub, which cannot answer it aloud. |
| `delegate` | `id`, `text`, `context` | A request for the hub, the agent behind the server. The page adds `traceparent`. |
| `hub-ack` | `id`, `stamp`, `unspoken`? | A reply arrived; `stamp` names it, and no two replies share one, whatever their request. `unspoken` tells the server not to synthesize it. |
| `hub-heard` | `id`, `stamp`, `heard`, `said`?, `reason`? | How much of a reply the user heard: `spoken`, `cut` or `dropped`, the words `said`, and the `reason` it was cut or dropped. |
| `speech-cancel` | `stamp` | Stop synthesizing this reply. |
| `asset` | `contentHash`, `encodings` | Asks for a figure, motion, picture or object by the hash the catalog or reply names. |
| `puppets`, `clips` | none | Asks for the figure and motion catalogs. |
| `puppet-select` | `id` | Page only: keeps the chosen figure on the server. |
| `wake-model` | none | Page only: asks for the wake phrase's model. |
| `share` | JSON line with `id`, `text`, `mime`, then image bytes | Page only: text or an image for the hub. |
| `transcript` | `session_id`, `seq`, `turns` | Page only: a stored batch. `session_id` is the `id` of `listen`. |
| `audio` | JSON line with `session_id`, `side`, `seq`, `mime`, then bytes | Page only: a stored batch, from the microphone or the model. |
| `telemetry` | `batch_id`, `events` | Page only: a stored batch. |
| `spans` | `spans` | Page only: traces, unacknowledged. |
| `forget` | none | **Reset** was pressed: end the conversation and drop unanswered requests. |
| `bye` | none | Page only: **Forget token** was pressed: close the connection. |

## Frames the server sends

| Verb | Body | Meaning |
| --- | --- | --- |
| `listening`, `listen-error` | `id`, then `context_turns` or `message` | The conversation is open, or why it is not. `context_turns`, at least 1, is how many turns a client may send as context. |
| `hearing` | `id`, `text` | The words so far of the turn being spoken. A later one replaces them. |
| `heard` | `id`, `text`, `seconds`, `by`, `ms`, `error`? | The whole turn's words, empty if there were none, how much audio held them, and which listener took how long. `error` says why the turn could not be heard. |
| `reply` | `id`, `stamp`, `commentary`, `timing_ms`, `display`? | The hub's reply. `commentary` is a list of strings to speak, empty if there are none. |
| `speech` | `id`, `stamp`, `audio`, `words` | One phrase: base64 Ogg Opus, and each `word` with the time in seconds `at` which it starts. |
| `speech-end` | `id`, `stamp`, `status` | The reply's speech is `complete`, or why it stopped. |
| `hub-error` | `id`, `message` | The request failed. |
| `asset-start` | `contentHash`, `size`, `originalSize`, `encoding` | An asset begins. `encoding` is `identity` or one the request listed. `size` is the bytes sent, `originalSize` the bytes decoded; both must be positive. |
| `asset-chunk` | the hash on a line, then bytes | The next bytes. The server holds chunks back while a reply is owed or spoken, so a slow link carries speech first. |
| `asset-end` | the hash | All bytes are sent. The client refuses them unless their size and SHA-256 match. |
| `asset-error` | `contentHash`, `message` | The asset cannot be had. |
| `puppets` | `active`, `avatars` | The figures, and the `id` of the one the page wears. |
| `clips` | `clips` | The motions. |
| `wake-model` | a file `scripts/wake.mjs` made | The model for the page's wake phrase. `wake-model-none` says there is none. |
| `transcript-ack`, `audio-ack`, `telemetry-ack` | the batch's `session_id`, `side` and `seq`, or `batch_id` | The batch is stored. The page sends one again until this arrives. |
| `storage-error` | the same, with `kind`, `message`, `retryable` | The batch was not stored. `kind` is its verb. The page gives up if `retryable` is false. |
| `share-ok` | `id` | The hub has the shared text or image. |
| `share-error` | `id`, `message` | It does not. |
| `puppet-selected` | `id` | The choice is kept. |
| `forget-ok` | none | That is done. |
| `error` | plain text | The page shows it; the overlay ignores it. |

A `puppets`, `clips`, `wake-model`, `puppet-select` or `forget` that fails is answered with its verb and `-error`, carrying `message`.

An entry in `avatars` has an `id`, the `file` name the page lists it by, the `contentHash` of its `.vrm`, an `exporter` with a `contentHash` of its own if it has an exporter file, a `creditLine`, and `licenseFlags` whose `creditRequired` makes the page show it. An entry in `clips` has an `action`, a `name`, the `contentHash` of the clip as authored, and a `motion` with the `contentHash` of the file the clients play: JSON that `Clip` in `vr/src/motion.rs` reads. `action` is `idle`, `sit`, `sit-idle`, `stand`, or a gesture's or mood's name; `idle-2` is another `idle`. A turn, in `context`, has a `speaker`, `user` or `live` (the figure), and its `text`.

A reply's `display` holds `markdown`, a `link`, and an `image` or an `object`. An image names its `contentHash` and `mime`: PNG, JPEG, GIF or WebP. An object names its `contentHash`; only the overlay shows it. `point`, `data`, `hold` (seconds, or `false` to run on) and `clear` act on objects as [OBJECTS.md](OBJECTS.md) describes. A client fetches an image or object once the reply shows. In markdown the page renders `mermaid` fences, TeX between `$…$` or `$$…$$`, and `chart` fences: Chart.js JSON, or CSV with a header row and a label column, drawn as lines unless the fence says `chart bar` or `chart scatter`. The overlay shows markdown as plain text.

## Listening

- The client judges where a turn begins and ends, from its sound, and sends the listener nothing between turns.
- A client ignores a `hearing` or `heard` whose `id` is not its open conversation's.
- Every finished turn goes to the hub except pleasantries, closings and stray sounds, by the rule in `docs/identity.js`. A closing ends the conversation.
- The sound of speech pauses a reply being spoken; words cancel it, and without any it resumes.

## Privacy

- Asleep, a client's microphone reaches only its own wake phrase spotter.
- The optional voice filter sends the listener only speech that matches the learned voice. It is not authentication: a similar voice or a recording gets through.
- The server stores each page session's transcript, microphone audio and model audio. The recording includes speech the voice filter kept from the listener.
