//! The page's getUserMedia echo cancellation for the overlay: WebRTC's AEC3 takes what the overlay played out of what the
//! microphone heard, before the speaker filter and the listener hear it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use sonora::config::EchoCanceller;
use sonora::{AudioProcessing, Config, StreamConfig};

use crate::audio::RATE;

const CHUNK: usize = RATE as usize / 100;

/// The samples handed to the sound device and not yet taken by the canceller, at most the newest 100 ms: more arriving
/// at once would overrun the canceller's render buffer and reset its delay estimate.
#[derive(Clone)]
pub struct Played(Arc<Mutex<VecDeque<f32>>>);

impl Played {
    pub fn feed(&self, played: &[f32]) {
        let mut queue = self.0.lock().unwrap();
        queue.extend(played);
        let stale = queue.len().saturating_sub(RATE as usize / 10);
        queue.drain(..stale);
    }

    fn take(&self) -> Vec<f32> {
        self.0.lock().unwrap().drain(..).collect()
    }
}

pub struct Echo {
    processing: AudioProcessing,
    played: Played,
    render: Vec<f32>,
}

impl Echo {
    /// The canceller and the tap the sound device feeds it through.
    pub fn new() -> (Echo, Played) {
        let config = Config { echo_canceller: Some(EchoCanceller::default()), ..Default::default() };
        let stream = StreamConfig::new(RATE, 1);
        let processing = AudioProcessing::builder().config(config).capture_config(stream).render_config(stream).build();
        let played = Played(Arc::default());
        (Echo { processing, played: played.clone(), render: Vec::new() }, played)
    }

    /// Cancels the echo in one captured frame of whole 10 ms chunks, after taking in everything played since the last.
    pub fn cancel(&mut self, frame: &mut [f32]) {
        self.render.extend(self.played.take());
        let mut out = [0f32; CHUNK];
        let whole = self.render.len() / CHUNK * CHUNK;
        for chunk in self.render[..whole].chunks_exact(CHUNK) {
            self.processing.process_render_f32(&[chunk], &mut [&mut out]).expect("10 ms of mono at the stream rate");
        }
        self.render.drain(..whole);
        for chunk in frame.chunks_exact_mut(CHUNK) {
            self.processing.process_capture_f32(&[chunk], &mut [&mut out]).expect("10 ms of mono at the stream rate");
            chunk.copy_from_slice(&out);
        }
    }
}
