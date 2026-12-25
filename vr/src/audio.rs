use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pulseaudio::protocol;
use voice_core::playback::PlaybackBuffer;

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

pub const RATE: u32 = 48_000;
/// Keep enough speech queued for viseme lookahead during streaming.
const DELAY: usize = (RATE as usize * 15) / 100;
/// The page's easing of the mouth toward its target, per frame at 60 fps.
const MOUTH_EASING: f32 = 0.65;
/// The page's analyser window for the mouth.
const WINDOW: usize = 256;
/// Server-side buffering: small, so the mouth moves with what is heard.
const LATENCY_MS: u32 = 40;

/// The reply's speech on its way out: what the core queues, with the level and viseme the mouth follows.
pub struct Playback {
    buffer: PlaybackBuffer,
    level: f32,
    visemes: crate::viseme::Visemes,
    /// How many queued samples, from the next to play, the visemes have already been given.
    heard_ahead: usize,
}

impl Default for Playback {
    fn default() -> Self {
        Playback { buffer: PlaybackBuffer::new(RATE, DELAY), level: 0.0, visemes: Default::default(), heard_ahead: 0 }
    }
}

impl Playback {
    pub fn push(&mut self, input: &[f32]) {
        self.buffer.push(input);
    }

    pub fn clear(&mut self) {
        self.buffer.clear();
        self.level = 0.0;
        self.visemes = Default::default();
        self.heard_ahead = 0;
    }

    /// True if it paused.
    pub fn pause(&mut self, level: f32) -> bool {
        self.buffer.pause(level)
    }

    pub fn quiet(&self, duration: Duration) -> bool {
        self.buffer.quiet(duration)
    }

    pub fn listen_for_quiet(&mut self) {
        self.buffer.listen_for_quiet();
    }

    pub fn pull(&mut self, output: &mut [f32]) {
        let paused = self.buffer.paused();
        let written = self.buffer.pull(output);
        if paused {
            self.level = 0.0;
            self.visemes.hush();
            if !self.buffer.paused() {
                tracing::info!("barge-resume: no transcript came, playing on");
            }
            return;
        }
        self.hear(output, written);
        self.level = voice_core::level(&output[output.len().saturating_sub(WINDOW)..]);
    }

    /// Gives the visemes what plays, then the queue up to `AHEAD` past it: `output` was just pulled, its first
    /// `written` samples from the queue.
    fn hear(&mut self, output: &[f32], written: usize) {
        let heard = self.heard_ahead.min(written);
        self.heard_ahead -= heard;
        let queue = self.buffer.queued();
        let unheard = if queue.len() == 0 { &output[heard..] } else { &output[heard..written] };
        self.visemes.push(unheard);
        let ahead = crate::viseme::AHEAD.min(queue.len());
        if ahead > self.heard_ahead {
            let queued: Vec<f32> = queue.take(ahead).skip(self.heard_ahead).copied().collect();
            self.visemes.push(&queued);
            self.heard_ahead = ahead;
        }
    }

    /// How many samples wait to play.
    pub fn queued(&self) -> usize {
        self.buffer.queued().len()
    }

    pub fn viseme(&self) -> usize {
        self.visemes.viseme()
    }

    /// The root-mean-square of the latest output, which the mouth follows.
    pub fn level(&self) -> f32 {
        self.level
    }
}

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

/// The mouth one frame on from `mouth`, eased toward the opening `energy` asks for.
pub fn follow(mouth: f32, energy: f32) -> f32 {
    mouth + (self::mouth(energy) - mouth) * MOUTH_EASING
}

/// The page's `loudnessViseme` amount: the mouth opening for an output energy.
pub fn mouth(energy: f32) -> f32 {
    let t = ((energy - 0.018) / (0.16 - 0.018)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t) * 0.82
}

pub fn floats(bytes: &[u8]) -> impl Iterator<Item = f32> + '_ {
    bytes.chunks_exact(4).map(|chunk| f32::from_le_bytes(chunk.try_into().unwrap()))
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
            source.lock().unwrap().pull(&mut samples);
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
            sink.lock().unwrap().extend(floats(data));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_level_follows_the_latest_output() {
        let mut buffer = Playback::default();
        buffer.push(&vec![0.5; DELAY + 1024]);
        let mut output = vec![0.0; 512];
        buffer.pull(&mut output);
        assert!((buffer.level() - 0.5).abs() < 1e-6);
        buffer.clear();
        buffer.push(&[0.5; 256]);
        buffer.push(&[0.002; 256]);
        buffer.push(&vec![0.5; DELAY]);
        buffer.pull(&mut output);
        assert!(buffer.level() < 0.01, "the latest window, not the first");
        buffer.clear();
        buffer.pull(&mut output);
        assert_eq!(buffer.level(), 0.0);
    }

    #[test]
    fn the_mouth_opens_with_energy_as_the_page_s_does() {
        assert_eq!(mouth(0.0), 0.0);
        assert_eq!(mouth(0.018), 0.0);
        assert!((mouth(0.089) - 0.41).abs() < 1e-3);
        assert!((mouth(0.0535) - 0.128).abs() < 1e-3, "smoothstep, not linear");
        assert!((mouth(0.16) - 0.82).abs() < 1e-6);
        assert!((mouth(1.0) - 0.82).abs() < 1e-6);
    }
}
