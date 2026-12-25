//! What moves a figure each frame, in the overlay and on the page alike.

use std::collections::HashSet;

use glam::{Mat4, Vec3};

use crate::builtins;
use crate::evaluated::{Evaluated, Inputs, Unbuilt};
use crate::gaze::Gaze;
use crate::menu::Act;
use crate::motion::Animator;
use crate::vrm::expressions::Configuration;
use crate::vrm::hands::{Hand, Reach};
use crate::vrm::material_records::Looks;
use crate::vrm::particles::Particles;
use crate::vrm::{Fit, Humanoid, Model, Pose, Skinned};

/// Frames a figure stands still, `DELTA` seconds each, for its animator's transitions and its springs to come to rest.
pub const SETTLE: usize = 90;
pub const DELTA: f32 = 0.011_111;
/// The fingertip at the right controller's pressing point, which touches the puppet's springs beside the controller's own drawn shape.
pub const FINGERTIP: &str = "right fingertip";
/// The longest step the figure's animation takes, however long a frame was held up: past the page's between two frames at
/// rest.
pub const MAX_STEP: f32 = 0.1;

/// The time since some moment that stays the same.
#[cfg(not(target_arch = "wasm32"))]
pub fn clock() -> std::time::Duration {
    static START: std::sync::LazyLock<std::time::Instant> = std::sync::LazyLock::new(std::time::Instant::now);
    START.elapsed()
}

#[cfg(target_arch = "wasm32")]
pub fn clock() -> std::time::Duration {
    #[link(wasm_import_module = "page")]
    extern "C" {
        /// Milliseconds.
        fn now() -> f64;
    }
    std::time::Duration::from_secs_f64(unsafe { now() } / 1e3)
}

pub struct Mover {
    pub model: Model,
    pub skinned: Skinned,
    pub fit: Fit,
    pub standing: Humanoid,
    pub gaze: Gaze,
    /// What each hand reached at the last step.
    pub reach: Vec<Reach>,
    pub particles: Particles,
    /// The vertices the last step's morph moved.
    pub changed: Vec<u32>,
    /// The last step's pose.
    pub pose: Pose,
    pub core: Evaluated,
}

/// What a figure plays this frame.
pub struct Acting<'a> {
    pub humanoid: Humanoid,
    /// The weight of each face a figure with faces of its own draws, its mouth and blink among them.
    pub faces: Vec<(&'a str, f32)>,
    /// The mouth's level, `Viseme` and the eyelids another figure is given in their place.
    pub mouth: f32,
    pub viseme: usize,
    pub blink: f32,
}

/// A frame as the page writes it: seconds since the last, the mouth's level, `Viseme`, where the figure looks, what a
/// touch does to its menu (see `act`), and the weight of each of `MOUTHS`, for a figure with faces of its own.
pub struct Row<'a>(pub &'a [f32]);

impl<'a> Row<'a> {
    const LOOK: usize = 3;
    const ACT: usize = 6;
    const MOUTH: usize = 10;
    /// VRM's mouths.
    pub const MOUTHS: [&'static str; 5] = ["aa", "ih", "ou", "ee", "oh"];
    pub const WIDTH: usize = Row::MOUTH + Row::MOUTHS.len();
    /// The acts, each written by its place here, counted from 1.
    pub const ACTS: [&'static str; 7] = ["open", "close", "back", "defaults", "press", "slide", "let-go"];

    /// Which act, the index of the control it presses, and its place on it.
    pub fn act(&self) -> Option<Act> {
        let [act, index, x, y] = self.0[Row::ACT..Row::MOUTH] else { unreachable!("an act is four values") };
        match *Row::ACTS.get((act as usize).checked_sub(1)?)? {
            "open" => Some(Act::Open(true)),
            "close" => Some(Act::Open(false)),
            "back" => Some(Act::Back),
            "defaults" => Some(Act::Defaults),
            "press" => Some(Act::Press(index as usize, [x, y])),
            "slide" => Some(Act::Slide([x, y])),
            "let-go" => Some(Act::LetGo),
            _ => None,
        }
    }

    /// Steps `animator` and by it `mover`, standing at the origin, as `Mover::step` returns it.
    pub fn step(&self, mover: &mut Mover, animator: &mut Animator, hidden: &mut HashSet<usize>) -> (Vec<Mat4>, Mat4) {
        let elapsed = self.0[0];
        animator.update(elapsed.min(MAX_STEP));
        let mouths = Row::MOUTHS.into_iter().zip(self.0[Row::MOUTH..].iter().copied());
        let acting = mover.acting(animator, mouths, self.0[1], self.0[2] as usize);
        mover.step(elapsed, &acting, |_| Mat4::IDENTITY, Vec3::from_slice(&self.0[Row::LOOK..]), &[], |_, _, _| None, hidden)
    }
}

/// That an arm was turned to point, and the hand making VRChat's pointing gesture by it.
pub struct Aimed {
    pub hand: Option<crate::vrm::Hand>,
}

impl Mover {
    /// Moves `model`, `height` tall at its rest.
    pub fn new(model: Model, core: Unbuilt, height: f32) -> Result<Mover, String> {
        let core = core.build()?;
        let skinned = model.skinned()?;
        let fit = Fit::new(&model, &skinned, height);
        let particles = Particles::new(&model.particles);
        Ok(Mover { standing: model.standing(), fit, skinned, gaze: Gaze::default(), reach: Vec::new(), particles, changed: Vec::new(), pose: model.rest(), core, model })
    }

    /// Lets go of the images once they are uploaded, which a large figure would otherwise hold beside its textures.
    pub fn let_images_go(&mut self) {
        self.model.images = Vec::new();
        self.model.looks = Looks { reflects_scene: self.model.looks.reflects_scene, ..Default::default() };
    }

    /// What is kept of a figure with a menu: each parameter the avatar marks saved, set by a control or by its animator,
    /// those the menu holds only while touched or open (`momentary`) as letting go leaves them.
    pub fn kept(&self, momentary: &[String]) -> Option<Configuration> {
        self.model.controls.as_ref().map(|_| self.core.kept(momentary))
    }

    /// What `animator` has it play, speaking with `mouths` or, for a figure without faces of its own, `mouth` and `viseme`.
    pub fn acting<'a>(&self, animator: &'a Animator, mouths: impl IntoIterator<Item = (&'a str, f32)>, mouth: f32, viseme: usize) -> Acting<'a> {
        let blink = animator.blink();
        let faces = animator.faces().chain([("blink", blink)]).chain(mouths).collect();
        Acting { humanoid: animator.humanoid(&self.standing, self.model.rest_hips()), faces, mouth, viseme, blink }
    }

    /// Steps the figure `elapsed` seconds on. `place` sets the fitted figure in the world by where its feet are, `head`
    /// is where it looks and `aim` may turn an arm of its pose, given the map from the world to it. Returns its nodes'
    /// transforms and its body's.
    #[allow(clippy::too_many_arguments)]
    pub fn step(&mut self, elapsed: f32, acting: &Acting, place: impl FnOnce(Option<[Vec3; 2]>) -> Mat4, head: Vec3, hands: &[Hand], aim: impl FnOnce(&Model, &mut Pose, Mat4) -> Option<Aimed>, hidden: &mut HashSet<usize>) -> (Vec<Mat4>, Mat4) {
        let delta = elapsed.min(MAX_STEP);
        let mut pose = self.model.pose(&acting.humanoid);
        let mut worlds = self.model.worlds(&pose);
        let fitted = self.fit.placement(&self.model, &worlds, 0.0);
        let feet = self.model.feet(&worlds).map(|feet| feet.map(|foot| fitted.transform_point3(foot)));
        let body = place(feet) * fitted;
        let to_model = body.inverse();
        let aimed = aim(&self.model, &mut pose, to_model);
        if aimed.is_some() {
            worlds = self.model.worlds(&pose);
        }
        self.gaze.look(&self.model, &mut pose, &worlds, to_model.transform_point3(head), delta);
        // A figure with faces of its own draws its mood, blink and mouth from them; another through the descriptor's eyelids and visemes.
        let faces = self.model.has_faces();
        let (mouth, blink) = if faces { (0.0, 0.0) } else { (acting.mouth, acting.blink) };
        let inputs = Inputs { mouth, viseme: acting.viseme, blink, gestures: builtins::hands(&self.model, &pose, aimed.and_then(|aimed| aimed.hand)), elapsed: Some(elapsed) };
        self.reach = self.core.step(&self.model, &mut pose, body, hands, inputs, delta, hidden);
        if faces {
            for &(name, weight) in &acting.faces {
                self.model.express(&mut pose, name, weight);
            }
        }
        if !self.particles.is_empty() {
            self.core.drive_particles(&mut self.particles);
            self.particles.step(&self.model.worlds(&pose), body, delta);
        }
        self.changed = self.skinned.morph(&pose.weights);
        let worlds = self.model.worlds(&pose);
        self.pose = pose;
        (worlds, body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_names_each_act() {
        let acts = Row::ACTS.map(|name| {
            let mut row = [0.0; Row::WIDTH];
            let number = Row::ACTS.iter().position(|&act| act == name).unwrap() + 1;
            row[Row::ACT..Row::MOUTH].copy_from_slice(&[number as f32, 3.0, 0.25, 0.75]);
            Row(&row).act().expect(name)
        });
        assert_eq!(acts, [Act::Open(true), Act::Open(false), Act::Back, Act::Defaults, Act::Press(3, [0.25, 0.75]), Act::Slide([0.25, 0.75]), Act::LetGo]);
        assert_eq!(Row(&[0.0; Row::WIDTH]).act(), None);
    }

    #[test]
    fn a_rows_viseme_opens_a_blendshape_of_its_own_by_its_mouth() {
        let (model, core) = Model::worn(&crate::vrm::tests::unity_fixture()).unwrap();
        let mut mover = Mover::new(model, core.unwrap(), crate::drawing::PAGE_HEIGHT).unwrap();
        let mut hidden = mover.model.hidden_at_rest();
        let mut animator = Animator::new(Default::default(), Vec::new(), crate::motion::Random(1));
        let mut weights = |mouth: f32, viseme: f32| {
            let mut row = [0.0; Row::WIDTH];
            row[..3].copy_from_slice(&[1.0 / 60.0, mouth, viseme]);
            row[Row::LOOK..Row::ACT].copy_from_slice(&[0.0, 1.25, 6.4]);
            for _ in 0..30 {
                Row(&row).step(&mut mover, &mut animator, &mut hidden);
            }
            let weights = mover.pose.weights.values();
            weights.iter().enumerate().filter(|(_, weight)| **weight > 0.01).map(|(place, weight)| (place, (weight * 100.0).round())).collect::<Vec<_>>()
        };
        let [shut, half, wide, round] = [(0.0, 10.0), (0.5, 10.0), (1.0, 10.0), (1.0, 14.0)].map(|(mouth, viseme)| weights(mouth, viseme));
        let opened = |given: &[(usize, f32)]| given.iter().filter(|weight| !shut.contains(weight)).copied().collect::<Vec<_>>();
        assert_ne!(opened(&half), opened(&wide));
        assert_ne!(opened(&wide), opened(&round));
    }
}
