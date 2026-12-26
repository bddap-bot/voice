use std::net::{SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use str0m::change::SdpAnswer;
use str0m::channel::ChannelId;
use str0m::media::{Direction, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event as RtcEvent, IceConnectionState, Input, Output, Rtc};

use crate::audio::{Audio, AudioGap, Playback, RATE};
use crate::relay::{message, split, Relay, Token, Transfer};
use crate::speaker::{Ear, Hearing};
use crate::turn::Tap;
use voice_core::conversation::Wake;
use voice_core::hub;
use voice_core::identity::identity;

const FRAME: usize = RATE as usize / 50;
const TICK: Duration = Duration::from_millis(20);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(40);
/// The page's wait for `session.started`.
const START_TIMEOUT: Duration = Duration::from_secs(30);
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
    /// Opens a call that carries the conversation on, in place of this one.
    Renew(Wake),
}

#[derive(Debug, PartialEq)]
pub enum Event {
    /// The relay is unreachable and is being dialed again.
    Waiting(String),
    Open { window: usize, seeded: usize },
    Heard(String),
    ModelText(String),
    ModelDone,
    Speech(Vec<u8>, bool),
    Delegated(String),
    Hub(Vec<u8>),
    /// The asset fetched, or why it could not be.
    Asset(Result<Vec<u8>, String>),
    HubError { id: String, message: String },
    AudioSeconds(f64),
    Closed(String),
}

/// One Live conversation on its own relay connection and thread; dropping it ends the session and releases the microphone.
pub struct Session {
    stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    events: mpsc::Receiver<Event>,
    commands: mpsc::Sender<Command>,
    played: Arc<Mutex<Playback>>,
}

impl Session {
    pub fn open(token: &Token, cache: &Path, wake: Wake, muted: bool, hearing: Arc<Mutex<Hearing>>, turns: Tap, ring: crate::audio_link::Ring, played: Arc<Mutex<Playback>>) -> Session {
        let stop = Arc::new(AtomicBool::new(false));
        let muted = Arc::new(AtomicBool::new(muted));
        let (event_sender, events) = mpsc::channel();
        let (commands, command_receiver) = mpsc::channel();
        let link = Link { token: token.clone(), cache: cache.to_owned(), stop: stop.clone(), muted: muted.clone(), events: event_sender.clone(), commands: command_receiver, played: played.clone(), ring, turns: Mutex::new(turns), hearing, transfer: Mutex::new(None) };
        std::thread::spawn(move || {
            let reason = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| link.run(wake))) {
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

    /// The output energy the mouth follows.
    pub fn level(&self) -> f32 {
        self.played.lock().unwrap().level()
    }

    pub fn viseme(&self) -> usize {
        self.played.lock().unwrap().viseme()
    }

    pub fn pause(&self, level: f32) {
        if self.played.lock().unwrap().pause(level) {
            tracing::info!("barge-pause");
        }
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
    turns: Mutex<Tap>,
    hearing: Arc<Mutex<Hearing>>,
    transfer: Mutex<Option<Transfer>>,
}

/// The event that gives Live a direction.
fn direct(text: &str) -> Value {
    json!({ "type": "session.context.append", "channel": "developer", "content": [{ "type": "input_text", "text": text }] })
}

fn offer_id() -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    format!("vr-{}-{nanos:x}", std::process::id())
}

/// The address the default route leaves from; the host candidate must name a concrete address.
fn local_address() -> Result<SocketAddr, String> {
    let probe = UdpSocket::bind("0.0.0.0:0").and_then(|socket| socket.connect("8.8.8.8:80").map(|()| socket)).map_err(|error| format!("no route for the peer connection: {error}"))?;
    Ok(SocketAddr::new(probe.local_addr().map_err(|error| error.to_string())?.ip(), 0))
}

fn answer_fields(value: &Value) -> Result<(String, usize), String> {
    let window = value["context_turns"].as_u64().filter(|&n| n > 0 && n <= usize::MAX as u64).ok_or("the answer names no context window")? as usize;
    Ok((value["sdp"].as_str().ok_or("the answer has no sdp")?.to_owned(), window))
}

fn stopped(stop: &AtomicBool) -> bool {
    stop.load(Ordering::Relaxed)
}

impl Link {
    /// Runs the session until it ends; the result is why.
    fn run(self, wake: Wake) -> Result<String, String> {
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
        let mut capturing = !self.muted.load(Ordering::Relaxed);
        audio.capture(capturing)?;
        let frames = relay.listen();
        let mut offered = wake;
        let mut renewing = false;
        let mut previous = None;
        let result = loop {
            let setup_started = Instant::now();
            let attempt = (|| {
                let socket = UdpSocket::bind(local_address()?).map_err(|error| format!("peer socket: {error}"))?;
                let local = socket.local_addr().map_err(|error| error.to_string())?;
                let mut rtc = Rtc::builder().clear_codecs().enable_opus(true, false).build(Instant::now());
                rtc.add_local_candidate(Candidate::host(local, "udp").map_err(|error| format!("candidate: {error}"))?);
                let mut change = rtc.sdp_api();
                let mid = change.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
                let channel = change.add_channel("oai-events".into());
                let (offer, pending) = change.apply().ok_or("no offer to make")?;
                let id = offer_id();
                let mut body = serde_json::to_value(&offered).unwrap();
                body["id"] = id.clone().into();
                body["sdp"] = offer.to_sdp_string().into();
                body["instructions"] = json!([identity().instructions]);
                let seeded = offered.context.as_ref().map_or(0, Vec::len);
                let verb = if renewing { "renew" } else { "offer" };
                relay.post(verb, Some(&body))?;
                tracing::info!("{verb} {id} sent with {seeded} turns of context");
                let (sdp, window) = self.answer(&frames, &id, &mut audio, &mut capturing)?;
                tracing::info!("answer {id}: context_turns {window}");
                rtc.sdp_api().accept_answer(pending, SdpAnswer::from_sdp_string(&sdp).map_err(|error| format!("answer: {error}"))?).map_err(|error| format!("answer: {error}"))?;
                let next = self.converse(&mut rtc, &socket, &mut relay, &frames, &mut audio, mid, channel, &mut capturing, &id, window, seeded, renewing, setup_started, &mut previous)?;
                previous = Some((rtc, socket));
                Ok::<_, String>(next)
            })();
            match attempt {
                Ok(next) => { offered = next; renewing = true; }
                Err(reason) => break Err(reason),
            }
        };
        drop(audio);
        if let Err(error) = relay.post("cancel", None) {
            tracing::warn!("cancel not sent: {error}");
        }
        result
    }

    /// Opens or releases the capture device when Mute mic changed.
    fn follow_mute(&self, audio: &mut Audio, capturing: &mut bool) -> Result<(), String> {
        let wanted = !self.muted.load(Ordering::Relaxed);
        if wanted != *capturing {
            audio.capture(wanted)?;
            *capturing = wanted;
        }
        Ok(())
    }

    fn answer(&self, frames: &mpsc::Receiver<Result<Vec<u8>, String>>, id: &str, audio: &mut Audio, capturing: &mut bool) -> Result<(String, usize), String> {
        let deadline = Instant::now() + ANSWER_TIMEOUT;
        loop {
            if stopped(&self.stop) {
                return Err("dismissed".into());
            }
            self.follow_mute(audio, capturing)?;
            if Instant::now() >= deadline {
                return Err("no answer to the offer".into());
            }
            let frame = match frames.recv_timeout(POLL) {
                Ok(frame) => frame?,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err("the relay closed".into()),
            };
            let (verb, body) = split(&frame);
            let value: Value = serde_json::from_slice(body).unwrap_or_default();
            let mine = value["offer_id"].as_str().or(value["id"].as_str()) == Some(id);
            match verb {
                "answer" if mine => return answer_fields(&value),
                "speech" | "speech-end" => { let _ = self.events.send(Event::Speech(body.to_vec(), verb == "speech-end")); }
                "reply" => { let _ = self.events.send(Event::Hub(body.to_vec())); }
                "hub-error" => self.hub_error(body),
                _ if self.asset(verb, body) => {}
                "offer-error" if mine => return Err(format!("offer: {}", message(body))),
                "closed" if mine => return Err("the call closed before its answer".into()),
                _ => {}
            }
        }
    }

    /// Hands the asset under way a frame, and says whether the frame was an asset's.
    fn asset(&self, verb: &str, body: &[u8]) -> bool {
        let mut transfer = self.transfer.lock().unwrap();
        if let Some(settled) = transfer.as_mut().and_then(|transfer| transfer.frame(verb, body)) {
            *transfer = None;
            let _ = self.events.send(Event::Asset(settled));
        }
        verb.starts_with("asset-")
    }

    fn hub_error(&self, body: &[u8]) {
        let value: Value = serde_json::from_slice(body).unwrap_or_default();
        if let Some(id) = value["id"].as_str() {
            let _ = self.events.send(Event::HubError { id: id.to_owned(), message: message(body) });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn converse(&self, rtc: &mut Rtc, socket: &UdpSocket, relay: &mut Relay, frames: &mpsc::Receiver<Result<Vec<u8>, String>>, audio: &mut Audio, mid: Mid, channel: ChannelId, capturing: &mut bool, id: &str, window: usize, seeded: usize, renewing: bool, setup_started: Instant, previous: &mut Option<(Rtc, UdpSocket)>) -> Result<Wake, String> {
        let mut encoder = opus::Encoder::new(RATE, opus::Channels::Mono, opus::Application::Voip).map_err(|error| format!("opus encoder: {error}"))?;
        let local = socket.local_addr().map_err(|error| error.to_string())?;
        let started = Instant::now();
        let mut open = false;
        let mut connected = false;
        let mut next_tick = Instant::now();
        let mut rtp_time: u64 = fastrand::u32(..) as u64;
        let mut packet = vec![0u8; 4000];
        let mut buffer = vec![0u8; 2000];
        let mut ear = Ear::new(self.hearing.clone(), id.to_owned());
        let mut limit_reported = false;
        let mut capture_gap = AudioGap::new("capture-queue", id);
        let mut backlog_gap = AudioGap::new("send-backlog", id);
        loop {
            let timeout = loop {
                match rtc.poll_output().map_err(|error| format!("peer connection: {error}"))? {
                    Output::Timeout(at) => break at,
                    Output::Transmit(transmit) => {
                        if let Err(error) = socket.send_to(&transmit.contents, transmit.destination) {
                            tracing::warn!("peer send: {error}");
                        }
                    }
                    Output::Event(event) => match event {
                        RtcEvent::Connected => {
                            connected = true;
                            let mut captured = audio.captured.lock().unwrap();
                            tracing::info!(layer = "transport", call = id, renewing, muted = !*capturing, elapsed_ms = setup_started.elapsed().as_millis() as u64, discarded_samples = captured.len(), "audio connection ready");
                            captured.clear();
                        }
                        RtcEvent::IceConnectionStateChange(IceConnectionState::Disconnected) => return Err("the connection dropped".into()),
                        RtcEvent::ChannelData(data) if data.id == channel => {
                            let Ok(event) = serde_json::from_slice::<Value>(&data.data) else { continue };
                            match event["type"].as_str().unwrap_or("") {
                                "session.started" if !open => {
                                    open = true;
                                    let mut channel = rtc.channel(channel).ok_or("the event channel closed")?;
                                    channel.write(false, direct(&identity().closing).to_string().as_bytes()).map_err(|error| format!("event channel: {error}"))?;
                                    if previous.take().is_some() {
                                        tracing::info!("call {id} started without a greeting; the previous call retired");
                                    }
                                    let _ = self.events.send(Event::Open { window, seeded });
                                }
                                "input_transcript.added" => {
                                    let _ = self.events.send(Event::Heard(event["item"]["text"].as_str().unwrap_or("").to_owned()));
                                }
                                "turn.done" if event["turn"]["role"] == "assistant" => {
                                    let _ = self.events.send(Event::ModelDone);
                                }
                                "output_transcript.added" => {
                                    let _ = self.events.send(Event::ModelText(event["item"]["text"].as_str().unwrap_or("").to_owned()));
                                }
                                "delegation.created" => {
                                    if let Some(id) = event["item"]["id"].as_str() {
                                        let _ = self.events.send(Event::Delegated(id.to_owned()));
                                    }
                                }
                                "session.usage.updated" => {
                                    if let Some(ms) = event["usage"]["audio_duration_ms"].as_f64() {
                                        let _ = self.events.send(Event::AudioSeconds(ms / 1000.0));
                                    }
                                    let limit = &event["usage_limit"];
                                    if !limit_reported && (!limit["status"].is_null() || !limit["reset_seconds"].is_null()) {
                                        limit_reported = true;
                                        tracing::warn!("Live usage limit: {limit}");
                                        if let Err(error) = relay.post("usage-limit", Some(&json!({ "status": limit["status"], "reset_seconds": limit["reset_seconds"] }))) {
                                            return Err(format!("the relay closed: {error}"));
                                        }
                                    }
                                }
                                "error" => return Err(format!("Live protocol error: {}", event["error"]["message"].as_str().unwrap_or("unknown"))),
                                _ => {}
                            }
                        }
                        RtcEvent::ChannelClose(id) if id == channel => return Err("Session ended".into()),
                        _ => {}
                    },
                }
            };
            if stopped(&self.stop) {
                return Err("dismissed".into());
            }
            if !open && started.elapsed() >= START_TIMEOUT {
                return Err("Live session timed out".into());
            }
            self.follow_mute(audio, capturing)?;
            if !*capturing {
                capture_gap.finish("muted");
                backlog_gap.finish("muted");
                ear.reset();
            }
            loop {
                match frames.try_recv() {
                    Ok(Err(error)) => return Err(format!("the relay closed: {error}")),
                    Err(mpsc::TryRecvError::Disconnected) => return Err("the relay closed".into()),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Ok(Ok(frame)) => match split(&frame) {
                        (verb @ ("speech" | "speech-end"), body) => {
                            let _ = self.events.send(Event::Speech(body.to_vec(), verb == "speech-end"));
                        }
                        ("reply", body) => {
                            let _ = self.events.send(Event::Hub(body.to_vec()));
                        }
                        ("closed", body) if serde_json::from_slice::<Value>(body).ok().is_some_and(|v| v["offer_id"].as_str().or(v["id"].as_str()) == Some(id)) => return Err(format!("the provider closed it: {}", serde_json::from_slice::<Value>(body).ok().and_then(|value| value["reason"].as_str().map(str::to_owned)).unwrap_or_default())),
                        ("hub-error", body) => self.hub_error(body),
                        (verb, body) if self.asset(verb, body) => {}
                        _ => {}
                    },
                }
            }
            if self.transfer.lock().unwrap().take_if(|transfer| Instant::now() >= transfer.deadline()).is_some() {
                let _ = self.events.send(Event::Asset(Err("the asset stopped arriving".into())));
            }
            for command in self.commands.try_iter() {
                match command {
                    Command::Renew(wake) => return Ok(wake),
                    Command::Fetch(hash) => {
                        let transfer = Transfer::new(&hash);
                        if let Err(error) = relay.post("asset", Some(&transfer.request())) {
                            return Err(format!("the relay closed: {error}"));
                        }
                        *self.transfer.lock().unwrap() = Some(transfer);
                    }
                    Command::Hub(hub::Command::Frame(verb, body)) => {
                        if let Err(error) = relay.post(verb, Some(&body)) {
                            return Err(format!("the relay closed: {error}"));
                        }
                    }
                    Command::Hub(hub::Command::Tell(direction)) => match rtc.channel(channel).filter(|_| open) {
                        Some(mut channel) => {
                            channel.write(false, direct(&direction).to_string().as_bytes()).map_err(|error| format!("event channel: {error}"))?;
                        }
                        None => tracing::warn!("not told, the event channel is not open: {direction:?}"),
                    },
                    Command::Hub(hub::Command::Record(name, detail)) => tracing::info!(%detail, "{name}"),
                }
            }
            let now = Instant::now();
            if now >= next_tick {
                next_tick = (next_tick + TICK).max(now - TICK);
                let mut frame = [0f32; FRAME];
                {
                    let mut captured = audio.captured.lock().unwrap();
                    let stale = captured.len().saturating_sub(BACKLOG);
                    captured.drain(..stale);
                    if connected && *capturing {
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
                if *capturing {
                    ear.hear(&mut frame);
                }
                self.turns.lock().unwrap().push(&frame);
                let length = encoder.encode_float(&frame, &mut packet).map_err(|error| format!("opus encode: {error}"))?;
                rtp_time += FRAME as u64;
                if connected {
                    if let Some(writer) = rtc.writer(mid) {
                        let pt = writer.payload_params().next().map(|params| params.pt());
                        if let Some(pt) = pt {
                            writer.write(pt, now, MediaTime::new(rtp_time, str0m::media::Frequency::FORTY_EIGHT_KHZ), packet[..length].to_vec()).map_err(|error| format!("audio send: {error}"))?;
                        }
                    }
                }
                continue;
            }
            let wait = timeout.min(next_tick).saturating_duration_since(now).min(POLL);
            if wait.is_zero() {
                rtc.handle_input(Input::Timeout(Instant::now())).map_err(|error| format!("peer connection: {error}"))?;
                continue;
            }
            socket.set_read_timeout(Some(wait)).map_err(|error| error.to_string())?;
            let input = match socket.recv_from(&mut buffer) {
                Ok((length, source)) => match buffer[..length].try_into() {
                    Ok(contents) => Input::Receive(Instant::now(), Receive { proto: Protocol::Udp, source, destination: local, contents }),
                    Err(_) => continue,
                },
                Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => Input::Timeout(Instant::now()),
                Err(error) => return Err(format!("peer socket: {error}")),
            };
            rtc.handle_input(input).map_err(|error| format!("peer connection: {error}"))?;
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
    fn an_answer_must_name_a_positive_context_window() {
        for window in [Value::Null, json!(0), json!(-1), json!(1.5), json!("20")] {
            assert!(answer_fields(&json!({ "sdp": "answer", "context_turns": window })).is_err());
        }
        assert_eq!(answer_fields(&json!({ "sdp": "answer", "context_turns": 20 })).unwrap(), ("answer".into(), 20));
        assert!(answer_fields(&json!({ "context_turns": 20 })).is_err());
    }
}
