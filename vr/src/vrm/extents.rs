//! Where a posed figure reaches, from the bounds of short runs of its vertices, so no frame skins every vertex to know it.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use glam::{Mat4, Vec3};

use super::Vertex;

/// Vertices to a run: the bounds of fewer hug the figure closer, and of more cost a frame less.
const RUN: usize = 512;

#[derive(Clone, Copy)]
struct Bounds {
    low: Vec3,
    high: Vec3,
}

impl Bounds {
    const NONE: Bounds = Bounds { low: Vec3::INFINITY, high: Vec3::NEG_INFINITY };

    fn take(&mut self, point: Vec3) {
        (self.low, self.high) = (self.low.min(point), self.high.max(point));
    }

    /// The bounds of all `by` makes of what these hold.
    fn moved(&self, by: &Mat4) -> Bounds {
        let (centre, half) = (by.transform_point3((self.low + self.high) * 0.5), (self.high - self.low) * 0.5);
        let half = by.x_axis.truncate().abs() * half.x + by.y_axis.truncate().abs() * half.y + by.z_axis.truncate().abs() * half.z;
        Bounds { low: centre - half, high: centre + half }
    }

    /// The bounds of what these hold, times every weight from `least` to `most`.
    fn weighed(&self, [least, most]: [f32; 2]) -> Bounds {
        Bounds { low: (self.low * least).min(self.low * most), high: (self.high * least).max(self.high * most) }
    }
}

/// The vertices of a run that one joint holds most. Each is skinned to where that joint takes it, moved from there towards
/// where each other joint of its own would, by that joint's weight.
struct Part {
    joint: u16,
    count: u32,
    /// The least and most any of its vertices' weights sum to.
    sums: [f32; 2],
    held: Bounds,
    pulls: Vec<Pull>,
}

struct Pull {
    joint: u16,
    count: u32,
    weights: [f32; 2],
    held: Bounds,
}

struct Run {
    node: usize,
    vertices: Range<usize>,
    parts: Vec<Part>,
    stale: bool,
}

impl Run {
    fn read(&mut self, vertices: &[Vertex]) {
        self.stale = false;
        self.parts.clear();
        for vertex in &vertices[self.vertices.clone()] {
            let position = Vec3::from(vertex.position);
            let mut held: [(u16, f32); 4] = [(0, 0.0); 4];
            for (joint, weight) in vertex.joints.into_iter().zip(vertex.weights).filter(|&(_, weight)| weight > 0.0) {
                let place = held.iter().position(|&(of, weight)| of == joint || weight == 0.0).expect("no more joints than places");
                held[place] = (joint, held[place].1 + weight);
            }
            held.sort_by(|a, b| b.1.total_cmp(&a.1));
            let joint = held[0].0;
            let at = self.parts.iter().position(|part| part.joint == joint).unwrap_or_else(|| {
                self.parts.push(Part { joint, count: 0, sums: [f32::INFINITY, 0.0], held: Bounds::NONE, pulls: Vec::new() });
                self.parts.len() - 1
            });
            let part = &mut self.parts[at];
            part.count += 1;
            part.held.take(position);
            let sum = held.iter().map(|&(_, weight)| weight).sum::<f32>();
            part.sums = [part.sums[0].min(sum), part.sums[1].max(sum)];
            for &(joint, weight) in held[1..].iter().filter(|&&(_, weight)| weight > 0.0) {
                let at = part.pulls.iter().position(|pull| pull.joint == joint).unwrap_or_else(|| {
                    part.pulls.push(Pull { joint, count: 0, weights: [f32::INFINITY, 0.0], held: Bounds::NONE });
                    part.pulls.len() - 1
                });
                let pull = &mut part.pulls[at];
                pull.count += 1;
                pull.weights = [pull.weights[0].min(weight), pull.weights[1].max(weight)];
                pull.held.take(position);
            }
        }
        for part in &mut self.parts {
            for pull in part.pulls.iter_mut().filter(|pull| pull.count < part.count) {
                pull.weights[0] = 0.0;
            }
        }
    }
}

pub struct Extents {
    /// In the order of their vertices, each within one renderer.
    runs: Vec<Run>,
}

impl Extents {
    pub fn new(spans: &HashMap<usize, Range<usize>>) -> Extents {
        let mut runs: Vec<Run> = spans.iter().flat_map(|(&node, span)| span.clone().step_by(RUN).map(move |from| Run { node, vertices: from..(from + RUN).min(span.end), parts: Vec::new(), stale: true })).collect();
        runs.sort_by_key(|run| run.vertices.start);
        Extents { runs }
    }

    /// Has the runs of the vertices `changed` read again before they are next bounded.
    pub fn stale(&mut self, changed: &[u32]) {
        let mut within = 0..0;
        for &vertex in changed {
            let vertex = vertex as usize;
            if !within.contains(&vertex) {
                let at = self.runs.partition_point(|run| run.vertices.end <= vertex);
                let run = &mut self.runs[at];
                run.stale = true;
                within = run.vertices.clone();
            }
        }
    }

    /// Reads every stale run.
    pub fn read(&mut self, vertices: &[Vertex]) {
        self.runs.iter_mut().filter(|run| run.stale).for_each(|run| run.read(vertices));
    }

    /// Bounds that hold every one of `vertices` skinned by `palette` but those of the renderers `hidden`.
    pub fn of(&mut self, vertices: &[Vertex], palette: &[Mat4], hidden: &HashSet<usize>) -> (Vec3, Vec3) {
        let mut all = Bounds::NONE;
        for run in self.runs.iter_mut().filter(|run| !hidden.contains(&run.node)) {
            if run.stale {
                run.read(vertices);
            }
            for part in &run.parts {
                let own = &palette[part.joint as usize];
                let mut reach = part.held.moved(own).weighed(part.sums);
                for pull in &part.pulls {
                    let away = pull.held.moved(&(palette[pull.joint as usize] - *own)).weighed(pull.weights);
                    reach.low += away.low;
                    reach.high += away.high;
                }
                all.take(reach.low);
                all.take(reach.high);
            }
        }
        (all.low, all.high)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vrm::{Model, Skinned};
    use glam::Quat;

    /// How much wider the bounds are than the vertices they hold, of the vertices' widest side; every vertex is in them.
    fn slack(skinned: &mut Skinned, palette: &[Mat4], hidden: &HashSet<usize>) -> f32 {
        let (low, high) = crate::vrm::bounds(&skinned.positions(palette, hidden));
        let (under, over) = skinned.bounds(palette, hidden);
        assert!((low - under).min_element() > -1e-4 && (over - high).min_element() > -1e-4, "{under} to {over} leaves out some of {low} to {high}");
        ((over - under) - (high - low)).max_element() / (high - low).max_element()
    }

    fn figure() -> (Model, Skinned) {
        let model = Model::parse(include_bytes!("../../golden/figure.vrm")).unwrap();
        let skinned = model.skinned().unwrap();
        (model, skinned)
    }

    #[test]
    fn the_bounds_of_any_pose_hold_every_vertex_and_hug_a_standing_figure() {
        let (model, mut skinned) = figure();
        let mut random = crate::motion::Random(7);
        let mut turn = |most: f32| Quat::from_euler(glam::EulerRot::XYZ, (random.next() - 0.5) * most, (random.next() - 0.5) * most, (random.next() - 0.5) * most);
        let standing = model.pose(&model.standing());
        for case in 0..60 {
            let mut pose = standing.clone();
            let bent = case % 3;
            for rotation in &mut pose.rotations {
                *rotation *= turn([0.0, 0.3, 3.0][bent]);
            }
            let placement = Mat4::from_rotation_translation(turn(6.0 * (case % 2) as f32), Vec3::new(0.3, -0.2, -2.0));
            let palette = skinned.palette(&model.worlds(&pose), placement);
            let slack = slack(&mut skinned, &palette, &HashSet::new());
            assert!(bent != 0 || slack < 0.1, "case {case}: {slack} wider than the standing figure");
        }
    }

    #[test]
    fn weights_that_do_not_sum_to_one_are_bounded_as_they_are_skinned() {
        let (model, mut skinned) = figure();
        for vertex in &mut skinned.vertices {
            vertex.weights = vertex.weights.map(|weight| weight * 0.8);
        }
        let every: Vec<u32> = (0..skinned.vertices.len() as u32).collect();
        skinned.extents.stale(&every);
        let palette = skinned.palette(&model.worlds(&model.rest()), Mat4::from_translation(Vec3::new(5.0, -4.0, 3.0)));
        slack(&mut skinned, &palette, &HashSet::new());
    }

    #[test]
    fn a_moved_vertex_moves_the_bounds() {
        let (model, mut skinned) = figure();
        let palette = skinned.palette(&model.worlds(&model.rest()), Mat4::IDENTITY);
        let before = skinned.bounds(&palette, &HashSet::new());
        let last = skinned.vertices.len() - 1;
        skinned.vertices[last].position[0] += 9.0;
        skinned.extents.stale(&[last as u32]);
        assert!(skinned.bounds(&palette, &HashSet::new()).1.x > before.1.x + 5.0);
        slack(&mut skinned, &palette, &HashSet::new());
    }

    #[test]
    fn a_vertex_without_a_pull_is_held_beside_one_with_it() {
        let (model, mut skinned) = figure();
        let alone = Vertex { joints: [0; 4], weights: [1.0, 0.0, 0.0, 0.0], ..skinned.vertices[0] };
        skinned.vertices.fill(alone);
        for vertex in skinned.vertices.iter_mut().step_by(2) {
            *vertex = Vertex { joints: [0, 1, 0, 0], weights: [0.6, 0.4, 0.0, 0.0], ..alone };
        }
        let every: Vec<u32> = (0..skinned.vertices.len() as u32).collect();
        skinned.extents.stale(&every);
        let mut palette = skinned.palette(&model.worlds(&model.rest()), Mat4::IDENTITY);
        palette[1] = Mat4::from_translation(Vec3::new(9.0, 0.0, 0.0)) * palette[0];
        slack(&mut skinned, &palette, &HashSet::new());
    }

    #[test]
    fn a_morph_moves_the_bounds() {
        let (model, mut skinned) = figure();
        let (mesh, target) = (skinned.morphs[0].mesh, skinned.morphs[0].target);
        skinned.morphs[0].deltas[0].position = Vec3::splat(9.0);
        let mut weights = model.rest().weights;
        weights[mesh][target] = 1.0;
        assert!(!skinned.morph(&weights).is_empty());
        let palette = skinned.palette(&model.worlds(&model.rest()), Mat4::IDENTITY);
        slack(&mut skinned, &palette, &HashSet::new());
    }

    #[test]
    fn a_hidden_renderer_is_left_out() {
        let model = Model::parse(&crate::vrm::tests::unity_fixture()).unwrap();
        let mut skinned = model.skinned().unwrap();
        let palette = skinned.palette(&model.worlds(&model.rest()), Mat4::IDENTITY);
        let nodes: Vec<usize> = skinned.spans.keys().copied().collect();
        assert!(nodes.len() > 1);
        let whole = skinned.bounds(&palette, &HashSet::new());
        for &shown in &nodes {
            let hidden: HashSet<usize> = nodes.iter().copied().filter(|&node| node != shown).collect();
            assert_ne!(skinned.bounds(&palette, &hidden), whole);
            assert!(slack(&mut skinned, &palette, &hidden) < 0.1);
        }
        assert_eq!(skinned.bounds(&palette, &nodes.into_iter().collect()), (Vec3::INFINITY, Vec3::NEG_INFINITY));
    }

    #[test]
    fn a_vertex_that_names_a_joint_twice_is_pulled_by_both_its_weights() {
        let (model, mut skinned) = figure();
        let vertex = Vertex { joints: [0, 1, 1, 0], weights: [0.4, 0.3, 0.3, 0.0], ..skinned.vertices[0] };
        skinned.vertices.fill(vertex);
        let every: Vec<u32> = (0..skinned.vertices.len() as u32).collect();
        skinned.extents.stale(&every);
        let mut palette = skinned.palette(&model.worlds(&model.rest()), Mat4::IDENTITY);
        palette[1] = Mat4::from_translation(Vec3::new(9.0, 0.0, 0.0)) * palette[0];
        let (low, high) = crate::vrm::bounds(&skinned.positions(&palette, &HashSet::new()));
        let (under, over) = skinned.bounds(&palette, &HashSet::new());
        assert!(low.abs_diff_eq(under, 1e-4) && high.abs_diff_eq(over, 1e-4), "{under} to {over} for {low}");
    }
}
