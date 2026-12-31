//! An exporter file moved by avatar-core's evaluator: what the overlay gives it each frame, and how its output reaches
//! the drawn figure. `voice-vr reference` lays a replay's output over its figure through the same `Targets`.

use std::collections::HashMap;

use avatar_core::contacts::Sender;
use avatar_core::evaluate::{Evaluator, Input};
use avatar_core::model::{material_channel, ContactShape, ClipIndex, LipSync};
use avatar_core::physbones::{HandCollider, Toucher, Transform};
use glam::{Mat4, Quat, Vec3};

use crate::builtins::{Gesture, Motion};
use crate::vrm::hands::{closest, Hand, Reach, NEAR};
use crate::vrm::material_records::{self, Style};
use crate::vrm::{Material, Model, Pose};

/// The host's name for the wearer, whose controllers and fingertip touch the figure as another player's hands do.
const WEARER: u64 = 1;
/// The wearer's hands the figure feels, each named across frames by its place here, with its contact tags.
const HANDS: [(&str, &[&str]); 3] = [("left controller", crate::vrm::hands::HAND[0]), ("right controller", crate::vrm::hands::HAND[1]), (crate::mover::FINGERTIP, crate::vrm::hands::FINGER)];

/// How far a bone may come toward a hand in a frame, metres.
const STIR: f32 = 0.01;

/// Where a PhysBone chain ends, as the core's replay places its tips, with the chain's length to it from its root at
/// rest.
pub struct Tip {
    pub node: usize,
    pub at: Vec3,
    pub length: f32,
}

/// What an evaluator's output moves on the drawn figure.
pub struct Targets {
    shapes: Vec<Option<(usize, usize)>>,
    /// The materials each bound property reaches, by their place in `styles`.
    materials: Vec<Vec<usize>>,
    /// Each bound property's value as `styles` hold it, as bits.
    values: Vec<Option<u32>>,
    styles: Vec<(usize, Style)>,
    pub shown: Shown,
}

/// The figure's materials as its clips now draw them, each by its index, and the material in each slot a clip fills.
#[derive(Default)]
pub struct Shown {
    pub materials: Vec<(usize, Material)>,
    /// The places in `materials` of those that changed since an appearance last took them.
    pub moved: std::collections::BTreeSet<usize>,
    pub slots: HashMap<(usize, usize), usize>,
}

impl Targets {
    /// `styles` are the figure's materials, in record order.
    pub fn new(avatar: &avatar_core::Avatar, evaluator: &Evaluator, styles: Vec<Style>) -> Targets {
        let output = evaluator.output();
        let shapes = output.blendshapes.iter().map(|(node, name, _)| morph_target(avatar, *node as usize, name)).collect();
        let mut styles: Vec<(usize, Style)> = styles.into_iter().enumerate().collect();
        let mut reached: Vec<Vec<usize>> = output
            .materials
            .iter()
            .map(|(node, bound, _)| material_records::slots(avatar, *node).filter(|&material| styles.get_mut(material).is_some_and(|(_, style)| style.takes(bound))).collect())
            .collect();
        // Where renderers share a material, the last binding of a property holds it.
        let mut bound_later = std::collections::HashSet::new();
        for ((_, bound, _), reached) in output.materials.iter().zip(&mut reached).rev() {
            reached.retain(|&material| bound_later.insert((material, material_channel(bound))));
        }
        let mut kept: Vec<usize> = reached.iter().flatten().copied().collect();
        kept.sort_unstable();
        kept.dedup();
        styles.retain(|(at, _)| kept.binary_search(at).is_ok());
        for at in reached.iter_mut().flatten() {
            *at = kept.binary_search(at).expect("every reached material is kept");
        }
        let shown = Shown { materials: styles.iter().map(|(at, style)| (*at, style.material())).collect(), ..Shown::default() };
        Targets { shapes, values: vec![None; reached.len()], materials: reached, styles, shown }
    }

    /// Lays `evaluator`'s last frame over the figure: every node's local transform and each bound blendshape's weight
    /// on `pose`, and the renderer nodes it does not show as `hidden`. What its clips draw is then `shown`.
    pub fn apply(&mut self, evaluator: &Evaluator, pose: &mut Pose, hidden: &mut std::collections::HashSet<usize>) {
        let output = evaluator.output();
        debug_assert_eq!((output.blendshapes.len(), output.materials.len()), (self.shapes.len(), self.materials.len()), "the evaluator's bindings are fixed at its build");
        for (node, local) in output.locals.iter().enumerate() {
            pose.place(node, vec3(local.translation), quat(local.rotation), vec3(local.scale));
        }
        for ((_, _, weight), shape) in output.blendshapes.iter().zip(&self.shapes) {
            if let Some((mesh, target)) = shape {
                pose.weights[*mesh][*target] = weight / 100.0;
            }
        }
        *hidden = evaluator.renderer_nodes().iter().enumerate().filter(|&(at, _)| !evaluator.shown(at)).map(|(_, &node)| node as usize).collect();
        let mut moved = std::collections::BTreeSet::<usize>::new();
        for (((_, bound, value), reached), held) in output.materials.iter().zip(&self.materials).zip(&mut self.values) {
            // Finding a property by its name costs far more than reading that it has not moved.
            if held.replace(value.to_bits()) != Some(value.to_bits()) {
                moved.extend(reached.iter().filter(|&&at| self.styles[at].1.set(bound, *value)));
            }
        }
        for &at in &moved {
            self.shown.materials[at].1 = self.styles[at].1.material();
        }
        self.shown.moved.append(&mut moved);
        self.shown.slots = output.slots.iter().map(|&(node, slot, material)| ((node as usize, slot as usize), material as usize)).collect();
    }

    #[cfg(test)]
    pub fn all_reached(&self) -> bool {
        self.shapes.iter().all(Option::is_some)
    }
}

pub fn morph_target(avatar: &avatar_core::Avatar, node: usize, name: &str) -> Option<(usize, usize)> {
    let mesh = avatar.gltf["nodes"].as_array()?.get(node)?["mesh"].as_u64()? as usize;
    let target = avatar.gltf["meshes"][mesh]["extras"]["targetNames"].as_array()?.iter().position(|target| target.as_str() == Some(name))?;
    (target < avatar.gltf["meshes"][mesh]["primitives"][0]["targets"].as_array()?.len()).then_some((mesh, target))
}

/// The core's evaluator, moved between threads whole.
struct Whole(Evaluator);

// Safety: its counted references count only what it holds itself, and none is handed out.
unsafe impl Send for Whole {}

impl std::ops::Deref for Whole {
    type Target = Evaluator;
    fn deref(&self) -> &Evaluator {
        &self.0
    }
}

impl std::ops::DerefMut for Whole {
    fn deref_mut(&mut self) -> &mut Evaluator {
        &mut self.0
    }
}

/// The blendshapes the clip at `clip` holds: mesh, morph target and weight.
pub fn shapes(avatar: &avatar_core::Avatar, clip: ClipIndex) -> Vec<(usize, usize, f32)> {
    let curves = avatar.model.clips[clip.0 as usize].curves.iter();
    curves
        .filter_map(|curve| {
            let avatar_core::model::Binding::BlendShape { node, name } = &curve.binding else { return None };
            let (mesh, target) = morph_target(avatar, node.0 as usize, name)?;
            Some((mesh, target, curve.curve.evaluate(0.0) / 100.0))
        })
        .collect()
}

/// The share of the way to another of a figure's mouths left after a 60th of a second.
const SHAPING: f32 = 0.35;

/// The mouths a figure's descriptor has a host ease between: the clip each `Viseme` makes, and by clip its blendshapes
/// and how far it is made.
struct Mouths {
    visemes: [Option<ClipIndex>; 15],
    made: Vec<(ClipIndex, Vec<(usize, usize, f32)>, f32)>,
}

impl Mouths {
    fn new(avatar: &avatar_core::Avatar) -> Mouths {
        let visemes = match avatar.model.descriptor.lip_sync {
            LipSync::Expressions { visemes } => visemes,
            _ => [None; 15],
        };
        let clips: std::collections::BTreeSet<u32> = visemes.iter().flatten().map(|clip| clip.0).collect();
        Mouths { visemes, made: clips.into_iter().map(|clip| (ClipIndex(clip), shapes(avatar, ClipIndex(clip)), 0.0)).collect() }
    }

    /// Eases toward `viseme`'s mouth made `mouth` of the way, over `delta` seconds, and adds them to `pose`.
    fn step(&mut self, pose: &mut Pose, mouth: f32, viseme: usize, delta: f32) {
        let share = 1.0 - SHAPING.powf(60.0 * delta);
        for (clip, shapes, weight) in &mut self.made {
            let asked = if self.visemes[viseme] == Some(*clip) { mouth } else { 0.0 };
            *weight += (asked - *weight) * share;
            for &(mesh, target, shape) in shapes.iter() {
                pose.weights[mesh][target] += *weight * shape;
            }
        }
    }
}

pub struct Evaluated {
    evaluator: Whole,
    pub targets: Targets,
    /// The humanoid bones the overlay poses, parents first.
    posed: Vec<usize>,
    /// Whether the core shapes the mouth by `Viseme`.
    lips: bool,
    mouths: Mouths,
    /// Each viseme's mesh and morph target, in `Viseme`'s order, which the overlay's mouth level scales.
    visemes: Vec<Option<(usize, usize)>>,
    pub tips: Vec<Tip>,
    /// Each PhysBone bone as a segment from one node's place to a point on another, with its chain's radius.
    bones: Vec<(usize, usize, Vec3, f32)>,
    /// Where the last frame had each of the hands' balls, by part, and no more than its gap to the nearest bone then, both as the figure measures.
    clear: Vec<(usize, Vec3, f32)>,
    pub given: Vec<(usize, Transform)>,
    /// Each expression parameter's value as the file holds it, which the menu's defaults return to.
    defaults: Vec<(String, f32)>,
    /// Along each radial's bar, the colour its parameter gives the materials it recolours, by parameter.
    pub strips: HashMap<String, Vec<[u8; 4]>>,
    motion: Motion,
}

/// What the overlay gives the figure each frame besides its pose and the wearer's hands.
#[derive(Clone, Copy, Debug)]
pub struct Inputs {
    /// The mouth's opening from the speech it plays, 0 to 1.
    pub mouth: f32,
    /// VRChat's `Viseme` for the sound it plays.
    pub viseme: usize,
    /// The eyelids, 0 open to 1 shut.
    pub blink: f32,
    /// The gesture each hand makes, left then right, with its weight.
    pub gestures: [(Gesture, f32); 2],
    /// The real time since the last frame, which a held-up frame's `delta` is capped below; `None` is `delta`. The
    /// figure's velocity divides its motion by it.
    pub elapsed: Option<f32>,
}

impl Default for Inputs {
    fn default() -> Inputs {
        Inputs { mouth: 0.0, viseme: 0, blink: 0.0, gestures: [(Gesture::Neutral, 0.0); 2], elapsed: None }
    }
}

/// Colours across a radial's bar, enough that each authored step of a stepped one shows.
const SWATCHES: usize = 48;

impl crate::vrm::expressions::Parameters for Evaluated {
    fn get(&self, name: &str) -> f32 {
        self.evaluator.animator().get(name).unwrap_or(0.0)
    }

    fn set(&mut self, name: &str, value: f32) {
        self.evaluator.set(name, value)
    }

    fn reset(&mut self) {
        self.restore(&Default::default());
    }
}

impl Evaluated {
    /// `styles` are the figure's materials, in record order; `humanoid` the nodes the overlay poses.
    pub fn new(avatar: &avatar_core::Avatar, styles: Vec<Style>, humanoid: impl Iterator<Item = usize>) -> Result<Evaluated, String> {
        let evaluator = Evaluator::new(avatar).map_err(|error| format!("the core's evaluator: {error:?}"))?;
        let nodes = avatar_core::physbones::Nodes::read(avatar).map_err(|error| format!("the core's nodes: {error:?}"))?;
        let depth = |node: usize| std::iter::successors(nodes.parent[node], |&parent| nodes.parent[parent]).count();
        let mut posed: Vec<usize> = humanoid.filter(|&node| node < nodes.parent.len()).collect();
        posed.sort_by_key(|&node| (depth(node), node));
        posed.dedup();
        let targets = Targets::new(avatar, &evaluator, styles);
        let lips = matches!(avatar.model.descriptor.lip_sync, LipSync::VisemeBlendShape { .. } | LipSync::VisemeParameterOnly {});
        let visemes = match &avatar.model.descriptor.lip_sync {
            LipSync::VisemeBlendShape { mesh, visemes: v } => [&v.sil, &v.pp, &v.ff, &v.th, &v.dd, &v.kk, &v.ch, &v.ss, &v.nn, &v.rr, &v.aa, &v.e, &v.ih, &v.oh, &v.ou]
                .into_iter()
                .map(|name| (!name.is_empty()).then(|| morph_target(avatar, mesh.0 as usize, name)).flatten())
                .collect(),
            _ => Vec::new(),
        };
        let rest = nodes.world(&nodes.rest);
        let place = |node: usize, at: Vec3| vec3(rest[node].point(core_vec3(at)));
        let mut bones = Vec::new();
        let mut roots = HashMap::new();
        for (chain, record) in avatar.model.physbones.iter().enumerate() {
            let chained: Vec<usize> = evaluator.physbones().bones(chain).collect();
            for &node in &chained {
                roots.entry(node).or_insert(chained[0]);
                if let Some(parent) = nodes.parent[node].filter(|parent| chained.contains(parent)) {
                    bones.push((parent, node, Vec3::ZERO, record.radius.value));
                }
                if !nodes.children[node].iter().any(|child| chained.contains(child)) {
                    bones.push((node, node, Vec3::from(record.endpoint_position), record.radius.value));
                }
            }
        }
        let tips = avatar_core::replay::tips(avatar, &nodes, &avatar_core::replay::paths(avatar, &nodes), &evaluator)
            .into_iter()
            .map(|tip| {
                let at = Vec3::from_array(tip.at.to_array());
                let root = roots.get(&tip.node).copied().unwrap_or(tip.node);
                let path: Vec<usize> = std::iter::successors(Some(tip.node), |&node| if node == root { None } else { nodes.parent[node] }).collect();
                let length = place(tip.node, at).distance(place(tip.node, Vec3::ZERO)) + path.windows(2).map(|pair| place(pair[0], Vec3::ZERO).distance(place(pair[1], Vec3::ZERO))).sum::<f32>();
                Tip { node: tip.node, at, length }
            })
            .collect();
        let defaults = evaluator.animator().parameters().iter().filter(|parameter| parameter.expression).map(|parameter| (parameter.name.clone(), parameter.value)).collect();
        Ok(Evaluated { evaluator: Whole(evaluator), targets, posed, lips, mouths: Mouths::new(avatar), visemes, tips, bones, clear: Vec::new(), given: Vec::new(), defaults, strips: swatches(avatar, SWATCHES)?, motion: Motion::default() })
    }

    /// Sets every saved expression parameter as `remembered` keeps it, the rest at the file's value.
    pub fn restore(&mut self, remembered: &crate::vrm::expressions::Configuration) {
        let saved = self.evaluator.animator().saved();
        for (name, value) in &self.defaults {
            let kept = remembered.parameters.get(name).filter(|_| saved.iter().any(|(saved, _)| saved == name));
            self.evaluator.set(name, kept.copied().unwrap_or(*value));
        }
    }

    /// Each saved expression parameter, as `restore` takes it back; those named in `momentary` at 0, as letting go of
    /// the control holding them leaves them.
    pub fn kept(&self, momentary: &[String]) -> crate::vrm::expressions::Configuration {
        let parameters = self.evaluator.animator().saved().into_iter().map(|(name, value)| if momentary.contains(&name) { (name, 0.0) } else { (name, value) }).collect();
        crate::vrm::expressions::Configuration { parameters }
    }

    /// Evaluates a frame of `delta` seconds and lays it over the figure: the overlay's own pose of the humanoid bones
    /// (its played clips, gaze and pointing) given as poses, the figure placed by `body` and moved at its own scale,
    /// the wearer's `hands` as hand colliders and contact senders there, and VRChat's built-in parameters from
    /// `inputs` and its motion. Returns how near each hand came to a PhysBone.
    #[allow(clippy::too_many_arguments)]
    pub fn step(&mut self, model: &Model, pose: &mut Pose, body: Mat4, hands: &[Hand], inputs: Inputs, delta: f32, hidden: &mut std::collections::HashSet<usize>) -> Vec<Reach> {
        let worlds = model.worlds(pose);
        self.given.clear();
        self.given.extend(self.posed.iter().map(|&node| (node, transform(worlds[node]))));
        let (scale, rotation, translation) = body.to_scale_rotation_translation();
        let to_own = 1.0 / scale.x;
        let root = Transform { translation: core_vec3(translation * to_own), rotation: core_quat(rotation), scale: core_glam::Vec3::ONE };
        let onto = body.inverse();
        let mut colliders = Vec::new();
        let mut senders = Vec::new();
        for hand in hands {
            let Some((id, (_, tags))) = HANDS.iter().enumerate().find(|(_, (name, _))| *name == hand.name) else { continue };
            for (place, ball) in hand.balls.iter().enumerate() {
                let at = Transform { translation: core_vec3(ball.center * to_own), ..Transform::IDENTITY };
                let radius = ball.radius * to_own;
                let part = place * HANDS.len() + id;
                if self.within_reach(part, onto.transform_point3(ball.center), STIR * to_own) {
                    colliders.push(HandCollider { player: WEARER, part, at, radius, height: 2.0 * radius, position: core_vec3(Vec3::ZERO), rotation: core_quat(Quat::IDENTITY) });
                }
            }
            // One sender a hand: the core tells a sender's speed and what it has already entered by its id.
            let Some(([from, to], radius)) = hand.span() else { continue };
            let (from, to, radius) = (from * to_own, to * to_own, radius * to_own);
            let along = to - from;
            let turn = along.try_normalize().map_or(Quat::IDENTITY, |along| Quat::from_rotation_arc(Vec3::Y, along));
            let at = Transform { translation: core_vec3((from + to) / 2.0), rotation: core_quat(turn), scale: core_glam::Vec3::ONE };
            let shape = ContactShape::Capsule { radius, height: along.length() + 2.0 * radius };
            senders.push(Sender { id: id as u64, at, shape, position: core_vec3(Vec3::ZERO), rotation: core_quat(Quat::IDENTITY), tags: tags.iter().map(|tag| tag.to_string()).collect(), owner: Toucher::Other });
        }
        let Inputs { mouth, viseme, blink, gestures, elapsed } = inputs;
        self.evaluator.set_eyes(blink, 0.0, 0.0);
        let speaking = mouth > 0.0 && self.lips;
        let ([x, y, z], turning) = self.motion.step(translation, rotation, scale.x, elapsed.unwrap_or(delta));
        let [(left, left_weight), (right, right_weight)] = gestures;
        for (name, value) in [
            ("Viseme", if speaking { viseme as f32 } else { 0.0 }),
            ("Voice", mouth),
            ("GestureLeft", left.value()),
            ("GestureLeftWeight", left_weight),
            ("GestureRight", right.value()),
            ("GestureRightWeight", right_weight),
            ("VelocityX", x),
            ("VelocityY", y),
            ("VelocityZ", z),
            ("AngularY", turning),
            ("VRMode", 1.0),
        ] {
            let known = self.evaluator.set_builtin(name, value);
            debug_assert!(known, "{name} is a built-in parameter");
        }
        // The animator, which moves the eyelids, steps only over some time, and a figure put on is drawn before any passes.
        self.evaluator.evaluate_clocked(&Input { dt: delta, root, poses: &self.given, held: &[], senders: &senders, hands: &colliders, sockets: &[] }, delta.max(1e-6));
        self.targets.apply(&self.evaluator, pose, hidden);
        if let (true, Some(&Some((mesh, target)))) = (speaking && viseme != 0, self.visemes.get(viseme)) {
            pose.weights[mesh][target] *= mouth.clamp(0.0, 1.0);
        }
        self.mouths.step(pose, mouth, viseme, delta);
        self.reach(hands, body)
    }

    /// Forgets where the figure stood, for a frame it was not drawn: its next step reads no motion from the gap, and its
    /// particle systems start again.
    pub fn lose_track(&mut self) {
        self.evaluator.restart_particles();
        self.motion = Motion::default();
        self.clear.clear();
    }

    /// Whether a hand's ball may meet a bone that comes `stir` toward it this frame, by how far it has come since the last: the solver tests every chain against each it is given.
    fn within_reach(&self, part: usize, now: Vec3, stir: f32) -> bool {
        self.clear.iter().find(|(known, ..)| *known == part).is_none_or(|(_, then, gap)| gap - then.distance(now) < stir)
    }

    /// How near each of `hands` comes to a PhysBone bone the last frame left, the figure placed by `body`; one farther than `NEAR` may name none.
    fn reach(&mut self, hands: &[Hand], body: Mat4) -> Vec<Reach> {
        self.clear.clear();
        if hands.is_empty() {
            return Vec::new();
        }
        let space = &self.evaluator.output().space;
        let scale = body.to_scale_rotation_translation().0.x;
        let onto = body.inverse();
        let place = |node: usize, at: Vec3| body.transform_point3(vec3(space[node].point(core_vec3(at))));
        let bones: Vec<(usize, [Vec3; 2], f32)> = self.bones.iter().map(|&(from, to, at, radius)| (to, [place(from, Vec3::ZERO), place(to, at)], radius * space[to].scale.x.abs() * scale)).collect();
        let bounds: Vec<(Vec3, f32)> = bones.iter().map(|&(_, [from, to], radius)| ((from + to) / 2.0, from.distance(to) / 2.0 + radius)).collect();
        let mut reached = Vec::new();
        for hand in hands {
            let id = HANDS.iter().position(|(name, _)| *name == hand.name);
            let mut reach = Reach { hand: hand.name, gap: f32::INFINITY, node: None };
            let center = hand.balls.iter().map(|ball| ball.center).sum::<Vec3>() / hand.balls.len().max(1) as f32;
            let around = hand.balls.iter().map(|ball| ball.center.distance(center) + ball.radius).fold(0.0, f32::max);
            let mut far = f32::INFINITY;
            let mut near = Vec::new();
            for (bone, &(middle, extent)) in bones.iter().zip(&bounds) {
                let least = middle.distance(center) - extent - around;
                if least < NEAR {
                    near.push((bone, middle, extent));
                } else {
                    far = far.min(least);
                }
            }
            for (at, ball) in hand.balls.iter().enumerate() {
                let mut clear = far;
                for &(&(node, [from, to], radius), middle, extent) in &near {
                    let least = middle.distance(ball.center) - extent - ball.radius;
                    if least >= clear || least >= reach.gap.max(STIR) {
                        clear = clear.min(least);
                        continue;
                    }
                    let gap = closest(ball.center, ball.center, from, to).1.distance(ball.center) - ball.radius - radius;
                    clear = clear.min(gap);
                    if gap < reach.gap {
                        (reach.gap, reach.node) = (gap, Some(node));
                    }
                }
                self.clear.extend(id.map(|id| (at * HANDS.len() + id, onto.transform_point3(ball.center), clear / scale)));
            }
            reached.push(reach);
        }
        reached
    }

    /// Evaluates a frame of `delta` seconds from `given` poses alone, the avatar root at `translation` and `rotation`
    /// in the world at its own scale: a reference for a live figure, fed what that figure was fed.
    pub fn follow(&mut self, given: &[(usize, Transform)], translation: Vec3, rotation: Quat, delta: f32) {
        let root = Transform { translation: core_vec3(translation), rotation: core_quat(rotation), scale: core_glam::Vec3::ONE };
        self.evaluator.evaluate(&Input { dt: delta, root, poses: given, held: &[], senders: &[], hands: &[], sockets: &[] });
    }

    pub fn tip_places(&self) -> Vec<Vec3> {
        let space = &self.evaluator.output().space;
        self.tips.iter().map(|tip| vec3(space[tip.node].point(core_vec3(tip.at)))).collect()
    }

    /// Every parameter of the animator, in its order.
    pub fn parameters(&self) -> impl Iterator<Item = f32> + '_ {
        self.evaluator.animator().parameters().iter().map(|parameter| parameter.value)
    }

    pub fn posed(&self) -> &[usize] {
        &self.posed
    }

    pub fn evaluator(&self) -> &Evaluator {
        &self.evaluator
    }
}

/// Along each radial's bar of `avatar`'s menu, the colour each of `samples` evenly spaced values of its parameter
/// gives the materials that parameter recolours, its other parameters at their defaults. A radial that recolours
/// nothing has no strip.
fn swatches(avatar: &avatar_core::Avatar, samples: usize) -> Result<HashMap<String, Vec<[u8; 4]>>, String> {
    fn radials(menu: &avatar_core::model::Menu, out: &mut Vec<String>) {
        for control in &menu.controls {
            match &control.kind {
                avatar_core::model::ControlKind::RadialPuppet { sub_parameter: Some(parameter), .. } => out.push(parameter.clone()),
                avatar_core::model::ControlKind::SubMenu { sub_menu: Some(menu), .. } => radials(menu, out),
                _ => {}
            }
        }
    }
    let mut parameters = Vec::new();
    radials(&avatar.model.menu, &mut parameters);
    parameters.sort();
    parameters.dedup();
    let mut out = HashMap::new();
    if parameters.is_empty() {
        return Ok(out);
    }
    let mut trial = Evaluator::new(avatar).map_err(|error| format!("the core's evaluator: {error:?}"))?;
    let colours: Vec<(usize, u32, usize)> = trial.output().materials.iter().enumerate().filter_map(|(at, (node, bound, _))| match material_channel(bound) {
        ("_Color", Some(component)) if component < 3 => Some((at, *node, component)),
        _ => None,
    }).collect();
    if colours.is_empty() {
        return Ok(out);
    }
    let evaluate = |trial: &mut Evaluator, frames: usize| {
        for _ in 0..frames {
            trial.evaluate(&Input { dt: SWATCH_DELTA, root: Transform::IDENTITY, poses: &[], held: &[], senders: &[], hands: &[], sockets: &[] });
        }
        colours.iter().map(|&(at, _, _)| trial.output().materials[at].2).collect::<Vec<f32>>()
    };
    for parameter in parameters {
        let rest = trial.animator().get(&parameter).unwrap_or(0.0);
        let values: Vec<Vec<f32>> = (0..samples).map(|sample| {
            trial.set(&parameter, (sample as f32 + 0.5) / samples as f32);
            evaluate(&mut trial, SWATCH_FRAMES)
        }).collect();
        trial.set(&parameter, rest);
        evaluate(&mut trial, SWATCH_SETTLE);
        let moved: std::collections::HashSet<u32> = colours.iter().enumerate().filter(|&(at, _)| values.iter().any(|sample| sample[at] != values[0][at])).map(|(_, &(_, node, _))| node).collect();
        if moved.is_empty() {
            continue;
        }
        let strip = values.iter().map(|sample| {
            let mut sum = [0.0f32; 3];
            for &node in &moved {
                let mut colour = [1.0f32; 3];
                for (at, &(_, _, component)) in colours.iter().enumerate().filter(|&(_, &(_, of, _))| of == node) {
                    colour[component] = sample[at];
                }
                for (sum, channel) in sum.iter_mut().zip(colour) {
                    *sum += channel;
                }
            }
            // A colour brighter than white keeps its hue on the bar.
            let bright = sum.into_iter().fold(moved.len() as f32, f32::max);
            let [r, g, b] = sum.map(|channel| ((channel / bright).max(0.0) * 255.0).round() as u8);
            [r, g, b, 255]
        }).collect::<Vec<_>>();
        if strip.iter().any(|&colour| colour != strip[0]) {
            out.insert(parameter, strip);
        }
    }
    Ok(out)
}

/// The frames a swatch's evaluator runs after its parameter is set, for the animator to reach the value's state.
const SWATCH_FRAMES: usize = 3;
/// The frames a swatch's evaluator runs after a radial returns to its value, for what it moved to settle before the next.
const SWATCH_SETTLE: usize = 45;
const SWATCH_DELTA: f32 = 1.0 / 90.0;

fn transform(world: Mat4) -> Transform {
    let (scale, rotation, translation) = world.to_scale_rotation_translation();
    Transform { translation: core_vec3(translation), rotation: core_quat(rotation), scale: core_vec3(scale) }
}

fn core_vec3(v: Vec3) -> core_glam::Vec3 {
    core_glam::Vec3::from_array(v.to_array())
}

fn core_quat(q: Quat) -> core_glam::Quat {
    core_glam::Quat::from_array(q.to_array())
}

pub fn vec3(v: core_glam::Vec3) -> Vec3 {
    Vec3::from_array(v.to_array())
}

pub fn quat(q: core_glam::Quat) -> Quat {
    Quat::from_array(q.to_array())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vrm::hands::Ball;
    use crate::vrm::tests::unity_fixture;
    use std::collections::{BTreeMap, HashSet};

    const DELTA: f32 = 1.0 / 90.0;

    fn worn(bytes: &[u8]) -> (Model, Option<Evaluated>) {
        let (model, worn) = Model::worn(bytes).unwrap();
        (model, worn)
    }

    fn reference(bytes: &[u8]) -> Evaluated {
        Evaluated::new(&avatar_core::read(bytes).unwrap(), Vec::new(), std::iter::empty()).unwrap()
    }

    /// The farthest any tip of `a` lies from the same tip of `b`, in its chain's length.
    fn parted(a: &Evaluated, b: &Evaluated) -> f32 {
        a.tip_places().iter().zip(b.tip_places()).zip(&a.tips).map(|((a, b), tip)| a.distance(b) / tip.length).fold(0.0, f32::max)
    }

    #[test]
    fn mouths_ease_to_the_level_and_from_one_to_the_next_beside_the_blink() {
        let mut builder = crate::vrm::tests::Builder::figure(serde_json::json!({}));
        let shape = |index: usize| serde_json::json!({ "morphTargetBinds": [{ "node": 0, "index": index, "weight": 1.0 }] });
        builder.given("expressions", serde_json::json!({ "preset": { "aa": shape(0), "oh": shape(1), "blink": shape(2) } }));
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let targets: Vec<_> = (0..3).map(|_| serde_json::json!({ "POSITION": position })).collect();
        builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
        builder.set("scenes", serde_json::json!([{ "nodes": [0] }]));
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position }, "targets": targets }] }]));
        let (model, live) = worn(&builder.glb());
        let mut live = live.unwrap();
        let mut first = model.rest();
        live.step(&model, &mut first, Mat4::IDENTITY, &[], Inputs { blink: 1.0, ..Inputs::default() }, 0.0, &mut HashSet::new());
        assert_eq!(first.weights[0][2], 1.0, "shut before any time passes");
        let mut frame = |viseme: usize, mouth: f32, blink: f32| {
            let mut pose = model.rest();
            live.step(&model, &mut pose, Mat4::IDENTITY, &[], Inputs { mouth, viseme, blink, ..Inputs::default() }, 1.0 / 60.0, &mut HashSet::new());
            [pose.weights[0][0], pose.weights[0][1], pose.weights[0][2]]
        };
        let near = |a: [f32; 3], b: [f32; 3]| assert!(a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-4), "{a:?}, not {b:?}");
        near(frame(10, 0.4, 1.0), [0.4 * 0.65, 0.0, 1.0]);
        for _ in 0..30 {
            frame(10, 0.4, 0.0);
        }
        near(frame(13, 0.4, 0.0), [0.4 * 0.35, 0.4 * 0.65, 0.0]);
        for _ in 0..30 {
            frame(13, 0.4, 0.0);
        }
        near(frame(13, 0.4, 0.0), [0.0, 0.4, 0.0]);
    }

    #[test]
    fn a_figure_carried_steadily_at_hand_size_moves_as_the_core_moves_it_at_its_own_size() {
        let bytes = unity_fixture();
        let (model, live) = worn(&bytes);
        let mut live = live.unwrap();
        assert!(!live.tips.is_empty(), "the fixture's PhysBones end in tips");
        let (mut own, mut metres) = (reference(&bytes), reference(&bytes));
        let size = 0.2;
        let mut hidden = HashSet::new();
        let (mut apart, mut apart_in_metres, mut swing) = (0.0f32, 0.0f32, 0.0f32);
        let mut still = None;
        for frame in 0..360usize {
            let carried = frame.saturating_sub(120) as f32 * DELTA;
            let body = Mat4::from_translation(Vec3::new(carried, 1.0, 0.0)) * Mat4::from_scale(Vec3::splat(size));
            let mut pose = model.rest();
            live.step(&model, &mut pose, body, &[], Inputs::default(), DELTA, &mut hidden);
            own.follow(&live.given, Vec3::new(carried, 1.0, 0.0) / size, Quat::IDENTITY, DELTA);
            metres.follow(&live.given, Vec3::new(carried, 1.0 / size, 0.0), Quat::IDENTITY, DELTA);
            apart = apart.max(parted(&live, &own));
            apart_in_metres = apart_in_metres.max(parted(&live, &metres));
            let places = live.tip_places();
            let from = still.get_or_insert_with(|| places.clone());
            if frame >= 120 {
                swing = swing.max(places.iter().zip(from.iter()).zip(&live.tips).map(|((at, from), tip)| at.distance(*from) / tip.length).fold(0.0, f32::max));
            } else {
                *from = places;
            }
        }
        assert!(apart < 1e-4, "a tip of the figure carried at 1 m/s at a fifth of its size parts from the core's carried at 5 m/s full size by {apart} of its chain");
        assert!(swing > 0.01, "setting off swings a tip: {swing}");
        assert!(apart_in_metres > 0.01, "carried at 1 m/s full size the core swings its tips otherwise, by {apart_in_metres}, so the comparison tells the two scales apart");
    }

    #[test]
    fn a_humanoid_bone_the_overlay_poses_is_drawn_where_it_posed_it() {
        let bytes = unity_fixture();
        let (model, live) = worn(&bytes);
        let mut live = live.unwrap();
        let mut standing = model.standing();
        let raised = Quat::from_rotation_z(1.2);
        standing.rotations.set(crate::vrm::Bone::named("rightUpperArm").unwrap(), raised);
        let posed = model.pose(&standing);
        let wanted = model.worlds(&posed);
        let arm = *live.posed.iter().find(|&&node| (wanted[node].w_axis - model.worlds(&model.rest())[node].w_axis).length() > 1e-3).expect("raising an upper arm moves a bone below it");
        let mut hidden = HashSet::new();
        for _ in 0..3 {
            let mut pose = posed.clone();
            live.step(&model, &mut pose, Mat4::IDENTITY, &[], Inputs::default(), DELTA, &mut hidden);
            let drawn = model.worlds(&pose);
            assert!((drawn[arm].w_axis - wanted[arm].w_axis).length() < 1e-4, "node {arm} is drawn at {} where the overlay posed it at {}", drawn[arm].w_axis, wanted[arm].w_axis);
        }
    }

    #[test]
    fn the_wearers_fingertip_pushes_a_tip_it_reaches_into() {
        let bytes = unity_fixture();
        let (model, touched) = worn(&bytes);
        let (mut touched, mut alone) = (touched.unwrap(), worn(&bytes).1.unwrap());
        let size = 0.2;
        let body = Mat4::from_scale(Vec3::splat(size));
        let mut hidden = HashSet::new();
        for _ in 0..90 {
            for evaluated in [&mut touched, &mut alone] {
                evaluated.step(&model, &mut model.rest(), body, &[], Inputs::default(), DELTA, &mut hidden);
            }
        }
        let rest = touched.tip_places();
        let (tip, at) = touched.tips.iter().zip(&rest).max_by(|a, b| a.0.length.total_cmp(&b.0.length)).unwrap();
        let reach = tip.length * size * 0.3;
        let finger = [Hand { name: crate::mover::FINGERTIP, balls: vec![Ball { center: body.transform_point3(*at) + Vec3::new(0.0, 0.0, reach * 0.5), radius: reach }] }];
        let mut nearest = f32::INFINITY;
        for _ in 0..30 {
            let reach = touched.step(&model, &mut model.rest(), body, &finger, Inputs::default(), DELTA, &mut hidden);
            nearest = nearest.min(reach[0].gap);
            alone.step(&model, &mut model.rest(), body, &[], Inputs::default(), DELTA, &mut hidden);
        }
        assert!(nearest < 0.0, "the fingertip's reach says it touched: {nearest}");
        assert!(parted(&touched, &alone) > 0.05, "a fingertip reaching into a tip moves its chain: {}", parted(&touched, &alone));
    }

    #[test]
    fn a_controller_drives_the_contact_receiver_it_reaches() {
        let mut avatar = avatar_core::read(&unity_fixture()).unwrap();
        let receiver = &mut avatar.model.contacts.receivers[0];
        receiver.collision_tags = vec!["HandR".into()];
        (receiver.allow_self, receiver.allow_others) = (false, true);
        let (node, position, parameter) = (receiver.node.0 as usize, receiver.position, receiver.parameter.clone());
        let (model, live) = worn(&avatar_core::write(&avatar).unwrap());
        let mut live = live.unwrap();
        let size = 0.2;
        let body = Mat4::from_translation(Vec3::new(1.0, 2.0, 3.0)) * Mat4::from_scale(Vec3::splat(size));
        let mut hidden = HashSet::new();
        // The hand lies along X from `end`, in the figure's own metres, so only its near end reaches the receiver.
        let mut read = |hand: Option<(&'static str, Vec3)>| {
            let hands: Vec<Hand> = hand.map(|(name, end)| Hand { name, balls: [end, end + Vec3::X].map(|center| Ball { center: body.transform_point3(center), radius: 0.02 * size }).into() }).into_iter().collect();
            for _ in 0..5 {
                live.step(&model, &mut model.rest(), body, &hands, Inputs::default(), DELTA, &mut hidden);
            }
            (live.evaluator.animator().get(&parameter).unwrap(), vec3(live.evaluator.output().space[node].point(position.into())))
        };
        let (alone, at) = read(None);
        let (touched, _) = read(Some(("right controller", at + Vec3::X * 0.1)));
        let (untagged, _) = read(Some(("left controller", at + Vec3::X * 0.1)));
        let (beside, _) = read(Some(("right controller", at + Vec3::Y * 0.3)));
        assert!((touched - 0.6).abs() < 0.01, "a ball of 0.02 m, 0.1 m from the centre of a receiver of 0.2 m, reaches 0.12 m into it: {touched}");
        assert_eq!([alone, untagged, beside], [0.0; 3], "no hand, a hand without its tag, a hand 0.3 m off");
    }

    #[test]
    fn a_playing_clip_drives_its_animator_parameter() {
        let (model, live) = worn(&unity_fixture());
        let mut live = live.unwrap();
        let mut hidden = HashSet::new();
        let mut driven = |frames: usize| {
            for _ in 0..frames {
                live.step(&model, &mut model.rest(), Mat4::IDENTITY, &[], Inputs::default(), DELTA, &mut hidden);
            }
            // A clip writes its own controller's parameter, which `get` does not read.
            live.evaluator.animator().curve_parameters().into_iter().flatten().find(|(name, _)| name == "Driven").unwrap().1
        };
        let (start, peak) = (driven(1), driven((1.0 / DELTA).round() as usize));
        assert!(start < 0.1 && peak > 0.95, "the fixture's clip takes it from 0 to 1 in its first second: {start}, {peak}");
    }

    #[test]
    fn every_ball_of_a_controller_pushes_as_a_fingertip_there_does() {
        let bytes = unity_fixture();
        let (model, probe) = worn(&bytes);
        let mut probe = probe.unwrap();
        let mut hidden = HashSet::new();
        let mut settled = |evaluated: &mut Evaluated, hands: &[Hand], frames: usize| {
            let mut reach = Vec::new();
            for _ in 0..frames {
                reach = evaluated.step(&model, &mut model.rest(), Mat4::IDENTITY, hands, Inputs::default(), DELTA, &mut hidden);
            }
            reach
        };
        settled(&mut probe, &[], 90);
        let (tip, at) = probe.tips.iter().zip(probe.tip_places()).max_by(|a, b| a.0.length.total_cmp(&b.0.length)).unwrap();
        let radius = tip.length * 0.3;
        let ball = |center: Vec3| Ball { center, radius };
        let (inside, away) = (ball(at + Vec3::Z * radius * 0.5), ball(at + Vec3::splat(9.0)));
        let mut clear = worn(&bytes).1.unwrap();
        settled(&mut clear, &[], 121);
        let mut pushed = |balls: Vec<Ball>, name: &'static str| {
            let mut evaluated = worn(&bytes).1.unwrap();
            settled(&mut evaluated, &[], 90);
            let hands = [Hand { name, balls }];
            assert!(settled(&mut evaluated, &hands, 1)[0].gap < 0.0, "{name} reaches into the tip");
            settled(&mut evaluated, &hands, 30);
            evaluated
        };
        let finger = pushed(vec![inside], crate::mover::FINGERTIP);
        let controller = pushed(vec![away, inside], "right controller");
        assert!(parted(&finger, &clear) > 0.05, "the push moves the chain: {}", parted(&finger, &clear));
        assert!(parted(&finger, &controller) < 1e-3, "the second ball pushes as the fingertip does: {}", parted(&finger, &controller));
    }

    #[test]
    fn a_ball_far_the_frame_before_pushes_the_frame_it_arrives() {
        let bytes = unity_fixture();
        let (model, probe) = worn(&bytes);
        let mut probe = probe.unwrap();
        let mut hidden = HashSet::new();
        let mut frame = |evaluated: &mut Evaluated, body: Vec3, hands: &[Hand]| {
            evaluated.step(&model, &mut model.rest(), Mat4::from_translation(body), hands, Inputs::default(), DELTA, &mut hidden);
        };
        (0..90).for_each(|_| frame(&mut probe, Vec3::ZERO, &[]));
        let (tip, at) = probe.tips.iter().zip(probe.tip_places()).max_by(|a, b| a.0.length.total_cmp(&b.0.length)).unwrap();
        let radius = tip.length * 0.3;
        let away = Vec3::Z * (radius * 2.0 + 4.0 * STIR);
        for (ball, body) in [(away, Vec3::ZERO), (Vec3::ZERO, -away)] {
            let mut arrive = |pushing: bool, culling: bool| {
                let mut evaluated = worn(&bytes).1.unwrap();
                (0..90).for_each(|_| frame(&mut evaluated, body, &[]));
                for (ball, body) in [(ball, body), (ball, body), (Vec3::ZERO, Vec3::ZERO)] {
                    if !culling {
                        evaluated.clear.clear();
                    }
                    let balls = vec![Ball { center: at + Vec3::Z * radius * 0.5 + ball, radius }];
                    let hand = [Hand { name: "right controller", balls }];
                    frame(&mut evaluated, body, if pushing { &hand } else { &[] });
                }
                evaluated
            };
            let (alone, all, culled) = (arrive(false, true), arrive(true, false), arrive(true, true));
            let pushed = parted(&all, &alone);
            assert!(pushed > 0.01, "the ball pushes the chain: {pushed}");
            assert!(parted(&culled, &all) < pushed / 4.0, "culled {} of a push of {pushed}", parted(&culled, &all));
        }
    }

    #[test]
    fn the_viseme_it_hears_opens_by_the_mouths_level_and_the_others_stay_shut() {
        let bytes = unity_fixture();
        let (model, live) = worn(&bytes);
        let mut live = live.unwrap();
        let named: Vec<(usize, (usize, usize))> = live.visemes.iter().enumerate().skip(1).filter_map(|(viseme, target)| Some((viseme, (*target)?))).collect();
        assert!(named.len() > 1, "the fixture's descriptor names more visemes than aa");
        let mut hidden = HashSet::new();
        let mut weights = |mouth: f32, viseme: usize| {
            let mut pose = model.rest();
            for _ in 0..3 {
                pose = model.rest();
                live.step(&model, &mut pose, Mat4::IDENTITY, &[], Inputs { mouth, viseme, ..Inputs::default() }, DELTA, &mut hidden);
            }
            named.iter().map(|&(viseme, (mesh, target))| (viseme, pose.weights[mesh][target])).collect::<Vec<_>>()
        };
        for &(shown, _) in &named {
            for (viseme, weight) in weights(0.4, shown) {
                let expected = if viseme == shown { 0.4 } else { 0.0 };
                assert!((weight - expected).abs() < 1e-5, "{} shown at 0.4 leaves {} at {weight}", voice_core::viseme::NAMES[shown], voice_core::viseme::NAMES[viseme]);
            }
            assert!(weights(0.0, shown).iter().all(|&(_, weight)| weight == 0.0), "a closed mouth closes {}", voice_core::viseme::NAMES[shown]);
        }
    }

    #[test]
    fn each_gesture_the_figure_makes_shows_the_face_the_evaluator_shows_for_it() {
        let bytes = unity_fixture();
        let (model, _) = worn(&bytes);
        let mut hidden = HashSet::new();
        for gesture in [Gesture::Fist, Gesture::HandOpen, Gesture::FingerPoint, Gesture::Victory, Gesture::RockNRoll, Gesture::HandGun, Gesture::ThumbsUp] {
            let mut live = worn(&bytes).1.unwrap();
            let mut set = reference(&bytes);
            let inputs = Inputs { gestures: [(gesture, 0.8), (Gesture::Neutral, 0.0)], ..Inputs::default() };
            for _ in 0..45 {
                live.step(&model, &mut model.rest(), Mat4::IDENTITY, &[], inputs, DELTA, &mut hidden);
                // A host sets its inputs every frame, over what a behaviour wrote to them.
                set.evaluator.set_builtin("GestureLeft", gesture.value());
                set.evaluator.set_builtin("GestureLeftWeight", 0.8);
                set.follow(&live.given, Vec3::ZERO, Quat::IDENTITY, DELTA);
            }
            let faces = |evaluated: &Evaluated| evaluated.evaluator.output().blendshapes.iter().map(|(_, name, weight)| (name.clone(), *weight)).collect::<Vec<_>>();
            assert_eq!(faces(&live), faces(&set), "{gesture:?}");
            assert!(faces(&live).iter().any(|(_, weight)| *weight > 50.0), "{gesture:?} shows a face");
        }
    }

    #[test]
    fn the_figure_carried_reads_its_velocity_at_its_own_scale_in_vr() {
        let bytes = unity_fixture();
        let (model, live) = worn(&bytes);
        let mut live = live.unwrap();
        let mut hidden = HashSet::new();
        let size = 0.2;
        for frame in 0..90 {
            let body = Mat4::from_translation(Vec3::new(0.0, 1.0, frame as f32 * DELTA)) * Mat4::from_scale(Vec3::splat(size));
            live.step(&model, &mut model.rest(), body, &[], Inputs::default(), DELTA, &mut hidden);
        }
        let read = |live: &Evaluated, name: &str| live.evaluator.animator().builtin(name).unwrap();
        assert!((read(&live, "VelocityZ") - 1.0 / size).abs() < 0.05, "carried ahead at 1 m/s at a fifth of its size moves it 5 of its own metres a second: {}", read(&live, "VelocityZ"));
        assert_eq!((read(&live, "VelocityX"), read(&live, "AngularY"), read(&live, "VRMode")), (0.0, 0.0, 1.0));
        let held_up = Mat4::from_translation(Vec3::new(0.0, 1.0, 89.0 * DELTA + 0.5)) * Mat4::from_scale(Vec3::splat(size));
        live.step(&model, &mut model.rest(), held_up, &[], Inputs { elapsed: Some(0.5), ..Inputs::default() }, 0.05, &mut hidden);
        assert!((read(&live, "VelocityZ") - 1.0 / size).abs() < 0.05, "a frame held up half a second divides its motion by the half second: {}", read(&live, "VelocityZ"));
        live.lose_track();
        let far = Mat4::from_translation(Vec3::new(3.0, 1.0, 0.0)) * Mat4::from_scale(Vec3::splat(size));
        live.step(&model, &mut model.rest(), far, &[], Inputs::default(), DELTA, &mut hidden);
        assert!(read(&live, "VelocityX").abs() < 1e-6, "summoned elsewhere it reads no leap: {}", read(&live, "VelocityX"));
    }

    #[test]
    fn the_menu_sets_the_evaluator_and_a_kept_setting_returns_on_the_next_wear() {
        use crate::vrm::expressions::Kind;
        let bytes = unity_fixture();
        let (model, live) = worn(&bytes);
        let mut live = live.unwrap();
        let menu = &model.controls.as_ref().expect("an exporter file's menu reaches the board").menu;
        let hat = menu.iter().find(|control| control.name == "Hat").unwrap();
        assert_eq!((hat.kind, hat.parameter.as_str()), (Kind::Toggle, "Hat"));
        let drawn = |live: &mut Evaluated| {
            let mut hidden = HashSet::new();
            let mut pose = model.rest();
            for _ in 0..30 {
                pose = model.rest();
                live.step(&model, &mut pose, Mat4::IDENTITY, &[], Inputs::default(), DELTA, &mut hidden);
            }
            let mut hidden: Vec<usize> = hidden.into_iter().collect();
            hidden.sort();
            (hidden, pose.weights)
        };
        let fresh = || worn(&bytes).1.unwrap();
        let before = drawn(&mut live);
        let mut toggled = fresh();
        crate::menu::operate(&mut toggled, hat, [0.5, 0.5]);
        let after = drawn(&mut toggled);
        assert_ne!(before, after, "the toggle changes what the figure draws");
        let kept = toggled.kept(&[]);
        assert_eq!(kept.parameters.get("Hat"), Some(&hat.value));
        let mut again = fresh();
        again.restore(&kept);
        assert_eq!(drawn(&mut again), after, "worn again with the kept setting");
        let mut reset = fresh();
        crate::menu::operate(&mut reset, hat, [0.5, 0.5]);
        let mut board = menu_board(&model);
        press_button(&mut board, &mut reset, crate::board::Press::Defaults);
        assert_eq!(drawn(&mut reset), before, "the defaults return to the file's values");
        let mut every = fresh();
        for (name, value) in every.defaults.clone() {
            crate::vrm::expressions::Parameters::set(&mut every, &name, if value == 0.0 { 1.0 } else { 0.0 });
        }
        assert!(every.parameters().ne(fresh().parameters()));
        crate::vrm::expressions::Parameters::reset(&mut every);
        assert!(every.parameters().eq(fresh().parameters()), "each of them");
    }

    fn slot_colours(avatar: &avatar_core::Avatar, model: &Model, shown: &Shown, node: u32) -> Vec<[f32; 4]> {
        let renderer = avatar.model.renderers.iter().find(|renderer| renderer.node.0 == node).unwrap();
        renderer.materials.iter().map(|material| shown.materials.iter().find(|(at, _)| *at == material.0 as usize).map_or(&model.materials[material.0 as usize], |(_, material)| material).base).collect()
    }

    fn linear(component: usize, value: f32) -> f32 {
        if component < 3 { crate::vrm::srgb_to_linear(value) } else { value }
    }

    #[test]
    fn a_material_renderers_still_share_holds_the_last_of_their_bindings_whichever_moves() {
        use avatar_core::model::Binding;
        let bytes = unity_fixture();
        let mut last = HashSet::new();
        for still_first in [false, true] {
            let mut file = crate::vrm::core_avatar(&bytes).unwrap();
            let avatar = &mut file.model;
            let reddens = |curve: &avatar_core::model::Curve| matches!(&curve.binding, Binding::MaterialProperty { property, .. } if property == "_Color.r");
            let curve = avatar.clips.iter().find_map(|clip| clip.curves.iter().find(|curve| reddens(curve)).cloned()).expect("the fixture's clips recolour a renderer");
            let Binding::MaterialProperty { node: body, .. } = curve.binding else { unreachable!() };
            let material = avatar.renderers.iter().find(|renderer| renderer.node == body).unwrap().materials[0];
            let beside = avatar.renderers.iter().position(|renderer| renderer.node != body).unwrap();
            avatar.renderers[beside].materials = vec![material];
            let mut still = curve;
            still.binding = Binding::MaterialProperty { node: avatar.renderers[beside].node, property: "_Color.r".into() };
            still.curve.keys.iter_mut().for_each(|key| (key.value, key.in_tangent, key.out_tangent) = (0.25, 0.0, 0.0));
            for clip in avatar.clips.iter_mut().filter(|clip| clip.curves.iter().any(reddens)) {
                clip.curves.insert(if still_first { 0 } else { clip.curves.len() }, still.clone());
            }
            let (model, whole) = worn(&bytes);
            let moved = whole.unwrap().targets.styles;
            let mut styles = vec![moved[0].1.clone(); file.model.materials.len()];
            moved.into_iter().for_each(|(at, style)| styles[at] = style);
            // Built from the edited record as it is: a file read has its shared materials parted.
            let mut live = Evaluated::new(&file, styles, model.humanoid.iter().map(|(_, node)| node)).unwrap();
            for hue in [0.0, 0.5, 1.0] {
                live.evaluator.set("Hue", hue);
                for _ in 0..90 {
                    live.step(&model, &mut model.rest(), Mat4::IDENTITY, &[], Inputs::default(), DELTA, &mut HashSet::new());
                }
                let reds: Vec<(u32, f32)> = live.evaluator.output().materials.iter().filter(|(_, bound, _)| bound == "_Color.r").map(|(node, _, value)| (*node, *value)).collect();
                let &(node, red) = reds.last().unwrap();
                last.insert(node == body.0);
                let drawn = live.targets.shown.materials.iter().find(|(at, _)| *at == material.0 as usize).unwrap().1.base[0];
                assert!((drawn - linear(0, red)).abs() < 1e-3, "at hue {hue} it draws {drawn} of {reds:?}");
            }
        }
        assert_eq!(last.len(), 2, "the moving binding comes first in one figure and last in the other");
    }

    #[test]
    fn an_outline_is_drawn_only_where_a_material_or_a_clip_gives_it_width() {
        use avatar_core::model::{Binding, MaterialProperty::Float, ShaderFamily};
        let hull = |enabled: f32, clip: Option<f32>| {
            let mut avatar = avatar_core::read(&unity_fixture()).unwrap();
            let renderer = &avatar.model.renderers[0];
            let (node, at) = (renderer.node, renderer.materials[0].0 as usize);
            let record = &mut avatar.model.materials[at];
            (record.shader, record.shader_name) = (ShaderFamily::Poiyomi, ".poiyomi/Poiyomi Toon".into());
            record.declared.extend([("_EnableOutlines".to_owned(), Float(enabled)), ("_LineWidth".to_owned(), Float(1.0))]);
            if let Some(value) = clip {
                let mut curve = avatar.model.clips.iter().flat_map(|clip| &clip.curves).find(|curve| matches!(curve.binding, Binding::MaterialProperty { .. })).expect("the fixture's clips move a material").clone();
                curve.binding = Binding::MaterialProperty { node, property: "_EnableOutlines".into() };
                curve.curve.keys.iter_mut().for_each(|key| key.value = value);
                avatar.model.clips[0].curves.push(curve);
            }
            worn(&avatar_core::write(&avatar).unwrap()).0.materials[at].outline.is_some()
        };
        assert!(hull(1.0, None));
        assert!(!hull(0.0, None), "one switched off costs no hull");
        assert!(hull(0.0, Some(1.0)), "unless a clip switches it on");
        assert!(!hull(0.0, Some(0.0)));
    }

    #[test]
    fn a_clips_colour_draws_as_it_is_on_every_material_of_its_renderer_alone() {
        use avatar_core::model::{Binding, MaterialProperty};
        let recolours = |avatar: &avatar_core::Avatar| {
            avatar.model.clips.iter().flat_map(|clip| &clip.curves).find_map(|curve| match &curve.binding {
                Binding::MaterialProperty { node, property } if property.starts_with("_Color.") => Some(node.0),
                _ => None,
            }).expect("the fixture's clips recolour a renderer")
        };
        let mut avatar = avatar_core::read(&unity_fixture()).unwrap();
        let body = recolours(&avatar);
        let slots = avatar.model.renderers.iter().find(|renderer| renderer.node.0 == body).unwrap().materials.clone();
        assert!(slots.len() > 1 && avatar.model.materials[slots[0].0 as usize].declared["_Color"] != avatar.model.materials[slots[1].0 as usize].declared["_Color"], "its materials differ in colour");
        let beside = avatar.model.renderers.iter().position(|renderer| renderer.node.0 != body).unwrap();
        avatar.model.renderers[beside].materials[0] = slots[0];
        let beside = avatar.model.renderers[beside].node;
        let bytes = avatar_core::write(&avatar).unwrap();
        let shared = crate::vrm::core_avatar(&bytes).unwrap();
        let MaterialProperty::Color(authored) = avatar.model.materials[slots[0].0 as usize].declared["_Color"] else { panic!("a colour") };
        let authored: [f32; 4] = std::array::from_fn(|at| linear(at, authored[at]));

        let (model, live) = worn(&bytes);
        let mut live = live.unwrap();
        let of = |evaluated: &Evaluated, node: u32| -> [f32; 4] {
            let mut colour = [0.0; 4];
            for (at, bound, value) in &evaluated.evaluator.output().materials {
                if let (true, ("_Color", Some(component))) = (*at == node, material_channel(bound)) {
                    colour[component] = linear(component, *value);
                }
            }
            colour
        };
        let near = |a: [f32; 4], b: [f32; 4]| a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-3);
        let mut hidden = HashSet::new();
        let mut seen = Vec::new();
        for hue in [None, Some(0.0), Some(0.5), Some(1.0)] {
            if let Some(hue) = hue {
                live.evaluator.set("Hue", hue);
            }
            for _ in 0..if hue.is_none() { 1 } else { 90 } {
                live.step(&model, &mut model.rest(), Mat4::IDENTITY, &[], Inputs::default(), DELTA, &mut hidden);
            }
            let clip = of(&live, body);
            if hue.is_none() {
                assert!(slot_colours(&shared, &model, &Shown::default(), body).iter().all(|&drawn| near(drawn, clip)), "before any clip moves it, it draws as its animator holds it at rest");
            }
            for drawn in slot_colours(&shared, &model, &live.targets.shown, body) {
                assert!(near(drawn, clip), "at {hue:?} a material draws {drawn:?} where the clip sets {clip:?}");
            }
            let other = slot_colours(&shared, &model, &live.targets.shown, beside.0)[0];
            assert!(near(other, authored), "at {hue:?} another renderer of the same material draws {other:?}, authored {authored:?}");
            seen.push(clip);
        }
        assert!(!near(seen[1], seen[2]), "the radial changes the colour: {seen:?}");
    }

    #[test]
    fn a_radial_that_recolours_shows_the_hues_it_sweeps_and_one_that_does_not_has_no_strip() {
        let avatar = avatar_core::read(&unity_fixture()).unwrap();
        let strips = swatches(&avatar, 6).unwrap();
        let hue = &strips["Hue"];
        let reddest = |colour: &[u8; 4]| colour[0] as i32 - colour[1].max(colour[2]) as i32;
        let greenest = |colour: &[u8; 4]| colour[1] as i32 - colour[0].max(colour[2]) as i32;
        let bluest = |colour: &[u8; 4]| colour[2] as i32 - colour[0].max(colour[1]) as i32;
        assert!(reddest(&hue[0]) > 0 && greenest(&hue[2]) > 0 && bluest(&hue[4]) > 0, "red, then green, then blue along the bar: {hue:?}");
        assert!(hue.iter().all(|colour| colour[..3].iter().any(|&channel| channel == 255)), "a tint brighter than white keeps its hue: {hue:?}");
        assert!(!strips.contains_key("Smile"), "a radial that moves only a face has no strip");
    }

    /// The fixture with only `saved` among its expression parameters marked saved.
    fn fixture_saving(saved: &[&str]) -> Vec<u8> {
        let mut avatar = avatar_core::read(&unity_fixture()).unwrap();
        for parameter in &mut avatar.model.parameters {
            parameter.saved = saved.contains(&parameter.name.as_str());
        }
        avatar_core::write(&avatar).unwrap()
    }

    /// A board showing `model`'s menu at its first page.
    fn menu_board(model: &Model) -> crate::board::Board {
        let menu = model.controls.as_ref().expect("an exporter file's menu reaches the board").menu.clone();
        let mut board = crate::board::Board::new(1, 0);
        board.wear(Some((menu, Vec::new(), HashMap::new())), HashMap::new());
        board.toggle_menu();
        board
    }

    fn page_index(board: &crate::board::Board, name: &str) -> usize {
        (0..).take_while(|&index| board.spot(crate::board::Press::Control(index), [0.5; 2]).is_some()).find(|&index| board.page_control(index).is_some_and(|control| control.name == name)).unwrap_or_else(|| panic!("{name} on the page"))
    }

    /// The tip at `depth` in front of the face, `at` across and up the open page's control named `name`, worked into
    /// `live` as the host works it.
    fn tip(board: &mut crate::board::Board, live: &mut Evaluated, name: &str, at: [f32; 2], depth: f32) -> bool {
        let index = page_index(board, name);
        let [x, y] = board.spot(crate::board::Press::Control(index), at).unwrap();
        let touch = board.touch(Some([x, y, depth]));
        board.work(&touch, live);
        touch.press.is_some()
    }

    /// The tip coming in from in front onto `at` along the control `name` and through its face.
    fn press(board: &mut crate::board::Board, live: &mut Evaluated, name: &str, at: [f32; 2]) {
        let pressed = [0.05, 0.03, 0.01, 0.0].into_iter().any(|depth| tip(board, live, name, at, depth));
        assert!(pressed, "{name} pressed");
    }

    /// The tip coming in from in front onto a button of the board that is no control of the menu, and drawing back.
    fn press_button(board: &mut crate::board::Board, live: &mut Evaluated, button: crate::board::Press) {
        let [x, y] = board.spot(button, [0.5; 2]).unwrap();
        for depth in [0.05, 0.0, 0.05] {
            let touch = board.touch(Some([x, y, depth]));
            board.work(&touch, live);
        }
    }

    fn draw_back(board: &mut crate::board::Board, live: &mut Evaluated) {
        let touch = board.touch(None);
        board.work(&touch, live);
    }

    #[test]
    fn a_radial_dragged_along_its_bar_sets_its_parameter_continuously() {
        use crate::vrm::expressions::Parameters;
        let bytes = unity_fixture();
        let (model, live) = worn(&bytes);
        let mut live = live.unwrap();
        let mut board = menu_board(&model);
        press(&mut board, &mut live, "Smile", [0.0, 0.5]);
        let mut values = vec![live.get("Smile")];
        for step in 0..=300 {
            tip(&mut board, &mut live, "Smile", [step as f32 / 300.0, 0.5], -0.01);
            values.push(live.get("Smile"));
        }
        draw_back(&mut board, &mut live);
        assert!(values.windows(2).all(|pair| pair[1] >= pair[0]), "the value follows the tip along the bar");
        assert!(values[0] == 0.0 && (live.get("Smile") - 1.0).abs() < 1e-4, "from its start to its end, kept on letting go: {values:?}");
        let mut distinct: Vec<u32> = values.iter().map(|value| value.to_bits()).collect();
        distinct.dedup();
        assert!(distinct.len() >= 100, "a sweep sets {} distinct values", distinct.len());
    }

    #[test]
    fn each_toggle_button_and_puppet_on_the_fixture_sets_what_its_menu_entry_names() {
        use crate::vrm::expressions::Parameters;
        let bytes = unity_fixture();
        let (model, live) = worn(&bytes);
        let mut live = live.unwrap();
        let mut board = menu_board(&model);
        let mut hidden = HashSet::new();
        let read = |live: &Evaluated, names: &[&str]| names.iter().map(|name| (live.get(name) * 1e4).round() / 1e4).collect::<Vec<_>>();

        press(&mut board, &mut live, "Outfit Tint", [0.5; 2]);
        draw_back(&mut board, &mut live);
        assert_eq!(live.get("Outfit"), 2.0, "a choice sets its value");
        press(&mut board, &mut live, "Outfit Red", [0.5; 2]);
        draw_back(&mut board, &mut live);
        assert_eq!(live.get("Outfit"), 1.0, "another choice of the same parameter replaces it");
        press(&mut board, &mut live, "Outfit Red", [0.5; 2]);
        draw_back(&mut board, &mut live);
        assert_eq!(live.get("Outfit"), 0.0, "the current choice pressed again turns off");

        press(&mut board, &mut live, "Wave", [0.5; 2]);
        for frame in 0..180 {
            tip(&mut board, &mut live, "Wave", [0.5; 2], -0.005);
            live.step(&model, &mut model.rest(), Mat4::IDENTITY, &[], Inputs::default(), DELTA, &mut hidden);
            assert_eq!(live.get("Wave"), 1.0, "a button holds its parameter while pressed, frame {frame}");
        }
        draw_back(&mut board, &mut live);
        assert_eq!(live.get("Wave"), 0.0, "and lets it go on drawing back");

        press(&mut board, &mut live, "Puppets", [0.5; 2]);
        draw_back(&mut board, &mut live);
        assert_eq!(live.get("InPuppets"), 1.0, "the open submenu holds its parameter");
        let lean = ["PuppetX", "PuppetY"];
        press(&mut board, &mut live, "Lean", [0.5, 1.0]);
        assert_eq!(read(&live, &lean), [0.0, 1.0], "a two-axis pad pressed at its top");
        for (at, expected) in [([1.0, 0.5], [1.0, 0.0]), ([0.5, 0.0], [0.0, -1.0]), ([0.0, 0.5], [-1.0, 0.0])] {
            tip(&mut board, &mut live, "Lean", at, -0.01);
            assert_eq!(read(&live, &lean), expected, "dragged to {at:?}");
        }
        draw_back(&mut board, &mut live);
        let blend = ["Up", "Right", "Down", "Left"];
        press(&mut board, &mut live, "Blend", [0.5, 1.0]);
        assert_eq!(read(&live, &blend), [1.0, 0.0, 0.0, 0.0], "a four-axis pad pressed at its top");
        for (at, expected) in [([1.0, 0.5], [0.0, 1.0, 0.0, 0.0]), ([0.5, 0.0], [0.0, 0.0, 1.0, 0.0]), ([0.0, 0.5], [0.0, 0.0, 0.0, 1.0])] {
            tip(&mut board, &mut live, "Blend", at, -0.01);
            assert_eq!(read(&live, &blend), expected, "dragged to {at:?}");
        }
        draw_back(&mut board, &mut live);
        press(&mut board, &mut live, "Dial", [0.75, 0.5]);
        draw_back(&mut board, &mut live);
        assert_eq!(read(&live, &["Dial"]), [0.75], "a radial in a submenu");
        press_button(&mut board, &mut live, crate::board::Press::Back);
        assert_eq!(live.get("InPuppets"), 0.0, "leaving the submenu lets its parameter go");
        let own = crate::vrm::expressions::Control { name: "Own".to_owned(), kind: crate::vrm::expressions::Kind::Radial, parameter: "Swap".to_owned(), value: 1.0, axes: vec!["Dial".to_owned()], controls: Vec::new(), icon: None };
        crate::menu::operate(&mut live, &own, [0.3, 0.5]);
        assert_eq!(read(&live, &["Swap", "Dial"]), [1.0, 0.3], "a puppet with a parameter of its own sets it while held");
        crate::menu::release(&mut live, &own);
        assert_eq!(read(&live, &["Swap", "Dial"]), [0.0, 0.3], "and lets only that go");
    }

    #[test]
    fn a_saved_parameter_only_a_driver_sets_survives_a_restart_and_an_unsaved_one_does_not() {
        use crate::vrm::expressions::{Configuration, Parameters};
        let bytes = fixture_saving(&["Hat", "Counter", "Wave"]);
        let (model, live) = worn(&bytes);
        let mut live = live.unwrap();
        fn named(controls: &[crate::vrm::expressions::Control], parameter: &str) -> bool {
            controls.iter().any(|control| control.parameter == parameter || control.axes.iter().any(|axis| axis == parameter) || named(&control.controls, parameter))
        }
        let menu = &model.controls.as_ref().unwrap().menu;
        assert!(!named(menu, "Counter") && !named(menu, "Setter"), "no control sets them: only the animator's drivers do");
        let mut board = menu_board(&model);
        let mut hidden = HashSet::new();
        press(&mut board, &mut live, "Wave", [0.5; 2]);
        for _ in 0..90 {
            tip(&mut board, &mut live, "Wave", [0.5; 2], -0.005);
            live.step(&model, &mut model.rest(), Mat4::IDENTITY, &[], Inputs::default(), DELTA, &mut hidden);
        }
        assert_eq!((live.get("Wave"), live.kept(&board.momentary()).parameters["Wave"]), (1.0, 0.0), "a saved button kept while held is kept as letting go leaves it");
        draw_back(&mut board, &mut live);
        for _ in 0..90 {
            live.step(&model, &mut model.rest(), Mat4::IDENTITY, &[], Inputs::default(), DELTA, &mut hidden);
        }
        let counted = live.get("Counter");
        assert!(counted >= 1.0 && live.get("Setter") == 1.0, "waving drives both: Counter {counted}, Setter {}", live.get("Setter"));
        let kept = live.kept(&[]);
        assert_eq!(kept.parameters, BTreeMap::from([("Counter".to_owned(), counted), ("Hat".to_owned(), 0.0), ("Wave".to_owned(), 0.0)]), "only what the avatar saves");

        let directory = std::env::temp_dir().join(format!("voice-vr-saved-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let _ = std::fs::remove_file(directory.join("menus.json"));
        crate::settings::Settings::read(&directory).keep("fixture", kept).unwrap();
        let mut again = worn(&bytes).1.unwrap();
        again.restore(&crate::settings::Settings::read(&directory).of("fixture"));
        assert_eq!((again.get("Counter"), again.get("Setter")), (counted, 0.0), "worn again after a restart");
        again.restore(&Configuration { parameters: BTreeMap::from([("Setter".to_owned(), 1.0)]) });
        assert_eq!(again.get("Setter"), 0.0, "a kept value of a parameter the avatar does not save is not restored");
        let _ = std::fs::remove_dir_all(&directory);
    }
}
