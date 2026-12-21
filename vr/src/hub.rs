use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::conversation::Trace;
use crate::identity::{closes, for_hub, identity, phrase_key};
use crate::turn::{quiet, settle};

/// How long after a request closed with the hand-off phrase the page sends it itself, and after any quiet starts it ends with nothing held or awaiting the hub.
const UNANSWERED: Duration = Duration::from_secs(3);
/// The page's wait for the model to start speaking a hub reply before the next one goes out.
const TURN_START: Duration = Duration::from_secs(20);
/// The page's quiet after a spoken hub reply before the next reply or standing instructions.
pub const TURN_QUIET: Duration = Duration::from_millis(1500);
const FAILED: &str = "The hub request failed.";
const ASLEEP: &str = "Live is asleep";

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Channel {
    Speakable,
    Commentary,
    Developer,
}

impl Channel {
    fn name(self) -> &'static str {
        match self {
            Channel::Speakable => "speakable",
            Channel::Commentary => "commentary",
            Channel::Developer => "developer",
        }
    }
}

/// Every client event the overlay sends; the realtime server closes the call on one it rejects, so nothing else is constructible.
#[derive(Debug, PartialEq)]
pub enum Tell {
    Session(Channel, String),
    Delegation(String, String),
}

impl Tell {
    pub fn event(&self) -> Value {
        match self {
            Tell::Session(channel, text) => json!({ "type": "session.context.append", "channel": channel.name(), "content": [{ "type": "input_text", "text": text }] }),
            Tell::Delegation(id, text) => json!({ "type": "delegation.context.append", "delegation_item_id": id, "channel": "speakable", "content": [{ "type": "input_text", "text": text }] }),
        }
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
    #[serde(default)]
    first: bool,
    commentary: Vec<String>,
    instructions: Vec<String>,
    display: Option<Shown>,
    #[serde(skip)]
    shown: Option<Display>,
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

enum Turn {
    /// The model has until then to start speaking the reply.
    Awaiting(Instant),
    Speaking,
}

/// Standing instructions not yet appended; `Settling` waits for quiet after the model spoke.
#[derive(Default)]
enum Standing {
    #[default]
    None,
    Waiting(Vec<String>),
    Settling(Vec<String>),
}

/// Session events the page records as telemetry, logged here as events and times without words.
#[derive(Default)]
struct Log {
    #[cfg(test)]
    records: Vec<(&'static str, Value)>,
}

impl Log {
    fn record(&mut self, name: &'static str, detail: Value) {
        tracing::info!("{name} {detail}");
        #[cfg(test)]
        self.records.push((name, detail));
    }
}

/// The page's `ReplyWatch`: whether speech followed a hub reply handed to the model.
#[derive(Default)]
struct ReplyWatch {
    pending: Option<(String, Instant)>,
}

impl ReplyWatch {
    fn handed(&mut self, id: &str, now: Instant, log: &mut Log) {
        self.missed("another reply", now, log);
        self.pending = Some((id.to_owned(), now));
        log.record("hub-reply-handed", json!({ "id": id }));
    }

    fn spoke(&mut self, now: Instant, log: &mut Log) {
        self.settle("hub-reply-spoken", None, now, log);
    }

    fn missed(&mut self, reason: &'static str, now: Instant, log: &mut Log) {
        self.settle("hub-reply-unspoken", Some(reason), now, log);
    }

    fn overdue(&mut self, now: Instant, log: &mut Log) {
        if self.pending.as_ref().is_some_and(|(_, at)| now >= *at + TURN_START) {
            self.missed("no speech", now, log);
        }
    }

    fn settle(&mut self, name: &'static str, reason: Option<&'static str>, now: Instant, log: &mut Log) {
        let Some((id, at)) = self.pending.take() else { return };
        let mut detail = json!({ "id": id, "after_ms": now.duration_since(at).as_millis() as u64 });
        if let Some(reason) = reason {
            detail["reason"] = reason.into();
        }
        log.record(name, detail);
    }
}

/// A hub reply handed to the model in a turn of its own, and its speech so far.
struct Telling {
    id: String,
    stamp: String,
    said: String,
}

impl Telling {
    fn of(reply: &Reply) -> Option<Telling> {
        (!reply.commentary.is_empty()).then(|| Telling { id: reply.id.clone(), stamp: reply.stamp.clone(), said: String::new() })
    }

    /// The page's `heardReceipt`: spoken whole when its turn ended in quiet, otherwise cut after what was said, or dropped when nothing was. Without the page's audio clock, a cut keeps every word the model sent.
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

/// The page's delegation and hub-reply handling for one session: `delegate`, `hub`, `hub-error` and the order replies and standing instructions reach Live.
#[derive(Default)]
pub struct Hub {
    out: Vec<Command>,
    listen: bool,
    waiting: HashSet<String>,
    /// Delegations the current call's Live created; a reply to one carries its id, and a renewed call knows none of the last call's.
    owned: HashSet<String>,
    /// The newest hand-off sent to the hub.
    sent: Option<String>,
    /// A sent hand-off's reply goes under the id of the Live delegation that arrived with no new speech after it went.
    joined: HashMap<String, String>,
    replies: VecDeque<Reply>,
    turn: Option<Turn>,
    /// The follow-up `turn` speaks.
    telling: Option<Telling>,
    request_end: Option<Instant>,
    pending_standing: Standing,
    standing: Vec<String>,
    reply_unspoken: bool,
    pub renewing: bool,
    sleeping: bool,
    /// A presented reply's display, shown once the model starts speaking it.
    cued: Option<Display>,
    display: Option<Display>,
    held: Option<Held>,
    heard_at: Option<Instant>,
    /// Whether the turn judge hears the speech so far as a finished turn, and when its speech ended.
    finished: bool,
    speech_end: Option<Instant>,
    /// How long after the speech ended Live's last word of each recent turn arrived, and the end the newest was measured from: the page's `HandOffHold.lags` and `measured`.
    lags: VecDeque<Duration>,
    measured: Option<Instant>,
    watch: ReplyWatch,
    call_quiet: Option<CallQuiet>,
    model_turn_open: bool,
    /// A reply to a request the model never delegated waits for the model's turn to end, since appended mid-turn it goes unsaid, then goes with a nudge to speak it.
    undelegated: Option<Undelegated>,
    draft: String,
    log: Log,
}

struct CallQuiet {
    /// When it ends unless a hand-off is held or awaits the hub, checked once.
    check_at: Option<Instant>,
    unheard: usize,
    /// The unplayed words of the model's current turn.
    turn_text: String,
    /// Why it ends once the model's turn in progress ends.
    ending: Option<&'static str>,
}

struct Undelegated {
    id: String,
    parts: Vec<String>,
    /// No user speech since the reply came, so the model is told to speak it.
    prompted: bool,
}

/// A hand-off waiting for the speech to finish its thought.
struct Held {
    id: String,
    since: Instant,
}

fn has_word(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

fn stamp() -> String {
    format!("{:016x}{:016x}", fastrand::u64(..), fastrand::u64(..))
}

fn speak(delegation: Option<&str>, content: &str) -> Command {
    Command::Tell(match delegation {
        Some(id) => Tell::Delegation(id.to_owned(), content.to_owned()),
        None => Tell::Session(Channel::Speakable, content.to_owned()),
    })
}

impl Hub {
    pub fn drain(&mut self) -> Vec<Command> {
        std::mem::take(&mut self.out)
    }

    /// Whether a wait for quiet started since the last call; the caller restarts playback's silence count, as the page's `quiet()` does.
    pub fn take_listen(&mut self) -> bool {
        std::mem::take(&mut self.listen)
    }

    /// The newest display a reply carried, once.
    pub fn take_display(&mut self) -> Option<Display> {
        self.display.take()
    }

    pub fn sleeping(&self) -> bool {
        self.sleeping
    }

    pub fn delegated(&mut self, id: &str, trace: &mut Trace, now: Instant) {
        self.owned.insert(id.to_owned());
        if self.held.is_none() && !matches!(self.turn, Some(Turn::Speaking)) {
            self.quiet_after(now);
        }
        if trace.ends_request() {
            self.hand_off(id, trace, now);
        } else {
            self.due(id.to_owned(), now);
        }
    }

    /// A hand-off is due: it waits for the turn to end, and a later one joins a hand-off already held, under Live's newest id.
    fn due(&mut self, id: String, now: Instant) {
        match &mut self.held {
            Some(held) => {
                if self.owned.contains(&id) {
                    held.id = id;
                }
            }
            None => self.held = Some(Held { id, since: now }),
        }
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
            if self.owned.contains(id) {
                self.joined.insert(sent, id.to_owned());
            }
            if self.waiting.is_empty() {
                self.release_call_quiet("no request");
            }
            return;
        }
        let at = trace.len();
        trace.calls.asked(id, &delegation.text, at);
        self.waiting.insert(id.to_owned());
        if self.turn.is_none() {
            self.quiet_after(now);
        }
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
        let voice = self.voice(id).map(str::to_owned);
        if self.waiting.is_empty() && self.held.is_none() {
            self.release_call_quiet("hub failed");
        }
        self.out.push(speak(voice.as_deref(), FAILED));
    }

    /// The Live delegation a request's reply is told under, if any.
    fn voice<'a>(&'a self, id: &'a str) -> Option<&'a str> {
        self.joined.get(id).map(String::as_str).or(self.owned.contains(id).then_some(id))
    }

    pub fn heard(&mut self, delta: &str, trace: &Trace, now: Instant) {
        if matches!(self.turn, Some(Turn::Speaking)) {
            self.interrupt("barge-in");
            if self.held.is_some() || !self.waiting.is_empty() {
                self.quiet_after(now);
            }
        }
        if has_word(delta) {
            self.watch.missed("user spoke", now, &mut self.log);
            if let Some(undelegated) = &mut self.undelegated {
                undelegated.prompted = false;
            }
            self.heard_at = Some(now);
            if self.held.is_none() && self.speech_end.is_some() && self.measured == self.speech_end {
                self.measure();
            }
        }
        self.request_end = (trace.ends_request() && !self.sleeping).then_some(if self.held.is_some() { now } else { now + UNANSWERED });
        if !self.sleeping {
            self.draft(trace, now);
        }
        if !has_word(delta) {
            return;
        }
        if self.sleeping {
            return self.end_call_quiet("user spoke");
        }
        self.relay_turn(trace, now);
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
            return self.quiet_after(now);
        }
        if closes(&trace.pending(now).text) {
            if self.held.as_ref().is_some_and(|held| !self.owned.contains(&held.id)) {
                self.held = None;
            }
        } else if self.held.is_some() {
            return;
        } else if for_hub(trace.newest_turn(), (!self.waiting.is_empty()).then_some(1)) {
            self.due(format!("turn_{}", stamp()), now);
        }
        if self.held.is_some() || !self.waiting.is_empty() {
            self.quiet_after(now);
        } else {
            self.end_call_quiet("user spoke");
        }
    }

    fn quiet_after(&mut self, now: Instant) {
        if let Some(quiet) = &mut self.call_quiet {
            quiet.ending = None;
            return;
        }
        self.call_quiet = Some(CallQuiet { check_at: Some(now + UNANSWERED), unheard: 0, turn_text: String::new(), ending: None });
        self.log.record("hand-off-quiet", json!({ "on": true }));
    }

    pub fn silenced(&self) -> bool {
        self.call_quiet.is_some()
    }

    /// Counts the model's speech while it goes unplayed; true when it did. Unplayed speech still answers the turn, as played speech does.
    pub fn unheard(&mut self, delta: &str) -> bool {
        let Some(quiet) = &mut self.call_quiet else { return false };
        quiet.unheard += delta.chars().count();
        quiet.turn_text.push_str(delta);
        true
    }

    /// Replay only a bare sign-off. The held audio includes the entire turn.
    pub fn release_sign_off(&mut self, delta: &str) -> Option<String> {
        let quiet = self.call_quiet.as_mut()?;
        if phrase_key(&quiet.turn_text) + &phrase_key(delta) != phrase_key(&identity().sign_off) {
            return None;
        }
        let held = std::mem::take(&mut quiet.turn_text);
        self.end_call_quiet("sign-off");
        Some(held)
    }

    /// A model turn started or ended; a closing the model answered without signing off is spent.
    pub fn model_turn(&mut self, open: bool, trace: &mut Trace, now: Instant) {
        self.model_turn_open = open;
        if let Some(quiet) = self.call_quiet.as_mut().filter(|_| open) {
            quiet.turn_text.clear();
        }
        if let Some(reason) = self.call_quiet.as_ref().and_then(|quiet| quiet.ending).filter(|_| !open) {
            self.end_call_quiet(reason);
        }
        if !open {
            if self.held.is_none() && !self.sleeping && trace.spend_closing() {
                self.request_end = None;
            }
            self.nudge_reply(now);
        }
    }

    fn release_call_quiet(&mut self, reason: &'static str) {
        match &mut self.call_quiet {
            Some(quiet) if self.model_turn_open => quiet.ending = Some(reason),
            _ => self.end_call_quiet(reason),
        }
    }

    pub fn end_call_quiet(&mut self, reason: &'static str) {
        if let Some(quiet) = self.call_quiet.take() {
            self.log.record("hand-off-quiet", json!({ "on": false, "reason": reason, "unheard_chars": quiet.unheard }));
        }
    }

    pub fn spoke(&mut self, delta: &str, now: Instant) {
        self.show_cued();
        self.watch.spoke(now, &mut self.log);
        // Speech while a reply waits for the model's turn to end is not speech of that reply.
        if self.undelegated.as_ref().map(|held| &held.id) != self.telling.as_ref().map(|telling| &telling.id) {
            if let Some(telling) = &mut self.telling {
                telling.said.push_str(delta);
            }
            if matches!(self.turn, Some(Turn::Awaiting(_))) {
                self.turn = Some(Turn::Speaking);
                self.listen = true;
            }
        }
        self.reply_unspoken = false;
        if let Standing::Waiting(instructions) = &mut self.pending_standing {
            let instructions = std::mem::take(instructions);
            self.pending_standing = Standing::Settling(instructions);
            self.listen = true;
        }
    }

    /// The sign-off was heard: replies from here on are not spoken and standing instructions wait for good.
    pub fn sleep(&mut self) {
        self.sleeping = true;
        self.held = None;
        self.undelegated = None;
    }

    /// The session is over: words heard since the last delegation go to the hub as one `ended` frame, which no voice answers.
    pub fn ended(&mut self, trace: &Trace, now: Instant) {
        self.watch.missed("session ended", now, &mut self.log);
        self.interrupt("session ended");
        self.end_call_quiet("session ended");
        let unrelayed = trace.pending(now);
        if has_word(&unrelayed.text) {
            self.out.push(Command::Frame("ended", json!({ "text": unrelayed.text, "context": unrelayed.context, "duration_ms": unrelayed.duration_ms })));
        }
    }

    /// A `hub` frame's body: one JSON line, then any display image.
    pub fn reply(&mut self, body: &[u8], trace: &mut Trace, now: Instant) {
        let (line, image) = match body.iter().position(|&byte| byte == b'\n') {
            Some(end) => (&body[..end], &body[end + 1..]),
            None => (body, &[][..]),
        };
        let mut reply: Reply = match serde_json::from_slice(line) {
            Ok(reply) => reply,
            Err(error) => return tracing::warn!("hub reply unreadable: {error}"),
        };
        tracing::info!("hub reply {} ({}): {:?}{}", reply.id, reply.stamp, reply.commentary, if reply.instructions.is_empty() { "" } else { " with instructions" });
        let at = trace.len();
        trace.calls.replied(&reply.id, &reply.commentary, at);
        if let Some(shown) = reply.display.take() {
            reply.shown = Some(shown.with(image));
        }
        let unspoken = (!reply.commentary.is_empty() && self.sleeping).then_some(ASLEEP);
        let mut ack = json!({ "id": reply.id, "stamp": reply.stamp });
        if let Some(unspoken) = unspoken {
            ack["unspoken"] = unspoken.into();
        }
        self.out.push(Command::Frame("hub-ack", ack));
        let instructions = reply.instructions.clone();
        if !self.renewing && reply.first && self.turn.is_some() && instructions.is_empty() && matches!(self.pending_standing, Standing::None) {
            self.present(reply, trace, now);
        } else {
            self.replies.push_back(reply);
            self.play(trace, now);
        }
        if !instructions.is_empty() {
            self.stand_by(instructions);
        }
    }

    fn show_cued(&mut self) {
        if let Some(display) = self.cued.take() {
            self.display = Some(display);
        }
    }

    /// Appends a reply's commentary and cues its display for when the model speaks it; true when Live was told something to speak.
    fn present(&mut self, mut reply: Reply, trace: &mut Trace, now: Instant) -> bool {
        let spoken = !reply.commentary.is_empty() && !self.sleeping;
        if let Some(display) = reply.shown.take() {
            if spoken {
                self.cued = Some(display);
            } else {
                self.display = Some(display);
            }
        }
        if reply.commentary.is_empty() && reply.instructions.is_empty() {
            return false;
        }
        self.waiting.remove(&reply.id);
        trace.hub_replied();
        if spoken || (self.waiting.is_empty() && self.held.is_none()) {
            self.release_call_quiet("hub reply");
        }
        if !spoken {
            return false;
        }
        let voice = self.voice(&reply.id).map(str::to_owned);
        self.reply_unspoken = true;
        if voice.is_some() {
            self.watch.handed(&reply.id, now, &mut self.log);
            for content in &reply.commentary {
                self.out.push(speak(voice.as_deref(), content));
            }
            return true;
        }
        let (id, mut parts) = self.undelegated.take().map_or_else(|| (reply.id.clone(), Vec::new()), |earlier| (earlier.id, earlier.parts));
        parts.extend(reply.commentary.iter().cloned());
        self.undelegated = Some(Undelegated { id, parts, prompted: true });
        if !self.model_turn_open {
            self.nudge_reply(now);
        }
        true
    }

    fn nudge_reply(&mut self, now: Instant) {
        let Some(undelegated) = self.undelegated.take() else { return };
        self.watch.handed(&undelegated.id, now, &mut self.log);
        for content in &undelegated.parts {
            self.out.push(speak(None, content));
        }
        if undelegated.prompted {
            let nudge = [&identity().undelegated_reply, &undelegated.parts.join("\n")].map(String::as_str).join("\n");
            self.out.push(Command::Tell(Tell::Session(Channel::Developer, nudge)));
        }
    }

    /// The page's `playHubReplies`: one reply at a time, the next once the model has spoken this one and gone quiet.
    fn play(&mut self, trace: &mut Trace, now: Instant) {
        if self.renewing || self.turn.is_some() {
            return;
        }
        while let Some(reply) = self.replies.pop_front() {
            self.turn = Some(Turn::Awaiting(now + TURN_START));
            let telling = Telling::of(&reply);
            if self.present(reply, trace, now) {
                self.telling = telling;
                return;
            }
            self.out.extend(telling.map(|telling| telling.heard(Some("not played"))));
        }
        self.turn = None;
        self.apply_standing();
    }

    fn stand_by(&mut self, instructions: Vec<String>) {
        let current = match &self.pending_standing {
            Standing::Waiting(pending) | Standing::Settling(pending) => pending,
            Standing::None => &self.standing,
        };
        if self.sleeping || *current == instructions {
            return;
        }
        self.pending_standing = match self.pending_standing {
            Standing::Settling(_) => Standing::Settling(instructions),
            _ => Standing::Waiting(instructions),
        };
        self.apply_standing();
    }

    fn apply_standing(&mut self) {
        if self.renewing || self.sleeping || self.reply_unspoken || self.turn.is_some() || !self.replies.is_empty() {
            return;
        }
        let Standing::Waiting(instructions) = &mut self.pending_standing else { return };
        let instructions = std::mem::take(instructions);
        self.pending_standing = Standing::None;
        for content in &instructions {
            self.out.push(Command::Tell(Tell::Session(Channel::Developer, content.clone())));
        }
        tracing::info!("standing instructions applied");
        self.standing = instructions;
    }

    /// A call opened: replies to the previous call's delegations go to the session.
    pub fn opened(&mut self) {
        self.renewing = false;
        self.model_turn_open = false;
        self.owned.clear();
        self.joined.clear();
    }

    pub fn renewable(&self) -> bool {
        !self.renewing && !self.sleeping && !self.reply_unspoken && self.undelegated.is_none() && self.call_quiet.is_none()
            && matches!(self.pending_standing, Standing::None)
            && self.turn.is_none() && self.replies.is_empty()
            && self.waiting.is_empty() && self.held.is_none()
    }

    fn interrupt(&mut self, reason: &str) {
        for reply in std::mem::take(&mut self.replies) {
            tracing::warn!("hub reply {} ({}) dropped: {reason}", reply.id, reply.stamp);
            self.out.extend(Telling::of(&reply).map(|telling| telling.heard(Some(reason))));
        }
        if let Some(telling) = self.telling.take() {
            self.out.push(telling.heard(Some(reason)));
        }
        self.turn = None;
        self.apply_standing();
    }

    /// Advances the waits: `quiet` is whether playback has been quiet for `TURN_QUIET` since the last `take_listen`.
    pub fn step(&mut self, trace: &mut Trace, now: Instant, quiet: bool) {
        self.watch.overdue(now, &mut self.log);
        let checked = self.call_quiet.as_mut().is_some_and(|quiet| quiet.ending.is_none() && quiet.check_at.take_if(|at| now >= *at).is_some());
        if checked && self.held.is_none() && self.waiting.is_empty() && !trace.ends_request() {
            self.end_call_quiet("no request");
        }
        if quiet {
            if let Standing::Settling(instructions) = &mut self.pending_standing {
                let instructions = std::mem::take(instructions);
                self.pending_standing = Standing::Waiting(instructions);
                self.apply_standing();
            }
        }
        if let Some(turn) = &self.turn {
            if match turn {
                Turn::Awaiting(deadline) => now >= *deadline,
                Turn::Speaking => quiet && !self.model_turn_open,
            } {
                self.show_cued();
                self.turn = None;
                if !self.sleeping && (!self.waiting.is_empty() || self.held.is_some()) {
                    self.quiet_after(now);
                }
                if let Some(telling) = self.telling.take() {
                    self.out.push(telling.heard(None));
                }
            }
        }
        self.play(trace, now);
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

    /// A window unlike the broker's, so nothing passes on a number of its own.
    const WINDOW: usize = 8;

    struct Fixture {
        hub: Hub,
        trace: Trace,
        now: Instant,
        out: Vec<Command>,
        listens: usize,
        /// Whether a delegation lets the quiet that releases a held hand-off pass.
        waits: bool,
    }

    impl Fixture {
        fn new() -> Fixture {
            let mut trace = Trace::default();
            trace.opened(WINDOW, 0);
            Fixture { hub: Hub::default(), trace, now: Instant::now(), out: Vec::new(), listens: 0, waits: true }
        }
        fn collect(&mut self) {
            self.out.extend(self.hub.drain());
            self.listens += usize::from(self.hub.take_listen());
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
            self.trace.heard(delta, self.now);
            self.hub.heard(delta, &self.trace, self.now);
            self.collect();
        }
        /// The model speaks, as `voice.rs` hands it on: unplayed speech reaches neither the trace nor the hub's waits.
        fn speak(&mut self, delta: &str) {
            if self.hub.unheard(delta) {
                return self.collect();
            }
            self.trace.spoke(delta);
            self.hub.spoke(delta, self.now);
            self.collect();
        }
        /// Live delegates; a fixture that waits lets the quiet that releases a held hand-off pass.
        fn delegate(&mut self, id: &str) {
            self.hub.delegated(id, &mut self.trace, self.now);
            self.collect();
            if self.waits && self.hub.held.is_some() {
                self.wait(quiet(), false);
            }
        }
        fn reply(&mut self, value: Value) {
            self.hub.reply(format!("{value}\n").as_bytes(), &mut self.trace, self.now);
            self.collect();
        }
        fn wait(&mut self, duration: Duration, quiet: bool) {
            self.now += duration;
            self.hub.step(&mut self.trace, self.now, quiet);
            self.collect();
        }
        fn frames(&self, verb: &str) -> Vec<Value> {
            self.out.iter().filter_map(|out| match out {
                Command::Frame(name, body) if *name == verb => Some(body.clone()),
                _ => None,
            }).collect()
        }
        /// (channel, delegation item id, text) of every append.
        /// (channel, delegation item id, text) of every append but the nudge after an undelegated reply, which `nudges` counts.
        fn told(&self) -> Vec<(String, Value, String)> {
            self.appended().into_iter().filter(|told| !is_nudge(told)).collect()
        }
        fn nudges(&self) -> usize {
            self.appended().into_iter().filter(is_nudge).count()
        }
        fn appended(&self) -> Vec<(String, Value, String)> {
            self.out.iter().filter_map(|out| match out {
                Command::Tell(tell) => {
                    let event = tell.event();
                    Some((event["channel"].as_str().unwrap().to_owned(), event.get("delegation_item_id").cloned().unwrap_or(Value::Null), event["content"][0]["text"].as_str().unwrap().to_owned()))
                }
                _ => None,
            }).collect()
        }
    }

    #[test]
    fn a_closing_heard_in_pieces_stays_the_models_and_drops_the_hand_off_only_the_page_holds() {
        let mut f = Fixture::new();
        f.hear("That'll be");
        assert!(f.hub.silenced(), "two words are a request until the closing arrives");
        f.hear(" all");
        assert!(!f.hub.silenced());
        f.speak("My labor");
        f.hear(" for now.");
        assert!(!f.hub.silenced(), "the rest of a closing after the model began its sign-off");
        f.wait(quiet(), false);
        assert!(f.frames("delegate").is_empty(), "the page's own hand-off of a closing is dropped");
    }

    #[test]
    fn a_goodbye_the_model_answers_without_signing_off_is_spent_so_a_two_word_request_after_it_goes_to_the_hub() {
        let mut f = Fixture::new();
        f.hear("Okay, goodbye.");
        f.hub.model_turn(true, &mut f.trace, f.now);
        f.speak("Bye for now!");
        f.hub.model_turn(false, &mut f.trace, f.now);
        f.hear("Check printer.");
        f.wait(quiet(), false);
        let sent: Vec<Value> = f.frames("delegate").into_iter().map(|delegate| delegate["text"].clone()).collect();
        assert_eq!(sent, [json!("Check printer.")]);
    }

    #[test]
    fn a_sign_off_while_quiet_ends_it_and_returns_the_unplayed_words_of_its_own_turn() {
        let mut f = Fixture::new();
        f.hear("I'm heading to bed now.");
        assert!(f.hub.silenced());
        f.hub.model_turn(true, &mut f.trace, f.now);
        f.speak("Sleep well, I will pass that on.");
        assert_eq!(f.hub.release_sign_off(&identity().sign_off), None);
        assert!(f.hub.silenced());
        f.hub.model_turn(false, &mut f.trace, f.now);
        f.hub.model_turn(true, &mut f.trace, f.now);
        f.speak("My labor");
        assert_eq!(f.hub.release_sign_off(" here is ended.").as_deref(), Some("My labor"));
        assert!(!f.hub.silenced());
        assert_eq!(f.hub.release_sign_off(&identity().sign_off), None, "a sign-off while playing holds nothing back");
    }

    #[test]
    fn a_delegation_after_the_pages_own_hand_off_was_answered_joins_it_and_tells_no_failure() {
        let mut f = Fixture::new();
        f.hear("Is the printer busy?");
        f.wait(quiet(), false);
        let id = f.frames("delegate")[0]["id"].as_str().unwrap().to_owned();
        f.reply(reply(&id, "printer", &["The printer is idle."]));
        f.speak("The printer is idle.");
        f.delegate("item_late");
        assert_eq!(f.frames("delegate").len(), 1);
        assert_eq!(f.told(), [speakable(Value::Null, "The printer is idle.")]);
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
        f.wait(quiet(), false);
        assert_eq!(f.frames("delegate")[0]["text"], "Where did job five end up?");
    }

    fn is_nudge((channel, delegation, text): &(String, Value, String)) -> bool {
        channel == "developer" && delegation.is_null() && text.starts_with(&identity().undelegated_reply)
    }

    #[test]
    fn a_reply_to_a_request_the_model_never_delegated_is_told_and_nudged_out_on_the_developer_channel_once_the_models_turn_ends() {
        let mut f = Fixture::new();
        f.hub.model_turn(true, &mut f.trace, f.now);
        f.hear("I'm curious about the compression experiments.");
        f.wait(quiet(), false);
        let id = f.frames("delegate")[0]["id"].as_str().unwrap().to_owned();
        f.speak("Which ones do you mean?");
        f.reply(reply(&id, "compression", &["Seventeen runs finished."]));
        assert_eq!((f.told().len(), f.nudges()), (0, 0), "not while the model is speaking");
        f.hub.model_turn(false, &mut f.trace, f.now);
        f.collect();
        assert_eq!(f.told(), [speakable(Value::Null, "Seventeen runs finished.")]);
        assert_eq!(f.nudges(), 1);
        assert!(f.appended().iter().any(|told| is_nudge(told) && told.2.ends_with("\nSeventeen runs finished.")), "the nudge carries the reply");
        f.hub.model_turn(true, &mut f.trace, f.now);
        f.hub.model_turn(false, &mut f.trace, f.now);
        f.collect();
        assert_eq!(f.nudges(), 1, "once");
        f.hear("Check the printer.");
        f.delegate("item_printer");
        f.reply(reply("item_printer", "printer", &["The printer is idle."]));
        assert_eq!(f.nudges(), 1, "a reply under the model's own delegation needs none");
        for end in ["user spoke", "sign-off", "new call"] {
            let mut f = Fixture::new();
            f.hub.model_turn(true, &mut f.trace, f.now);
            f.hear("I'm curious about the compression experiments.");
            f.wait(quiet(), false);
            let id = f.frames("delegate")[0]["id"].as_str().unwrap().to_owned();
            f.reply(reply(&id, "compression", &["Seventeen runs finished."]));
            match end {
                "user spoke" => f.hear(" Actually, check the printer instead."),
                "sign-off" => f.hub.sleep(),
                _ => f.hub.opened(),
            }
            f.hub.model_turn(false, &mut f.trace, f.now);
            f.collect();
            assert_eq!(f.told(), vec![speakable(Value::Null, "Seventeen runs finished."); usize::from(end != "sign-off")], "{end}");
            assert_eq!(f.nudges(), usize::from(end == "new call"), "{end}: a reply held through a renewal reaches the new call with its nudge, and user speech drops the nudge");
        }
    }

    fn reply(id: &str, stamp: &str, commentary: &[&str]) -> Value {
        json!({ "id": id, "stamp": stamp, "first": false, "commentary": commentary, "instructions": [], "timing_ms": 5 })
    }

    fn speakable(delegation: Value, content: &str) -> (String, Value, String) {
        ("speakable".into(), delegation, content.into())
    }

    fn instructions(content: &str) -> (String, Value, String) {
        ("developer".into(), Value::Null, content.into())
    }

    #[test]
    fn client_events_take_only_the_shapes_the_realtime_server_accepts() {
        assert_eq!(Tell::Session(Channel::Developer, "Hum.".into()).event(), json!({ "type": "session.context.append", "channel": "developer", "content": [{ "type": "input_text", "text": "Hum." }] }));
        assert_eq!(Tell::Session(Channel::Commentary, "An image arrived.".into()).event()["channel"], "commentary");
        assert_eq!(Tell::Delegation("item_1".into(), "Green.".into()).event(), json!({ "type": "delegation.context.append", "delegation_item_id": "item_1", "channel": "speakable", "content": [{ "type": "input_text", "text": "Green." }] }));
    }

    #[test]
    fn a_delegation_sends_the_words_and_context_and_its_reply_is_commentary_with_its_id() {
        let mut f = Fixture::new();
        f.hear("Hello there.");
        f.delegate("item_first");
        f.speak("Hi.");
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
        f.speak("Two jobs need attention.");
        f.wait(Duration::ZERO, true);
        f.reply(reply("share_1", "share_1", &["The link is the release notes."]));
        assert_eq!(f.told(), [speakable(json!("item_exact"), "Two jobs need attention."), speakable(json!("item_exact"), "Both are on the display."), speakable(Value::Null, "The link is the release notes.")]);
        assert_eq!(f.frames("hub-ack"), [json!({ "id": "item_exact", "stamp": "mix" }), json!({ "id": "share_1", "stamp": "share_1" })]);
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
        f.hub.reply(&body, &mut f.trace, f.now);
        f.collect();
        assert_eq!(f.told(), [speakable(json!("slow"), "Four jobs are queued.")]);
        assert!(f.hub.waiting.is_empty());
        assert_eq!(f.hub.take_display(), None, "a spoken reply's display waits for its speech");
        f.speak("Four jobs");
        assert_eq!(f.hub.take_display(), Some(Display { link: Some("https://example.com/q".into()), image: Some(vec![0x89, b'P', b'N', b'G', b'\n', 0]), ..Display::default() }));
        f.wait(TURN_QUIET, true);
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
        f.hub.reply(&body, &mut f.trace, f.now);
        f.speak("Here it is.");
        assert_eq!(f.hub.take_display(), Some(Display { markdown: Some("A cube".into()), object: Some(b"glTF\x02\0\0\0".to_vec()), ..Display::default() }));
        f.reply(json!({ "id": "cube", "stamp": "o2", "commentary": ["This face."], "instructions": [], "display": { "point": "top" } }));
        f.wait(TURN_QUIET, true);
        f.speak("This face.");
        let pointed = f.hub.take_display().unwrap();
        assert_eq!(pointed.items(), ["point"]);
        assert_eq!(pointed.point.as_deref(), Some("top"));
        assert!(pointed.addresses_object(), "a display that only points leaves the panel and the object");
        for (stamp, hold, read) in [("o3", json!(0), Some(Hold::At(0.0))), ("o4", json!(12.5), Some(Hold::At(12.5))), ("o5", json!(false), Some(Hold::Run)), ("o6", json!(-1), None), ("o7", json!(true), None)] {
            f.reply(json!({ "id": "cube", "stamp": stamp, "commentary": ["Like so."], "instructions": [], "display": { "data": "2026-10-12", "hold": hold } }));
            f.wait(TURN_QUIET, true);
            f.speak("Like so.");
            let held = f.hub.take_display().unwrap();
            assert_eq!(held.items(), if read.is_some() { vec!["data", "hold"] } else { vec!["data"] });
            assert_eq!(held.hold, read, "hold {hold}");
            assert!(held.addresses_object(), "a display that holds the timeline leaves the panel and the object");
        }
        f.reply(json!({ "id": "cube", "stamp": "o8", "commentary": ["Gone."], "instructions": [], "display": { "clear": true } }));
        f.wait(TURN_QUIET, true);
        f.speak("Gone.");
        let cleared = f.hub.take_display().unwrap();
        assert_eq!(cleared.items(), ["clear"]);
        assert!(cleared.clear && cleared.addresses_object() && !cleared.card(), "a clear leaves the panel");
    }

    #[test]
    fn follow_up_displays_play_like_slides_each_shown_as_its_speech_starts_and_one_dropped_by_barge_in_is_never_shown() {
        let mut f = Fixture::new();
        let object = |stamp: &str, text: &str, scene: &[u8]| {
            let line = json!({ "id": "tour", "stamp": stamp, "commentary": [text], "instructions": [], "display": { "object": { "mime": "model/gltf-binary" } } });
            let mut body = format!("{line}\n").into_bytes();
            body.extend(scene);
            body
        };
        f.hear("Show me the tour.");
        f.delegate("tour");
        for (stamp, text, scene) in [("caffeine", "This is caffeine.", b"caffeine"), ("saddle", "This is a saddle.", b"saddle__"), ("gauge", "This is a gauge.", b"gauge___")] {
            f.hub.reply(&object(stamp, text, scene), &mut f.trace, f.now);
            f.collect();
        }
        let shown = |f: &mut Fixture| f.hub.take_display().and_then(|display| display.object);
        assert_eq!(shown(&mut f), None, "nothing shows before the model speaks");
        f.speak("This is");
        assert_eq!(shown(&mut f), Some(b"caffeine".to_vec()));
        f.speak(" caffeine.");
        f.wait(Duration::from_millis(100), false);
        assert_eq!(shown(&mut f), None, "the next slide waits while the model still speaks this one");
        f.wait(TURN_QUIET, true);
        assert_eq!(f.told()[1..], [speakable(json!("tour"), "This is a saddle.")]);
        assert_eq!(shown(&mut f), None, "a follow-up told to the model shows nothing until its speech starts");
        f.speak("This is a saddle.");
        assert_eq!(shown(&mut f), Some(b"saddle__".to_vec()));
        f.hear("Stop.");
        f.wait(TURN_START, true);
        f.speak("Okay.");
        assert_eq!(shown(&mut f), None, "the follow-up the barge-in dropped never shows");
        assert_eq!(f.told().len(), 2);
    }

    #[test]
    fn a_failed_request_is_told_once_a_delegation_with_no_new_words_joins_it_and_one_with_no_words_at_all_fails() {
        let mut f = Fixture::new();
        f.hear("Is the printer busy?");
        f.delegate("lost");
        f.hub.failed("lost", "delegation queue is full", &mut f.trace);
        f.hub.failed("lost", "again", &mut f.trace);
        f.delegate("again");
        f.collect();
        assert_eq!(f.told(), [speakable(json!("lost"), FAILED)]);
        assert_eq!(f.frames("delegate").len(), 1);
        let mut f = Fixture::new();
        f.delegate("empty");
        f.collect();
        assert_eq!(f.told(), [speakable(json!("empty"), FAILED)]);
        let calls: Vec<_> = f.trace.calls.iter().map(|call| (call.request.clone(), call.state)).collect();
        assert_eq!(calls, [(String::new(), State::Failed)]);
    }

    #[test]
    fn a_first_reply_goes_out_mid_turn_follow_ups_wait_for_speech_and_quiet_and_barge_in_drops_the_rest() {
        let mut f = Fixture::new();
        f.hear("Check the test beacon.");
        f.delegate("first");
        f.hear(" While that runs, let me tell you");
        f.reply(json!({ "id": "first", "stamp": "o1", "first": true, "commentary": ["First part.", "Second part."], "instructions": [] }));
        f.reply(json!({ "id": "first", "stamp": "o2", "commentary": ["Slide two."], "instructions": [], "display": { "markdown": "Slide two picture" } }));
        f.reply(json!({ "id": "first", "stamp": "o3", "commentary": ["Slide three."], "instructions": [] }));
        f.reply(json!({ "id": "other", "stamp": "o4", "first": true, "commentary": ["Other answer."], "instructions": [] }));
        assert_eq!(f.told(), [speakable(json!("first"), "First part."), speakable(json!("first"), "Second part."), speakable(Value::Null, "Other answer.")]);
        f.wait(Duration::from_secs(1), true);
        assert_eq!(f.told().len(), 3, "quiet before the model speaks does not end the turn");
        f.hear(" about the garden.");
        f.speak("First part.");
        assert_eq!(f.listens, 1);
        f.wait(Duration::from_millis(100), false);
        assert_eq!(f.told().len(), 3);
        f.wait(Duration::from_millis(100), true);
        assert_eq!(f.told()[3..], [speakable(json!("first"), "Slide two.")]);
        f.speak("Slide two.");
        f.hear("Stop there.");
        f.wait(Duration::from_secs(30), true);
        assert_eq!(f.told().len(), 4, "slide three was dropped by the barge-in");
        f.reply(reply("later", "o5", &["Later answer."]));
        assert_eq!(f.told()[4..], [speakable(Value::Null, "Later answer.")]);
        assert_eq!(f.frames("hub-ack").iter().map(|ack| ack["stamp"].as_str().unwrap().to_owned()).collect::<Vec<_>>(), ["o1", "o2", "o3", "o4", "o5"]);
    }

    #[test]
    fn each_reply_handed_to_the_model_in_a_turn_of_its_own_reports_whether_it_was_spoken_whole_cut_after_the_words_sent_or_dropped_unspoken() {
        let mut f = Fixture::new();
        f.hear("Check the test beacon.");
        f.delegate("first");
        f.reply(json!({ "id": "first", "stamp": "f", "first": true, "commentary": ["Checking."], "instructions": [] }));
        f.reply(reply("first", "whole", &["The beacon is amber."]));
        f.reply(reply("first", "cut", &["The beacon was violet until noon, then it turned silver."]));
        f.reply(reply("first", "dropped", &["It will be gold tomorrow."]));
        f.speak("Checking.");
        f.wait(TURN_QUIET, true);
        f.speak("The beacon is amber.");
        f.wait(TURN_QUIET, true);
        f.hub.model_turn(true, &mut f.trace, f.now);
        f.speak("The beacon was violet");
        f.speak(" until noon,");
        f.hear("Wait.");
        f.hub.model_turn(false, &mut f.trace, f.now);
        f.reply(reply("first", "silent", &["Nobody says this."]));
        f.wait(TURN_START, false);
        f.reply(reply("first", "ending", &["Goodbye."]));
        f.hub.ended(&f.trace, f.now);
        f.collect();
        assert_eq!(f.frames("hub-heard"), [
            json!({ "id": "first", "stamp": "f", "heard": "spoken", "said": "Checking." }),
            json!({ "id": "first", "stamp": "whole", "heard": "spoken", "said": "The beacon is amber." }),
            json!({ "id": "first", "stamp": "dropped", "heard": "dropped", "reason": "barge-in" }),
            json!({ "id": "first", "stamp": "cut", "heard": "cut", "said": "The beacon was violet until noon,", "reason": "barge-in" }),
            json!({ "id": "first", "stamp": "silent", "heard": "dropped", "reason": "no speech" }),
            json!({ "id": "first", "stamp": "ending", "heard": "dropped", "reason": "session ended" }),
        ]);
    }

    #[test]
    fn a_follow_up_ends_once_the_models_turn_has_ended_and_playback_is_quiet_not_at_a_pause_inside_that_turn() {
        let mut f = Fixture::new();
        f.reply(reply("a", "long", &["Violet at six, silver at seven."]));
        f.reply(reply("a", "next", &["The battery is at forty percent."]));
        f.hub.model_turn(true, &mut f.trace, f.now);
        f.speak("Violet at six,");
        f.wait(TURN_QUIET, true);
        assert_eq!(f.told().len(), 1, "a pause inside the model's turn does not hand it the next follow-up");
        f.speak(" silver at seven.");
        f.hub.model_turn(false, &mut f.trace, f.now);
        f.wait(TURN_QUIET, true);
        assert_eq!(f.told().len(), 2);
        assert_eq!(f.frames("hub-heard"), [json!({ "id": "a", "stamp": "long", "heard": "spoken", "said": "Violet at six, silver at seven." })]);
    }

    #[test]
    fn each_reply_handed_to_the_model_is_recorded_with_whether_speech_followed_and_when_never_its_words() {
        let mut f = Fixture::new();
        f.speak("Hello.");
        f.reply(reply("a", "a", &["Reply A."]));
        f.wait(Duration::from_millis(700), false);
        f.speak("Reply A.");
        f.speak("More.");
        f.wait(TURN_START, true);
        f.reply(reply("b", "b", &["Reply B."]));
        f.wait(Duration::from_millis(300), false);
        f.hear("Wait.");
        f.wait(TURN_START, true);
        f.reply(reply("c", "c", &["Reply C."]));
        f.wait(TURN_START, false);
        f.reply(reply("d", "d", &["Reply D."]));
        f.hub.ended(&f.trace, f.now);
        assert_eq!(f.hub.log.records, [
            ("hub-reply-handed", json!({ "id": "a" })),
            ("hub-reply-spoken", json!({ "id": "a", "after_ms": 700 })),
            ("hub-reply-handed", json!({ "id": "b" })),
            ("hub-reply-unspoken", json!({ "id": "b", "after_ms": 300, "reason": "user spoke" })),
            ("hub-reply-handed", json!({ "id": "c" })),
            ("hub-reply-unspoken", json!({ "id": "c", "after_ms": 20000, "reason": "no speech" })),
            ("hub-reply-handed", json!({ "id": "d" })),
            ("hub-reply-unspoken", json!({ "id": "d", "after_ms": 0, "reason": "session ended" })),
        ]);
    }

    #[test]
    fn a_fast_reply_does_not_unmute_the_turn_in_progress_at_the_timeout() {
        let mut f = Fixture::new();
        f.hear("Check the printer. Fly, Corvus.");
        f.delegate("printer");
        f.hub.model_turn(true, &mut f.trace, f.now);
        f.reply(reply("printer", "first", &["The printer is idle."]));
        f.wait(UNANSWERED, false);
        assert!(f.hub.silenced());
        f.hub.model_turn(false, &mut f.trace, f.now);
        assert!(!f.hub.silenced());
    }

    #[test]
    fn a_reply_delivered_mid_utterance_can_start_after_the_next_hand_off() {
        for source in ["page", "model", "explicit"] {
            let mut f = Fixture::new();
            f.hear("Check the printer.");
            f.delegate("printer");
            f.hear("And the backup");
            f.reply(reply("printer", "first", &["The printer is idle."]));
            f.hear(if source == "explicit" { " from yesterday? Fly, Corvus." } else { " from yesterday?" });
            match source {
                "model" => f.delegate("backup"),
                "explicit" => f.wait(Duration::ZERO, false),
                _ => f.wait(quiet(), false),
            }
            assert_eq!(f.frames("delegate").len(), 2);
            assert!(!f.hub.silenced());
            f.speak("The printer is idle.");
            f.wait(TURN_QUIET, true);
            assert!(f.hub.silenced());
            assert_eq!(f.frames("hub-heard")[0]["said"], "The printer is idle.");
        }
    }

    #[test]
    fn a_delegation_before_the_first_word_mutes_playback_before_dispatch() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.delegate("printer");
        assert!(f.hub.silenced());
        f.hear("Check the printer.");
        f.speak("Checking now.");
        assert!(f.frames("delegate").is_empty());
        f.wait(quiet(), false);
        assert!(f.hub.silenced());
        assert_eq!(f.frames("delegate")[0]["context"], json!([]));
        f.delegate("duplicate");
        f.wait(quiet(), false);
        assert!(f.hub.silenced());
        f.reply(reply("printer", "first", &["The printer is idle."]));
        assert!(!f.hub.silenced());
        f.speak("The printer is idle.");
        f.wait(TURN_QUIET, true);
        assert_eq!(f.frames("hub-heard")[0]["said"], "The printer is idle.");
        f.delegate("late");
        f.wait(quiet(), false);
        assert_eq!(f.frames("delegate").len(), 1);
        assert!(!f.hub.silenced());
    }

    #[test]
    fn a_delegation_before_its_transcript_cannot_speak_for_an_earlier_turn() {
        let mut f = Fixture::new();
        f.hear("Check the printer.");
        f.delegate("printer");
        f.reply(reply("printer", "first", &["The printer is idle."]));
        f.waits = false;
        f.delegate("backup");
        f.wait(Duration::from_millis(20), false);
        assert!(f.hub.silenced());
        f.speak("One moment.");
        f.hear("And the backup?");
        assert!(f.hub.silenced());
        f.speak("Checking now.");
        f.wait(quiet(), false);
        assert!(f.hub.silenced());
        assert_eq!(f.frames("delegate").len(), 2);
    }

    #[test]
    fn only_the_hub_reply_plays_across_overlapping_requests() {
        let mut f = Fixture::new();
        f.hear("Check the printer.");
        f.delegate("printer");
        f.speak("Sure.");
        f.hear("And the backup?");
        f.delegate("backup");
        f.speak("I will check both.");
        assert!(f.hub.silenced());
        f.reply(reply("printer", "first", &["The printer is idle."]));
        assert!(!f.hub.silenced());
        f.speak("The printer is idle.");
        f.wait(TURN_QUIET, true);
        assert!(f.hub.silenced());
        f.speak("Still checking.");
        f.hear("Any updates?");
        f.delegate("updates");
        assert_eq!(f.frames("delegate")[2]["context"], json!([
            { "speaker": "user", "text": "Check the printer." },
            { "speaker": "user", "text": "And the backup?" },
            { "speaker": "live", "text": "The printer is idle." }
        ]));
    }

    #[test]
    fn after_a_request_closes_with_the_hand_off_phrase_or_a_near_sound_nothing_the_model_says_plays_until_the_reply_reaches_it_and_its_turn_ends() {
        let mut f = Fixture::new();
        f.hear("Hey, Corvus");
        f.speak("Hello.");
        f.hear("Is the printer busy?");
        f.delegate("item_printer");
        f.speak("Sure, checking.");
        assert!(f.hub.silenced(), "delegation keeps playback silent");
        f.hear("Quiet, Corvus.");
        assert!(f.hub.silenced());
        f.hub.model_turn(true, &mut f.trace, f.now);
        f.speak("Understood, staying quiet.");
        f.reply(reply("item_printer", "printer", &["The printer is idle."]));
        f.speak(" I will hold it.");
        assert!(f.hub.silenced(), "the turn in progress when the reply arrived stays unplayed");
        f.hub.model_turn(false, &mut f.trace, f.now);
        assert!(!f.hub.silenced());
        f.speak("The printer is idle.");
        f.hear("Thanks, Corvus.");
        assert!(!f.hub.silenced());
        f.hear("And the backup? Fly, Corvus.");
        f.delegate("item_backup");
        assert!(f.hub.silenced());
        f.speak("Got it, I will hold.");
        f.hear("Never mind.");
        assert!(f.hub.silenced(), "another request keeps playback silent");
        f.reply(reply("item_backup", "backup", &["The backup finished."]));
        f.hear("Check the printer. Quiet, Corvus.");
        assert!(f.hub.silenced());
        f.speak("Okay.");
        f.wait(UNANSWERED, false);
        let sent = f.frames("delegate");
        assert_eq!(sent.last().unwrap()["text"], "Never mind.Check the printer. Quiet, Corvus.");
        assert!(f.hub.silenced(), "the page relayed the request, so the quiet waits for its reply");
        let id = sent.last().unwrap()["id"].as_str().unwrap().to_owned();
        f.wait(TURN_START, false);
        f.reply(reply(&id, "printer-2", &["Printing."]));
        assert!(!f.hub.silenced());
        f.hear("Thanks.");
        f.hear("Quiet, Corvus.");
        assert!(f.hub.silenced());
        f.speak("Okay.");
        f.wait(UNANSWERED, false);
        assert!(!f.hub.silenced(), "with nothing held or awaiting the hub the quiet ends");
        let quiet: Vec<_> = f.hub.log.records.iter().filter(|(name, _)| *name == "hand-off-quiet").map(|(_, detail)| detail.clone()).collect();
        assert_eq!(quiet, [
            json!({ "on": true }),
            json!({ "on": false, "reason": "hub reply", "unheard_chars": 57 }),
            json!({ "on": true }),
            json!({ "on": false, "reason": "hub reply", "unheard_chars": 20 }),
            json!({ "on": true }),
            json!({ "on": false, "reason": "hub reply", "unheard_chars": 5 }),
            json!({ "on": true }),
            json!({ "on": false, "reason": "no request", "unheard_chars": 5 }),
        ]);
        let replies: Vec<_> = f.hub.log.records.iter().filter(|(name, _)| name.starts_with("hub-reply-")).map(|(name, detail)| (*name, detail["id"].clone())).collect();
        assert_eq!(replies, [("hub-reply-handed", json!("item_printer")), ("hub-reply-spoken", json!("item_printer")), ("hub-reply-handed", json!("item_backup")), ("hub-reply-unspoken", json!("item_backup")), ("hub-reply-handed", json!(id)), ("hub-reply-unspoken", json!(id))]);
    }

    #[test]
    fn the_quiet_after_the_hand_off_phrase_outlasts_its_three_seconds_when_the_hub_hands_the_request_off_itself_and_a_question_ending_with_the_name_goes_as_its_own_turn() {
        let mut f = Fixture::new();
        f.hear("Check the printer. Fly, Corvus.");
        f.speak("Okay, staying quiet.");
        f.wait(UNANSWERED, false);
        assert_eq!(f.frames("delegate").len(), 1);
        assert!(f.hub.silenced());
        f.hear("What time is my flight, Corvus?");
        f.speak("Your flight leaves at noon.");
        assert!(f.hub.silenced(), "a second request is silent too");
        f.wait(quiet(), false);
        let frames = f.frames("delegate");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1]["text"], "What time is my flight, Corvus?");
    }

    #[test]
    fn a_reply_the_model_never_speaks_releases_the_queue_after_the_turn_timeout() {
        let mut f = Fixture::new();
        f.reply(reply("a", "a", &["Reply A."]));
        f.reply(reply("b", "b", &["Reply B."]));
        f.wait(TURN_START - Duration::from_millis(1), false);
        assert_eq!(f.told().len(), 1);
        f.wait(Duration::from_millis(1), false);
        assert_eq!(f.told().len(), 2);
    }

    #[test]
    fn standing_instructions_follow_the_spoken_reply_and_an_instructions_only_reply_is_silent() {
        let mut f = Fixture::new();
        f.hear("Check the test beacon.");
        f.delegate("styled");
        f.reply(json!({ "id": "styled", "stamp": "s1", "first": true, "commentary": ["The beacon is violet."], "instructions": ["Hum while waiting.", "Keep everything else unchanged."] }));
        assert_eq!(f.told(), [speakable(json!("styled"), "The beacon is violet.")]);
        f.speak("The beacon is violet.");
        f.wait(Duration::from_millis(10), false);
        assert_eq!(f.told().len(), 1);
        f.wait(Duration::from_millis(10), true);
        assert_eq!(f.told()[1..], [instructions("Hum while waiting."), instructions("Keep everything else unchanged.")]);
        f.hear("Check the printer.");
        f.delegate("silent");
        f.reply(json!({ "id": "silent", "stamp": "s2", "first": true, "commentary": [], "instructions": ["Answer in one short sentence."] }));
        assert!(!f.hub.silenced());
        assert_eq!(f.told()[3..], [instructions("Answer in one short sentence.")]);
        assert!(f.hub.waiting.is_empty());
        assert_eq!(f.frames("hub-ack"), [json!({ "id": "styled", "stamp": "s1" }), json!({ "id": "silent", "stamp": "s2" })]);
    }

    #[test]
    fn the_turns_one_call_holds_stay_within_two_windows_across_a_session_several_windows_long() {
        let mut f = Fixture::new();
        let (mut most, mut renewals) = (0, 0);
        for exchange in 0..5 * WINDOW {
            f.hear(&format!("Question {exchange}."));
            f.delegate(&format!("item_{exchange}"));
            f.reply(reply(&format!("item_{exchange}"), &format!("s{exchange}"), &[&format!("Answer {exchange}.")]));
            f.speak(&format!("Answer {exchange}."));
            f.wait(TURN_QUIET, true);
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
        assert_eq!(f.told().len(), 5 * WINDOW);
    }

    #[test]
    fn renewal_waits_for_hub_work_and_holds_replies_until_the_new_call_opens() {
        let mut f = Fixture::new();
        assert!(f.hub.renewable());
        f.hear("Check the beacon.");
        f.delegate("a");
        assert!(!f.hub.renewable());
        f.reply(reply("a", "a", &["Violet."]));
        assert!(!f.hub.renewable());
        f.speak("Violet.");
        f.wait(TURN_QUIET, true);
        assert!(f.hub.renewable());
        f.hub.renewing = true;
        f.reply(json!({ "id": "a", "stamp": "b", "commentary": ["Still violet."], "instructions": ["Hum."] }));
        f.wait(TURN_QUIET, true);
        assert_eq!(f.told().len(), 1);
        assert!(!f.hub.renewable());
        f.hub.opened();
        f.wait(Duration::ZERO, true);
        assert_eq!(f.told()[1..], [speakable(Value::Null, "Still violet.")]);
        f.speak("Still violet.");
        f.wait(TURN_QUIET, true);
        assert_eq!(f.told()[2..], [instructions("Hum.")]);
        assert!(f.hub.renewable());
        f.hub.sleep();
        assert!(!f.hub.renewable());
    }

    #[test]
    fn a_restated_standing_direction_is_not_appended_again() {
        let mut f = Fixture::new();
        for id in ["a", "b"] {
            f.reply(json!({ "id": id, "stamp": id, "commentary": [], "instructions": ["Hum."] }));
        }
        f.reply(json!({ "id": "c", "stamp": "c", "commentary": [], "instructions": ["Whistle."] }));
        f.collect();
        assert_eq!(f.told(), [instructions("Hum."), instructions("Whistle.")]);
    }

    #[test]
    fn pending_instructions_wait_for_every_earlier_reply_and_hold_back_a_first_reply_that_would_jump_the_queue() {
        let mut f = Fixture::new();
        f.reply(json!({ "id": "early", "stamp": "early", "commentary": [], "instructions": ["Old direction."] }));
        f.reply(json!({ "id": "a", "stamp": "a", "commentary": ["Reply A."], "instructions": ["New direction."] }));
        f.reply(json!({ "id": "b", "stamp": "b", "first": true, "commentary": ["Reply B."], "instructions": [] }));
        f.collect();
        let early = [instructions("Old direction."), speakable(Value::Null, "Reply A.")];
        assert_eq!(f.told(), early);
        f.speak("Reply A.");
        f.wait(Duration::ZERO, true);
        assert_eq!(f.told()[2..], [speakable(Value::Null, "Reply B.")]);
        f.speak("Reply B.");
        f.wait(Duration::ZERO, true);
        assert_eq!(f.told()[3..], [instructions("New direction.")]);
    }

    #[test]
    fn instructions_wait_past_the_turn_timeout_until_the_model_speaks_the_reply() {
        let mut f = Fixture::new();
        f.reply(json!({ "id": "late", "stamp": "late", "commentary": ["Reply."], "instructions": ["Direction."] }));
        f.wait(TURN_START + Duration::from_secs(1), true);
        assert_eq!(f.told(), [speakable(Value::Null, "Reply.")]);
        f.speak("Reply.");
        f.wait(Duration::ZERO, true);
        assert_eq!(f.told()[1..], [instructions("Direction.")]);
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
        f.speak("Checking.");
        f.hear("Also remember the filament order. Goodnight.");
        f.hub.model_turn(true, &mut f.trace, f.now);
        f.hub.release_sign_off(&identity().sign_off);
        f.speak(&crate::identity::identity().sign_off);
        f.hub.sleep();
        f.hub.ended(&f.trace, f.now);
        f.collect();
        let ended = f.frames("ended");
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0]["text"], "Also remember the filament order. Goodnight.");
        assert_eq!(ended[0]["context"], json!([{ "speaker": "user", "text": "Check the printer." }, { "speaker": "live", "text": crate::identity::identity().sign_off }]));
        assert_eq!(f.frames("delegate").len(), 1);
    }

    #[test]
    fn a_session_ending_with_nothing_said_since_the_last_delegation_sends_nothing() {
        let mut f = Fixture::new();
        f.hear("Check the printer.");
        f.delegate("printer");
        f.speak("Checking. ");
        f.hear("?");
        f.hub.model_turn(true, &mut f.trace, f.now);
        f.hub.release_sign_off(&identity().sign_off);
        f.speak(&crate::identity::identity().sign_off);
        f.hub.sleep();
        f.hub.ended(&f.trace, f.now);
        f.collect();
        assert!(f.frames("ended").is_empty());
        let mut silent = Fixture::new();
        silent.hub.ended(&silent.trace, silent.now);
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
        f.wait(Duration::from_secs(4), false);
        assert_eq!(f.frames("delegate").len(), 1);
    }

    #[test]
    fn a_request_ended_with_the_hand_off_phrase_goes_from_the_model_within_three_seconds_or_else_from_the_hub() {
        let mut f = Fixture::new();
        f.hear("Is the printer");
        f.delegate("item_printer");
        f.hear(" busy right now? Fly, Corvus.");
        f.wait(Duration::from_secs(1), false);
        f.delegate("item_complete");
        f.wait(Duration::from_millis(3100), false);
        assert_eq!(f.frames("delegate").len(), 2);
        f.hear("And the backup");
        f.delegate("item_backup");
        f.hear(" from last night. Fly, Corvus");
        f.wait(Duration::from_secs(1), false);
        f.speak("Okay.");
        f.wait(Duration::from_millis(1900), false);
        assert_eq!(f.frames("delegate").len(), 3);
        f.wait(Duration::from_millis(200), false);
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
        f.wait(settle() - Duration::from_millis(1), false);
        assert!(f.frames("delegate").is_empty());
        f.wait(Duration::from_millis(1), false);
        assert_eq!(f.frames("delegate"), [json!({ "id": "item_size", "text": "How big is it?", "context": [], "duration_ms": settle().as_millis() as u64 })]);
    }

    #[test]
    fn once_a_turns_lag_is_measured_an_ended_turn_goes_that_long_and_the_margin_after_its_speech_ended() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hear("How big is it?");
        f.delegate("item_size");
        f.hub.turn_ended(Some(f.now));
        f.wait(Duration::from_millis(800), false);
        f.hear(" Roughly?");
        f.wait(settle() - Duration::from_millis(1), false);
        assert!(f.frames("delegate").is_empty(), "before any measured turn the settle decides");
        f.wait(Duration::from_millis(1), false);
        assert_eq!(f.frames("delegate").len(), 1);
        f.ended(false);
        f.hear("Check on the backup");
        f.delegate("item_check");
        f.hub.turn_ended(Some(f.now));
        f.wait(Duration::from_millis(500), false);
        f.hear(" job.");
        f.wait(Duration::from_millis(800) + crate::turn::margin() - Duration::from_millis(500) - Duration::from_millis(1), false);
        assert_eq!(f.frames("delegate").len(), 1);
        f.wait(Duration::from_millis(1), false);
        assert_eq!(f.frames("delegate")[1]["text"], "Check on the backup job.", "well before the settle after the last word");
    }

    #[test]
    fn a_word_arriving_after_the_turn_ended_pushes_the_hand_off_back_by_the_settle() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hear("Check on the backup");
        f.ended(true);
        f.delegate("item_check");
        f.wait(settle() - Duration::from_millis(200), false);
        f.hear(" job.");
        f.wait(settle() - Duration::from_millis(1), false);
        assert!(f.frames("delegate").is_empty());
        f.wait(Duration::from_millis(1), false);
        assert_eq!(f.frames("delegate")[0]["text"], "Check on the backup job.");
    }

    #[test]
    fn speech_resuming_before_the_settle_keeps_one_request_under_lives_newest_id() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hear("Okay. So");
        f.delegate("item_so");
        f.ended(true);
        f.wait(settle() - Duration::from_millis(100), false);
        f.ended(false);
        f.hear(" I have an idea.");
        f.delegate("item_idea");
        f.wait(quiet() - Duration::from_millis(1), false);
        assert!(f.frames("delegate").is_empty());
        f.ended(true);
        f.wait(Duration::from_millis(1), false);
        let frames = f.frames("delegate");
        assert_eq!(frames.len(), 1);
        assert_eq!((frames[0]["id"].as_str(), frames[0]["text"].as_str()), (Some("item_idea"), Some("Okay. So I have an idea.")));
    }

    #[test]
    fn a_turn_the_judge_never_calls_ended_goes_after_the_quiet() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hear("Just need to figure out");
        f.delegate("item_figure");
        f.wait(quiet() - Duration::from_millis(1), false);
        assert!(f.frames("delegate").is_empty());
        f.wait(Duration::from_millis(1), false);
        assert_eq!(f.frames("delegate")[0]["text"], "Just need to figure out");
    }

    #[test]
    fn a_turn_the_model_ignores_is_held_like_its_own_hand_offs() {
        let mut f = Fixture::new();
        f.hear("Grow the trees.");
        f.delegate("item_trees");
        f.waits = false;
        f.hear(" When I pick it back up");
        f.wait(quiet() - Duration::from_millis(1), false);
        assert_eq!(f.frames("delegate").len(), 1);
        f.wait(Duration::from_millis(1), false);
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
        f.wait(Duration::from_millis(3100), false);
        assert_eq!(f.frames("delegate").len(), 0, "a greeting is the model's own");
        f.delegate("item_first");
        assert_eq!(f.frames("delegate").len(), 1);
        f.hear(" Also, is the printer");
        f.wait(Duration::from_secs(2), false);
        f.hear(" busy right now?");
        f.speak("Sure.");
        f.wait(Duration::from_millis(2900), false);
        assert_eq!(f.frames("delegate").len(), 1);
        f.wait(Duration::from_millis(200), false);
        let frames = f.frames("delegate");
        assert_eq!(frames.len(), 2);
        let printer = frames[1]["id"].as_str().unwrap().to_owned();
        assert!(printer.starts_with("turn_"));
        assert_eq!(frames[1]["text"], "Also, is the printer busy right now?");
        f.hear(" Hm.");
        f.hear("?");
        f.wait(Duration::from_millis(3100), false);
        assert_eq!(f.frames("delegate").len(), 2, "a stray sound and punctuation alone forward nothing");
        f.reply(reply(&printer, "printer", &["The printer is idle."]));
        assert_eq!(f.told(), [speakable(Value::Null, "The printer is idle.")]);
    }

    #[test]
    fn lives_late_delegation_of_speech_already_handed_off_joins_that_hand_off_instead_of_failing() {
        let mut f = Fixture::new();
        f.hear("Grow the trees.");
        f.delegate("item_trees");
        f.hear(" Also, is the printer busy?");
        f.wait(Duration::from_millis(3100), false);
        let frames = f.frames("delegate");
        assert_eq!(frames.len(), 2);
        let printer = frames[1]["id"].as_str().unwrap().to_owned();
        f.delegate("item_printer");
        assert_eq!(f.frames("delegate").len(), 2);
        assert!(f.told().is_empty(), "nothing failed");
        f.reply(reply(&printer, "printer", &["The printer is idle."]));
        assert_eq!(f.told(), [speakable(json!("item_printer"), "The printer is idle.")]);
    }

    /// The page's recorded delegated-reply sessions, replayed: each delegation reaches the hub as the words heard before it, and each first reply reaches Live as it arrives, mid-utterance, under the delegation's id.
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
            let mut played = false;
            for row in rows.iter().filter(|row| row["ch"] == session) {
                f.now = start + Duration::from_millis(row["at"].as_u64().unwrap());
                f.wait(Duration::ZERO, false);
                let event = &row["event"];
                match (row["dir"].as_str().unwrap(), event["type"].as_str().unwrap_or("")) {
                    ("in", "input_transcript.added") => f.hear(event["item"]["text"].as_str().unwrap()),
                    ("in", "output_transcript.added") => {
                        f.speak(event["item"]["text"].as_str().unwrap());
                        played |= matches!(f.hub.turn, Some(Turn::Speaking));
                    }
                    ("in", "delegation.created") => {
                        let id = format!("recorded_{session}_{}", delegations.len());
                        f.delegate(&id);
                        delegations.push(id);
                        recorded.push(event["item"]["id"].clone());
                    }
                    ("out", "delegation.context.append") => {
                        assert_eq!(event["delegation_item_id"], recorded[0], "session {session}");
                        let before = f.told().len();
                        f.reply(json!({ "id": delegations[0], "stamp": format!("reply-{session}"), "first": true, "commentary": [event["content"][0]["text"]], "instructions": [], "timing_ms": 1 }));
                        assert_eq!(f.told()[before..], [speakable(json!(delegations[0]), expected.as_str().unwrap())], "session {session}");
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
            assert!(played, "session {session}: the reply plays after the utterance");
            assert_eq!(f.hub.waiting.len(), delegate.len() - 1, "session {session}");
        }
    }
}
