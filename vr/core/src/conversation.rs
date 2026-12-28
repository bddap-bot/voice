use serde::{Deserialize, Serialize};

use crate::identity::{before_name_call, identity, without_trailing_phrase};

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

/// What a delegation hands the hub.
#[derive(Debug, PartialEq)]
pub struct Delegation {
    pub text: String,
    pub context: Vec<Turn>,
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
    /// The entry count at the last delegation or sleep; user turns from here on are the next delegation's text.
    pending_from: usize,
    /// The reply being spoken, while more of its words may follow.
    open: Option<usize>,
}

/// What outlives a page: the newest entries.
#[derive(Serialize, Deserialize)]
pub struct Snapshot {
    entries: Vec<Entry>,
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
        Snapshot { entries: self.entries().skip(self.entries.len() - kept).cloned().collect() }
    }

    pub fn restore(snapshot: Snapshot) -> Trace {
        let mut trace = Trace::default();
        for entry in snapshot.entries {
            trace.put(entry);
        }
        trace.clear_pending();
        trace
    }

    /// The user finished a turn.
    pub fn heard(&mut self, text: &str) {
        self.open = None;
        self.put(Entry::Turn(Turn { speaker: Speaker::User, text: text.to_owned() }));
    }

    /// More of the reply being spoken was heard.
    pub fn spoke(&mut self, delta: &str) {
        if let Some((revision, Entry::Turn(turn))) = self.open.map(|at| &mut self.entries[at]) {
            turn.text.push_str(delta);
            self.revision += 1;
            *revision = self.revision;
        } else {
            self.open = Some(self.entries.len());
            self.put(Entry::Turn(Turn { speaker: Speaker::Live, text: delta.to_owned() }));
        }
    }

    /// The conversation ended, and with it the wait for the replies it still owed.
    pub fn slept(&mut self) {
        self.clear_pending();
        self.revision += 1;
        for (revision, entry) in &mut self.entries {
            if let Entry::Call(Call { origin: Origin::Delegated, state: state @ State::Waiting, .. }) = entry {
                *state = State::Failed("cancelled".into());
                *revision = self.revision;
            }
        }
    }

    pub(crate) fn clear_pending(&mut self) {
        self.pending_from = self.entries.len();
        self.open = None;
    }

    /// Whether the last thing spoken to the user asked something.
    pub fn asked(&self) -> bool {
        self.entries().rev().filter_map(Entry::turn).find(|turn| turn.speaker == Speaker::Live).is_some_and(|turn| turn.text.trim_end().ends_with('?'))
    }

    /// What the user said since the last hand-off, each turn without the hand-off phrase it may end in.
    pub fn pending(&self) -> String {
        let heard: Vec<&str> = self.entries[self.pending_from..]
            .iter()
            .filter_map(|(_, entry)| entry.turn())
            .filter(|turn| turn.speaker == Speaker::User)
            .map(|turn| before_name_call(&turn.text).unwrap_or_else(|| without_trailing_phrase(&turn.text, &identity().hand_off_phrase)).trim())
            .filter(|text| !text.is_empty())
            .collect();
        bounded_text(&heard, MAX_CONTEXT)
    }

    /// Hands over the pending words as the hub request `id`, with up to a window of turns before them.
    pub fn delegated(&mut self, id: &str) -> Delegation {
        let delegation = Delegation { text: self.pending(), context: self.newest(self.pending_from, self.window) };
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
        self.open = None;
    }

    /// The newest turns within the byte bound, for whoever listens to the next.
    pub fn recent(&self) -> Vec<Turn> {
        self.newest(self.entries.len(), usize::MAX)
    }

    /// The newest `most` turns within the byte bound, without the user's from `pending_from` on.
    fn newest(&self, pending_from: usize, most: usize) -> Vec<Turn> {
        let visible: Vec<&Turn> = self.entries().enumerate().filter_map(|(index, entry)| entry.turn().filter(|turn| index < pending_from || turn.speaker == Speaker::Live)).collect();
        let mut context: Vec<Turn> = visible[visible.len().saturating_sub(most)..].iter().map(|&turn| turn.clone()).collect();
        while !context.is_empty() && serde_json::to_string(&context).unwrap().len() > MAX_CONTEXT {
            context.remove(0);
        }
        context
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window unlike the server's, so nothing passes on a number of its own.
    const WINDOW: usize = 6;

    fn texts(trace: &Trace) -> Vec<&str> {
        trace.entries().filter_map(Entry::turn).map(|turn| turn.text.as_str()).collect()
    }

    fn opened() -> Trace {
        Trace { window: WINDOW, ..Trace::default() }
    }

    fn turn(speaker: Speaker, text: &str) -> Turn {
        Turn { speaker, text: text.into() }
    }

    #[test]
    fn a_delegation_hands_over_what_was_heard_since_the_last_and_the_turns_before_it() {
        let mut trace = opened();
        trace.heard("Hello there.");
        assert_eq!(trace.delegated("a"), Delegation { text: "Hello there.".into(), context: vec![] });
        trace.spoke("Hi");
        trace.spoke(" you.");
        trace.heard("Um.");
        trace.heard("What's in the build queue right now?");
        assert_eq!(trace.delegated("a"), Delegation { text: "Um.\nWhat's in the build queue right now?".into(), context: vec![turn(Speaker::User, "Hello there."), turn(Speaker::Live, "Hi you.")] });
        assert_eq!(trace.delegated("a").text, "");
    }

    #[test]
    fn a_hand_off_phrase_or_its_near_sound_is_no_part_of_the_request() {
        let mut trace = opened();
        trace.heard("Okay.");
        trace.heard("Fly, Corvus.");
        trace.heard("Check the printer and the deck. Fly corvus");
        trace.heard("Is the backup done? Quiet, Corvus.");
        assert_eq!(trace.delegated("a").text, "Okay.\nCheck the printer and the deck.\nIs the backup done?");
    }

    #[test]
    fn each_reply_is_a_turn_of_its_own_and_so_is_what_follows_the_user() {
        let mut trace = opened();
        trace.spoke("Checking.");
        trace.hub_replied();
        trace.spoke("Four jobs.");
        trace.heard("a");
        trace.heard("b");
        trace.spoke("so");
        assert_eq!(texts(&trace), ["Checking.", "Four jobs.", "a", "b", "so"]);
    }

    #[test]
    fn a_question_stands_until_the_next_reply() {
        let mut trace = opened();
        assert!(!trace.asked());
        trace.spoke("Shall I land it?");
        trace.heard("Okay.");
        assert!(trace.asked());
        trace.spoke("Landed.");
        assert!(!trace.asked());
    }

    #[test]
    fn a_sleep_ends_the_pending_words_without_sending_them() {
        let mut trace = opened();
        trace.heard("before");
        trace.slept();
        trace.heard("after");
        assert_eq!(trace.delegated("a"), Delegation { text: "after".into(), context: vec![turn(Speaker::User, "before")] });
    }

    #[test]
    fn context_keeps_the_last_window_of_turns_within_the_byte_bound() {
        let mut trace = opened();
        for index in 0..30 {
            trace.heard(&format!("q{index}"));
            trace.spoke(&format!("a{index}"));
        }
        trace.slept();
        let context = trace.delegated("a").context;
        assert_eq!(context.len(), WINDOW);
        assert_eq!(context[0].text, format!("q{}", 30 - WINDOW / 2));
        assert_eq!(trace.recent().len(), 60);
        let mut trace = Trace { window: 10, ..Trace::default() };
        for _ in 0..4 {
            trace.heard(&"x".repeat(3000));
            trace.spoke("y");
        }
        trace.slept();
        let context = trace.delegated("a").context;
        assert!(serde_json::to_string(&context).unwrap().len() <= MAX_CONTEXT);
        assert_eq!(context.len(), 5);
        assert_eq!(trace.recent(), context);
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
        trace.heard("Is the printer busy?");
        trace.delegated("a");
        trace.spoke("Checking.");
        trace.replied("a", &["It is idle.".to_owned()], Some(5.0));
        trace.hub_replied();
        trace.spoke("It is idle.");
        trace.heard("Thanks");
        trace.replied("a", &["Bed is clear.".to_owned()], Some(9.0));
        let call = Entry::Call(Call { id: "a".into(), origin: Origin::Delegated, request: "Is the printer busy?".into(), context: vec![], state: State::Replied, replies: vec!["It is idle.".into(), "Bed is clear.".into()], timing_ms: Some(5.0) });
        assert_eq!(trace.entries().cloned().collect::<Vec<_>>(), [heard("Is the printer busy?"), call, spoke("Checking."), spoke("It is idle."), heard("Thanks")]);
    }

    #[test]
    fn a_reply_to_no_known_request_is_logged_as_a_push_that_splits_no_reply_and_an_empty_one_is_not_logged() {
        let mut trace = opened();
        trace.spoke("And the");
        trace.replied("push", &["A job finished.".into()], None);
        trace.replied("other", &[], None);
        trace.failed("other", "gone");
        trace.spoke(" deck");
        assert_eq!(log(&trace), [("And the deck".into(), None), (" > A job finished.".into(), Some(State::Replied))]);
    }

    #[test]
    fn a_failure_stays_until_a_reply_and_never_replaces_one() {
        let mut trace = opened();
        for id in ["a", "b"] {
            trace.heard("one");
            trace.delegated(id);
        }
        trace.failed("a", "hub unavailable");
        trace.replied("b", &["done".into()], None);
        trace.failed("b", "late");
        assert_eq!(log(&trace).into_iter().filter_map(|(_, state)| state).collect::<Vec<_>>(), [State::Failed("hub unavailable".into()), State::Replied]);
    }

    #[test]
    fn shared_material_hands_nothing_off() {
        let mut trace = opened();
        trace.heard("Look at");
        trace.shared("s", "a link");
        trace.heard("this");
        assert_eq!(log(&trace).into_iter().map(|(text, _)| text).collect::<Vec<_>>(), ["Look at", "a link > ", "this"]);
        assert_eq!(trace.delegated("a").text, "Look at\nthis");
    }

    #[test]
    fn a_sleep_cancels_the_delegations_still_waiting_and_a_late_reply_still_lands() {
        let mut trace = opened();
        trace.heard("one");
        trace.delegated("a");
        trace.shared("s", "a link");
        trace.slept();
        assert_eq!(log(&trace)[1..], [("one > ".into(), Some(State::Failed("cancelled".into()))), ("a link > ".into(), Some(State::Waiting))]);
        trace.replied("a", &["done".into()], Some(7.0));
        assert_eq!(log(&trace)[1], ("one > done".into(), Some(State::Replied)));
    }

    #[test]
    fn only_what_changed_since_a_revision_is_listed() {
        let mut trace = opened();
        trace.heard("one");
        trace.delegated("a");
        trace.spoke("Checking.");
        let seen = trace.revision();
        assert_eq!(trace.changed(seen).count(), 0);
        trace.replied("a", &["done".into()], None);
        trace.heard("two");
        assert_eq!(trace.changed(seen).map(|(index, _)| index).collect::<Vec<_>>(), [1, 3]);
        assert_eq!(trace.changed(0).count(), 4);
    }

    #[test]
    fn a_restored_snapshot_remembers_and_hands_off_nothing_said_before_it() {
        let mut trace = opened();
        trace.heard("one");
        trace.delegated("a");
        trace.slept();
        trace.heard("two");
        let kept = serde_json::to_string(&trace.snapshot()).unwrap();
        let mut restored = Trace::restore(serde_json::from_str(&kept).unwrap());
        assert_eq!(log(&restored), log(&trace));
        restored.heard("three");
        assert_eq!(restored.delegated("b").text, "three");
    }

    #[test]
    fn a_snapshot_keeps_the_newest_entries_within_its_bound() {
        let mut trace = opened();
        let text = "x".repeat(MAX_SNAPSHOT / 4);
        for _ in 0..6 {
            trace.heard(&text);
        }
        let kept = trace.snapshot();
        assert_eq!(kept.entries.len(), 3);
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
