use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use pulseaudio::protocol;
pub use voice_core::playback::{Mouth, Playback, RATE};

pub struct AudioGap {
    layer: &'static str,
    call: String,
    pending: Option<(Instant, usize)>,
}

impl AudioGap {
    pub fn new(layer: &'static str, call: &str) -> Self {
        Self { layer, call: call.to_owned(), pending: None }
    }

    pub fn samples(&mut self, count: usize) {
        if count > 0 {
            self.pending.get_or_insert((Instant::now(), 0)).1 += count;
        } else {
            self.finish("recovered");
        }
    }

    pub fn finish(&mut self, end: &str) {
        if let Some((start, samples)) = self.pending.take() {
            tracing::info!(layer = self.layer, call = self.call.as_str(), end, samples, audio_ms = samples as u64 * 1000 / RATE as u64, elapsed_ms = start.elapsed().as_millis() as u64, "audio gap");
        }
    }
}

impl Drop for AudioGap {
    fn drop(&mut self) {
        self.finish("observer ended");
    }
}

/// Server-side buffering: small, so the mouth moves with what is heard.
const LATENCY_MS: u32 = 40;

/// The overlay's output as the hub plays into it.
#[derive(Clone, Default)]
pub struct Speaker(pub Arc<Mutex<Playback>>);

impl voice_core::hub::Player for Speaker {
    const RATE: u32 = RATE;

    fn play(&mut self, samples: &[f32]) {
        self.0.lock().unwrap().push(samples);
    }

    fn queued(&self) -> usize {
        self.0.lock().unwrap().queued()
    }

    fn stop(&mut self) -> usize {
        let mut playback = self.0.lock().unwrap();
        let queued = playback.queued();
        playback.clear();
        queued
    }
}

fn spec() -> protocol::SampleSpec {
    protocol::SampleSpec { format: protocol::SampleFormat::Float32Le, channels: 1, sample_rate: RATE }
}

fn bytes_for(milliseconds: u32) -> u32 {
    RATE / 1000 * milliseconds * 4
}

/// One client of the default sound server, holding the reply's playback stream and, while unmuted, the microphone.
pub struct Audio {
    client: pulseaudio::Client,
    playback: Option<pulseaudio::PlaybackStream>,
    capture: Option<pulseaudio::RecordStream>,
    pub captured: Arc<Mutex<VecDeque<f32>>>,
    pub echo: crate::echo::Echo,
}

impl Audio {
    pub fn open(played: Arc<Mutex<Playback>>, ring: crate::audio_link::Ring) -> Result<Audio, String> {
        let client = pulseaudio::Client::from_env(c"voice-vr").map_err(|error| format!("sound server: {error}"))?;
        let source = played;
        let (echo, device) = crate::echo::Echo::new();
        let fill = move |data: &mut [u8]| {
            let mut samples = vec![0.0; data.len() / 4];
            {
                let mut playback = source.lock().unwrap();
                let paused = playback.paused();
                playback.pull(&mut samples);
                if paused && !playback.paused() {
                    tracing::info!("barge-resume: no transcript came, playing on");
                }
            }
            ring.feed(&samples);
            device.feed(&samples);
            for (chunk, sample) in data.chunks_exact_mut(4).zip(samples) {
                chunk.copy_from_slice(&sample.to_le_bytes());
            }
            data.len() / 4 * 4
        };
        let params = protocol::PlaybackStreamParams {
            sample_spec: spec(),
            channel_map: protocol::ChannelMap::mono(),
            cvolume: Some(protocol::ChannelVolume::norm(1)),
            sink_name: Some(protocol::DEFAULT_SINK.to_owned()),
            buffer_attr: protocol::stream::BufferAttr { target_length: bytes_for(LATENCY_MS), minimum_request_length: bytes_for(LATENCY_MS / 4), pre_buffering: bytes_for(LATENCY_MS / 4), ..Default::default() },
            flags: protocol::stream::StreamFlags { adjust_latency: true, ..Default::default() },
            ..Default::default()
        };
        let playback = futures::executor::block_on(client.create_playback_stream(params, pulseaudio::AsPlaybackSource::as_playback_source(fill))).map_err(|error| format!("playback: {error}"))?;
        Ok(Audio { client, playback: Some(playback), capture: None, captured: Arc::new(Mutex::new(VecDeque::new())), echo })
    }

    /// Opens the default capture source, or releases it so the device is free.
    pub fn capture(&mut self, on: bool) -> Result<(), String> {
        if !on {
            self.captured.lock().unwrap().clear();
            if let Some(stream) = self.capture.take() {
                futures::executor::block_on(stream.delete()).map_err(|error| format!("microphone release: {error}"))?;
            }
            return Ok(());
        }
        if self.capture.is_some() {
            return Ok(());
        }
        let sink = self.captured.clone();
        let write = move |data: &[u8]| {
            sink.lock().unwrap().extend(voice_core::floats(data));
        };
        let params = protocol::RecordStreamParams {
            sample_spec: spec(),
            channel_map: protocol::ChannelMap::mono(),
            source_name: Some(protocol::DEFAULT_SOURCE.to_owned()),
            buffer_attr: protocol::stream::BufferAttr { fragment_size: bytes_for(10), ..Default::default() },
            flags: protocol::stream::StreamFlags { adjust_latency: true, ..Default::default() },
            ..Default::default()
        };
        self.capture = Some(futures::executor::block_on(self.client.create_record_stream(params, write)).map_err(|error| format!("microphone: {error}"))?);
        Ok(())
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        if let Err(error) = self.capture(false) {
            tracing::warn!("{error}");
        }
        if let Some(stream) = self.playback.take() {
            if let Err(error) = futures::executor::block_on(stream.delete()) {
                tracing::warn!("playback close: {error}");
            }
        }
    }
}
