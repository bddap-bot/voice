use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::Deserialize;
use tract_onnx::prelude::*;
use unicode_normalization::UnicodeNormalization;
pub use voice_core::action::{Action, Kind};
use voice_core::action::{examples, Asked, LABELS};
use voice_core::hub::Cue;

const MAX_TOKENS: usize = 512;

/// The gestures speech can call for; each is a clip of the same name in the catalog.
pub fn gestures() -> impl Iterator<Item = &'static str> {
    LABELS.iter().filter(|label| label.kind == Kind::Gesture).map(|label| label.name)
}

/// The embedding model's BERT tokenizer: BertNormalizer, BertPreTokenizer, WordPiece, then `[CLS] … [SEP]`.
struct Tokenizer {
    vocab: HashMap<String, i64>,
    words: Regex,
    unknown: i64,
    first: i64,
    last: i64,
}

#[derive(Deserialize)]
struct TokenizerFile {
    model: WordPiece,
}

#[derive(Deserialize)]
struct WordPiece {
    vocab: HashMap<String, i64>,
}

const PUNCTUATION: &str = r"\p{P}\x21-\x2F\x3A-\x40\x5B-\x60\x7B-\x7E";

impl Tokenizer {
    fn parse(bytes: &[u8]) -> Result<Tokenizer, String> {
        let file: TokenizerFile = serde_json::from_slice(bytes).map_err(|error| format!("tokenizer: {error}"))?;
        let id = |token: &str| file.model.vocab.get(token).copied().ok_or(format!("tokenizer: no {token}"));
        Ok(Tokenizer { unknown: id("[UNK]")?, first: id("[CLS]")?, last: id("[SEP]")?, words: Regex::new(&format!(r"[^\s{PUNCTUATION}]+|[{PUNCTUATION}]")).unwrap(), vocab: file.model.vocab })
    }

    fn normalize(text: &str) -> String {
        static CONTROL: OnceLock<Regex> = OnceLock::new();
        let control = CONTROL.get_or_init(|| Regex::new(r"^[\p{Cc}\p{Cf}\p{Co}]$").unwrap());
        let mut clean = String::new();
        for char in text.chars() {
            let mut buffer = [0; 4];
            let single = char.encode_utf8(&mut buffer);
            if char == '\0' || char == '\u{FFFD}' || (!matches!(char, '\t' | '\n' | '\r') && control.is_match(single)) {
                continue;
            }
            if char.is_whitespace() {
                clean.push(' ');
            } else if matches!(char as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF) {
                clean.extend([' ', char, ' ']);
            } else {
                clean.push(char);
            }
        }
        clean.to_lowercase().nfd().filter(|char| !is_nonspacing(*char)).collect()
    }

    fn ids(&self, text: &str) -> Vec<i64> {
        let normal = Self::normalize(text);
        let mut ids = vec![self.first];
        for word in self.words.find_iter(normal.trim()).map(|found| found.as_str()) {
            ids.extend(self.pieces(word));
        }
        ids.truncate(MAX_TOKENS - 1);
        ids.push(self.last);
        ids
    }

    fn pieces(&self, word: &str) -> Vec<i64> {
        let chars: Vec<char> = word.chars().collect();
        if chars.len() > 100 {
            return vec![self.unknown];
        }
        let mut pieces = Vec::new();
        let mut start = 0;
        while start < chars.len() {
            let found = (start + 1..=chars.len()).rev().find_map(|end| {
                let piece: String = chars[start..end].iter().collect();
                let piece = if start > 0 { format!("##{piece}") } else { piece };
                self.vocab.get(&piece).map(|&id| (id, end))
            });
            let Some((id, end)) = found else { return vec![self.unknown] };
            pieces.push(id);
            start = end;
        }
        pieces
    }
}

fn is_nonspacing(char: char) -> bool {
    static MARK: OnceLock<Regex> = OnceLock::new();
    let mut buffer = [0; 4];
    MARK.get_or_init(|| Regex::new(r"^\p{Mn}$").unwrap()).is_match(char.encode_utf8(&mut buffer))
}

type Plan = TypedSimplePlan<TypedModel>;

/// Plans kept for recent token counts; each costs about 13 MB.
const PLANS: usize = 4;

/// The quantized sentence model, mean-pooled and normalized, one text at a time.
/// The model's integer kernels are only planned for a fixed token count, so each count gets its own plan.
struct Embedder {
    tokenizer: Tokenizer,
    model: TypedModel,
    inputs: Vec<String>,
    plans: Mutex<VecDeque<(usize, Arc<Plan>)>>,
}

impl Embedder {
    fn load(directory: &Path) -> Result<Embedder, String> {
        let read = |name: &str| std::fs::read(directory.join(name)).map_err(|error| format!("{}: {error}", directory.join(name).display()));
        let tokenizer = Tokenizer::parse(&read("tokenizer.json")?)?;
        let failed = |error: TractError| format!("action model: {error}");
        let model = tract_onnx::onnx().model_for_read(&mut &read("model_quantized.onnx")?[..]).and_then(|model| model.into_typed()?.into_decluttered()).map_err(failed)?;
        let inputs = model.input_outlets().map_err(failed)?.iter().map(|outlet| model.node(outlet.node).name.clone()).collect();
        Ok(Embedder { tokenizer, model, inputs, plans: Mutex::default() })
    }

    fn plan(&self, count: usize) -> Result<Arc<Plan>, String> {
        let mut plans = self.plans.lock().unwrap();
        if let Some(at) = plans.iter().position(|(known, _)| *known == count) {
            let entry = plans.remove(at).unwrap();
            plans.push_front(entry);
            return Ok(plans[0].1.clone());
        }
        let failed = |error: TractError| format!("action model: {error}");
        let values = SymbolValues::default().with(&self.model.symbols.sym("batch_size"), 1).with(&self.model.symbols.sym("sequence_length"), count as i64);
        let plan = Arc::new(self.model.concretize_dims(&values).and_then(|model| model.into_optimized()?.into_runnable()).map_err(failed)?);
        plans.push_front((count, plan.clone()));
        plans.truncate(PLANS);
        Ok(plan)
    }

    fn embed(&self, text: &str) -> Result<Vec<f32>, String> {
        self.embed_ids(&self.tokenizer.ids(text))
    }

    fn embed_ids(&self, ids: &[i64]) -> Result<Vec<f32>, String> {
        let failed = |error: TractError| format!("action model: {error}");
        let count = ids.len();
        let inputs: TVec<TValue> = self
            .inputs
            .iter()
            .map(|name| {
                let values = match name.as_str() {
                    "input_ids" => ids.to_vec(),
                    "attention_mask" => vec![1; count],
                    _ => vec![0; count],
                };
                Tensor::from_shape(&[1, count], &values).map(TValue::from)
            })
            .collect::<TractResult<_>>()
            .map_err(failed)?;
        let output = self.plan(count)?.run(inputs).map_err(failed)?;
        let hidden = output[0].as_slice::<f32>().map_err(failed)?;
        let width = hidden.len() / count;
        let mut mean = vec![0.0f32; width];
        for token in hidden.chunks_exact(width) {
            for (sum, value) in mean.iter_mut().zip(token) {
                *sum += value / count as f32;
            }
        }
        let norm = mean.iter().map(|value| value * value).sum::<f32>().sqrt().max(1e-12);
        Ok(mean.into_iter().map(|value| value / norm).collect())
    }
}

struct Classifier {
    embedder: Embedder,
    centroids: voice_core::action::Classifier,
}

impl Classifier {
    fn load(directory: &Path) -> Result<Classifier, String> {
        let embedder = Embedder::load(directory)?;
        let examples: Vec<Vec<i64>> = examples().map(|example| embedder.tokenizer.ids(example)).collect();
        // By length, so each length's plan is made once.
        let mut order: Vec<usize> = (0..examples.len()).collect();
        order.sort_by_key(|&at| examples[at].len());
        let mut vectors = vec![Vec::new(); examples.len()];
        for at in order {
            vectors[at] = embedder.embed_ids(&examples[at])?;
        }
        Ok(Classifier { centroids: voice_core::action::Classifier::new(&vectors), embedder })
    }

    fn decide(&self, sentence: &str) -> Result<Action, String> {
        self.centroids.decide(sentence, |sentence| self.embedder.embed(sentence))
    }
}

/// The figure's actions, decided on a thread of their own.
pub struct Actions {
    actions: voice_core::action::Actions,
    requests: Sender<Asked>,
    decisions: Receiver<(u32, Action)>,
}

fn serve(load: impl FnOnce() -> Result<Classifier, String>, requests: Receiver<Asked>, decisions: Sender<(u32, Action)>) {
    let mut classifier = None;
    let mut load = Some(load);
    for Asked { epoch, sentence } in requests {
        if let Some(load) = load.take() {
            let started = Instant::now();
            match load() {
                Ok(loaded) => {
                    tracing::info!("action classifier loaded in {:.1} s", started.elapsed().as_secs_f32());
                    classifier = Some(loaded);
                }
                Err(error) => tracing::warn!("speech-driven actions are off: {error}"),
            }
        }
        let Some(classifier) = &classifier else { continue };
        match classifier.decide(&sentence) {
            Ok(action) => {
                if decisions.send((epoch, action)).is_err() {
                    return;
                }
            }
            Err(error) => tracing::warn!("{error}"),
        }
    }
}

/// Where the bundle or the build put the embedding model and its tokenizer.
fn model_directory() -> Result<PathBuf, String> {
    std::env::var_os("VOICE_VR_ACTION_MODEL").map(PathBuf::from).ok_or_else(|| "VOICE_VR_ACTION_MODEL is not set".into())
}

impl Actions {
    pub fn start() -> Actions {
        let (requests, served) = mpsc::channel();
        let (decided, decisions) = mpsc::channel();
        std::thread::spawn(move || serve(|| Classifier::load(&model_directory()?), served, decided));
        Actions { actions: Default::default(), requests, decisions }
    }

    /// Follows what the figure says.
    pub fn cue(&mut self, cue: &Cue) {
        for asked in self.actions.cue(cue) {
            let _ = self.requests.send(asked);
        }
    }

    pub fn reset(&mut self) {
        self.actions.reset();
    }

    pub fn take(&mut self, now: Duration) -> Option<Action> {
        for (epoch, action) in self.decisions.try_iter() {
            self.actions.decided(epoch, action);
        }
        self.actions.take(now)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// `text` to the ids `tokenizers` gives it with the model's tokenizer.json.
    const TOKENS: &[(&str, &[i64])] = &[
        ("I'm neutral.", &[101, 1045, 1005, 1049, 8699, 1012, 102]),
        ("I cannot stop giggling at that.", &[101, 1045, 3685, 2644, 21783, 2012, 2008, 1012, 102]),
        ("I am contemplating a different solution.", &[101, 1045, 2572, 25247, 1037, 2367, 5576, 1012, 102]),
        ("Café naïveté, señor — 42%?", &[101, 7668, 15743, 2618, 1010, 12411, 2953, 1517, 4413, 1003, 1029, 102]),
        ("你好, friend.", &[101, 100, 100, 1010, 2767, 1012, 102]),
    ];

    #[test]
    fn the_tokenizer_gives_the_models_ids() {
        let tokenizer = Tokenizer::parse(&std::fs::read(model_directory().unwrap().join("tokenizer.json")).unwrap()).unwrap();
        for (text, ids) in TOKENS {
            assert_eq!(tokenizer.ids(text), *ids, "{text}");
        }
    }

    #[test]
    fn short_sentences_reach_their_actions() {
        let classifier = Classifier::load(&model_directory().unwrap()).unwrap();
        for (sentence, kind, name) in [
            ("Yes.", Kind::Gesture, "nod"), ("No idea.", Kind::Gesture, "shrug"), ("Hmm.", Kind::Mood, "thinking"), ("Happy.", Kind::Mood, "pleased"), ("Sad.", Kind::Mood, "sad"),
            ("Angry.", Kind::Mood, "angry"), ("Relaxed.", Kind::Mood, "relaxed"), ("Surprised.", Kind::Mood, "surprised"), ("I'm neutral.", Kind::Mood, "neutral"), ("Let me sit down.", Kind::None, "neutral"),
        ] {
            let action = classifier.decide(sentence).unwrap();
            assert_eq!((action.kind, action.name), (kind, name), "{sentence}");
        }
    }

    #[test]
    fn every_action_is_reached_by_one_of_its_sentences_and_most_sentences_reach_theirs() {
        let sentences: Vec<(String, String, String)> = serde_json::from_str(include_str!("../../test/fixtures/action-sentences.json")).unwrap();
        let classifier = Classifier::load(&model_directory().unwrap()).unwrap();
        let mut reached: HashMap<(&str, &str), usize> = HashMap::new();
        for (kind, name, sentence) in &sentences {
            let action = classifier.decide(sentence).unwrap();
            let hit = serde_json::to_value(action.kind).unwrap() == kind.as_str() && action.name == name;
            *reached.entry((kind, name)).or_default() += hit as usize;
        }
        assert!(reached.values().all(|&hits| hits > 0), "{reached:?}");
        assert!(reached.values().sum::<usize>() * 4 >= sentences.len() * 3, "{reached:?}");
    }

    /// Live's words as the overlay received them, asked for a little wave.
    pub const WAVE: &[&str] = &[" Sure,", " asking.", " Hi there", "!", " Here's", " a little", " wave", " for you", "."];

    /// The actions decided on, in order.
    pub fn replay(deltas: &[&str]) -> Vec<Action> {
        let mut actions = Actions::start();
        let mut sentences = voice_core::action::Actions::default();
        let mut expected = 0;
        for delta in deltas {
            let cue = Cue::Word { word: delta.to_string(), first: true };
            expected += sentences.cue(&cue).len();
            actions.cue(&cue);
        }
        let (mut decided, mut now) = (Vec::new(), Duration::ZERO);
        let deadline = Instant::now() + Duration::from_secs(120);
        while decided.len() < expected && Instant::now() < deadline {
            now += Duration::from_secs(1);
            match actions.take(now) {
                Some(action) => decided.push(action),
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        decided
    }

    #[test]
    fn each_sentence_of_a_recorded_transcript_is_decided_in_order() {
        let decided = replay(WAVE);
        assert_eq!(decided.iter().map(|action| action.sentence.as_str()).collect::<Vec<_>>(), ["Sure, asking.", "Hi there!", "Here's a little wave for you."]);
        assert_eq!(decided[1].name, "wave");
    }
}
