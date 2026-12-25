use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::conversation::Trace;
use crate::identity::{closes, for_hub, identity, includes_phrase};
use crate::turn::{LAGS, MARGIN, QUIET, SETTLE};

/// How long the model has to delegate a request the hand-off phrase ended, before it is handed off without it.
const UNANSWERED: Duration = Duration::from_secs(3);
/// How long the front reply waits for its next speech.
const SPEECH_START: Duration = Duration::from_secs(20);
/// A call this long, or two windows of turns, is renewed once nothing was said for `RENEW_IDLE` and playback was quiet for `RENEW_QUIET`.
const RENEW_AUDIO_SECONDS: f64 = 600.0;
pub const RENEW_IDLE: Duration = Duration::from_secs(4);
pub const RENEW_QUIET: Duration = Duration::from_millis(1500);
/// The quiet after the sign-off that ends the session.
pub const SIGN_OFF_QUIET: Duration = Duration::from_secs(2);
const ASLEEP: &str = "Live is asleep";
const MAX_SAID: usize = 8192;

/// Where the hub's speech plays.
pub trait Player {
    /// In samples a second.
    const RATE: u32;
    fn play(&mut self, samples: &[f32]);
    /// How many samples given to `play` have not been played.
    fn queued(&self) -> usize;
    /// Drops what is queued; the answer is how much that was, so none plays between counting and dropping.
    fn stop(&mut self) -> usize;
}

#[derive(Debug, PartialEq)]
pub enum Command {
    Frame(&'static str, Value),
    /// A direction to Live.
    Tell(String),
    /// Telemetry.
    Record(&'static str, Value),
}

/// What the figure does as the hub's speech plays.
#[derive(Debug, PartialEq)]
pub enum Cue {
    Word { word: String, first: bool },
    End,
    Cut,
}

/// A reply frame, but for the display its host reads.
#[derive(Deserialize, Debug)]
pub struct Reply {
    pub id: String,
    pub stamp: String,
    pub commentary: Vec<String>,
    pub instructions: Vec<String>,
    pub timing_ms: Option<f64>,
}

/// A word of a phrase, and the second of the phrase it starts at.
#[derive(Deserialize)]
pub struct Word {
    pub word: String,
    pub at: f32,
}

/// How a reply's speech ended: whole, or why not.
type Status = Result<(), String>;

/// The status a `speech-end` frame carries.
pub fn status(said: &str) -> Status {
    if said == "complete" { Ok(()) } else { Err(said.to_owned()) }
}

struct Speech<D> {
    id: String,
    stamp: String,
    display: Option<D>,
    /// Each word still to play, and the sample of the reply it starts at.
    words: VecDeque<(usize, String)>,
    pending: Vec<f32>,
    submitted: usize,
    said: String,
    /// When its turn to play came.
    handed: Option<Duration>,
    deadline: Option<Duration>,
    /// Since when it has played all it was given.
    dry: Option<Duration>,
    status: Option<Status>,
}

impl<D> Speech<D> {
    fn new(id: String, stamp: String, display: Option<D>) -> Self {
        Self { id, stamp, display, words: VecDeque::new(), pending: Vec::new(), submitted: 0, said: String::new(), handed: None, deadline: None, dry: None, status: None }
    }

    fn heard(self, reason: Option<&str>) -> Command {
        let mut said = self.said.trim();
        if said.len() > MAX_SAID {
            said = &said[..(0..=MAX_SAID).rev().find(|&at| said.is_char_boundary(at)).unwrap_or(0)];
        }
        let mut receipt = json!({ "id": self.id, "stamp": self.stamp });
        match reason {
            _ if said.is_empty() => {
                receipt["heard"] = "dropped".into();
                receipt["reason"] = reason.unwrap_or(NO_SPEECH).into();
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

const NO_SPEECH: &str = "no speech";

/// One conversation's side of the hub: what is handed off and when, and the replies in the order they are spoken. `D` is what a host shows beside a reply.
pub struct Hub<P, D> {
    pub player: P,
    out: Vec<Command>,
    cues: Vec<Cue>,
    displays: VecDeque<D>,
    waiting: HashSet<String>,
    /// The newest hand-off sent to the hub.
    sent: Option<String>,
    replies: VecDeque<Speech<D>>,
    request_end: Option<Duration>,
    pending_standing: Option<Vec<String>>,
    standing: Vec<String>,
    connecting: bool,
    sleeping: bool,
    held: Option<Held>,
    heard_at: Option<Duration>,
    /// Whether the turn judge hears the speech so far as a finished turn, and when its speech ended.
    finished: bool,
    speech_end: Option<Duration>,
    /// How long after the speech ended Live's last word of each recent turn arrived, and the end the newest was measured from.
    lags: VecDeque<Duration>,
    measured: Option<Duration>,
    draft: String,
    /// The end of what the model itself said.
    said: String,
    name: String,
    turns: usize,
}

/// A hand-off waiting for the speech to finish its thought.
struct Held {
    id: String,
    since: Duration,
    delegated: bool,
}

fn has_word(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

/// Whether a call has gone on long enough to renew.
pub fn renewal_wanted(trace: &Trace, audio_seconds: f64) -> bool {
    trace.over_window() || audio_seconds >= RENEW_AUDIO_SECONDS
}

impl<P: Player, D> Hub<P, D> {
    /// A conversation whose call is not open yet; `name` is unlike any other conversation's.
    pub fn new(player: P, name: String) -> Self {
        Hub {
            player, name, out: Vec::new(), cues: Vec::new(), displays: VecDeque::new(), waiting: HashSet::new(), sent: None, replies: VecDeque::new(), request_end: None, pending_standing: None,
            standing: Vec::new(), connecting: true, sleeping: false, held: None, heard_at: None, finished: false, speech_end: None, lags: VecDeque::new(), measured: None, draft: String::new(), said: String::new(), turns: 0,
        }
    }

    pub fn drain(&mut self) -> Vec<Command> {
        std::mem::take(&mut self.out)
    }

    pub fn take_cues(&mut self) -> Vec<Cue> {
        std::mem::take(&mut self.cues)
    }

    /// The oldest display not yet taken.
    pub fn take_display(&mut self) -> Option<D> {
        self.displays.pop_front()
    }

    pub fn sleeping(&self) -> bool {
        self.sleeping
    }

    /// Whether a hand-off waits for its turn to end.
    pub fn holding(&self) -> bool {
        self.held.is_some()
    }

    /// Whether the hub owes a reply.
    pub fn owed(&self) -> bool {
        !self.waiting.is_empty()
    }

    fn turn_id(&mut self) -> String {
        self.turns += 1;
        format!("turn_{}_{}", self.name, self.turns)
    }

    pub fn delegated(&mut self, id: &str, trace: &mut Trace, now: Duration) {
        if trace.ends_request() {
            self.hand_off(id, trace, now);
        } else {
            self.hold(id.to_owned(), now, true);
        }
    }

    /// A hand-off waits for the turn to end; a later one joins one already held, under Live's newest id.
    fn hold(&mut self, id: String, now: Duration, delegated: bool) {
        let since = self.held.as_ref().map_or(now, |held| held.since);
        self.held = Some(Held { id, since, delegated });
    }

    /// Takes the newest word's lag behind the end of its speech: one arriving after the hand-off went, before the speech resumed, was still that turn's.
    fn measure(&mut self) {
        let Some((end, lag)) = self.speech_end.zip(self.heard_at).and_then(|(end, heard)| heard.checked_sub(end).map(|lag| (end, lag))).filter(|(_, lag)| !lag.is_zero()) else { return };
        match self.lags.back_mut() {
            Some(last) if self.measured == Some(end) => *last = lag,
            _ => {
                self.lags.push_back(lag);
                self.lags.drain(..self.lags.len().saturating_sub(LAGS));
            }
        }
        self.measured = Some(end);
    }

    /// The turn judge calls the speech so far unfinished.
    pub fn turn_open(&mut self) {
        (self.finished, self.speech_end) = (false, None);
    }

    /// The turn judge calls the speech so far a finished turn, which ended at `speech_end` if known.
    pub fn turn_ended(&mut self, speech_end: Option<Duration>) {
        (self.finished, self.speech_end) = (true, speech_end);
    }

    fn hand_off(&mut self, id: &str, trace: &mut Trace, now: Duration) {
        self.heard_at = None;
        self.held = None;
        self.draft.clear();
        self.request_end = None;
        if trace.pending(now).text.is_empty() {
            if let Some(sent) = &self.sent {
                return self.out.push(Command::Record("delegation-joined", json!({ "id": id, "joined": sent, "answered": !self.waiting.contains(sent) })));
            }
        }
        let delegation = trace.delegated(id, now);
        self.waiting.insert(id.to_owned());
        if delegation.text.is_empty() {
            return self.failed(id, "no transcript before the delegation", trace);
        }
        self.sent = Some(id.to_owned());
        self.out.push(Command::Frame("delegate", json!({ "id": id, "text": delegation.text, "context": delegation.context, "duration_ms": delegation.duration_ms })));
    }

    pub fn failed(&mut self, id: &str, message: &str, trace: &mut Trace) {
        if self.waiting.remove(id) {
            trace.failed(id, message);
            self.out.push(Command::Record("hub-request-failed", json!({ "id": id, "message": message })));
        }
    }

    pub fn heard(&mut self, delta: &str, trace: &mut Trace, now: Duration) {
        if has_word(delta) && self.replies.front().is_some_and(|reply| reply.submitted > 0) {
            self.interrupt(trace, "barge-in", now);
        }
        trace.heard(delta, now);
        if has_word(delta) {
            self.heard_at = Some(now);
            if self.held.is_none() && self.speech_end.is_some() && self.measured == self.speech_end {
                self.measure();
            }
        }
        // A request already held goes at once; otherwise the model has a while to delegate it under its own id.
        self.request_end = (trace.ends_request() && !self.sleeping).then_some(if self.held.is_some() { now } else { now + UNANSWERED });
        if self.sleeping {
            return;
        }
        self.send_draft(trace, now);
        if has_word(delta) {
            self.relay_turn(trace, now);
        }
    }

    /// Only the hand-off makes the words a request; a draft lets the server start the reads it will need.
    fn send_draft(&mut self, trace: &Trace, now: Duration) {
        let text = trace.pending(now).text;
        if text.is_empty() || text == self.draft {
            return;
        }
        self.out.push(Command::Frame("draft", json!({ "text": text })));
        self.draft = text;
    }

    /// Holds a turn for the hub that Live has not delegated, unless it is Live's own to answer.
    fn relay_turn(&mut self, trace: &Trace, now: Duration) {
        if self.held.is_some() && trace.ends_request() {
            return;
        }
        if trace.before_name_call().is_some_and(|request| !request.is_empty() || self.held.is_some() || self.owed()) {
            return;
        }
        // A closing arrives in pieces, so it is judged on everything said since the last hand-off; it drops a hand-off Live did not ask for.
        if closes(&trace.pending(now).text) {
            if self.held.as_ref().is_some_and(|held| !held.delegated) {
                self.held = None;
            }
        } else if self.held.is_none() && for_hub(trace.newest_turn(), self.owed().then_some(1)) {
            let id = self.turn_id();
            self.hold(id, now, false);
        }
    }

    /// The model finished a turn of its own, which answers a closing it did not sign off on.
    pub fn model_done(&mut self, trace: &mut Trace) {
        if self.held.is_none() && !self.sleeping && trace.spend_closing() {
            self.request_end = None;
        }
    }

    /// Takes what the model itself said; true once it signs off.
    pub fn model_said(&mut self, delta: &str) -> bool {
        self.said.push_str(delta);
        let sign_off = &identity().sign_off;
        let signed_off = !self.sleeping && includes_phrase(&self.said, sign_off);
        if let Some((cut, _)) = self.said.char_indices().find(|&(at, _)| self.said.len() - at <= 4 * sign_off.len()) {
            self.said.drain(..cut);
        }
        if signed_off {
            self.sleeping = true;
            self.held = None;
        }
        signed_off
    }

    /// The conversation is over.
    pub fn ended(&mut self, trace: &mut Trace, now: Duration) {
        self.interrupt(trace, "conversation ended", now);
        self.sleeping = true;
        self.held = None;
        self.request_end = None;
        self.waiting.clear();
    }

    /// Hands over the words heard since the last delegation as the conversation breaks off, in one `ended` frame, which no voice answers.
    pub fn leave(&mut self, trace: &Trace, now: Duration) {
        let unrelayed = trace.pending(now);
        if has_word(&unrelayed.text) {
            self.out.push(Command::Frame("ended", json!({ "text": unrelayed.text, "context": unrelayed.context, "duration_ms": unrelayed.duration_ms })));
        }
    }

    /// Takes a reply once, however often it is sent.
    pub fn reply(&mut self, reply: Reply, display: Option<D>, trace: &mut Trace) {
        let Reply { id, stamp, commentary, instructions, timing_ms } = reply;
        if self.replies.iter().any(|queued| queued.stamp == stamp) {
            return;
        }
        let mut ack = json!({ "id": id, "stamp": stamp });
        if !commentary.is_empty() || !instructions.is_empty() {
            self.waiting.remove(&id);
            trace.replied(&id, &commentary, timing_ms);
        }
        if !instructions.is_empty() {
            self.pending_standing = Some(instructions);
        }
        if !commentary.is_empty() && !self.sleeping {
            self.replies.push_back(Speech::new(id, stamp, display));
        } else {
            if !commentary.is_empty() {
                ack["unspoken"] = ASLEEP.into();
            }
            self.displays.extend(display);
        }
        self.out.push(Command::Frame("hub-ack", ack));
        self.apply_standing();
    }

    fn awaited(&mut self, id: &str, stamp: &str) -> Option<&mut Speech<D>> {
        self.replies.iter_mut().find(|reply| id == reply.id && stamp == reply.stamp && reply.status.is_none())
    }

    /// The next phrase of a reply's speech.
    pub fn speech(&mut self, id: &str, stamp: &str, words: Vec<Word>, samples: Vec<f32>, trace: &mut Trace, now: Duration) {
        let Some(reply) = self.awaited(id, stamp) else { return };
        let start = reply.submitted + reply.pending.len();
        reply.words.extend(words.into_iter().map(|Word { word, at }| (start + (at * P::RATE as f32).round() as usize, word)));
        reply.pending.extend(samples);
        reply.deadline = None;
        self.play(trace, now);
    }

    pub fn speech_ended(&mut self, id: &str, stamp: &str, status: Status, trace: &mut Trace, now: Duration) {
        let Some(reply) = self.awaited(id, stamp) else { return };
        reply.status = Some(status);
        reply.deadline = None;
        self.play(trace, now);
    }

    fn apply_standing(&mut self) {
        if self.connecting || self.sleeping || !self.replies.is_empty() {
            return;
        }
        if let Some(instructions) = self.pending_standing.take().filter(|next| *next != self.standing) {
            self.out.extend(instructions.iter().cloned().map(Command::Tell));
            self.standing = instructions;
        }
    }

    /// A call is being opened in place of the current one; replies wait for it.
    pub fn connect(&mut self) {
        self.connecting = true;
    }

    /// The call is open.
    pub fn opened(&mut self) {
        self.connecting = false;
    }

    /// Whether nothing is owed or under way that a new call would break into.
    pub fn renewable(&self) -> bool {
        !self.connecting && !self.sleeping && self.replies.is_empty() && self.waiting.is_empty() && self.held.is_none()
    }

    fn report(&mut self, reason: Option<&str>, now: Duration) {
        let reply = self.replies.pop_front().unwrap();
        if reason.is_some() {
            self.out.push(Command::Frame("speech-cancel", json!({ "stamp": reply.stamp })));
        }
        if let Some(handed) = reply.handed.filter(|_| reply.said.is_empty()) {
            self.out.push(Command::Record("hub-reply-unspoken", json!({ "id": reply.id, "after_ms": now.saturating_sub(handed).as_millis() as u64, "reason": reason.unwrap_or(NO_SPEECH) })));
        }
        self.out.push(reply.heard(reason));
    }

    /// Presents the words that have started to play; true once the reply played whole.
    fn progress(&mut self, trace: &mut Trace, stop: bool, now: Duration) -> bool {
        let Some(reply) = self.replies.front_mut() else { return false };
        let cursor = reply.submitted - if stop { self.player.stop() } else { self.player.queued() };
        let drained = reply.pending.is_empty() && cursor == reply.submitted;
        let done = drained && reply.status == Some(Ok(()));
        if drained && reply.submitted > 0 {
            reply.dry.get_or_insert(now);
        }
        while reply.words.front().is_some_and(|(start, _)| done || *start < cursor) {
            let (_, word) = reply.words.pop_front().unwrap();
            let first = reply.said.is_empty();
            if first {
                trace.hub_replied();
                self.displays.extend(reply.display.take());
                self.out.push(Command::Record("hub-reply-spoken", json!({ "id": reply.id, "after_ms": now.saturating_sub(reply.handed.unwrap_or(now)).as_millis() as u64 })));
            } else {
                reply.said.push(' ');
                trace.spoke(" ");
            }
            trace.spoke(&word);
            reply.said.push_str(&word);
            self.cues.push(Cue::Word { word, first });
        }
        done
    }

    pub fn interrupt(&mut self, trace: &mut Trace, reason: &str, now: Duration) {
        if self.progress(trace, true, now) {
            self.report(None, now);
        }
        while !self.replies.is_empty() {
            self.report(Some(reason), now);
        }
        self.cues.push(Cue::Cut);
        self.apply_standing();
    }

    fn play(&mut self, trace: &mut Trace, now: Duration) {
        if self.connecting {
            return;
        }
        while let Some(reply) = self.replies.front_mut() {
            // A reply arriving while the user speaks waits for the words to be handed off.
            let waits = reply.submitted == 0 && self.held.is_some() && !trace.pending(now).text.is_empty();
            if !waits {
                if reply.status.is_none() {
                    reply.deadline.get_or_insert(now + SPEECH_START);
                }
                if reply.handed.is_none() {
                    reply.handed = Some(now);
                    self.out.push(Command::Record("hub-reply-handed", json!({ "id": reply.id })));
                }
            }
            if reply.status.is_none() && reply.deadline.is_some_and(|at| now >= at) {
                reply.status = Some(Err("speech timeout".into()));
            } else if waits {
                return;
            }
            if !reply.pending.is_empty() && !matches!(reply.status, Some(Err(_))) {
                if let Some(since) = reply.dry.take().filter(|since| *since < now) {
                    self.out.push(Command::Record("speech-dry", json!({ "id": reply.id, "dry_ms": now.saturating_sub(since).as_millis() as u64 })));
                }
                self.player.play(&reply.pending);
                reply.submitted += reply.pending.len();
                reply.pending.clear();
            }
            let error = reply.status.clone().and_then(Result::err);
            if self.progress(trace, error.is_some(), now) {
                self.cues.push(Cue::End);
            } else if error.is_some() {
                self.cues.push(Cue::Cut);
                let unshown = self.replies.front_mut().unwrap().display.take();
                self.displays.extend(unshown);
            } else {
                return;
            }
            self.report(error.as_deref(), now);
        }
        self.apply_standing();
    }

    /// Does what has come due by `now`.
    pub fn step(&mut self, trace: &mut Trace, now: Duration) {
        self.dispatch(trace, now);
        self.play(trace, now);
    }

    /// When `step` next has something to do by itself.
    pub fn due(&self) -> Option<Duration> {
        [self.request_end, self.release().map(|(at, _)| at), self.replies.front().and_then(|reply| reply.deadline)].into_iter().flatten().min()
    }

    /// When the held hand-off goes, and whether by the measured lag. Live's last word of a turn arrives a steady time after the speech ends, measured on each turn: once the judge says where the speech ended, the hand-off goes that long plus `MARGIN` after it, but never later than `SETTLE` after the last word, which decides alone before any turn has been measured, without that end, or after a word later than the lag; a turn never called ended goes after `QUIET`.
    fn release(&self) -> Option<(Duration, bool)> {
        let held = self.held.as_ref()?;
        let heard = self.heard_at.unwrap_or(held.since);
        if !self.finished || self.heard_at.is_none() {
            return Some((heard + QUIET, false));
        }
        let settled = heard + SETTLE;
        let lagged = self.speech_end.zip(self.lags.iter().max()).map(|(end, lag)| end + *lag + MARGIN).filter(|at| (heard..settled).contains(at));
        Some((lagged.unwrap_or(settled), lagged.is_some()))
    }

    fn dispatch(&mut self, trace: &mut Trace, now: Duration) {
        if self.request_end.is_some_and(|at| now >= at) {
            let id = self.held.take().map_or_else(|| self.turn_id(), |held| held.id);
            self.hand_off(&id, trace, now);
        }
        let Some((_, lagged)) = self.release().filter(|(at, _)| now >= *at) else { return };
        let id = self.held.take().unwrap().id;
        self.measure();
        self.out.push(Command::Record("turn-hold-released", json!({ "id": id, "ended": self.finished, "lagged": lagged })));
        self.hand_off(&id, trace, now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::State;
    use crate::playback::PlaybackBuffer;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A window unlike the broker's, so nothing passes on a number of its own.
    const WINDOW: usize = 8;

    /// The overlay's output.
    const RATE: u32 = 48_000;
    const DELAY: usize = 7200;

    #[derive(Clone)]
    struct Output(Rc<RefCell<PlaybackBuffer>>);

    impl Player for Output {
        const RATE: u32 = RATE;
        fn play(&mut self, samples: &[f32]) {
            self.0.borrow_mut().push(samples);
        }
        fn queued(&self) -> usize {
            self.0.borrow().queued().len()
        }
        fn stop(&mut self) -> usize {
            let queued = self.queued();
            self.0.borrow_mut().clear();
            queued
        }
    }

    struct Fixture {
        hub: Hub<Output, Value>,
        trace: Trace,
        now: Duration,
        out: Vec<Command>,
        cues: Vec<Cue>,
        /// Whether a delegation lets the quiet that releases a held hand-off pass.
        waits: bool,
    }

    impl Fixture {
        fn new() -> Fixture {
            let mut trace = Trace::default();
            trace.opened(WINDOW, 0);
            let mut hub = Hub::new(Output(Rc::new(RefCell::new(PlaybackBuffer::new(RATE, DELAY)))), "test".into());
            hub.opened();
            Fixture { hub, trace, now: Duration::from_secs(1000), out: Vec::new(), cues: Vec::new(), waits: true }
        }
        fn collect(&mut self) {
            self.out.extend(self.hub.drain());
            self.cues.extend(self.hub.take_cues());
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
        fn sleep(&mut self) {
            assert!(self.hub.model_said(&identity().sign_off));
        }
        fn packet(&mut self, id: &str, stamp: &str, text: &str) {
            let words: Vec<_> = text.split_whitespace().enumerate().map(|(i, word)| Word { word: word.into(), at: i as f32 / 10.0 }).collect();
            let samples = vec![0.5; words.len() * RATE as usize / 10];
            self.hub.speech(id, stamp, words, samples, &mut self.trace, self.now);
        }
        fn finish(&mut self, id: &str, stamp: &str) {
            self.hub.speech_ended(id, stamp, Ok(()), &mut self.trace, self.now);
            self.wait(Duration::ZERO);
        }
        fn stream(&mut self, text: &str) {
            let reply = self.hub.replies.front().unwrap();
            let (id, stamp) = (reply.id.clone(), reply.stamp.clone());
            self.packet(&id, &stamp, text);
            self.finish(&id, &stamp);
        }
        fn pull(&mut self, count: usize) -> Vec<f32> {
            let mut samples = vec![0.0; count];
            self.hub.player.0.borrow_mut().pull(&mut samples);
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
        fn requests(&self) -> Vec<(String, State, String)> {
            self.trace.entries().filter_map(|entry| match entry {
                crate::conversation::Entry::Call(call) => Some((call.request.clone(), call.state.clone(), call.replies.join(" "))),
                _ => None,
            }).collect()
        }
        fn records(&self, name: &str) -> Vec<Value> {
            self.out.iter().filter_map(|out| match out {
                Command::Record(recorded, detail) if *recorded == name => Some(detail.clone()),
                _ => None,
            }).collect()
        }
        /// Live delegates; a fixture that waits lets the quiet that releases a held hand-off pass.
        fn delegate(&mut self, id: &str) {
            self.hub.delegated(id, &mut self.trace, self.now);
            self.collect();
            if self.waits && self.hub.holding() {
                self.wait(QUIET);
            }
        }
        fn reply(&mut self, value: Value) {
            let display = value.get("display").cloned();
            self.hub.reply(serde_json::from_value(value).unwrap(), display, &mut self.trace);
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
                Command::Tell(tell) => Some(tell.as_str()),
                _ => None,
            }).collect()
        }
    }

    #[test]
    fn a_closing_heard_in_pieces_stays_the_models_and_drops_the_hand_off_live_did_not_ask_for() {
        let mut f = Fixture::new();
        f.hear("That'll be");
        assert!(f.hub.holding(), "two words are a request until the closing arrives");
        f.hear(" all");
        assert!(f.hub.held.is_none());
        f.hear(" for now.");
        assert!(f.hub.held.is_none(), "the rest of a closing after the model began its sign-off");
        f.wait(QUIET);
        assert!(f.frames("delegate").is_empty(), "the hub's own hand-off of a closing is dropped");
    }

    #[test]
    fn a_goodbye_the_model_answers_without_signing_off_is_spent_so_a_two_word_request_after_it_goes_to_the_hub() {
        let mut f = Fixture::new();
        f.hear("Okay, goodbye.");
        f.hub.model_done(&mut f.trace);
        f.hear("Check printer.");
        f.wait(QUIET);
        let sent: Vec<Value> = f.frames("delegate").into_iter().map(|delegate| delegate["text"].clone()).collect();
        assert_eq!(sent, [json!("Check printer.")]);
    }

    #[test]
    fn a_goodbye_live_delegated_still_goes_after_the_model_answers_it() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hear("Okay, goodbye.");
        f.delegate("item_bye");
        f.hub.model_done(&mut f.trace);
        f.wait(QUIET);
        assert_eq!(f.frames("delegate")[0]["text"], "Okay, goodbye.");
    }

    #[test]
    fn a_request_the_hub_fails_is_logged_as_failed() {
        let mut f = Fixture::new();
        f.hear("Check the printer.");
        f.delegate("printer");
        f.hub.failed("printer", "gone", &mut f.trace);
        assert_eq!(f.requests()[0].1, State::Failed("gone".into()));
    }

    #[test]
    fn a_delegation_after_the_hubs_own_hand_off_was_answered_joins_it_and_tells_no_failure() {
        let mut f = Fixture::new();
        f.hear("Is the printer busy?");
        f.wait(QUIET);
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
        f.wait(QUIET);
        assert_eq!(f.frames("delegate")[0]["text"], "Where did job five end up?");
    }

    fn reply(id: &str, stamp: &str, commentary: &[&str]) -> Value {
        json!({ "id": id, "stamp": stamp, "first": false, "commentary": commentary, "instructions": [], "timing_ms": 5 })
    }

    #[test]
    fn a_delegation_sends_the_words_and_context_and_each_reply_is_acknowledged() {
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
        assert!(!f.hub.renewable(), "a reply is owed");
        assert!(f.told().is_empty());
        f.reply(reply("item_exact", "mix", &["Two jobs need attention.", "Both are on the display."]));
        f.wait(Duration::ZERO);
        f.reply(reply("share_1", "share_1", &["The link is the release notes."]));
        assert!(f.told().is_empty());
        assert_eq!(f.frames("hub-ack"), [json!({ "id": "item_exact", "stamp": "mix" }), json!({ "id": "share_1", "stamp": "share_1" })]);
        assert_eq!(f.requests(), [
            ("Hello there.".into(), State::Waiting, String::new()),
            ("What's in the build queue right now?".into(), State::Replied, "Two jobs need attention. Both are on the display.".into()),
            (String::new(), State::Replied, "The link is the release notes.".into()),
        ]);
    }

    #[test]
    fn a_display_beside_speech_shows_with_its_first_word_and_one_alone_at_once() {
        let mut f = Fixture::new();
        f.hear("How many jobs are queued?");
        f.delegate("slow");
        f.reply(json!({ "id": "slow", "stamp": "push_1", "commentary": [], "instructions": [], "display": "chart" }));
        f.reply(json!({ "id": "slow", "stamp": "push_2", "commentary": [], "instructions": [], "display": "picture" }));
        assert!(f.told().is_empty());
        assert!(f.hub.waiting.contains("slow"));
        assert_eq!([f.hub.take_display(), f.hub.take_display(), f.hub.take_display()], [Some("chart".into()), Some("picture".into()), None]);
        f.reply(json!({ "id": "slow", "stamp": "reply_1", "commentary": ["Four jobs are queued."], "instructions": [], "display": "link" }));
        assert!(f.told().is_empty());
        assert!(!f.hub.owed());
        assert_eq!(f.hub.take_display(), None, "a spoken reply's display waits for its speech");
        f.play("Four jobs are queued.");
        assert_eq!(f.hub.take_display(), Some("link".into()));
        assert!(f.frames("hub-ack").iter().all(|ack| ack.get("unspoken").is_none()));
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
            if f.hub.renewable() && renewal_wanted(&f.trace, 0.0) {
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
        f.sleep();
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
        f.sleep();
        f.hub.leave(&f.trace, f.now);
        f.hub.ended(&mut f.trace, f.now);
        f.collect();
        let ended = f.frames("ended");
        assert_eq!(ended.len(), 1);
        assert!(!f.hub.owed());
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
        f.sleep();
        f.hub.leave(&f.trace, f.now);
        f.hub.ended(&mut f.trace, f.now);
        f.collect();
        assert!(f.frames("ended").is_empty());
        let mut silent = Fixture::new();
        silent.hub.leave(&silent.trace, silent.now);
        silent.hub.ended(&mut silent.trace, silent.now);
        silent.collect();
        assert!(silent.frames("ended").is_empty());
    }

    #[test]
    fn after_the_sign_off_an_ignored_turn_is_not_forwarded() {
        let mut f = Fixture::new();
        f.hear("Check the printer.");
        f.delegate("printer");
        f.sleep();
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
        f.wait(SETTLE - Duration::from_millis(1));
        assert!(f.frames("delegate").is_empty());
        f.wait(Duration::from_millis(1));
        assert_eq!(f.frames("delegate"), [json!({ "id": "item_size", "text": "How big is it?", "context": [], "duration_ms": SETTLE.as_millis() as u64 })]);
    }

    #[test]
    fn once_a_turns_lag_is_measured_an_ended_turn_goes_that_long_and_the_margin_after_its_speech_ended() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hear("How big is it?");
        f.delegate("item_size");
        f.hub.turn_ended(Some(f.now));
        f.wait(Duration::from_millis(800));
        f.hear(" Roughly?");
        f.wait(SETTLE - Duration::from_millis(1));
        assert!(f.frames("delegate").is_empty(), "before any measured turn the settle decides");
        f.wait(Duration::from_millis(1));
        assert_eq!(f.frames("delegate").len(), 1);
        f.ended(false);
        f.hear("Check on the backup");
        f.delegate("item_check");
        f.hub.turn_ended(Some(f.now));
        f.wait(Duration::from_millis(500));
        f.hear(" job.");
        f.wait(Duration::from_millis(800) + MARGIN - Duration::from_millis(500) - Duration::from_millis(1));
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
        f.wait(SETTLE - Duration::from_millis(200));
        f.hear(" job.");
        f.wait(SETTLE - Duration::from_millis(1));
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
        f.wait(SETTLE - Duration::from_millis(100));
        f.ended(false);
        f.hear(" I have an idea.");
        f.delegate("item_idea");
        f.wait(QUIET - Duration::from_millis(1));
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
        f.wait(QUIET - Duration::from_millis(1));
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
        f.wait(QUIET - Duration::from_millis(1));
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
    fn the_recorded_delegated_reply_sessions_replay() {
        let capture: Value = serde_json::from_str(include_str!("../../../test/fixtures/delegated-reply-capture.json")).unwrap();
        let replies = capture["replies"].as_array().unwrap();
        let rows = capture["capture"]["rt"].as_array().unwrap();
        for (session, expected) in replies.iter().enumerate() {
            let start = Duration::from_secs(1000);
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
                        assert_eq!(f.hub.player.queued(), 0);
                    }
                    _ => {}
                }
            }
            assert_eq!(delegations.len(), 1, "session {session}");
            let delegate = f.frames("delegate");
            assert_eq!(delegate[0]["id"], delegations[0].as_str());
            assert!(delegate[1..].iter().all(|frame| frame["id"].as_str().unwrap().starts_with("turn_")), "session {session}: what the user said after the delegation goes unasked");
            let heard: String = rows.iter().filter(|row| row["ch"] == session && row["event"]["type"] == "input_transcript.added" && row["at"].as_u64() < rows.iter().find(|row| row["ch"] == session && row["event"]["type"] == "delegation.created").unwrap()["at"].as_u64()).map(|row| row["event"]["item"]["text"].as_str().unwrap()).collect();
            assert_eq!(delegate[0]["text"], heard.trim(), "session {session}");
            assert_eq!(f.frames("hub-ack").len(), 1, "session {session}");
            f.wait(QUIET);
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
            f.wait(QUIET);
            f.hear("And the backup");
            f.reply(reply("printer", "first", &["The printer is idle."]));
            f.stream("The printer is idle.");
            assert_eq!(f.pull(9600), vec![0.0; 9600]);
            assert!(f.cues.is_empty());
            f.hear(if source == "explicit" { " from yesterday? Fly, Corvus." } else { " from yesterday?" });
            if source == "model" { f.delegate("backup"); }
            f.ended(true);
            f.wait(SETTLE);
            let requests = f.frames("delegate");
            assert_eq!(requests.len(), 2, "{source}");
            assert_eq!(requests[1]["text"], "And the backup from yesterday?");
            let id = requests[1]["id"].as_str().unwrap();
            assert!(f.hub.waiting.contains(id));
            assert_eq!(f.pull(960), vec![0.5; 960]);
            f.drain();
            f.reply(reply(id, "second", &["It finished."]));
            f.play("It finished.");
            assert!(f.told().is_empty());
            assert_eq!(f.frames("hub-ack").iter().filter(|ack| ack["unspoken"].is_null()).count(), 2);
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
        f.packet("b", "next", "Still checking.");
        f.finish("b", "next");
        f.pull(4800);
        assert_eq!(f.cues, [Cue::Word { word: "The".into(), first: true }]);
        assert!(f.hub.player.0.borrow_mut().pause(1.0));
        assert_eq!(f.pull(960), vec![0.0; 960]);
        f.hear("?");
        assert!(f.frames("hub-heard").is_empty());
        f.hear("Wait.");
        assert_eq!(f.frames("speech-cancel"), [json!({"stamp":"first"}), json!({"stamp":"next"})]);
        assert_eq!(f.frames("hub-heard"), [
            json!({"id":"a","stamp":"first","heard":"cut","said":"The","reason":"barge-in"}),
            json!({"id":"b","stamp":"next","heard":"dropped","reason":"barge-in"}),
        ]);
        f.packet("a", "first", "The printer is idle.");
        f.finish("a", "first");
        assert_eq!(f.pull(9600), vec![0.0; 9600]);
        assert!(f.hub.take_display().is_none());
        assert_eq!(f.frames("hub-heard").len(), 2);
    }

    #[test]
    fn renewal_and_playback_gaps_keep_ordered_parts_and_standing_instructions_together() {
        let mut f = Fixture::new();
        f.hub.connect();
        f.reply(json!({"id":"a","stamp":"a","commentary":["The printer is idle.", "The backup finished yesterday."],"instructions":["Hum."]}));
        f.packet("a", "a", "The printer is idle.");
        f.drain();
        assert!(f.cues.is_empty());
        f.hub.opened();
        f.wait(Duration::ZERO);
        f.drain();
        assert!(f.frames("hub-heard").is_empty());
        assert!(!f.hub.renewable());
        assert!(f.told().is_empty());
        f.packet("a", "a", "The backup finished yesterday.");
        f.finish("a", "a");
        assert_eq!(f.cues.len(), 4, "the next phrase's words wait for its speech");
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
        f.packet("a", "a", "It finished.");
        f.hear("Wait.");
        assert_eq!(f.frames("speech-cancel"), [json!({"stamp":"a"})]);
        assert_eq!(f.frames("hub-heard")[0]["heard"], "dropped");
        assert_eq!(f.pull(9600), vec![0.0; 9600]);
    }

    #[test]
    fn wrong_identity_unreadable_and_missing_speech_cannot_block_a_successor() {
        let mut f = Fixture::new();
        f.reply(json!({ "id": "a", "stamp": "a", "commentary": ["It finished."], "instructions": [], "display": "chart" }));
        f.packet("other", "a", "It finished.");
        f.packet("a", "other", "It finished.");
        f.wait(Duration::ZERO);
        f.wait(SPEECH_START);
        assert_eq!(f.frames("hub-heard")[0]["reason"], "speech timeout");
        assert_eq!(f.hub.take_display(), Some("chart".into()), "a reply that cannot be spoken still shows");
        f.reply(reply("a", "bad", &["It finished."]));
        f.hub.speech_ended("a", "bad", Err("unreadable speech".into()), &mut f.trace, f.now);
        f.collect();
        assert_eq!(f.frames("hub-heard").last().unwrap()["reason"], "unreadable speech");
        assert!(f.cues.iter().all(|cue| *cue == Cue::Cut));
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
            assert_eq!(f.hub.holding(), duplicate);
            f.drain();
            f.wait(QUIET);
            assert_eq!(f.frames("delegate").len(), if duplicate { 1 } else { 2 });
            assert_eq!(f.frames("hub-heard"), [json!({"id":"printer", "stamp":"first", "heard":"spoken", "said":"The printer is idle."})]);
        }
    }

    #[test]
    fn the_quiet_counts_from_the_last_word_heard_before_the_hand_off_came_due() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hear("Hi.");
        f.wait(QUIET - Duration::from_millis(1));
        f.delegate("item_late");
        assert!(f.frames("delegate").is_empty());
        f.wait(Duration::from_millis(1));
        assert_eq!(f.frames("delegate").len(), 1);
    }

    #[test]
    fn a_word_later_than_the_measured_lag_waits_for_the_settle_and_one_after_the_hand_off_lengthens_that_lag() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        let ms = Duration::from_millis;
        f.hub.lags = [ms(800), ms(500)].into();
        f.hear("Check on");
        f.delegate("item_third");
        let end = f.now;
        f.wait(ms(800) + MARGIN + ms(50));
        f.hear(" the backup");
        f.wait(ms(50));
        f.hub.turn_ended(Some(end));
        f.wait(SETTLE - ms(51));
        assert!(f.frames("delegate").is_empty());
        f.wait(ms(1));
        assert_eq!(f.records("turn-hold-released"), [json!({ "id": "item_third", "ended": true, "lagged": false })]);
        f.wait(ms(100));
        f.hear("job.");
        assert_eq!(f.hub.lags, [ms(800), ms(500), f.now - end]);
    }

    #[test]
    fn a_long_measured_lag_never_waits_past_the_settle_and_only_the_recent_lags_are_kept() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hub.lags = vec![SETTLE * 3; LAGS].into();
        f.hear("Check on the backup");
        f.delegate("item_outlier");
        f.hub.turn_ended(Some(f.now - Duration::from_millis(10)));
        f.wait(SETTLE - Duration::from_millis(1));
        assert!(f.frames("delegate").is_empty());
        f.wait(Duration::from_millis(1));
        assert_eq!(f.frames("delegate").len(), 1);
        assert_eq!((f.hub.lags.len(), f.hub.lags.back()), (LAGS, Some(&Duration::from_millis(10))));
    }

    #[test]
    fn a_delegation_without_words_cannot_inherit_the_preceding_turns_deadline() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hub.lags = [Duration::from_millis(900)].into();
        f.hear("Check on the backup");
        f.delegate("first");
        f.hub.turn_ended(Some(f.now));
        f.wait(SETTLE);
        assert_eq!(f.frames("delegate").len(), 1);
        f.delegate("second");
        let due = f.now + QUIET;
        assert_eq!(f.hub.due(), Some(due));
        f.wait(QUIET / 2);
        f.delegate("third");
        assert_eq!(f.hub.due(), Some(due), "a later delegation joins the wait");
        f.wait(QUIET / 2);
        assert_eq!(f.frames("delegate").len(), 1);
        assert_eq!(f.records("delegation-joined"), [json!({ "id": "third", "joined": "first", "answered": false })]);
    }

    #[test]
    fn a_reply_whose_speech_never_comes_times_out_while_the_user_speaks() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.reply(reply("a", "a", &["It is idle."]));
        f.wait(Duration::ZERO);
        f.wait(SPEECH_START - Duration::from_secs(1));
        f.hear("And the backup?");
        f.delegate("backup");
        f.wait(Duration::from_secs(1));
        assert_eq!(f.frames("hub-heard")[0]["reason"], "speech timeout");
        assert!(f.hub.holding() && f.hub.due() > Some(f.now));
    }

    #[test]
    fn a_reply_that_arrived_whole_leaves_nothing_due_however_long_it_plays() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.reply(reply("a", "a", &["It is idle."]));
        f.wait(Duration::ZERO);
        f.packet("a", "a", "It is idle.");
        f.finish("a", "a");
        assert_eq!(f.hub.due(), None);
    }

    #[test]
    fn a_reply_already_playing_plays_on_while_a_late_delegation_is_held() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hear("Hi.");
        f.reply(reply("a", "a", &["It is idle."]));
        f.packet("a", "a", "It is");
        f.drain();
        f.delegate("late");
        f.packet("a", "a", "idle.");
        assert!(f.hub.holding() && f.hub.player.queued() > 0);
    }

    #[test]
    fn a_receipt_carries_a_bounded_length_of_what_was_said() {
        let mut f = Fixture::new();
        f.reply(reply("a", "a", &["Long."]));
        f.packet("a", "a", &"x".repeat(MAX_SAID + 1));
        f.finish("a", "a");
        f.drain();
        assert_eq!(f.frames("hub-heard")[0]["said"], "x".repeat(MAX_SAID));
    }

    #[test]
    fn stepping_only_when_due_hands_off_and_times_out_as_stepping_always_does() {
        let mut f = Fixture { waits: false, ..Fixture::new() };
        f.hear("Is the printer busy?");
        f.delegate("printer");
        for _ in 0..2 {
            f.now = f.hub.due().unwrap();
            f.wait(Duration::ZERO);
            if f.frames("hub-heard").is_empty() {
                assert_eq!(f.frames("delegate").len(), 1);
                f.reply(reply("printer", "first", &["It is idle."]));
                f.wait(Duration::ZERO);
            }
        }
        assert_eq!(f.frames("hub-heard")[0]["reason"], "speech timeout");
        assert_eq!(f.hub.due(), None);
    }

    #[test]
    fn a_reply_is_recorded_from_its_turn_to_play_to_its_first_word_or_to_why_it_was_never_heard() {
        let mut f = Fixture::new();
        let second = Duration::from_secs(1);
        f.reply(reply("a", "a", &["The printer is idle."]));
        f.reply(reply("b", "b", &["So is the deck."]));
        f.wait(Duration::ZERO);
        f.wait(second);
        f.packet("a", "a", "The printer");
        f.drain();
        f.wait(second);
        f.packet("a", "a", "is idle.");
        f.finish("a", "a");
        f.drain();
        f.wait(second);
        f.hear("Wait.");
        assert_eq!(f.records("hub-reply-handed"), [json!({ "id": "a" }), json!({ "id": "b" })]);
        assert_eq!(f.records("hub-reply-spoken"), [json!({ "id": "a", "after_ms": 1000 })]);
        assert_eq!(f.records("speech-dry"), [json!({ "id": "a", "dry_ms": 1000 })]);
        assert!(f.records("hub-reply-unspoken").is_empty(), "nothing of it was submitted, so the words were no interruption");
        f.wait(SPEECH_START);
        assert_eq!(f.records("hub-reply-unspoken"), [json!({ "id": "b", "after_ms": 21000, "reason": "speech timeout" })]);
    }

    #[test]
    fn the_sign_off_is_heard_in_pieces_and_once() {
        let mut f = Fixture::new();
        let (first, rest) = identity().sign_off.split_at(identity().sign_off.len() - 3);
        assert!(!f.hub.model_said("Goodnight then. "));
        assert!(!f.hub.model_said(first));
        assert!(f.hub.model_said(rest));
        assert!(f.hub.sleeping());
        assert!(!f.hub.model_said(" Bye."));
    }
}
