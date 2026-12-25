use std::collections::VecDeque;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::hub::Cue;
use crate::speaker::{mean, normalized, similarity};

/// The sentence model behind the actions: mean-pooled, normalized, one text at a time.
pub const MODEL: &str = "Xenova/all-MiniLM-L6-v2";
/// The shortest time between two actions.
const MINIMUM: Duration = Duration::from_millis(900);

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    None,
    Gesture,
    Mood,
}

pub struct Label {
    pub kind: Kind,
    pub name: &'static str,
    pub examples: &'static [&'static str],
}

/// Each action a sentence can call for, by sentences that do. A gesture is a clip of the same name in the catalog.
pub const LABELS: &[Label] = &[
    Label { kind: Kind::None, name: "neutral", examples: &["the available colors are red, green, and blue", "the choices are small, medium, and large", "the expressions include happy, sad, angry, and surprised", "the list includes alpha, beta, gamma, and delta", "first is setup, second is execution, and third is review"] },
    Label { kind: Kind::Gesture, name: "nod", examples: &["yes, I agree completely", "that conclusion is correct", "absolutely, you have my approval", "I concur with that", "please proceed with the plan"] },
    Label { kind: Kind::Gesture, name: "shrug", examples: &["I do not know", "it could be either way", "I have no preference"] },
    Label { kind: Kind::Gesture, name: "think", examples: &["let me reason about this", "I need to consider the options", "give me a moment to work it out"] },
    Label { kind: Kind::Gesture, name: "wave", examples: &["hello, good to see you", "goodbye, see you later", "welcome"] },
    Label { kind: Kind::Gesture, name: "no", examples: &["no, I disagree with that", "that is not correct", "I have to reject that idea"] },
    Label { kind: Kind::Gesture, name: "laugh", examples: &["that made me burst out laughing", "I cannot stop laughing at that", "I laughed out loud when I heard that"] },
    Label { kind: Kind::Gesture, name: "clap", examples: &["that deserves a round of applause", "let us applaud that achievement", "I am clapping for that performance"] },
    Label { kind: Kind::Gesture, name: "bow", examples: &["I am honored to meet you", "thank you with my deepest respect", "please accept my respectful greeting"] },
    Label { kind: Kind::Gesture, name: "thumbs-up", examples: &["that gets a big thumbs up from me", "what an emphatic sign of success", "this result earns the strongest endorsement"] },
    Label { kind: Kind::Gesture, name: "stretch", examples: &["I need to stretch after sitting so long", "let me loosen up my stiff shoulders", "time to take a quick stretch break"] },
    Label { kind: Kind::Gesture, name: "look-around", examples: &["let me look around the room", "I am checking what is around us", "let me survey our surroundings"] },
    Label { kind: Kind::Mood, name: "neutral", examples: &["I feel neutral", "I have no particular emotion", "my expression is neutral"] },
    Label { kind: Kind::Mood, name: "apologetic", examples: &["I am sorry", "please forgive my mistake", "that was my fault"] },
    Label { kind: Kind::Mood, name: "surprised", examples: &["that is completely unexpected", "what an astonishing result", "I cannot believe it"] },
    Label { kind: Kind::Mood, name: "amused", examples: &["that is hilarious", "what a funny joke", "this makes me laugh"] },
    Label { kind: Kind::Mood, name: "pleased", examples: &["I am delighted with the result", "excellent work", "this turned out wonderfully", "I feel happy today"] },
    Label { kind: Kind::Mood, name: "sad", examples: &["I feel sad about what happened", "this news has left me unhappy", "I am feeling down today"] },
    Label { kind: Kind::Mood, name: "angry", examples: &["I am angry about what happened", "this situation makes me furious", "I feel upset and mad"] },
    Label { kind: Kind::Mood, name: "puzzled", examples: &["I do not understand this", "this is confusing", "that does not make sense"] },
    Label { kind: Kind::Mood, name: "skeptical", examples: &["I am not convinced", "that claim seems doubtful", "I question whether that is true"] },
    Label { kind: Kind::Mood, name: "thinking", examples: &["I am considering the problem", "let me think this through", "perhaps there is another approach"] },
    Label { kind: Kind::Mood, name: "alert", examples: &["please be careful", "this is an urgent warning", "watch out for danger"] },
    Label { kind: Kind::Mood, name: "sleepy", examples: &["I am exhausted and need sleep", "I feel drowsy", "it is time to rest"] },
    Label { kind: Kind::Mood, name: "relaxed", examples: &["I feel relaxed and at ease", "everything feels calm and peaceful", "I can finally unwind"] },
    Label { kind: Kind::Mood, name: "curious", examples: &["I wonder how that works", "why did this happen", "I would like to learn more"] },
];

/// One decision, on the sentence that called for it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Action {
    pub kind: Kind,
    pub name: &'static str,
    pub score: f32,
    pub sentence: String,
}

/// Every label's examples in turn, whose embeddings `Classifier::new` takes.
pub fn examples() -> impl Iterator<Item = &'static str> {
    LABELS.iter().flat_map(|label| label.examples.iter().copied())
}

/// Whether the sentence speaks of a posture, which the puppet takes only from the conversation's state.
pub fn posture(sentence: &str) -> bool {
    let words: Vec<String> = sentence.split(|char: char| !char.is_ascii_alphanumeric() && char != '_').filter(|word| !word.is_empty()).map(str::to_ascii_lowercase).collect();
    words.iter().any(|word| matches!(word.as_str(), "sit" | "sitting" | "stand" | "standing")) || sentence.to_ascii_lowercase().match_indices("back up").any(|(at, found)| {
        let word = |char: Option<char>| char.is_some_and(|char| char.is_ascii_alphanumeric() || char == '_');
        !word(sentence[..at].chars().next_back()) && !word(sentence[at + found.len()..].chars().next())
    })
}

/// Decides on the label whose examples' mean embedding lies nearest the sentence's.
pub struct Classifier {
    centroids: Vec<Vec<f32>>,
}

impl Classifier {
    /// From the embedding of each of `examples`, in their order.
    pub fn new(embeddings: &[Vec<f32>]) -> Classifier {
        let mut rest = embeddings;
        let centroids = LABELS.iter().map(|label| {
            let (own, after) = rest.split_at(label.examples.len());
            rest = after;
            mean(own)
        }).collect();
        Classifier { centroids }
    }

    /// `embed` runs the model unless the sentence speaks of a posture.
    pub fn decide<E>(&self, sentence: &str, embed: impl FnOnce(&str) -> Result<Vec<f32>, E>) -> Result<Action, E> {
        let (label, score) = if posture(sentence) {
            (&LABELS[0], 1.0)
        } else {
            let vector = normalized(&embed(sentence)?);
            LABELS.iter().zip(&self.centroids).map(|(label, centroid)| (label, similarity(&vector, centroid))).reduce(|best, next| if next.1 > best.1 { next } else { best }).unwrap()
        };
        Ok(Action { kind: label.kind, name: label.name, score, sentence: sentence.to_owned() })
    }
}

/// A sentence to decide on; one asked before a reset is answered to no effect.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Asked {
    pub epoch: u32,
    pub sentence: String,
}

/// The figure's actions as its speech plays: completed sentences go out to be decided on, and the decisions come back spaced.
#[derive(Default)]
pub struct Actions {
    spoken: String,
    epoch: u32,
    decided: VecDeque<Action>,
    next: Duration,
}

impl Actions {
    /// Follows what plays; the answer is the sentences it completed.
    pub fn cue(&mut self, cue: &Cue) -> Vec<Asked> {
        match cue {
            Cue::Word { word, first: true } => self.spoke(word),
            Cue::Word { word, first: false } => self.spoke(&format!(" {word}")),
            Cue::End => self.spoke("."),
            Cue::Cut => {
                self.reset();
                Vec::new()
            }
        }
    }

    fn spoke(&mut self, delta: &str) -> Vec<Asked> {
        self.spoken.push_str(delta);
        let (sentences, rest) = completed_sentences(&self.spoken);
        let asked = sentences.into_iter().filter(|sentence| sentence.contains(|char: char| !ends(char) && !char.is_whitespace())).map(|sentence| Asked { epoch: self.epoch, sentence: sentence.trim().to_owned() }).collect();
        self.spoken = rest.to_owned();
        asked
    }

    /// Takes a decision on an asked sentence, in the order they were asked.
    pub fn decided(&mut self, epoch: u32, action: Action) {
        if epoch == self.epoch {
            self.decided.push_back(action);
        }
    }

    /// Drops what is unspoken, undecided or not yet acted on.
    pub fn reset(&mut self) {
        *self = Actions { epoch: self.epoch + 1, ..Actions::default() };
    }

    /// The action to do now, if one has come due.
    pub fn take(&mut self, now: Duration) -> Option<Action> {
        let action = if now >= self.next { self.decided.pop_front() } else { None };
        if action.is_some() {
            self.next = now + MINIMUM;
        }
        action
    }

    /// When `take` next has an action.
    pub fn due(&self) -> Option<Duration> {
        (!self.decided.is_empty()).then_some(self.next)
    }
}

fn ends(char: char) -> bool {
    matches!(char, '.' | '!' | '?')
}

fn completed_sentences(text: &str) -> (Vec<&str>, &str) {
    let mut sentences = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(ends) {
        let end = rest[at..].find(|char| !ends(char)).map_or(rest.len(), |length| at + length);
        sentences.push(&rest[..end]);
        rest = &rest[end..];
    }
    (sentences, rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(sentence: &str) -> Action {
        Action { kind: Kind::None, name: "neutral", score: 1.0, sentence: sentence.into() }
    }

    fn sentences(asked: Vec<Asked>) -> Vec<String> {
        asked.into_iter().map(|asked| asked.sentence).collect()
    }

    #[test]
    fn a_sentence_is_asked_about_once_it_completes() {
        let mut actions = Actions::default();
        assert!(actions.spoke("First sen").is_empty());
        assert_eq!(sentences(actions.spoke("tence. Second")), ["First sentence."]);
        assert_eq!(sentences(actions.spoke("?! .. Third…")), ["Second?!"]);
        assert_eq!(sentences(actions.spoke(".")), ["Third…."]);
    }

    #[test]
    fn played_words_join_with_spaces_and_the_end_of_speech_completes_the_last_sentence() {
        let mut actions = Actions::default();
        assert!(actions.cue(&Cue::Word { word: "All".into(), first: true }).is_empty());
        assert!(actions.cue(&Cue::Word { word: "done".into(), first: false }).is_empty());
        assert_eq!(sentences(actions.cue(&Cue::End)), ["All done."]);
    }

    #[test]
    fn decisions_are_spaced_and_a_reset_drops_them_with_those_still_out() {
        let mut actions = Actions::default();
        let start = Duration::from_secs(5);
        let asked = actions.spoke("Yes. No idea. Hm");
        assert_eq!((actions.due(), actions.take(start)), (None, None));
        for asked in &asked {
            actions.decided(asked.epoch, action(&asked.sentence));
        }
        assert_eq!(actions.take(start), Some(action("Yes.")));
        assert_eq!((actions.take(start + MINIMUM / 2), actions.due()), (None, Some(start + MINIMUM)));
        assert_eq!(actions.take(start + MINIMUM), Some(action("No idea.")));
        let late = actions.spoke("m.").remove(0);
        actions.reset();
        actions.decided(late.epoch, action(&late.sentence));
        assert_eq!((actions.due(), sentences(actions.spoke("Okay."))), (None, vec!["Okay.".into()]));
    }

    #[test]
    fn the_nearest_labels_mean_decides_and_a_posture_never_asks_the_model() {
        let unit = |at: usize| (0..LABELS.len()).map(|index| (index == at) as u8 as f32).collect::<Vec<_>>();
        let embeddings: Vec<Vec<f32>> = LABELS.iter().enumerate().flat_map(|(index, label)| label.examples.iter().map(move |_| unit(index))).collect();
        assert_eq!(embeddings.len(), examples().count());
        let classifier = Classifier::new(&embeddings);
        for (index, label) in LABELS.iter().enumerate() {
            let mut near = unit(index);
            near[(index + 1) % LABELS.len()] = 0.5;
            let action = classifier.decide::<()>("So.", |_| Ok(near)).unwrap();
            assert_eq!((action.kind, action.name), (label.kind, label.name));
        }
        assert_eq!(classifier.decide("So.", |_| Err("no model")), Err("no model"));
        for sentence in ["Let me sit down.", "I am STANDING up now.", "Back up a bit.", "Let us back up."] {
            assert_eq!(classifier.decide("Please sit.", |_| Err(())).unwrap().kind, Kind::None);
            assert!(posture(sentence), "{sentence}");
        }
        for sentence in ["I understand.", "Visit the site.", "The backups ran.", "A setback upset us.", "The feedback up there is good."] {
            assert!(!posture(sentence), "{sentence}");
        }
    }
}
