//! The wearer's hands against the figure's PhysBones: their shapes, how near each came to a bone, and their touches and near passes.

use glam::Vec3;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ball {
    pub center: Vec3,
    pub radius: f32,
}

/// A hand that is not the avatar's own, in world space; `name` tells it from the others across frames, and each ball keeps its place.
#[derive(Clone, Debug)]
pub struct Hand {
    pub name: &'static str,
    pub balls: Vec<Ball>,
}

impl Hand {
    /// The capsule between its two balls farthest apart, as thick as its balls are on average.
    pub fn span(&self) -> Option<([Vec3; 2], f32)> {
        let centers = || self.balls.iter().map(|ball| ball.center);
        let ends = centers().flat_map(|from| centers().map(move |to| [from, to])).max_by(|a, b| a[0].distance_squared(a[1]).total_cmp(&b[0].distance_squared(b[1])))?;
        Some((ends, self.balls.iter().map(|ball| ball.radius).sum::<f32>() / self.balls.len() as f32))
    }
}

/// How finely a drawn surface is sampled, and so how fine a gap in it is seen.
const GRAIN: f32 = 4e-3;
/// How far outside a shape's balls a sample still counts as covered by them.
const COVERED: f32 = 7e-3;
/// The share of the samples a shape may leave uncovered, and the most balls it takes: past them each covers little and costs every frame.
const UNCOVERED: f32 = 0.04;
const BALLS: usize = 48;
const RADII: std::ops::Range<f32> = 2.5e-3..2e-2;

/// The balls a held thing fills, from the triangles it is drawn with in its own frame, wound either way as long as all are alike: of those that touch the surface from inside, each in turn the one close under most of what the others leave.
pub fn shape(drawn: &[[Vec3; 3]]) -> Vec<Ball> {
    let samples = samples(drawn);
    let inside: Vec<Ball> = samples
        .iter()
        .map(|&(at, out)| {
            let fits = samples.iter().filter_map(|&(other, _)| {
                let away = at - other;
                let along = away.dot(out);
                (along > 0.05 * away.length() + 1e-6).then(|| away.length_squared() / (2.0 * along))
            });
            let radius = fits.fold(RADII.end, f32::min);
            Ball { center: at - out * radius, radius }
        })
        .filter(|ball| ball.radius > RADII.start)
        .collect();
    let covers = |ball: &Ball, at: Vec3| ball.center.distance_squared(at) < (ball.radius + COVERED).powi(2);
    let mut left: Vec<Vec3> = samples.iter().map(|&(at, _)| at).collect();
    let mut balls = Vec::new();
    while balls.len() < BALLS && left.len() as f32 > UNCOVERED * samples.len() as f32 {
        let Some(&most) = inside.iter().max_by_key(|ball| left.iter().filter(|&&at| covers(ball, at)).count()) else { break };
        let bare = left.len();
        left.retain(|&at| !covers(&most, at));
        if left.len() == bare {
            break;
        }
        balls.push(most);
    }
    balls
}

/// Points over the triangles, one to each `GRAIN` cube they pass, each with the way out of the closed surface there.
fn samples(drawn: &[[Vec3; 3]]) -> Vec<(Vec3, Vec3)> {
    let Some(&[from, ..]) = drawn.first() else { return Vec::new() };
    let volume: f32 = drawn.iter().map(|&[a, b, c]| (a - from).dot((b - from).cross(c - from))).sum();
    let mut filled = std::collections::HashSet::new();
    let mut samples = Vec::new();
    for &[a, b, c] in drawn {
        let Some(out) = ((b - a).cross(c - a) * volume.signum()).try_normalize() else { continue };
        let steps = (a.distance(b).max(b.distance(c)).max(c.distance(a)) / GRAIN).ceil().clamp(1.0, 100.0) as usize;
        for i in 0..=steps {
            for j in 0..=steps - i {
                let at = a + (b - a) * (i as f32 / steps as f32) + (c - a) * (j as f32 / steps as f32);
                if filled.insert((at / GRAIN).floor().as_ivec3()) {
                    samples.push((at, out));
                }
            }
        }
    }
    samples
}

/// What a hand reached this step: the least gap between it and a PhysBone bone as the step left it, below zero where they overlap; and that bone's node.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reach {
    pub hand: &'static str,
    pub gap: f32,
    pub node: Option<usize>,
}

/// How near a hand comes to a PhysBone bone for a pass worth logging, and how far it draws back to end one. A stroking hand moves several millimetres a frame, from strand to strand with as much between them, so a touch that ended nearer would flicker.
pub const NEAR: f32 = 0.03;

/// A hand's touch, release or near pass, from what it reached.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Contact {
    /// It reached into a bone by `-gap`, pushing it, for the first time in its pass.
    Touched { hand: &'static str, gap: f32, node: Option<usize> },
    /// It touched and has left.
    Released { hand: &'static str },
    /// It left without touching, `closest` at its nearest.
    Passed { hand: &'static str, closest: f32, node: Option<usize> },
}

struct Pass {
    closest: Reach,
    touched: bool,
}

/// Each hand's passes by the PhysBone bones, from coming within `NEAR` of one to leaving them all, told apart as touches and near misses.
#[derive(Default)]
pub struct Contacts {
    passes: Vec<Pass>,
}

impl Contacts {
    pub fn observe(&mut self, reach: &[Reach]) -> Vec<Contact> {
        let mut seen = Vec::new();
        self.passes.retain(|Pass { closest, touched }| {
            let hand = closest.hand;
            let stays = reach.iter().any(|reach| reach.hand == hand && reach.gap <= NEAR);
            if !stays {
                seen.push(if *touched { Contact::Released { hand } } else { Contact::Passed { hand, closest: closest.gap, node: closest.node } });
            }
            stays
        });
        for &now in reach.iter().filter(|reach| reach.gap <= NEAR) {
            let at = self.passes.iter().position(|pass| pass.closest.hand == now.hand).unwrap_or_else(|| {
                self.passes.push(Pass { closest: now, touched: false });
                self.passes.len() - 1
            });
            let pass = &mut self.passes[at];
            if now.gap < pass.closest.gap {
                pass.closest = now;
            }
            if now.gap < 0.0 && !pass.touched {
                pass.touched = true;
                seen.push(Contact::Touched { hand: now.hand, gap: now.gap, node: now.node });
            }
        }
        seen
    }
}

/// The tags of the wearer's controllers: each a hand, and the right one's fingertip an index finger.
pub const HAND: [&[&str]; 2] = [&["Hand", "HandL"], &["Hand", "HandR"]];
pub const FINGER: &[&str] = &["Finger", "FingerR", "FingerIndex", "FingerIndexR"];

/// The closest points of segments `a0`–`a1` and `b0`–`b1`.
pub fn closest(a0: Vec3, a1: Vec3, b0: Vec3, b1: Vec3) -> (Vec3, Vec3) {
    let (d1, d2, r) = (a1 - a0, b1 - b0, a0 - b0);
    let (a, e, f) = (d1.length_squared(), d2.length_squared(), d2.dot(r));
    if a <= f32::EPSILON && e <= f32::EPSILON {
        return (a0, b0);
    }
    let (s, t) = if a <= f32::EPSILON {
        (0.0, (f / e).clamp(0.0, 1.0))
    } else {
        let c = d1.dot(r);
        if e <= f32::EPSILON {
            ((-c / a).clamp(0.0, 1.0), 0.0)
        } else {
            let b = d1.dot(d2);
            let denominator = a * e - b * b;
            let mut s = if denominator > f32::EPSILON { ((b * f - c * e) / denominator).clamp(0.0, 1.0) } else { 0.0 };
            let mut t = (b * s + f) / e;
            if t < 0.0 {
                t = 0.0;
                s = (-c / a).clamp(0.0, 1.0);
            } else if t > 1.0 {
                t = 1.0;
                s = ((b - c) / a).clamp(0.0, 1.0);
            }
            (s, t)
        }
    };
    (a0 + d1 * s, b0 + d2 * t)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use glam::Quat;

    #[test]
    fn a_touch_holds_until_the_hand_leaves() {
        let reach = |gap: f32| [Reach { hand: "hand", gap, node: Some(3) }];
        let mut contacts = Contacts::default();
        let mut told = |gaps: &[f32]| gaps.iter().flat_map(|&gap| contacts.observe(&reach(gap))).collect::<Vec<Contact>>();
        assert_eq!(told(&[1.0, 0.02, 0.004, 0.01, 1.0]), [Contact::Passed { hand: "hand", closest: 0.004, node: Some(3) }]);
        assert_eq!(told(&[0.01, -0.002, 0.004, -0.003, 0.012, 0.029, -0.001]), [Contact::Touched { hand: "hand", gap: -0.002, node: Some(3) }], "strands passed one after another are one touch");
        assert_eq!(told(&[0.031]), [Contact::Released { hand: "hand" }]);
        assert_eq!(told(&[-0.001]), [Contact::Touched { hand: "hand", gap: -0.001, node: Some(3) }], "a touch from afar is told at once");
        assert_eq!(contacts.observe(&[]), [Contact::Released { hand: "hand" }], "a hand lost from tracking lets go");
    }

    /// The triangles of a surface whose `u` and `v` run from 0 to 1, facing where `u` turns into `v`.
    fn surface(steps: [usize; 2], at: impl Fn(f32, f32) -> Vec3) -> Vec<[Vec3; 3]> {
        let corner = |i: usize, j: usize| at(i as f32 / steps[0] as f32, j as f32 / steps[1] as f32);
        (0..steps[0]).flat_map(|i| (0..steps[1]).map(move |j| (i, j))).flat_map(|(i, j)| [[corner(i, j), corner(i + 1, j), corner(i + 1, j + 1)], [corner(i, j), corner(i + 1, j + 1), corner(i, j + 1)]]).collect()
    }

    fn ellipsoid(center: Vec3, radii: Vec3) -> Vec<[Vec3; 3]> {
        surface([32, 16], |u, v| {
            let ((sin, cos), (up, across)) = ((u * std::f32::consts::TAU).sin_cos(), ((v - 0.5) * std::f32::consts::PI).sin_cos());
            center + radii * Vec3::new(across * cos, across * sin, up)
        })
    }

    /// A handle, a head and a trigger: each part's centre and radii.
    const CONTROLLER: [(Vec3, Vec3); 3] = [(Vec3::new(0.0, 0.0, 0.09), Vec3::new(0.018, 0.018, 0.06)), (Vec3::new(0.01, 0.0, 0.0), Vec3::new(0.036, 0.012, 0.03)), (Vec3::new(0.0, -0.032, 0.01), Vec3::new(0.008, 0.02, 0.008))];

    pub fn controller() -> Vec<[Vec3; 3]> {
        CONTROLLER.iter().flat_map(|&(center, radii)| ellipsoid(center, radii)).collect()
    }

    /// The share of `drawn` more than a centimetre outside `balls`.
    fn bare(drawn: &[[Vec3; 3]], balls: &[Ball]) -> f32 {
        let area = |[a, b, c]: &[Vec3; 3]| (*b - *a).cross(*c - *a).length();
        let clear = |[a, b, c]: &[Vec3; 3]| balls.iter().all(|ball| ball.center.distance((*a + *b + *c) / 3.0) > ball.radius + 0.01);
        drawn.iter().filter(|triangle| clear(triangle)).map(area).sum::<f32>() / drawn.iter().map(area).sum::<f32>()
    }

    #[test]
    fn a_controllers_shape_reaches_its_handle_its_head_and_its_trigger_from_inside() {
        let turn = Quat::from_rotation_x(0.7);
        let drawn: Vec<[Vec3; 3]> = controller().into_iter().map(|triangle| triangle.map(|at| turn * at + Vec3::X)).collect();
        let balls = shape(&drawn);
        let turned: Vec<[Vec3; 3]> = drawn.iter().map(|&[a, b, c]| [a, c, b]).collect();
        assert!(bare(&drawn, &shape(&turned)) < 0.05, "wound the other way, {} of it is bare", bare(&drawn, &shape(&turned)));
        assert!(bare(&drawn, &balls) < 0.05, "{} of it is bare", bare(&drawn, &balls));
        assert!(bare(&drawn, &balls[..1]) > 0.3, "one ball leaves {} bare, so the test tells them apart", bare(&drawn, &balls[..1]));
        for Ball { center, radius } in balls.into_iter().chain(shape(&turned)) {
            for at in [Vec3::X, Vec3::Y, Vec3::Z].into_iter().flat_map(|way| [center - way * radius, center + way * radius]) {
                let at = turn.inverse() * (at - Vec3::X);
                assert!(CONTROLLER.iter().any(|&(middle, radii)| ((at - middle) / (radii + 4e-3)).length() < 1.0), "{at} of the shape pokes out of every part");
            }
        }
    }

    #[test]
    fn a_hands_span_runs_from_end_to_end() {
        let ball = |z: f32, radius: f32| Ball { center: Vec3::Z * z, radius };
        let span = |balls: Vec<Ball>| Hand { name: "", balls }.span();
        let ([from, to], radius) = span(vec![ball(0.05, 0.02), ball(0.0, 0.01), ball(0.1, 0.03)]).unwrap();
        assert!((from.distance(to) - 0.1).abs() < 1e-6 && (radius - 0.02).abs() < 1e-6, "{from} {to} {radius}");
        assert_eq!(span(vec![ball(0.05, 0.02)]), Some(([Vec3::Z * 0.05; 2], 0.02)));
        assert_eq!(span(Vec::new()), None);
    }

    #[test]
    fn a_ring_is_touched_and_its_hole_is_not() {
        let drawn = surface([64, 16], |u, v| {
            let ((sin, cos), (up, out)) = ((u * std::f32::consts::TAU).sin_cos(), (v * std::f32::consts::TAU).sin_cos());
            Vec3::new((0.05 + 0.006 * out) * cos, (0.05 + 0.006 * out) * sin, 0.006 * up)
        });
        let balls = shape(&drawn);
        assert!(bare(&drawn, &balls) < 0.05, "{} of it is bare", bare(&drawn, &balls));
        let nearest = balls.iter().map(|ball| ball.center.length() - ball.radius).fold(f32::INFINITY, f32::min);
        assert!(nearest > 0.035, "a strand through the hole is touched {nearest} m from its middle");
        assert!(shape(&[]).is_empty());
    }

    #[test]
    fn closest_points_hold_for_parallel_and_degenerate_segments() {
        let (a, b) = closest(Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Y + Vec3::X);
        assert!((a.distance(b) - 1.0).abs() < 1e-6);
        let (a, b) = closest(Vec3::ZERO, Vec3::ZERO, Vec3::new(-1.0, 2.0, 0.0), Vec3::new(1.0, 2.0, 0.0));
        assert!(a == Vec3::ZERO && b.distance(Vec3::new(0.0, 2.0, 0.0)) < 1e-6);
        let (a, b) = closest(Vec3::ZERO, Vec3::Z, Vec3::new(0.0, 3.0, 0.5), Vec3::new(0.0, 3.0, 0.5));
        assert!(a.distance(Vec3::Z * 0.5) < 1e-6 && b.distance(Vec3::new(0.0, 3.0, 0.5)) < 1e-6);
    }
}
