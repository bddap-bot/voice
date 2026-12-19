//! VRChat's built-in parameters as the overlay's inputs set them; the README lists each with its source or the value it
//! keeps.

use glam::{Quat, Vec3};

/// A finger at or past this share of a firm fist is curled, at or below `EXTENDED` straight; between, its hand makes no
/// gesture.
const CURLED: f32 = 0.5;
const EXTENDED: f32 = 0.2;
/// How quickly the velocities follow the figure's motion, seconds: a hand-held figure's tremor is no locomotion.
const SMOOTHING: f32 = 0.1;

/// VRChat's hand gestures by their `GestureLeft` and `GestureRight` values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Gesture {
    Neutral = 0,
    Fist = 1,
    HandOpen = 2,
    FingerPoint = 3,
    Victory = 4,
    RockNRoll = 5,
    HandGun = 6,
    ThumbsUp = 7,
}

impl Gesture {
    pub fn value(self) -> f32 {
        f32::from(self as u8)
    }
}

/// The gesture a hand whose fingers curl by `curls` (thumb, index, middle, ring, little; each a share of a firm fist)
/// makes, and its weight, the index finger's curl as a trigger reads it.
pub fn gesture(curls: [f32; 5]) -> (Gesture, f32) {
    let weight = curls[1].clamp(0.0, 1.0);
    let read = |curl: f32| if curl >= CURLED { Some(true) } else if curl <= EXTENDED { Some(false) } else { None };
    let [Some(thumb), Some(index), Some(middle), Some(ring), Some(little)] = curls.map(read) else { return (Gesture::Neutral, weight) };
    let gesture = match (thumb, index, middle, ring, little) {
        (true, true, true, true, true) => Gesture::Fist,
        (false, false, false, false, false) => Gesture::HandOpen,
        (true, false, true, true, true) => Gesture::FingerPoint,
        (false, false, true, true, true) => Gesture::HandGun,
        (false, true, true, true, true) => Gesture::ThumbsUp,
        (_, false, false, true, true) => Gesture::Victory,
        (_, false, true, true, false) => Gesture::RockNRoll,
        _ => Gesture::Neutral,
    };
    (gesture, weight)
}

/// The gesture each of the figure's hands makes in `pose`, left then right, with its weight: the hand it points with
/// makes VRChat's pointing gesture whatever its fingers do, and another hand without finger bones makes none.
pub fn hands(model: &crate::vrm::Model, pose: &crate::vrm::Pose, pointing: Option<crate::vrm::Hand>) -> [(Gesture, f32); 2] {
    [crate::vrm::Hand::Left, crate::vrm::Hand::Right].map(|side| match model.finger_curls(pose, side) {
        _ if pointing == Some(side) => (Gesture::FingerPoint, 0.0),
        Some(curls) => gesture(curls),
        None => (Gesture::Neutral, 0.0),
    })
}

/// The figure's velocity and turn, from where it stands each frame.
#[derive(Default)]
pub struct Motion {
    last: Option<(Vec3, Quat)>,
    velocity: Vec3,
    turning: f32,
}

impl Motion {
    /// Follows the figure to `at`, turned by `turn`, `delta` seconds on, `scale` times its own size. Returns
    /// `VelocityX`, `VelocityY`, `VelocityZ` at its own scale in its own frame (Unity's: X to its right, Z ahead) and
    /// `AngularY` in degrees per second, clockwise from above.
    pub fn step(&mut self, at: Vec3, turn: Quat, scale: f32, delta: f32) -> ([f32; 3], f32) {
        if let Some((from, was)) = self.last.filter(|_| delta > 0.0) {
            let moved = turn.inverse() * (at - from) / (scale * delta);
            let turned = turn * was.inverse();
            let (axis, angle) = if turned.w < 0.0 { -turned } else { turned }.to_axis_angle();
            let yaw = -axis.y * angle.to_degrees() / delta;
            let follow = delta / (delta + SMOOTHING);
            self.velocity += (Vec3::new(-moved.x, moved.y, moved.z) - self.velocity) * follow;
            self.turning += (yaw - self.turning) * follow;
        }
        self.last = Some((at, turn));
        (self.velocity.to_array(), self.turning)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CURL: f32 = 0.9;
    const STRAIGHT: f32 = 0.05;

    #[test]
    fn each_hand_shape_makes_its_gesture() {
        let c = CURL;
        let s = STRAIGHT;
        for (curls, wanted) in [
            ([c, c, c, c, c], Gesture::Fist),
            ([s, s, s, s, s], Gesture::HandOpen),
            ([c, s, c, c, c], Gesture::FingerPoint),
            ([c, s, s, c, c], Gesture::Victory),
            ([c, s, c, c, s], Gesture::RockNRoll),
            ([s, s, c, c, c], Gesture::HandGun),
            ([s, c, c, c, c], Gesture::ThumbsUp),
            ([s, c, s, c, s], Gesture::Neutral),
        ] {
            assert_eq!(gesture(curls).0, wanted, "{curls:?}");
        }
    }

    #[test]
    fn a_finger_half_curled_makes_no_gesture_and_the_index_finger_is_the_trigger() {
        assert_eq!(gesture([CURL, CURL, 0.35, CURL, CURL]).0, Gesture::Neutral);
        assert_eq!(gesture([CURL, 0.7, CURL, CURL, CURL]), (Gesture::Fist, 0.7));
        assert_eq!(gesture([CURL, 1.4, CURL, CURL, CURL]).1, 1.0);
    }

    #[test]
    fn a_figure_walking_ahead_reads_forward_velocity_whatever_its_facing() {
        let mut motion = Motion::default();
        let delta = 1.0 / 90.0;
        let facing = Quat::from_rotation_y(0.7);
        let mut velocity = [0.0; 3];
        for frame in 0..90 {
            velocity = motion.step(facing * Vec3::new(0.2, 0.0, 1.5 * frame as f32 * delta), facing, 1.0, delta).0;
        }
        let [x, y, z] = velocity;
        assert!((z - 1.5).abs() < 0.01 && x.abs() < 1e-3 && y.abs() < 1e-3, "ahead at 1.5 m/s: {velocity:?}");
        for frame in 0..90 {
            velocity = motion.step(facing * Vec3::new(0.2 + 0.8 * frame as f32 * delta, 0.0, 1.5 - 0.4 * frame as f32 * delta), facing, 1.0, delta).0;
        }
        assert!((velocity[0] + 0.8).abs() < 0.01 && (velocity[2] + 0.4).abs() < 0.01, "toward the figure's left is Unity's -X: {velocity:?}");
    }

    #[test]
    fn a_figure_turning_right_turns_clockwise_from_above() {
        let mut motion = Motion::default();
        let delta = 1.0 / 90.0;
        let mut turning = 0.0;
        for frame in 0..90 {
            let turn = Quat::from_rotation_y(3.0 - 0.5 * frame as f32 * delta);
            turning = motion.step(Vec3::ZERO, if frame % 2 == 0 { turn } else { -turn }, 1.0, delta).1;
        }
        assert!((turning - 0.5f32.to_degrees()).abs() < 0.3, "0.5 rad/s to its right: {turning}");
    }

    #[test]
    fn a_still_figure_reads_no_motion_whatever_its_facing() {
        let mut motion = Motion::default();
        let mut read = ([1.0; 3], 1.0);
        for _ in 0..10 {
            read = motion.step(Vec3::new(0.3, 1.0, -2.0), Quat::from_rotation_y(2.0), 1.0, 1.0 / 90.0);
        }
        assert_eq!(read, ([0.0; 3], 0.0));
    }

    #[test]
    fn the_gestures_carry_vrchats_numbers() {
        let values = [Gesture::Neutral, Gesture::Fist, Gesture::HandOpen, Gesture::FingerPoint, Gesture::Victory, Gesture::RockNRoll, Gesture::HandGun, Gesture::ThumbsUp].map(Gesture::value);
        assert_eq!(values, [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0]);
    }

    #[test]
    fn victory_and_rock_n_roll_take_the_thumb_either_way() {
        assert_eq!(gesture([STRAIGHT, STRAIGHT, STRAIGHT, CURL, CURL]).0, Gesture::Victory);
        assert_eq!(gesture([STRAIGHT, STRAIGHT, CURL, CURL, STRAIGHT]).0, Gesture::RockNRoll);
    }

    #[test]
    fn a_figure_rising_or_growing_in_place_reads_only_its_rise() {
        let mut motion = Motion::default();
        let delta = 1.0 / 90.0;
        let mut velocity = [0.0; 3];
        for frame in 0..90 {
            let t = frame as f32 * delta;
            velocity = motion.step(Vec3::new(2.0, 1.0 + 0.6 * t, 3.0), Quat::IDENTITY, 0.2 + 0.8 * t, delta).0;
        }
        let [x, y, z] = velocity;
        assert!(x.abs() < 1e-4 && z.abs() < 1e-4, "growing where it stands moves it nowhere: {velocity:?}");
        assert!(y > 0.55 && y < 0.75, "rising 0.6 m/s at about its own size: {y}");
    }

    #[test]
    fn a_sudden_start_reaches_most_of_its_speed_in_a_few_tenths_of_a_second() {
        let mut motion = Motion::default();
        let delta = 1.0 / 90.0;
        let early = (0..10).fold([0.0; 3], |_, frame| motion.step(Vec3::new(0.0, 0.0, frame as f32 * delta), Quat::IDENTITY, 1.0, delta).0)[2];
        assert!(early > 0.5 && early < 0.75, "a tenth of a second in: {early}");
    }
}
