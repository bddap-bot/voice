use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::identity::{before_name_call, closes, identity, without_trailing_phrase};

const MEMORY: &str = "Context: Archived transcripts of completed conversations, oldest first, for memory only. Each ended when you went to sleep. These utterances already happened; do not repeat or continue them.\n";
const MAX_CONTEXT: usize = 8192;
const MAX_SNAPSHOT: usize = 1 << 18;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Speaker {
    User,
    Live,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Turn {
    pub speaker: Speaker,
    pub text: String,
}

#[derive(Serialize)]
struct Archived {
    turns: Vec<Turn>,
    went_to_sleep: String,
}

/// What the offer carries so a new session remembers the earlier ones.
#[derive(Serialize, Default, Debug, PartialEq)]
pub struct Wake {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wake: Option<String>,
}

/// What a delegation hands the hub.
#[derive(Debug, PartialEq)]
pub struct Delegation {
    pub text: String,
    pub context: Vec<Turn>,
    pub duration_ms: u64,
}

/// How a request to the hub stands.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Waiting,
    Replied,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    /// A hand-off of what the user said.
    Delegated,
    /// Material the user sent beside the conversation.
    Shared,
    /// The hub spoke unasked.
    Pushed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub id: String,
    pub origin: Origin,
    pub request: String,
    pub context: Vec<Turn>,
    pub state: State,
    pub replies: Vec<String>,
    /// How long the hub took to its first reply.
    pub timing_ms: Option<f64>,
}

/// One item of the conversation, in the order it came.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Entry {
    Turn(Turn),
    Call(Call),
}

impl Entry {
    fn turn(&self) -> Option<&Turn> {
        match self {
            Entry::Turn(turn) => Some(turn),
            Entry::Call(_) => None,
        }
    }
}

/// The conversation carried between sessions.
#[derive(Default)]
pub struct Trace {
    /// Each entry after the revision that last changed it.
    entries: Vec<(u64, Entry)>,
    revision: u64,
    pub window: usize,
    session_from: usize,
    seeded: usize,
    /// Each sleep's place among the entries, and when it was.
    sleeps: Vec<(usize, Duration)>,
    /// The entry count at the last delegation, sleep or spent closing; user turns from here on are the next delegation's text.
    pending_from: usize,
    /// The newest turn, while more words of its speaker still belong to it.
    open: Option<usize>,
    heard_at: Option<Duration>,
    force_new_speech: bool,
}

/// What outlives a page: the newest entries and the sleeps among them.
#[derive(Serialize, Deserialize)]
pub struct Snapshot {
    entries: Vec<Entry>,
    sleeps: Vec<(usize, Duration)>,
}

fn elapsed(duration: Duration) -> String {
    let seconds = duration.as_secs_f64().round();
    let (unit, size) = [("day", 86400.0), ("hour", 3600.0), ("minute", 60.0)].into_iter().find(|&(_, size)| seconds >= 2.0 * size).unwrap_or(("second", 1.0));
    let count = (seconds / size).round();
    format!("{count} {unit}{}", if count == 1.0 { "" } else { "s" })
}

/// The newest parts joined by newlines, then the newest bytes on a character boundary.
fn bounded_text(parts: &[&str], maximum: usize) -> String {
    let mut parts = parts;
    while parts.len() > 1 && parts.join("\n").len() > maximum {
        parts = &parts[1..];
    }
    let joined = parts.join("\n");
    let mut start = joined.len().saturating_sub(maximum);
    while !joined.is_char_boundary(start) {
        start += 1;
    }
    joined[start..].to_owned()
}

impl Trace {
    fn put(&mut self, entry: Entry) {
        self.revision += 1;
        self.entries.push((self.revision, entry));
    }

    fn add(&mut self, speaker: Speaker, delta: &str) {
        if speaker == Speaker::Live && std::mem::take(&mut self.force_new_speech) {
            self.open = None;
        }
        if let Some((revision, Entry::Turn(turn))) = self.open.map(|at| &mut self.entries[at]) {
            if turn.speaker == speaker {
                turn.text.push_str(delta);
                self.revision += 1;
                *revision = self.revision;
                return;
            }
        }
        self.open = Some(self.entries.len());
        self.put(Entry::Turn(Turn { speaker, text: delta.to_owned() }));
    }

    pub fn entries(&self) -> impl DoubleEndedIterator<Item = &Entry> {
        self.entries.iter().map(|(_, entry)| entry)
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The entries added or changed after `revision`, each with its place.
    pub fn changed(&self, revision: u64) -> impl Iterator<Item = (usize, &Entry)> {
        self.entries.iter().enumerate().filter(move |(_, (at, _))| *at > revision).map(|(index, (_, entry))| (index, entry))
    }

    pub fn snapshot(&self) -> Snapshot {
        let mut size = 0;
        let kept = self.entries().rev().take_while(|entry| {
            size += serde_json::to_string(entry).unwrap().len();
            size <= MAX_SNAPSHOT
        }).count();
        let start = self.entries.len() - kept;
        Snapshot { entries: self.entries().skip(start).cloned().collect(), sleeps: self.sleeps.iter().filter(|(index, _)| *index >= start).map(|&(index, at)| (index - start, at)).collect() }
    }

    pub fn restore(snapshot: Snapshot) -> Trace {
        let mut trace = Trace::default();
        for entry in snapshot.entries {
            trace.put(entry);
        }
        trace.sleeps = snapshot.sleeps;
        trace.session_from = trace.entries.len();
        trace.clear_pending();
        trace
    }

    pub fn heard(&mut self, delta: &str, now: Duration) {
        self.heard_at.get_or_insert(now);
        self.add(Speaker::User, delta);
    }

    pub fn spoke(&mut self, delta: &str) {
        self.add(Speaker::Live, delta);
    }

    /// The conversation ended, and with it the wait for the replies it still owed.
    pub fn slept(&mut self, now: Duration) {
        self.sleeps.push((self.entries.len(), now));
        self.clear_pending();
        self.revision += 1;
        for (revision, entry) in &mut self.entries {
            if let Entry::Call(Call { origin: Origin::Delegated, state: state @ State::Waiting, .. }) = entry {
                *state = State::Failed("cancelled".into());
                *revision = self.revision;
            }
        }
    }

    fn clear_pending(&mut self) {
        self.pending_from = self.entries.len();
        self.open = None;
        self.heard_at = None;
    }

    fn pending_turns(&self) -> impl DoubleEndedIterator<Item = &str> {
        self.entries[self.pending_from..].iter().filter_map(|(_, entry)| entry.turn()).filter(|turn| turn.speaker == Speaker::User).map(|turn| turn.text.as_str())
    }

    fn pending_text(&self) -> String {
        let heard: Vec<&str> = self.pending_turns().map(str::trim).filter(|text| !text.is_empty()).collect();
        bounded_text(&heard, MAX_CONTEXT)
    }

    /// Whether the user's pending words sign off, which leaves them to the model.
    pub fn spend_closing(&mut self) -> bool {
        let spent = closes(&self.pending_text());
        if spent {
            self.clear_pending();
        }
        spent
    }

    /// The user's latest pending turn.
    pub fn newest_turn(&self) -> &str {
        self.pending_turns().next_back().unwrap_or("")
    }

    pub fn before_name_call(&self) -> Option<String> {
        before_name_call(&self.pending_text()).map(str::to_owned)
    }

    pub fn ends_request(&self) -> bool {
        let sent = self.pending_text();
        without_trailing_phrase(&sent, &identity().hand_off_phrase) != sent
    }

    /// The user's pending words, without a trailing hand-off phrase, and up to a window of turns before them.
    pub fn pending(&self, now: Duration) -> Delegation {
        let sent = self.pending_text();
        let text = match without_trailing_phrase(&sent, &identity().hand_off_phrase) {
            "" => sent.clone(),
            request => request.to_owned(),
        };
        let context = self.context(self.pending_from);
        let duration_ms = self.heard_at.map_or(0, |at| now.saturating_sub(at).as_millis() as u64);
        Delegation { text, context, duration_ms }
    }

    /// Hands over the pending words as the hub request `id`.
    pub fn delegated(&mut self, id: &str, now: Duration) -> Delegation {
        let delegation = self.pending(now);
        self.put(Entry::Call(Call { id: id.to_owned(), origin: Origin::Delegated, request: delegation.text.clone(), context: delegation.context.clone(), state: State::Waiting, replies: Vec::new(), timing_ms: None }));
        self.clear_pending();
        delegation
    }

    pub fn shared(&mut self, id: &str, material: &str) {
        self.put(Entry::Call(Call { id: id.to_owned(), origin: Origin::Shared, request: material.to_owned(), context: Vec::new(), state: State::Waiting, replies: Vec::new(), timing_ms: None }));
        self.open = None;
    }

    fn call(&mut self, id: &str) -> Option<&mut Call> {
        self.revision += 1;
        let newest = self.revision;
        self.entries.iter_mut().rev().find_map(|(revision, entry)| match entry {
            Entry::Call(call) if call.id == id => {
                *revision = newest;
                Some(call)
            }
            _ => None,
        })
    }

    /// The hub replied to `id`; one never asked, such as a push the hub started, enters the log with no request.
    pub fn replied(&mut self, id: &str, commentary: &[String], timing_ms: Option<f64>) {
        if let Some(call) = self.call(id) {
            call.state = State::Replied;
            call.replies.extend_from_slice(commentary);
            call.timing_ms = call.timing_ms.or(timing_ms);
        } else if !commentary.is_empty() {
            self.put(Entry::Call(Call { id: id.to_owned(), origin: Origin::Pushed, request: String::new(), context: Vec::new(), state: State::Replied, replies: commentary.to_vec(), timing_ms }));
        }
    }

    pub fn failed(&mut self, id: &str, message: &str) {
        if let Some(call) = self.call(id).filter(|call| call.state == State::Waiting) {
            call.state = State::Failed(message.to_owned());
        }
    }

    /// The hub's next speech is a turn of its own.
    pub fn hub_replied(&mut self) {
        self.force_new_speech = true;
    }

    pub fn opened(&mut self, window: usize, seeded: usize) {
        self.window = window;
        self.session_from = self.entries.len();
        self.seeded = seeded;
    }

    pub fn session_turns(&self) -> usize {
        self.seeded + self.entries().skip(self.session_from).filter_map(Entry::turn).count()
    }

    pub fn over_window(&self) -> bool {
        self.window > 0 && self.session_turns() >= 2 * self.window
    }

    pub fn continuation(&self) -> Wake {
        Wake { context: Some(self.context(self.entries.len()).iter().map(|turn| serde_json::to_value(turn).unwrap()).collect()), wake: Some(identity().renewed.clone()) }
    }

    /// The newest window of turns within the byte bound, without the user's from `pending_from` on.
    fn context(&self, pending_from: usize) -> Vec<Turn> {
        let visible: Vec<&Turn> = self.entries().enumerate().filter_map(|(index, entry)| entry.turn().filter(|turn| index < pending_from || turn.speaker == Speaker::Live)).collect();
        let mut context: Vec<Turn> = visible[visible.len().saturating_sub(self.window)..].iter().map(|&turn| turn.clone()).collect();
        while !context.is_empty() && serde_json::to_string(&context).unwrap().len() > MAX_CONTEXT {
            context.remove(0);
        }
        context
    }

    pub fn wake(&self, now: Duration) -> Wake {
        let Some(&(_, last)) = self.sleeps.last() else { return Wake::default() };
        let mut conversations: Vec<Archived> = self
            .sleeps
            .iter()
            .enumerate()
            .map(|(i, &(index, at))| Archived { turns: self.entries[if i == 0 { 0 } else { self.sleeps[i - 1].0 }..index].iter().filter_map(|(_, entry)| entry.turn().cloned()).collect(), went_to_sleep: format!("about {} ago", elapsed(now.saturating_sub(at))) })
            .filter(|archived| !archived.turns.is_empty())
            .collect();
        let memory = |conversations: &[Archived]| serde_json::json!([{ "speaker": "user", "text": format!("{MEMORY}{}", serde_json::to_string(conversations).unwrap()) }]);
        while !conversations.is_empty() && memory(&conversations).to_string().len() > MAX_CONTEXT {
            conversations[0].turns.remove(0);
            if conversations[0].turns.is_empty() {
                conversations.remove(0);
            }
        }
        Wake {
            context: Some(if conversations.is_empty() { Vec::new() } else { memory(&conversations).as_array().unwrap().clone() }),
            wake: Some(format!("The previous conversation ended and you went to sleep about {} ago. You have just been woken for a new conversation. Any earlier goodbye or request to sleep was already completed. Keep the earlier conversations as memory; greet briefly and listen for a new request.", elapsed(now.saturating_sub(last)))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window unlike the broker's, so nothing passes on a number of its own.
    const WINDOW: usize = 6;
    const START: Duration = Duration::from_secs(1000);

    fn texts(trace: &Trace) -> Vec<&str> {
        trace.entries().filter_map(Entry::turn).map(|turn| turn.text.as_str()).collect()
    }

    fn opened() -> Trace {
        let mut trace = Trace::default();
        trace.opened(WINDOW, 0);
        trace
    }

    #[test]
    fn renewal_counts_seeded_turns_and_carries_only_the_latest_window_without_a_greeting() {
        let now = START;
        assert!(!Trace::default().over_window(), "a window not known yet is never full");
        let mut trace = opened();
        trace.opened(2, 1);
        trace.heard("one", now);
        trace.spoke("two");
        assert!(!trace.over_window());
        trace.heard("three", now);
        assert!(trace.over_window());
        let next = trace.continuation();
        assert_eq!(next.context.as_ref().unwrap(), &vec![serde_json::json!({"speaker":"live", "text":"two"}), serde_json::json!({"speaker":"user", "text":"three"})]);
        assert_eq!(next.wake.as_deref(), Some(identity().renewed.as_str()));
        trace.opened(2, next.context.unwrap().len());
        assert!(!trace.over_window());
        trace.spoke("four");
        trace.heard("five", now);
        assert!(trace.over_window());
        trace.spoke(&"x".repeat(MAX_CONTEXT));
        assert!(trace.continuation().context.unwrap().is_empty());
    }

    #[test]
    fn elapsed_names_the_largest_unit_reached_twice() {
        let cases = [(0, "0 seconds"), (1, "1 second"), (119, "119 seconds"), (120, "2 minutes"), (7199, "120 minutes"), (7200, "2 hours"), (3 * 86400, "3 days")];
        for (seconds, text) in cases {
            assert_eq!(elapsed(Duration::from_secs(seconds)), text);
        }
    }

    #[test]
    fn a_first_session_carries_no_memory() {
        assert_eq!(Trace::default().wake(START), Wake::default());
        assert_eq!(serde_json::to_string(&Wake::default()).unwrap(), "{}");
    }

    #[test]
    fn turns_merge_by_speaker_and_split_at_each_sleep() {
        let start = START;
        let mut trace = opened();
        trace.heard("Hel", start);
        trace.heard("lo", start);
        trace.spoke("Hi.");
        trace.slept(start);
        trace.spoke("Back.");
        trace.heard("Bye", start);
        trace.slept(start + Duration::from_secs(30));
        let wake = trace.wake(start + Duration::from_secs(150));
        assert_eq!(wake.wake.unwrap(), wake_text("2 minutes"));
        let context = wake.context.unwrap();
        assert_eq!(context.len(), 1);
        assert_eq!(context[0]["speaker"], "user");
        let archived: serde_json::Value = serde_json::from_str(context[0]["text"].as_str().unwrap().strip_prefix(MEMORY).unwrap()).unwrap();
        assert_eq!(
            archived,
            serde_json::json!([
                { "turns": [{ "speaker": "user", "text": "Hello" }, { "speaker": "live", "text": "Hi." }], "went_to_sleep": "about 3 minutes ago" },
                { "turns": [{ "speaker": "live", "text": "Back." }, { "speaker": "user", "text": "Bye" }], "went_to_sleep": "about 2 minutes ago" },
            ])
        );
    }

    fn wake_text(ago: &str) -> String {
        format!("The previous conversation ended and you went to sleep about {ago} ago. You have just been woken for a new conversation. Any earlier goodbye or request to sleep was already completed. Keep the earlier conversations as memory; greet briefly and listen for a new request.")
    }

    #[test]
    fn a_session_with_no_turns_after_a_sleep_adds_no_archive() {
        let start = START;
        let mut trace = opened();
        trace.heard("one", start);
        trace.slept(start);
        trace.slept(start);
        let context = trace.wake(start).context.unwrap();
        assert_eq!(context.len(), 1);
        assert_eq!(serde_json::from_str::<serde_json::Value>(context[0]["text"].as_str().unwrap().strip_prefix(MEMORY).unwrap()).unwrap().as_array().unwrap().len(), 1);
    }

    #[test]
    fn memory_drops_its_oldest_turns_to_fit_the_bound() {
        let start = START;
        let mut trace = opened();
        for index in 0..400 {
            trace.heard(&format!("question {index} "), start);
            trace.spoke(&format!("answer {index} "));
        }
        trace.slept(start);
        let context = trace.wake(start).context.unwrap();
        let length = serde_json::to_string(&context).unwrap().len();
        assert!(length <= MAX_CONTEXT && length > MAX_CONTEXT - 200, "{length}");
        let text = context[0]["text"].as_str().unwrap();
        assert!(text.contains("answer 399") && !text.contains("question 0 "));
    }

    fn turn(speaker: Speaker, text: &str) -> Turn {
        Turn { speaker, text: text.into() }
    }

    #[test]
    fn a_delegation_hands_over_what_was_heard_since_the_last_and_the_turns_before_it() {
        let start = START;
        let mut trace = opened();
        trace.heard("Hello there.", start);
        let first = trace.delegated("a", start + Duration::from_millis(700));
        assert_eq!(first, Delegation { text: "Hello there.".into(), context: vec![], duration_ms: 700 });
        trace.spoke("Hi.");
        trace.heard("What's in ", start + Duration::from_secs(1));
        trace.heard("the build ", start + Duration::from_secs(2));
        trace.heard("queue right now?", start + Duration::from_secs(3));
        let second = trace.delegated("a", start + Duration::from_secs(4));
        assert_eq!(second.text, "What's in the build queue right now?");
        assert_eq!(second.context, vec![turn(Speaker::User, "Hello there."), turn(Speaker::Live, "Hi.")]);
        assert_eq!(second.duration_ms, 3000);
        assert_eq!(trace.delegated("a", start).text, "");
    }

    #[test]
    fn a_request_ended_with_the_hand_off_phrase_carries_only_the_user_turns_since_the_previous_hand_off() {
        let start = START;
        let mut trace = opened();
        trace.heard("Open issue fourteen", start);
        trace.delegated("a", start);
        trace.spoke("Checking.");
        trace.heard("give me a Chesterton", start);
        assert_eq!(trace.delegated("a", start).text, "give me a Chesterton");
        trace.heard("fence analysis. Fly, Corvus.", start);
        assert!(trace.ends_request());
        assert_eq!(trace.delegated("a", start).text, "fence analysis.");
        assert!(!trace.ends_request());
        trace.heard("Check the printer", start);
        assert_eq!(trace.delegated("a", start).text, "Check the printer");
        trace.heard("and the deck. Fly corvus", start);
        assert_eq!(trace.delegated("a", start).text, "and the deck.");
        trace.heard("Fly, Corvus.", start);
        assert_eq!(trace.delegated("a", start).text, "Fly, Corvus.");
        trace.heard("before the sleep", start);
        trace.slept(start);
        trace.heard("after it. Fly, Corvus", start);
        assert_eq!(trace.delegated("a", start).text, "after it.");
    }

    #[test]
    fn a_delegation_splits_turns_and_live_turns_after_it_are_context() {
        let start = START;
        let mut trace = opened();
        trace.heard("one", start);
        trace.delegated("a", start);
        trace.heard("two", start);
        trace.spoke("ok");
        trace.heard(" ", start);
        trace.spoke("so");
        trace.heard("three", start);
        let delegation = trace.delegated("a", start);
        assert_eq!(delegation.text, "two\nthree");
        assert_eq!(delegation.context, vec![turn(Speaker::User, "one"), turn(Speaker::Live, "ok"), turn(Speaker::Live, "so")]);
    }

    #[test]
    fn a_hub_reply_starts_a_new_spoken_turn_only() {
        let start = START;
        let mut trace = opened();
        trace.spoke("Checking.");
        trace.hub_replied();
        trace.spoke("Four jobs.");
        trace.heard("a", start);
        trace.hub_replied();
        trace.heard("b", start);
        assert_eq!(texts(&trace), ["Checking.", "Four jobs.", "ab"]);
    }

    #[test]
    fn a_boundary_splits_only_the_turn_after_it() {
        let start = START;
        let mut trace = opened();
        trace.heard("one", start);
        trace.delegated("a", start);
        trace.slept(start);
        trace.heard("Hel", start);
        trace.heard("lo", start);
        trace.hub_replied();
        trace.delegated("a", start);
        trace.spoke("a");
        trace.spoke("b");
        assert_eq!(texts(&trace), ["one", "Hello", "ab"]);
    }

    #[test]
    fn a_sleep_ends_the_pending_words_without_sending_them() {
        let start = START;
        let mut trace = opened();
        trace.heard("before", start);
        trace.slept(start);
        trace.heard("after", start);
        let delegation = trace.delegated("a", start);
        assert_eq!(delegation.text, "after");
        assert_eq!(delegation.context, vec![turn(Speaker::User, "before")]);
    }

    #[test]
    fn context_keeps_the_last_window_of_turns_within_the_byte_bound() {
        let start = START;
        let mut trace = opened();
        for index in 0..30 {
            trace.heard(&format!("q{index}"), start);
            trace.spoke(&format!("a{index}"));
        }
        trace.slept(start);
        let context = trace.delegated("a", start).context;
        assert_eq!(context.len(), WINDOW);
        assert_eq!(context[0].text, format!("q{}", 30 - WINDOW / 2));
        let mut trace = Trace::default();
        trace.opened(10, 0);
        for _ in 0..4 {
            trace.heard(&"x".repeat(3000), start);
            trace.spoke("y");
        }
        trace.slept(start);
        let context = trace.delegated("a", start).context;
        assert!(serde_json::to_string(&context).unwrap().len() <= MAX_CONTEXT);
        assert_eq!(context.len(), 5);
    }

    fn heard(text: &str) -> Entry {
        Entry::Turn(turn(Speaker::User, text))
    }

    fn spoke(text: &str) -> Entry {
        Entry::Turn(turn(Speaker::Live, text))
    }

    fn log(trace: &Trace) -> Vec<(String, Option<State>)> {
        trace.entries().map(|entry| match entry {
            Entry::Turn(turn) => (turn.text.clone(), None),
            Entry::Call(call) => (format!("{} > {}", call.request, call.replies.join(" ")), Some(call.state.clone())),
        }).collect()
    }

    #[test]
    fn the_log_lists_turns_in_order_with_each_call_where_it_was_asked() {
        let mut trace = opened();
        trace.heard("Is the ", START);
        trace.heard("printer busy?", START);
        trace.delegated("a", START);
        trace.spoke("Checking.");
        trace.replied("a", &["It is idle.".to_owned()], Some(5.0));
        trace.hub_replied();
        trace.spoke("It is idle.");
        trace.heard("Thanks", START);
        trace.replied("a", &["Bed is clear.".to_owned()], Some(9.0));
        let call = Entry::Call(Call { id: "a".into(), origin: Origin::Delegated, request: "Is the printer busy?".into(), context: vec![], state: State::Replied, replies: vec!["It is idle.".into(), "Bed is clear.".into()], timing_ms: Some(5.0) });
        assert_eq!(trace.entries().cloned().collect::<Vec<_>>(), [heard("Is the printer busy?"), call, spoke("Checking."), spoke("It is idle."), heard("Thanks")]);
    }

    #[test]
    fn a_reply_to_no_known_request_is_logged_as_a_push_that_splits_no_turn_and_an_empty_one_is_not_logged() {
        let mut trace = opened();
        trace.heard("And the", START);
        trace.replied("push", &["A job finished.".into()], None);
        trace.replied("other", &[], None);
        trace.failed("other", "gone");
        trace.heard(" deck", START);
        assert_eq!(log(&trace), [("And the deck".into(), None), (" > A job finished.".into(), Some(State::Replied))]);
        assert_eq!(trace.delegated("a", START).text, "And the deck");
    }

    #[test]
    fn a_failure_stays_until_a_reply_and_never_replaces_one() {
        let mut trace = opened();
        for id in ["a", "b"] {
            trace.heard("one", START);
            trace.delegated(id, START);
        }
        trace.failed("a", "hub unavailable");
        trace.replied("b", &["done".into()], None);
        trace.failed("b", "late");
        assert_eq!(log(&trace).into_iter().filter_map(|(_, state)| state).collect::<Vec<_>>(), [State::Failed("hub unavailable".into()), State::Replied]);
    }

    #[test]
    fn shared_material_splits_a_turn_without_handing_it_off() {
        let mut trace = opened();
        trace.heard("Look at", START);
        trace.shared("s", "a link");
        trace.heard("this", START);
        assert_eq!(log(&trace).into_iter().map(|(text, _)| text).collect::<Vec<_>>(), ["Look at", "a link > ", "this"]);
        assert_eq!(trace.newest_turn(), "this");
        assert_eq!(trace.delegated("a", START).text, "Look at\nthis");
    }

    #[test]
    fn a_sleep_cancels_the_delegations_still_waiting_and_a_late_reply_still_lands() {
        let mut trace = opened();
        trace.heard("one", START);
        trace.delegated("a", START);
        trace.shared("s", "a link");
        trace.slept(START);
        assert_eq!(log(&trace)[1..], [("one > ".into(), Some(State::Failed("cancelled".into()))), ("a link > ".into(), Some(State::Waiting))]);
        trace.replied("a", &["done".into()], Some(7.0));
        assert_eq!(log(&trace)[1], ("one > done".into(), Some(State::Replied)));
    }

    #[test]
    fn only_what_changed_since_a_revision_is_listed() {
        let mut trace = opened();
        trace.heard("one", START);
        trace.delegated("a", START);
        trace.spoke("Checking.");
        let seen = trace.revision();
        assert_eq!(trace.changed(seen).count(), 0);
        trace.replied("a", &["done".into()], None);
        trace.heard("two", START);
        assert_eq!(trace.changed(seen).map(|(index, _)| index).collect::<Vec<_>>(), [1, 3]);
        assert_eq!(trace.changed(0).count(), 4);
    }

    #[test]
    fn a_restored_snapshot_remembers_and_hands_off_nothing_said_before_it() {
        let mut trace = opened();
        trace.heard("one", START);
        trace.delegated("a", START);
        trace.slept(START);
        trace.heard("two", START);
        let kept = serde_json::to_string(&trace.snapshot()).unwrap();
        let mut restored = Trace::restore(serde_json::from_str(&kept).unwrap());
        assert_eq!(log(&restored), log(&trace));
        assert_eq!(restored.session_turns(), 0);
        restored.slept(START);
        assert_eq!(restored.wake(START), { trace.slept(START); trace.wake(START) });
        restored.heard("three", START);
        assert_eq!(restored.delegated("b", START).text, "three");
    }

    #[test]
    fn a_snapshot_keeps_the_newest_entries_within_its_bound_and_the_sleeps_among_them() {
        let mut trace = opened();
        let text = "x".repeat(MAX_SNAPSHOT / 4);
        for _ in 0..6 {
            trace.heard(&text, START);
            trace.slept(START);
        }
        let kept = trace.snapshot();
        assert_eq!((kept.entries.len(), kept.sleeps.iter().map(|(index, _)| *index).collect::<Vec<_>>()), (3, vec![0, 1, 2, 3]));
        assert!(serde_json::to_string(&kept).unwrap().len() < MAX_SNAPSHOT + 200);
    }

    #[test]
    fn bounded_text_keeps_the_newest_parts_and_bytes() {
        assert_eq!(bounded_text(&["aaa", "bb", "c"], 4), "bb\nc");
        assert_eq!(bounded_text(&["abcdef"], 3), "def");
        assert_eq!(bounded_text(&["aé"], 2), "é");
        assert_eq!(bounded_text(&["éa"], 2), "a");
        assert_eq!(bounded_text(&[], 5), "");
    }
}
