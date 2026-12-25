//! What the hub's frames carry for the overlay: a display beside a reply, and speech as Ogg Opus.
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use serde_json::Value;
use voice_core::conversation::Trace;
use voice_core::hub::{Reply, Word};

use crate::audio::{Speaker, RATE};

pub type Hub = voice_core::hub::Hub<Speaker, Display>;

#[derive(Deserialize)]
struct Replied {
    #[serde(flatten)]
    reply: Reply,
    display: Option<Shown>,
}

/// A reply frame: its line, then the image or object its display names.
pub fn reply(body: &[u8]) -> Result<(Reply, Option<Display>), String> {
    let mut parts = body.splitn(2, |&byte| byte == b'\n');
    let Replied { reply, display } = serde_json::from_slice(parts.next().unwrap()).map_err(|error| format!("hub reply unreadable: {error}"))?;
    Ok((reply, display.map(|shown| shown.with(parts.next().unwrap_or_default()))))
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

#[derive(Deserialize, Debug)]
struct Shown {
    markdown: Option<String>,
    link: Option<String>,
    image: Option<serde::de::IgnoredAny>,
    object: Option<serde::de::IgnoredAny>,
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
    /// A binary glTF 2 scene, shown beside those already shown; a reply carries an image or an object, never both, so either is the whole trailer.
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
    /// With the bytes that followed the reply's line, which are the image or the object it names.
    fn with(self, trailer: &[u8]) -> Display {
        let trailer = |carried: bool| (carried && !trailer.is_empty()).then(|| trailer.to_vec());
        Display { markdown: self.markdown, link: self.link, image: trailer(self.image.is_some()), object: trailer(self.object.is_some() && self.image.is_none()), point: self.point, data: self.data, hold: self.hold.as_ref().and_then(Hold::read), clear: self.clear }
    }
}

impl Display {
    /// A display as a hub reply carries it: its JSON and the trailer an image or object travels in.
    pub fn read(json: &[u8], trailer: &[u8]) -> Result<Display, String> {
        serde_json::from_slice::<Shown>(json).map(|shown| shown.with(trailer)).map_err(|error| format!("display: {error}"))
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

#[derive(Deserialize)]
struct Packet {
    words: Vec<Word>,
    audio: String,
}

fn phrase(frame: Value) -> Option<(Vec<Word>, Vec<f32>)> {
    let Packet { words, audio } = serde_json::from_value(frame).ok()?;
    Some((words, decode(&STANDARD.decode(audio).ok()?)?))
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

    fn shown(display: Value, trailer: &[u8]) -> Display {
        let line = json!({ "id": "cube", "stamp": "o1", "commentary": ["Here it is."], "instructions": [], "display": display });
        let (reply, display) = reply(&[format!("{line}\n").as_bytes(), trailer].concat()).unwrap();
        assert_eq!((reply.id.as_str(), reply.stamp.as_str(), reply.commentary.len()), ("cube", "o1", 1));
        display.unwrap()
    }

    #[test]
    fn a_reply_carries_the_image_or_object_its_display_names() {
        let picture = [0x89, b'P', b'N', b'G', b'\n', 0];
        let card = shown(json!({ "link": "https://example.com/q", "image": { "mime": "image/png" } }), &picture);
        assert_eq!(card, Display { link: Some("https://example.com/q".into()), image: Some(picture.to_vec()), ..Display::default() });
        assert!(card.card());
        let object = shown(json!({ "markdown": "A cube", "object": { "mime": "model/gltf-binary" } }), b"glTF\x02\0\0\0");
        assert_eq!(object, Display { markdown: Some("A cube".into()), object: Some(b"glTF\x02\0\0\0".to_vec()), ..Display::default() });
        assert_eq!(reply(br#"{"id":"a","stamp":"a","commentary":[],"instructions":[]}"#).unwrap().1, None);
        assert!(reply(b"{}").is_err());
    }

    #[test]
    fn a_display_that_points_holds_or_clears_leaves_the_panel_and_the_object() {
        let pointed = shown(json!({ "point": "top" }), b"");
        assert_eq!((pointed.items(), pointed.point.as_deref()), (vec!["point"], Some("top")));
        assert!(pointed.addresses_object() && !pointed.card());
        for (hold, read) in [(json!(0), Some(Hold::At(0.0))), (json!(12.5), Some(Hold::At(12.5))), (json!(false), Some(Hold::Run)), (json!(-1), None), (json!(true), None)] {
            let held = shown(json!({ "data": "2026-10-12", "hold": hold }), b"");
            assert_eq!(held.items(), if read.is_some() { vec!["data", "hold"] } else { vec!["data"] });
            assert_eq!(held.hold, read, "hold {hold}");
            assert!(held.addresses_object());
        }
        let cleared = shown(json!({ "clear": true }), b"");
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
