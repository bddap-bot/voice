use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tract_onnx::prelude::*;
use voice_core::turn::{Call, FRAME, GRAPH};

use crate::clock;
use crate::speaker::Decimator;

/// A judge further behind the microphone than this hands off on a stale call.
const LAG: Duration = Duration::from_millis(200);

/// SAVA's streaming step: 40 ms of 16 kHz audio and the state the step before returned, to P(speech) of the frame three back, P(the turn has ended) and the next state.
pub struct Model {
    plan: TypedSimplePlan<TypedModel>,
    initial: TVec<TValue>,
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
        Stream { model: self, state: self.initial.clone() }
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

/// `voice-vr turn <audio>`: each 40 ms frame of a recording (mono 32-bit float at 16 kHz) as the judge hears it, then the time each frame took.
pub fn replay(args: &[String]) -> Result<(), String> {
    let [audio] = args else { return Err("usage: voice-vr turn <audio.f32>".into()) };
    let model = Model::load(&std::env::var_os("VOICE_VR_TURN_MODEL").map(PathBuf::from).ok_or("VOICE_VR_TURN_MODEL is not set")?)?;
    let bytes = std::fs::read(audio).map_err(|error| format!("{audio}: {error}"))?;
    let samples: Vec<f32> = crate::audio::floats(&bytes).collect();
    let (mut stream, mut judge) = (model.stream(), voice_core::turn::Judge::default());
    let mut took = Vec::new();
    for (index, chunk) in samples.chunks_exact(FRAME).enumerate() {
        let started = Instant::now();
        let (speech, turn) = stream.run(chunk)?;
        took.push(started.elapsed().as_secs_f64() * 1000.0);
        println!("{index} {speech:.4} {turn:.4} {}", u8::from(judge.verdict(speech, turn).0));
    }
    took.sort_by(f64::total_cmp);
    let at = |share: f64| took.get(((took.len() as f64 - 1.0) * share).round() as usize).copied().unwrap_or(f64::NAN);
    println!("ms per frame: p50 {:.2} p95 {:.2} max {:.2} over {} frames", at(0.5), at(0.95), at(1.0), took.len());
    Ok(())
}

/// What a tap hears, under the number of the session it belongs to: a session that has ended may still send a frame or two.
enum Heard {
    Start(u64),
    Audio(u64, Duration, Vec<f32>),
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
        let _ = self.heard.send(Heard::Audio(self.session, clock::now(), decimated));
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
            let mut current = 0;
            let mut hearing_now: Option<(Stream, voice_core::turn::Judge)> = None;
            let mut behind = false;
            while let Ok(heard) = hearing.recv() {
                let (samples, at) = match heard {
                    Heard::Start(session) => {
                        current = session;
                        hearing_now = Some((model.stream(), voice_core::turn::Judge::default()));
                        if call.send(Call::Open).is_err() {
                            return;
                        }
                        continue;
                    }
                    Heard::Audio(session, at, samples) if session == current => (samples, at),
                    Heard::Audio(..) => continue,
                };
                let lag = clock::now().saturating_sub(at);
                if (lag > LAG) != behind {
                    behind = lag > LAG;
                    tracing::warn!("the turn judge {} the microphone: {} ms behind", if behind { "has fallen behind" } else { "has caught up with" }, lag.as_millis());
                }
                let Some((stream, judge)) = &mut hearing_now else { continue };
                judge.heard(&samples, at);
                let mut calls = Vec::new();
                let judged = std::iter::from_fn(|| judge.frame()).map(|frame| stream.run(&frame)).collect::<Vec<_>>();
                for verdict in judged {
                    match verdict {
                        Ok((speech, turn)) => calls.extend(judge.verdict(speech, turn).1),
                        Err(error) => {
                            tracing::warn!("{error}: hand-offs wait for the quiet until the next session");
                            hearing_now = None;
                            calls = vec![Call::Open];
                            break;
                        }
                    }
                }
                for each in calls {
                    match each {
                        Call::Ended(_) => tracing::info!("turn ended"),
                        Call::Open => tracing::info!("turn open"),
                        Call::Onset(_) => {}
                    }
                    if call.send(each).is_err() {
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
            let samples: Vec<f32> = crate::audio::floats(&std::fs::read(format!("{directory}/{name}.16k.f32")).unwrap()).collect();
            let mut stream = model.stream();
            let heard: Vec<(f32, f32)> = samples.chunks_exact(FRAME).map(|chunk| stream.run(chunk).unwrap()).collect();
            for (index, speech, turn) in frames {
                assert!((heard[index].0 - speech).abs() < 0.01 && (heard[index].1 - turn).abs() < 0.01, "{name} frame {index}: {:?} against {speech} {turn}", heard[index]);
            }
        }
    }
}
