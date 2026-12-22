use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use super::Image;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Button,
    Toggle,
    Submenu,
    Radial,
    TwoAxis,
    FourAxis,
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

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mapping {
    /// The normal against the view, held upright.
    Normal,
    /// The reflected view against the world's axes.
    Reflection,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HueShift {
    pub shift: f32,
    pub space: f32,
    pub select: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Circle {
    pub border: f32,
    pub blur: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Matcap {
    pub texture: Option<u32>,
    pub mode: Mapping,
    pub border: f32,
    pub color: [f32; 4],
    pub intensity: f32,
    pub base_mix: f32,
    pub replace: f32,
    pub multiply: f32,
    pub add: f32,
    pub screen: f32,
    pub mixed: f32,
    pub light_add: f32,
    pub emission: f32,
    pub light_mask: f32,
    pub hue: Option<HueShift>,
    pub circle: Option<Circle>,
    /// The slot in `Look::themes` of the Poiyomi global theme colour its colour is, where it is one.
    pub theme: Option<usize>,
}

/// Poiyomi's decal Color Blend Modes, numbered as its `_DecalBlendType`; any other number its shader draws black.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DecalBlend {
    Replace = 0,
    Darken = 1,
    Multiply = 2,
    Lighten = 5,
    Screen = 6,
    Subtract = 7,
    Add = 8,
    Overlay = 9,
    Mixed = 20,
}

impl TryFrom<u8> for DecalBlend {
    type Error = String;

    fn try_from(number: u8) -> Result<Self, String> {
        use DecalBlend::*;
        Ok(match number {
            0 => Replace,
            1 => Darken,
            2 => Multiply,
            5 => Lighten,
            6 => Screen,
            7 => Subtract,
            8 => Add,
            9 => Overlay,
            20 => Mixed,
            _ => return Err(format!("no decal blend mode {number}")),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Decal {
    pub alpha: f32,
    pub intensity: f32,
    pub color_blend: DecalBlend,
    /// Its place in `Looks::decals`, not a glTF image index.
    pub image: usize,
    /// Set where a clip turns the decal's hue, so its image holds it unturned.
    pub hue: Option<HueShift>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Emission {
    pub color: [f32; 3],
    pub strength: f32,
    pub hue: f32,
    pub shifts_hue: bool,
    /// The slot in `Look::themes` of the Poiyomi global theme colour it glows in, where it glows in one.
    pub theme: Option<usize>,
}

/// A Poiyomi global theme colour an emission or matcap is drawn in: `hsv`, its colour's hue, saturation and value in
/// linear light below its `exposure`, and the offsets it rests at, which the `Theme*` fields of its slot move. The hue
/// also turns `speed` times every twenty seconds.
#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    pub hsv: [f32; 3],
    pub exposure: f32,
    pub hue: f32,
    pub saturation: f32,
    pub value: f32,
    pub speed: f32,
}

/// Poiyomi's clear coat: a dielectric layer over the material whose highlight of the main light and reflection of its
/// surroundings add to its light.
#[derive(Clone, Debug, PartialEq)]
pub struct ClearCoat {
    pub strength: f32,
    pub smoothness: f32,
    pub reflection: f32,
    pub specular: f32,
    /// How far the reflection takes Poiyomi's Fresnel up to 9.1, which `fresnel_strength` replaces.
    pub fresnel: f32,
    /// Poiyomi 9.2's Fresnel strength; a coat with one draws its reflection as 9.2 does, blurred by the roughness its
    /// antialiasing widens. None is a shader up to 9.1.
    pub fresnel_strength: Option<f32>,
    /// The light below which 9.2 dims the reflection where it is seen at a glance; 0 never dims it.
    pub exposure_occlusion: f32,
    pub specular_tint: [f32; 3],
    pub reflection_tint: [f32; 3],
    pub st: [f32; 4],
    pub inverts: [bool; 4],
    pub gsaa: [f32; 2],
    /// Its place in `Looks::clearcoat_maps`, read through the mesh's second UV; a place past the maps reads as none.
    pub map: Option<usize>,
    /// Its place in `Looks::cubes`, the cubemap it reflects where the scene has no reflection probe; none, or
    /// a place past them, reflects the cube Unity hands a material that names none.
    pub fallback: Option<usize>,
    /// Whether the fallback's reflection is lit as the material's albedo is.
    pub lit_fallback: bool,
}

/// Poiyomi's Reflections & Specular: the main light's highlight and the surroundings' reflection of a surface
/// `levels` metallic, smooth, reflecting and highlighted, each scaled by its map's channel where the material has one
/// (`OwnLook::brdf_map`) and then inverted where `inverts` says, added to its light under its ambient occlusion
/// (`OwnLook::module_masks`' green).
#[derive(Clone, Debug, PartialEq)]
pub struct Brdf {
    pub levels: [f32; 4],
    pub inverts: [bool; 4],
    pub specular_tint: [f32; 3],
    pub reflection_tint: [f32; 3],
    /// Filament's geometric specular antialiasing's variance and threshold, where it is on.
    pub gsaa: Option<[f32; 2]>,
    /// Its place in `Looks::cubes`, the cubemap it reflects where the scene's own is under two texels or
    /// `reflects_scene` is off; none reflects the cube Unity hands a material that names none.
    pub cube: Option<usize>,
    /// Whether the reflection is lit as the material's albedo is.
    pub lit_cube: bool,
    /// Whether it reflects the scene's cube where the scene's holds two texels or more, as it does unless forced to
    /// its own.
    pub reflects_scene: bool,
    pub form: BrdfForm,
}

/// Which of Poiyomi's Reflections & Specular a shader draws, told apart by the properties it declares.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BrdfForm {
    /// Up to 9.1: the reflection's Fresnel rises toward the smoothness at a glance, taken `front` of the way on a
    /// face turned toward the view and `back` on one turned away.
    Fresnel { front: f32, back: f32 },
    /// 9.2 without exposure occlusion: the Fresnel rises halfway to white at a glance.
    Grazing,
    /// 9.2 with exposure occlusion, and later: as `Grazing`, with a highlight π dimmer, the reflection blurred by the
    /// roughness its antialiasing widens, and dimmed at a glance below `exposure_occlusion`'s light (0 never dims it).
    Exposed { exposure_occlusion: f32 },
}

/// Where Poiyomi's cube map is looked up, in the model's axes as the reflections are: along the view, its reflection
/// or the surface's normal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CubeDirection {
    View = 0,
    Reflection = 1,
    Normal = 2,
}

/// How Poiyomi's cube map lays its colour over the albedo.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CubeBlend {
    Replace = 0,
    Multiply = 1,
    Add = 2,
}

/// Poiyomi's cube map: `color` times the cubemap at `lod` along `direction`, laid over the albedo by `blend` at
/// `amount` and glowing by `emission`, under its mask (`OwnLook::module_masks`' red) and, by `light_mask`, the light.
#[derive(Clone, Debug, PartialEq)]
pub struct CubeMap {
    pub color: [f32; 3],
    /// Its place in `Looks::cubes`; none reads the cube Unity hands a material that names none.
    pub cube: Option<usize>,
    pub lod: f32,
    pub direction: CubeDirection,
    pub blend: CubeBlend,
    pub amount: f32,
    pub emission: f32,
    pub light_mask: f32,
}

/// How a material takes the light: by the angle it meets each light at, through its `ramp` of brightnesses over the
/// half-Lambert term from 0 to 1 where it has one (VRChat's Toon Standard), its shade lent the albedo by `shadow_tint`;
/// `Flat`, by the lights' colour alone, turning to its shade colours past the `shadow`'s border where it has one; or
/// by Poiyomi's Multilayer Math. A ramp-lit, flat or multilayer one is capped at `cap` where its shader caps it.
#[derive(Clone, Debug, PartialEq)]
pub enum Lighting {
    Lit {
        ramp: Option<Vec<f32>>,
        shadow_tint: f32,
        cap: Option<f32>,
    },
    Flat { cap: Option<f32>, shadow: Option<Shadow> },
    Multilayer { cap: Option<f32>, shadow: Multilayer },
}

/// Poiyomi's Multilayer Math. Its first layer's tint is white where its colour has no alpha. A shader that blends no
/// layer's normal steps its borders over its light map, which under an even ambient light is the half-Lambert term
/// eased in and out where `eased`; one that does steps them over the half-Lambert term itself.
#[derive(Clone, Debug, PartialEq)]
pub struct Multilayer {
    pub eased: bool,
    pub tint: [f32; 3],
    pub border: f32,
    pub blur: f32,
    pub deeper: [Option<ShadowLayer>; 2],
    pub main: f32,
    pub edge: Option<ShadowEdge>,
    pub ignore_ambient: f32,
    pub environment: f32,
    pub strength: f32,
    pub nonlinear: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShadowLayer {
    pub tint: [f32; 3],
    pub weight: f32,
    pub border: f32,
    pub blur: f32,
}

/// lilToon's shadow: past `border` (with `blur`) of the half-Lambert term the albedo turns to `Looks::shades`' first
/// colour, by `strength` under that layer's alpha.
#[derive(Clone, Debug, PartialEq)]
pub struct Shadow {
    pub border: f32,
    pub blur: f32,
    pub strength: f32,
    pub second: Option<SecondShadow>,
    pub edge: Option<ShadowEdge>,
}

/// The deeper band, past its own border, turning the first shade towards the second by `weight`.
#[derive(Clone, Debug, PartialEq)]
pub struct SecondShadow {
    pub border: f32,
    pub blur: f32,
    pub weight: f32,
}

/// A band `range` wide on the lit side of the border, tinted towards the albedo by `color`.
#[derive(Clone, Debug, PartialEq)]
pub struct ShadowEdge {
    pub color: [f32; 3],
    pub range: f32,
}

/// lilToon's rim light, added where the surface turns from the view: `color` times `strength`, towards the albedo by
/// `main` and the light by `lit`, over the fresnel term raised to `power` past `border` (with `blur`), dimmed in shadow
/// by `shadow_mask`; on back faces too only where `backface` says.
#[derive(Clone, Debug, PartialEq)]
pub struct Rim {
    pub color: [f32; 3],
    pub strength: f32,
    pub main: f32,
    pub border: f32,
    pub blur: f32,
    pub power: f32,
    pub lit: f32,
    pub shadow_mask: f32,
    pub backface: bool,
}

/// lilToon's rim shade, darkening where the surface turns from the view: the lit colour multiplied towards `color` by
/// `strength` over the fresnel term raised to `power`, above zero, past `border` (with `blur`), on both faces.
#[derive(Clone, Debug, PartialEq)]
pub struct RimShade {
    pub color: [f32; 3],
    pub strength: f32,
    pub border: f32,
    pub blur: f32,
    pub power: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    /// The material's cell of the atlas, `[x0, y0, x1, y1]` in atlas UV; each of its decals spans it corner to corner.
    pub rect: [f32; 4],
    pub decals: [Option<Decal>; 4],
    pub matcaps: [Option<Matcap>; 4],
    pub emission: Option<Emission>,
    pub lighting: Lighting,
    pub rim: Option<Rim>,
    pub rim_shade: Option<RimShade>,
    /// The global theme colours its emission and matcaps are drawn in, by slot.
    pub themes: [Option<Theme>; 4],
    pub clearcoat: Option<ClearCoat>,
    pub brdf: Option<Brdf>,
    pub cube_map: Option<CubeMap>,
    pub audio_link: Option<AudioLink>,
}

/// What a Poiyomi material does with AudioLink: its terms, and the band levels, bass to treble, it reads in their place
/// while no world sends AudioLink, where it overrides them.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioLink {
    pub terms: avatar_core::audio_link::poiyomi::Terms,
    pub overrides: Option<[f32; 4]>,
}

/// What each atlas texel's material lays over the albedo: `index`'s red channel names a texel's entry in `materials`,
/// one-based, zero or no index for none. Every layer is at its own size;
/// a clear coat map holds linear mask, smoothness, reflection and specular levels in its four channels, and a cube is a
/// cubemap's `FALLBACK_LEVELS` blur levels, each a latitude-longitude `FALLBACK_WIDTH` x `FALLBACK_LEVEL_HEIGHT` image
/// of RGBM texels, linear light as colour times alpha times `FALLBACK_RANGE`, stacked top to bottom. `shades` are
/// the first shade colours a shadowed look turns each texel to and, where some look has a second shade, the second's,
/// each spanning the atlas at its shape but carried at most as wide as the converter carries a glow map; `rim_tint`,
/// where a rim has a colour texture, the factor each texel's rim takes (white where none tints it), at the shades' size.
#[derive(Clone, Debug)]
pub struct Looks {
    pub index: Option<Image>,
    pub materials: Vec<Look>,
    pub decals: Vec<Image>,
    pub matcaps: Vec<Image>,
    pub matcap_masks: Option<Image>,
    pub emission: Option<Image>,
    pub clearcoat_maps: Vec<Image>,
    pub cubes: Vec<Image>,
    pub shades: Vec<Image>,
    pub rim_tint: Option<Image>,
}

impl Looks {
    pub fn hears(&self) -> bool {
        self.materials.iter().any(|look| look.audio_link.is_some())
    }
}

pub const FALLBACK_WIDTH: u32 = 256;
pub const FALLBACK_LEVEL_HEIGHT: u32 = 128;
pub const FALLBACK_LEVELS: u32 = 7;
pub const FALLBACK_RANGE: f32 = 128.0;

/// The value of one particle system's field a target sets: a curve's scale, a channel of its start colour or of its
/// materials' colour or emission, or which of its materials it draws with.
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
    pub parameters: HashMap<String, f32>,
}

/// What a menu control reads and sets: the core's evaluator moving the worn figure.
pub trait Parameters {
    fn get(&self, name: &str) -> f32;
    fn set(&mut self, name: &str, value: f32);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_decal_names_one_of_poiyomis_blend_modes() {
        assert_eq!(DecalBlend::try_from(20), Ok(DecalBlend::Mixed));
        assert!(DecalBlend::try_from(3).is_err(), "a number Poiyomi draws black is refused");
    }
}
