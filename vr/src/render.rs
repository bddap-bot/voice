use ash::vk::{self, Handle};
use glam::{Mat3, Mat4, Quat, Vec3, Vec4};

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::vrm::expressions::{BrdfForm, FALLBACK_LEVEL_HEIGHT, FALLBACK_LEVELS, FALLBACK_RANGE, FALLBACK_WIDTH};
use crate::vrm::particles::{Blend, Instance, Mode, Particles};
use crate::vrm::{Alpha, Cull, Features, Model, OutlineWidth, Skinned, Vertex};
use crate::vulkan::{vk_error, Gpu};

pub const FORMAT: vk::Format = vk::Format::R8G8B8A8_SRGB;
const DEPTH: vk::Format = vk::Format::D32_SFLOAT;
const RING: usize = 3;
const NEAR: f32 = 0.01;
pub const PAGE_HEIGHT: f32 = 2.7;
const FAR: f32 = 10.0;
/// Samples per pixel, resolved into the overlay's texture: one sample breaks outlines thinner than a texel into dots.
const SAMPLES: vk::SampleCountFlags = vk::SampleCountFlags::TYPE_4;
/// Pixels per radian a render with no headset is sized for: 2160 pixels across a 110° field.
pub const OFF_HEADSET_DENSITY: f32 = 2160.0 / (110.0 * std::f32::consts::PI / 180.0);
/// The widest anisotropic filtering the avatar's textures take: on the Frame 16x cost about 0.3 ms a frame more than 4x.
const ANISOTROPY: f32 = 4.0;
/// The closest a window is seen from: the puppet held up on the hand.
pub const NEAREST: f32 = 0.35;

/// The most one decal page takes with its mipmaps, unless one decal alone takes more: drivers refuse a single allocation of a
/// whole avatar's decals.
const PAGE_BYTES: u64 = 512 << 20;

/// A WGSL shader parsed and validated once, compiled to SPIR-V for each set of override constants it is used with.
struct Shader {
    module: naga::Module,
    info: naga::valid::ModuleInfo,
}

impl Shader {
    fn parse(text: &str) -> Shader {
        let module = naga::front::wgsl::parse_str(text).unwrap_or_else(|error| panic!("{}", error.emit_to_string(text)));
        let info = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::PUSH_CONSTANT).validate(&module).unwrap_or_else(|error| panic!("{error:?}"));
        Shader { module, info }
    }

    fn spirv(&self, stage: naga::ShaderStage, entry: &str, constants: &naga::back::PipelineConstants) -> Result<Vec<u32>, String> {
        let (module, info) = naga::back::pipeline_constants::process_overrides(&self.module, &self.info, Some((stage, entry)), constants).map_err(|error| format!("{entry}: {error:?}"))?;
        let options = naga::back::spv::Options { flags: naga::back::spv::Options::default().flags - naga::back::spv::WriterFlags::ADJUST_COORDINATE_SPACE, ..Default::default() };
        let pipeline = naga::back::spv::PipelineOptions { shader_stage: stage, entry_point: entry.into() };
        naga::back::spv::write_vec(&module, &info, &options, Some(&pipeline)).map_err(|error| format!("{entry}: {error:?}"))
    }

    /// The length of the binding array `name`.
    fn binding_array(&self, name: &str) -> usize {
        self.module.global_variables.iter().find(|(_, global)| global.name.as_deref() == Some(name)).map(|(_, global)| match self.module.types[global.ty].inner {
            naga::TypeInner::BindingArray { size: naga::ArraySize::Constant(size), .. } => size.get() as usize,
            _ => panic!("{name} is not a binding array of a fixed size"),
        }).unwrap_or_else(|| panic!("the shader has no {name}"))
    }
}

static AVATAR_SHADER: std::sync::LazyLock<std::sync::Arc<Shader>> = std::sync::LazyLock::new(|| std::sync::Arc::new(Lights::PAGE.shader()));
static PARTICLE_SHADER: std::sync::LazyLock<Shader> = std::sync::LazyLock::new(|| Shader::parse(include_str!("../shaders/particles.wgsl")));
static DECAL_PAGES: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| AVATAR_SHADER.binding_array("decal_pages"));

/// The override constants a figure pipeline's shaders are compiled with.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
struct Shading {
    pages: usize,
    features: Features,
    untinted: bool,
    outline_unlit: bool,
    own_look: bool,
}

impl Shading {
    fn constants(self) -> naga::back::PipelineConstants {
        let Shading { pages, features, untinted, outline_unlit, own_look } = self;
        [
            ("decal_pages_used", pages as f64),
            ("decal_slots", features.decals as f64),
            ("matcap_slots", features.matcaps as f64),
            ("shadow_reached", features.shadow as u8 as f64),
            ("second_shadow_reached", features.second_shadow as u8 as f64),
            ("rim_reached", features.rim as u8 as f64),
            ("rim_shade_reached", features.rim_shade as u8 as f64),
            ("emission_reached", features.emission as u8 as f64),
            ("audio_link_reached", features.audio_link as u8 as f64),
            ("flat_reached", features.flat as u8 as f64),
            ("ramp_reached", features.ramp as u8 as f64),
            ("multilayer_reached", features.multilayer as u8 as f64),
            ("untinted_reached", untinted as u8 as f64),
            ("brdf_reached", features.brdf as u8 as f64),
            ("cube_map_reached", features.cube_map as u8 as f64),
            ("outline_unlit", outline_unlit as u8 as f64),
            ("own_look", own_look as u8 as f64),
        ].into_iter().map(|(name, value)| (name.to_owned(), value)).collect()
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Push {
    material: u32,
    outline: u32,
    eye: u32,
}

/// What a drawing reads that changes from frame to frame, kept out of its recorded commands so that a target whose
/// draws are unchanged submits the commands it recorded before.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Frame {
    eyes: [Eye; 2],
    /// The rotation from the space the figure is placed in back to its model space, where a clear coat's fallback is
    /// looked up.
    model: [f32; 4],
    outline_scale: f32,
    /// Seconds the figure's expressions have run, wrapped at THEME_WRAP, which turns a theme colour's hue at its speed.
    seconds: f32,
    pad: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Eye {
    view_projection: [f32; 16],
    camera: [f32; 3],
    focal: f32,
}

/// The seconds a figure has shown wrap at this before the shader reads them as an f32, which past a day would step them
/// too coarsely to turn a theme colour's hue; a whole turn at any speed in thousandths.
const THEME_WRAP: f64 = 20_000.0;

#[repr(C)]
#[derive(Clone, Copy)]
struct ParticlePush {
    view_projection: [f32; 16],
    eye: [f32; 3],
    now: f32,
    right: [f32; 3],
    system: u32,
    up: [f32; 3],
    focal: f32,
}

/// One particle system's values the shader reads, in `particles.wgsl`'s `System` layout.
#[repr(C)]
#[derive(Clone, Copy)]
struct SystemData {
    emitter: [f32; 16],
    tint: [f32; 4],
    emission: [f32; 3],
    cutoff: f32,
    uv: [f32; 4],
    pivot: [f32; 3],
    length_scale: f32,
    speed_ranges: [f32; 4],
    velocity_scale: f32,
    noise_frequency: f32,
    damping: f32,
    flags: u32,
    mode: u32,
    align: u32,
    blend: u32,
    max_size: f32,
}

/// The view's right and up axes in the space `view_projection` maps from, and its focal length up: a perspective's
/// clip x runs along the view's right and its w against the view's forward.
fn view_axes(view_projection: Mat4) -> (Vec3, Vec3, f32) {
    let ahead = view_projection.row(3).truncate();
    let back = -ahead.normalize();
    let across = view_projection.row(0).truncate();
    let right = (across - across.dot(back) * back).normalize();
    let up = back.cross(right);
    (right, up, view_projection.row(1).truncate().dot(up).abs() / ahead.length())
}

/// Where the eye whose view and projection make `view_projection` sits: the point every clip coordinate but depth
/// leaves at zero.
fn camera(view_projection: Mat4) -> Vec3 {
    let rows = view_projection.transpose();
    let solve = Mat3::from_cols(rows.x_axis.truncate(), rows.y_axis.truncate(), rows.w_axis.truncate()).transpose();
    solve.inverse() * -Vec3::new(rows.x_axis.w, rows.y_axis.w, rows.w_axis.w)
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MatcapData {
    color: [f32; 4],
    hue: [f32; 4],
    texture: i32,
    reflection: u32,
    on: u32,
    circled: u32,
    border: f32,
    intensity: f32,
    base_mix: f32,
    light_mask: f32,
    replace: f32,
    multiply: f32,
    add: f32,
    screen: f32,
    mixed: f32,
    light_add: f32,
    emission: f32,
    circle_border: f32,
    circle_blur: f32,
    theme: i32,
    pad: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CoatData {
    levels: [f32; 4],
    inverts: [f32; 4],
    st: [f32; 4],
    specular_tint: [f32; 3],
    fresnel: f32,
    reflection_tint: [f32; 3],
    map: i32,
    gsaa: [f32; 2],
    on: u32,
    fallback: i32,
    lit_fallback: u32,
    fresnel_strength: f32,
    exposure_occlusion: f32,
    has_fresnel_strength: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BrdfData {
    levels: [f32; 4],
    inverts: [f32; 4],
    specular_tint: [f32; 3],
    lit_cube: u32,
    reflection_tint: [f32; 3],
    cube: i32,
    gsaa: [f32; 2],
    on: u32,
    gsaa_on: u32,
    fresnel: [f32; 2],
    form: u32,
    exposure_occlusion: f32,
}

// avatar.wgsl's BRDF_FRESNEL, BRDF_GRAZING and BRDF_EXPOSED.
fn brdf_form(form: BrdfForm) -> (u32, [f32; 2], f32) {
    match form {
        BrdfForm::Fresnel { front, back } => (0, [front, back], 0.0),
        BrdfForm::Grazing => (1, [0.0; 2], 0.0),
        BrdfForm::Exposed { exposure_occlusion } => (2, [0.0; 2], exposure_occlusion),
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CubeMapData {
    color: [f32; 3],
    lod: f32,
    direction: u32,
    blend: u32,
    amount: f32,
    emission: f32,
    light_mask: f32,
    cube: i32,
    on: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LookData {
    decal: [f32; 4],
    intensity: [f32; 4],
    blend: [f32; 4],
    rect: [f32; 4],
    page: [i32; 4],
    layer: [u32; 4],
    decal_hue: [[f32; 4]; 4],
    emission_color: [f32; 3],
    emission_strength: f32,
    emission_hue: f32,
    shifts_hue: f32,
    flat: u32,
    light_cap: f32,
    /// Each global theme colour the look's emission or matcaps are drawn in, by slot.
    themes: [ThemeData; 4],
    /// The slot of the theme colour the emission is drawn in, or -1 for its own colour.
    emission_theme: i32,
    shadowed: u32,
    shadow_border: f32,
    shadow_blur: f32,
    shadow_strength: f32,
    second_border: f32,
    second_blur: f32,
    second_weight: f32,
    edge_color: [f32; 3],
    edge_range: f32,
    rim_color: [f32; 3],
    rim_strength: f32,
    rim_main: f32,
    rim_border: f32,
    rim_blur: f32,
    rim_power: f32,
    rim_lit: f32,
    rim_shadow_mask: f32,
    /// Whether the rim draws on back faces.
    rim_backface: u32,
    /// The layer of the toon layers holding the rim tint, or -1 for none.
    rim_tint_layer: i32,
    rim_shade_color: [f32; 3],
    rim_shade_strength: f32,
    rim_shade_border: f32,
    rim_shade_blur: f32,
    rim_shade_power: f32,
    rim_shade_pad: f32,
    matcaps: [MatcapData; 4],
    ramp: [[f32; 4]; RAMP / 4],
    ramped: u32,
    shadow_tint: f32,
    light_add: f32,
    brightness: f32,
    coat: CoatData,
    brdf: BrdfData,
    cube_map: CubeMapData,
    heard: HeardData,
    multilayer: MultilayerData,
}

/// Each layer's tint and weight in `tints`, the first's weight unread.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MultilayerData {
    tints: [[f32; 4]; 3],
    edge: [f32; 3],
    edge_range: f32,
    borders: [f32; 3],
    main: f32,
    blurs: [f32; 3],
    strength: f32,
    ignore_ambient: f32,
    environment: f32,
    nonlinear: u32,
    on: u32,
    eased: u32,
    pad: [u32; 3],
}

fn multilayer_data(shadow: &crate::vrm::expressions::Multilayer) -> MultilayerData {
    let [second, third] = shadow.deeper.each_ref().map(Option::as_ref);
    let tint = |layer: Option<&crate::vrm::expressions::ShadowLayer>| layer.map_or([0.0; 4], |layer| [layer.tint[0], layer.tint[1], layer.tint[2], layer.weight]);
    let [t0, t1, t2] = shadow.tint;
    MultilayerData {
        tints: [[t0, t1, t2, 1.0], tint(second), tint(third)],
        edge: shadow.edge.as_ref().map_or([0.0; 3], |edge| edge.color),
        edge_range: shadow.edge.as_ref().map_or(0.0, |edge| edge.range),
        borders: [shadow.border, second.map_or(0.0, |layer| layer.border), third.map_or(0.0, |layer| layer.border)],
        main: shadow.main,
        blurs: [shadow.blur, second.map_or(0.0, |layer| layer.blur), third.map_or(0.0, |layer| layer.blur)],
        strength: shadow.strength,
        ignore_ambient: shadow.ignore_ambient,
        environment: shadow.environment,
        nonlinear: shadow.nonlinear as u32,
        on: 1,
        eased: shadow.eased as u32,
        pad: [0; 3],
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TermData {
    range: [f32; 2],
    band: u32,
    present: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CenterOutData {
    range: [f32; 2],
    size: f32,
    duration: f32,
    band: u32,
    present: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct HeardData {
    bands: [u32; 4],
    volume: u32,
    toggle: f32,
    overridden: u32,
    pad: u32,
    overrides: [f32; 4],
    add: TermData,
    multiply: TermData,
    center_out: CenterOutData,
    matcap_alpha: [TermData; 4],
    matcap_emission: [TermData; 4],
    matcap_intensity: [TermData; 4],
    end: [u32; 2],
}

/// The texel `poiyomi::level` reads `band` at through `smoothing`.
fn level_texel(band: avatar_core::audio_link::poiyomi::Band, smoothing: f32) -> u32 {
    use avatar_core::audio_link::{poiyomi::Band, FILTERED, VU, WIDTH};
    let (column, row) = match band {
        Band::Volume => VU,
        _ if smoothing == 0.0 => (0, band as usize),
        _ => ((((1.0 - smoothing) * 15.95) as usize).min(15), FILTERED.1 + band as usize),
    };
    (row * WIDTH + column) as u32
}

fn heard_data(heard: &crate::vrm::expressions::AudioLink) -> HeardData {
    use avatar_core::audio_link::poiyomi::{Band, Matcap, Term};
    let terms = &heard.terms;
    let term = |term: Option<&Term>| term.map_or_else(TermData::default, |term| TermData { range: term.range, band: term.band as u32, present: 1 });
    let matcaps = |part: fn(&Matcap) -> Option<&Term>| std::array::from_fn(|slot| term(terms.matcaps[slot].as_ref().and_then(part)));
    let emission = terms.emission.as_ref();
    HeardData {
        bands: [Band::Bass, Band::LowMid, Band::HighMid, Band::Treble].map(|band| level_texel(band, terms.smoothing[band as usize])),
        volume: level_texel(Band::Volume, 0.0),
        toggle: terms.anim_toggle,
        overridden: heard.overrides.is_some() as u32,
        overrides: heard.overrides.unwrap_or_default(),
        add: term(emission.and_then(|emission| emission.add.as_ref())),
        multiply: term(emission.and_then(|emission| emission.multiply.as_ref())),
        center_out: emission.and_then(|emission| emission.center_out.as_ref()).map_or_else(CenterOutData::default, |center| CenterOutData { range: center.range, size: center.size, duration: center.duration, band: center.band as u32, present: 1 }),
        matcap_alpha: matcaps(|matcap| matcap.alpha_add.as_ref()),
        matcap_emission: matcaps(|matcap| matcap.emission_add.as_ref()),
        matcap_intensity: matcaps(|matcap| matcap.intensity_add.as_ref()),
        ..HeardData::default()
    }
}

const _: () = assert!(avatar_core::audio_link::WIDTH == 128 && avatar_core::audio_link::TEXELS == 4096, "avatar.wgsl's AudioLinkTexture");
const _: () = assert!(crate::audio::RATE == avatar_core::audio_link::RATE, "AudioLink's bins and time constants assume its rate");
const _: () = assert!(std::mem::size_of::<HeardData>() % 16 == 0 && std::mem::offset_of!(LookData, heard) % 16 == 0 && std::mem::offset_of!(HeardData, overrides) == 32 && std::mem::offset_of!(HeardData, matcap_alpha) == 104);
const _: () = assert!(std::mem::size_of::<MultilayerData>() == 128 && std::mem::offset_of!(LookData, multilayer) % 16 == 0);
const _: () = assert!(std::mem::size_of::<LookData>() % 16 == 0 && std::mem::offset_of!(LookData, edge_color) % 16 == 0 && std::mem::offset_of!(LookData, rim_color) % 16 == 0 && std::mem::offset_of!(LookData, matcaps) % 16 == 0 && std::mem::offset_of!(LookData, coat) % 16 == 0 && std::mem::offset_of!(CoatData, gsaa) % 8 == 0 && std::mem::offset_of!(LookData, brdf) % 16 == 0 && std::mem::offset_of!(LookData, cube_map) % 16 == 0 && std::mem::size_of::<BrdfData>() == 96 && std::mem::size_of::<CubeMapData>() == 48);

/// The points a ramp-lit look's ramp is held at, as many as the avatar shader reads.
const RAMP: usize = 16;

/// The look's ramp at RAMP evenly spaced points, read linearly between its own.
fn ramp_points(ramp: &[f32]) -> [[f32; 4]; RAMP / 4] {
    let mut out = [[1.0; 4]; RAMP / 4];
    if ramp.len() < 2 {
        return out;
    }
    for i in 0..RAMP {
        let at = i as f32 * (ramp.len() - 1) as f32 / (RAMP - 1) as f32;
        let (low, high) = (ramp[at.floor() as usize], ramp[at.ceil() as usize]);
        out[i / 4][i % 4] = low + (high - low) * at.fract();
    }
    out
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ThemeData {
    offsets: [f32; 4],
    hsv: [f32; 3],
    exposure: f32,
}

fn look_data(look: &crate::vrm::expressions::Look, places: &[Place], rim_tint_layer: i32) -> LookData {
    use crate::vrm::expressions::{Lighting, Mapping};
    let decal = |value: fn(&crate::vrm::expressions::Decal) -> f32| look.decals.each_ref().map(|decal| decal.as_ref().map_or(0.0, value));
    let emission = look.emission.as_ref();
    let shadow = match &look.lighting {
        Lighting::Flat { shadow, .. } => shadow.as_ref(),
        Lighting::Lit { .. } | Lighting::Multilayer { .. } => None,
    };
    let second = shadow.and_then(|shadow| shadow.second.as_ref());
    let edge = shadow.and_then(|shadow| shadow.edge.as_ref());
    let rim = look.rim.as_ref();
    let rim_shade = look.rim_shade.as_ref();
    let features = Features::of(look);
    LookData {
        decal: decal(|decal| decal.alpha),
        intensity: decal(|decal| decal.intensity),
        blend: decal(|decal| decal.color_blend as u8 as f32),
        rect: look.rect,
        page: look.decals.each_ref().map(|decal| decal.as_ref().map_or(-1, |decal| places[decal.image].page as i32)),
        layer: look.decals.each_ref().map(|decal| decal.as_ref().map_or(0, |decal| places[decal.image].layer)),
        decal_hue: look.decals.each_ref().map(|decal| decal.as_ref().and_then(|decal| decal.hue.as_ref()).map_or([0.0; 4], |hue| [hue.shift, hue.space, hue.select, 1.0])),
        emission_color: emission.map_or([0.0; 3], |emission| emission.color),
        emission_strength: emission.map_or(0.0, |emission| emission.strength),
        emission_hue: emission.map_or(0.0, |emission| emission.hue),
        shifts_hue: emission.is_some_and(|emission| emission.shifts_hue) as u32 as f32,
        themes: look.themes.each_ref().map(|theme| theme.as_ref().map_or_else(ThemeData::default, |theme| ThemeData { offsets: [theme.hue, theme.saturation, theme.value, theme.speed], hsv: theme.hsv, exposure: theme.exposure })),
        emission_theme: emission.and_then(|emission| emission.theme).map_or(-1, |slot| slot as i32),
        flat: features.flat as u32,
        light_cap: match look.lighting {
            Lighting::Flat { cap: Some(cap), .. } | Lighting::Lit { ramp: Some(_), cap: Some(cap), .. } | Lighting::Multilayer { cap: Some(cap), .. } => cap,
            _ => f32::MAX,
        },
        ramp: match &look.lighting {
            Lighting::Lit { ramp: Some(ramp), .. } => ramp_points(ramp),
            _ => [[1.0; 4]; RAMP / 4],
        },
        ramped: features.ramp as u32,
        shadow_tint: match look.lighting {
            Lighting::Lit { shadow_tint, .. } => shadow_tint,
            _ => 0.0,
        },
        light_add: 0.0,
        brightness: 1.0,
        shadowed: features.shadow as u32,
        shadow_border: shadow.map_or(0.0, |shadow| shadow.border),
        shadow_blur: shadow.map_or(0.0, |shadow| shadow.blur),
        shadow_strength: shadow.map_or(0.0, |shadow| shadow.strength),
        second_border: second.map_or(0.0, |second| second.border),
        second_blur: second.map_or(0.0, |second| second.blur),
        second_weight: second.map_or(0.0, |second| second.weight),
        edge_color: edge.map_or([0.0; 3], |edge| edge.color),
        edge_range: edge.map_or(0.0, |edge| edge.range),
        rim_color: rim.map_or([0.0; 3], |rim| rim.color),
        rim_strength: rim.map_or(0.0, |rim| rim.strength),
        rim_main: rim.map_or(0.0, |rim| rim.main),
        rim_border: rim.map_or(0.0, |rim| rim.border),
        rim_blur: rim.map_or(0.0, |rim| rim.blur),
        rim_power: rim.map_or(0.0, |rim| rim.power),
        rim_lit: rim.map_or(0.0, |rim| rim.lit),
        rim_shadow_mask: rim.map_or(0.0, |rim| rim.shadow_mask),
        rim_backface: rim.is_some_and(|rim| rim.backface) as u32,
        rim_tint_layer,
        rim_shade_color: rim_shade.map_or([1.0; 3], |shade| shade.color),
        rim_shade_strength: rim_shade.map_or(0.0, |shade| shade.strength),
        rim_shade_border: rim_shade.map_or(0.0, |shade| shade.border),
        rim_shade_blur: rim_shade.map_or(0.0, |shade| shade.blur),
        rim_shade_power: rim_shade.map_or(1.0, |shade| shade.power),
        rim_shade_pad: 0.0,
        matcaps: look.matcaps.each_ref().map(|matcap| matcap.as_ref().map_or_else(MatcapData::default, |m| MatcapData {
            color: m.color,
            hue: m.hue.as_ref().map_or([0.0; 4], |hue| [hue.shift, hue.space, hue.select, 1.0]),
            texture: m.texture.map_or(-1, |texture| texture as i32),
            reflection: (m.mode == Mapping::Reflection) as u32,
            on: 1,
            circled: m.circle.is_some() as u32,
            border: m.border,
            intensity: m.intensity,
            base_mix: m.base_mix,
            light_mask: m.light_mask,
            replace: m.replace,
            multiply: m.multiply,
            add: m.add,
            screen: m.screen,
            mixed: m.mixed,
            light_add: m.light_add,
            emission: m.emission,
            circle_border: m.circle.as_ref().map_or(0.0, |circle| circle.border),
            circle_blur: m.circle.as_ref().map_or(0.0, |circle| circle.blur),
            theme: m.theme.map_or(-1, |slot| slot as i32),
            pad: [0.0; 2],
        })),
        coat: look.clearcoat.as_ref().map_or_else(CoatData::default, |coat| CoatData {
            levels: [coat.strength, coat.smoothness, coat.reflection, coat.specular],
            inverts: coat.inverts.map(|invert| invert as u32 as f32),
            st: coat.st,
            specular_tint: coat.specular_tint,
            fresnel: coat.fresnel,
            reflection_tint: coat.reflection_tint,
            map: coat.map.map_or(-1, |map| map as i32),
            gsaa: coat.gsaa,
            on: 1,
            fallback: coat.fallback.map_or(-1, |fallback| fallback as i32),
            lit_fallback: coat.lit_fallback as u32,
            fresnel_strength: coat.fresnel_strength.unwrap_or_default(),
            exposure_occlusion: coat.exposure_occlusion,
            has_fresnel_strength: coat.fresnel_strength.is_some() as u32,
        }),
        brdf: look.brdf.as_ref().map_or_else(BrdfData::default, |brdf| {
            let (form, fresnel, exposure_occlusion) = brdf_form(brdf.form);
            BrdfData {
                levels: brdf.levels,
                inverts: brdf.inverts.map(|invert| invert as u32 as f32),
                specular_tint: brdf.specular_tint,
                lit_cube: brdf.lit_cube as u32,
                reflection_tint: brdf.reflection_tint,
                cube: brdf.cube.map_or(-1, |cube| cube as i32),
                gsaa: brdf.gsaa.unwrap_or_default(),
                on: 1,
                gsaa_on: brdf.gsaa.is_some() as u32,
                fresnel,
                form,
                exposure_occlusion,
            }
        }),
        cube_map: look.cube_map.as_ref().map_or_else(CubeMapData::default, |cube| CubeMapData {
            color: cube.color,
            lod: cube.lod,
            direction: cube.direction as u32,
            blend: cube.blend as u32,
            amount: cube.amount,
            emission: cube.emission,
            light_mask: cube.light_mask,
            cube: cube.cube.map_or(-1, |cube| cube as i32),
            on: 1,
            pad: 0,
        }),
        heard: look.audio_link.as_ref().map_or_else(HeardData::default, heard_data),
        multilayer: match &look.lighting {
            Lighting::Multilayer { shadow, .. } => multilayer_data(shadow),
            _ => MultilayerData::default(),
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Place {
    page: usize,
    layer: u32,
}

/// Every Vulkan device takes at least this many layers in one image.
const PAGE_LAYERS: u64 = 256;

fn decal_pages(decals: &[crate::vrm::Image]) -> (Vec<Vec<usize>>, Vec<Place>) {
    let mut sizes: std::collections::BTreeMap<(u32, u32), Vec<usize>> = Default::default();
    for (at, decal) in decals.iter().enumerate() {
        sizes.entry((decal.width, decal.height)).or_default().push(at);
    }
    let mut pages = Vec::new();
    let mut places = vec![Place { page: 0, layer: 0 }; decals.len()];
    for ((width, height), same) in sizes {
        let layer = width as u64 * height as u64 * 4 * 4 / 3;
        for page in same.chunks((PAGE_BYTES / layer).clamp(1, PAGE_LAYERS) as usize) {
            for (layer, &at) in page.iter().enumerate() {
                places[at] = Place { page: pages.len(), layer: layer as u32 };
            }
            pages.push(page.to_vec());
        }
    }
    (pages, places)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MaterialData {
    base: [f32; 4],
    shade: [f32; 3],
    blend: f32,
    shading_shift: f32,
    shading_toony: f32,
    cutoff: f32,
    equalization: f32,
    outline_color: [f32; 3],
    outline_lighting_mix: f32,
    outline_width: f32,
    outline_screen: f32,
    outline_layered: f32,
    look: u32,
    alpha_add: f32,
    _pad: [f32; 3],
}

const _: () = assert!(std::mem::size_of::<MaterialData>() == 96 && std::mem::offset_of!(MaterialData, alpha_add) == 80, "the shader's Material layout");

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PipelineKey {
    blend: bool,
    cull: Cull,
    depth_write: bool,
    pass: Pass,
    shading: Shading,
}

/// How a draw meets the depth buffer. A fragment shader that may discard is shaded before its depth test, so only the
/// depth pass and outline hulls discard, and a depth-writing surface is shaded only where it is the nearest.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Pass {
    /// Lays down the depth of what passes the alpha test, before anything is shaded.
    Depth,
    /// Shades where the depth pass left this surface's own depth. An alpha-tested surface still discards here, where
    /// another surface coplanar with its holes left that depth; with depth writes off a discard keeps the early test.
    Equal { cutout: bool },
    /// Shades whatever passes the depth test: a blended surface, whose cutoff is zero.
    Shade,
    /// Shades what passes the alpha test: an outline hull, or an alpha-tested surface that writes no depth.
    Cutout,
}

/// Texels across one eye's image of a window `width` metres wide seen from `distance` on a display of `density` pixels per radian: the compositor samples a window without mipmaps, so a denser image aliases.
pub fn eye_texels(density: f32, width: f32, distance: f32) -> u32 {
    (density * width / distance.max(NEAREST)).ceil() as u32
}

pub fn eye_projection(eye: Vec3, half_width: f32, half_height: f32) -> Option<Mat4> {
    if eye.z <= NEAR * 2.0 {
        return None;
    }
    let scale = NEAR / eye.z;
    let (left, right) = ((-half_width - eye.x) * scale, (half_width - eye.x) * scale);
    let (bottom, top) = ((-half_height - eye.y) * scale, (half_height - eye.y) * scale);
    let projection = Mat4::from_cols_array_2d(&[
        [2.0 * NEAR / (right - left), 0.0, 0.0, 0.0],
        [0.0, -2.0 * NEAR / (top - bottom), 0.0, 0.0],
        [(right + left) / (right - left), -(top + bottom) / (top - bottom), FAR / (NEAR - FAR), -1.0],
        [0.0, 0.0, NEAR * FAR / (NEAR - FAR), 0.0],
    ]);
    Some(projection * Mat4::from_translation(-eye))
}

struct Texture {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
}

struct Target {
    texture: Texture,
    framebuffer: vk::Framebuffer,
    commands: vk::CommandBuffer,
    fence: vk::Fence,
    frame: Buffer,
    set: vk::DescriptorSet,
    /// What `commands` were recorded to draw, as `Renderer::recording` lists it; empty when they must be recorded anew.
    recorded: Vec<u64>,
}

/// Good until `RING - 1` more drawings are submitted: the one after reuses its target and fence.
pub struct Drawing {
    gpu: Rc<Gpu>,
    fence: vk::Fence,
    texture: openvr_sys::VRVulkanTextureData_t,
}

impl Drawing {
    pub fn drawn(self) -> Result<openvr_sys::VRVulkanTextureData_t, String> {
        unsafe { self.gpu.device.wait_for_fences(&[self.fence], true, u64::MAX) }.map_err(vk_error("vkWaitForFences"))?;
        Ok(self.texture)
    }
}

struct DrawCall {
    first: u32,
    count: u32,
    set: vk::DescriptorSet,
    depth: Option<vk::Pipeline>,
    pipeline: vk::Pipeline,
    material: u32,
    outline: bool,
    switched: Option<usize>,
}

type Buffer = (vk::Buffer, vk::DeviceMemory, *mut u8);

struct SetLayout {
    layout: vk::DescriptorSetLayout,
    sizes: Vec<vk::DescriptorPoolSize>,
}

impl SetLayout {
    fn new(device: &ash::Device, bindings: &[vk::DescriptorSetLayoutBinding]) -> Result<SetLayout, String> {
        let layout = unsafe { device.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(bindings), None) }.map_err(vk_error("vkCreateDescriptorSetLayout"))?;
        let mut sizes: Vec<vk::DescriptorPoolSize> = Vec::new();
        for binding in bindings {
            match sizes.iter_mut().find(|size| size.ty == binding.descriptor_type) {
                Some(size) => size.descriptor_count += binding.descriptor_count,
                None => sizes.push(vk::DescriptorPoolSize { ty: binding.descriptor_type, descriptor_count: binding.descriptor_count }),
            }
        }
        Ok(SetLayout { layout, sizes })
    }

    fn pool(&self, device: &ash::Device, sets: u32) -> Result<vk::DescriptorPool, String> {
        let sizes: Vec<vk::DescriptorPoolSize> = self.sizes.iter().map(|size| vk::DescriptorPoolSize { descriptor_count: size.descriptor_count * sets, ..*size }).collect();
        unsafe { device.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(sets).pool_sizes(&sizes), None) }.map_err(vk_error("vkCreateDescriptorPool"))
    }
}

pub struct Renderer {
    gpu: Rc<Gpu>,
    pub eye: [u32; 2],
    /// The size it was made at, which a drawing that needs more grows past and one that fits again returns to.
    made: [u32; 2],
    targets: Vec<Target>,
    depth: Texture,
    samples: Texture,
    render_pass: vk::RenderPass,
    set_layout: SetLayout,
    frame_layout: SetLayout,
    frame_sets: vk::DescriptorPool,
    layout: vk::PipelineLayout,
    pipelines: HashMap<PipelineKey, vk::Pipeline>,
    recording: Vec<u64>,
    recordings: usize,
    sampler: vk::Sampler,
    edge_sampler: vk::Sampler,
    pub outline_scale: f32,
    next: usize,
    last: Option<(usize, u32)>,
    /// Two timestamps a target, bracketing its drawing; None where the queue keeps no time.
    timestamps: Option<vk::QueryPool>,
    timed: [bool; RING],
    pub density: Density,
    /// How long the GPU took over the last drawing it finished.
    pub drawing: Option<std::time::Duration>,
    particle_set_layout: SetLayout,
    particle_layout: vk::PipelineLayout,
    particle_pipelines: HashMap<Blend, vk::Pipeline>,
    shader: std::sync::Arc<Shader>,
}

#[derive(Clone, Copy)]
pub struct Lights {
    pub key_direction: Vec3,
    pub key_color: Vec3,
    pub rim_direction: Vec3,
    pub rim_color: Vec3,
    pub sky: Vec3,
    pub ground: Vec3,
    /// What Poiyomi's reflection and clear coat read from a fallback cube a material names none of, decoded.
    pub unassigned_reflection: Vec3,
    /// What Poiyomi's cube map reads from a cube a material names none of.
    pub unassigned_cube_map: Vec4,
}

impl Lights {
    pub const PAGE: Lights = Lights {
        key_direction: Vec3::new(0.4685, 0.7496, 0.5622),
        key_color: Vec3::new(0.987, 0.685, 0.514),
        rim_direction: Vec3::new(-0.7276, 0.4851, -0.4851),
        rim_color: Vec3::new(0.157, 0.200, 0.764),
        sky: Vec3::new(0.596, 0.681, 0.859),
        ground: Vec3::new(0.0064, 0.0048, 0.0106),
        // Avatar Workshop's reference records them, in its probe scene as in every other, as `lighting.unassigned_cube`.
        unassigned_reflection: Vec3::splat(0.216638029),
        unassigned_cube_map: Vec4::new(0.216638029, 0.216638029, 0.216638029, 0.5019608),
    };

    fn shader(&self) -> Shader {
        let constants: String = [("KEY_DIRECTION", self.key_direction), ("KEY_COLOR", self.key_color), ("RIM_DIRECTION", self.rim_direction), ("RIM_COLOR", self.rim_color), ("SKY", self.sky), ("GROUND", self.ground)]
            .map(|(name, light)| format!("const {name} = vec3<f32>({:?}, {:?}, {:?});\n", light.x, light.y, light.z)).concat();
        let (reflection, cube_map) = (self.unassigned_reflection, self.unassigned_cube_map);
        let unassigned = format!(
            "const UNASSIGNED_REFLECTION = vec3<f32>({:?}, {:?}, {:?});\nconst UNASSIGNED_CUBE_MAP = vec4<f32>({:?}, {:?}, {:?}, {:?});\n",
            reflection.x, reflection.y, reflection.z, cube_map.x, cube_map.y, cube_map.z, cube_map.w
        );
        Shader::parse(&(constants + &unassigned + include_str!("../shaders/avatar.wgsl")))
    }
}

/// The ratio between neighbouring densities. A window's texels move in whole steps, because each change of them
/// reaches the headset late through a second overlay (`openvr::Handoff`): texels that followed every
/// millimetre of the viewer's sway and every scatter of the drawing time would change on every frame.
const STEP: f32 = 0.9;
/// The most steps the budget lowers an image, to about half its density.
const LOWEST: u32 = 6;
/// How far under a step the wanted texels fall before it is left; it is taken again once they reach it.
const SLACK: f32 = 1.06;
/// The drawings a density's time is averaged over before the budget moves it again.
const SETTLED: u32 = 32;
/// The share of the budget a drawing one step denser must fit for the density to rise a step.
const HEADROOM: f32 = 0.85;

/// The least a target grows by, so a viewer walking up to a figure set down full size remakes it a few times, not at every step.
const GROWTH: f32 = 1.25;
/// The most steps a growing window's density rises past its target's made size: about 2.6 times its texels across.
/// A figure set down full size wants that from about a metre away; nearer, it is drawn as densely as this allows.
const GROWN: u32 = 9;

/// The texels each eye's image is drawn at, in steps of `STEP` down from the target's size.
pub struct Density {
    most: u32,
    /// The steps above `most` the distance may raise it.
    above: u32,
    /// Steps down for the viewer's distance, up where negative, and further steps down for the budget.
    far: i32,
    lowered: u32,
    /// The GPU time a drawing may take, None to draw every image as dense as its distance shows.
    pub budget: Option<std::time::Duration>,
    /// The GPU's time over the drawings at this density, the last `SETTLED` of them at most, and their count.
    typical: f32,
    timed: u32,
    /// What a drawing one step denser takes of this density's time, as the last step measured it: a figure's
    /// vertices cost the same at any density, so its time falls by less than its texels.
    dearer: f32,
    /// The time the density took that the last step left, and whether that step fell, until this one's has settled.
    left: Option<(f32, bool)>,
}

impl Density {
    pub fn new(most: u32) -> Density {
        Density::growing(most, 0)
    }

    /// A density that rises up to `above` steps past `most` where the display shows that many texels.
    pub fn growing(most: u32, above: u32) -> Density {
        Density { most, above, far: 0, lowered: 0, budget: None, typical: 0.0, timed: 0, dearer: 1.0 / (STEP * STEP), left: None }
    }

    fn step(&self, steps: i32) -> f32 {
        self.most as f32 * STEP.powi(steps)
    }

    /// The most texels it settles on.
    pub fn ceiling(&self) -> u32 {
        self.step(-(self.above as i32)).round() as u32
    }

    /// Settles on the texels to draw where the display shows `wanted` of them: the step at or under that, kept
    /// until `wanted` falls `SLACK` under it or reaches the next, less the budget's steps.
    pub fn settle(&mut self, wanted: f32) -> u32 {
        while self.far > -(self.above as i32) && self.step(self.far - 1) <= wanted {
            self.far -= 1;
        }
        while self.step(self.far) > wanted * SLACK && self.step(self.far + self.lowered as i32) > 1.0 {
            self.far += 1;
        }
        (self.step(self.far + self.lowered as i32).round() as u32).max(1)
    }

    /// What the budget draws of the density the distance shows.
    pub fn scale(&self) -> f32 {
        STEP.powi(self.lowered as i32)
    }

    /// Takes the GPU time of a finished drawing. Once a density's time has settled, it falls a step if that is
    /// over the budget, and rises one if a drawing a step denser would fit with `HEADROOM`. One drawing counts
    /// for at most twice the budget, so a lone stall moves nothing.
    fn time(&mut self, took: std::time::Duration) {
        let Some(budget) = self.budget.map(|budget| budget.as_secs_f32()) else {
            *self = Density { far: self.far, ..Density::growing(self.most, self.above) };
            return;
        };
        self.timed = (self.timed + 1).min(SETTLED);
        self.typical += (took.as_secs_f32().min(2.0 * budget) - self.typical) / self.timed as f32;
        if self.timed < SETTLED {
            return;
        }
        if let Some((before, fell)) = self.left.take() {
            let measured = if fell { before / self.typical } else { self.typical / before };
            if measured.is_finite() {
                self.dearer = measured.clamp(1.0, 1.0 / (STEP * STEP));
            }
        }
        let fell = if self.typical > budget && self.lowered < LOWEST {
            true
        } else if self.lowered > 0 && self.typical * self.dearer < HEADROOM * budget {
            false
        } else {
            return;
        };
        self.left = Some((self.typical, fell));
        self.lowered = if fell { self.lowered + 1 } else { self.lowered - 1 };
        (self.typical, self.timed) = (0.0, 0);
    }
}

pub struct Appearance {
    gpu: Rc<Gpu>,
    /// Distinct for every appearance made, so that a target's kept commands never pass for another's whose buffers
    /// took the freed handles of the first.
    id: u64,
    descriptors: vk::DescriptorPool,
    textures: Vec<Texture>,
    vertices: Buffer,
    coat_uvs: Option<Buffer>,
    indices: Buffer,
    palette: Buffer,
    joints: usize,
    model: Quat,
    materials: Buffer,
    material_data: Vec<MaterialData>,
    rematerialed: Vec<usize>,
    surfaces: Buffer,
    /// What `surfaces` holds, kept where reading it is cheap: the mapped memory is slow to write and seldom changes.
    surfaces_written: Vec<u8>,
    looks: Buffer,
    untinted_cells: Buffer,
    /// AudioLink's texture, read by texel alone, so a buffer stands in for it, then whether a world sends it.
    audio_link: Buffer,
    drawn: Vec<DrawCall>,
    pub hidden: std::collections::HashSet<usize>,
    /// Seconds the figure's expressions have run, which turns a theme colour's hue at its speed.
    pub seconds: f64,
    /// The fence of the last frame drawn from these buffers, which `update` waits on before it rewrites them.
    drawing: std::cell::Cell<Option<vk::Fence>>,
    particles: Option<ParticleBuffers>,
}

/// Where a particle system's mesh and instances lie in its appearance's buffers.
struct SystemDraw {
    first: u32,
    count: u32,
    vertex_offset: i32,
    instances: u64,
    max: u32,
}

struct ParticleBuffers {
    gpu: Rc<Gpu>,
    vertices: Buffer,
    indices: Buffer,
    instances: Buffer,
    systems: Buffer,
    curves: Buffer,
    descriptors: vk::DescriptorPool,
    /// A set for untextured materials, then one per image the materials name.
    sets: Vec<vk::DescriptorSet>,
    draws: Vec<SystemDraw>,
    /// What the next frame draws: each system with a particle, solid ones first, by its set, blend and clock.
    shown: Vec<(usize, vk::DescriptorSet, Blend, f32)>,
    /// The map from the particles' world into the frame the figure is skinned into.
    space: Mat4,
}

impl Drop for ParticleBuffers {
    fn drop(&mut self) {
        for buffer in [self.vertices, self.indices, self.instances, self.systems, self.curves] {
            if buffer.0 != vk::Buffer::null() {
                self.gpu.free_buffer(buffer);
            }
        }
        unsafe { self.gpu.device.destroy_descriptor_pool(self.descriptors, None) };
    }
}

fn upload(gpu: &Gpu, bytes: &[u8], usage: vk::BufferUsageFlags) -> Result<Buffer, String> {
    let buffer = gpu.host_buffer(bytes.len() as u64, usage)?;
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer.2, bytes.len()) };
    Ok(buffer)
}

/// A shader module, destroyed however the creation of the pipelines it serves ends.
struct Module<'a> {
    device: &'a ash::Device,
    module: vk::ShaderModule,
}

impl<'a> Module<'a> {
    fn new(device: &'a ash::Device, words: &[u32]) -> Result<Module<'a>, String> {
        let module = unsafe { device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(words), None) }.map_err(vk_error("vkCreateShaderModule"))?;
        Ok(Module { device, module })
    }
}

impl Drop for Module<'_> {
    fn drop(&mut self) {
        unsafe { self.device.destroy_shader_module(self.module, None) };
    }
}

fn color_range(levels: u32) -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(levels).layer_count(vk::REMAINING_ARRAY_LAYERS)
}

fn barrier(image: vk::Image, range: vk::ImageSubresourceRange, from: vk::ImageLayout, to: vk::ImageLayout, src: vk::AccessFlags, dst: vk::AccessFlags) -> vk::ImageMemoryBarrier<'static> {
    vk::ImageMemoryBarrier::default().old_layout(from).new_layout(to).src_access_mask(src).dst_access_mask(dst).image(image).subresource_range(range)
}

impl Renderer {
    /// A renderer whose target holds a window `width` metres wide from the nearest it is seen.
    pub fn for_window(gpu: Rc<Gpu>, width: f32, outline_scale: f32) -> Result<Renderer, String> {
        let texels = eye_texels(gpu.density, width, NEAREST);
        Renderer::new(gpu, [texels; 2], outline_scale)
    }

    /// A renderer for a window that may outgrow `width` metres, as a figure set down full size does: its density
    /// follows the display up to `GROWN` steps past the target's size, and the target grows to what a drawing needs.
    pub fn for_growing_window(gpu: Rc<Gpu>, width: f32, outline_scale: f32) -> Result<Renderer, String> {
        let mut renderer = Renderer::for_window(gpu, width, outline_scale)?;
        renderer.density = Density::growing(renderer.made[0].min(renderer.made[1]), GROWN);
        Ok(renderer)
    }

    /// The texels per eye of the target it was made with.
    pub fn made(&self) -> u32 {
        self.made[0].min(self.made[1])
    }

    /// The target a drawing of `texels` per eye is drawn into: past the current one it grows by at least `GROWTH`,
    /// up to the density's ceiling, and once the drawing falls a step under the size it was made at it returns to
    /// that, so a density stepping about the made size does not remake it each time.
    pub fn target_for(&self, texels: u32) -> [u32; 2] {
        if texels > self.eye[0].min(self.eye[1]) {
            [((self.eye[0].max(self.eye[1]) as f32 * GROWTH) as u32).max(texels).min(self.density.ceiling()); 2]
        } else if texels < self.made() {
            self.made
        } else {
            self.eye
        }
    }

    pub fn texels(&self, width: f32, distance: f32) -> u32 {
        eye_texels(self.gpu.density, width, distance)
    }

    pub fn new(gpu: Rc<Gpu>, eye: [u32; 2], outline_scale: f32) -> Result<Renderer, String> {
        Renderer::shaded(gpu, eye, outline_scale, AVATAR_SHADER.clone())
    }

    pub fn with_lights(gpu: Rc<Gpu>, eye: [u32; 2], outline_scale: f32, lights: Lights) -> Result<Renderer, String> {
        Renderer::shaded(gpu, eye, outline_scale, std::sync::Arc::new(lights.shader()))
    }

    fn shaded(gpu: Rc<Gpu>, eye: [u32; 2], outline_scale: f32, shader: std::sync::Arc<Shader>) -> Result<Renderer, String> {
        let device = &gpu.device;
        let attachments = [
            vk::AttachmentDescription::default()
                .format(FORMAT)
                .samples(SAMPLES)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL),
            vk::AttachmentDescription::default()
                .format(DEPTH)
                .samples(SAMPLES)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL),
            vk::AttachmentDescription::default()
                .format(FORMAT)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::DONT_CARE)
                .store_op(vk::AttachmentStoreOp::STORE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL),
        ];
        let color_reference = [vk::AttachmentReference::default().attachment(0).layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
        let depth_reference = vk::AttachmentReference::default().attachment(1).layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL);
        let resolve_reference = [vk::AttachmentReference::default().attachment(2).layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
        let subpasses = [vk::SubpassDescription::default().pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS).color_attachments(&color_reference).resolve_attachments(&resolve_reference).depth_stencil_attachment(&depth_reference)];
        let render_pass = unsafe { device.create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&attachments).subpasses(&subpasses), None) }.map_err(vk_error("vkCreateRenderPass"))?;

        let both = vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT;
        let bindings = [
            vk::DescriptorSetLayoutBinding::default().binding(0).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(1).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(2).descriptor_type(vk::DescriptorType::SAMPLER).descriptor_count(1).stage_flags(both),
            vk::DescriptorSetLayoutBinding::default().binding(3).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(both),
            vk::DescriptorSetLayoutBinding::default().binding(4).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::VERTEX),
            vk::DescriptorSetLayoutBinding::default().binding(5).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(1).stage_flags(both),
            vk::DescriptorSetLayoutBinding::default().binding(6).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(7).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(8).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(9).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(*DECAL_PAGES as u32).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(10).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(11).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(12).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(13).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(14).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(15).descriptor_type(vk::DescriptorType::SAMPLER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(16).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(17).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(18).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(19).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(20).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(21).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(22).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
        ];
        let set_layout = SetLayout::new(device, &bindings)?;
        let frame_layout = SetLayout::new(device, &[vk::DescriptorSetLayoutBinding::default().binding(0).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER).descriptor_count(1).stage_flags(both)])?;
        let frame_sets = frame_layout.pool(device, RING as u32)?;
        let set_layouts = [set_layout.layout, frame_layout.layout];
        let push_ranges = [vk::PushConstantRange::default().stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT).size(std::mem::size_of::<Push>() as u32)];
        let layout = unsafe { device.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts).push_constant_ranges(&push_ranges), None) }.map_err(vk_error("vkCreatePipelineLayout"))?;
        let sampler = |address| unsafe {
            device.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .mipmap_mode(vk::SamplerMipmapMode::LINEAR)
                    .address_mode_u(address)
                    .address_mode_v(address)
                    .anisotropy_enable(gpu.anisotropy.is_some())
                    .max_anisotropy(gpu.anisotropy.unwrap_or(1.0).min(ANISOTROPY))
                    .max_lod(vk::LOD_CLAMP_NONE),
                None,
            )
        }
        .map_err(vk_error("vkCreateSampler"));
        let (sampler, edge_sampler) = (sampler(vk::SamplerAddressMode::REPEAT)?, sampler(vk::SamplerAddressMode::CLAMP_TO_EDGE)?);
        let particle_bindings = [
            vk::DescriptorSetLayoutBinding::default().binding(0).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(1).stage_flags(both),
            vk::DescriptorSetLayoutBinding::default().binding(1).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::VERTEX),
            vk::DescriptorSetLayoutBinding::default().binding(2).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(3).descriptor_type(vk::DescriptorType::SAMPLER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
        ];
        let particle_set_layout = SetLayout::new(device, &particle_bindings)?;
        let particle_set_layouts = [particle_set_layout.layout];
        let particle_push = [vk::PushConstantRange::default().stage_flags(both).size(std::mem::size_of::<ParticlePush>() as u32)];
        let particle_layout = unsafe { device.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&particle_set_layouts).push_constant_ranges(&particle_push), None) }.map_err(vk_error("vkCreatePipelineLayout"))?;
        let mut renderer = Renderer {
            depth: null_texture(),
            samples: null_texture(),
            gpu,
            eye,
            made: eye,
            targets: Vec::new(),
            render_pass,
            set_layout,
            frame_layout,
            frame_sets,
            layout,
            pipelines: HashMap::new(),
            recording: Vec::new(),
            recordings: 0,
            sampler,
            edge_sampler,
            outline_scale,
            next: 0,
            last: None,
            timestamps: None,
            timed: [false; RING],
            density: Density::new(eye[0].min(eye[1])),
            drawing: None,
            particle_set_layout,
            particle_layout,
            particle_pipelines: HashMap::new(),
            shader,
        };
        if renderer.gpu.timestamp.is_some() {
            renderer.timestamps = Some(unsafe { renderer.gpu.device.create_query_pool(&vk::QueryPoolCreateInfo::default().query_type(vk::QueryType::TIMESTAMP).query_count(2 * RING as u32), None) }.map_err(vk_error("vkCreateQueryPool"))?);
        }
        renderer.allocate_targets()?;
        Ok(renderer)
    }

    fn allocate_targets(&mut self) -> Result<(), String> {
        let device = &self.gpu.device;
        for _ in 0..RING {
            let commands = unsafe { device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(self.gpu.pool).command_buffer_count(1)) }.map_err(vk_error("vkAllocateCommandBuffers"))?[0];
            let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED), None) }.map_err(vk_error("vkCreateFence"))?;
            let frame = self.gpu.host_buffer(std::mem::size_of::<Frame>() as u64, vk::BufferUsageFlags::UNIFORM_BUFFER)?;
            let set = unsafe { device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.frame_sets).set_layouts(&[self.frame_layout.layout])) }.map_err(vk_error("vkAllocateDescriptorSets"))?[0];
            let info = [vk::DescriptorBufferInfo::default().buffer(frame.0).range(vk::WHOLE_SIZE)];
            unsafe { device.update_descriptor_sets(&[vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER).buffer_info(&info)], &[]) };
            self.targets.push(Target { texture: null_texture(), framebuffer: vk::Framebuffer::null(), commands, fence, frame, set, recorded: Vec::new() });
        }
        self.remake()
    }

    fn attach(&mut self) -> Result<(), String> {
        self.depth = self.attachment(DEPTH, SAMPLES, vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT | vk::ImageUsageFlags::TRANSIENT_ATTACHMENT, vk::ImageAspectFlags::DEPTH)?;
        self.samples = self.attachment(FORMAT, SAMPLES, vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSIENT_ATTACHMENT, vk::ImageAspectFlags::COLOR)?;
        Ok(())
    }

    /// Frees every image the targets draw into, once the GPU is idle; their fences and command buffers stay.
    fn release_images(&mut self) {
        let device = &self.gpu.device;
        unsafe {
            let _ = device.device_wait_idle();
            for target in &mut self.targets {
                target.recorded.clear();
                device.destroy_framebuffer(std::mem::replace(&mut target.framebuffer, vk::Framebuffer::null()), None);
                destroy(&self.gpu, &std::mem::replace(&mut target.texture, null_texture()));
            }
        }
        destroy(&self.gpu, &std::mem::replace(&mut self.depth, null_texture()));
        destroy(&self.gpu, &std::mem::replace(&mut self.samples, null_texture()));
    }

    fn remake(&mut self) -> Result<(), String> {
        self.attach()?;
        for at in 0..RING {
            (self.targets[at].texture, self.targets[at].framebuffer) = self.images()?;
        }
        Ok(())
    }

    /// Remakes the targets' images at `eye` texels per eye. The images given out before have reached the compositor,
    /// which copies each as it is given, so they go once the GPU is idle.
    fn resize(&mut self, eye: [u32; 2]) -> Result<(), String> {
        let started = std::time::Instant::now();
        let was = self.eye;
        self.release_images();
        (self.eye, self.last) = (eye, None);
        if let Err(error) = self.remake() {
            self.release_images();
            self.eye = [0; 2];
            return Err(error);
        }
        tracing::info!("figure target {}x{} texels per eye, was {}x{}; remade in {:.1} ms", eye[0], eye[1], was[0], was[1], started.elapsed().as_secs_f64() * 1e3);
        Ok(())
    }

    pub fn appearance(&mut self, model: &Model, skinned: &Skinned) -> Result<Appearance, String> {
        let looks = model.looks.as_ref();
        let decals = looks.map(|looks| &looks.decals[..]).unwrap_or_default();
        let (pages, places) = decal_pages(decals);
        if pages.len() > *DECAL_PAGES {
            return Err(format!("the decals take {} pages, over {}", pages.len(), *DECAL_PAGES));
        }
        let prepassed = |material: &crate::vrm::Material| material.alpha != Alpha::Blend && material.depth_write;
        let key = |material: &crate::vrm::Material, features: Features, outline: bool, depth: bool| {
            let outline_unlit = outline && material.outline.as_ref().is_some_and(|outline| outline.layered || outline.lighting_mix == 0.0);
            let shading = if depth {
                Shading::default()
            } else if outline_unlit {
                Shading { outline_unlit, ..Shading::default() }
            } else {
                let features = Features { coat: features.coat && !outline, ..features };
                Shading { pages: if features.decals == 0 { 0 } else { pages.len() }, features, untinted: false, outline_unlit, own_look: material.own.is_some() }
            };
            PipelineKey {
            blend: material.alpha == Alpha::Blend,
            cull: if outline { Cull::Front } else { material.cull },
            depth_write: material.depth_write,
            shading,
            pass: match (outline, depth) {
                (true, _) => Pass::Cutout,
                (false, true) => Pass::Depth,
                (false, false) if prepassed(material) => Pass::Equal { cutout: matches!(material.alpha, Alpha::Cutout(_)) },
                (false, false) if matches!(material.alpha, Alpha::Cutout(_)) => Pass::Cutout,
                (false, false) => Pass::Shade,
            },
            }
        };
        let keys: Vec<PipelineKey> = skinned.draws.iter().flat_map(|draw| {
            let material = &model.materials[draw.material];
            [Some(key(material, draw.features, false, false)), prepassed(material).then(|| key(material, draw.features, false, true)), material.outline.as_ref().map(|_| key(material, draw.features, true, false))]
        }).flatten().filter(|key| !self.pipelines.contains_key(key)).collect();
        self.pipelines(&keys)?;

        let gpu = &self.gpu;
        let device = &gpu.device;
        let set_count = model.materials.len() as u32;
        let descriptors = self.set_layout.pool(device, set_count)?;
        let joints = skinned.joints();
        let material_data: Vec<MaterialData> = model.materials.iter().map(material_data).collect();
        let places = &places;
        let look_data: Vec<LookData> = std::iter::once(LookData { page: [-1; 4], rim_tint_layer: -1, brightness: 1.0, ..LookData::default() }).chain(looks.into_iter().flat_map(|looks| looks.materials.iter().map(move |look| look_data(look, places, if looks.rim_tint.is_some() { looks.shades.len() as i32 } else { -1 })))).collect();
        let untinted_cells: [[f32; 8]; 1] = [[1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0]];
        static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut appearance = Appearance {
            id: MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            gpu: gpu.clone(),
            descriptors,
            textures: Vec::new(),
            vertices: upload(gpu, bytes_of(&skinned.vertices), vk::BufferUsageFlags::VERTEX_BUFFER)?,
            coat_uvs: if skinned.coat_uvs.is_empty() { None } else { Some(upload(gpu, bytes_of(&skinned.coat_uvs), vk::BufferUsageFlags::VERTEX_BUFFER)?) },
            indices: upload(gpu, bytes_of(&skinned.indices), vk::BufferUsageFlags::INDEX_BUFFER)?,
            palette: gpu.host_buffer((joints.max(1) * std::mem::size_of::<Mat4>()) as u64, vk::BufferUsageFlags::STORAGE_BUFFER)?,
            joints,
            model: Quat::IDENTITY,
            materials: upload(gpu, bytes_of(&material_data), vk::BufferUsageFlags::STORAGE_BUFFER)?,
            rematerialed: Vec::new(),
            material_data,
            surfaces: upload(gpu, bytes_of(&skinned.surfaces), vk::BufferUsageFlags::STORAGE_BUFFER)?,
            surfaces_written: bytes_of(&skinned.surfaces).to_vec(),
            looks: upload(gpu, bytes_of(&look_data), vk::BufferUsageFlags::STORAGE_BUFFER)?,
            untinted_cells: upload(gpu, bytes_of(&untinted_cells), vk::BufferUsageFlags::STORAGE_BUFFER)?,
            audio_link: upload(gpu, &[0; (avatar_core::audio_link::TEXELS + 1) * 4], vk::BufferUsageFlags::STORAGE_BUFFER)?,
            drawn: Vec::new(),
            hidden: model.hidden_at_rest(),
            seconds: 0.0,
            drawing: Default::default(),
            particles: None,
        };
        let masks: HashSet<usize> = model.materials.iter().filter_map(|material| material.own).flat_map(|own| [own.matcap_mask, own.brdf_map, own.module_masks]).flatten().collect();
        for (at, image) in model.images.iter().enumerate() {
            appearance.textures.push(texture(gpu, image.width, image.height, &image.rgba, if masks.contains(&at) { vk::Format::R8G8B8A8_UNORM } else { FORMAT })?);
        }
        let mut array = |layers: &[&crate::vrm::Image], empty: [u8; 4]| -> Result<usize, String> {
            appearance.textures.push(match layers {
                [] => layered(gpu, 1, 1, 1, &empty, FORMAT, vk::ImageViewType::TYPE_2D_ARRAY, true)?,
                layers => layered(gpu, layers[0].width, layers[0].height, layers.len() as u32, &layers.iter().flat_map(|layer| layer.rgba.iter().copied()).collect::<Vec<_>>(), FORMAT, vk::ImageViewType::TYPE_2D_ARRAY, true)?,
            });
            Ok(appearance.textures.len() - 1)
        };
        let mut decal_textures = Vec::new();
        for page in &pages {
            decal_textures.push(array(&page.iter().map(|&at| &decals[at]).collect::<Vec<_>>(), [0; 4])?);
        }
        let no_decal = array(&[], [0; 4])?;
        decal_textures.resize(*DECAL_PAGES, no_decal);
        let matcaps = array(&looks.into_iter().flat_map(|looks| &looks.matcaps).collect::<Vec<_>>(), [255; 4])?;
        let toon_layers = array(&looks.into_iter().flat_map(|looks| looks.shades.iter().chain(&looks.rim_tint)).collect::<Vec<_>>(), [255; 4])?;
        let own_toon_layers: Vec<Option<usize>> = model
            .materials
            .iter()
            .map(|material| match &material.shades {
                Some(shades) => array(&std::iter::once(&shades.first).chain(&shades.second).collect::<Vec<_>>(), [255; 4]).map(Some),
                None => Ok(None),
            })
            .collect::<Result<_, String>>()?;
        let coat_maps = {
            let maps = looks.map(|looks| &looks.clearcoat_maps[..]).unwrap_or_default();
            let (width, height) = maps.iter().fold((1, 1), |(width, height), map| (map.width.max(width), map.height.max(height)));
            let mut rgba = Vec::new();
            for map in maps {
                if (map.width, map.height) == (width, height) { rgba.extend_from_slice(&map.rgba) } else { rgba.extend(resized(map, width, height)) }
            }
            appearance.textures.push(layered(gpu, width, height, maps.len().max(1) as u32, if maps.is_empty() { &[255; 4] } else { &rgba }, vk::Format::R8G8B8A8_UNORM, vk::ImageViewType::TYPE_2D_ARRAY, true)?);
            appearance.textures.len() - 1
        };
        let cubes_texture = {
            let cubes = looks.map(|looks| &looks.cubes[..]).unwrap_or_default();
            let (width, height) = (FALLBACK_WIDTH, FALLBACK_LEVELS * FALLBACK_LEVEL_HEIGHT);
            if cubes.iter().any(|cube| (cube.width, cube.height) != (width, height) || cube.rgba.len() != (4 * width * height) as usize) {
                return Err(format!("a cube is not {width}x{height}"));
            }
            // RGBM's multiplier differs between neighbouring texels, so it is decoded before the sampler filters it.
            let halves: Vec<[u16; 4]> = cubes.iter().flat_map(|cube| cube.rgba.chunks_exact(4)).map(|texel| {
                let range = texel[3] as f32 / 255.0 * FALLBACK_RANGE;
                [half(texel[0] as f32 / 255.0 * range), half(texel[1] as f32 / 255.0 * range), half(texel[2] as f32 / 255.0 * range), half(1.0)]
            }).collect();
            appearance.textures.push(match cubes {
                [] => layered(gpu, 1, 1, 1, &[0; 8], vk::Format::R16G16B16A16_SFLOAT, vk::ImageViewType::TYPE_2D_ARRAY, false)?,
                cubes => layered(gpu, width, height, cubes.len() as u32, bytes_of(&halves), vk::Format::R16G16B16A16_SFLOAT, vk::ImageViewType::TYPE_2D_ARRAY, false)?,
            });
            appearance.textures.len() - 1
        };
        let mut single = |image: Option<&crate::vrm::Image>, format: vk::Format| -> Result<Option<usize>, String> {
            let Some(image) = image else { return Ok(None) };
            appearance.textures.push(texture(gpu, image.width, image.height, &image.rgba, format)?);
            Ok(Some(appearance.textures.len() - 1))
        };
        let look_index = single(looks.and_then(|looks| looks.index.as_ref()).map(|index| crate::vrm::Image { width: index.width, height: index.height, rgba: index.rgba.iter().step_by(4).copied().collect() }).as_ref(), vk::Format::R8_UNORM)?;
        let matcap_masks = single(looks.and_then(|looks| looks.matcap_masks.as_ref()), vk::Format::R8G8B8A8_UNORM)?;
        let emission = single(looks.and_then(|looks| looks.emission.as_ref()), FORMAT)?;
        let white = appearance.textures.len();
        appearance.textures.push(texture(gpu, 1, 1, &[255; 4], FORMAT)?);
        let black = appearance.textures.len();
        appearance.textures.push(texture(gpu, 1, 1, &[0, 0, 0, 255], vk::Format::R8G8B8A8_UNORM)?);
        let layouts = vec![self.set_layout.layout; model.materials.len()];
        let sets = unsafe { device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(descriptors).set_layouts(&layouts)) }.map_err(vk_error("vkAllocateDescriptorSets"))?;
        for ((material, &set), own_toon) in model.materials.iter().zip(&sets).zip(&own_toon_layers) {
            let image = |index: Option<usize>| [vk::DescriptorImageInfo::default().image_view(appearance.textures[index.unwrap_or(white)].view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let (base, shade, width) = (image(material.base_image), image(material.shade_image), image(material.outline.as_ref().and_then(|outline| outline.width_image)));
            let (mask, untinted) = (image(None), image(None));
            let decal: Vec<_> = decal_textures.iter().map(|&texture| vk::DescriptorImageInfo::default().image_view(appearance.textures[texture].view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)).collect();
            let (masks, glow, brdf_map, module_masks) = match material.own {
                Some(own) => (image(own.matcap_mask), image(own.emission), image(own.brdf_map), image(own.module_masks)),
                None => (image(matcap_masks), image(Some(emission.unwrap_or(black))), image(None), image(None)),
            };
            let (index, matcap, coat, toon) = (image(Some(look_index.unwrap_or(black))), image(Some(matcaps)), image(Some(coat_maps)), image(Some(own_toon.unwrap_or(toon_layers))));
            let fallbacks = image(Some(cubes_texture));
            let surfaces = [vk::DescriptorBufferInfo::default().buffer(appearance.surfaces.0).range(vk::WHOLE_SIZE)];
            let looks = [vk::DescriptorBufferInfo::default().buffer(appearance.looks.0).range(vk::WHOLE_SIZE)];
            let cells = [vk::DescriptorBufferInfo::default().buffer(appearance.untinted_cells.0).range(vk::WHOLE_SIZE)];
            let audio_link = [vk::DescriptorBufferInfo::default().buffer(appearance.audio_link.0).range(vk::WHOLE_SIZE)];
            let sampler = [vk::DescriptorImageInfo::default().sampler(self.sampler)];
            let edge_sampler = [vk::DescriptorImageInfo::default().sampler(self.edge_sampler)];
            let palette = [vk::DescriptorBufferInfo::default().buffer(appearance.palette.0).range(vk::WHOLE_SIZE)];
            let materials = [vk::DescriptorBufferInfo::default().buffer(appearance.materials.0).range(vk::WHOLE_SIZE)];
            let writes = [
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&base),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(1).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&shade),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(2).descriptor_type(vk::DescriptorType::SAMPLER).image_info(&sampler),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(3).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&width),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(4).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&palette),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(5).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&materials),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(6).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&mask),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(7).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&surfaces),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(8).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&untinted),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(9).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&decal),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(10).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&index),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(11).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&looks),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(12).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&matcap),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(13).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&masks),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(14).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&glow),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(15).descriptor_type(vk::DescriptorType::SAMPLER).image_info(&edge_sampler),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(16).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&cells),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(17).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&coat),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(18).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&toon),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(19).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&fallbacks),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(20).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&audio_link),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(21).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&brdf_map),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(22).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&module_masks),
            ];
            unsafe { device.update_descriptor_sets(&writes, &[]) };
        }
        appearance.drawn = skinned
            .draws
            .iter()
            .flat_map(|draw| {
                let material = &model.materials[draw.material];
                let call = |outline: bool| DrawCall {
                    first: draw.first,
                    count: draw.count,
                    set: sets[draw.material],
                    depth: (!outline && prepassed(material)).then(|| self.pipelines[&key(material, draw.features, false, true)]),
                    pipeline: self.pipelines[&key(material, draw.features, outline, false)],
                    material: draw.material as u32,
                    outline,
                    switched: draw.switched,
                };
                [Some(call(false)), material.outline.as_ref().map(|_| call(true))]
            })
            .flatten()
            .collect();
        if !model.particles.systems.is_empty() {
            let blends: Vec<Blend> = model.particles.systems.iter().flat_map(|system| system.renderer.materials.iter().map(|material| material.blend)).filter(|blend| !self.particle_pipelines.contains_key(blend)).collect();
            self.particle_pipelines(&blends)?;
            appearance.particles = Some(self.particle_buffers(model, &mut appearance.textures)?);
        }
        Ok(appearance)
    }

    fn particle_buffers(&self, model: &Model, textures: &mut Vec<Texture>) -> Result<ParticleBuffers, String> {
        let gpu = &self.gpu;
        let device = &gpu.device;
        let definition = &model.particles;
        let mut vertices: Vec<[f32; 5]> = vec![[-0.5, 0.5, 0.0, 0.0, 0.0], [0.5, 0.5, 0.0, 1.0, 0.0], [0.5, -0.5, 0.0, 1.0, 1.0], [-0.5, -0.5, 0.0, 0.0, 1.0]];
        let mut indices: Vec<u32> = vec![0, 1, 2, 0, 2, 3];
        let mut meshes = Vec::new();
        for mesh in &definition.meshes {
            meshes.push((indices.len() as u32, mesh.indices.len() as u32, vertices.len() as i32));
            vertices.extend(mesh.positions.iter().zip(&mesh.uvs).map(|(p, uv)| [p.x, p.y, p.z, uv.x, uv.y]));
            indices.extend(&mesh.indices);
        }
        let mut instances = 0u64;
        let draws: Vec<SystemDraw> = definition.systems.iter().map(|system| {
            let (first, count, vertex_offset) = match system.renderer.mode {
                Mode::Mesh(mesh) => meshes[mesh],
                _ => (0, 6, 0),
            };
            let draw = SystemDraw { first, count, vertex_offset, instances, max: system.max as u32 };
            instances += (system.max * std::mem::size_of::<Instance>()) as u64;
            draw
        }).collect();
        let curves: Vec<[f32; 4]> = definition.systems.iter().flat_map(|system| system.curves()).collect();
        let unborn: Vec<Instance> = definition.systems.iter().flat_map(|system| vec![crate::vrm::particles::EMPTY; system.max]).collect();
        let first_texture = textures.len();
        textures.push(texture(gpu, 1, 1, &[255; 4], FORMAT)?);
        for image in &definition.images {
            textures.push(texture(gpu, image.width, image.height, &image.rgba, FORMAT)?);
        }
        let set_count = 1 + definition.images.len() as u32;
        let none = (vk::Buffer::null(), vk::DeviceMemory::null(), std::ptr::null_mut());
        let mut buffers = ParticleBuffers { gpu: gpu.clone(), vertices: none, indices: none, instances: none, systems: none, curves: none, descriptors: vk::DescriptorPool::null(), sets: Vec::new(), draws, shown: Vec::new(), space: Mat4::IDENTITY };
        buffers.vertices = upload(gpu, bytes_of(&vertices), vk::BufferUsageFlags::VERTEX_BUFFER)?;
        buffers.indices = upload(gpu, bytes_of(&indices), vk::BufferUsageFlags::INDEX_BUFFER)?;
        buffers.instances = upload(gpu, bytes_of(&unborn), vk::BufferUsageFlags::VERTEX_BUFFER)?;
        buffers.systems = gpu.host_buffer((definition.systems.len() * std::mem::size_of::<SystemData>()) as u64, vk::BufferUsageFlags::STORAGE_BUFFER)?;
        buffers.curves = upload(gpu, bytes_of(&curves), vk::BufferUsageFlags::STORAGE_BUFFER)?;
        buffers.descriptors = self.particle_set_layout.pool(device, set_count)?;
        let layouts = vec![self.particle_set_layout.layout; set_count as usize];
        buffers.sets = unsafe { device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(buffers.descriptors).set_layouts(&layouts)) }.map_err(vk_error("vkAllocateDescriptorSets"))?;
        for (at, &set) in buffers.sets.iter().enumerate() {
            let systems = [vk::DescriptorBufferInfo::default().buffer(buffers.systems.0).range(vk::WHOLE_SIZE)];
            let curves = [vk::DescriptorBufferInfo::default().buffer(buffers.curves.0).range(vk::WHOLE_SIZE)];
            let image = [vk::DescriptorImageInfo::default().image_view(textures[first_texture + at].view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let sampler = [vk::DescriptorImageInfo::default().sampler(self.sampler)];
            let writes = [
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&systems),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(1).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&curves),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(2).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&image),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(3).descriptor_type(vk::DescriptorType::SAMPLER).image_info(&sampler),
            ];
            unsafe { device.update_descriptor_sets(&writes, &[]) };
        }
        Ok(buffers)
    }

    /// Makes a pipeline for each blend of `blends` not yet made, keeping each as it is made so the renderer frees it
    /// whatever fails after.
    fn particle_pipelines(&mut self, blends: &[Blend]) -> Result<(), String> {
        if blends.is_empty() {
            return Ok(());
        }
        let gpu = self.gpu.clone();
        let no_constants = naga::back::PipelineConstants::default();
        let (vertex, fragment) = (Module::new(&gpu.device, &PARTICLE_SHADER.spirv(naga::ShaderStage::Vertex, "vertex", &no_constants)?)?, Module::new(&gpu.device, &PARTICLE_SHADER.spirv(naga::ShaderStage::Fragment, "fragment", &no_constants)?)?);
        let bindings = [
            vk::VertexInputBindingDescription::default().binding(0).stride(20).input_rate(vk::VertexInputRate::VERTEX),
            vk::VertexInputBindingDescription::default().binding(1).stride(std::mem::size_of::<Instance>() as u32).input_rate(vk::VertexInputRate::INSTANCE),
        ];
        let mut attributes = vec![
            vk::VertexInputAttributeDescription::default().location(0).binding(0).format(vk::Format::R32G32B32_SFLOAT).offset(0),
            vk::VertexInputAttributeDescription::default().location(1).binding(0).format(vk::Format::R32G32_SFLOAT).offset(12),
        ];
        attributes.extend((0..5).map(|at| vk::VertexInputAttributeDescription::default().location(2 + at).binding(1).format(vk::Format::R32G32B32A32_SFLOAT).offset(16 * at)));
        let input = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&bindings).vertex_attribute_descriptions(&attributes);
        let raster = vk::PipelineRasterizationStateCreateInfo::default().polygon_mode(vk::PolygonMode::FILL).cull_mode(vk::CullModeFlags::NONE).line_width(1.0);
        let stages = [
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vertex.module).name(c"vertex"),
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fragment.module).name(c"fragment"),
        ];
        use vk::BlendFactor as F;
        for &blend in blends {
            if self.particle_pipelines.contains_key(&blend) {
                continue;
            }
            let ([color_from, color_to], [alpha_from, alpha_to]) = match blend {
                Blend::Opaque | Blend::Cutout => ([F::ONE, F::ZERO], [F::ONE, F::ZERO]),
                Blend::Alpha | Blend::Premultiplied => ([F::ONE, F::ONE_MINUS_SRC_ALPHA], [F::ONE, F::ONE_MINUS_SRC_ALPHA]),
                Blend::Add => ([F::ONE, F::ONE], [F::ONE, F::ONE]),
                Blend::Multiply => ([F::DST_COLOR, F::ZERO], [F::ZERO, F::ONE]),
            };
            let attachment = [vk::PipelineColorBlendAttachmentState::default()
                .blend_enable(!blend.solid())
                .src_color_blend_factor(color_from)
                .dst_color_blend_factor(color_to)
                .color_blend_op(vk::BlendOp::ADD)
                .src_alpha_blend_factor(alpha_from)
                .dst_alpha_blend_factor(alpha_to)
                .alpha_blend_op(vk::BlendOp::ADD)
                .color_write_mask(vk::ColorComponentFlags::RGBA)];
            let color = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachment);
            let depth = vk::PipelineDepthStencilStateCreateInfo::default().depth_test_enable(true).depth_write_enable(blend.solid()).depth_compare_op(vk::CompareOp::LESS_OR_EQUAL);
            let pipeline = self.pipeline(self.particle_layout, &stages, &input, &raster, &depth, &color)?;
            self.particle_pipelines.insert(blend, pipeline);
        }
        Ok(())
    }

    /// Makes a pipeline for each key of `keys` not yet made, keeping each as it is made so the renderer frees it
    /// whatever fails after.
    fn pipelines(&mut self, keys: &[PipelineKey]) -> Result<(), String> {
        let gpu = self.gpu.clone();
        let vertex = |key: &PipelineKey| (naga::ShaderStage::Vertex, if key.shading.features.coat { c"coated_vertex" } else { c"vertex" }, Shading::default());
        let shader = |key: &PipelineKey| (naga::ShaderStage::Fragment, match key.pass {
            Pass::Equal { cutout: false } | Pass::Shade => if key.shading.features.coat { c"coated_fragment" } else { c"fragment" },
            Pass::Depth => c"depth",
            Pass::Equal { cutout: true } | Pass::Cutout => if key.shading.features.coat { c"coated_cutout" } else { c"cutout" },
        }, key.shading);
        let mut modules = HashMap::new();
        for key in keys {
            for (stage, entry, shading) in [vertex(key), shader(key)] {
                if let std::collections::hash_map::Entry::Vacant(unmade) = modules.entry((entry, shading)) {
                    unmade.insert(Module::new(&gpu.device, &self.shader.spirv(stage, entry.to_str().unwrap(), &shading.constants())?)?);
                }
            }
        }
        let vertex_bindings = [
            vk::VertexInputBindingDescription::default().binding(0).stride(std::mem::size_of::<Vertex>() as u32).input_rate(vk::VertexInputRate::VERTEX),
            vk::VertexInputBindingDescription::default().binding(1).stride(std::mem::size_of::<[f32; 2]>() as u32).input_rate(vk::VertexInputRate::VERTEX),
        ];
        let vertex_attributes = [
            vk::VertexInputAttributeDescription::default().location(0).format(vk::Format::R32G32B32_SFLOAT).offset(0),
            vk::VertexInputAttributeDescription::default().location(1).format(vk::Format::R32G32B32_SFLOAT).offset(12),
            vk::VertexInputAttributeDescription::default().location(2).format(vk::Format::R32G32_SFLOAT).offset(24),
            vk::VertexInputAttributeDescription::default().location(3).format(vk::Format::R16G16B16A16_UINT).offset(32),
            vk::VertexInputAttributeDescription::default().location(4).format(vk::Format::R32G32B32A32_SFLOAT).offset(40),
            vk::VertexInputAttributeDescription::default().location(5).format(vk::Format::R32_UINT).offset(56),
            vk::VertexInputAttributeDescription::default().location(6).binding(1).format(vk::Format::R32G32_SFLOAT).offset(0),
        ];
        let plain = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&vertex_bindings[..1]).vertex_attribute_descriptions(&vertex_attributes[..6]);
        let coated = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&vertex_bindings).vertex_attribute_descriptions(&vertex_attributes);
        for &key in keys {
            if self.pipelines.contains_key(&key) {
                continue;
            }
            let cull = match key.cull {
                Cull::None => vk::CullModeFlags::NONE,
                Cull::Back => vk::CullModeFlags::BACK,
                Cull::Front => vk::CullModeFlags::FRONT,
            };
            let raster = vk::PipelineRasterizationStateCreateInfo::default().polygon_mode(vk::PolygonMode::FILL).cull_mode(cull).front_face(vk::FrontFace::COUNTER_CLOCKWISE).line_width(1.0);
            let (compare, write) = match key.pass {
                Pass::Equal { .. } => (vk::CompareOp::EQUAL, false),
                _ => (vk::CompareOp::LESS_OR_EQUAL, key.depth_write),
            };
            let depth = vk::PipelineDepthStencilStateCreateInfo::default().depth_test_enable(true).depth_write_enable(write).depth_compare_op(compare);
            let attachment = [vk::PipelineColorBlendAttachmentState::default()
                .blend_enable(key.blend)
                .src_color_blend_factor(vk::BlendFactor::ONE)
                .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .color_blend_op(vk::BlendOp::ADD)
                .src_alpha_blend_factor(vk::BlendFactor::ONE)
                .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .alpha_blend_op(vk::BlendOp::ADD)
                .color_write_mask(if key.pass == Pass::Depth { vk::ColorComponentFlags::empty() } else { vk::ColorComponentFlags::RGBA })];
            let color = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachment);
            let stages = [
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(modules[&(vertex(&key).1, vertex(&key).2)].module).name(vertex(&key).1),
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(modules[&(shader(&key).1, shader(&key).2)].module).name(shader(&key).1),
            ];
            let pipeline = self.pipeline(self.layout, &stages, if key.shading.features.coat { &coated } else { &plain }, &raster, &depth, &color)?;
            self.pipelines.insert(key, pipeline);
        }
        Ok(())
    }

    /// A pipeline in the render pass with the state every one shares: triangle lists, a dynamic viewport and scissor,
    /// and the targets' samples.
    fn pipeline(&self, layout: vk::PipelineLayout, stages: &[vk::PipelineShaderStageCreateInfo], input: &vk::PipelineVertexInputStateCreateInfo, raster: &vk::PipelineRasterizationStateCreateInfo, depth: &vk::PipelineDepthStencilStateCreateInfo, color: &vk::PipelineColorBlendStateCreateInfo) -> Result<vk::Pipeline, String> {
        let assembly = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let viewport = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(SAMPLES);
        let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
        let info = vk::GraphicsPipelineCreateInfo::default()
            .stages(stages)
            .vertex_input_state(input)
            .input_assembly_state(&assembly)
            .viewport_state(&viewport)
            .rasterization_state(raster)
            .multisample_state(&multisample)
            .depth_stencil_state(depth)
            .color_blend_state(color)
            .dynamic_state(&dynamic)
            .layout(layout)
            .render_pass(self.render_pass);
        let created = unsafe { self.gpu.device.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }.map_err(|(_, error)| format!("vkCreateGraphicsPipelines: {error}"))?;
        Ok(created[0])
    }

    fn attachment(&self, format: vk::Format, samples: vk::SampleCountFlags, usage: vk::ImageUsageFlags, aspect: vk::ImageAspectFlags) -> Result<Texture, String> {
        let (image, memory) = self.gpu.image(
            &vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(format)
                .extent(vk::Extent3D { width: self.eye[0] * 2, height: self.eye[1], depth: 1 })
                .mip_levels(1)
                .array_layers(1)
                .samples(samples)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(usage)
                .initial_layout(vk::ImageLayout::UNDEFINED),
        )?;
        let range = vk::ImageSubresourceRange::default().aspect_mask(aspect).level_count(1).layer_count(1);
        let view = unsafe { self.gpu.device.create_image_view(&vk::ImageViewCreateInfo::default().image(image).view_type(vk::ImageViewType::TYPE_2D).format(format).subresource_range(range), None) }.map_err(vk_error("vkCreateImageView"))?;
        Ok(Texture { image, memory, view })
    }

    fn images(&self) -> Result<(Texture, vk::Framebuffer), String> {
        let texture = self.attachment(FORMAT, vk::SampleCountFlags::TYPE_1, vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::SAMPLED, vk::ImageAspectFlags::COLOR)?;
        let views = [self.samples.view, self.depth.view, texture.view];
        match unsafe { self.gpu.device.create_framebuffer(&vk::FramebufferCreateInfo::default().render_pass(self.render_pass).attachments(&views).width(self.eye[0] * 2).height(self.eye[1]).layers(1), None) } {
            Ok(framebuffer) => Ok((texture, framebuffer)),
            Err(error) => {
                destroy(&self.gpu, &texture);
                Err(vk_error("vkCreateFramebuffer")(error))
            }
        }
    }

    /// Reads the GPU time of the drawing `target` finished.
    fn time_drawing(&mut self, target: usize) -> Result<(), String> {
        let (Some(pool), Some((tick, mask))) = (self.timestamps, self.gpu.timestamp) else { return Ok(()) };
        if !std::mem::take(&mut self.timed[target]) {
            return Ok(());
        }
        let mut stamps = [0u64; 2];
        unsafe { self.gpu.device.get_query_pool_results(pool, 2 * target as u32, &mut stamps, vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT) }.map_err(vk_error("vkGetQueryPoolResults"))?;
        let took = std::time::Duration::from_nanos(((stamps[1].wrapping_sub(stamps[0]) & mask) as f64 * tick as f64) as u64);
        self.drawing = Some(took);
        self.density.time(took);
        Ok(())
    }

    /// Draws each eye's image `texels` square, packed from the target's top left; the overlay shows that part through `Overlay::part`.
    pub fn render(&mut self, appearance: &Appearance, eyes: [Option<Mat4>; 2], space: Mat4, texels: u32) -> Result<Drawing, String> {
        let eye = self.target_for(texels);
        if eye != self.eye {
            self.resize(eye)?;
        }
        let device = &self.gpu.device;
        let target = &self.targets[self.next];
        unsafe { device.wait_for_fences(&[target.fence], true, u64::MAX) }.map_err(vk_error("vkWaitForFences"))?;
        self.time_drawing(self.next)?;
        let [width, height] = self.eye;
        assert!(texels <= width && texels <= height, "{texels} texels per eye overflow the {width}x{height} target");
        let mut frame = Frame { model: appearance.model.to_array(), outline_scale: self.outline_scale, seconds: (appearance.seconds % THEME_WRAP) as f32, ..Frame::default() };
        for (side, projection) in eyes.iter().enumerate() {
            let Some(projection) = projection else { continue };
            let view_projection = *projection * space;
            frame.eyes[side] = Eye { view_projection: view_projection.to_cols_array(), camera: camera(view_projection).to_array(), focal: projection.y_axis.y };
        }
        let target = &mut self.targets[self.next];
        unsafe { (target.frame.2 as *mut Frame).write(frame) };
        // Particles are drawn from push constants that change every frame, so a figure showing any records anew.
        let particles = appearance.particles.as_ref().is_some_and(|particles| !particles.shown.is_empty());
        let recording = &mut self.recording;
        recording.clear();
        recording.extend([appearance.id, texels as u64, eyes[0].is_some() as u64 | (eyes[1].is_some() as u64) << 1]);
        for (drawn, pipeline) in appearance.draws() {
            recording.extend([pipeline.as_raw(), drawn.set.as_raw(), drawn.material as u64 | (drawn.outline as u64) << 32, drawn.first as u64 | (drawn.count as u64) << 32]);
        }
        if particles || target.recorded != *recording {
            target.recorded.clear();
            self.record(appearance, eyes, space, texels)?;
            if !particles {
                self.targets[self.next].recorded.clone_from(&self.recording);
            }
        }
        let device = &self.gpu.device;
        let target = &self.targets[self.next];
        unsafe {
            let buffers = [target.commands];
            device.reset_fences(&[target.fence]).map_err(vk_error("vkResetFences"))?;
            device.queue_submit(self.gpu.queue, &[vk::SubmitInfo::default().command_buffers(&buffers)], target.fence).map_err(vk_error("vkQueueSubmit"))?;
        }
        appearance.drawing.set(Some(target.fence));
        self.timed[self.next] = self.timestamps.is_some();
        self.last = Some((self.next, texels));
        self.next = (self.next + 1) % RING;
        Ok(Drawing { gpu: self.gpu.clone(), fence: target.fence, texture: self.gpu.texture_data(target.texture.image, width * 2, height, FORMAT) })
    }

    fn record(&mut self, appearance: &Appearance, eyes: [Option<Mat4>; 2], space: Mat4, texels: u32) -> Result<(), String> {
        self.recordings += 1;
        let device = &self.gpu.device;
        let target = &self.targets[self.next];
        let clear = [vk::ClearValue { color: vk::ClearColorValue { float32: [0.0; 4] } }, vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 } }];
        unsafe {
            device.reset_command_buffer(target.commands, vk::CommandBufferResetFlags::empty()).map_err(vk_error("vkResetCommandBuffer"))?;
            device.begin_command_buffer(target.commands, &vk::CommandBufferBeginInfo::default()).map_err(vk_error("vkBeginCommandBuffer"))?;
            if let Some(pool) = self.timestamps {
                device.cmd_reset_query_pool(target.commands, pool, 2 * self.next as u32, 2);
                device.cmd_write_timestamp(target.commands, vk::PipelineStageFlags::TOP_OF_PIPE, pool, 2 * self.next as u32);
            }
            device.cmd_begin_render_pass(
                target.commands,
                &vk::RenderPassBeginInfo::default().render_pass(self.render_pass).framebuffer(target.framebuffer).render_area(vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: texels * 2, height: texels } }).clear_values(&clear),
                vk::SubpassContents::INLINE,
            );
            {
                for (side, projection) in eyes.iter().enumerate() {
                    let Some(projection) = projection else { continue };
                    let x = (side as u32 * texels) as f32;
                    device.cmd_set_viewport(target.commands, 0, &[vk::Viewport { x, y: 0.0, width: texels as f32, height: texels as f32, min_depth: 0.0, max_depth: 1.0 }]);
                    device.cmd_set_scissor(target.commands, 0, &[vk::Rect2D { offset: vk::Offset2D { x: x as i32, y: 0 }, extent: vk::Extent2D { width: texels, height: texels } }]);
                    match appearance.coat_uvs {
                        Some(coat_uvs) => device.cmd_bind_vertex_buffers(target.commands, 0, &[appearance.vertices.0, coat_uvs.0], &[0, 0]),
                        None => device.cmd_bind_vertex_buffers(target.commands, 0, &[appearance.vertices.0], &[0]),
                    }
                    device.cmd_bind_index_buffer(target.commands, appearance.indices.0, 0, vk::IndexType::UINT32);
                    for (drawn, pipeline) in appearance.draws() {
                        let push = Push { material: drawn.material, outline: drawn.outline as u32, eye: side as u32 };
                        let bytes = std::slice::from_raw_parts(&push as *const Push as *const u8, std::mem::size_of::<Push>());
                        device.cmd_bind_pipeline(target.commands, vk::PipelineBindPoint::GRAPHICS, pipeline);
                        device.cmd_bind_descriptor_sets(target.commands, vk::PipelineBindPoint::GRAPHICS, self.layout, 0, &[drawn.set, target.set], &[]);
                        device.cmd_push_constants(target.commands, self.layout, vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT, 0, bytes);
                        device.cmd_draw_indexed(target.commands, drawn.count, 1, drawn.first, 0, 0);
                    }
                    let Some(particles) = &appearance.particles else { continue };
                    let view_projection = *projection * space * particles.space;
                    let (right, up, focal) = view_axes(view_projection);
                    device.cmd_bind_index_buffer(target.commands, particles.indices.0, 0, vk::IndexType::UINT32);
                    for &(system, set, blend, now) in &particles.shown {
                        let draw = &particles.draws[system];
                        let push = ParticlePush { view_projection: view_projection.to_cols_array(), eye: camera(view_projection).to_array(), now, right: right.to_array(), system: system as u32, up: up.to_array(), focal };
                        let bytes = std::slice::from_raw_parts(&push as *const ParticlePush as *const u8, std::mem::size_of::<ParticlePush>());
                        device.cmd_bind_pipeline(target.commands, vk::PipelineBindPoint::GRAPHICS, self.particle_pipelines[&blend]);
                        device.cmd_bind_descriptor_sets(target.commands, vk::PipelineBindPoint::GRAPHICS, self.particle_layout, 0, &[set], &[]);
                        device.cmd_push_constants(target.commands, self.particle_layout, vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT, 0, bytes);
                        device.cmd_bind_vertex_buffers(target.commands, 0, &[particles.vertices.0, particles.instances.0], &[0, draw.instances]);
                        device.cmd_draw_indexed(target.commands, draw.count, draw.max, draw.first, draw.vertex_offset, 0);
                    }
                }
            }
            device.cmd_end_render_pass(target.commands);
            if let Some(pool) = self.timestamps {
                device.cmd_write_timestamp(target.commands, vk::PipelineStageFlags::BOTTOM_OF_PIPE, pool, 2 * self.next as u32 + 1);
            }
            device.end_command_buffer(target.commands).map_err(vk_error("vkEndCommandBuffer"))?;
        }
        Ok(())
    }

    /// The last frame's two eye images side by side, at the size it drew them.
    pub fn read(&self) -> Result<Vec<u8>, String> {
        let [width, height] = self.eye;
        let (target, texels) = self.last.ok_or("nothing rendered")?;
        let whole = self.gpu.read(self.targets[target].texture.image, width * 2, height)?;
        Ok(whole.chunks_exact(width as usize * 8).take(texels as usize).flat_map(|row| &row[..texels as usize * 8]).copied().collect())
    }
}

/// `value`, finite and not negative, as the nearest half float, infinity past its range.
fn half(value: f32) -> u16 {
    let bits = value.to_bits();
    let exponent = (bits >> 23) as i32 - 127 + 15;
    let mantissa = bits & 0x7f_ffff;
    if exponent >= 31 {
        0x7c00
    } else if exponent > 0 {
        (((exponent as u32) << 10 | mantissa >> 13) + (mantissa >> 12 & 1)) as u16
    } else if exponent >= -10 {
        let shifted = (mantissa | 0x80_0000) >> (1 - exponent);
        ((shifted + 0x1000) >> 13) as u16
    } else {
        0
    }
}

fn bytes_of<T: Copy>(values: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(values.as_ptr() as *const u8, std::mem::size_of_val(values)) }
}

fn material_data(material: &crate::vrm::Material) -> MaterialData {
    let outline = material.outline.as_ref();
    MaterialData {
        base: material.base,
        shade: material.shade,
        blend: (material.alpha == Alpha::Blend) as u8 as f32,
        shading_shift: material.shading_shift,
        shading_toony: material.shading_toony,
        cutoff: match material.alpha {
            Alpha::Cutout(cutoff) => cutoff,
            _ => 0.0,
        },
        equalization: material.equalization,
        outline_color: outline.map_or([0.0; 3], |outline| outline.color),
        outline_lighting_mix: outline.map_or(0.0, |outline| outline.lighting_mix),
        outline_width: outline.map_or(0.0, |outline| outline.factor),
        outline_screen: outline.is_some_and(|outline| outline.width == OutlineWidth::Screen) as u8 as f32,
        outline_layered: outline.is_some_and(|outline| outline.layered) as u8 as f32,
        look: material.own.map_or(0, |own| own.look as u32 + 1),
        alpha_add: material.alpha_add,
        _pad: [0.0; 3],
    }
}

impl Appearance {
    fn draws(&self) -> impl Iterator<Item = (&DrawCall, vk::Pipeline)> {
        let shown = || self.drawn.iter().filter(|drawn| drawn.switched.is_none_or(|node| !self.hidden.contains(&node)));
        shown().filter_map(|drawn| Some((drawn, drawn.depth?))).chain(shown().map(|drawn| (drawn, drawn.pipeline)))
    }

    fn settled(&self) {
        if let Some(fence) = self.drawing.take() {
            unsafe { self.gpu.device.wait_for_fences(&[fence], true, u64::MAX) }.expect("vkWaitForFences");
        }
    }

    pub fn update(&mut self, skinned: &Skinned, worlds: &[Mat4], placement: Mat4, changed: &[u32]) {
        self.model = placement.to_scale_rotation_translation().1.inverse();
        self.settled();
        skinned.write_palette(worlds, placement, unsafe { std::slice::from_raw_parts_mut(self.palette.2 as *mut Mat4, self.joints) });
        let bytes = bytes_of(&skinned.surfaces);
        if self.surfaces_written != bytes {
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.surfaces.2, bytes.len()) };
            self.surfaces_written.clear();
            self.surfaces_written.extend_from_slice(bytes);
        }
        for index in self.rematerialed.drain(..) {
            unsafe { (self.materials.2 as *mut MaterialData).add(index).write(self.material_data[index]) };
        }
        let target = self.vertices.2 as *mut Vertex;
        for &vertex in changed {
            unsafe { target.add(vertex as usize).write(skinned.vertices[vertex as usize]) };
        }
    }
}

impl Appearance {
    /// Takes AudioLink's texture as a world sends it now; until the first, the figure is drawn as in a world that
    /// sends none.
    pub fn hear(&mut self, texture: &[f32; avatar_core::audio_link::TEXELS]) {
        self.settled();
        let texels = self.audio_link.2 as *mut f32;
        unsafe {
            std::ptr::copy_nonoverlapping(texture.as_ptr(), texels, texture.len());
            texels.add(texture.len()).cast::<u32>().write(1);
        }
    }
}

impl Appearance {
    /// Draws each listed material as given from the next frame on: its colour, alpha and cutoff.
    pub fn rematerial(&mut self, moved: &[(usize, crate::vrm::Material)]) {
        for (index, material) in moved {
            let data = material_data(material);
            let written = &mut self.material_data[*index];
            if bytes_of(&[*written]) != bytes_of(&[data]) {
                *written = data;
                self.rematerialed.push(*index);
            }
        }
    }

    /// Writes the particles born or cleared since the last call and each system's state now; `skin` places the figure
    /// as the palette's placement does.
    pub fn place_particles(&mut self, particles: &mut Particles, skin: Mat4) {
        self.settled();
        let Some(buffers) = &mut self.particles else { return };
        let instances = buffers.instances.2;
        let draws = &buffers.draws;
        particles.written(|system, slot, instance| unsafe { (instances.add(draws[system].instances as usize) as *mut Instance).add(slot).write(*instance) });
        let mut shown = Vec::new();
        for at in 0..particles.len() {
            let system = particles.system(at);
            // A system that draws nothing, one without a material among them, needs no data on the GPU.
            if !system.renderer.draw {
                continue;
            }
            let material = particles.material(at);
            let renderer = &system.renderer;
            let data = SystemData {
                emitter: particles.emitter(at).to_cols_array(),
                tint: material.color.to_array(),
                emission: material.emission.to_array(),
                cutoff: if material.blend == Blend::Cutout { material.cutoff } else { 0.0 },
                uv: material.uv,
                pivot: renderer.pivot.to_array(),
                length_scale: renderer.length,
                speed_ranges: system.speed_ranges(),
                velocity_scale: renderer.velocity_scale,
                noise_frequency: system.noise_frequency(),
                damping: system.damping(),
                flags: system.flags() | if material.untinted { crate::vrm::particles::UNTINTED } else { 0 },
                mode: match renderer.mode { Mode::Billboard => 0, Mode::Stretched => 1, Mode::Horizontal => 2, Mode::Vertical => 3, Mode::Mesh(_) => 4 },
                align: renderer.align as u32,
                blend: material.blend as u32,
                max_size: renderer.max_size,
            };
            unsafe { (buffers.systems.2 as *mut SystemData).add(at).write(data) };
            if particles.shown(at) {
                shown.push((at, buffers.sets[material.image.map_or(0, |image| image + 1)], material.blend, particles.now(at)));
            }
        }
        shown.sort_by_key(|&(_, _, blend, _)| !blend.solid());
        buffers.shown = shown;
        buffers.space = skin * particles.to_model();
    }
}

fn destroy(gpu: &Gpu, texture: &Texture) {
    if texture.image == vk::Image::null() {
        return;
    }
    unsafe {
        gpu.device.destroy_image_view(texture.view, None);
        gpu.device.destroy_image(texture.image, None);
    }
    gpu.free_memory(texture.memory);
}

impl Drop for Appearance {
    fn drop(&mut self) {
        let device = &self.gpu.device;
        unsafe {
            let _ = device.device_wait_idle();
            for buffer in [self.vertices, self.indices, self.palette, self.materials, self.surfaces, self.looks, self.untinted_cells, self.audio_link].into_iter().chain(self.coat_uvs) {
                self.gpu.free_buffer(buffer);
            }
            for texture in &self.textures {
                destroy(&self.gpu, texture);
            }
            device.destroy_descriptor_pool(self.descriptors, None);
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.release_images();
        let device = &self.gpu.device;
        unsafe {
            for target in &self.targets {
                device.destroy_fence(target.fence, None);
                device.free_command_buffers(self.gpu.pool, &[target.commands]);
                self.gpu.free_buffer(target.frame);
            }
            device.destroy_descriptor_pool(self.frame_sets, None);
            device.destroy_descriptor_set_layout(self.frame_layout.layout, None);
            if let Some(pool) = self.timestamps {
                device.destroy_query_pool(pool, None);
            }
            for &pipeline in self.pipelines.values().chain(self.particle_pipelines.values()) {
                device.destroy_pipeline(pipeline, None);
            }
            device.destroy_pipeline_layout(self.particle_layout, None);
            device.destroy_descriptor_set_layout(self.particle_set_layout.layout, None);
            device.destroy_sampler(self.sampler, None);
            device.destroy_sampler(self.edge_sampler, None);
            device.destroy_pipeline_layout(self.layout, None);
            device.destroy_descriptor_set_layout(self.set_layout.layout, None);
            device.destroy_render_pass(self.render_pass, None);
        }
    }
}

fn null_texture() -> Texture {
    Texture { image: vk::Image::null(), memory: vk::DeviceMemory::null(), view: vk::ImageView::null() }
}

fn resized(map: &crate::vrm::Image, width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbaImage::from_raw(map.width, map.height, map.rgba.clone()).expect("an image holds its pixels");
    image::imageops::resize(&image, width, height, image::imageops::FilterType::Triangle).into_raw()
}

fn texture(gpu: &Gpu, width: u32, height: u32, rgba: &[u8], format: vk::Format) -> Result<Texture, String> {
    layered(gpu, width, height, 1, rgba, format, vk::ImageViewType::TYPE_2D, true)
}

fn layered(gpu: &Gpu, width: u32, height: u32, layers: u32, texels: &[u8], format: vk::Format, view: vk::ImageViewType, mipped: bool) -> Result<Texture, String> {
    let device = &gpu.device;
    let levels = if mipped { 32 - width.max(height).leading_zeros() } else { 1 };
    let (image, memory) = gpu.image(
        &vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width, height, depth: 1 })
            .mip_levels(levels)
            .array_layers(layers)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::SAMPLED)
            .initial_layout(vk::ImageLayout::UNDEFINED),
    )?;
    let staging = gpu.host_buffer(texels.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
    unsafe { std::ptr::copy_nonoverlapping(texels.as_ptr(), staging.2, texels.len()) };
    gpu.once(|commands| unsafe {
        let all = color_range(levels);
        device.cmd_pipeline_barrier(commands, vk::PipelineStageFlags::TOP_OF_PIPE, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &[barrier(image, all, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE)]);
        let region = vk::BufferImageCopy::default().image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(layers)).image_extent(vk::Extent3D { width, height, depth: 1 });
        device.cmd_copy_buffer_to_image(commands, staging.0, image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[region]);
        let (mut w, mut h) = (width as i32, height as i32);
        for level in 1..levels {
            let source = vk::ImageSubresourceRange { base_mip_level: level - 1, level_count: 1, ..color_range(1) };
            device.cmd_pipeline_barrier(commands, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &[barrier(image, source, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::TRANSFER_READ)]);
            let layers = |mip_level| vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level, base_array_layer: 0, layer_count: layers };
            let (next_w, next_h) = ((w / 2).max(1), (h / 2).max(1));
            let blit = vk::ImageBlit::default()
                .src_subresource(layers(level - 1))
                .src_offsets([vk::Offset3D::default(), vk::Offset3D { x: w, y: h, z: 1 }])
                .dst_subresource(layers(level))
                .dst_offsets([vk::Offset3D::default(), vk::Offset3D { x: next_w, y: next_h, z: 1 }]);
            device.cmd_blit_image(commands, image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[blit], vk::Filter::LINEAR);
            device.cmd_pipeline_barrier(commands, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::FRAGMENT_SHADER, vk::DependencyFlags::empty(), &[], &[], &[barrier(image, source, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::AccessFlags::TRANSFER_READ, vk::AccessFlags::SHADER_READ)]);
            (w, h) = (next_w, next_h);
        }
        let last = vk::ImageSubresourceRange { base_mip_level: levels - 1, level_count: 1, ..color_range(1) };
        device.cmd_pipeline_barrier(commands, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::FRAGMENT_SHADER, vk::DependencyFlags::empty(), &[], &[], &[barrier(image, last, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::SHADER_READ)]);
    })?;
    gpu.free_buffer(staging);
    let view = unsafe { device.create_image_view(&vk::ImageViewCreateInfo::default().image(image).view_type(view).format(format).subresource_range(color_range(levels)), None) }.map_err(vk_error("vkCreateImageView"))?;
    Ok(Texture { image, memory, view })
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::vrm::expressions::DecalBlend;
    use crate::vrm::tests::{figure, Version};

    const COVERAGE: f32 = 0.95;
    const COLOR: f32 = 12.0;

    #[test]
    fn the_window_corners_land_on_the_eye_image_corners() {
        let eye = Vec3::new(0.03, 0.1, 0.5);
        let projection = eye_projection(eye, 0.2, 0.2).unwrap();
        for (corner, expected) in [(Vec3::new(-0.2, 0.2, 0.0), [-1.0, -1.0]), (Vec3::new(0.2, -0.2, 0.0), [1.0, 1.0])] {
            let clip = projection * corner.extend(1.0);
            let ndc = clip.truncate() / clip.w;
            assert!((ndc.x - expected[0]).abs() < 1e-5 && (ndc.y - expected[1]).abs() < 1e-5, "{corner} → {ndc}");
            assert!((0.0..1.0).contains(&ndc.z));
        }
        assert!(eye_projection(Vec3::new(0.0, 0.0, 0.01), 0.2, 0.2).is_none(), "an eye at the window draws nothing");
    }

    fn draw(model: &Model, pose: &crate::vrm::Pose, eye: [u32; 2], eyes: [Option<Mat4>; 2], shift: Vec3) -> Vec<u8> {
        draw_at(model, pose, eye, eyes, shift, crate::HEIGHT, crate::FLOOR)
    }

    fn draw_at(model: &Model, pose: &crate::vrm::Pose, eye: [u32; 2], eyes: [Option<Mat4>; 2], shift: Vec3, height: f32, floor: f32) -> Vec<u8> {
        let mut skinned = model.skinned().unwrap();
        let changed = skinned.morph(&pose.weights);
        let fit = crate::vrm::Fit::new(model, &skinned, height);
        let worlds = model.worlds(pose);
        let placement = Mat4::from_translation(shift) * fit.placement(model, &worlds, floor);
        let mut renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), eye, height / PAGE_HEIGHT).unwrap();
        let mut appearance = renderer.appearance(model, &skinned).unwrap();
        appearance.update(&skinned, &worlds, placement, &changed);
        renderer.render(&appearance, eyes, Mat4::IDENTITY, eye[0]).unwrap();
        renderer.read().unwrap()
    }

    fn rendered(version: Version, eyes: [Vec3; 2]) -> (Vec<u8>, u32) {
        let model = Model::parse(&figure(version)).unwrap();
        (draw(&model, &model.rest(), [64, 64], eyes.map(|eye| eye_projection(eye, 0.2, 0.2)), Vec3::ZERO), 128)
    }

    fn pixel(pixels: &[u8], row_length: u32, x: u32, y: u32) -> [u8; 4] {
        let at = ((y * row_length + x) * 4) as usize;
        pixels[at..at + 4].try_into().unwrap()
    }

    fn covered_columns(pixels: &[u8], row_length: u32, eye: u32, y: u32) -> Vec<u32> {
        (0..64).filter(|&x| pixel(pixels, row_length, eye * 64 + x, y)[3] == 255).collect()
    }

    #[test]
    fn both_eyes_draw_the_textured_figure_on_a_clear_background() {
        for version in [Version::Zero, Version::One] {
            let (pixels, row) = rendered(version, [Vec3::new(-0.032, 0.0, 0.4), Vec3::new(0.032, 0.0, 0.4)]);
            for eye in 0..2 {
                assert_eq!(pixel(&pixels, row, eye * 64, 0), [0; 4], "the background stays transparent");
                assert_eq!(pixel(&pixels, row, eye * 64 + 63, 63), [0; 4]);
                let middle = pixel(&pixels, row, eye * 64 + 32, 40);
                assert_eq!(middle[3], 255, "eye {eye}: the opaque cutout figure covers the middle ({version:?})");
                assert!(middle[0] > 0 || middle[1] > 0 || middle[2] > 0);
            }
        }
    }

    #[test]
    fn a_target_drawing_again_what_it_drew_before_shows_this_frames_view() {
        let model = Model::parse(&figure(Version::One)).unwrap();
        let pose = model.rest();
        let eyes = [Vec3::new(-0.032, 0.0, 0.4), Vec3::new(0.032, 0.0, 0.4)].map(|eye| eye_projection(eye, 0.2, 0.2));
        let aside = Mat4::from_translation(Vec3::new(0.05, 0.02, 0.0));
        let mut skinned = model.skinned().unwrap();
        let changed = skinned.morph(&pose.weights);
        let fit = crate::vrm::Fit::new(&model, &skinned, crate::HEIGHT);
        let worlds = model.worlds(&pose);
        let placement = fit.placement(&model, &worlds, crate::FLOOR);
        let gpu = Rc::new(Gpu::new(None).unwrap());
        let drawn = |frames: &[Mat4]| {
            let mut renderer = Renderer::new(gpu.clone(), [64, 64], crate::HEIGHT / PAGE_HEIGHT).unwrap();
            let mut appearance = renderer.appearance(&model, &skinned).unwrap();
            appearance.update(&skinned, &worlds, placement, &changed);
            for &space in frames {
                renderer.render(&appearance, eyes, space, 64).unwrap();
            }
            assert_eq!(renderer.recordings, frames.len().min(RING), "a target records once and draws again what it recorded");
            renderer.read().unwrap()
        };
        let again = drawn(&[[Mat4::IDENTITY; RING].as_slice(), &[aside]].concat());
        assert_eq!(again, drawn(&[aside]));
        assert_ne!(again, drawn(&[Mat4::IDENTITY]), "the two views differ");
    }

    #[test]
    fn a_growing_window_draws_as_densely_as_the_display_shows_past_its_made_size_and_returns_to_it() {
        let model = Model::parse(&figure(Version::One)).unwrap();
        let mut skinned = model.skinned().unwrap();
        let pose = model.rest();
        let changed = skinned.morph(&pose.weights);
        let worlds = model.worlds(&pose);
        let placement = crate::vrm::Fit::new(&model, &skinned, crate::HEIGHT).placement(&model, &worlds, crate::FLOOR);
        let eyes = [Vec3::new(-0.032, 0.0, 0.4), Vec3::new(0.032, 0.0, 0.4)].map(|eye| eye_projection(eye, 0.2, 0.2));
        let gpu = Rc::new(Gpu::new(None).unwrap());
        let made = 32;
        let mut renderer = Renderer::new(gpu.clone(), [made; 2], crate::HEIGHT / PAGE_HEIGHT).unwrap();
        renderer.density = Density::growing(made, GROWN);
        let mut appearance = renderer.appearance(&model, &skinned).unwrap();
        let mut drawn = |renderer: &mut Renderer, texels: u32| {
            appearance.update(&skinned, &worlds, placement, &changed);
            renderer.render(&appearance, eyes, Mat4::IDENTITY, texels).unwrap().drawn().unwrap();
            renderer.read().unwrap()
        };
        assert_eq!(renderer.density.settle(made as f32), made, "held at its nearest, the window draws the target's own size");
        let wanted = renderer.density.settle(3.0 * made as f32);
        assert!(wanted > 2 * made, "the density follows the display past the made size: {wanted}");
        let before = gpu.allocations();
        let grown = drawn(&mut renderer, wanted);
        assert_eq!(renderer.target_for(wanted), renderer.eye);
        assert!(renderer.eye[0] >= wanted, "the target grew to hold {wanted}: {:?}", renderer.eye);
        let mut alone = Renderer::new(gpu.clone(), [wanted; 2], crate::HEIGHT / PAGE_HEIGHT).unwrap();
        let mut separate = alone.appearance(&model, &skinned).unwrap();
        separate.update(&skinned, &worlds, placement, &changed);
        alone.render(&separate, eyes, Mat4::IDENTITY, wanted).unwrap().drawn().unwrap();
        assert_eq!(grown, alone.read().unwrap(), "a target grown to {wanted} texels draws what one made that size draws");
        drop((separate, alone));
        drawn(&mut renderer, made);
        assert!(renderer.eye[0] > made, "a drawing back at the made size keeps the grown target, so a density stepping about it remakes nothing");
        drawn(&mut renderer, made * 9 / 10);
        assert_eq!(renderer.eye, [made; 2], "a step under its made size, the target returns to it");
        assert_eq!(gpu.allocations(), before, "the grown images are freed and no more are left");
    }

    #[test]
    fn a_windows_texels_hold_while_its_viewer_sways_and_follow_a_real_change_of_distance() {
        let most = eye_texels(OFF_HEADSET_DENSITY, 0.4, NEAREST);
        let mut density = Density::new(most);
        let edges = (0..12).map(|step| 0.4 * OFF_HEADSET_DENSITY / (most as f32 * STEP.powi(step)));
        for middle in edges.flat_map(|edge| [edge * 0.98, edge, edge * 1.02, edge * 1.05]) {
            for approach in [0.5, 2.0] {
                let mut held = density.settle(eye_texels(OFF_HEADSET_DENSITY, 0.4, middle * approach) as f32);
                let mut changes = 0;
                for step in 0..200 {
                    let sway = 0.02 * middle * (step as f32 * 0.7).sin();
                    let texels = density.settle(eye_texels(OFF_HEADSET_DENSITY, 0.4, middle + sway) as f32);
                    changes += usize::from(step > 0 && texels != held);
                    held = texels;
                }
                assert!(changes <= 1, "swaying 2% of the distance about {middle} m changed the texels {changes} times");
            }
        }
        let mut changes = 0;
        let mut last = density.settle(eye_texels(OFF_HEADSET_DENSITY, 0.4, 0.4) as f32);
        let there_and_back = (0..3600).map(|step| 0.4 + 0.001 * step as f32).chain((0..3600).rev().map(|step| 0.4 + 0.001 * step as f32));
        for distance in there_and_back {
            let (texels, wanted) = (density.settle(eye_texels(OFF_HEADSET_DENSITY, 0.4, distance) as f32), eye_texels(OFF_HEADSET_DENSITY, 0.4, distance) as f32);
            assert!(texels as f32 <= wanted * SLACK + 1.0 && texels as f32 >= wanted * STEP - 1.0, "at {distance} m: {texels} texels where the display sees {wanted}");
            changes += usize::from(texels != last);
            last = texels;
        }
        let steps = (10.0f32.ln() / -STEP.ln()) as usize;
        assert!((2 * steps - 4..=2 * steps + 4).contains(&changes), "walking out to ten times the distance and back changes the texels {changes} times, a step at a time: about {steps} each way");
        assert_eq!(density.settle(most as f32), most, "back near, the target's own size");
    }

    /// A figure's drawing time at full density, in budgets, and the share of it that stays whatever the texels:
    /// the rest goes as them.
    type Figure = (f32, f32);

    fn time_at(density: &Density, (cost, fixed): Figure, lowered: u32) -> f32 {
        cost * (fixed + (1.0 - fixed) * (density.step(lowered as i32) / density.most as f32).powi(2))
    }

    /// Feeds `density` `frames` drawings of `figure`, each scattered up to 15% about its time, and returns how
    /// many of them changed the texels.
    fn draw_frames(density: &mut Density, figure: Figure, frames: usize, random: &mut crate::motion::Random) -> usize {
        let budget = density.budget.unwrap();
        let mut changes = 0;
        for _ in 0..frames {
            let texels = density.settle(density.most as f32);
            density.time(budget.mul_f32(time_at(density, figure, density.lowered) * (0.85 + 0.3 * random.next())));
            changes += usize::from(density.settle(density.most as f32) != texels);
        }
        changes
    }

    fn budgeted() -> Density {
        Density { budget: Some(std::time::Duration::from_micros(10_400)), ..Density::new(eye_texels(OFF_HEADSET_DENSITY, 0.4, NEAREST)) }
    }

    #[test]
    fn drawing_times_scattered_about_the_budget_leave_the_texels_alone() {
        let mut random = crate::motion::Random(0x9E37_79B9_7F4A_7C15);
        for fixed in [0.0, 0.5] {
            for cost in [0.8, 1.056, 1.2, 1.45, 1.6, 2.0, 2.7, 3.5, 5.0] {
                let mut density = budgeted();
                draw_frames(&mut density, (cost, fixed), 2000, &mut random);
                let label = format!("a figure taking {cost} budgets at full density, {fixed} of it whatever the texels");
                let took = time_at(&density, (cost, fixed), density.lowered);
                assert!(took <= 1.05 || density.lowered == LOWEST, "{label}, settles where it takes {took} of one");
                assert!(density.lowered == 0 || time_at(&density, (cost, fixed), density.lowered - 1) > HEADROOM - 0.08, "{label}, settles {} steps down, where a step denser would fit", density.lowered);
                let changes = draw_frames(&mut density, (cost, fixed), 5000, &mut random);
                assert!(changes <= 1, "{label}, changed its texels on {changes} of 5000 frames after settling");
            }
        }
    }

    #[test]
    fn one_slow_drawing_does_not_lower_the_texels() {
        let mut density = budgeted();
        let budget = density.budget.unwrap();
        for frame in 0..500 {
            density.time(if frame % 300 == 0 { budget * 6 } else { budget.mul_f32(0.9) });
        }
        assert_eq!(density.settle(density.most as f32), density.most);
    }

    #[test]
    fn a_costlier_figure_lowers_the_texels_and_a_lighter_one_returns_them_to_the_targets_size() {
        let mut random = crate::motion::Random(0x9E37_79B9_7F4A_7C15);
        let mut density = budgeted();
        let most = density.most;
        draw_frames(&mut density, (1.6, 0.0), 1000, &mut random);
        let settled = density.settle(most as f32);
        assert!(settled < most, "a figure over its budget draws fewer texels: {settled}");
        draw_frames(&mut density, (3.0, 0.0), 1000, &mut random);
        assert!(density.settle(most as f32) < settled, "a costlier one fewer still");
        draw_frames(&mut density, (100.0, 0.0), 1000, &mut random);
        let least = (most as f32 * STEP.powi(LOWEST as i32)).round() as u32;
        assert_eq!(density.settle(most as f32), least, "never under the least density");
        assert_eq!(density.settle(least as f32), (most as f32 * STEP.powi(2 * LOWEST as i32)).round() as u32, "a window seen from afar is lowered by as many steps");
        draw_frames(&mut density, (0.5, 0.5), 1000, &mut random);
        assert_eq!(density.settle(most as f32), most, "a figure that fits at full density returns to it");
        draw_frames(&mut density, (3.0, 0.0), 1000, &mut random);
        let budget = density.budget.take().unwrap();
        density.time(budget * 3);
        assert_eq!(density.settle(most as f32), most, "without a budget nothing is lowered");
    }

    #[test]
    fn the_texels_rise_by_the_cost_a_step_measured_not_by_the_texels_alone() {
        let mut random = crate::motion::Random(0x9E37_79B9_7F4A_7C15);
        let mut density = budgeted();
        draw_frames(&mut density, (1.6, 0.5), 1000, &mut random);
        assert_eq!(density.lowered, LOWEST, "half of this figure's time stays at any density, so no step fits it");
        let changes = draw_frames(&mut density, (1.05, 0.5), 2000, &mut random);
        let took = time_at(&density, (1.05, 0.5), density.lowered);
        assert!(density.lowered <= 3, "eased to 1.05 budgets it rises until a step denser would not fit, to where it takes {took} of one; by its texels alone it would stay {} steps down", density.lowered);
        assert!(took <= 1.0);
        assert_eq!(changes as u32, LOWEST - density.lowered, "each of its rises fitted");
    }

    #[test]
    fn a_load_that_lifts_just_after_the_texels_fell_still_lets_them_return() {
        let mut density = budgeted();
        let budget = density.budget.unwrap();
        for _ in 0..SETTLED {
            density.time(budget.mul_f32(1.2));
        }
        assert_eq!(density.lowered, 1);
        for _ in 0..10 * SETTLED {
            density.time(budget.mul_f32(0.3));
        }
        assert_eq!(density.lowered, 0);
    }

    #[test]
    fn a_farther_window_draws_no_denser_than_the_display_sees_it() {
        assert_eq!(eye_texels(OFF_HEADSET_DENSITY, 0.4, 0.2), eye_texels(OFF_HEADSET_DENSITY, 0.4, NEAREST), "nearer than the closest, the target's size");
        assert!(eye_texels(OFF_HEADSET_DENSITY, 0.4, 4.0) as f32 <= OFF_HEADSET_DENSITY * 0.4 / 4.0 + 1.0);
        assert_eq!(eye_texels(1000.0, 0.4, 0.5), 800, "a window takes the density its display reports");
        assert_eq!(eye_texels(500.0, 0.4, 0.5), 400);
        let mut gpu = Gpu::new(None).unwrap();
        gpu.density = 500.0;
        let renderer = Renderer::for_window(Rc::new(gpu), 0.4, 1.0).unwrap();
        assert_eq!((renderer.eye, renderer.texels(0.4, 0.5)), ([eye_texels(500.0, 0.4, NEAREST); 2], 400));
        let model = Model::parse(&figure(Version::One)).unwrap();
        let mut skinned = model.skinned().unwrap();
        let changed = skinned.morph(&model.rest().weights);
        let fit = crate::vrm::Fit::new(&model, &skinned, crate::HEIGHT);
        let worlds = model.worlds(&model.rest());
        let mut renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [64, 64], crate::HEIGHT / PAGE_HEIGHT).unwrap();
        let mut appearance = renderer.appearance(&model, &skinned).unwrap();
        appearance.update(&skinned, &worlds, fit.placement(&model, &worlds, crate::FLOOR), &changed);
        let eyes = [-0.032, 0.032].map(|x| eye_projection(Vec3::new(x, 0.0, 0.4), 0.2, 0.2));
        renderer.render(&appearance, eyes, Mat4::IDENTITY, 64).unwrap();
        let full = renderer.read().unwrap();
        renderer.render(&appearance, eyes, Mat4::IDENTITY, 16).unwrap();
        let far = renderer.read().unwrap();
        assert_eq!(far.len(), 32 * 16 * 4, "the image holds the drawn part alone");
        for eye in 0..2 {
            assert_eq!(pixel(&far, 32, eye * 16 + 8, 10)[3], 255, "eye {eye} draws the figure in its own half");
            assert_eq!(pixel(&far, 32, eye * 16, 0), [0; 4]);
            assert_eq!(pixel(&full, 128, eye * 64 + 32, 40)[3], 255);
        }
    }

    #[test]
    fn a_decal_lays_its_colour_on_by_its_blend_mode() {
        use crate::vrm::expressions::Decal;
        for (blend, albedo, colour) in [(DecalBlend::Replace, [255, 0, 0, 255], [0, 255, 0]), (DecalBlend::Multiply, [255, 0, 0, 255], [0, 255, 0]), (DecalBlend::Lighten, [255, 0, 0, 255], [0, 255, 0]), (DecalBlend::Darken, [128, 64, 32, 255], [64, 255, 255])] {
            let drawn = |alpha: f32| {
                let mut look = looks_test::look();
                look.decals[1] = Some(Decal { alpha, intensity: 1.0, color_blend: blend, image: 0, hue: None });
                faces_drawn(albedo, look, [[0.0, 0.0, 1.0]; 2], Faces { decals: vec![texel(colour)], ..Faces::default() })[0]
            };
            let (initial, center) = (drawn(0.0), drawn(1.0));
            match blend {
                DecalBlend::Multiply => assert!(center[0] < initial[0] / 4 && center[1] < 8, "multiplying red by green leaves black: {center:?}"),
                DecalBlend::Lighten => assert!(center[0].abs_diff(initial[0]) <= 2 && center[1] > initial[0] / 2, "lightening red by green keeps the red and lays the green, yellow: {center:?}"),
                DecalBlend::Darken => assert!(center[0] > initial[0] / 3 && center[0] < initial[0] - initial[0] / 4 && center[1].abs_diff(initial[1]) <= 2 && center[2].abs_diff(initial[2]) <= 2, "darkening brown by cyan keeps the darker red, the cyan's, and the brown's green and blue: {initial:?} to {center:?}"),
                _ => assert!(center[1] > center[0], "a replacing green decal draws green: {center:?}"),
            }
        }
    }

    mod looks_test {
        use crate::vrm::expressions::{Lighting, Look, Mapping, Matcap, HueShift};

        pub fn look() -> Look {
            Look { rect: [0.0, 0.0, 1.0, 1.0], decals: [None, None, None, None], matcaps: [None, None, None, None], emission: None, lighting: Lighting::Lit { ramp: None, shadow_tint: 0.0, cap: None }, rim: None, rim_shade: None, themes: Default::default(), clearcoat: None, brdf: None, cube_map: None, audio_link: None }
        }

        pub fn matcap() -> Matcap {
            Matcap { texture: Some(0), mode: Mapping::Normal, border: 0.5, color: [1.0; 4], intensity: 1.0, base_mix: 0.0, replace: 1.0, multiply: 0.0, add: 0.0, screen: 0.0, mixed: 0.0, light_add: 0.0, emission: 0.0, light_mask: 0.0, hue: Some(HueShift { shift: 0.0, space: 0.0, select: 1.0 }), circle: None, theme: None }
        }
    }

    /// Two quads side by side, the left one's material drawing `look` as its own with `emission` and `matcap_mask`
    /// among the model's images, the right one's none, both grey; the middle pixel of each.
    fn own_look_drawn(look: crate::vrm::expressions::Look, emission: Option<crate::vrm::Image>, matcap_mask: Option<crate::vrm::Image>) -> ([u8; 4], [u8; 4]) {
        own_look_heard(look, emission, matcap_mask, None)
    }

    /// `own_look_drawn` while a world sends AudioLink's texture `heard`, or none.
    fn own_look_heard(look: crate::vrm::expressions::Look, emission: Option<crate::vrm::Image>, matcap_mask: Option<crate::vrm::Image>, heard: Option<&[f32; avatar_core::audio_link::TEXELS]>) -> ([u8; 4], [u8; 4]) {
        let mut builder = crate::vrm::tests::Builder::new(serde_json::json!({"VRMC_vrm": {"humanoid": {"humanBones": {}}}}));
        let corners = [[-1.0, 0.0], [0.0, 0.0], [0.0, 1.0], [-1.0, 1.0], [0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        let position = builder.accessor("VEC3", &corners.iter().flat_map(|&[x, y]| [x, y, 0.0]).collect::<Vec<_>>());
        let normal = builder.accessor("VEC3", &[0.0, 0.0, 1.0].repeat(8));
        let uv = builder.accessor("VEC2", &[0.5; 16]);
        let (left, right) = (builder.indices(&[0, 1, 2, 0, 2, 3]), builder.indices(&[4, 5, 6, 4, 6, 7]));
        builder.set("nodes", serde_json::json!([{"mesh": 0}]));
        let attributes = serde_json::json!({"POSITION": position, "NORMAL": normal, "TEXCOORD_0": uv});
        builder.set("meshes", serde_json::json!([{"primitives": [{"attributes": attributes, "indices": left, "material": 0}, {"attributes": attributes, "indices": right, "material": 1}]}]));
        builder.set("materials", serde_json::json!([{"pbrMetallicRoughness": {"baseColorFactor": [1.0, 1.0, 1.0, 1.0]}}, {"pbrMetallicRoughness": {"baseColorFactor": [1.0, 1.0, 1.0, 1.0]}}]));
        let mut model = Model::parse(&builder.glb()).unwrap();
        model.images.push(crate::vrm::Image { width: 1, height: 1, rgba: vec![64, 64, 64, 255] });
        for material in &mut model.materials[..2] {
            (material.base_image, material.shade_image) = (Some(0), Some(0));
        }
        let mut add = |image: Option<crate::vrm::Image>| image.map(|image| {
            model.images.push(image);
            model.images.len() - 1
        });
        let own = crate::vrm::OwnLook { look: 0, emission: add(emission), matcap_mask: add(matcap_mask), brdf_map: None, module_masks: None };
        model.materials[0].own = Some(own);
        model.looks = Some(crate::vrm::expressions::Looks { index: None, materials: vec![look], decals: Vec::new(), matcaps: Vec::new(), matcap_masks: None, emission: None, clearcoat_maps: Vec::new(), cubes: Vec::new(), shades: Vec::new(), rim_tint: None });
        let skinned = model.skinned().unwrap();
        let mut renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [32, 32], crate::HEIGHT / PAGE_HEIGHT).unwrap();
        let mut appearance = renderer.appearance(&model, &skinned).unwrap();
        let placement = Mat4::from_translation(Vec3::new(0.0, crate::FLOOR, 0.0)) * Mat4::from_scale(Vec3::splat(crate::HEIGHT));
        appearance.update(&skinned, &model.worlds(&model.rest()), placement, &[]);
        if let Some(heard) = heard {
            appearance.hear(heard);
        }
        renderer.render(&appearance, [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None], Mat4::IDENTITY, 32).unwrap();
        let image = renderer.read().unwrap();
        (pixel(&image, 64, 8, 16), pixel(&image, 64, 24, 16))
    }

    /// A material naming its own look draws it with no atlas index, its emission through its own map or, with none,
    /// whole; one naming none draws lit as before, and only the first compiles emission.
    #[test]
    fn a_material_draws_its_own_look_and_emission_map_without_an_atlas() {
        let mut look = looks_test::look();
        look.emission = Some(crate::vrm::expressions::Emission { color: [1.0, 0.0, 0.0], strength: 1.0, hue: 0.0, shifts_hue: false, theme: None });
        for map in [Some(crate::vrm::Image { width: 1, height: 1, rgba: vec![255; 4] }), None] {
            let (glowing, plain) = own_look_drawn(look.clone(), map.clone(), None);
            assert!(glowing[0] >= plain[0].saturating_add(100) && glowing[1] == plain[1] && glowing[2] == plain[2], "{glowing:?} glows red over {plain:?} with map {map:?}");
        }
        let (dark, _) = own_look_drawn(look, Some(crate::vrm::Image { width: 1, height: 1, rgba: vec![0, 0, 0, 255] }), None);
        let (_, plain) = own_look_drawn(looks_test::look(), None, None);
        assert_eq!(dark, plain, "a black emission map holds the glow back");
    }

    /// A material's own matcap mask is read as the coverage its bytes hold, not decoded as colour.
    #[test]
    fn a_materials_own_matcap_mask_covers_by_its_bytes() {
        let mut look = looks_test::look();
        look.matcaps[0] = Some(crate::vrm::expressions::Matcap { texture: None, mode: crate::vrm::expressions::Mapping::Normal, border: 0.43, color: [1.0; 4], intensity: 1.0, base_mix: 0.0, replace: 1.0, multiply: 0.0, add: 0.0, screen: 0.0, mixed: 0.0, light_add: 0.0, emission: 0.0, light_mask: 0.0, hue: None, circle: None, theme: None });
        let mask = |value: u8| Some(crate::vrm::Image { width: 1, height: 1, rgba: vec![value, 255, 255, 255] });
        let ((whole, plain), (half, _)) = (own_look_drawn(look.clone(), None, mask(255)), own_look_drawn(look, None, mask(128)));
        let linear = |pixel: [u8; 4]| crate::vrm::srgb_to_linear(pixel[0] as f32 / 255.0);
        let share = (linear(half) - linear(plain)) / (linear(whole) - linear(plain));
        assert!((share - 128.0 / 255.0).abs() < 0.05, "a mask of 128 replaces {share} of the way to white, from {plain:?} to {whole:?}");
    }

    mod heard_test {
        use avatar_core::audio_link::poiyomi::{Band, CenterOut, Emission, Matcap, Term, Terms};
        use avatar_core::audio_link::{FILTERED, TEXELS, VU, WIDTH};

        pub fn terms(emission: Option<Emission>, matcaps: [Option<Matcap>; 4]) -> Terms {
            Terms { anim_toggle: 1.0, anim_toggle_property: "_AudioLinkAnimToggle".into(), smoothing: [0.0, 0.5, 0.0, 0.25], emission, matcaps }
        }

        pub fn term(band: Band, range: [f32; 2]) -> Option<Term> {
            Some(Term { band, range })
        }

        pub fn emission() -> Emission {
            Emission { add: term(Band::Volume, [0.1, 0.5]), multiply: term(Band::LowMid, [0.5, 1.5]), center_out: Some(CenterOut { band: Band::Bass, range: [0.0, 0.4], size: 0.2, duration: 0.5 }) }
        }

        /// A texture whose every texel a level or the centre-out could read holds a value of its own: the newest bass
        /// and its history one value, so wherever the centre-out reads it reads that.
        pub fn texture() -> Box<[f32; TEXELS]> {
            let mut texture = Box::new([0.0; TEXELS]);
            texture[..WIDTH].fill(0.6);
            for band in 1..4 {
                texture[band * WIDTH] = 0.1 * band as f32;
                for column in 0..16 {
                    texture[(FILTERED.1 + band) * WIDTH + column] = 0.05 + 0.01 * column as f32 + 0.2 * band as f32;
                }
            }
            texture[VU.1 * WIDTH + VU.0] = 0.7;
            texture
        }
    }

    fn linear_red(pixel: [u8; 4]) -> f32 {
        crate::vrm::srgb_to_linear(pixel[0] as f32 / 255.0)
    }

    /// The emission a lit material glows, drawn red over its grey neighbour, red over its look's base.
    fn glowed(look: &crate::vrm::expressions::Look, heard: Option<&[f32; avatar_core::audio_link::TEXELS]>) -> f32 {
        let (glowing, plain) = own_look_heard(look.clone(), None, None, heard);
        linear_red(glowing) - linear_red(plain)
    }

    /// The first emission's strength drawn as avatar-core's `Terms::emission_strength` computes it from the texture a
    /// world sends, the levels through each band's smoothing; as saved while the anim toggle is off or no world sends one;
    /// from the overrides, the volume silent, where it overrides them and no world sends one.
    #[test]
    fn audio_link_moves_the_first_emissions_strength_as_avatar_core_computes_it() {
        use crate::vrm::expressions::{AudioLink, Emission};
        let texture = heard_test::texture();
        let mut look = looks_test::look();
        let strength = 0.2;
        look.emission = Some(Emission { color: [1.0, 0.0, 0.0], strength, hue: 0.0, shifts_hue: false, theme: None });
        let heard = |anim_toggle: f32| {
            let mut look = look.clone();
            look.audio_link = Some(AudioLink { terms: avatar_core::audio_link::poiyomi::Terms { anim_toggle, ..heard_test::terms(Some(heard_test::emission()), Default::default()) }, overrides: None });
            look
        };
        let terms = heard(1.0).audio_link.unwrap().terms;
        let expected = terms.emission_strength(&texture, 1.0, strength, 1.0);
        assert!((expected - strength).abs() > 0.2, "the texture moves the strength: {expected}");
        let drawn = glowed(&heard(1.0), Some(&texture));
        assert!((drawn - expected).abs() < 0.01, "drawn {drawn}, avatar-core {expected}");
        for (toggle, sent, why) in [(0.0, true, "the anim toggle off"), (1.0, false, "no world sending AudioLink")] {
            let kept = glowed(&heard(toggle), sent.then_some(&*texture));
            assert!((kept - strength).abs() < 0.01, "{why} keeps the saved strength {strength}: {kept}");
        }
        let overrides = [0.3, 0.9, 0.0, 0.0];
        let plain = avatar_core::audio_link::poiyomi::Emission { center_out: None, ..heard_test::emission() };
        let mut overridden = look.clone();
        overridden.audio_link = Some(AudioLink { terms: heard_test::terms(Some(plain.clone()), Default::default()), overrides: Some(overrides) });
        let mut levels = Box::new([0.0; avatar_core::audio_link::TEXELS]);
        for (band, level) in overrides.into_iter().enumerate() {
            levels[band * avatar_core::audio_link::WIDTH] = level;
        }
        let unsmoothed = avatar_core::audio_link::poiyomi::Terms { smoothing: [0.0; 4], ..heard_test::terms(Some(plain), Default::default()) };
        let expected = unsmoothed.emission_strength(&levels, 1.0, strength, 1.0);
        let drawn = glowed(&overridden, None);
        assert!((drawn - expected).abs() < 0.01, "with no world sending AudioLink the overrides are the levels, the volume silent: drawn {drawn}, expected {expected}");
        let sent = overridden.audio_link.as_ref().unwrap().terms.emission_strength(&texture, 1.0, strength, 1.0);
        let drawn = glowed(&overridden, Some(&texture));
        assert!((drawn - sent).abs() < 0.01, "a world sending AudioLink overrides the overrides: drawn {drawn}, expected {sent}");
    }

    /// The centre-out reads its band's row of history at the column its duration lays at the surface's angle to the
    /// view, nearly square to it here: the newest values for a positive duration, the middle of the row for -1.
    #[test]
    fn the_centre_out_reads_its_bands_history_by_the_surfaces_angle_to_the_view() {
        use avatar_core::audio_link::poiyomi::{Band, CenterOut, Emission};
        use avatar_core::audio_link::{TEXELS, WIDTH};
        let mut texture = Box::new([1.0; TEXELS]);
        let ramp = |column: usize| 0.2 + 0.6 * column as f32 / (WIDTH - 1) as f32;
        for column in 0..WIDTH {
            texture[WIDTH + column] = ramp(column);
        }
        let drawn = |duration: f32| {
            let mut look = looks_test::look();
            look.emission = Some(crate::vrm::expressions::Emission { color: [1.0, 0.0, 0.0], strength: 0.0, hue: 0.0, shifts_hue: false, theme: None });
            let center_out = Some(CenterOut { band: Band::LowMid, range: [0.0, 1.0], size: 0.0, duration });
            look.audio_link = Some(crate::vrm::expressions::AudioLink { terms: heard_test::terms(Some(Emission { add: None, multiply: None, center_out }), Default::default()), overrides: None });
            glowed(&look, Some(&texture))
        };
        let (newest, middle) = (drawn(0.5), drawn(-1.0));
        assert!((ramp(0) - 0.01..ramp(3) + 0.01).contains(&newest), "the newest columns: {newest}");
        assert!((ramp(57) - 0.01..ramp(64) + 0.01).contains(&middle), "the middle columns: {middle}");
    }

    /// A matcap's AudioLink terms add to its intensity (not below none), its emission (lighting one that has none) and its
    /// alpha (within 0 and 1), at the levels avatar-core reads, or at silent ones while the anim toggle is off.
    #[test]
    fn audio_link_adds_to_a_matcaps_intensity_emission_and_alpha() {
        use avatar_core::audio_link::poiyomi::{Band, Matcap, Term, Terms};
        let texture = heard_test::texture();
        let (intensity, emission, alpha) = (1.0, 0.0, 0.5);
        let drawn = |terms: &Terms| {
            let mut look = looks_test::look();
            look.matcaps[2] = Some(crate::vrm::expressions::Matcap { texture: None, color: [1.0, 1.0, 1.0, alpha], intensity, replace: 0.0, emission, hue: None, ..looks_test::matcap() });
            look.audio_link = Some(crate::vrm::expressions::AudioLink { terms: terms.clone(), overrides: None });
            glowed(&look, Some(&texture))
        };
        let expected = |terms: &Terms| {
            let levels = terms.levels(&texture, terms.anim_toggle).unwrap_or_default();
            let matcap = terms.matcaps[2].as_ref().unwrap();
            let add = |term: &Option<Term>| term.as_ref().map_or(0.0, |term| term.value(&levels));
            (intensity + add(&matcap.intensity_add)).max(0.0) * (emission + add(&matcap.emission_add)) * (alpha + add(&matcap.alpha_add)).clamp(0.0, 1.0)
        };
        let matcap = |alpha_add: [f32; 2], emission_add: [f32; 2], intensity_add: [f32; 2]| Matcap { alpha_add: heard_test::term(Band::Bass, alpha_add), emission_add: heard_test::term(Band::Treble, emission_add), intensity_add: heard_test::term(Band::HighMid, intensity_add) };
        let slot = |matcap: Matcap| [None, None, Some(matcap), None];
        let moved = heard_test::terms(None, slot(matcap([0.0, 0.4], [0.1, 0.5], [-0.5, 0.0])));
        for (terms, why) in [(moved.clone(), "heard"), (Terms { anim_toggle: 0.0, ..moved }, "toggled off"), (heard_test::terms(None, slot(matcap([0.9, 0.9], [0.5, 0.5], [-2.0, -2.0]))), "no intensity"), (heard_test::terms(None, slot(matcap([0.9, 0.9], [0.5, 0.5], [0.0, 0.0]))), "whole alpha")] {
            let (drawn, expected) = (drawn(&terms), expected(&terms));
            assert!((drawn - expected).abs() < 0.01, "{why}: drawn {drawn}, expected {expected}");
        }
    }

    #[test]
    fn each_band_is_read_at_the_texel_avatar_cores_level_reads() {
        use avatar_core::audio_link::poiyomi::{level, Band};
        let texture: Box<[f32; avatar_core::audio_link::TEXELS]> = (0..avatar_core::audio_link::TEXELS).map(|at| at as f32).collect::<Vec<_>>().try_into().unwrap();
        for band in [Band::Bass, Band::LowMid, Band::HighMid, Band::Treble, Band::Volume] {
            for smoothing in (0..=40).map(|step| step as f32 / 40.0).chain([1e-6, 0.999_9]) {
                assert_eq!(texture[level_texel(band, smoothing) as usize], level(&texture, band, smoothing), "{band:?} at smoothing {smoothing}");
            }
        }
    }

    #[test]
    fn a_looks_audio_link_terms_pack_as_the_shader_reads_them() {
        use avatar_core::audio_link::poiyomi::{Band, Matcap, Terms};
        let terms = Terms { anim_toggle: 0.5, ..heard_test::terms(Some(heard_test::emission()), [None, Some(Matcap { alpha_add: None, emission_add: heard_test::term(Band::Volume, [0.0, 2.0]), intensity_add: None }), None, None]) };
        let data = heard_data(&crate::vrm::expressions::AudioLink { terms: terms.clone(), overrides: Some([0.1, 0.2, 0.3, 0.4]) });
        assert_eq!(data.bands, [Band::Bass, Band::LowMid, Band::HighMid, Band::Treble].map(|band| level_texel(band, terms.smoothing[band as usize])));
        assert_eq!(data.volume, level_texel(Band::Volume, 0.0));
        assert_eq!((data.toggle, data.overridden, data.overrides), (0.5, 1, [0.1, 0.2, 0.3, 0.4]));
        let term = |data: TermData| (data.range, data.band, data.present);
        assert_eq!(term(data.add), ([0.1, 0.5], Band::Volume as u32, 1));
        assert_eq!(term(data.multiply), ([0.5, 1.5], Band::LowMid as u32, 1));
        let center = data.center_out;
        assert_eq!((center.range, center.size, center.duration, center.band, center.present), ([0.0, 0.4], 0.2, 0.5, Band::Bass as u32, 1));
        assert_eq!(data.matcap_emission.map(term), [([0.0; 2], 0, 0), ([0.0, 2.0], Band::Volume as u32, 1), ([0.0; 2], 0, 0), ([0.0; 2], 0, 0)]);
        assert!(data.matcap_alpha.iter().chain(&data.matcap_intensity).all(|data| data.present == 0), "an absent term is left out");
        let bare = heard_data(&crate::vrm::expressions::AudioLink { terms: heard_test::terms(None, Default::default()), overrides: None });
        assert_eq!((bare.overridden, bare.add.present, bare.multiply.present, bare.center_out.present), (0, 0, 0, 0));
    }

    /// How long after its first capture `look_drawn` takes its second: a third of the twenty seconds a theme colour's
    /// hue turns once in at a speed of one.
    const LATER: f64 = 20.0 / 3.0;

    /// Two quads over the left and right texels of a 2x1 atlas of `rgba`, the left one's material carrying `look`, drawn
    /// at the start and `LATER`: the left quad's pixel each time, and whether the right one stayed as it was.
    fn look_drawn(rgba: [u8; 4], look: crate::vrm::expressions::Look, matcaps: Vec<crate::vrm::Image>) -> ([u8; 4], [u8; 4], bool) {
        coat_drawn(rgba, look, matcaps, Vec::new(), Vec::new(), Quat::IDENTITY, |_| Vec3::Z)
    }

    /// `look_drawn` with `clearcoat_maps`, read through a second UV equal to the first, and `cubes`. The
    /// figure's model space is `turn`ed in the space it is placed in, where it stands and faces as it does unturned, so
    /// it draws the same but for what its model space reaches. `normal` is a corner's normal there by its x.
    #[allow(clippy::too_many_arguments)]
    fn coat_drawn(rgba: [u8; 4], look: crate::vrm::expressions::Look, matcaps: Vec<crate::vrm::Image>, clearcoat_maps: Vec<crate::vrm::Image>, cubes: Vec<crate::vrm::Image>, turn: Quat, normal: fn(f32) -> Vec3) -> ([u8; 4], [u8; 4], bool) {
        shader_drawn(AVATAR_SHADER.clone(), rgba, look, matcaps, clearcoat_maps, cubes, turn, normal)
    }

    #[allow(clippy::too_many_arguments)]
    fn shader_drawn(shader: std::sync::Arc<Shader>, rgba: [u8; 4], look: crate::vrm::expressions::Look, matcaps: Vec<crate::vrm::Image>, clearcoat_maps: Vec<crate::vrm::Image>, cubes: Vec<crate::vrm::Image>, turn: Quat, normal: fn(f32) -> Vec3) -> ([u8; 4], [u8; 4], bool) {
        let mut builder = crate::vrm::tests::Builder::new(serde_json::json!({"VRMC_vrm": {"humanoid": {"humanBones": {}}}}));
        let corners = [[-1.0, 0.0], [0.0, 0.0], [0.0, 1.0], [-1.0, 1.0], [0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        let position = builder.accessor("VEC3", &corners.iter().flat_map(|&[x, y]| (turn.inverse() * Vec3::new(x, y, 0.0)).to_array()).collect::<Vec<_>>());
        let normal = builder.accessor("VEC3", &corners.iter().flat_map(|&[x, _]| (turn.inverse() * normal(x)).to_array()).collect::<Vec<_>>());
        let uv = builder.accessor("VEC2", &[[0.25, 0.25].repeat(4), [0.75, 0.25].repeat(4)].concat());
        let indices = builder.indices(&[0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7]);
        builder.set("nodes", serde_json::json!([{"mesh": 0}]));
        builder.set("meshes", serde_json::json!([{"primitives": [{"attributes": {"POSITION": position, "NORMAL": normal, "TEXCOORD_0": uv, "TEXCOORD_1": uv}, "indices": indices, "material": 0}]}]));
        builder.set("materials", serde_json::json!([{"pbrMetallicRoughness": {"baseColorFactor": [1.0, 1.0, 1.0, 1.0]}}]));
        let mut model = Model::parse(&builder.glb()).unwrap();
        model.images.push(crate::vrm::Image { width: 1, height: 1, rgba: rgba.to_vec() });
        model.materials[0].base_image = Some(0);
        model.materials[0].shade_image = Some(0);
        model.looks = Some(crate::vrm::expressions::Looks {
            index: Some(crate::vrm::Image { width: 2, height: 1, rgba: vec![1, 0, 0, 255, 0, 0, 0, 255] }),
            materials: vec![look],
            decals: vec![crate::vrm::Image { width: 1, height: 1, rgba: vec![0, 255, 0, 255] }],
            matcaps,
            matcap_masks: None,
            emission: Some(crate::vrm::Image { width: 1, height: 1, rgba: vec![255; 4] }),
            clearcoat_maps,
            shades: Vec::new(),
            rim_tint: None,
            cubes,
        });
        let skinned = model.skinned().unwrap();
        let worlds = model.worlds(&model.rest());
        let placement = Mat4::from_translation(Vec3::new(0.0, crate::FLOOR, 0.0)) * Mat4::from_scale(Vec3::splat(crate::HEIGHT)) * Mat4::from_quat(turn);
        let mut renderer = Renderer::shaded(Rc::new(Gpu::new(None).unwrap()), [32, 32], crate::HEIGHT / PAGE_HEIGHT, shader).unwrap();
        let mut appearance = renderer.appearance(&model, &skinned).unwrap();
        let eyes = [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None];
        let mut capture = |skinned: &Skinned, seconds: f64| {
            appearance.seconds = seconds;
            appearance.update(skinned, &worlds, placement, &[]);
            renderer.render(&appearance, eyes, Mat4::IDENTITY, 32).unwrap();
            renderer.read().unwrap()
        };
        let before = capture(&skinned, 0.0);
        let after = capture(&skinned, LATER);
        (pixel(&before, 64, 8, 16), pixel(&after, 64, 8, 16), pixel(&before, 64, 24, 16) == pixel(&after, 64, 24, 16))
    }

    #[test]
    fn a_flat_material_draws_its_albedo_under_its_cap_whichever_way_it_faces() {
        let mut flat = looks_test::look();
        flat.lighting = crate::vrm::expressions::Lighting::Flat { cap: Some(1.0), shadow: None };
        let (drawn, _, _) = look_drawn([128, 64, 32, 255], flat.clone(), Vec::new());
        assert!(drawn[..3].iter().zip([128, 64, 32]).all(|(&a, b)| a.abs_diff(b) <= 2), "capped at 1 under the overlay's lights, the albedo as its texture holds it: {drawn:?}");
        let (lit, _, _) = look_drawn([128, 64, 32, 255], looks_test::look(), Vec::new());
        assert!(lit[..3].iter().zip([128, 64, 32]).any(|(&a, b)| a.abs_diff(b) > 8), "a lit material facing the viewer is shaded by its lights' angles: {lit:?}");
        flat.lighting = crate::vrm::expressions::Lighting::Flat { cap: None, shadow: None };
        let (uncapped, _, _) = look_drawn([128, 64, 32, 255], flat, Vec::new());
        assert!(uncapped[0] > 140, "uncapped, it takes its main and ambient light whole: {uncapped:?}");
    }

    /// What `faces_drawn` lays beyond its look: the looks' decal and matcap images, shade layers and rim tint, and whether the quads turn their back faces to the viewer, drawn two-sided.
    #[derive(Default)]
    struct Faces {
        decals: Vec<crate::vrm::Image>,
        matcaps: Vec<crate::vrm::Image>,
        shades: Vec<crate::vrm::Image>,
        rim_tint: Option<crate::vrm::Image>,
        back: bool,
    }

    /// Two quads facing the viewer whose vertex normals are `normals`, left and right, both of a one-texel atlas of
    /// `rgba` whose material carries `look`, with `faces`: the pixel at the middle of each.
    fn faces_drawn(rgba: [u8; 4], look: crate::vrm::expressions::Look, normals: [[f32; 3]; 2], faces: Faces) -> [[u8; 4]; 2] {
        let mut builder = crate::vrm::tests::Builder::new(serde_json::json!({"VRMC_vrm": {"humanoid": {"humanBones": {}}}}));
        let position = builder.accessor("VEC3", &[-1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, -1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0]);
        let normal = builder.accessor("VEC3", &normals.map(|normal| Vec3::from(normal).normalize().to_array().repeat(4)).concat());
        let uv = builder.accessor("VEC2", &[0.5, 0.5].repeat(8));
        let indices = builder.indices(if faces.back { &[0, 2, 1, 0, 3, 2, 4, 6, 5, 4, 7, 6] } else { &[0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7] });
        builder.set("nodes", serde_json::json!([{"mesh": 0}]));
        builder.set("meshes", serde_json::json!([{"primitives": [{"attributes": {"POSITION": position, "NORMAL": normal, "TEXCOORD_0": uv}, "indices": indices, "material": 0}]}]));
        builder.set("materials", serde_json::json!([{"doubleSided": faces.back, "pbrMetallicRoughness": {"baseColorFactor": [1.0, 1.0, 1.0, 1.0]}}]));
        let mut model = Model::parse(&builder.glb()).unwrap();
        model.images.push(crate::vrm::Image { width: 1, height: 1, rgba: rgba.to_vec() });
        model.materials[0].base_image = Some(0);
        model.looks = Some(crate::vrm::expressions::Looks { index: Some(crate::vrm::Image { width: 1, height: 1, rgba: vec![1, 0, 0, 255] }), materials: vec![look], decals: faces.decals, matcaps: faces.matcaps, matcap_masks: None, emission: None, clearcoat_maps: Vec::new(), cubes: Vec::new(), shades: faces.shades, rim_tint: faces.rim_tint });
        let pixels = draw(&model, &model.rest(), [32, 32], [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None], Vec3::ZERO);
        [8, 24].map(|x| pixel(&pixels, 64, x, 16))
    }

    fn texel(rgb: [u8; 3]) -> crate::vrm::Image {
        crate::vrm::Image { width: 1, height: 1, rgba: vec![rgb[0], rgb[1], rgb[2], 255] }
    }

    #[test]
    fn a_shadowed_flat_material_takes_its_shade_colour_turned_from_the_key_light() {
        use crate::vrm::expressions::{Lighting, Shadow};
        let mut look = looks_test::look();
        look.lighting = Lighting::Flat { cap: Some(1.0), shadow: Some(Shadow { border: 0.5, blur: 0.1, strength: 1.0, second: None, edge: None }) };
        let [toward, away] = [[0.4685, 0.7496, 0.5622], [-0.4685, -0.7496, 0.5622]];
        let [lit, dark] = faces_drawn([128, 64, 32, 255], look.clone(), [toward, away], Faces { shades: vec![texel([40, 20, 30])], ..Faces::default() });
        assert!(lit[..3].iter().zip([128, 64, 32]).all(|(&a, b)| a.abs_diff(b) <= 2), "the side facing the key light draws the albedo: {lit:?}");
        assert!(dark[..3].iter().zip([40, 20, 30]).all(|(&a, b)| a.abs_diff(b) <= 2), "the side turned from it draws the shade colour: {dark:?}");
        let [_, brighter] = faces_drawn([128, 64, 32, 255], look, [toward, away], Faces { shades: vec![texel([200, 20, 30])], ..Faces::default() });
        assert!(brighter[..3].iter().zip([128, 20, 30]).all(|(&a, b)| a.abs_diff(b) <= 2), "a shade never outshines the albedo: {brighter:?}");
    }

    #[test]
    fn a_multilayer_material_turns_from_the_key_light_to_its_tint_by_its_shadow_strength() {
        use crate::vrm::expressions::{Lighting, Multilayer, ShadowEdge, ShadowLayer};
        let plain = Multilayer { eased: false, tint: [0.5, 0.25, 1.0], border: 0.5, blur: 0.1, deeper: [None, None], main: 0.0, edge: None, ignore_ambient: 1.0, environment: 0.0, strength: 1.0, nonlinear: true };
        let drawn = |shadow: Multilayer| {
            let mut look = looks_test::look();
            look.lighting = Lighting::Multilayer { cap: Some(1.0), shadow };
            faces_drawn([128, 64, 32, 255], look, [[0.4685, 0.7496, 0.5622], [-0.4685, -0.7496, 0.5622]], Faces::default())
        };
        let linear = |c: u8| ((c as f32 / 255.0 + 0.055) / 1.055).powf(2.4);
        let srgb = |value: f32| ((1.055 * value.powf(1.0 / 2.4) - 0.055) * 255.0).round() as u8;
        let lit_by = |light: [f32; 3]| [0, 1, 2].map(|k| srgb(linear([128, 64, 32][k]) * light[k]));
        let near = |drawn: [u8; 4], expected: [u8; 3]| drawn[..3].iter().zip(expected).all(|(&a, b)| a.abs_diff(b) <= 2);
        let [lit, dark] = drawn(plain.clone());
        assert!(near(lit, [128, 64, 32]), "the side facing the key light draws the albedo under the capped light: {lit:?}");
        assert!(near(dark, lit_by([0.5, 0.25, 1.0])), "the side turned from it draws the albedo lit by the tint: {dark:?}");
        let [_, half] = drawn(Multilayer { strength: 0.5, ..plain.clone() });
        assert!(near(half, lit_by([0.75, 0.625, 1.0])), "shadow strength takes the tint that far: {half:?}");
        let [_, second] = drawn(Multilayer { deeper: [Some(ShadowLayer { tint: [1.0, 0.0, 0.5], weight: 0.5, border: 0.5, blur: 0.3 }), None], ..plain.clone() });
        assert!(near(second, lit_by([0.75, 0.125, 0.75])), "past its border a deeper layer takes the tint by its weight: {second:?}");
        let [_, based] = drawn(Multilayer { main: 1.0, ..plain.clone() });
        let tinted = [0, 1, 2].map(|k| linear([128, 64, 32][k]) * [0.5, 0.25, 1.0][k]);
        assert!(near(based, lit_by(tinted)), "base colour blend tints the shadow by the albedo: {based:?}");
        let [_, edged] = drawn(Multilayer { edge: Some(ShadowEdge { color: [1.0, 0.0, 0.0], range: 1.0 }), ..plain.clone() });
        let toward = (0.5 + 0.5 * Vec3::new(-0.4685, -0.7496, 0.5622).normalize().dot(Vec3::new(0.4685, 0.7496, 0.5622).normalize())) / 0.55;
        let lifted = 0.5 + 0.5 * toward * toward * (3.0 - 2.0 * toward);
        assert!(near(edged, lit_by([lifted, 0.25, 1.0])), "the border colour lifts the tint towards white across the widened border: {edged:?} against {lifted}");
        let [lit_linear, dark_linear] = drawn(Multilayer { nonlinear: false, ..plain.clone() });
        assert!(near(lit_linear, [128, 64, 32]) && near(dark_linear, lit_by([0.5, 0.25, 1.0])), "a linear border reaches the same ends: {lit_linear:?} {dark_linear:?}");
        let [lit_eased, dark_eased] = drawn(Multilayer { eased: true, border: 0.25, blur: 0.02, ..plain.clone() });
        let [_, dark_plain] = drawn(Multilayer { border: 0.25, blur: 0.02, ..plain.clone() });
        assert!(near(lit_eased, [128, 64, 32]) && near(dark_eased, lit_by([0.5, 0.25, 1.0])) && near(dark_plain, [128, 64, 32]), "an eased light map falls below a border the half-Lambert term clears: {dark_eased:?} {dark_plain:?}");
        let [_, third] = drawn(Multilayer { deeper: [None, Some(ShadowLayer { tint: [0.0, 1.0, 0.0], weight: 1.0, border: 0.5, blur: 0.1 })], ..plain.clone() });
        assert!(near(third, lit_by([0.0, 1.0, 0.0])), "the third layer takes the tint past its border: {third:?}");
        let [_, short] = drawn(Multilayer { deeper: [Some(ShadowLayer { tint: [1.0, 0.0, 0.5], weight: 1.0, border: 0.1, blur: 0.02 }), None], ..plain.clone() });
        assert!(near(short, lit_by([0.5, 0.25, 1.0])), "a deeper layer short of its own border leaves the tint: {short:?}");
        let ambient = (Lights::PAGE.sky + Lights::PAGE.ground) * 0.5;
        let [_, dim] = drawn(Multilayer { ignore_ambient: 0.0, ..plain.clone() });
        assert!(near(dim, lit_by([0.5 * ambient.x, 0.25 * ambient.y, ambient.z])), "a shadow ignoring no ambient light is lit by it: {dim:?}");
        let [_, surround] = drawn(Multilayer { ignore_ambient: 0.0, environment: 1.0, ..plain });
        let towards = [0.5 * ambient.x, 0.25 * ambient.y, ambient.z].iter().zip(ambient.to_array()).map(|(shade, by)| shade + (1.0 - shade) * by).collect::<Vec<_>>();
        assert!(near(surround, lit_by([towards[0], towards[1], towards[2]])), "env strength moves the shadow towards the light by the ambient light: {surround:?}");
    }

    #[test]
    fn a_shade_keeps_of_what_a_decal_makes_of_the_albedo_the_share_it_keeps_of_each_channel() {
        use crate::vrm::expressions::{Decal, DecalBlend, Lighting, SecondShadow, Shadow};
        const ALBEDO: [u8; 3] = [230, 128, 0];
        const DECAL: [u8; 3] = [128, 230, 128];
        let linear = |c: u8| ((c as f32 / 255.0 + 0.055) / 1.055).powf(2.4);
        // Of a channel the albedo lacks, here blue, a shade keeps its share of the whole colour.
        let kept = |shade: [u8; 3], drawn: [u8; 3]| {
            let whole = shade.map(linear).iter().sum::<f32>() / ALBEDO.map(linear).iter().sum::<f32>();
            [0, 1, 2].map(|k| {
                let share = if ALBEDO[k] == 0 { whole } else { linear(shade[k]) / linear(ALBEDO[k]) };
                let value = linear(shade[k]) + (linear(drawn[k]) - linear(ALBEDO[k])) * share;
                ((1.055 * value.max(0.0).powf(1.0 / 2.4) - 0.055) * 255.0).round().max(0.0) as u8
            })
        };
        let [toward, away] = [[0.4685, 0.7496, 0.5622], [-0.4685, -0.7496, 0.5622]];
        for (second, shade) in [(None, [128, 64, 0]), (Some(SecondShadow { border: 0.5, blur: 0.1, weight: 1.0 }), [64, 128, 0])] {
            let mut look = looks_test::look();
            look.lighting = Lighting::Flat { cap: Some(1.0), shadow: Some(Shadow { border: 0.5, blur: 0.1, strength: 1.0, second: second.clone(), edge: None }) };
            let shades = if second.is_some() { vec![texel([128, 64, 0]), texel(shade)] } else { vec![texel(shade)] };
            let drawn = |look: &crate::vrm::expressions::Look| faces_drawn([ALBEDO[0], ALBEDO[1], ALBEDO[2], 255], look.clone(), [toward, away], Faces { shades: shades.clone(), decals: vec![texel(DECAL)], ..Faces::default() });
            let near = |drawn: [u8; 4], expected: [u8; 3]| drawn[..3].iter().zip(expected).all(|(&a, b)| a.abs_diff(b) <= 4);
            let [_, rest] = drawn(&look);
            assert!(near(rest, shade), "the side turned from the key light draws the shade: {rest:?}");
            look.decals[0] = Some(Decal { alpha: 1.0, intensity: 1.0, color_blend: DecalBlend::Replace, image: 0, hue: None });
            let [lit, dark] = drawn(&look);
            assert!(near(lit, DECAL) && near(dark, kept(shade, DECAL)), "under an opaque decal the shade keeps of the decal the share of each channel it keeps of the albedo: {lit:?}, {dark:?} for {:?}", kept(shade, DECAL));
        }
    }

    /// An image of `side` texels, red over its top half, blue over its lower right and green over its lower left.
    fn quartered(side: u32) -> crate::vrm::Image {
        let rgba = (0..side * side).flat_map(|at| match (at % side, at / side) {
            (_, row) if row < side / 2 => [255, 0, 0, 255],
            (column, _) if column >= side / 2 => [0, 0, 255, 255],
            _ => [0, 255, 0, 255],
        }).collect();
        crate::vrm::Image { width: side, height: side, rgba }
    }

    #[test]
    fn a_matcap_shows_its_top_to_a_normal_turned_up_and_its_right_to_one_turned_right() {
        let mut look = looks_test::look();
        look.lighting = crate::vrm::expressions::Lighting::Flat { cap: Some(1.0), shadow: None };
        look.matcaps[0] = Some(crate::vrm::expressions::Matcap { hue: None, ..looks_test::matcap() });
        let [up, right] = faces_drawn([128, 128, 128, 255], look, [[0.0, 0.7, 0.7], [0.7, -0.3, 0.65]], Faces { matcaps: vec![quartered(8)], ..Faces::default() });
        assert!(up[0] > 200 && up[1] < 40 && up[2] < 40, "a normal turned up takes the matcap's top, red: {up:?}");
        assert!(right[2] > 200 && right[0] < 40 && right[1] < 40, "a normal turned right takes its lower right, blue: {right:?}");
    }

    /// Poiyomi's reflection matcap reads the view reflected in Unity's axes, these mirrored through X: a surface turned
    /// right reflects the view right here, which is left there.
    #[test]
    fn a_reflection_matcap_shows_its_top_to_a_normal_turned_up_and_its_left_to_one_turned_right() {
        let mut look = looks_test::look();
        look.lighting = crate::vrm::expressions::Lighting::Flat { cap: Some(1.0), shadow: None };
        look.matcaps[0] = Some(crate::vrm::expressions::Matcap { hue: None, mode: crate::vrm::expressions::Mapping::Reflection, ..looks_test::matcap() });
        let [up, right] = faces_drawn([128, 128, 128, 255], look, [[0.0, 0.38, 0.92], [0.3, -0.2, 0.93]], Faces { matcaps: vec![quartered(8)], ..Faces::default() });
        assert!(up[0] > 200 && up[1] < 40 && up[2] < 40, "a normal turned up reflects into the matcap's top, red: {up:?}");
        assert!(right[1] > 200 && right[0] < 40 && right[2] < 40, "a normal turned right reflects into its lower left, green: {right:?}");
    }

    #[test]
    fn a_rim_shade_darkens_the_surface_turning_from_the_view() {
        use crate::vrm::expressions::{Lighting, RimShade};
        let mut look = looks_test::look();
        look.lighting = Lighting::Flat { cap: Some(1.0), shadow: None };
        let [square, grazing] = [[0.0, 0.0, 1.0], [1.0, 0.0, 0.5]];
        let plain = faces_drawn([128, 64, 32, 255], look.clone(), [square, grazing], Faces::default());
        let shade = RimShade { color: [1.0, 0.25, 0.0], strength: 1.0, border: 0.5, blur: 0.8, power: 1.0 };
        let drawn = |shade: RimShade| faces_drawn([128, 64, 32, 255], crate::vrm::expressions::Look { rim_shade: Some(shade), ..look.clone() }, [square, grazing], Faces::default());
        let [facing, shaded] = drawn(shade.clone());
        assert_eq!(facing, plain[0], "a surface square to the view takes no rim shade");
        assert!(shaded[0] == plain[1][0] && shaded[1] + 20 < plain[1][1] && shaded[2] + 10 < plain[1][2] && shaded[2] > 0, "a surface part of the way across the band is multiplied part of the way to the rim shade's colour: {shaded:?} under {:?}", plain[1]);
        let [_, squared] = drawn(RimShade { power: 2.0, ..shade.clone() });
        assert!(squared[1] > shaded[1] + 5 && squared[1] + 5 < plain[1][1], "a higher power lowers the fresnel term and so darkens less: {squared:?} between {shaded:?} and {:?}", plain[1]);
        let [_, late] = drawn(RimShade { border: 1.0, blur: 0.0, ..shade.clone() });
        assert_eq!(late, plain[1], "a band no turn reaches leaves it as it was");
        let [_, half] = drawn(RimShade { strength: 0.5, ..shade.clone() });
        assert!(half[0] == plain[1][0] && half[1] > shaded[1] + 5 && half[1] + 5 < plain[1][1], "half its strength darkens half as far: {half:?} between {shaded:?} and {:?}", plain[1]);
        let [_, whole] = drawn(RimShade { border: 0.0, blur: 0.0, ..shade.clone() });
        assert!(whole[0] == plain[1][0] && whole[2] == 0, "past the band the colour is multiplied by the rim shade's whole: {whole:?} under {:?}", plain[1]);
        look.rim_shade = Some(shade);
        let behind = [[0.0, 0.0, -1.0], [-1.0, 0.0, -0.5]];
        let back = || Faces { back: true, ..Faces::default() };
        let [_, unshaded] = faces_drawn([128, 64, 32, 255], crate::vrm::expressions::Look { rim_shade: None, ..look.clone() }, behind, back());
        let [_, behind_shaded] = faces_drawn([128, 64, 32, 255], look, behind, back());
        assert!(behind_shaded[1] + 20 < unshaded[1], "a back face turning from the view is darkened too: {behind_shaded:?} under {unshaded:?}");
    }

    #[test]
    fn a_rim_brightens_the_surface_turning_from_the_view() {
        use crate::vrm::expressions::{Lighting, Rim};
        let mut look = looks_test::look();
        look.lighting = Lighting::Flat { cap: Some(1.0), shadow: None };
        let [square, grazing] = [[0.0, 0.0, 1.0], [1.0, 0.0, 0.15]];
        let plain = faces_drawn([128, 64, 32, 255], look.clone(), [square, grazing], Faces::default());
        look.rim = Some(Rim { color: [0.0, 0.0, 1.0], strength: 1.0, main: 0.0, border: 0.5, blur: 0.1, power: 1.0, lit: 1.0, shadow_mask: 0.0, backface: false });
        let [facing, rimmed] = faces_drawn([128, 64, 32, 255], look.clone(), [square, grazing], Faces::default());
        assert_eq!(facing, plain[0], "a surface square to the view takes no rim");
        assert!(rimmed[2] > plain[1][2] + 100 && rimmed[..2] == plain[1][..2], "the grazing surface adds the rim's colour: {rimmed:?} over {:?}", plain[1]);
        let texel = |rgba: [u8; 4]| crate::vrm::Image { width: 1, height: 1, rgba: rgba.to_vec() };
        let tinted = |blue: u8, shades: usize| faces_drawn([128, 64, 32, 255], look.clone(), [square, grazing], Faces { shades: vec![texel([128, 64, 32, 255]); shades], rim_tint: Some(texel([255, 255, blue, 255])), ..Faces::default() })[1];
        for shades in 0..=2 {
            assert_eq!(tinted(0, shades), plain[1], "a rim tint without the rim's colour takes the rim away, after {shades} shade layers");
            let half = tinted(188, shades);
            assert!(half[2] > plain[1][2] + 20 && half[2] + 20 < rimmed[2], "a rim tint half the rim's colour in linear light adds part of it, after {shades} shade layers: {half:?} between {:?} and {rimmed:?}", plain[1]);
        }
        let behind = [[0.0, 0.0, -1.0], [-1.0, 0.0, -0.15]];
        let back = || Faces { back: true, ..Faces::default() };
        let [_, unlit] = faces_drawn([128, 64, 32, 255], crate::vrm::expressions::Look { rim: None, ..look.clone() }, behind, back());
        let [_, hidden] = faces_drawn([128, 64, 32, 255], look.clone(), behind, back());
        assert_eq!(hidden, unlit, "a rim hidden on back faces leaves a grazing back face as it was");
        let [_, shown] = faces_drawn([128, 64, 32, 255], crate::vrm::expressions::Look { rim: look.rim.clone().map(|rim| Rim { backface: true, ..rim }), ..look }, behind, back());
        assert!(shown[2] > unlit[2] + 100 && shown[..2] == unlit[..2], "one drawn on back faces adds its colour there: {shown:?} over {unlit:?}");
    }

    #[test]
    fn a_ramp_lit_material_takes_its_main_light_through_its_ramp() {
        use crate::vrm::expressions::Lighting;
        let mut look = looks_test::look();
        look.lighting = Lighting::Lit { ramp: Some(vec![1.0, 1.0]), shadow_tint: 0.5, cap: Some(1.0) };
        let (whole, _, _) = look_drawn([128, 64, 32, 255], look.clone(), Vec::new());
        assert!(whole[..3].iter().zip([128, 64, 32]).all(|(&a, b)| a.abs_diff(b) <= 2), "a ramp whole at every angle, capped at 1, draws the albedo as a flat one does: {whole:?}");
        look.lighting = Lighting::Lit { ramp: Some(vec![0.0, 0.0]), shadow_tint: 0.0, cap: None };
        let (dark, _, _) = look_drawn([128, 64, 32, 255], look.clone(), Vec::new());
        assert!(dark[0] < 100, "a ramp dark at every angle with no shadow tint leaves the ambient alone: {dark:?}");
        look.lighting = Lighting::Lit { ramp: Some(vec![0.0, 0.0]), shadow_tint: 1.0, cap: None };
        let (tinted, _, _) = look_drawn([128, 64, 32, 255], look, Vec::new());
        assert!(tinted[0] > dark[0] + 4 && tinted[2] <= dark[2] + 2, "a whole shadow tint lends the shade the albedo, its red more than its blue: {tinted:?} over {dark:?}");
    }

    #[test]
    fn a_decal_draws_at_its_saved_alpha() {
        let mut look = looks_test::look();
        look.decals[1] = Some(crate::vrm::expressions::Decal { alpha: 1.0, intensity: 1.0, color_blend: DecalBlend::Replace, image: 0, hue: None });
        let (shown, _, _) = look_drawn([255, 0, 0, 255], look.clone(), Vec::new());
        assert!(shown[1] > shown[0], "the texel's material lays its decal on with no surface value: {shown:?}");
        let (hidden, _, _) = look_drawn([255, 0, 0, 255], looks_test::look(), Vec::new());
        assert!(hidden[0] > hidden[1], "a slot without a decal draws none: {hidden:?}");
    }

    #[test]
    fn a_decal_draws_turned_by_its_saved_hue_shift() {
        let mut look = looks_test::look();
        let hue = crate::vrm::expressions::HueShift { shift: 0.0, space: 1.0, select: 1.0 };
        look.decals[1] = Some(crate::vrm::expressions::Decal { alpha: 1.0, intensity: 1.0, color_blend: DecalBlend::Replace, image: 0, hue: Some(hue.clone()) });
        let (rest, _, _) = look_drawn([0, 0, 0, 255], look.clone(), Vec::new());
        assert!(rest[1] > 2 * rest[2], "unturned, the green decal stays green: {rest:?}");
        look.decals[1].as_mut().unwrap().hue = Some(crate::vrm::expressions::HueShift { shift: 1.0 / 3.0, ..hue });
        let (saved, _, _) = look_drawn([0, 0, 0, 255], look, Vec::new());
        assert!(saved[2] > 2 * saved[1], "a third of a turn in HSV takes green to blue: {saved:?}");
    }

    #[test]
    fn a_material_draws_its_alpha_with_its_alpha_added() {
        let drawn = |alpha: Alpha, alpha_add: f32| {
            let mut builder = crate::vrm::tests::Builder::new(serde_json::json!({"VRMC_vrm": {"humanoid": {"humanBones": {}}}}));
            let position = builder.accessor("VEC3", &[-0.5, 0.0, 0.0, 0.5, 0.0, 0.0, 0.5, 1.0, 0.0, -0.5, 1.0, 0.0]);
            let normal = builder.accessor("VEC3", &[0.0, 0.0, 1.0].repeat(4));
            let indices = builder.indices(&[0, 1, 2, 0, 2, 3]);
            builder.set("nodes", serde_json::json!([{"mesh": 0}]));
            builder.set("meshes", serde_json::json!([{"primitives": [{"attributes": {"POSITION": position, "NORMAL": normal}, "indices": indices, "material": 0}]}]));
            builder.set("materials", serde_json::json!([{"pbrMetallicRoughness": {"baseColorFactor": [1.0, 1.0, 1.0, 0.75]}}]));
            let mut model = Model::parse(&builder.glb()).unwrap();
            model.materials[0].alpha = alpha;
            model.materials[0].alpha_add = alpha_add;
            let pixels = draw(&model, &model.rest(), [64, 64], [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None], Vec3::ZERO);
            pixel(&pixels, 128, 32, 32)[3]
        };
        assert_eq!(drawn(Alpha::Blend, 0.0), 191, "a blended surface covers by its colour's alpha");
        assert_eq!(drawn(Alpha::Blend, -0.5), 64, "lowered by what is added");
        assert_eq!(drawn(Alpha::Blend, 0.5), 255, "and no further than whole");
        assert_eq!(drawn(Alpha::Cutout(0.5), 0.0), 255);
        assert_eq!(drawn(Alpha::Cutout(0.5), -0.5), 0, "a cutout tests its cutoff against the alpha with the addition");
        assert_eq!(drawn(Alpha::Cutout(0.0), -1.0), 255, "clamped before the cutoff reads it");
    }

    /// A square quad textured black over the whole atlas, whose 8x8 look index gives material 1 the top-right quarter,
    /// `[0.5, 0.0, 1.0, 0.5]`, and its first slot `decal`: the quad's covered pixels, a 64-pixel-wide eye.
    fn decal_drawn(decal: crate::vrm::Image) -> Vec<u8> {
        let mut builder = crate::vrm::tests::Builder::new(serde_json::json!({"VRMC_vrm": {"humanoid": {"humanBones": {}}}}));
        let position = builder.accessor("VEC3", &[-0.5, 0.0, 0.0, 0.5, 0.0, 0.0, 0.5, 1.0, 0.0, -0.5, 1.0, 0.0]);
        let normal = builder.accessor("VEC3", &[0.0, 0.0, 1.0].repeat(4));
        let uv = builder.accessor("VEC2", &[0.0, 1.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0]);
        let indices = builder.indices(&[0, 1, 2, 0, 2, 3]);
        builder.set("nodes", serde_json::json!([{"mesh": 0}]));
        builder.set("meshes", serde_json::json!([{"primitives": [{"attributes": {"POSITION": position, "NORMAL": normal, "TEXCOORD_0": uv}, "indices": indices, "material": 0}]}]));
        builder.set("materials", serde_json::json!([{"pbrMetallicRoughness": {"baseColorFactor": [1.0, 1.0, 1.0, 1.0]}}]));
        let mut model = Model::parse(&builder.glb()).unwrap();
        model.images.push(crate::vrm::Image { width: 1, height: 1, rgba: vec![0, 0, 0, 255] });
        model.materials[0].base_image = Some(0);
        model.materials[0].shade_image = Some(0);
        let mut look = looks_test::look();
        look.rect = [0.5, 0.0, 1.0, 0.5];
        look.decals[0] = Some(crate::vrm::expressions::Decal { alpha: 1.0, intensity: 1.0, color_blend: DecalBlend::Replace, image: 1, hue: None });
        let index = (0..64).flat_map(|at| [(at % 8 >= 4 && at / 8 < 4) as u8, 0, 0, 255]).collect();
        let unused = crate::vrm::Image { width: 3, height: 5, rgba: vec![255; 60] };
        model.looks = Some(crate::vrm::expressions::Looks { index: Some(crate::vrm::Image { width: 8, height: 8, rgba: index }), materials: vec![look], decals: vec![unused, decal], matcaps: Vec::new(), matcap_masks: None, emission: None, clearcoat_maps: Vec::new(), cubes: Vec::new(), shades: Vec::new(), rim_tint: None });
        let skinned = model.skinned().unwrap();
        let worlds = model.worlds(&model.rest());
        let fit = crate::vrm::Fit::new(&model, &skinned, crate::HEIGHT);
        let placement = fit.placement(&model, &worlds, crate::FLOOR);
        let mut renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [64, 64], crate::HEIGHT / PAGE_HEIGHT).unwrap();
        let mut appearance = renderer.appearance(&model, &skinned).unwrap();
        appearance.update(&skinned, &worlds, placement, &[]);
        renderer.render(&appearance, [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None], Mat4::IDENTITY, 64).unwrap();
        renderer.read().unwrap()
    }

    #[test]
    fn a_decal_of_any_size_spans_exactly_its_materials_cell() {
        let quadrants = |side: u32| {
            let colors = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [255, 255, 255, 255]];
            let rgba = (0..side * side).flat_map(|at| colors[((at / side >= side / 2) as usize) * 2 + (at % side >= side / 2) as usize]).collect();
            crate::vrm::Image { width: side, height: side, rgba }
        };
        for side in [2, 16] {
            let pixels = decal_drawn(quadrants(side));
            let covered: Vec<(u32, u32)> = (0..64).flat_map(|y| (0..64).map(move |x| (x, y))).filter(|&(x, y)| pixel(&pixels, 128, x, y)[3] == 255).collect();
            let (left, right) = (covered.iter().map(|p| p.0).min().unwrap(), covered.iter().map(|p| p.0).max().unwrap() + 1);
            let (top, bottom) = (covered.iter().map(|p| p.1).min().unwrap(), covered.iter().map(|p| p.1).max().unwrap() + 1);
            assert!(left > 0 && right < 64 && top > 0 && bottom < 64, "the whole quad is in view: {left}..{right} x {top}..{bottom}");
            let at = |u: f32, v: f32| pixel(&pixels, 128, left + (u * (right - left) as f32) as u32, top + (v * (bottom - top) as f32) as u32);
            let dominant = |color: [u8; 4]| -> &str {
                let [r, g, b, _] = color.map(u32::from);
                if r.max(g).max(b) < 24 { "black" } else if r.min(g).min(b) * 2 > r.max(g).max(b) { "white" } else if r > 2 * g && r > 2 * b { "red" } else if g > 2 * r && g > 2 * b { "green" } else if b > 2 * r && b > 2 * g { "blue" } else { "mixed" }
            };
            for (u, v, expected) in [(0.625, 0.125, "red"), (0.875, 0.125, "green"), (0.625, 0.375, "blue"), (0.875, 0.375, "white")] {
                assert_eq!(dominant(at(u, v)), expected, "a {side}x{side} decal's quadrant lands on its quarter of the cell at uv ({u}, {v}): {:?}", at(u, v));
            }
            for (u, v) in [(0.25, 0.25), (0.25, 0.75), (0.75, 0.75), (0.45, 0.25), (0.75, 0.55)] {
                assert_eq!(dominant(at(u, v)), "black", "a {side}x{side} decal stays off the atlas outside its cell at uv ({u}, {v}): {:?}", at(u, v));
            }
        }
    }

    #[test]
    fn decals_share_pages_by_size_and_no_page_outgrows_its_budget_but_a_lone_decal() {
        let image = |side: u32| crate::vrm::Image { width: side, height: side, rgba: Vec::new() };
        let decals: Vec<crate::vrm::Image> = [[2048; 25].as_slice(), &[1024; 7], &[512; 4], &[4096; 2], &[4; 2], &[8192; 1]].concat().into_iter().map(image).collect();
        let (pages, places) = decal_pages(&decals);
        for page in &pages {
            let decal = &decals[page[0]];
            assert!(page.iter().all(|&at| (decals[at].width, decals[at].height) == (decal.width, decal.height)), "a page holds one size");
            let bytes = page.len() as u64 * decal.width as u64 * decal.height as u64 * 16 / 3;
            assert!(bytes <= PAGE_BYTES || page.len() == 1, "{} decals of {}: {bytes} bytes", page.len(), decal.width);
        }
        assert_eq!(pages.len(), 2 + 1 + 1 + 1 + 1 + 1);
        for (at, place) in places.iter().enumerate() {
            assert_eq!(pages[place.page][place.layer as usize], at, "each decal's place names it");
        }
    }

    #[test]
    fn emission_glows_unlit_and_turns_by_its_hue() {
        let glowing = |hue: f32| {
            let mut look = looks_test::look();
            look.emission = Some(crate::vrm::expressions::Emission { color: [1.0, 0.0, 0.0], strength: 1.0, hue, shifts_hue: true, theme: None });
            look_drawn([0, 0, 0, 255], look, Vec::new())
        };
        let (red, _, right) = glowing(0.0);
        assert!(red[0] > 200 && red[1] < 40, "a black albedo glows its emission colour: {red:?}");
        assert!(right, "a texel of a material without emission stays dark");
        let (green, _, _) = glowing(std::f32::consts::TAU / 3.0);
        assert!(green[1] > 200 && green[0] < 40, "a third of a turn takes red to green: {green:?}");
    }

    #[test]
    fn a_theme_colours_offsets_recolour_the_emission_drawn_in_it() {
        let theme = |hue: f32, speed: f32| crate::vrm::expressions::Theme { hsv: [0.0, 1.0, 0.5], exposure: 2.0, hue, saturation: 0.0, value: 0.0, speed };
        let offset = |saturation: f32, value: f32| crate::vrm::expressions::Theme { saturation, value, ..theme(0.0, 0.0) };
        let themed = |theme: crate::vrm::expressions::Theme| {
            let mut look = looks_test::look();
            look.emission = Some(crate::vrm::expressions::Emission { color: [1.0, 0.0, 0.0], strength: 1.0, hue: 0.0, shifts_hue: false, theme: Some(2) });
            look.themes[2] = Some(theme);
            look
        };
        let (red, _, right) = look_drawn([0, 0, 0, 255], themed(theme(0.0, 0.0)), Vec::new());
        assert!(red[0] > 200 && red[1] < 40, "a black albedo glows its theme colour, at its exposure: {red:?}");
        assert!(right, "a texel of a material without emission stays dark");
        let (grey, _, _) = look_drawn([0, 0, 0, 255], themed(offset(-1.0, 0.0)), Vec::new());
        assert!(grey[0] > 200 && grey[1] > 200 && grey[2] > 200, "the theme's saturation taken to nothing makes it white: {grey:?}");
        let (dark, _, _) = look_drawn([0, 0, 0, 255], themed(offset(0.0, -0.5)), Vec::new());
        assert!(dark[0] < 24, "the theme's value taken down by its own makes it dark: {dark:?}");
        let (shifted, _, _) = look_drawn([0, 0, 0, 255], themed(theme(1.0 / 3.0, 0.0)), Vec::new());
        assert!(shifted[1] > 200 && shifted[0] < 40, "a third of a turn of the theme's hue takes red to green: {shifted:?}");
        let (start, later, _) = look_drawn([0, 0, 0, 255], themed(theme(0.0, 1.0)), Vec::new());
        assert!(start[0] > 200 && start[1] < 40 && later[1] > 200 && later[0] < 40, "a hue speed of one turns it a third in a third of twenty seconds: {start:?} then {later:?}");
    }

    #[test]
    fn a_matcap_in_a_theme_colour_takes_its_offsets() {
        let mut look = looks_test::look();
        let mut matcap = looks_test::matcap();
        matcap.hue = None;
        matcap.theme = Some(1);
        look.matcaps[0] = Some(matcap);
        let theme = crate::vrm::expressions::Theme { hsv: [1.0 / 3.0, 1.0, 1.0], exposure: 1.0, hue: 0.0, saturation: 0.0, value: 0.0, speed: 0.0 };
        look.themes[1] = Some(theme.clone());
        let white = vec![crate::vrm::Image { width: 1, height: 1, rgba: vec![255; 4] }];
        let (before, _, right) = look_drawn([255, 0, 0, 255], look.clone(), white.clone());
        look.themes[1] = Some(crate::vrm::expressions::Theme { hue: 1.0 / 3.0, ..theme });
        let (after, _, _) = look_drawn([255, 0, 0, 255], look, white);
        assert!(before[1] > 2 * before[0] && before[1] > 2 * before[2], "a white matcap in a green theme colour replaces red with green: {before:?}");
        assert!(after[2] > 2 * after[0] && after[2] > 2 * after[1], "a third of a turn of the theme's hue takes it to blue: {after:?}");
        assert!(right, "the matcap stays on its material's texels");
    }

    #[test]
    fn a_matcap_replaces_the_albedo_and_turns_by_its_hue() {
        let mut look = looks_test::look();
        look.matcaps[2] = Some(looks_test::matcap());
        let green = vec![crate::vrm::Image { width: 1, height: 1, rgba: vec![0, 255, 0, 255] }];
        let (before, _, right) = look_drawn([255, 0, 0, 255], look.clone(), green.clone());
        look.matcaps[2].as_mut().unwrap().hue.as_mut().unwrap().shift = 0.5;
        let (after, _, _) = look_drawn([255, 0, 0, 255], look, green);
        assert!(before[1] > before[0], "the matcap replaces red with green: {before:?}");
        assert!(after[0] > after[1], "half a turn of hue takes green toward magenta: {after:?}");
        assert!(right, "the matcap stays on its material's texels");
    }

    #[test]
    fn a_clear_coat_brightens_its_material_where_its_map_masks_it_and_follows_its_offset() {
        let coated = |strength: f32, offset: f32| {
            let mut look = looks_test::look();
            look.clearcoat = Some(crate::vrm::expressions::ClearCoat { strength, smoothness: 0.9, reflection: 1.0, specular: 1.0, fresnel: 1.0, specular_tint: [1.0; 3], reflection_tint: [1.0; 3], st: [1.0, 1.0, offset, 0.0], inverts: [false; 4], gsaa: [0.15, 0.1], fresnel_strength: None, exposure_occlusion: 0.0, map: Some(0), fallback: None, lit_fallback: false });
            look
        };
        let map = vec![crate::vrm::Image { width: 2, height: 1, rgba: vec![255, 255, 255, 255, 0, 255, 255, 255] }];
        let coat = |strength: f32, offset: f32| coat_drawn([64, 64, 64, 255], coated(strength, offset), Vec::new(), map.clone(), Vec::new(), Quat::IDENTITY, |_| Vec3::Z);
        let (bare, _, _) = coat(0.0, 0.0);
        let (plain, _, _) = look_drawn([64, 64, 64, 255], looks_test::look(), Vec::new());
        assert!(bare.iter().zip(plain).all(|(&a, b)| a.abs_diff(b) <= 1), "a coat of no strength draws as no coat: {bare:?} {plain:?}");
        let ((wet, _, right), (dry, _, _)) = (coat(1.0, 0.0), coat(1.0, 0.5));
        assert!(wet[..3].iter().zip(&bare[..3]).all(|(&a, &b)| a > b + 8), "the coat adds its sheen where the map's mask is full: {wet:?} over {bare:?}");
        assert!(dry.iter().zip(bare).all(|(&a, b)| a.abs_diff(b) <= 1), "half the map over, its mask is empty: {dry:?}");
        assert!(right, "a texel of an uncoated material stays as it was");
    }

    #[test]
    fn a_reflecting_metal_reflects_its_cube_through_its_albedo_and_a_dielectric_keeps_most_of_its_light() {
        use crate::vrm::expressions::Brdf;
        let decode = |byte: u8| { let value = byte as f32 / 255.0; if value <= 0.04045 { value / 12.92 } else { ((value + 0.055) / 1.055).powf(2.4) } };
        let encode = |value: f32| 255.0 * crate::vrm::linear_to_srgb(value.clamp(0.0, 1.0));
        let brdf = |levels: [f32; 4], specular_tint: [f32; 3]| Brdf { levels, inverts: [false; 4], specular_tint, reflection_tint: [1.0; 3], gsaa: None, cube: None, lit_cube: false, reflects_scene: true, form: BrdfForm::Grazing };
        let drawn = |brdf: Option<Brdf>| {
            let mut look = looks_test::look();
            look.brdf = brdf;
            let (pixel, _, right) = coat_drawn([255, 0, 0, 255], look, Vec::new(), Vec::new(), Vec::new(), Quat::IDENTITY, |_| Vec3::Z);
            assert!(right, "a texel of a material without the look stays as it was");
            pixel
        };
        let close = |drawn: [u8; 4], expected: [f32; 3], why: &str| assert!(drawn[..3].iter().zip(expected).all(|(&a, b)| (a as f32 - b).abs() <= 2.0), "{why}: {drawn:?}, expected {expected:?}");
        let plain = drawn(None);
        close(drawn(Some(brdf([0.0, 1.0, 0.0, 0.0], [1.0; 3]))), plain.map(f32::from)[..3].try_into().unwrap(), "a surface neither reflecting nor highlighted draws as one without");
        // The cube Unity hands a material naming none, met square on: a metal's reflectance is its albedo and it keeps none of its light.
        close(drawn(Some(brdf([1.0, 1.0, 1.0, 0.0], [1.0; 3]))), [encode(Lights::PAGE.unassigned_reflection.x), 0.0, 0.0], "a smooth red metal reflects the unassigned cube in red alone");
        let mut look = looks_test::look();
        look.brdf = Some(brdf([1.0, 1.0, 1.0, 0.0], [1.0; 3]));
        let dark = Lights { unassigned_reflection: Vec3::ZERO, ..Lights::PAGE };
        let (unreflected, _, _) = shader_drawn(std::sync::Arc::new(dark.shader()), [255, 0, 0, 255], look, Vec::new(), Vec::new(), Vec::new(), Quat::IDENTITY, |_| Vec3::Z);
        close(unreflected, [0.0; 3], "and reflects the unassigned cube the lights hand it");
        let reflected = 0.04 * Lights::PAGE.unassigned_reflection.x;
        close(drawn(Some(brdf([0.0, 1.0, 1.0, 0.0], [1.0; 3]))), [encode(decode(plain[0]) * 0.96 + reflected), encode(reflected), encode(reflected)], "a dielectric keeps 96% of its light and reflects 4% of the cube");
        let lit = drawn(Some(brdf([0.0, 0.3, 0.0, 4.0], [0.0, 1.0, 0.0])));
        assert!(lit[1] > plain[1] + 8 && lit[0].abs_diff(plain[0]) <= 1 && lit[2].abs_diff(plain[2]) <= 1, "a green-tinted highlight of the key light adds green alone: {lit:?} over {plain:?}");
        let formed = |levels: [f32; 4], form: BrdfForm| drawn(Some(Brdf { form, ..brdf(levels, [0.0, 1.0, 0.0]) }));
        let exposed = formed([0.0, 0.3, 0.0, 4.0], BrdfForm::Exposed { exposure_occlusion: 0.0 });
        let added = decode(lit[1]) - decode(plain[1]);
        assert!((exposed[1] as f32 - encode(decode(plain[1]) + added / std::f32::consts::PI)).abs() <= 2.0, "a shader with exposure occlusion lights its highlight a π dimmer: {exposed:?} against {lit:?}");
        // The test's key light, as in a_clear_coat_reflects_its_fallback_along_the_reflection_in_model_space_at_its_roughness.
        let seen = ((1.0 + Vec3::new(0.987, 0.685, 0.514).length() / 4.0).powf((-16.0f32 * 0.002 - 1.0).exp2()) - 1.0 + Vec3::new(0.987, 0.685, 0.514).length() / 4.0).clamp(0.0, 1.0);
        assert!(seen < 0.9, "the case below dims: {seen}");
        let glanced = formed([0.0, 1.0, 1.0, 0.0], BrdfForm::Exposed { exposure_occlusion: 4.0 });
        close(glanced, [encode(decode(plain[0]) * 0.96 + reflected * seen), encode(reflected * seen), encode(reflected * seen)], "and dims its reflection under a key light below its exposure occlusion");
        let unfresnelled = formed([0.0, 1.0, 1.0, 0.0], BrdfForm::Fresnel { front: 0.0, back: 1.0 });
        close(unfresnelled, [encode(decode(plain[0]) * 0.96 + Lights::PAGE.unassigned_reflection.x), encode(Lights::PAGE.unassigned_reflection.x), encode(Lights::PAGE.unassigned_reflection.x)], "a shader up to 9.1 whose Fresnel takes a front face none of the way reflects the whole cube there");
        let fresnelled = formed([0.0, 1.0, 1.0, 0.0], BrdfForm::Fresnel { front: 1.0, back: 0.0 });
        close(fresnelled, [encode(decode(plain[0]) * 0.96 + reflected), encode(reflected), encode(reflected)], "and all of the way reflects the dielectric's 4% square on");
    }

    #[test]
    fn a_cube_map_lays_its_cube_over_the_albedo_by_its_blend_and_glows_along_its_direction() {
        use crate::vrm::expressions::{CubeBlend, CubeDirection, CubeMap};
        use std::f32::consts::PI;
        let decode = |byte: u8| { let value = byte as f32 / 255.0; if value <= 0.04045 { value / 12.92 } else { ((value + 0.055) / 1.055).powf(2.4) } };
        // Red tells the quarter of longitudes a direction lies in, about +X, +Z, -X and -Z in turn, at every level.
        const QUARTERS: [u8; 4] = [26, 51, 77, 102];
        const ALPHA: u8 = 2;
        let cubes = vec![crate::vrm::Image {
            width: FALLBACK_WIDTH,
            height: FALLBACK_LEVELS * FALLBACK_LEVEL_HEIGHT,
            rgba: (0..FALLBACK_LEVELS * FALLBACK_LEVEL_HEIGHT).flat_map(|_| (0..FALLBACK_WIDTH).flat_map(move |x| [QUARTERS[((x + FALLBACK_WIDTH / 8) % FALLBACK_WIDTH / (FALLBACK_WIDTH / 4)) as usize], 0, 0, ALPHA])).collect(),
        }];
        let light = |byte: u8| byte as f32 / 255.0 * ALPHA as f32 / 255.0 * FALLBACK_RANGE;
        let cube_map = |cube: Option<usize>, direction: CubeDirection, blend: CubeBlend, amount: f32, emission: f32| CubeMap { color: [1.0; 3], cube, lod: 0.0, direction, blend, amount, emission, light_mask: 0.0 };
        let drawn = |rgba: [u8; 4], cube_map: Option<CubeMap>, turn: Quat| {
            let mut look = looks_test::look();
            look.cube_map = cube_map;
            coat_drawn(rgba, look, Vec::new(), Vec::new(), cubes.clone(), turn, |_| Vec3::Z).0
        };
        let grey = [64, 64, 64, 255];
        let plain = drawn(grey, None, Quat::IDENTITY);
        assert!(drawn(grey, Some(cube_map(None, CubeDirection::Reflection, CubeBlend::Replace, 0.0, 0.0)), Quat::IDENTITY).iter().zip(plain).all(|(&a, b)| a.abs_diff(b) <= 1), "a cube map laid at no amount and glowing by none draws as none");
        for (direction, turn, quarter, why) in [
            (CubeDirection::Reflection, Quat::IDENTITY, 1, "a surface facing the eye along model +Z reflects +Z"),
            (CubeDirection::Normal, Quat::IDENTITY, 1, "its normal is +Z"),
            (CubeDirection::View, Quat::IDENTITY, 3, "and the view runs on to -Z"),
            (CubeDirection::Reflection, Quat::from_rotation_y(PI / 2.0), 2, "a quarter turn left reflects model -X"),
        ] {
            let glowing = drawn(grey, Some(cube_map(Some(0), direction, CubeBlend::Replace, 0.0, 1.0)), turn);
            let added = decode(glowing[0]) - decode(plain[0]);
            assert!((added - light(QUARTERS[quarter])).abs() < 0.01, "{why}: added {added}, expected {}", light(QUARTERS[quarter]));
            assert!(glowing[1].abs_diff(plain[1]) <= 1, "{why}: the cube's green is none");
        }
        let black = [0, 0, 0, 255];
        let dark = drawn(black, None, Quat::IDENTITY);
        let over_black = |blend: CubeBlend| drawn(black, Some(cube_map(None, CubeDirection::Reflection, blend, 1.0, 0.0)), Quat::IDENTITY);
        let (replaced, multiplied) = (over_black(CubeBlend::Replace), over_black(CubeBlend::Multiply));
        assert!(replaced[..3].iter().zip(&dark[..3]).all(|(&a, &b)| a > b + 8), "replacing black by the unassigned cube lights it: {replaced:?} over {dark:?}");
        let unlaid = Lights { unassigned_cube_map: Vec4::new(1.0, 1.0, 1.0, 0.0), ..Lights::PAGE };
        let mut look = looks_test::look();
        look.cube_map = Some(cube_map(None, CubeDirection::Reflection, CubeBlend::Replace, 1.0, 0.0));
        let (transparent, _, _) = shader_drawn(std::sync::Arc::new(unlaid.shader()), black, look, Vec::new(), Vec::new(), cubes.clone(), Quat::IDENTITY, |_| Vec3::Z);
        assert!(transparent.iter().zip(dark).all(|(&a, b)| a.abs_diff(b) <= 1), "the unassigned cube is laid at the alpha the lights hand it: {transparent:?} over {dark:?}");
        assert!(multiplied.iter().zip(dark).all(|(&a, b)| a.abs_diff(b) <= 1), "multiplying black leaves it black: {multiplied:?}");
        let white = drawn([255; 4], None, Quat::IDENTITY);
        assert!(drawn([255; 4], Some(cube_map(None, CubeDirection::Reflection, CubeBlend::Multiply, 1.0, 0.0)), Quat::IDENTITY)[0] < white[0], "and dims white");
        let added = drawn(grey, Some(cube_map(None, CubeDirection::Reflection, CubeBlend::Add, 1.0, 0.0)), Quat::IDENTITY);
        assert!(added[0] > plain[0] + 4, "adding the grey brightens: {added:?} over {plain:?}");
    }

    #[test]
    fn every_figure_entry_compiles_with_every_feature_and_with_none() {
        let every = Features { decals: 0b1111, matcaps: 0b1111, shadow: true, second_shadow: true, rim: true, rim_shade: true, emission: true, audio_link: true, flat: true, ramp: true, multilayer: true, coat: true, brdf: true, cube_map: true };
        for shading in [Shading::default(), Shading { pages: *DECAL_PAGES, features: every, untinted: true, outline_unlit: false, own_look: false }, Shading { pages: *DECAL_PAGES, features: every, untinted: true, outline_unlit: false, own_look: true }, Shading { outline_unlit: true, ..Shading::default() }] {
            for (stage, entry) in [(naga::ShaderStage::Vertex, "vertex"), (naga::ShaderStage::Vertex, "coated_vertex"), (naga::ShaderStage::Fragment, "depth"), (naga::ShaderStage::Fragment, "fragment"), (naga::ShaderStage::Fragment, "cutout"), (naga::ShaderStage::Fragment, "coated_fragment"), (naga::ShaderStage::Fragment, "coated_cutout")] {
                AVATAR_SHADER.spirv(stage, entry, &shading.constants()).unwrap();
            }
        }
    }

    #[test]
    fn a_clear_coat_reflects_its_fallback_along_the_reflection_in_model_space_at_its_roughness() {
        use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, PI};
        type Normal = fn(f32) -> Vec3;
        let coated = |strength: f32, smoothness: f32, gsaa: [f32; 2], fresnel_strength: Option<f32>, exposure_occlusion: f32, fallback: Option<usize>, lit_fallback: bool, lighting: crate::vrm::expressions::Lighting| {
            let mut look = looks_test::look();
            look.lighting = lighting;
            look.clearcoat = Some(crate::vrm::expressions::ClearCoat { strength, smoothness, reflection: 1.0, specular: 0.0, fresnel: 0.0, fresnel_strength, exposure_occlusion, specular_tint: [1.0; 3], reflection_tint: [1.0; 3], st: [1.0, 1.0, 0.0, 0.0], inverts: [false; 4], gsaa, map: None, fallback, lit_fallback });
            look
        };
        // Red tells the quarter of longitudes a direction lies in, about +X, +Z, -X and -Z in turn; green the top third
        // of latitudes from the rest; blue the level, in no order a wrong level or mix could match.
        const QUARTERS: [u8; 4] = [26, 51, 77, 102];
        const TOP: u8 = 77;
        const REST: u8 = 26;
        const LEVELS: [u8; 7] = [0, 77, 13, 102, 26, 128, 51];
        const ALPHA: u8 = 2;
        let fallbacks = vec![crate::vrm::Image {
            width: FALLBACK_WIDTH,
            height: FALLBACK_LEVELS * FALLBACK_LEVEL_HEIGHT,
            rgba: (0..FALLBACK_LEVELS * FALLBACK_LEVEL_HEIGHT).flat_map(|y| (0..FALLBACK_WIDTH).flat_map(move |x| {
                let quarter = (x + FALLBACK_WIDTH / 8) % FALLBACK_WIDTH / (FALLBACK_WIDTH / 4);
                [QUARTERS[quarter as usize], if y % FALLBACK_LEVEL_HEIGHT < FALLBACK_LEVEL_HEIGHT / 3 { TOP } else { REST }, LEVELS[(y / FALLBACK_LEVEL_HEIGHT) as usize], ALPHA]
            })).collect(),
        }];
        let light = |byte: u8| byte as f32 / 255.0 * ALPHA as f32 / 255.0 * FALLBACK_RANGE;
        // `coat_drawn` reads the pixel at (8, 16) of 32 across a 0.4 m window, from an eye 0.4 m before its centre, and
        // the figure is HEIGHT times its model's size.
        let place = |pixel: f32| -0.2 + (pixel + 0.5) * 0.4 / 32.0;
        let normal_at = |normal: Normal, pixel: f32| {
            let x = place(pixel) / crate::HEIGHT;
            (normal(0.0) * (1.0 + x) - normal(-1.0) * x).normalize()
        };
        let view = (Vec3::new(0.0, 0.0, 0.4) - Vec3::new(place(8.0), -place(16.0), 0.0)).normalize();
        const F0: f32 = 0.220916301;
        let reflected = |quarter: usize, top: bool, smoothness: f32, gsaa: [f32; 2], normal: Normal, fresnel_strength: Option<f32>, exposure_occlusion: f32| {
            let perceptual = 1.0 - smoothness;
            let curvature = (normal_at(normal, 9.0) - normal_at(normal, 8.0)).length_squared();
            let widened = (perceptual.powi(4) + (2.0 * gsaa[0] * curvature).min(gsaa[1])).clamp(0.0, 1.0).powf(0.25);
            let rough = (widened * widened).max(0.002);
            let nv = normal_at(normal, 8.0).dot(view).clamp(0.0, 1.0);
            let (roughness, mirror) = match fresnel_strength {
                None => (perceptual * (1.7 - 0.7 * perceptual), 1.0),
                Some(strength) => {
                    let visibility = (Vec3::new(0.987, 0.685, 0.514).length() / exposure_occlusion).clamp(0.0, 1.0);
                    let seen = if exposure_occlusion > 0.0 { ((nv + visibility).powf((-16.0 * rough - 1.0).exp2()) - 1.0 + visibility).clamp(0.0, 1.0) } else { 1.0 };
                    (widened, (F0 + (F0 + (1.0 - F0) * strength) * 0.5 * (1.0 - nv).powi(5)) * seen)
                }
            };
            let lod = (6.0 * roughness).clamp(0.0, 6.0);
            let (low, high) = (lod.floor() as usize, (lod.floor() as usize + 1).min(6));
            let level = light(LEVELS[low]) + (light(LEVELS[high]) - light(LEVELS[low])) * lod.fract();
            [light(QUARTERS[quarter]), light(if top { TOP } else { REST }), level].map(|channel| channel * mirror / (rough * rough + 1.0))
        };
        let lit = || crate::vrm::expressions::Lighting::Lit { ramp: None, shadow_tint: 0.0, cap: None };
        let flat = || crate::vrm::expressions::Lighting::Flat { cap: Some(10.0), shadow: None };
        let decode = |byte: u8| { let value = byte as f32 / 255.0; if value <= 0.04045 { value / 12.92 } else { ((value + 0.055) / 1.055).powf(2.4) } };
        let encode = |value: f32| 255.0 * crate::vrm::linear_to_srgb(value.clamp(0.0, 1.0));
        // The flat look's light, the key light's colour and the mean of sky and ground in avatar.wgsl.
        let flat_light = [0.987 + 0.5 * (0.596 + 0.0064), 0.685 + 0.5 * (0.681 + 0.0048), 0.514 + 0.5 * (0.859 + 0.0106)];
        let facing: Normal = |_| Vec3::Z;
        // Bent 40 degrees across the left quad, so the normal changes from each pixel to the next.
        let bent: Normal = |x| Vec3::new(0.839 * x, 0.0, 1.0).normalize();
        // Seen at a glance, which is where the Fresnel strength shows.
        let glanced: Normal = |_| Vec3::new(-0.906, 0.0, 0.423);
        const OFF: [f32; 2] = [0.0, 0.0];
        const WIDENING: [f32; 2] = [25.0, 0.1];
        let old = |quarter, top, smoothness| reflected(quarter, top, smoothness, OFF, facing, None, 0.0);
        let mut drawn_sheens = Vec::new();
        // The quad faces the viewer along the placed +Z, so it reflects the model direction its turn takes there.
        for (smoothness, gsaa, fresnel_strength, exposure_occlusion, fallback, lit_fallback, lighting, turn, normal, sheen, why) in [
            (1.0, OFF, None, 0.0, Some(0), false, lit(), Quat::IDENTITY, facing, old(1, false, 1.0), "a smooth coat reflects model +Z at the sharpest level"),
            (1.0, OFF, None, 0.0, Some(0), false, lit(), Quat::from_rotation_y(FRAC_PI_2), facing, old(2, false, 1.0), "a quarter turn left reflects model -X"),
            (1.0, OFF, None, 0.0, Some(0), false, lit(), Quat::from_rotation_y(-FRAC_PI_2), facing, old(0, false, 1.0), "a quarter turn right reflects model +X, across the image's seam"),
            (1.0, OFF, None, 0.0, Some(0), false, lit(), Quat::from_rotation_y(PI), facing, old(3, false, 1.0), "a half turn reflects model -Z"),
            (1.0, OFF, None, 0.0, Some(0), false, lit(), Quat::from_rotation_x(FRAC_PI_4), facing, old(1, true, 1.0), "a figure tipped forward reflects what is above it"),
            (1.0, OFF, None, 0.0, Some(0), false, lit(), Quat::from_rotation_x(-FRAC_PI_4), facing, old(1, false, 1.0), "and tipped back, what is below"),
            (0.5, OFF, None, 0.0, Some(0), false, lit(), Quat::IDENTITY, facing, old(1, false, 0.5), "a half-smooth coat mixes the two levels about its roughness"),
            (0.0, OFF, None, 0.0, Some(0), false, lit(), Quat::IDENTITY, facing, old(1, false, 0.0), "a rough coat reflects the blurriest level"),
            (1.5, OFF, None, 0.0, Some(0), false, lit(), Quat::IDENTITY, facing, old(1, false, 1.5), "a smoothness past one stays on the sharpest level"),
            (1.0, OFF, None, 0.0, None, false, lit(), Quat::IDENTITY, facing, [Lights::PAGE.unassigned_reflection.x; 3], "a coat without a fallback reflects the unassigned cube"),
            (1.0, OFF, None, 0.0, None, true, flat(), Quat::IDENTITY, facing, flat_light.map(|light| Lights::PAGE.unassigned_reflection.x * light), "a lit fallback takes the light the albedo is multiplied by"),
            (1.0, WIDENING, None, 0.0, Some(0), false, lit(), Quat::IDENTITY, bent, reflected(1, false, 1.0, WIDENING, bent, None, 0.0), "a smooth coat without a Fresnel strength stays sharp over a bend"),
            (1.0, WIDENING, Some(1.0), 0.0, Some(0), false, lit(), Quat::IDENTITY, bent, reflected(1, false, 1.0, WIDENING, bent, Some(1.0), 0.0), "with one, the bend blurs it by its widened roughness"),
            (1.0, WIDENING, Some(1.0), 0.0, Some(0), false, lit(), Quat::IDENTITY, facing, reflected(1, false, 1.0, WIDENING, facing, Some(1.0), 0.0), "and a flat surface stays sharp"),
            (0.5, OFF, Some(1.0), 0.0, Some(0), false, lit(), Quat::IDENTITY, facing, reflected(1, false, 0.5, OFF, facing, Some(1.0), 0.0), "its level is its roughness, not Unity's curve of it"),
            (1.0, OFF, Some(0.0), 0.0, Some(0), false, lit(), Quat::IDENTITY, glanced, reflected(3, false, 1.0, OFF, glanced, Some(0.0), 0.0), "a glance with no Fresnel strength"),
            (1.0, OFF, Some(1.0), 0.0, Some(0), false, lit(), Quat::IDENTITY, glanced, reflected(3, false, 1.0, OFF, glanced, Some(1.0), 0.0), "a glance at full Fresnel strength"),
            (1.0, OFF, Some(1.0), 4.0, Some(0), false, lit(), Quat::IDENTITY, facing, reflected(1, false, 1.0, OFF, facing, Some(1.0), 4.0), "an exposure occlusion above the key light dims the reflection"),
        ] {
            let drawn = |strength: f32| coat_drawn([64, 64, 64, 255], coated(strength, smoothness, gsaa, fresnel_strength, exposure_occlusion, fallback, lit_fallback, lighting.clone()), Vec::new(), Vec::new(), fallbacks.clone(), turn, normal);
            let ((bare, _, _), (wet, _, right)) = (drawn(0.0), drawn(1.0));
            let expected: Vec<f32> = (0..3).map(|channel| encode(decode(bare[channel]) + sheen[channel])).collect();
            assert!(wet[..3].iter().zip(&expected).all(|(&a, &b)| (a as f32 - b).abs() <= 2.0), "{why}: {wet:?} over {bare:?}, expected {expected:?}");
            assert!(right, "a texel of an uncoated material stays as it was");
            drawn_sheens.push(wet);
        }
        let apart = |a: usize, b: usize| drawn_sheens[a].iter().zip(drawn_sheens[b]).any(|(&a, b)| a.abs_diff(b) > 8);
        assert!(apart(11, 12), "over a bend the widened roughness draws another level than the unwidened: {:?} {:?}", drawn_sheens[11], drawn_sheens[12]);
        assert!(apart(15, 16), "the Fresnel strength shows at a glance: {:?} {:?}", drawn_sheens[15], drawn_sheens[16]);
        assert!(apart(13, 17), "the exposure occlusion shows: {:?} {:?}", drawn_sheens[13], drawn_sheens[17]);
    }

    #[test]
    fn a_cube_of_another_size_is_refused_at_upload() {
        let mut model = Model::parse(&figure(Version::One)).unwrap();
        model.looks = Some(crate::vrm::expressions::Looks { index: None, materials: Vec::new(), decals: Vec::new(), matcaps: Vec::new(), matcap_masks: None, emission: None, clearcoat_maps: Vec::new(), cubes: vec![crate::vrm::Image { width: 2, height: 2, rgba: vec![0; 16] }], shades: Vec::new(), rim_tint: None });
        let mut renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [16, 16], 1.0).unwrap();
        assert!(renderer.appearance(&model, &model.skinned().unwrap()).is_err());
    }

    #[test]
    fn a_half_float_is_the_nearest_to_its_value() {
        for (value, bits) in [(0.0, 0), (1.0, 0x3c00), (0.5, 0x3800), (128.0, 0x5800), (0.2140, 0x32d9), (1e-5, 168), (1e-9, 0), (1e6, 0x7c00)] {
            assert_eq!(half(value), bits, "{value}");
        }
    }

    #[test]
    fn only_draws_reaching_a_coated_look_take_the_coated_pipeline() {
        let model = Model::parse(&figure(Version::One)).unwrap();
        let skinned = model.skinned().unwrap();
        assert!(skinned.draws.iter().all(|draw| !draw.features.coat) && skinned.coat_uvs.is_empty(), "an uncoated figure keeps its plain pipelines and no second UV");
        let mut renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [16, 16], 1.0).unwrap();
        let _appearance = renderer.appearance(&model, &skinned).unwrap();
        assert!(renderer.pipelines.keys().all(|key| !key.shading.features.coat));
    }

    #[test]
    fn the_texture_reaches_the_screen_unmixed() {
        let (pixels, row) = rendered(Version::One, [Vec3::new(0.0, 0.0, 0.4); 2]);
        let column = covered_columns(&pixels, row, 0, 58);
        let lower_left = pixel(&pixels, row, column[0] + 2, 58);
        let lower_right = pixel(&pixels, row, column[column.len() / 2 + 2], 58);
        assert!(lower_left[2] > lower_left[0] && lower_left[2] > lower_left[1], "the blue texel is at the figure's lower left: {lower_left:?}");
        assert!(lower_right[0] > lower_left[0] + 60 && lower_right[1] > lower_left[1] + 60, "the white texel is at its lower right: {lower_right:?}");
        assert_eq!(lower_right[3], 255, "a cutout texel above the cutoff is opaque, whatever its alpha");
    }

    #[test]
    fn a_screen_outline_keeps_its_width_when_the_lit_frame_turns_from_the_window() {
        let corners = [[1.0, 0.0, 0.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0, -1.0]];
        let outlined = |factor: f32, space: Mat4| {
            let mut builder = crate::vrm::tests::Builder::new(serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": {} } } }));
            let position = builder.accessor("VEC3", corners.as_flattened());
            let normal = builder.accessor("VEC3", corners.as_flattened());
            let indices = builder.indices(&[0, 2, 4, 2, 1, 4, 1, 3, 4, 3, 0, 4, 2, 0, 5, 1, 2, 5, 3, 1, 5, 0, 3, 5]);
            builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
            builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position, "NORMAL": normal }, "indices": indices, "material": 0 }] }]));
            builder.set("materials", serde_json::json!([{ "doubleSided": true, "pbrMetallicRoughness": { "baseColorFactor": [1.0, 1.0, 1.0, 1.0] } }]));
            let mut model = Model::parse(&builder.glb()).unwrap();
            model.materials[0].outline = Some(crate::vrm::Outline { width: crate::vrm::OutlineWidth::Screen, factor, width_image: None, color: [0.0; 3], lighting_mix: 0.0, layered: false });
            let skinned = model.skinned().unwrap();
            let worlds = model.worlds(&model.rest());
            let mut renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [64, 64], crate::HEIGHT / PAGE_HEIGHT).unwrap();
            let mut appearance = renderer.appearance(&model, &skinned).unwrap();
            appearance.update(&skinned, &worlds, space.inverse() * Mat4::from_scale(Vec3::splat(0.08)), &[]);
            renderer.render(&appearance, [eye_projection(Vec3::new(0.05, 0.15, 0.4), 0.2, 0.2), None], space, 64).unwrap();
            renderer.read().unwrap().chunks_exact(4).map(|texel| texel[3] == 255).collect::<Vec<bool>>()
        };
        let covered = |mask: &[bool]| mask.iter().filter(|&&covered| covered).count();
        let square = outlined(0.1, Mat4::IDENTITY);
        let bare = covered(&outlined(0.0, Mat4::IDENTITY));
        assert!(covered(&square) > bare + 100, "the outline widens the figure: {} texels over {bare}", covered(&square));
        for turn in [Mat4::from_rotation_x(0.6), Mat4::from_rotation_x(-0.6), Mat4::from_rotation_z(0.5) * Mat4::from_rotation_x(0.4)] {
            let turned = outlined(0.1, turn);
            let changed = square.iter().zip(&turned).filter(|(a, b)| a != b).count();
            assert!(changed <= 4, "skinning into a frame turned {turn} from the window changes {changed} of {} outlined texels", covered(&square));
        }
    }

    #[test]
    fn particle_systems_draw_where_they_are_born_in_their_blend() {
        let at = |x: f32, z: f32| Mat4::from_translation(Vec3::new(x, -0.6, z)).to_cols_array();
        let system = |x: f32, z: f32, mode: &str, blend: &str, color: [f32; 4], most: f32| serde_json::json!({
            "node": 0, "world": true, "loop": false, "bursts": [{"time": 0, "count": {"min": [1], "max": [1], "scale": [1, 1]}}],
            "speed": {"min": [1], "max": [1], "scale": [0, 0]}, "lifetime": {"min": [1], "max": [1], "scale": [10, 10]},
            "size": {"min": [1], "max": [1], "scale": [0.3, 0.3]}, "shape": {"type": "point", "matrix": at(x, z)},
            "renderer": {"draw": true, "mode": mode, "mesh": 0, "align": "world", "maxSize": most, "materials": [{"blend": blend, "color": color}]}
        });
        let definition = serde_json::json!({
            "systems": [
                system(-0.8, 0.5, "billboard", "opaque", [1.0, 1.0, 1.0, 1.0], 0.5), system(0.0, 0.5, "billboard", "add", [1.0, 0.0, 0.0, 1.0], 0.5), system(0.8, 0.5, "mesh", "cutout", [0.0, 1.0, 0.0, 1.0], 0.5), system(0.4, 0.5, "billboard", "opaque", [1.0, 1.0, 1.0, 1.0], 0.02),
                system(-0.4, 0.5, "billboard", "opaque", [1.0, 1.0, 1.0, 1.0], 0.5), system(-0.4, 0.7, "billboard", "multiply", [1.0, 0.0, 0.0, 0.5], 0.5),
                {"node": 0, "renderer": {"draw": true, "materials": []}}
            ],
            "meshes": [{"positions": [-0.5, -0.5, 0, 0.5, -0.5, 0, 0.5, 0.5, 0, -0.5, 0.5, 0], "uvs": [0, 1, 1, 1, 1, 0, 0, 0], "indices": [0, 1, 2, 0, 2, 3]}]
        });
        let mut builder = crate::vrm::tests::Builder::new(serde_json::json!({"VRMC_vrm": {"humanoid": {"humanBones": {}}}}));
        let position = builder.accessor("VEC3", &[-1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, -1.0, 1.0, 0.0]);
        let indices = builder.indices(&[0, 1, 2, 0, 2, 3]);
        builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position }, "indices": indices, "material": 0 }] }]));
        builder.set("materials", serde_json::json!([{ "pbrMetallicRoughness": { "baseColorFactor": [0.2, 0.2, 0.9, 1.0] } }]));
        let mut model = Model::parse(&builder.glb()).unwrap();
        model.particles = crate::vrm::particles::parse(Some(&definition), model.nodes(), 0, |_| Err("no images".to_owned())).unwrap();
        assert_eq!(model.particles.systems.len(), 7, "a system with no material is read, and draws nothing");
        let skinned = model.skinned().unwrap();
        let worlds = model.worlds(&model.rest());
        let mut particles = Particles::new(&model.particles);
        particles.step(&worlds, Mat4::IDENTITY, 0.02);
        let mut renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [64, 64], 1.0).unwrap();
        let mut appearance = renderer.appearance(&model, &skinned).unwrap();
        appearance.update(&skinned, &worlds, Mat4::IDENTITY, &[]);
        appearance.place_particles(&mut particles, Mat4::IDENTITY);
        renderer.render(&appearance, [eye_projection(Vec3::new(0.0, 0.0, 3.0), 1.5, 1.5), None], Mat4::IDENTITY, 64).unwrap();
        let pixels = renderer.read().unwrap();
        let column = |x: f32| ((x * 1.2 + 1.5) / 3.0 * 64.0) as u32;
        let row = ((1.5 + 0.6 * 1.2) / 3.0 * 64.0) as u32;
        let seen = |x: f32| pixel(&pixels, 128, column(x), row);
        assert_eq!(seen(-0.8), [255, 255, 255, 255], "an opaque billboard covers its spot");
        assert_eq!(pixel(&pixels, 128, column(-0.8) + 3, row)[3], 255);
        assert!(seen(0.4)[3] > 0 && pixel(&pixels, 128, column(0.4) + 3, row)[3] == 0, "a quad past its share of the view's height is held to it");
        let added = seen(0.0);
        assert!(added[0] > 250 && added[1] < 5 && added[3] == 0, "an additive one adds its light and no coverage: {added:?}");
        let cut = seen(0.8);
        assert!(cut[1] > 250 && cut[0] < 5 && cut[3] == 255, "a cutout mesh covers its spot: {cut:?}");
        let multiplied = seen(-0.4);
        assert!(multiplied[0] > 250 && (100..220).contains(&multiplied[1]) && multiplied[1] == multiplied[2] && multiplied[3] == 255, "a half-covering multiply halves the white behind it toward red: {multiplied:?}");
        assert_eq!(pixel(&pixels, 128, 32, 63), [0; 4], "nothing below them");
        assert!(pixel(&pixels, 128, 32, 20)[2] > 100, "the figure still draws behind them");
        particles.reset();
        appearance.place_particles(&mut particles, Mat4::IDENTITY);
        renderer.render(&appearance, [eye_projection(Vec3::new(0.0, 0.0, 3.0), 1.5, 1.5), None], Mat4::IDENTITY, 64).unwrap();
        let cleared = renderer.read().unwrap();
        assert_eq!(pixel(&cleared, 128, ((-0.8 * 1.2 + 1.5) / 3.0 * 64.0) as u32, ((1.5 + 0.6 * 1.2) / 3.0 * 64.0) as u32), [0; 4], "cleared particles draw nothing");
    }

    #[test]
    fn a_layered_outline_takes_its_colour_from_the_layer_lit_flat() {
        let corners = [[1.0, 0.0, 0.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0, -1.0]];
        let drawn = |share: u8| {
            let mut builder = crate::vrm::tests::Builder::new(serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": {} } } }));
            let position = builder.accessor("VEC3", corners.as_flattened());
            let normal = builder.accessor("VEC3", corners.as_flattened());
            let indices = builder.indices(&[0, 2, 4, 2, 1, 4, 1, 3, 4, 3, 0, 4, 2, 0, 5, 1, 2, 5, 3, 1, 5, 0, 3, 5]);
            builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
            builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position, "NORMAL": normal }, "indices": indices, "material": 0 }] }]));
            builder.set("materials", serde_json::json!([{ "pbrMetallicRoughness": { "baseColorFactor": [1.0, 0.0, 0.0, 1.0] } }]));
            let mut model = Model::parse(&builder.glb()).unwrap();
            model.images.push(crate::vrm::Image { width: 1, height: 1, rgba: vec![0, 255, 0, share] });
            model.materials[0].outline = Some(crate::vrm::Outline { width: crate::vrm::OutlineWidth::World, factor: 0.2, width_image: Some(0), color: [1.0; 3], lighting_mix: 0.0, layered: true });
            let skinned = model.skinned().unwrap();
            let worlds = model.worlds(&model.rest());
            let mut renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [64, 64], crate::HEIGHT / PAGE_HEIGHT).unwrap();
            let mut appearance = renderer.appearance(&model, &skinned).unwrap();
            appearance.update(&skinned, &worlds, Mat4::from_scale(Vec3::splat(0.08)), &[]);
            renderer.render(&appearance, [eye_projection(Vec3::new(0.05, 0.15, 0.4), 0.2, 0.2), None], Mat4::IDENTITY, 64).unwrap();
            renderer.read().unwrap().chunks_exact(4).map(|texel| [texel[0], texel[1], texel[2], texel[3]]).collect::<Vec<[u8; 4]>>()
        };
        let bare = drawn(0);
        let outlined = drawn(255);
        let hull: Vec<[u8; 4]> = bare.iter().zip(&outlined).filter(|(bare, _)| bare[3] == 0).map(|(_, outlined)| *outlined).filter(|texel| texel[3] == 255).collect();
        assert!(hull.len() > 100, "the layer's alpha widens the figure by {} texels", hull.len());
        assert!(hull.iter().all(|texel| texel[0] < 8 && texel[1] > 240), "the hull is the layer's green, lit flat to white and not by the red albedo: {:?}", &hull[..4]);
    }

    #[test]
    fn a_layered_outline_draws_no_hull_where_the_layer_gives_no_width() {
        let drawn = |share: u8| {
            let mut builder = crate::vrm::tests::Builder::new(serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": {} } } }));
            let position = builder.accessor("VEC3", &[-1.0, -1.0, 0.0, 0.0, 1.0, 0.0, 1.0, -1.0, 0.0]);
            let normal = builder.accessor("VEC3", &[0.0, 0.0, -1.0, 0.0, 0.0, -1.0, 0.0, 0.0, -1.0]);
            builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
            builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position, "NORMAL": normal }, "material": 0 }] }]));
            builder.set("materials", serde_json::json!([{ "pbrMetallicRoughness": { "baseColorFactor": [1.0, 1.0, 1.0, 1.0] } }]));
            let mut model = Model::parse(&builder.glb()).unwrap();
            model.images.push(crate::vrm::Image { width: 1, height: 1, rgba: vec![0, 255, 0, share] });
            model.materials[0].outline = Some(crate::vrm::Outline { width: crate::vrm::OutlineWidth::World, factor: 0.2, width_image: Some(0), color: [1.0; 3], lighting_mix: 0.0, layered: true });
            let skinned = model.skinned().unwrap();
            let worlds = model.worlds(&model.rest());
            let mut renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [32, 32], crate::HEIGHT / PAGE_HEIGHT).unwrap();
            let mut appearance = renderer.appearance(&model, &skinned).unwrap();
            appearance.update(&skinned, &worlds, Mat4::from_scale(Vec3::splat(0.08)), &[]);
            renderer.render(&appearance, [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None], Mat4::IDENTITY, 32).unwrap();
            renderer.read().unwrap().chunks_exact(4).filter(|texel| texel[3] != 0).count()
        };
        assert!(drawn(1) > 0, "a hull of any width shows its back face where the surface culls its own");
        assert_eq!(drawn(0), 0, "a zero-width vertex drops the hull's triangles");
    }

    #[test]
    fn the_two_eyes_see_the_figure_with_parallax() {
        let (pixels, row) = rendered(Version::One, [Vec3::new(-0.032, 0.0, 0.4), Vec3::new(0.032, 0.0, 0.4)]);
        let [left, right] = [0, 1].map(|eye| covered_columns(&pixels, row, eye, 58));
        assert!(!left.is_empty() && left.len() == right.len());
        assert_eq!(left, right, "geometry on the window plane has no disparity");
        let model = Model::parse(&figure(Version::One)).unwrap();
        let pixels = draw(&model, &model.rest(), [64, 64], [Vec3::new(-0.032, 0.0, 0.4), Vec3::new(0.032, 0.0, 0.4)].map(|eye| eye_projection(eye, 0.2, 0.2)), Vec3::new(0.0, 0.0, 0.05));
        let [left, right] = [0, 1].map(|eye| covered_columns(&pixels, row, eye, 58));
        assert!(left[0] > right[0], "in front of the window the left eye sees it further right: {left:?} {right:?}");
    }

    #[test]
    fn a_transparent_surface_that_writes_depth_hides_a_later_one_behind_it() {
        let mut builder = crate::vrm::tests::Builder::new(serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": {} } } }));
        let quad = |z: f32| [-1.0, 0.0, z, 1.0, 0.0, z, 1.0, 1.0, z, -1.0, 1.0, z];
        let positions: Vec<f32> = quad(0.5).iter().chain(&quad(0.0)).copied().collect();
        let position = builder.accessor("VEC3", &positions);
        let normal = builder.accessor("VEC3", &[0.0, 0.0, 1.0].repeat(8));
        let near = builder.indices(&[0, 1, 2, 0, 2, 3]);
        let far = builder.indices(&[4, 5, 6, 4, 6, 7]);
        builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
        builder.set("meshes", serde_json::json!([{ "primitives": [
            { "attributes": { "POSITION": position, "NORMAL": normal }, "indices": near, "material": 0 },
            { "attributes": { "POSITION": position, "NORMAL": normal }, "indices": far, "material": 1 }
        ] }]));
        let toon = |zwrite: bool, color: [f32; 4]| serde_json::json!({ "alphaMode": "BLEND", "pbrMetallicRoughness": { "baseColorFactor": color }, "extensions": { "VRMC_materials_mtoon": { "transparentWithZWrite": zwrite } } });
        builder.set("materials", serde_json::json!([toon(true, [1.0, 0.0, 0.0, 0.5]), toon(false, [0.0, 0.0, 1.0, 0.5])]));
        let model = Model::parse(&builder.glb()).unwrap();
        let pixels = draw(&model, &model.rest(), [32, 32], [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None], Vec3::ZERO);
        let center = pixel(&pixels, 64, 16, 16);
        assert!(center[0] > 100 && center[2] == 0, "only the near surface shows: {center:?}");
    }

    #[test]
    fn a_plain_puppet_material_is_lit_by_the_key_light() {
        let mut builder = crate::vrm::tests::Builder::new(serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": {} } } }));
        let position = builder.accessor("VEC3", &[-1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, -1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0]);
        let [toward, away] = [[0.4685, 0.7496, 0.5622], [-0.4685, -0.7496, 0.5622]];
        let normal = builder.accessor("VEC3", &[toward.repeat(4), away.repeat(4)].concat());
        let indices = builder.indices(&[0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7]);
        builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position, "NORMAL": normal }, "indices": indices, "material": 0 }] }]));
        builder.set("materials", serde_json::json!([{ "pbrMetallicRoughness": { "baseColorFactor": [0.3, 0.3, 0.3, 1.0] } }]));
        let model = Model::parse(&builder.glb()).unwrap();
        let pixels = draw(&model, &model.rest(), [32, 32], [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None], Vec3::ZERO);
        let [lit, dark] = [8, 24].map(|x| pixel(&pixels, 64, x, 16));
        assert!(lit[3] == 255 && dark[3] == 255, "both halves cover the eye: {lit:?} {dark:?}");
        assert!(u32::from(lit[0]) > 2 * u32::from(dark[0]), "the half facing the key light is brighter than the half facing away: {lit:?} {dark:?}");
    }

    #[test]
    fn a_new_appearance_draws_in_place_on_the_same_device() {
        let mut renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [32, 32], crate::HEIGHT / PAGE_HEIGHT).unwrap();
        let eyes = [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None];
        let mut centre = |model: &Model, appearance: &mut Option<Appearance>| {
            let skinned = model.skinned().unwrap();
            let fit = crate::vrm::Fit::new(model, &skinned, crate::HEIGHT);
            let worlds = model.worlds(&model.rest());
            let loaded = renderer.appearance(model, &skinned).unwrap();
            let shown = appearance.insert(loaded);
            shown.update(&skinned, &worlds, fit.placement(model, &worlds, crate::FLOOR), &[]);
            renderer.render(shown, eyes, Mat4::IDENTITY, 32).unwrap();
            pixel(&renderer.read().unwrap(), 64, 16, 16)
        };
        let mut shown = None;
        let red = centre(&crate::vrm::tests::plain([1.0, 0.0, 0.0, 1.0]), &mut shown);
        assert!(red[0] > 100 && red[2] == 0 && red[3] == 255, "{red:?}");
        let blue = centre(&crate::vrm::tests::plain([0.0, 0.0, 1.0, 1.0]), &mut shown);
        assert!(blue[2] > 100 && blue[0] == 0 && blue[3] == 255, "{blue:?}");
        let red = centre(&crate::vrm::tests::plain([1.0, 0.0, 0.0, 1.0]), &mut shown);
        assert!(red[0] > 100 && red[2] == 0, "and back: {red:?}");
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Golden {
        eye: [f32; 3],
        size: u32,
        time: f32,
        quad: f32,
        floor: f32,
        height: f32,
        page_height: f32,
    }

    fn golden() -> Golden {
        serde_json::from_str(include_str!("../golden/pose.json")).unwrap()
    }

    #[test]
    fn the_golden_pose_is_framed_as_the_host_frames_the_puppet() {
        let golden = golden();
        assert_eq!([golden.quad, golden.floor, golden.height, golden.page_height], [crate::QUAD, crate::FLOOR, crate::HEIGHT, PAGE_HEIGHT]);
    }

    fn golden_render(model: &Model, motion: &[u8]) -> Vec<u8> {
        let golden = golden();
        let standing = model.standing();
        let clip = crate::motion::Clip::parse(motion, model.rest_hips()).unwrap();
        let mut animator = crate::motion::Animator::new([("idle".to_owned(), clip)].into(), Vec::new(), crate::motion::Random::seeded());
        animator.update(golden.time);
        let mut pose = model.pose(&animator.humanoid(&standing, model.rest_hips()));
        model.express(&mut pose, "blink", 1.0);
        let eyes = [eye_projection(Vec3::from(golden.eye), golden.quad / 2.0, golden.quad / 2.0), None];
        let pixels = draw_at(model, &pose, [golden.size; 2], eyes, Vec3::ZERO, golden.height, golden.floor);
        let row = (golden.size * 8) as usize;
        pixels.chunks_exact(row).flat_map(|line| &line[..row / 2]).copied().collect()
    }

    /// A recorded transcript the page waves at, through the overlay's driver and the real classifier, to the figure on screen.
    #[test]
    fn a_recorded_transcript_the_page_waves_at_waves_the_overlays_figure() {
        use glam::Quat;
        assert!(crate::played("wave") && crate::played("idle"), "the overlay loads the gesture clips beside its idles");
        let replay = &crate::action::tests::replays()[0];
        let decisions = crate::action::tests::replay(replay);
        assert!(decisions.iter().any(|action| action.name == "wave"), "the page waves at this transcript: {decisions:?}");
        let model = Model::parse(include_bytes!("../golden/figure.vrm")).unwrap();
        let standing = model.standing();
        let raised = Quat::from_rotation_z(-1.2).to_array().repeat(2);
        let wave = serde_json::json!({ "name": "test wave", "duration": 2.0, "tracks": [{ "name": "rightUpperArm.quaternion", "times": [0.0, 2.0], "values": raised }] });
        let clips = |gestures: bool| {
            let idle = crate::motion::Clip::parse(include_bytes!("../golden/idle.json"), model.rest_hips()).unwrap();
            let mut clips = std::collections::HashMap::from([("idle".to_owned(), idle)]);
            if gestures {
                clips.insert("wave".to_owned(), crate::motion::Clip::parse(&serde_json::to_vec(&wave).unwrap(), model.rest_hips()).unwrap());
            }
            clips
        };
        let golden = golden();
        let eyes = [eye_projection(Vec3::from(golden.eye), golden.quad / 2.0, golden.quad / 2.0), None];
        let frame = |gestures: bool, after: f32| {
            let mut animator = crate::motion::Animator::new(clips(gestures), Vec::new(), crate::motion::Random::seeded());
            for action in &decisions {
                crate::act(&mut animator, action);
            }
            for _ in 0..(after / 0.02) as usize {
                animator.update(0.02);
            }
            let humanoid = animator.humanoid(&standing, model.rest_hips());
            let pose = model.pose(&humanoid);
            let pixels = draw_at(&model, &pose, [golden.size; 2], eyes, Vec3::ZERO, golden.height, golden.floor);
            let row = (golden.size * 8) as usize;
            (humanoid.rotations.get("rightUpperArm"), pixels.chunks_exact(row).flat_map(|line| &line[..row / 2]).copied().collect::<Vec<u8>>())
        };
        let (arm, waving) = frame(true, 1.0);
        let (_, idle) = frame(false, 1.0);
        let (_, after) = frame(true, 3.0);
        if let Some(directory) = std::env::var_os("VOICE_VR_PROOF") {
            for (name, pixels) in [("idle", &idle), ("waving", &waving), ("after", &after)] {
                image::save_buffer(std::path::Path::new(&directory).join(format!("{name}.png")), pixels, golden.size, golden.size, image::ExtendedColorType::Rgba8).unwrap();
            }
        }
        let held = Quat::from_rotation_z(-1.2);
        assert!(arm.unwrap().abs_diff_eq(held, 1e-4), "mid-gesture the arm follows the wave clip: {arm:?}");
        let moved = difference(&waving, &idle);
        assert!(moved.coverage < 0.8, "the waving figure differs from the idle one: overlap {:.4}", moved.coverage);
        let back = difference(&after, &idle);
        eprintln!("overlap with the idle figure: waving {:.4}, after {:.4}", moved.coverage, back.coverage);
        assert!(back.coverage > 0.95, "after the clip the figure is back in its idle: overlap {:.4}", back.coverage);
    }

    struct Difference {
        coverage: f32,
        color: f32,
    }

    fn difference(native: &[u8], page: &[u8]) -> Difference {
        let (mut both, mut either, mut error) = (0usize, 0usize, 0f64);
        for (a, b) in native.chunks_exact(4).zip(page.chunks_exact(4)) {
            let (in_a, in_b) = (a[3] > 127, b[3] > 127);
            either += (in_a || in_b) as usize;
            both += (in_a && in_b) as usize;
            if in_a || in_b {
                error += (0..3).map(|channel| (a[channel] as f64 - b[channel] as f64).abs()).sum::<f64>() / 3.0;
            }
        }
        Difference { coverage: both as f32 / either.max(1) as f32, color: (error / either.max(1) as f64) as f32 }
    }

    #[test]
    fn the_native_render_of_the_golden_pose_matches_the_page() {
        let model = Model::parse(include_bytes!("../golden/figure.vrm")).unwrap();
        let native = golden_render(&model, include_bytes!("../golden/idle.json"));
        let mut page = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&include_bytes!("../golden/page.rgba.gz")[..]), &mut page).unwrap();
        let difference = difference(&native, &page);
        eprintln!("golden: silhouette overlap {:.4}, mean colour error {:.2}/255", difference.coverage, difference.color);
        assert!(difference.coverage >= COVERAGE, "the native silhouette overlaps the page's by {:.4}", difference.coverage);
        assert!(difference.color <= COLOR, "the native colours differ from the page's by {:.2}/255 on average", difference.color);
    }
}
