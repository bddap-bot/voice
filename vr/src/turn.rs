use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tract_onnx::prelude::*;

use crate::speaker::Decimator;

const FRAME: usize = 640;
const RATE: usize = crate::audio::RATE as usize / crate::speaker::DECIMATION;
const SOURCE: &str = include_str!("../../docs/turn.js");
/// A judge further behind the microphone than this hands off on a stale call.
const LAG: Duration = Duration::from_millis(200);

/// `name: …,` inside the page's `export const TURN = { … }`, so the page and the overlay hold a thought alike.
fn constant(name: &str) -> f64 {
    let turn = &SOURCE[SOURCE.find("export const TURN = {").expect("turn.js has no TURN")..];
    let turn = &turn[..turn.find('}').expect("turn.js: TURN is unterminated")];
    let start = turn.find(&format!(" {name}: ")).unwrap_or_else(|| panic!("turn.js has no {name}")) + name.len() + 3;
    turn[start..start + turn[start..].find(',').unwrap()].trim().parse().unwrap_or_else(|_| panic!("turn.js: {name} is not a number"))
}

/// `export const NAME = '…';` in the page's turn.js.
fn name(constant: &str) -> &'static str {
    let start = SOURCE.find(&format!("export const {constant} = '")).unwrap_or_else(|| panic!("turn.js has no {constant}")) + constant.len() + 17;
    &SOURCE[start..start + SOURCE[start..].find('\'').unwrap()]
}

/// The quiet after the last word that releases a held hand-off the judge has not called ended.
pub fn quiet() -> Duration {
    Duration::from_millis(constant("quietMs") as u64)
}

/// The quiet after the last word that releases a held hand-off once the judge calls the turn ended.
pub fn settle() -> Duration {
    Duration::from_millis(constant("settleMs") as u64)
}

/// How much later than the latest of the last `lags()` measured turns Live's last word of a turn may arrive.
pub fn margin() -> Duration {
    Duration::from_millis(constant("marginMs") as u64)
}

pub fn lags() -> usize {
    constant("lags") as usize
}

pub fn pause() -> Duration {
    Duration::from_millis(constant("pauseMs") as u64)
}

pub fn over() -> Duration {
    Duration::from_millis(constant("overMs") as u64)
}

/// As an amplitude ratio.
pub fn echo() -> f32 {
    10f32.powf(constant("echoDb") as f32 / 20.0)
}

fn onset_frames() -> usize {
    constant("onsetFrames") as usize
}

/// The window the level of speech starting is read over.
pub fn onset_window() -> Duration {
    Duration::from_secs_f64((onset_frames() * FRAME) as f64 / RATE as f64)
}

/// What the judge reports: the turn opening again, the turn ending with when its speech ended, or speech starting with its RMS level over the newest `onset_frames()`.
pub enum Call {
    Open,
    Ended(Instant),
    Onset(f32),
}

/// The page's `TurnEnd`: a turn ends once speech was heard and the model calls the pause after it the end of a turn, and opens again on speech.
pub struct TurnEnd {
    speech: f32,
    turn: f32,
    speaking: bool,
    ended: bool,
}

impl Default for TurnEnd {
    fn default() -> TurnEnd {
        TurnEnd { speech: constant("speech") as f32, turn: constant("ended") as f32, speaking: false, ended: false }
    }
}

impl TurnEnd {
    pub fn frame(&mut self, speech: f32, turn: f32) -> bool {
        if speech >= self.speech {
            (self.speaking, self.ended) = (true, false);
        } else if self.speaking && turn >= self.turn {
            (self.speaking, self.ended) = (false, true);
        }
        self.ended
    }
}

/// SAVA's streaming step: 40 ms of 16 kHz audio and the state the step before returned, to P(speech) of the frame three back, P(the turn has ended) and the next state.
pub struct Model {
    plan: TypedSimplePlan<TypedModel>,
    initial: TVec<TValue>,
}

impl Model {
    /// The page's graph in `directory`, beside the published weights it reads in place.
    pub fn load(directory: &Path) -> Result<Model, String> {
        let failed = |error: TractError| format!("turn model: {error}");
        let model = tract_onnx::onnx().model_for_path(directory.join(name("GRAPH"))).map_err(failed)?.into_optimized().map_err(failed)?;
        for input in 1..model.inputs.len() {
            let (state, next) = (&model.node(model.inputs[input].node).name, model.outlet_label(model.outputs[input + 1]).unwrap_or_default());
            if next != format!("{state}_next") {
                return Err(format!("turn model: output {next} does not carry state {state}"));
            }
        }
        let initial = (1..model.inputs.len())
            .map(|input| {
                let fact = model.input_fact(input).map_err(failed)?;
                let shape = fact.shape.as_concrete().ok_or("turn model: a state of unknown shape")?;
                Ok(Tensor::zero_dt(fact.datum_type, shape).map_err(failed)?.into())
            })
            .collect::<Result<_, String>>()?;
        Ok(Model { plan: model.into_runnable().map_err(failed)?, initial })
    }

    pub fn stream(&self) -> Stream<'_> {
        Stream { model: self, state: self.initial.clone(), pending: Vec::new(), end: TurnEnd::default() }
    }
}

/// One stream through the model, as the page's `turnStream`.
pub struct Stream<'a> {
    model: &'a Model,
    state: TVec<TValue>,
    pending: Vec<f32>,
    end: TurnEnd,
}

/// One 40 ms frame's verdicts.
pub struct Frame {
    pub speech: f32,
    pub turn: f32,
    pub ended: bool,
}

impl Stream<'_> {
    pub fn push(&mut self, samples: &[f32]) -> Result<Vec<Frame>, String> {
        let failed = |error: TractError| format!("turn model: {error}");
        self.pending.extend_from_slice(samples);
        let mut frames = Vec::new();
        let whole = self.pending.len() - self.pending.len() % FRAME;
        for chunk in self.pending[..whole].chunks_exact(FRAME) {
            let mut inputs: TVec<TValue> = tvec!(Tensor::from_shape(&[1, FRAME], chunk).map_err(failed)?.into());
            inputs.extend(self.state.iter().cloned());
            let mut outputs = self.model.plan.run(inputs).map_err(failed)?;
            let speech = outputs[0].as_slice::<f32>().map_err(failed)?[0];
            let turn = outputs[1].as_slice::<f32>().map_err(failed)?[0];
            self.state = outputs.drain(2..).collect();
            frames.push(Frame { speech, turn, ended: self.end.frame(speech, turn) });
        }
        self.pending.drain(..whole);
        Ok(frames)
    }
}

/// `voice-vr turn <audio>`: each 40 ms frame of a recording (mono 32-bit float at 16 kHz) as the judge hears it, then the time each frame took.
pub fn replay(args: &[String]) -> Result<(), String> {
    let [audio] = args else { return Err("usage: voice-vr turn <audio.f32>".into()) };
    let model = Model::load(&std::env::var_os("VOICE_VR_TURN_MODEL").map(PathBuf::from).ok_or("VOICE_VR_TURN_MODEL is not set")?)?;
    let bytes = std::fs::read(audio).map_err(|error| format!("{audio}: {error}"))?;
    let samples: Vec<f32> = crate::audio::floats(&bytes).collect();
    let mut stream = model.stream();
    let mut took = Vec::new();
    for (index, chunk) in samples.chunks_exact(FRAME).enumerate() {
        let started = Instant::now();
        let frame = stream.push(chunk)?.pop().ok_or("a whole frame gave no verdict")?;
        took.push(started.elapsed().as_secs_f64() * 1000.0);
        println!("{index} {:.4} {:.4} {}", frame.speech, frame.turn, u8::from(frame.ended));
    }
    took.sort_by(f64::total_cmp);
    let at = |share: f64| took.get(((took.len() as f64 - 1.0) * share).round() as usize).copied().unwrap_or(f64::NAN);
    println!("ms per frame: p50 {:.2} p95 {:.2} max {:.2} over {} frames", at(0.5), at(0.95), at(1.0), took.len());
    Ok(())
}

/// What a tap hears, under the number of the session it belongs to: a session that has ended may still send a frame or two.
enum Heard {
    Start(u64),
    Audio(u64, Instant, Vec<f32>),
}

/// The judge's tap on one session's microphone, as Live hears it: at the model's rate.
pub struct Tap {
    decimator: Decimator,
    heard: mpsc::Sender<Heard>,
    session: u64,
}

impl Tap {
    pub fn push(&mut self, frame: &[f32]) {
        let mut decimated = Vec::new();
        self.decimator.push(frame, &mut decimated);
        let _ = self.heard.send(Heard::Audio(self.session, Instant::now(), decimated));
    }
}

/// SAVA on its own thread, streaming what Live hears, so a verdict never holds up a rendered frame; it reports each change of whether the turn has ended, and each start of speech.
pub struct Judge {
    heard: mpsc::Sender<Heard>,
    calls: mpsc::Receiver<Call>,
    sessions: AtomicU64,
}

impl Judge {
    pub fn start() -> Judge {
        let (heard, hearing) = mpsc::channel::<Heard>();
        let (call, calls) = mpsc::channel();
        std::thread::spawn(move || {
            let started = Instant::now();
            let model = match std::env::var_os("VOICE_VR_TURN_MODEL").map(PathBuf::from).ok_or_else(|| "VOICE_VR_TURN_MODEL is not set".to_owned()).and_then(|path| Model::load(&path)) {
                Ok(model) => model,
                Err(error) => return tracing::warn!("{error}: every hand-off waits for the quiet"),
            };
            tracing::info!("turn model loaded in {:.1} s", started.elapsed().as_secs_f32());
            let mut stream = None;
            let mut current = 0;
            let mut ended = false;
            let mut voiced = false;
            let speech = constant("speech") as f32;
            let mut recent: std::collections::VecDeque<f32> = std::collections::VecDeque::with_capacity(onset_frames() * FRAME);
            let onset = onset_frames() * FRAME;
            let (mut received, mut heard_at, mut frames, mut voiced_to) = (0usize, Instant::now(), 0usize, 0usize);
            let mut behind = false;
            while let Ok(heard) = hearing.recv() {
                let samples = match heard {
                    Heard::Start(session) => {
                        current = session;
                        stream = Some(model.stream());
                        (ended, voiced) = (false, false);
                        (received, frames, voiced_to) = (0, 0, 0);
                        if call.send(Call::Open).is_err() {
                            return;
                        }
                        continue;
                    }
                    Heard::Audio(session, at, samples) if session == current => {
                        received += samples.len();
                        heard_at = at;
                        let lag = at.elapsed();
                        if (lag > LAG) != behind {
                            behind = lag > LAG;
                            tracing::warn!("the turn judge {} the microphone: {} ms behind", if behind { "has fallen behind" } else { "has caught up with" }, lag.as_millis());
                        }
                        samples
                    }
                    Heard::Audio(..) => continue,
                };
                let Some(live) = &mut stream else { continue };
                recent.extend(&samples);
                recent.drain(..recent.len().saturating_sub(onset));
                let verdicts = match live.push(&samples) {
                    Ok(verdicts) => verdicts,
                    Err(error) => {
                        tracing::warn!("{error}: hand-offs wait for the quiet until the next session");
                        stream = None;
                        (ended, voiced) = (false, false);
                        if call.send(Call::Open).is_err() {
                            return;
                        }
                        continue;
                    }
                };
                for frame in verdicts {
                    let index = frames;
                    frames += 1;
                    let starts = frame.speech >= speech && !voiced;
                    voiced = frame.speech >= speech;
                    if voiced {
                        voiced_to = index.saturating_sub(2) * FRAME;
                    }
                    if starts && call.send(Call::Onset(crate::audio::level(recent.make_contiguous()))).is_err() {
                        return;
                    }
                    if frame.ended == ended {
                        continue;
                    }
                    ended = frame.ended;
                    tracing::info!("turn {}", if ended { "ended" } else { "open" });
                    let end = heard_at.checked_sub(Duration::from_secs_f64((received - voiced_to) as f64 / RATE as f64)).unwrap_or(heard_at);
                    if call.send(if ended { Call::Ended(end) } else { Call::Open }).is_err() {
                        return;
                    }
                }
            }
        });
        Judge { heard, calls, sessions: AtomicU64::new(0) }
    }

    /// A tap on a new session's microphone: its stream starts from silence.
    pub fn tap(&self) -> Tap {
        let session = self.sessions.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = self.heard.send(Heard::Start(session));
        Tap { decimator: Decimator::new(), heard: self.heard.clone(), session }
    }

    /// Each change since the last call of whether the turn has ended, and each start of speech.
    pub fn calls(&self) -> Vec<Call> {
        self.calls.try_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speech(name: &str) -> Vec<f32> {
        let directory = std::env::var("VOICE_VR_SPEECH").expect("VOICE_VR_SPEECH names the recorded speech");
        let bytes = std::fs::read(format!("{directory}/{name}.16k.f32")).unwrap();
        bytes.chunks_exact(4).map(|chunk| f32::from_le_bytes(chunk.try_into().unwrap())).collect()
    }

    /// The page's verdicts on the same recordings, from `vr/golden/turn.json`.
    #[test]
    fn the_overlay_hears_speech_as_the_page_does() {
        let model = Model::load(Path::new(&std::env::var("VOICE_VR_TURN_MODEL").expect("VOICE_VR_TURN_MODEL names the model"))).unwrap();
        let golden: serde_json::Value = serde_json::from_str(include_str!("../golden/turn.json")).unwrap();
        let clips = golden["clips"].as_array().unwrap();
        assert!(!clips.is_empty());
        for clip in clips {
            let name = clip["name"].as_str().unwrap();
            let frames = model.stream().push(&speech(name)).unwrap();
            let page = clip["frames"].as_array().unwrap();
            assert_eq!(frames.len(), page.len(), "{name}");
            for (index, (frame, page)) in frames.iter().zip(page).enumerate() {
                let (speech, turn, ended) = (page[0].as_f64().unwrap() as f32, page[1].as_f64().unwrap() as f32, page[2].as_u64().unwrap() == 1);
                assert!((frame.speech - speech).abs() < 0.01 && (frame.turn - turn).abs() < 0.01, "{name} frame {index}: {} {} against the page's {speech} {turn}", frame.speech, frame.turn);
                assert_eq!(frame.ended, ended, "{name} frame {index}");
            }
        }
    }

    #[test]
    fn the_page_constants_parse() {
        assert_eq!((margin(), lags(), onset_window()), (Duration::from_millis(300), 8, Duration::from_millis(160)));
        assert_eq!((quiet(), settle(), pause(), over(), constant("echoDb"), constant("speech"), constant("ended"), name("GRAPH")), (Duration::from_secs(3), Duration::from_secs(1), Duration::from_secs(2), Duration::from_millis(500), 0.0, 0.5, 0.9, "sava.onnx"));
    }

    #[test]
    fn a_turn_ends_once_speech_was_heard_and_opens_again_on_speech() {
        let mut end = TurnEnd::default();
        assert!(!end.frame(0.1, 0.99), "no turn ends before any speech");
        assert!(!end.frame(0.9, 0.1));
        assert!(!end.frame(0.2, 0.89));
        assert!(end.frame(0.2, 0.9));
        assert!(end.frame(0.2, 0.1), "an ended turn stays ended through the quiet");
        assert!(!end.frame(0.5, 0.1));
    }
}
