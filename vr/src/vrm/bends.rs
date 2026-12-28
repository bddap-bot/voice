//! The meshes the core bends along a path (`Evaluator::plugs`), bent here into the vertices every drawing of the figure
//! takes.

use avatar_core::evaluate::Evaluator;
use glam::{Mat4, Vec3};

use crate::evaluated::{quat, vec3};

use super::{frame_tangent, tangent_bits, Model, Skinned, Vertex, Weights, TANGENT};

pub struct Bends {
    runs: Vec<Run>,
}

/// One primitive's vertices, which `plug` bends.
struct Run {
    plug: usize,
    node: usize,
    /// The palette's entry of the node's own space.
    joint: u16,
    first: usize,
    /// Those the last frame bent, as they are unbent.
    straight: Vec<(u32, Vertex)>,
}

impl Bends {
    pub fn new(model: &Model, skinned: &Skinned, evaluator: &Evaluator) -> Bends {
        let mut runs = Vec::new();
        for (at, plug) in evaluator.plugs().iter().enumerate() {
            let node = evaluator.renderer_nodes()[plug.renderer] as usize;
            let (Some(span), Some(mesh)) = (skinned.spans.get(&node), model.nodes[node].mesh) else { continue };
            let joint = skinned.joints.iter().position(|&(of, inverse)| of == node && inverse == Mat4::IDENTITY).expect("a drawn node's own space is in the palette") as u16;
            let mut first = span.start;
            for (slot, primitive) in model.meshes[mesh].primitives.iter().enumerate() {
                let material = model.nodes[node].slots.get(slot).copied().or(primitive.material);
                if primitive.positions.len() == plug.vertices && material.is_some_and(|material| plug.materials.contains(&(material as u32))) {
                    runs.push(Run { plug: at, node, joint, first, straight: Vec::new() });
                }
                first += primitive.positions.len();
            }
        }
        Bends { runs }
    }

    /// Morphs `skinned` to `weights` and bends it as `evaluator`'s last frame does, the model's nodes at `worlds`; the
    /// vertices that changed since the last call.
    pub fn morph(&mut self, skinned: &mut Skinned, weights: &Weights, evaluator: &Evaluator, worlds: &[Mat4]) -> Vec<u32> {
        let mut changed = Vec::new();
        for (at, vertex) in self.runs.iter_mut().flat_map(|run| run.straight.drain(..)) {
            skinned.vertices[at as usize] = vertex;
            changed.push(at);
        }
        skinned.extents.stale(&changed);
        changed.append(&mut skinned.morph(weights));
        let bends = &evaluator.output().plugs;
        if self.runs.iter().all(|run| bends[run.plug].is_none()) {
            return changed;
        }
        let palette = skinned.palette(worlds, Mat4::IDENTITY);
        let root = evaluator.root();
        let turn = quat(root.rotation).inverse();
        for run in &mut self.runs {
            let Some(bend) = &bends[run.plug] else { continue };
            let into = worlds[run.node].inverse();
            if !into.is_finite() {
                continue;
            }
            let plug = &evaluator.plugs()[run.plug];
            for (of, vertex) in skinned.vertices[run.first..][..plug.vertices].iter_mut().enumerate() {
                let Some(bent) = plug.bent(bend, of) else { continue };
                run.straight.push(((run.first + of) as u32, *vertex));
                let weight = bent.weight;
                let blended = (0..4).filter(|&at| vertex.weights[at] > 0.0).fold(Mat4::ZERO, |sum, at| sum + palette[vertex.joints[at] as usize] * vertex.weights[at]);
                // A direction the bake holds none of keeps the vertex's own.
                let toward = |own: Vec3, bent: Vec3| {
                    let (own, bent) = (blended.transform_vector3(own).normalize_or_zero(), turn * bent);
                    into.transform_vector3(if bent == Vec3::ZERO { own } else { own.lerp(bent, weight) }).normalize_or_zero()
                };
                let place = blended.transform_point3(vertex.position.into()).lerp(turn * (vec3(bent.position) - vec3(root.translation)), weight);
                vertex.normal = toward(vertex.normal.into(), vec3(bent.normal)).into();
                if let Some(tangent) = frame_tangent(vertex.frame) {
                    vertex.frame = vertex.frame & !TANGENT | tangent_bits(toward(tangent, vec3(bent.tangent)));
                }
                vertex.position = into.transform_point3(place).into();
                (vertex.joints, vertex.weights) = ([run.joint; 4], [1.0, 0.0, 0.0, 0.0]);
            }
            let before = changed.len();
            changed.extend(run.straight.iter().map(|&(at, _)| at));
            skinned.extents.stale(&changed[before..]);
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vrm::skin;
    use crate::vrm::tests::{fixture_path, glb_edited};
    use avatar_core::evaluate::Input;
    use avatar_core::physbones::Transform;
    use glam::Mat3;

    #[test]
    fn a_bent_meshs_vertices_stand_where_the_core_bends_them_and_go_back() {
        let bytes = std::fs::read(fixture_path().with_file_name("sps.glb")).unwrap();
        // So far off that the mesh bends only part way.
        let far = glb_edited(bytes.clone(), |json| {
            let socket = json["nodes"].as_array_mut().unwrap().iter_mut().find(|node| node["name"] == "Socket0").unwrap();
            socket["translation"][2] = 0.31.into();
        });
        let away = Transform { translation: [3.0, 0.5, -2.0].into(), rotation: core_glam::Quat::from_rotation_y(0.7), ..Transform::IDENTITY };
        for (bytes, root, whole) in [(&bytes, Transform::IDENTITY, true), (&bytes, away, true), (&far, away, false)] {
            let model = Model::parse(bytes).unwrap();
            let mut skinned = model.skinned().unwrap();
            let mut evaluator = Evaluator::new(&crate::vrm::core_avatar(bytes).unwrap()).unwrap();
            let mut bends = Bends::new(&model, &skinned, &evaluator);
            let run = &bends.runs[0];
            let (first, count) = (run.first, evaluator.plugs()[0].vertices);
            let other = (0..skinned.joints.len() as u16).find(|&at| at != run.joint).unwrap();
            for vertex in &mut skinned.vertices[first..first + count] {
                (vertex.joints, vertex.weights) = ([run.joint, other, 0, 0], [0.75, 0.25, 0.0, 0.0]);
            }
            let every: Vec<u32> = (0..skinned.vertices.len() as u32).collect();
            skinned.extents.stale(&every);
            let (straight, rest) = (skinned.vertices.clone(), model.rest());
            let worlds = model.worlds(&rest);
            let unbent = skinned.palette(&worlds, Mat4::IDENTITY);
            let stood = skinned.bounds(&unbent, &Default::default());
            evaluator.evaluate(&Input { dt: 1.0 / 60.0, root, poses: &[], held: &[], senders: &[], hands: &[], sockets: &[] });
            let changed = bends.morph(&mut skinned, &rest.weights, &evaluator, &worlds);
            let (plug, bend) = (&evaluator.plugs()[0], evaluator.output().plugs[0].as_ref().expect("the fixture's mesh bends"));
            assert!(if whole { bend.weight == 1.0 } else { (0.1..0.9).contains(&bend.weight) }, "{}", bend.weight);
            assert!(bends.runs.len() == 1 && bends.runs[0].straight.len() == count);
            let palette = skinned.palette(&worlds, Mat4::IDENTITY);
            let toward = |vertex: &Vertex, own: Vec3| {
                (0..4).map(|at| Mat3::from_mat4(palette[vertex.joints[at] as usize]) * own * vertex.weights[at]).sum::<Vec3>().normalize()
            };
            let (low, high) = crate::vrm::bounds(&skinned.positions(&palette, &Default::default()));
            let (under, over) = skinned.bounds(&palette, &Default::default());
            assert!((low - under).min_element() > -1e-4 && (over - high).min_element() > -1e-4, "bounds {under} {over} leave out the bent {low} {high}");
            let mut farthest = 0.0f32;
            for of in 0..count {
                let (at, bent) = (first + of, plug.bent(bend, of).unwrap());
                let (vertex, was) = (&skinned.vertices[at], &straight[at]);
                let back = root.rotation.inverse();
                let core = skin(was, &palette).lerp(vec3(back * (bent.position - root.translation)), bend.weight);
                let drawn = skin(vertex, &palette);
                assert!(drawn.distance(core) < 1e-5, "vertex {of} is drawn at {drawn}, not {core}");
                let normal = toward(vertex, vertex.normal.into());
                let core = toward(was, was.normal.into()).lerp(vec3(back * bent.normal), bend.weight).normalize();
                assert!(normal.distance(core) < 1e-4, "vertex {of}'s normal is {normal}, not {core}");
                assert!(changed.contains(&(at as u32)));
                farthest = farthest.max(drawn.distance(skin(was, &palette)));
            }
            assert!(farthest > 0.01, "the fixture bends it");
            let unstepped = Evaluator::new(&crate::vrm::core_avatar(bytes).unwrap()).unwrap();
            let changed = bends.morph(&mut skinned, &rest.weights, &unstepped, &worlds);
            assert!(skinned.vertices == straight && changed.len() == count, "and none bent stands as it was");
            assert_eq!(skinned.bounds(&palette, &Default::default()), stood, "and so do its bounds");
        }
    }

    #[test]
    fn a_worn_figure_steps_bent_and_draws_no_marker() {
        let bytes = std::fs::read(fixture_path().with_file_name("sps.glb")).unwrap();
        let (model, core) = Model::worn(&bytes).unwrap();
        let mut mover = crate::mover::Mover::new(model, core.unwrap(), crate::drawing::PAGE_HEIGHT).unwrap();
        let mut hidden = mover.model.hidden_at_rest();
        let mut animator = crate::motion::Animator::new(Default::default(), Vec::new(), crate::motion::Random(1));
        let mut row = [0.0; crate::mover::Row::WIDTH];
        row[0] = 1.0 / 60.0;
        crate::mover::Row(&row).step(&mut mover, &mut animator, &mut hidden);
        let run = &mover.bends.runs[0];
        assert!(!run.straight.is_empty() && run.straight.iter().all(|(at, _)| mover.changed.contains(at)), "the step moves the bent vertices");
        let evaluator = mover.core.evaluator();
        let bent = evaluator.renderer_nodes()[evaluator.plugs()[0].renderer] as usize;
        let markers: Vec<usize> = evaluator.markers().map(|at| evaluator.renderer_nodes()[at] as usize).collect();
        assert!(!markers.is_empty() && markers.iter().all(|node| hidden.contains(node)) && !hidden.contains(&bent));
    }
}
