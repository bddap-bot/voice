use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use pulseaudio::protocol;
use tract_onnx::prelude::*;
use voice_core::identity::identity;
use voice_core::wake::{Decision, Features, Head, Heard, BINS, CHUNK, CONTEXT, FRAMES};

const BACKLOG: usize = 8;
const MEL: &[u8] = include_bytes!("../../docs/wake/melspectrogram.onnx");
const EMBEDDING: &[u8] = include_bytes!("../../docs/wake/embedding_model.onnx");

type Plan = TypedSimplePlan<TypedModel>;

struct Models {
    mel: Plan,
    embed: Plan,
}

fn plan(bytes: &[u8], shape: &[usize]) -> TractResult<Plan> {
    tract_onnx::onnx().model_for_read(&mut &bytes[..])?.with_input_fact(0, f32::fact(shape).into())?.into_optimized()?.into_runnable()
}

fn models() -> Result<&'static Models, String> {
    static MODELS: OnceLock<Result<Models, String>> = OnceLock::new();
    MODELS
        .get_or_init(|| {
            let failed = |error: TractError| format!("wake models: {error}");
            Ok(Models { mel: plan(MEL, &[1, CONTEXT + CHUNK]).map_err(failed)?, embed: plan(EMBEDDING, &[1, FRAMES, BINS, 1]).map_err(failed)? })
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn run(plan: &Plan, shape: &[usize], input: &[f32]) -> Result<Vec<f32>, String> {
    let failed = |error: TractError| format!("wake models: {error}");
    let output = plan.run(tvec!(Tensor::from_shape(shape, input).map_err(failed)?.into())).map_err(failed)?;
    Ok(output[0].as_slice::<f32>().map_err(failed)?.to_vec())
}

/// What a head hears in the next chunk of a stream.
fn hear(features: &mut Features, head: &Head, decision: &mut Decision, chunk: &[f32]) -> Result<Option<Heard>, String> {
    let models = models()?;
    let raw = run(&models.mel, &[1, CONTEXT + CHUNK], features.heard(chunk))?;
    let Some(frames) = features.mel(&raw) else { return Ok(None) };
    let embedding = run(&models.embed, &[1, FRAMES, BINS, 1], frames)?;
    Ok(features.embedded(&embedding).and_then(|window| decision.decide(head.score(window))))
}

/// The overlay's own wake phrase, never the page's, so one phrase wakes one of them.
pub fn phrase() -> &'static str {
    &identity().vr_wake_phrase
}

pub struct Spotter {
    stop: Arc<AtomicBool>,
    heard: Receiver<Result<Heard, String>>,
}

impl Spotter {
    pub fn start(head: Arc<Head>) -> Spotter {
        let stop = Arc::new(AtomicBool::new(false));
        let (send, heard) = mpsc::channel();
        let stopped = stop.clone();
        std::thread::spawn(move || {
            if let Err(error) = listen(&head, &stopped, &send) {
                let _ = send.send(Err(error));
            }
        });
        Spotter { stop, heard }
    }

    pub fn heard(&self) -> Option<Result<Heard, String>> {
        match self.heard.try_recv() {
            Ok(heard) => Some(heard),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("the wake spotter stopped".into())),
        }
    }
}

impl Drop for Spotter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Holds the microphone until `stop`; a backlog beyond `BACKLOG` blocks is dropped so a wake is never heard late.
fn listen(head: &Head, stop: &AtomicBool, heard: &Sender<Result<Heard, String>>) -> Result<(), String> {
    let client = pulseaudio::Client::from_env(c"voice-vr-wake").map_err(|error| format!("sound server: {error}"))?;
    let (samples, audio) = mpsc::sync_channel::<Vec<f32>>(BACKLOG);
    let write = move |data: &[u8]| {
        let _ = samples.try_send(data.chunks_exact(4).map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap())).collect());
    };
    let params = protocol::RecordStreamParams {
        sample_spec: protocol::SampleSpec { format: protocol::SampleFormat::Float32Le, channels: 1, sample_rate: voice_core::RATE as u32 },
        channel_map: protocol::ChannelMap::mono(),
        source_name: Some(protocol::DEFAULT_SOURCE.to_owned()),
        buffer_attr: protocol::stream::BufferAttr { fragment_size: (CHUNK * 4) as u32, ..Default::default() },
        flags: protocol::stream::StreamFlags { adjust_latency: true, ..Default::default() },
        ..Default::default()
    };
    let capture = futures::executor::block_on(client.create_record_stream(params, write)).map_err(|error| format!("microphone: {error}"))?;
    let mut features = Features::default();
    let mut decision = Decision::new(head.threshold);
    let mut pending = Vec::new();
    let (mut chunks, mut busy, mut since) = (0u32, Duration::ZERO, Instant::now());
    while !stop.load(Ordering::Relaxed) {
        match audio.recv_timeout(Duration::from_millis(200)) {
            Ok(block) => pending.extend(block),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Err("the microphone stream closed".into()),
        }
        while pending.len() >= CHUNK {
            let chunk: Vec<f32> = pending.drain(..CHUNK).collect();
            let started = Instant::now();
            let event = hear(&mut features, head, &mut decision, &chunk)?;
            busy += started.elapsed();
            chunks += 1;
            if since.elapsed() >= Duration::from_secs(60) {
                tracing::info!("wake spotter: {:.1} ms of work per 80 ms chunk", busy.as_secs_f64() * 1e3 / chunks as f64);
                (chunks, busy, since) = (0, Duration::ZERO, Instant::now());
            }
            if let Some(event) = event {
                if heard.send(Ok(event)).is_err() {
                    return Ok(());
                }
            }
        }
    }
    futures::executor::block_on(capture.delete()).map_err(|error| format!("microphone release: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wake_phrase_spoken_once_wakes_once() {
        let clip: serde_json::Value = serde_json::from_str(include_str!("../../test/fixtures/wake-phrase.json")).unwrap();
        let pcm = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, clip["audio"].as_str().unwrap()).unwrap();
        let audio: Vec<f32> = pcm.chunks_exact(2).map(|pair| i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32767.0).collect();
        let head = Head::parse(include_bytes!("../../scripts/wake-demo.json"), clip["phrase"].as_str().unwrap()).unwrap();
        let (mut features, mut decision) = (Features::default(), Decision::new(head.threshold));
        let heard: Vec<Heard> = audio.chunks_exact(CHUNK).filter_map(|chunk| hear(&mut features, &head, &mut decision, chunk).unwrap()).collect();
        assert!(matches!(heard[..], [Heard::Wake(score)] if score > 0.999), "{heard:?}");
    }
}
