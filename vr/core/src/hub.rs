use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::conversation::Trace;
use crate::identity::{is_talk, said, Said};

/// How long the front reply waits for its next speech.
const SPEECH_START: Duration = Duration::from_secs(20);
/// The quiet after the sign-off that ends the session.
pub const SIGN_OFF_QUIET: Duration = Duration::from_secs(2);
const ASLEEP: &str = "the conversation is over";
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
    replies: VecDeque<Speech<D>>,
    sleeping: bool,
    /// Whether the words of a turn begun are still to come; a reply not begun waits for them.
    pub unheard: bool,
    /// Whether the user's turn is still open.
    pub talking: bool,
    name: String,
    turns: usize,
}

fn has_word(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

impl<P: Player, D> Hub<P, D> {
    /// `name` is unlike any other conversation's.
    pub fn new(player: P, name: String) -> Self {
        Hub { player, name, out: Vec::new(), cues: Vec::new(), displays: VecDeque::new(), waiting: HashSet::new(), replies: VecDeque::new(), sleeping: false, unheard: false, talking: false, turns: 0 }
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

    /// Whether the hub owes a reply.
    pub fn owed(&self) -> bool {
        !self.waiting.is_empty()
    }

    pub fn failed(&mut self, id: &str, message: &str, trace: &mut Trace) {
        if self.waiting.remove(id) {
            trace.failed(id, message);
            self.out.push(Command::Record("hub-request-failed", json!({ "id": id, "message": message })));
        }
    }

    /// The user began a turn.
    pub fn speaking(&mut self) {
        self.unheard = true;
        self.talking = true;
    }

    /// The user's turn sounded finished.
    pub fn spoken(&mut self) {
        self.talking = false;
    }

    /// The words so far of a turn the user has not finished.
    pub fn hearing(&mut self, text: &str, trace: &mut Trace, now: Duration) {
        if is_talk(text) && self.replies.front().is_some_and(|reply| reply.submitted > 0) {
            self.interrupt(trace, "barge-in", now);
        }
    }

    /// The connection that carried the user's turns closed, and no words of theirs will come.
    pub fn cut_off(&mut self, trace: &mut Trace, now: Duration) {
        self.interrupt(trace, "connection closed", now);
        (self.unheard, self.talking) = (false, false);
    }

    /// What the user said in a turn now finished: a closing ends the conversation, and a request goes to the hub.
    pub fn heard(&mut self, text: &str, trace: &mut Trace, now: Duration) {
        // The words may be of the turn before one begun since.
        self.unheard = self.talking;
        if !has_word(text) {
            return;
        }
        self.hearing(text, trace, now);
        trace.heard(text);
        if self.sleeping {
            return;
        }
        match said(&trace.pending()) {
            Said::Closing => self.sleeping = true,
            Said::Request => self.hand_off(trace),
            Said::Courtesy if trace.asked() => self.hand_off(trace),
            // Left pending, it would answer whatever the hub asks next.
            Said::Courtesy => trace.clear_pending(),
            Said::Nothing => {}
        }
    }

    fn hand_off(&mut self, trace: &mut Trace) {
        self.turns += 1;
        let id = format!("turn_{}_{}", self.name, self.turns);
        let delegation = trace.delegated(&id);
        self.out.push(Command::Frame("delegate", json!({ "id": id, "text": delegation.text, "context": delegation.context })));
        self.waiting.insert(id);
    }

    /// The conversation is over.
    pub fn ended(&mut self, trace: &mut Trace, now: Duration) {
        self.interrupt(trace, "conversation ended", now);
        self.sleeping = true;
        (self.unheard, self.talking) = (false, false);
        self.waiting.clear();
    }

    /// Takes a reply once, however often it is sent.
    pub fn reply(&mut self, reply: Reply, display: Option<D>, trace: &mut Trace) {
        let Reply { id, stamp, commentary, timing_ms } = reply;
        if self.replies.iter().any(|queued| queued.stamp == stamp) {
            return;
        }
        let mut ack = json!({ "id": id, "stamp": stamp });
        if !commentary.is_empty() {
            self.waiting.remove(&id);
            trace.replied(&id, &commentary, timing_ms);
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
    }

    fn play(&mut self, trace: &mut Trace, now: Duration) {
        while let Some(reply) = self.replies.front_mut() {
            // A reply arriving while the user speaks waits for the turn to finish.
            let waits = reply.submitted == 0 && self.unheard;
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
    }

    /// Does what has come due by `now`.
    pub fn step(&mut self, trace: &mut Trace, now: Duration) {
        self.play(trace, now);
    }

    /// When `step` next has something to do by itself.
    pub fn due(&self) -> Option<Duration> {
        self.replies.front().and_then(|reply| reply.deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::State;
    use crate::playback::{Playback, RATE};
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A window unlike the server's, so nothing passes on a number of its own.
    const WINDOW: usize = 8;

    #[derive(Clone)]
    struct Output(Rc<RefCell<Playback>>);

    impl Player for Output {
        const RATE: u32 = RATE;
        fn play(&mut self, samples: &[f32]) {
            self.0.borrow_mut().push(samples);
        }
        fn queued(&self) -> usize {
            self.0.borrow().queued()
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
    }

    impl Fixture {
        fn new() -> Fixture {
            let hub = Hub::new(Output(Rc::new(RefCell::new(Playback::default()))), "test".into());
            let mut trace = Trace::default();
            trace.window = WINDOW;
            Fixture { hub, trace, now: Duration::from_secs(1000), out: Vec::new(), cues: Vec::new() }
        }
        fn collect(&mut self) {
            self.out.extend(self.hub.drain());
            self.cues.extend(self.hub.take_cues());
        }
        fn hear(&mut self, text: &str) {
            self.hub.heard(text, &mut self.trace, self.now);
            self.wait(Duration::ZERO);
        }
        fn hearing(&mut self, text: &str) {
            self.hub.hearing(text, &mut self.trace, self.now);
            self.wait(Duration::ZERO);
        }
        /// Asks the hub, and the id it was asked under.
        fn ask(&mut self, text: &str) -> String {
            self.hear(text);
            let asked = self.frames("delegate").pop().unwrap();
            assert_eq!(asked["text"], text);
            asked["id"].as_str().unwrap().to_owned()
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
    }

    fn reply(id: &str, stamp: &str, commentary: &[&str]) -> Value {
        json!({ "id": id, "stamp": stamp, "commentary": commentary, "timing_ms": 5 })
    }

    #[test]
    fn each_request_goes_with_its_context_and_each_reply_is_acknowledged() {
        let mut f = Fixture::new();
        let hello = f.ask("Hello there.");
        let exact = f.ask("What's in the build queue right now?");
        assert_ne!(hello, exact);
        assert_eq!(f.frames("delegate").iter().map(|frame| frame["context"].clone()).collect::<Vec<_>>(), [json!([]), json!([{ "speaker": "user", "text": "Hello there." }])]);
        f.reply(reply(&exact, "mix", &["Two jobs need attention.", "Both are on the display."]));
        assert!(f.hub.owed());
        f.reply(reply("share_1", "share_1", &["The link is the release notes."]));
        assert_eq!(f.frames("hub-ack"), [json!({ "id": exact, "stamp": "mix" }), json!({ "id": "share_1", "stamp": "share_1" })]);
        assert_eq!(f.requests(), [
            ("Hello there.".into(), State::Waiting, String::new()),
            ("What's in the build queue right now?".into(), State::Replied, "Two jobs need attention. Both are on the display.".into()),
            (String::new(), State::Replied, "The link is the release notes.".into()),
        ]);
    }

    #[test]
    fn a_stray_sound_waits_for_the_request_and_a_courtesy_is_one_only_to_a_question() {
        let mut f = Fixture::new();
        for text in ["", "?", "Um.", "Fly, Corvus."] {
            f.hear(text);
        }
        assert!(f.frames("delegate").is_empty());
        f.hear("check the printer.");
        assert_eq!(f.frames("delegate")[0]["text"], "Um.\ncheck the printer.");
        f.reply(reply("a", "a", &["It is idle. Shall I start it?"]));
        f.play("It is idle. Shall I start it?");
        f.ask("Okay.");
        f.reply(reply("b", "b", &["Started."]));
        f.play("Started.");
        f.hear("Thanks.");
        assert_eq!(f.frames("delegate").len(), 2);
        let push = reply("push", "push", &["The deck woke. Shall I update it?"]);
        f.reply(push);
        f.play("The deck woke. Shall I update it?");
        f.hear("Um.");
        assert_eq!(f.frames("delegate").len(), 2, "thanks for an earlier reply answers no later question");
    }

    #[test]
    fn a_closing_ends_the_conversation_and_a_late_reply_goes_unspoken() {
        let mut f = Fixture::new();
        let printer = f.ask("Check the printer.");
        f.hear("Thanks.");
        assert!(!f.hub.sleeping());
        f.hear("Goodnight.");
        assert!(f.hub.sleeping());
        f.reply(reply(&printer, "late", &["Too late."]));
        assert_eq!(f.frames("hub-ack"), [json!({ "id": printer, "stamp": "late", "unspoken": ASLEEP })]);
        f.hear("And the backup?");
        assert_eq!(f.frames("delegate").len(), 1);
    }

    #[test]
    fn a_request_the_hub_fails_is_logged_as_failed() {
        let mut f = Fixture::new();
        let printer = f.ask("Check the printer.");
        f.hub.failed(&printer, "gone", &mut f.trace);
        assert_eq!(f.requests()[0].1, State::Failed("gone".into()));
        assert!(!f.hub.owed());
    }

    #[test]
    fn a_reply_waits_for_the_words_of_a_turn_under_way_and_for_no_sound_without_any() {
        let mut f = Fixture::new();
        f.ask("Check the printer.");
        f.reply(reply("printer", "first", &["The printer is idle."]));
        f.hub.speaking();
        f.stream("The printer is idle.");
        assert_eq!(f.pull(9600), vec![0.0; 9600]);
        f.wait(SPEECH_START * 2);
        assert!(f.frames("hub-heard").is_empty(), "nor does it time out");
        f.hear("");
        assert_eq!(f.pull(9600), vec![0.0; 9600], "the words of the turn before end no wait");
        f.hearing("And the");
        f.hub.spoken();
        f.ask("And the backup?");
        assert_eq!(f.pull(960), vec![0.5; 960], "the finished turn cuts nothing it held up");
        f.hub.speaking();
        f.hub.spoken();
        f.hearing("Mm");
        f.hear("Mm.");
        assert_eq!(f.pull(960), vec![0.5; 960]);
        f.hearing("Wait");
        assert_eq!(f.pull(960), vec![0.0; 960]);
        f.reply(reply("c", "c", &["It is off."]));
        f.stream("It is off.");
        f.pull(960);
        f.hearing("Quiet, Corvus");
        assert_eq!(f.pull(960), vec![0.0; 960], "the name alone cuts a reply too");
        f.reply(reply("b", "b", &["It finished."]));
        f.hub.speaking();
        f.hub.spoken();
        f.hear("");
        f.play("It finished.");
        assert_eq!(f.frames("hub-heard").last().unwrap()["heard"], "spoken", "a turn that came to nothing holds nothing up");
    }

    #[test]
    fn a_display_beside_speech_shows_with_its_first_word_and_one_alone_at_once() {
        let mut f = Fixture::new();
        let slow = f.ask("How many jobs are queued?");
        f.reply(json!({ "id": slow, "stamp": "push_1", "commentary": [], "display": "chart" }));
        f.reply(json!({ "id": slow, "stamp": "push_2", "commentary": [], "display": "picture" }));
        assert!(f.hub.waiting.contains(&slow));
        assert_eq!([f.hub.take_display(), f.hub.take_display(), f.hub.take_display()], [Some("chart".into()), Some("picture".into()), None]);
        f.reply(json!({ "id": slow, "stamp": "reply_1", "commentary": ["Four jobs are queued."], "display": "link" }));
        assert!(!f.hub.owed());
        assert_eq!(f.hub.take_display(), None, "a spoken reply's display waits for its speech");
        f.play("Four jobs are queued.");
        assert_eq!(f.hub.take_display(), Some("link".into()));
        assert!(f.frames("hub-ack").iter().all(|ack| ack.get("unspoken").is_none()));
    }

    #[test]
    fn interruption_reports_only_started_words_and_drops_queued_speech_and_displays() {
        let mut f = Fixture::new();
        f.reply(reply("a", "first", &["The printer is idle."]));
        f.stream("The printer is idle.");
        f.reply(json!({"id":"b", "stamp":"next", "commentary":["Still checking."], "display":{"markdown":"next"}}));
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
        f.reply(json!({ "id": "a", "stamp": "a", "commentary": ["It finished."], "display": "chart" }));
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
    fn a_reply_that_arrived_whole_leaves_nothing_due_however_long_it_plays() {
        let mut f = Fixture::new();
        f.reply(reply("a", "a", &["It is idle."]));
        f.wait(Duration::ZERO);
        f.packet("a", "a", "It is idle.");
        f.finish("a", "a");
        assert_eq!(f.hub.due(), None);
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
    fn a_reply_with_playback_gaps_keeps_its_parts_in_order() {
        let mut f = Fixture::new();
        f.reply(reply("a", "a", &["The printer is idle.", "The backup finished yesterday."]));
        f.packet("a", "a", "The printer is idle.");
        f.drain();
        assert_eq!(f.cues.len(), 4, "the next phrase's words wait for its speech");
        assert!(f.frames("hub-heard").is_empty());
        f.packet("a", "a", "The backup finished yesterday.");
        f.finish("a", "a");
        f.drain();
        assert_eq!(f.frames("hub-heard")[0]["said"], "The printer is idle. The backup finished yesterday.");
    }

    #[test]
    fn stepping_only_when_due_times_a_reply_out_as_stepping_always_does() {
        let mut f = Fixture::new();
        f.reply(reply("printer", "first", &["It is idle."]));
        f.wait(Duration::ZERO);
        f.now = f.hub.due().unwrap();
        f.wait(Duration::ZERO);
        assert_eq!(f.frames("hub-heard")[0]["reason"], "speech timeout");
        assert_eq!(f.hub.due(), None);
    }
}
