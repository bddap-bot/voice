use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::audio::{PlaybackBuffer, CAPACITY, RATE};
use crate::conversation::Trace;
use crate::identity::{closes, for_hub};
use crate::turn::settle;

const UNANSWERED: Duration = Duration::from_secs(3);
const TURN_START: Duration = Duration::from_secs(20);
pub const TURN_QUIET: Duration = Duration::from_millis(1500);
const ASLEEP: &str = "Live is asleep";

#[derive(Debug, PartialEq)]
pub struct Tell(pub String);

impl Tell {
    pub fn event(&self) -> Value {
        json!({ "type": "session.context.append", "channel": "developer", "content": [{ "type": "input_text", "text": self.0 }] })
    }
}

#[derive(Debug, PartialEq)]
pub enum Command {
    Frame(&'static str, Value),
    Tell(Tell),
    Renew(crate::conversation::Wake),
}

#[derive(Deserialize, Debug)]
struct Reply {
    id: String,
    stamp: String,
    commentary: Vec<String>,
    instructions: Vec<String>,
    display: Option<Shown>,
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

    /// Whether it only speaks to the shown object, leaving the panel and the object as they are.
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

const SPEECH_RATE: usize = 22_050;

#[derive(Deserialize)]
struct Packet {
    rate: usize,
    part: usize,
    offset: usize,
    words: Vec<Word>,
    pcm: String,
}

#[derive(Deserialize)]
struct Word {
    word: String,
    start: usize,
    end: usize,
}

struct Speech {
    id: String,
    stamp: String,
    display: Option<Display>,
    expected: VecDeque<(usize, String)>,
    part: Option<usize>,
    words: VecDeque<Word>,
    word_end: usize,
    received: usize,
    previous: f32,
    pending: Vec<f32>,
    submitted: usize,
    said: String,
    deadline: Option<Instant>,
    status: Option<Result<(), &'static str>>,
}

fn output_samples(input: usize) -> usize {
    input * RATE as usize / SPEECH_RATE
}

impl Speech {
    fn new(reply: Reply, display: Option<Display>) -> Self {
        let expected = reply.commentary.iter().enumerate().flat_map(|(part, text)| text.split_whitespace().map(move |word| (part, word.to_owned()))).collect();
        Self {
            id: reply.id, stamp: reply.stamp, display, expected, part: None, words: VecDeque::new(),
            word_end: 0, received: 0, previous: 0.0, pending: Vec::new(), submitted: 0,
            said: String::new(), deadline: None, status: None,
        }
    }

    fn receive(&mut self, frame: Value, end: bool, available: usize) {
        if self.status.is_some() {
            return;
        }
        self.deadline = None;
        if end {
            self.status = Some(match frame["status"].as_str() {
                Some("complete") if self.received > 0 && self.received == self.word_end && self.expected.is_empty() => Ok(()),
                Some("complete") => Err("incomplete speech"),
                Some("cancelled") => Err("cancelled"),
                _ => Err("error"),
            });
        } else if let Err(error) = serde_json::from_value(frame).map_err(|_| "invalid packet").and_then(|packet| self.push(packet, available)) {
            self.status = Some(Err(error));
        }
    }

    fn push(&mut self, packet: Packet, available: usize) -> Result<(), &'static str> {
        if packet.rate != SPEECH_RATE || packet.offset != self.received ||
            (if packet.words.is_empty() { self.part != Some(packet.part) } else { self.word_end != self.received }) {
            return Err("invalid speech sequence");
        }
        for word in packet.words {
            let (part, expected) = self.expected.pop_front().ok_or("unexpected word")?;
            if part != packet.part || word.word != expected || word.start < self.word_end || word.end <= word.start {
                return Err("invalid word timing");
            }
            self.word_end = word.end;
            self.words.push_back(word);
        }
        self.part = Some(packet.part);
        let bytes = STANDARD.decode(packet.pcm).map_err(|_| "invalid speech encoding")?;
        let total = self.received + bytes.len() / 2;
        if bytes.is_empty() || bytes.len() % 2 != 0 || total > self.word_end {
            return Err("invalid speech length");
        }
        if output_samples(total) - output_samples(self.received) > available {
            return Err("speech buffer overflow");
        }
        // Interpolate on the reply clock so splitting a phrase across packets never changes its samples.
        for pair in bytes.chunks_exact(2) {
            let current = i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32768.0;
            if self.received == 0 {
                self.previous = current;
            }
            let start = self.received * RATE as usize;
            for i in output_samples(self.received)..output_samples(self.received + 1) {
                let fraction = ((i + 1) * SPEECH_RATE - start) as f32 / RATE as f32;
                self.pending.push(self.previous + fraction * (current - self.previous));
            }
            self.previous = current;
            self.received += 1;
        }
        Ok(())
    }

    fn heard(self, reason: Option<&str>) -> Command {
        let mut said = self.said.trim();
        if said.len() > 8192 {
            said = &said[..(0..=8192).rev().find(|&at| said.is_char_boundary(at)).unwrap_or(0)];
        }
        let mut receipt = json!({ "id": self.id, "stamp": self.stamp });
        match reason {
            _ if said.is_empty() => {
                receipt["heard"] = "dropped".into();
                receipt["reason"] = reason.unwrap_or("no speech").into();
            }
            Some(reason) => {
                receipt["heard"] = "cut".into();
                receipt["said"] = said.into();
                receipt["reason"] = reason.into();
            }
            None => {
                receipt["heard"] = "spoken".into();
                receipt["said"] = said.into();
            }
        }
        Command::Frame("hub-heard", receipt)
    }
}

#[derive(Default)]
pub struct Hub {
    out: Vec<Command>,
    pub played: Arc<Mutex<PlaybackBuffer>>,
    pub actions: Vec<Option<String>>,
    waiting: HashSet<String>,
    /// The newest hand-off sent to the hub.
    sent: Option<String>,
    replies: VecDeque<Speech>,
    request_end: Option<Instant>,
    pending_standing: Option<Vec<String>>,
    standing: Vec<String>,
    pub renewing: bool,
    sleeping: bool,
    display: Option<Display>,
    held: Option<Held>,
    heard_at: Option<Instant>,
    /// Whether the turn judge hears the speech so far as a finished turn, and when its speech ended.
    finished: bool,
    speech_end: Option<Instant>,
    /// How long after the speech ended Live's last word of each recent turn arrived, and the end the newest was measured from: the page's `HandOffHold.lags` and `measured`.
    lags: VecDeque<Duration>,
    measured: Option<Instant>,
    draft: String,
}

/// A hand-off waiting for the speech to finish its thought.
struct Held {
    id: String,
    since: Instant,
    delegated: bool,
}

fn has_word(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

fn stamp() -> String {
    format!("{:016x}{:016x}", fastrand::u64(..), fastrand::u64(..))
}

impl Hub {
    pub fn drain(&mut self) -> Vec<Command> {
        std::mem::take(&mut self.out)
    }

    /// The newest display a reply carried, once.
    pub fn take_display(&mut self) -> Option<Display> {
        self.display.take()
    }

    pub fn sleeping(&self) -> bool {
        self.sleeping
    }

    pub fn delegated(&mut self, id: &str, trace: &mut Trace, now: Instant) {
        if trace.ends_request() {
            self.hand_off(id, trace, now);
        } else {
            self.due(id.to_owned(), now, true);
        }
    }

    /// A hand-off is due: it waits for the turn to end, and a later one joins a hand-off already held, under Live's newest id.
    fn due(&mut self, id: String, now: Instant, delegated: bool) {
        let since = self.held.as_ref().map_or(now, |held| held.since);
        self.held = Some(Held { id, since, delegated });
    }

    /// The page's `HandOffHold.measure`.
    fn measure(&mut self) {
        let Some((end, lag)) = self.speech_end.zip(self.heard_at).and_then(|(end, heard)| heard.checked_duration_since(end).map(|lag| (end, lag))).filter(|(_, lag)| !lag.is_zero()) else { return };
        match self.lags.back_mut() {
            Some(last) if self.measured == Some(end) => *last = (*last).max(lag),
            _ => {
                self.lags.push_back(lag);
                self.lags.drain(..self.lags.len().saturating_sub(crate::turn::lags()));
            }
        }
        self.measured = Some(end);
    }

    /// The turn judge calls the speech so far unfinished.
    pub fn turn_open(&mut self) {
        (self.finished, self.speech_end) = (false, None);
    }

    /// The turn judge calls the speech so far a finished turn, which ended at `speech_end` if known.
    pub fn turn_ended(&mut self, speech_end: Option<Instant>) {
        (self.finished, self.speech_end) = (true, speech_end);
    }

    fn hand_off(&mut self, id: &str, trace: &mut Trace, now: Instant) {
        self.heard_at = None;
        self.held = None;
        self.draft.clear();
        self.request_end = None;
        let delegation = trace.delegated(now);
        if let Some(sent) = self.sent.clone().filter(|_| delegation.text.is_empty()) {
            tracing::info!("{id} joins {sent}, answered or not: no speech since it went");
            return;
        }
        let at = trace.len();
        trace.calls.asked(id, &delegation.text, at);
        self.waiting.insert(id.to_owned());
        tracing::info!("delegating {id}: {:?}", delegation.text);
        if delegation.text.is_empty() {
            return self.failed(id, "no transcript before the delegation", trace);
        }
        self.sent = Some(id.to_owned());
        self.out.push(Command::Frame("delegate", json!({ "id": id, "text": delegation.text, "context": delegation.context, "duration_ms": delegation.duration_ms })));
    }

    pub fn failed(&mut self, id: &str, message: &str, trace: &mut Trace) {
        if !self.waiting.remove(id) {
            return;
        }
        trace.calls.failed(id);
        tracing::warn!("hub request {id} failed: {message}");
    }

    pub fn heard(&mut self, delta: &str, trace: &mut Trace, now: Instant) {
        if has_word(delta) && self.replies.front().is_some_and(|reply| reply.submitted > 0) {
            self.interrupt(trace, "barge-in");
        }
        trace.heard(delta, now);
        if has_word(delta) {
            self.heard_at = Some(now);
            if self.held.is_none() && self.speech_end.is_some() && self.measured == self.speech_end {
                self.measure();
            }
        }
        self.request_end = (trace.ends_request() && !self.sleeping).then_some(if self.held.is_some() { now } else { now + UNANSWERED });
        if !self.sleeping {
            self.draft(trace, now);
        }
        if has_word(delta) && !self.sleeping {
            self.relay_turn(trace, now);
        }
    }

    /// The page's `sendDraft`.
    fn draft(&mut self, trace: &Trace, now: Instant) {
        let text = trace.pending(now).text;
        if text.is_empty() || text == self.draft {
            return;
        }
        self.draft.clone_from(&text);
        self.out.push(Command::Frame("draft", json!({ "text": text })));
    }

    fn relay_turn(&mut self, trace: &Trace, now: Instant) {
        if self.held.is_some() && trace.ends_request() {
            return;
        }
        if trace.before_name_call().is_some_and(|request| !request.is_empty() || self.held.is_some() || !self.waiting.is_empty()) {
            return;
        }
        if closes(&trace.pending(now).text) {
            if self.held.as_ref().is_some_and(|held| !held.delegated) {
                self.held = None;
            }
        } else if self.held.is_some() {
            return;
        } else if for_hub(trace.newest_turn(), (!self.waiting.is_empty()).then_some(1)) {
            self.due(format!("turn_{}", stamp()), now, false);
        }
    }

    pub fn model_done(&mut self, trace: &mut Trace) {
        if self.held.is_none() && !self.sleeping && trace.spend_closing() {
            self.request_end = None;
        }
    }

    pub fn sleep(&mut self) {
        self.sleeping = true;
        self.held = None;
    }

    /// The session is over: words heard since the last delegation go to the hub as one `ended` frame, which no voice answers.
    pub fn ended(&mut self, trace: &mut Trace, now: Instant) {
        self.interrupt(trace, "session ended");
        let unrelayed = trace.pending(now);
        if has_word(&unrelayed.text) {
            self.out.push(Command::Frame("ended", json!({ "text": unrelayed.text, "context": unrelayed.context, "duration_ms": unrelayed.duration_ms })));
        }
    }

    pub fn reply(&mut self, body: &[u8], trace: &mut Trace) {
        let mut parts = body.splitn(2, |&byte| byte == b'\n');
        let mut reply: Reply = match serde_json::from_slice(parts.next().unwrap()) {
            Ok(reply) => reply,
            Err(error) => return tracing::warn!("hub reply unreadable: {error}"),
        };
        if self.replies.iter().any(|queued| queued.stamp == reply.stamp) {
            return;
        }
        let display = reply.display.take().map(|shown| shown.with(parts.next().unwrap_or_default()));
        let mut ack = json!({ "id": reply.id, "stamp": reply.stamp });
        if !reply.commentary.is_empty() || !reply.instructions.is_empty() {
            self.waiting.remove(&reply.id);
            trace.calls.replied(&reply.id, &reply.commentary, trace.len());
        }
        if !reply.instructions.is_empty() && !self.sleeping {
            self.pending_standing = Some(std::mem::take(&mut reply.instructions));
        }
        if !reply.commentary.is_empty() && !self.sleeping {
            ack["speech"] = true.into();
            self.replies.push_back(Speech::new(reply, display));
        } else {
            if !reply.commentary.is_empty() {
                ack["unspoken"] = ASLEEP.into();
            }
            if display.is_some() {
                self.display = display;
            }
        }
        self.out.push(Command::Frame("hub-ack", ack));
        self.apply_standing();
    }

    pub fn speech(&mut self, body: &[u8], end: bool, trace: &mut Trace, now: Instant) {
        let Ok(frame) = serde_json::from_slice::<Value>(body) else { return };
        let buffered = self.played.lock().unwrap().queued() + self.replies.iter().map(|reply| reply.pending.len()).sum::<usize>();
        if let Some(reply) = self.replies.iter_mut().find(|r| frame["id"] == r.id && frame["stamp"] == r.stamp) {
            reply.receive(frame, end, CAPACITY.saturating_sub(buffered));
            self.play(trace, now);
        }
    }

    fn apply_standing(&mut self) {
        if self.renewing || self.sleeping || !self.replies.is_empty() {
            return;
        }
        if let Some(instructions) = self.pending_standing.take().filter(|next| *next != self.standing) {
            self.out.extend(instructions.iter().cloned().map(|text| Command::Tell(Tell(text))));
            self.standing = instructions;
        }
    }

    pub fn opened(&mut self) {
        self.renewing = false;
    }

    pub fn renewable(&self) -> bool {
        !self.renewing && !self.sleeping && self.replies.is_empty() && self.waiting.is_empty() && self.held.is_none()
    }

    fn report(&mut self, reason: Option<&str>) {
        let reply = self.replies.pop_front().unwrap();
        if reason.is_some() {
            self.out.push(Command::Frame("speech-cancel", json!({ "stamp": reply.stamp })));
        }
        self.out.push(reply.heard(reason));
    }

    // Read the cursor and stop under one lock so a cut cannot omit words pulled during cancellation.
    fn progress(&mut self, trace: &mut Trace, stop: bool) -> bool {
        let Some(reply) = self.replies.front_mut() else { return false };
        let cursor = {
            let mut playback = self.played.lock().unwrap();
            let cursor = reply.submitted - playback.queued();
            if stop {
                playback.clear();
            }
            cursor
        };
        while reply.words.front().is_some_and(|word| word.start < reply.received && output_samples(word.start) < cursor) {
            let word = reply.words.pop_front().unwrap();
            let mut text = word.word;
            if reply.said.is_empty() {
                trace.hub_replied();
                if reply.display.is_some() {
                    self.display = reply.display.take();
                }
                tracing::info!(id = reply.id, "hub-reply-spoken");
            } else {
                text.insert(0, ' ');
            }
            trace.spoke(&text);
            reply.said.push_str(&text);
            self.actions.push(Some(text));
        }
        reply.status == Some(Ok(())) && reply.pending.is_empty() && cursor == reply.submitted
    }

    pub fn interrupt(&mut self, trace: &mut Trace, reason: &str) {
        if self.progress(trace, true) {
            self.report(None);
        }
        while !self.replies.is_empty() {
            self.report(Some(reason));
        }
        self.actions.push(None);
        self.apply_standing();
    }

    fn play(&mut self, trace: &mut Trace, now: Instant) {
        if self.renewing {
            return;
        }
        while let Some(reply) = self.replies.front_mut() {
            if reply.submitted == 0 && self.held.is_some() && !trace.pending(now).text.is_empty() {
                return;
            }
            if reply.status.is_none() && now >= *reply.deadline.get_or_insert(now + TURN_START) {
                reply.status = Some(Err("speech timeout"));
            }
            if !reply.pending.is_empty() && !matches!(reply.status, Some(Err(_))) {
                let mut playback = self.played.lock().unwrap();
                playback.push(&reply.pending);
                reply.submitted += reply.pending.len();
                reply.pending.clear();
            }
            let error = reply.status.and_then(Result::err);
            if self.progress(trace, error.is_some()) {
                self.actions.push(Some(".".into()));
            } else if error.is_some() {
                self.actions.push(None);
                if let Some(display) = self.replies.front_mut().unwrap().display.take() {
                    self.display = Some(display);
                }
            } else {
                return;
            }
            self.report(error);
        }
        self.apply_standing();
    }

    pub fn step(&mut self, trace: &mut Trace, now: Instant) {
        self.dispatch(trace, now);
        self.play(trace, now);
    }

    fn dispatch(&mut self, trace: &mut Trace, now: Instant) {
        if self.request_end.is_some_and(|at| now >= at) {
            let id = self.held.take().map_or_else(|| format!("turn_{}", stamp()), |held| held.id);
            self.hand_off(&id, trace, now);
        }
        let Some(held) = &self.held else { return };
        let heard = self.heard_at.unwrap_or(held.since);
        let settled = heard + settle();
        let lagged = self.speech_end.zip(self.lags.iter().max()).map(|(end, lag)| end + *lag + crate::turn::margin()).filter(|at| heard <= *at && *at < settled);
        let at = if !self.finished || self.heard_at.is_none() { heard + crate::turn::quiet() } else { lagged.unwrap_or(settled) };
        if now >= at {
            let id = held.id.clone();
            self.measure();
            tracing::info!("handing off {id}: {}", if !self.finished { "quiet after the last word" } else if lagged.is_some() { "Live's measured lag after the speech ended" } else { "the transcript settled after the turn ended" });
            self.hand_off(&id, trace, now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calls::State;
    use crate::turn::quiet;

    /// A window unlike the broker's, so nothing passes on a number of its own.
    const WINDOW: usize = 8;

    struct Fixture {
        hub: Hub,
        trace: Trace,
        now: Instant,
        out: Vec<Command>,
        /// Whether a delegation lets the quiet that releases a held hand-off pass.
        waits: bool,
    }

    impl Fixture {
        fn new() -> Fixture {
            let mut trace = Trace::default();
            trace.opened(WINDOW, 0);
            Fixture { hub: Hub::default(), trace, now: Instant::now(), out: Vec::new(), waits: true }
        }
        fn collect(&mut self) {
            self.out.extend(self.hub.drain());
        }
        fn ended(&mut self, finished: bool) {
            if finished {
                self.hub.turn_ended(None);
            } else {
                self.hub.turn_open();
            }
            self.collect();
        }
        fn hear(&mut self, delta: &str) {
            self.hub.heard(delta, &mut self.trace, self.now);
            self.collect();
        }
        fn packet(&mut self, id: &str, stamp: &str, part: usize, offset: usize, text: &str) {
            let words: Vec<_> = text.split_whitespace().enumerate().map(|(i, word)| {
                let start = offset + i * 2205;
                json!({ "word": word, "start": start, "end": start + 2205 })
            }).collect();
            let pcm = STANDARD.encode([0, 64].repeat(words.len() * 2205));
            self.hub.speech(json!({ "id": id, "stamp": stamp, "part": part, "rate": SPEECH_RATE, "offset": offset, "pcm": pcm, "words": words }).to_string().as_bytes(), false, &mut self.trace, self.now);
        }
        fn finish(&mut self, id: &str, stamp: &str) {
            self.hub.speech(json!({ "id": id, "stamp": stamp, "status": "complete" }).to_string().as_bytes(), true, &mut self.trace, self.now);
            self.wait(Duration::ZERO);
        }
        fn stream(&mut self, text: &str) {
            let reply = self.hub.replies.front().unwrap();
            let (id, stamp) = (reply.id.clone(), reply.stamp.clone());
            self.packet(&id, &stamp, 0, 0, text);
            self.finish(&id, &stamp);
        }
        fn pull(&mut self, count: usize) -> Vec<f32> {
            let mut samples = vec![0.0; count];
            self.hub.played.lock().unwrap().pull(&mut samples);
            self.wait(Duration::ZERO);
            samples
        }
        fn drain(&mut self) {
            self.pull(RATE as usize / 4);
            self.pull(RATE as usize * 2);
        }
        fn play(&mut self, text: &str) {
            self.stream(text);
            self.drain();
        }
        /// Live delegates; a fixture that waits lets the quiet that releases a held hand-off pass.
        fn delegate(&mut self, id: &str) {
            self.hub.delegated(id, &mut self.trace, self.now);
            self.collect();
            if self.waits && self.hub.held.is_some() {
                self.wait(quiet());
            }
        }
        fn reply(&mut self, value: Value) {
            self.hub.reply(format!("{value}\n").as_bytes(), &mut self.trace);
            self.collect();
        }
        fn wait(&mut self, duration: Duration) {
            self.now += duration;
            self.hub.step(&mut self.trace, self.now);
            self.collect();
        }
        fn frames(&self, verb: &str) -> Vec<Value> {
            self.out.iter().filter_map(|out| match out {
                Command::Frame(name, body) if *name == verb => Some(body.clone()),
                _ => None,
            }).collect()
        }
        fn told(&self) -> Vec<&str> {
            self.out.iter().filter_map(|out| match out {
                Command::Tell(tell) => Some(tell.0.as_str()),
                _ => None,
            }).collect()
        }
    }

    #[test]
    fn a_closing_heard_in_pieces_stays_the_models_and_drops_the_hand_off_only_the_page_holds() {
        let mut f = Fixture::new();
        f.hear("That'll be");
        assert!(f.hub.held.is_some(), "two words are a request until the closing arrives");
        f.hear(" all");
        assert!(f.hub.held.is_none());
        f.hear(" for now.");
        assert!(f.hub.held.is_none(), "the rest of a closing after the model began its sign-off");
        f.wait(quiet());
        assert!(f.frames("delegate").is_empty(), "the page's own hand-off of a closing is dropped");
    }

    #[test]
    fn a_goodbye_the_model_answers_without_signing_off_is_spent_so_a_two_word_request_after_it_goes_to_the_hub() {
        let mut f = Fixture::new();
        f.hear("Okay, goodbye.");
        f.hub.model_done(&mut f.trace);
        f.hear("Check printer.");
        f.wait(quiet());
        let sent: Vec<Value> = f.frames("delegate").into_iter().map(|delegate| delegate["text"].clone()).collect();
        assert_eq!(sent, [json!("Check printer.")]);
    }

    #[test]
    fn a_delegation_after_the_pages_own_hand_off_was_answered_joins_it_and_tells_no_failure() {
        let mut f = Fixture::new();
        f.hear("Is the printer busy?");
        f.wait(quiet());
        let id = f.frames("delegate")[0]["id"].as_str().unwrap().to_owned();
        f.reply(reply(&id, "printer", &["The printer is idle."]));
        f.play("The printer is idle.");
        f.delegate("item_late");
        assert_eq!(f.frames("delegate").len(), 1);
        assert!(f.told().is_empty());
    }

    #[test]
    fn the_words_of_a_request_go_out_as_drafts_while_spoken_and_the_hand_off_still_makes_the_request() {
        let mut f = Fixture::new();
        f.hear("Where did");
        f.hear(" job five end up?");
        f.hear(" ");
        let drafts: Vec<Value> = f.frames("draft").into_iter().map(|draft| draft["text"].clone()).collect();
        assert_eq!(drafts, [json!("Where did"), json!("Where did job five end up?")], "one draft per change of the words");
        assert!(f.frames("delegate").is_empty(), "a draft is no request");
        f.wait(quiet());
        assert_eq!(f.frames("delegate")[0]["text"], "Where did job five end up?");
    }

    fn reply(id: &str, stamp: &str, commentary: &[&str]) -> Value {
        json!({ "id": id, "stamp": stamp, "first": false, "commentary": commentary, "instructions": [], "timing_ms": 5 })
    }

    #[test]
    fn a_delegation_sends_the_words_and_context_and_requests_speech_for_each_stamp() {
        let mut f = Fixture::new();
        f.hear("Hello there.");
        f.delegate("item_first");
        f.hear("What's in the build queue right now?");
        f.delegate("item_exact");
        let frames = f.frames("delegate");
        assert_eq!(frames.iter().map(|frame| (frame["id"].clone(), frame["text"].clone(), frame["context"].clone())).collect::<Vec<_>>(), [
            (json!("item_first"), json!("Hello there."), json!([])),
            (json!("item_exact"), json!("What's in the build queue right now?"), json!([{ "speaker": "user", "text": "Hello there." }])),
        ]);
        assert!(frames.iter().all(|frame| frame["duration_ms"].is_u64()));
        assert!(f.told().is_empty());
        f.reply(reply("item_exact", "mix", &["Two jobs need attention.", "Both are on the display."]));
        f.wait(Duration::ZERO);
        f.reply(reply("share_1", "share_1", &["The link is the release notes."]));
        assert!(f.told().is_empty());
        assert_eq!(f.frames("hub-ack"), [json!({ "id": "item_exact", "stamp": "mix", "speech": true }), json!({ "id": "share_1", "stamp": "share_1", "speech": true })]);
        let calls: Vec<_> = f.trace.calls.iter().map(|call| (call.request.as_str(), call.state, call.replies.join(" "))).collect();
        assert_eq!(calls, [
            ("", State::Replied, "The link is the release notes.".into()),
            ("What's in the build queue right now?", State::Replied, "Two jobs need attention. Both are on the display.".into()),
            ("Hello there.", State::Waiting, String::new()),
        ]);
    }

    #[test]
    fn a_display_only_push_says_nothing_and_each_display_is_kept_for_the_panel_with_its_image() {
        let mut f = Fixture::new();
        f.hear("How many jobs are queued?");
        f.delegate("slow");
        f.reply(json!({ "id": "slow", "stamp": "push_1", "commentary": [], "instructions": [], "display": { "markdown": "chart" } }));
        assert!(f.told().is_empty());
        assert!(f.hub.waiting.contains("slow"));
        assert_eq!(f.hub.take_display(), Some(Display { markdown: Some("chart".into()), ..Display::default() }));
        assert_eq!(f.hub.take_display(), None);
        let line = json!({ "id": "slow", "stamp": "reply_1", "commentary": ["Four jobs are queued."], "instructions": [], "display": { "link": "https://example.com/q", "image": { "mime": "image/png" } } });
        let mut body = format!("{line}\n").into_bytes();
        body.extend([0x89, b'P', b'N', b'G', b'\n', 0]);
        f.hub.reply(&body, &mut f.trace);
        f.collect();
        assert!(f.told().is_empty());
        assert!(f.hub.waiting.is_empty());
        assert_eq!(f.hub.take_display(), None, "a spoken reply's display waits for its speech");
        f.play("Four jobs are queued.");
        assert_eq!(f.hub.take_display(), Some(Display { link: Some("https://example.com/q".into()), image: Some(vec![0x89, b'P', b'N', b'G', b'\n', 0]), ..Display::default() }));
        assert!(Display { markdown: Some("Draft".into()), ..Display::default() }.card());
        assert!(!Display { point: Some("gear".into()), ..Display::default() }.card());
        assert!(f.frames("hub-ack").iter().all(|ack| ack.get("unspoken").is_none()));
    }

    #[test]
    fn an_object_display_carries_the_trailer_as_its_scene() {
        let mut f = Fixture::new();
        f.hear("Show me a cube.");
        f.delegate("cube");
        let line = json!({ "id": "cube", "stamp": "o1", "commentary": ["Here it is."], "instructions": [], "display": { "markdown": "A cube", "object": { "mime": "model/gltf-binary" } } });
        let mut body = format!("{line}\n").into_bytes();
        body.extend(b"glTF\x02\0\0\0");
        f.hub.reply(&body, &mut f.trace);
        f.play("Here it is.");
        assert_eq!(f.hub.take_display(), Some(Display { markdown: Some("A cube".into()), object: Some(b"glTF\x02\0\0\0".to_vec()), ..Display::default() }));
        f.reply(json!({ "id": "cube", "stamp": "o2", "commentary": ["This face."], "instructions": [], "display": { "point": "top" } }));
        f.play("This face.");
        let pointed = f.hub.take_display().unwrap();
        assert_eq!(pointed.items(), ["point"]);
        assert_eq!(pointed.point.as_deref(), Some("top"));
        assert!(pointed.addresses_object(), "a display that only points leaves the panel and the object");
        for (stamp, hold, read) in [("o3", json!(0), Some(Hold::At(0.0))), ("o4", json!(12.5), Some(Hold::At(12.5))), ("o5", json!(false), Some(Hold::Run)), ("o6", json!(-1), None), ("o7", json!(true), None)] {
            f.reply(json!({ "id": "cube", "stamp": stamp, "commentary": ["Like so."], "instructions": [], "display": { "data": "2026-10-12", "hold": hold } }));
            f.play("Like so.");
            let held = f.hub.take_display().unwrap();
            assert_eq!(held.items(), if read.is_some() { vec!["data", "hold"] } else { vec!["data"] });
            assert_eq!(held.hold, read, "hold {hold}");
            assert!(held.addresses_object(), "a display that holds the timeline leaves the panel and the object");
        }
        f.reply(json!({ "id": "cube", "stamp": "o8", "commentary": ["Gone."], "instructions": [], "display": { "clear": true } }));
        f.play("Gone.");
        let cleared = f.hub.take_display().unwrap();
        assert_eq!(cleared.items(), ["clear"]);
        assert!(cleared.clear && cleared.addresses_object() && !cleared.card(), "a clear leaves the panel");
    }

    #[test]
    fn the_turns_one_call_holds_stay_within_two_windows_across_a_session_several_windows_long() {
        let mut f = Fixture::new();
        let (mut most, mut renewals) = (0, 0);
        for exchange in 0..5 * WINDOW {
            f.hear(&format!("Question {exchange}."));
            f.delegate(&format!("item_{exchange}"));
            f.reply(reply(&format!("item_{exchange}"), &format!("s{exchange}"), &[&format!("Answer {exchange}.")]));
            f.play(&format!("Answer {exchange}."));
            most = most.max(f.trace.session_turns());
            if f.hub.renewable() && crate::voice::renewal_due(&f.trace, 0.0, Duration::from_secs(4), true) {
                let next = f.trace.continuation();
                assert_eq!(next.context.as_ref().unwrap().len(), WINDOW);
                f.trace.opened(WINDOW, next.context.unwrap().len());
                renewals += 1;
            }
        }
        assert!(renewals >= 8, "{renewals}");
        assert!(most <= 2 * WINDOW, "{most}");
        assert!(f.told().is_empty());
    }

    #[test]
    fn a_restated_standing_direction_is_not_appended_again() {
        let mut f = Fixture::new();
        for id in ["a", "b"] {
            f.reply(json!({ "id": id, "stamp": id, "commentary": [], "instructions": ["Hum."] }));
        }
        f.reply(json!({ "id": "c", "stamp": "c", "commentary": [], "instructions": ["Whistle."] }));
        f.collect();
        assert_eq!(f.told(), ["Hum.", "Whistle."]);
    }

    #[test]
    fn after_the_sign_off_a_reply_is_acknowledged_unspoken_and_nothing_is_told() {
        let mut f = Fixture::new();
        f.hub.sleep();
        f.reply(json!({ "id": "late", "stamp": "late_stamp", "first": true, "commentary": ["Too late."], "instructions": ["Ignored."] }));
        assert!(f.told().is_empty());
        assert_eq!(f.frames("hub-ack"), [json!({ "id": "late", "stamp": "late_stamp", "unspoken": ASLEEP })]);
    }

    #[test]
    fn words_after_the_last_delegation_reach_the_hub_once_when_the_session_ends() {
        let mut f = Fixture::new();
        f.hear("Check the printer.");
        f.delegate("printer");
        f.hear("Also remember the filament order. Goodnight.");
        f.hub.sleep();
        f.hub.ended(&mut f.trace, f.now);
        f.collect();
        let ended = f.frames("ended");
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0]["text"], "Also remember the filament order. Goodnight.");
        assert_eq!(ended[0]["context"], json!([{ "speaker": "user", "text": "Check the printer." }]));
        assert_eq!(f.frames("delegate").len(), 1);
    }

    #[test]
    fn a_session_ending_with_nothing_said_since_the_last_delegation_sends_nothing() {
        let mut f = Fixture::new();
        f.hear("Check the printer.");
        f.delegate("printer");
        f.hear("?");
        f.hub.sleep();
        f.hub.ended(&mut f.trace, f.now);
        f.collect();
        assert!(f.frames("ended").is_empty());
        let mut silent = Fixture::new();
        silent.hub.ended(&mut silent.trace, silent.now);
        silent.collect();
        assert!(silent.frames("ended").is_empty());
    }

    #[test]
    fn after_the_sign_off_an_ignored_turn_is_not_forwarded() {
        let mut f = Fixture::new();
        f.hear("Check the printer.");
        f.delegate("printer");
        f.hub.sleep();
        f.hear(" Goodbye.");
        f.wait(Duration::from_secs(4));
        assert_eq!(f.frames("delegate").len(), 1);
    }

    #[test]
    fn a_request_ended_with_the_hand_off_phrase_goes_from_the_model_within_three_seconds_or_else_from_the_hub() {
        let mut f = Fixture::new();
        f.hear("Is the printer");
        f.delegate("item_printer");
        f.hear(" busy right now? Fly, Corvus.");
        f.wait(Duration::from_secs(1));
        f.delegate("item_complete");
        f.wait(Duration::from_millis(3100));
        assert_eq!(f.frames("delegate").len(), 2);
        f.hear("And the backup");
        f.delegate("item_backup");
        f.hear(" from last night. Fly, Corvus");
        f.wait(Duration::from_secs(1));
        f.wait(Duration::from_millis(1900));
        assert_eq!(f.frames("delegate").len(), 3);
        f.wait(Duration::from_millis(200));
        let frames = f.frames("delegate");
        assert!(frames[3]["id"].as_str().unwrap().starts_with("turn_"));
        assert_eq!(frames.iter().map(|frame| frame["text"].as_str().unwrap()).collect::<Vec<_>>(), ["Is the printer", "busy right now?", "And the backup", "from last night."]);
    }

    #[test]
    fn an_ended_turn_goes_once_the_transcript_settles() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hear("How big is it?");
        f.delegate("item_size");
        f.ended(true);
        f.wait(settle() - Duration::from_millis(1));
        assert!(f.frames("delegate").is_empty());
        f.wait(Duration::from_millis(1));
        assert_eq!(f.frames("delegate"), [json!({ "id": "item_size", "text": "How big is it?", "context": [], "duration_ms": settle().as_millis() as u64 })]);
    }

    #[test]
    fn once_a_turns_lag_is_measured_an_ended_turn_goes_that_long_and_the_margin_after_its_speech_ended() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hear("How big is it?");
        f.delegate("item_size");
        f.hub.turn_ended(Some(f.now));
        f.wait(Duration::from_millis(800));
        f.hear(" Roughly?");
        f.wait(settle() - Duration::from_millis(1));
        assert!(f.frames("delegate").is_empty(), "before any measured turn the settle decides");
        f.wait(Duration::from_millis(1));
        assert_eq!(f.frames("delegate").len(), 1);
        f.ended(false);
        f.hear("Check on the backup");
        f.delegate("item_check");
        f.hub.turn_ended(Some(f.now));
        f.wait(Duration::from_millis(500));
        f.hear(" job.");
        f.wait(Duration::from_millis(800) + crate::turn::margin() - Duration::from_millis(500) - Duration::from_millis(1));
        assert_eq!(f.frames("delegate").len(), 1);
        f.wait(Duration::from_millis(1));
        assert_eq!(f.frames("delegate")[1]["text"], "Check on the backup job.", "well before the settle after the last word");
    }

    #[test]
    fn a_word_arriving_after_the_turn_ended_pushes_the_hand_off_back_by_the_settle() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hear("Check on the backup");
        f.ended(true);
        f.delegate("item_check");
        f.wait(settle() - Duration::from_millis(200));
        f.hear(" job.");
        f.wait(settle() - Duration::from_millis(1));
        assert!(f.frames("delegate").is_empty());
        f.wait(Duration::from_millis(1));
        assert_eq!(f.frames("delegate")[0]["text"], "Check on the backup job.");
    }

    #[test]
    fn speech_resuming_before_the_settle_keeps_one_request_under_lives_newest_id() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hear("Okay. So");
        f.delegate("item_so");
        f.ended(true);
        f.wait(settle() - Duration::from_millis(100));
        f.ended(false);
        f.hear(" I have an idea.");
        f.delegate("item_idea");
        f.wait(quiet() - Duration::from_millis(1));
        assert!(f.frames("delegate").is_empty());
        f.ended(true);
        f.wait(Duration::from_millis(1));
        let frames = f.frames("delegate");
        assert_eq!(frames.len(), 1);
        assert_eq!((frames[0]["id"].as_str(), frames[0]["text"].as_str()), (Some("item_idea"), Some("Okay. So I have an idea.")));
    }

    #[test]
    fn a_turn_the_judge_never_calls_ended_goes_after_the_quiet() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hear("Just need to figure out");
        f.delegate("item_figure");
        f.wait(quiet() - Duration::from_millis(1));
        assert!(f.frames("delegate").is_empty());
        f.wait(Duration::from_millis(1));
        assert_eq!(f.frames("delegate")[0]["text"], "Just need to figure out");
    }

    #[test]
    fn a_turn_the_model_ignores_is_held_like_its_own_hand_offs() {
        let mut f = Fixture::new();
        f.hear("Grow the trees.");
        f.delegate("item_trees");
        f.waits = false;
        f.hear(" When I pick it back up");
        f.wait(quiet() - Duration::from_millis(1));
        assert_eq!(f.frames("delegate").len(), 1);
        f.wait(Duration::from_millis(1));
        let frames = f.frames("delegate");
        assert!(frames[1]["id"].as_str().unwrap().starts_with("turn_"));
        assert_eq!(frames[1]["text"], "When I pick it back up");
    }

    #[test]
    fn the_hand_off_phrase_ends_a_thought_without_a_judgement() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hear("Is the printer busy? Fly, Corvus.");
        f.delegate("item_printer");
        assert_eq!(f.frames("delegate")[0]["text"], "Is the printer busy?");
    }

    #[test]
    fn while_a_delegation_is_pending_each_turn_goes_to_the_hub_whole_once_its_thought_ends_and_a_stray_sound_does_not() {
        let mut f = Fixture::new();
        f.hear("Hello there.");
        f.wait(Duration::from_millis(3100));
        assert_eq!(f.frames("delegate").len(), 0, "a greeting is the model's own");
        f.delegate("item_first");
        assert_eq!(f.frames("delegate").len(), 1);
        f.hear(" Also, is the printer");
        f.wait(Duration::from_secs(2));
        f.hear(" busy right now?");
        f.wait(Duration::from_millis(2900));
        assert_eq!(f.frames("delegate").len(), 1);
        f.wait(Duration::from_millis(200));
        let frames = f.frames("delegate");
        assert_eq!(frames.len(), 2);
        let printer = frames[1]["id"].as_str().unwrap().to_owned();
        assert!(printer.starts_with("turn_"));
        assert_eq!(frames[1]["text"], "Also, is the printer busy right now?");
        f.hear(" Hm.");
        f.hear("?");
        f.wait(Duration::from_millis(3100));
        assert_eq!(f.frames("delegate").len(), 2, "a stray sound and punctuation alone forward nothing");
        f.reply(reply(&printer, "printer", &["The printer is idle."]));
        assert!(f.told().is_empty());
    }

    #[test]
    fn lives_late_delegation_of_speech_already_handed_off_joins_that_hand_off_instead_of_failing() {
        let mut f = Fixture::new();
        f.hear("Grow the trees.");
        f.delegate("item_trees");
        f.hear(" Also, is the printer busy?");
        f.wait(Duration::from_millis(3100));
        let frames = f.frames("delegate");
        assert_eq!(frames.len(), 2);
        let printer = frames[1]["id"].as_str().unwrap().to_owned();
        f.delegate("item_printer");
        assert_eq!(f.frames("delegate").len(), 2);
        assert!(f.told().is_empty(), "nothing failed");
        f.reply(reply(&printer, "printer", &["The printer is idle."]));
        assert!(f.told().is_empty());
    }

    #[test]
    fn the_recorded_delegated_reply_sessions_replay_against_the_native_client() {
        let capture: Value = serde_json::from_str(include_str!("../../test/fixtures/delegated-reply-capture.json")).unwrap();
        let replies = capture["replies"].as_array().unwrap();
        let rows = capture["capture"]["rt"].as_array().unwrap();
        for (session, expected) in replies.iter().enumerate() {
            let start = Instant::now();
            let mut f = Fixture::new();
            let mut delegations = Vec::new();
            let mut recorded = Vec::new();
            for row in rows.iter().filter(|row| row["ch"] == session) {
                f.now = start + Duration::from_millis(row["at"].as_u64().unwrap());
                f.wait(Duration::ZERO);
                let event = &row["event"];
                match (row["dir"].as_str().unwrap(), event["type"].as_str().unwrap_or("")) {
                    ("in", "input_transcript.added") => f.hear(event["item"]["text"].as_str().unwrap()),
                    ("in", "delegation.created") => {
                        let id = format!("recorded_{session}_{}", delegations.len());
                        f.delegate(&id);
                        delegations.push(id);
                        recorded.push(event["item"]["id"].clone());
                    }
                    ("out", "delegation.context.append") => {
                        assert_eq!(event["delegation_item_id"], recorded[0], "session {session}");
                        f.reply(json!({ "id": delegations[0], "stamp": format!("reply-{session}"), "first": true, "commentary": [event["content"][0]["text"]], "instructions": [], "timing_ms": 1 }));
                        f.stream(expected.as_str().unwrap());
                        assert_eq!(f.hub.played.lock().unwrap().queued(), 0);
                    }
                    _ => {}
                }
            }
            assert_eq!(delegations.len(), 1, "session {session}");
            let delegate = f.frames("delegate");
            assert_eq!(delegate[0]["id"], delegations[0].as_str());
            assert!(delegate[1..].iter().all(|frame| frame["id"].as_str().unwrap().starts_with("turn_")), "session {session}: what the user said after the delegation goes from the page");
            let heard: String = rows.iter().filter(|row| row["ch"] == session && row["event"]["type"] == "input_transcript.added" && row["at"].as_u64() < rows.iter().find(|row| row["ch"] == session && row["event"]["type"] == "delegation.created").unwrap()["at"].as_u64()).map(|row| row["event"]["item"]["text"].as_str().unwrap()).collect();
            assert_eq!(delegate[0]["text"], heard.trim(), "session {session}");
            assert_eq!(f.frames("hub-ack").len(), 1, "session {session}");
            f.wait(quiet());
            f.drain();
            assert_eq!(f.frames("hub-heard")[0]["said"], *expected, "session {session}");
            assert_eq!(f.hub.waiting.len(), delegate.len() - 1, "session {session}");
        }
    }
    #[test]
    fn speech_arriving_mid_utterance_plays_during_the_next_wait() {
        for source in ["page", "model", "explicit", "delegation-first"] {
            let mut f = Fixture { waits: false, ..Fixture::new() };
            if source == "delegation-first" { f.delegate("printer"); }
            f.hear("Check the printer.");
            if source != "delegation-first" { f.delegate("printer"); }
            f.wait(quiet());
            f.hear("And the backup");
            f.reply(reply("printer", "first", &["The printer is idle."]));
            f.stream("The printer is idle.");
            assert_eq!(f.pull(9600), vec![0.0; 9600]);
            assert!(f.hub.actions.is_empty());
            f.hear(if source == "explicit" { " from yesterday? Fly, Corvus." } else { " from yesterday?" });
            if source == "model" { f.delegate("backup"); }
            f.ended(true);
            f.wait(settle());
            let requests = f.frames("delegate");
            assert_eq!(requests.len(), 2, "{source}");
            assert_eq!(requests[1]["text"], "And the backup from yesterday?");
            let id = requests[1]["id"].as_str().unwrap();
            assert!(f.hub.waiting.contains(id));
            assert_eq!(f.pull(960), vec![0.5; 960]);
            assert!(f.hub.played.lock().unwrap().level() > 0.4);
            f.drain();
            f.reply(reply(id, "second", &["It finished."]));
            f.play("It finished.");
            assert!(f.told().is_empty());
            assert_eq!(f.frames("hub-ack").iter().filter(|ack| ack["speech"] == true).count(), 2);
            let receipts = f.frames("hub-heard");
            assert_eq!(receipts.len(), 2);
            assert_eq!(receipts[0]["said"], "The printer is idle.");
            assert_eq!(receipts[1]["said"], "It finished.");
            assert!(receipts.iter().all(|receipt| receipt["heard"] == "spoken"));
        }
    }

    #[test]
    fn interruption_reports_only_started_words_and_drops_queued_speech_and_displays() {
        let mut f = Fixture::new();
        f.reply(reply("a", "first", &["The printer is idle."]));
        f.stream("The printer is idle.");
        f.reply(json!({"id":"b", "stamp":"next", "commentary":["Still checking."], "display":{"markdown":"next"}, "instructions":[]}));
        f.packet("b", "next", 0, 0, "Still checking.");
        f.finish("b", "next");
        f.pull(4800);
        assert_eq!(f.hub.actions, [Some("The".into())]);
        assert!(f.hub.played.lock().unwrap().pause(1.0));
        assert_eq!(f.pull(960), vec![0.0; 960]);
        f.hear("?");
        assert!(f.frames("hub-heard").is_empty());
        f.hear("Wait.");
        assert_eq!(f.frames("speech-cancel"), [json!({"stamp":"first"}), json!({"stamp":"next"})]);
        assert_eq!(f.frames("hub-heard"), [
            json!({"id":"a","stamp":"first","heard":"cut","said":"The","reason":"barge-in"}),
            json!({"id":"b","stamp":"next","heard":"dropped","reason":"barge-in"}),
        ]);
        f.packet("a", "first", 0, 0, "The printer is idle.");
        f.finish("a", "first");
        assert_eq!(f.pull(9600), vec![0.0; 9600]);
        assert!(f.hub.take_display().is_none());
        assert_eq!(f.frames("hub-heard").len(), 2);
    }

    #[test]
    fn renewal_and_playback_gaps_keep_ordered_parts_and_standing_instructions_together() {
        let mut f = Fixture::new();
        f.hub.renewing = true;
        f.reply(json!({"id":"a","stamp":"a","commentary":["The printer is idle.", "The backup finished yesterday."],"instructions":["Hum."]}));
        f.packet("a", "a", 0, 0, "The printer is idle.");
        f.drain();
        assert!(f.hub.actions.is_empty());
        f.hub.opened();
        f.wait(Duration::ZERO);
        f.drain();
        assert!(f.frames("hub-heard").is_empty());
        assert!(!f.hub.renewable());
        assert!(f.told().is_empty());
        f.packet("a", "a", 1, 8820, "The backup finished yesterday.");
        f.finish("a", "a");
        assert!(f.frames("hub-heard").is_empty());
        f.drain();
        assert_eq!(f.frames("hub-heard")[0]["said"], "The printer is idle. The backup finished yesterday.");
        assert_eq!(f.told(), ["Hum."]);
        assert!(f.hub.renewable());
    }

    #[test]
    fn interruption_in_the_same_batch_as_the_first_packet_cancels_before_playback() {
        let mut f = Fixture::new();
        f.reply(reply("a", "a", &["It finished."]));
        f.reply(reply("a", "a", &["It finished."]));
        f.packet("a", "a", 0, 0, "It finished.");
        f.hear("Wait.");
        assert_eq!(f.frames("speech-cancel"), [json!({"stamp":"a"})]);
        assert_eq!(f.frames("hub-heard")[0]["heard"], "dropped");
        assert_eq!(f.pull(9600), vec![0.0; 9600]);
    }

    #[test]
    fn splitting_pcm_preserves_the_waveform_and_word_clock() {
        let render = |split| {
            let mut f = Fixture::new();
            f.reply(reply("a", "a", &["Hello."]));
            let input = [0i16, 8192, -8192, 16384, -16384, 4096];
            for (index, chunk) in input.chunks(split).enumerate() {
                let words = if index == 0 { json!([{"word":"Hello.","start":0,"end":6}]) } else { json!([]) };
                let pcm = STANDARD.encode(chunk.iter().flat_map(|sample| sample.to_le_bytes()).collect::<Vec<_>>());
                let frame = json!({"id":"a","stamp":"a","part":0,"rate":SPEECH_RATE,"offset":index*split,"words":words,"pcm":pcm});
                f.hub.speech(frame.to_string().as_bytes(), false, &mut f.trace, f.now);
            }
            f.finish("a", "a");
            f.pull(9600);
            assert_eq!(f.hub.played.lock().unwrap().queued(), 13);
            let output = f.pull(13);
            assert_eq!(f.frames("hub-heard")[0]["said"], "Hello.");
            output
        };
        let whole = render(6);
        assert!(whole[2] > 0.0 && whole[2] < 0.25);
        assert!(whole.iter().any(|sample| *sample < -0.3));
        assert_eq!(whole, render(2));
    }

    #[test]
    fn wrong_identity_wrong_words_and_missing_speech_cannot_block_a_successor() {
        let mut f = Fixture::new();
        f.reply(reply("a", "a", &["It finished."]));
        f.packet("other", "a", 0, 0, "It finished.");
        f.packet("a", "other", 0, 0, "It finished.");
        f.wait(Duration::ZERO);
        f.wait(TURN_START);
        assert_eq!(f.frames("hub-heard")[0]["reason"], "speech timeout");
        for (stamp, part, offset, text) in [("bad", 0, 0, "It changed."), ("part", 1, 0, "It finished."), ("gap", 0, 1, "It finished.")] {
            f.reply(reply("a", stamp, &["It finished."]));
            f.packet("a", stamp, part, offset, text);
            f.finish("a", stamp);
            assert_eq!(f.frames("hub-heard").last().unwrap()["heard"], "dropped");
        }
        assert!(f.hub.actions.iter().all(Option::is_none));
        f.reply(reply("b", "ok", &["It finished."]));
        f.play("It finished.");
        assert_eq!(f.frames("hub-heard").last().unwrap()["said"], "It finished.");
    }

    #[test]
    fn an_empty_duplicate_or_second_pending_request_leaves_only_the_accepted_reply_audible() {
        for duplicate in [false, true] {
            let mut f = Fixture::new();
            f.hear("Check the printer.");
            f.delegate("printer");
            if !duplicate {
                f.hear("And the backup?");
                f.delegate("backup");
            }
            f.reply(reply("printer", "first", &["The printer is idle."]));
            if duplicate {
                f.waits = false;
                f.delegate("duplicate");
            }
            f.wait(Duration::from_millis(900));
            f.stream("The printer is idle.");
            assert!(f.pull(960).iter().all(|&sample| sample == 0.5), "duplicate={duplicate}");
            assert_eq!(f.hub.held.is_some(), duplicate);
            f.drain();
            f.wait(quiet());
            assert_eq!(f.frames("delegate").len(), if duplicate { 1 } else { 2 });
            assert_eq!(f.frames("hub-heard"), [json!({"id":"printer", "stamp":"first", "heard":"spoken", "said":"The printer is idle."})]);
        }
    }
}
