use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

use tract_onnx::prelude::*;
use voice_core::turn::{Call, FRAME, GRAPH};

use crate::clock;
use crate::speaker::Decimator;

/// A judge further behind the microphone than this ends turns late.
const LAG: Duration = Duration::from_millis(200);

/// SAVA's streaming step: 40 ms of 16 kHz audio and the state the step before returned, to P(speech) of the frame three back, P(the turn has ended) and the next state.
pub struct Model {
    plan: TypedSimplePlan<TypedModel>,
    initial: TVec<Arc<Tensor>>,
}

impl Model {
    /// The graph in `directory`, beside the widened weights it reads in place.
    pub fn load(directory: &Path) -> Result<Model, String> {
        let failed = |error: TractError| format!("turn model: {error}");
        let model = tract_onnx::onnx().model_for_path(directory.join(GRAPH)).map_err(failed)?.into_optimized().map_err(failed)?;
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
        Stream { model: self, state: self.initial.iter().cloned().map(TValue::Const).collect() }
    }
}

/// One stream through the model.
pub struct Stream<'a> {
    model: &'a Model,
    state: TVec<TValue>,
}

impl Stream<'_> {
    /// P(speech) and P(the turn has ended) once `frame` is heard.
    fn run(&mut self, frame: &[f32]) -> Result<(f32, f32), String> {
        let failed = |error: TractError| format!("turn model: {error}");
        let mut inputs: TVec<TValue> = tvec!(Tensor::from_shape(&[1, FRAME], frame).map_err(failed)?.into());
        inputs.extend(self.state.iter().cloned());
        let mut outputs = self.model.plan.run(inputs).map_err(failed)?;
        let speech = outputs[0].as_slice::<f32>().map_err(failed)?[0];
        let turn = outputs[1].as_slice::<f32>().map_err(failed)?[0];
        self.state = outputs.drain(2..).collect();
        Ok((speech, turn))
    }
}

/// `voice-vr turn <audio>`: each 40 ms frame of a recording (mono 32-bit float at 16 kHz) as the judge hears it and whether a turn is open after it, then the time each frame took.
pub fn replay(args: &[String]) -> Result<(), String> {
    let [audio] = args else { return Err("usage: voice-vr turn <audio.f32>".into()) };
    let model = Model::load(&std::env::var_os("VOICE_VR_TURN_MODEL").map(PathBuf::from).ok_or("VOICE_VR_TURN_MODEL is not set")?)?;
    let bytes = std::fs::read(audio).map_err(|error| format!("{audio}: {error}"))?;
    let samples: Vec<f32> = voice_core::floats(&bytes).collect();
    let (mut stream, mut judge) = (model.stream(), voice_core::turn::Judge::default());
    let (mut took, mut open) = (Vec::new(), false);
    judge.heard(&samples, Duration::from_secs_f64(samples.len() as f64 / voice_core::RATE as f64));
    while let Some(frame) = judge.frame() {
        let index = took.len();
        let started = Instant::now();
        let (speech, turn) = stream.run(&frame)?;
        took.push(started.elapsed().as_secs_f64() * 1000.0);
        for call in judge.verdict(speech, turn) {
            match call {
                Call::Open => open = true,
                Call::Ended(_) => open = false,
                Call::Onset(_) | Call::Speech(_) => {}
            }
        }
        println!("{index} {speech:.4} {turn:.4} {}", u8::from(open));
    }
    took.sort_by(f64::total_cmp);
    let at = |share: f64| took.get(((took.len() as f64 - 1.0) * share).round() as usize).copied().unwrap_or(f64::NAN);
    println!("ms per frame: p50 {:.2} p95 {:.2} max {:.2} over {} frames", at(0.5), at(0.95), at(1.0), took.len());
    Ok(())
}

fn load() -> Result<Model, String> {
    let started = Instant::now();
    let model = std::env::var_os("VOICE_VR_TURN_MODEL").ok_or_else(|| "VOICE_VR_TURN_MODEL is not set".to_owned()).and_then(|path| Model::load(Path::new(&path)));
    match &model {
        Ok(_) => tracing::info!("turn model loaded in {:.1} s", started.elapsed().as_secs_f32()),
        Err(error) => tracing::error!("{error}: no conversation can hear"),
    }
    model
}

/// The turn model, loaded once for every session.
pub struct Judge(Arc<OnceLock<Result<Model, String>>>);

impl Judge {
    pub fn start() -> Judge {
        let model = Arc::new(OnceLock::new());
        let loading = model.clone();
        std::thread::spawn(move || {
            loading.get_or_init(load);
        });
        Judge(model)
    }

    /// A tap on a new session's microphone, judged on a thread of its own so that a slow verdict never holds up the capture; dropping the tap ends the thread.
    pub fn tap(&self) -> Tap {
        let (heard, hearing) = mpsc::channel();
        let (call, calls) = mpsc::channel();
        let model = self.0.clone();
        std::thread::spawn(move || {
            if let Err(error) = model.get_or_init(load).as_ref().map_err(String::clone).and_then(|model| judge(model, hearing, &call)) {
                let _ = call.send(Err(error));
            }
        });
        Tap { model: self.0.clone(), decimator: Decimator::new(), heard, calls }
    }
}

/// Samples at the model's rate, and when the last of them was captured.
type Heard = (Duration, Vec<f32>);

/// One session's microphone as the server is to hear it, and what the judge says happened in it.
pub struct Tap {
    model: Arc<OnceLock<Result<Model, String>>>,
    decimator: Decimator,
    heard: mpsc::Sender<Heard>,
    calls: mpsc::Receiver<Result<Call, String>>,
}

impl Tap {
    pub fn push(&mut self, frame: &[f32]) {
        let mut decimated = Vec::new();
        self.decimator.push(frame, &mut decimated);
        let _ = self.heard.send((clock::now(), decimated));
    }

    /// Whether the model has loaded, or why it cannot.
    pub fn ready(&self) -> Result<bool, String> {
        self.model.get().map_or(Ok(false), |model| model.as_ref().map(|_| true).map_err(String::clone))
    }

    /// The next call not yet taken, or why there will be no more.
    pub fn call(&self) -> Result<Option<Call>, String> {
        match self.calls.try_recv() {
            Ok(call) => call.map(Some),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err("the turn judge stopped".into()),
        }
    }
}

/// Judges a microphone from silence until its tap is dropped.
fn judge(model: &Model, hearing: mpsc::Receiver<Heard>, calls: &mpsc::Sender<Result<Call, String>>) -> Result<(), String> {
    let (mut stream, mut judge) = (model.stream(), voice_core::turn::Judge::default());
    let mut behind = false;
    for (at, samples) in hearing {
        let lag = clock::now().saturating_sub(at);
        if (lag > LAG) != behind {
            behind = lag > LAG;
            tracing::warn!("the turn judge {} the microphone: {} ms behind", if behind { "has fallen behind" } else { "has caught up with" }, lag.as_millis());
        }
        judge.heard(&samples, at);
        while let Some(frame) = judge.frame() {
            let (speech, turn) = stream.run(&frame)?;
            for call in judge.verdict(speech, turn) {
                match call {
                    Call::Open => tracing::info!("turn open"),
                    Call::Ended(_) => tracing::info!("turn ended"),
                    Call::Onset(_) | Call::Speech(_) => {}
                }
                if calls.send(Ok(call)).is_err() {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_that_cannot_load_ends_its_sessions_with_the_reason() {
        let judge = Judge(Arc::new(OnceLock::from(Err("no model".to_owned()))));
        let tap = judge.tap();
        assert_eq!(tap.ready(), Err("no model".into()));
        let ended = std::iter::from_fn(|| Some(tap.call())).find(|call| *call != Ok(None));
        assert_eq!(ended, Some(Err("no model".into())));
    }

    #[test]
    fn a_tap_hands_over_the_audio_of_a_turn_between_its_opening_and_its_end() {
        let recorded: Vec<f32> = voice_core::floats(&std::fs::read(format!("{}/leijun-sr-1.f32", std::env::var("VOICE_VR_SPEECH").expect("VOICE_VR_SPEECH names the recorded speech"))).unwrap()).collect();
        let judge = Judge::start();
        let mut tap = judge.tap();
        for frame in recorded.chunks(960).chain(std::iter::repeat_n(&[0.0; 960][..], 200)) {
            tap.push(frame);
        }
        // Without its sender the judge finishes what it was given and stops.
        tap.heard = mpsc::channel().0;
        let mut turn: Vec<Call> = tap.calls.iter().map(Result::unwrap).filter(|call| !matches!(call, Call::Onset(_))).collect();
        turn.truncate(turn.iter().position(|call| matches!(call, Call::Ended(_))).expect("the turn ends") + 1);
        assert_eq!(turn[0], Call::Open);
        let samples: usize = turn[1..turn.len() - 1].iter().map(|call| if let Call::Speech(samples) = call { samples.len() } else { panic!("{call:?} within a turn") }).sum();
        assert!(samples > voice_core::RATE, "{samples} samples");
    }

    #[test]
    fn the_judge_hears_recorded_speech_as_the_published_model_does() {
        let directory = std::env::var("VOICE_VR_SPEECH").expect("VOICE_VR_SPEECH names the recorded speech");
        let model = Model::load(Path::new(&std::env::var("VOICE_VR_TURN_MODEL").expect("VOICE_VR_TURN_MODEL names the model"))).unwrap();
        #[derive(serde::Deserialize)]
        struct Published {
            clips: std::collections::BTreeMap<String, Vec<(usize, f32, f32)>>,
        }
        let published: Published = serde_json::from_str(include_str!("../golden/turn.json")).unwrap();
        assert!(!published.clips.is_empty());
        for (name, frames) in published.clips {
            let samples: Vec<f32> = voice_core::floats(&std::fs::read(format!("{directory}/{name}.16k.f32")).unwrap()).collect();
            let mut stream = model.stream();
            let heard: Vec<(f32, f32)> = samples.chunks_exact(FRAME).map(|chunk| stream.run(chunk).unwrap()).collect();
            for (index, speech, turn) in frames {
                assert!((heard[index].0 - speech).abs() < 0.01 && (heard[index].1 - turn).abs() < 0.01, "{name} frame {index}: {:?} against {speech} {turn}", heard[index]);
            }
        }
    }
}
