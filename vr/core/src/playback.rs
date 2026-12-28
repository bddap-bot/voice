use std::collections::VecDeque;
use std::time::Duration;

use crate::turn::{ECHO, ONSET, OVER, PAUSE};
use crate::viseme::{Visemes, AHEAD};

/// The rate speech plays at.
pub const RATE: u32 = 48_000;
const SILENT: f32 = 0.001;
/// The samples whose energy the mouth moves by at a time.
const BLOCK: usize = 256;
/// The share of its way to what a block asks for that the mouth goes in the block, 65% in a 60th of a second.
const EASING: f32 = 0.285_34;
/// The opening at which a closing mouth is shut.
const SHUT: f32 = 0.001;

/// The mouth opening for speech of `energy`.
fn opening(energy: f32) -> f32 {
    let t = ((energy - 0.018) / (0.16 - 0.018)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t) * 0.82
}

fn samples(duration: Duration) -> f32 {
    duration.as_secs_f32() * RATE as f32
}

/// How a mouth stands: how far open, up to 0.82, and in the shape of which of VRChat's `Viseme`s.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Mouth {
    pub open: f32,
    pub viseme: usize,
}

/// The speech waiting to play, and the mouth that speaks it. How the mouth stands depends on what has played and what
/// waits, not on how many samples a pull takes.
pub struct Playback {
    waiting: VecDeque<f32>,
    silent_run: usize,
    paused: usize,
    since_sound: usize,
    energy: f32,
    loudest: f32,
    open: f32,
    /// What has played of the block the mouth moves by next.
    block: Vec<f32>,
    visemes: Visemes,
    /// How many waiting samples, from the next to play, the visemes have already been given.
    heard_ahead: usize,
}

impl Default for Playback {
    fn default() -> Self {
        Playback { waiting: VecDeque::new(), silent_run: 0, paused: 0, since_sound: usize::MAX, energy: 0.0, loudest: 0.0, open: 0.0, block: Vec::new(), visemes: Visemes::default(), heard_ahead: 0 }
    }
}

impl Playback {
    pub fn push(&mut self, input: &[f32]) {
        for &sample in input {
            self.waiting.push_back(sample);
            self.silent_run = if sample.abs() > SILENT { 0 } else { self.silent_run + 1 };
        }
    }

    pub fn clear(&mut self) {
        self.waiting.clear();
        self.silent_run = 0;
        self.paused = 0;
        self.visemes = Visemes::default();
        self.heard_ahead = 0;
    }

    /// Pauses for speech at `level` at the microphone, unless nothing is there to talk over or it is no louder than an echo; true if it paused.
    pub fn pause(&mut self, level: f32) -> bool {
        if self.paused > 0 || level < ECHO * self.loudest.sqrt() || (self.since_sound as f32 > samples(OVER) && self.waiting.iter().all(|sample| sample.abs() <= SILENT)) {
            return false;
        }
        self.paused = samples(PAUSE) as usize;
        true
    }

    pub fn paused(&self) -> bool {
        self.paused > 0
    }

    /// True once silence has run for `duration` and nothing louder is still queued.
    pub fn quiet(&self, duration: Duration) -> bool {
        self.silent_run >= (samples(duration) as usize).max(self.waiting.len())
    }

    /// Restarts the silence count.
    pub fn listen_for_quiet(&mut self) {
        self.silent_run = 0;
    }

    /// Fills `output`; the answer is how many samples of it were queued speech.
    pub fn pull(&mut self, output: &mut [f32]) -> usize {
        output.fill(0.0);
        if self.paused > 0 {
            self.paused = self.paused.saturating_sub(output.len());
            self.visemes.hush();
            self.open(output);
            return 0;
        }
        let written = output.len().min(self.waiting.len());
        for (sample, queued) in output.iter_mut().zip(self.waiting.drain(..written)) {
            *sample = queued;
        }
        if self.waiting.is_empty() {
            self.silent_run += output.len() - written;
        }
        let length = output.len() as f32;
        self.since_sound = if output.iter().any(|sample| sample.abs() > SILENT) { 0 } else { self.since_sound.saturating_add(output.len()) };
        let kept = (-length / samples(ONSET)).exp();
        self.energy = kept * self.energy + (1.0 - kept) * output.iter().map(|sample| sample * sample).sum::<f32>() / length.max(1.0);
        self.loudest = self.energy.max(self.loudest * (-length / samples(OVER)).exp());
        self.open(output);
        self.shape(output);
        written
    }

    fn open(&mut self, output: &[f32]) {
        for &sample in output {
            self.block.push(sample);
            if self.block.len() == BLOCK {
                let asked = opening(crate::level(&self.block));
                self.open += (asked - self.open) * EASING;
                if asked == 0.0 && self.open < SHUT {
                    self.open = 0.0;
                }
                self.block.clear();
            }
        }
    }

    /// Gives the visemes `output`, which was just pulled, then what waits up to `AHEAD` past it.
    fn shape(&mut self, output: &[f32]) {
        let heard = self.heard_ahead.min(output.len());
        self.heard_ahead -= heard;
        self.visemes.push(&output[heard..]);
        let ahead = AHEAD.min(self.waiting.len());
        if ahead > self.heard_ahead {
            let next: Vec<f32> = self.waiting.range(self.heard_ahead..ahead).copied().collect();
            self.visemes.push(&next);
            self.heard_ahead = ahead;
        }
    }

    /// How many samples wait to play.
    pub fn queued(&self) -> usize {
        self.waiting.len()
    }

    pub fn mouth(&self) -> Mouth {
        Mouth { open: self.open, viseme: self.visemes.viseme() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    fn tone(length: usize) -> Vec<f32> {
        (0..length).map(|i| 0.3 * (i as f32 * 0.05).sin() + 0.01).collect()
    }

    #[test]
    fn silence_is_part_of_the_word_clock() {
        let mut buffer = Playback::default();
        buffer.push(&[0.0; 960]);
        buffer.push(&tone(256));
        let mut output = [1.0; 128];
        buffer.pull(&mut output);
        assert_eq!(output, [0.0; 128]);
        assert_eq!(buffer.queued(), 960 + 256 - 128);
    }

    #[test]
    fn a_pause_stops_speech_now_playing_keeps_what_arrives_and_plays_it_on_unless_cleared() {
        let mut buffer = Playback::default();
        assert!(!buffer.pause(1.0), "nothing plays, so nothing is paused");
        buffer.push(&tone(256));
        let mut output = vec![0.0; 128];
        buffer.pull(&mut output);
        assert!(!buffer.pause(0.001), "speech far quieter than what plays is its echo");
        assert!(buffer.pause(1.0));
        assert!(!buffer.pause(1.0), "a running pause is not extended");
        buffer.push(&tone(128));
        buffer.pull(&mut output);
        assert!(output.iter().all(|&sample| sample == 0.0));
        while buffer.paused() {
            buffer.pull(&mut output);
        }
        buffer.push(&tone(128));
        buffer.pull(&mut output);
        assert!(output.iter().all(|&sample| sample != 0.0), "a pause that ran out plays on from where it stopped");
        assert!(buffer.pause(1.0));
        buffer.clear();
        buffer.push(&tone(128));
        buffer.pull(&mut output);
        assert!(output.iter().all(|&sample| sample != 0.0), "a clear ends the pause");
    }

    #[test]
    fn quiet_comes_a_run_after_the_last_sound_plays() {
        let mut buffer = Playback::default();
        buffer.push(&tone(960));
        buffer.listen_for_quiet();
        let mut output = vec![0.0; 480];
        let mut pulled = 0;
        while !buffer.quiet(SECOND) {
            buffer.pull(&mut output);
            pulled += output.len();
            assert!(pulled < 3 * RATE as usize);
        }
        assert!((960 + RATE as usize..960 + RATE as usize + 2 * 480).contains(&pulled), "{pulled}");
        buffer.push(&[0.5]);
        assert!(!buffer.quiet(SECOND));
    }

    #[test]
    fn queued_sound_keeps_it_from_being_quiet() {
        let mut buffer = Playback::default();
        buffer.push(&tone(960));
        buffer.push(&vec![0.0; RATE as usize]);
        assert!(!buffer.quiet(SECOND));
    }

    #[test]
    fn listening_for_quiet_restarts_the_run() {
        let mut buffer = Playback::default();
        buffer.pull(&mut vec![0.0; RATE as usize + 1]);
        assert!(buffer.quiet(SECOND));
        buffer.listen_for_quiet();
        assert!(!buffer.quiet(SECOND));
    }

    #[test]
    fn speech_plays_as_it_arrives() {
        let mut buffer = Playback::default();
        buffer.push(&tone(200));
        let mut output = [1.0; 128];
        assert_eq!((buffer.pull(&mut output), buffer.pull(&mut output), buffer.pull(&mut output)), (128, 72, 0));
        assert_eq!(output, [0.0; 128]);
    }

    #[test]
    fn speech_is_talked_over_from_when_it_queues_until_a_while_after_it_sounds() {
        let mut buffer = Playback::default();
        let mut output = vec![0.0; RATE as usize / 100];
        let blocks = |duration: Duration| duration.as_millis() as usize / 10;
        buffer.pull(&mut output);
        buffer.push(&tone(output.len()));
        assert!(buffer.pause(1.0), "it is queued");
        buffer.clear();
        buffer.push(&tone(output.len()));
        for _ in 0..blocks(OVER) {
            buffer.pull(&mut output);
        }
        assert!(buffer.pause(1.0), "it sounded recently");
        while buffer.paused() {
            buffer.pull(&mut output);
        }
        for _ in 0..2 {
            buffer.pull(&mut output);
        }
        assert!(!buffer.pause(1.0));
    }

    #[test]
    fn the_loudest_of_what_recently_played_sets_the_echo_floor() {
        let mut buffer = Playback::default();
        let long = RATE as usize / 2;
        buffer.push(&vec![0.8; long]);
        buffer.push(&vec![0.1; 4 * long]);
        buffer.pull(&mut vec![0.0; long]);
        buffer.pull(&mut vec![0.0; long / 10]);
        assert!(!buffer.pause(0.6));
        assert!(buffer.pause(0.85));
        while buffer.paused() {
            buffer.pull(&mut vec![0.0; long]);
        }
        buffer.pull(&mut vec![0.0; long * 3 / 10]);
        assert!(!buffer.pause(0.5), "the floor outlasts a dip");
        buffer.pull(&mut vec![0.0; 3 * long]);
        assert!(buffer.pause(0.6), "the floor falls with what plays");
    }

    #[test]
    fn quiet_does_not_count_silence_that_was_cleared_unplayed() {
        let mut buffer = Playback::default();
        buffer.push(&vec![0.0; RATE as usize]);
        buffer.clear();
        assert!(!buffer.quiet(SECOND));
    }
    #[test]
    fn the_mouth_opens_with_energy() {
        assert_eq!(opening(0.0), 0.0);
        assert_eq!(opening(0.018), 0.0);
        assert!((opening(0.089) - 0.41).abs() < 1e-3);
        assert!((opening(0.0535) - 0.128).abs() < 1e-3, "smoothstep, not linear");
        assert!((opening(0.16) - 0.82).abs() < 1e-6);
        assert!((opening(1.0) - 0.82).abs() < 1e-6);
    }

    #[test]
    fn the_mouth_goes_65_percent_of_its_way_in_a_60th_of_a_second_and_shuts_in_silence_a_pause_or_a_clear() {
        let mut playback = Playback::default();
        let mut pull = |playback: &mut Playback, seconds: f32| {
            playback.pull(&mut vec![0.0; (seconds * RATE as f32) as usize]);
            playback.mouth().open
        };
        playback.push(&vec![0.5; 4 * RATE as usize]);
        assert!((pull(&mut playback, 1.0 / 60.0) / 0.82 - 0.65).abs() < 0.03, "{}", playback.mouth().open);
        assert!((pull(&mut playback, 1.0) - 0.82).abs() < 1e-3);
        assert!(playback.pause(1.0));
        assert_eq!(pull(&mut playback, 0.2), 0.0);
        while playback.paused() {
            pull(&mut playback, 0.1);
        }
        assert!(pull(&mut playback, 0.2) > 0.8, "it plays on");
        playback.clear();
        assert_eq!(pull(&mut playback, 0.2), 0.0);
        playback.push(&vec![0.5; RATE as usize]);
        assert!(pull(&mut playback, 0.5) > 0.8);
        assert_eq!(pull(&mut playback, 1.0), 0.0);
    }

    #[test]
    fn a_closing_mouth_eases_shut_and_faint_speech_opens_it_a_little() {
        let mut playback = Playback::default();
        playback.push(&vec![0.5; 200 * BLOCK]);
        playback.pull(&mut vec![0.0; 200 * BLOCK]);
        playback.pull(&mut [0.0; BLOCK]);
        assert!((playback.mouth().open / 0.82 - (1.0 - EASING)).abs() < 1e-3);
        playback.pull(&mut [0.0; 9 * BLOCK]);
        assert!(playback.mouth().open > 0.02);
        let mut faint = Playback::default();
        faint.push(&vec![0.022; RATE as usize]);
        faint.pull(&mut vec![0.0; RATE as usize]);
        assert!(faint.mouth().open > 0.0);
    }

    #[test]
    fn speech_that_ends_leaves_the_viseme_silent() {
        let mut playback = Playback::default();
        playback.push(&(0..RATE as usize / 2).map(|n| 0.3 * ((n as f32 * 150.0 / RATE as f32).fract() - 0.5)).collect::<Vec<_>>());
        let mut output = [0.0; 480];
        let mut after = |pulls: usize| {
            for _ in 0..pulls {
                playback.pull(&mut output);
            }
            playback.mouth().viseme
        };
        assert_ne!(after(40), 0);
        assert_eq!(after(60), 0);
    }

    #[test]
    fn the_mouth_stands_alike_however_much_a_pull_takes() {
        let speech: Vec<f32> = (0..2 * RATE as usize).map(|n| (0.2 + 0.2 * (n as f32 * 0.0004).sin()) * ((n as f32 * (110.0 + 40.0 * (n as f32 * 0.0001).sin()) / RATE as f32).fract() - 0.5)).collect();
        let stood = |pull: usize| {
            let mut playback = Playback::default();
            playback.push(&speech);
            let mut output = vec![0.0; pull];
            (1..=5 * RATE as usize / 2 / pull).filter_map(|count| {
                playback.pull(&mut output);
                (count * pull % 1920 == 0).then(|| playback.mouth())
            }).collect::<Vec<_>>()
        };
        let small = stood(128);
        assert!(small.iter().map(|mouth| mouth.viseme).collect::<std::collections::HashSet<_>>().len() > 2, "it hears more than one sound");
        for pull in [480, 640, 1920] {
            assert_eq!(stood(pull), small, "pulls of {pull}");
        }
    }

    #[test]
    fn a_pause_silences_the_viseme_and_a_clear_forgets_what_was_heard_ahead() {
        let buzz: Vec<f32> = (0..RATE as usize).map(|n| 0.3 * ((n as f32 * 150.0 / RATE as f32).fract() - 0.5)).collect();
        let mut playback = Playback::default();
        let mut output = [0.0; 128];
        playback.push(&buzz);
        playback.pull(&mut output);
        for _ in 0..100 {
            playback.pull(&mut output);
        }
        assert_ne!(playback.mouth().viseme, 0);
        assert!(playback.pause(1.0));
        playback.pull(&mut output);
        assert_eq!(playback.mouth().viseme, 0);
        playback.clear();
        let mut fresh = Playback::default();
        for playback in [&mut playback, &mut fresh] {
            playback.push(&buzz);
            for _ in 0..30 {
                playback.pull(&mut output);
            }
        }
        assert_eq!(playback.visemes, fresh.visemes);
    }

    #[test]
    fn a_sound_shapes_the_mouth_as_it_starts() {
        let mut playback = Playback::default();
        playback.push(&vec![0.0; RATE as usize / 5]);
        playback.push(&(0..RATE as usize / 2).map(|n| 0.3 * ((n as f32 * 150.0 / RATE as f32).fract() - 0.5)).collect::<Vec<_>>());
        let mut output = [0.0; 480];
        let shaped = (0..60).find(|_| {
            playback.pull(&mut output);
            playback.mouth().viseme != 0
        });
        assert!(shaped.is_some_and(|pull| (13..=15).contains(&pull)), "silence ends at the 20th pull, which it hears {AHEAD} samples ahead, and it is shaped at {shaped:?}");
    }
}
