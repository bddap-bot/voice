//! What JavaScript hands WebGL 2 to draw the page's figure as the overlay draws it: its shaders in GLSL, its textures and
//! buffers once, then each frame's draws and what changed. `src/picture.js` is the other half.

use std::collections::HashMap;

use avatar_core::model::BlendFactor;
use glam::Mat4;
use serde::Serialize;

use crate::drawing::{bytes_of, camera, particle_blends, particle_shader, particle_systems, pictures, textures, Frame, Lights, ParticleMeshes, ParticlePush, Picture, Scene, Shader, Shading, SystemData, SystemDraw, Texels, ANISOTROPY, SAMPLES};
use crate::mover::Mover;
use crate::vrm::look::{Features, Look, Map, MaterialData, MAPS};
use crate::vrm::particles::Instance;
use crate::vrm::{Cull, Vertex};

/// Joints across a row of the palette's texture, four texels each.
const PALETTE_JOINTS: usize = 256;
/// Texels across a row of the particle curves' texture.
const CURVE_TEXELS: usize = 1024;
/// A uniform buffer's offsets are whole multiples of this on every device.
const ALIGNED: usize = 256;
/// The figure shader's edge sampler, which holds a texture's last texel past its edge where the other repeats.
const EDGE_SAMPLER: u32 = 10;

/// Where a run of values lies in WebAssembly's memory, its length counted as JavaScript reads it.
#[repr(C)]
#[derive(Clone, Copy, Serialize)]
struct Span {
    at: usize,
    length: usize,
}

fn span<T: Copy>(values: &[T]) -> Span {
    let bytes = bytes_of(values);
    Span { at: bytes.as_ptr() as usize, length: bytes.len() }
}

#[derive(Serialize)]
struct Glsl {
    text: String,
    /// Each uniform block's name and each texture's, with the binding it was declared at, and whether a texture is held at
    /// its edge.
    blocks: Vec<(String, u32)>,
    textures: Vec<(String, u32, bool)>,
}

fn glsl(shader: &Shader, stage: naga::ShaderStage, entry: &str, constants: &naga::back::PipelineConstants) -> Result<Glsl, String> {
    use naga::back::glsl;
    let (module, info) = shader.set(stage, entry, constants)?;
    let options = glsl::Options { version: glsl::Version::Embedded { version: 300, is_webgl: true }, writer_flags: glsl::WriterFlags::ADJUST_COORDINATE_SPACE, ..Default::default() };
    let pipeline = glsl::PipelineOptions { shader_stage: stage, entry_point: entry.to_owned(), multiview: None };
    let mut text = String::new();
    let reflected = glsl::Writer::new(&mut text, &module, &info, &options, &pipeline, Default::default()).and_then(|mut writer| writer.write()).map_err(|error| format!("{entry}: {error:?}"))?;
    let binding = |global: naga::Handle<naga::GlobalVariable>| module.global_variables[global].binding.map_or(0, |binding| binding.binding);
    let mut blocks: Vec<(String, u32)> = reflected.uniforms.iter().map(|(&global, name)| (name.clone(), binding(global))).collect();
    let mut textures: Vec<(String, u32, bool)> = reflected.texture_mapping.iter().map(|(name, texture)| (name.clone(), binding(texture.texture), texture.sampler.is_some_and(|sampler| binding(sampler) == EDGE_SAMPLER))).collect();
    blocks.sort();
    textures.sort();
    Ok(Glsl { text, blocks, textures })
}

/// The textures WebGL lets every browser's fragment shader read.
const UNITS: usize = 16;

/// `features` and `maps` as a shader that shades by them can read: past `UNITS` textures it would not link, leaving the
/// page no figure at all, so the smaller parts of its material go until they fit.
fn within_units(mut features: Features, mut maps: [bool; MAPS], base_textured: bool, shade_textured: bool) -> (Features, [bool; MAPS]) {
    const PARTS: [(fn(&mut Features), &[Map]); 4] = [
        (|features| features.parallax = false, &[Map::Parallax]),
        (|features| features.glitter = false, &[Map::GlitterColor, Map::GlitterGrain]),
        (|features| features.matcap_normals = 0, &[Map::MatcapNormal0, Map::MatcapNormal1, Map::MatcapNormal2, Map::MatcapNormal3]),
        // Last, for a cutout's depth pass keeps its distortion.
        (|features| (features.distortion, features.distorted_normal) = (false, false), &[Map::Flow]),
    ];
    for (drop, read) in PARTS {
        // Beside its maps: the matcaps, the cubes, and the palette a scrolling emission is placed by.
        let own = [base_textured, shade_textured, features.matcaps != 0, features.brdf || features.cube_map || features.coat, features.scroll];
        if maps.iter().chain(&own).filter(|read| **read).count() <= UNITS {
            break;
        }
        drop(&mut features);
        read.iter().for_each(|&map| maps[map as usize] = false);
        maps[Map::PartMasks as usize] &= features.parallax || features.glitter || features.distortion || features.distorted_normal;
    }
    (features, maps)
}

fn avatar_shader() -> Shader {
    Lights::PAGE.shader(&(format!("const PALETTE_JOINTS = {PALETTE_JOINTS}u;\n") + include_str!("../shaders/avatar.webgl.wgsl")))
}

/// WebGL's number for a blend factor.
fn factor(factor: BlendFactor) -> u32 {
    use BlendFactor::*;
    match factor {
        Zero => 0,
        One => 1,
        SrcColor => 0x300,
        OneMinusSrcColor => 0x301,
        SrcAlpha => 0x302,
        OneMinusSrcAlpha => 0x303,
        DstAlpha => 0x304,
        OneMinusDstAlpha => 0x305,
        DstColor => 0x306,
        OneMinusDstColor => 0x307,
        SrcAlphaSaturate => 0x308,
    }
}

/// A pipeline: its shaders' places among the `shaders`, and what WebGL is set to while it draws.
#[derive(Serialize)]
struct Pipeline {
    vertex: usize,
    fragment: usize,
    /// WebGL's number for the faces it culls, zero for none.
    cull: u32,
    equal: bool,
    depth: bool,
    color: bool,
    blend: Option<[u32; 4]>,
}

#[derive(Serialize)]
struct PictureAt {
    width: u32,
    height: u32,
    layers: u32,
    array: bool,
    srgb: bool,
    half: bool,
    texels: Span,
}

/// What a figure's picture is made from, once.
#[derive(Serialize)]
struct Made {
    shaders: Vec<Glsl>,
    pipelines: Vec<Pipeline>,
    pictures: Vec<PictureAt>,
    /// Each material's textures: a binding and a place among the pictures.
    textures: Vec<Vec<(u32, usize)>>,
    /// The bytes from one material's uniforms to the next's, where its look begins in them and each part's length.
    stride: usize,
    look: usize,
    sizes: [usize; 2],
    vertices: Span,
    vertex_stride: usize,
    indices: Span,
    materials: Span,
    /// Each draw's own uniforms, `ALIGNED` bytes apart.
    draws: Span,
    palette_width: usize,
    anisotropy: f32,
    samples: u32,
    particles: Option<MadeParticles>,
}

#[derive(Serialize)]
struct MadeParticles {
    vertices: Span,
    indices: Span,
    instances: Span,
    curves: Span,
    curve_width: usize,
    system: usize,
    push: usize,
}

const _: () = assert!(std::mem::size_of::<Instance>() == 80, "src/picture.js strides an instance by five vec4s");
const _: () = assert!(std::mem::offset_of!(Vertex, joints) == 32 && std::mem::offset_of!(Vertex, weights) == 40 && std::mem::offset_of!(Vertex, frame) == 56, "src/picture.js reads a vertex at these offsets");

#[derive(Clone, Copy)]
#[repr(C)]
struct Draw {
    pipeline: u32,
    material: u32,
    first: u32,
    count: u32,
    /// Its place among `Made::draws`.
    at: u32,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct ParticleDraw {
    pipeline: u32,
    picture: u32,
    first: u32,
    count: u32,
    /// The first instance's byte and how many there are.
    instances: u32,
    max: u32,
}

/// What a frame draws, as `Screen::frame` leaves it for JavaScript: byte offsets and lengths, in `src/picture.js`'s order.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Shown {
    frame: Span,
    palette: Span,
    draws: Span,
    /// The materials that changed, and every one's uniforms.
    moved: Span,
    materials: Span,
    /// The first byte of the vertices that changed, and those.
    vertices_from: usize,
    vertices: Span,
    particle_uniforms: Span,
    particle_draws: Span,
    instances_from: usize,
    instances: Span,
}

struct ScreenParticles {
    draws: Vec<SystemDraw>,
    instances: Vec<Instance>,
    data: Vec<Option<SystemData>>,
    /// The pipelines of its blends, by blend.
    pipelines: HashMap<crate::vrm::particles::Blend, usize>,
    pictures: usize,
    uniforms: Vec<u8>,
    drawn: Vec<ParticleDraw>,
}

pub struct Screen {
    pub scene: Scene,
    frame: Frame,
    palette: Vec<Mat4>,
    materials: Vec<u8>,
    draws: Vec<Draw>,
    moved: Vec<u32>,
    particles: Option<ScreenParticles>,
    shown: Option<Shown>,
}

const LOOK_AT: usize = std::mem::size_of::<MaterialData>().next_multiple_of(ALIGNED);
const STRIDE: usize = LOOK_AT + std::mem::size_of::<Look>().next_multiple_of(ALIGNED);

/// `value` at `at` in `bytes`.
fn put<T: Copy>(bytes: &mut [u8], at: usize, value: &T) {
    let value = bytes_of(std::slice::from_ref(value));
    bytes[at..at + value.len()].copy_from_slice(value);
}

const PUSH_AT: usize = std::mem::size_of::<SystemData>().next_multiple_of(ALIGNED);
const SYSTEM_STRIDE: usize = PUSH_AT + std::mem::size_of::<ParticlePush>().next_multiple_of(ALIGNED);

impl Screen {
    /// A screen for `mover`'s figure, and what JavaScript makes its picture from, which `made` reads before the figure's
    /// images are let go.
    pub fn new(mover: &Mover, made: impl FnOnce(String)) -> Result<Screen, String> {
        let (model, skinned) = (&mover.model, &mover.skinned);
        let scene = Scene::new(model, skinned);
        let mut shaders: Vec<Glsl> = vec![Glsl { text: "#version 300 es\nvoid main() {}\n".to_owned(), blocks: Vec::new(), textures: Vec::new() }];
        let mut places = HashMap::new();
        let mut pipelines = Vec::new();
        let avatar = avatar_shader();
        for (key, maps) in scene.keys.iter().zip(scene.maps(model)) {
            let (vertex, mut shading, mut maps) = (key.vertex(), key.shading, maps);
            if key.colors() {
                (shading.features, maps) = within_units(shading.features, maps, shading.base_textured, shading.shade_textured);
            }
            let mut place = |stage, entry, shading: Shading| -> Result<usize, String> {
                Ok(match places.entry((entry, shading, maps)) {
                    std::collections::hash_map::Entry::Occupied(place) => *place.get(),
                    std::collections::hash_map::Entry::Vacant(place) => {
                        shaders.push(glsl(&avatar, stage, entry, &shading.constants().into_iter().chain(Map::constants(&maps)).collect())?);
                        *place.insert(shaders.len() - 1)
                    }
                })
            };
            let vertex = place(naga::ShaderStage::Vertex, "vertex", vertex)?;
            let fragment = key.fragment().map_or(Ok(0), |entry| place(naga::ShaderStage::Fragment, entry, shading))?;
            let (equal, depth) = key.depth();
            let cull = match key.cull {
                Cull::None => 0,
                Cull::Front => 0x404,
                Cull::Back => 0x405,
            };
            pipelines.push(Pipeline { vertex, fragment, cull, equal, depth, color: key.colors(), blend: key.blends().map(|blends| blends.map(factor)) });
        }
        let mut materials = vec![0; STRIDE * scene.data.len()];
        for (at, (material, look)) in scene.data.iter().enumerate() {
            put(&mut materials, STRIDE * at, material);
            put(&mut materials, STRIDE * at + LOOK_AT, look);
        }
        let mut draws = vec![0; ALIGNED * scene.pushes().len()];
        for (at, push) in scene.pushes().enumerate() {
            put(&mut draws, ALIGNED * at, &push);
        }
        let mut pictures = pictures(model)?;
        let bound = model.materials.iter().map(|material| textures(model, material)).collect();
        let definition = &model.particles;
        let meshes = (!definition.systems.is_empty()).then(|| {
            let mut meshes = ParticleMeshes::new(definition);
            meshes.curves.resize(meshes.curves.len().next_multiple_of(CURVE_TEXELS), [0.0; 4]);
            meshes
        });
        let mut particles = None;
        if meshes.is_some() {
            let shader = particle_shader(&(format!("const CURVE_TEXELS = {CURVE_TEXELS}u;\n") + include_str!("../shaders/particles.webgl.wgsl")));
            for (stage, entry) in [(naga::ShaderStage::Vertex, "vertex"), (naga::ShaderStage::Fragment, "fragment")] {
                shaders.push(glsl(&shader, stage, entry, &Default::default())?);
            }
            let (vertex, fragment) = (shaders.len() - 2, shaders.len() - 1);
            let mut made = HashMap::new();
            for blend in definition.systems.iter().flat_map(|system| system.renderer.materials.iter().map(|material| material.blend)) {
                made.entry(blend).or_insert_with(|| {
                    pipelines.push(Pipeline { vertex, fragment, cull: 0, equal: false, depth: blend.solid(), color: true, blend: particle_blends(blend).map(|blends| blends.map(factor)) });
                    pipelines.len() - 1
                });
            }
            let first = pictures.len();
            pictures.push(Picture::white());
            pictures.extend(definition.images.iter().map(|image| Picture::of(image, Texels::Srgb)));
            particles = Some(ScreenParticles { draws: Vec::new(), instances: Vec::new(), data: vec![None; definition.systems.len()], pipelines: made, pictures: first, uniforms: Vec::new(), drawn: Vec::new() });
        }
        made(serde_json::to_string(&Made {
            shaders,
            pipelines,
            pictures: pictures.iter().map(|picture| PictureAt { width: picture.width, height: picture.height, layers: picture.layers, array: picture.array, srgb: picture.kind == Texels::Srgb, half: picture.kind == Texels::Half, texels: span(&picture.texels) }).collect(),
            textures: bound,
            stride: STRIDE,
            look: LOOK_AT,
            sizes: [std::mem::size_of::<MaterialData>(), std::mem::size_of::<Look>()],
            vertices: span(&skinned.vertices),
            vertex_stride: std::mem::size_of::<Vertex>(),
            indices: span(&skinned.indices),
            materials: span(&materials),
            draws: span(&draws),
            palette_width: 4 * PALETTE_JOINTS,
            anisotropy: ANISOTROPY,
            samples: SAMPLES,
            particles: meshes.as_ref().map(|meshes| MadeParticles {
                vertices: span(&meshes.vertices),
                indices: span(&meshes.indices),
                instances: span(&meshes.instances),
                curves: span(&meshes.curves),
                curve_width: CURVE_TEXELS,
                system: std::mem::size_of::<SystemData>(),
                push: PUSH_AT,
            }),
        }).map_err(|error| error.to_string())?);
        if let (Some(particles), Some(meshes)) = (&mut particles, meshes) {
            (particles.draws, particles.instances) = (meshes.draws, meshes.instances);
        }
        Ok(Screen { scene, frame: Frame::default(), palette: Vec::new(), materials, draws: Vec::new(), moved: Vec::new(), particles, shown: None })
    }

    /// Leaves what draws `mover`'s figure as its last step posed it, `worlds` its nodes' transforms and `body` where it
    /// stands, seen by `view`, a view and projection as the overlay's are: clip space's Y runs down and its depth from 0 to 1.
    pub fn frame(&mut self, mover: &mut Mover, worlds: &[Mat4], body: Mat4, view: Mat4) -> *const Shown {
        self.moved = self.scene.rematerial(&mut mover.core.targets.shown).into_iter().map(|at| at as u32).collect();
        for &at in &self.moved {
            let (material, look) = &self.scene.data[at as usize];
            put(&mut self.materials, STRIDE * at as usize, material);
            put(&mut self.materials, STRIDE * at as usize + LOOK_AT, look);
        }
        self.scene.place(&mover.skinned, worlds, body);
        self.frame = self.scene.frame([Some(view), None], Mat4::IDENTITY, 1.0);
        self.palette.clone_from(&self.scene.palette);
        self.palette.resize(self.scene.palette.len().max(1).next_multiple_of(PALETTE_JOINTS), Mat4::IDENTITY);
        self.draws = self.scene.draws(camera(view)).into_iter().map(|(draw, pipeline)| Draw { pipeline: pipeline as u32, material: draw.material as u32, first: draw.first, count: draw.count, at: draw.at as u32 }).collect();
        let changed = match (mover.changed.iter().min(), mover.changed.iter().max()) {
            (Some(&first), Some(&last)) => first as usize..last as usize + 1,
            _ => 0..0,
        };
        let mut born = usize::MAX..0;
        if let Some(own) = &mut self.particles {
            let ScreenParticles { draws, instances, data, .. } = own;
            mover.particles.written(|system, slot, instance| {
                let at = draws[system].instances + slot;
                instances[at] = *instance;
                born = born.start.min(at)..born.end.max(at + 1);
            });
            let shown = particle_systems(&mover.particles, |at, system| data[at] = Some(system));
            own.uniforms = vec![0; SYSTEM_STRIDE * shown.len()];
            own.drawn.clear();
            for (at, system) in shown.iter().enumerate() {
                put(&mut own.uniforms, SYSTEM_STRIDE * at, &own.data[system.system].expect("a shown system's data was written"));
                put(&mut own.uniforms, SYSTEM_STRIDE * at + PUSH_AT, &system.push(view * body * mover.particles.to_model()));
                let draw = &own.draws[system.system];
                own.drawn.push(ParticleDraw {
                    pipeline: own.pipelines[&system.blend] as u32,
                    picture: (own.pictures + system.image.map_or(0, |image| image + 1)) as u32,
                    first: draw.first,
                    count: draw.count,
                    instances: (draw.instances * std::mem::size_of::<Instance>()) as u32,
                    max: draw.max as u32,
                });
            }
        }
        let none = Span { at: 0, length: 0 };
        let born = if born.is_empty() { 0..0 } else { born };
        let own = self.particles.as_ref();
        self.shown.insert(Shown {
            frame: span(std::slice::from_ref(&self.frame)),
            palette: span(&self.palette),
            draws: span(&self.draws),
            moved: span(&self.moved),
            materials: span(&self.materials),
            vertices_from: changed.start * std::mem::size_of::<Vertex>(),
            vertices: span(&mover.skinned.vertices[changed]),
            particle_uniforms: own.map_or(none, |own| span(&own.uniforms)),
            particle_draws: own.map_or(none, |own| span(&own.drawn)),
            instances_from: born.start * std::mem::size_of::<Instance>(),
            instances: own.map_or(none, |own| span(&own.instances[born])),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drawing::Shading;

    #[test]
    fn every_figure_entry_translates_with_every_feature_and_with_none() {
        let shader = avatar_shader();
        for shading in Shading::every() {
            for (stage, entry) in [(naga::ShaderStage::Vertex, "vertex"), (naga::ShaderStage::Fragment, "depth"), (naga::ShaderStage::Fragment, "fragment"), (naga::ShaderStage::Fragment, "cutout")] {
                glsl(&shader, stage, entry, &shading.constants()).unwrap();
            }
        }
    }

    #[test]
    fn a_material_of_more_textures_than_a_browser_gives_drops_its_smaller_parts() {
        let every = Features { matcaps: 0b1111, matcap_normals: 0b1111, glitter: true, distortion: true, parallax: true, brdf: true, scroll: true, ..Features::default() };
        let naming = |maps: &[Map]| std::array::from_fn(|at| maps.iter().any(|&map| map as usize == at));
        let parts = [Map::Parallax, Map::GlitterColor, Map::GlitterGrain, Map::Flow, Map::PartMasks];
        let plain = [Map::Normal, Map::Adjust, Map::Decal0, Map::DecalMasks, Map::Emission0, Map::EmissionMasks, Map::MatcapMasks];
        let few = naming(&[&parts[..], &plain].concat());
        assert_eq!(within_units(every, few, true, false), (every, few), "sixteen fit: twelve maps, the base, the matcaps, the cubes and the palette");
        let (features, maps) = within_units(every, naming(&[&parts[..], &plain, &[Map::Rim0]].concat()), true, true);
        assert_eq!((features, maps), (Features { parallax: false, glitter: false, ..every }, naming(&[&parts[3..], &plain, &[Map::Rim0]].concat())), "eighteen drop the parallax, then the glitter");
        let still = Features { distortion: false, ..every };
        let normals = [Map::MatcapNormal0, Map::MatcapNormal1];
        let (features, maps) = within_units(still, naming(&[&parts[..3], &plain, &normals, &[Map::PartMasks]].concat()), true, true);
        assert_eq!((features, maps), (Features { parallax: false, glitter: false, ..still }, naming(&[&plain[..], &normals].concat())), "the masks they shared go with the last that read them");
        let (features, maps) = within_units(every, naming(&[&parts[..], &plain, &normals, &[Map::Rim0]].concat()), true, true);
        assert_eq!((features, maps), (Features { parallax: false, glitter: false, matcap_normals: 0, ..every }, naming(&[&parts[3..], &plain, &[Map::Rim0]].concat())), "the matcaps' normals go before the distortion");
        let (features, _) = within_units(every, [true; MAPS], true, true);
        assert_eq!(features, Features { parallax: false, glitter: false, distortion: false, matcap_normals: 0, ..every });
    }
}
