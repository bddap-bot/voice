//! What the page calls. Each worker, worklet and window that loads this holds an instance of its own, and with it one of
//! each thing below. Samples and words go in through memory `samples` and `words` make room for, and come out where the
//! call's answer says.
use std::cell::RefCell;
use std::thread::LocalKey;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::action::{self, Actions, Asked};
use crate::conversation::{Entry, Snapshot, Trace, Wake};
use crate::hub::{self, Command, Cue, Hub, Player, Reply, Word};
use crate::playback::{self, Playback};
use crate::speaker::{self, Enrollment, Gate, GrantedAudio, Listener};
use crate::{turn, wake};

type Held<T> = RefCell<Option<T>>;

thread_local! {
    static IN: RefCell<Vec<f32>> = const { RefCell::new(Vec::new()) };
    static OUT: RefCell<Vec<f32>> = const { RefCell::new(Vec::new()) };
    static WORDS: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static TEXT: RefCell<String> = const { RefCell::new(String::new()) };
    static JUDGE: Held<turn::Judge> = const { RefCell::new(None) };
    static FEATURES: Held<wake::Features> = const { RefCell::new(None) };
    static HEAD: Held<wake::Head> = const { RefCell::new(None) };
    static DECISION: Held<wake::Decision> = const { RefCell::new(None) };
    static LISTENER: Held<Box<dyn Listener>> = const { RefCell::new(None) };
    static PLAYBACK: Held<Playback> = const { RefCell::new(None) };
    static CLASSIFIER: Held<action::Classifier> = const { RefCell::new(None) };
    static CONVERSATION: RefCell<Conversation> = RefCell::default();
    static GRANTED: Held<GrantedAudio> = const { RefCell::new(None) };
}

fn with<T, R>(held: &'static LocalKey<Held<T>>, run: impl FnOnce(&mut T) -> R) -> R {
    held.with_borrow_mut(|held| run(held.as_mut().expect("it was started")))
}

/// Room for `length` samples.
#[no_mangle]
extern "C" fn samples(length: usize) -> *mut f32 {
    IN.with_borrow_mut(|samples| {
        samples.resize(length, 0.0);
        samples.as_mut_ptr()
    })
}

/// Room for `length` bytes of text.
#[no_mangle]
extern "C" fn words(length: usize) -> *mut u8 {
    WORDS.with_borrow_mut(|words| {
        words.resize(length, 0);
        words.as_mut_ptr()
    })
}

#[no_mangle]
extern "C" fn given() -> *const f32 {
    OUT.with_borrow(|samples| samples.as_ptr())
}

/// The last text handed back, or a panic's after WebAssembly has trapped.
#[no_mangle]
extern "C" fn text() -> *const u8 {
    TEXT.with_borrow(|text| text.as_ptr())
}

#[no_mangle]
extern "C" fn text_length() -> usize {
    TEXT.with_borrow(String::len)
}

/// Hands back samples; the answer is how many.
fn give(samples: &[f32]) -> usize {
    OUT.with_borrow_mut(|out| {
        out.clear();
        out.extend_from_slice(samples);
        out.len()
    })
}

fn say(value: Value) {
    TEXT.set(value.to_string());
}

#[no_mangle]
extern "C" fn constants() {
    std::panic::set_hook(Box::new(|panic| TEXT.set(panic.to_string())));
    say(json!({
        "rate": crate::RATE,
        "wake": { "chunk": wake::CHUNK, "window": wake::WINDOW, "width": wake::WIDTH, "mel": [1, wake::CONTEXT + wake::CHUNK], "embedding": [1, wake::FRAMES, wake::BINS, 1] },
        "speaker": { "chunk": speaker::CHUNK, "url": speaker::URL, "sha256": speaker::SHA256, "bins": speaker::BINS, "threshold": speaker::THRESHOLD, "windows": speaker::WINDOWS },
        "action": { "model": action::MODEL, "examples": action::examples().collect::<Vec<_>>() },
        "playback": { "rate": Page::RATE, "signOffQuietMs": milliseconds(hub::SIGN_OFF_QUIET), "renewIdleMs": milliseconds(hub::RENEW_IDLE), "renewQuietMs": milliseconds(hub::RENEW_QUIET) },
        "turn": { "url": turn::URL, "sha256": turn::SHA256, "graph": turn::GRAPH, "weights": turn::WEIGHTS, "frame": turn::FRAME },
    }));
}

/// Judges a microphone stream afresh.
#[no_mangle]
extern "C" fn turn_start() {
    JUDGE.set(Some(turn::Judge::default()));
}

/// Takes the samples in, the last heard `at` milliseconds.
#[no_mangle]
extern "C" fn turn_heard(at: f64) {
    IN.with_borrow(|samples| with(&JUDGE, |judge| judge.heard(samples, Duration::from_secs_f64(at / 1000.0))));
}

/// The next frame to run the model on; zero once there is none.
#[no_mangle]
extern "C" fn turn_frame() -> usize {
    give(&with(&JUDGE, |judge| judge.frame()).unwrap_or_default())
}

/// What the model's answer changed, as text.
#[no_mangle]
extern "C" fn turn_verdict(speech: f32, turn: f32) {
    let (_, calls) = with(&JUDGE, |judge| judge.verdict(speech, turn));
    say(calls.into_iter().map(|call| match call {
        turn::Call::Open => json!({ "ended": false }),
        turn::Call::Ended(end) => json!({ "ended": true, "speechEnd": end.as_secs_f64() * 1000.0 }),
        turn::Call::Onset(level) => json!({ "onset": level }),
    }).collect());
}

/// Whether the first of the pair of texts in holds the second, whatever its case, spacing and punctuation.
#[no_mangle]
extern "C" fn includes_phrase() -> bool {
    let (text, phrase): (String, String) = WORDS.with_borrow(|words| serde_json::from_slice(words)).expect("a pair of texts");
    crate::identity::includes_phrase(&text, &phrase)
}

/// Hears a stream afresh.
#[no_mangle]
extern "C" fn wake_start() {
    FEATURES.set(Some(wake::Features::default()));
}

/// The mel model's input for the chunk in.
#[no_mangle]
extern "C" fn wake_heard() -> usize {
    IN.with_borrow(|chunk| with(&FEATURES, |features| give(features.heard(chunk))))
}

/// The embedding model's input once the mel model's output is in; zero while too little was heard.
#[no_mangle]
extern "C" fn wake_mel() -> usize {
    IN.with_borrow(|raw| with(&FEATURES, |features| features.mel(raw).map_or(0, give)))
}

/// The window to score once the embedding is in; zero while too little was heard.
#[no_mangle]
extern "C" fn wake_embedded() -> usize {
    IN.with_borrow(|embedding| with(&FEATURES, |features| features.embedded(embedding).map_or(0, give)))
}

/// Scores and decides with the head in the text in, a JSON pair of what `scripts/wake.mjs` trained and the phrase it must listen for; the answer is 0, or 1 with why as text.
#[no_mangle]
extern "C" fn wake_head() -> usize {
    let head = WORDS.with_borrow(|words| {
        let (head, phrase): (wake::Stored, String) = serde_json::from_slice(words).map_err(|error| format!("invalid wake model: {error}"))?;
        wake::Head::new(head, &phrase)
    });
    match head {
        Ok(head) => {
            wake_decisions(head.threshold);
            HEAD.set(Some(head));
            0
        }
        Err(error) => {
            TEXT.set(error);
            1
        }
    }
}

/// The head's score of the window in.
#[no_mangle]
extern "C" fn wake_score() -> f32 {
    IN.with_borrow(|window| with(&HEAD, |head| head.score(window)))
}

/// Decides afresh at `threshold`.
#[no_mangle]
extern "C" fn wake_decisions(threshold: f32) {
    DECISION.set(Some(wake::Decision::new(threshold)));
}

/// A score's verdict: above zero a wake, below zero a miss's peak negated, else zero.
#[no_mangle]
extern "C" fn wake_decide(score: f32) -> f32 {
    match with(&DECISION, |decision| decision.decide(score)) {
        Some(wake::Heard::Wake(score)) => score,
        Some(wake::Heard::Miss(peak)) => -peak,
        None => 0.0,
    }
}

/// Filters for the voiceprint in.
#[no_mangle]
extern "C" fn speaker_gate() {
    LISTENER.set(Some(Box::new(Gate::new(IN.with_borrow(Vec::clone)))));
}

/// Learns a voiceprint from `windows` windows.
#[no_mangle]
extern "C" fn speaker_learn(windows: usize) {
    LISTENER.set(Some(Box::new(Enrollment::new(windows))));
}

#[no_mangle]
extern "C" fn speaker_heard() {
    IN.with_borrow(|samples| with(&LISTENER, |listener| listener.push(samples)));
}

/// The frames of features to embed next; zero while there are none.
#[no_mangle]
extern "C" fn speaker_wanted() -> usize {
    with(&LISTENER, |listener| listener.wanted()).map_or(0, |(features, frames)| {
        give(&features);
        frames
    })
}

#[no_mangle]
extern "C" fn speaker_embedded(ms: f64) {
    IN.with_borrow(|embedding| with(&LISTENER, |listener| listener.embedded(embedding, ms as u64)));
}

/// What it reports since the last call, as text.
#[no_mangle]
extern "C" fn speaker_reports() {
    say(json!(with(&LISTENER, |listener| listener.reports())));
}

/// The voiceprint of the embeddings in, each `width` long.
#[no_mangle]
extern "C" fn voiceprint(width: usize) -> usize {
    give(&IN.with_borrow(|samples| speaker::mean(&samples.chunks(width).map(<[f32]>::to_vec).collect::<Vec<_>>())))
}

/// The similarity of the two vectors in.
#[no_mangle]
extern "C" fn similarity() -> f32 {
    IN.with_borrow(|samples| {
        let (a, b) = samples.split_at(samples.len() / 2);
        speaker::similarity(a, b)
    })
}

/// Holds what is captured, up to 10 s of it, until the filter grants it.
#[no_mangle]
extern "C" fn granted_start() {
    GRANTED.set(Some(GrantedAudio::new(10 * crate::RATE)));
}

#[no_mangle]
extern "C" fn granted_open(from: f64) {
    with(&GRANTED, |granted| granted.open(from as i64));
}

#[no_mangle]
extern "C" fn granted_close(to: f64) {
    with(&GRANTED, |granted| granted.close(to as i64));
}

/// Takes the samples in and hands as many back, from what was granted.
#[no_mangle]
extern "C" fn granted_heard() -> usize {
    let mut out = IN.with_borrow(Vec::clone);
    with(&GRANTED, |granted| {
        granted.write(&out);
        granted.read(&mut out);
    });
    give(&out)
}

/// Plays afresh.
#[no_mangle]
extern "C" fn playback_start() {
    PLAYBACK.set(Some(Playback::default()));
}

#[no_mangle]
extern "C" fn playback_push() {
    IN.with_borrow(|samples| with(&PLAYBACK, |playback| playback.push(samples)));
}

/// Hands back the next `length` samples to sound; the answer is how many of them were queued.
#[no_mangle]
extern "C" fn playback_pull(length: usize) -> usize {
    let mut output = vec![0.0; length];
    let played = with(&PLAYBACK, |playback| playback.pull(&mut output));
    give(&output);
    played
}

#[no_mangle]
extern "C" fn playback_queued() -> usize {
    with(&PLAYBACK, |playback| playback.queued())
}

#[no_mangle]
extern "C" fn playback_clear() {
    with(&PLAYBACK, Playback::clear);
}

#[no_mangle]
extern "C" fn playback_pause(level: f32) -> bool {
    with(&PLAYBACK, |playback| playback.pause(level))
}

#[no_mangle]
extern "C" fn playback_paused() -> bool {
    with(&PLAYBACK, |playback| playback.paused())
}

#[no_mangle]
extern "C" fn playback_listen_for_quiet() {
    with(&PLAYBACK, Playback::listen_for_quiet);
}

#[no_mangle]
extern "C" fn playback_quiet(ms: f64) -> bool {
    with(&PLAYBACK, |playback| playback.quiet(duration(ms)))
}

#[no_mangle]
extern "C" fn playback_mouth() -> f32 {
    with(&PLAYBACK, |playback| playback.mouth().open)
}

#[no_mangle]
extern "C" fn playback_viseme() -> usize {
    with(&PLAYBACK, |playback| playback.mouth().viseme)
}

fn duration(ms: f64) -> Duration {
    Duration::from_micros((ms * 1000.0).round() as u64)
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_micros() as f64 / 1000.0
}

/// The page's playback, which runs in an audio worklet and says how much of what it was given since its newest clear it has played.
#[derive(Default)]
struct Page {
    /// What the worklet has yet to be given.
    outgoing: Vec<f32>,
    given: usize,
    played: usize,
    clears: u32,
    cleared: bool,
}

impl Player for Page {
    const RATE: u32 = playback::RATE;

    fn play(&mut self, samples: &[f32]) {
        self.outgoing.extend_from_slice(samples);
        self.given += samples.len();
    }

    fn queued(&self) -> usize {
        self.given - self.played
    }

    fn stop(&mut self) -> usize {
        let queued = self.queued();
        *self = Page { clears: self.clears + 1, cleared: true, ..Page::default() };
        queued
    }
}

struct Conversation {
    trace: Trace,
    /// The trace's revision the page has seen.
    seen: u64,
    hub: Hub<Page, String>,
    open: bool,
    actions: Actions,
}

impl Default for Conversation {
    fn default() -> Self {
        let mut asleep = Conversation { trace: Trace::default(), seen: 0, hub: Hub::new(Page::default(), String::new()), open: false, actions: Actions::default() };
        asleep.hub.ended(&mut asleep.trace, Duration::ZERO);
        asleep
    }
}

/// Takes the embeddings in, each `width` long, of every example in turn.
#[no_mangle]
extern "C" fn action_learn(width: usize) {
    CLASSIFIER.set(Some(IN.with_borrow(|samples| action::Classifier::new(&samples.chunks(width).map(<[f32]>::to_vec).collect::<Vec<_>>()))));
}

/// Decides on the asked sentence in the text in by its embedding in, for the conversation and as text.
#[no_mangle]
extern "C" fn action_decide() {
    let Asked { epoch, sentence } = WORDS.with_borrow(|words| serde_json::from_slice(words)).expect("an asked sentence");
    let Ok(action) = with(&CLASSIFIER, |classifier| classifier.decide(&sentence, |_| Ok::<_, std::convert::Infallible>(IN.with_borrow(Vec::clone))));
    say(json!(action));
    CONVERSATION.with_borrow_mut(|conversation| conversation.actions.decided(epoch, action));
}

/// What the page did or heard. Its times are milliseconds since the Unix epoch.
#[derive(Deserialize)]
#[serde(tag = "do", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum Act {
    /// Takes up what an earlier page kept, whose conversation, if it was in one, ended `slept_at`.
    Restore { kept: Value, slept_at: Option<f64> },
    Keep,
    /// Opens a call: a conversation called `name`, or without one a call that carries on the current conversation.
    Connect { name: Option<String> },
    /// What the call's offer carries.
    Offer,
    Opened { window: usize, seeded: usize },
    Heard { text: String },
    ModelSaid { text: String },
    ModelDone,
    Delegated { id: String },
    Turn { ended: bool, speech_end: Option<f64> },
    /// The page shows the reply's display once its stamp comes back.
    Reply { reply: Reply, shows: bool },
    /// The samples in.
    Speech { id: String, stamp: String, words: Vec<Word> },
    SpeechEnded { id: String, stamp: String, status: String },
    RequestFailed { id: String, message: String },
    Shared { id: String, material: String },
    Played { clears: u32, count: usize },
    Step,
    /// The page goes away, perhaps to be taken up again.
    Leave,
    Ended,
    Forget,
}

#[derive(Deserialize)]
struct Asking {
    now: f64,
    /// How long the call has run.
    audio_seconds: f64,
    #[serde(flatten)]
    act: Act,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct Answer {
    #[serde(skip_serializing_if = "Option::is_none")]
    kept: Option<Snapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    offer: Option<Wake>,
    signed_off: bool,
}

/// Does the act in the text in, then what has come due. The answer is how many samples there are to play, once the playback is cleared if `cleared` counts a clear; the rest is text.
#[no_mangle]
extern "C" fn converse() -> usize {
    let Asking { now, audio_seconds, act } = WORDS.with_borrow(|words| serde_json::from_slice(words)).expect("an act");
    let now = duration(now);
    CONVERSATION.with_borrow_mut(|conversation| {
        let answer = conversation.act(act, now);
        conversation.hub.step(&mut conversation.trace, now);
        let Conversation { trace, seen, hub, actions, .. } = conversation;
        let log: Vec<(usize, &Entry)> = trace.changed(*seen).collect();
        let out: Vec<Value> = hub.drain().into_iter().map(|command| match command {
            Command::Frame(verb, body) => json!({ "frame": verb, "body": body }),
            Command::Tell(direction) => json!({ "tell": direction }),
            Command::Record(name, detail) => json!({ "record": name, "detail": detail }),
        }).collect();
        let (mut words, mut asked) = (Vec::new(), Vec::new());
        for cue in hub.take_cues() {
            asked.extend(actions.cue(&cue));
            if let Cue::Word { word, first } = cue {
                words.push(json!({ "word": word, "first": first }));
            }
        }
        let action = actions.take(now);
        let due = hub.due().into_iter().chain(actions.due()).min();
        let shows: Vec<String> = std::iter::from_fn(|| hub.take_display()).collect();
        let cleared = std::mem::take(&mut hub.player.cleared).then_some(hub.player.clears);
        say(json!({
            "answer": answer, "out": out, "words": words, "asked": asked, "action": action, "shows": shows, "cleared": cleared, "log": log, "due": due.map(milliseconds), "owed": hub.owed(), "held": hub.holding(),
            "renewable": hub.renewable() && hub::renewal_wanted(trace, audio_seconds), "turns": trace.session_turns(),
        }));
        *seen = trace.revision();
        give(&std::mem::take(&mut hub.player.outgoing))
    })
}

impl Conversation {
    fn act(&mut self, act: Act, now: Duration) -> Answer {
        let Conversation { trace, hub, .. } = self;
        let mut answer = Answer::default();
        match act {
            Act::Restore { kept, slept_at } => {
                if let Ok(kept) = serde_json::from_value(kept) {
                    *trace = Trace::restore(kept);
                }
                if let Some(at) = slept_at {
                    trace.slept(duration(at));
                }
            }
            Act::Keep => answer.kept = Some(trace.snapshot()),
            Act::Connect { name: Some(name) } => *hub = Hub::new(std::mem::take(&mut hub.player), name),
            Act::Connect { name: None } => hub.connect(),
            Act::Offer => answer.offer = Some(if self.open { trace.continuation() } else { trace.wake(now) }),
            Act::Opened { window, seeded } => {
                trace.opened(window, seeded);
                hub.player.stop();
                hub.opened();
                self.open = true;
            }
            Act::Heard { text } => hub.heard(&text, trace, now),
            Act::ModelSaid { text } => answer.signed_off = hub.model_said(&text),
            Act::ModelDone => hub.model_done(trace),
            Act::Delegated { id } => hub.delegated(&id, trace, now),
            Act::Turn { ended: true, speech_end } => hub.turn_ended(speech_end.map(duration)),
            Act::Turn { ended: false, .. } => hub.turn_open(),
            Act::Reply { reply, shows } => {
                let shown = shows.then(|| reply.stamp.clone());
                hub.reply(reply, shown, trace);
            }
            Act::Speech { id, stamp, words } => {
                let samples = IN.with_borrow(Vec::clone);
                hub.speech(&id, &stamp, words, samples, trace, now);
            }
            Act::SpeechEnded { id, stamp, status } => hub.speech_ended(&id, &stamp, hub::status(&status), trace, now),
            Act::RequestFailed { id, message } => hub.failed(&id, &message, trace),
            Act::Shared { id, material } => trace.shared(&id, &material),
            Act::Played { clears, count } => {
                if clears == hub.player.clears {
                    hub.player.played = count.min(hub.player.given);
                }
            }
            Act::Step => {}
            Act::Leave => hub.leave(trace, now),
            Act::Ended => {
                let open = std::mem::take(&mut self.open);
                if open {
                    hub.leave(trace, now);
                }
                hub.ended(trace, now);
                if open {
                    trace.slept(now);
                }
            }
            Act::Forget => *trace = Trace::default(),
        }
        answer
    }
}
