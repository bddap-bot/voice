use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};

const ALPN: &[u8] = b"voice-web/1";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest a transfer may wait for its start or its next chunk: a large asset over a slow link takes longer than this in all.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_FRAME: usize = 32 << 20;
/// An avatar's exporter file runs to a gigabyte.
const MAX_ASSET: usize = 2 << 30;
const STOP_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Deserialize)]
pub struct Token {
    endpoint_id: String,
    relay_url: Option<String>,
    secret: String,
}

impl Token {
    pub fn decode(raw: &str) -> Result<Token, String> {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(raw.trim().trim_end_matches('=')).map_err(|_| "the token is not base64url")?;
        serde_json::from_slice(&bytes).map_err(|_| "the token is missing pieces".to_owned())
    }
}

#[derive(Clone, Deserialize)]
pub struct Avatar {
    pub id: String,
    #[serde(rename = "contentHash")]
    pub content_hash: String,
    #[serde(default)]
    pub exporter: Option<Asset>,
}

/// What names an asset: the hash of its bytes, by which it is asked for.
#[derive(Clone, Debug, Deserialize)]
pub struct Asset {
    #[serde(rename = "contentHash")]
    pub content_hash: String,
}

#[derive(Deserialize)]
pub struct Catalog {
    pub avatars: Vec<Avatar>,
}

#[derive(Deserialize)]
pub struct ClipEntry {
    pub action: String,
    pub name: String,
    /// The clip as authored, which an arm spread is measured against.
    #[serde(rename = "contentHash")]
    pub content_hash: String,
    /// The clip as joint motion, where the server has it so.
    pub motion: Option<Asset>,
}

#[derive(Deserialize)]
struct Clips {
    clips: Vec<ClipEntry>,
}

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Encoding {
    Gzip,
    Identity,
}

#[derive(Deserialize)]
struct Start {
    size: usize,
    #[serde(rename = "originalSize")]
    original_size: usize,
    encoding: Encoding,
}

/// An asset on its way.
pub struct Transfer {
    hash: String,
    start: Option<Start>,
    sent: Vec<u8>,
    deadline: Instant,
}

impl Transfer {
    pub fn new(hash: &str) -> Transfer {
        Transfer { hash: hash.to_owned(), start: None, sent: Vec::new(), deadline: Instant::now() + TRANSFER_TIMEOUT }
    }

    /// The body of the `asset` request that starts it.
    pub fn request(&self) -> Value {
        json!({ "contentHash": self.hash, "encodings": ["gzip"] })
    }

    /// When it is given up unless another of its frames comes.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Takes a frame from the server, and returns the asset or why it failed once that is settled; a frame that is not this asset's changes nothing.
    pub fn frame(&mut self, verb: &str, body: &[u8]) -> Option<Result<Vec<u8>, String>> {
        let step = verb.strip_prefix("asset-")?;
        let (head, chunk) = split(body);
        let value: Value = if matches!(step, "start" | "error") { serde_json::from_str(head).ok()? } else { json!({ "contentHash": head }) };
        if value["contentHash"] != *self.hash {
            return None;
        }
        self.deadline = Instant::now() + TRANSFER_TIMEOUT;
        match (step, &self.start) {
            ("error", _) => Some(Err(message(body))),
            ("start", None) => match serde_json::from_value::<Start>(value) {
                Ok(start) if [start.size, start.original_size].iter().all(|size| (1..=MAX_ASSET).contains(size)) => {
                    self.sent.reserve(start.size);
                    self.start = Some(start);
                    None
                }
                _ => Some(Err("invalid asset transfer".into())),
            },
            ("chunk", Some(start)) => {
                self.sent.extend_from_slice(chunk);
                (self.sent.len() > start.size).then(|| Err("exceeds its advertised size".into()))
            }
            ("end", Some(start)) if self.sent.len() < start.size => Some(Err("incomplete transfer".into())),
            ("end", Some(start)) => {
                let sent = std::mem::take(&mut self.sent);
                let bytes = match start.encoding {
                    Encoding::Identity => sent,
                    Encoding::Gzip => {
                        let mut bytes = Vec::with_capacity(start.original_size);
                        if let Err(error) = flate2::read::GzDecoder::new(sent.as_slice()).take(start.original_size as u64 + 1).read_to_end(&mut bytes) {
                            return Some(Err(error.to_string()));
                        }
                        bytes
                    }
                };
                Some(if bytes.len() == start.original_size && sha256(&bytes) == self.hash { Ok(bytes) } else { Err("the asset sent is not the one asked for".into()) })
            }
            // Left from a transfer of the same asset given up here before.
            (_, None) => None,
            _ => Some(Err(format!("asset {step} out of order"))),
        }
    }
}

pub struct Relay {
    wire: Box<dyn Wire + Send>,
    cache: PathBuf,
    broken: bool,
}

/// How frames reach the voice server and come back: an iroh stream, or in tests a scripted server.
trait Wire {
    fn send(&mut self, frame: &[u8]) -> Result<(), String>;
    fn recv(&mut self, deadline: Instant) -> Result<Vec<u8>, String>;
    fn listen(&mut self) -> mpsc::Receiver<Result<Vec<u8>, String>>;
}

struct Iroh {
    runtime: Arc<tokio::runtime::Runtime>,
    endpoint: iroh::Endpoint,
    connection: iroh::endpoint::Connection,
    send: Option<iroh::endpoint::SendStream>,
    recv: Option<iroh::endpoint::RecvStream>,
}

async fn read_frame(recv: &mut iroh::endpoint::RecvStream) -> Result<Vec<u8>, String> {
    let mut length = [0u8; 4];
    recv.read_exact(&mut length).await.map_err(|error| format!("relay read: {error}"))?;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err(format!("relay frame of {length} bytes"));
    }
    let mut frame = vec![0u8; length];
    recv.read_exact(&mut frame).await.map_err(|error| format!("relay read: {error}"))?;
    Ok(frame)
}

pub fn split(frame: &[u8]) -> (&str, &[u8]) {
    let end = frame.iter().position(|&byte| byte == b'\n').unwrap_or(frame.len());
    (std::str::from_utf8(&frame[..end]).unwrap_or(""), frame.get(end + 1..).unwrap_or(&[]))
}

pub fn message(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body).ok().and_then(|value| value["message"].as_str().map(str::to_owned)).unwrap_or_else(|| String::from_utf8_lossy(body).into_owned())
}

fn dial(address: &iroh::EndpointAddr) -> Result<Iroh, String> {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().map_err(|error| format!("relay runtime: {error}"))?;
    let endpoint = runtime.block_on(iroh::Endpoint::builder(iroh::endpoint::presets::N0).bind()).map_err(|error| format!("relay endpoint: {error}"))?;
    let opened = runtime.block_on(async {
        let connection = endpoint.connect(address.clone(), ALPN).await.map_err(|error| format!("relay transport failed: {error}"))?;
        let (send, recv) = connection.open_bi().await.map_err(|error| format!("relay stream: {error}"))?;
        Ok::<_, String>((connection, send, recv))
    });
    match opened {
        Ok((connection, send, recv)) => Ok(Iroh { runtime: Arc::new(runtime), endpoint, connection, send: Some(send), recv: Some(recv) }),
        Err(error) => {
            runtime.block_on(endpoint.close());
            Err(error)
        }
    }
}

impl Relay {
    pub fn connect(token: &Token, cache: &Path) -> Result<Relay, String> {
        Relay::connect_while(token, cache, |_| false)
    }

    /// Dials until the transport opens, asking `again` with each failure whether to dial once more; each dial binds a fresh endpoint, so a network that came up since is used.
    pub fn connect_while(token: &Token, cache: &Path, mut again: impl FnMut(&str) -> bool) -> Result<Relay, String> {
        let id: iroh::EndpointId = token.endpoint_id.parse().map_err(|_| "the token's endpoint id is invalid")?;
        let mut address = iroh::EndpointAddr::new(id);
        if let Some(url) = &token.relay_url {
            address = address.with_relay_url(url.parse::<iroh::RelayUrl>().map_err(|_| "the token's relay url is invalid")?);
        }
        let cache = cache.join(&token.endpoint_id);
        std::fs::create_dir_all(&cache).map_err(|error| format!("{}: {error}", cache.display()))?;
        let mut relay = loop {
            match dial(&address) {
                Ok(dialed) => break Relay { wire: Box::new(dialed), cache: cache.clone(), broken: false },
                Err(error) if again(&error) => tracing::warn!("{error}, dialing again"),
                Err(error) => return Err(error),
            }
        };
        relay.send(json!({ "auth": token.secret }).to_string().as_bytes())?;
        let reply: Value = serde_json::from_slice(&relay.recv(Instant::now() + REQUEST_TIMEOUT)?).map_err(|_| "authentication reply is not JSON")?;
        if reply["ok"].as_bool() != Some(true) {
            return Err("token rejected".into());
        }
        Ok(relay)
    }

    fn send(&mut self, frame: &[u8]) -> Result<(), String> {
        if self.broken {
            return Err("the relay stream lost its framing".into());
        }
        self.wire.send(frame)
    }

    fn recv(&mut self, deadline: Instant) -> Result<Vec<u8>, String> {
        if self.broken {
            return Err("the relay stream lost its framing".into());
        }
        let frame = self.wire.recv(deadline);
        self.broken = frame.is_err();
        frame
    }

    /// Hands every later frame to a channel that a waiting reader can give up on at any moment; the channel closes when the stream ends.
    pub fn listen(&mut self) -> mpsc::Receiver<Result<Vec<u8>, String>> {
        self.wire.listen()
    }

    /// Sends `verb`, with a JSON body when there is one.
    pub fn post(&mut self, verb: &str, body: Option<&Value>) -> Result<(), String> {
        match body {
            Some(body) => self.send(format!("{verb}\n{body}").as_bytes()),
            None => self.send(verb.as_bytes()),
        }
    }

    /// Ends this connection's session, drops its pending requests, and deletes the standing instructions, as the page's Reset does.
    pub fn forget(&mut self) -> Result<(), String> {
        self.exchange(b"forget", "forget", "forget-ok").map(drop)
    }

    fn request(&mut self, verb: &str) -> Result<Vec<u8>, String> {
        self.exchange(verb.as_bytes(), verb, verb)
    }

    fn exchange(&mut self, frame: &[u8], verb: &str, reply_verb: &str) -> Result<Vec<u8>, String> {
        self.send(frame)?;
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        loop {
            let frame = self.recv(deadline)?;
            let (reply, body) = split(&frame);
            if reply == reply_verb {
                return Ok(body.to_vec());
            }
            if reply == format!("{verb}-error") {
                return Err(format!("{verb}: {}", message(body)));
            }
        }
    }

    pub fn catalog(&mut self) -> Result<Catalog, String> {
        serde_json::from_slice(&self.request("puppets")?).map_err(|error| format!("puppet catalog: {error}"))
    }

    pub fn clips(&mut self) -> Result<Vec<ClipEntry>, String> {
        Ok(serde_json::from_slice::<Clips>(&self.request("clips")?).map_err(|error| format!("clip catalog: {error}"))?.clips)
    }

    /// The file `avatar` is worn from: its exporter file where the catalog serves one, else its `.vrm`.
    pub fn figure(&mut self, avatar: &Avatar) -> Result<Vec<u8>, String> {
        match &avatar.exporter {
            Some(exporter) => self.asset(&exporter.content_hash, "glb"),
            None => self.asset(&avatar.content_hash, "vrm"),
        }
    }

    pub fn motion(&mut self, clip: &ClipEntry) -> Result<Vec<u8>, String> {
        self.asset(&clip.motion.as_ref().ok_or("the server has no motion for it")?.content_hash, "motion")
    }

    /// The asset with this hash, from the cache or the server; `extension` only names its file in the cache.
    fn asset(&mut self, hash: &str, extension: &str) -> Result<Vec<u8>, String> {
        if !hex(hash) {
            return Err("the catalog's content hash is not hex".into());
        }
        let cached = self.cache.join(format!("{hash}.{extension}"));
        if let Ok(bytes) = std::fs::read(&cached) {
            return Ok(bytes);
        }
        let mut transfer = Transfer::new(hash);
        self.post("asset", Some(&transfer.request()))?;
        let bytes = loop {
            let frame = self.recv(transfer.deadline())?;
            let (verb, body) = split(&frame);
            let Some(settled) = transfer.frame(verb, body) else { continue };
            // The server streams an asset to its end once started, so a reader that stops early leaves its frames ahead of every later reply.
            self.broken = settled.is_err() && !matches!(verb, "asset-end" | "asset-error");
            break settled?;
        };
        // The preview thread and a picked appearance can fetch the same asset at once.
        static WRITES: AtomicU64 = AtomicU64::new(0);
        let temporary = cached.with_extension(format!("{extension}.{}-{}.tmp", std::process::id(), WRITES.fetch_add(1, Ordering::Relaxed)));
        if let Err(error) = std::fs::write(&temporary, &bytes).and_then(|()| std::fs::rename(&temporary, &cached)) {
            tracing::warn!("{} not cached: {error}", cached.display());
        }
        Ok(bytes)
    }
}

fn hex(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl Wire for Iroh {
    fn send(&mut self, frame: &[u8]) -> Result<(), String> {
        let length = u32::try_from(frame.len()).map_err(|_| "frame too large")?;
        let send = self.send.as_mut().expect("the send stream leaves only when the relay drops");
        self.runtime.block_on(async {
            send.write_all(&length.to_le_bytes()).await?;
            send.write_all(frame).await
        })
        .map_err(|error| format!("relay write: {error}"))
    }

    fn recv(&mut self, deadline: Instant) -> Result<Vec<u8>, String> {
        let Some(recv) = self.recv.as_mut() else {
            return Err("the relay stream lost its framing".into());
        };
        self.runtime.block_on(async { tokio::time::timeout(deadline.saturating_duration_since(Instant::now()), read_frame(recv)).await.map_err(|_| "the relay went quiet".to_owned())? })
    }

    fn listen(&mut self) -> mpsc::Receiver<Result<Vec<u8>, String>> {
        let (sender, receiver) = mpsc::channel();
        if let Some(mut recv) = self.recv.take() {
            self.runtime.spawn(async move {
                loop {
                    let frame = read_frame(&mut recv).await;
                    let failed = frame.is_err();
                    if sender.send(frame).is_err() || failed {
                        break;
                    }
                }
            });
        }
        receiver
    }
}

impl Drop for Iroh {
    /// Delivers what was sent, then closes the connection, so the server ends this connection's session now rather than at an idle timeout.
    /// The endpoint's close waits for the peer to acknowledge, up to iroh's own probe timeout; that wait runs off the dropping thread, which is often the render loop.
    fn drop(&mut self) {
        let (runtime, connection, endpoint) = (self.runtime.clone(), self.connection.clone(), self.endpoint.clone());
        let mut send = self.send.take();
        std::thread::spawn(move || {
            runtime.block_on(async {
                if let Some(send) = send.as_mut() {
                    if send.finish().is_ok() {
                        let _ = tokio::time::timeout(STOP_TIMEOUT, send.stopped()).await;
                    }
                }
                connection.close(iroh::endpoint::VarInt::from_u32(0), b"done");
                endpoint.close().await;
            })
        });
    }
}

/// A relay to a scripted server, which answers each request frame with the frames it returns.
#[cfg(test)]
pub fn scripted(cache: &Path, server: impl FnMut(&str, &Value) -> Vec<Vec<u8>> + Send + 'static) -> Relay {
    struct Script<F> {
        server: F,
        queued: std::collections::VecDeque<Vec<u8>>,
    }
    impl<F: FnMut(&str, &Value) -> Vec<Vec<u8>>> Wire for Script<F> {
        fn send(&mut self, frame: &[u8]) -> Result<(), String> {
            let (verb, body) = split(frame);
            let answer = (self.server)(verb, &serde_json::from_slice(body).unwrap_or_default());
            self.queued.extend(answer);
            Ok(())
        }
        fn recv(&mut self, _: Instant) -> Result<Vec<u8>, String> {
            self.queued.pop_front().ok_or_else(|| "the relay went quiet".to_owned())
        }
        fn listen(&mut self) -> mpsc::Receiver<Result<Vec<u8>, String>> {
            mpsc::channel().1
        }
    }
    std::fs::create_dir_all(cache).unwrap();
    Relay { wire: Box::new(Script { server, queued: Default::default() }), cache: cache.to_owned(), broken: false }
}

pub fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The hash of `bytes`, and the frames the server sends them in, gzipped or as stored.
#[cfg(test)]
pub fn served(bytes: &[u8], gzip: bool) -> (String, Vec<Vec<u8>>) {
    use std::io::Write;
    let hash = sha256(bytes);
    let sent = if gzip {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    } else {
        bytes.to_vec()
    };
    let start = json!({ "contentHash": hash, "size": sent.len(), "originalSize": bytes.len(), "encoding": if gzip { "gzip" } else { "identity" } });
    let mut frames = vec![format!("asset-start\n{start}").into_bytes()];
    for chunk in sent.chunks(1000) {
        frames.push([format!("asset-chunk\n{hash}\n").as_bytes(), chunk].concat());
    }
    frames.push(format!("asset-end\n{hash}").into_bytes());
    (hash, frames)
}

/// A server that answers `puppets` with `catalog`, `clips` with none, and an asset it holds with that asset.
#[cfg(test)]
pub fn serving(cache: &Path, catalog: Value, assets: impl IntoIterator<Item = (String, Vec<Vec<u8>>)>) -> Relay {
    let assets: std::collections::HashMap<_, _> = assets.into_iter().collect();
    scripted(cache, move |verb, request| match verb {
        "puppets" => vec![format!("puppets\n{catalog}").into_bytes()],
        "clips" => vec![b"clips\n{\"clips\":[]}".to_vec()],
        "asset" => assets.get(request["contentHash"].as_str().unwrap()).cloned().unwrap_or_else(|| vec![format!("asset-error\n{}", json!({ "contentHash": request["contentHash"], "message": "no such asset" })).into_bytes()]),
        _ => Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_decodes_from_unpadded_base64url() {
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"endpoint_id":"abc","relay_url":"https://relay.example/","secret":"s?>"}"#);
        let token = Token::decode(&format!(" {encoded}\n")).unwrap();
        assert_eq!((token.endpoint_id.as_str(), token.relay_url.as_deref(), token.secret.as_str()), ("abc", Some("https://relay.example/"), "s?>"));
        assert!(Token::decode("not a token!").is_err());
    }

    #[test]
    fn a_frame_splits_at_its_first_newline() {
        assert_eq!(split(b"asset-chunk\nid\n\x00\n"), ("asset-chunk", &b"id\n\x00\n"[..]));
        assert_eq!(split(b"clips"), ("clips", &b""[..]));
    }

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("voice-vr-relay-{name}-{}", std::process::id()))
    }

    #[test]
    fn a_figure_is_its_exporter_file_where_it_has_one_and_a_cached_asset_is_not_asked_for_again() {
        let cache = scratch("figure");
        let (exporter, vrm, clip) = (served(b"exported", false), served(b"imported", true), served(b"moved", true));
        let avatar = Avatar { id: "a".into(), content_hash: vrm.0.clone(), exporter: Some(Asset { content_hash: exporter.0.clone() }) };
        let plain = Avatar { exporter: None, ..avatar.clone() };
        let entry = ClipEntry { action: "wave".into(), name: "Wave.fbx".into(), content_hash: "00".into(), motion: Some(Asset { content_hash: clip.0.clone() }) };
        let files = [format!("{}.glb", exporter.0), format!("{}.vrm", vrm.0), format!("{}.motion", clip.0)];
        let mut relay = serving(&cache, json!({}), [exporter, vrm, clip]);
        for _ in 0..2 {
            assert_eq!([relay.figure(&avatar), relay.figure(&plain), relay.motion(&entry)], [Ok(b"exported".to_vec()), Ok(b"imported".to_vec()), Ok(b"moved".to_vec())]);
            relay = scripted(&cache, |_, _| Vec::new());
        }
        assert!(relay.motion(&ClipEntry { motion: None, ..entry }).unwrap_err().contains("no motion"));
        for file in files {
            assert!(cache.join(&file).exists(), "{file}");
        }
        std::fs::remove_dir_all(&cache).unwrap();
    }

    #[test]
    fn an_asset_the_server_lacks_or_changes_is_refused_and_not_cached_and_the_next_still_arrives() {
        let cache = scratch("refused");
        let (hash, mut frames) = served(b"exported", false);
        frames[1] = [format!("asset-chunk\n{hash}\n").as_bytes(), b"EXPORTED"].concat();
        let other = served(b"other", true);
        let other_hash = other.0.clone();
        let mut relay = serving(&cache, json!({}), [(hash.clone(), frames), other]);
        assert!(relay.asset(&hash, "glb").unwrap_err().contains("not the one asked for"));
        assert!(!cache.join(format!("{hash}.glb")).exists());
        assert_eq!(relay.asset("0123abcd", "vrm").unwrap_err(), "no such asset");
        assert_eq!(relay.asset(&other_hash, "vrm").unwrap(), b"other");
        std::fs::remove_dir_all(&cache).unwrap();
    }

    #[test]
    fn a_transfer_out_of_order_or_over_its_size_fails_and_another_asset_s_frames_change_nothing() {
        let (hash, frames) = served(&[7; 5000], false);
        let parts: Vec<_> = frames.iter().map(|frame| split(frame)).collect();
        let mut transfer = Transfer::new(&hash);
        for (verb, body) in [("asset-chunk", &b"ff\nother"[..]), ("asset-end", b"ff"), ("speech", b"{}"), parts[0]] {
            assert_eq!(transfer.frame(verb, body), None);
        }
        assert!(transfer.frame(parts[0].0, parts[0].1).unwrap().is_err(), "a second start");
        let mut long = Transfer::new(&hash);
        let settled: Vec<_> = [1, 6, 0, 1, 2, 3, 4, 5, 5].iter().filter_map(|&part| long.frame(parts[part].0, parts[part].1)).collect();
        assert_eq!(settled, [Err("exceeds its advertised size".into())]);
        let mut short = Transfer::new(&hash);
        let settled: Vec<_> = [0, 1, 6].iter().filter_map(|&part| short.frame(parts[part].0, parts[part].1)).collect();
        assert_eq!(settled, [Err("incomplete transfer".into())]);
    }

    #[test]
    fn a_transfer_waits_its_timeout_again_after_each_chunk_of_its_own_not_in_all() {
        struct Timed {
            frames: std::collections::VecDeque<Vec<u8>>,
            deadlines: Arc<std::sync::Mutex<Vec<Instant>>>,
        }
        impl Wire for Timed {
            fn send(&mut self, _: &[u8]) -> Result<(), String> {
                Ok(())
            }
            fn recv(&mut self, deadline: Instant) -> Result<Vec<u8>, String> {
                self.deadlines.lock().unwrap().push(deadline);
                std::thread::sleep(Duration::from_millis(5));
                self.frames.pop_front().ok_or_else(|| "the relay went quiet".to_owned())
            }
            fn listen(&mut self) -> mpsc::Receiver<Result<Vec<u8>, String>> {
                mpsc::channel().1
            }
        }
        let cache = std::env::temp_dir().join(format!("voice-vr-relay-timed-{}", std::process::id()));
        std::fs::create_dir_all(&cache).unwrap();
        let (hash, mut frames) = served(&(0..4000u64).scan(1u64, |x, _| { *x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); Some((*x >> 56) as u8) }).collect::<Vec<_>>(), true);
        frames.insert(2, b"asset-chunk\nb\nother".to_vec());
        let chunks = frames.len() - 3;
        let deadlines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut relay = Relay { wire: Box::new(Timed { frames: frames.into(), deadlines: deadlines.clone() }), cache: cache.clone(), broken: false };
        relay.asset(&hash, "vrm").unwrap();
        let deadlines = deadlines.lock().unwrap();
        assert!(chunks >= 2 && deadlines.len() == chunks + 3);
        assert!(deadlines[1] > deadlines[0], "the start waits anew");
        assert_eq!(deadlines[3], deadlines[2], "another transfer's chunk does not");
        assert!(deadlines[4] > deadlines[3], "a chunk of its own does");
        std::fs::remove_dir_all(&cache).unwrap();
    }

    #[test]
    fn a_transfer_given_up_midway_fails_the_next_request_at_once_instead_of_waiting_behind_its_frames() {
        let cache = std::env::temp_dir().join(format!("voice-vr-relay-abandoned-{}", std::process::id()));
        let (hash, mut frames) = served(&[7; 5000], true);
        frames[0] = format!("asset-start\n{}", json!({ "contentHash": hash, "size": 9, "originalSize": 5000, "encoding": "gzip" })).into_bytes();
        let requests = Arc::new(AtomicU64::new(0));
        let counted = requests.clone();
        let mut relay = scripted(&cache, move |_, _| {
            counted.fetch_add(1, Ordering::Relaxed);
            frames.clone()
        });
        assert!(relay.asset(&hash, "vrm").unwrap_err().contains("exceeds its advertised size"));
        assert!(relay.asset("01", "vrm").unwrap_err().contains("lost its framing"));
        assert_eq!(requests.load(Ordering::Relaxed), 1, "nothing is asked of a stream still carrying another transfer");
        std::fs::remove_dir_all(&cache).unwrap();
    }
}
