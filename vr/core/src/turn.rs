use std::collections::VecDeque;
use std::time::Duration;

use crate::RATE;

/// SAVA (Apache-2.0): P(speech) and P(the turn has ended) every `FRAME` of audio; docs/turn/sava.onnx is its streaming step over these weights.
pub const URL: &str = "https://huggingface.co/inworld/sava/resolve/1beae7c1dd0df6b0f92030644fc905eb087dc6a0/sava.safetensors";
pub const SHA256: &str = "aa610ee9b5d3d1be96f70581a8a3affe7cf20d06816b4ada1efdd8ab6274be34";
pub const GRAPH: &str = "sava.onnx";
/// The weights as the graph reads them: published as bf16, the top half of each f32, and widened, which costs the runtimes nothing at load.
pub const WEIGHTS: &str = "sava.f32";
pub const FRAME: usize = 640;

const SPEECH: f32 = 0.5;
const ENDED: f32 = 0.9;
/// The quiet after the last word that releases a held hand-off the judge has not called ended: longer than the pause between the sentences of one spoken request.
pub const QUIET: Duration = Duration::from_secs(3);
/// The longest a held hand-off waits after the last word once the judge calls the turn ended: longer than the gap between two words of Live's transcript, 0.73 s at most in recorded sessions, so a hand-off carries the whole request.
pub const SETTLE: Duration = Duration::from_secs(1);
/// How much later than the latest of the last `LAGS` measured turns Live's last word of a turn may arrive after the speech ended: 0.2 s at most between turns of recorded sessions.
pub const MARGIN: Duration = Duration::from_millis(300);
pub const LAGS: usize = 8;
/// Speech starting over Live's pauses it this long: longer than Live takes to transcribe the first words of an interruption, 1.6 s at most in recorded sessions, so a real one is discarded before it would play on.
pub const PAUSE: Duration = Duration::from_secs(2);
/// Live's speech this recent, or queued, is being talked over; its loudest over about this long is what its echo is weighed against.
pub const OVER: Duration = Duration::from_millis(500);
/// Speech at the microphone quieter than this share of Live's is taken for what echo cancellation left of Live's own voice.
pub const ECHO: f32 = 1.0;
/// The judge's P(speech) is for the frame three back, so the level of speech it hears start is read over the newest four.
const ONSET_FRAMES: usize = 4;
pub const ONSET: Duration = Duration::from_millis((ONSET_FRAMES * FRAME * 1000 / RATE) as u64);

/// What the judge reports: the turn opening again, the turn ending with when its speech ended, or speech starting with its RMS level over the newest `ONSET`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Call {
    Open,
    Ended(Duration),
    Onset(f32),
}

/// A turn ends once speech was heard and the model calls the pause after it the end of a turn, and opens again on speech.
#[derive(Default)]
struct TurnEnd {
    speaking: bool,
    ended: bool,
}

impl TurnEnd {
    fn frame(&mut self, speech: f32, turn: f32) -> bool {
        if speech >= SPEECH {
            (self.speaking, self.ended) = (true, false);
        } else if self.speaking && turn >= ENDED {
            (self.speaking, self.ended) = (false, true);
        }
        self.ended
    }
}

/// The turn judge over one microphone stream, whose model its caller runs: `heard` takes what was captured, `frame` gives each frame to run, and `verdict` takes its answer.
#[derive(Default)]
pub struct Judge {
    end: TurnEnd,
    pending: VecDeque<f32>,
    recent: VecDeque<f32>,
    voiced: bool,
    received: usize,
    heard_at: Duration,
    frames: usize,
    voiced_to: usize,
}

impl Judge {
    /// `at` is when the last of `samples` was heard.
    pub fn heard(&mut self, samples: &[f32], at: Duration) {
        self.received += samples.len();
        self.heard_at = at;
        self.pending.extend(samples);
        self.recent.extend(samples);
        self.recent.drain(..self.recent.len().saturating_sub(ONSET_FRAMES * FRAME));
    }

    pub fn frame(&mut self) -> Option<Vec<f32>> {
        (self.pending.len() >= FRAME).then(|| self.pending.drain(..FRAME).collect())
    }

    /// Whether the turn sounds ended after this frame, and what changed.
    pub fn verdict(&mut self, speech: f32, turn: f32) -> (bool, Vec<Call>) {
        let index = self.frames;
        self.frames += 1;
        let voiced = speech >= SPEECH;
        if voiced {
            self.voiced_to = index.saturating_sub(2) * FRAME;
        }
        let mut calls = Vec::new();
        if voiced && !self.voiced {
            calls.push(Call::Onset(crate::level(self.recent.make_contiguous())));
        }
        self.voiced = voiced;
        let was = self.end.ended;
        let ended = self.end.frame(speech, turn);
        if ended != was {
            calls.push(if ended { Call::Ended(self.heard_at.saturating_sub(Duration::from_secs_f64((self.received - self.voiced_to) as f64 / RATE as f64))) } else { Call::Open });
        }
        (ended, calls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_ends_once_speech_was_heard_and_opens_again_on_speech() {
        let mut end = TurnEnd::default();
        assert!(!end.frame(0.1, 0.99), "no turn ends before any speech");
        assert!(!end.frame(0.9, 0.1));
        assert!(!end.frame(0.2, ENDED - 0.01), "a pause the model hears as unfinished keeps the turn open");
        assert!(end.frame(0.2, ENDED));
        assert!(end.frame(0.2, 0.1), "an ended turn stays ended through the quiet");
        assert!(!end.frame(SPEECH, 0.1));
    }

    #[test]
    fn the_judge_frames_what_it_hears_and_says_when_speech_starts_and_where_it_ended() {
        let mut judge = Judge::default();
        let mut calls = Vec::new();
        let ms = Duration::from_millis;
        for chunk in 0..10u64 {
            judge.heard(&[if chunk < 5 { 0.5 } else { 0.0 }; 1600], ms(1100 + chunk * 100));
            while let Some(frame) = judge.frame() {
                assert_eq!(frame.len(), FRAME);
                let at = judge.frames;
                calls.extend(judge.verdict(if (3..15).contains(&at) { 0.9 } else { 0.1 }, if at >= 20 { 0.95 } else { 0.1 }).1.into_iter().map(|call| (at, call)));
            }
        }
        assert_eq!(judge.frames, 25);
        assert_eq!(calls, [(3, Call::Onset(0.5)), (20, Call::Ended(ms(1000 + 12 * 40)))], "speech last heard with frame 14 ended with frame 11");
        judge.heard(&[0.1; FRAME], ms(2100));
        judge.frame().unwrap();
        let (ended, calls) = judge.verdict(0.6, 0.9);
        assert!(!ended && matches!(calls[..], [Call::Onset(level), Call::Open] if level > 0.0 && level < 0.1));
    }
}
