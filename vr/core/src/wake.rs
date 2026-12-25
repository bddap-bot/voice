use base64::Engine;
use serde::Deserialize;

/// The samples each step takes: 80 ms.
pub const CHUNK: usize = 1280;
/// The embeddings a head scores, and the width of one.
pub const WINDOW: usize = 16;
pub const WIDTH: usize = 96;
/// The samples before a chunk that its mel frames also cover.
pub const CONTEXT: usize = 480;
pub const BINS: usize = 32;
pub const FRAMES: usize = 76;
/// The chunks a wake rests for: 2 s.
const REFRACTORY: u32 = 25;

/// The openWakeWord front end over one stream, whose two models its caller runs in turn: `heard` gives the mel model's input, `mel` the embedding model's, and `embedded` the window a head scores.
pub struct Features {
    audio: Vec<f32>,
    frames: Vec<f32>,
    filled: usize,
    embeddings: Vec<f32>,
    count: usize,
}

impl Default for Features {
    fn default() -> Features {
        Features { audio: vec![0.0; CONTEXT + CHUNK], frames: vec![0.0; FRAMES * BINS], filled: 0, embeddings: vec![0.0; WINDOW * WIDTH], count: 0 }
    }
}

impl Features {
    pub fn heard(&mut self, chunk: &[f32]) -> &[f32] {
        self.audio.copy_within(CHUNK.., 0);
        for (slot, sample) in self.audio[CONTEXT..].iter_mut().zip(chunk) {
            *slot = sample * 32767.0;
        }
        &self.audio
    }

    pub fn mel(&mut self, raw: &[f32]) -> Option<&[f32]> {
        self.frames.copy_within(raw.len().., 0);
        for (slot, value) in self.frames[FRAMES * BINS - raw.len()..].iter_mut().zip(raw) {
            *slot = value / 10.0 + 2.0;
        }
        self.filled = FRAMES.min(self.filled + raw.len() / BINS);
        (self.filled == FRAMES).then_some(&self.frames[..])
    }

    pub fn embedded(&mut self, embedding: &[f32]) -> Option<&[f32]> {
        self.embeddings.copy_within(WIDTH.., 0);
        self.embeddings[(WINDOW - 1) * WIDTH..].copy_from_slice(embedding);
        self.count = WINDOW.min(self.count + 1);
        (self.count == WINDOW).then_some(&self.embeddings[..])
    }
}

/// A head as its file holds it.
#[derive(Deserialize)]
pub struct Stored {
    phrase: String,
    threshold: f32,
    mean: String,
    scale: String,
    w1: String,
    b1: String,
    w2: String,
    b2: f32,
}

pub struct Head {
    pub threshold: f32,
    mean: Vec<f32>,
    scale: Vec<f32>,
    w1: Vec<f32>,
    b1: Vec<f32>,
    w2: Vec<f32>,
    b2: f32,
}

fn floats(encoded: &str) -> Vec<f32> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).unwrap_or_default();
    bytes.chunks_exact(4).map(|chunk| f32::from_le_bytes(chunk.try_into().unwrap())).collect()
}

impl Head {
    pub fn parse(bytes: &[u8], phrase: &str) -> Result<Head, String> {
        Head::new(serde_json::from_slice(bytes).map_err(|error| format!("invalid wake model: {error}"))?, phrase)
    }

    /// The head `scripts/wake.mjs` trained for `phrase`.
    pub fn new(stored: Stored, phrase: &str) -> Result<Head, String> {
        if stored.phrase != phrase {
            return Err(format!("the wake model listens for {:?}, not {phrase:?}", stored.phrase));
        }
        let head = Head { threshold: stored.threshold, mean: floats(&stored.mean), scale: floats(&stored.scale), w1: floats(&stored.w1), b1: floats(&stored.b1), w2: floats(&stored.w2), b2: stored.b2 };
        let inputs = WINDOW * WIDTH;
        let sized = head.mean.len() == inputs && head.scale.len() == inputs && !head.b1.is_empty() && head.w1.len() == head.b1.len() * inputs && head.w2.len() == head.b1.len();
        if !sized || !head.b2.is_finite() || !(head.threshold > 0.0 && head.threshold < 1.0) {
            return Err("invalid wake model".into());
        }
        Ok(head)
    }

    pub fn score(&self, window: &[f32]) -> f32 {
        let mut logit = self.b2;
        for (unit, (bias, weight)) in self.b1.iter().zip(&self.w2).enumerate() {
            let row = &self.w1[unit * window.len()..(unit + 1) * window.len()];
            let sum = bias + row.iter().zip(window).zip(self.mean.iter().zip(&self.scale)).map(|((w, x), (mean, scale))| w * (x - mean) * scale).sum::<f32>();
            if sum > 0.0 {
                logit += weight * sum;
            }
        }
        1.0 / (1.0 + (-logit).exp())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Heard {
    Wake(f32),
    Miss(f32),
}

/// A wake at the threshold, then a rest; an episode that peaks between half the threshold and it is one miss.
pub struct Decision {
    threshold: f32,
    rest: u32,
    peak: f32,
}

impl Decision {
    pub fn new(threshold: f32) -> Decision {
        Decision { threshold, rest: 0, peak: 0.0 }
    }

    pub fn decide(&mut self, score: f32) -> Option<Heard> {
        if self.rest > 0 {
            self.rest -= 1;
            return None;
        }
        if score >= self.threshold {
            self.rest = REFRACTORY;
            self.peak = 0.0;
            return Some(Heard::Wake(score));
        }
        if score >= self.threshold / 2.0 {
            self.peak = self.peak.max(score);
            return None;
        }
        (self.peak > 0.0).then(|| Heard::Miss(std::mem::take(&mut self.peak)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{identity, includes_phrase, page_wake_phrase};

    const DEMO: &[u8] = include_bytes!("../../../scripts/wake-demo.json");

    #[test]
    fn the_overlay_and_the_page_listen_for_different_phrases() {
        let (page, overlay) = (&page_wake_phrase(), &identity().vr_wake_phrase);
        assert!(!includes_phrase(overlay, page) && !includes_phrase(page, overlay), "{page:?} / {overlay:?}");
    }

    #[test]
    fn a_model_for_another_phrase_or_with_unusable_numbers_is_refused() {
        assert!(Head::parse(DEMO, &page_wake_phrase()).is_ok());
        assert!(Head::parse(DEMO, &identity().vr_wake_phrase).err().unwrap().contains("listens for"));
        assert!(Head::parse(br#"{"phrase":"x","threshold":0.5,"mean":"","scale":"","w1":"","b1":"","w2":"","b2":0}"#, "x").is_err());
        for (threshold, b2) in [(1.0, 0.0), (0.5, f32::INFINITY)] {
            let stored = Stored { threshold, b2, ..serde_json::from_slice(DEMO).unwrap() };
            assert!(Head::new(stored, &page_wake_phrase()).is_err(), "{threshold} {b2}");
        }
    }

    #[test]
    fn a_head_scores_the_standardized_window_through_one_hidden_layer() {
        let inputs = WINDOW * WIDTH;
        let head = Head { threshold: 0.5, mean: vec![1.0; inputs], scale: vec![2.0; inputs], w1: [vec![0.001; inputs], vec![-0.001; inputs]].concat(), b1: vec![0.5, 0.25], w2: vec![2.0, 3.0], b2: -1.0 };
        let hidden = 0.5 + inputs as f64 * 0.001;
        assert!((head.score(&vec![1.5; inputs]) as f64 - 1.0 / (1.0 + (1.0 - 2.0 * hidden).exp())).abs() < 1e-5);
    }

    #[test]
    fn features_pass_int16_scaled_audio_with_context_and_slide_one_embedding_per_chunk() {
        let mut features = Features::default();
        let mut windows = Vec::new();
        for index in 1..=30 {
            let audio = features.heard(&[index as f32 / 1000.0; CHUNK]);
            assert_eq!((audio.len(), audio[0], audio[CONTEXT + CHUNK - 1]), (CONTEXT + CHUNK, (index - 1) as f32 / 1000.0 * 32767.0, index as f32 / 1000.0 * 32767.0));
            let raw = vec![audio[CONTEXT + CHUNK - 1] * 10.0; 8 * BINS];
            let last = features.mel(&raw).map(|frames| frames[FRAMES * BINS - 1]);
            windows.push(last.and_then(|last| features.embedded(&[last; WIDTH]).map(<[f32]>::to_vec)));
        }
        assert_eq!(windows.iter().position(Option::is_some), Some(9 + WINDOW - 1));
        let window = windows[29].as_ref().unwrap();
        let heard = |index: usize| index as f32 / 1000.0 * 32767.0 + 2.0;
        assert!((window[WINDOW * WIDTH - 1] - heard(30)).abs() < 1e-3 && (window[0] - heard(30 - WINDOW + 1)).abs() < 1e-3);
    }

    #[test]
    fn a_wake_rests_before_the_next_and_a_rising_miss_reports_its_peak() {
        let mut decision = Decision::new(0.9);
        assert_eq!(decision.decide(0.2), None);
        assert_eq!(decision.decide(0.45), None, "the miss level is inclusive");
        assert_eq!(decision.decide(0.7), None);
        assert_eq!(decision.decide(0.6), None);
        assert_eq!(decision.decide(0.1), Some(Heard::Miss(0.7)));
        assert_eq!(decision.decide(0.1), None);
        assert_eq!(decision.decide(0.6), None);
        assert_eq!(decision.decide(0.9), Some(Heard::Wake(0.9)), "the threshold is inclusive");
        for _ in 0..REFRACTORY {
            assert_eq!(decision.decide(0.99), None);
        }
        assert_eq!(decision.decide(0.1), None, "a wake ends its episode without a miss");
        assert_eq!(decision.decide(0.99), Some(Heard::Wake(0.99)));
    }
}
