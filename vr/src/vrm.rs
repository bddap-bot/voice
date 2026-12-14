use std::collections::{HashMap, HashSet};

use glam::{Mat4, Quat, Vec2, Vec3};
use serde_json::Value;

pub mod arms;
pub mod constraint;
pub mod contact;
pub mod expressions;
pub mod material_records;
pub mod menu_records;
pub mod particle_records;
pub mod particles;
pub mod spring;

use expressions::Expressions;
use spring::Rig;

const STANDING: &str = include_str!("../../docs/poses/standing.json");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version {
    Zero,
    One,
}

#[derive(Clone, Debug)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Alpha {
    Opaque,
    Cutout(f32),
    Blend,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cull {
    None,
    Back,
    Front,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OutlineWidth {
    World,
    Screen,
}

#[derive(Clone, Debug)]
pub struct Outline {
    pub width: OutlineWidth,
    pub factor: f32,
    pub width_image: Option<usize>,
    pub color: [f32; 3],
    pub lighting_mix: f32,
    /// The width image is a looks outline layer: its RGB the hull's flat-lit colour, its alpha the width, rather than
    /// MToon's width in green under `color`.
    pub layered: bool,
}

#[derive(Clone, Debug)]
pub struct Material {
    pub base: [f32; 4],
    pub base_image: Option<usize>,
    pub shade: [f32; 3],
    pub shade_image: Option<usize>,
    pub alpha: Alpha,
    pub depth_write: bool,
    pub cull: Cull,
    pub shading_shift: f32,
    pub shading_toony: f32,
    pub equalization: f32,
    pub queue: i32,
    pub outline: Option<Outline>,
    /// The look it draws from its record, in place of the one the atlas index names.
    pub own: Option<OwnLook>,
}

/// A material's own look: its entry in the model's looks and, over the material's UV, its emission map (white where
/// none) and its matcap masks (white where none), each an image of the model.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OwnLook {
    pub look: usize,
    pub emission: Option<usize>,
    pub matcap_mask: Option<usize>,
}

struct Node {
    parent: Option<usize>,
    translation: Vec3,
    rotation: Quat,
    scale: Vec3,
    mesh: Option<usize>,
    skin: Option<usize>,
    name: Option<String>,
    hidden: bool,
    /// A renderer the file holds disabled: its own mesh is not drawn, its children are.
    undrawn: bool,
    /// The renderer's material per primitive, where an exporter file names them, in place of the mesh's own.
    slots: Vec<usize>,
}

struct Skin {
    joints: Vec<usize>,
    inverse_bind: Vec<Mat4>,
}

struct Target {
    positions: Vec<Vec3>,
    normals: Vec<Vec3>,
}

struct Primitive {
    positions: Vec<Vec3>,
    normals: Vec<Vec3>,
    uvs: Vec<Vec2>,
    coat_uvs: Option<Vec<Vec2>>,
    joints: Vec<[usize; 4]>,
    weights: Vec<[f32; 4]>,
    indices: Vec<u32>,
    material: Option<usize>,
    targets: Vec<Target>,
}

struct Mesh {
    primitives: Vec<Primitive>,
    weights: Vec<f32>,
}

struct Expression {
    binds: Vec<(usize, usize, f32)>,
    binary: bool,
}

/// How far a gaze angle (degrees) turns an eye: its bone's degrees, or its expression's weight.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RangeMap {
    input: f32,
    output: f32,
}

impl RangeMap {
    fn map(&self, degrees: f32) -> f32 {
        self.output * (degrees / self.input).clamp(0.0, 1.0)
    }
}

#[derive(Clone, Debug)]
struct LookAt {
    /// Whether the figure has eyes the settings can move.
    moves: bool,
    expression: bool,
    offset: Vec3,
    inner: RangeMap,
    outer: RangeMap,
    down: RangeMap,
    up: RangeMap,
}

/// How far a pointing arm swings from straight ahead toward its own side and across the body, and below and above level, in the chest's frame;
/// inside a shoulder's range with room to spare, so a point never strains it.
const ARM_OUT: f32 = 110.0 * std::f32::consts::PI / 180.0;
const ARM_ACROSS: f32 = -25.0 * std::f32::consts::PI / 180.0;
const ARM_DOWN: f32 = -60.0 * std::f32::consts::PI / 180.0;
const ARM_UP: f32 = 75.0 * std::f32::consts::PI / 180.0;
/// The spine's comfortable twist, shared between its bones, for a target past the arm's range.
const TORSO: f32 = 50.0 * std::f32::consts::PI / 180.0;
/// How much nearer the other shoulder must be before the point changes hands, so a target crossing the middle does not flick the arms.
const HAND_HELD: f32 = 0.05;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hand {
    Left,
    Right,
}

impl Hand {
    fn side(self) -> &'static str {
        match self {
            Hand::Left => "left",
            Hand::Right => "right",
        }
    }

    /// The sign of the figure's +X (its left) on this hand's side.
    fn outward(self) -> f32 {
        match self {
            Hand::Left => 1.0,
            Hand::Right => -1.0,
        }
    }
}

/// How a point was made: the hand, the spine's twist toward the hand's side and the angle by which the arm stops short of the target, radians.
#[derive(Clone, Copy, Debug)]
pub struct Reach {
    pub hand: Hand,
    pub torso: f32,
    pub short: f32,
}

pub struct Model {
    pub version: Version,
    nodes: Vec<Node>,
    meshes: Vec<Mesh>,
    skins: Vec<Skin>,
    pub materials: Vec<Material>,
    pub images: Vec<Image>,
    humanoid: Bones<usize>,
    expressions: HashMap<String, Expression>,
    /// The expressions the file names beyond the VRM presets, as it orders them.
    own: Vec<String>,
    look_at: LookAt,
    rest_turns: Vec<Quat>,
    rest_hips: Option<Vec3>,
    rest: Pose,
    rig: Rig,
    constraints: Vec<constraint::Constraint>,
    pub particles: particles::Definition,
    pub program: Option<ObjectProgram>,
    /// Whether the object's parts spread apart when the pointer pushes deep into it.
    pub spreads: bool,
    pub menu: Option<Expressions>,
    /// An exporter file's expression menu, whose parameters the core's evaluator holds.
    pub controls: Option<menu_records::Controls>,
    /// An exporter file's looks, each material's own, which its materials name by `Material::look`.
    pub looks: Option<expressions::Looks>,
    /// An exporter file, whose renderers the core's evaluator shows and hides: every one is drawn switchable.
    pub exporter: bool,
    /// The arm spread the file carries, or why it carries none this host may wear: the overlay refuses the figure then.
    pub arms: Result<arms::Spread, String>,
}

pub struct ObjectProgram {
    pub wasm: Vec<u8>,
    /// The timeline's length in seconds, zero for none.
    pub duration: f32,
    /// Whether it asked for the device's own resource readings as live data.
    pub device_feed: bool,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vertex {
    pub position: [f32; 3],
    pub normal: [f32; 3],
    pub uv: [f32; 2],
    pub joints: [u16; 4],
    pub weights: [f32; 4],
    pub surface: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Draw {
    pub first: u32,
    pub count: u32,
    pub material: usize,
    pub switched: Option<usize>,
    /// What the looks whose cells its triangles' UVs reach draw: only such draws pay for each feature.
    pub features: Features,
}

/// Which of the looks' shading features some look draws. A pipeline is compiled for one, dropping the rest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Features {
    /// A bit per decal slot a look lays a decal in.
    pub decals: u32,
    /// A bit per matcap slot a look draws.
    pub matcaps: u32,
    pub shadow: bool,
    pub second_shadow: bool,
    pub rim: bool,
    pub rim_shade: bool,
    pub emission: bool,
    pub audio_link: bool,
    pub flat: bool,
    pub ramp: bool,
    pub coat: bool,
}

impl Features {
    pub fn of(look: &expressions::Look) -> Features {
        let shadow = match &look.lighting {
            expressions::Lighting::Flat { shadow, .. } => shadow.as_ref(),
            expressions::Lighting::Lit { .. } => None,
        };
        let slots = |present: [bool; 4]| present.iter().enumerate().fold(0, |bits, (slot, &on)| bits | (on as u32) << slot);
        Features {
            decals: slots(look.decals.each_ref().map(Option::is_some)),
            matcaps: slots(look.matcaps.each_ref().map(Option::is_some)),
            shadow: shadow.is_some(),
            second_shadow: shadow.is_some_and(|shadow| shadow.second.is_some()),
            rim: look.rim.is_some(),
            rim_shade: look.rim_shade.is_some(),
            emission: look.emission.is_some(),
            audio_link: look.audio_link.is_some(),
            flat: matches!(look.lighting, expressions::Lighting::Flat { .. }),
            ramp: matches!(&look.lighting, expressions::Lighting::Lit { ramp: Some(ramp), .. } if ramp.len() >= 2),
            coat: look.clearcoat.is_some(),
        }
    }

}

impl std::ops::BitOr for Features {
    type Output = Features;

    fn bitor(self, other: Features) -> Features {
        Features {
            decals: self.decals | other.decals,
            matcaps: self.matcaps | other.matcaps,
            shadow: self.shadow || other.shadow,
            second_shadow: self.second_shadow || other.second_shadow,
            rim: self.rim || other.rim,
            rim_shade: self.rim_shade || other.rim_shade,
            emission: self.emission || other.emission,
            audio_link: self.audio_link || other.audio_link,
            flat: self.flat || other.flat,
            ramp: self.ramp || other.ramp,
            coat: self.coat || other.coat,
        }
    }
}

struct Delta {
    slot: u32,
    position: Vec3,
    normal: Vec3,
}

struct Morph {
    mesh: usize,
    target: usize,
    deltas: Vec<Delta>,
    /// A smaller step waits: every target on a vertex waiting at once leaves it within `UNSEEN_MOVE` and `UNSEEN_TURN`.
    unseen_step: f32,
}

/// In the mesh's own units, metres in an exporter file; the overlay draws a figure smaller still.
const UNSEEN_MOVE: f32 = 1e-4;
const UNSEEN_TURN: f32 = 1e-3;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Surface {
    pub hue: [f32; 4],
    pub color: [f32; 4],
    /// The menu's tone by `expressions::Tone::channel`, at rest (1, 0, 0, 1): Poiyomi's under the hue mask's alpha, blue
    /// and green, lilToon's saturation scale under its red, as lilToon's own mask is.
    pub tone: [f32; 4],
    /// Each animated look field's value by slot, a row per `expressions::Field`; the material's own where its bit in
    /// `animated` (row * 4 + slot) is clear.
    pub look: [[f32; 4]; expressions::FIELDS],
    pub animated: [u32; 4],
}

impl Default for Surface {
    fn default() -> Self { Self { hue: [0.0; 4], color: [1.0, 1.0, 1.0, 0.0], tone: [1.0, 0.0, 0.0, 1.0], look: [[0.0; 4]; expressions::FIELDS], animated: [0; 4] } }
}

pub struct Skinned {
    pub vertices: Vec<Vertex>,
    /// Each vertex's second UV, empty unless a draw is coated.
    pub coat_uvs: Vec<[f32; 2]>,
    pub indices: Vec<u32>,
    pub draws: Vec<Draw>,
    joints: Vec<(usize, Mat4)>,
    morphs: Vec<Morph>,
    applied: Vec<f32>,
    touched: Vec<u32>,
    stamps: Vec<u32>,
    stamp: u32,
    spans: HashMap<usize, std::ops::Range<usize>>,
    regions: HashMap<(usize, [u32; 4]), usize>,
    pub surfaces: Vec<Surface>,
    uvs: Vec<[f32; 2]>,
    moved: HashMap<usize, [f32; 4]>,
    retextured: Vec<u32>,
}

#[derive(Clone, Default)]
pub struct Pose {
    rotations: Vec<Quat>,
    translations: Vec<Vec3>,
    scales: Vec<Vec3>,
    pub weights: Weights,
    /// The weights clips give constraints, by constrained node, over the weights the file saves.
    constraint_weights: HashMap<usize, f32>,
}

/// Each mesh's blendshape weights, indexed by mesh, in one buffer.
#[derive(Clone, Debug, PartialEq)]
pub struct Weights {
    values: Vec<f32>,
    starts: std::sync::Arc<[usize]>,
}

impl Weights {
    pub fn new<'a>(meshes: impl IntoIterator<Item = &'a [f32]>) -> Weights {
        let mut values = Vec::new();
        let mut starts = vec![0];
        for weights in meshes {
            values.extend_from_slice(weights);
            starts.push(values.len());
        }
        Weights { values, starts: starts.into() }
    }
}

impl Default for Weights {
    fn default() -> Weights {
        Weights::new([])
    }
}

impl std::ops::Index<usize> for Weights {
    type Output = [f32];
    fn index(&self, mesh: usize) -> &[f32] {
        &self.values[self.starts[mesh]..self.starts[mesh + 1]]
    }
}

impl std::ops::IndexMut<usize> for Weights {
    fn index_mut(&mut self, mesh: usize) -> &mut [f32] {
        &mut self.values[self.starts[mesh]..self.starts[mesh + 1]]
    }
}

impl Pose {
    pub fn place(&mut self, node: usize, translation: Vec3, rotation: Quat, scale: Vec3) {
        (self.translations[node], self.rotations[node], self.scales[node]) = (translation, rotation, scale);
    }
}

/// The humanoid bones by their VRM 1.0 names, which every file's and clip's bones are read as.
const BONES: [&str; 55] = [
    "hips", "spine", "chest", "upperChest", "neck", "head", "leftEye", "rightEye", "jaw",
    "leftUpperLeg", "leftLowerLeg", "leftFoot", "leftToes", "rightUpperLeg", "rightLowerLeg", "rightFoot", "rightToes",
    "leftShoulder", "leftUpperArm", "leftLowerArm", "leftHand", "rightShoulder", "rightUpperArm", "rightLowerArm", "rightHand",
    "leftThumbMetacarpal", "leftThumbProximal", "leftThumbDistal", "leftIndexProximal", "leftIndexIntermediate", "leftIndexDistal",
    "leftMiddleProximal", "leftMiddleIntermediate", "leftMiddleDistal", "leftRingProximal", "leftRingIntermediate", "leftRingDistal",
    "leftLittleProximal", "leftLittleIntermediate", "leftLittleDistal",
    "rightThumbMetacarpal", "rightThumbProximal", "rightThumbDistal", "rightIndexProximal", "rightIndexIntermediate", "rightIndexDistal",
    "rightMiddleProximal", "rightMiddleIntermediate", "rightMiddleDistal", "rightRingProximal", "rightRingIntermediate", "rightRingDistal",
    "rightLittleProximal", "rightLittleIntermediate", "rightLittleDistal",
];

/// One of `BONES`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bone(u8);

impl Bone {
    pub const HIPS: Bone = Bone(0);

    pub fn named(name: &str) -> Option<Bone> {
        BONES.iter().position(|&bone| bone == name).map(|at| Bone(at as u8))
    }

    pub fn name(self) -> &'static str {
        BONES[self.0 as usize]
    }
}

/// A value for each humanoid bone that has one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bones<T>([Option<T>; BONES.len()]);

impl<T: Copy> Default for Bones<T> {
    fn default() -> Self {
        Bones([None; BONES.len()])
    }
}

impl<T: Copy> Bones<T> {
    pub fn get(&self, name: &str) -> Option<T> {
        self.at(Bone::named(name)?)
    }

    pub fn at(&self, bone: Bone) -> Option<T> {
        self.0[bone.0 as usize]
    }

    pub fn set(&mut self, bone: Bone, value: T) {
        self.0[bone.0 as usize] = Some(value);
    }

    pub fn iter(&self) -> impl Iterator<Item = (Bone, T)> + '_ {
        self.0.iter().enumerate().filter_map(|(at, value)| Some((Bone(at as u8), (*value)?)))
    }

    /// Takes each bone `other` has a value for from it.
    pub fn extend(&mut self, other: &Bones<T>) {
        for (bone, value) in other.iter() {
            self.set(bone, value);
        }
    }
}

impl<T: Copy> FromIterator<(Bone, T)> for Bones<T> {
    fn from_iter<I: IntoIterator<Item = (Bone, T)>>(values: I) -> Self {
        let mut bones = Bones::default();
        for (bone, value) in values {
            bones.set(bone, value);
        }
        bones
    }
}

impl<T: Copy> std::ops::Index<&str> for Bones<T> {
    type Output = T;
    fn index(&self, name: &str) -> &T {
        self.0[Bone::named(name).unwrap_or_else(|| panic!("{name} is not a humanoid bone")).0 as usize].as_ref().unwrap_or_else(|| panic!("no {name}"))
    }
}

#[derive(Clone, Copy, Default)]
pub struct Humanoid {
    pub rotations: Bones<Quat>,
    pub hips: Option<Vec3>,
}

struct Document<'a> {
    json: Value,
    binary: &'a [u8],
    object: bool,
    /// An exporter file's images are whatever its textures were: PNG or JPEG.
    exporter: bool,
    unstored: std::cell::Cell<usize>,
}

pub const PROGRAM: &str = "VOICE_program";
/// The extension an Avatar Workshop exporter file carries its model in.
pub const EXPORTER: &str = "AW_avatar";
pub const SPREAD: &str = "VOICE_spread";
pub const OBJECT_TEXTURE: u32 = 2048;
pub const OBJECT_IMAGES: usize = 8;
pub const OBJECT_NODES: usize = 4096;
/// Deep enough for any machine or skeleton, shallow enough that walking every vertex's ancestors stays cheap.
pub const OBJECT_DEPTH: usize = 64;
/// Values an accessor with no buffer view may claim, and all of an object's together, each read counted again; they cost memory their file never paid for. Puppet exporters share one sparse accessor across many morph targets, so a puppet's are not totalled.
const UNSTORED: usize = 1 << 24;
/// How much darker than lit an object's unlit side is.
const OBJECT_SHADE: f32 = 0.15;
/// Objects shade smoothly so their form reads; MToon's default is a near-hard terminator.
const OBJECT_TOONY: f32 = 0.2;

fn chunks(bytes: &[u8]) -> Result<(Value, &[u8]), String> {
    let (text, binary) = glb(bytes)?;
    Ok((serde_json::from_slice(text).map_err(|error| error.to_string())?, binary))
}

/// A binary glTF file's JSON text and binary chunk.
fn glb(bytes: &[u8]) -> Result<(&[u8], &[u8]), String> {
    let word = |at: usize| bytes.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize).ok_or("truncated glTF binary");
    if bytes.get(..4) != Some(b"glTF") || word(4)? != 2 || word(8)? != bytes.len() {
        return Err("not a binary glTF 2 file".into());
    }
    let json_length = word(12)?;
    if bytes.get(16..20) != Some(b"JSON") {
        return Err("glTF binary has no JSON chunk".into());
    }
    let json = bytes.get(20..20 + json_length).ok_or("truncated JSON chunk")?;
    let at = 20 + json_length;
    if at == bytes.len() {
        return Ok((json, &[]));
    }
    let binary_length = word(at)?;
    if bytes.get(at + 4..at + 8) != Some(b"BIN\0") {
        return Err("second glTF chunk is not BIN".into());
    }
    Ok((json, bytes.get(at + 8..at + 8 + binary_length).ok_or("truncated BIN chunk")?))
}

fn number(value: &Value, fallback: f32) -> f32 {
    value.as_f64().map_or(fallback, |value| value as f32)
}

fn floats<const N: usize>(value: &Value, fallback: [f32; N]) -> [f32; N] {
    let mut out = fallback;
    if let Some(array) = value.as_array() {
        for (slot, item) in out.iter_mut().zip(array) {
            *slot = number(item, *slot);
        }
    }
    out
}

fn index(value: &Value) -> Option<usize> {
    value.as_u64().map(|value| value as usize)
}

/// VRM 1.0's preset names and VRM 0.x's, lowercased: a custom expression of one of these names is no expression of the figure's own.
const PRESETS: &[&str] = &["aa", "ih", "ou", "ee", "oh", "happy", "angry", "sad", "relaxed", "surprised", "neutral", "blink", "blinkleft", "blinkright", "lookup", "lookdown", "lookleft", "lookright", "joy", "sorrow", "fun"];

fn expression_one(name: &str) -> &str {
    match name {
        "a" => "aa",
        "i" => "ih",
        "u" => "ou",
        "e" => "ee",
        "o" => "oh",
        "joy" => "happy",
        "sorrow" => "sad",
        "fun" => "relaxed",
        "blink_l" => "blinkLeft",
        "blink_r" => "blinkRight",
        "lookleft" => "lookLeft",
        "lookright" => "lookRight",
        "lookup" => "lookUp",
        "lookdown" => "lookDown",
        name => name,
    }
}

/// Read as three-vrm reads it, raising a tiny input to its minimum.
fn range_map(input: Option<&Value>, output: Option<&Value>, fallback: f32) -> RangeMap {
    RangeMap { input: input.map_or(90.0, |value| number(value, 90.0)).max(0.01), output: output.map_or(fallback, |value| number(value, fallback)) }
}

fn look_at(version: Version, extensions: &Value) -> LookAt {
    match version {
        Version::One => {
            let look = &extensions["VRMC_vrm"]["lookAt"];
            let expression = look["type"].as_str() == Some("expression");
            let map = |key: &str| range_map(look[key].get("inputMaxValue"), look[key].get("outputScale"), if expression { 1.0 } else { 10.0 });
            LookAt { moves: look.is_object(), expression, offset: Vec3::from(floats(&look["offsetFromHeadBone"], [0.0, 0.06, 0.0])), inner: map("rangeMapHorizontalInner"), outer: map("rangeMapHorizontalOuter"), down: map("rangeMapVerticalDown"), up: map("rangeMapVerticalUp") }
        }
        Version::Zero => {
            let look = &extensions["VRM"]["firstPerson"];
            let expression = look["lookAtTypeName"].as_str() == Some("BlendShape");
            let map = |key: &str| range_map(look[key].get("xRange"), look[key].get("yRange"), if expression { 1.0 } else { 10.0 });
            let offset = &look["firstPersonBoneOffset"];
            let offset = if offset.is_object() { Vec3::new(number(&offset["x"], 0.0), number(&offset["y"], 0.06), -number(&offset["z"], 0.0)) } else { Vec3::new(0.0, 0.06, 0.0) };
            LookAt { moves: look.is_object(), expression, offset, inner: map("lookAtHorizontalInner"), outer: map("lookAtHorizontalOuter"), down: map("lookAtVerticalDown"), up: map("lookAtVerticalUp") }
        }
    }
}

/// Area-weighted vertex normals, for a primitive that carries none.
fn smooth_normals(positions: &[Vec3], indices: &[u32]) -> Vec<Vec3> {
    let mut normals = vec![Vec3::ZERO; positions.len()];
    for triangle in indices.chunks_exact(3) {
        let [a, b, c] = [0, 1, 2].map(|corner| triangle[corner] as usize);
        let face = (positions[b] - positions[a]).cross(positions[c] - positions[a]);
        for vertex in [a, b, c] {
            normals[vertex] += face;
        }
    }
    normals.into_iter().map(|normal| normal.try_normalize().unwrap_or(Vec3::Z)).collect()
}

fn rotation(world: &Mat4) -> Quat {
    world.to_scale_rotation_translation().1
}

pub fn bone_one(name: &str) -> String {
    name.replace("ThumbProximal", "ThumbMetacarpal").replace("ThumbIntermediate", "ThumbProximal")
}

pub fn linear_to_srgb(value: f32) -> f32 {
    if value <= 0.0031308 { value * 12.92 } else { 1.055 * value.powf(1.0 / 2.4) - 0.055 }
}

pub fn srgb_to_linear(value: f32) -> f32 {
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

impl Document<'_> {
    fn component_size(kind: u64) -> Result<usize, String> {
        match kind {
            5120 | 5121 => Ok(1),
            5122 | 5123 => Ok(2),
            5125 | 5126 => Ok(4),
            other => Err(format!("accessor component type {other}")),
        }
    }

    fn read_component(bytes: &[u8], kind: u64) -> f64 {
        match kind {
            5120 => bytes[0] as i8 as f64,
            5121 => bytes[0] as f64,
            5122 => i16::from_le_bytes([bytes[0], bytes[1]]) as f64,
            5123 => u16::from_le_bytes([bytes[0], bytes[1]]) as f64,
            5125 => u32::from_le_bytes(bytes[..4].try_into().unwrap()) as f64,
            _ => f32::from_le_bytes(bytes[..4].try_into().unwrap()) as f64,
        }
    }

    fn view(&self, view: usize) -> Result<(&[u8], Option<usize>), String> {
        let view = &self.json["bufferViews"][view];
        if index(&view["buffer"]) != Some(0) || self.json["buffers"][0].get("uri").is_some() {
            return Err("only the embedded binary buffer is supported".into());
        }
        let offset = index(&view["byteOffset"]).unwrap_or(0);
        let length = index(&view["byteLength"]).ok_or("bufferView without byteLength")?;
        let end = offset.checked_add(length).ok_or("bufferView outside the buffer")?;
        Ok((self.binary.get(offset..end).ok_or("bufferView outside the buffer")?, index(&view["byteStride"])))
    }

    fn elements(&self, view: usize, offset: usize, kind: u64, components: usize, count: usize) -> Result<Vec<f64>, String> {
        let size = Self::component_size(kind)?;
        let (bytes, stride) = self.view(view)?;
        let stride = stride.unwrap_or(size * components);
        if stride < size * components {
            return Err("a byteStride shorter than its element".into());
        }
        let span = count.checked_sub(1).map_or(Some(0), |last| last.checked_mul(stride)?.checked_add(size * components)?.checked_add(offset));
        if span.is_none_or(|span| span > bytes.len()) {
            return Err("accessor outside its bufferView".into());
        }
        let mut out = Vec::with_capacity(count * components);
        for element in 0..count {
            for component in 0..components {
                let at = offset + element * stride + component * size;
                out.push(Self::read_component(bytes.get(at..at + size).ok_or("accessor outside its bufferView")?, kind));
            }
        }
        Ok(out)
    }

    fn accessor(&self, accessor: usize) -> Result<(Vec<f64>, usize), String> {
        let accessor = &self.json["accessors"][accessor];
        let components = match accessor["type"].as_str() {
            Some("SCALAR") => 1,
            Some("VEC2") => 2,
            Some("VEC3") => 3,
            Some("VEC4") | Some("MAT2") => 4,
            Some("MAT3") => 9,
            Some("MAT4") => 16,
            other => return Err(format!("accessor type {other:?}")),
        };
        let kind = accessor["componentType"].as_u64().ok_or("accessor without componentType")?;
        let count = index(&accessor["count"]).ok_or("accessor without count")?;
        let mut values = match index(&accessor["bufferView"]) {
            Some(view) => self.elements(view, index(&accessor["byteOffset"]).unwrap_or(0), kind, components, count)?,
            None => {
                let values = count.checked_mul(components).filter(|&values| values <= UNSTORED).ok_or("an accessor without a bufferView claims too many values")?;
                if self.object {
                    let total = self.unstored.get() + values;
                    if total > UNSTORED {
                        return Err("accessors without a bufferView claim too many values".into());
                    }
                    self.unstored.set(total);
                }
                vec![0.0; values]
            }
        };
        if let Some(sparse) = accessor.get("sparse") {
            let changed = index(&sparse["count"]).ok_or("sparse without count")?;
            let indices = &sparse["indices"];
            let at = self.elements(index(&indices["bufferView"]).ok_or("sparse indices without bufferView")?, index(&indices["byteOffset"]).unwrap_or(0), indices["componentType"].as_u64().unwrap_or(5125), 1, changed)?;
            let replaced = self.elements(index(&sparse["values"]["bufferView"]).ok_or("sparse values without bufferView")?, index(&sparse["values"]["byteOffset"]).unwrap_or(0), kind, components, changed)?;
            for (slot, value) in at.iter().zip(replaced.chunks_exact(components)) {
                let slot = *slot as usize;
                values.get_mut(slot * components..(slot + 1) * components).ok_or("sparse index outside the accessor")?.copy_from_slice(value);
            }
        }
        if accessor["normalized"].as_bool() == Some(true) {
            let scale = match kind {
                5120 => 127.0,
                5121 => 255.0,
                5122 => 32767.0,
                5123 => 65535.0,
                _ => 1.0,
            };
            values.iter_mut().for_each(|value| *value = (*value / scale).max(-1.0));
        }
        Ok((values, components))
    }

    fn vec2s(&self, accessor: usize) -> Result<Vec<Vec2>, String> {
        Ok(self.accessor(accessor)?.0.chunks_exact(2).map(|v| Vec2::new(v[0] as f32, v[1] as f32)).collect())
    }

    fn vec3s(&self, accessor: usize) -> Result<Vec<Vec3>, String> {
        let (values, components) = self.accessor(accessor)?;
        if components != 3 {
            return Err("expected a VEC3 accessor".into());
        }
        Ok(values.chunks_exact(3).map(|v| Vec3::new(v[0] as f32, v[1] as f32, v[2] as f32)).collect())
    }

    fn image(&self, image: usize) -> Result<Image, String> {
        let entry = &self.json["images"][image];
        if self.object || self.exporter {
            let (bytes, _) = self.view(index(&entry["bufferView"]).ok_or("image without bufferView")?)?;
            let reader = || image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().map_err(|error| format!("image {image}: {error}"));
            let (width, height) = reader()?.into_dimensions().map_err(|error| format!("image {image}: {error}"))?;
            if self.object && width.max(height) > OBJECT_TEXTURE {
                return Err(format!("image {image} is {width}x{height}, over {OBJECT_TEXTURE} on a side"));
            }
            let rgba = reader()?.decode().map_err(|error| format!("image {image}: {error}"))?.into_rgba8();
            return Ok(Image { width: rgba.width(), height: rgba.height(), rgba: rgba.into_raw() });
        }
        if entry["mimeType"].as_str() != Some("image/webp") {
            return Err(format!("image {image} is {}, but rendered textures are packed as lossless WebP", entry["mimeType"]));
        }
        let (bytes, _) = self.view(index(&entry["bufferView"]).ok_or("image without bufferView")?)?;
        let mut decoder = image_webp::WebPDecoder::new(std::io::Cursor::new(bytes)).map_err(|error| format!("image {image}: {error}"))?;
        let (width, height) = decoder.dimensions();
        let mut pixels = vec![0; decoder.output_buffer_size().ok_or("image too large")?];
        decoder.read_image(&mut pixels).map_err(|error| format!("image {image}: {error}"))?;
        let rgba = if decoder.has_alpha() { pixels } else { pixels.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect() };
        Ok(Image { width, height, rgba })
    }

    fn texture_image(&self, texture: &Value) -> Option<usize> {
        let texture = &self.json["textures"][index(texture)?];
        index(&texture["extensions"]["EXT_texture_webp"]["source"]).or_else(|| index(&texture["source"]))
    }
}

fn material_zero(document: &Document, material: &Value, properties: &Value) -> Material {
    if properties["shader"].as_str() != Some("VRM/MToon") {
        return material_one(document, material);
    }
    let float = |name: &str, fallback| number(&properties["floatProperties"][name], fallback);
    let color = |name: &str| {
        let fallback = if name == "_OutlineColor" { [0.0, 0.0, 0.0, 1.0] } else { [1.0; 4] };
        let [r, g, b, a] = floats(&properties["vectorProperties"][name], fallback);
        [srgb_to_linear(r), srgb_to_linear(g), srgb_to_linear(b), a]
    };
    let texture = |name: &str| document.texture_image(&properties["textureProperties"][name]);
    let shade_shift = float("_ShadeShift", 0.0);
    let shading_toony = shade_shift.mul_add(0.5, 0.5) * (1.0 - float("_ShadeToony", 0.9)) + float("_ShadeToony", 0.9);
    let keyword = |name: &str| properties["keywordMap"][name].as_bool() == Some(true);
    let alpha = if keyword("_ALPHABLEND_ON") {
        Alpha::Blend
    } else if keyword("_ALPHATEST_ON") {
        Alpha::Cutout(float("_Cutoff", 0.5))
    } else {
        Alpha::Opaque
    };
    let [r, g, b, _] = color("_ShadeColor");
    let width = match float("_OutlineWidthMode", 0.0) as i32 {
        1 => Some(OutlineWidth::World),
        2 => Some(OutlineWidth::Screen),
        _ => None,
    };
    let [outline_r, outline_g, outline_b, _] = color("_OutlineColor");
    Material {
        base: color("_Color"),
        base_image: texture("_MainTex"),
        shade: [r, g, b],
        shade_image: texture("_ShadeTexture"),
        alpha,
        depth_write: alpha != Alpha::Blend || float("_ZWrite", 0.0) == 1.0,
        cull: if float("_CullMode", 2.0) as i32 == 0 { Cull::None } else { Cull::Back },
        shading_shift: -shade_shift - (1.0 - shading_toony),
        shading_toony,
        equalization: 1.0 - float("_IndirectLightIntensity", 0.1),
        queue: properties["renderQueue"].as_i64().map_or(2000, |queue| queue as i32),
        outline: width.map(|width| Outline {
            width,
            factor: 0.01 * float("_OutlineWidth", 0.0),
            width_image: texture("_OutlineWidthTexture"),
            color: [outline_r, outline_g, outline_b],
            lighting_mix: if float("_OutlineColorMode", 0.0) as i32 == 1 { float("_OutlineLightingMix", 1.0) } else { 0.0 },
            layered: false,
        }),
        own: None,
    }
}

fn material_one(document: &Document, material: &Value) -> Material {
    let pbr = &material["pbrMetallicRoughness"];
    let base = floats(&pbr["baseColorFactor"], [1.0; 4]);
    let base_image = document.texture_image(&pbr["baseColorTexture"]["index"]);
    let alpha = match material["alphaMode"].as_str() {
        Some("MASK") => Alpha::Cutout(number(&material["alphaCutoff"], 0.5)),
        Some("BLEND") => Alpha::Blend,
        _ => Alpha::Opaque,
    };
    let toon = &material["extensions"]["VRMC_materials_mtoon"];
    let lit = toon.is_null();
    // A converter keeps Unity's ZWrite On on a plain blended material in its glTF extras.
    let depth_write = alpha != Alpha::Blend || toon["transparentWithZWrite"].as_bool() == Some(true) || material["extras"]["depthWrite"].as_bool() == Some(true);
    let queue = match alpha {
        Alpha::Opaque => 2000,
        Alpha::Cutout(_) => 2450,
        Alpha::Blend => (if depth_write { 2501 } else { 3000 }) + toon["renderQueueOffsetNumber"].as_i64().unwrap_or(0) as i32,
    };
    let width = match toon["outlineWidthMode"].as_str() {
        Some("worldCoordinates") => Some(OutlineWidth::World),
        Some("screenCoordinates") => Some(OutlineWidth::Screen),
        _ => None,
    };
    // A puppet's plain material is the page's MeshStandardMaterial: toony 0.5 and shift -0.5 turn the toon ramp into clamp(n·l), and a black shade without equalization leaves three.js's Lambert term.
    let (unlit, toony, shift, equalization) = match (lit, document.object) {
        (false, _) => (0.0, 0.9, 0.0, 0.9),
        (true, true) => (OBJECT_SHADE, OBJECT_TOONY, 0.0, 0.9),
        (true, false) => (0.0, 0.5, -0.5, 0.0),
    };
    Material {
        base,
        base_image,
        shade: if lit { [base[0] * unlit, base[1] * unlit, base[2] * unlit] } else { floats(&toon["shadeColorFactor"], [0.0; 3]) },
        shade_image: if lit { base_image } else { document.texture_image(&toon["shadeMultiplyTexture"]["index"]) },
        alpha,
        depth_write,
        cull: if material["doubleSided"].as_bool() == Some(true) { Cull::None } else { Cull::Back },
        shading_shift: number(&toon["shadingShiftFactor"], shift),
        shading_toony: number(&toon["shadingToonyFactor"], toony),
        equalization: number(&toon["giEqualizationFactor"], equalization),
        queue,
        outline: width.map(|width| Outline {
            width,
            factor: number(&toon["outlineWidthFactor"], 0.0),
            width_image: document.texture_image(&toon["outlineWidthMultiplyTexture"]["index"]),
            color: floats(&toon["outlineColorFactor"], [0.0; 3]),
            lighting_mix: number(&toon["outlineLightingMixFactor"], 1.0),
            layered: false,
        }),
        own: None,
    }
}

/// glTF mesh `mesh` as a mesh-mode particle renderer draws it: its primitives' triangles together.
fn particle_mesh(meshes: &[Mesh], mesh: usize) -> Option<Value> {
    let (mut positions, mut uvs, mut indices) = (Vec::new(), Vec::new(), Vec::new());
    for primitive in &meshes.get(mesh)?.primitives {
        let base = (positions.len() / 3) as u32;
        positions.extend(primitive.positions.iter().flat_map(|p| p.to_array()));
        uvs.extend(primitive.uvs.iter().flat_map(|uv| uv.to_array()));
        indices.extend(primitive.indices.iter().map(|&i| base + i));
    }
    // A mesh past the particle limits leaves its own system undrawn rather than refusing the avatar's every system.
    if positions.len() / 3 > particles::MAX_VERTICES || indices.len() > particles::MAX_INDICES {
        return None;
    }
    Some(serde_json::json!({"positions": positions, "uvs": uvs, "indices": indices}))
}

/// An exporter file's material: its base colour, alpha, cull, depth and queue from its record, the glTF fallback's
/// colour where the record's shader declares none.
fn material_record(document: &Document, material: &Value, record: &avatar_core::model::Material) -> Material {
    use avatar_core::model::{BlendFactor, MaterialProperty};
    let fallback = material_one(document, material);
    // Unity hands a shader its colour properties converted from sRGB in a linear-space project, as VRChat's are.
    let base = match record.declared.get("_Color") {
        Some(MaterialProperty::Color(color)) => [srgb_to_linear(color[0]), srgb_to_linear(color[1]), srgb_to_linear(color[2]), color[3]],
        _ => fallback.base,
    };
    let base_image = match record.declared.get("_MainTex") {
        Some(MaterialProperty::Texture(texture)) => texture.texture.and_then(|texture| document.texture_image(&Value::from(texture.0))),
        _ => fallback.base_image,
    };
    let blends = record.blend.as_ref().is_some_and(|blend| (blend.src_color, blend.dst_color) != (BlendFactor::One, BlendFactor::Zero));
    let cutoff = match record.declared.get("_Cutoff") {
        Some(MaterialProperty::Float(cutoff)) => *cutoff,
        _ => 0.5,
    };
    let alpha = if blends {
        Alpha::Blend
    } else if (2450..2500).contains(&record.render_queue) || record.keywords.iter().any(|keyword| keyword == "_ALPHATEST_ON") {
        Alpha::Cutout(cutoff)
    } else {
        Alpha::Opaque
    };
    let cull = match record.cull {
        avatar_core::model::Cull::Off => Cull::None,
        avatar_core::model::Cull::Back => Cull::Back,
        avatar_core::model::Cull::Front => Cull::Front,
    };
    Material { base, base_image, shade: [0.0; 3], shade_image: base_image, alpha, depth_write: record.depth_write, cull, queue: record.render_queue, outline: None, ..fallback }
}

impl Model {
    pub fn parse(bytes: &[u8]) -> Result<Model, String> {
        Ok(Model::read(bytes, false, false)?.0)
    }

    /// A figure to wear, with what builds the core's evaluator that moves it where the file is an exporter file.
    pub fn worn(bytes: &[u8]) -> Result<(Model, Option<crate::evaluated::Unbuilt>), String> {
        Model::read(bytes, false, true)
    }

    /// A plain binary glTF 2 scene: PNG, JPEG or WebP textures, and VRM extensions optional.
    pub fn object(bytes: &[u8]) -> Result<Model, String> {
        Ok(Model::read(bytes, true, false)?.0)
    }

    fn read(bytes: &[u8], object: bool, moved: bool) -> Result<(Model, Option<crate::evaluated::Unbuilt>), String> {
        let (text, binary) = glb(bytes)?;
        let json: Value = serde_json::from_slice(text).map_err(|error| error.to_string())?;
        let exported = match json["extensions"].get(EXPORTER) {
            Some(_) if !object => Some(avatar_core::read(bytes).map_err(|error| format!("{EXPORTER}: {error}"))?),
            _ => None,
        };
        let exporter = exported.as_ref().map(|avatar| &avatar.model);
        let document = Document { json, binary, object, exporter: exporter.is_some(), unstored: Default::default() };
        let json = &document.json;
        let extensions = &json["extensions"];
        let (version, humanoid): (Version, Bones<usize>) = if let Some(avatar) = &exporter {
            let name = |bone: &avatar_core::model::HumanBodyBone| {
                let unity = serde_json::to_value(bone).ok()?.as_str()?.to_owned();
                let mut letters = unity.chars();
                Bone::named(&bone_one(&letters.next()?.to_lowercase().chain(letters).collect::<String>()))
            };
            (Version::One, avatar.humanoid.bones.iter().filter_map(|(bone, human)| Some((name(bone)?, human.node.0 as usize))).collect())
        } else if let Some(vrm) = extensions.get("VRMC_vrm") {
            let bones = vrm["humanoid"]["humanBones"].as_object().ok_or("VRMC_vrm without humanBones")?;
            (Version::One, bones.iter().filter_map(|(name, bone)| Some((Bone::named(name)?, index(&bone["node"])?))).collect())
        } else if let Some(vrm) = extensions.get("VRM") {
            let bones = vrm["humanoid"]["humanBones"].as_array().ok_or("VRM without humanBones")?;
            (Version::Zero, bones.iter().filter_map(|bone| Some((Bone::named(&bone_one(bone["bone"].as_str()?))?, index(&bone["node"])?))).collect())
        } else if object {
            (Version::One, Bones::default())
        } else {
            return Err("file is not a VRM puppet".into());
        };

        let empty = Vec::new();
        let list = |key: &str| json[key].as_array().unwrap_or(&empty);
        let mut nodes: Vec<Node> = list("nodes")
            .iter()
            .map(|node| {
                let (scale, rotation, translation) = match node.get("matrix") {
                    Some(matrix) => Mat4::from_cols_array(&floats(matrix, Mat4::IDENTITY.to_cols_array())).to_scale_rotation_translation(),
                    None => (Vec3::from(floats(&node["scale"], [1.0; 3])), Quat::from_array(floats(&node["rotation"], [0.0, 0.0, 0.0, 1.0])), Vec3::from(floats(&node["translation"], [0.0; 3]))),
                };
                Node { parent: None, translation, rotation, scale, mesh: index(&node["mesh"]), skin: index(&node["skin"]), name: node["name"].as_str().map(str::to_owned), hidden: node["extensions"]["KHR_node_visibility"]["visible"] == false, undrawn: false, slots: Vec::new() }
            })
            .collect();
        if let Some(avatar) = &exporter {
            for (node, record) in nodes.iter_mut().zip(&avatar.nodes) {
                node.hidden |= !record.active;
            }
            for renderer in &avatar.renderers {
                let node = nodes.get_mut(renderer.node.0 as usize).ok_or("a renderer's node is out of range")?;
                node.undrawn = !renderer.enabled;
                node.slots = renderer.materials.iter().map(|material| material.0 as usize).collect();
            }
            // Clips turn a humanoid bone from the T-pose Unity built the humanoid on, which the file's own rest need not hold.
            let posed: HashSet<usize> = humanoid.iter().map(|(_, node)| node).collect();
            for bone in avatar.humanoid.skeleton.iter().filter(|bone| posed.contains(&(bone.node.0 as usize))) {
                nodes.get_mut(bone.node.0 as usize).ok_or("a humanoid skeleton bone's node is out of range")?.rotation = Quat::from_array(bone.rotation);
            }
        }
        let mut children = vec![Vec::new(); nodes.len()];
        for (parent, node) in list("nodes").iter().enumerate() {
            for child in node["children"].as_array().unwrap_or(&empty).iter().filter_map(index) {
                children[parent].push(child);
                let node = nodes.get_mut(child).ok_or("child node out of range")?;
                if node.parent.replace(parent).is_some() {
                    return Err("a node has two parents".into());
                }
            }
        }

        let skins = list("skins")
            .iter()
            .map(|skin| {
                let joints: Vec<usize> = skin["joints"].as_array().ok_or("skin without joints")?.iter().filter_map(index).collect();
                let inverse_bind = match index(&skin["inverseBindMatrices"]) {
                    Some(accessor) => document.accessor(accessor)?.0.chunks_exact(16).map(|m| Mat4::from_cols_array(&std::array::from_fn(|i| m[i] as f32))).collect(),
                    None => vec![Mat4::IDENTITY; joints.len()],
                };
                Ok(Skin { joints, inverse_bind })
            })
            .collect::<Result<Vec<_>, String>>()?;

        let mut meshes = list("meshes")
            .iter()
            .map(|mesh| {
                let primitives = mesh["primitives"]
                    .as_array()
                    .ok_or("mesh without primitives")?
                    .iter()
                    .map(|primitive| {
                        if primitive["mode"].as_u64().is_some_and(|mode| mode != 4) {
                            return Err("only triangle lists are supported".to_owned());
                        }
                        let attributes = &primitive["attributes"];
                        let positions = document.vec3s(index(&attributes["POSITION"]).ok_or("primitive without POSITION")?)?;
                        let count = positions.len();
                        let normals = index(&attributes["NORMAL"]).map(|accessor| document.vec3s(accessor)).transpose()?;
                        let uvs = match index(&attributes["TEXCOORD_0"]) {
                            Some(accessor) => document.vec2s(accessor)?,
                            None => vec![Vec2::ZERO; count],
                        };
                        let coat_uvs = index(&attributes["TEXCOORD_1"]).map(|accessor| document.vec2s(accessor)).transpose()?;
                        let joints = match index(&attributes["JOINTS_0"]) {
                            Some(accessor) => document.accessor(accessor)?.0.chunks_exact(4).map(|v| std::array::from_fn(|i| v[i] as usize)).collect(),
                            None => Vec::new(),
                        };
                        let weights = match index(&attributes["WEIGHTS_0"]) {
                            Some(accessor) => document.accessor(accessor)?.0.chunks_exact(4).map(|v| std::array::from_fn(|i| v[i] as f32)).collect(),
                            None => Vec::new(),
                        };
                        let indices: Vec<u32> = match index(&primitive["indices"]) {
                            Some(accessor) => document.accessor(accessor)?.0.into_iter().map(|value| value as u32).collect(),
                            None => (0..count as u32).collect(),
                        };
                        if indices.iter().any(|&vertex| vertex as usize >= count) || normals.as_ref().is_some_and(|normals| normals.len() != count) || uvs.len() != count || coat_uvs.as_ref().is_some_and(|coat_uvs| coat_uvs.len() != count) {
                            return Err("primitive attributes disagree in length".to_owned());
                        }
                        let normals = normals.unwrap_or_else(|| smooth_normals(&positions, &indices));
                        let targets = primitive["targets"]
                            .as_array()
                            .unwrap_or(&empty)
                            .iter()
                            .map(|target| {
                                let positions = match index(&target["POSITION"]) {
                                    Some(accessor) => document.vec3s(accessor)?,
                                    None => vec![Vec3::ZERO; count],
                                };
                                let normals = match index(&target["NORMAL"]) {
                                    Some(accessor) => document.vec3s(accessor)?,
                                    None => vec![Vec3::ZERO; count],
                                };
                                Ok(Target { positions, normals })
                            })
                            .collect::<Result<Vec<_>, String>>()?;
                        Ok(Primitive { positions, normals, uvs, coat_uvs, joints, weights, indices, material: index(&primitive["material"]), targets })
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                let targets = primitives.iter().map(|primitive| primitive.targets.len()).max().unwrap_or(0);
                let mut weights: Vec<f32> = mesh["weights"].as_array().map(|weights| weights.iter().map(|weight| number(weight, 0.0)).collect()).unwrap_or_default();
                weights.resize(targets, 0.0);
                Ok(Mesh { primitives, weights })
            })
            .collect::<Result<Vec<_>, String>>()?;
        if exporter.is_some() {
            let mut drawn = HashSet::new();
            if let Some(mesh) = list("nodes").iter().filter_map(|node| index(&node["mesh"])).find(|&mesh| !drawn.insert(mesh) && meshes.get(mesh).is_some_and(|mesh| !mesh.weights.is_empty())) {
                return Err(format!("mesh {mesh} with blendshapes is drawn by more than one renderer, whose weights the overlay holds per mesh"));
            }
            // An exporter file holds each renderer's blendshape weights on its node, as Unity holds them per renderer.
            for node in list("nodes") {
                if let (Some(mesh), Some(weights)) = (index(&node["mesh"]).and_then(|mesh| meshes.get_mut(mesh)), node["weights"].as_array()) {
                    for (at, weight) in mesh.weights.iter_mut().zip(weights) {
                        *at = number(weight, 0.0);
                    }
                }
            }
        }

        let properties = &extensions["VRM"]["materialProperties"];
        let mut materials: Vec<Material> = list("materials")
            .iter()
            .enumerate()
            .map(|(at, material)| match (&exporter, version) {
                (Some(avatar), _) => avatar.materials.get(at).map_or_else(|| material_one(&document, material), |record| material_record(&document, material, record)),
                (None, Version::Zero) => material_zero(&document, material, &properties[at]),
                (None, Version::One) => material_one(&document, material),
            })
            .collect();
        let fallback = materials.len();
        materials.push(material_one(&document, &Value::Null));
        if meshes.iter().flat_map(|mesh| &mesh.primitives).filter_map(|primitive| primitive.material).chain(nodes.iter().flat_map(|node| node.slots.iter().copied())).any(|material| material >= fallback) {
            return Err("primitive material out of range".into());
        }
        for skin in &skins {
            if skin.inverse_bind.len() != skin.joints.len() || skin.joints.iter().any(|&joint| joint >= nodes.len()) {
                return Err("skin joints disagree with their nodes or bind matrices".into());
            }
        }
        for primitive in meshes.iter().flat_map(|mesh| &mesh.primitives) {
            let count = primitive.positions.len();
            if primitive.targets.iter().any(|target| target.positions.len() != count || target.normals.len() != count) || [primitive.joints.len(), primitive.weights.len()].iter().any(|&length| length != 0 && length != count) {
                return Err("primitive attributes disagree in length".into());
            }
        }
        for node in &nodes {
            let (Some(mesh), Some(skin)) = (node.mesh, node.skin) else { continue };
            let joints = skins.get(skin).ok_or("node skin out of range")?.joints.len();
            if meshes.get(mesh).ok_or("node mesh out of range")?.primitives.iter().any(|primitive| primitive.joints.iter().flatten().any(|&slot| slot >= joints)) {
                return Err("vertex joint outside its skin".into());
            }
        }
        if object && nodes.len() > OBJECT_NODES {
            return Err(format!("{} nodes, over {OBJECT_NODES}", nodes.len()));
        }
        if object && (0..nodes.len()).any(|start| std::iter::successors(Some(start), |&node| nodes[node].parent).nth(OBJECT_DEPTH).is_some()) {
            return Err(format!("a node more than {OBJECT_DEPTH} deep"));
        }
        for start in 0..nodes.len() {
            let mut node = start;
            for _ in 0..=nodes.len() {
                match nodes[node].parent {
                    Some(parent) => node = parent,
                    None => break,
                }
            }
            if nodes[node].parent.is_some() {
                return Err("the node hierarchy has a cycle".into());
            }
        }
        if nodes.iter().any(|node| node.mesh.is_some_and(|mesh| mesh >= meshes.len())) || humanoid.iter().any(|(_, node)| node >= nodes.len()) {
            return Err("a node or bone index is out of range".into());
        }
        if !nodes.iter().any(|node| node.mesh.is_some()) {
            return Err("the file has no mesh".into());
        }

        let mut used: Vec<usize> = materials.iter().flat_map(|material| [material.base_image, material.shade_image, material.outline.as_ref().and_then(|outline| outline.width_image)]).flatten().collect();
        used.sort_unstable();
        used.dedup();
        if object && used.len() > OBJECT_IMAGES {
            return Err(format!("{} textures, over {OBJECT_IMAGES}", used.len()));
        }
        // A main texture an exporter file's baked albedo replaces is never decoded, so it never holds memory beside the layers baked from it.
        enum Texels {
            Undecoded(usize),
            Made(Image),
        }
        let mut decoded: HashMap<usize, usize> = HashMap::new();
        let mut images = Vec::new();
        for image in used {
            decoded.insert(image, images.len());
            images.push(Texels::Undecoded(image));
        }
        for material in &mut materials {
            material.base_image = material.base_image.map(|image| decoded[&image]);
            material.shade_image = material.shade_image.map(|image| decoded[&image]);
            if let Some(outline) = &mut material.outline {
                outline.width_image = outline.width_image.map(|image| decoded[&image]);
            }
        }
        let mut expressions = HashMap::new();
        let mut own = Vec::new();
        match version {
            Version::One => {
                for kind in ["preset", "custom"] {
                    for (name, expression) in extensions["VRMC_vrm"]["expressions"][kind].as_object().into_iter().flatten() {
                        let binds = expression["morphTargetBinds"].as_array().unwrap_or(&empty).iter().filter_map(|bind| Some((nodes.get(index(&bind["node"])?)?.mesh?, index(&bind["index"])?, number(&bind["weight"], 0.0)))).collect();
                        if kind == "custom" && !PRESETS.contains(&name.to_lowercase().as_str()) {
                            own.push(name.clone());
                        }
                        expressions.entry(name.clone()).or_insert(Expression { binds, binary: expression["isBinary"].as_bool() == Some(true) });
                    }
                }
            }
            Version::Zero => {
                for group in extensions["VRM"]["blendShapeMaster"]["blendShapeGroups"].as_array().into_iter().flatten() {
                    let preset = group["presetName"].as_str().filter(|name| !name.is_empty() && *name != "unknown");
                    let Some(name) = preset.map(|name| expression_one(name).to_owned()).or_else(|| group["name"].as_str().map(str::to_owned)) else { continue };
                    let binds = group["binds"].as_array().unwrap_or(&empty).iter().filter_map(|bind| Some((index(&bind["mesh"])?, index(&bind["index"])?, number(&bind["weight"], 0.0) / 100.0))).collect();
                    if preset.is_none() && !PRESETS.contains(&name.to_lowercase().as_str()) && !expressions.contains_key(&name) {
                        own.push(name.clone());
                    }
                    expressions.entry(name).or_insert(Expression { binds, binary: group["isBinary"].as_bool() == Some(true) });
                }
            }
        }
        for expression in expressions.values_mut() {
            expression.binds.retain(|&(mesh, target, _)| meshes.get(mesh).is_some_and(|mesh| target < mesh.weights.len()));
        }
        own.retain(|name| !expressions[name].binds.is_empty());
        let mut look_at = look_at(version, extensions);
        look_at.moves &= if look_at.expression {
            ["lookLeft", "lookRight", "lookUp", "lookDown"].iter().any(|name| expressions.get(*name).is_some_and(|expression| !expression.binds.is_empty()))
        } else {
            humanoid.get("leftEye").is_some() || humanoid.get("rightEye").is_some()
        };
        let rig = Rig::parse(version, extensions, &nodes, &children);
        let constraints = constraint::parse(extensions.get(constraint::EXTENSION), nodes.len())?;
        let particles = match &exporter {
            Some(avatar) => {
                let locals: Vec<Mat4> = nodes.iter().map(|node| Mat4::from_scale_rotation_translation(node.scale, node.rotation, node.translation)).collect();
                let parents: Vec<Option<usize>> = nodes.iter().map(|node| node.parent).collect();
                let (extension, bindings) = particle_records::read(avatar, &locals, &parents, &|mesh| particle_mesh(&meshes, mesh), &|texture| document.texture_image(&Value::from(texture)));
                particles::parse(Some(&extension), nodes.len(), list("images").len(), |image| document.image(image)).map(|definition| particles::Definition { bindings, ..definition })
            }
            None => particles::parse(extensions.get(particles::EXTENSION), nodes.len(), list("images").len(), |image| document.image(image)),
        }
        .unwrap_or_else(|error| {
            tracing::warn!("particle systems: {error}; the avatar draws none");
            particles::Definition::default()
        });
        let program = match &extensions[PROGRAM] {
            Value::Null => None,
            program if object => {
                let (bytes, _) = document.view(index(&program["bufferView"]).ok_or("program without bufferView")?)?;
                Some(ObjectProgram { wasm: bytes.to_vec(), duration: number(&program["duration"], 0.0).max(0.0), device_feed: program["feed"] == "device" })
            }
            _ => None,
        };
        let spreads = object && extensions[SPREAD].is_object();
        let menu = match extensions.get(expressions::EXTENSION) {
            Some(value) => {
                let mut menu = Expressions::parse(value)?;
                menu.read_layers(|image| document.image(image))?;
                Some(menu)
            }
            None => None,
        };
        if let Some(menu) = &menu {
            menu.check(nodes.len(), &meshes)?;
        }
        if let Some(layer) = menu.as_ref().and_then(|menu| menu.looks.as_ref()?.outline.as_ref()) {
            let image = images.len();
            images.push(Texels::Made(layer.image.clone()));
            for (material, json) in materials.iter_mut().zip(list("materials")) {
                if json["extras"]["outline"].as_bool() == Some(true) {
                    material.outline = Some(Outline { width: OutlineWidth::World, factor: layer.width, width_image: Some(image), color: [1.0; 3], lighting_mix: 0.0, layered: true });
                }
            }
        }
        let controls = exporter.map(|avatar| menu_records::read(&avatar.menu, crate::board::ROW_PIXELS, &|texture| {
            document.texture_image(&Value::from(texture)).and_then(|image| document.image(image).map_err(|error| tracing::warn!("a menu icon: {error}")).ok())
        }));
        let mut worn = None;
        let looks = match &exported {
            Some(avatar) => {
                let built = material_records::at_rest(avatar);
                let (looks, layers) = material_records::read(&built, &|texture| document.texture_image(&Value::from(texture)).and_then(|image| document.image(image).map_err(|error| tracing::warn!("a material's texture: {error}")).ok()));
                if moved {
                    worn = Some((built, humanoid.iter().map(|(_, node)| node).collect::<Vec<usize>>()));
                }
                for (material, layers) in materials.iter_mut().zip(layers) {
                    let mut add = |image: Image| {
                        images.push(Texels::Made(image));
                        images.len() - 1
                    };
                    if let Some(base) = layers.base {
                        let base = add(base);
                        (material.base_image, material.shade_image) = (Some(base), Some(base));
                        material.base = [1.0, 1.0, 1.0, material.base[3]];
                    }
                    if let Some(outline) = layers.outline {
                        material.outline = Some(Outline { width: OutlineWidth::World, factor: outline.width, width_image: Some(add(outline.layer)), color: [1.0; 3], lighting_mix: 0.0, layered: true });
                    }
                    material.own = layers.look.map(|look| OwnLook { look, emission: layers.emission.map(&mut add), matcap_mask: layers.matcap_mask.map(&mut add) });
                }
                let mut kept: Vec<Option<usize>> = vec![None; images.len()];
                let mut drawn = Vec::new();
                for material in &mut materials {
                    let outline = material.outline.as_mut().and_then(|outline| outline.width_image.as_mut());
                    let (emission, matcap_mask) = material.own.as_mut().map_or((None, None), |own| (own.emission.as_mut(), own.matcap_mask.as_mut()));
                    for image in [material.base_image.as_mut(), material.shade_image.as_mut(), emission, matcap_mask, outline].into_iter().flatten() {
                        *image = *kept[*image].get_or_insert_with(|| {
                            drawn.push(std::mem::replace(&mut images[*image], Texels::Made(Image { width: 0, height: 0, rgba: Vec::new() })));
                            drawn.len() - 1
                        });
                    }
                }
                images = drawn;
                Some(looks)
            }
            None => None,
        };
        let images = images.into_iter().map(|texels| match texels {
            Texels::Undecoded(image) => document.image(image),
            Texels::Made(image) => Ok(image),
        }).collect::<Result<Vec<Image>, String>>()?;
        let arms = if object { Err("an object has no arms".to_owned()) } else { arms::parse(json, text, document.binary) };
        let mut model = Model { version, nodes, meshes, skins, materials, images, humanoid, expressions, own, look_at, rest_turns: Vec::new(), rest_hips: None, rest: Pose::default(), rig, constraints, particles, program, spreads, menu, controls, looks, exporter: exporter.is_some(), arms };
        model.settle_rest();
        let worn = match (worn, exported) {
            (Some((built, humanoid)), Some(avatar)) => Some(crate::evaluated::Unbuilt::new(avatar, built, humanoid)?),
            _ => None,
        };
        Ok((model, worn))
    }

    /// The looks its materials draw: an exporter file's own, else those the menu lays over the atlas.
    pub fn looks(&self) -> Option<&expressions::Looks> {
        self.looks.as_ref().or_else(|| self.menu.as_ref()?.looks.as_ref())
    }

    pub fn worlds(&self, pose: &Pose) -> Vec<Mat4> {
        let mut worlds = Vec::with_capacity(self.nodes.len());
        for (node, data) in self.nodes.iter().enumerate() {
            let local = self.local(pose, node);
            match data.parent {
                None => worlds.push(local),
                Some(parent) if parent < node => worlds.push(worlds[parent] * local),
                Some(_) => return self.worlds_in_any_order(pose),
            }
        }
        worlds
    }

    fn worlds_in_any_order(&self, pose: &Pose) -> Vec<Mat4> {
        let mut worlds: Vec<Option<Mat4>> = vec![None; self.nodes.len()];
        fn resolve(model: &Model, pose: &Pose, worlds: &mut [Option<Mat4>], node: usize) -> Mat4 {
            if let Some(world) = worlds[node] {
                return world;
            }
            let local = model.local(pose, node);
            let world = model.nodes[node].parent.map_or(local, |parent| resolve(model, pose, worlds, parent) * local);
            worlds[node] = Some(world);
            world
        }
        (0..self.nodes.len()).map(|node| resolve(self, pose, &mut worlds, node)).collect()
    }

    /// Node `node`'s world transform at `pose`, from its own chain of parents alone.
    fn world(&self, pose: &Pose, node: usize) -> Mat4 {
        std::iter::successors(Some(node), |&at| self.nodes[at].parent).fold(Mat4::IDENTITY, |below, at| self.local(pose, at) * below)
    }

    fn local(&self, pose: &Pose, node: usize) -> Mat4 {
        Mat4::from_scale_rotation_translation(pose.scales[node], pose.rotations[node], pose.translations[node])
    }

    pub fn nodes(&self) -> usize {
        self.nodes.len()
    }

    /// The vertices and triangles skinning would write out, every node that shares a mesh counted again.
    pub fn drawn_size(&self) -> (usize, usize) {
        self.nodes.iter().filter_map(|node| node.mesh).flat_map(|mesh| &self.meshes[mesh].primitives).fold((0, 0), |(vertices, triangles), primitive| (vertices + primitive.positions.len(), triangles + primitive.indices.len() / 3))
    }

    pub fn parent(&self, node: usize) -> Option<usize> {
        self.nodes[node].parent
    }

    pub fn name(&self, node: usize) -> Option<&str> {
        self.nodes[node].name.as_deref()
    }

    pub fn named(&self, name: &str) -> Option<usize> {
        self.nodes.iter().position(|node| node.name.as_deref() == Some(name))
    }

    /// Points the arm nearer `target` at it, both by `weight`: straightens the elbow, turns the spine toward a target the arm cannot reach within the shoulder's range, and swings the upper arm as far toward the target as that range allows.
    pub fn point_at(&self, pose: &mut Pose, target: Vec3, weight: f32, held: Option<Hand>) -> Option<Reach> {
        let spine: Vec<usize> = ["spine", "chest", "upperChest"].iter().filter_map(|bone| self.humanoid.get(bone)).collect();
        let worlds = self.worlds(pose);
        let at = |worlds: &[Mat4], node: usize| worlds[node].w_axis.truncate();
        let arm = |hand: Hand| {
            let bone = |part: &str| self.humanoid.get(&format!("{}{part}", hand.side()));
            Some((hand, [bone("UpperArm")?, bone("LowerArm")?, bone("Hand")?]))
        };
        let distance = |(hand, [upper, ..]): &(Hand, [usize; 3])| at(&worlds, *upper).distance(target) - if held == Some(*hand) { HAND_HELD } else { 0.0 };
        let (hand, [upper, lower, end]) = [Hand::Right, Hand::Left].into_iter().filter_map(arm).min_by(|a, b| distance(a).total_cmp(&distance(b)))?;
        let outward = hand.outward();
        let body = |worlds: &[Mat4]| spine.last().map_or(self.facing(), |&node| self.frame(worlds, node));
        let azimuth = |ahead: Vec3| {
            let azimuth = (outward * ahead.x).atan2(ahead.z);
            if azimuth < (ARM_ACROSS + ARM_OUT) / 2.0 - std::f32::consts::PI { azimuth + std::f32::consts::TAU } else { azimuth }
        };
        let wanted = azimuth(body(&worlds).inverse() * (target - at(&worlds, upper)));
        let torso = if spine.is_empty() { 0.0 } else { (wanted - wanted.clamp(ARM_ACROSS, ARM_OUT)).clamp(-TORSO, TORSO) };
        let part = Quat::from_axis_angle(body(&worlds) * Vec3::Y, outward * torso * weight / spine.len().max(1) as f32);
        for &node in &spine {
            let parent = self.nodes[node].parent.map_or(Quat::IDENTITY, |parent| rotation(&worlds[parent]));
            pose.rotations[node] = (parent.inverse() * part * parent * pose.rotations[node]).normalize();
        }
        pose.rotations[lower] = pose.rotations[lower].slerp(self.nodes[lower].rotation, weight);
        let worlds = self.worlds(pose);
        let (shoulder, body) = (at(&worlds, upper), body(&worlds));
        let (reach, ahead) = ((at(&worlds, end) - shoulder).try_normalize()?, (body.inverse() * (target - shoulder)).try_normalize()?);
        let azimuth = azimuth(ahead).clamp(ARM_ACROSS, ARM_OUT);
        let elevation = ahead.y.clamp(-1.0, 1.0).asin().clamp(ARM_DOWN, ARM_UP);
        let aimed = body * Vec3::new(outward * azimuth.sin() * elevation.cos(), elevation.sin(), azimuth.cos() * elevation.cos());
        let turn = Quat::IDENTITY.slerp(Quat::from_rotation_arc(reach, aimed), weight);
        let parent = self.nodes[upper].parent.map_or(Quat::IDENTITY, |parent| rotation(&worlds[parent]));
        pose.rotations[upper] = (parent.inverse() * turn * parent * pose.rotations[upper]).normalize();
        Some(Reach { hand, torso, short: aimed.angle_between(body * ahead) })
    }

    pub fn rest(&self) -> Pose {
        self.rest.clone()
    }

    pub fn standing(&self) -> Humanoid {
        let preset: Value = serde_json::from_str(STANDING).expect("standing.json");
        let rotations = preset["data"]
            .as_object()
            .expect("standing.json data")
            .iter()
            .filter_map(|(name, bone)| {
                let [x, y, z, w] = floats(&bone["rotation"], [0.0, 0.0, 0.0, 1.0]);
                let rotation = match self.version {
                    Version::Zero => Quat::from_xyzw(x, y, z, w),
                    Version::One => Quat::from_xyzw(-x, y, -z, w),
                };
                Some((Bone::named(&bone_one(name))?, rotation))
            })
            .collect();
        Humanoid { rotations, hips: None }
    }

    pub fn rest_hips(&self) -> Option<Vec3> {
        self.rest_hips
    }

    /// Takes what posing reads of the rest pose from the nodes as they stand.
    fn settle_rest(&mut self) {
        self.rest = Pose { rotations: self.nodes.iter().map(|node| node.rotation).collect(), translations: self.nodes.iter().map(|node| node.translation).collect(), scales: self.nodes.iter().map(|node| node.scale).collect(), weights: Weights::new(self.meshes.iter().map(|mesh| mesh.weights.as_slice())), constraint_weights: HashMap::new() };
        let worlds = self.worlds(&self.rest);
        self.rest_turns = worlds.iter().map(rotation).collect();
        self.rest_hips = self.humanoid.at(Bone::HIPS).map(|hips| worlds[hips].w_axis.truncate());
    }

    /// A figure file whose rest is the body the host draws standing still. An exporter file's is the one its evaluator
    /// lays out once it has stood `SETTLE` frames: every node it places but the humanoid's, each blendshape's weight,
    /// and the renderers it shows, which its nodes then hold in place of what the file holds.
    pub fn standing_drawn(bytes: &[u8]) -> Result<Model, String> {
        let (mut model, core) = Model::worn(bytes)?;
        let Some(core) = core else { return Ok(model) };
        let mut core = core.build()?;
        let standing = model.pose_spread(&model.standing(), 0.0);
        let mut pose = standing.clone();
        let mut hidden = HashSet::new();
        for _ in 0..crate::SETTLE {
            pose.clone_from(&standing);
            core.step(&model, &mut pose, Mat4::IDENTITY, &[], 0.0, 0.0, crate::DELTA, &mut hidden);
        }
        let posed: HashSet<usize> = core.posed().iter().copied().collect();
        for (at, node) in model.nodes.iter_mut().enumerate() {
            if !posed.contains(&at) {
                (node.translation, node.rotation, node.scale) = (pose.translations[at], pose.rotations[at], pose.scales[at]);
            }
            node.hidden = false;
            node.undrawn = hidden.contains(&at);
        }
        for (at, mesh) in model.meshes.iter_mut().enumerate() {
            mesh.weights = pose.weights[at].to_vec();
        }
        model.settle_rest();
        Ok(model)
    }

    pub fn pose(&self, humanoid: &Humanoid) -> Pose {
        self.pose_spread(humanoid, self.arms.as_ref().map_or(0.0, |spread| spread.angle))
    }

    /// The pose of `humanoid` with the upper arms turned out by `spread` radians instead of the figure's own.
    pub fn pose_spread(&self, humanoid: &Humanoid, spread: f32) -> Pose {
        let mut pose = self.rest();
        let parent_rotation = |node: usize| self.nodes[node].parent.map_or(Quat::IDENTITY, |parent| self.rest_turns[parent]);
        for (bone, normalized) in humanoid.rotations.iter() {
            let Some(node) = self.humanoid.at(bone) else { continue };
            let parent = parent_rotation(node);
            let normalized = match bone.name().strip_suffix("UpperArm") {
                Some(side) if spread != 0.0 => normalized * arms::turn(self.version, side, spread),
                _ => normalized,
            };
            pose.rotations[node] = (parent.inverse() * normalized * parent * self.nodes[node].rotation).normalize();
        }
        if let (Some(position), Some(hips)) = (humanoid.hips, self.humanoid.at(Bone::HIPS)) {
            let parent = self.nodes[hips].parent.map_or(Mat4::IDENTITY, |parent| self.world(&pose, parent));
            pose.translations[hips] = parent.inverse().transform_point3(position);
        }
        pose
    }

    /// The expressions the figure's file names beyond the VRM presets.
    pub fn own_expressions(&self) -> Vec<String> {
        self.own.clone()
    }

    pub fn express(&self, pose: &mut Pose, name: &str, weight: f32) {
        let Some(expression) = self.expressions.get(name) else { return };
        let weight = if expression.binary { if weight > 0.5 { 1.0 } else { 0.0 } } else { weight };
        for &(mesh, target, bind) in &expression.binds {
            pose.weights[mesh][target] += weight * bind;
        }
    }

    /// VRM 0 figures face -Z.
    pub fn facing(&self) -> Quat {
        match self.version {
            Version::Zero => Quat::from_rotation_y(std::f32::consts::PI),
            Version::One => Quat::IDENTITY,
        }
    }

    /// Where the eyes look from, and the head's frame (+Z ahead, +Y up, +X to the figure's left), in model space.
    pub fn face(&self, worlds: &[Mat4]) -> Option<(Vec3, Quat)> {
        let head = self.humanoid.get("head")?;
        Some((worlds[head].transform_point3(self.look_at.offset), self.frame(worlds, head)))
    }

    /// A bone's frame: +Z ahead, +Y up, +X to the figure's left, in model space.
    fn frame(&self, worlds: &[Mat4], node: usize) -> Quat {
        rotation(&worlds[node]) * self.rest_turns[node].inverse() * self.facing()
    }

    /// The gaze angles, radians, at which the eyes stop following: sideways, up and down.
    pub fn eye_reach(&self) -> [f32; 3] {
        let look = &self.look_at;
        if !look.moves {
            return [0.0; 3];
        }
        let sideways = if look.expression { look.outer.input } else { look.inner.input.min(look.outer.input) };
        [sideways, look.up.input, look.down.input].map(f32::to_radians)
    }

    /// Turns the head by `turn` (a model-space rotation), shared between the neck and the head.
    pub fn turn_head(&self, pose: &mut Pose, worlds: &[Mat4], turn: Quat) {
        let bones: Vec<usize> = ["neck", "head"].iter().filter_map(|bone| self.humanoid.get(bone)).collect();
        let part = Quat::IDENTITY.slerp(turn, 1.0 / bones.len().max(1) as f32);
        for node in bones {
            let parent = self.nodes[node].parent.map_or(Quat::IDENTITY, |parent| rotation(&worlds[parent]));
            pose.rotations[node] = (parent.inverse() * part * parent * pose.rotations[node]).normalize();
        }
    }

    /// Turns the eyes `yaw` degrees toward the figure's left and `pitch` degrees up through the look-at range maps, the up map for an upward gaze as the maps are named (three-vrm's bone applier swaps them).
    pub fn turn_eyes(&self, pose: &mut Pose, yaw: f32, pitch: f32) {
        let look = &self.look_at;
        if look.expression {
            self.express(pose, "lookLeft", look.outer.map(yaw));
            self.express(pose, "lookRight", look.outer.map(-yaw));
            self.express(pose, "lookUp", look.up.map(pitch));
            self.express(pose, "lookDown", look.down.map(-pitch));
            return;
        }
        let vertical = if pitch >= 0.0 { -look.up.map(pitch) } else { look.down.map(-pitch) };
        for (bone, leftward, rightward) in [("leftEye", look.outer, look.inner), ("rightEye", look.inner, look.outer)] {
            let Some(node) = self.humanoid.get(bone) else { continue };
            let horizontal = if yaw >= 0.0 { leftward.map(yaw) } else { -rightward.map(-yaw) };
            let turn = Quat::from_rotation_y(horizontal.to_radians()) * Quat::from_rotation_x(vertical.to_radians());
            let normalized = self.facing() * turn * self.facing().inverse();
            let parent = self.nodes[node].parent.map_or(Quat::IDENTITY, |parent| self.rest_turns[parent]);
            pose.rotations[node] = (parent.inverse() * normalized * parent * self.nodes[node].rotation).normalize();
        }
    }

    pub fn feet(&self, worlds: &[Mat4]) -> Option<[Vec3; 2]> {
        Some([self.humanoid.get("leftFoot")?, self.humanoid.get("rightFoot")?].map(|node| worlds[node].w_axis.truncate()))
    }

    /// A node the list leaves out keeps its own turn under the placed ones, so placing hips and head leaves the torso between as posed.
    pub fn set_bone_worlds(&self, pose: &mut Pose, placed: &[(&str, Mat4)]) {
        let mut placed: Vec<(usize, Mat4)> = placed.iter().filter_map(|(bone, world)| Some((self.humanoid.get(bone)?, *world))).collect();
        placed.sort_by_key(|&(node, _)| std::iter::successors(self.nodes[node].parent, |&parent| self.nodes[parent].parent).count());
        for (node, world) in placed {
            let parent = self.nodes[node].parent.map_or(Mat4::IDENTITY, |parent| self.worlds(pose)[parent]);
            let (_, rotation, translation) = (parent.inverse() * world).to_scale_rotation_translation();
            (pose.rotations[node], pose.translations[node]) = (rotation.normalize(), translation);
        }
    }

    /// Where each named humanoid bone of the file stands at `worlds`, in its name's order.
    pub fn humanoid_points(&self, worlds: &[Mat4], names: &[&'static str]) -> Vec<(&'static str, Vec3)> {
        names.iter().filter_map(|&name| Some((name, worlds[self.humanoid.get(name)?].w_axis.truncate()))).collect()
    }

    fn hidden_in_file(&self, node: usize) -> bool {
        std::iter::successors(Some(node), |&node| self.nodes[node].parent).any(|node| self.nodes[node].hidden)
    }

    /// An exporter file's renderers it holds inactive or disabled.
    pub fn hidden_at_rest(&self) -> HashSet<usize> {
        if !self.exporter {
            return HashSet::new();
        }
        self.nodes.iter().enumerate().filter(|&(at, node)| node.mesh.is_some() && (node.undrawn || self.hidden_in_file(at))).map(|(at, _)| at).collect()
    }

    /// The switched renderers hidden before anything moves the menu: those its defaults hide, and those the file holds hidden.
    pub fn hidden_by_default(&self, pose: &mut Pose) -> HashSet<usize> {
        let mut hidden = self.hidden_at_rest();
        if let Some(menu) = &self.menu {
            hidden.extend(menu.apply(&menu.targets.iter().map(|target| target.default).collect::<Vec<_>>(), pose));
        }
        hidden
    }

    pub fn skinned(&self) -> Result<Skinned, String> {
        let palette_index = |index: usize| u16::try_from(index).map_err(|_| "the model has 65536 or more joints".to_owned());
        let mut vertices = Vec::new();
        let mut coat_uvs = Vec::new();
        let mut indices = Vec::new();
        let mut draws = Vec::new();
        let mut joints = Vec::new();
        let mut morphs = Vec::new();
        let switched: std::collections::HashSet<usize> = if self.exporter { self.nodes.iter().enumerate().filter(|(_, node)| node.mesh.is_some()).map(|(at, _)| at).collect() } else { self.menu.iter().flat_map(Expressions::switched).collect() };
        let mut spans = HashMap::new();
        let mut skin_slots: HashMap<usize, Vec<u16>> = HashMap::new();
        // Skins that list the same bone with the same bind share its palette entry, since they skin by the same matrix.
        let mut slots: HashMap<(usize, [u32; 16]), u16> = HashMap::new();
        let mut slot = |joints: &mut Vec<(usize, Mat4)>, node: usize, inverse: Mat4| -> Result<u16, String> {
            let key = (node, inverse.to_cols_array().map(f32::to_bits));
            if let Some(&slot) = slots.get(&key) {
                return Ok(slot);
            }
            let slot = palette_index(joints.len())?;
            joints.push((node, inverse));
            slots.insert(key, slot);
            Ok(slot)
        };
        for (node, entry) in self.nodes.iter().enumerate() {
            let Some(mesh_index) = entry.mesh else { continue };
            if !switched.contains(&node) && (entry.undrawn || self.hidden_in_file(node)) {
                continue;
            }
            let mesh = &self.meshes[mesh_index];
            let start = vertices.len();
            let own = slot(&mut joints, node, Mat4::IDENTITY)?;
            if let Some(skin) = entry.skin.filter(|skin| !skin_slots.contains_key(skin)) {
                let listed = self.skins[skin].joints.iter().zip(&self.skins[skin].inverse_bind).map(|(&node, &inverse)| slot(&mut joints, node, inverse)).collect::<Result<_, _>>()?;
                skin_slots.insert(skin, listed);
            }
            let skin = entry.skin.map(|skin| &skin_slots[&skin]);
            for (slot, primitive) in mesh.primitives.iter().enumerate() {
                let base = vertices.len() as u32;
                for vertex in 0..primitive.positions.len() {
                    let (slots, weights) = match (skin, primitive.joints.get(vertex), primitive.weights.get(vertex)) {
                        (Some(skin), Some(slots), Some(weights)) if weights.iter().any(|&weight| weight > 0.0) => (slots.map(|slot| skin[slot as usize]), *weights),
                        _ => ([own; 4], [1.0, 0.0, 0.0, 0.0]),
                    };
                    vertices.push(Vertex { position: primitive.positions[vertex].into(), normal: primitive.normals[vertex].into(), uv: primitive.uvs[vertex].into(), joints: slots, weights, surface: 0 });
                    coat_uvs.push(primitive.coat_uvs.as_ref().map_or([0.0; 2], |uvs| uvs[vertex].into()));
                }
                for (target, data) in primitive.targets.iter().enumerate() {
                    let deltas: Vec<Delta> = (0..primitive.positions.len()).filter(|&vertex| data.positions[vertex] != Vec3::ZERO || data.normals[vertex] != Vec3::ZERO).map(|vertex| Delta { slot: base + vertex as u32, position: data.positions[vertex], normal: data.normals[vertex] }).collect();
                    if !deltas.is_empty() {
                        morphs.push(Morph { mesh: mesh_index, target, deltas, unseen_step: 0.0 });
                    }
                }
                draws.push(Draw { first: indices.len() as u32, count: primitive.indices.len() as u32, material: entry.slots.get(slot).copied().or(primitive.material).unwrap_or(self.materials.len() - 1), switched: switched.contains(&node).then_some(node), features: Features::default() });
                indices.extend(primitive.indices.iter().map(|&vertex| vertex + base));
            }
            spans.insert(node, start..vertices.len());
        }
        // Blended draws keep node order; the rest are order-independent, so each material's index ranges are laid end to end and draw in one call.
        let key = |at: usize, draw: &Draw| {
            let material = &self.materials[draw.material];
            (material.queue, if material.alpha == Alpha::Blend { (usize::MAX, at) } else { (draw.material, draw.switched.map_or(0, |node| node + 1)) })
        };
        let mut order: Vec<(usize, Draw)> = draws.into_iter().enumerate().collect();
        order.sort_by_key(|(at, draw)| key(*at, draw));
        let mut grouped = Vec::with_capacity(indices.len());
        let mut draws: Vec<Draw> = order
            .into_iter()
            .map(|(_, draw)| {
                let first = grouped.len() as u32;
                grouped.extend_from_slice(&indices[draw.first as usize..(draw.first + draw.count) as usize]);
                Draw { first, ..draw }
            })
            .collect();
        let indices = grouped;
        draws.dedup_by(|next, run| {
            let joins = next.material == run.material && next.switched == run.switched && run.first + run.count == next.first;
            if joins {
                run.count += next.count;
            }
            joins
        });
        let looks = self.looks();
        let moves: Vec<(std::ops::Range<usize>, &[[f32; 4]])> = self.menu.iter().flat_map(|menu| &menu.targets).filter_map(|target| match &target.effect {
            expressions::Effect::Material { node, choices } => spans.get(node).map(|span: &std::ops::Range<usize>| (span.clone(), &choices[..])),
            _ => None,
        }).collect();
        if let Some((index, looks)) = looks.and_then(|looks| Some((looks.index.as_ref()?, looks))) {
            let by_value: Vec<Features> = std::iter::once(Features::default()).chain(looks.materials.iter().map(Features::of)).collect();
            let every = by_value.iter().fold(Features::default(), |all, &features| all | features);
            let size = Vec2::new(index.width as f32, index.height as f32);
            let texel = |uv: Vec2| (uv * size).clamp(Vec2::ZERO, size - 1.0).as_uvec2();
            for draw in &mut draws {
                for triangle in indices[draw.first as usize..(draw.first + draw.count) as usize].chunks_exact(3) {
                    let chosen = moves.iter().filter(|(span, _)| span.contains(&(triangle[0] as usize))).flat_map(|(_, choices)| choices.iter());
                    for &[sx, sy, ox, oy] in std::iter::once(&[1.0, 1.0, 0.0, 0.0]).chain(chosen) {
                        let uvs = triangle.iter().map(|&vertex| Vec2::from(vertices[vertex as usize].uv) * Vec2::new(sx, sy) + Vec2::new(ox, oy));
                        let (low, high) = uvs.fold((Vec2::INFINITY, Vec2::NEG_INFINITY), |(low, high), uv| (low.min(uv), high.max(uv)));
                        // A pixel its edge only grazes is shaded at its centre, past the triangle: its UVs run on
                        // about one triangle further, so the looks found there are counted too.
                        let reach = high - low + 1.0 / size;
                        let (from, to) = (texel(low - reach), texel(high + reach));
                        for y in from.y..=to.y {
                            for x in from.x..=to.x {
                                let value = index.rgba[((y * index.width + x) * 4) as usize] as usize;
                                draw.features = draw.features | by_value.get(value).copied().unwrap_or_default();
                            }
                        }
                    }
                    if draw.features == every {
                        break;
                    }
                }
            }
        }
        if let Some(looks) = &self.looks {
            for draw in &mut draws {
                if let Some(own) = self.materials[draw.material].own {
                    draw.features = Features::of(&looks.materials[own.look]);
                }
            }
        }
        if !draws.iter().any(|draw| draw.features.coat) {
            coat_uvs.clear();
        }
        let mut touched: Vec<u32> = morphs.iter().flat_map(|morph| morph.deltas.iter().map(|delta| delta.slot)).collect();
        touched.sort_unstable();
        touched.dedup();
        let mut shares = vec![0u32; touched.len()];
        for morph in &mut morphs {
            for delta in &mut morph.deltas {
                delta.slot = touched.binary_search(&delta.slot).unwrap() as u32;
                shares[delta.slot as usize] += 1;
            }
        }
        for morph in &mut morphs {
            let reach = morph.deltas.iter().fold(0.0f32, |reach, delta| reach.max(shares[delta.slot as usize] as f32 * (delta.position.length() / UNSEEN_MOVE).max(delta.normal.length() / UNSEEN_TURN)));
            morph.unseen_step = 1.0 / reach;
        }
        let uvs = vertices.iter().map(|vertex| vertex.uv).collect();
        let mut skinned = Skinned { vertices, coat_uvs, indices, draws, joints, applied: vec![0.0; morphs.len()], stamps: vec![0; touched.len()], morphs, touched, stamp: 0, spans, uvs, moved: HashMap::new(), retextured: Vec::new(), regions: HashMap::new(), surfaces: vec![Surface::default()] };
        if let Some(menu) = &self.menu {
            let hues = menu.targets.iter().filter_map(|target| match &target.effect { expressions::Effect::Hue(regions) => Some(regions), _ => None }).flatten().map(|region| (region.node, region.rect));
            let colors = menu.targets.iter().filter_map(|target| match &target.effect { expressions::Effect::Color(regions) => Some(regions), _ => None }).flatten().map(|region| (region.node, region.rect));
            let tones = menu.targets.iter().filter_map(|target| match &target.effect { expressions::Effect::Tone(regions) => Some(regions), _ => None }).flatten().map(|region| (region.node, region.rect));
            let looks = menu.targets.iter().filter_map(|target| match &target.effect { expressions::Effect::Look(regions) => Some(regions), _ => None }).flatten().map(|region| (region.node, region.rect));
            for (node, rect) in hues.chain(colors).chain(tones).chain(looks) {
                let key = (node, rect.map(f32::to_bits));
                if skinned.regions.contains_key(&key) { continue; }
                let surface = skinned.surfaces.len();
                skinned.regions.insert(key, surface);
                skinned.surfaces.push(Surface::default());
                let [left, top, right, bottom] = rect;
                for at in skinned.spans.get(&node).into_iter().cloned().flatten() {
                    let [u, v] = skinned.uvs[at];
                    if u >= left && u <= right && v >= top && v <= bottom { skinned.vertices[at].surface = surface as u32; }
                }
            }
            skinned.surface_values(menu, &menu.targets.iter().map(|target| target.default).collect::<Vec<_>>());
        }
        skinned.morph(&self.rest().weights);
        Ok(skinned)
    }
}

impl Skinned {
    pub fn surface_values(&mut self, menu: &expressions::Expressions, values: &[f32]) {
        set_surfaces(&self.regions, &mut self.surfaces, menu, values);
    }

    /// Along each radial's bar, what its parameter makes of the part it recolours most: the mean colour of that part's
    /// texels under the avatar's own clips at each of `samples` evenly spaced values, as the shader draws them unlit.
    pub fn swatches(&self, model: &Model, menu: &expressions::Expressions, controller: &expressions::Controller, samples: usize) -> HashMap<String, Vec<[u8; 4]>> {
        fn radials(controls: &[expressions::Control], out: &mut Vec<String>) {
            for control in controls {
                if control.kind == expressions::Kind::Radial {
                    out.extend(control.axes.first().cloned());
                }
                radials(&control.controls, out);
            }
        }
        let mut parameters = Vec::new();
        radials(&menu.menu, &mut parameters);
        parameters.sort();
        parameters.dedup();
        let mut out = HashMap::new();
        for parameter in parameters {
            let values: Vec<Vec<f32>> = (0..samples).map(|sample| {
                let mut trial = controller.clone();
                trial.set(&parameter, (sample as f32 + 0.5) / samples as f32);
                trial.step(menu, 0.0)
            }).collect();
            let nodes = menu.targets.iter().enumerate().filter(|&(target, _)| values.iter().any(|at| at[target] != values[0][target])).flat_map(|(_, target)| match &target.effect {
                expressions::Effect::Material { node, .. } => vec![*node],
                expressions::Effect::Hue(regions) => regions.iter().map(|region| region.node).collect(),
                expressions::Effect::Color(regions) => regions.iter().map(|region| region.node).collect(),
                expressions::Effect::Tone(regions) => regions.iter().map(|region| region.node).collect(),
                _ => Vec::new(),
            });
            let Some(node) = nodes.max_by_key(|node| self.spans.get(node).map_or(0, |span| span.len())) else { continue };
            let Some(span) = self.spans.get(&node).cloned().filter(|span| !span.is_empty()) else { continue };
            let mut material_of = HashMap::new();
            for draw in &self.draws {
                for &vertex in &self.indices[draw.first as usize..(draw.first + draw.count) as usize] {
                    if span.contains(&(vertex as usize)) {
                        material_of.insert(vertex as usize, draw.material);
                    }
                }
            }
            let mut drawn: Vec<usize> = material_of.keys().copied().collect();
            drawn.sort_unstable();
            let drawn: Vec<usize> = drawn.iter().copied().step_by((drawn.len() / 512).max(1)).collect();
            let strip = values.iter().map(|at| {
                let [sx, sy, ox, oy] = menu.materials(at).find(|&(moved, _)| moved == node).map_or([1.0, 1.0, 0.0, 0.0], |(_, choice)| choice);
                let mut surfaces = self.surfaces.clone();
                set_surfaces(&self.regions, &mut surfaces, menu, at);
                let mut sum = [0.0f32; 3];
                let mut weight = 0.0;
                for &vertex in &drawn {
                    let material = &model.materials[material_of[&vertex]];
                    let [u, v] = self.uvs[vertex];
                    let uv = [u * sx + ox, v * sy + oy];
                    let surface = &surfaces[self.vertices[vertex].surface as usize];
                    let sampled = material.base_image.map_or([1.0; 4], |image| texel(&model.images[image], uv));
                    let raw = menu.untinted.as_ref().and_then(|untinted| untinted.at(uv).map(|at| texel(&untinted.image, at))).unwrap_or([1.0; 4]);
                    let mask = menu.hue_mask.as_ref().map_or(1.0, |mask| texel(mask, uv)[0]);
                    let base: [f32; 3] = std::array::from_fn(|c| {
                        let tinted = sampled[c] * material.base[c];
                        tinted + (raw[c] * surface.color[c] * material.base[c] - tinted) * surface.color[3]
                    });
                    let shifted = hue(base, surface.hue);
                    let alpha = sampled[3] * material.base[3];
                    for c in 0..3 {
                        sum[c] += (base[c] + (shifted[c] - base[c]) * mask) * alpha;
                    }
                    weight += alpha;
                }
                let [r, g, b] = sum.map(|channel| ((channel / weight.max(1e-6)).clamp(0.0, 1.0) * 255.0).round() as u8);
                [r, g, b, 255]
            }).collect::<Vec<_>>();
            if strip.iter().any(|&colour| colour != strip[0]) {
                out.insert(parameter, strip);
            }
        }
        out
    }
}

fn texel(image: &Image, [u, v]: [f32; 2]) -> [f32; 4] {
    let x = ((u.rem_euclid(1.0) * image.width as f32) as u32).min(image.width - 1);
    let y = ((v.rem_euclid(1.0) * image.height as f32) as u32).min(image.height - 1);
    let at = ((y * image.width + x) * 4) as usize;
    std::array::from_fn(|channel| image.rgba[at + channel] as f32 / 255.0)
}

/// The shader's `hue`, on one colour.
fn hue(color: [f32; 3], [shift, space, select, on]: [f32; 4]) -> [f32; 3] {
    if on == 0.0 {
        return color;
    }
    let [r, g, b] = color;
    if space > 1.5 {
        let axis = 0.57735026919;
        let (sine, cosine) = shift.sin_cos();
        let cross = [axis * (b - g), axis * (r - b), axis * (g - r)];
        let along = axis * (r + g + b) * axis * (1.0 - cosine);
        return std::array::from_fn(|c| color[c] * cosine + cross[c] * sine + along);
    }
    if space > 0.5 {
        let (high, low) = (r.max(g).max(b), r.min(g).min(b));
        let delta = high - low;
        if delta < 1e-7 {
            return color;
        }
        let mut angle = (g - b) / delta;
        if high == g {
            angle = (b - r) / delta + 2.0;
        } else if high == b {
            angle = (r - g) / delta + 4.0;
        }
        let angle = (angle / 6.0 * select + shift).rem_euclid(1.0);
        return [0.0, 2.0 / 3.0, 1.0 / 3.0].map(|offset: f32| low + (((angle + offset).rem_euclid(1.0) * 6.0 - 3.0).abs() - 1.0).clamp(0.0, 1.0) * delta);
    }
    let lms = [[0.4122214708, 0.5363325363, 0.0514459929], [0.2119034982, 0.6806995451, 0.1073969566], [0.0883024619, 0.2817188376, 0.6299787005]]
        .map(|row: [f32; 3]| (row[0] * r + row[1] * g + row[2] * b).max(0.0).cbrt());
    let dot = |row: [f32; 3]| row[0] * lms[0] + row[1] * lms[1] + row[2] * lms[2];
    let light = dot([0.2104542553, 0.7936177850, -0.0040720468]);
    let mut ab = [dot([1.9779984951, -2.4285922050, 0.4505937099]), dot([0.0259040371, 0.7827717662, -0.8086757660])];
    if select < 0.5 {
        ab = [ab[0].hypot(ab[1]), 0.0];
    }
    let (sine, cosine) = (shift * std::f32::consts::TAU).sin_cos();
    let [a, b] = [cosine * ab[0] - sine * ab[1], sine * ab[0] + cosine * ab[1]];
    let cubes = [light + 0.3963377774 * a + 0.2158037573 * b, light - 0.1055613458 * a - 0.0638541728 * b, light - 0.0894841775 * a - 1.2914855480 * b].map(|root| root * root * root);
    [[4.0767416621, -3.3077115913, 0.2309699292], [-1.2684380046, 2.6097574011, -0.3413193965], [-0.0041960863, -0.7034186147, 1.7076147010]]
        .map(|row: [f32; 3]| (row[0] * cubes[0] + row[1] * cubes[1] + row[2] * cubes[2]).max(0.0))
}

fn set_surfaces(surface_of: &HashMap<(usize, [u32; 4]), usize>, surfaces: &mut [Surface], menu: &expressions::Expressions, values: &[f32]) {
    for (target, &value) in menu.targets.iter().zip(values) {
        match &target.effect {
            expressions::Effect::Hue(regions) => for region in regions {
                let at = surface_of[&(region.node, region.rect.map(f32::to_bits))];
                surfaces[at].hue = [value, region.space, region.shift, 1.0];
            },
            expressions::Effect::Tone(regions) => for region in regions {
                let at = surface_of[&(region.node, region.rect.map(f32::to_bits))];
                surfaces[at].tone[region.channel] = value;
            },
            expressions::Effect::Color(regions) => for region in regions {
                let at = surface_of[&(region.node, region.rect.map(f32::to_bits))];
                let color = &mut surfaces[at].color;
                if color[3] == 0.0 { *color = [region.color[0], region.color[1], region.color[2], 1.0]; }
                color[region.channel] = value;
            },
            // A renderer's materials each keep their own saved value until a clip moves it off the one the target rests at.
            expressions::Effect::Look(regions) => for region in regions {
                let surface = &mut surfaces[surface_of[&(region.node, region.rect.map(f32::to_bits))]];
                let row = region.field as usize;
                surface.look[row][region.slot] = if region.field == expressions::Field::Decal { value.clamp(0.0, 1.0) } else { value };
                let bit = row * 4 + region.slot;
                if value == target.default { surface.animated[bit / 32] &= !(1 << (bit % 32)); } else { surface.animated[bit / 32] |= 1 << (bit % 32); }
            },
            _ => {}
        }
    }
}

impl Skinned {
    pub fn retexture(&mut self, node: usize, moved: [f32; 4]) {
        let Some(span) = self.spans.get(&node).cloned() else { return };
        if self.moved.get(&node).map_or(moved == [1.0, 1.0, 0.0, 0.0], |&last| last == moved) {
            return;
        }
        self.moved.insert(node, moved);
        let [sx, sy, ox, oy] = moved;
        for vertex in span.clone() {
            let [u, v] = self.uvs[vertex];
            self.vertices[vertex].uv = [u * sx + ox, v * sy + oy];
        }
        self.retextured.extend(span.map(|vertex| vertex as u32));
    }

    pub fn palette(&self, worlds: &[Mat4], placement: Mat4) -> Vec<Mat4> {
        let mut palette = vec![Mat4::IDENTITY; self.joints.len()];
        self.write_palette(worlds, placement, &mut palette);
        palette
    }

    /// Writes each joint's skinning matrix into `palette`, one per joint.
    pub fn write_palette(&self, worlds: &[Mat4], placement: Mat4, palette: &mut [Mat4]) {
        assert_eq!(palette.len(), self.joints.len(), "the palette has one matrix per joint");
        for (out, &(node, inverse)) in palette.iter_mut().zip(&self.joints) {
            *out = placement * worlds[node] * inverse;
        }
    }

    /// The bounds of `positions`, skinned across the cores: the frame loop bounds every vertex of the posed figure.
    pub fn bounds(&self, palette: &[Mat4], hidden: &HashSet<usize>) -> (Vec3, Vec3) {
        let mut visible = vec![true; self.vertices.len()];
        for span in hidden.iter().filter_map(|node| self.spans.get(node)) {
            visible[span.clone()].fill(false);
        }
        let empty = (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY));
        let chunk = self.vertices.len().div_ceil(std::thread::available_parallelism().map_or(1, |cores| cores.get())).max(4096);
        std::thread::scope(|scope| {
            let parts: Vec<_> = self.vertices.chunks(chunk).zip(visible.chunks(chunk)).map(|(vertices, visible)| scope.spawn(move || vertices.iter().zip(visible).filter(|(_, visible)| **visible).fold(empty, |(low, high), (vertex, _)| {
                let point = skin(vertex, palette);
                (low.min(point), high.max(point))
            }))).collect();
            parts.into_iter().map(|part| part.join().expect("a bounding thread panicked")).fold(empty, |(low, high), (part_low, part_high)| (low.min(part_low), high.max(part_high)))
        })
    }

    pub fn positions(&self, palette: &[Mat4], hidden: &HashSet<usize>) -> Vec<Vec3> {
        let mut visible = vec![true; self.vertices.len()];
        for span in hidden.iter().filter_map(|node| self.spans.get(node)) {
            visible[span.clone()].fill(false);
        }
        self.vertices
            .iter()
            .zip(visible)
            .filter(|(_, visible)| *visible)
            .map(|(vertex, _)| skin(vertex, palette))
            .collect()
    }

    pub fn skin(&self, palette: &[Mat4], vertex: usize) -> Vec3 {
        skin(&self.vertices[vertex], palette)
    }

    /// Morphs the vertices to `weights`; the vertices that changed since the last call, a material swap's included.
    pub fn morph(&mut self, weights: &Weights) -> Vec<u32> {
        self.stamp += 1;
        let mut updated = Vec::new();
        for (morph, applied) in self.morphs.iter().zip(&mut self.applied) {
            let now = weights[morph.mesh][morph.target];
            let step = now - *applied;
            // Adding only the step costs a frame what its visibly moved targets touch; its rounding over an hour stays
            // far below a millimetre. A weight back at zero is always drawn, so a face at rest returns to rest.
            if step == 0.0 || (now != 0.0 && step.abs() < morph.unseen_step) {
                continue;
            }
            *applied = now;
            for delta in &morph.deltas {
                let slot = delta.slot as usize;
                let vertex = self.touched[slot];
                let target = &mut self.vertices[vertex as usize];
                target.position = (Vec3::from(target.position) + delta.position * step).into();
                target.normal = (Vec3::from(target.normal) + delta.normal * step).into();
                if self.stamps[slot] != self.stamp {
                    self.stamps[slot] = self.stamp;
                    updated.push(vertex);
                }
            }
        }
        updated.append(&mut self.retextured);
        updated
    }

    pub fn joints(&self) -> usize {
        self.joints.len()
    }

    pub fn joint_node(&self, joint: u16) -> usize {
        self.joints[joint as usize].0
    }
}

fn skin(vertex: &Vertex, palette: &[Mat4]) -> Vec3 {
    let position = Vec3::from(vertex.position);
    vertex.joints.iter().zip(vertex.weights).filter(|(_, weight)| *weight > 0.0).fold(Vec3::ZERO, |sum, (&joint, weight)| sum + palette[joint as usize].transform_point3(position) * weight)
}

pub struct Fit {
    pub scale: f32,
    pub ankle: f32,
}

impl Fit {
    pub fn new(model: &Model, skinned: &Skinned, height: f32) -> Fit {
        let mut pose = model.rest();
        let hidden = model.hidden_by_default(&mut pose);
        let worlds = model.worlds(&pose);
        let points = skinned.positions(&skinned.palette(&worlds, Mat4::IDENTITY), &hidden);
        let (_, high) = bounds(&points);
        let feet = model.feet(&worlds).map_or(0.0, |feet| feet[0].y.min(feet[1].y));
        // The model's origin is where it stands, as VRChat and VRM both put it; what hangs below, such as a heel or hoof, sinks into the floor.
        Fit { scale: if high.y > 0.0 { height / high.y } else { 1.0 }, ankle: feet }
    }

    pub fn placement(&self, model: &Model, worlds: &[Mat4], floor: f32) -> Mat4 {
        let oriented = Mat4::from_quat(model.facing()) * Mat4::from_scale(Vec3::splat(self.scale));
        let shift = match model.feet(worlds) {
            Some(feet) => {
                let [left, right] = feet.map(|foot| oriented.transform_point3(foot));
                Vec3::new(-(left.x + right.x) / 2.0, floor + self.ankle * self.scale - left.y.min(right.y), -(left.z + right.z) / 2.0)
            }
            None => Vec3::new(0.0, floor, 0.0),
        };
        Mat4::from_translation(shift) * oriented
    }
}

pub fn bounds(points: &[Vec3]) -> (Vec3, Vec3) {
    points.iter().fold((Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)), |(low, high), &point| (low.min(point), high.max(point)))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[derive(Clone)]
    pub struct Builder {
        json: Value,
        binary: Vec<u8>,
    }

    impl Builder {
        pub fn new(extensions: Value) -> Builder {
            Builder { json: serde_json::json!({ "asset": { "version": "2.0" }, "extensions": extensions, "buffers": [{}], "bufferViews": [], "accessors": [] }), binary: Vec::new() }
        }

        pub fn view(&mut self, bytes: &[u8]) -> usize {
            while self.binary.len() % 4 != 0 {
                self.binary.push(0);
            }
            let views = self.json["bufferViews"].as_array_mut().unwrap();
            views.push(serde_json::json!({ "buffer": 0, "byteOffset": self.binary.len(), "byteLength": bytes.len() }));
            self.binary.extend_from_slice(bytes);
            views.len() - 1
        }

        pub fn accessor(&mut self, kind: &str, values: &[f32]) -> usize {
            let bytes: Vec<u8> = values.iter().flat_map(|value| value.to_le_bytes()).collect();
            let components = match kind { "SCALAR" => 1, "VEC2" => 2, "VEC3" => 3, "VEC4" => 4, _ => 16 };
            let view = self.view(&bytes);
            self.push_accessor(serde_json::json!({ "bufferView": view, "componentType": 5126, "count": values.len() / components, "type": kind }))
        }

        pub fn indices(&mut self, values: &[u16]) -> usize {
            let bytes: Vec<u8> = values.iter().flat_map(|value| value.to_le_bytes()).collect();
            let view = self.view(&bytes);
            self.push_accessor(serde_json::json!({ "bufferView": view, "componentType": 5123, "count": values.len(), "type": "SCALAR" }))
        }

        pub fn push_accessor(&mut self, accessor: Value) -> usize {
            let accessors = self.json["accessors"].as_array_mut().unwrap();
            accessors.push(accessor);
            accessors.len() - 1
        }

        pub fn set(&mut self, key: &str, value: Value) {
            self.json[key] = value;
        }

        pub fn webp(&mut self, width: u32, height: u32, rgba: &[u8]) -> usize {
            let mut encoded = Vec::new();
            image_webp::WebPEncoder::new(&mut encoded).encode(rgba, width, height, image_webp::ColorType::Rgba8).unwrap();
            let view = self.view(&encoded);
            let images = self.json.as_object_mut().unwrap().entry("images").or_insert(serde_json::json!([]));
            images.as_array_mut().unwrap().push(serde_json::json!({ "bufferView": view, "mimeType": "image/webp" }));
            images.as_array().unwrap().len() - 1
        }

        pub fn glb(mut self) -> Vec<u8> {
            self.json["buffers"][0]["byteLength"] = self.binary.len().into();
            let mut json = serde_json::to_vec(&self.json).unwrap();
            while json.len() % 4 != 0 {
                json.push(b' ');
            }
            while self.binary.len() % 4 != 0 {
                self.binary.push(0);
            }
            let total = 12 + 8 + json.len() + 8 + self.binary.len();
            let mut out = Vec::with_capacity(total);
            out.extend_from_slice(b"glTF");
            out.extend_from_slice(&2u32.to_le_bytes());
            out.extend_from_slice(&(total as u32).to_le_bytes());
            out.extend_from_slice(&(json.len() as u32).to_le_bytes());
            out.extend_from_slice(b"JSON");
            out.extend_from_slice(&json);
            out.extend_from_slice(&(self.binary.len() as u32).to_le_bytes());
            out.extend_from_slice(b"BIN\0");
            out.extend_from_slice(&self.binary);
            out
        }
    }

    pub fn checker() -> Vec<u8> {
        [[230, 40, 40, 255], [40, 200, 60, 255], [40, 60, 230, 255], [240, 240, 240, 200]].concat()
    }

    pub fn plain(color: [f32; 4]) -> Model {
        let mut builder = Builder::new(serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": {} } } }));
        let position = builder.accessor("VEC3", &[-1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, -1.0, 1.0, 0.0]);
        let normal = builder.accessor("VEC3", &[0.0, 0.0, 1.0].repeat(4));
        let indices = builder.indices(&[0, 1, 2, 0, 2, 3]);
        builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position, "NORMAL": normal }, "indices": indices, "material": 0 }] }]));
        builder.set("materials", serde_json::json!([{ "pbrMetallicRoughness": { "baseColorFactor": color }, "extensions": { "VRMC_materials_mtoon": {} } }]));
        Model::parse(&builder.glb()).unwrap()
    }

    pub fn figure(version: Version) -> Vec<u8> {
        let mut builder = Builder::new(match version {
            Version::One => serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": { "hips": { "node": 1 }, "rightUpperArm": { "node": 2 } } } } }),
            Version::Zero => serde_json::json!({ "VRM": { "humanoid": { "humanBones": [{ "bone": "hips", "node": 1 }, { "bone": "rightUpperArm", "node": 2 }] }, "materialProperties": [{ "shader": "VRM/MToon", "keywordMap": { "_ALPHATEST_ON": true }, "floatProperties": { "_BlendMode": 1, "_Cutoff": 0.5 }, "vectorProperties": { "_Color": [1, 1, 1, 1], "_ShadeColor": [0.5, 0.5, 0.5, 1] }, "textureProperties": { "_MainTex": 0, "_ShadeTexture": 0 }, "renderQueue": 2450 }] } }),
        });
        let body = [-0.2f32, 0.0, 0.0, 0.2, 0.0, 0.0, 0.2, 1.0, 0.0, -0.2, 1.0, 0.0];
        let arm = [0.2f32, 0.9, 0.0, 0.6, 0.9, 0.0, 0.6, 1.0, 0.0, 0.2, 1.0, 0.0];
        let positions: Vec<f32> = body.iter().chain(&arm).copied().collect();
        let position = builder.accessor("VEC3", &positions);
        let facing = if version == Version::Zero { -1.0 } else { 1.0 };
        let normal = builder.accessor("VEC3", &[0.0, 0.0, facing].repeat(8));
        let uv = builder.accessor("VEC2", &[0.25, 0.75, 0.75, 0.75, 0.75, 0.25, 0.25, 0.25].repeat(2));
        let joints = builder.accessor("VEC4", &[[0.0, 0.0, 0.0, 0.0].repeat(4), [1.0, 0.0, 0.0, 0.0].repeat(4)].concat());
        let weights = builder.accessor("VEC4", &[1.0, 0.0, 0.0, 0.0].repeat(8));
        let mut triangles = [0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7];
        if version == Version::Zero {
            triangles.chunks_exact_mut(3).for_each(|triangle| triangle.swap(1, 2));
        }
        let indices = builder.indices(&triangles);
        let inverse = builder.accessor("MAT4", &[Mat4::IDENTITY.to_cols_array(), Mat4::from_translation(Vec3::new(-0.2, -0.95, 0.0)).to_cols_array()].concat());
        let image = builder.webp(2, 2, &checker());
        builder.set("nodes", serde_json::json!([
            { "children": [1], "mesh": 0, "skin": 0 },
            { "children": [2] },
            { "translation": [0.2, 0.95, 0.0] },
        ]));
        builder.set("skins", serde_json::json!([{ "joints": [1, 2], "inverseBindMatrices": inverse }]));
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position, "NORMAL": normal, "TEXCOORD_0": uv, "JOINTS_0": joints, "WEIGHTS_0": weights }, "indices": indices, "material": 0 }] }]));
        builder.set("textures", serde_json::json!([{ "extensions": { "EXT_texture_webp": { "source": image } } }]));
        builder.set("materials", serde_json::json!([{ "pbrMetallicRoughness": { "baseColorTexture": { "index": 0 } }, "alphaMode": "MASK", "extensions": { "VRMC_materials_mtoon": { "shadeColorFactor": [0.5, 0.5, 0.5] } } }]));
        builder.glb()
    }

    #[test]
    fn a_plain_gltf_without_normals_gets_them_from_its_faces_and_a_puppet_still_needs_vrm() {
        let mut builder = Builder::new(serde_json::json!({}));
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, -1.0]);
        let indices = builder.indices(&[0, 1, 2, 0, 1, 3]);
        builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position }, "indices": indices }] }]));
        let bytes = builder.glb();
        assert_eq!(Model::parse(&bytes).err().as_deref(), Some("file is not a VRM puppet"));
        let skinned = Model::object(&bytes).unwrap().skinned().unwrap();
        let normals: Vec<[f32; 3]> = skinned.vertices.iter().map(|vertex| vertex.normal.map(|value| (value * 1e3).round() / 1e3)).collect();
        let diagonal = std::f32::consts::FRAC_1_SQRT_2;
        let d = (diagonal * 1e3).round() / 1e3;
        assert_eq!(normals, [[0.0, d, d], [0.0, d, d], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]]);
    }

    #[test]
    fn a_packed_figure_loads_with_its_lossless_texture_exactly() {
        for version in [Version::Zero, Version::One] {
            let model = Model::parse(&figure(version)).unwrap();
            assert_eq!(model.version, version);
            assert_eq!(model.images.len(), 1);
            assert_eq!((model.images[0].width, model.images[0].height), (2, 2));
            assert_eq!(model.images[0].rgba, checker(), "lossless WebP decodes to the packed pixels");
            assert_eq!(model.materials[0].base_image, Some(0));
            assert!(matches!(model.materials[0].alpha, Alpha::Cutout(cutoff) if (cutoff - 0.5).abs() < 1e-6));
        }
    }

    #[test]
    fn a_hierarchy_with_a_cycle_or_a_stray_index_is_refused() {
        let parse = |nodes: Value, bones: Value| {
            let mut builder = Builder::new(serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": bones } } }));
            let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
            builder.set("nodes", nodes);
            builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position } }] }]));
            Model::parse(&builder.glb()).err()
        };
        assert!(parse(serde_json::json!([{ "children": [2] }, { "children": [2] }, { "mesh": 0 }]), serde_json::json!({})).unwrap().contains("two parents"));
        assert!(parse(serde_json::json!([{ "mesh": 0, "children": [1] }, { "children": [0] }]), serde_json::json!({})).unwrap().contains("cycle"));
        assert!(parse(serde_json::json!([{ "mesh": 0 }, { "children": [2] }, { "children": [1] }]), serde_json::json!({})).unwrap().contains("cycle"));
        assert!(parse(serde_json::json!([{ "mesh": 0 }, { "mesh": 5 }]), serde_json::json!({})).unwrap().contains("out of range"));
        assert!(parse(serde_json::json!([{ "mesh": 0 }]), serde_json::json!({ "hips": { "node": 9 } })).unwrap().contains("out of range"));
        assert!(parse(serde_json::json!([{ "mesh": 0 }]), serde_json::json!({ "hips": { "node": 0 } })).is_none());
    }

    #[test]
    fn pointing_straightens_the_elbow_and_lays_the_hand_on_the_line_to_the_target() {
        let mut builder = Builder::new(serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": { "rightUpperArm": { "node": 1 }, "rightLowerArm": { "node": 2 }, "rightHand": { "node": 3 } } } } }));
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position } }] }]));
        builder.set("nodes", serde_json::json!([{ "mesh": 0, "children": [1] }, { "translation": [-0.2, 1.4, 0.0], "children": [2] }, { "translation": [-0.25, 0.0, 0.0], "children": [3] }, { "translation": [-0.25, 0.0, 0.0] }]));
        let model = Model::parse(&builder.glb()).unwrap();
        let mut pose = model.rest();
        pose.rotations[2] = Quat::from_rotation_z(1.0);
        let target = Vec3::new(-0.2, 1.4, 1.0);
        model.point_at(&mut pose, target, 1.0, None);
        let worlds = model.worlds(&pose);
        let [shoulder, elbow, hand] = [1, 2, 3].map(|node| worlds[node].w_axis.truncate());
        assert!((hand - shoulder).normalize().abs_diff_eq((target - shoulder).normalize(), 1e-4), "the hand {hand} is on the line to {target}");
        assert!(((hand - shoulder).length() - 0.5).abs() < 1e-4 && (elbow - shoulder).normalize().abs_diff_eq((hand - shoulder).normalize(), 1e-4), "the elbow is straight");
        let mut half = model.rest();
        model.point_at(&mut half, target, 0.5, None);
        let reach = model.worlds(&half)[3].w_axis.truncate() - shoulder;
        assert!((reach.angle_between(Vec3::NEG_X) - std::f32::consts::FRAC_PI_4).abs() < 1e-3, "half weight turns half way: {reach}");
    }

    #[test]
    fn every_point_uses_the_nearer_hand_and_keeps_the_arm_and_spine_inside_human_joint_limits() {
        let degrees = |angle: f32| angle.to_radians();
        let model = Model::parse(include_bytes!("../golden/figure.vrm")).unwrap();
        let standing = model.pose(&model.standing());
        let worlds = model.worlds(&standing);
        let at = |worlds: &[Mat4], bone: &str| worlds[model.humanoid[bone]].w_axis.truncate();
        let height = at(&worlds, "head").y - at(&worlds, "leftFoot").y;
        let chest = at(&worlds, "chest");
        let yaw_of = |worlds: &[Mat4]| {
            let ahead = model.frame(worlds, model.humanoid["hips"]).inverse() * model.frame(worlds, model.humanoid["chest"]) * Vec3::Z;
            ahead.x.atan2(ahead.z)
        };
        let (mut hands, mut twisted, mut short) = ([0; 2], 0, 0);
        for step in 0..24 {
            for rise in -5..=5 {
                let (yaw, pitch) = (degrees(15.0 * step as f32), degrees(15.0 * rise as f32));
                let toward = model.frame(&worlds, model.humanoid["chest"]) * Vec3::new(yaw.sin() * pitch.cos(), pitch.sin(), yaw.cos() * pitch.cos());
                let target = chest + toward * 0.5 * height;
                let mut pose = standing.clone();
                let reach = model.point_at(&mut pose, target, 1.0, None).unwrap();
                let pointed = model.worlds(&pose);
                let side = reach.hand.side();
                let other = if reach.hand == Hand::Left { "right" } else { "left" };
                let case = format!("yaw {:.0}° pitch {:.0}°", yaw.to_degrees(), pitch.to_degrees());
                assert!(at(&worlds, &format!("{side}UpperArm")).distance(target) <= at(&worlds, &format!("{other}UpperArm")).distance(target) + 1e-5, "{case}: the {side} hand is the nearer one");
                for part in ["UpperArm", "LowerArm", "Hand"] {
                    let node = model.humanoid[format!("{other}{part}").as_str()];
                    assert!(pose.rotations[node].abs_diff_eq(standing.rotations[node], 1e-6), "{case}: the {other} arm stays down");
                }
                let body = model.frame(&pointed, model.humanoid["chest"]);
                let twist = (yaw_of(&pointed) - yaw_of(&worlds)).abs();
                assert!(twist <= degrees(60.0), "{case}: the spine twists {:.0}°, past a person's", twist.to_degrees());
                let [shoulder, elbow, wrist] = ["UpperArm", "LowerArm", "Hand"].map(|part| at(&pointed, &format!("{side}{part}")));
                let upper = (body.inverse() * (elbow - shoulder)).normalize();
                let outward = reach.hand.outward() * upper.x;
                let swing = outward.atan2(upper.z);
                assert!((degrees(-45.0)..=degrees(135.0)).contains(&swing), "{case}: the upper arm swings {:.0}° from ahead toward its side, outside the shoulder's range", swing.to_degrees());
                assert!(upper.y.asin() <= degrees(90.0) && upper.y.asin() >= degrees(-80.0), "{case}: the upper arm points {:.0}° from level", upper.y.asin().to_degrees());
                let bend = (elbow - shoulder).angle_between(wrist - elbow);
                assert!(bend <= degrees(5.0), "{case}: the elbow is straight, bent {:.0}°", bend.to_degrees());
                let ahead = body.inverse() * (target - shoulder);
                if ahead.z > 0.3 * ahead.length() && ahead.normalize().y.abs() <= degrees(50.0).sin() {
                    assert!(reach.short < degrees(1.0) && (wrist - shoulder).angle_between(target - shoulder) < degrees(2.0), "{case}: a target ahead is pointed at exactly");
                }
                assert!(reach.short <= degrees(50.0), "{case}: the point comes within 50° of the target, {:.0}°", reach.short.to_degrees());
                hands[(reach.hand == Hand::Left) as usize] += 1;
                twisted += (reach.torso.abs() > 1e-3) as usize;
                short += (reach.short > degrees(1.0)) as usize;
            }
        }
        assert!(hands[0] > 100 && hands[1] > 100, "both hands point: {hands:?}");
        assert!(twisted > 20 && short > 0, "targets behind turn the spine ({twisted}) and some stay out of the arm's reach ({short})");
    }

    #[test]
    fn a_rendered_texture_that_is_not_webp_is_refused() {
        let mut bytes = figure(Version::One);
        let at = bytes.windows(10).position(|window| window == b"image/webp").unwrap();
        bytes[at..at + 10].copy_from_slice(b"image/jpeg");
        assert!(Model::parse(&bytes).err().unwrap().contains("lossless WebP"));
    }

    #[test]
    fn a_primitive_naming_a_missing_material_is_refused() {
        let mut bytes = figure(Version::One);
        let at = bytes.windows(12).position(|window| window == b"\"material\":0").unwrap();
        bytes[at + 11] = b'7';
        assert!(Model::parse(&bytes).err().unwrap().contains("material out of range"));
    }

    fn positions(model: &Model, pose: &Pose) -> Vec<Vec3> {
        let skinned = model.skinned().unwrap();
        skinned.positions(&skinned.palette(&model.worlds(pose), Mat4::IDENTITY), &HashSet::new())
    }

    #[test]
    fn bounding_across_threads_bounds_what_positions_skins() {
        let model = Model::parse(&figure(Version::One)).unwrap();
        let skinned = model.skinned().unwrap();
        let mut pose = model.rest();
        pose.rotations[1] = Quat::from_rotation_z(0.7);
        let palette = skinned.palette(&model.worlds(&pose), Mat4::from_translation(Vec3::new(0.3, -0.2, 1.0)));
        assert_eq!(skinned.bounds(&palette, &HashSet::new()), bounds(&skinned.positions(&palette, &HashSet::new())));
    }

    #[test]
    fn the_rest_pose_skins_vertices_where_the_file_put_them() {
        let model = Model::parse(&figure(Version::One)).unwrap();
        let skinned = model.skinned().unwrap();
        assert_eq!((skinned.vertices.len(), skinned.indices.len(), skinned.joints()), (8, 12, 3));
        for (vertex, expected) in positions(&model, &model.rest()).iter().zip([[-0.2, 0.0], [0.2, 0.0], [0.2, 1.0], [-0.2, 1.0], [0.2, 0.9], [0.6, 0.9], [0.6, 1.0], [0.2, 1.0]]) {
            assert!((vertex.x - expected[0]).abs() < 1e-5 && (vertex.y - expected[1]).abs() < 1e-5, "{vertex}");
        }
    }

    #[test]
    fn the_standing_preset_turns_a_bone_through_its_normalized_frame() {
        let model = Model::parse(&figure(Version::One)).unwrap();
        let pose = model.pose(&model.standing());
        let preset: Value = serde_json::from_str(STANDING).unwrap();
        let [x, y, z, w] = floats(&preset["data"]["rightUpperArm"]["rotation"], [0.0; 4]);
        assert!(pose.rotations[2].abs_diff_eq(Quat::from_xyzw(-x, y, -z, w), 1e-5), "with an unrotated parent the raw rotation is the normalized one");
        let points = positions(&model, &pose);
        let hips = Mat4::from_quat(pose.rotations[1]);
        let expected = hips * Mat4::from_translation(Vec3::new(0.2, 0.95, 0.0)) * Mat4::from_quat(pose.rotations[2]) * Mat4::from_translation(Vec3::new(-0.2, -0.95, 0.0));
        assert!(points[5].abs_diff_eq(expected.transform_point3(Vec3::new(0.6, 0.9, 0.0)), 1e-5));
        assert!(points[0].abs_diff_eq(hips.transform_point3(Vec3::new(-0.2, 0.0, 0.0)), 1e-5), "the body follows the hips");
    }

    #[test]
    fn under_a_turned_parent_the_normalized_rotation_is_conjugated() {
        let mut model = Model::parse(&figure(Version::Zero)).unwrap();
        let turn = Quat::from_rotation_z(0.5);
        model.nodes[1].rotation = turn;
        model.nodes[0].scale = Vec3::splat(0.01);
        model.settle_rest();
        let pose = model.pose(&model.standing());
        let preset: Value = serde_json::from_str(STANDING).unwrap();
        let normalized = Quat::from_array(floats(&preset["data"]["rightUpperArm"]["rotation"], [0.0; 4]));
        assert!(pose.rotations[2].abs_diff_eq(turn.inverse() * normalized * turn, 1e-5));
    }

    #[test]
    fn a_normalized_hips_position_moves_the_hips_in_model_space() {
        let mut model = Model::parse(&figure(Version::One)).unwrap();
        model.nodes[0].translation = Vec3::new(0.0, 0.5, 0.0);
        model.settle_rest();
        assert_eq!(model.rest_hips(), Some(Vec3::new(0.0, 0.5, 0.0)));
        let pose = model.pose(&Humanoid { rotations: Bones::default(), hips: Some(Vec3::new(0.1, 0.7, 0.0)) });
        assert!(pose.translations[1].abs_diff_eq(Vec3::new(0.1, 0.2, 0.0), 1e-6), "the hips' parent offset is taken out");
        assert!(positions(&model, &pose)[0].abs_diff_eq(Vec3::new(-0.1, 0.7, 0.0), 1e-5));
    }

    #[test]
    fn fitting_scales_to_the_height_and_stands_on_the_floor_facing_the_viewer() {
        for version in [Version::Zero, Version::One] {
            let model = Model::parse(&figure(version)).unwrap();
            let skinned = model.skinned().unwrap();
            let fit = Fit::new(&model, &skinned, 0.3);
            let worlds = model.worlds(&model.rest());
            let placement = fit.placement(&model, &worlds, -0.17);
            let (low, high) = bounds(&skinned.positions(&skinned.palette(&worlds, placement), &HashSet::new()));
            assert!((low.y + 0.17).abs() < 1e-5 && (high.y - 0.13).abs() < 1e-5, "{low} {high}");
            let facing = placement.transform_vector3(Vec3::from(skinned.vertices[0].normal));
            assert!(facing.z > 0.0, "a VRM 0 figure faces -Z and is turned toward the viewer ({version:?})");
        }
    }

    #[test]
    fn a_material_swap_updates_a_part_that_is_always_visible() {
        let mut builder = Builder::new(serde_json::json!({
            "VRMC_vrm": {"humanoid": {"humanBones": {}}},
            "VRCHAT_expressions": {
                "menu": [], "parameters": [], "layers": [], "clips": [],
                "targets": [{"effect": {"material": {"node": 0, "choices": [[1, 1, 0, 0], [0.5, 1, 0.5, 0]]}}}]
            }
        }));
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let uv = builder.accessor("VEC2", &[0.0, 0.0, 1.0, 0.0, 0.0, 1.0]);
        builder.set("nodes", serde_json::json!([{"mesh": 0}]));
        builder.set("meshes", serde_json::json!([{"primitives": [{"attributes": {"POSITION": position, "TEXCOORD_0": uv}}]}]));
        let model = Model::parse(&builder.glb()).unwrap();
        let mut skinned = model.skinned().unwrap();
        let menu = model.menu.as_ref().unwrap();
        let original: Vec<_> = skinned.vertices.iter().map(|vertex| vertex.uv).collect();
        let weights = model.rest().weights;
        let (node, moved) = menu.materials(&[1.0]).next().unwrap();
        skinned.retexture(node, moved);
        assert_eq!(skinned.vertices[0].uv, [0.5, 0.0]);
        skinned.retexture(node, moved);
        assert_eq!(skinned.morph(&weights), vec![0, 1, 2], "a swap reaches the next upload, however many steps it waits for it");
        assert!(skinned.morph(&weights).is_empty());
        let (node, moved) = menu.materials(&[0.0]).next().unwrap();
        skinned.retexture(node, moved);
        assert_eq!(skinned.vertices.iter().map(|vertex| vertex.uv).collect::<Vec<_>>(), original);
        assert_eq!(skinned.morph(&weights), vec![0, 1, 2]);
    }

    #[test]
    fn the_origin_stands_on_the_floor_and_what_hangs_below_it_sinks() {
        let mut builder = Builder::new(serde_json::json!({"VRMC_vrm": {"humanoid": {"humanBones": {}}}}));
        let position = builder.accessor("VEC3", &[0.0, -0.1, 0.0, 1.0, 0.9, 0.0, 0.0, 1.5, 0.0]);
        builder.set("nodes", serde_json::json!([{"mesh": 0}]));
        builder.set("meshes", serde_json::json!([{"primitives": [{"attributes": {"POSITION": position}}]}]));
        let model = Model::parse(&builder.glb()).unwrap();
        let fit = Fit::new(&model, &model.skinned().unwrap(), 0.3);
        assert!((fit.scale - 0.2).abs() < 1e-6, "sized from the floor to the top: {}", fit.scale);
        let placement = fit.placement(&model, &model.worlds(&model.rest()), -0.17);
        assert!((placement.transform_point3(Vec3::ZERO).y + 0.17).abs() < 1e-6, "the origin is on the floor");
    }

    fn layered(layers: impl FnOnce(&[usize]) -> Value) -> Vec<u8> {
        let mut builder = Builder::new(Value::Null);
        let images: Vec<usize> = [(2, 1), (3, 1), (4, 1), (1, 1), (2, 2), (5, 1), (6, 1), (7, 1), (1, 2)].into_iter().map(|(width, height)| {
            let rgba: Vec<u8> = (0..width * height).flat_map(|_| [1, 2, 3, 255]).collect();
            builder.webp(width, height, &rgba)
        }).collect();
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        builder.set("extensions", serde_json::json!({"VRMC_vrm": {"humanoid": {"humanBones": {}}}, "VRCHAT_expressions": layers(&images)}));
        builder.set("nodes", serde_json::json!([{"mesh": 0}]));
        builder.set("meshes", serde_json::json!([{"primitives": [{"attributes": {"POSITION": position}}]}]));
        builder.glb()
    }

    fn layers(images: &[usize]) -> Value {
        let look = serde_json::json!({"rect": [0, 0, 1, 1], "decals": [null, null, null, null], "matcaps": [null, null, null, null], "lighting": {"model": "lit"}});
        serde_json::json!({
            "menu": [{"name": "Icon", "type": "button", "parameter": "Icon", "icon": 0}], "parameters": [], "layers": [], "clips": [], "targets": [],
            "icons": [images[8]], "hueMask": images[1],
            "untinted": {"image": images[2], "cells": [[0.0, 0.0, 0.5, 1.0, 0.0, 0.0, 1.0, 1.0]]},
            "looks": {"index": images[3], "materials": [look], "matcaps": [images[4]], "matcapMasks": images[5], "emission": images[6], "decals": [images[7]]}
        })
    }

    #[test]
    fn expression_layers_are_read_from_the_glb_images_they_name() {
        let model = Model::parse(&layered(layers)).unwrap();
        let menu = model.menu.as_ref().unwrap();
        let looks = menu.looks.as_ref().unwrap();
        let size = |image: &Image| (image.width, image.height);
        assert_eq!(menu.icons.iter().map(size).collect::<Vec<_>>(), [(1, 2)]);
        assert_eq!(menu.hue_mask.as_ref().map(size), Some((3, 1)));
        let untinted = menu.untinted.as_ref().unwrap();
        assert_eq!((size(&untinted.image), untinted.cells.len()), ((4, 1), 1));
        assert_eq!((size(looks.index.as_ref().unwrap()), looks.matcaps.iter().map(size).collect::<Vec<_>>(), looks.matcap_masks.as_ref().map(size), looks.emission.as_ref().map(size), looks.decals.iter().map(size).collect::<Vec<_>>()),
            ((1, 1), vec![(2, 2)], Some((5, 1)), Some((6, 1)), vec![(7, 1)]));
        assert_eq!(menu.icons[0].rgba, [1, 2, 3, 255, 1, 2, 3, 255], "an opaque icon keeps its colour as it premultiplies");
    }

    #[test]
    fn a_layer_naming_an_image_the_file_lacks_or_a_broken_cell_is_refused() {
        for (layer, broken) in [("hueMask", serde_json::json!(9)), ("untinted", serde_json::json!({"image": 9, "cells": []})), ("untinted", serde_json::json!({"image": 2, "cells": [[0.5, 0.0, 0.5, 1.0, 0.0, 0.0, 1.0, 1.0]]}))] {
            let error = Model::parse(&layered(|images| {
                let mut layers = layers(images);
                layers[layer] = broken.clone();
                layers
            })).err();
            assert!(error.as_ref().is_some_and(|error| error.contains(expressions::EXTENSION)), "{layer} {broken}: {error:?}");
        }
    }

    #[test]
    fn a_radial_strip_shows_each_step_of_a_swap_and_the_sweep_of_a_hue() {
        let mut builder = Builder::new(serde_json::json!({
            "VRMC_vrm": {"humanoid": {"humanBones": {}}},
            "VRCHAT_expressions": {
                "menu": [{"name": "Colour", "type": "radial", "axes": ["Swap"]}, {"name": "Hue", "type": "radial", "axes": ["Shift"]}, {"name": "Flat", "type": "radial", "axes": ["Unused"]}],
                "parameters": [{"name": "Swap", "type": "float"}, {"name": "Shift", "type": "float"}, {"name": "Unused", "type": "float"}],
                "layers": [
                    {"states": [{"motion": {"clip": 0, "time": "Swap"}}]},
                    {"states": [{"motion": {"clip": 1, "time": "Shift"}}]}
                ],
                "clips": [
                    {"length": 1, "curves": [{"target": 0, "step": true, "keys": [[0, 0], [0.5, 1]]}]},
                    {"length": 1, "curves": [{"target": 1, "keys": [[0, 0], [1, 6.2831855]]}]}
                ],
                "targets": [
                    {"effect": {"material": {"node": 0, "choices": [[0.5, 1, 0, 0], [0.5, 1, 0.5, 0]]}}},
                    {"effect": {"hue": [{"node": 0, "rect": [0, 0, 1, 1], "space": 2, "shift": 1}]}}
                ]
            }
        }));
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let uv = builder.accessor("VEC2", &[0.1, 0.1, 0.9, 0.1, 0.1, 0.9]);
        let image = builder.webp(2, 1, &[255, 0, 0, 255, 0, 0, 255, 255]);
        builder.set("nodes", serde_json::json!([{"mesh": 0}]));
        builder.set("meshes", serde_json::json!([{"primitives": [{"attributes": {"POSITION": position, "TEXCOORD_0": uv}, "material": 0}]}]));
        builder.set("textures", serde_json::json!([{ "extensions": { "EXT_texture_webp": { "source": image } } }]));
        builder.set("materials", serde_json::json!([{ "pbrMetallicRoughness": { "baseColorTexture": { "index": 0 } } }]));
        let model = Model::parse(&builder.glb()).unwrap();
        let skinned = model.skinned().unwrap();
        let menu = model.menu.as_ref().unwrap();
        let controller = expressions::Controller::new(menu, &Default::default());
        let strips = skinned.swatches(&model, menu, &controller, 8);
        let swap = &strips["Swap"];
        assert_eq!(swap[..4].iter().collect::<HashSet<_>>().len(), 1, "one choice holds below the step: {swap:?}");
        assert_eq!(swap[4..].iter().collect::<HashSet<_>>().len(), 1);
        assert!(swap[0][0] > 200 && swap[0][2] < 50 && swap[7][2] > 200 && swap[7][0] < 50, "red, then blue: {swap:?}");
        let shift = &strips["Shift"];
        assert_eq!(shift.iter().collect::<HashSet<_>>().len(), 8, "a hue sweep differs at every sample: {shift:?}");
        assert!(!strips.contains_key("Unused"), "a radial that changes no colour gets no strip");
    }

    #[test]
    fn hidden_parts_do_not_shrink_the_avatar_or_expand_its_window() {
        let mut builder = Builder::new(serde_json::json!({
            "VRMC_vrm": {"humanoid": {"humanBones": {}}},
            "VRCHAT_expressions": {
                "menu": [], "parameters": [], "layers": [], "clips": [],
                "targets": [{"effect": "switch", "default": 0}],
                "shown": [{"node": 1, "when": [[0, 1]]}]
            }
        }));
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        builder.set("nodes", serde_json::json!([{"mesh": 0}, {"mesh": 0, "translation": [0, 100, 0], "scale": [100, 100, 100]}]));
        builder.set("meshes", serde_json::json!([{"primitives": [{"attributes": {"POSITION": position}}]}]));
        let model = Model::parse(&builder.glb()).unwrap();
        let skinned = model.skinned().unwrap();
        let fit = Fit::new(&model, &skinned, 0.3);
        assert!((fit.scale - 0.3).abs() < 1e-6);
        let mut pose = model.rest();
        let menu = model.menu.as_ref().unwrap();
        let hidden = menu.apply(&[0.0], &mut pose);
        let palette = skinned.palette(&model.worlds(&pose), Mat4::IDENTITY);
        assert_eq!(bounds(&skinned.positions(&palette, &hidden)).1.y, 1.0);
        let shown = menu.apply(&[1.0], &mut pose);
        assert_eq!(bounds(&skinned.positions(&palette, &shown)).1.y, 200.0);
    }

    #[test]
    fn nodes_the_file_hides_are_not_drawn_unless_the_menu_switches_them() {
        let mut builder = Builder::new(serde_json::json!({
            "VRMC_vrm": {"humanoid": {"humanBones": {}}},
            "VRCHAT_expressions": {
                "menu": [], "parameters": [], "layers": [], "clips": [],
                "targets": [{"effect": "switch", "default": 0}],
                "shown": [{"node": 3, "when": [[0, 1]]}]
            }
        }));
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let hidden = serde_json::json!({"KHR_node_visibility": {"visible": false}});
        builder.set("nodes", serde_json::json!([
            {"mesh": 0, "extensions": {"KHR_node_visibility": {"visible": true}}},
            {"mesh": 0, "translation": [0, 10, 0], "extensions": hidden, "children": [2]},
            {"mesh": 0, "translation": [0, 10, 0]},
            {"mesh": 0, "translation": [0, 100, 0], "extensions": hidden}
        ]));
        builder.set("meshes", serde_json::json!([{"primitives": [{"attributes": {"POSITION": position}}]}]));
        let model = Model::parse(&builder.glb()).unwrap();
        let skinned = model.skinned().unwrap();
        assert_eq!(skinned.spans.keys().copied().collect::<HashSet<_>>(), HashSet::from([0, 3]), "a hidden node and its child are not drawn");
        assert_eq!(skinned.draws.iter().filter_map(|draw| draw.switched).collect::<Vec<_>>(), vec![3]);
        let mut pose = model.rest();
        let menu = model.menu.as_ref().unwrap();
        let palette = skinned.palette(&model.worlds(&pose), Mat4::IDENTITY);
        assert_eq!(bounds(&skinned.positions(&palette, &menu.apply(&[0.0], &mut pose))).1.y, 1.0);
        assert_eq!(bounds(&skinned.positions(&palette, &menu.apply(&[1.0], &mut pose))).1.y, 101.0, "the menu still shows what the file hides");
    }

    #[test]
    fn feet_are_planted_where_the_rest_pose_stood_them() {
        let mut builder = Builder::new(serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": { "hips": { "node": 1 }, "leftFoot": { "node": 2 }, "rightFoot": { "node": 3 } } } } }));
        let position = builder.accessor("VEC3", &[-0.2, 0.0, 0.0, 0.2, 0.0, 0.0, 0.0, 1.0, 0.0]);
        builder.set("nodes", serde_json::json!([{ "children": [1], "mesh": 0 }, { "translation": [0.0, 0.5, 0.0], "children": [2, 3] }, { "translation": [-0.1, -0.4, 0.0] }, { "translation": [0.1, -0.4, 0.0] }]));
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position } }] }]));
        let model = Model::parse(&builder.glb()).unwrap();
        let skinned = model.skinned().unwrap();
        let fit = Fit::new(&model, &skinned, 1.0);
        assert!((fit.ankle - 0.1).abs() < 1e-6);
        let mut lifted = model.pose(&Humanoid { rotations: Bones::default(), hips: Some(Vec3::new(0.3, 0.8, 0.2)) });
        lifted.rotations[1] = Quat::from_rotation_z(0.2);
        let worlds = model.worlds(&lifted);
        let feet = model.feet(&worlds).unwrap().map(|foot| fit.placement(&model, &worlds, -0.5).transform_point3(foot));
        assert!(((feet[0].x + feet[1].x) / 2.0).abs() < 1e-5 && ((feet[0].z + feet[1].z) / 2.0).abs() < 1e-5, "the feet are centred: {feet:?}");
        assert!((feet[0].y.min(feet[1].y) - (-0.5 + 0.1)).abs() < 1e-5, "the lower foot stands at its ankle height: {feet:?}");
    }

    #[test]
    fn an_expression_drives_its_morph_targets_and_only_their_vertices_change() {
        let mut builder = Builder::new(serde_json::json!({ "VRM": { "humanoid": { "humanBones": [] }, "blendShapeMaster": { "blendShapeGroups": [{ "presetName": "blink", "binds": [{ "mesh": 0, "index": 0, "weight": 100 }] }, { "presetName": "a", "isBinary": true, "binds": [{ "mesh": 0, "index": 1, "weight": 50 }] }] } } }));
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let blink = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -1.0, 0.0]);
        let open = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 0.0]);
        builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position }, "targets": [{ "POSITION": blink }, { "POSITION": open }] }] }]));
        let model = Model::parse(&builder.glb()).unwrap();
        let mut skinned = model.skinned().unwrap();
        let mut pose = model.rest();
        model.express(&mut pose, "blink", 0.5);
        model.express(&mut pose, "aa", 0.6);
        let mut changed = skinned.morph(&pose.weights);
        changed.sort();
        assert_eq!(changed, vec![1, 2]);
        assert_eq!(skinned.vertices[2].position, [0.0, 0.5, 0.0]);
        assert_eq!(skinned.vertices[1].position, [1.0, 0.25, 0.0], "a binary expression applies fully, at its bind weight");
        assert!(skinned.morph(&pose.weights).is_empty(), "unchanged weights touch nothing");
        let rest = model.rest();
        skinned.morph(&rest.weights);
        assert_eq!(skinned.vertices[2].position, [0.0, 1.0, 0.0]);
        assert_eq!(skinned.vertices[1].position, [1.0, 0.0, 0.0]);
    }

    #[test]
    fn a_figures_own_expressions_are_its_custom_ones_beyond_the_presets_in_either_version() {
        let one = serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": {} }, "expressions": {
            "preset": { "happy": { "morphTargetBinds": [{ "node": 0, "index": 0, "weight": 1.0 }] } },
            "custom": { "smug": { "morphTargetBinds": [{ "node": 0, "index": 1, "weight": 0.5 }] }, "Surprised": { "morphTargetBinds": [{ "node": 0, "index": 0, "weight": 1.0 }] }, "empty": {} } } } });
        let zero = serde_json::json!({ "VRM": { "humanoid": { "humanBones": [] }, "blendShapeMaster": { "blendShapeGroups": [
            { "presetName": "joy", "binds": [{ "mesh": 0, "index": 0, "weight": 100 }] },
            { "presetName": "unknown", "name": "smug", "binds": [{ "mesh": 0, "index": 1, "weight": 50 }] }] } } });
        for extensions in [one, zero] {
            let mut builder = Builder::new(extensions);
            let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
            let first = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -1.0, 0.0]);
            let second = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 0.0]);
            builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
            builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position }, "targets": [{ "POSITION": first }, { "POSITION": second }] }] }]));
            let model = Model::parse(&builder.glb()).unwrap();
            assert_eq!(model.own_expressions(), vec!["smug".to_owned()]);
            let mut pose = model.rest();
            model.express(&mut pose, "smug", 1.0);
            model.express(&mut pose, "happy", 0.25);
            assert_eq!(pose.weights[0], vec![0.25, 0.5]);
        }
    }

    #[test]
    fn a_morph_update_keeps_the_unchanged_targets_on_a_shared_vertex() {
        let mut builder = Builder::new(serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": {} } } }));
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let up = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.5, 0.0]);
        let right = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.25, 0.0, 0.0]);
        builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position }, "targets": [{ "POSITION": up }, { "POSITION": right }] }] }]));
        let model = Model::parse(&builder.glb()).unwrap();
        let mut skinned = model.skinned().unwrap();
        skinned.morph(&Weights::new([[1.0, 0.0].as_slice()]));
        assert_eq!(skinned.morph(&Weights::new([[1.0, 1.0].as_slice()])), vec![2]);
        assert_eq!(skinned.vertices[2].position, [0.25, 1.5, 0.0]);
    }

    #[test]
    fn a_morph_moved_for_an_hour_of_frames_lands_where_one_step_puts_it() {
        let mut builder = Builder::new(serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": {} } } }));
        let position = builder.accessor("VEC3", &[0.3, 1.6, 0.1, -0.2, 1.4, 0.05, 0.0, 1.7, -0.1]);
        let up = builder.accessor("VEC3", &[0.01, 0.02, 0.0, 0.0, 0.013, 0.0, 0.003, 0.0, 0.007]);
        let right = builder.accessor("VEC3", &[0.017, 0.0, 0.002, 0.009, 0.0, 0.0, 0.0, 0.011, 0.0]);
        builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position }, "targets": [{ "POSITION": up }, { "POSITION": right }] }] }]));
        let model = Model::parse(&builder.glb()).unwrap();
        let mut stepped = model.skinned().unwrap();
        let mut random = fastrand::Rng::with_seed(7);
        let mut last = [0.0; 2];
        for _ in 0..90 * 3600 {
            last = [random.f32(), random.f32()];
            stepped.morph(&Weights::new([last.as_slice()]));
        }
        let mut drawn = model.skinned().unwrap();
        drawn.morph(&Weights::new([stepped.applied.as_slice()]));
        let mut asked = model.skinned().unwrap();
        asked.morph(&Weights::new([last.as_slice()]));
        for ((stepped, drawn), asked) in stepped.vertices.iter().zip(&drawn.vertices).zip(&asked.vertices) {
            let apart = (Vec3::from(stepped.position) - Vec3::from(drawn.position)).length();
            assert!(apart < 1e-4, "{apart} m apart after an hour of steps");
            let waiting = (Vec3::from(stepped.position) - Vec3::from(asked.position)).length();
            assert!(waiting < UNSEEN_MOVE + 1e-4, "{waiting} m from the asked weights");
        }
    }

    #[test]
    fn a_morph_step_too_small_to_see_waits_until_the_steps_add_up_to_one() {
        let mut builder = Builder::new(serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": {} } } }));
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let up = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.01, 0.0]);
        builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position }, "targets": [{ "POSITION": up }] }] }]));
        let model = Model::parse(&builder.glb()).unwrap();
        let mut skinned = model.skinned().unwrap();
        let step = UNSEEN_MOVE / 0.01 / 3.5;
        let moved: Vec<bool> = (1..=9).map(|frame| !skinned.morph(&Weights::new([[step * frame.min(8) as f32].as_slice()])).is_empty()).collect();
        assert_eq!(moved, [false, false, false, true, false, false, false, true, false], "a vertex moves once its steps add up to {UNSEEN_MOVE} m");
        assert!((skinned.vertices[2].position[1] - (1.0 + 8.0 * step * 0.01)).abs() < 1e-6);
        assert!(!skinned.morph(&Weights::new([[0.4 * step].as_slice()])).is_empty());
        assert!(!skinned.morph(&Weights::new([[0.0].as_slice()])).is_empty(), "a weight back at zero is drawn at once");
        assert!((skinned.vertices[2].position[1] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn targets_sharing_a_vertex_wait_only_while_their_steps_together_stay_unseen() {
        let mut builder = Builder::new(serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": {} } } }));
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let normal = builder.accessor("VEC3", &[0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0]);
        let up = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.01, 0.0]);
        let right = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.01, 0.0, 0.0]);
        let still = builder.accessor("VEC3", &[0.0; 9]);
        let turn = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 0.1, 0.0, 0.0, 0.0, 0.0, 0.0]);
        builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position, "NORMAL": normal }, "targets": [{ "POSITION": up }, { "POSITION": right }, { "POSITION": still, "NORMAL": turn }] }] }]));
        let model = Model::parse(&builder.glb()).unwrap();
        let mut skinned = model.skinned().unwrap();
        let alone = UNSEEN_MOVE / 0.01;
        let mut moved = skinned.morph(&Weights::new([[0.8 * alone, 0.8 * alone, 0.0].as_slice()]));
        assert_eq!(moved, vec![2], "two steps each unseen alone add up to one seen");
        assert!(skinned.morph(&Weights::new([[0.8 * alone, 0.8 * alone, 0.5 * UNSEEN_TURN / 0.1].as_slice()])).is_empty());
        moved = skinned.morph(&Weights::new([[0.8 * alone, 0.8 * alone, 2.0 * UNSEEN_TURN / 0.1].as_slice()]));
        assert_eq!(moved, vec![1], "a target moving only normals is drawn once its turn is seen");
        assert!((skinned.vertices[1].normal[0] - 2.0 * UNSEEN_TURN).abs() < 1e-6);
    }

    #[test]
    fn outline_and_depth_write_settings_read_as_three_vrm_reads_them() {
        let mut builder = Builder::new(serde_json::json!({ "VRM": { "humanoid": { "humanBones": [] }, "materialProperties": [
            { "shader": "VRM/MToon", "keywordMap": { "_ALPHABLEND_ON": true }, "floatProperties": { "_BlendMode": 3, "_ZWrite": 1, "_OutlineWidthMode": 1, "_OutlineWidth": 0.08, "_OutlineColorMode": 1, "_OutlineLightingMix": 0.5 }, "vectorProperties": {}, "textureProperties": {}, "renderQueue": 2501 },
            { "shader": "VRM/MToon", "keywordMap": { "_ALPHABLEND_ON": true }, "floatProperties": { "_BlendMode": 2, "_ZWrite": 0, "_OutlineWidthMode": 0, "_OutlineWidth": 0.08 }, "vectorProperties": {}, "textureProperties": {}, "renderQueue": 3000 },
            { "shader": "VRM/MToon", "keywordMap": { "_ALPHATEST_ON": true }, "floatProperties": { "_BlendMode": 1, "_OutlineWidthMode": 2, "_OutlineWidth": 0.5 }, "vectorProperties": { "_OutlineColor": [1.0, 0.5, 0.0, 1.0] }, "textureProperties": {}, "renderQueue": 2450 },
            { "shader": "VRM/MToon", "keywordMap": { "_ALPHATEST_ON": true }, "floatProperties": { "_BlendMode": 3, "_Cutoff": 0.3 }, "vectorProperties": {}, "textureProperties": {}, "renderQueue": 2450 }
        ] } }));
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position }, "material": 0 }] }]));
        builder.set("materials", serde_json::json!([{}, {}, {}, {}]));
        let model = Model::parse(&builder.glb()).unwrap();
        assert!(matches!(model.materials[3].alpha, Alpha::Cutout(cutoff) if (cutoff - 0.3).abs() < 1e-6), "the keywords decide the alpha mode, not _BlendMode");
        let [zwrite, plain, cutout] = [0, 1, 2].map(|at| model.materials[at].clone());
        assert!(zwrite.alpha == Alpha::Blend && zwrite.depth_write);
        assert!(plain.alpha == Alpha::Blend && !plain.depth_write && plain.outline.is_none());
        let outline = zwrite.outline.unwrap();
        assert!(outline.width == OutlineWidth::World && (outline.factor - 0.0008).abs() < 1e-7 && outline.lighting_mix == 0.5 && outline.color == [0.0; 3]);
        let outline = cutout.outline.unwrap();
        assert!(cutout.depth_write && outline.width == OutlineWidth::Screen && outline.lighting_mix == 0.0);
        assert!((outline.color[1] - srgb_to_linear(0.5)).abs() < 1e-6, "the v0 outline colour is sRGB");
    }

    #[test]
    fn a_material_whose_extras_say_outline_draws_the_looks_outline_layer() {
        let read = |layered: bool| {
            let mut builder = Builder::new(serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": {} } } }));
            let looks = if layered { serde_json::json!({ "outline": builder.webp(2, 1, &[40, 20, 10, 128, 40, 20, 10, 128]), "outlineWidth": 0.002 }) } else { serde_json::json!({}) };
            builder.json["extensions"]["VRCHAT_expressions"] = serde_json::json!({ "menu": [], "parameters": [], "layers": [], "clips": [], "targets": [], "shown": [], "icons": [], "looks": looks });
            let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
            builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
            builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position }, "material": 0 }] }]));
            builder.set("materials", serde_json::json!([{ "extras": { "outline": true, "depthWrite": true } }, {}]));
            Model::parse(&builder.glb()).unwrap()
        };
        let model = read(true);
        let outline = model.materials[0].outline.clone().expect("the extras' material draws the layer");
        assert!(outline.layered && outline.width == OutlineWidth::World && outline.factor == 0.002);
        let image = &model.images[outline.width_image.unwrap()];
        assert_eq!((image.width, image.height, &image.rgba[..4]), (2, 1, &[40, 20, 10, 128][..]));
        assert!(model.materials[1].outline.is_none(), "a material without the extras draws no hull");
        assert!(read(false).materials[0].outline.is_none(), "without a layer the extras draw nothing");
    }

    #[test]
    fn sparse_morph_targets_expand_and_blend_by_weight() {
        let mut builder = Builder::new(serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": {} } } }));
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let changed = builder.indices(&[2]);
        let changed_view = builder.json["accessors"][changed]["bufferView"].clone();
        let delta = builder.view(&[0.0f32, 0.5, 0.0].iter().flat_map(|value| value.to_le_bytes()).collect::<Vec<u8>>());
        let target = builder.push_accessor(serde_json::json!({ "componentType": 5126, "count": 3, "type": "VEC3", "sparse": { "count": 1, "indices": { "bufferView": changed_view, "componentType": 5123 }, "values": { "bufferView": delta } } }));
        builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
        builder.set("meshes", serde_json::json!([{ "weights": [0.5], "primitives": [{ "attributes": { "POSITION": position }, "targets": [{ "POSITION": target }] }] }]));
        let model = Model::parse(&builder.glb()).unwrap();
        let skinned = model.skinned().unwrap();
        assert_eq!(skinned.vertices[1].position, [1.0, 0.0, 0.0]);
        assert_eq!(skinned.vertices[2].position, [0.0, 1.25, 0.0], "the mesh's default weight applies at load");
    }

    /// Two narrow triangles over the left and right halves of an atlas whose 10x1 look index gives the left half a
    /// clear-coated material, its look `coat` and the file's looks `extra` keys; the left triangle carries a second UV.
    fn coated(coat: Value, extra: Value, coat_uvs: &[f32]) -> Result<Model, String> {
        let mut builder = Builder::new(serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": {} } } }));
        let index = builder.webp(10, 1, &(0..10).flat_map(|x| [(x < 5) as u8, 0, 0, 255]).collect::<Vec<u8>>());
        let map = builder.webp(2, 2, &checker());
        let fallback = builder.webp(expressions::FALLBACK_WIDTH, expressions::FALLBACK_LEVELS * expressions::FALLBACK_LEVEL_HEIGHT, &fallback_rgbm());
        let mut looks = serde_json::json!({
            "index": index,
            "materials": [{"rect": [0, 0, 0.5, 1], "decals": [null, null, null, null], "matcaps": [null, null, null, null], "lighting": {"model": "lit"}, "clearcoat": coat}, {"rect": [0.5, 0, 1, 1], "decals": [null, null, null, null], "matcaps": [null, null, null, null], "lighting": {"model": "lit"}}],
            "clearcoatMaps": [map],
            "clearcoatFallbacks": [fallback],
        });
        looks.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        builder.json["extensions"][expressions::EXTENSION] = serde_json::json!({"menu": [], "parameters": [], "layers": [], "clips": [], "targets": [
            {"effect": {"look": [{"node": 0, "rect": [0, 0, 0.5, 1], "field": "clearcoatST", "slot": 2}]}, "default": 0.25}
        ], "looks": looks});
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let left = builder.accessor("VEC2", &[0.1, 0.1, 0.2, 0.1, 0.1, 0.9]);
        let right = builder.accessor("VEC2", &[0.8, 0.1, 0.9, 0.1, 0.8, 0.9]);
        let second = builder.accessor("VEC2", coat_uvs);
        builder.set("nodes", serde_json::json!([{"mesh": 0}, {"mesh": 1}]));
        builder.set("meshes", serde_json::json!([
            {"primitives": [{"attributes": {"POSITION": position, "TEXCOORD_0": left, "TEXCOORD_1": second}, "material": 0}]},
            {"primitives": [{"attributes": {"POSITION": position, "TEXCOORD_0": right}, "material": 1}]}
        ]));
        builder.set("materials", serde_json::json!([{}, {}]));
        Model::parse(&builder.glb())
    }

    fn coat() -> Value {
        serde_json::json!({"strength": 0.8, "smoothness": 0.7, "reflection": 0.6, "specular": 0.5, "fresnel": 1, "specularTint": [1, 0.5, 0.25], "reflectionTint": [0.25, 0.5, 1], "st": [2, 3, 0.25, 0.5], "inverts": [false, true, false, false], "gsaa": [0.15, 0.1], "fresnelStrength": 0.75, "exposureOcclusion": 0.5, "map": 0, "fallback": 0, "litFallback": true, "forceFallback": false})
    }

    /// A fallback whose every texel differs, its alpha well short of opaque as an RGBM texel's is.
    fn fallback_rgbm() -> Vec<u8> {
        (0..expressions::FALLBACK_LEVELS * expressions::FALLBACK_LEVEL_HEIGHT).flat_map(|y| (0..expressions::FALLBACK_WIDTH).flat_map(move |x| [x as u8, y as u8, 7, 2])).collect()
    }

    #[test]
    fn a_clear_coat_reads_with_its_map_and_second_uv_and_only_its_draws_are_coated() {
        let model = coated(coat(), serde_json::json!({}), &[0.0, 0.0, 1.0, 0.0, 0.0, 1.0]).unwrap();
        let looks = model.menu.as_ref().unwrap().looks.as_ref().unwrap();
        assert_eq!(looks.materials[0].clearcoat, Some(expressions::ClearCoat { strength: 0.8, smoothness: 0.7, reflection: 0.6, specular: 0.5, fresnel: 1.0, specular_tint: [1.0, 0.5, 0.25], reflection_tint: [0.25, 0.5, 1.0], st: [2.0, 3.0, 0.25, 0.5], inverts: [false, true, false, false], gsaa: [0.15, 0.1], fresnel_strength: Some(0.75), exposure_occlusion: 0.5, map: Some(0), fallback: Some(0), lit_fallback: true, force_fallback: () }));
        assert_eq!(looks.materials[1].clearcoat, None, "a look without the key has no coat");
        assert_eq!((looks.clearcoat_maps[0].width, looks.clearcoat_maps[0].height, &looks.clearcoat_maps[0].rgba), (2, 2, &checker()), "the map decodes to its packed levels");
        assert_eq!((looks.clearcoat_fallbacks[0].width, looks.clearcoat_fallbacks[0].height), (256, 896));
        assert!(looks.clearcoat_fallbacks[0].rgba == fallback_rgbm(), "the fallback keeps its RGBM texels, colour under a transparent alpha included");
        let skinned = model.skinned().unwrap();
        let draws: Vec<(usize, bool)> = skinned.draws.iter().map(|draw| (draw.material, draw.features.coat)).collect();
        assert_eq!(draws, vec![(0, true), (1, false)], "only the draw over the coated cell pays for the coat");
        assert_eq!(skinned.coat_uvs, vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [0.0; 2], [0.0; 2], [0.0; 2]], "a primitive without a second UV reads zeros");
        let mapless = coated(serde_json::json!(coat().as_object().unwrap().clone().into_iter().map(|(key, value)| if key == "map" { (key, (-1).into()) } else { (key, value) }).collect::<serde_json::Map<_, _>>()), serde_json::json!({}), &[0.0; 6]).unwrap();
        assert_eq!(mapless.menu.as_ref().unwrap().looks.as_ref().unwrap().materials[0].clearcoat.as_ref().unwrap().map, None);
        let past = coated(serde_json::json!(coat().as_object().unwrap().clone().into_iter().map(|(key, value)| if key == "map" { (key, 1.into()) } else { (key, value) }).collect::<serde_json::Map<_, _>>()), serde_json::json!({}), &[0.0; 6]).unwrap();
        assert_eq!(past.menu.as_ref().unwrap().looks.as_ref().unwrap().materials[0].clearcoat.as_ref().unwrap().map, None, "a map past clearcoatMaps reads as none");
        let with = |key: &str, value: Value| { let mut coat = coat(); coat[key] = value; coated(coat, serde_json::json!({}), &[0.0; 6]).unwrap().menu.unwrap().looks.unwrap().materials[0].clearcoat.clone().unwrap() };
        assert_eq!(with("fallback", (-1).into()).fallback, None, "a fallback of -1 reflects Unity's default cube");
        assert_eq!(with("fallback", 1.into()).fallback, None, "a fallback past clearcoatFallbacks reads as none");
        assert!(!with("litFallback", false.into()).lit_fallback);
        with("forceFallback", true.into());
        assert_eq!(with("fresnelStrength", Value::Null).fresnel_strength, None, "a null Fresnel strength is a shader before it had one");
        assert_eq!(with("exposureOcclusion", 0.into()).exposure_occlusion, 0.0);
        assert!(coated(Value::Null, serde_json::json!({}), &[0.0; 6]).unwrap().skinned().unwrap().draws.iter().all(|draw| !draw.features.coat), "a null coat is none");
    }

    #[test]
    fn a_draw_a_material_choice_moves_onto_a_coated_cell_is_coated() {
        let mut model = coated(coat(), serde_json::json!({}), &[0.0; 6]).unwrap();
        let mut moved = |choices: Vec<[f32; 4]>| {
            model.menu.as_mut().unwrap().targets.push(expressions::Target { effect: expressions::Effect::Material { node: 1, choices }, default: 0.0 });
            let draws: Vec<(usize, bool)> = model.skinned().unwrap().draws.iter().map(|draw| (draw.material, draw.features.coat)).collect();
            model.menu.as_mut().unwrap().targets.pop();
            draws
        };
        assert_eq!(moved(vec![[1.0, 1.0, 0.05, 0.0]]), vec![(0, true), (1, false)], "a choice that stays on its uncoated cell keeps the draw plain");
        assert_eq!(moved(vec![[1.0, 1.0, 0.05, 0.0], [1.0, 1.0, -0.5, 0.0]]), vec![(0, true), (1, true)], "a choice onto the coated cell, though not the default, coats the draw");
    }

    #[test]
    fn a_malformed_clear_coat_is_refused() {
        let with = |key: &str, value: Value| { let mut coat = coat(); coat[key] = value; coat };
        for (coat, extra, why) in [
            (with("map", (-2).into()), serde_json::json!({}), "a map below -1"),
            (with("inverts", serde_json::json!([false, true, false])), serde_json::json!({}), "three inverts"),
            (with("gsaa", serde_json::json!([0.15])), serde_json::json!({}), "a gsaa of one"),
            ({ let mut coat = coat(); coat.as_object_mut().unwrap().remove("gsaa"); coat }, serde_json::json!({}), "a coat without gsaa"),
            (with("st", serde_json::json!([1, 1, 0])), serde_json::json!({}), "an st of three"),
            (with("strength", "wet".into()), serde_json::json!({}), "a strength that is no number"),
            (coat(), serde_json::json!({"clearcoatMaps": [7]}), "a map image the file lacks"),
            (with("fallback", (-2).into()), serde_json::json!({}), "a fallback below -1"),
            (with("litFallback", 1.into()), serde_json::json!({}), "a litFallback that is no bool"),
            (with("forceFallback", 1.into()), serde_json::json!({}), "a forceFallback that is no bool"),
            (with("fresnelStrength", true.into()), serde_json::json!({}), "a fresnelStrength that is neither null nor a number"),
            (with("fresnelStrength", "strong".into()), serde_json::json!({}), "a fresnelStrength in words"),
            (with("exposureOcclusion", Value::Null), serde_json::json!({}), "a null exposureOcclusion"),
            (with("exposureOcclusion", serde_json::json!([0])), serde_json::json!({}), "an exposureOcclusion in a list"),
            (coat(), serde_json::json!({"clearcoatFallbacks": [7]}), "a fallback image the file lacks"),
            (coat(), serde_json::json!({"clearcoatFallbacks": [1]}), "a fallback image of another size"),
        ] {
            assert!(coated(coat, extra, &[0.0; 6]).is_err(), "{why} is refused");
        }
        for key in ["fallback", "litFallback", "forceFallback", "fresnelStrength", "exposureOcclusion"] {
            let mut coat = coat();
            coat.as_object_mut().unwrap().remove(key);
            assert!(coated(coat, serde_json::json!({}), &[0.0; 6]).is_err(), "a coat without {key} is refused");
        }
        assert!(coated(with("fallback", (-2).into()), serde_json::json!({}), &[0.0; 6]).err().is_some_and(|error| error.contains("a clear coat's fallback is -1 or a place in clearcoatFallbacks")), "the refusal names its key");
        assert!(coated(coat(), serde_json::json!({}), &[0.0; 4]).is_err(), "a second UV of another length is refused");
    }

    #[test]
    fn an_animated_clear_coat_offset_reaches_its_regions_surface() {
        let model = coated(coat(), serde_json::json!({}), &[0.0; 6]).unwrap();
        let menu = model.menu.as_ref().unwrap();
        let mut skinned = model.skinned().unwrap();
        let surface = skinned.vertices[0].surface as usize;
        assert!(surface != 0 && skinned.vertices[3..].iter().all(|vertex| vertex.surface == 0), "the region's vertices take a surface of their own");
        let row = expressions::Field::ClearCoatSt as usize;
        let bit = row * 4 + 2;
        assert_eq!(skinned.surfaces[surface].animated[bit / 32] & (1 << (bit % 32)), 0, "at its default the material's own st holds");
        skinned.surface_values(menu, &[0.75]);
        assert_eq!(skinned.surfaces[surface].look[row][2], 0.75);
        assert_ne!(skinned.surfaces[surface].animated[bit / 32] & (1 << (bit % 32)), 0, "an animated offset x replaces the material's");
    }

    pub fn exporter_fixture() -> Vec<u8> {
        let path = std::env::var("VOICE_VR_EXPORTER_FIXTURE").expect("VOICE_VR_EXPORTER_FIXTURE names avatar-core's synthetic fixture; the Nix check sets it");
        std::fs::read(&path).unwrap_or_else(|error| panic!("{path}: {error}"))
    }

    pub fn exporter_edited(edit: impl FnOnce(&mut Value)) -> Vec<u8> {
        exporter_gltf_edited(|json| edit(&mut json["extensions"][EXPORTER]))
    }

    pub fn exporter_gltf_edited(edit: impl FnOnce(&mut Value)) -> Vec<u8> {
        let (json, binary) = avatar_core::glb::parts(&exporter_fixture()).unwrap();
        let mut json = Value::Object(json);
        edit(&mut json);
        Builder { json, binary }.glb()
    }

    #[test]
    fn an_exporter_file_draws_each_renderer_slot_with_its_record() {
        let bytes = exporter_fixture();
        let avatar = avatar_core::read(&bytes).unwrap().model;
        let model = Model::parse(&bytes).unwrap();
        let skinned = model.skinned().unwrap();
        let renderer = avatar.renderers.iter().find(|renderer| model.nodes[renderer.node.0 as usize].mesh.is_some()).unwrap();
        let slots: Vec<usize> = renderer.materials.iter().map(|material| material.0 as usize).collect();
        let mut drawn: Vec<usize> = skinned.draws.iter().map(|draw| draw.material).collect();
        drawn.sort_unstable();
        assert_eq!(drawn, slots, "one draw per material slot");
        for &slot in &slots {
            let (record, material) = (&avatar.materials[slot], &model.materials[slot]);
            assert_eq!(material.queue, record.render_queue);
            assert_eq!(material.depth_write, record.depth_write);
            assert_eq!(material.alpha == Alpha::Blend, record.blend.is_some(), "material {slot}");
            let cull = match record.cull {
                avatar_core::model::Cull::Off => Cull::None,
                avatar_core::model::Cull::Back => Cull::Back,
                avatar_core::model::Cull::Front => Cull::Front,
            };
            assert_eq!(material.cull, cull);
            if let Some(avatar_core::model::MaterialProperty::Color(color)) = record.declared.get("_Color") {
                assert_eq!(material.base, [srgb_to_linear(color[0]), srgb_to_linear(color[1]), srgb_to_linear(color[2]), color[3]]);
            }
        }
        assert!(slots.iter().any(|&slot| model.materials[slot].base_image.is_some()), "a record's main texture is drawn");
        for (bone, human) in &avatar.humanoid.bones {
            let unity = serde_json::to_value(bone).unwrap();
            let unity = unity.as_str().unwrap();
            let name = bone_one(&(unity[..1].to_lowercase() + &unity[1..]));
            assert_eq!(model.humanoid.get(&name), Some(human.node.0 as usize), "{unity}");
        }
    }

    #[test]
    fn an_exporter_file_whose_renderers_share_a_mesh_with_blendshapes_is_refused() {
        let (json, binary) = avatar_core::glb::parts(&exporter_fixture()).unwrap();
        let mut json = Value::Object(json);
        let body = json["nodes"].as_array().unwrap().iter().position(|node| node["mesh"] == 0).unwrap();
        let twin = json["nodes"].as_array().unwrap().len();
        let node = serde_json::json!({ "name": "twin", "mesh": 0 });
        json["nodes"].as_array_mut().unwrap().push(node);
        let record = json["extensions"][EXPORTER]["nodes"][body].clone();
        json["extensions"][EXPORTER]["nodes"].as_array_mut().unwrap().push(record);
        let root = json["scenes"][0]["nodes"][0].as_u64().unwrap() as usize;
        json["nodes"][root]["children"].as_array_mut().unwrap().push(twin.into());
        let error = Model::parse(&Builder { json, binary }.glb()).err().unwrap();
        assert!(error.contains("more than one renderer"), "{error}");
    }

    #[test]
    fn an_exporter_files_looks_come_from_its_material_records() {
        use expressions::{DecalBlend, Lighting, Mapping};
        let bytes = exporter_edited(|avatar| {
            let poiyomi = avatar["materials"].as_array().unwrap().iter().position(|record| record["shader"] == "poiyomi").unwrap();
            let properties = &mut avatar["materials"][poiyomi]["properties"];
            properties["_LightingMode"] = serde_json::json!({"float": 5.0});
            properties["_EmissionStrength"] = serde_json::json!({"float": 2.0});
            properties["_EmissionColor"] = serde_json::json!({"color": [1.0, 0.5, 0.0, 1.0]});
            properties["_MatcapEnable"] = serde_json::json!({"float": 1.0});
            properties["_MatcapUVMode"] = serde_json::json!({"float": 2.0});
            properties["_MatcapAdd"] = serde_json::json!({"float": 0.5});
            properties["_Matcap2Enable"] = serde_json::json!({"float": 1.0});
            properties["_Matcap2Rotation"] = serde_json::json!({"float": 0.5});
            properties["_DecalEnabled"] = serde_json::json!({"float": 1.0});
            properties["_DecalBlendType"] = serde_json::json!({"float": 2.0});
            properties["_DecalPosition"] = serde_json::json!({"vector": [0.5, 0.5, 0.0, 0.0]});
            properties["_DecalScale"] = serde_json::json!({"vector": [1.0, 1.0, 0.0, 0.0]});
            properties["_DecalEnabled1"] = serde_json::json!({"float": 1.0});
        });
        let avatar = avatar_core::read(&bytes).unwrap().model;
        let model = Model::parse(&bytes).unwrap();
        let looks = model.looks.as_ref().unwrap();
        let look_of = |shader: &str| {
            let at = avatar.materials.iter().position(|record| record.shader_name == shader).unwrap();
            model.materials[at].own.map(|own| &looks.materials[own.look])
        };
        let poiyomi = look_of(".poiyomi/Poiyomi Toon").unwrap();
        assert_eq!(poiyomi.lighting, Lighting::Flat { cap: Some(1.0), shadow: None }, "Poiyomi's Flat lighting, capped at its default Max Brightness");
        let emission = poiyomi.emission.as_ref().unwrap();
        assert_eq!((emission.color, emission.strength), ([1.0, srgb_to_linear(0.5), 0.0], 2.0), "its emission colour in linear light");
        let matcap = poiyomi.matcaps[0].as_ref().unwrap();
        assert_eq!((matcap.mode, matcap.add, matcap.texture), (Mapping::Reflection, 0.5, None), "a matcap with no texture draws white");
        assert!(poiyomi.matcaps[1].is_none(), "a rotated matcap is not drawn");
        let decal = poiyomi.decals[0].as_ref().unwrap();
        assert_eq!(decal.color_blend, DecalBlend::Multiply);
        assert!(poiyomi.decals[1].is_none(), "a decal placed by the shader's default position, off the material's middle, is not drawn");
        assert_eq!(look_of("VRChat/Mobile/Toon Lit").unwrap().lighting, Lighting::Flat { cap: None, shadow: None });
        assert!(look_of("Standard").is_none(), "Standard is lit by angle with no look");
        let skinned = model.skinned().unwrap();
        let poiyomi_at = avatar.materials.iter().position(|record| record.shader_name == ".poiyomi/Poiyomi Toon").unwrap();
        let features = skinned.draws.iter().find(|draw| draw.material == poiyomi_at).unwrap().features;
        assert_eq!((features.flat, features.emission, features.matcaps, features.decals), (true, true, 1, 1), "its draw compiles only what its look reaches");
    }

    #[test]
    fn an_exporter_files_audio_link_terms_reach_the_looks_that_draw_them() {
        let looks_of = |edit: &dyn Fn(&mut Value)| {
            let bytes = exporter_edited(|avatar| {
                let poiyomi = avatar["materials"].as_array().unwrap().iter().position(|record| record["shader"] == "poiyomi").unwrap();
                let properties = &mut avatar["materials"][poiyomi]["properties"];
                for (name, value) in [("_EnableAudioLink", 1.0), ("_EnableEmission", 1.0), ("_EmissionStrength", 0.0), ("_EmissionAL0Enabled", 1.0), ("_EmissionAL0StrengthBand", 4.0), ("_MatcapEnable", 1.0), ("_Matcap0ALEnabled", 1.0), ("_Matcap2Enable", 1.0), ("_Matcap2Rotation", 0.5), ("_Matcap1ALEnabled", 1.0)] {
                    properties[name] = serde_json::json!({"float": value});
                }
                for (name, value) in [("_EmissionColor", [1.0, 1.0, 1.0, 1.0]), ("_EmissionAL0StrengthMod", [0.0, 2.0, 0.0, 0.0]), ("_Matcap0ALIntensityAdd", [0.0, 1.0, 0.0, 0.0]), ("_Matcap1ALIntensityAdd", [0.0, 1.0, 0.0, 0.0])] {
                    properties[name] = serde_json::json!({"vector": value});
                }
                edit(properties);
            });
            let avatar = avatar_core::read(&bytes).unwrap().model;
            let model = Model::parse(&bytes).unwrap();
            let at = avatar.materials.iter().position(|record| record.shader_name == ".poiyomi/Poiyomi Toon").unwrap();
            let look = model.materials[at].own.map(|own| model.looks.as_ref().unwrap().materials[own.look].clone());
            let features = model.skinned().unwrap().draws.iter().find(|draw| draw.material == at).unwrap().features;
            (look, model.looks.as_ref().unwrap().hears(), features.audio_link, avatar_core::audio_link::poiyomi::terms(&avatar.materials[at]))
        };
        let (look, hears, compiled, terms) = looks_of(&|_| {});
        let (look, terms) = (look.unwrap(), terms.unwrap());
        assert_eq!(look.emission.as_ref().map(|emission| emission.strength), Some(0.0), "an emission AudioLink lights is drawn though it rests dark");
        let heard = look.audio_link.as_ref().unwrap();
        assert_eq!(heard.terms.emission, terms.emission, "its emission terms as avatar-core reads them");
        assert_eq!(heard.terms.matcaps[0], terms.matcaps[0]);
        assert!(terms.matcaps[1].is_some() && heard.terms.matcaps[1].is_none(), "a matcap the look does not draw keeps no terms");
        assert_eq!(heard.overrides, None);
        assert!(hears && compiled, "the figure listens and its draw compiles AudioLink");
        let (look, _, _, _) = looks_of(&|properties| {
            properties["_AudioLinkBandOverridesEnabled"] = serde_json::json!({"float": 1.0});
            properties["_AudioLinkBandOverrideSliders"] = serde_json::json!({"vector": [0.1, 0.2, 0.3, 0.4]});
        });
        assert_eq!(look.unwrap().audio_link.unwrap().overrides, Some([0.1, 0.2, 0.3, 0.4]));
        let (look, _, _, _) = looks_of(&|properties| {
            properties["_EnableEmission"] = serde_json::json!({"float": 0.0});
            properties["_EnableEmission1"] = serde_json::json!({"float": 1.0});
            properties["_EmissionStrength1"] = serde_json::json!({"float": 1.0});
        });
        let look = look.unwrap();
        assert!(look.emission.is_some() && look.audio_link.unwrap().terms.emission.is_none(), "AudioLink moves only the first emission");
        let (look, _, _, _) = looks_of(&|properties| {
            properties["_EnableEmission1"] = serde_json::json!({"float": 1.0});
            properties["_EmissionStrength1"] = serde_json::json!({"float": 1.0});
        });
        let look = look.unwrap();
        assert!(look.emission.as_ref().is_some_and(|emission| emission.strength == 0.0) && look.audio_link.unwrap().terms.emission.is_some(), "the first emission AudioLink lights is drawn over a second that glows at rest");
        let (look, hears, compiled, _) = looks_of(&|properties| {
            properties["_EmissionAL0Enabled"] = serde_json::json!({"float": 0.0});
            properties["_Matcap0ALEnabled"] = serde_json::json!({"float": 0.0});
        });
        assert!(look.unwrap().audio_link.is_none() && !hears && !compiled, "terms only on what the look does not draw are none");
        let (look, hears, compiled, _) = looks_of(&|properties| properties["_EnableAudioLink"] = serde_json::json!({"float": 0.0}));
        assert!(look.unwrap().audio_link.is_none() && !hears && !compiled, "a material with AudioLink off follows none");
    }

    #[test]
    fn an_exporter_file_leaves_inactive_nodes_and_disabled_renderers_undrawn() {
        let drawn = |bytes: Vec<u8>| {
            let model = Model::parse(&bytes).unwrap();
            let hidden = model.hidden_at_rest();
            model.skinned().unwrap().draws.iter().filter(|draw| draw.switched.is_none_or(|node| !hidden.contains(&node))).count()
        };
        assert!(drawn(exporter_fixture()) > 0);
        assert_eq!(drawn(exporter_edited(|avatar| avatar["renderers"][0]["enabled"] = false.into())), 0, "a disabled renderer");
        let model = Model::parse(&exporter_fixture()).unwrap();
        let body = model.nodes.iter().position(|node| node.mesh.is_some()).unwrap();
        let root = std::iter::successors(Some(body), |&node| model.nodes[node].parent).last().unwrap();
        assert_ne!(root, body);
        assert_eq!(drawn(exporter_edited(|avatar| avatar["nodes"][root]["active"] = false.into())), 0, "under an inactive ancestor");
    }

    #[test]
    fn an_exporter_file_poses_its_humanoid_from_the_t_pose_whatever_rest_its_nodes_hold() {
        let posed = |bytes: Vec<u8>| {
            let model = Model::parse(&bytes).unwrap();
            let hand = model.humanoid.get("leftHand").unwrap();
            (model.rest().rotations[hand], model.worlds(&model.pose(&model.standing()))[hand])
        };
        let (json, _) = avatar_core::glb::parts(&exporter_fixture()).unwrap();
        let humanoid = &json["extensions"][EXPORTER]["humanoid"];
        let hand = humanoid["bones"]["LeftHand"]["node"].as_u64().unwrap() as usize;
        let skeleton = humanoid["skeleton"].as_array().unwrap().iter().find(|bone| bone["node"] == hand).unwrap();
        let t_pose = Quat::from_array(floats(&skeleton["rotation"], [0.0; 4]));
        assert!(t_pose.angle_between(Quat::from_array(floats(&json["nodes"][hand]["rotation"], [0.0, 0.0, 0.0, 1.0]))) > 0.1, "the fixture's hand rests off its T-pose");
        let (rest, standing) = posed(exporter_fixture());
        assert!(rest.abs_diff_eq(t_pose, 1e-6), "the hand rests in its T-pose");
        let (_, turned) = posed(exporter_gltf_edited(|json| json["nodes"][hand]["rotation"] = serde_json::json!([0.0, 0.5, 0.0, 0.8660254])));
        assert!(turned.abs_diff_eq(standing, 1e-5), "a file holding its hand at another rest stands it where the T-pose does");
    }

    #[test]
    fn an_exporter_file_rests_as_its_evaluator_draws_it_standing() {
        let bytes = exporter_fixture();
        let (file, core) = Model::worn(&bytes).unwrap();
        let mut core = core.unwrap().build().unwrap();
        let standing = file.pose_spread(&file.standing(), 0.0);
        let (mut drawn, mut hidden) = (standing.clone(), HashSet::new());
        for _ in 0..crate::SETTLE {
            drawn.clone_from(&standing);
            core.step(&file, &mut drawn, Mat4::IDENTITY, &[], 0.0, 0.0, crate::DELTA, &mut hidden);
        }
        let model = Model::standing_drawn(&bytes).unwrap();
        let (rest, at_file) = (model.rest(), file.rest());
        let same = |a: &Pose, b: &Pose, node: usize| a.rotations[node].abs_diff_eq(b.rotations[node], 1e-5) && a.translations[node].abs_diff_eq(b.translations[node], 1e-5) && a.scales[node].abs_diff_eq(b.scales[node], 1e-5);
        let (posed, unposed): (Vec<usize>, Vec<usize>) = (0..model.nodes.len()).partition(|node| core.posed().contains(node));
        assert!(unposed.iter().any(|&node| !same(&rest, &at_file, node)), "the fixture's evaluator holds a node off the file's rest");
        for node in unposed {
            assert!(same(&rest, &drawn, node), "node {node} rests where the host draws it");
        }
        for node in posed {
            assert!(same(&rest, &at_file, node), "humanoid node {node} keeps its T-pose rest");
        }
        assert_eq!(rest.weights, drawn.weights);
        let meshes: HashSet<usize> = hidden.into_iter().filter(|&node| model.nodes[node].mesh.is_some()).collect();
        assert_eq!(model.hidden_at_rest(), meshes);
    }
}
