//! How a controller touches the figures, measured off any headset: the shape its render model gives it, and how steadily its touches hold.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use glam::{Mat4, Quat, Vec3};

use crate::motion::{Animator, Random};
use crate::mover::{Mover, SETTLE};
use crate::placement::{on_controller, Hand, HandPose, Pose, TIP};
use crate::vrm::hands::{shape, Ball, Contact, Contacts};
use crate::vrm::Model;

/// The headset's frame.
const FRAME: f32 = 1.0 / 72.0;
/// How often each kind of stroke is made on a figure, and for how many seconds.
const REPEATS: usize = 8;
const SECONDS: f32 = 4.0;
/// A touch let go, or taken up again, sooner than this flickers.
const FLICKER: f32 = 0.05;

/// How a hand strokes: how far it wanders, metres, at which frequencies, how far the other hand carries the figure meanwhile, and how far the hand shakes.
struct Stroke {
    wander: f32,
    hertz: [f32; 2],
    carry: f32,
    shake: f32,
}

/// Strokes whose touches flickered about as often as those of recorded sessions, half of them on one bone, while a touch ended a millimetre off it.
const KINDS: [Stroke; 4] = [
    Stroke { wander: 0.03, hertz: [0.2, 1.5], carry: 0.004, shake: 0.003 },
    Stroke { wander: 0.03, hertz: [0.2, 1.0], carry: 0.002, shake: 0.003 },
    Stroke { wander: 0.02, hertz: [0.2, 1.0], carry: 0.002, shake: 0.003 },
    Stroke { wander: 0.03, hertz: [0.3, 2.0], carry: 0.004, shake: 0.001 },
];
const SHAKING: [f32; 2] = [6.0, 12.0];

/// A smooth wander of about unit size: on each axis four sines of drawn frequency, phase and weight.
struct Wander([[[f32; 3]; 4]; 3]);

impl Wander {
    fn new(random: &mut Random, [low, high]: [f32; 2]) -> Wander {
        Wander(std::array::from_fn(|_| std::array::from_fn(|_| [low * (high / low).powf(random.next()), random.next(), 0.25 + random.next() / 2.0])))
    }

    fn at(&self, seconds: f32) -> Vec3 {
        Vec3::from_array(self.0.map(|sines| sines.iter().map(|&[hertz, phase, weight]| weight * ((hertz * seconds + phase) * std::f32::consts::TAU).sin()).sum()))
    }
}

/// What strokes told: touches, those let go within `FLICKER`, those within `FLICKER` of the last let go, and the frames they took.
#[derive(Default, Clone, Copy)]
struct Told {
    touches: usize,
    brief: usize,
    again: usize,
    frames: usize,
    stepping: Duration,
}

impl std::ops::AddAssign for Told {
    fn add_assign(&mut self, other: Told) {
        self.touches += other.touches;
        self.brief += other.brief;
        self.again += other.again;
        self.frames += other.frames;
        self.stepping += other.stepping;
    }
}

impl std::fmt::Display for Told {
    fn fmt(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
        let share = |count: usize| 100.0 * count as f32 / self.touches.max(1) as f32;
        write!(out, "{} touches, {:.1}% let go and {:.1}% taken up again within {:.0} ms; {:.3} ms a step", self.touches, share(self.brief), share(self.again), FLICKER * 1e3, self.stepping.as_secs_f64() * 1e3 / self.frames.max(1) as f64)
    }
}

/// Strokes the ends of the PhysBones of a figure standing on the left controller with the right one, each of `balls`, and its fingertip.
fn stroke(mover: &mut Mover, balls: &[Ball], stroke: &Stroke) -> Told {
    let mut animator = Animator::new(HashMap::new(), mover.model.own_expressions(), Random::from_seed(1.0));
    let mut hidden = mover.model.hidden_at_rest();
    let mut random = Random::from_seed(1.0);
    let upright = |at: Vec3| Pose::from_axes([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], at.into());
    let under = on_controller(&upright(Vec3::ZERO)).inverse();
    let mut step = |mover: &mut Mover, carried: Vec3, right: Option<HandPose>| {
        animator.update(FRAME);
        let acting = mover.acting(&animator, [], 0.0, 0);
        let left = HandPose { hand: Hand::Left, pose: upright(carried).then(&under) };
        let hands: Vec<HandPose> = std::iter::once(left).chain(right).collect();
        mover.step(FRAME, &acting, |_| Mat4::from_translation(carried), Vec3::new(0.0, 0.3, 0.5), &crate::touching(&hands, TIP, |_| balls), |_, _, _| None, &mut hidden)
    };
    let mut told = Told::default();
    for _ in 0..REPEATS {
        for _ in 1..SETTLE {
            step(mover, Vec3::ZERO, None);
        }
        let (worlds, body) = step(mover, Vec3::ZERO, None);
        let tips = &mover.core.tips;
        let Some(tip) = tips.get((random.next() * tips.len() as f32) as usize) else { return told };
        let target = body.transform_point3(worlds[tip.node].transform_point3(tip.at));
        let out = Vec3::new(target.x, 0.0, target.z).normalize_or(Vec3::Z);
        let [hand, carry, turn, shake] = [stroke.hertz, stroke.hertz, stroke.hertz, SHAKING].map(|hertz| Wander::new(&mut random, hertz));
        let mut contacts = Contacts::default();
        let mut since: HashMap<&str, [f32; 2]> = HashMap::new();
        for frame in 0..(SECONDS / FRAME) as usize {
            let seconds = frame as f32 * FRAME;
            let at = target + out * 0.02 + hand.at(seconds) * stroke.wander + shake.at(seconds) * stroke.shake;
            let facing = Quat::from_scaled_axis(turn.at(seconds) * 0.3) * Quat::from_rotation_arc(Vec3::NEG_Z, -out);
            let axes = glam::Mat3::from_quat(facing);
            let pose = Pose::from_axes(axes.x_axis.into(), axes.y_axis.into(), axes.z_axis.into(), (at - facing * Vec3::from(TIP)).into());
            let began = Instant::now();
            step(mover, carry.at(seconds) * stroke.carry, Some(HandPose { hand: Hand::Right, pose }));
            told.stepping += began.elapsed();
            told.frames += 1;
            for contact in contacts.observe(&mover.reach) {
                match contact {
                    Contact::Touched { hand, .. } => {
                        let [touched, released] = since.entry(hand).or_insert([f32::NEG_INFINITY; 2]);
                        told.touches += 1;
                        told.again += (seconds - *released < FLICKER) as usize;
                        *touched = seconds;
                    }
                    Contact::Released { hand } => {
                        let [touched, released] = since.get_mut(hand).expect("a hand touched before it let go");
                        told.brief += (seconds - *touched < FLICKER) as usize;
                        *released = seconds;
                    }
                    Contact::Passed { .. } => {}
                }
            }
        }
    }
    told
}

/// `voice-vr touch MODEL.obj FIGURE...`: how often touches flicker as a hand holding the render model strokes each figure's hair and other PhysBones, and how long the figure takes to step meanwhile.
pub fn run(args: &[String]) -> Result<(), String> {
    let [model, figures @ ..] = args else { return Err("usage: voice-vr touch MODEL.obj FIGURE...".into()) };
    let balls = shape(&drawn(model)?);
    let mut all = Told::default();
    for path in figures {
        let bytes = std::fs::read(path).map_err(|error| format!("{path}: {error}"))?;
        let (model, core) = Model::worn(&bytes)?;
        let mut mover = Mover::new(model, core.ok_or("no figure the core's evaluator moves")?, crate::HEIGHT)?;
        let mut told = Told::default();
        KINDS.iter().for_each(|hand| told += stroke(&mut mover, &balls, hand));
        println!("{path}: {told}");
        all += told;
    }
    println!("in all: {all}");
    Ok(())
}

/// `voice-vr shape MODEL.obj...`: the balls a controller drawn as each render model touches with, one a line: the model, its centre and its radius in metres.
pub fn shapes(args: &[String]) -> Result<(), String> {
    for path in args {
        for Ball { center, radius } in shape(&drawn(path)?) {
            println!("{path}\t{}\t{}\t{}\t{radius}", center.x, center.y, center.z);
        }
    }
    Ok(())
}

/// The triangles of a render model's `.obj`.
fn drawn(path: &str) -> Result<Vec<[Vec3; 3]>, String> {
    let text = std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
    let (mut corners, mut drawn) = (Vec::new(), Vec::new());
    for line in text.lines() {
        let bad = || format!("{path}: {line}");
        let mut words = line.split_whitespace();
        match words.next() {
            Some("v") => {
                let at: Vec<f32> = words.map_while(|word| word.parse().ok()).collect();
                corners.push(at.get(..3).map(Vec3::from_slice).ok_or_else(bad)?);
            }
            Some("f") => {
                let corner = |word: &str| corners.get(word.split('/').next()?.parse::<usize>().ok()?.checked_sub(1)?).copied();
                let face = words.map(corner).collect::<Option<Vec<Vec3>>>().ok_or_else(bad)?;
                drawn.extend((2..face.len()).map(|last| [face[0], face[last - 1], face[last]]));
            }
            _ => {}
        }
    }
    Ok(drawn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stroking_hands_touches_do_not_flicker() {
        let (model, core) = Model::worn(&crate::vrm::tests::unity_fixture()).unwrap();
        let mut mover = Mover::new(model, core.unwrap(), crate::HEIGHT).unwrap();
        let controller = shape(&crate::vrm::hands::tests::controller());
        let mut told = Told::default();
        KINDS.iter().for_each(|hand| told += stroke(&mut mover, &controller, hand));
        assert!(told.touches >= 20, "{told}");
        assert!(told.brief * 20 < told.touches && told.again * 20 < told.touches, "{told}");
    }
}
