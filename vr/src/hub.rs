//! What the hub's frames carry for the overlay: a display beside a reply, and speech as Ogg Opus.
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use serde_json::Value;
use voice_core::conversation::Trace;
use voice_core::hub::{Reply, Word};

use crate::audio::{Speaker, RATE};
use crate::relay::Asset;

pub type Hub = voice_core::hub::Hub<Speaker, Shown>;

#[derive(Deserialize)]
struct Replied {
    #[serde(flatten)]
    reply: Reply,
    display: Option<Shown>,
}

pub fn reply(body: &[u8]) -> Result<(Reply, Option<Shown>), String> {
    let Replied { reply, display } = serde_json::from_slice(body).map_err(|error| format!("hub reply unreadable: {error}"))?;
    Ok((reply, display))
}

/// Hands the hub a speech frame, or the one that ends a reply's speech.
pub fn speech(hub: &mut Hub, body: &[u8], end: bool, trace: &mut Trace, now: Duration) {
    let Ok(frame) = serde_json::from_slice::<Value>(body) else { return };
    let (Some(id), Some(stamp)) = (frame["id"].as_str(), frame["stamp"].as_str()) else { return };
    let (id, stamp) = (id.to_owned(), stamp.to_owned());
    if end {
        return hub.speech_ended(&id, &stamp, voice_core::hub::status(frame["status"].as_str().unwrap_or("error")), trace, now);
    }
    match phrase(frame) {
        Some((words, samples)) => hub.speech(&id, &stamp, words, samples, trace, now),
        None => hub.speech_ended(&id, &stamp, Err("unreadable speech".into()), trace, now),
    }
}

/// A display as a hub reply carries it: its image or object is named, and fetched once the display is due.
#[derive(Deserialize, Debug)]
pub struct Shown {
    markdown: Option<String>,
    link: Option<String>,
    image: Option<Asset>,
    object: Option<Asset>,
    point: Option<String>,
    data: Option<String>,
    hold: Option<Value>,
    #[serde(default)]
    clear: bool,
}

/// What a hub reply asks to show, as the page's display card does.
#[derive(Debug, Default, PartialEq)]
pub struct Display {
    pub markdown: Option<String>,
    pub link: Option<String>,
    /// The encoded PNG, JPEG, GIF or WebP.
    pub image: Option<Vec<u8>>,
    /// A binary glTF 2 scene, shown beside those already shown; a reply carries an image or an object, never both.
    pub object: Option<Vec<u8>>,
    /// A node in a shown object for the puppet to point at while it speaks: `<node>`, or `<place>:<node>` to choose among objects that share a name.
    pub point: Option<String>,
    pub data: Option<String>,
    pub hold: Option<Hold>,
    /// Removes every shown object first.
    pub clear: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hold {
    At(f32),
    Run,
}

impl Hold {
    fn read(value: &Value) -> Option<Hold> {
        match value {
            Value::Bool(false) => Some(Hold::Run),
            _ => value.as_f64().map(|seconds| seconds as f32).filter(|seconds| seconds.is_finite() && *seconds >= 0.0).map(Hold::At),
        }
    }
}

impl Shown {
    /// The hash of the image or object it names.
    pub fn asset(&self) -> Option<&str> {
        self.image.as_ref().or(self.object.as_ref()).map(|asset| asset.content_hash.as_str())
    }

    /// With the bytes of the image or object it names, where they arrived.
    pub fn with(self, bytes: Option<Vec<u8>>) -> Display {
        let (image, object) = if self.image.is_some() { (bytes, None) } else { (None, bytes) };
        Display { markdown: self.markdown, link: self.link, image, object, point: self.point, data: self.data, hold: self.hold.as_ref().and_then(Hold::read), clear: self.clear }
    }
}

impl Display {
    /// A display's JSON as a hub reply carries it, with the bytes of the image or object it names.
    pub fn read(json: &[u8], bytes: Option<Vec<u8>>) -> Result<Display, String> {
        serde_json::from_slice::<Shown>(json).map(|shown| shown.with(bytes)).map_err(|error| format!("display: {error}"))
    }

    /// Whether it leaves the panel as it is.
    pub fn addresses_object(&self) -> bool {
        self.markdown.is_none() && self.link.is_none() && self.image.is_none() && self.object.is_none()
    }

    /// Whether it carries a card for the panel.
    pub fn card(&self) -> bool {
        self.markdown.is_some() || self.link.is_some() || self.image.is_some()
    }

    pub fn items(&self) -> Vec<&'static str> {
        [(self.clear, "clear"), (self.markdown.is_some(), "markdown"), (self.link.is_some(), "link"), (self.image.is_some(), "image"), (self.object.is_some(), "object"), (self.data.is_some(), "data"), (self.hold.is_some(), "hold"), (self.point.is_some(), "point")]
            .into_iter()
            .filter_map(|(carried, name)| carried.then_some(name))
            .collect()
    }
}

/// The display whose image or object is on its way, with how that settled; later displays wait behind it.
#[derive(Default)]
pub struct Due(Option<(Shown, Option<Result<Vec<u8>, String>>)>);

impl Due {
    /// What to show next, from the displays `next` hands over; `fetch` asks for what one names. One with text shows as text first, then whole; what cannot be had is left out.
    pub fn take(&mut self, next: impl FnOnce() -> Option<Shown>, fetch: impl FnOnce(&str)) -> Option<Display> {
        if let Some((_, settled)) = &mut self.0 {
            let bytes = settled.take()?.map_err(|error| tracing::warn!("a display lacks what it names: {error}")).ok();
            return self.0.take().map(|(shown, _)| shown.with(bytes));
        }
        let mut shown = next()?;
        let Some(hash) = shown.asset() else { return Some(shown.with(None)) };
        fetch(hash);
        let text = (shown.markdown.is_some() || shown.link.is_some()).then(|| Display { markdown: shown.markdown.clone(), link: shown.link.clone(), clear: std::mem::take(&mut shown.clear), ..Display::default() });
        self.0 = Some((shown, None));
        text
    }

    pub fn arrived(&mut self, result: Result<Vec<u8>, String>) {
        if let Some((_, settled)) = &mut self.0 {
            *settled = Some(result);
        }
    }

    /// Asks over a new connection for what the last one did not bring.
    pub fn again(&self, fetch: impl FnOnce(&str)) {
        if let Some((shown, None)) = &self.0 {
            shown.asset().map(fetch);
        }
    }
}

#[derive(Deserialize)]
struct Packet {
    words: Vec<Word>,
    audio: String,
}

fn phrase(frame: Value) -> Option<(Vec<Word>, Vec<f32>)> {
    let Packet { words, audio } = serde_json::from_value(frame).ok()?;
    Some((words, decode(&STANDARD.decode(audio).ok()?)?))
}

/// `voice-vr mouth <frame.json>`: plays a `speech` frame's phrase 640 samples at a time to a second past its end and prints
/// after each how far the mouth is open and its `Viseme`, for `scripts/mouth-parity.mjs` to hold the page's beside.
pub fn mouth(args: &[String]) -> Result<(), String> {
    let [file] = args else { return Err("usage: voice-vr mouth <frame.json>".into()) };
    let frame = std::fs::read(file).map_err(|error| format!("{file}: {error}"))?;
    let (_, samples) = serde_json::from_slice(&frame).ok().and_then(phrase).ok_or_else(|| format!("{file} holds no speech"))?;
    let mut playback = crate::audio::Playback::default();
    playback.push(&samples);
    let mut output = [0.0; 640];
    let stood: Vec<(f32, usize)> = (0..(samples.len() + RATE as usize) / output.len()).map(|_| {
        playback.pull(&mut output);
        let mouth = playback.mouth();
        (mouth.open, mouth.viseme)
    }).collect();
    println!("{}", serde_json::json!(stood));
    Ok(())
}

/// An Ogg file's packets, and the sample its last page ends on.
fn packets(mut bytes: &[u8]) -> Option<(Vec<Vec<u8>>, usize)> {
    let (mut packets, mut open, mut end) = (Vec::new(), Vec::new(), 0);
    while !bytes.is_empty() {
        let (head, rest) = bytes.split_at_checked(27).filter(|(head, _)| head.starts_with(b"OggS"))?;
        end = u64::from_le_bytes(head[6..14].try_into().ok()?) as usize;
        let (sizes, mut body) = rest.split_at_checked(head[26] as usize)?;
        for &size in sizes {
            let (piece, after) = body.split_at_checked(size as usize)?;
            open.extend_from_slice(piece);
            body = after;
            if size < 255 {
                packets.push(std::mem::take(&mut open));
            }
        }
        bytes = body;
    }
    Some((packets, end))
}

fn decode(file: &[u8]) -> Option<Vec<f32>> {
    let (packets, end) = packets(file)?;
    let [head, _tags, audio @ ..] = &packets[..] else { return None };
    let lead = u16::from_le_bytes(head.get(10..12)?.try_into().ok()?) as usize;
    let mut decoder = opus::Decoder::new(RATE, opus::Channels::Mono).ok()?;
    let mut frame = [0.0; RATE as usize * 120 / 1000];
    let mut samples = Vec::new();
    for packet in audio {
        let length = decoder.decode_float(packet, &mut frame, false).ok()?;
        samples.extend_from_slice(&frame[..length]);
    }
    samples.truncate(end);
    samples.drain(..lead.min(samples.len()));
    Some(samples)
}


#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use voice_core::hub::Command;

    fn shown(display: Value) -> Shown {
        let line = json!({ "id": "cube", "stamp": "o1", "commentary": ["Here it is."], "instructions": [], "display": display });
        let (reply, display) = reply(line.to_string().as_bytes()).unwrap();
        assert_eq!((reply.id.as_str(), reply.stamp.as_str(), reply.commentary.len()), ("cube", "o1", 1));
        display.unwrap()
    }

    #[test]
    fn a_display_takes_the_bytes_of_the_image_or_object_it_names() {
        let card = shown(json!({ "link": "https://example.com/q", "image": { "mime": "image/png", "contentHash": "0a" } }));
        assert_eq!(card.asset(), Some("0a"));
        let card = card.with(Some(b"PNG".to_vec()));
        assert_eq!(card, Display { link: Some("https://example.com/q".into()), image: Some(b"PNG".to_vec()), ..Display::default() });
        assert!(card.card());
        let cube = || shown(json!({ "markdown": "A cube", "object": { "mime": "model/gltf-binary", "contentHash": "0b" } }));
        assert_eq!(cube().asset(), Some("0b"));
        assert_eq!(cube().with(Some(b"glTF".to_vec())), Display { markdown: Some("A cube".into()), object: Some(b"glTF".to_vec()), ..Display::default() });
        assert_eq!(cube().with(None), Display { markdown: Some("A cube".into()), ..Display::default() });
        assert!(reply(br#"{"id":"a","stamp":"a","commentary":[],"instructions":[]}"#).unwrap().1.is_none());
        assert!(reply(b"{}").is_err());
    }

    #[test]
    fn a_display_shows_its_text_then_whole_and_those_after_it_wait() {
        let mut queue = std::collections::VecDeque::from([
            shown(json!({ "markdown": "a", "clear": true, "object": { "contentHash": "0a" } })),
            shown(json!({ "markdown": "b" })),
            shown(json!({ "image": { "contentHash": "0c" } })),
        ]);
        let (mut due, asked) = (Due::default(), std::cell::RefCell::new(Vec::new()));
        let fetch = |hash: &str| asked.borrow_mut().push(hash.to_owned());
        due.arrived(Err("left from a session before".into()));
        due.again(fetch);
        let mut take = |due: &mut Due| due.take(|| queue.pop_front(), fetch);
        let text = |text: &str| Display { markdown: Some(text.into()), ..Display::default() };
        assert_eq!(take(&mut due), Some(Display { clear: true, ..text("a") }));
        assert_eq!(take(&mut due), None);
        due.again(fetch);
        due.arrived(Ok(b"glTF".to_vec()));
        due.again(fetch);
        assert_eq!(take(&mut due), Some(Display { object: Some(b"glTF".to_vec()), ..text("a") }));
        assert_eq!([take(&mut due), take(&mut due)], [Some(text("b")), None]);
        due.arrived(Err("no such asset".into()));
        assert_eq!([take(&mut due), take(&mut due)], [Some(Display::default()), None]);
        assert_eq!(*asked.borrow(), ["0a", "0a", "0c"]);
    }

    #[test]
    fn a_display_that_points_holds_or_clears_leaves_the_panel_and_the_object() {
        let pointed = shown(json!({ "point": "top" })).with(None);
        assert_eq!((pointed.items(), pointed.point.as_deref()), (vec!["point"], Some("top")));
        assert!(pointed.addresses_object() && !pointed.card());
        for (hold, read) in [(json!(0), Some(Hold::At(0.0))), (json!(12.5), Some(Hold::At(12.5))), (json!(false), Some(Hold::Run)), (json!(-1), None), (json!(true), None)] {
            let held = shown(json!({ "data": "2026-10-12", "hold": hold })).with(None);
            assert_eq!(held.items(), if read.is_some() { vec!["data", "hold"] } else { vec!["data"] });
            assert_eq!(held.hold, read, "hold {hold}");
            assert!(held.addresses_object());
        }
        let cleared = shown(json!({ "clear": true })).with(None);
        assert_eq!(cleared.items(), ["clear"]);
        assert!(cleared.clear && cleared.addresses_object() && !cleared.card());
    }

    #[test]
    fn a_phrase_as_the_host_sends_it_plays_whole_with_its_words() {
        let (mut hub, mut trace, now) = (Hub::new(Speaker::default(), "test".into()), Trace::default(), Duration::ZERO);
        hub.opened();
        let mut frame: Value = serde_json::from_str(include_str!("../golden/speech.json")).unwrap();
        (frame["id"], frame["stamp"]) = ("a".into(), "a".into());
        let (reply, display) = reply(json!({ "id": "a", "stamp": "a", "commentary": ["The printer is idle."], "instructions": [] }).to_string().as_bytes()).unwrap();
        hub.reply(reply, display, &mut trace);
        speech(&mut hub, frame.to_string().as_bytes(), false, &mut trace, now);
        speech(&mut hub, json!({ "id": "a", "stamp": "a", "status": "complete" }).to_string().as_bytes(), true, &mut trace, now);
        let queued = hub.player.0.lock().unwrap().queued();
        assert!((RATE as usize..2 * RATE as usize).contains(&queued), "{queued} samples");
        let mut samples = vec![0.0; queued + RATE as usize];
        let (held, rest) = samples.split_at_mut(RATE as usize / 5);
        hub.player.0.lock().unwrap().pull(held);
        hub.player.0.lock().unwrap().pull(rest);
        let peak = samples.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        assert!((0.1..=1.0).contains(&peak), "peak {peak}");
        hub.step(&mut trace, now);
        assert!(hub.drain().contains(&Command::Frame("hub-heard", json!({ "id": "a", "stamp": "a", "heard": "spoken", "said": "The printer is idle." }))));
    }

    #[test]
    fn a_cut_file_is_unreadable_rather_than_a_panic() {
        let frame: Value = serde_json::from_str(include_str!("../golden/speech.json")).unwrap();
        let file = STANDARD.decode(frame["audio"].as_str().unwrap()).unwrap();
        assert!(decode(&file).is_some());
        for length in 0..200 {
            assert!(decode(&file[..length]).is_none_or(|samples| samples.is_empty()), "{length} bytes");
        }
    }
}
