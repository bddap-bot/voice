use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::action::{Action, Actions};
use crate::audio::{self, Speaker};
use crate::clock::now;
use crate::hub::{self, Hub};
use crate::relay::{Relay, Token};
use crate::session::{self, Session};
use crate::speaker::{self, Hearing, Mode, Stored};
use crate::turn::Judge;
use voice_core::conversation::{Entry, Trace};
use voice_core::hub::{renewal_wanted, Command, Cue, RENEW_IDLE, RENEW_QUIET, SIGN_OFF_QUIET};
use voice_core::identity::identity;
use voice_core::speaker::Report;
use voice_core::turn::Call;

/// How long a session that never opened stays up to show why before going dormant.
const FAILED_HOLD: Duration = Duration::from_secs(10);
/// An opened call that dies is reopened with the conversation, at most once in this long.
const REOPEN_EVERY: Duration = Duration::from_secs(30);

/// The open session and what the page tracks alongside it.
struct Awake {
    session: Session,
    /// Mute mic's choice, which ends with its session: dormant, nothing is drawn that could show it, and the wake phrase would stay off unseen.
    muted: bool,
    opened: bool,
    /// Whether the current call opened; a call that never did is not reopened.
    call_opened: bool,
    reopened: Option<Instant>,
    audio_seconds: f64,
    activity: Instant,
    mouth: f32,
    hub: Hub,
    due: hub::Due,
    /// Why the session is not talking yet, or why it never opened, for the board's log.
    notice: Option<String>,
    failed: Option<Instant>,
    _span: tracing::Span,
}

/// The conversation side of the overlay.
pub struct Voice {
    token: Token,
    cache: PathBuf,
    trace: Trace,
    awake: Option<Awake>,
    voiceprint: PathBuf,
    stored: Option<Stored>,
    learning: Option<f32>,
    hearing: Arc<Mutex<Hearing>>,
    ring: crate::audio_link::Ring,
    actions: Actions,
    judge: Judge,
}

/// What the board shows of Voice ID and Learn my voice.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VoiceId {
    pub stored: bool,
    pub off: bool,
    pub learning: Option<f32>,
}

/// A line of the board's log.
#[derive(Clone, Debug, PartialEq)]
pub enum Logged {
    Entry(Entry),
    /// The overlay's own word on the connection, not part of the conversation.
    Note(String),
}

impl Voice {
    pub fn new(token: Token, cache: PathBuf, voiceprint: PathBuf) -> Voice {
        let stored = Stored::read(&voiceprint);
        let mut voice = Voice { token, cache, trace: Trace::default(), awake: None, voiceprint, stored, learning: None, hearing: Arc::default(), ring: Default::default(), actions: Actions::start(), judge: Judge::start() };
        voice.refilter();
        voice
    }

    /// Every session plays into it.
    pub fn ring(&self) -> crate::audio_link::Ring {
        self.ring.clone()
    }

    pub fn voice_id(&self) -> VoiceId {
        VoiceId { stored: self.stored.is_some(), off: self.stored.as_ref().is_some_and(|stored| stored.off), learning: self.learning }
    }

    /// Points the microphone at the enrollment, the filter for an active voiceprint, or Live directly.
    fn refilter(&mut self) {
        let mode = match (&self.learning, &self.stored) {
            (Some(_), _) => Mode::Learn,
            (None, Some(stored)) if !stored.off => Mode::Filter(stored.print.as_slice().into()),
            _ => Mode::Open,
        };
        if mode != Mode::Open {
            speaker::prepare();
        }
        self.hearing.lock().unwrap().set(mode);
    }

    /// The page's Voice ID button: the stored voiceprint filters or not, and the choice is stored with it.
    pub fn toggle_voice_id(&mut self) {
        let Some(stored) = &mut self.stored else { return };
        stored.off = !stored.off;
        tracing::info!("{}", if stored.off { "voice ID off: conversations hear everyone" } else { "voice ID on: other voices are filtered out" });
        Stored::write(self.stored.as_ref(), &self.voiceprint);
        self.refilter();
    }

    /// The page's Learn my voice button: stops a running enrollment, forgets a stored voiceprint, or starts learning.
    /// While it learns, Live hears silence.
    pub fn toggle_learning(&mut self) {
        if self.learning.is_some() {
            self.stop_learning("voice learning stopped");
        } else if self.stored.is_some() {
            self.stored = None;
            Stored::write(None, &self.voiceprint);
            tracing::info!("voice forgotten: conversations hear everyone");
        } else if self.muted() {
            tracing::info!("unmute the microphone to learn your voice");
        } else {
            self.learning = Some(0.0);
            tracing::info!("learning your voice: talk normally for about ten seconds");
        }
        self.refilter();
    }

    fn stop_learning(&mut self, reason: &str) {
        if self.learning.take().is_some() {
            tracing::info!("{reason}");
            self.refilter();
        }
    }

    /// Takes the filter's reports: enrollment progress, a learned voiceprint, or a failure.
    fn take_reports(&mut self) {
        let reports = std::mem::take(&mut self.hearing.lock().unwrap().reports);
        for report in reports {
            match report {
                Ok(Report::Progress(progress)) if self.learning.is_some() => self.learning = Some(progress),
                Ok(Report::Learned(print)) if self.learning.is_some() => {
                    self.stored = Some(Stored { model: voice_core::speaker::SHA256.to_owned(), print, off: false });
                    Stored::write(self.stored.as_ref(), &self.voiceprint);
                    self.stop_learning("voice learned: other voices are filtered out");
                }
                Err(error) if self.learning.is_some() => self.stop_learning(&format!("could not learn your voice: {error}")),
                _ => {}
            }
        }
    }

    /// The newest `most` entries of the conversation and its hub calls, for the board.
    pub fn log(&self, most: usize) -> Vec<Logged> {
        let mut log: Vec<Logged> = self.trace.entries().rev().take(most).cloned().map(Logged::Entry).collect();
        log.reverse();
        if let Some(notice) = self.awake.as_ref().and_then(|awake| awake.notice.clone()) {
            log.push(Logged::Note(notice));
            log.drain(..log.len().saturating_sub(most));
        }
        log
    }

    pub fn awake(&self) -> bool {
        self.awake.is_some()
    }

    pub fn opened(&self) -> bool {
        self.awake.as_ref().is_some_and(|awake| awake.opened)
    }

    pub fn muted(&self) -> bool {
        self.awake.as_ref().is_some_and(|awake| awake.muted)
    }

    /// The next display due this session, once, whole.
    pub fn take_display(&mut self) -> Option<hub::Display> {
        let Awake { due, hub, session, .. } = self.awake.as_mut()?;
        due.take(|| hub.take_display(), |hash| session.send(session::Command::Fetch(hash.to_owned())))
    }

    pub fn summon(&mut self) {
        tracing::info!("summoned, opening the session");
        self.actions.reset();
        let hub = Hub::new(Speaker::default(), format!("{:016x}", fastrand::u64(..)));
        let session = Session::open(&self.token, &self.cache, self.trace.wake(now()), false, self.hearing.clone(), self.judge.tap(), self.ring.clone(), hub.player.0.clone());
        self.awake = Some(Awake { session, muted: false, opened: false, call_opened: false, reopened: None, audio_seconds: 0.0, activity: Instant::now(), mouth: 0.0, hub, due: Default::default(), notice: None, failed: None, _span: tracing::info_span!("session") });
    }

    /// Ends the session and releases the microphone; an opened session hands the hub what it never heard and becomes memory for the next.
    pub fn dismiss(&mut self, reason: &str) {
        self.actions.reset();
        if let Some(mut ended) = self.awake.take().filter(|ended| ended.opened) {
            ended.hub.leave(&self.trace, now());
            ended.hub.ended(&mut self.trace, now());
            let frames = ended.hub.drain();
            if !frames.is_empty() {
                let (token, cache) = (self.token.clone(), self.cache.clone());
                std::thread::spawn(move || {
                    let sent = Relay::connect(&token, &cache).and_then(|mut relay| {
                        frames.iter().try_for_each(|frame| match frame {
                            Command::Frame(verb, body) => relay.post(verb, Some(body)),
                            Command::Tell(_) | Command::Record(..) => Ok(()),
                        })
                    });
                    if let Err(error) = sent {
                        tracing::warn!("the session's last words did not reach the hub: {error}");
                    }
                });
            }
            self.trace.slept(now());
        }
        self.stop_learning("voice learning stopped");
        tracing::info!("{reason}, dormant");
    }

    /// The choice holds until the session ends.
    pub fn toggle_mute(&mut self) -> bool {
        let Some(awake) = &mut self.awake else {
            return false;
        };
        awake.muted = !awake.muted;
        let muted = awake.muted;
        awake.session.mute(muted);
        tracing::info!(layer = "capture", reason = "mute control", muted, "microphone {}", if muted { "muted" } else { "unmuted" });
        if muted {
            self.stop_learning("voice learning stopped");
        }
        muted
    }

    /// As the page's Reset: ends the session and forgets the conversation carried between sessions, here and on the server.
    pub fn reset(&mut self) {
        self.dismiss("reset");
        self.trace = Trace::default();
        let (token, cache) = (self.token.clone(), self.cache.clone());
        std::thread::spawn(move || match Relay::connect(&token, &cache).and_then(|mut relay| relay.forget()) {
            Ok(()) => tracing::info!("the server forgot the conversation"),
            Err(error) => tracing::warn!("reset incomplete: {error}"),
        });
    }

    /// Takes the session's news into the trace, and goes dormant on the sign-off, inactivity, or a closed session it does not reopen.
    pub fn step(&mut self) {
        self.take_reports();
        let calls = self.judge.calls();
        let Some(awake) = &mut self.awake else { return };
        if let Some(failed) = awake.failed {
            if failed.elapsed() >= FAILED_HOLD {
                self.dismiss("session never opened");
            }
            return;
        }
        for call in calls {
            match call {
                Call::Open => awake.hub.turn_open(),
                Call::Ended(speech_end) => awake.hub.turn_ended(Some(speech_end)),
                Call::Onset(level) => awake.session.pause(level),
            }
        }
        let mut ended = None;
        for event in awake.session.events() {
            match event {
                session::Event::Waiting(error) => awake.notice = Some(format!("No connection yet, still trying: {error}")),
                session::Event::Open { window, seeded } => {
                    self.trace.opened(window, seeded);
                    awake.hub.opened();
                    awake.call_opened = true;
                    awake.audio_seconds = 0.0;
                    tracing::info!("session open");
                    awake.notice = None;
                    awake.opened = true;
                    awake.activity = Instant::now();
                }
                session::Event::Heard(delta) => {
                    tracing::info!("heard {delta:?}");
                    awake.hub.heard(&delta, &mut self.trace, now());
                    awake.activity = Instant::now();
                }
                session::Event::ModelDone => awake.hub.model_done(&mut self.trace),
                session::Event::Speech(body, end) => hub::speech(&mut awake.hub, &body, end, &mut self.trace, now()),
                session::Event::ModelText(delta) => {
                    if awake.hub.model_said(&delta) {
                        tracing::info!("sign-off heard");
                        awake.session.listen_for_quiet();
                    }
                }
                session::Event::Delegated(id) => awake.hub.delegated(&id, &mut self.trace, now()),
                session::Event::Hub(body) => match hub::reply(&body) {
                    Ok((reply, display)) => awake.hub.reply(reply, display, &mut self.trace),
                    Err(error) => tracing::warn!("{error}"),
                },
                session::Event::Asset(settled) => awake.due.arrived(settled),
                session::Event::HubError { id, message } => awake.hub.failed(&id, &message, &mut self.trace),
                session::Event::AudioSeconds(seconds) => awake.audio_seconds = seconds,
                session::Event::Closed(reason) if !awake.opened => {
                    tracing::error!("Live session never opened: {reason}");
                    awake.notice = Some(format!("Could not connect: {reason}"));
                    awake.failed = Some(Instant::now());
                    return;
                }
                session::Event::Closed(reason) => {
                    tracing::error!("Live session closed: {reason}");
                    if std::mem::take(&mut awake.call_opened) && !awake.hub.sleeping() && awake.reopened.is_none_or(|at| at.elapsed() >= REOPEN_EVERY) {
                        tracing::info!("reopening the session with the conversation");
                        awake.hub.connect();
                                                awake.reopened = Some(Instant::now());
                        awake.hub.interrupt(&mut self.trace, "connection closed", now());
                        awake.session = Session::open(&self.token, &self.cache, self.trace.continuation(), awake.muted, self.hearing.clone(), self.judge.tap(), self.ring.clone(), awake.hub.player.0.clone());
                        let session = &awake.session;
                        awake.due.again(|hash| session.send(session::Command::Fetch(hash.to_owned())));
                    } else {
                        ended = Some(format!("session closed: {reason}"));
                    }
                    break;
                }
            }
        }
        awake.hub.step(&mut self.trace, now());
        for cue in awake.hub.take_cues() {
            if let Cue::Word { .. } = cue {
                awake.activity = Instant::now();
            }
            self.actions.cue(&cue);
        }
        if ended.is_none() && awake.hub.sleeping() && awake.session.quiet(SIGN_OFF_QUIET) {
            ended = Some("signed off".into());
        }
        if ended.is_none() && awake.opened && awake.activity.elapsed() >= identity().inactivity {
            ended = Some("inactivity".into());
        }
        if let Some(reason) = ended {
            return self.dismiss(&reason);
        }
        for command in awake.hub.drain() {
            if let Command::Frame("delegate", request) = &command {
                tracing::info!("delegating {request}");
            }
            awake.session.send(session::Command::Hub(command));
        }
        if awake.opened && awake.hub.renewable()
            && renewal_wanted(&self.trace, awake.audio_seconds) && awake.activity.elapsed() >= RENEW_IDLE && awake.session.quiet(RENEW_QUIET)
        {
            awake.hub.connect();
            awake.session.send(session::Command::Renew(self.trace.continuation()));
        }
    }

    pub fn take_action(&mut self) -> Option<Action> {
        self.actions.take(now())
    }

    /// The mouth opening, easing toward what the reply's output energy asks for.
    pub fn mouth(&mut self) -> f32 {
        let Some(awake) = &mut self.awake else { return 0.0 };
        awake.mouth = audio::follow(awake.mouth, awake.session.level());
        awake.mouth
    }

    pub fn viseme(&self) -> usize {
        self.awake.as_ref().map_or(0, |awake| awake.session.viseme())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    fn voice(name: &str) -> (Voice, PathBuf) {
        let directory = std::env::temp_dir().join(format!("voice-vr-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let token = Token::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"endpoint_id":"abc","secret":"s"}"#)).unwrap();
        let path = directory.join("voiceprint.json");
        (Voice::new(token, directory.join("assets"), path.clone()), path)
    }

    fn mode(voice: &Voice) -> Mode {
        voice.hearing.lock().unwrap().mode().clone()
    }

    fn report(voice: &mut Voice, report: Result<Report, String>) {
        voice.hearing.lock().unwrap().reports.push(report);
        voice.step();
    }

    #[test]
    fn learn_my_voice_records_a_voiceprint_that_then_filters() {
        let (mut voice, path) = voice("learn");
        assert_eq!((voice.voice_id(), mode(&voice)), (VoiceId::default(), Mode::Open));
        voice.toggle_learning();
        assert_eq!((voice.voice_id().learning, mode(&voice)), (Some(0.0), Mode::Learn));
        report(&mut voice, Ok(Report::Progress(0.5)));
        assert_eq!(voice.voice_id().learning, Some(0.5));
        report(&mut voice, Ok(Report::Learned(vec![0.6, 0.8])));
        assert_eq!(voice.voice_id(), VoiceId { stored: true, off: false, learning: None });
        assert_eq!(mode(&voice), Mode::Filter([0.6, 0.8].as_slice().into()));
        assert_eq!(Stored::read(&path).unwrap().print, [0.6, 0.8]);

        voice.toggle_voice_id();
        assert_eq!((voice.voice_id().off, mode(&voice), Stored::read(&path).unwrap().off), (true, Mode::Open, true));
        voice.toggle_voice_id();
        assert_eq!((voice.voice_id().off, Stored::read(&path).unwrap().off), (false, false));
        assert!(matches!(mode(&voice), Mode::Filter(_)));

        let reloaded = Voice::new(voice.token.clone(), voice.cache.clone(), path.clone());
        assert_eq!((reloaded.voice_id(), mode(&reloaded)), (voice.voice_id(), mode(&voice)), "the voiceprint is kept across runs");

        voice.toggle_learning();
        assert_eq!((voice.voice_id(), mode(&voice), path.exists()), (VoiceId::default(), Mode::Open, false), "a stored voice is forgotten");
        voice.toggle_voice_id();
        assert_eq!(voice.voice_id(), VoiceId::default(), "Voice ID needs a voiceprint");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn learning_stops_on_its_button_on_mute_and_on_dormancy_and_waits_for_the_microphone() {
        let (mut voice, path) = voice("stop");
        voice.summon();
        voice.toggle_learning();
        voice.toggle_learning();
        assert_eq!((voice.voice_id().learning, mode(&voice)), (None, Mode::Open));
        voice.toggle_learning();
        voice.toggle_mute();
        assert_eq!((voice.voice_id().learning, mode(&voice)), (None, Mode::Open));
        voice.toggle_learning();
        assert_eq!(voice.voice_id().learning, None, "unmute the microphone to learn");
        voice.toggle_mute();
        voice.toggle_learning();
        voice.dismiss("dismissed");
        assert_eq!((voice.voice_id().learning, mode(&voice)), (None, Mode::Open));
        report(&mut voice, Ok(Report::Learned(vec![1.0])));
        assert!(!voice.voice_id().stored && !path.exists(), "a voiceprint finished after learning stopped is dropped");
        voice.toggle_learning();
        report(&mut voice, Err("the model is missing".into()));
        assert_eq!((voice.voice_id().learning, mode(&voice)), (None, Mode::Open));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_mute_ends_with_its_session_so_the_wake_phrase_returns_when_dormant() {
        let (mut voice, path) = voice("mute");
        voice.summon();
        assert!(voice.toggle_mute() && voice.muted());
        voice.dismiss("dismissed");
        assert!(!voice.awake() && !voice.muted(), "dormant, the spotter's gate is open again");
        voice.summon();
        assert!(!voice.muted(), "the next session starts with the microphone open");
        voice.dismiss("dismissed");
        assert!(!voice.toggle_mute() && !voice.muted(), "dormant, there is no mute to set");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_session_that_never_opens_shows_why_before_going_dormant() {
        let (mut voice, path) = voice("never-opens");
        voice.summon();
        while voice.awake().then(|| voice.awake.as_ref().unwrap().failed).flatten().is_none() {
            voice.step();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(voice.awake() && !voice.opened(), "a failed open stays up to show why");
        assert!(matches!(voice.log(5).last(), Some(Logged::Note(note)) if note.starts_with("Could not connect: ")), "{:?}", voice.log(5));
        voice.awake.as_mut().unwrap().failed = Some(Instant::now() - FAILED_HOLD);
        voice.step();
        assert!(!voice.awake() && voice.log(5).is_empty(), "then goes dormant and the note leaves with it");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
