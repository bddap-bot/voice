use std::collections::VecDeque;
use std::sync::OnceLock;

use serde::Serialize;

use crate::spectrum::{triangles, Fft};
use crate::RATE;

pub const URL: &str = "https://huggingface.co/csukuangfj/speaker-embedding-models/resolve/0743f301363dec56491a490f6d6cbc9d67f9a3bf/3dspeaker_speech_eres2net_sv_en_voxceleb_16k.onnx";
pub const SHA256: &str = "c59158379255ad66e161679cca6af8d52d51e389e3224ab7d7a7baae295c2db5";
/// The samples between two frames.
pub const HOP: usize = 160;
/// The samples a filter is best given at a time.
pub const CHUNK: usize = 1280;
/// The similarity to the voiceprint from which a voice is the enrolled one.
pub const THRESHOLD: f32 = 0.4;
/// The windows a voiceprint is learned from.
pub const WINDOWS: usize = 12;
pub const BINS: usize = 80;
const FRAME: usize = 400;
const FFT: usize = 512;
const RING: usize = 600;
const ONSET: usize = 4;
const OFFSET: usize = 60;
const PREROLL: i64 = 25;
const TAIL: i64 = 15;
const SHORTEST: i64 = 40;
const EVERY: i64 = 100;
const WINDOW: i64 = 150;
const LONGEST: i64 = 300;

/// A Kaldi-compatible log-mel filter bank.
struct Bank {
    hamming: Vec<f32>,
    filters: Vec<(usize, Vec<f32>)>,
    fft: Fft,
}

fn bank() -> &'static Bank {
    static BANK: OnceLock<Bank> = OnceLock::new();
    BANK.get_or_init(|| {
        let hamming = (0..FRAME).map(|n| (0.54 - 0.46 * (2.0 * std::f64::consts::PI * n as f64 / (FRAME - 1) as f64).cos()) as f32).collect();
        let filters = triangles(RATE, FFT, BINS, 20.0, RATE as f64 / 2.0).into_iter().map(|(first, weights)| (first, weights.into_iter().map(|weight| weight as f32).collect())).collect();
        Bank { hamming, filters, fft: Fft::new(FFT) }
    })
}

/// One frame's log-mel bins into `into`; the result is its energy in decibels.
fn log_mel(samples: &[f32], into: &mut [f32]) -> f64 {
    let bank = bank();
    let mean = samples[..FRAME].iter().map(|&sample| sample as f64).sum::<f64>() / FRAME as f64;
    let mut frame: Vec<f64> = samples[..FRAME].iter().map(|&sample| (sample as f64 - mean) * 32768.0).collect();
    let energy = samples[..FRAME].iter().map(|&sample| sample as f64 * sample as f64).sum::<f64>();
    for index in (1..FRAME).rev() {
        frame[index] -= 0.97 * frame[index - 1];
    }
    frame[0] -= 0.97 * frame[0];
    let mut re: Vec<f64> = (0..FFT).map(|index| if index < FRAME { frame[index] * bank.hamming[index] as f64 } else { 0.0 }).collect();
    let mut im = vec![0.0f64; FFT];
    bank.fft.transform(&mut re, &mut im);
    for (slot, (first, weights)) in into.iter_mut().zip(&bank.filters) {
        let sum: f64 = weights.iter().enumerate().map(|(index, &weight)| weight as f64 * (re[first + index] * re[first + index] + im[first + index] * im[first + index])).sum();
        *slot = sum.max(f32::EPSILON as f64).ln() as f32;
    }
    10.0 * (energy / FRAME as f64 + 1e-12).log10()
}

fn center(features: &mut [f32], count: usize) {
    for bin in 0..BINS {
        let mean = (0..count).map(|frame| features[frame * BINS + bin] as f64).sum::<f64>() / count.max(1) as f64;
        for frame in 0..count {
            features[frame * BINS + bin] = (features[frame * BINS + bin] as f64 - mean) as f32;
        }
    }
}

pub fn normalized(vector: &[f32]) -> Vec<f32> {
    let norm = vector.iter().map(|&value| value as f64 * value as f64).sum::<f64>().sqrt();
    let norm = if norm == 0.0 { 1.0 } else { norm };
    vector.iter().map(|&value| (value as f64 / norm) as f32).collect()
}

pub fn similarity(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(&a, &b)| a as f64 * b as f64).sum::<f64>() as f32
}

/// The mean direction of the embeddings.
pub fn mean(embeddings: &[Vec<f32>]) -> Vec<f32> {
    let mut sum = vec![0.0f32; embeddings[0].len()];
    for embedding in embeddings {
        for (total, value) in sum.iter_mut().zip(embedding) {
            *total += value;
        }
    }
    normalized(&sum)
}

/// Streamed log-mel frames in a ring, counted from the first.
pub struct SpeakerFrames {
    pending: Vec<f32>,
    pub count: i64,
    mels: Vec<f32>,
}

impl SpeakerFrames {
    pub fn new() -> SpeakerFrames {
        SpeakerFrames { pending: Vec::new(), count: 0, mels: vec![0.0; RING * BINS] }
    }

    /// The energies of the frames completed by these samples.
    pub fn push(&mut self, samples: &[f32]) -> Vec<f64> {
        self.pending.extend_from_slice(samples);
        let mut energies = Vec::new();
        let mut offset = 0;
        while offset + FRAME <= self.pending.len() {
            let slot = self.count as usize % RING;
            energies.push(log_mel(&self.pending[offset..offset + FRAME], &mut self.mels[slot * BINS..(slot + 1) * BINS]) as f32 as f64);
            self.count += 1;
            offset += HOP;
        }
        self.pending.drain(..offset);
        energies
    }

    pub fn features(&self, from: i64, to: i64) -> (Vec<f32>, usize) {
        let from = from.max(self.count - RING as i64);
        let count = (to - from).max(0) as usize;
        let mut features = vec![0.0; count * BINS];
        for frame in 0..count {
            let slot = (from as usize + frame) % RING;
            features[frame * BINS..(frame + 1) * BINS].copy_from_slice(&self.mels[slot * BINS..(slot + 1) * BINS]);
        }
        center(&mut features, count);
        (features, count)
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Detection {
    pub speech: bool,
    pub start: Option<i64>,
    pub end: Option<i64>,
}

pub struct SpeechDetector {
    heard: VecDeque<f64>,
    seen: usize,
    floor: f64,
    recent: VecDeque<bool>,
    silent: usize,
    speaking: bool,
}

impl SpeechDetector {
    pub fn new() -> SpeechDetector {
        SpeechDetector { heard: VecDeque::new(), seen: 0, floor: f64::NEG_INFINITY, recent: VecDeque::new(), silent: 0, speaking: false }
    }

    pub fn frame(&mut self, energy: f64) -> Detection {
        if energy > -100.0 {
            self.heard.push_back(energy);
            if self.heard.len() > 1000 {
                self.heard.pop_front();
            }
            if self.seen % 10 == 0 {
                let mut sorted: Vec<f64> = self.heard.iter().copied().collect();
                sorted.sort_by(f64::total_cmp);
                self.floor = sorted[sorted.len() / 50];
            }
            self.seen += 1;
        }
        let speech = energy > (self.floor + 18.0).max(-70.0);
        self.recent.push_back(speech);
        if self.recent.len() > 6 {
            self.recent.pop_front();
        }
        self.silent = if speech { 0 } else { self.silent + 1 };
        if !self.speaking && self.recent.iter().filter(|&&speech| speech).count() >= ONSET {
            self.speaking = true;
            let first = self.recent.iter().position(|&speech| speech).unwrap();
            return Detection { speech, start: Some((self.recent.len() - first) as i64), end: None };
        }
        if self.speaking && self.silent >= OFFSET {
            self.speaking = false;
            return Detection { speech, start: None, end: Some(self.silent as i64) };
        }
        Detection { speech, ..Detection::default() }
    }
}

/// What a listener reports, in samples at the filter's rate.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Report {
    Open(i64),
    Close(i64),
    Score { score: f32, from: i64, to: i64, ms: u64 },
    Progress(f32),
    Learned(Vec<f32>),
}

/// The features of a span and how many frames it holds, for the embedding model.
pub type Asked = (Vec<f32>, usize);

/// What hears a stream and has its caller embed the spans it asks about, one at a time, while the stream goes on.
pub trait Listener {
    fn push(&mut self, samples: &[f32]);
    /// The span to embed next, unless one is out.
    fn wanted(&mut self) -> Option<Asked>;
    /// The embedding of the span last wanted, and how long it took.
    fn embedded(&mut self, embedding: &[f32], ms: u64);
    fn reports(&mut self) -> Vec<Report>;
}

struct Heard {
    frames: SpeakerFrames,
    detector: SpeechDetector,
}

impl Heard {
    fn new() -> Heard {
        Heard { frames: SpeakerFrames::new(), detector: SpeechDetector::new() }
    }

    /// Each frame completed by `samples`, and the count of frames up to it.
    fn push(&mut self, samples: &[f32]) -> Vec<(i64, Detection)> {
        let energies = self.frames.push(samples);
        let first = self.frames.count - energies.len() as i64 + 1;
        energies.into_iter().enumerate().map(|(index, energy)| (first + index as i64, self.detector.frame(energy))).collect()
    }
}

/// Learns a voiceprint from `windows` windows that are mostly speech.
pub struct Enrollment {
    windows: usize,
    heard: Heard,
    speech: VecDeque<bool>,
    asked: VecDeque<Asked>,
    out: bool,
    embeddings: Vec<Vec<f32>>,
    next: i64,
    reports: Vec<Report>,
}

impl Enrollment {
    pub fn new(windows: usize) -> Enrollment {
        Enrollment { windows, heard: Heard::new(), speech: VecDeque::new(), asked: VecDeque::new(), out: false, embeddings: Vec::new(), next: WINDOW, reports: Vec::new() }
    }
}

impl Listener for Enrollment {
    fn push(&mut self, samples: &[f32]) {
        // A longer push would run the frames a window is read from out of their ring.
        let (samples, rest) = samples.split_at(samples.len().min(CHUNK));
        for (now, detection) in self.heard.push(samples) {
            self.speech.push_back(detection.speech);
            if self.speech.len() > WINDOW as usize {
                self.speech.pop_front();
            }
            if now < self.next || self.embeddings.len() + self.out as usize + self.asked.len() >= self.windows {
                continue;
            }
            if (self.speech.iter().filter(|&&speech| speech).count() as f64) < 0.6 * WINDOW as f64 {
                continue;
            }
            self.asked.push_back(self.heard.frames.features(now - WINDOW, now));
            self.next = now + WINDOW / 2;
        }
        if !rest.is_empty() {
            self.push(rest);
        }
    }

    fn wanted(&mut self) -> Option<Asked> {
        if self.out {
            return None;
        }
        let asked = self.asked.pop_front()?;
        self.out = true;
        Some(asked)
    }

    fn embedded(&mut self, embedding: &[f32], _ms: u64) {
        self.out = false;
        self.embeddings.push(normalized(embedding));
        let done = self.embeddings.len() >= self.windows;
        self.reports.push(if done { Report::Learned(mean(&self.embeddings)) } else { Report::Progress(self.embeddings.len() as f32 / self.windows as f32) });
    }

    fn reports(&mut self) -> Vec<Report> {
        std::mem::take(&mut self.reports)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Waiting,
    Open,
}

#[derive(Debug)]
struct Segment {
    start: i64,
    state: State,
    /// The start of the last window scored, from which a voice verified only later may have begun.
    scored: Option<i64>,
    due: Option<i64>,
    end: Option<i64>,
}

/// Opens on the enrolled voice and closes on silence or another.
pub struct Gate {
    print: Vec<f32>,
    heard: Heard,
    segments: Vec<Segment>,
    /// The segment whose span is being embedded, and the span.
    out: Option<(usize, i64, i64)>,
    reports: Vec<Report>,
}

impl Gate {
    pub fn new(print: Vec<f32>) -> Gate {
        Gate { print, heard: Heard::new(), segments: Vec::new(), out: None, reports: Vec::new() }
    }
}

impl Listener for Gate {
    fn push(&mut self, samples: &[f32]) {
        for (now, detection) in self.heard.push(samples) {
            if let Some(back) = detection.start {
                let start = (now - back - PREROLL).max(0);
                self.segments.push(Segment { start, state: State::Waiting, scored: None, due: Some(start + EVERY), end: None });
            }
            let (Some(back), Some(segment)) = (detection.end, self.segments.last_mut()) else { continue };
            if segment.end.is_some() {
                continue;
            }
            let end = now - back + TAIL;
            segment.end = Some(end);
            if segment.state == State::Open {
                self.reports.push(Report::Close(end * HOP as i64));
            }
            segment.due = (segment.state == State::Waiting && segment.scored.is_none() && end - segment.start >= SHORTEST).then_some(now);
        }
    }

    fn wanted(&mut self) -> Option<Asked> {
        if self.out.is_some() {
            return None;
        }
        self.segments.retain(|segment| segment.due.is_some());
        let now = self.heard.frames.count;
        let index = self.segments.iter().position(|segment| segment.due.is_some_and(|due| due <= now))?;
        let segment = &self.segments[index];
        let to = segment.end.unwrap_or(now);
        let from = segment.start.max(to - if segment.state == State::Open { WINDOW } else { LONGEST });
        self.out = Some((index, from, to));
        Some(self.heard.frames.features(from, to))
    }

    fn embedded(&mut self, embedding: &[f32], ms: u64) {
        let Some((index, from, to)) = self.out.take() else { return };
        let hop = HOP as i64;
        let score = similarity(&self.print, &normalized(embedding));
        self.reports.push(Report::Score { score: (score * 1000.0).round() / 1000.0, from: from * hop, to: to * hop, ms });
        let segment = &mut self.segments[index];
        let tried = segment.scored.unwrap_or(from);
        segment.scored = Some(from);
        let matched = score >= THRESHOLD;
        if segment.state == State::Open && !matched {
            self.reports.push(Report::Close((from + to + 1) / 2 * hop));
            segment.state = State::Waiting;
            segment.start = to;
        } else if segment.state == State::Waiting && matched {
            self.reports.push(Report::Open(segment.start.max(tried) * hop));
            if let Some(end) = segment.end {
                self.reports.push(Report::Close(end * hop));
            }
            segment.state = State::Open;
        }
        segment.due = segment.end.is_none().then_some(self.heard.frames.count + EVERY);
    }

    fn reports(&mut self) -> Vec<Report> {
        std::mem::take(&mut self.reports)
    }
}

/// The captured audio replayed in order, only within the spans the filter granted.
pub struct GrantedAudio {
    ring: Vec<f32>,
    written: i64,
    cursor: i64,
    grants: VecDeque<(i64, i64)>,
}

impl GrantedAudio {
    pub fn new(capacity: usize) -> GrantedAudio {
        GrantedAudio { ring: vec![0.0; capacity], written: 0, cursor: 0, grants: VecDeque::new() }
    }

    pub fn open(&mut self, from: i64) {
        self.grants.push_back((from, i64::MAX));
    }

    pub fn close(&mut self, to: i64) {
        if let Some(last) = self.grants.back_mut() {
            last.1 = last.1.min(to);
        }
    }

    pub fn write(&mut self, samples: &[f32]) {
        let length = self.ring.len() as i64;
        for &sample in samples {
            self.ring[(self.written % length) as usize] = sample;
            self.written += 1;
        }
    }

    pub fn read(&mut self, out: &mut [f32]) -> usize {
        out.fill(0.0);
        let length = self.ring.len() as i64;
        let mut at = 0;
        while at < out.len() {
            let Some(&(from, to)) = self.grants.front() else { break };
            self.cursor = self.cursor.max(from).max(self.written - length);
            if self.cursor >= to {
                self.grants.pop_front();
                continue;
            }
            let count = (to.min(self.written) - self.cursor).min((out.len() - at) as i64);
            if count <= 0 {
                break;
            }
            for index in 0..count {
                out[at + index as usize] = self.ring[((self.cursor + index) % length) as usize];
            }
            self.cursor += count;
            at += count as usize;
        }
        at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER_HZ: f64 = 300.0;
    const OTHER_HZ: f64 = 2500.0;
    const SECOND: usize = RATE;

    fn tone(hz: f64, seconds: f64) -> Vec<f32> {
        (0..(seconds * RATE as f64).round() as usize).map(|index| (0.3 * (2.0 * std::f64::consts::PI * hz * index as f64 / RATE as f64).sin()) as f32).collect()
    }

    fn softly(samples: Vec<f32>) -> Vec<f32> {
        samples.into_iter().enumerate().map(|(index, value)| (value as f64 * 10f64.powf((index as f64 / (0.2 * RATE as f64) - 1.0) * 3.5).min(1.0)) as f32).collect()
    }

    /// A quiet room: noise far below speech.
    fn quiet(seconds: f64) -> Vec<f32> {
        (0..(seconds * RATE as f64).round() as usize).map(|index| (1e-4 * (index as f64 * 12.9898).sin() * (index as f64 * 78.233).cos()) as f32).collect()
    }

    /// Where `samples` sits in `out`, sample for sample; None when it was never forwarded whole.
    fn located(out: &[f32], samples: &[f32]) -> Option<usize> {
        (0..=out.len().saturating_sub(samples.len())).find(|&offset| out[offset] == samples[0] && (0..samples.len()).step_by(97).all(|index| out[offset + index] == samples[index]))
    }

    /// The embedding of a span of samples by a model that knows where the enrolled voice is.
    fn voice(owner: std::ops::Range<usize>) -> impl Fn(std::ops::Range<usize>) -> Vec<f32> {
        move |span| {
            let own = span.end.min(owner.end).saturating_sub(span.start.max(owner.start));
            if own * 2 > span.len() { vec![1.0, 0.1] } else { vec![0.1, 1.0] }
        }
    }

    struct Run {
        reports: Vec<Report>,
        out: Vec<f32>,
        /// The most spans out for embedding at once.
        most: usize,
    }

    impl Run {
        fn scores(&self) -> Vec<(f32, i64)> {
            self.reports.iter().filter_map(|report| if let Report::Score { score, to, .. } = report { Some((*score, *to)) } else { None }).collect()
        }

        fn grants(&self) -> Vec<&'static str> {
            self.reports.iter().filter_map(|report| match report {
                Report::Open(_) => Some("open"),
                Report::Close(_) => Some("close"),
                _ => None,
            }).collect()
        }
    }

    /// `audio` through the gate a chunk at a time with a model that takes `busy` chunks a span, the granted audio read back beside it.
    fn run(audio: &[f32], busy: usize, embed: impl Fn(std::ops::Range<usize>) -> Vec<f32>) -> Run {
        let mut gate = Gate::new(vec![1.0, 0.0]);
        let mut granted = GrantedAudio::new(audio.len() + SECOND);
        let mut run = Run { reports: Vec::new(), out: Vec::new(), most: 0 };
        let mut running: Vec<(usize, Vec<f32>)> = Vec::new();
        let take = |gate: &mut Gate, granted: &mut GrantedAudio, reports: &mut Vec<Report>| {
            for report in gate.reports() {
                match report {
                    Report::Open(at) => granted.open(at),
                    Report::Close(at) => granted.close(at),
                    _ => {}
                }
                reports.push(report);
            }
        };
        let padded = [audio, &vec![0.0; 5 * SECOND]].concat();
        for (index, chunk) in padded.chunks(CHUNK).enumerate() {
            granted.write(chunk);
            if index * CHUNK < audio.len() {
                gate.push(chunk);
                loop {
                    while let Some((_, frames)) = gate.wanted() {
                        let (_, from, to) = gate.out.unwrap();
                        assert_eq!(frames as i64, to - from);
                        running.push((index + busy, embed(from as usize * HOP..to as usize * HOP)));
                        run.most = run.most.max(running.len());
                    }
                    let Some(done) = running.iter().position(|(until, _)| *until <= index) else { break };
                    gate.embedded(&running.remove(done).1, 0);
                }
                take(&mut gate, &mut granted, &mut run.reports);
            }
            let mut block = vec![0.0; chunk.len()];
            granted.read(&mut block);
            run.out.extend(block);
        }
        run
    }

    #[test]
    fn streamed_frames_do_not_depend_on_how_the_audio_is_cut() {
        let audio = [quiet(0.3), tone(440.0, 1.0), quiet(0.2)].concat();
        let (mut cut, mut whole) = (SpeakerFrames::new(), SpeakerFrames::new());
        for chunk in audio.chunks(1000) {
            cut.push(chunk);
        }
        whole.push(&audio);
        assert_eq!(cut.features(10, 90).1, 80);
        assert_eq!(cut.features(10, 90), whole.features(10, 90));
    }

    #[test]
    fn speech_onset_reports_how_far_back_it_began_and_silence_ends_it_after_the_offset_window() {
        let events: Vec<(i64, Detection)> = Heard::new().push(&[quiet(1.0), tone(300.0, 0.5), quiet(1.0)].concat()).into_iter().filter(|(_, detection)| detection.start.is_some() || detection.end.is_some()).collect();
        let [(start, Detection { start: Some(back), .. }), (_, Detection { end: Some(silent), .. })] = events[..] else { panic!("{events:?}") };
        assert!((start - 1 - back - 100).abs() <= 3, "onset frame {}", start - 1 - back);
        assert_eq!(silent, OFFSET as i64);
    }

    #[test]
    fn a_steady_new_noise_stops_counting_as_speech_once_it_becomes_the_background() {
        let hum: Vec<f32> = (0..20 * SECOND).map(|index| (0.02 * (2.0 * std::f64::consts::PI * 120.0 * index as f64 / RATE as f64).sin() + 0.01 * (index as f64 * 0.37).sin()) as f32).collect();
        let events = Heard::new().push(&[quiet(12.0), hum].concat());
        let started = events.iter().find(|(_, detection)| detection.start.is_some()).unwrap().0;
        let ended = events.iter().find(|(_, detection)| detection.end.is_some()).unwrap().0;
        assert!(started > 1200, "the hum begins as speech");
        assert!(ended > started && ended <= 3200, "the hum is background {} frames after it began", ended - 1200);
    }

    #[test]
    fn dropouts_and_digital_silence_leave_the_background_level_and_faint_sound_is_never_speech() {
        for (heard, energy) in [([vec![-99.0], vec![-50.0; 200]].concat(), -40.0), ([[-120.0; 100], [-50.0; 100]].concat(), -40.0), (vec![-95.0], -75.0)] {
            let mut detector = SpeechDetector::new();
            for &energy in &heard {
                detector.frame(energy);
            }
            assert!(!detector.frame(energy).speech, "{energy} after {} from {}", heard.len(), heard[0]);
        }
    }

    #[test]
    fn the_enrolled_voice_passes_whole_and_another_never_does() {
        let (owner, other) = (softly(tone(OWNER_HZ, 1.6)), tone(OTHER_HZ, 1.6));
        let audio = [quiet(1.0), other.clone(), quiet(1.0), owner.clone(), quiet(1.5)].concat();
        let spoken = SECOND + other.len() + SECOND;
        let run = run(&audio, 0, voice(spoken..spoken + owner.len()));
        assert_eq!(run.grants(), ["open", "close"], "{:?}", run.reports);
        assert_eq!(located(&run.out, &other[4000..12000]), None);
        assert_eq!(run.scores().iter().filter(|(_, to)| *to <= spoken as i64).count(), 2, "the other voice is scored each second while it lasts, not again when it ends");
        let lag = (located(&run.out, &owner).expect("the whole utterance is forwarded") - spoken) as f64 / RATE as f64;
        assert!(lag > 0.5 && lag < 1.2, "forwarded {lag:.2} s after it was spoken");
        let onset = Heard::new().push(&audio).into_iter().filter_map(|(now, detection)| Some(now - detection.start?)).nth(1).unwrap();
        assert!(run.reports.contains(&Report::Open((onset - PREROLL) * HOP as i64)), "forwarding starts a full preroll before the detected onset");
        assert!(run.out.iter().filter(|&&sample| sample != 0.0).count() < owner.len() + (PREROLL + TAIL + 4) as usize * HOP, "nothing beyond the utterance and its margins is forwarded");
    }

    #[test]
    fn a_model_slower_than_real_time_delays_decisions_without_queueing_them_or_clipping_the_voice() {
        let (owner, other) = (tone(OWNER_HZ, 3.0), tone(OTHER_HZ, 2.0));
        let spoken = SECOND + other.len() + SECOND;
        let run = run(&[quiet(1.0), other.clone(), quiet(1.0), owner.clone(), quiet(3.0)].concat(), 8, voice(spoken..spoken + owner.len()));
        assert_eq!(run.most, 1);
        let lag = (located(&run.out, &owner).expect("the whole utterance is forwarded") - spoken) as f64 / RATE as f64;
        assert!(lag > 1.5 && lag < 2.3, "forwarded {lag:.2} s after it was spoken");
        assert_eq!(located(&run.out, &other[4000..12000]), None);
        assert_eq!(run.grants(), ["open", "close"]);
    }

    #[test]
    fn a_voice_rejected_on_its_first_second_is_released_from_its_start_once_a_longer_span_matches() {
        let owner = tone(OWNER_HZ, 3.0);
        let run = run(&[quiet(1.0), owner.clone(), quiet(2.0)].concat(), 0, |span| if span.len() < 150 * HOP { vec![0.0, 1.0] } else { voice(SECOND..SECOND + owner.len())(span) });
        assert_eq!(run.scores().iter().take(2).map(|(score, _)| *score >= THRESHOLD).collect::<Vec<_>>(), [false, true]);
        assert!(located(&run.out, &owner).is_some());
    }

    #[test]
    fn a_voice_that_starts_while_the_model_is_still_busy_is_scored_and_forwarded_from_its_start() {
        let owner = tone(OWNER_HZ, 3.0);
        let before = [quiet(1.0), tone(OTHER_HZ, 1.5), quiet(0.7)].concat();
        let spoken = before.len();
        let run = run(&[before, owner.clone(), quiet(8.0)].concat(), 40, voice(spoken..spoken + owner.len()));
        assert!(located(&run.out, &owner).is_some(), "{:?}", run.reports);
    }

    #[test]
    fn another_voice_taking_over_without_a_pause_is_cut_off_at_the_next_check() {
        let (owner, other) = (tone(OWNER_HZ, 2.0), tone(OTHER_HZ, 3.0));
        let run = run(&[quiet(1.0), owner.clone(), other.clone(), quiet(1.5)].concat(), 0, voice(SECOND..SECOND + owner.len()));
        assert!(located(&run.out, &owner).is_some());
        let close = run.reports.iter().find_map(|report| if let Report::Close(at) = report { Some(*at) } else { None }).unwrap();
        let leaked = (close - (SECOND + owner.len()) as i64) as f64 / RATE as f64;
        assert!((0.0..=(EVERY + WINDOW) as f64 / 100.0).contains(&leaked), "the other voice was forwarded for {leaked:.2} s");
        assert_eq!(located(&run.out, &other[SECOND * 16 / 10..SECOND * 24 / 10]), None);
    }

    #[test]
    fn a_voice_cut_off_by_another_is_forwarded_again_only_from_after_the_cut() {
        let (owner, other) = (tone(OWNER_HZ, 2.0), tone(OTHER_HZ, 2.0));
        let (taken, back) = (SECOND + owner.len(), SECOND + owner.len() + other.len());
        let (first, again) = (voice(SECOND..taken), voice(back..back + owner.len()));
        let run = run(&[quiet(1.0), owner.clone(), other, owner, quiet(1.5)].concat(), 0, |span| if span.start < taken { first(span) } else { again(span) });
        let grants: Vec<i64> = run.reports.iter().filter_map(|report| if let Report::Open(at) | Report::Close(at) = report { Some(*at) } else { None }).collect();
        assert_eq!(run.grants(), ["open", "close", "open", "close"]);
        assert!(grants[2] > grants[1], "{grants:?}");
    }

    #[test]
    fn a_voice_following_another_without_a_pause_is_forwarded_without_the_other_from_long_before() {
        let (owner, other) = (tone(OWNER_HZ, 3.0), tone(OTHER_HZ, 6.0));
        let spoken = SECOND + other.len();
        let run = run(&[quiet(1.0), other.clone(), owner.clone(), quiet(1.5)].concat(), 0, voice(spoken..spoken + owner.len()));
        assert!(located(&run.out, &owner).is_some());
        assert_eq!(located(&run.out, &other[..SECOND]), None);
    }

    #[test]
    fn granted_audio_is_replayed_in_order_skipping_what_was_never_granted() {
        let mut granted = GrantedAudio::new(1000);
        granted.write(&(1..=600).map(|value| value as f32).collect::<Vec<_>>());
        let mut withheld = [1.0; 80];
        assert_eq!(granted.read(&mut withheld), 0);
        assert_eq!(withheld, [0.0; 80]);
        granted.open(100);
        granted.close(150);
        granted.open(400);
        let mut out = vec![0.0; 80];
        assert_eq!(granted.read(&mut out), 80);
        assert_eq!(out[..50], (101..151).map(|value| value as f32).collect::<Vec<_>>()[..]);
        assert_eq!(out[50..], (401..431).map(|value| value as f32).collect::<Vec<_>>()[..]);
        granted.close(460);
        granted.close(440);
        assert_eq!(granted.read(&mut out), 10);
        assert_eq!(out[..10], (431..441).map(|value| value as f32).collect::<Vec<_>>()[..]);
        assert!(out[10..].iter().all(|&value| value == 0.0));
        granted.write(&[0.0; 2000]);
        granted.open(0);
        assert_eq!(granted.read(&mut out), 80);
        assert_eq!(granted.cursor, 2600 - 1000 + 80, "audio already overwritten is skipped");
    }

    #[test]
    fn enrollment_averages_only_windows_that_are_mostly_speech() {
        let mut enrollment = Enrollment::new(3);
        let mut seen = Vec::new();
        let mut learn = |audio: Vec<f32>| {
            let mut reports = Vec::new();
            for chunk in audio.chunks(CHUNK) {
                enrollment.push(chunk);
                while let Some((_, frames)) = enrollment.wanted() {
                    assert_eq!(enrollment.wanted(), None, "one window is out at a time");
                    seen.push(frames);
                    enrollment.embedded(&[2.0, 0.0], 0);
                }
                reports.extend(enrollment.reports());
            }
            reports
        };
        assert_eq!(learn([quiet(3.0), tone(OWNER_HZ, 0.6), quiet(3.0)].concat()), []);
        assert_eq!(learn(tone(OWNER_HZ, 3.0)), [Report::Progress(1.0 / 3.0), Report::Progress(2.0 / 3.0), Report::Learned(vec![1.0, 0.0])]);
        assert_eq!(seen, [150, 150, 150]);
    }

    #[test]
    fn speech_that_waited_for_the_model_is_learned_from_whole_windows() {
        let mut enrollment = Enrollment::new(3);
        enrollment.push(&[quiet(3.0), tone(OWNER_HZ, 9.0)].concat());
        let mut seen = vec![enrollment.wanted().unwrap().1];
        enrollment.push(&tone(OWNER_HZ, 3.0));
        enrollment.embedded(&[1.0, 0.0], 0);
        while let Some((_, frames)) = enrollment.wanted() {
            seen.push(frames);
            enrollment.embedded(&[1.0, 0.0], 0);
        }
        assert_eq!(seen, [150, 150, 150]);
    }
}
