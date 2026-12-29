//! The figure drawn into its window in SteamVR, frame by frame, and what each frame costs.

use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::audio::Mouth;
use crate::audio_link::Listener;
use crate::openvr::{Handoff, Overlay, Place, Runtime, SceneFrame};
use crate::placement::{self, facing, Pose};
use crate::point::Pointing;
use crate::relay::{Relay, Token};
use crate::render::{eye_projection, Renderer, PAGE_HEIGHT};
use crate::vulkan::Gpu;
use crate::wardrobe::Wardrobe;
use crate::{grown_window, lit, load, posed_corners, Puppet, FLOOR, HEIGHT, QUAD};

/// How long each report covers.
const REPORT: Duration = Duration::from_secs(5);

/// What a frame's work goes to, in order: input, posing and springs, bounding the window, waiting for the previous frame's
/// drawing to be done with the GPU's buffers, writing them, and handing the previous frame's image to SteamVR and submitting
/// this one's.
const PHASES: [&str; 5] = ["animate", "window", "wait", "write", "present"];

#[derive(Default)]
pub struct Meter {
    window: Option<Instant>,
    interval: Vec<Duration>,
    work: Vec<Duration>,
    phases: [Vec<Duration>; PHASES.len()],
    gpu: Vec<Duration>,
    density: Vec<f32>,
    texels: Option<u32>,
    resized: usize,
}

fn summary(samples: &mut [Duration]) -> String {
    samples.sort();
    let mean = samples.iter().sum::<Duration>().as_secs_f64() * 1e3 / samples.len() as f64;
    let p95 = samples[(samples.len() * 95 / 100).min(samples.len() - 1)].as_secs_f64() * 1e3;
    let worst = samples[samples.len() - 1].as_secs_f64() * 1e3;
    format!("mean {mean:.1} p95 {p95:.1} worst {worst:.1} ms")
}

impl Meter {
    /// `marks` are when each phase ended, from `started`.
    fn frame(&mut self, interval: Duration, started: Instant, marks: [Instant; PHASES.len()], renderer: &Renderer, texels: u32) {
        self.gpu.extend(renderer.drawing);
        self.density.push(renderer.density.scale());
        self.resized += usize::from(self.texels.replace(texels).is_some_and(|last| last != texels));
        let now = Instant::now();
        let window = *self.window.get_or_insert(now);
        self.interval.push(interval);
        self.work.push(now - started);
        for (phase, (from, to)) in self.phases.iter_mut().zip(std::iter::once(started).chain(marks).zip(marks)) {
            phase.push(to - from);
        }
        let elapsed = now - window;
        if elapsed >= REPORT {
            let rate = self.interval.len() as f64 / elapsed.as_secs_f64();
            let phases: Vec<String> = PHASES.iter().zip(&mut self.phases).map(|(name, samples)| format!("{name} {}", summary(samples))).collect();
            let gpu = if self.gpu.is_empty() { "untimed".to_owned() } else { summary(&mut self.gpu) };
            let density = self.density.iter().fold(f32::INFINITY, |least, &scale| least.min(scale));
            tracing::info!("overlay {rate:.1} fps; frame interval {}; work {}; {}; gpu {gpu}; least density {density:.2}; texels changed on {} frames", summary(&mut self.interval), summary(&mut self.work), phases.join("; "), self.resized);
            *self = Meter { window: Some(now), texels: self.texels, ..Meter::default() };
        }
    }
}

/// How the scene application under the overlay runs, as SteamVR's compositor counts its frames, whether the overlay shows
/// anything or not: what the overlay costs is the difference.
#[derive(Default)]
struct SceneMeter {
    window: Option<Instant>,
    read: Option<Instant>,
    last: Option<u32>,
    /// The scene's process and key.
    scene: Option<(u32, String)>,
    frames: Vec<SceneFrame>,
    shown: usize,
    polls: usize,
}

impl SceneMeter {
    /// SteamVR keeps a second or so of timings, so they are read more often than that.
    const READ: Duration = Duration::from_millis(500);

    fn step(&mut self, runtime: &Runtime, now: Instant, shown: bool) {
        self.polls += 1;
        self.shown += usize::from(shown);
        if self.read.is_some_and(|read| now - read < SceneMeter::READ) {
            return;
        }
        self.read = Some(now);
        // Read before the scene, so frames of one that starts between the two are not taken for the last one's.
        let frames = runtime.scene_frames();
        if let Some(line) = self.take(runtime.scene(), frames, now) {
            tracing::info!("{line}");
        }
    }

    /// Keeps those of `frames`, oldest first, not read before, if `scene` is still the one they were last read under: the timings do not say whose they are. The report of a window that ends, by its time or by another scene.
    fn take(&mut self, scene: Option<(u32, String)>, frames: Vec<SceneFrame>, now: Instant) -> Option<String> {
        let changed = scene != self.scene;
        let last = self.last;
        self.last = frames.last().map(|frame| frame.index).or(last);
        if !changed {
            self.frames.extend(frames.into_iter().filter(|frame| Some(frame.index) > last));
        }
        if !changed && now - *self.window.get_or_insert(now) < REPORT {
            return None;
        }
        let line = self.report();
        *self = SceneMeter { window: Some(now), read: self.read, last: self.last, scene, ..SceneMeter::default() };
        line
    }

    fn report(&self) -> Option<String> {
        let (process, key) = self.scene.as_ref()?;
        // A long stall of the overlay loses timings.
        let mut intervals: Vec<Duration> = self.frames.windows(2).filter(|pair| pair[1].index == pair[0].index + 1).map(|pair| Duration::from_secs_f64((pair[1].at - pair[0].at).max(0.0))).collect();
        let seconds = intervals.iter().sum::<Duration>().as_secs_f64();
        if seconds == 0.0 {
            return None;
        }
        let rate = intervals.len() as f64 / seconds;
        let sum = |of: fn(&SceneFrame) -> u32| self.frames.iter().map(of).sum::<u32>();
        let (dropped, late) = (sum(|frame| frame.dropped), sum(|frame| frame.late));
        let times = |of: fn(&SceneFrame) -> Duration| summary(&mut self.frames.iter().map(of).collect::<Vec<_>>());
        Some(format!("scene {key} ({process}) {rate:.1} fps under the overlay, shown {:.0}% of the time; frame interval {}; dropped {dropped}; late {late}; scene gpu {}; compositor gpu {}; total gpu {}", 100.0 * self.shown as f64 / self.polls as f64, summary(&mut intervals), times(|frame| frame.scene_gpu), times(|frame| frame.compositor_gpu), times(|frame| frame.total_gpu)))
    }
}

/// Where the figure stands this frame and who sees it.
pub struct Stand {
    pub started: Instant,
    pub interval: Duration,
    pub head: Pose,
    pub pose: Pose,
    /// Times hand size.
    pub size: f32,
    /// The controller it rides, by its device and pose, until it is set down.
    pub carried: Option<(u32, Pose)>,
}

/// A frame as it was drawn, for the log.
pub struct Drawn {
    pub quad: Pose,
    pub width: f32,
    pub depths: [f32; 2],
    texels: u32,
    shown: u32,
    target: [u32; 2],
    density: f32,
}

impl std::fmt::Display for Drawn {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let Drawn { width, depths, texels, shown, target, density, .. } = self;
        write!(f, "a {width:.2} m quad seen from {:.2} m, {texels} texels per eye of a {}x{} target where the display shows {shown}, the budget drawing {density:.2} of that", depths[0].min(depths[1]), target[0], target[1])
    }
}

pub struct Stage<'a> {
    runtime: &'a Runtime,
    pub overlay: Handoff<Overlay<'a>>,
    pub renderer: Renderer,
    pub eyes: [Pose; 2],
    /// The tangent of the widest either eye sees off the head's axis.
    view: f32,
    window: placement::Window,
    /// How long after its poses are read a frame's image is ready.
    pub ready: Duration,
    pub meter: Meter,
    scene: SceneMeter,
    drew: bool,
}

impl<'a> Stage<'a> {
    pub fn new(gpu: &'a Rc<Gpu>, key: &str, name: &str) -> Result<Stage<'a>, String> {
        let runtime = gpu.vr.as_ref().expect("the stage's device was made for SteamVR");
        let renderer = Renderer::for_growing_window(gpu.clone(), QUAD, HEIGHT / PAGE_HEIGHT)?;
        let (eyes, view) = runtime.eyes();
        let stage = Stage { runtime, overlay: runtime.handoff(key, name, QUAD)?, renderer, eyes, view, window: Default::default(), ready: Duration::ZERO, meter: Default::default(), scene: Default::default(), drew: false };
        stage.tell();
        Ok(stage)
    }

    /// Reads where the eyes are against the head, which an IPD change moves.
    pub fn look(&mut self) {
        (self.eyes, self.view) = self.runtime.eyes();
        self.tell();
    }

    fn tell(&self) {
        tracing::info!("the eyes are {:.1} mm apart, seeing {:.0}° off the head's axis at the widest", 1e3 * (self.eyes[1].t[0] - self.eyes[0].t[0]), self.view.atan().to_degrees());
    }

    /// Meters the scene under the overlay, called on every turn of the loop, whether it draws or not.
    pub fn watch(&mut self) {
        self.scene.step(self.runtime, Instant::now(), std::mem::take(&mut self.drew));
    }

    /// Draws `puppet` as `posed` in the window its size calls for, and shows it.
    pub fn draw(&mut self, puppet: &mut Puppet, listener: Option<&Listener>, stand: Stand, posed: &[glam::Mat4], body: glam::Mat4) -> Result<Drawn, String> {
        let animated = Instant::now();
        let Stand { started, interval, head, pose, size, carried } = stand;
        let figure = facing(pose.apply([0.0, -FLOOR * size, 0.0]), head.t);
        let eyes = self.eyes.map(|eye: Pose| head.then(&eye).t);
        let (skinned, hidden) = (&mut puppet.mover.skinned, &puppet.drawn.scene.hidden);
        let (quad, half) = match carried {
            _ if size <= 1.0 => (figure, QUAD / 2.0),
            None => self.window.fit(&posed_corners(skinned, hidden, posed, body, &head), &head, &eyes, self.view),
            Some(_) => grown_window(skinned, hidden, posed, body, &head, &eyes, self.view),
        };
        let bounded = Instant::now();
        puppet.drawn.settled();
        let settled = Instant::now();
        let local = quad.inverse();
        let (skin, to_window) = lit(&quad, &figure, body);
        puppet.draw(posed, skin);
        if let Some(listener) = listener {
            listener.step(interval.as_secs_f32().min(crate::mover::MAX_STEP));
            if let Some(texture) = listener.take() {
                puppet.drawn.hear(&texture);
            }
        }
        let written = Instant::now();
        let place = match carried {
            None => Place::World(quad),
            Some((device, controller)) => Place::On(device, controller.inverse().then(&quad)),
        };
        let renderer = &mut self.renderer;
        renderer.outline_scale = HEIGHT * size / PAGE_HEIGHT;
        renderer.density.budget = self.runtime.drawing_budget();
        let seen = eyes.map(|eye| local.apply(eye));
        let depths = seen.map(|eye| eye[2]);
        let shown = renderer.texels(2.0 * half, depths[0].min(depths[1]));
        let texels = renderer.density.settle(shown as f32);
        let target = renderer.target_for(texels);
        let part = texels as f32 / target[0] as f32;
        renderer.bake(&mut puppet.drawn);
        self.overlay.present(|| renderer.render(&puppet.drawn, seen.map(|eye| eye_projection(eye.into(), half, half)), to_window, texels), &place, 2.0 * half, part)?;
        // The image given in this frame is the last frame's.
        self.ready = interval + (written - started);
        self.meter.frame(interval, started, [animated, bounded, settled, written, Instant::now()], renderer, texels);
        self.drew = true;
        Ok(Drawn { quad, width: 2.0 * half, depths, texels, shown, target, density: renderer.density.scale() })
    }
}

/// How far above the floor the viewer's eyes are.
const EYE_HEIGHT: f32 = 1.6;
/// How far ahead of the viewer the figure stands, at hand size and at full size.
const AHEAD: [f32; 2] = [0.5, 1.5];
/// How long each figure is drawn once it is shown: a report with its arrival, then one without.
const EACH: Duration = Duration::from_secs(12);

/// `voice-vr stage <catalog id>...`: wears the figures in turn twice over, as the board's library picks them, at hand size and then full size on the floor ahead of a viewer that stays put. The meters report on it; what a swap holds up is the worst frame interval of the report it falls in.
pub fn run(token: &Token, state: &Path, args: &[String]) -> Result<(), String> {
    let first = args.first().ok_or("usage: voice-vr stage <catalog id>...")?;
    let cache = state.join("assets");
    let gpu = Rc::new(Gpu::new(Some(Runtime::init()?))?);
    let runtime = gpu.vr.as_ref().expect("the stage's device was made for SteamVR");
    let mut stage = Stage::new(&gpu, "voice.stage", "Stage")?;
    let mut puppet = load(&mut Relay::connect(token, &cache)?, first, &stage.renderer, &Default::default())?;
    let mut wardrobe = Wardrobe::new(stage.renderer.tailor.clone());
    let mut last = Instant::now();
    let upright = |t| Pose { r: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]], t };
    let head = upright([0.0, EYE_HEIGHT, 0.0]);
    for grown in [false, true] {
        let scale = if grown { "full size" } else { "hand size" };
        for id in args.iter().chain(args) {
            stage.meter = Meter::default();
            let (token, cache) = (token.clone(), cache.clone());
            wardrobe.pick(0, id, move || Relay::connect(&token, &cache));
            let (mut until, mut drawn) = (None, None);
            while until.is_none_or(|until| Instant::now() < until) {
                if let Some((_, arrived)) = wardrobe.arrived() {
                    wardrobe.take_off(std::mem::replace(&mut puppet, arrived?));
                    until = Some(Instant::now() + EACH);
                }
                stage.watch();
                let started = Instant::now();
                let interval = started - std::mem::replace(&mut last, started);
                let (size, pose) = if grown { (puppet.full, upright([0.0, 0.0, -AHEAD[1]])) } else { (1.0, upright([0.0, EYE_HEIGHT - 0.1, -AHEAD[0]])) };
                let (posed, body, _) = puppet.step(interval.as_secs_f32(), |_| pose, size, head.t, &[], Mouth::default(), &mut Pointing::default(), started, |_| None);
                drawn = Some(stage.draw(&mut puppet, None, Stand { started, interval, head, pose, size, carried: None }, &posed, body)?);
                runtime.wait_frames(started);
            }
            let drawn = drawn.expect("a figure is drawn until its time is out");
            tracing::info!("stage: {id} at {scale}, {} vertices: {drawn}", puppet.mover.skinned.vertices.len());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames `from` to `to` of a scene that draws 50 a second, one in ten dropped.
    fn frames(from: u32, to: u32) -> Vec<SceneFrame> {
        let ms = Duration::from_millis;
        (from..to).map(|index| SceneFrame { index, at: index as f64 / 50.0, dropped: u32::from(index % 10 == 0), late: 0, scene_gpu: ms(4), compositor_gpu: ms(1), total_gpu: ms(5) }).collect()
    }

    #[test]
    fn a_scene_frame_read_twice_counts_once_under_its_scene_alone() {
        let scene = |process: u32| Some((process, format!("app.{process}")));
        let start = Instant::now();
        let mut meter = SceneMeter::default();
        assert!(meter.take(scene(1), frames(50, 100), start).is_none(), "some may be the scene's before it");
        (meter.polls, meter.shown) = (4, 1);
        for read in [frames(80, 150), Vec::new(), frames(120, 201)] {
            assert!(meter.take(scene(1), read, start).is_none());
        }
        let line = meter.take(scene(1), frames(300, 310), start + REPORT).unwrap();
        assert!(line.starts_with("scene app.1 (1) 50.0 fps under the overlay, shown 25% of the time; frame interval mean 20.0 p95 20.0 worst 20.0 ms; dropped 12; late 0; scene gpu mean 4.0"), "{line}");
        assert!(meter.take(scene(1), frames(310, 320), start + REPORT).is_none());
        let line = meter.take(scene(2), frames(320, 330), start + REPORT).unwrap();
        assert!(line.starts_with("scene app.1 (1) 50.0 fps") && line.contains("dropped 1;"), "the window of a scene that ends is its own: {line}");
        assert!(meter.take(None, frames(330, 340), start + REPORT).is_none(), "nothing of the second was read twice under it");
        assert!(meter.take(None, frames(340, 350), start + 2 * REPORT).is_none(), "no scene runs");
    }
}
