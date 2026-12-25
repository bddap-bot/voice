use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Button,
    Toggle,
    Submenu,
    Radial,
    TwoAxis,
    FourAxis,
}

impl Kind {
    /// Whether a press on it lasts until it is let go.
    pub fn holds(self) -> bool {
        matches!(self, Kind::Button | Kind::Radial | Kind::TwoAxis | Kind::FourAxis)
    }
}

#[derive(Clone, Debug)]
pub struct Control {
    pub name: String,
    pub kind: Kind,
    pub parameter: String,
    pub value: f32,
    pub axes: Vec<String>,
    pub controls: Vec<Control>,
    pub icon: Option<usize>,
}

/// The value of one particle system's field a target sets: a curve's scale, or a channel of its start colour or of its
/// materials' colour or emission.
#[derive(Clone, Debug, PartialEq)]
pub struct ParticleEffect {
    pub system: usize,
    pub field: ParticleField,
    pub end: End,
    pub channel: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParticleField {
    Rate,
    Distance,
    Speed,
    Size,
    Lifetime,
    Gravity,
    Color,
    Tint,
    Emission,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum End {
    Min,
    Max,
    #[default]
    Both,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Configuration {
    pub parameters: BTreeMap<String, f32>,
}

/// What a menu control reads and sets: the core's evaluator moving the worn figure.
pub trait Parameters {
    fn get(&self, name: &str) -> f32;
    fn set(&mut self, name: &str, value: f32);
    /// Sets each to the file's value.
    fn reset(&mut self);
}
