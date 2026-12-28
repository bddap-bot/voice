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
/// The quiet that ends a turn the model never calls ended: longer than the pause between the sentences of one spoken request.
const QUIET: Duration = Duration::from_secs(3);
/// How much of what came before the model heard speech goes with it: the model answers for the frame three back, and hears a soft first sound late.
const LEAD: usize = RATE * 6 / 10;
/// Speech starting over a reply pauses it this long: longer than the words of an interruption take to be heard, so a real one is discarded before it would play on.
pub const PAUSE: Duration = Duration::from_secs(2);
/// A reply this recent, or queued, is being talked over; its loudest over about this long is what its echo is weighed against.
pub const OVER: Duration = Duration::from_millis(500);
/// Speech at the microphone quieter than this share of a reply's is taken for what echo cancellation left of the reply.
pub const ECHO: f32 = 1.0;
/// The model's P(speech) is for the frame three back, so the level of speech it hears start is read over the newest four.
const ONSET_FRAMES: usize = 4;
pub const ONSET: Duration = Duration::from_millis((ONSET_FRAMES * FRAME * 1000 / RATE) as u64);

/// What the judge reports, in the order it happened.
#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    /// Speech started, with its RMS level over the newest `ONSET`.
    Onset(f32),
    /// A turn began.
    Open,
    /// The turn's next samples.
    Speech(Vec<f32>),
    /// The turn is over, and when its speech ended.
    Ended(Duration),
}

/// The turn judge over one microphone stream, whose model its caller runs: `heard` takes what was captured, `frame` gives each frame to run, and `verdict` takes its answer.
#[derive(Default)]
pub struct Judge {
    pending: VecDeque<f32>,
    recent: VecDeque<f32>,
    /// What was judged and has not gone out with a turn.
    unsent: VecDeque<f32>,
    voiced: bool,
    open: bool,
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
        (self.pending.len() >= FRAME).then(|| {
            let frame: Vec<f32> = self.pending.drain(..FRAME).collect();
            self.unsent.extend(&frame);
            frame
        })
    }

    /// What the model's answer for the newest frame says happened. A turn opens on speech, and ends once the model calls the pause after it the end of a turn or the quiet has lasted.
    pub fn verdict(&mut self, speech: f32, turn: f32) -> Vec<Call> {
        let index = self.frames;
        self.frames += 1;
        let voiced = speech >= SPEECH;
        let mut calls = Vec::new();
        if voiced {
            self.voiced_to = index.saturating_sub(2) * FRAME;
            if !self.voiced {
                calls.push(Call::Onset(crate::level(self.recent.make_contiguous())));
            }
            if !self.open {
                calls.push(Call::Open);
            }
            self.open = true;
        }
        self.voiced = voiced;
        if !self.open {
            self.unsent.drain(..self.unsent.len().saturating_sub(LEAD));
            return calls;
        }
        calls.push(Call::Speech(self.unsent.drain(..).collect()));
        let quiet = self.frames * FRAME - self.voiced_to;
        if !voiced && (turn >= ENDED || quiet as f64 >= QUIET.as_secs_f64() * RATE as f64) {
            self.open = false;
            calls.push(Call::Ended(self.heard_at.saturating_sub(Duration::from_secs_f64((self.received - self.voiced_to) as f64 / RATE as f64))));
        }
        calls
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `count` frames of one level through the judge, and what each reports.
    fn run(judge: &mut Judge, count: usize, level: f32, speech: f32, turn: f32) -> Vec<Call> {
        (0..count).flat_map(|_| {
            judge.heard(&[level; FRAME], judge.heard_at + Duration::from_millis(40));
            judge.frame().unwrap();
            judge.verdict(speech, turn)
        }).collect()
    }

    fn names(calls: &[Call]) -> Vec<&'static str> {
        let mut names: Vec<_> = calls.iter().map(|call| match call { Call::Onset(_) => "onset", Call::Open => "open", Call::Speech(_) => "speech", Call::Ended(_) => "ended" }).collect();
        names.dedup();
        names
    }

    fn samples(calls: &[Call]) -> usize {
        calls.iter().map(|call| if let Call::Speech(samples) = call { samples.len() } else { 0 }).sum()
    }

    #[test]
    fn a_turn_carries_its_speech_and_a_lead_and_ends_when_the_model_says_so() {
        let mut judge = Judge::default();
        assert!(run(&mut judge, 50, 0.0, 0.1, 0.99).is_empty(), "no turn ends before any speech");
        let spoken = run(&mut judge, 10, 0.5, 0.9, 0.1);
        assert_eq!(names(&spoken), ["onset", "open", "speech"]);
        assert_eq!(samples(&spoken), LEAD + 10 * FRAME, "what came just before the speech goes first");
        assert_eq!(names(&run(&mut judge, 5, 0.0, 0.1, ENDED - 0.01)), ["speech"], "a pause the model hears as unfinished keeps the turn open");
        let ended = run(&mut judge, 1, 0.0, 0.1, ENDED);
        assert_eq!(ended[1..], [Call::Ended(Duration::from_millis(40 * 57))], "speech last heard with frame 59 ended with frame 56");
        assert!(run(&mut judge, 3, 0.0, 0.1, ENDED).is_empty());
        let again = run(&mut judge, 1, 0.5, 0.9, 0.1);
        assert_eq!((names(&again), samples(&again)), (vec!["onset", "open", "speech"], 4 * FRAME), "nothing goes out twice");
    }

    #[test]
    fn a_turn_the_model_never_calls_ended_ends_with_the_quiet() {
        let mut judge = Judge::default();
        run(&mut judge, 10, 0.5, 0.9, 0.1);
        assert_eq!(names(&run(&mut judge, 71, 0.0, 0.1, 0.1)), ["speech"]);
        assert_eq!(names(&run(&mut judge, 2, 0.0, 0.1, 0.1)), ["speech", "ended"]);
    }

    #[test]
    fn each_start_of_speech_in_a_turn_is_reported_with_its_level() {
        let mut judge = Judge::default();
        run(&mut judge, 10, 0.5, 0.9, 0.1);
        run(&mut judge, 5, 0.0, 0.1, 0.1);
        let calls = run(&mut judge, 1, 0.1, 0.6, 0.9);
        assert!(matches!(calls[..], [Call::Onset(level), Call::Speech(_)] if level > 0.0 && level < 0.1), "{calls:?}");
    }
}
