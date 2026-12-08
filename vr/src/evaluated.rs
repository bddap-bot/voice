//! An exporter file moved by avatar-core's evaluator: what the overlay gives it each frame, and how its output reaches
//! the drawn figure. `voice-vr reference` lays a replay's output over its figure through the same `Targets`.

use std::collections::HashMap;

use avatar_core::contacts::Sender;
use avatar_core::evaluate::{Evaluator, Input};
use avatar_core::model::{ContactShape, LipSync, MaterialProperty};
use avatar_core::physbones::{HandCollider, Toucher, Transform};
use glam::{Mat4, Quat, Vec3};

use crate::vrm::spring::{Hand, Reach};
use crate::vrm::{Material, Model, Pose};

/// The descriptor's viseme order puts `aa` here.
const AA: f32 = 10.0;
/// The host's name for the wearer, whose controllers and fingertip touch the figure as another player's hands do.
const WEARER: u64 = 1;
/// The wearer's hands the figure feels, each named across frames by its place here, with its contact tags.
const HANDS: [(&str, &[&str]); 3] = [("left controller", crate::vrm::contact::HAND[0]), ("right controller", crate::vrm::contact::HAND[1]), (crate::FINGERTIP, crate::vrm::contact::FINGER)];

/// Where a PhysBone chain ends, as the core's replay places its tips, with the chain's length to it from its root at
/// rest.
pub struct Tip {
    pub node: usize,
    pub at: Vec3,
    pub length: f32,
}

enum Bound {
    /// A `_Color` component the material was built with at `from`, linear: a colour baked into its albedo is scaled by
    /// the animated one over it.
    Colour { at: usize, from: f32 },
    Cutoff,
}

pub struct Targets {
    shapes: Vec<Option<(usize, usize)>>,
    materials: Vec<Vec<(usize, Bound)>>,
}

impl Targets {
    /// `built` holds the material records as the figure's materials were built from them.
    pub fn new(avatar: &avatar_core::Avatar, evaluator: &Evaluator, built: &[avatar_core::model::Material]) -> Targets {
        let output = evaluator.output();
        let shapes = output.blendshapes.iter().map(|(node, name, _)| morph_target(avatar, *node as usize, name)).collect();
        let materials = output
            .materials
            .iter()
            .map(|(node, bound, _)| {
                let (name, component) = crate::vrm::material_records::component(bound);
                let slots = avatar.model.renderers.iter().filter(|renderer| renderer.node.0 == *node).flat_map(|renderer| renderer.materials.iter().map(|material| material.0 as usize));
                slots
                    .filter_map(|material| match (name, component, built.get(material)?.declared.get(name)?) {
                        ("_Color", Some(at), MaterialProperty::Color(colour)) => Some((material, Bound::Colour { at, from: linear(at, colour[at]) })),
                        ("_Cutoff", None, MaterialProperty::Float(_)) => Some((material, Bound::Cutoff)),
                        _ => None,
                    })
                    .collect()
            })
            .collect();
        Targets { shapes, materials }
    }

    /// Lays `evaluator`'s last frame over the figure: every node's local transform and each bound blendshape's weight
    /// on `pose`, and the renderer nodes it does not show as `hidden`. Returns each of the figure's `materials` a clip
    /// moves, with the colour and cutoff it gives it.
    pub fn apply(&self, evaluator: &Evaluator, materials: &[Material], pose: &mut Pose, hidden: &mut std::collections::HashSet<usize>) -> Vec<(usize, Material)> {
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
        let mut moved: Vec<(usize, Material)> = Vec::new();
        for ((_, _, value), bound) in output.materials.iter().zip(&self.materials) {
            for (material, bound) in bound {
                let Some(built) = materials.get(*material) else { continue };
                let at = moved.iter().position(|(index, _)| index == material).unwrap_or_else(|| {
                    moved.push((*material, built.clone()));
                    moved.len() - 1
                });
                let shown = &mut moved[at].1;
                match *bound {
                    Bound::Colour { at, from } => shown.base[at] = if from == 0.0 { linear(at, *value) } else { built.base[at] * linear(at, *value) / from },
                    Bound::Cutoff => {
                        if let crate::vrm::Alpha::Cutout(cutoff) = &mut shown.alpha {
                            *cutoff = *value;
                        }
                    }
                }
            }
        }
        moved
    }

    #[cfg(test)]
    pub fn all_reached(&self) -> bool {
        self.shapes.iter().all(Option::is_some)
    }
}

fn morph_target(avatar: &avatar_core::Avatar, node: usize, name: &str) -> Option<(usize, usize)> {
    let mesh = avatar.gltf["nodes"].as_array()?.get(node)?["mesh"].as_u64()? as usize;
    let target = avatar.gltf["meshes"][mesh]["extras"]["targetNames"].as_array()?.iter().position(|target| target.as_str() == Some(name))?;
    (target < avatar.gltf["meshes"][mesh]["primitives"][0]["targets"].as_array()?.len()).then_some((mesh, target))
}

/// Unity hands a shader its colour properties converted from sRGB in a linear-space project; alpha is not converted.
fn linear(component: usize, value: f32) -> f32 {
    if component == 3 {
        value
    } else {
        crate::vrm::srgb_to_linear(value)
    }
}

pub struct Evaluated {
    evaluator: Evaluator,
    targets: Targets,
    /// The humanoid bones the overlay poses, parents first.
    posed: Vec<usize>,
    /// The descriptor's `aa` viseme's mesh and morph target, which the overlay's mouth level scales.
    mouth: Option<(usize, usize)>,
    pub tips: Vec<Tip>,
    /// Each PhysBone bone as a segment from one node's place to a point on another, with its chain's radius.
    bones: Vec<(usize, usize, Vec3, f32)>,
    pub given: Vec<(usize, Transform)>,
    senders: Vec<Sender>,
}

impl Evaluated {
    /// `built` holds the material records as the figure's materials were built from them; `humanoid` the nodes the
    /// overlay poses.
    pub fn new(avatar: &avatar_core::Avatar, built: &[avatar_core::model::Material], humanoid: impl Iterator<Item = usize>) -> Result<Evaluated, String> {
        let evaluator = Evaluator::new(avatar).map_err(|error| format!("the core's evaluator: {error:?}"))?;
        let nodes = avatar_core::physbones::Nodes::read(avatar).map_err(|error| format!("the core's nodes: {error:?}"))?;
        let depth = |node: usize| std::iter::successors(nodes.parent[node], |&parent| nodes.parent[parent]).count();
        let mut posed: Vec<usize> = humanoid.filter(|&node| node < nodes.parent.len()).collect();
        posed.sort_by_key(|&node| (depth(node), node));
        posed.dedup();
        let targets = Targets::new(avatar, &evaluator, built);
        let mouth = match &avatar.model.descriptor.lip_sync {
            LipSync::VisemeBlendShape { mesh, visemes } if !visemes.aa.is_empty() => morph_target(avatar, mesh.0 as usize, &visemes.aa),
            _ => None,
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
        let senders = HANDS
            .iter()
            .enumerate()
            .map(|(id, (_, tags))| Sender { id: id as u64, at: Transform::IDENTITY, shape: ContactShape::Sphere { radius: 0.0 }, position: core_vec3(Vec3::ZERO), rotation: core_quat(Quat::IDENTITY), tags: tags.iter().map(|tag| tag.to_string()).collect(), owner: Toucher::Other })
            .collect();
        Ok(Evaluated { evaluator, targets, posed, mouth, tips, bones, given: Vec::new(), senders })
    }

    /// Evaluates a frame of `delta` seconds and lays it over the figure: the overlay's own pose of the humanoid bones
    /// (its played clips, gaze and pointing) given as poses, the figure placed by `body` and moved at its own scale,
    /// the wearer's `hands` as hand colliders and contact senders there, `mouth` through the descriptor's `aa` viseme
    /// and `blink` through its eyelids. Returns how near each hand came to a PhysBone, and the materials a clip moves
    /// as `Targets::apply` does.
    #[allow(clippy::too_many_arguments)]
    pub fn step(&mut self, model: &Model, pose: &mut Pose, body: Mat4, hands: &[Hand], mouth: f32, blink: f32, delta: f32, hidden: &mut std::collections::HashSet<usize>) -> (Vec<Reach>, Vec<(usize, Material)>) {
        let worlds = model.worlds(pose);
        self.given.clear();
        self.given.extend(self.posed.iter().map(|&node| (node, transform(worlds[node]))));
        let (scale, rotation, translation) = body.to_scale_rotation_translation();
        let to_own = 1.0 / scale.x;
        let root = Transform { translation: core_vec3(translation * to_own), rotation: core_quat(rotation), scale: core_glam::Vec3::ONE };
        let mut colliders = Vec::new();
        let mut senders = Vec::new();
        for hand in hands {
            let Some(id) = HANDS.iter().position(|(name, _)| *name == hand.name) else { continue };
            let (from, to, radius) = (hand.from * to_own, hand.to * to_own, hand.radius * to_own);
            let along = to - from;
            let turn = along.try_normalize().map_or(Quat::IDENTITY, |along| Quat::from_rotation_arc(Vec3::Y, along));
            let at = Transform { translation: core_vec3((from + to) / 2.0), rotation: core_quat(turn), scale: core_glam::Vec3::ONE };
            let height = along.length() + 2.0 * radius;
            colliders.push(HandCollider { player: WEARER, part: id, at, radius, height, position: core_vec3(Vec3::ZERO), rotation: core_quat(Quat::IDENTITY) });
            let sender = &mut self.senders[id];
            (sender.at, sender.shape) = (at, if along.length() == 0.0 { ContactShape::Sphere { radius } } else { ContactShape::Capsule { radius, height } });
            senders.push(sender.clone());
        }
        self.evaluator.set_eyes(blink, 0.0);
        let speaking = mouth > 0.0 && self.mouth.is_some();
        self.evaluator.set_builtin("Viseme", if speaking { AA } else { 0.0 });
        self.evaluator.set_builtin("Voice", mouth);
        self.evaluator.evaluate(&Input { dt: delta, root, poses: &self.given, held: &[], senders: &senders, hands: &colliders, sockets: &[] });
        let moved = self.targets.apply(&self.evaluator, &model.materials, pose, hidden);
        if let (true, Some((mesh, target))) = (speaking, self.mouth) {
            pose.weights[mesh][target] *= mouth.clamp(0.0, 1.0);
        }
        (self.reach(hands, body), moved)
    }

    /// How near each of `hands` comes to a PhysBone bone the last frame left, the figure placed by `body`.
    fn reach(&self, hands: &[Hand], body: Mat4) -> Vec<Reach> {
        let space = &self.evaluator.output().space;
        let scale = body.to_scale_rotation_translation().0.x;
        let place = |node: usize, at: Vec3| body.transform_point3(vec3(space[node].point(core_vec3(at))));
        hands
            .iter()
            .map(|hand| {
                let nearest = self.bones.iter().map(|&(from, to, at, radius)| {
                    let (a, b) = crate::vrm::contact::closest(hand.from, hand.to, place(from, Vec3::ZERO), place(to, at));
                    (a.distance(b) - hand.radius - radius * space[to].scale.x.abs() * scale, to)
                });
                let (gap, node) = nearest.min_by(|a, b| a.0.total_cmp(&b.0)).map_or((f32::INFINITY, None), |(gap, node)| (gap, Some(node)));
                Reach { hand: hand.name, gap, node }
            })
            .collect()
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

    pub fn posed(&self) -> &[usize] {
        &self.posed
    }

    pub fn drive_particles(&self, particles: &mut crate::vrm::particles::Particles) {
        drive_particles(&self.evaluator, particles);
    }
}

/// Switches and sets `particles` as `evaluator`'s last frame leaves the file's particle systems.
pub fn drive_particles(evaluator: &Evaluator, particles: &mut crate::vrm::particles::Particles) {
    let output = evaluator.output();
    let parents = evaluator.parents();
    let enabled: HashMap<u32, bool> = evaluator.renderer_nodes().iter().copied().zip(output.renderers.iter().copied()).collect();
    let active = |node: u32| std::iter::successors(Some(node as usize), |&n| parents[n]).all(|n| output.active[n]);
    particles.apply_evaluated(&output.particles, &output.materials, &output.slots, active, |node| enabled.get(&node).copied().unwrap_or(false));
}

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

fn vec3(v: core_glam::Vec3) -> Vec3 {
    Vec3::from_array(v.to_array())
}

fn quat(q: core_glam::Quat) -> Quat {
    Quat::from_array(q.to_array())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const DELTA: f32 = 1.0 / 90.0;

    fn fixture() -> Vec<u8> {
        let synthetic = std::path::PathBuf::from(std::env::var("VOICE_VR_EXPORTER_FIXTURE").expect("VOICE_VR_EXPORTER_FIXTURE names avatar-core's synthetic fixture; the Nix check sets it"));
        std::fs::read(synthetic.with_file_name("unity-synthetic.glb")).unwrap()
    }

    fn reference(bytes: &[u8]) -> Evaluated {
        Evaluated::new(&avatar_core::read(bytes).unwrap(), &[], std::iter::empty()).unwrap()
    }

    /// The farthest any tip of `a` lies from the same tip of `b`, in its chain's length.
    fn parted(a: &Evaluated, b: &Evaluated) -> f32 {
        a.tip_places().iter().zip(b.tip_places()).zip(&a.tips).map(|((a, b), tip)| a.distance(b) / tip.length).fold(0.0, f32::max)
    }

    #[test]
    fn a_figure_carried_steadily_at_hand_size_moves_as_the_core_moves_it_at_its_own_size() {
        let bytes = fixture();
        let (model, live) = Model::worn(&bytes).unwrap();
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
            live.step(&model, &mut pose, body, &[], 0.0, 0.0, DELTA, &mut hidden);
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
        let bytes = fixture();
        let (model, live) = Model::worn(&bytes).unwrap();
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
            live.step(&model, &mut pose, Mat4::IDENTITY, &[], 0.0, 0.0, DELTA, &mut hidden);
            let drawn = model.worlds(&pose);
            assert!((drawn[arm].w_axis - wanted[arm].w_axis).length() < 1e-4, "node {arm} is drawn at {} where the overlay posed it at {}", drawn[arm].w_axis, wanted[arm].w_axis);
        }
    }

    #[test]
    fn the_wearers_fingertip_pushes_a_tip_it_reaches_into() {
        let bytes = fixture();
        let (model, touched) = Model::worn(&bytes).unwrap();
        let (mut touched, mut alone) = (touched.unwrap(), Model::worn(&bytes).unwrap().1.unwrap());
        let size = 0.2;
        let body = Mat4::from_scale(Vec3::splat(size));
        let mut hidden = HashSet::new();
        for _ in 0..90 {
            for evaluated in [&mut touched, &mut alone] {
                evaluated.step(&model, &mut model.rest(), body, &[], 0.0, 0.0, DELTA, &mut hidden);
            }
        }
        let rest = touched.tip_places();
        let (tip, at) = touched.tips.iter().zip(&rest).max_by(|a, b| a.0.length.total_cmp(&b.0.length)).unwrap();
        let reach = tip.length * size * 0.3;
        let finger = [Hand::sphere(crate::FINGERTIP, body.transform_point3(*at) + Vec3::new(0.0, 0.0, reach * 0.5), reach)];
        let mut nearest = f32::INFINITY;
        for _ in 0..30 {
            let (reach, _) = touched.step(&model, &mut model.rest(), body, &finger, 0.0, 0.0, DELTA, &mut hidden);
            nearest = nearest.min(reach[0].gap);
            alone.step(&model, &mut model.rest(), body, &[], 0.0, 0.0, DELTA, &mut hidden);
        }
        assert!(nearest < 0.0, "the fingertip's reach says it touched: {nearest}");
        assert!(parted(&touched, &alone) > 0.05, "a fingertip reaching into a tip moves its chain: {}", parted(&touched, &alone));
    }

    #[test]
    fn the_mouth_opens_the_descriptors_aa_viseme_by_its_level() {
        let bytes = fixture();
        let (model, live) = Model::worn(&bytes).unwrap();
        let mut live = live.unwrap();
        let (mesh, target) = live.mouth.expect("the fixture's descriptor names an aa viseme");
        let mut hidden = HashSet::new();
        let mut weight = |mouth: f32| {
            let mut pose = model.rest();
            for _ in 0..3 {
                pose = model.rest();
                live.step(&model, &mut pose, Mat4::IDENTITY, &[], mouth, 0.0, DELTA, &mut hidden);
            }
            pose.weights[mesh][target]
        };
        assert!((weight(0.4) - 0.4).abs() < 1e-5, "a mouth at 0.4 opens aa to 0.4");
        assert_eq!(weight(0.0), 0.0, "a closed mouth closes it");
    }
}
