use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tract_onnx::prelude::*;
use voice_core::speaker::{Enrollment, Gate, GrantedAudio, Listener, Report, BINS, CHUNK, SHA256, THRESHOLD, WINDOWS};

pub const DECIMATION: usize = crate::audio::RATE as usize / voice_core::RATE;
const TAPS: usize = 127;

/// The capture rate brought down to the filter's, low-passed below the new Nyquist rate.
pub struct Decimator {
    taps: Vec<f32>,
    history: VecDeque<f32>,
    phase: usize,
}

impl Decimator {
    pub fn new() -> Decimator {
        let cutoff = 0.45 / DECIMATION as f64;
        let middle = (TAPS - 1) as f64 / 2.0;
        let raw: Vec<f64> = (0..TAPS)
            .map(|index| {
                let x = index as f64 - middle;
                let sinc = if x == 0.0 { 2.0 * cutoff } else { (2.0 * std::f64::consts::PI * cutoff * x).sin() / (std::f64::consts::PI * x) };
                let blackman = 0.42 - 0.5 * (2.0 * std::f64::consts::PI * index as f64 / (TAPS - 1) as f64).cos() + 0.08 * (4.0 * std::f64::consts::PI * index as f64 / (TAPS - 1) as f64).cos();
                sinc * blackman
            })
            .collect();
        let gain: f64 = raw.iter().sum();
        Decimator { taps: raw.iter().map(|tap| (tap / gain) as f32).collect(), history: VecDeque::from(vec![0.0; TAPS]), phase: 0 }
    }

    pub fn push(&mut self, input: &[f32], output: &mut Vec<f32>) {
        for &sample in input {
            self.history.pop_front();
            self.history.push_back(sample);
            self.phase += 1;
            if self.phase == DECIMATION {
                self.phase = 0;
                output.push(self.history.iter().zip(&self.taps).map(|(sample, tap)| sample * tap).sum());
            }
        }
    }
}

/// The pinned speaker-embedding model.
pub struct Model {
    plan: TypedSimplePlan<TypedModel>,
}

impl Model {
    pub fn load(path: &std::path::Path) -> Result<Model, String> {
        let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
        let digest: String = Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect();
        if digest != SHA256 {
            return Err(format!("{}: the speaker model failed its integrity check", path.display()));
        }
        let failed = |error: TractError| format!("speaker model: {error}");
        let mut model = tract_onnx::onnx().model_for_read(&mut &bytes[..]).map_err(failed)?;
        let frames = model.symbols.sym("T");
        model.set_input_fact(0, f32::fact([1.to_dim(), frames.to_dim(), (BINS as i64).to_dim()]).into()).map_err(failed)?;
        Ok(Model { plan: model.into_optimized().map_err(failed)?.into_runnable().map_err(failed)? })
    }

    pub fn embed(&self, features: &[f32], frames: usize) -> Result<Vec<f32>, String> {
        let failed = |error: TractError| format!("speaker model: {error}");
        let input = Tensor::from_shape(&[1, frames, BINS], features).map_err(failed)?;
        let output = self.plan.run(tvec!(input.into())).map_err(failed)?;
        Ok(output[0].as_slice::<f32>().map_err(failed)?.to_vec())
    }
}

/// The model the overlay was built with, loaded once it loads; `prepare` starts the load early.
pub fn model() -> Result<&'static Model, String> {
    static MODEL: OnceLock<Model> = OnceLock::new();
    static LOADING: Mutex<()> = Mutex::new(());
    let _loading = LOADING.lock().unwrap();
    if let Some(model) = MODEL.get() {
        return Ok(model);
    }
    let path = std::env::var_os("VOICE_VR_SPEAKER_MODEL").map(PathBuf::from).ok_or("VOICE_VR_SPEAKER_MODEL is not set")?;
    let started = Instant::now();
    let model = Model::load(&path)?;
    tracing::info!("speaker model loaded in {:.1} s", started.elapsed().as_secs_f32());
    Ok(MODEL.get_or_init(|| model))
}

pub fn prepare() {
    std::thread::spawn(|| {
        if let Err(error) = model() {
            tracing::warn!("{error}");
        }
    });
}

/// What the microphone feeds: the listener directly, the listener through the filter for a voiceprint, or an enrollment while the listener hears silence.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Mode {
    #[default]
    Open,
    Filter(Arc<[f32]>),
    Learn,
}

/// The wanted mode, set by the overlay, and what the session's filter reports back.
#[derive(Default)]
pub struct Hearing {
    mode: Mode,
    generation: u64,
    pub reports: Vec<Result<Report, String>>,
}

impl Hearing {
    #[cfg(test)]
    pub fn mode(&self) -> &Mode {
        &self.mode
    }

    pub fn set(&mut self, mode: Mode) {
        if self.mode != mode {
            self.mode = mode;
            self.generation += 1;
            self.reports.clear();
        }
    }
}

/// A thread running the gate or the enrollment over chunks at the filter's rate, one model run at a time.
/// The count of chunks it has finished lets tests pace frames by work done rather than by the host's clock.
fn worker(mode: &Mode) -> (mpsc::Sender<Vec<f32>>, mpsc::Receiver<Result<Report, String>>, Arc<AtomicUsize>) {
    let (chunks, received) = mpsc::channel::<Vec<f32>>();
    let (send, heard) = mpsc::channel();
    let digested = Arc::new(AtomicUsize::new(0));
    let mode = mode.clone();
    let counted = digested.clone();
    std::thread::spawn(move || {
        let model = match model() {
            Ok(model) => model,
            Err(error) => return drop(send.send(Err(error))),
        };
        let mut listener: Box<dyn Listener> = match mode {
            Mode::Filter(print) => Box::new(Gate::new(print.to_vec())),
            Mode::Learn => Box::new(Enrollment::new(WINDOWS)),
            Mode::Open => unreachable!("an open microphone needs no worker"),
        };
        let result = received.iter().try_for_each(|mut chunk| {
            let mut taken = 1;
            chunk.extend(received.try_iter().inspect(|_| taken += 1).flatten());
            listener.push(&chunk);
            while let Some((features, frames)) = listener.wanted() {
                let started = Instant::now();
                let embedding = model.embed(&features, frames)?;
                listener.embedded(&embedding, started.elapsed().as_millis() as u64);
            }
            for report in listener.reports() {
                let _ = send.send(Ok(report));
            }
            counted.fetch_add(taken, Ordering::Release);
            Ok(())
        });
        if let Err(error) = result {
            let _ = send.send(Err(error));
        }
    });
    (chunks, heard, digested)
}

struct Running {
    chunks: mpsc::Sender<Vec<f32>>,
    heard: mpsc::Receiver<Result<Report, String>>,
    decimator: Decimator,
    chunk: Vec<f32>,
    granted: GrantedAudio,
    failed: bool,
    gap: crate::audio::AudioGap,
    #[cfg(test)]
    sent: usize,
    #[cfg(test)]
    digested: Arc<AtomicUsize>,
}

/// The session side of the filter: what the listener hears of each captured frame.
pub struct Ear {
    call: String,
    hearing: Arc<Mutex<Hearing>>,
    running: Option<(u64, Mode, Running)>,
}

impl Ear {
    pub fn new(hearing: Arc<Mutex<Hearing>>, call: String) -> Ear {
        Ear { hearing, call, running: None }
    }

    /// Starts afresh at the next frame.
    pub fn reset(&mut self) {
        self.running = None;
    }

    pub fn hear(&mut self, frame: &mut [f32]) {
        let mut hearing = self.hearing.lock().unwrap();
        if hearing.mode == Mode::Open {
            self.running = None;
            return;
        }
        if self.running.as_ref().is_none_or(|(generation, ..)| *generation != hearing.generation) {
            let (chunks, heard, _digested) = worker(&hearing.mode);
            let granted = GrantedAudio::new(10 * crate::audio::RATE as usize);
            let running = Running {
                chunks,
                heard,
                decimator: Decimator::new(),
                chunk: Vec::new(),
                granted,
                failed: false,
                gap: crate::audio::AudioGap::new("speaker-filter-withheld", &self.call),
                #[cfg(test)]
                sent: 0,
                #[cfg(test)]
                digested: _digested,
            };
            self.running = Some((hearing.generation, hearing.mode.clone(), running));
        }
        let (_, mode, running) = self.running.as_mut().unwrap();
        let mut decimated = Vec::new();
        running.decimator.push(frame, &mut decimated);
        running.chunk.extend(decimated);
        if running.chunk.len() >= CHUNK {
            let _ = running.chunks.send(std::mem::take(&mut running.chunk));
            #[cfg(test)]
            {
                running.sent += 1;
            }
        }
        running.granted.write(frame);
        for event in running.heard.try_iter() {
            match &event {
                Ok(Report::Open(at)) => running.granted.open(at * DECIMATION as i64),
                Ok(Report::Close(at)) => running.granted.close(at * DECIMATION as i64),
                Ok(score @ Report::Score { .. }) => tracing::info!(layer = "speaker-filter", threshold = THRESHOLD, "speaker {score:?}"),
                Err(error) if !running.failed => {
                    tracing::warn!("speaker filter off, hearing everyone: {error}");
                    running.failed = true;
                }
                _ => {}
            }
            if !matches!(event, Ok(Report::Open(_) | Report::Close(_) | Report::Score { .. })) {
                hearing.reports.push(event);
            }
        }
        match mode {
            Mode::Filter(_) if running.failed => { running.gap.finish("filter failed open"); }
            Mode::Filter(_) => {
                let granted = running.granted.read(frame);
                running.gap.samples(frame.len() - granted);
            },
            _ => frame.fill(0.0),
        }
    }

    /// Blocks until the worker has finished every chunk sent so far, or has stopped.
    #[cfg(test)]
    pub fn settle(&self) {
        if let Some((_, _, running)) = &self.running {
            while running.digested.load(Ordering::Acquire) < running.sent && Arc::strong_count(&running.digested) > 1 {
                std::thread::yield_now();
            }
        }
    }
}

/// The voiceprint, under the model it was learned with.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Stored {
    pub model: String,
    pub print: Vec<f32>,
    #[serde(default)]
    pub off: bool,
}

impl Stored {
    pub fn read(path: &std::path::Path) -> Option<Stored> {
        serde_json::from_slice::<Stored>(&std::fs::read(path).ok()?).ok().filter(|stored| stored.model == SHA256)
    }

    pub fn write(stored: Option<&Stored>, path: &std::path::Path) {
        let result = match stored {
            Some(stored) => {
                let temporary = path.with_extension("tmp");
                std::fs::write(&temporary, serde_json::to_vec(stored).unwrap()).and_then(|()| std::fs::rename(&temporary, path))
            }
            None => std::fs::remove_file(path).or_else(|error| if error.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(error) }),
        };
        if let Err(error) = result {
            tracing::warn!("voiceprint not saved: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// A quiet room: noise far below speech.
    fn silence(seconds: f64, rate: f64) -> Vec<f32> {
        (0..(seconds * rate).round() as usize).map(|index| (1e-4 * (index as f64 * 12.9898).sin() * (index as f64 * 78.233).cos()) as f32).collect()
    }

    fn join(parts: &[Vec<f32>]) -> Vec<f32> {
        parts.concat()
    }

    /// Where `samples` sits in `out`, sample for sample; None when it was never forwarded whole.
    fn located(out: &[f32], samples: &[f32]) -> Option<usize> {
        (0..=out.len().saturating_sub(samples.len())).find(|&offset| out[offset] == samples[0] && (0..samples.len()).step_by(97).all(|index| out[offset + index] == samples[index]))
    }

    #[test]
    fn decimation_keeps_speech_and_drops_what_the_filter_rate_cannot_hold() {
        let level = |hz: f64| {
            let input: Vec<f32> = (0..48000).map(|index| (0.5 * (2.0 * std::f64::consts::PI * hz * index as f64 / 48000.0).sin()) as f32).collect();
            let mut output = Vec::new();
            Decimator::new().push(&input, &mut output);
            assert_eq!(output.len(), 16000);
            (output[1000..].iter().map(|&sample| sample * sample).sum::<f32>() / 15000.0).sqrt() / (0.5 / 2f32.sqrt())
        };
        for hz in [100.0, 300.0, 1000.0, 3000.0, 6000.0] {
            assert!((level(hz) - 1.0).abs() < 0.02, "{hz} Hz at {}", level(hz));
        }
        for hz in [9000.0, 12000.0, 20000.0] {
            assert!(level(hz) < 0.01, "{hz} Hz folds back at {}", level(hz));
        }
    }

    #[test]
    fn a_stored_voiceprint_reads_back_and_another_model_s_is_ignored() {
        let directory = std::env::temp_dir().join(format!("voice-vr-print-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("voiceprint.json");
        std::fs::write(&path, format!(r#"{{"model":"{}","print":[0.6,0.8]}}"#, SHA256)).unwrap();
        assert_eq!(Stored::read(&path), Some(Stored { model: SHA256.into(), print: vec![0.6, 0.8], off: false }));
        Stored::write(Some(&Stored { model: SHA256.into(), print: vec![1.0], off: true }), &path);
        let value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(value, serde_json::json!({ "model": SHA256, "print": [1.0], "off": true }));
        std::fs::write(&path, r#"{"model":"another","print":[1]}"#).unwrap();
        assert_eq!(Stored::read(&path), None);
        Stored::write(None, &path);
        assert!(!path.exists());
        Stored::write(None, &path);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_model_file_other_than_the_pinned_one_is_refused() {
        let path = std::env::temp_dir().join(format!("voice-vr-model-{}.onnx", std::process::id()));
        std::fs::write(&path, b"not the model").unwrap();
        let error = Model::load(&path).err().unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(error.contains("integrity"), "{error}");
    }

    /// Recorded speech at the capture rate, from the build's fixtures.
    fn recording(name: &str) -> Vec<f32> {
        let directory = std::env::var("VOICE_VR_SPEECH").expect("VOICE_VR_SPEECH names the recorded speech; the Nix check sets it");
        std::fs::read(format!("{directory}/{name}.f32")).unwrap().chunks_exact(4).map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap())).collect()
    }

    /// The session's path: 20 ms frames through the ear, each after the worker has finished what the last one sent, as an idle host keeps up.
    fn through(ear: &mut Ear, audio: &[f32]) -> Vec<f32> {
        let frame = crate::audio::RATE as usize / 50;
        let mut out = Vec::with_capacity(audio.len());
        for chunk in audio.chunks(frame) {
            let mut samples = chunk.to_vec();
            ear.hear(&mut samples);
            ear.settle();
            out.extend(samples);
        }
        out
    }

    /// The share of `clip`'s quarter-second spans that reached the listener sample for sample.
    fn forwarded(out: &[f32], clip: &[f32]) -> f64 {
        let span = 12000;
        let spans: Vec<&[f32]> = clip.chunks_exact(span).filter(|span| span.iter().any(|&sample| sample.abs() > 1e-3)).collect();
        spans.iter().filter(|span| located(out, span).is_some()).count() as f64 / spans.len() as f64
    }

    /// Learns the enrolled speaker from three recordings, as a person does at the learn control.
    fn learned(ear: &mut Ear, hearing: &Arc<Mutex<Hearing>>) -> Vec<f32> {
        let capture = crate::audio::RATE as f64;
        hearing.lock().unwrap().set(Mode::Learn);
        let mut enrollment = Vec::new();
        for name in ["leijun-sr-1", "leijun-sr-2", "leijun-test-sr-1"] {
            enrollment.extend(recording(name));
            enrollment.extend(silence(0.5, capture));
        }
        let mut heard = through(ear, &enrollment);
        heard.extend(through(ear, &silence(0.1, capture)));
        let learned = hearing.lock().unwrap().reports.iter().find_map(|report| if let Ok(Report::Learned(print)) = report { Some(print.clone()) } else { None });
        let print = learned.unwrap_or_else(|| panic!("no voiceprint: {:?}", hearing.lock().unwrap().reports));
        assert!(heard.iter().all(|&sample| sample == 0.0), "the listener hears nothing while the voice is learned");
        let progress: Vec<f32> = hearing.lock().unwrap().reports.iter().filter_map(|report| if let Ok(Report::Progress(progress)) = report { Some(*progress) } else { None }).collect();
        assert!(progress.windows(2).all(|pair| pair[0] < pair[1]) && progress.len() == WINDOWS - 1, "{progress:?}");
        print
    }

    #[test]
    fn recorded_speech_from_the_enrolled_speaker_passes_and_others_are_filtered_with_voice_id_on_and_off() {
        let capture = crate::audio::RATE as f64;
        let hearing = Arc::new(Mutex::new(Hearing::default()));
        let mut ear = Ear::new(hearing.clone(), "test".into());
        let print = learned(&mut ear, &hearing);

        let (enrolled, first, second) = (recording("leijun-test-sr-2"), recording("fangjun-test-sr-1"), recording("speaker2_a_en"));
        let conversation = join(&[silence(1.0, capture), first.clone(), silence(1.5, capture), enrolled.clone(), silence(1.5, capture), second.clone(), silence(3.0, capture)]);

        hearing.lock().unwrap().set(Mode::Filter(print.as_slice().into()));
        let filtered = through(&mut ear, &conversation);
        let shares = [forwarded(&filtered, &enrolled), forwarded(&filtered, &first), forwarded(&filtered, &second)];
        eprintln!("voice ID on: forwarded shares: enrolled {:.2}, another {:.2}, a third {:.2}", shares[0], shares[1], shares[2]);
        assert!(shares[0] >= 0.9, "the enrolled speaker reaches the listener: {shares:?}");
        assert_eq!(shares[1..], [0.0, 0.0], "other speakers do not");

        hearing.lock().unwrap().set(Mode::Open);
        let open = through(&mut ear, &conversation);
        assert_eq!(open, conversation, "voice ID off: the listener hears everyone, untouched");
    }

    /// The session's path with the overlay's own playback: the sound device takes `played` 40 ms at a time, ahead of
    /// each pair of 20 ms frames, and the microphone hears `heard` plus it at `leak`, 40 ms late, which the canceller
    /// takes out before the ear. Returns what the canceller passed on and what reached the listener.
    fn through_echo(ear: &mut Ear, (echo, device): &mut (crate::echo::Echo, crate::echo::Played), heard: &[f32], played: &[f32], leak: f32) -> (Vec<f32>, Vec<f32>) {
        let frame = crate::audio::RATE as usize / 50;
        let late = crate::audio::RATE as usize / 25;
        let (mut cleaned, mut out) = (Vec::with_capacity(heard.len()), Vec::with_capacity(heard.len()));
        for (index, chunk) in heard.chunks(frame).enumerate() {
            let at = index * frame;
            if index % 2 == 0 {
                device.feed(&played[at..played.len().min(at + 2 * frame)]);
            }
            let mut samples: Vec<f32> = chunk.iter().enumerate().map(|(offset, &sample)| sample + leak * (at + offset).checked_sub(late).map_or(0.0, |from| played[from])).collect();
            samples.resize(frame, 0.0);
            echo.cancel(&mut samples);
            samples.truncate(chunk.len());
            cleaned.extend_from_slice(&samples);
            ear.hear(&mut samples);
            ear.settle();
            out.extend(samples);
        }
        (cleaned, out)
    }

    /// The listener hears an interruption from its first word: the gate replays a voice from before its onset once it is verified, whether it starts the moment another voice stops, or over a reply leaking back into the microphone at -20 dB or at -10 dB, wherever in that voice it starts.
    #[test]
    fn the_first_words_of_an_interruption_pass_with_voice_id_on() {
        let capture = crate::audio::RATE as f64;
        let hearing = Arc::new(Mutex::new(Hearing::default()));
        let mut ear = Ear::new(hearing.clone(), "test".into());
        let print = learned(&mut ear, &hearing);
        hearing.lock().unwrap().set(Mode::Filter(print.as_slice().into()));

        let (enrolled, model) = (recording("leijun-test-sr-2"), recording("speaker2_a_en"));
        let frame = (capture / 50.0) as usize;
        let onset = enrolled.chunks(frame).position(|chunk| (chunk.iter().map(|&sample| sample * sample).sum::<f32>() / chunk.len() as f32).sqrt() > 0.01).unwrap() * frame;
        let lead = (1.0 * capture) as usize;
        let over = |leak: f32, seconds: f64| (format!("over a reply at {:.0} dB, {seconds:.2} s in", 20.0 * leak.log10()), Some(leak), lead + (seconds * capture) as usize);
        let cases = std::iter::once(("right after another voice stops".to_owned(), None, lead + model.len())).chain(std::iter::once(over(0.1, 1.5))).chain((0..6).map(|k| over(0.316, 1.5 + k as f64 * 0.17)));
        let mut echo = crate::echo::Echo::new();
        echo.1.feed(&vec![0.0; crate::audio::RATE as usize]);
        let mut lost = Vec::new();
        for (case, leak, start) in cases {
            let voice = join(&[silence(1.0, capture), model.clone(), silence(3.0, capture)]);
            let quiet = silence(voice.len() as f64 / capture, capture);
            let (mut room, mut played) = if leak.is_some() { (quiet, voice) } else { (voice, vec![0.0; quiet.len()]) };
            let length = room.len().max(start + enrolled.len() + (3.0 * capture) as usize);
            room.resize(length, 0.0);
            played.resize(length, 0.0);
            room[start..][..enrolled.len()].iter_mut().zip(&enrolled).for_each(|(sample, &voice)| *sample += voice);
            let (cleaned, heard) = through_echo(&mut ear, &mut echo, &room, &played, leak.unwrap_or(0.0));
            let words = &cleaned[start + onset..][..(0.75 * capture) as usize];
            let spans: Vec<bool> = words.chunks_exact(12000).map(|span| located(&heard, span).is_some()).collect();
            let energy = |samples: &[f32]| samples.iter().map(|&sample| sample * sample).sum::<f32>();
            let kept = 10.0 * (energy(words) / energy(&enrolled[onset..][..words.len()])).log10();
            eprintln!("interruption {case}: first three quarter-seconds forwarded {spans:?}, at {kept:.1} dB of the voice alone");
            if !spans.iter().all(|&forwarded| forwarded) || kept < -6.0 {
                lost.push(format!("{case}: {spans:?}, {kept:.1} dB"));
            }
            let after = silence(3.0, capture);
            through_echo(&mut ear, &mut echo, &after, &vec![0.0; after.len()], 0.0);
        }
        assert!(lost.is_empty(), "the first words were lost: {lost:?}");
    }
}
