use std::collections::{vec_deque, VecDeque};
use std::time::Duration;

use crate::turn::{ECHO, ONSET, OVER, PAUSE};

const SILENT: f32 = 0.001;

/// The speech waiting to play at one output's rate.
pub struct PlaybackBuffer {
    rate: f32,
    delay: usize,
    samples: VecDeque<f32>,
    silent_run: usize,
    since_push: usize,
    paused: usize,
    since_sound: usize,
    energy: f32,
    loudest: f32,
}

impl PlaybackBuffer {
    /// Keeps `delay` samples back while more keep coming.
    pub fn new(rate: u32, delay: usize) -> Self {
        Self { rate: rate as f32, delay, samples: VecDeque::new(), silent_run: 0, since_push: 0, paused: 0, since_sound: usize::MAX, energy: 0.0, loudest: 0.0 }
    }

    fn samples(&self, duration: Duration) -> f32 {
        duration.as_secs_f32() * self.rate
    }

    pub fn push(&mut self, input: &[f32]) {
        for &sample in input {
            self.samples.push_back(sample);
            self.silent_run = if sample.abs() > SILENT { 0 } else { self.silent_run + 1 };
        }
        self.since_push = 0;
    }

    pub fn clear(&mut self) {
        self.samples.clear();
        self.silent_run = 0;
        self.paused = 0;
    }

    /// Pauses for speech at `level` at the microphone, unless nothing is there to talk over or it is no louder than an echo; true if it paused.
    pub fn pause(&mut self, level: f32) -> bool {
        if self.paused > 0 || level < ECHO * self.loudest.sqrt() || (self.since_sound as f32 > self.samples(OVER) && self.samples.iter().all(|sample| sample.abs() <= SILENT)) {
            return false;
        }
        self.paused = self.samples(PAUSE) as usize;
        true
    }

    pub fn paused(&self) -> bool {
        self.paused > 0
    }

    /// True once silence has run for `duration` and nothing louder is still queued.
    pub fn quiet(&self, duration: Duration) -> bool {
        self.silent_run >= (self.samples(duration) as usize).max(self.samples.len())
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
            return 0;
        }
        let delay = if self.since_push >= self.delay { 0 } else { self.delay };
        let written = output.len().min(self.samples.len().saturating_sub(delay));
        for (sample, queued) in output.iter_mut().zip(self.samples.drain(..written)) {
            *sample = queued;
        }
        if self.samples.is_empty() {
            self.silent_run += output.len() - written;
        }
        let length = output.len() as f32;
        self.since_sound = if output.iter().any(|sample| sample.abs() > SILENT) { 0 } else { self.since_sound.saturating_add(output.len()) };
        let kept = (-length / self.samples(ONSET)).exp();
        self.energy = kept * self.energy + (1.0 - kept) * output.iter().map(|sample| sample * sample).sum::<f32>() / length.max(1.0);
        self.loudest = self.energy.max(self.loudest * (-length / self.samples(OVER)).exp());
        self.since_push += output.len();
        written
    }

    /// The samples waiting to play, the next first.
    pub fn queued(&self) -> vec_deque::Iter<'_, f32> {
        self.samples.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const DELAY: usize = 7200;
    const SECOND: Duration = Duration::from_secs(1);

    fn tone(length: usize) -> Vec<f32> {
        (0..length).map(|i| 0.3 * (i as f32 * 0.05).sin() + 0.01).collect()
    }

    #[test]
    fn playback_waits_for_the_jitter_delay_while_packets_keep_coming() {
        let mut buffer = PlaybackBuffer::new(RATE, DELAY);
        buffer.push(&tone(DELAY));
        let mut output = vec![1.0; 128];
        buffer.pull(&mut output);
        assert!(output.iter().all(|&sample| sample == 0.0));
        buffer.push(&tone(960));
        buffer.pull(&mut output);
        assert!(output.iter().all(|&sample| sample != 0.0));
    }

    #[test]
    fn the_delay_returns_after_the_tail_has_played_out() {
        let mut buffer = PlaybackBuffer::new(RATE, DELAY);
        buffer.push(&tone(DELAY + 128));
        let mut output = vec![0.0; 128];
        for _ in 0..(3 * DELAY / 128) {
            buffer.pull(&mut output);
        }
        buffer.push(&tone(DELAY));
        buffer.pull(&mut output);
        assert!(output.iter().all(|&sample| sample == 0.0));
    }

    #[test]
    fn the_tail_plays_once_exactly_the_delay_has_passed_without_packets() {
        let mut buffer = PlaybackBuffer::new(RATE, DELAY);
        buffer.push(&tone(DELAY));
        buffer.pull(&mut vec![0.0; DELAY]);
        let mut output = vec![0.0; 128];
        buffer.pull(&mut output);
        assert!(output.iter().all(|&sample| sample != 0.0));
    }

    #[test]
    fn the_tail_plays_out_once_packets_stop() {
        let mut buffer = PlaybackBuffer::new(RATE, DELAY);
        buffer.push(&tone(DELAY + 128));
        let mut played = 0;
        for _ in 0..(3 * DELAY / 128) {
            let mut output = vec![0.0; 128];
            buffer.pull(&mut output);
            played += output.iter().filter(|&&sample| sample != 0.0).count();
        }
        assert_eq!(played, DELAY + 128);
    }

    #[test]
    fn silence_is_part_of_the_word_clock() {
        let mut buffer = PlaybackBuffer::new(RATE, DELAY);
        buffer.push(&vec![0.0; 4 * DELAY]);
        buffer.push(&tone(DELAY + 256));
        let mut output = [1.0; 128];
        buffer.pull(&mut output);
        assert_eq!(output, [0.0; 128]);
        assert_eq!(buffer.queued().len(), 5 * DELAY + 128);
    }

    #[test]
    fn a_pause_stops_speech_now_playing_keeps_what_arrives_and_plays_it_on_unless_cleared() {
        let mut buffer = PlaybackBuffer::new(RATE, DELAY);
        assert!(!buffer.pause(1.0), "nothing plays, so nothing is paused");
        buffer.push(&tone(DELAY + 256));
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
        buffer.push(&tone(DELAY));
        buffer.pull(&mut output);
        assert!(output.iter().all(|&sample| sample != 0.0), "a pause that ran out plays on from where it stopped");
        assert!(buffer.pause(1.0));
        buffer.clear();
        buffer.push(&tone(DELAY + 128));
        buffer.pull(&mut output);
        assert!(output.iter().all(|&sample| sample != 0.0), "a clear ends the pause");
    }

    #[test]
    fn quiet_comes_a_run_after_the_last_sound_plays() {
        let mut buffer = PlaybackBuffer::new(RATE, DELAY);
        buffer.push(&tone(960));
        buffer.listen_for_quiet();
        let mut output = vec![0.0; 480];
        let mut pulled = 0;
        while !buffer.quiet(SECOND) {
            buffer.pull(&mut output);
            pulled += output.len();
            assert!(pulled < 3 * RATE as usize);
        }
        assert!((DELAY + 960 + RATE as usize..DELAY + 960 + RATE as usize + 2 * 480).contains(&pulled), "{pulled}");
        buffer.push(&[0.5]);
        assert!(!buffer.quiet(SECOND));
    }

    #[test]
    fn queued_sound_keeps_it_from_being_quiet() {
        let mut buffer = PlaybackBuffer::new(RATE, DELAY);
        buffer.push(&tone(960));
        buffer.push(&vec![0.0; RATE as usize]);
        assert!(!buffer.quiet(SECOND));
    }

    #[test]
    fn listening_for_quiet_restarts_the_run() {
        let mut buffer = PlaybackBuffer::new(RATE, DELAY);
        buffer.pull(&mut vec![0.0; RATE as usize + 1]);
        assert!(buffer.quiet(SECOND));
        buffer.listen_for_quiet();
        assert!(!buffer.quiet(SECOND));
    }

    #[test]
    fn silence_held_by_the_delay_counts_once() {
        let mut buffer = PlaybackBuffer::new(RATE, DELAY);
        buffer.push(&tone(960));
        buffer.listen_for_quiet();
        let mut output = vec![0.0; 480];
        let mut pulled = 0;
        while !buffer.quiet(SECOND) {
            buffer.push(&[0.0; 480]);
            buffer.pull(&mut output);
            pulled += output.len();
            assert!(pulled < 3 * RATE as usize);
        }
        assert!(pulled >= RATE as usize, "silent packets still arriving: {pulled}");
    }

    #[test]
    fn without_a_delay_speech_plays_as_it_arrives() {
        let mut buffer = PlaybackBuffer::new(RATE, 0);
        buffer.push(&tone(200));
        let mut output = [1.0; 128];
        assert_eq!((buffer.pull(&mut output), buffer.pull(&mut output), buffer.pull(&mut output)), (128, 72, 0));
        assert_eq!(output, [0.0; 128]);
    }

    #[test]
    fn speech_is_talked_over_from_when_it_queues_until_a_while_after_it_sounds() {
        let mut buffer = PlaybackBuffer::new(RATE, 0);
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
        let mut buffer = PlaybackBuffer::new(RATE, 0);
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
        let mut buffer = PlaybackBuffer::new(RATE, 0);
        buffer.push(&vec![0.0; RATE as usize]);
        buffer.clear();
        assert!(!buffer.quiet(SECOND));
    }
}
