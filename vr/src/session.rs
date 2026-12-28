use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::audio::{Audio, AudioGap, Mouth, Playback, RATE};
use crate::relay::{message, split, Relay, Token, Transfer};
use crate::speaker::{Ear, Hearing};
use crate::turn::Tap;
use voice_core::conversation::Turn;
use voice_core::hub;
use voice_core::turn::Call;

const FRAME: usize = RATE as usize / 50;
const TICK: Duration = Duration::from_millis(20);
const LISTEN_TIMEOUT: Duration = Duration::from_secs(40);
const POLL: Duration = Duration::from_millis(10);
/// How long a summon keeps dialing an unreachable relay: a headset just out of sleep reassociates its Wi-Fi within about a minute.
pub const CONNECT_PATIENCE: Duration = Duration::from_secs(90);
pub const REDIAL: Duration = Duration::from_secs(2);
/// Most of the microphone queued for sending; anything older is dropped so speech goes out live.
const BACKLOG: usize = 3 * FRAME;

pub enum Command {
    Hub(hub::Command),
    /// Fetches the asset with this hash, one at a time.
    Fetch(String),
}

#[derive(Debug, PartialEq)]
pub enum Event {
    /// The relay is unreachable and is being dialed again.
    Waiting(String),
    /// The server listens, and takes up to `window` turns of context.
    Open { window: usize },
    /// A turn began.
    Speaking,
    /// It sounded finished.
    Spoken,
    /// The words so far of a turn being spoken.
    Hearing(String),
    /// A finished turn, and why its words could not be made out.
    Heard { text: String, error: Option<String> },
    Speech(Vec<u8>, bool),
    Hub(Vec<u8>),
    /// The asset fetched, or why it could not be.
    Asset(Result<Vec<u8>, String>),
    HubError { id: String, message: String },
    Closed(String),
}

/// One conversation on its own relay connection and thread; dropping it ends the session and releases the microphone.
pub struct Session {
    stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    events: mpsc::Receiver<Event>,
    commands: mpsc::Sender<Command>,
    played: Arc<Mutex<Playback>>,
}

impl Session {
    pub fn open(token: &Token, cache: &Path, context: Vec<Turn>, muted: bool, hearing: Arc<Mutex<Hearing>>, turns: Tap, ring: crate::audio_link::Ring, played: Arc<Mutex<Playback>>) -> Session {
        let stop = Arc::new(AtomicBool::new(false));
        let muted = Arc::new(AtomicBool::new(muted));
        let (event_sender, events) = mpsc::channel();
        let (commands, command_receiver) = mpsc::channel();
        let mut link = Link { token: token.clone(), cache: cache.to_owned(), stop: stop.clone(), muted: muted.clone(), events: event_sender.clone(), commands: command_receiver, played: played.clone(), ring, turns, hearing, transfer: None };
        std::thread::spawn(move || {
            let reason = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| link.run(&context))) {
                Ok(Ok(reason) | Err(reason)) => reason,
                Err(_) => "the session thread panicked".into(),
            };
            let _ = event_sender.send(Event::Closed(reason));
        });
        Session { stop, muted, events, commands, played }
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    pub fn events(&self) -> Vec<Event> {
        self.events.try_iter().collect()
    }

    pub fn mute(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn mouth(&self) -> Mouth {
        self.played.lock().unwrap().mouth()
    }

    pub fn listen_for_quiet(&self) {
        self.played.lock().unwrap().listen_for_quiet();
    }

    pub fn quiet(&self, duration: Duration) -> bool {
        self.played.lock().unwrap().quiet(duration)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Link {
    token: Token,
    cache: PathBuf,
    stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    events: mpsc::Sender<Event>,
    commands: mpsc::Receiver<Command>,
    played: Arc<Mutex<Playback>>,
    ring: crate::audio_link::Ring,
    turns: Tap,
    hearing: Arc<Mutex<Hearing>>,
    transfer: Option<Transfer>,
}

fn listen_id() -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    format!("vr-{}-{nanos:x}", std::process::id())
}

/// The context window a `listening` names.
fn window(body: &[u8]) -> Result<usize, String> {
    let value: Value = serde_json::from_slice(body).unwrap_or_default();
    value["context_turns"].as_u64().filter(|&turns| turns > 0).and_then(|turns| usize::try_from(turns).ok()).ok_or_else(|| "the listener names no context window".into())
}

/// A `microphone` frame: signed 16-bit little-endian samples.
fn microphone(samples: &[f32]) -> Vec<u8> {
    b"microphone\n".iter().copied().chain(samples.iter().flat_map(|sample| ((sample.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes())).collect()
}

fn stopped(stop: &AtomicBool) -> bool {
    stop.load(Ordering::Relaxed)
}

fn closed(error: String) -> String {
    format!("the relay closed: {error}")
}

impl Link {
    /// Runs the session until it ends; the result is why.
    fn run(&mut self, context: &[Turn]) -> Result<String, String> {
        let give_up = Instant::now() + CONNECT_PATIENCE;
        let mut relay = Relay::connect_while(&self.token, &self.cache, |error| {
            if Instant::now() >= give_up {
                return false;
            }
            let _ = self.events.send(Event::Waiting(error.to_owned()));
            let redial = Instant::now() + REDIAL;
            while Instant::now() < redial && !stopped(&self.stop) {
                std::thread::sleep(POLL);
            }
            !stopped(&self.stop)
        })?;
        if stopped(&self.stop) {
            return Ok("dismissed".into());
        }
        let mut audio = Audio::open(self.played.clone(), self.ring.clone())?;
        let result = self.converse(&mut relay, &mut audio, context);
        drop(audio);
        if let Err(error) = relay.post("cancel", None) {
            tracing::warn!("cancel not sent: {error}");
        }
        result
    }

    /// Takes a frame from the server; the answer is the context window once it listens.
    fn frame(&mut self, id: &str, frame: &[u8]) -> Result<Option<usize>, String> {
        let (verb, body) = split(frame);
        if matches!(verb, "listening" | "listen-error" | "hearing" | "heard") && serde_json::from_slice::<Value>(body).unwrap_or_default()["id"] != id {
            return Ok(None);
        }
        let event = match verb {
            "listening" => return window(body).map(Some),
            "listen-error" => return Err(format!("could not listen: {}", message(body))),
            "hearing" | "heard" => {
                let value: Value = serde_json::from_slice(body).unwrap_or_default();
                let text = value["text"].as_str().unwrap_or("").to_owned();
                if verb == "hearing" { Event::Hearing(text) } else { Event::Heard { text, error: value["error"].as_str().map(str::to_owned) } }
            }
            "speech" | "speech-end" => Event::Speech(body.to_vec(), verb == "speech-end"),
            "reply" => Event::Hub(body.to_vec()),
            "hub-error" => {
                let value: Value = serde_json::from_slice(body).unwrap_or_default();
                let Some(id) = value["id"].as_str() else { return Ok(None) };
                Event::HubError { id: id.to_owned(), message: message(body) }
            }
            _ => {
                let Some(settled) = self.transfer.as_mut().and_then(|transfer| transfer.frame(verb, body)) else { return Ok(None) };
                self.transfer = None;
                Event::Asset(settled)
            }
        };
        let _ = self.events.send(event);
        Ok(None)
    }

    fn command(&mut self, command: Command, relay: &mut Relay) -> Result<(), String> {
        match command {
            Command::Fetch(hash) => {
                let transfer = Transfer::new(&hash);
                relay.post("asset", Some(&transfer.request()))?;
                self.transfer = Some(transfer);
            }
            Command::Hub(hub::Command::Frame(verb, body)) => relay.post(verb, Some(&body))?,
            Command::Hub(hub::Command::Record(name, detail)) => tracing::info!(%detail, "{name}"),
        }
        Ok(())
    }

    /// Does what the judge says happened at the microphone.
    fn call(&self, call: Call, relay: &mut Relay) -> Result<(), String> {
        match call {
            Call::Onset(level) => {
                if self.played.lock().unwrap().pause(level) {
                    tracing::info!("barge-pause");
                }
                Ok(())
            }
            Call::Open => {
                let _ = self.events.send(Event::Speaking);
                relay.post("speaking", None)
            }
            Call::Speech(samples) => relay.send(&microphone(&samples)),
            Call::Ended(_) => {
                let _ = self.events.send(Event::Spoken);
                relay.post("spoken", None)
            }
        }
    }

    fn converse(&mut self, relay: &mut Relay, audio: &mut Audio, context: &[Turn]) -> Result<String, String> {
        let mut capturing = !self.muted.load(Ordering::Relaxed);
        audio.capture(capturing)?;
        let frames = relay.listen();
        let id = listen_id();
        relay.post("listen", Some(&json!({ "id": id, "context": context }))).map_err(closed)?;
        tracing::info!("listen {id} sent with {} turns of context", context.len());
        let started = Instant::now();
        let mut listening = None;
        let mut open = false;
        let mut next_tick = Instant::now();
        let mut ear = Ear::new(self.hearing.clone(), id.clone());
        let mut capture_gap = AudioGap::new("capture-queue", &id);
        let mut backlog_gap = AudioGap::new("send-backlog", &id);
        loop {
            if stopped(&self.stop) {
                return Ok("dismissed".into());
            }
            let ready = self.turns.ready()?;
            if let Some(window) = listening.filter(|_| ready && !open) {
                open = true;
                tracing::info!(layer = "transport", call = id, muted = !capturing, elapsed_ms = started.elapsed().as_millis() as u64, "listening with {window} turns of context");
                let _ = self.events.send(Event::Open { window });
            }
            if !open && started.elapsed() >= LISTEN_TIMEOUT {
                return Err(if listening.is_none() { "the listener did not answer" } else { "the turn model did not load in time" }.into());
            }
            let wanted = !self.muted.load(Ordering::Relaxed);
            if wanted != capturing {
                audio.capture(wanted)?;
                capturing = wanted;
            }
            if !capturing {
                capture_gap.finish("muted");
                backlog_gap.finish("muted");
                ear.reset();
            }
            if self.transfer.take_if(|transfer| Instant::now() >= transfer.deadline()).is_some() {
                let _ = self.events.send(Event::Asset(Err("the asset stopped arriving".into())));
            }
            while let Ok(command) = self.commands.try_recv() {
                self.command(command, relay).map_err(closed)?;
            }
            // What is said before the server listens waits here for it.
            while open {
                let Some(call) = self.turns.call()? else { break };
                self.call(call, relay).map_err(closed)?;
            }
            let now = Instant::now();
            if now >= next_tick {
                next_tick = (next_tick + TICK).max(now - TICK);
                let mut frame = [0f32; FRAME];
                {
                    let mut captured = audio.captured.lock().unwrap();
                    let stale = captured.len().saturating_sub(BACKLOG);
                    captured.drain(..stale);
                    if open && capturing {
                        backlog_gap.samples(stale);
                        capture_gap.samples(if captured.len() < FRAME { FRAME } else { 0 });
                    }
                    if captured.len() >= FRAME {
                        for (slot, sample) in frame.iter_mut().zip(captured.drain(..FRAME)) {
                            *slot = sample;
                        }
                    }
                }
                audio.echo.cancel(&mut frame);
                if capturing {
                    ear.hear(&mut frame);
                }
                self.turns.push(&frame);
            }
            let mut wait = next_tick.saturating_duration_since(Instant::now()).min(POLL);
            loop {
                match frames.recv_timeout(wait) {
                    Ok(frame) => listening = self.frame(&id, &frame.map_err(closed)?)?.or(listening),
                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Err("the relay closed".into()),
                }
                wait = Duration::ZERO;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_gaps_log_once_on_recovery_or_exit_and_keep_layers_separate() {
        struct Writer(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = bytes.clone();
        let subscriber = tracing_subscriber::fmt().without_time().with_ansi(false).with_writer(move || Writer(sink.clone())).finish();
        tracing::subscriber::with_default(subscriber, || {
            let mut capture = AudioGap::new("capture-queue", "test-call");
            let mut backlog = AudioGap::new("send-backlog", "test-call");
            capture.samples(0);
            capture.samples(FRAME);
            capture.samples(FRAME);
            backlog.samples(3 * FRAME);
            assert!(bytes.lock().unwrap().is_empty());
            capture.samples(0);
            capture.samples(0);
            backlog.finish("muted");
            capture.samples(FRAME);
        });
        let text = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(lines[0].contains("layer=\"capture-queue\"") && lines[0].contains("samples=1920") && lines[0].contains("audio_ms=40") && lines[0].contains("recovered"), "{text}");
        assert!(lines[1].contains("layer=\"send-backlog\"") && lines[1].contains("samples=2880") && lines[1].contains("muted"), "{text}");
        assert!(lines[2].contains("observer ended") && lines[2].contains("samples=960") && lines[2].contains("test-call"), "{text}");
    }

    #[test]
    fn listening_must_name_a_positive_context_window() {
        for turns in ["null", "0", "-1", "1.5", "\"20\""] {
            assert!(window(format!(r#"{{"id":"a","context_turns":{turns}}}"#).as_bytes()).is_err(), "{turns}");
        }
        assert!(window(b"").is_err());
        assert_eq!(window(br#"{"id":"a","context_turns":20}"#), Ok(20));
    }

    #[test]
    fn the_microphone_goes_out_as_signed_16_bit_little_endian_samples_held_to_full_scale() {
        let frame = microphone(&[0.0, 0.5, -0.5, 1.0, -1.0, 2.0, -2.0]);
        let (verb, body) = split(&frame);
        assert_eq!(verb, "microphone");
        assert_eq!(body, [0i16, 16384, -16384, 32767, -32767, 32767, -32767].map(i16::to_le_bytes).concat());
    }
}
