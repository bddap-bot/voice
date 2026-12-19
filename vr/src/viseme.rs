//! VRChat's 15 visemes read from speech as it plays: the spectrum of short frames around each moment, a few before
//! and after it, classified by a small network that `voice-vr visemes` trains on synthesized phonemes.

#[cfg(any(test, not(target_arch = "aarch64")))]
mod phonemes;
// rustc 1.91's LLVM overflows its stack compiling the trainer for aarch64, and the headset never trains.
#[cfg(not(target_arch = "aarch64"))]
pub mod train;

use std::collections::VecDeque;
use std::sync::OnceLock;

use crate::audio::RATE;
use crate::spectrum::{triangles, Fft};

/// In the order of VRChat's `Viseme` parameter.
pub const NAMES: [&str; 15] = ["sil", "PP", "FF", "TH", "DD", "kk", "CH", "SS", "nn", "RR", "aa", "E", "ih", "oh", "ou"];
pub const AA: usize = 10;

const WINDOW: usize = 1024;
const HOP: usize = 480;
const BANDS: usize = 24;
const FEATURES: usize = BANDS + 1;
const BEFORE: usize = 3;
const AFTER: usize = 5;
const CONTEXT: usize = BEFORE + 1 + AFTER;
const INPUTS: usize = CONTEXT * FEATURES;
const HIDDEN: usize = 64;
const WEIGHTS: usize = 2 * INPUTS + HIDDEN * INPUTS + HIDDEN + NAMES.len() * HIDDEN + NAMES.len();
// The headset's build runs no tests to read weights trained for another network.
#[cfg(target_arch = "aarch64")]
const _: () = assert!(include_bytes!("../visemes/weights.bin").len() == WEIGHTS * 4, "weights.bin was trained for another network; run vr/visemes/train.sh");
/// How far past a moment's sound the estimator must have heard before it names that moment's viseme.
pub const AHEAD: usize = AFTER * HOP + WINDOW / 2;


struct Analysis {
    fft: Fft,
    hann: Vec<f64>,
    filters: Vec<(usize, Vec<f64>)>,
}

fn analysis() -> &'static Analysis {
    static ANALYSIS: OnceLock<Analysis> = OnceLock::new();
    ANALYSIS.get_or_init(|| Analysis {
        fft: Fft::new(WINDOW),
        hann: (0..WINDOW).map(|n| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * n as f64 / WINDOW as f64).cos()).collect(),
        filters: triangles(RATE as usize, WINDOW, BANDS, 100.0, 8000.0),
    })
}

/// A frame's log band energies less their mean, so its loudness reads only in the last feature, its level.
fn frame(samples: &[f32]) -> [f32; FEATURES] {
    let analysis = analysis();
    let mut re: Vec<f64> = samples.iter().zip(&analysis.hann).map(|(&sample, &weight)| sample as f64 * weight).collect();
    let mut im = vec![0.0; WINDOW];
    analysis.fft.transform(&mut re, &mut im);
    let mut out = [0.0; FEATURES];
    for (slot, (first, weights)) in out.iter_mut().zip(&analysis.filters) {
        let power: f64 = weights.iter().enumerate().map(|(index, weight)| weight * (re[first + index].powi(2) + im[first + index].powi(2))).sum();
        *slot = (power + 1e-9).ln() as f32;
    }
    let mean = out[..BANDS].iter().sum::<f32>() / BANDS as f32;
    for slot in &mut out[..BANDS] {
        *slot -= mean;
    }
    let energy = samples.iter().map(|&sample| sample as f64 * sample as f64).sum::<f64>() / WINDOW as f64;
    out[BANDS] = ((10.0 * (energy + 1e-10).log10() + 40.0) / 20.0).clamp(-2.0, 2.0) as f32;
    out
}

/// A stream's features, frame by frame, with the frames around each.
struct Frames {
    pending: Vec<f32>,
    frames: VecDeque<[f32; FEATURES]>,
    samples: usize,
}

impl Default for Frames {
    fn default() -> Frames {
        Frames { pending: Vec::new(), frames: std::iter::repeat_n(frame(&[0.0; WINDOW]), BEFORE).collect(), samples: 0 }
    }
}

impl Frames {
    /// Reads `samples` on; for each frame now heard `AHEAD` past, `each` gets the features around it and the sample at
    /// its centre.
    fn push(&mut self, samples: &[f32], mut each: impl FnMut(&[f32], usize)) {
        self.pending.extend_from_slice(samples);
        self.samples += samples.len();
        let first = self.samples - self.pending.len();
        let mut start = 0;
        while self.pending.len() - start >= WINDOW {
            self.frames.push_back(frame(&self.pending[start..start + WINDOW]));
            if self.frames.len() == CONTEXT {
                let inputs: Vec<f32> = self.frames.iter().flatten().copied().collect();
                each(&inputs, first + start + WINDOW - AHEAD);
                self.frames.pop_front();
            }
            start += HOP;
        }
        self.pending.drain(..start);
    }
}

/// The inputs' mean and spread, then one hidden layer and the output layer, each row major.
struct Network {
    mean: Vec<f32>,
    spread: Vec<f32>,
    hidden: Vec<f32>,
    hidden_bias: Vec<f32>,
    out: Vec<f32>,
    out_bias: Vec<f32>,
}

impl Network {
    fn read(bytes: &[u8]) -> Network {
        assert_eq!(bytes.len(), WEIGHTS * 4, "weights.bin was trained for another network; run vr/visemes/train.sh");
        let mut values = crate::audio::floats(bytes);
        let mut take = |count: usize| values.by_ref().take(count).collect::<Vec<f32>>();
        Network { mean: take(INPUTS), spread: take(INPUTS), hidden: take(HIDDEN * INPUTS), hidden_bias: take(HIDDEN), out: take(NAMES.len() * HIDDEN), out_bias: take(NAMES.len()) }
    }

    fn normalized(&self, inputs: &[f32]) -> Vec<f32> {
        inputs.iter().zip(&self.mean).zip(&self.spread).map(|((value, mean), spread)| (value - mean) / spread).collect()
    }

    fn forward(&self, normalized: &[f32], hidden: &mut [f32], scores: &mut [f32]) {
        for ((unit, row), bias) in hidden.iter_mut().zip(self.hidden.chunks_exact(INPUTS)).zip(&self.hidden_bias) {
            *unit = (bias + row.iter().zip(normalized).map(|(a, b)| a * b).sum::<f32>()).max(0.0);
        }
        for ((score, row), bias) in scores.iter_mut().zip(self.out.chunks_exact(HIDDEN)).zip(&self.out_bias) {
            *score = bias + row.iter().zip(hidden.iter()).map(|(a, b)| a * b).sum::<f32>();
        }
    }

    fn scores(&self, inputs: &[f32]) -> [f32; NAMES.len()] {
        let (mut hidden, mut scores) = ([0.0; HIDDEN], [0.0; NAMES.len()]);
        self.forward(&self.normalized(inputs), &mut hidden, &mut scores);
        scores
    }
}

fn best(scores: &[f32]) -> usize {
    (0..scores.len()).max_by(|&a, &b| scores[a].total_cmp(&scores[b])).unwrap()
}

fn network() -> &'static Network {
    static NETWORK: OnceLock<Network> = OnceLock::new();
    NETWORK.get_or_init(|| Network::read(include_bytes!("../visemes/weights.bin")))
}

/// The viseme of a stream's latest moment heard `AHEAD` past.
#[derive(Default)]
pub struct Visemes {
    frames: Frames,
    viseme: usize,
}

impl Visemes {
    pub fn push(&mut self, samples: &[f32]) {
        let network = network();
        let mut viseme = self.viseme;
        self.frames.push(samples, |inputs, _| viseme = best(&network.scores(inputs)));
        self.viseme = viseme;
    }

    /// Reads as silence until more is heard.
    pub fn hush(&mut self) {
        self.viseme = 0;
    }

    pub fn viseme(&self) -> usize {
        self.viseme
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::PlaybackBuffer;

    const PULL: usize = RATE as usize / 100;
    const PACKET: usize = RATE as usize / 50;

    /// Each pull's viseme with the time in the script of the last sample it played, for a script's speech arriving in
    /// real time, as a reply's does at the slowest, and played through the overlay's playback.
    fn played(samples: &[f32]) -> Vec<(Option<f64>, usize)> {
        let mut buffer = PlaybackBuffer::default();
        let (mut pushed, mut played) = (0, 0);
        let mut output = vec![0.0; PULL];
        let mut readings = Vec::new();
        while played < samples.len() {
            if readings.len() % (PACKET / PULL) == 0 && pushed < samples.len() {
                let end = (pushed + PACKET).min(samples.len());
                buffer.push(&samples[pushed..end]);
                pushed = end;
            }
            buffer.pull(&mut output);
            let next = pushed - buffer.queued();
            readings.push(((next > played).then(|| (next - 1) as f64 * 1000.0 / RATE as f64), buffer.viseme()));
            played = next;
        }
        readings
    }

    #[test]
    fn scripted_phonemes_played_reach_every_viseme_each_by_its_own_sounds() {
        let directory = std::env::var("VOICE_VR_PHONEMES").expect("VOICE_VR_PHONEMES names the scripted phonemes spoken; the Nix check sets it");
        let scripts = [include_str!("../visemes/scripted/0.pho"), include_str!("../visemes/scripted/1.pho")];
        let mut by_phoneme: std::collections::BTreeMap<String, [usize; NAMES.len()]> = Default::default();
        let mut reached = [false; NAMES.len()];
        let mut delays = Vec::new();
        for voice in ["us1", "us2", "us3"] {
            for (index, script) in scripts.iter().enumerate() {
                let path = format!("{directory}/{voice}-{index}.f32");
                let samples: Vec<f32> = crate::audio::floats(&std::fs::read(&path).unwrap_or_else(|error| panic!("{path}: {error}"))).collect();
                let segments = phonemes::segments(script);
                let readings = played(&samples);
                for &(at, viseme) in &readings {
                    reached[viseme] = true;
                    if let Some((phoneme, ..)) = at.and_then(|at| segments.iter().find(|(_, start, end)| at >= *start && at < *end)) {
                        by_phoneme.entry(phoneme.clone()).or_default()[viseme] += 1;
                    }
                }
                // A phoneme after one of the same viseme has no change of viseme to time.
                for pair in segments.windows(2) {
                    let (before, (phoneme, start, end)) = (phonemes::viseme(&pair[0].0).unwrap(), &pair[1]);
                    let own = phonemes::viseme(phoneme).unwrap();
                    if own == 0 || own == before {
                        continue;
                    }
                    let shown = readings.iter().filter_map(|&(at, viseme)| Some((at?, viseme))).find(|&(at, viseme)| at >= start - 100.0 && at < *end && viseme == own);
                    delays.push(shown.map(|(at, _)| at - start));
                }
            }
        }
        let mut missed = Vec::new();
        for (phoneme, counts) in &by_phoneme {
            let own = phonemes::viseme(phoneme).unwrap();
            let total: usize = counts.iter().sum();
            let (top, _) = counts.iter().enumerate().filter(|&(viseme, _)| viseme != own).max_by_key(|&(_, count)| count).unwrap();
            eprintln!("{phoneme:>3} {:>3}: {:.2} of {total} frames, next {} {:.2}", NAMES[own], counts[own] as f64 / total as f64, NAMES[top], counts[top] as f64 / total as f64);
            if counts[own] <= counts[top] {
                missed.push(format!("{phoneme} shows {} more than {}", NAMES[top], NAMES[own]));
            }
        }
        let mut shown: Vec<f64> = delays.iter().flatten().copied().collect();
        assert!(!shown.is_empty(), "no phoneme ever shows its own viseme");
        shown.sort_by(f64::total_cmp);
        let at = |fraction: f64| shown[((shown.len() - 1) as f64 * fraction).round() as usize];
        eprintln!("delay from a phoneme's onset to its viseme: {} of {} shown, median {:.0} ms, 10th percentile {:.0} ms, 90th {:.0} ms", shown.len(), delays.len(), at(0.5), at(0.1), at(0.9));
        let unreached: Vec<&str> = NAMES.iter().zip(reached).filter(|(_, reached)| !reached).map(|(name, _)| *name).collect();
        assert!(unreached.is_empty(), "never reached: {unreached:?}");
        assert!(missed.is_empty(), "{missed:?}");
        assert!(at(0.5).abs() <= 60.0, "a viseme shows within 60 ms of its sound's onset: median {:.0} ms", at(0.5));
    }

    #[test]
    fn silence_after_a_sound_reads_as_silence() {
        let mut visemes = Visemes::default();
        let buzz: Vec<f32> = (0..RATE as usize / 2).map(|n| 0.3 * ((n as f32 * 150.0 / RATE as f32).fract() - 0.5)).collect();
        visemes.push(&buzz);
        assert_ne!(visemes.viseme(), 0, "a loud buzz reads as a sound");
        visemes.push(&vec![0.0; RATE as usize]);
        assert_eq!(visemes.viseme(), 0);
    }
}
