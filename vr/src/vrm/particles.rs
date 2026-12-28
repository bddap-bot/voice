//! An exporter file's particle systems as they are drawn: the core's evaluator moves their particles, and here are their
//! meshes, their materials and what each frame draws of them.

use std::ops::Range;

use avatar_core::evaluate::Evaluator;
use avatar_core::model::{Binding, Material as Record, MaterialProperty, Serialized, ShaderFamily};
use avatar_core::particles::{Look, RenderMode};
use avatar_core::Avatar;
use glam::{Vec2, Vec3, Vec4};

use super::look::PLAIN_ST;
use super::material_records::{set, st};
use super::{srgb_to_linear, Image};

/// The most particles an avatar draws, and the most indices they draw together: files come from other players.
pub const MAX_PARTICLES: usize = 10_000;
const MAX_INDICES: usize = 375_000;
const QUAD_INDICES: usize = 6;
/// The brightest a linear colour channel is: past it the products the GPU forms would leave f32's range.
const MAX_LINEAR: f32 = 1e4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Blend {
    Opaque,
    Cutout,
    Alpha,
    Add,
    Premultiplied,
    Multiply,
}

impl Blend {
    pub fn solid(self) -> bool {
        matches!(self, Blend::Opaque | Blend::Cutout)
    }
}

/// A particle material, its colours linear.
#[derive(Clone, Debug, PartialEq)]
pub struct Material {
    pub color: Vec4,
    pub emission: Vec3,
    pub blend: Blend,
    pub cutoff: f32,
    /// Its place in `Definition::images`.
    pub image: Option<usize>,
    /// Unity's `[scale x, scale y, offset x, offset y]`.
    pub uv: [f32; 4],
    /// Drawn without the particle's own colour, as a shader that reads no vertex colour draws it.
    pub untinted: bool,
}

/// A material a system may draw with, and its record as clips now leave it.
#[derive(Clone, Debug)]
pub struct Choice {
    index: u32,
    record: Record,
    pub material: Material,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Mesh {
    pub positions: Vec<Vec3>,
    pub uvs: Vec<Vec2>,
    pub indices: Vec<u32>,
}

#[derive(Clone, Debug)]
pub struct System {
    pub node: usize,
    pub look: Look,
    /// Its place in `Definition::meshes`.
    pub mesh: Option<usize>,
    /// Its renderer's own, then each a clip puts in its place.
    pub choices: Vec<Choice>,
}

impl System {
    fn draws(&self) -> bool {
        !self.choices.is_empty() && self.look.mode != RenderMode::None && (self.look.mode == RenderMode::Mesh) == self.mesh.is_some()
    }
}

/// An avatar's particle systems, in the core's order.
#[derive(Clone, Debug, Default)]
pub struct Definition {
    pub systems: Vec<System>,
    pub meshes: Vec<Mesh>,
    /// The images the materials name, each once.
    pub images: Vec<Image>,
}

impl Definition {
    /// Reads `avatar`'s, `mesh` reading a glTF mesh, `texture_image` a glTF texture's image and `image` its texels.
    pub fn read(avatar: &Avatar, mesh: impl Fn(usize) -> Option<Mesh>, texture_image: impl Fn(u32) -> Option<usize>, image: impl Fn(usize) -> Result<Image, String>) -> Result<Definition, String> {
        let model = &avatar.model;
        let core = avatar_core::particles::Particles::new(avatar, &[], &[]);
        let (mut definition, mut meshes, mut images) = (Definition::default(), Vec::new(), Vec::new());
        for (at, record) in model.particle_systems.iter().enumerate() {
            let look = core.look(at);
            let mesh = look.mesh.filter(|_| look.mode == RenderMode::Mesh).and_then(|index| {
                if let Some(read) = meshes.iter().position(|&read| read == index) {
                    return Some(read);
                }
                definition.meshes.push(mesh(index as usize)?);
                meshes.push(index);
                Some(meshes.len() - 1)
            });
            let swapped = model.clips.iter().flat_map(|clip| &clip.slot_curves).filter(|slot| slot.slot == 0 && slot.renderer == record.node).flat_map(|slot| &slot.keys).map(|key| key.material.0);
            let own = model.renderers.iter().find(|renderer| renderer.node == record.node).and_then(|renderer| renderer.materials.first()).map(|material| material.0);
            let mut choices: Vec<Choice> = Vec::new();
            for index in own.into_iter().chain(swapped) {
                let Some(record) = model.materials.get(index as usize).filter(|_| choices.iter().all(|choice| choice.index != index)) else { continue };
                let image = match record.declared.get("_MainTex") {
                    Some(MaterialProperty::Texture(map)) => map.texture.and_then(|texture| texture_image(texture.0)),
                    _ => None,
                };
                let image = image.map(|image| images.iter().position(|&named| named == image).unwrap_or_else(|| {
                    images.push(image);
                    images.len() - 1
                }));
                choices.push(Choice { index, record: record.clone(), material: material(record, image) });
            }
            definition.systems.push(System { node: record.node.0 as usize, look, mesh, choices });
        }
        definition.images = images.into_iter().map(image).collect::<Result<_, _>>()?;
        Ok(definition)
    }
}

/// Holds `avatar`'s systems to `MAX_PARTICLES` together, each giving up the same share and no clip raising it; a system
/// that may emit keeps one.
pub fn limit(avatar: &mut Avatar) {
    const MOST: &str = "maxNumParticles";
    for clip in &mut avatar.model.clips {
        clip.curves.retain(|curve| !matches!(&curve.binding, Binding::ParticleSystem { property, .. } if property.ends_with(MOST)));
    }
    let mut mains: Vec<_> = avatar.model.particle_systems.iter_mut().map(|system| {
        let main = system.system.entry("InitialModule".to_owned()).or_insert(Serialized::Null {});
        if !matches!(main, Serialized::Struct(_)) {
            *main = Serialized::Struct(Default::default());
        }
        let Serialized::Struct(main) = main else { unreachable!() };
        let most = match main.get(MOST) {
            Some(&Serialized::Int(most)) => most as f64,
            Some(&Serialized::Float(most)) => most as f64,
            // Unity's own.
            _ => 1000.0,
        };
        (most.max(0.0).min(u32::MAX as f64), main)
    }).collect();
    let share = MAX_PARTICLES as f64 / mains.iter().map(|(most, _)| most).sum::<f64>();
    for (most, main) in mains.iter_mut().filter(|_| share < 1.0) {
        main.insert(MOST.to_owned(), Serialized::Int((*most * share).ceil() as i64));
    }
}

fn linear(c: [f32; 4]) -> Vec4 {
    Vec4::new(linear_channel(c[0]), linear_channel(c[1]), linear_channel(c[2]), c[3])
}

fn linear_channel(srgb: f32) -> f32 {
    srgb_to_linear(srgb).min(MAX_LINEAR)
}

/// A particle material's texture, tint, emission and blend, blending by its _SrcBlend and _DstBlend
/// (UnityEngine.Rendering.BlendMode numbers): Unity's built-in particle materials resolve no blend state of their own.
fn material(record: &Record, image: Option<usize>) -> Material {
    let float = |name: &str| match record.declared.get(name)? {
        MaterialProperty::Float(value) => Some(*value),
        MaterialProperty::Int(value) => Some(*value as f32),
        _ => None,
    };
    let colour = |name: &str| match record.declared.get(name)? {
        MaterialProperty::Color(value) | MaterialProperty::Vector(value) => Some(linear(*value)),
        _ => None,
    };
    let keyword = |name: &str| record.keywords.iter().any(|keyword| keyword == name);
    let tint = ["_Color", "_TintColor", "_BaseColor"].into_iter().find(|name| colour(name).is_some());
    let cutout = (2450..2500).contains(&record.render_queue) || keyword("_ALPHATEST_ON");
    let blend = match (float("_SrcBlend").map(|v| v as i64), float("_DstBlend").map(|v| v as i64)) {
        (Some(5), Some(10)) => Blend::Alpha,
        (Some(1), Some(10)) => Blend::Premultiplied,
        (Some(5 | 1 | 4), Some(1)) => Blend::Add,
        (Some(2), Some(0)) | (Some(0), Some(3)) => Blend::Multiply,
        (Some(1), Some(0)) if cutout => Blend::Cutout,
        (Some(1), Some(0)) => Blend::Opaque,
        _ if record.blend.is_some() => Blend::Alpha,
        _ if cutout => Blend::Cutout,
        _ if record.render_queue >= 2500 => Blend::Alpha,
        _ => Blend::Opaque,
    };
    let glow = colour("_EmissionColor").filter(|_| float("_EmissionEnabled") == Some(1.0) || keyword("_EMISSION"));
    let uv = match record.declared.get("_MainTex") {
        Some(MaterialProperty::Texture(map)) => st(map),
        _ => PLAIN_ST,
    };
    let color = match tint {
        // A legacy particle shader doubles its.
        Some("_TintColor") => colour("_TintColor").map(|c| (c.truncate() * 2.0).min(Vec3::splat(MAX_LINEAR)).extend((c.w * 2.0).min(1.0))),
        name => name.and_then(colour),
    };
    Material {
        color: color.unwrap_or(Vec4::ONE),
        emission: glow.unwrap_or(Vec4::ZERO).truncate(),
        blend,
        cutoff: float("_Cutoff").unwrap_or(0.5).clamp(0.0, 1.0),
        image,
        uv,
        untinted: matches!(record.shader, ShaderFamily::Poiyomi | ShaderFamily::Liltoon | ShaderFamily::Mtoon | ShaderFamily::Standard),
    }
}

/// One particle as `particles.wgsl` reads it, in the avatar's model space.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Instance {
    pub position: [f32; 3],
    pub roll: f32,
    pub size: [f32; 4],
    pub rotation: [f32; 4],
    pub color: [f32; 4],
    pub velocity: [f32; 4],
}

/// A system the frame draws.
#[derive(Clone, Debug, PartialEq)]
pub struct Shown {
    pub system: usize,
    /// Its place among the system's choices.
    pub choice: usize,
    /// Its particles, among the frame's.
    pub instances: Range<u32>,
}

/// A property of a system's renderer that clips move.
struct Bound {
    /// Its place among the evaluator's.
    value: usize,
    system: usize,
    /// Its value as the choices hold it, as bits.
    held: Option<u32>,
}

/// An avatar's systems as the core's evaluator leaves them each frame.
pub struct Particles {
    systems: Vec<System>,
    renderers: Vec<Option<usize>>,
    /// The indices a particle of each draws.
    indices: Vec<usize>,
    bounds: Vec<Bound>,
    pub instances: Vec<Instance>,
    /// The solid ones first.
    pub shown: Vec<Shown>,
}

impl Particles {
    pub fn new(definition: &Definition, evaluator: &Evaluator) -> Particles {
        let systems = definition.systems.clone();
        let renderers = systems.iter().map(|system| evaluator.renderer_nodes().iter().position(|&node| node as usize == system.node)).collect();
        let indices = systems.iter().map(|system| system.mesh.map_or(QUAD_INDICES, |mesh| definition.meshes[mesh].indices.len())).collect();
        let bounds = evaluator.output().materials.iter().enumerate().filter_map(|(value, (node, ..))| {
            let system = systems.iter().position(|system| system.node == *node as usize)?;
            Some(Bound { value, system, held: None })
        }).collect();
        Particles { systems, renderers, indices, bounds, instances: Vec::new(), shown: Vec::new() }
    }

    pub fn systems(&self) -> &[System] {
        &self.systems
    }

    pub fn material(&self, shown: &Shown) -> &Material {
        &self.systems[shown.system].choices[shown.choice].material
    }

    /// Takes the particles as `evaluator`'s last frame leaves them.
    pub fn take(&mut self, evaluator: &Evaluator) {
        let output = evaluator.output();
        for bound in &mut self.bounds {
            let (_, property, value) = &output.materials[bound.value];
            if bound.held.replace(value.to_bits()) != Some(value.to_bits()) {
                for choice in &mut self.systems[bound.system].choices {
                    if set(&mut choice.record, property, *value) {
                        // The renderers build the pipelines of the blends a file starts with.
                        choice.material = Material { blend: choice.material.blend, ..material(&choice.record, choice.material.image) };
                    }
                }
            }
        }
        let systems = &self.systems;
        let mut live: Vec<_> = (0..systems.len())
            .filter(|&at| systems[at].draws() && self.renderers[at].is_some_and(|renderer| evaluator.shown(renderer)))
            .map(|at| (at, evaluator.particles().drawn(at)))
            .collect();
        // Past what the GPU is given each system draws the same share of its particles.
        let total = |of: &dyn Fn(usize) -> usize| live.iter().map(|(at, drawn)| drawn.len() as f64 * of(*at) as f64).sum::<f64>();
        let share = (MAX_PARTICLES as f64 / total(&|_| 1)).min(MAX_INDICES as f64 / total(&|at| self.indices[at]));
        let mut left = MAX_INDICES;
        self.instances.clear();
        self.shown.clear();
        for (at, drawn) in &mut live {
            if share < 1.0 {
                let room = (MAX_PARTICLES - self.instances.len()).min(left / self.indices[*at].max(1));
                drawn.truncate(((drawn.len() as f64 * share) as usize).max(1).min(room));
                left -= drawn.len() * self.indices[*at];
            }
            if drawn.is_empty() {
                continue;
            }
            let first = self.instances.len() as u32;
            self.instances.extend(drawn.iter().map(|particle| Instance {
                position: particle.position.to_array(),
                roll: particle.roll,
                size: particle.size.extend(0.0).to_array(),
                rotation: particle.rotation.to_array(),
                color: particle.color.to_array().map(|channel| channel.min(MAX_LINEAR)),
                velocity: particle.velocity.extend(0.0).to_array(),
            }));
            let system = &systems[*at];
            let choice = output.slots.iter().find(|&&(node, slot, _)| (node as usize, slot) == (system.node, 0)).and_then(|&(_, _, filled)| system.choices.iter().position(|choice| choice.index == filled)).unwrap_or(0);
            self.shown.push(Shown { system: *at, choice, instances: first..self.instances.len() as u32 });
        }
        self.shown.sort_by_key(|shown| !systems[shown.system].choices[shown.choice].material.blend.solid());
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::vrm::tests::{exporter_edited, exporter_fixture};
    use crate::vrm::{core_avatar, Model};
    use avatar_core::evaluate::Input;
    use avatar_core::physbones::Transform;
    use serde_json::json;

    /// Systems drawn as given, each of one material and one particle.
    pub fn still(systems: Vec<(Look, Option<usize>, Material, Instance)>, meshes: Vec<Mesh>) -> (Definition, Particles) {
        let mut particles = Particles { systems: Vec::new(), renderers: Vec::new(), indices: Vec::new(), bounds: Vec::new(), instances: Vec::new(), shown: Vec::new() };
        for (at, (look, mesh, material, instance)) in systems.into_iter().enumerate() {
            let record = core_avatar(&exporter_fixture()).unwrap().model.materials.remove(0);
            particles.systems.push(System { node: 0, look, mesh, choices: vec![Choice { index: 0, record, material }] });
            particles.instances.push(instance);
            particles.shown.push(Shown { system: at, choice: 0, instances: at as u32..at as u32 + 1 });
        }
        (Definition { systems: particles.systems.clone(), meshes, images: Vec::new() }, particles)
    }

    pub fn plain(blend: Blend, color: [f32; 4]) -> Material {
        Material { color: color.into(), emission: Vec3::ZERO, blend, cutoff: 0.5, image: None, uv: [1.0, 1.0, 0.0, 0.0], untinted: false }
    }

    fn run(bytes: &[u8]) -> (Definition, Evaluator, Particles) {
        let definition = Model::parse(bytes).unwrap().particles;
        let evaluator = Evaluator::new(&core_avatar(bytes).unwrap()).unwrap();
        let particles = Particles::new(&definition, &evaluator);
        (definition, evaluator, particles)
    }

    fn step(evaluator: &mut Evaluator, particles: &mut Particles, frames: usize) {
        for _ in 0..frames {
            evaluator.evaluate(&Input { dt: 1.0 / 60.0, root: Transform::IDENTITY, poses: &[], held: &[], senders: &[], hands: &[], sockets: &[] });
        }
        particles.take(evaluator);
    }

    #[test]
    fn a_frame_draws_the_cores_particles_of_each_shown_system() {
        let (definition, mut evaluator, mut particles) = run(&exporter_fixture());
        let system = &definition.systems[0];
        assert!(definition.systems.len() == 1 && system.mesh.is_some() && !system.choices.is_empty(), "the fixture's one system draws its mesh with its material");
        step(&mut evaluator, &mut particles, 30);
        let drawn = evaluator.particles().drawn(0);
        assert!(!drawn.is_empty(), "it emits");
        assert_eq!(particles.shown, [Shown { system: 0, choice: 0, instances: 0..drawn.len() as u32 }]);
        for (instance, particle) in particles.instances.iter().zip(&drawn) {
            assert_eq!((instance.position, instance.rotation, instance.color), (particle.position.to_array(), particle.rotation.to_array(), particle.color.to_array()));
        }
        let node = system.node;
        let (_, mut evaluator, mut particles) = run(&exporter_edited(|avatar| {
            for renderer in avatar["renderers"].as_array_mut().unwrap().iter_mut().filter(|renderer| renderer["node"] == node) {
                renderer["enabled"] = false.into();
            }
        }));
        step(&mut evaluator, &mut particles, 30);
        assert!(!evaluator.particles().drawn(0).is_empty() && particles.shown.is_empty() && particles.instances.is_empty(), "a disabled renderer's particles move unseen");
    }

    #[test]
    fn a_clip_sets_the_tint_and_the_material_a_system_draws_with() {
        let node = Model::parse(&exporter_fixture()).unwrap().particles.systems[0].node;
        let bytes = exporter_edited(|avatar| {
            let own = avatar["renderers"].as_array().unwrap().iter().find(|renderer| renderer["node"] == node).unwrap()["materials"][0].as_u64().unwrap();
            let swapped = (0..avatar["materials"].as_array().unwrap().len() as u64).find(|&at| at != own).unwrap();
            for (at, blue) in [(own, 0.0), (swapped, 1.0)] {
                avatar["materials"][at as usize]["declared"] = json!({"_TintColor": {"color": [1.0, 1.0, blue, 0.5]}, "_SrcBlend": {"float": 5.0}, "_DstBlend": {"float": 10.0}});
                avatar["materials"][at as usize]["live"] = json!(null);
            }
            // The state that plays the clip fades its layer out and turns the system off.
            avatar["layers"]["fx"]["controller"]["layers"][0]["content"]["stateMachine"]["states"][0]["behaviours"] = json!([]);
            let clip = &mut avatar["clips"][0];
            clip["curves"].as_array_mut().unwrap().retain(|curve| curve["binding"]["type"] != "nodeActive");
            let mut blend = clip["curves"].as_array().unwrap().iter().find(|curve| curve["binding"]["property"] == "_TintColor.a").unwrap().clone();
            blend["binding"]["property"] = "_DstBlend".into();
            blend["curve"]["keys"][0]["value"] = json!(1.0);
            clip["curves"].as_array_mut().unwrap().push(blend);
            clip["slotCurves"] = json!([{"renderer": node, "slot": 0, "keys": [{"time": 0.0, "material": swapped}]}]);
        });
        let (definition, mut evaluator, mut particles) = run(&bytes);
        let colours: Vec<Vec4> = definition.systems[0].choices.iter().map(|choice| choice.material.color).collect();
        assert_eq!(colours, [Vec4::new(2.0, 2.0, 0.0, 1.0), Vec4::new(2.0, 2.0, 2.0, 1.0)], "a legacy shader doubles its tint");
        step(&mut evaluator, &mut particles, 30);
        assert_eq!(particles.shown[0].choice, 1, "the clip's material fills the slot");
        assert_eq!(particles.material(&particles.shown[0]).color, Vec4::new(2.0, 2.0, 2.0, 0.5), "and each value a clip gives it");
        assert_eq!(particles.material(&particles.shown[0]).blend, Blend::Alpha, "but the blend, whose pipeline is built with the figure");
    }

    #[test]
    fn systems_past_what_the_gpu_takes_draw_the_same_share() {
        let (_, mut evaluator, mut particles) = run(&exporter_fixture());
        step(&mut evaluator, &mut particles, 60);
        let live = particles.instances.len();
        assert!(live >= 2);
        particles.indices[0] = 2 * MAX_INDICES / live;
        particles.take(&evaluator);
        assert_eq!(particles.instances.len(), live / 2);
        particles.indices[0] = MAX_INDICES;
        particles.take(&evaluator);
        assert_eq!(particles.instances.len(), 1, "one draws where one fits");
    }

    #[test]
    fn systems_past_the_avatars_most_particles_shrink_alike() {
        let mut avatar = core_avatar(&exporter_fixture()).unwrap();
        let most = |avatar: &Avatar| -> Vec<i64> {
            avatar.model.particle_systems.iter().map(|system| match &system.system["InitialModule"] {
                Serialized::Struct(main) => match main["maxNumParticles"] {
                    Serialized::Int(most) => most,
                    _ => unreachable!(),
                },
                _ => unreachable!(),
            }).collect()
        };
        let set = |avatar: &mut Avatar, at: usize, most: Serialized| {
            let Some(Serialized::Struct(main)) = avatar.model.particle_systems[at].system.get_mut("InitialModule") else { unreachable!() };
            main.insert("maxNumParticles".to_owned(), most);
        };
        let own = avatar.model.particle_systems[0].clone();
        avatar.model.particle_systems.push(own);
        set(&mut avatar, 0, Serialized::Int(4000));
        set(&mut avatar, 1, Serialized::Int(6000));
        limit(&mut avatar);
        assert_eq!(most(&avatar), [4000, 6000]);
        set(&mut avatar, 0, Serialized::Int(60_000));
        set(&mut avatar, 1, Serialized::Int(40_000));
        limit(&mut avatar);
        assert_eq!(most(&avatar), [6000, 4000]);
        set(&mut avatar, 0, Serialized::Float(f32::INFINITY));
        set(&mut avatar, 1, Serialized::Int(1));
        let node = avatar.model.particle_systems[0].node;
        let curves = &mut avatar.model.clips[0].curves;
        let mut raising = curves[0].clone();
        raising.binding = Binding::ParticleSystem { node, property: "InitialModule.maxNumParticles".to_owned() };
        curves.push(raising.clone());
        limit(&mut avatar);
        assert_eq!(most(&avatar), [10_000, 1], "a system of one keeps it");
        assert!(avatar.model.clips[0].curves.iter().all(|curve| curve.binding != raising.binding), "and no clip raises one");
    }
}
