use std::collections::HashMap;

use glam::{Quat, Vec3};
use serde::Deserialize;

use crate::vrm::{Bone, Bones, Humanoid};

/// The family of the standing idles: the overlay rotates through every clip of it.
pub const IDLE: &str = "idle";
pub const WALK: &str = "walk";
const SIT_IDLE: &str = "sit-idle";
/// The clips that turn one posture into the other.
const SIT: &str = "sit";
const STAND: &str = "stand";
/// docs/moods.json: the face each mood draws and how the figure shows its own expressions.
const ACTING: &str = include_str!("../../docs/moods.json");
/// The easing of a face weight toward its mood, per frame at 60 fps.
const FACE_EASE: f32 = 0.12;
const IDLE_FADE: f32 = 0.6;
/// The crossfade into a gesture or a change of posture.
const GESTURE_FADE: f32 = 0.18;
/// A posture's own clip hands over to its idle within these, longer the further apart they pose the figure: `TURN_FADE_PER_RADIAN` more for each.
const TURN_FADE: [f32; 2] = [1.5, 2.5];
const TURN_FADE_PER_RADIAN: f32 = 4.0;
/// How finely an idle is searched for where a change of posture best enters it, in seconds.
const ENTRY_STEP: f32 = 0.1;
const BLINK: f32 = 0.18;

#[derive(Deserialize)]
struct Acting {
    moods: HashMap<String, HashMap<String, f32>>,
    own: Own,
}

#[derive(Deserialize)]
struct Own {
    chance: f32,
    seconds: f32,
}

fn acting() -> &'static Acting {
    static PARSED: std::sync::OnceLock<Acting> = std::sync::OnceLock::new();
    PARSED.get_or_init(|| serde_json::from_str(ACTING).expect("docs/moods.json"))
}

/// The moods, each a clip family too when the catalog has one.
pub fn moods() -> impl Iterator<Item = &'static str> {
    acting().moods.keys().map(String::as_str)
}

/// A clip's family: its action without a trailing `-<n>`, so `wave-2` is another `wave`.
pub fn family(action: &str) -> &str {
    match action.rsplit_once('-') {
        Some((family, number)) if !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()) => family,
        _ => action,
    }
}

#[derive(Deserialize)]
struct Track {
    name: String,
    times: Vec<f32>,
    values: Vec<f32>,
}

#[derive(Deserialize)]
struct Source {
    duration: f32,
    #[serde(rename = "hipsHeight")]
    hips_height: Option<f32>,
    tracks: Vec<Track>,
}

/// Values at key times, a row of them per key: one row per time, each as wide as the tracks it holds.
struct Keys<T> {
    times: Vec<f32>,
    values: Vec<T>,
}

impl<T: Copy> Keys<T> {
    fn row(&self, key: usize) -> &[T] {
        let width = self.values.len() / self.times.len();
        &self.values[key * width..][..width]
    }

    /// Each value of the rows at `time`, interpolated by `mix` between the keys around it and held past the ends.
    fn sample<'a>(&'a self, time: f32, mix: impl Fn(T, T, f32) -> T + 'a) -> impl Iterator<Item = T> + 'a {
        let after = self.times.partition_point(|&at| at <= time);
        let (before, after, between) = match after {
            0 => (0, 0, None),
            last if last == self.times.len() => (last - 1, last - 1, None),
            after => (after - 1, after, Some((time - self.times[after - 1]) / (self.times[after] - self.times[after - 1]))),
        };
        self.row(before).iter().zip(self.row(after)).map(move |(&a, &b)| between.map_or(a, |between| mix(a, b, between)))
    }
}

/// Rotation tracks that share their key times.
struct Tracks {
    bones: Vec<Bone>,
    keys: Keys<Quat>,
}

pub struct Clip {
    duration: f32,
    rotations: Vec<Tracks>,
    hips: Option<Keys<Vec3>>,
}

impl Clip {
    pub fn parse(bytes: &[u8], rest_hips: Option<Vec3>) -> Result<Clip, String> {
        let source: Source = serde_json::from_slice(bytes).map_err(|error| format!("invalid motion: {error}"))?;
        if !source.duration.is_finite() || source.duration <= 0.0 {
            return Err("invalid motion duration".into());
        }
        let mut tracks: Vec<(Vec<f32>, Vec<(Bone, Vec<Quat>)>)> = Vec::new();
        let mut hips = None;
        for track in source.tracks {
            let (bone, property) = track.name.split_once('.').ok_or("invalid motion track")?;
            let width = if property == "quaternion" { 4 } else if track.name == "hips.position" { 3 } else { return Err("invalid motion track".into()) };
            if track.times.is_empty() || track.values.len() != track.times.len() * width || track.times.windows(2).any(|pair| pair[1] < pair[0]) {
                return Err(format!("motion track {} disagrees with its times", track.name));
            }
            if width == 4 {
                let Some(bone) = Bone::named(bone) else { continue };
                let values = track.values.chunks_exact(4).map(|v| Quat::from_xyzw(v[0], v[1], v[2], v[3])).collect();
                for (_, shared) in &mut tracks {
                    shared.retain(|&(listed, _)| listed != bone);
                }
                match tracks.iter_mut().find(|(times, _)| *times == track.times) {
                    Some((_, shared)) => shared.push((bone, values)),
                    None => tracks.push((track.times, vec![(bone, values)])),
                }
            } else {
                let Some(rest) = rest_hips else { continue };
                let height = source.hips_height.filter(|&height| height > 0.0).ok_or("motion has no source hips height")?;
                let scale = rest.y.abs() / height;
                let values = track.values.chunks_exact(3).map(|v| Vec3::new(v[0], v[1], v[2]) * scale).collect();
                hips = Some(Keys { times: track.times, values });
            }
        }
        if tracks.is_empty() {
            return Err("animation has no rotation tracks".into());
        }
        let rotations = tracks
            .into_iter()
            .filter(|(_, shared)| !shared.is_empty())
            .map(|(times, shared)| {
                let values = (0..times.len()).flat_map(|key| shared.iter().map(move |(_, values)| values[key])).collect();
                Tracks { bones: shared.iter().map(|&(bone, _)| bone).collect(), keys: Keys { times, values } }
            })
            .collect();
        Ok(Clip { duration: source.duration, rotations, hips })
    }

    pub fn duration(&self) -> f32 {
        self.duration
    }

    pub fn sample(&self, time: f32) -> Humanoid {
        Humanoid {
            rotations: self.rotations.iter().flat_map(|tracks| tracks.bones.iter().copied().zip(tracks.keys.sample(time, |a, b, t| a.slerp(b, t)))).collect(),
            hips: self.hips.as_ref().and_then(|keys| keys.sample(time, Vec3::lerp).next()),
        }
    }

    /// How high the hips start.
    fn height(&self) -> Option<f32> {
        self.hips.as_ref().map(|keys| keys.values[0].y)
    }

    /// Where `next` is best entered as this clip ends, and the fade that takes: at the pose nearest its last.
    fn handover(&self, next: &Clip) -> (f32, f32) {
        let last = self.sample(self.duration);
        let apart = |at: f32| {
            let (square, bones) = next.sample(at).rotations.iter().filter_map(|(bone, turn)| Some(last.rotations.at(bone)?.angle_between(turn).powi(2))).fold((0.0, 0), |(sum, bones), square| (sum + square, bones + 1));
            if bones == 0 { 0.0 } else { (square / bones as f32).sqrt() }
        };
        let entries = (0..(next.duration / ENTRY_STEP).ceil() as usize).map(|step| step as f32 * ENTRY_STEP);
        let (at, apart) = entries.map(|at| (at, apart(at))).min_by(|a, b| a.1.total_cmp(&b.1)).unwrap_or((0.0, 0.0));
        (at, (TURN_FADE[0] + apart * TURN_FADE_PER_RADIAN).min(TURN_FADE[1]))
    }
}

struct Fade {
    start: f64,
    length: f32,
    from: f32,
    to: f32,
}

struct Action {
    clip: String,
    time: f32,
    weight: f32,
    fade: Option<Fade>,
    once: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Random(pub u64);

impl Random {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn seeded() -> Random {
        Random(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |elapsed| elapsed.as_nanos() as u64) | 1)
    }

    /// What the page and `voice-vr poses` both draw from, given one `seed`.
    pub fn from_seed(seed: f64) -> Random {
        Random(seed.to_bits() | 1)
    }

    pub fn next(&mut self) -> f32 {
        (self.bits() >> 40) as f32 / (1u64 << 24) as f32
    }

    pub fn bits(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// What the newest action is.
#[derive(Debug, PartialEq)]
enum Playing {
    Loop,
    /// A gesture's clip, or a mood's.
    Gesture,
    /// A change of posture, and the clip a gesture asked for once it is made.
    Turn(Option<String>),
}

pub struct Animator {
    clips: HashMap<String, Clip>,
    actions: Vec<Action>,
    loop_clip: Option<String>,
    walk: bool,
    seated: bool,
    asleep: bool,
    playing: Playing,
    next_loop: f64,
    next_blink: f64,
    blink_start: Option<f64>,
    /// Seconds since it began, which a page left open counts for days.
    now: f64,
    random: Random,
    /// The figure's own expressions, those its file names beyond the VRM presets.
    own: Vec<String>,
    mood: Option<String>,
    shown: Option<(String, f64)>,
    faces: HashMap<String, f32>,
}

impl Animator {
    pub fn new(clips: HashMap<String, Clip>, own: Vec<String>, random: Random) -> Animator {
        let mut animator = Animator { clips: HashMap::new(), actions: Vec::new(), loop_clip: None, walk: false, seated: false, asleep: false, playing: Playing::Loop, next_loop: f64::INFINITY, next_blink: 1.2, blink_start: None, now: 0.0, random, own, mood: None, shown: None, faces: HashMap::new() };
        animator.learn(clips, random);
        animator
    }

    /// Starts over as a new animator drawing from `random`.
    pub fn reseed(&mut self, random: Random) {
        *self = Animator::new(std::mem::take(&mut self.clips), std::mem::take(&mut self.own), random);
    }

    /// Plays `clips` in place of those it had, drawing from `random`, in the posture it holds.
    pub fn learn(&mut self, clips: HashMap<String, Clip>, random: Random) {
        (self.clips, self.random) = (clips, random);
        self.actions.clear();
        self.loop_clip = None;
        if !(self.seated && self.once(SIT, Playing::Turn(None))) {
            self.play_loop();
        }
    }

    fn variants(&self, of: &str) -> Vec<String> {
        let mut variants: Vec<String> = self.clips.keys().filter(|action| family(action) == of).cloned().collect();
        variants.sort();
        variants
    }

    fn pick(&mut self, from: &[String]) -> Option<String> {
        from.get(((self.random.next() * from.len() as f32) as usize).min(from.len().saturating_sub(1))).cloned()
    }

    fn play_loop(&mut self) {
        let step = self.walk && !self.seated && self.clips.keys().any(|name| family(name) == WALK);
        let available = self.variants(if self.seated { SIT_IDLE } else if step { WALK } else { IDLE });
        let choices: Vec<String> = available.iter().filter(|name| Some(name.as_str()) != self.loop_clip.as_deref()).cloned().collect();
        let name = self.pick(&choices).or(available.first().cloned());
        self.next_loop = if !step && available.len() > 1 { self.now + 7.0 + f64::from(self.random.next()) * 7.0 } else { f64::INFINITY };
        if name != self.loop_clip || self.playing != Playing::Loop {
            let turned = self.actions.last().filter(|_| matches!(self.playing, Playing::Turn(_)));
            let (entry, fade) = turned.zip(name.as_ref()).map_or((0.0, IDLE_FADE), |(turn, name)| self.clips[&turn.clip].handover(&self.clips[name]));
            self.play(name.as_deref(), fade, false);
            if let Some(action) = self.actions.last_mut().filter(|_| name.is_some()) {
                action.time = entry;
            }
        }
        self.loop_clip = name;
        self.playing = Playing::Loop;
        if self.random.next() < acting().own.chance {
            let own = self.own.clone();
            self.shown = self.pick(&own).map(|name| (name, self.now + f64::from(acting().own.seconds)));
        }
    }

    /// Walks in place while `walk`, for the floor to carry it by its stride; stands otherwise.
    pub fn walk(&mut self, walk: bool) {
        if self.walk == walk { return; }
        self.walk = walk;
        if self.playing == Playing::Loop { self.play_loop(); }
    }

    /// Sits or stands, letting go of a gesture that waited for it to stand.
    pub fn sit(&mut self, seated: bool) {
        if let Playing::Turn(waiting) = &mut self.playing {
            *waiting = None;
        }
        if self.seated == seated { return; }
        self.seated = seated;
        if !self.once(if seated { SIT } else { STAND }, Playing::Turn(None)) {
            self.play_loop();
        }
    }

    pub fn seated(&self) -> bool {
        self.seated
    }

    /// Holds the eyes shut while `asleep`.
    pub fn sleep(&mut self, asleep: bool) {
        self.asleep = asleep;
    }

    /// Whether it plays no more than its idle or walk.
    pub fn looping(&self) -> bool {
        self.playing == Playing::Loop
    }

    /// The clips that pose it, oldest first, and their weights.
    pub fn weights(&self) -> impl Iterator<Item = (&str, f32)> {
        self.actions.iter().filter(|action| action.weight > 0.0).map(|action| (action.clip.as_str(), action.weight))
    }

    /// Shows a mood's face, or none, and once its body clip when it changes and it stands with no gesture playing or waiting.
    pub fn mood(&mut self, name: Option<&str>) {
        if self.mood.as_deref() == name {
            return;
        }
        self.mood = name.map(str::to_owned);
        if let Some(name) = name.filter(|_| !self.seated && matches!(self.playing, Playing::Loop | Playing::Turn(None))) {
            self.once(name, Playing::Gesture);
        }
    }

    /// The face weights to draw this frame: the mood's, or one of the figure's own expressions while it shows.
    pub fn faces(&self) -> impl Iterator<Item = (&str, f32)> {
        self.faces.iter().map(|(name, &weight)| (name.as_str(), weight))
    }

    fn play(&mut self, name: Option<&str>, length: f32, once: bool) {
        let fading = self.actions.iter().any(|action| action.weight > 0.0);
        for action in &mut self.actions {
            action.fade = Some(Fade { start: self.now, length, from: action.weight, to: 0.0 });
        }
        let Some(name) = name else { return };
        self.actions.push(Action { clip: name.to_owned(), time: 0.0, weight: if fading { 0.0 } else { 1.0 }, fade: fading.then_some(Fade { start: self.now, length, from: 0.0, to: 1.0 }), once });
    }

    /// Plays one of a family's clips once as `playing`; false without one.
    fn once(&mut self, family: &str, playing: Playing) -> bool {
        let variants = self.variants(family);
        let Some(variant) = self.pick(&variants) else { return false };
        self.play(Some(&variant), GESTURE_FADE, true);
        self.playing = playing;
        true
    }

    /// Whether `clip` is made seated: its hips start nearer the seated idle's than the standing one's.
    fn made_seated(&self, clip: &str) -> bool {
        let height = |clip: &str| self.clips.get(clip)?.height();
        let (Some(clip), Some(stand), Some(sit)) = (height(clip), height(IDLE), height(SIT_IDLE)) else { return false };
        (clip - sit).abs() < (clip - stand).abs()
    }

    /// Plays a gesture clip once, standing up first where the clip stands, then resumes the loop; false without its clip.
    pub fn gesture(&mut self, name: &str) -> bool {
        let variants = self.variants(name);
        let Some(variant) = self.pick(&variants) else { return false };
        if self.seated && !self.made_seated(&variant) {
            self.sit(false);
            if let Playing::Turn(waiting) = &mut self.playing {
                *waiting = Some(variant);
                return true;
            }
        }
        self.play(Some(&variant), GESTURE_FADE, true);
        self.playing = Playing::Gesture;
        true
    }

    pub fn update(&mut self, delta: f32) -> Option<&str> {
        self.now += f64::from(delta);
        for action in &mut self.actions {
            let duration = self.clips[&action.clip].duration;
            action.time = if action.once { (action.time + delta).min(duration) } else { (action.time + delta) % duration };
            if let Some(Fade { start, length, from, to }) = action.fade {
                let progress = ((self.now - start) as f32 / length).clamp(0.0, 1.0);
                action.weight = from + (to - from) * progress;
                if progress >= 1.0 {
                    action.fade = None;
                }
            }
        }
        self.actions.retain(|action| action.weight > 0.0 || action.fade.is_some());
        let finished = !self.looping() && self.actions.last().is_some_and(|action| action.once && action.time >= self.clips[&action.clip].duration);
        let waiting = match &mut self.playing {
            Playing::Turn(waiting) if finished => waiting.take(),
            _ => None,
        };
        let switched = waiting.is_none() && (finished || (self.looping() && self.now >= self.next_loop));
        if let Some(gesture) = waiting {
            self.play(Some(&gesture), GESTURE_FADE, true);
            self.playing = Playing::Gesture;
        } else if switched {
            self.play_loop();
        }
        let shown = self.shown.as_ref().filter(|(_, until)| self.now < *until).map(|(name, _)| name.clone());
        let targets: HashMap<String, f32> = match shown {
            Some(name) => HashMap::from([(name, 1.0)]),
            None => self.mood.as_ref().and_then(|mood| acting().moods.get(mood)).cloned().unwrap_or_default(),
        };
        let ease = 1.0 - (1.0 - FACE_EASE).powf(delta * 60.0);
        for name in targets.keys() {
            self.faces.entry(name.clone()).or_insert(0.0);
        }
        for (name, weight) in &mut self.faces {
            *weight += (targets.get(name).copied().unwrap_or(0.0) - *weight) * ease;
        }
        self.faces.retain(|name, weight| targets.contains_key(name) || *weight > 1e-3);
        if self.blink_start.is_none() && self.now >= self.next_blink {
            self.blink_start = Some(self.now);
        }
        if self.blink_start.is_some_and(|start| (self.now - start) as f32 >= BLINK) {
            self.blink_start = None;
            self.next_blink = self.now + 2.2 + f64::from(self.random.next()) * 4.2;
        }
        switched.then(|| self.loop_clip.as_deref()).flatten()
    }

    pub fn blink(&self) -> f32 {
        if self.asleep {
            return 1.0;
        }
        self.blink_start.map_or(0.0, |start| (((self.now - start) as f32 / BLINK).min(1.0) * std::f32::consts::PI).sin())
    }

    pub fn humanoid(&self, standing: &Humanoid, rest_hips: Option<Vec3>) -> Humanoid {
        let mut rotations: Bones<(Quat, f32)> = Bones::default();
        let mut hips: Option<(Vec3, f32)> = None;
        for action in self.actions.iter().filter(|action| action.weight > 0.0) {
            let sampled = self.clips[&action.clip].sample(action.time);
            for (bone, value) in sampled.rotations.iter() {
                rotations.set(
                    bone,
                    match rotations.at(bone) {
                        Some((sum, total)) => (sum.slerp(value, action.weight / (total + action.weight)), total + action.weight),
                        None => (value, action.weight),
                    },
                );
            }
            if let Some(value) = sampled.hips {
                hips = Some(match hips {
                    Some((sum, total)) => (sum.lerp(value, action.weight / (total + action.weight)), total + action.weight),
                    None => (value, action.weight),
                });
            }
        }
        let mut humanoid = *standing;
        for (bone, (value, total)) in rotations.iter() {
            let original = standing.rotations.at(bone).unwrap_or(Quat::IDENTITY);
            humanoid.rotations.set(bone, if total < 1.0 { value.slerp(original, 1.0 - total) } else { value });
        }
        humanoid.hips = match (hips, rest_hips) {
            (Some((value, total)), Some(rest)) if total < 1.0 => Some(value.lerp(rest, 1.0 - total)),
            (Some((value, _)), _) => Some(value),
            (None, _) => None,
        };
        humanoid
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walking(animator: &Animator) -> bool {
        animator.actions.iter().any(|action| action.weight > 0.0 && family(&action.clip) == WALK)
    }

    fn motion(turns: &[f32], hips: Option<&[f32]>) -> Vec<u8> {
        let times: Vec<f32> = (0..turns.len()).map(|key| key as f32).collect();
        let mut tracks = vec![serde_json::json!({ "name": "spine.quaternion", "times": times, "values": turns.iter().flat_map(|&angle| Quat::from_rotation_z(angle).to_array()).collect::<Vec<f32>>() })];
        if let Some(hips) = hips {
            tracks.push(serde_json::json!({ "name": "hips.position", "times": times, "values": hips.iter().flat_map(|&y| [0.0, y, 0.0]).collect::<Vec<f32>>() }));
        }
        serde_json::to_vec(&serde_json::json!({ "name": "test", "duration": turns.len() as f32, "hipsHeight": 100.0, "tracks": tracks })).unwrap()
    }

    fn angle(rotation: Quat) -> f32 {
        let (axis, angle) = rotation.to_axis_angle();
        angle * axis.z.signum()
    }

    #[test]
    fn a_track_interpolates_between_keys_and_holds_past_its_ends() {
        let clip = Clip::parse(&motion(&[0.0, 1.0, 0.5], None), None).unwrap();
        for (time, expected) in [(-1.0, 0.0), (0.5, 0.5), (1.5, 0.75), (2.5, 0.5)] {
            assert!((angle(clip.sample(time).rotations["spine"]) - expected).abs() < 1e-4, "at {time}");
        }
    }

    #[test]
    fn a_later_track_of_a_bone_replaces_an_earlier_one() {
        let turn = |angle: f32, keys: usize| Quat::from_rotation_z(angle).to_array().repeat(keys);
        let (first, neck, last) = (turn(0.3, 1), turn(0.1, 2), turn(0.7, 2));
        let json = serde_json::json!({ "duration": 1.0, "tracks": [
            { "name": "neck.quaternion", "times": [0.0, 1.0], "values": neck },
            { "name": "spine.quaternion", "times": [0.0], "values": first },
            { "name": "spine.quaternion", "times": [0.0, 1.0], "values": last },
        ] });
        let clip = Clip::parse(&serde_json::to_vec(&json).unwrap(), None).unwrap();
        assert!((angle(clip.sample(0.5).rotations["spine"]) - 0.7).abs() < 1e-5);
    }

    #[test]
    fn the_hips_are_scaled_to_the_figures_own_height() {
        let clip = Clip::parse(&motion(&[0.4, 0.4], Some(&[50.0, 50.0])), Some(Vec3::new(0.0, 0.9, 0.0))).unwrap();
        assert!(clip.hips.unwrap().values[0].abs_diff_eq(Vec3::new(0.0, 0.45, 0.0), 1e-6));
    }

    #[test]
    fn an_invalid_motion_is_refused() {
        assert!(Clip::parse(b"{}", None).is_err());
        let short = serde_json::json!({ "duration": 1.0, "tracks": [{ "name": "spine.quaternion", "times": [0.0], "values": [0.0, 0.0] }] });
        assert!(Clip::parse(&serde_json::to_vec(&short).unwrap(), None).err().unwrap().contains("disagrees"));
        let scale = serde_json::json!({ "duration": 1.0, "tracks": [{ "name": "spine.scale", "times": [0.0], "values": [1.0, 1.0, 1.0] }] });
        assert!(Clip::parse(&serde_json::to_vec(&scale).unwrap(), None).is_err());
    }

    #[test]
    fn a_single_clip_keeps_its_authored_pose_instead_of_the_fallback() {
        let clip = Clip::parse(&motion(&[0.3, 0.5], Some(&[50.0, 60.0])), Some(Vec3::Y)).unwrap();
        let standing = Humanoid { rotations: [(Bone::named("spine").unwrap(), Quat::from_rotation_z(1.0))].into_iter().collect(), hips: None };
        let mut animator = Animator::new(HashMap::from([("idle".to_owned(), clip)]), Vec::new(), Random(7));
        for (delta, expected) in [(0.0, 0.3), (0.5, 0.4), (0.5, 0.5)] {
            animator.update(delta);
            let posed = animator.humanoid(&standing, Some(Vec3::Y));
            assert!((angle(posed.rotations["spine"]) - expected).abs() < 1e-5);
            assert!((posed.hips.unwrap().y - (0.5 + animator.now as f32 * 0.1)).abs() < 1e-5);
        }
    }

    #[test]
    fn the_bundled_walk_has_no_leg_jump_at_the_loop_seam() {
        let bytes = include_bytes!("../motions/walk.json");
        let clip = Clip::parse(bytes, Some(Vec3::Y)).unwrap();
        let (start, end) = (clip.sample(0.0), clip.sample(clip.duration()));
        for bone in ["leftUpperLeg", "leftLowerLeg", "leftFoot", "rightUpperLeg", "rightLowerLeg", "rightFoot"] {
            assert!(start.rotations[bone].angle_between(end.rotations[bone]) < 1e-3, "{bone}");
        }
        assert!(start.hips.unwrap().abs_diff_eq(end.hips.unwrap(), 1e-5));
    }

    fn animator(names: &[&str]) -> Animator {
        let clips = names.iter().enumerate().map(|(at, name)| (name.to_string(), Clip::parse(&motion(&[at as f32 * 0.5; 20], None), None).unwrap())).collect();
        Animator::new(clips, Vec::new(), Random(7))
    }

    #[test]
    fn an_idle_change_crossfades_over_the_fade_time() {
        let mut animator = animator(&["idle", "idle-2"]);
        let standing = Humanoid::default();
        let first = animator.loop_clip.clone().unwrap();
        let first_angle = angle(animator.humanoid(&standing, None).rotations["spine"]);
        let switch = animator.next_loop;
        assert!((7.0..=14.0).contains(&switch), "the next idle comes 7 to 14 s later: {switch}");
        while animator.now < switch {
            animator.update(0.05);
        }
        let second = animator.loop_clip.clone().unwrap();
        assert_ne!(first, second, "the next idle differs from the last");
        animator.update(IDLE_FADE / 2.0);
        let middle = angle(animator.humanoid(&standing, None).rotations["spine"]);
        let second_angle = if first_angle == 0.0 { 0.5 } else { 0.0 };
        assert!((middle - (first_angle + second_angle) / 2.0).abs() < 0.05, "half way through the fade the pose is half way: {middle}");
        animator.update(IDLE_FADE);
        assert!((angle(animator.humanoid(&standing, None).rotations["spine"]) - second_angle).abs() < 1e-4);
        assert_eq!(animator.actions.len(), 1, "a faded-out idle is dropped");
    }

    #[test]
    fn a_bone_only_the_outgoing_idle_moves_returns_to_standing_during_the_fade() {
        let neck = |angle: f32| {
            let values = Quat::from_rotation_x(angle).to_array().repeat(2);
            serde_json::json!({ "name": "neck.quaternion", "times": [0.0, 1.0], "values": values })
        };
        let hips = serde_json::json!({ "name": "hips.position", "times": [0.0, 1.0], "values": [0.0, 120.0, 0.0, 0.0, 120.0, 0.0] });
        let first = serde_json::json!({ "name": "a", "duration": 1.0, "hipsHeight": 100.0, "tracks": [neck(0.6), hips] });
        let second = serde_json::json!({ "name": "b", "duration": 1.0, "tracks": [{ "name": "spine.quaternion", "times": [0.0], "values": [0.0, 0.0, 0.0, 1.0] }] });
        let rest = Some(Vec3::new(0.0, 1.0, 0.0));
        let clips = [("idle", first), ("idle-2", second)].map(|(name, json)| (name.to_owned(), Clip::parse(&serde_json::to_vec(&json).unwrap(), rest).unwrap()));
        let mut animator = Animator::new(HashMap::new(), Vec::new(), Random(3));
        animator.clips = clips.into_iter().collect();
        animator.play(Some("idle"), IDLE_FADE, false);
        animator.play(Some("idle-2"), IDLE_FADE, false);
        animator.update(IDLE_FADE / 2.0);
        let standing = Humanoid { rotations: [(Bone::named("neck").unwrap(), Quat::from_rotation_x(0.2))].into_iter().collect(), hips: None };
        let mixed = animator.humanoid(&standing, rest);
        assert!((mixed.rotations["neck"].to_axis_angle().1 - 0.4).abs() < 1e-4, "half way, the neck is half way back to standing");
        assert!(mixed.hips.unwrap().abs_diff_eq(Vec3::new(0.0, 1.1, 0.0), 1e-5), "and the hips half way back to rest");
    }

    #[test]
    fn a_lone_idle_loops_without_switching() {
        let mut animator = animator(&["idle", "wave"]);
        assert_eq!(animator.loop_clip.as_deref(), Some("idle"));
        assert_eq!(animator.next_loop, f64::INFINITY);
        for _ in 0..1000 {
            animator.update(0.05);
        }
        assert_eq!(animator.actions.len(), 1);
        assert!(animator.actions[0].time < 20.0, "the clip time wraps");
    }

    #[test]
    fn it_walks_exactly_while_asked_then_stands() {
        let clip = Clip::parse(include_bytes!("../motions/walk.json"), Some(Vec3::Y)).unwrap();
        let mut animator = animator(&["idle", "wave"]);
        animator.clips.insert(WALK.to_owned(), clip);
        for _ in 0..1000 { animator.update(0.05); assert!(!walking(&animator), "standing unless asked"); }
        animator.walk(true);
        animator.update(IDLE_FADE);
        for _ in 0..1000 { animator.update(0.05); assert!(walking(&animator), "the stride loops while asked"); }
        animator.walk(false);
        animator.update(IDLE_FADE + 0.01);
        for _ in 0..1000 { animator.update(0.05); assert!(!walking(&animator)); }
    }

    #[test]
    fn gestures_interrupt_a_walk_which_resumes_after() {
        let mut animator = animator(&["idle", "walk", "wave"]);
        animator.walk(true);
        animator.update(IDLE_FADE);
        assert!(walking(&animator));
        animator.gesture("wave");
        animator.update(GESTURE_FADE);
        assert!(!walking(&animator));
        animator.update(20.0);
        animator.update(IDLE_FADE);
        assert!(walking(&animator));
        animator.walk(false);
        animator.update(IDLE_FADE + 0.01);
        assert!(!walking(&animator));
        assert_eq!(animator.loop_clip.as_deref(), Some("idle"));
    }

    #[test]
    fn a_gesture_plays_once_over_the_idle_then_an_idle_returns() {
        let mut animator = animator(&["idle", "idle-2", "wave"]);
        assert!(!animator.gesture("bow"), "a gesture without its clip is refused");
        animator.next_loop = 1.0;
        assert!(animator.gesture("wave"));
        let standing = Humanoid::default();
        animator.update(GESTURE_FADE);
        assert!((angle(animator.humanoid(&standing, None).rotations["spine"]) - 1.0).abs() < 1e-4, "the gesture takes over within its fade");
        while animator.now < 19.0 {
            assert_eq!(animator.update(0.05), None, "no idle change while it plays");
        }
        let returned = animator.update(1.5);
        assert!(returned.is_some_and(|idle| idle.starts_with("idle")), "the clip ends and an idle follows: {returned:?}");
        animator.update(IDLE_FADE);
        assert_ne!(angle(animator.humanoid(&standing, None).rotations["spine"]), 1.0);
        assert!(animator.actions.iter().all(|action| action.clip != "wave"));
    }

    #[test]
    fn blinks_close_and_open_within_their_time_and_recur() {
        let mut animator = animator(&["idle"]);
        let mut closed = Vec::new();
        for step in 0..2000 {
            animator.update(0.01);
            if animator.blink() > 0.99 {
                closed.push(step as f32 * 0.01);
            }
        }
        assert!(closed[0] > 1.2 && closed[0] < 1.2 + BLINK, "the first blink comes after 1.2 s: {}", closed[0]);
        let gaps: Vec<f32> = closed.windows(2).map(|pair| pair[1] - pair[0]).filter(|gap| *gap > 0.5).collect();
        assert!(!gaps.is_empty() && gaps.iter().all(|gap| (2.2..=6.6).contains(gap)), "blinks recur 2.2 to 6.4 s apart: {gaps:?}");
    }

    #[test]
    fn a_numbered_clip_is_another_of_its_family() {
        assert_eq!(family("wave-2"), "wave");
        assert_eq!(family("idle-13"), "idle");
        assert_eq!(family("thumbs-up"), "thumbs-up");
        assert_eq!(family("look-around"), "look-around");
        assert_eq!(family("sit-idle-2"), "sit-idle");
    }

    #[test]
    fn every_idle_and_gesture_variant_takes_its_turn() {
        let mut animator = animator(&["idle", "idle-2", "idle-14", "wave", "wave-3"]);
        let mut idles = std::collections::HashSet::new();
        let mut waves = std::collections::HashSet::new();
        for _ in 0..60 {
            animator.play_loop();
            idles.insert(animator.loop_clip.clone().unwrap());
            assert!(animator.gesture("wave"));
            waves.insert(animator.actions.last().unwrap().clip.clone());
        }
        assert_eq!(idles.len(), 3, "{idles:?}");
        assert_eq!(waves, ["wave", "wave-3"].map(String::from).into());
        assert!(!animator.gesture("nod"), "a gesture without a clip of its family is refused");
    }

    fn turning(turns: &[f32], height: f32) -> Clip {
        Clip::parse(&motion(turns, Some(&vec![height; turns.len()])), Some(Vec3::Y)).unwrap()
    }

    fn sitter() -> Animator {
        let clips = [
            ("idle", turning(&[0.0, 0.3, 0.6, 0.9], 100.0)),
            ("sit-idle", turning(&[1.0, 1.2, 1.4, 1.6], 50.0)),
            ("sit", turning(&[0.0, 1.2, 1.2], 100.0)),
            ("stand", turning(&[1.0, 0.6, 0.6], 50.0)),
            ("wave", turning(&[0.3; 2], 95.0)),
            ("nod", turning(&[1.1; 2], 55.0)),
            ("sad", turning(&[0.2; 2], 100.0)),
        ];
        Animator::new(clips.map(|(name, clip)| (name.to_owned(), clip)).into(), Vec::new(), Random(7))
    }

    fn newest(animator: &Animator) -> &str {
        &animator.actions.last().unwrap().clip
    }

    fn run(animator: &mut Animator, seconds: f32) {
        for _ in 0..(seconds * 100.0).round() as usize + 2 {
            animator.update(0.01);
        }
    }

    #[test]
    fn a_change_of_posture_enters_its_idle_where_it_is_nearest_and_fades_longer_the_further_that_is() {
        let mut animator = sitter();
        animator.sit(true);
        assert_eq!((newest(&animator), animator.looping()), ("sit", false));
        run(&mut animator, 3.0);
        assert_eq!((newest(&animator), animator.looping()), ("sit-idle", true));
        let entered = animator.actions.last().unwrap();
        assert!((entered.time - 1.0).abs() < 0.03, "entered at {}", entered.time);
        assert!((entered.fade.as_ref().unwrap().length - 1.5).abs() < 0.05);
        let far = turning(&[0.0; 2], 50.0).handover(&turning(&[0.1; 2], 50.0));
        assert!((far.1 - 1.9).abs() < 1e-3, "{far:?}");
        assert_eq!(turning(&[0.0; 2], 50.0).handover(&turning(&[2.0; 2], 50.0)).1, 2.5);
        animator.sit(true);
        assert_eq!(newest(&animator), "sit-idle", "a posture held already plays nothing");
        run(&mut animator, 3.0);
        animator.sit(false);
        run(&mut animator, 3.0);
        assert_eq!(newest(&animator), "idle");
        assert!((animator.actions.last().unwrap().time - 2.0).abs() < 0.03);
    }

    #[test]
    fn a_seated_figure_stands_for_a_standing_gesture_and_stays_seated_for_a_seated_one() {
        let mut animator = sitter();
        animator.sit(true);
        run(&mut animator, 4.0);
        assert!(animator.gesture("nod"));
        assert_eq!((newest(&animator), animator.seated()), ("nod", true));
        run(&mut animator, 2.0);
        assert_eq!(newest(&animator), "sit-idle");
        assert!(animator.gesture("wave"));
        assert_eq!((newest(&animator), animator.seated()), ("stand", false));
        run(&mut animator, 3.0);
        assert_eq!(newest(&animator), "wave", "it waits until the figure stands");
        run(&mut animator, 2.0);
        assert_eq!(newest(&animator), "idle");
    }

    #[test]
    fn a_posture_asked_for_lets_go_of_a_gesture_that_waits() {
        for (seated, idle) in [(true, SIT_IDLE), (false, IDLE)] {
            let mut animator = sitter();
            animator.sit(true);
            run(&mut animator, 4.0);
            animator.gesture("wave");
            run(&mut animator, 0.2);
            animator.sit(seated);
            for _ in 0..800 {
                animator.update(0.01);
                assert_ne!(newest(&animator), "wave");
            }
            assert_eq!(newest(&animator), idle);
        }
    }

    #[test]
    fn a_seated_figure_shows_a_mood_by_its_face_alone() {
        let mut animator = sitter();
        animator.sit(true);
        run(&mut animator, 4.0);
        animator.mood(Some("sad"));
        assert_eq!(newest(&animator), "sit-idle");
        run(&mut animator, 1.0);
        assert!(animator.faces().any(|(name, weight)| name == "sad" && weight > 0.7));
        animator.mood(None);
        run(&mut animator, 2.0);
        assert_eq!(animator.faces().count(), 0);
    }

    #[test]
    fn clips_learned_while_seated_begin_with_sitting_down_at_full_weight() {
        let mut animator = Animator::new(HashMap::new(), Vec::new(), Random(7));
        animator.sit(true);
        animator.learn(sitter().clips, Random(7));
        assert_eq!(animator.weights().collect::<Vec<_>>(), [("sit", 1.0)]);
    }

    #[test]
    fn whatever_interrupts_whatever_the_clips_weigh_one_together() {
        let mut animator = sitter();
        for cue in 0..60 {
            match cue % 5 {
                0 => animator.sit(cue % 2 == 0),
                1 | 2 => assert!(animator.gesture("wave")),
                3 => assert!(animator.gesture("nod")),
                _ => animator.mood(Some(if cue % 2 == 0 { "sad" } else { "pleased" })),
            }
            for _ in 0..cue {
                animator.update(0.03);
                let whole: f32 = animator.weights().map(|(_, weight)| weight).sum();
                assert!((whole - 1.0).abs() < 1e-3, "{whole} after cue {cue}: {:?}", animator.weights().collect::<Vec<_>>());
            }
        }
    }

    #[test]
    fn a_mood_as_a_figure_stands_up_plays_its_body_clip_unless_a_gesture_waits() {
        for (waiting, played) in [(false, "sad"), (true, "stand")] {
            let mut animator = sitter();
            animator.sit(true);
            run(&mut animator, 4.0);
            animator.sit(false);
            assert!(!waiting || { animator.sit(true); animator.gesture("wave") });
            animator.mood(Some("sad"));
            assert_eq!(newest(&animator), played);
        }
    }

    #[test]
    fn a_figure_shown_for_a_month_still_fades_and_blinks() {
        let mut animator = sitter();
        animator.now = 30.0 * 86400.0;
        animator.next_blink = animator.now;
        assert!(animator.gesture("wave"));
        let mut shut = 0.0f32;
        for _ in 0..12 {
            animator.update(1.0 / 60.0);
            shut = shut.max(animator.blink());
        }
        assert_eq!(animator.weights().collect::<Vec<_>>(), [("wave", 1.0)]);
        assert!(shut > 0.9);
    }

    #[test]
    fn a_figure_asleep_holds_its_eyes_shut() {
        let mut animator = sitter();
        animator.sleep(true);
        for _ in 0..500 {
            animator.update(0.01);
            assert_eq!(animator.blink(), 1.0);
        }
        animator.sleep(false);
        assert!((0..200).any(|_| { animator.update(0.01); animator.blink() == 0.0 }));
    }

    #[test]
    fn a_mood_eases_its_face_in_and_plays_its_body_clip_once() {
        let mut animator = animator(&["idle", "sad"]);
        animator.mood(Some("sad"));
        assert_eq!(animator.actions.last().unwrap().clip, "sad");
        for _ in 0..120 {
            animator.update(1.0 / 60.0);
        }
        let faces: HashMap<&str, f32> = animator.faces().collect();
        assert!((faces["sad"] - acting().moods["sad"]["sad"]).abs() < 0.01, "{faces:?}");
        let playing = animator.actions.len();
        animator.mood(Some("sad"));
        assert_eq!(animator.actions.len(), playing, "the same mood again replays nothing");
        animator.mood(Some("neutral"));
        for _ in 0..240 {
            animator.update(1.0 / 60.0);
        }
        assert_eq!(animator.faces().count(), 0, "neutral clears the face");
    }

    #[test]
    fn an_idle_change_sometimes_shows_one_of_the_figures_own_expressions_over_the_mood() {
        let clips = ["idle", "idle-2"].iter().map(|name| (name.to_string(), Clip::parse(&motion(&[0.0; 4], None), None).unwrap())).collect();
        let mut animator = Animator::new(clips, vec!["smug".into()], Random(11));
        animator.mood(Some("pleased"));
        let mut shown = 0;
        for _ in 0..200 {
            animator.shown = None;
            animator.play_loop();
            for _ in 0..60 {
                animator.update(1.0 / 60.0);
            }
            let faces: HashMap<&str, f32> = animator.faces().collect();
            if faces.get("smug").is_some_and(|weight| *weight > 0.9) {
                shown += 1;
                assert!(faces.get("happy").map_or(true, |weight| *weight < 0.1), "the own expression replaces the mood's face: {faces:?}");
            }
        }
        let expected = acting().own.chance * 200.0;
        assert!((shown as f32 - expected).abs() < 30.0, "shown {shown} of 200 idle changes, expected about {expected}");
    }
}
