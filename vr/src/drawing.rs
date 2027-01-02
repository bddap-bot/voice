//! What drawing a figure takes whatever GPU draws it: its shaders, the draws and their pipelines, and the values they read.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use avatar_core::model::BlendFactor;
use avatar_core::particles::{Alignment, Look as ParticleLook, RenderMode};
use glam::{Mat3, Mat4, Quat, Vec3, Vec4};

use crate::vrm::look::{MAPS, self, Features, Look, Map, MaterialData, Outlined, FALLBACK_LEVELS, FALLBACK_LEVEL_HEIGHT, FALLBACK_RANGE, FALLBACK_WIDTH};
use crate::vrm::particles::{Blend, Definition, Particles};
use crate::vrm::{Alpha, Cull, Material, Model, OutlineWidth, Skinned, Stencil};

pub const PAGE_HEIGHT: f32 = 2.7;
/// The widest anisotropic filtering the avatar's textures take: on the Frame 16x cost about 0.3 ms a frame more than 4x.
pub const ANISOTROPY: f32 = 4.0;
/// Samples a pixel.
pub const SAMPLES: u32 = 4;

/// A WGSL shader parsed and validated once, compiled for each set of override constants it is used with.
pub struct Shader {
    pub module: naga::Module,
    pub info: naga::valid::ModuleInfo,
}

impl Shader {
    pub fn parse(text: &str) -> Shader {
        let module = naga::front::wgsl::parse_str(text).unwrap_or_else(|error| panic!("{}", error.emit_to_string(text)));
        Shader::checked(module).unwrap_or_else(|error| panic!("{error:?}"))
    }

    /// The shader with its override constants set, which every backend's writer takes.
    pub fn set(&self, stage: naga::ShaderStage, entry: &str, constants: &naga::back::PipelineConstants) -> Result<(std::borrow::Cow<'_, naga::Module>, std::borrow::Cow<'_, naga::valid::ModuleInfo>), String> {
        naga::back::pipeline_constants::process_overrides(&self.module, &self.info, Some((stage, entry)), constants).map_err(|error| format!("{entry}: {error:?}"))
    }

    /// The figure shader with one material's numbers as constants, so all that they leave unused folds away.
    pub fn baked(&self, material: &MaterialData, look: &Look) -> Result<Shader, String> {
        let mut bytes = vec![0; MATERIAL_STRIDE];
        put(&mut bytes, 0, material);
        put(&mut bytes, LOOK_AT, look);
        let mut module = self.module.clone();
        for (name, from) in [("drawn_material", 0), ("drawn_look", LOOK_AT)] {
            let (global, ty) = module.global_variables.iter().find(|(_, global)| global.name.as_deref() == Some(name)).map(|(at, global)| (at, global.ty)).ok_or(name)?;
            let value = constant(&mut module, ty, &bytes[from..])?;
            let global = module.global_variables.get_mut(global);
            (global.space, global.binding, global.init) = (naga::AddressSpace::Private, None, Some(value));
        }
        Shader::checked(module).map_err(|error| format!("baked: {error:?}"))
    }

    fn checked(module: naga::Module) -> Result<Shader, naga::WithSpan<naga::valid::ValidationError>> {
        let info = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::PUSH_CONSTANT).validate(&module)?;
        Ok(Shader { module, info })
    }
}

/// `bytes` as a constant of the type `ty` in `module`.
fn constant(module: &mut naga::Module, ty: naga::Handle<naga::Type>, bytes: &[u8]) -> Result<naga::Handle<naga::Expression>, String> {
    use naga::{ArraySize, Expression, Literal, ScalarKind, Span, TypeInner};
    let word = |scalar: naga::Scalar, at: usize| {
        let word: [u8; 4] = bytes[at..at + 4].try_into().unwrap();
        Ok(Expression::Literal(match scalar.kind {
            ScalarKind::Float => Literal::F32(f32::from_le_bytes(word)),
            ScalarKind::Uint => Literal::U32(u32::from_le_bytes(word)),
            ScalarKind::Sint => Literal::I32(i32::from_le_bytes(word)),
            kind => return Err(format!("no constant of {kind:?}")),
        }))
    };
    let parts: Vec<(naga::Handle<naga::Type>, usize)> = match module.types[ty].inner {
        TypeInner::Scalar(scalar) => {
            let value = word(scalar, 0)?;
            return Ok(module.global_expressions.append(value, Span::UNDEFINED));
        }
        TypeInner::Vector { size, scalar } => {
            let words = (0..size as usize).map(|at| word(scalar, 4 * at)).collect::<Result<Vec<_>, String>>()?;
            let components = words.into_iter().map(|word| module.global_expressions.append(word, Span::UNDEFINED)).collect();
            return Ok(module.global_expressions.append(Expression::Compose { ty, components }, Span::UNDEFINED));
        }
        TypeInner::Array { base, size: ArraySize::Constant(count), stride } => (0..count.get() as usize).map(|at| (base, at * stride as usize)).collect(),
        TypeInner::Struct { ref members, .. } => members.iter().map(|member| (member.ty, member.offset as usize)).collect(),
        ref other => return Err(format!("no constant of {other:?}")),
    };
    let components = parts.into_iter().map(|(ty, at)| constant(module, ty, &bytes[at..])).collect::<Result<_, _>>()?;
    Ok(module.global_expressions.append(Expression::Compose { ty, components }, Span::UNDEFINED))
}

/// The particle shader, its resources declared by `bindings`.
pub fn particle_shader(bindings: &str) -> Shader {
    Shader::parse(&(bindings.to_owned() + include_str!("../shaders/particles.wgsl")))
}

/// The override constants a figure pipeline's shaders are compiled with.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Shading {
    pub features: Features,
    pub outline: Outlined,
    /// Whether its material names a texture for its colour, and one for its shade.
    pub base_textured: bool,
    pub shade_textured: bool,
}

impl Shading {
    /// Each lighting with every feature and with none, as each part of an outline and as the surface itself.
    #[cfg(test)]
    pub fn every() -> impl Iterator<Item = Shading> {
        use crate::vrm::look::Lighting;
        [Lighting::Lit, Lighting::Flat, Lighting::Multilayer, Lighting::ToonStandard, Lighting::Ramp, Lighting::Lambert].into_iter().flat_map(|lighting| {
            [(Features { lighting, ..Features::default() }, false), (Features { lighting, ..Features::every() }, true)].into_iter().flat_map(|(features, textured)| {
                [Outlined::None, Outlined::Lit, Outlined::Unlit, Outlined::Layered].map(|outline| Shading { features, outline, base_textured: textured, shade_textured: textured })
            })
        })
    }

    pub fn constants(self) -> naga::back::PipelineConstants {
        self.features.constants().chain([("outline_kind", self.outline as u32), ("base_textured", self.base_textured as u32), ("shade_textured", self.shade_textured as u32)].map(|(name, value)| (name, value as f64))).map(|(name, value)| (name.to_owned(), value)).collect()
    }
}

/// What a drawing reads that changes from frame to frame, kept out of its recorded commands so that a target whose
/// draws are unchanged submits the commands it recorded before.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Frame {
    pub eyes: [Eye; 2],
    /// The rotation from the space the figure is placed in back to its model space, where a clear coat's fallback is
    /// looked up.
    pub model: [f32; 4],
    pub outline_scale: f32,
    /// Seconds the figure's expressions have run, wrapped at CLOCK_WRAP.
    pub seconds: f32,
    pub pad: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Eye {
    pub view_projection: [f32; 16],
    pub camera: [f32; 3],
    pub focal: f32,
}

/// The seconds a figure has shown wrap at this before the shader reads them as an f32, which past a day would step them
/// too coarsely to move anything smoothly; a whole turn of a hue at any speed in thousandths.
pub const CLOCK_WRAP: f64 = 20_000.0;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ParticlePush {
    pub view_projection: [f32; 16],
    pub eye: [f32; 3],
    /// Its place among the systems the frame draws.
    pub system: u32,
    pub right: [f32; 3],
    pub pad: u32,
    pub up: [f32; 3],
    pub focal: f32,
}

/// One particle system's values the shader reads, in `particles.wgsl`'s `System` layout.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SystemData {
    pub tint: [f32; 4],
    pub emission: [f32; 3],
    pub cutoff: f32,
    pub uv: [f32; 4],
    pub pivot: [f32; 3],
    pub length_scale: f32,
    pub speed_scale: f32,
    pub max_size: f32,
    pub form: Form,
    pub blend: u32,
    pub untinted: u32,
    pub pad: [u32; 3],
}

/// How a particle stands, by the numbers `particles.wgsl` names.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Form {
    /// Along the view's own axes.
    View,
    /// Toward the eye.
    Facing,
    /// As the core turns it.
    Turned,
    Stretched,
    Vertical,
    Mesh,
}

impl Form {
    fn of(look: &ParticleLook) -> Form {
        match (look.mode, look.alignment) {
            (RenderMode::Mesh, _) => Form::Mesh,
            (RenderMode::Stretch, _) => Form::Stretched,
            (RenderMode::HorizontalBillboard, _) => Form::Turned,
            (RenderMode::VerticalBillboard, _) => Form::Vertical,
            (_, Alignment::View) => Form::View,
            (_, Alignment::Facing) => Form::Facing,
            (_, Alignment::World | Alignment::Local | Alignment::Velocity) => Form::Turned,
        }
    }
}

/// The view's right and up axes in the space `view_projection` maps from, and its focal length up: a perspective's
/// clip x runs along the view's right and its w against the view's forward.
pub fn view_axes(view_projection: Mat4) -> (Vec3, Vec3, f32) {
    let ahead = view_projection.row(3).truncate();
    let back = -ahead.normalize();
    let across = view_projection.row(0).truncate();
    let right = (across - across.dot(back) * back).normalize();
    let up = back.cross(right);
    (right, up, view_projection.row(1).truncate().dot(up).abs() / ahead.length())
}

/// Where the eye whose view and projection make `view_projection` sits: the point every clip coordinate but depth
/// leaves at zero.
pub fn camera(view_projection: Mat4) -> Vec3 {
    let rows = view_projection.transpose();
    let solve = Mat3::from_cols(rows.x_axis.truncate(), rows.y_axis.truncate(), rows.w_axis.truncate()).transpose();
    solve.inverse() * -Vec3::new(rows.x_axis.w, rows.y_axis.w, rows.w_axis.w)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PipelineKey {
    /// How it lays its colour over what is behind it, None to replace it.
    pub blend: Option<(BlendFactor, BlendFactor)>,
    pub cull: Cull,
    pub depth_write: bool,
    pub stencil: Option<Stencil>,
    pub pass: Pass,
    pub shading: Shading,
}

/// How a draw meets the depth buffer. A fragment shader that may discard is shaded before its depth test, and an
/// opaque or alpha-tested surface that writes depth is shaded only where it is the nearest.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pass {
    /// Lays down the depth of what passes the alpha test, before anything is shaded.
    Depth { cutout: bool },
    /// Shades where the depth pass left this surface's own depth. An alpha-tested surface still discards here, where
    /// another surface coplanar with its holes left that depth; with depth writes off a discard keeps the early test.
    Equal { cutout: bool },
    /// Shades whatever passes the depth test: a surface whose depth is not laid down before, and that discards none.
    Shade,
    /// Shades what passes the alpha test: an outline hull, or a surface that may discard and whose depth is not laid down before.
    Cutout,
}

/// What of a material one draw draws.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Depth,
    Surface { prepassed: bool },
    Outline,
}

impl std::hash::Hash for PipelineKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self.pass, self.shading, self.cull, self.depth_write).hash(state);
    }
}

impl PipelineKey {
    fn new(material: &Material, part: Part) -> PipelineKey {
        let (outline, depth) = (part == Part::Outline, part == Part::Depth);
        let outlined = match material.outline.as_ref().filter(|_| outline) {
            None => Outlined::None,
            Some(outline) if outline.layer.is_some() => Outlined::Layered,
            Some(outline) if outline.lighting_mix == 0.0 => Outlined::Unlit,
            Some(_) => Outlined::Lit,
        };
        let shaded = matches!(outlined, Outlined::None | Outlined::Lit);
        let features = match material.features {
            _ if depth && material.alpha == Alpha::Opaque => Features::default(),
            features if depth => features.covering(),
            // A layer is tinted by the adjusted albedo under its decals.
            features if !shaded => Features { adjust: features.adjust, decals: features.decals, ..features.covering() },
            features => features,
        };
        PipelineKey {
            blend: (material.alpha == Alpha::Blend).then_some(material.blend),
            cull: if outline { Cull::Front } else { material.cull },
            depth_write: material.depth_write,
            stencil: if outline { material.outline.as_ref().and_then(|outline| outline.stencil) } else { material.stencil },
            shading: Shading { features, outline: outlined, base_textured: material.base_image.is_some(), shade_textured: !depth && shaded && material.shade_image.is_some() },
            pass: match part {
                Part::Depth => Pass::Depth { cutout: material.alpha == Alpha::Cutout },
                Part::Surface { prepassed: true } => Pass::Equal { cutout: material.alpha == Alpha::Cutout },
                Part::Surface { prepassed: false } if !material.discards => Pass::Shade,
                Part::Surface { prepassed: false } | Part::Outline => Pass::Cutout,
            },
        }
    }

    /// What the vertex shader is compiled with.
    pub fn vertex(&self) -> Shading {
        Shading { features: Features { normal: self.shading.features.tangents(), ..Features::default() }, ..Shading::default() }
    }

    /// The fragment shader's entry, or none for a surface that writes its depth alone.
    pub fn fragment(&self) -> Option<&'static str> {
        match self.pass {
            Pass::Depth { cutout: false } => None,
            Pass::Depth { cutout: true } => Some("depth"),
            Pass::Equal { cutout: false } | Pass::Shade => Some("fragment"),
            Pass::Equal { cutout: true } | Pass::Cutout => Some("cutout"),
        }
    }

    pub fn colors(&self) -> bool {
        !matches!(self.pass, Pass::Depth { .. })
    }

    /// Whether it draws only where the depth is its own, and whether it writes its depth.
    pub fn depth(&self) -> (bool, bool) {
        match self.pass {
            Pass::Equal { .. } => (true, false),
            _ => (false, self.depth_write),
        }
    }

    /// The colour's source and destination factors, then the alpha's: the image holds how much of what is behind the
    /// figure it hides, and only a surface that dims it hides more.
    pub fn blends(&self) -> Option<[BlendFactor; 4]> {
        self.blend.map(|(from, to)| match to {
            BlendFactor::OneMinusSrcAlpha | BlendFactor::OneMinusSrcColor => [from, to, BlendFactor::One, BlendFactor::OneMinusSrcAlpha],
            _ => [from, to, BlendFactor::Zero, BlendFactor::One],
        })
    }
}

/// `PipelineKey::blends` of a particle system.
pub fn particle_blends(blend: Blend) -> Option<[BlendFactor; 4]> {
    use BlendFactor::*;
    match blend {
        Blend::Opaque | Blend::Cutout => None,
        Blend::Alpha | Blend::Premultiplied => Some([One, OneMinusSrcAlpha, One, OneMinusSrcAlpha]),
        Blend::Add => Some([One; 4]),
        Blend::Multiply => Some([DstColor, Zero, Zero, One]),
    }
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

    /// The figure shader under these lights, its resources declared by `bindings`.
    pub fn shader(&self, bindings: &str) -> Shader {
        let constants: String = [("KEY_DIRECTION", self.key_direction), ("KEY_COLOR", self.key_color), ("RIM_DIRECTION", self.rim_direction), ("RIM_COLOR", self.rim_color), ("SKY", self.sky), ("GROUND", self.ground)]
            .map(|(name, light)| format!("const {name} = vec3<f32>({:?}, {:?}, {:?});\n", light.x, light.y, light.z)).concat();
        let (reflection, cube_map) = (self.unassigned_reflection, self.unassigned_cube_map);
        let unassigned = format!(
            "const UNASSIGNED_REFLECTION = vec3<f32>({:?}, {:?}, {:?});\nconst UNASSIGNED_CUBE_MAP = vec4<f32>({:?}, {:?}, {:?}, {:?});\n",
            reflection.x, reflection.y, reflection.z, cube_map.x, cube_map.y, cube_map.z, cube_map.w
        );
        Shader::parse(&(constants + &unassigned + &look::declarations() + bindings + include_str!("../shaders/avatar.wgsl")))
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

pub fn bytes_of<T: Copy>(values: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(values.as_ptr() as *const u8, std::mem::size_of_val(values)) }
}

/// A uniform buffer's offsets are whole multiples of this on every device.
pub const ALIGNED: usize = 256;
/// A material's uniforms: its `MaterialData`, then its `Look`.
pub const LOOK_AT: usize = std::mem::size_of::<MaterialData>().next_multiple_of(ALIGNED);
pub const MATERIAL_STRIDE: usize = LOOK_AT + std::mem::size_of::<Look>().next_multiple_of(ALIGNED);

/// `value` at `at` in `bytes`.
pub fn put<T: Copy>(bytes: &mut [u8], at: usize, value: &T) {
    let value = bytes_of(std::slice::from_ref(value));
    bytes[at..at + value.len()].copy_from_slice(value);
}

fn material_data(material: &crate::vrm::Material) -> MaterialData {
    let outline = material.outline.as_ref();
    MaterialData {
        base: material.base,
        shade: material.shade,
        blend: (material.alpha == Alpha::Blend) as u8 as f32,
        toon_from: material.shading_shift + 1.0 - material.shading_toony,
        toon_by: 1.0 / (2.0 - 2.0 * material.shading_toony).max(1e-4),
        cutoff: if material.alpha == Alpha::Opaque { 0.0 } else { material.cutoff },
        equalization: material.equalization,
        outline_color: outline.map_or([0.0; 3], |outline| outline.color),
        outline_lighting_mix: outline.map_or(0.0, |outline| outline.lighting_mix),
        outline_width: outline.map_or(0.0, |outline| outline.factor),
        outline_screen: outline.is_some_and(|outline| outline.width == OutlineWidth::Screen) as u8 as f32,
        outline_layered: outline.is_some_and(|outline| outline.layer.is_some()) as u8 as f32,
        outline_tint: outline.map_or(0.0, |outline| outline.tint),
        alpha_add: material.alpha_add,
        ..MaterialData::default()
    }
}

/// How a picture's texels are held: sRGB or linear bytes, or half floats, which are not mipped.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Texels {
    Srgb,
    Linear,
    Half,
}

/// One texture a figure draws from.
pub struct Picture<'a> {
    pub width: u32,
    pub height: u32,
    pub layers: u32,
    pub kind: Texels,
    /// Whether the shader reads it as an array.
    pub array: bool,
    pub texels: Cow<'a, [u8]>,
}

impl Picture<'_> {
    pub fn white() -> Picture<'static> {
        Picture { width: 1, height: 1, layers: 1, kind: Texels::Srgb, array: false, texels: Cow::Borrowed(&[255; 4]) }
    }

    pub fn of(image: &crate::vrm::Image, kind: Texels) -> Picture<'_> {
        Picture { width: image.width, height: image.height, layers: 1, kind, array: false, texels: Cow::Borrowed(&image.rgba) }
    }
}

/// The figure's textures: its images, its looks' own, its matcaps, its cubes and white, in that order.
pub fn pictures(model: &Model) -> Result<Vec<Picture<'_>>, String> {
    let looks = &model.looks;
    let mut pictures: Vec<Picture> = model.images.iter().map(|image| Picture::of(image, Texels::Srgb)).collect();
    pictures.extend(looks.images.iter().map(|map| Picture::of(&map.image, if map.srgb { Texels::Srgb } else { Texels::Linear })));
    pictures.push(match &looks.matcaps[..] {
        [] => Picture { array: true, ..Picture::white() },
        layers => Picture { width: layers[0].width, height: layers[0].height, layers: layers.len() as u32, kind: Texels::Srgb, array: true, texels: layers.iter().flat_map(|layer| layer.rgba.iter().copied()).collect() },
    });
    let cubes = &looks.cubes[..];
    let (width, height) = (FALLBACK_WIDTH, FALLBACK_LEVELS * FALLBACK_LEVEL_HEIGHT);
    if cubes.iter().any(|cube| (cube.width, cube.height) != (width, height) || cube.rgba.len() != (4 * width * height) as usize) {
        return Err(format!("a cube is not {width}x{height}"));
    }
    // RGBM's multiplier differs between neighbouring texels, so it is decoded before the sampler filters it.
    let halves = cubes.iter().flat_map(|cube| cube.rgba.chunks_exact(4)).flat_map(|texel| {
        let range = texel[3] as f32 / 255.0 * FALLBACK_RANGE;
        [texel[0] as f32 / 255.0 * range, texel[1] as f32 / 255.0 * range, texel[2] as f32 / 255.0 * range, 1.0]
    }).flat_map(|value| half(value).to_ne_bytes());
    pictures.push(match cubes {
        [] => Picture { width: 1, height: 1, layers: 1, kind: Texels::Half, array: true, texels: Cow::Borrowed(&[0; 8]) },
        cubes => Picture { width, height, layers: cubes.len() as u32, kind: Texels::Half, array: true, texels: halves.collect() },
    });
    pictures.push(Picture::white());
    Ok(pictures)
}

pub const BASE: u32 = 0;
pub const SHADE: u32 = 1;
pub const OUTLINE_WIDTH: u32 = 3;
pub const MATCAPS: u32 = 8;
pub const CUBES: u32 = 9;

/// Each texture binding of `material` and the picture of `pictures(model)` it reads.
pub fn textures(model: &Model, material: &Material) -> Vec<(u32, usize)> {
    let maps = model.images.len();
    let matcaps = maps + model.looks.images.len();
    let (cubes, white) = (matcaps + 1, matcaps + 2);
    let outline = material.outline.as_ref().and_then(|outline| outline.layer.map(|layer| maps + layer).or(outline.width_image));
    let own = Map::ALL.iter().map(|&map| (map.binding(), material.maps[map as usize].map_or(white, |image| maps + image)));
    [(BASE, material.base_image.unwrap_or(white)), (SHADE, material.shade_image.unwrap_or(white)), (OUTLINE_WIDTH, outline.unwrap_or(white)), (MATCAPS, matcaps), (CUBES, cubes)].into_iter().chain(own).collect()
}

pub struct DrawCall {
    pub first: u32,
    pub count: u32,
    /// Places in `Scene::keys`.
    depth: Option<usize>,
    pub pipeline: usize,
    pub material: usize,
    pub outline: bool,
    /// The joint whose space Unity draws the renderer in.
    root: u16,
    switched: Option<usize>,
    pub slot: Option<(usize, usize)>,
    /// Its place among the draws, which a run of sorted ones of one queue shares: they draw farthest first.
    run: usize,
    /// Where a sorted one is sorted from: a joint and a point it carries.
    centre: Option<(u16, Vec3)>,
    /// Its place among the scene's `pushes`.
    pub at: usize,
}

impl DrawCall {
    /// What the shaders read of it in `eye`.
    pub fn push(&self, eye: u32) -> Push {
        Push { outline: self.outline as u32, eye, root: self.root as u32 }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Push {
    outline: u32,
    eye: u32,
    root: u32,
}

/// A figure as it is drawn now.
pub struct Scene {
    /// The pipelines its draws take.
    pub keys: Vec<PipelineKey>,
    drawn: Vec<DrawCall>,
    /// What the shader reads of each material.
    pub data: Vec<(MaterialData, Look)>,
    slots: HashMap<(usize, usize), usize>,
    /// Each joint's transform.
    pub palette: Vec<Mat4>,
    turn: Quat,
    pub hidden: HashSet<usize>,
    /// Seconds the figure's expressions have run.
    pub seconds: f64,
}

impl Scene {
    pub fn new(model: &Model, skinned: &Skinned) -> Scene {
        let mut keys: Vec<PipelineKey> = Vec::new();
        let mut place = |key: PipelineKey| keys.iter().position(|made| *made == key).unwrap_or_else(|| {
            keys.push(key);
            keys.len() - 1
        });
        // The depth of a surface that gives way to the stencil, or is drawn after one that may write it, must not be there first.
        let first_stenciled_queue = model.materials.iter().filter(|material| material.stenciled()).map(|material| material.queue).min();
        let (mut drawn, mut sorting, mut run) = (Vec::new(), None, 0);
        for draw in &skinned.draws {
            let material = &model.materials[draw.material];
            let prepassed = material.alpha != Alpha::Blend && material.depth_write && !material.stenciled() && first_stenciled_queue.is_none_or(|queue| material.queue <= queue);
            let queue = draw.centre.map(|_| material.queue);
            run += (queue.is_none() || queue != sorting) as usize;
            sorting = queue;
            for outline in std::iter::once(false).chain(material.outline.as_ref().map(|_| true)) {
                drawn.push(DrawCall {
                    first: draw.first,
                    count: draw.count,
                    depth: (!outline && prepassed).then(|| place(PipelineKey::new(material, Part::Depth))),
                    pipeline: place(PipelineKey::new(material, if outline { Part::Outline } else { Part::Surface { prepassed } })),
                    material: draw.material,
                    outline,
                    root: draw.root,
                    switched: draw.switched,
                    slot: draw.slot,
                    run,
                    centre: draw.centre,
                    at: drawn.len(),
                });
            }
        }
        Scene {
            keys,
            drawn,
            data: model.materials.iter().map(|material| (material_data(material), *material.look)).collect(),
            slots: model.slots(),
            palette: vec![Mat4::IDENTITY; skinned.joints()],
            turn: Quat::IDENTITY,
            hidden: model.hidden_at_rest(),
            seconds: 0.0,
        }
    }

    /// What is drawn, in order, each by its pipeline's place in `keys`: the depth of the solid surfaces, then every
    /// surface, the sorted ones of each queue farthest from `camera` first.
    pub fn draws(&self, camera: Vec3) -> Vec<(&DrawCall, usize)> {
        let mut shown: Vec<&DrawCall> = self.drawn.iter().filter(|drawn| drawn.switched.is_none_or(|node| !self.hidden.contains(&node)) && drawn.slot.is_none_or(|slot| self.slots.get(&slot) == Some(&drawn.material))).collect();
        // A float that is not negative sorts as its bits do.
        shown.sort_by_cached_key(|drawn| (drawn.run, drawn.centre.map(|(joint, at)| std::cmp::Reverse(self.palette[joint as usize].transform_point3(at).distance_squared(camera).to_bits()))));
        shown.iter().filter_map(|drawn| Some((*drawn, drawn.depth?))).chain(shown.iter().map(|drawn| (*drawn, drawn.pipeline))).collect()
    }

    /// The pipelines that colour what `material` fills, by their places in `keys`.
    pub fn colouring(&self, material: usize) -> std::collections::BTreeSet<usize> {
        self.drawn.iter().filter(|drawn| drawn.material == material).map(|drawn| drawn.pipeline).collect()
    }

    /// Every material's, `MATERIAL_STRIDE` apart.
    pub fn uniforms(&self) -> Vec<u8> {
        let mut bytes = vec![0; MATERIAL_STRIDE * self.data.len()];
        for (at, (material, look)) in self.data.iter().enumerate() {
            put(&mut bytes, MATERIAL_STRIDE * at, material);
            put(&mut bytes, MATERIAL_STRIDE * at + LOOK_AT, look);
        }
        bytes
    }

    /// What the shaders read of each draw, whether it is shown or not.
    pub fn pushes(&self) -> impl ExactSizeIterator<Item = Push> + '_ {
        self.drawn.iter().map(|drawn| drawn.push(0))
    }

    pub fn place(&mut self, skinned: &Skinned, worlds: &[Mat4], placement: Mat4) {
        self.turn = placement.to_scale_rotation_translation().1.inverse();
        skinned.write_palette(worlds, placement, &mut self.palette);
    }

    /// Which maps the materials that draw by each of the `keys` name between them.
    pub fn maps(&self, model: &Model) -> Vec<[bool; MAPS]> {
        let mut named = vec![[false; MAPS]; self.keys.len()];
        for drawn in &self.drawn {
            for place in drawn.depth.into_iter().chain([drawn.pipeline]) {
                for (named, map) in named[place].iter_mut().zip(&model.materials[drawn.material].maps) {
                    *named |= map.is_some();
                }
            }
        }
        named
    }

    /// The frame `eyes` see, `space` mapping what they project from where the figure is placed.
    pub fn frame(&self, eyes: [Option<Mat4>; 2], space: Mat4, outline_scale: f32) -> Frame {
        let mut frame = Frame { model: self.turn.to_array(), outline_scale, seconds: (self.seconds % CLOCK_WRAP) as f32, ..Frame::default() };
        for (side, projection) in eyes.iter().enumerate() {
            let Some(projection) = projection else { continue };
            let view_projection = *projection * space;
            frame.eyes[side] = Eye { view_projection: view_projection.to_cols_array(), camera: camera(view_projection).to_array(), focal: projection.y_axis.y };
        }
        frame
    }

    /// Draws the figure's materials as its clips move and fill them from the next frame on; returns those that changed.
    pub fn rematerial(&mut self, shown: &mut crate::evaluated::Shown) -> Vec<usize> {
        let moved = std::mem::take(&mut shown.moved).into_iter().filter_map(|at| {
            let (index, material) = &shown.materials[at];
            let data = (material_data(material), *material.look);
            let written = &mut self.data[*index];
            (*written != data).then(|| {
                *written = data;
                *index
            })
        }).collect();
        self.slots.extend(&shown.slots);
        moved
    }
}

/// What a figure's particle systems draw from, the same from frame to frame.
pub struct ParticleMeshes {
    /// A position and a UV each.
    pub vertices: Vec<[f32; 5]>,
    pub indices: Vec<u32>,
    /// Each system's first index and how many it draws.
    pub draws: Vec<(u32, u32)>,
}

impl ParticleMeshes {
    pub fn new(definition: &Definition) -> ParticleMeshes {
        let mut vertices: Vec<[f32; 5]> = vec![[-0.5, 0.5, 0.0, 0.0, 0.0], [0.5, 0.5, 0.0, 1.0, 0.0], [0.5, -0.5, 0.0, 1.0, 1.0], [-0.5, -0.5, 0.0, 0.0, 1.0]];
        let mut indices: Vec<u32> = vec![0, 1, 2, 0, 2, 3];
        let quad = (0, indices.len() as u32);
        let mut meshes = Vec::new();
        for mesh in &definition.meshes {
            meshes.push((indices.len() as u32, mesh.indices.len() as u32));
            indices.extend(mesh.indices.iter().map(|index| index + vertices.len() as u32));
            vertices.extend(mesh.positions.iter().zip(&mesh.uvs).map(|(p, uv)| [p.x, p.y, p.z, uv.x, uv.y]));
        }
        let draws = definition.systems.iter().map(|system| system.mesh.map_or(quad, |mesh| meshes[mesh])).collect();
        ParticleMeshes { vertices, indices, draws }
    }
}

/// A particle system the next frame draws.
#[derive(Clone)]
pub struct ShownSystem {
    pub system: usize,
    /// Its image of the definition's, if it has one.
    pub image: Option<usize>,
    pub blend: Blend,
    /// Its particles, among the frame's.
    pub instances: std::ops::Range<u32>,
    pub data: SystemData,
}

/// What the shader reads that is one view's of the system at `system` among those shown, `view_projection` mapping from
/// the figure's model space.
pub fn particle_push(system: usize, view_projection: Mat4) -> ParticlePush {
    let (right, up, focal) = view_axes(view_projection);
    ParticlePush { view_projection: view_projection.to_cols_array(), eye: camera(view_projection).to_array(), system: system as u32, right: right.to_array(), pad: 0, up: up.to_array(), focal }
}

/// The systems the frame draws, in order.
pub fn particle_systems(particles: &Particles) -> Vec<ShownSystem> {
    particles.shown.iter().map(|shown| {
        let (look, material) = (&particles.systems()[shown.system].look, particles.material(shown));
        ShownSystem {
            system: shown.system,
            image: material.image,
            blend: material.blend,
            instances: shown.instances.clone(),
            data: SystemData {
                tint: material.color.to_array(),
                emission: material.emission.to_array(),
                cutoff: material.cutoff,
                uv: material.uv,
                pivot: look.pivot.to_array(),
                length_scale: look.length_scale,
                speed_scale: look.speed_scale,
                max_size: look.max_size,
                form: Form::of(look),
                blend: material.blend as u32,
                untinted: material.untinted as u32,
                pad: [0; 3],
            },
        }
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outline_tests_and_writes_its_own_stencil() {
        let of = |reference| Some(Stencil { reference, compare: avatar_core::model::CompareFunction::Always, replaces_drawn: true, replaces_hidden: false });
        let mut material = crate::vrm::tests::plain([1.0; 4]).materials.remove(0);
        material.stencil = of(1);
        material.outline = Some(crate::vrm::Outline { width: OutlineWidth::World, factor: 1.0, width_image: None, color: [0.0; 3], lighting_mix: 0.0, layer: None, tint: 0.0, stencil: of(2) });
        assert_eq!([Part::Surface { prepassed: false }, Part::Outline].map(|part| PipelineKey::new(&material, part).stencil), [of(1), of(2)]);
    }

    #[test]
    fn a_horizontal_billboard_lies_as_the_core_turns_it_whatever_its_alignment() {
        for alignment in [Alignment::View, Alignment::Facing, Alignment::World, Alignment::Velocity] {
            let look = ParticleLook { mode: RenderMode::HorizontalBillboard, alignment, pivot: Default::default(), mesh: None, length_scale: 1.0, speed_scale: 0.0, max_size: 0.5 };
            assert_eq!(Form::of(&look), Form::Turned, "{alignment:?}");
        }
    }

    #[test]
    fn a_half_float_is_the_nearest_to_its_value() {
        for (value, bits) in [(0.0, 0), (1.0, 0x3c00), (0.5, 0x3800), (128.0, 0x5800), (0.2140, 0x32d9), (1e-5, 168), (1e-9, 0), (1e6, 0x7c00)] {
            assert_eq!(half(value), bits, "{value}");
        }
    }
}
