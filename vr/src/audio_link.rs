//! AudioLink's texture of what the overlay plays, for avatar materials made to read it, computed by avatar-core's
//! analysis on a thread of its own a step per rendered frame.

use avatar_core::audio_link::{AudioLink, SAMPLES, TEXELS};
use std::cell::Cell;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// A sound device that has stopped asking for samples plays nothing, though its last ones stay in the ring.
const STALE: Duration = Duration::from_millis(200);

/// The newest samples handed to the sound device.
#[derive(Clone, Default)]
pub struct Ring(Arc<Mutex<Samples>>);

struct Samples {
    samples: Box<[f32; SAMPLES]>,
    next: usize,
    fed: Option<Instant>,
}

impl Default for Samples {
    fn default() -> Self {
        Samples { samples: Box::new([0.0; SAMPLES]), next: 0, fed: None }
    }
}

impl Ring {
    pub fn feed(&self, played: &[f32]) {
        let mut ring = self.0.lock().unwrap();
        for &sample in &played[played.len().saturating_sub(SAMPLES)..] {
            let next = ring.next;
            ring.samples[next] = sample;
            ring.next = (next + 1) % SAMPLES;
        }
        ring.fed = Some(Instant::now());
    }

    /// The newest samples, oldest first, each as both channels; silence once the device has stopped asking.
    fn heard(&self, heard: &mut [[f32; 2]; SAMPLES], now: Instant) {
        let ring = self.0.lock().unwrap();
        if ring.fed.is_none_or(|fed| now.duration_since(fed) > STALE) {
            heard.fill([0.0; 2]);
            return;
        }
        let (newer, older) = ring.samples.split_at(ring.next);
        for (pair, &sample) in heard.iter_mut().zip(older.iter().chain(newer)) {
            *pair = [sample; 2];
        }
    }
}

/// Steps AudioLink on its own thread, as long as it lives.
pub struct Listener {
    steps: mpsc::SyncSender<f32>,
    /// The seconds of frames whose step found the last still running, which the next step covers.
    behind: Cell<f32>,
    newest: Arc<Mutex<Option<Box<[f32; TEXELS]>>>>,
}

impl Listener {
    pub fn start(ring: Ring) -> Listener {
        let (steps, deltas) = mpsc::sync_channel::<f32>(1);
        let newest: Arc<Mutex<Option<Box<[f32; TEXELS]>>>> = Arc::default();
        let published = newest.clone();
        std::thread::Builder::new()
            .name("audio-link".into())
            .spawn(move || {
                let mut audio_link = AudioLink::default();
                let mut heard = Box::new([[0.0; 2]; SAMPLES]);
                for delta in deltas {
                    ring.heard(&mut heard, Instant::now());
                    audio_link.step(delta, &heard[..]);
                    let mut newest = published.lock().unwrap();
                    newest.get_or_insert_with(|| Box::new([0.0; TEXELS])).copy_from_slice(audio_link.texture());
                }
            })
            .expect("the AudioLink thread starts");
        Listener { steps, behind: Cell::new(0.0), newest }
    }

    pub fn step(&self, delta: f32) {
        let delta = self.behind.take() + delta;
        if let Err(mpsc::TrySendError::Full(delta)) = self.steps.try_send(delta) {
            self.behind.set(delta);
        }
    }

    /// The texture after the newest step finished since the last call, if one has.
    pub fn take(&self) -> Option<Box<[f32; TEXELS]>> {
        self.newest.lock().unwrap().take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ring_hands_on_the_newest_samples_in_order_until_the_device_stops_asking() {
        let ring = Ring::default();
        let mut heard = Box::new([[1.0; 2]; SAMPLES]);
        ring.heard(&mut heard, Instant::now());
        assert!(heard.iter().all(|&pair| pair == [0.0; 2]), "nothing played is silence");
        let signal: Vec<f32> = (0..SAMPLES + 100).map(|at| at as f32).collect();
        ring.feed(&signal[..60]);
        ring.feed(&signal[60..]);
        let now = Instant::now();
        ring.heard(&mut heard, now);
        assert!(heard.iter().zip(&signal[100..]).all(|(&pair, &sample)| pair == [sample; 2]), "the newest samples, oldest first, in both channels");
        ring.heard(&mut heard, now + STALE * 2);
        assert!(heard.iter().all(|&pair| pair == [0.0; 2]), "a device that stopped asking plays nothing");
    }

    #[test]
    fn frames_the_thread_is_still_stepping_for_carry_their_seconds_to_the_next_step() {
        let (steps, deltas) = mpsc::sync_channel(1);
        let listener = Listener { steps, behind: Cell::new(0.0), newest: Arc::default() };
        for delta in [0.25, 0.5, 0.125] {
            listener.step(delta);
        }
        assert_eq!(deltas.try_recv(), Ok(0.25));
        listener.step(1.0);
        assert_eq!(deltas.try_recv(), Ok(1.625), "the frames that found it full, then this one");
    }

    #[test]
    fn a_step_publishes_avatar_cores_texture_of_what_played() {
        let ring = Ring::default();
        let tone: Vec<f32> = (0..SAMPLES).map(|at| 0.5 * (std::f32::consts::TAU * 60.0 * at as f32 / 48_000.0).sin()).collect();
        let listener = Listener::start(ring.clone());
        let mut expected = AudioLink::default();
        let stereo: Vec<[f32; 2]> = tone.iter().map(|&sample| [sample; 2]).collect();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut texture = None;
        for _ in 0..3 {
            ring.feed(&tone);
            listener.step(1.0 / 90.0);
            expected.step(1.0 / 90.0, &stereo);
            texture = loop {
                if let Some(texture) = listener.take() {
                    break Some(texture);
                }
                assert!(Instant::now() < deadline, "each step's texture arrives");
                std::thread::sleep(Duration::from_millis(5));
            };
        }
        let texture = texture.unwrap();
        assert!(texture[..] == expected.texture()[..], "the texture avatar-core steps to");
        assert!(texture[0] > 0.0, "a loud 60 Hz tone fills the bass");
        assert!(listener.take().is_none(), "a texture is handed on once");
    }
}
