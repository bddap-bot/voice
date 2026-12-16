//! The wearer's hands against the figure's PhysBones: their shapes, how near each came to a bone, and their touches and near passes.

use glam::Vec3;

/// A hand that is not the avatar's own, as a capsule in world space, a sphere when its ends meet; `name` tells it from the others across frames.
#[derive(Clone, Copy, Debug)]
pub struct Hand {
    pub name: &'static str,
    pub from: Vec3,
    pub to: Vec3,
    pub radius: f32,
}

impl Hand {
    pub fn sphere(name: &'static str, center: Vec3, radius: f32) -> Hand {
        Hand { name, from: center, to: center, radius }
    }
}

/// The capsule a held thing fills, from its drawn vertices in its own frame: along their longest spread, its ends a twentieth of them in from each end, as thick as all but a seventh of them reach from its axis, so it lies under the surface that is seen but for its thinnest parts, and what comes near the surface without meeting it is not touched.
pub fn hull(points: &[Vec3]) -> Option<(Vec3, Vec3, f32)> {
    if points.len() < 4 {
        return None;
    }
    let center = points.iter().sum::<Vec3>() / points.len() as f32;
    let spread = points.iter().fold(glam::Mat3::ZERO, |sum, &point| {
        let away = point - center;
        sum + glam::Mat3::from_cols(away * away.x, away * away.y, away * away.z)
    });
    let mut axis = Vec3::ONE.normalize();
    for _ in 0..32 {
        axis = (spread * axis).normalize_or(Vec3::Z);
    }
    let mut along: Vec<f32> = points.iter().map(|&point| (point - center).dot(axis)).collect();
    let mut across: Vec<f32> = points.iter().map(|&point| (point - center - axis * (point - center).dot(axis)).length()).collect();
    along.sort_by(f32::total_cmp);
    across.sort_by(f32::total_cmp);
    let (low, high) = (along[along.len() / 20], along[along.len() - 1 - along.len() / 20]);
    let radius = across[across.len() / 7].min((high - low) / 2.0);
    Some((center + axis * (low + radius), center + axis * (high - radius), radius))
}

/// What a hand reached this step: the least gap between it and a bone it may push, before any push, so below zero it touched; and that bone's node.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reach {
    pub hand: &'static str,
    pub gap: f32,
    pub node: Option<usize>,
}

/// How near a hand passing a bone others may push counts as a pass worth logging.
pub const NEAR: f32 = 0.03;

/// A hand's touch, release or near pass, from what it reached.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Contact {
    /// It reached into a bone by `-gap`, pushing it.
    Touched { hand: &'static str, gap: f32, node: Option<usize> },
    Released { hand: &'static str },
    /// It came within `NEAR` and left without touching, `closest` at its nearest.
    Passed { hand: &'static str, closest: f32, node: Option<usize> },
}

struct Pass {
    hand: &'static str,
    touching: bool,
    touched: bool,
    closest: f32,
    node: Option<usize>,
}

/// Each hand's passes by the bones others may push, told apart as touches and near misses.
#[derive(Default)]
pub struct Contacts {
    passes: Vec<Pass>,
}

impl Contacts {
    pub fn observe(&mut self, reach: &[Reach]) -> Vec<Contact> {
        let mut seen = Vec::new();
        for pass in &mut self.passes {
            let Reach { gap, node, .. } = reach.iter().find(|reach| reach.hand == pass.hand).copied().unwrap_or(Reach { hand: pass.hand, gap: f32::INFINITY, node: None });
            if gap < 0.0 && !pass.touching {
                seen.push(Contact::Touched { hand: pass.hand, gap, node });
                (pass.touching, pass.touched) = (true, true);
            } else if pass.touching && gap > SKIN {
                seen.push(Contact::Released { hand: pass.hand });
                pass.touching = false;
            }
            if !pass.touched && gap < pass.closest {
                (pass.closest, pass.node) = (gap, node);
            }
        }
        let fresh: Vec<Reach> = reach.iter().filter(|reach| reach.gap <= NEAR && !self.passes.iter().any(|pass| pass.hand == reach.hand)).copied().collect();
        for reach in fresh {
            let touching = reach.gap < 0.0;
            if touching {
                seen.push(Contact::Touched { hand: reach.hand, gap: reach.gap, node: reach.node });
            }
            self.passes.push(Pass { hand: reach.hand, touching, touched: touching, closest: reach.gap, node: reach.node });
        }
        self.passes.retain(|pass| {
            let gap = reach.iter().find(|reach| reach.hand == pass.hand).map_or(f32::INFINITY, |reach| reach.gap);
            if gap <= NEAR || pass.touching {
                return true;
            }
            if !pass.touched {
                seen.push(Contact::Passed { hand: pass.hand, closest: pass.closest, node: pass.node });
            }
            false
        });
        seen
    }
}

/// How far a hand that touched must draw back before it has let go, against the float error of a tip just pushed onto its surface.
const SKIN: f32 = 1e-3;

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
mod tests {
    use super::*;
    use glam::Quat;

    #[test]
    fn contacts_tell_a_touch_from_a_near_pass() {
        let reach = |gap: f32| [Reach { hand: "hand", gap, node: Some(3) }];
        let mut contacts = Contacts::default();
        let seen: Vec<Contact> = [1.0, 0.02, 0.004, 0.01, 1.0, 0.01, -0.002, 0.0, 0.0005, 0.004, 1.0].into_iter().flat_map(|gap| contacts.observe(&reach(gap))).collect();
        assert_eq!(seen, [
            Contact::Passed { hand: "hand", closest: 0.004, node: Some(3) },
            Contact::Touched { hand: "hand", gap: -0.002, node: Some(3) },
            Contact::Released { hand: "hand" },
        ]);
        assert_eq!(contacts.observe(&reach(-0.001)), [Contact::Touched { hand: "hand", gap: -0.001, node: Some(3) }], "a touch from afar is told at once");
        assert_eq!(contacts.observe(&[]), [Contact::Released { hand: "hand" }], "a hand lost from tracking lets go");
    }

    #[test]
    fn a_controller_shape_fits_inside_its_drawn_surface() {
        let mut points = Vec::new();
        for ring in 0..=40 {
            for around in 0..24 {
                let (sin, cos) = (around as f32 * std::f32::consts::TAU / 24.0).sin_cos();
                points.push(Vec3::new(0.02 * cos, 0.02 * sin, -0.06 + 0.12 * ring as f32 / 40.0));
            }
        }
        let turn = Quat::from_rotation_x(0.7);
        let (from, to, radius) = hull(&points.iter().map(|&point| turn * point + Vec3::X).collect::<Vec<_>>()).expect("a shape");
        assert!((radius - 0.02).abs() < 1e-3, "{radius}");
        let ends = [from, to].map(|end| turn.inverse() * (end - Vec3::X));
        assert!(ends.iter().all(|end| end.x.abs() < 1e-3 && end.y.abs() < 1e-3), "{ends:?}");
        assert!(ends.iter().all(|end| (end.z.abs() - 0.034).abs() < 2e-3), "its ends sit a radius in from a twentieth of the way along: {ends:?}");
        assert!(hull(&points[..3]).is_none());
        let tapered: Vec<Vec3> = points.iter().map(|point| Vec3::new(point.x, point.y, 0.0) * (1.0 + (point.z + 0.06) / 0.12 * 0.6) * 0.75 + Vec3::Z * point.z).collect();
        let (_, _, radius) = hull(&tapered).expect("a shape");
        assert!(radius < 0.0175, "a tapering body is touched no wider than near its thin end, 15 mm there: {radius}");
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
