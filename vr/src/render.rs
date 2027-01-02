use ash::vk::{self, Handle};
use glam::{Mat4, Vec3};

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex, PoisonError};

use crate::drawing::{bytes_of, camera, particle_blends, particle_shader, particle_push, particle_systems, pictures, textures, Frame, ParticleMeshes, DrawCall, ParticlePush, Picture, Push, PipelineKey, Scene, Shader, Shading, ShownSystem, SystemData, Texels, ANISOTROPY, BASE, CUBES, LOOK_AT, MATCAPS, MATERIAL_STRIDE, OUTLINE_WIDTH, SHADE};
pub use crate::drawing::{Lights, PAGE_HEIGHT};
use crate::vrm::look::{Look, Map, MaterialData};
use crate::vrm::particles::{Blend, Instance, Particles, MAX_PARTICLES};
use crate::vrm::{Cull, Model, Skinned, Vertex};
use crate::vulkan::{vk_error, Buffer, Device, Gpu};

pub const FORMAT: vk::Format = vk::Format::R8G8B8A8_SRGB;
/// What the figure is blended and resolved in: light above 1 stays so until the finished image is clamped, as under Unity's HDR camera.
const LIGHT: vk::Format = vk::Format::R16G16B16A16_SFLOAT;
const DEPTH: vk::Format = vk::Format::D32_SFLOAT_S8_UINT;
const RING: usize = 3;
const NEAR: f32 = 0.01;
const FAR: f32 = 10.0;
/// Samples per pixel, resolved into the overlay's texture: one sample breaks outlines thinner than a texel into dots.
const SAMPLES: vk::SampleCountFlags = vk::SampleCountFlags::from_raw(crate::drawing::SAMPLES);
/// Pixels per radian a render with no headset is sized for: 2160 pixels across a 110° field.
pub const OFF_HEADSET_DENSITY: f32 = 2160.0 / (110.0 * std::f32::consts::PI / 180.0);
/// The closest a window is seen from: the puppet held up on the hand.
pub const NEAREST: f32 = 0.35;

const BINDINGS: &str = include_str!("../shaders/avatar.vulkan.wgsl");
static AVATAR_SHADER: std::sync::LazyLock<Arc<Shader>> = std::sync::LazyLock::new(|| Arc::new(Lights::PAGE.shader(BINDINGS)));
static PARTICLE_SHADER: std::sync::LazyLock<Shader> = std::sync::LazyLock::new(|| particle_shader(include_str!("../shaders/particles.vulkan.wgsl")));

fn spirv(shader: &Shader, stage: naga::ShaderStage, entry: &str, constants: &naga::back::PipelineConstants) -> Result<Vec<u32>, String> {
    let (module, info) = shader.set(stage, entry, constants)?;
    let options = naga::back::spv::Options { flags: naga::back::spv::Options::default().flags - naga::back::spv::WriterFlags::ADJUST_COORDINATE_SPACE, ..Default::default() };
    let pipeline = naga::back::spv::PipelineOptions { shader_stage: stage, entry_point: entry.into() };
    naga::back::spv::write_vec(&module, &info, &options, Some(&pipeline)).map_err(|error| format!("{entry}: {error:?}"))
}

const _: () = assert!(crate::audio::RATE == avatar_core::audio_link::RATE, "AudioLink's bins and time constants assume its rate");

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

struct Fence {
    gpu: Arc<Device>,
    fence: vk::Fence,
}

impl Fence {
    fn wait(&self) -> Result<(), String> {
        unsafe { self.gpu.device.wait_for_fences(&[self.fence], true, u64::MAX) }.map_err(vk_error("vkWaitForFences"))
    }
}

impl Drop for Fence {
    fn drop(&mut self) {
        unsafe { self.gpu.device.destroy_fence(self.fence, None) };
    }
}

struct Target {
    texture: Texture,
    commands: vk::CommandBuffer,
    fence: Arc<Fence>,
    frame: Buffer,
    set: vk::DescriptorSet,
    /// What `commands` were recorded to draw, as `Renderer::recording` lists it; empty when they must be recorded anew.
    recorded: Vec<u64>,
}

/// Good until `RING - 1` more drawings are submitted: the one after reuses its target and fence.
pub struct Drawing {
    fence: Arc<Fence>,
    texture: openvr_sys::VRVulkanTextureData_t,
}

impl Drawing {
    pub fn drawn(self) -> Result<openvr_sys::VRVulkanTextureData_t, String> {
        self.fence.wait()?;
        Ok(self.texture)
    }
}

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

/// Makes appearances for a renderer to draw, on any thread.
pub struct Tailor {
    gpu: Arc<Device>,
    maker: Maker,
    set_layout: SetLayout,
    pipelines: Mutex<HashMap<PipelineKey, vk::Pipeline>>,
    sampler: vk::Sampler,
    edge_sampler: vk::Sampler,
    particle_set_layout: SetLayout,
    particle_layout: vk::PipelineLayout,
    particle_pipelines: Mutex<HashMap<Blend, vk::Pipeline>>,
}

pub struct Renderer {
    gpu: Rc<Gpu>,
    pub eye: [u32; 2],
    /// The size it was made at, which a drawing that needs more grows past and one that fits again returns to.
    made: [u32; 2],
    targets: Vec<Target>,
    depth: Texture,
    samples: Texture,
    resolved: Texture,
    framebuffer: vk::Framebuffer,
    pub tailor: Arc<Tailor>,
    baker: Option<Baker>,
    frame_layout: SetLayout,
    frame_sets: vk::DescriptorPool,
    recording: Vec<u64>,
    recordings: usize,
    pub outline_scale: f32,
    bottom_up: bool,
    next: usize,
    last: Option<(usize, u32)>,
    /// Two timestamps a target, bracketing its drawing; None where the queue keeps no time.
    timestamps: Option<vk::QueryPool>,
    timed: [bool; RING],
    pub density: Density,
    /// How long the GPU took over the last drawing it finished.
    pub drawing: Option<std::time::Duration>,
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
    gpu: Arc<Device>,
    /// Distinct for every appearance made, so that a target's kept commands never pass for another's whose buffers
    /// took the freed handles of the first.
    id: u64,
    descriptors: vk::DescriptorPool,
    textures: Vec<Texture>,
    vertices: Buffer,
    indices: Buffer,
    palette: Buffer,
    materials: Buffer,
    pub scene: Scene,
    /// The scene's pipelines, by their places in its keys, and each material's set.
    pipelines: Vec<vk::Pipeline>,
    sets: Vec<vk::DescriptorSet>,
    rematerialed: Vec<usize>,
    /// By material: its bake, whether that holds its numbers as they are now, and for how long they have stood still.
    bakes: Vec<Option<Bake>>,
    fits: Vec<bool>,
    still: Vec<u32>,
    /// How many bakes have arrived, so no commands recorded with one that has gone are taken for new ones.
    baked: u64,
    arrivals: (std::sync::mpsc::Sender<(usize, Bake)>, std::sync::mpsc::Receiver<(usize, Bake)>),
    /// How often each material's numbers have changed.
    moves: Arc<[AtomicU32]>,
    /// AudioLink's texture, read by texel alone, so a buffer stands in for it, then whether a world sends it.
    audio_link: Buffer,
    /// The fence of the last frame drawn from these buffers, which `update` waits on before it rewrites them.
    drawing: std::cell::Cell<Option<Arc<Fence>>>,
    particles: Option<ParticleBuffers>,
}

struct ParticleBuffers {
    gpu: Arc<Device>,
    pipelines: HashMap<Blend, vk::Pipeline>,
    vertices: Buffer,
    indices: Buffer,
    instances: Buffer,
    systems: Buffer,
    descriptors: vk::DescriptorPool,
    /// A set for untextured materials, then one per image the materials name.
    sets: Vec<vk::DescriptorSet>,
    draws: Vec<(u32, u32)>,
    /// What the next frame draws.
    shown: Vec<ShownSystem>,
    /// The map from the figure's model space into the frame it is skinned into.
    space: Mat4,
}

impl Drop for ParticleBuffers {
    fn drop(&mut self) {
        for buffer in [self.vertices, self.indices, self.instances, self.systems] {
            if buffer.0 != vk::Buffer::null() {
                self.gpu.free_buffer(buffer);
            }
        }
        unsafe { self.gpu.device.destroy_descriptor_pool(self.descriptors, None) };
    }
}

fn upload(gpu: &Device, bytes: &[u8], usage: vk::BufferUsageFlags) -> Result<Buffer, String> {
    let buffer = gpu.host_buffer(bytes.len() as u64, usage)?;
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer.2.0, bytes.len()) };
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

/// Calls of `Renderer::bake` a material's numbers stand still for before it is baked: a second of frames.
const STILL: u32 = 90;

/// What a figure's pipelines are made from, on any thread.
#[derive(Clone)]
struct Maker {
    device: ash::Device,
    render_pass: vk::RenderPass,
    layout: vk::PipelineLayout,
    shader: Arc<Shader>,
    front_face: vk::FrontFace,
}

impl Maker {
    /// The pipeline of `key`, its fragments shaded by `fragments`; `modules` keeps the shaders it is made from.
    fn figure<'a>(&'a self, key: PipelineKey, fragments: &Shader, modules: &mut HashMap<(&'static std::ffi::CStr, Shading), Module<'a>>) -> Result<vk::Pipeline, String> {
        let fragment = key.fragment().map(|entry| (naga::ShaderStage::Fragment, match entry {
            "depth" => c"depth",
            "cutout" => c"cutout",
            _ => c"fragment",
        }, key.shading, fragments));
        let shaders: Vec<_> = std::iter::once((naga::ShaderStage::Vertex, c"vertex", key.vertex(), &*self.shader)).chain(fragment).collect();
        for &(stage, entry, shading, shader) in &shaders {
            if let std::collections::hash_map::Entry::Vacant(unmade) = modules.entry((entry, shading)) {
                unmade.insert(Module::new(&self.device, &spirv(shader, stage, entry.to_str().unwrap(), &shading.constants())?)?);
            }
        }
        let vertex_bindings = [vk::VertexInputBindingDescription::default().binding(0).stride(std::mem::size_of::<Vertex>() as u32).input_rate(vk::VertexInputRate::VERTEX)];
        let vertex_attributes = [
            vk::VertexInputAttributeDescription::default().location(0).format(vk::Format::R32G32B32_SFLOAT).offset(0),
            vk::VertexInputAttributeDescription::default().location(1).format(vk::Format::R32G32B32_SFLOAT).offset(12),
            vk::VertexInputAttributeDescription::default().location(2).format(vk::Format::R32G32_SFLOAT).offset(24),
            vk::VertexInputAttributeDescription::default().location(3).format(vk::Format::R16G16B16A16_UINT).offset(32),
            vk::VertexInputAttributeDescription::default().location(4).format(vk::Format::R32G32B32A32_SFLOAT).offset(40),
            vk::VertexInputAttributeDescription::default().location(5).format(vk::Format::R32_UINT).offset(56),
        ];
        let input = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&vertex_bindings).vertex_attribute_descriptions(&vertex_attributes);
        let cull = match key.cull {
            Cull::None => vk::CullModeFlags::NONE,
            Cull::Back => vk::CullModeFlags::BACK,
            Cull::Front => vk::CullModeFlags::FRONT,
        };
        let raster = vk::PipelineRasterizationStateCreateInfo::default().polygon_mode(vk::PolygonMode::FILL).cull_mode(cull).front_face(self.front_face).line_width(1.0);
        let (equal, write) = key.depth();
        let compare = if equal { vk::CompareOp::EQUAL } else { vk::CompareOp::LESS_OR_EQUAL };
        let depth = vk::PipelineDepthStencilStateCreateInfo::default().depth_test_enable(true).depth_write_enable(write).depth_compare_op(compare);
        let depth = key.stencil.map_or(depth, |stencil| {
            let operation = |replaces: bool| if replaces { vk::StencilOp::REPLACE } else { vk::StencilOp::KEEP };
            let face = vk::StencilOpState { fail_op: vk::StencilOp::KEEP, pass_op: operation(stencil.replaces_drawn), depth_fail_op: operation(stencil.replaces_hidden), compare_op: comparison(stencil.compare), compare_mask: 255, write_mask: 255, reference: stencil.reference as u32 };
            depth.stencil_test_enable(true).front(face).back(face)
        });
        let attachment = [match key.colors() {
            true => blending(key.blends()),
            false => vk::PipelineColorBlendAttachmentState::default(),
        }];
        let color = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachment);
        let stages: Vec<_> = shaders.iter().map(|&(stage, entry, shading, _)| {
            let stage = if stage == naga::ShaderStage::Vertex { vk::ShaderStageFlags::VERTEX } else { vk::ShaderStageFlags::FRAGMENT };
            vk::PipelineShaderStageCreateInfo::default().stage(stage).module(modules[&(entry, shading)].module).name(entry)
        }).collect();
        self.pipeline(self.layout, &stages, &input, &raster, &depth, &color)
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
        let created = unsafe { self.device.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }.map_err(|(_, error)| format!("vkCreateGraphicsPipelines: {error}"))?;
        Ok(created[0])
    }
}

type Numbers = (MaterialData, Look);

/// A material's pipelines with its numbers as constants.
struct Bake {
    device: ash::Device,
    data: Numbers,
    /// Each by the place in the scene's keys of the one it stands in for.
    pipelines: Vec<(usize, vk::Pipeline)>,
}

impl Drop for Bake {
    fn drop(&mut self) {
        for &(_, pipeline) in &self.pipelines {
            unsafe { self.device.destroy_pipeline(pipeline, None) };
        }
    }
}

/// A material to bake, and where its bake goes.
struct Order {
    material: usize,
    data: Numbers,
    keys: Vec<(usize, PipelineKey)>,
    to: std::sync::mpsc::Sender<(usize, Bake)>,
    /// `Appearance::moves`, and the material's count when it was ordered.
    moves: (std::sync::Weak<[AtomicU32]>, u32),
}

impl Order {
    /// Whether the figure is still there and the material still has these numbers.
    fn wanted(&self) -> bool {
        self.moves.0.upgrade().is_some_and(|moves| moves[self.material].load(Relaxed) == self.moves.1)
    }

    /// None if `ended` or no longer wanted before it is done.
    fn fill(&self, maker: &Maker, ended: &AtomicBool) -> Result<Option<Bake>, String> {
        if ended.load(Relaxed) || !self.wanted() {
            return Ok(None);
        }
        let shader = maker.shader.baked(&self.data.0, &self.data.1)?;
        let mut bake = Bake { device: maker.device.clone(), data: self.data, pipelines: Vec::new() };
        let mut modules = HashMap::new();
        for &(place, key) in &self.keys {
            if ended.load(Relaxed) || !self.wanted() {
                return Ok(None);
            }
            bake.pipelines.push((place, maker.figure(key, &shader, &mut modules)?));
        }
        Ok(Some(bake))
    }
}

/// The thread that bakes materials, in the order they are asked for.
struct Baker {
    orders: Option<std::sync::mpsc::Sender<Order>>,
    ended: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Baker {
    fn new(maker: Maker) -> Baker {
        let (orders, taken) = std::sync::mpsc::channel::<Order>();
        let ended = Arc::new(AtomicBool::new(false));
        let over = ended.clone();
        let thread = std::thread::spawn(move || {
            for order in taken {
                match order.fill(&maker, &over) {
                    Ok(bake) => drop(bake.map(|bake| order.to.send((order.material, bake)))),
                    Err(error) => tracing::warn!("a material is drawn unbaked: {error}"),
                }
            }
        });
        Baker { orders: Some(orders), ended, thread: Some(thread) }
    }

    fn ask(&self, order: Order) {
        let _ = self.orders.as_ref().unwrap().send(order);
    }
}

impl Drop for Baker {
    fn drop(&mut self) {
        self.ended.store(true, Relaxed);
        self.orders = None;
        let _ = self.thread.take().unwrap().join();
    }
}

impl Tailor {
    /// Holds up whoever makes an appearance.
    #[cfg(test)]
    pub fn busy(&self) -> impl Drop + '_ {
        self.pipelines.lock().unwrap()
    }

    pub fn appearance(&self, model: &Model, skinned: &Skinned) -> Result<Appearance, String> {
        let scene = Scene::new(model, skinned);
        let pipelines = self.pipelines(&scene.keys)?;

        let gpu = &self.gpu;
        let device = &gpu.device;
        let set_count = model.materials.len() as u32;
        let descriptors = self.set_layout.pool(device, set_count)?;
        static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut appearance = Appearance {
            id: MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            gpu: gpu.clone(),
            descriptors,
            textures: Vec::new(),
            vertices: upload(gpu, bytes_of(&skinned.vertices), vk::BufferUsageFlags::VERTEX_BUFFER)?,
            indices: upload(gpu, bytes_of(&skinned.indices), vk::BufferUsageFlags::INDEX_BUFFER)?,
            palette: gpu.host_buffer((scene.palette.len().max(1) * std::mem::size_of::<Mat4>()) as u64, vk::BufferUsageFlags::STORAGE_BUFFER)?,
            materials: upload(gpu, &scene.uniforms(), vk::BufferUsageFlags::UNIFORM_BUFFER)?,
            pipelines,
            sets: Vec::new(),
            rematerialed: Vec::new(),
            bakes: scene.data.iter().map(|_| None).collect(),
            fits: vec![false; scene.data.len()],
            still: vec![0; scene.data.len()],
            baked: 0,
            arrivals: std::sync::mpsc::channel(),
            moves: scene.data.iter().map(|_| AtomicU32::new(0)).collect(),
            scene,
            audio_link: upload(gpu, &[0; (avatar_core::audio_link::TEXELS + 1) * 4], vk::BufferUsageFlags::STORAGE_BUFFER)?,
            drawing: Default::default(),
            particles: None,
        };
        for picture in pictures(model)? {
            appearance.textures.push(texture(gpu, &picture)?);
        }
        let layouts = vec![self.set_layout.layout; model.materials.len()];
        let sets = unsafe { device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(descriptors).set_layouts(&layouts)) }.map_err(vk_error("vkAllocateDescriptorSets"))?;
        for (at, (material, &set)) in model.materials.iter().zip(&sets).enumerate() {
            let views: Vec<(u32, [vk::DescriptorImageInfo; 1])> = textures(model, material).into_iter().map(|(binding, picture)| (binding, [vk::DescriptorImageInfo::default().image_view(appearance.textures[picture].view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)])).collect();
            let [sampler, edge_sampler] = [self.sampler, self.edge_sampler].map(|sampler| [vk::DescriptorImageInfo::default().sampler(sampler)]);
            let [palette, audio_link] = [&appearance.palette, &appearance.audio_link].map(|buffer| [vk::DescriptorBufferInfo::default().buffer(buffer.0).range(vk::WHOLE_SIZE)]);
            let [numbers, look] = [(0, std::mem::size_of::<MaterialData>()), (LOOK_AT, std::mem::size_of::<Look>())].map(|(from, size)| [vk::DescriptorBufferInfo::default().buffer(appearance.materials.0).offset((MATERIAL_STRIDE * at + from) as u64).range(size as u64)]);
            let to = |binding: u32, kind: vk::DescriptorType| vk::WriteDescriptorSet::default().dst_set(set).dst_binding(binding).descriptor_type(kind);
            let mut writes = vec![
                to(2, vk::DescriptorType::SAMPLER).image_info(&sampler),
                to(4, vk::DescriptorType::STORAGE_BUFFER).buffer_info(&palette),
                to(5, vk::DescriptorType::UNIFORM_BUFFER).buffer_info(&numbers),
                to(6, vk::DescriptorType::UNIFORM_BUFFER).buffer_info(&look),
                to(7, vk::DescriptorType::STORAGE_BUFFER).buffer_info(&audio_link),
                to(10, vk::DescriptorType::SAMPLER).image_info(&edge_sampler),
            ];
            writes.extend(views.iter().map(|(binding, view)| to(*binding, vk::DescriptorType::SAMPLED_IMAGE).image_info(view)));
            unsafe { device.update_descriptor_sets(&writes, &[]) };
        }
        appearance.sets = sets;
        if !model.particles.systems.is_empty() {
            let blends: Vec<Blend> = model.particles.systems.iter().flat_map(|system| system.choices.iter().map(|choice| choice.material.blend)).collect();
            let pipelines = self.particle_pipelines(&blends)?;
            appearance.particles = Some(self.particle_buffers(&model.particles, pipelines, &mut appearance.textures)?);
        }
        Ok(appearance)
    }

    fn particle_buffers(&self, definition: &crate::vrm::particles::Definition, pipelines: HashMap<Blend, vk::Pipeline>, textures: &mut Vec<Texture>) -> Result<ParticleBuffers, String> {
        let gpu = &self.gpu;
        let device = &gpu.device;
        let ParticleMeshes { vertices, indices, draws } = ParticleMeshes::new(definition);
        let first_texture = textures.len();
        textures.push(texture(gpu, &Picture::white())?);
        for image in &definition.images {
            textures.push(texture(gpu, &Picture::of(image, Texels::Srgb))?);
        }
        let set_count = 1 + definition.images.len() as u32;
        let none = (vk::Buffer::null(), vk::DeviceMemory::null(), crate::vulkan::Mapped(std::ptr::null_mut()));
        let mut buffers = ParticleBuffers { gpu: gpu.clone(), pipelines, vertices: none, indices: none, instances: none, systems: none, descriptors: vk::DescriptorPool::null(), sets: Vec::new(), draws, shown: Vec::new(), space: Mat4::IDENTITY };
        buffers.vertices = upload(gpu, bytes_of(&vertices), vk::BufferUsageFlags::VERTEX_BUFFER)?;
        buffers.indices = upload(gpu, bytes_of(&indices), vk::BufferUsageFlags::INDEX_BUFFER)?;
        buffers.instances = gpu.host_buffer((MAX_PARTICLES * std::mem::size_of::<Instance>()) as u64, vk::BufferUsageFlags::VERTEX_BUFFER)?;
        buffers.systems = gpu.host_buffer((definition.systems.len() * std::mem::size_of::<SystemData>()) as u64, vk::BufferUsageFlags::STORAGE_BUFFER)?;
        buffers.descriptors = self.particle_set_layout.pool(device, set_count)?;
        let layouts = vec![self.particle_set_layout.layout; set_count as usize];
        buffers.sets = unsafe { device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(buffers.descriptors).set_layouts(&layouts)) }.map_err(vk_error("vkAllocateDescriptorSets"))?;
        for (at, &set) in buffers.sets.iter().enumerate() {
            let systems = [vk::DescriptorBufferInfo::default().buffer(buffers.systems.0).range(vk::WHOLE_SIZE)];
            let image = [vk::DescriptorImageInfo::default().image_view(textures[first_texture + at].view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let sampler = [vk::DescriptorImageInfo::default().sampler(self.sampler)];
            let writes = [
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&systems),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(2).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&image),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(3).descriptor_type(vk::DescriptorType::SAMPLER).image_info(&sampler),
            ];
            unsafe { device.update_descriptor_sets(&writes, &[]) };
        }
        Ok(buffers)
    }

    /// The pipeline of each of `blends`; each not yet made is kept as it is made, so it is freed whatever fails after.
    fn particle_pipelines(&self, blends: &[Blend]) -> Result<HashMap<Blend, vk::Pipeline>, String> {
        let mut made = self.particle_pipelines.lock().unwrap();
        if blends.iter().all(|blend| made.contains_key(blend)) {
            return Ok(made.clone());
        }
        let gpu = &self.gpu;
        let no_constants = naga::back::PipelineConstants::default();
        let (vertex, fragment) = (Module::new(&gpu.device, &spirv(&PARTICLE_SHADER, naga::ShaderStage::Vertex, "vertex", &no_constants)?)?, Module::new(&gpu.device, &spirv(&PARTICLE_SHADER, naga::ShaderStage::Fragment, "fragment", &no_constants)?)?);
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
        for &blend in blends {
            if made.contains_key(&blend) {
                continue;
            }
            let attachment = [blending(particle_blends(blend))];
            let color = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachment);
            let depth = vk::PipelineDepthStencilStateCreateInfo::default().depth_test_enable(true).depth_write_enable(blend.solid()).depth_compare_op(vk::CompareOp::LESS_OR_EQUAL);
            let pipeline = self.maker.pipeline(self.particle_layout, &stages, &input, &raster, &depth, &color)?;
            made.insert(blend, pipeline);
        }
        Ok(made.clone())
    }

    /// The pipeline of each of `keys`; each not yet made is kept as it is made, so it is freed whatever fails after.
    fn pipelines(&self, keys: &[PipelineKey]) -> Result<Vec<vk::Pipeline>, String> {
        let mut made = self.pipelines.lock().unwrap();
        let mut modules = HashMap::new();
        for &key in keys {
            if let std::collections::hash_map::Entry::Vacant(unmade) = made.entry(key) {
                unmade.insert(self.maker.figure(key, &self.maker.shader, &mut modules)?);
            }
        }
        Ok(keys.iter().map(|key| made[key]).collect())
    }
}

impl Drop for Tailor {
    fn drop(&mut self) {
        let device = &self.gpu.device;
        unsafe {
            let (figures, particles) = (self.pipelines.get_mut().unwrap_or_else(PoisonError::into_inner), self.particle_pipelines.get_mut().unwrap_or_else(PoisonError::into_inner));
            for &pipeline in figures.values().chain(particles.values()) {
                device.destroy_pipeline(pipeline, None);
            }
            device.destroy_pipeline_layout(self.particle_layout, None);
            device.destroy_descriptor_set_layout(self.particle_set_layout.layout, None);
            device.destroy_sampler(self.sampler, None);
            device.destroy_sampler(self.edge_sampler, None);
            device.destroy_pipeline_layout(self.maker.layout, None);
            device.destroy_descriptor_set_layout(self.set_layout.layout, None);
            device.destroy_render_pass(self.maker.render_pass, None);
        }
    }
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
        Renderer::shaded(gpu, eye, outline_scale, AVATAR_SHADER.clone(), false)
    }

    /// One that draws as the camera of a recording lit by `lights` did, from the picture's bottom row up: a pixel's samples
    /// are not placed alike from top and bottom, so a thin slanting strand covers others of them drawn the other way up.
    pub fn of_recording(gpu: Rc<Gpu>, eye: [u32; 2], outline_scale: f32, lights: Lights) -> Result<Renderer, String> {
        Renderer::shaded(gpu, eye, outline_scale, Arc::new(lights.shader(BINDINGS)), true)
    }

    fn shaded(gpu: Rc<Gpu>, eye: [u32; 2], outline_scale: f32, shader: Arc<Shader>, bottom_up: bool) -> Result<Renderer, String> {
        let device = &gpu.device;
        let attachments = [
            vk::AttachmentDescription::default()
                .format(LIGHT)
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
                .stencil_load_op(vk::AttachmentLoadOp::CLEAR)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL),
            vk::AttachmentDescription::default()
                .format(LIGHT)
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
        let drawing = vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS;
        let written = vk::AccessFlags::COLOR_ATTACHMENT_WRITE | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE;
        // Every drawing in the ring takes the same images, so each waits for the one before to be drawn and copied out.
        let dependencies = [
            vk::SubpassDependency::default().src_subpass(vk::SUBPASS_EXTERNAL).dst_subpass(0).src_stage_mask(drawing | vk::PipelineStageFlags::TRANSFER).src_access_mask(written).dst_stage_mask(drawing).dst_access_mask(written | vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_READ),
            vk::SubpassDependency::default().src_subpass(0).dst_subpass(vk::SUBPASS_EXTERNAL).src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT).src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE).dst_stage_mask(vk::PipelineStageFlags::TRANSFER).dst_access_mask(vk::AccessFlags::TRANSFER_READ),
        ];
        let render_pass = unsafe { device.create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&attachments).subpasses(&subpasses).dependencies(&dependencies), None) }.map_err(vk_error("vkCreateRenderPass"))?;

        let both = vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT;
        let binding = |at: u32, kind: vk::DescriptorType, stages: vk::ShaderStageFlags| vk::DescriptorSetLayoutBinding::default().binding(at).descriptor_type(kind).descriptor_count(1).stage_flags(stages);
        let fragment = vk::ShaderStageFlags::FRAGMENT;
        let mut bindings = vec![
            binding(2, vk::DescriptorType::SAMPLER, both),
            binding(OUTLINE_WIDTH, vk::DescriptorType::SAMPLED_IMAGE, both),
            binding(4, vk::DescriptorType::STORAGE_BUFFER, both),
            binding(5, vk::DescriptorType::UNIFORM_BUFFER, both),
            binding(6, vk::DescriptorType::UNIFORM_BUFFER, both),
            binding(7, vk::DescriptorType::STORAGE_BUFFER, fragment),
            binding(10, vk::DescriptorType::SAMPLER, fragment),
        ];
        bindings.extend([BASE, SHADE, MATCAPS, CUBES].into_iter().chain(Map::ALL.iter().map(|map| map.binding())).map(|at| binding(at, vk::DescriptorType::SAMPLED_IMAGE, fragment)));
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
            vk::DescriptorSetLayoutBinding::default().binding(2).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default().binding(3).descriptor_type(vk::DescriptorType::SAMPLER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
        ];
        let particle_set_layout = SetLayout::new(device, &particle_bindings)?;
        let particle_set_layouts = [particle_set_layout.layout];
        let particle_push = [vk::PushConstantRange::default().stage_flags(both).size(std::mem::size_of::<ParticlePush>() as u32)];
        let particle_layout = unsafe { device.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&particle_set_layouts).push_constant_ranges(&particle_push), None) }.map_err(vk_error("vkCreatePipelineLayout"))?;
        let front_face = if bottom_up { vk::FrontFace::CLOCKWISE } else { vk::FrontFace::COUNTER_CLOCKWISE };
        let maker = Maker { device: device.clone(), render_pass, layout, shader, front_face };
        let tailor = Arc::new(Tailor {
            gpu: gpu.shared.clone(),
            maker,
            set_layout,
            pipelines: Default::default(),
            sampler,
            edge_sampler,
            particle_set_layout,
            particle_layout,
            particle_pipelines: Default::default(),
        });
        let mut renderer = Renderer {
            depth: null_texture(),
            samples: null_texture(),
            resolved: null_texture(),
            framebuffer: vk::Framebuffer::null(),
            gpu,
            eye,
            made: eye,
            targets: Vec::new(),
            tailor,
            baker: None,
            frame_layout,
            frame_sets,
            recording: Vec::new(),
            recordings: 0,
            outline_scale,
            bottom_up,
            next: 0,
            last: None,
            timestamps: None,
            timed: [false; RING],
            density: Density::new(eye[0].min(eye[1])),
            drawing: None,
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
            let fence = Arc::new(Fence { gpu: self.gpu.shared.clone(), fence });
            let frame = self.gpu.host_buffer(std::mem::size_of::<Frame>() as u64, vk::BufferUsageFlags::UNIFORM_BUFFER)?;
            let set = unsafe { device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.frame_sets).set_layouts(&[self.frame_layout.layout])) }.map_err(vk_error("vkAllocateDescriptorSets"))?[0];
            let info = [vk::DescriptorBufferInfo::default().buffer(frame.0).range(vk::WHOLE_SIZE)];
            unsafe { device.update_descriptor_sets(&[vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER).buffer_info(&info)], &[]) };
            self.targets.push(Target { texture: null_texture(), commands, fence, frame, set, recorded: Vec::new() });
        }
        self.remake()
    }

    fn attach(&mut self) -> Result<(), String> {
        self.depth = self.attachment(DEPTH, SAMPLES, vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT | vk::ImageUsageFlags::TRANSIENT_ATTACHMENT, vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL)?;
        self.samples = self.attachment(LIGHT, SAMPLES, vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSIENT_ATTACHMENT, vk::ImageAspectFlags::COLOR)?;
        self.resolved = self.attachment(LIGHT, vk::SampleCountFlags::TYPE_1, vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC, vk::ImageAspectFlags::COLOR)?;
        let views = [self.samples.view, self.depth.view, self.resolved.view];
        self.framebuffer = unsafe { self.gpu.device.create_framebuffer(&vk::FramebufferCreateInfo::default().render_pass(self.tailor.maker.render_pass).attachments(&views).width(self.eye[0] * 2).height(self.eye[1]).layers(1), None) }.map_err(vk_error("vkCreateFramebuffer"))?;
        Ok(())
    }

    /// Frees every image the targets draw into, once the GPU is idle; their fences and command buffers stay.
    fn release_images(&mut self) {
        let device = &self.gpu.device;
        self.gpu.idle();
        unsafe {
            device.destroy_framebuffer(std::mem::replace(&mut self.framebuffer, vk::Framebuffer::null()), None);
            for target in &mut self.targets {
                target.recorded.clear();
                destroy(&self.gpu, &std::mem::replace(&mut target.texture, null_texture()));
            }
        }
        destroy(&self.gpu, &std::mem::replace(&mut self.depth, null_texture()));
        destroy(&self.gpu, &std::mem::replace(&mut self.samples, null_texture()));
        destroy(&self.gpu, &std::mem::replace(&mut self.resolved, null_texture()));
    }

    fn remake(&mut self) -> Result<(), String> {
        self.attach()?;
        for at in 0..RING {
            self.targets[at].texture = self.attachment(FORMAT, vk::SampleCountFlags::TYPE_1, vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::SAMPLED, vk::ImageAspectFlags::COLOR)?;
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

    pub fn appearance(&self, model: &Model, skinned: &Skinned) -> Result<Appearance, String> {
        self.tailor.appearance(model, skinned)
    }

    /// Draws each material whose numbers have stood still for `STILL` calls by pipelines of its own that
    /// hold them as constants, which cost the GPU about half. A thread of its own makes them; until then, and while a
    /// clip moves the material, the pipelines that read its numbers draw it.
    pub fn bake(&mut self, appearance: &mut Appearance) {
        while let Ok((material, bake)) = appearance.arrivals.1.try_recv() {
            if appearance.fits[material] || bake.data != appearance.scene.data[material] {
                continue;
            }
            if appearance.bakes[material].is_some() {
                appearance.settled();
            }
            appearance.fits[material] = true;
            appearance.bakes[material] = Some(bake);
            appearance.baked += 1;
        }
        for material in 0..appearance.still.len() {
            appearance.still[material] = appearance.still[material].saturating_add(1);
            if appearance.still[material] == STILL && !appearance.fits[material] {
                let baker = self.baker.get_or_insert_with(|| Baker::new(self.tailor.maker.clone()));
                baker.ask(appearance.order(material));
            }
        }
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
        let eyes = if self.bottom_up { eyes.map(|eye| eye.map(|projection| Mat4::from_scale(Vec3::new(1.0, -1.0, 1.0)) * projection)) } else { eyes };
        let eye = self.target_for(texels);
        if eye != self.eye {
            self.resize(eye)?;
        }
        self.targets[self.next].fence.wait()?;
        self.time_drawing(self.next)?;
        let [width, height] = self.eye;
        assert!(texels <= width && texels <= height, "{texels} texels per eye overflow the {width}x{height} target");
        let frame = appearance.scene.frame(eyes, space, self.outline_scale);
        let target = &mut self.targets[self.next];
        unsafe { (target.frame.2.0 as *mut Frame).write(frame) };
        // Particles are drawn from push constants that change every frame, so a figure showing any records anew.
        let particles = appearance.particles.as_ref().is_some_and(|particles| !particles.shown.is_empty());
        let camera = eyes.iter().flatten().map(|&projection| camera(projection * space)).sum::<Vec3>() / eyes.iter().flatten().count().max(1) as f32;
        let draws: Vec<(&DrawCall, vk::Pipeline)> = appearance.scene.draws(camera).into_iter().map(|(drawn, pipeline)| (drawn, appearance.pipeline(drawn.material, pipeline))).collect();
        let recording = &mut self.recording;
        recording.clear();
        recording.extend([appearance.id, appearance.baked, texels as u64, eyes[0].is_some() as u64 | (eyes[1].is_some() as u64) << 1]);
        for (drawn, pipeline) in &draws {
            recording.extend([pipeline.as_raw(), appearance.sets[drawn.material].as_raw(), drawn.material as u64 | (drawn.outline as u64) << 32, drawn.first as u64 | (drawn.count as u64) << 32]);
        }
        if particles || target.recorded != *recording {
            target.recorded.clear();
            self.record(appearance, &draws, eyes, space, texels)?;
            if !particles {
                self.targets[self.next].recorded.clone_from(&self.recording);
            }
        }
        let device = &self.gpu.device;
        let target = &self.targets[self.next];
        unsafe { device.reset_fences(&[target.fence.fence]) }.map_err(vk_error("vkResetFences"))?;
        self.gpu.submit(target.commands, target.fence.fence)?;
        appearance.drawing.set(Some(target.fence.clone()));
        self.timed[self.next] = self.timestamps.is_some();
        self.last = Some((self.next, texels));
        self.next = (self.next + 1) % RING;
        Ok(Drawing { fence: target.fence.clone(), texture: self.gpu.texture_data(target.texture.image, width * 2, height, FORMAT) })
    }

    fn record(&mut self, appearance: &Appearance, draws: &[(&DrawCall, vk::Pipeline)], eyes: [Option<Mat4>; 2], space: Mat4, texels: u32) -> Result<(), String> {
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
                &vk::RenderPassBeginInfo::default().render_pass(self.tailor.maker.render_pass).framebuffer(self.framebuffer).render_area(vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: texels * 2, height: texels } }).clear_values(&clear),
                vk::SubpassContents::INLINE,
            );
            {
                for (side, projection) in eyes.iter().enumerate() {
                    let Some(projection) = projection else { continue };
                    let x = (side as u32 * texels) as f32;
                    device.cmd_set_viewport(target.commands, 0, &[vk::Viewport { x, y: 0.0, width: texels as f32, height: texels as f32, min_depth: 0.0, max_depth: 1.0 }]);
                    device.cmd_set_scissor(target.commands, 0, &[vk::Rect2D { offset: vk::Offset2D { x: x as i32, y: 0 }, extent: vk::Extent2D { width: texels, height: texels } }]);
                    device.cmd_bind_vertex_buffers(target.commands, 0, &[appearance.vertices.0], &[0]);
                    device.cmd_bind_index_buffer(target.commands, appearance.indices.0, 0, vk::IndexType::UINT32);
                    for &(drawn, pipeline) in draws {
                        let push = drawn.push(side as u32);
                        let bytes = std::slice::from_raw_parts(&push as *const Push as *const u8, std::mem::size_of::<Push>());
                        device.cmd_bind_pipeline(target.commands, vk::PipelineBindPoint::GRAPHICS, pipeline);
                        device.cmd_bind_descriptor_sets(target.commands, vk::PipelineBindPoint::GRAPHICS, self.tailor.maker.layout, 0, &[appearance.sets[drawn.material], target.set], &[]);
                        device.cmd_push_constants(target.commands, self.tailor.maker.layout, vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT, 0, bytes);
                        device.cmd_draw_indexed(target.commands, drawn.count, 1, drawn.first, 0, 0);
                    }
                    let Some(particles) = &appearance.particles else { continue };
                    let view_projection = *projection * space * particles.space;
                    device.cmd_bind_index_buffer(target.commands, particles.indices.0, 0, vk::IndexType::UINT32);
                    device.cmd_bind_vertex_buffers(target.commands, 0, &[particles.vertices.0, particles.instances.0], &[0, 0]);
                    for (at, shown) in particles.shown.iter().enumerate() {
                        let (first, count) = particles.draws[shown.system];
                        let push = particle_push(at, view_projection);
                        let bytes = std::slice::from_raw_parts(&push as *const ParticlePush as *const u8, std::mem::size_of::<ParticlePush>());
                        device.cmd_bind_pipeline(target.commands, vk::PipelineBindPoint::GRAPHICS, particles.pipelines[&shown.blend]);
                        device.cmd_bind_descriptor_sets(target.commands, vk::PipelineBindPoint::GRAPHICS, self.tailor.particle_layout, 0, &[particles.sets[shown.image.map_or(0, |image| image + 1)]], &[]);
                        device.cmd_push_constants(target.commands, self.tailor.particle_layout, vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT, 0, bytes);
                        device.cmd_draw_indexed(target.commands, count, shown.instances.len() as u32, first, 0, shown.instances.start);
                    }
                }
            }
            device.cmd_end_render_pass(target.commands);
            let turned = |from, to, src, dst| device.cmd_pipeline_barrier(target.commands, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &[barrier(target.texture.image, color_range(1), from, to, src, dst)]);
            turned(vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE);
            let color = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
            // A blit clamps to what its image holds and encodes to sRGB.
            let whole = [vk::Offset3D::default(), vk::Offset3D { x: 2 * texels as i32, y: texels as i32, z: 1 }];
            device.cmd_blit_image(target.commands, self.resolved.image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, target.texture.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[vk::ImageBlit::default().src_subresource(color).src_offsets(whole).dst_subresource(color).dst_offsets(whole)], vk::Filter::NEAREST);
            turned(vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::TRANSFER_READ);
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
        let mut rows: Vec<&[u8]> = whole.chunks_exact(width as usize * 8).take(texels as usize).map(|row| &row[..texels as usize * 8]).collect();
        if self.bottom_up {
            rows.reverse();
        }
        Ok(rows.concat())
    }
}

/// The left eye's half of what `Renderer::read` gives, `texels` a side.
pub fn left_eye(both: &[u8], texels: u32) -> Vec<u8> {
    let row = 4 * texels as usize;
    both.chunks_exact(2 * row).flat_map(|line| &line[..row]).copied().collect()
}

fn comparison(compare: avatar_core::model::CompareFunction) -> vk::CompareOp {
    use avatar_core::model::CompareFunction::*;
    match compare {
        Never => vk::CompareOp::NEVER,
        Less => vk::CompareOp::LESS,
        Equal => vk::CompareOp::EQUAL,
        LessEqual => vk::CompareOp::LESS_OR_EQUAL,
        Greater => vk::CompareOp::GREATER,
        NotEqual => vk::CompareOp::NOT_EQUAL,
        GreaterEqual => vk::CompareOp::GREATER_OR_EQUAL,
        Always => vk::CompareOp::ALWAYS,
    }
}

fn blend_factor(factor: avatar_core::model::BlendFactor) -> vk::BlendFactor {
    use avatar_core::model::BlendFactor::*;
    match factor {
        Zero => vk::BlendFactor::ZERO,
        One => vk::BlendFactor::ONE,
        DstColor => vk::BlendFactor::DST_COLOR,
        SrcColor => vk::BlendFactor::SRC_COLOR,
        OneMinusDstColor => vk::BlendFactor::ONE_MINUS_DST_COLOR,
        SrcAlpha => vk::BlendFactor::SRC_ALPHA,
        OneMinusSrcColor => vk::BlendFactor::ONE_MINUS_SRC_COLOR,
        DstAlpha => vk::BlendFactor::DST_ALPHA,
        OneMinusDstAlpha => vk::BlendFactor::ONE_MINUS_DST_ALPHA,
        SrcAlphaSaturate => vk::BlendFactor::SRC_ALPHA_SATURATE,
        OneMinusSrcAlpha => vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
    }
}

/// A colour attachment blended by `factors`, the colour's source and destination then the alpha's, or replaced.
fn blending(factors: Option<[avatar_core::model::BlendFactor; 4]>) -> vk::PipelineColorBlendAttachmentState {
    let state = vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::RGBA);
    let Some(factors) = factors else { return state };
    let [from, to, alpha_from, alpha_to] = factors.map(blend_factor);
    state.blend_enable(true).src_color_blend_factor(from).dst_color_blend_factor(to).color_blend_op(vk::BlendOp::ADD).src_alpha_blend_factor(alpha_from).dst_alpha_blend_factor(alpha_to).alpha_blend_op(vk::BlendOp::ADD)
}

impl Appearance {
    pub fn settled(&self) {
        if let Some(fence) = self.drawing.take() {
            fence.wait().unwrap();
        }
    }

    pub fn update(&mut self, skinned: &Skinned, worlds: &[Mat4], placement: Mat4, changed: &[u32]) {
        self.settled();
        self.scene.place(skinned, worlds, placement);
        unsafe { std::ptr::copy_nonoverlapping(self.scene.palette.as_ptr(), self.palette.2.0 as *mut Mat4, self.scene.palette.len()) };
        for index in self.rematerialed.drain(..) {
            let (material, look) = self.scene.data[index];
            unsafe {
                let place = self.materials.2.0.add(MATERIAL_STRIDE * index);
                place.cast::<MaterialData>().write(material);
                place.add(LOOK_AT).cast::<Look>().write(look);
            }
        }
        let target = self.vertices.2.0 as *mut Vertex;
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
        let texels = self.audio_link.2.0 as *mut f32;
        unsafe {
            std::ptr::copy_nonoverlapping(texture.as_ptr(), texels, texture.len());
            texels.add(texture.len()).cast::<u32>().write(1);
        }
    }
}

impl Appearance {
    /// Draws the figure's materials as its clips move and fill them from the next frame on.
    pub fn rematerial(&mut self, shown: &mut crate::evaluated::Shown) {
        for material in self.scene.rematerial(shown) {
            self.still[material] = 0;
            self.moves[material].fetch_add(1, Relaxed);
            self.fits[material] = self.bakes[material].as_ref().is_some_and(|bake| bake.data == self.scene.data[material]);
            self.rematerialed.push(material);
        }
    }

    /// The pipeline at `place` in the scene's keys as `material` is drawn now.
    fn pipeline(&self, material: usize, place: usize) -> vk::Pipeline {
        let baked = self.bakes[material].as_ref().filter(|_| self.fits[material]);
        baked.and_then(|bake| bake.pipelines.iter().find(|(of, _)| *of == place)).map_or(self.pipelines[place], |&(_, pipeline)| pipeline)
    }

    fn order(&self, material: usize) -> Order {
        let keys = self.scene.colouring(material).into_iter().map(|place| (place, self.scene.keys[place])).collect();
        Order { material, data: self.scene.data[material], keys, to: self.arrivals.0.clone(), moves: (Arc::downgrade(&self.moves), self.moves[material].load(Relaxed)) }
    }

    /// Writes the particles the next frame draws; `skin` places the figure as the palette's placement does.
    pub fn place_particles(&mut self, particles: &Particles, skin: Mat4) {
        self.settled();
        let Some(buffers) = &mut self.particles else { return };
        buffers.shown = particle_systems(particles);
        buffers.space = skin;
        assert!(particles.instances.len() <= MAX_PARTICLES);
        unsafe { std::ptr::copy_nonoverlapping(particles.instances.as_ptr(), buffers.instances.2.0 as *mut Instance, particles.instances.len()) };
        for (at, shown) in buffers.shown.iter().enumerate() {
            unsafe { (buffers.systems.2.0 as *mut SystemData).add(at).write(shown.data) };
        }
    }
}

fn destroy(gpu: &Device, texture: &Texture) {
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
        self.settled();
        // Their pipelines go while the device is sure to be there.
        self.bakes.clear();
        while self.arrivals.1.try_recv().is_ok() {}
        let device = &self.gpu.device;
        unsafe {
            for buffer in [self.vertices, self.indices, self.palette, self.materials, self.audio_link] {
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
        self.baker = None;
        self.release_images();
        let device = &self.gpu.device;
        unsafe {
            for target in &self.targets {
                device.free_command_buffers(self.gpu.pool, &[target.commands]);
                self.gpu.free_buffer(target.frame);
            }
            device.destroy_descriptor_pool(self.frame_sets, None);
            device.destroy_descriptor_set_layout(self.frame_layout.layout, None);
            if let Some(pool) = self.timestamps {
                device.destroy_query_pool(pool, None);
            }
        }
    }
}

fn null_texture() -> Texture {
    Texture { image: vk::Image::null(), memory: vk::DeviceMemory::null(), view: vk::ImageView::null() }
}

fn texture(gpu: &Device, &Picture { width, height, layers, kind, array, ref texels }: &Picture) -> Result<Texture, String> {
    let format = match kind {
        Texels::Srgb => FORMAT,
        Texels::Linear => vk::Format::R8G8B8A8_UNORM,
        Texels::Half => vk::Format::R16G16B16A16_SFLOAT,
    };
    let mipped = kind != Texels::Half;
    let view = if array { vk::ImageViewType::TYPE_2D_ARRAY } else { vk::ImageViewType::TYPE_2D };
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
    unsafe { std::ptr::copy_nonoverlapping(texels.as_ptr(), staging.2.0, texels.len()) };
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
    use crate::vrm::look::{self, Features, FALLBACK_LEVELS, FALLBACK_LEVEL_HEIGHT, FALLBACK_RANGE, FALLBACK_WIDTH};
    use crate::vrm::Alpha;
    use glam::{Quat, Vec4};
    use crate::vrm::look::{Brdf, BrdfForm, Coat, ColorBlend, CubeMap, Decal, Dissolve, Emission, Hue, LilRim, Lighting, Look, Map, Matcap, Multilayer, Rim, Shadow, Theme};
    use crate::vrm::material_records::MapImage;
    use crate::vrm::tests::figure;
    use crate::vrm::Image;
    use avatar_core::model::BlendFactor;
    use serde_json::Value;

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
        let (worlds, body) = fit.stand(model, &mut pose.clone(), floor);
        let placement = Mat4::from_translation(shift) * body;
        let mut renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), eye, height / PAGE_HEIGHT).unwrap();
        let mut appearance = renderer.appearance(model, &skinned).unwrap();
        appearance.update(&skinned, &worlds, placement, &changed);
        renderer.render(&appearance, eyes, Mat4::IDENTITY, eye[0]).unwrap();
        renderer.read().unwrap()
    }

    fn rendered(eyes: [Vec3; 2]) -> (Vec<u8>, u32) {
        let model = Model::parse(&figure()).unwrap();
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
        let (pixels, row) = rendered([Vec3::new(-0.032, 0.0, 0.4), Vec3::new(0.032, 0.0, 0.4)]);
        for eye in 0..2 {
            assert_eq!(pixel(&pixels, row, eye * 64, 0), [0; 4], "the background stays transparent");
            assert_eq!(pixel(&pixels, row, eye * 64 + 63, 63), [0; 4]);
            let middle = pixel(&pixels, row, eye * 64 + 32, 40);
            assert_eq!(middle[3], 255, "eye {eye}: the opaque cutout figure covers the middle");
            assert!(middle[0] > 0 || middle[1] > 0 || middle[2] > 0);
        }
    }

    #[test]
    fn a_target_drawing_again_what_it_drew_before_shows_this_frames_view() {
        let model = Model::parse(&figure()).unwrap();
        let pose = model.rest();
        let eyes = [Vec3::new(-0.032, 0.0, 0.4), Vec3::new(0.032, 0.0, 0.4)].map(|eye| eye_projection(eye, 0.2, 0.2));
        let aside = Mat4::from_translation(Vec3::new(0.05, 0.02, 0.0));
        let mut skinned = model.skinned().unwrap();
        let changed = skinned.morph(&pose.weights);
        let fit = crate::vrm::Fit::new(&model, &skinned, crate::HEIGHT);
        let (worlds, placement) = fit.stand(&model, &mut model.rest(), crate::FLOOR);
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
        let model = Model::parse(&figure()).unwrap();
        let mut skinned = model.skinned().unwrap();
        let pose = model.rest();
        let changed = skinned.morph(&pose.weights);
        let (worlds, placement) = crate::vrm::Fit::new(&model, &skinned, crate::HEIGHT).stand(&model, &mut model.rest(), crate::FLOOR);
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
        let model = Model::parse(&figure()).unwrap();
        let mut skinned = model.skinned().unwrap();
        let changed = skinned.morph(&model.rest().weights);
        let fit = crate::vrm::Fit::new(&model, &skinned, crate::HEIGHT);
        let worlds = model.worlds(&model.rest());
        let mut renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [64, 64], crate::HEIGHT / PAGE_HEIGHT).unwrap();
        let mut appearance = renderer.appearance(&model, &skinned).unwrap();
        appearance.update(&skinned, &worlds, fit.stand(&model, &mut model.rest(), crate::FLOOR).1, &changed);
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

    /// A quad's one-texel albedo and what its material draws over it.
    #[derive(Clone)]
    struct Surface {
        albedo: [u8; 4],
        /// In place of the albedo.
        base: Option<Image>,
        alpha: Alpha,
        blend: (BlendFactor, BlendFactor),
        look: Look,
        features: Features,
        maps: Vec<(Map, Image, bool)>,
        matcaps: Vec<Image>,
        cubes: Vec<Image>,
    }

    /// How two quads side by side, both of one surface, are seen: the normals at each one's left and right edges, the
    /// turn of their model space in the space they stand in, their back faces turned to the viewer, and when.
    #[derive(Clone)]
    struct View<'a> {
        normals: [[Vec3; 2]; 2],
        tangent: Option<[f32; 4]>,
        uv: [f32; 2],
        second_uv: [f32; 2],
        /// How far the first UV runs across each quad.
        spread: f32,
        turn: Quat,
        back: bool,
        seconds: f64,
        heard: Option<&'a [f32; avatar_core::audio_link::TEXELS]>,
        shader: Arc<Shader>,
    }

    impl Default for View<'_> {
        fn default() -> Self {
            View { normals: [[Vec3::Z; 2]; 2], tangent: None, uv: [0.5; 2], second_uv: [-0.5; 2], spread: 0.0, turn: Quat::IDENTITY, back: false, seconds: 0.0, heard: None, shader: AVATAR_SHADER.clone() }
        }
    }

    fn facing(left: [f32; 3], right: [f32; 3]) -> View<'static> {
        View { normals: [left, right].map(|normal| [Vec3::from(normal).normalize(); 2]), ..View::default() }
    }

    impl Surface {
        /// Lit by the angles to the overlay's lights.
        fn lit(rgb: [u8; 3]) -> Surface {
            Surface { albedo: [rgb[0], rgb[1], rgb[2], 255], base: None, alpha: Alpha::Opaque, blend: (BlendFactor::SrcAlpha, BlendFactor::OneMinusSrcAlpha), look: Look::plain(), features: Features::default(), maps: Vec::new(), matcaps: Vec::new(), cubes: Vec::new() }
        }

        /// Lit by white light whichever way it faces, so it draws its colour as it is.
        fn flat(rgb: [u8; 3]) -> Surface {
            let mut surface = Surface::lit(rgb);
            surface.features.lighting = Lighting::Flat;
            (surface.look.light_floor, surface.look.light_cap) = (1.0, 1.0);
            surface
        }

        /// This surface with one part of its look altered.
        fn with(&self, alter: impl FnOnce(&mut Surface)) -> Surface {
            let mut surface = self.clone();
            alter(&mut surface);
            surface
        }

        fn mapped(&self, map: Map, texel: [u8; 4], srgb: bool) -> Surface {
            self.with(|surface| surface.maps.push((map, one(texel), srgb)))
        }

        /// The middle of the left quad facing the viewer.
        fn drawn(&self) -> [u8; 4] {
            self.seen(&View::default())[0]
        }

        /// The middle of each quad.
        fn seen(&self, view: &View) -> [[u8; 4]; 2] {
            let pixels = self.pixels(view);
            [8, 24].map(|x| pixel(&pixels, 64, x, 16))
        }

        fn pixels(&self, view: &View) -> Vec<u8> {
            let mut builder = crate::vrm::tests::Builder::figure(serde_json::json!({}));
            let corners = |left: f32| [[left, 0.0], [left + 1.0, 0.0], [left + 1.0, 1.0], [left, 1.0]];
            let back = view.turn.inverse();
            let position = builder.accessor("VEC3", &[-1.0, 0.0].iter().flat_map(|&left| corners(left)).flat_map(|[x, y]| (back * Vec3::new(x, y, 0.0)).to_array()).collect::<Vec<_>>());
            let normal = builder.accessor("VEC3", &view.normals.iter().flat_map(|&[left, right]| [left, right, right, left]).flat_map(|normal| (back * normal).to_array()).collect::<Vec<_>>());
            let (uv, second_uv) = (builder.accessor("VEC2", &[-1.0, 0.0].iter().flat_map(|&left| corners(left).map(|[x, y]| [view.uv[0] + (x - left) * view.spread, view.uv[1] + y * view.spread])).flatten().collect::<Vec<_>>()), builder.accessor("VEC2", &view.second_uv.repeat(8)));
            let mut attributes = serde_json::json!({"POSITION": position, "NORMAL": normal, "TEXCOORD_0": uv, "TEXCOORD_1": second_uv});
            if let Some(tangent) = view.tangent {
                attributes["TANGENT"] = builder.accessor("VEC4", &tangent.repeat(8)).into();
            }
            let indices = builder.indices(if view.back { &[0, 2, 1, 0, 3, 2, 4, 6, 5, 4, 7, 6] } else { &[0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7] });
            builder.set("nodes", serde_json::json!([{"mesh": 0}]));
            builder.set("meshes", serde_json::json!([{"primitives": [{"attributes": attributes, "indices": indices, "material": 0}]}]));
            builder.set("materials", serde_json::json!([{"doubleSided": view.back, "pbrMetallicRoughness": {"baseColorFactor": [1.0, 1.0, 1.0, 1.0]}}]));
            let mut model = Model::parse(&builder.glb()).unwrap();
            model.images.push(self.base.clone().unwrap_or_else(|| one(self.albedo)));
            let material = &mut model.materials[0];
            (material.base_image, material.shade_image) = (Some(0), Some(0));
            (*material.look, material.features, material.alpha, material.blend) = (self.look, self.features, self.alpha, self.blend);
            for (map, image, srgb) in &self.maps {
                material.maps[*map as usize] = Some(model.looks.images.len());
                model.looks.images.push(MapImage { image: image.clone(), srgb: *srgb });
            }
            (model.looks.matcaps, model.looks.cubes) = (self.matcaps.clone(), self.cubes.clone());
            let skinned = model.skinned().unwrap();
            let mut renderer = Renderer::shaded(Rc::new(Gpu::new(None).unwrap()), [32, 32], crate::HEIGHT / PAGE_HEIGHT, view.shader.clone(), false).unwrap();
            let mut appearance = renderer.appearance(&model, &skinned).unwrap();
            appearance.scene.seconds = view.seconds;
            let placement = Mat4::from_translation(Vec3::new(0.0, crate::FLOOR, 0.0)) * Mat4::from_scale(Vec3::splat(crate::HEIGHT)) * Mat4::from_quat(view.turn);
            appearance.update(&skinned, &model.worlds(&model.rest()), placement, &[]);
            if let Some(heard) = view.heard {
                appearance.hear(heard);
            }
            let mut read = |appearance: &Appearance| {
                renderer.render(appearance, [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None], Mat4::IDENTITY, 32).unwrap();
                (renderer.read().unwrap(), renderer.tailor.maker.clone())
            };
            let (pixels, maker) = read(&appearance);
            (appearance.bakes[0], appearance.fits[0]) = (Some(appearance.order(0).fill(&maker, &AtomicBool::new(false)).unwrap().unwrap()), true);
            appearance.baked += 1;
            let (baked, _) = read(&appearance);
            let apart = pixels.iter().zip(&baked).map(|(a, b)| a.abs_diff(*b)).max();
            assert!(apart <= Some(1), "its bake draws it alike: {apart:?}");
            pixels
        }
    }

    fn one(rgba: [u8; 4]) -> Image {
        Image { width: 1, height: 1, rgba: rgba.to_vec() }
    }

    fn linear(byte: u8) -> f32 {
        crate::vrm::srgb_to_linear(byte as f32 / 255.0)
    }

    /// Linear light as a texel holds it, in 255ths.
    fn encoded(value: f32) -> f32 {
        let value = value.clamp(0.0, 1.0);
        255.0 * if value <= 0.0031308 { value * 12.92 } else { 1.055 * value.powf(1.0 / 2.4) - 0.055 }
    }

    /// Whether `drawn` is `expected`, linear light, but for rounding.
    #[track_caller]
    fn close(drawn: [u8; 4], expected: [f32; 3], why: &str) {
        let expected = expected.map(encoded);
        assert!(drawn[..3].iter().zip(expected).all(|(&a, b)| (a as f32 - b).abs() <= 2.0), "{why}: {drawn:?}, expected {expected:?}");
    }

    const BROWN: [u8; 3] = [128, 64, 32];
    const TOWARD: [f32; 3] = [0.4685, 0.7496, 0.5622];
    const AWAY: [f32; 3] = [-0.4685, -0.7496, 0.5622];

    fn light(rgb: [u8; 3]) -> [f32; 3] {
        rgb.map(linear)
    }

    fn by(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
        std::array::from_fn(|k| a[k] * b[k])
    }

    #[test]
    fn a_decal_lays_its_colour_on_by_its_blend_mode_alpha_and_hue() {
        let laid = |decal: Decal, texel: [u8; 4]| {
            Surface::flat(BROWN).with(|surface| {
                (surface.features.decals, surface.look.decals[1]) = (0b10, decal);
                surface.maps.push((Map::Decal1, one(texel), true));
            })
        };
        const CYAN: [u8; 3] = [64, 230, 200];
        let blends: [(ColorBlend, fn(f32, f32) -> f32); 9] = [
            (ColorBlend::Replace, |_, over| over),
            (ColorBlend::Darken, f32::min),
            (ColorBlend::Multiply, |under, over| under * over),
            (ColorBlend::Lighten, f32::max),
            (ColorBlend::Screen, |under, over| 1.0 - (1.0 - under) * (1.0 - over)),
            (ColorBlend::Subtract, |under, over| (under - over).max(0.0)),
            (ColorBlend::Add, |under, over| under + over),
            (ColorBlend::Overlay, |under, over| 2.0 * under * over),
            (ColorBlend::Mixed, |under, over| under + under * over),
        ];
        let (under, over) = (light(BROWN), light(CYAN));
        for (blend, blended) in blends {
            let drawn = laid(Decal { blend: blend as u32, ..Look::decal() }, [64, 230, 200, 255]).drawn();
            close(drawn, std::array::from_fn(|k| blended(under[k], over[k])), &format!("{blend:?}"));
        }
        let half: [f32; 3] = std::array::from_fn(|k| (under[k] + over[k]) * 0.5);
        close(laid(Decal { alpha: 0.5, ..Look::decal() }, [64, 230, 200, 255]).drawn(), half, "half its alpha lays it half on");
        close(laid(Look::decal(), [64, 230, 200, 0]).drawn(), under, "a texel of no alpha lays nothing");
        close(laid(Decal { opaque: 1, ..Look::decal() }, [64, 230, 200, 0]).drawn(), over, "but where its mask alone covers");
        let turned = |shift: f32| laid(Decal { hued: 1, hue: Hue { shift, space: 1.0, select: 1.0, ..Hue::default() }, ..Look::decal() }, [0, 255, 0, 255]).drawn();
        close(turned(0.0), [0.0, 1.0, 0.0], "unturned, green stays green");
        close(turned(1.0 / 3.0), [0.0, 0.0, 1.0], "a third of a turn in HSV takes green to blue");
        assert_eq!(ColorBlend::of_decal(20), Some(ColorBlend::Mixed));
        assert_eq!(ColorBlend::of_decal(3), None, "a number Poiyomi draws black is none of them");
    }

    #[test]
    fn a_decal_covers_its_place_on_the_faces_it_shows_on_and_can_set_the_alpha() {
        let surface = |decal: Decal| Surface::flat([255, 0, 0]).mapped(Map::Decal0, [0, 255, 0, 255], true).with(|surface| (surface.features.decals, surface.look.decals[0]) = (1, decal));
        let place = Decal { place: [0.5, 0.0, 0.5, 0.5], centre: [0.75, 0.25], ..Look::decal() };
        let shown = |decal: Decal, uv: [f32; 2]| surface(decal).seen(&View { uv, ..View::default() })[0][1] > 0;
        // glTF's V runs down where Unity's runs up.
        assert!(shown(place, [0.75, 0.75]), "within its place");
        assert!([[0.25, 0.75], [0.75, 0.25], [0.25, 0.25]].into_iter().all(|uv| !shown(place, uv)), "and nowhere else");
        assert!(shown(Decal { tiled: 1, ..place }, [0.25, 0.25]), "a tiled one everywhere");
        assert!(shown(Decal { place: [0.5, 0.0, 0.5, 0.25], angle: std::f32::consts::PI, ..place }, [0.75, 0.6]) && !shown(Decal { place: [0.5, 0.0, 0.5, 0.25], ..place }, [0.75, 0.6]), "turned half about its centre it covers the other side");
        let seen = |faces: u32, back: bool| surface(Decal { faces, ..Look::decal() }).seen(&View { back, normals: [[if back { Vec3::NEG_Z } else { Vec3::Z }; 2]; 2], ..View::default() })[0][1] > 0;
        assert_eq!([seen(1, false), seen(1, true), seen(2, false), seen(2, true)], [true, false, false, true], "front faces alone, or back ones alone");
        let glowing = Surface::flat([0; 3]).mapped(Map::Decal0, [0, 255, 0, 255], true).with(|surface| (surface.features.decals, surface.look.decals[0]) = (1, Decal { alpha: 0.0, emission: 0.5, ..Look::decal() }));
        close(glowing.drawn(), [0.0, 0.5, 0.0], "one laid at no alpha still glows");
        let cut = |forced_opaque: u32| {
            let cutting = surface(Decal { cuts: 1, alpha: 0.0, ..Look::decal() });
            cutting.with(|surface| (surface.alpha, surface.features.cutting, surface.features.alpha, surface.look.forced_opaque) = (Alpha::Blend, 1, true, forced_opaque)).drawn()[3]
        };
        assert_eq!([cut(0), cut(1)], [0, 255], "one that sets the alpha to its own cuts the surface away, but not from a material forced opaque");
    }

    #[test]
    fn a_decal_lies_over_the_ones_before_it_where_its_symmetry_spin_and_intensity_lay_it() {
        let (red, over) = (Surface::flat([255, 0, 0]), Look::decal());
        let two = red.mapped(Map::Decal0, [0, 255, 0, 255], true).mapped(Map::Decal1, [0, 0, 255, 255], true).with(|surface| (surface.features.decals, surface.look.decals[0], surface.look.decals[1]) = (0b11, over, Decal { blend: ColorBlend::Add as u32, ..over }));
        close(two.drawn(), [0.0, 1.0, 1.0], "the second added over the first");
        let green = |decal: Decal, uv: [f32; 2], seconds: f64| red.mapped(Map::Decal0, [0, 255, 0, 255], true).with(|surface| (surface.features.decals, surface.look.decals[0]) = (1, decal)).seen(&View { uv, seconds, ..View::default() })[0];
        let place = |low: f32, wide: f32| Decal { place: [low, 0.0, wide, 1.0], centre: [low + wide * 0.5, 0.5], ..over };
        let shown = |decal: Decal, x: f32| green(decal, [x, 0.5], 0.0)[1] == 255;
        assert_eq!([0, 1, 2].map(|symmetry| shown(Decal { symmetry, ..place(0.5, 0.25) }, 0.1)), [false, false, true], "a flipped left half repeats the right one");
        assert_eq!([0, 1, 2].map(|symmetry| shown(Decal { symmetry, ..place(0.75, 0.25) }, 0.1)), [false, true, false], "a mirrored one reflects it");
        let spinning = Decal { spin: std::f32::consts::PI, centre: [0.5; 2], ..place(0.5, 0.5) };
        assert_eq!([0.0, 1.0].map(|seconds| green(spinning, [0.25, 0.5], seconds)[1]), [0, 255], "half a turn of its spin later it covers the other side");
        close(green(Decal { intensity: 0.5, ..over }, [0.5; 2], 0.0), [0.5, 0.5, 0.0], "half its intensity lays it half on");
        let bright = Surface::flat([200; 3]).mapped(Map::Decal0, [128; 4], true).with(|surface| (surface.features.decals, surface.look.decals[0]) = (1, Decal { blend: ColorBlend::Overlay as u32, opaque: 1, ..over }));
        close(bright.drawn(), [1.0 - 2.0 * (1.0 - linear(200)) * (1.0 - linear(128)); 3], "an overlay screens what is bright");
    }

    #[test]
    fn what_a_decal_cuts_from_an_alpha_tested_surface_shows_what_is_behind_it() {
        let seen = |cuts: u32| {
            let mut builder = crate::vrm::tests::Builder::figure(serde_json::json!({}));
            let position = builder.accessor("VEC3", &[-1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, -1.0, 1.0, 0.0]);
            let normal = builder.accessor("VEC3", &[0.0, 0.0, 1.0].repeat(4));
            let indices = builder.indices(&[0, 1, 2, 0, 2, 3]);
            builder.set("nodes", serde_json::json!([{ "mesh": 0, "translation": [0.0, 0.0, 0.5] }, { "mesh": 1 }]));
            builder.set("meshes", Value::from([0, 1].map(|material| serde_json::json!({ "primitives": [{ "attributes": { "POSITION": position, "NORMAL": normal }, "indices": indices, "material": material }] }))));
            builder.set("materials", serde_json::json!([{ "alphaMode": "MASK", "pbrMetallicRoughness": { "baseColorFactor": [1.0, 0.0, 0.0, 1.0] } }, { "pbrMetallicRoughness": { "baseColorFactor": [0.0, 0.0, 1.0, 1.0] } }]));
            let mut model = Model::parse(&builder.glb()).unwrap();
            let near = &mut model.materials[0];
            (near.features.decals, near.features.cutting, near.look.decals[0]) = (1, 1, Decal { cuts, alpha: 0.0, ..Look::decal() });
            model.materials.iter_mut().for_each(|material| material.features.lighting = Lighting::Flat);
            let pixels = draw(&model, &model.rest(), [32, 32], [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None], Vec3::ZERO);
            let [red, _, blue, _] = pixel(&pixels, 64, 16, 16);
            [red > blue, blue > red]
        };
        assert_eq!([seen(0), seen(1)], [[true, false], [false, true]]);
    }

    /// A blended surface of alpha 128, its layers setting the alpha as `alter` says.
    fn half_clear(alter: impl FnOnce(&mut Surface)) -> u8 {
        let surface = Surface::flat([255; 3]).with(|surface| {
            (surface.albedo[3], surface.alpha, surface.features.alpha) = (128, Alpha::Blend, true);
            alter(surface);
        });
        surface.drawn()[3]
    }

    #[track_caller]
    fn near(drawn: u8, expected: f32, why: &str) {
        assert!((drawn as f32 - expected * 255.0).abs() <= 1.0, "{why}: {drawn}, expected {}", expected * 255.0);
    }

    /// How each of Poiyomi's alpha modes, counted from one, sets an alpha by another.
    const ALPHAS: [fn(f32, f32) -> f32; 6] = [|_, by| by, |alpha, by| alpha * by, |alpha, by| alpha + by, |alpha, by| alpha - by, f32::min, f32::max];
    const HALF: f32 = 128.0 / 255.0;

    #[test]
    fn a_decal_sets_the_alpha_by_its_mode_within_its_bounds_and_mask() {
        for (mode, set) in (1..).zip(ALPHAS) {
            for alpha in [0.3, 0.7] {
                let cut = half_clear(|surface| (surface.features.decals, surface.features.cutting, surface.look.decals[0]) = (1, 1, Decal { cuts: mode, alpha, ..Look::decal() }));
                near(cut, set(HALF, alpha).clamp(0.0, 1.0), &format!("mode {mode} by {alpha}"));
            }
        }
        let elsewhere = |cut_bounds: u32| {
            half_clear(|surface| {
                (surface.features.decals, surface.features.cutting, surface.look.decals[0]) = (1, 1, Decal { cuts: 1, cut_bounds, place: [0.75, 0.75, 0.25, 0.25], ..Look::decal() });
                surface.maps.push((Map::DecalMasks, one([64, 0, 0, 0]), false));
            })
        };
        near(elsewhere(0), 0.0, "outside its bounds it covers nothing, and sets that");
        near(elsewhere(1), HALF, "unless its bounds hold it");
        near(elsewhere(2), HALF * (1.0 - 64.0 / 255.0), "or its mask, by as much as it covers");
        near(elsewhere(3), HALF, "or both");
    }

    #[test]
    fn an_alpha_mask_sets_the_alpha_by_its_mode_strength_value_and_inversion() {
        let masked = |alter: &dyn Fn(&mut Look)| {
            half_clear(|surface| {
                (surface.look.alpha_mask, surface.look.alpha_mask_strength) = (1, 1.0);
                surface.maps.push((Map::Masks, one([255, 255, 102, 255]), false));
                alter(&mut surface.look);
            })
        };
        for (mode, set) in (1..=4).zip(ALPHAS) {
            near(masked(&|look| look.alpha_mask = mode), set(HALF, 0.4).clamp(0.0, 1.0), &format!("mode {mode}"));
        }
        near(masked(&|look| look.alpha_mask_strength = 0.5), 0.2, "half its strength");
        near(masked(&|look| look.alpha_mask_value = 0.1), 0.5, "raised by its value");
        near(masked(&|look| look.alpha_mask_inverted = 1), 0.6, "inverted");
        near(masked(&|look| (look.alpha_mask_inverted, look.alpha_mask_value) = (1, 0.1)), 0.7, "and raised by its value then too");
    }

    #[test]
    fn dithering_wears_away_what_is_partly_clear() {
        let dithered = |bias: f32| half_clear(|surface| (surface.look.dithered, surface.look.dither_gradient, surface.look.dither_bias) = (1, 1.0, bias));
        // The pixel read is first in its 8 by 8 of thresholds.
        near(dithered(0.0), HALF - (1.0 - HALF) / 64.0, "by its pixel's threshold");
        near(dithered(0.5), HALF + (0.5 - 1.0 / 64.0) * (1.0 - HALF), "less its bias");
    }

    #[test]
    fn a_blended_material_draws_by_its_factors_and_scales_its_own_colour_where_they_do_not() {
        let drawn = |blend: (BlendFactor, BlendFactor), premultiplied: u32| {
            Surface::flat([255; 3]).with(|surface| (surface.albedo[3], surface.alpha, surface.blend, surface.look.premultiplied) = (128, Alpha::Blend, blend, premultiplied)).drawn()
        };
        close(drawn((BlendFactor::SrcAlpha, BlendFactor::OneMinusSrcAlpha), 0), [HALF; 3], "its alpha scales its colour");
        close(drawn((BlendFactor::One, BlendFactor::One), 0), [1.0; 3], "added whole");
        close(drawn((BlendFactor::One, BlendFactor::OneMinusSrcAlpha), 1), [HALF; 3], "scaled before a blend that adds it whole");
        close(drawn((BlendFactor::Zero, BlendFactor::One), 0), [0.0; 3], "or not at all");
    }

    #[test]
    fn a_colour_is_adjusted_each_way_under_its_own_channel_of_the_mask() {
        let brown = light(BROWN);
        let [r, g, b] = brown;
        let grey = r * 0.3 + g * 0.59 + b * 0.11;
        let turn = |shift: f32, space: f32, select: f32| Hue { shift, space, select, ..Hue::default() };
        let third = 1.0 / 3.0;
        let cases: [(&str, usize, &dyn Fn(&mut Look), [f32; 3]); 9] = [
            ("gamma", 3, &|look| look.gamma = 0.5, brown.map(f32::sqrt)),
            ("saturation scaled", 0, &|look| look.saturation = 0.5, brown.map(|value| r - (r - value) * 0.5)),
            ("greyed", 2, &|look| look.greyed = 1.0, [grey; 3]),
            ("brightness", 1, &|look| look.brightness = 0.5, brown.map(|value| value * 1.5)),
            ("a third of a turn in HSV", 0, &|look| (look.hued, look.hue) = (1, turn(third, 1.0, 1.0)), [b, r, g]),
            ("a third of a turn about the greys", 0, &|look| (look.hued, look.hue) = (1, turn(std::f32::consts::TAU * third, 2.0, 1.0)), [b, r, g]),
            ("half a turn in OKLab", 0, &|look| (look.hued, look.hue) = (1, turn(0.5, 0.0, 1.0)), [0.0, 0.11301, 0.20684]),
            ("the hue OKLab starts from", 0, &|look| (look.hued, look.hue) = (1, turn(0.0, 0.0, 0.0)), [0.21255, 0.04242, 0.08441]),
            ("a quarter past it", 0, &|look| (look.hued, look.hue) = (1, turn(0.25, 0.0, 0.0)), [0.14302, 0.0817, 0.0]),
        ];
        let adjusted = |mask: [u8; 4], alter: &dyn Fn(&mut Look)| {
            Surface::flat(BROWN).mapped(Map::Adjust, mask, false).with(|surface| {
                surface.features.adjust = true;
                alter(&mut surface.look);
            }).drawn()
        };
        for (what, channel, alter, expected) in cases {
            let alone: [u8; 4] = std::array::from_fn(|at| if at == channel { 255 } else { 0 });
            close(adjusted(alone, alter), expected, what);
            close(adjusted(alone.map(|share| 255 - share), alter), brown, &format!("{what}, masked"));
        }
        close(adjusted([170, 0, 0, 0], &|look| (look.hued, look.hue) = (2, turn(2.0 * third, 1.0, 1.0))), [b, r, g], "a hue the mask offsets turns by a third less where it covers two thirds");
    }

    #[test]
    fn a_matcap_lies_over_the_surface_by_each_of_its_blends() {
        const CYAN: [f32; 3] = [0.1, 0.8, 0.6];
        let under = light(BROWN);
        let drawn = |alter: &dyn Fn(&mut Matcap), normal: [f32; 3]| {
            let surface = Surface::flat(BROWN).with(|surface| {
                (surface.features.matcaps, surface.alpha) = (1, Alpha::Blend);
                let matcap = &mut surface.look.matcaps[0];
                (matcap.on, matcap.color) = (1, [CYAN[0], CYAN[1], CYAN[2], 1.0]);
                alter(matcap);
            });
            surface.seen(&facing(normal, normal))[0]
        };
        let laid = |blended: fn(f32, f32) -> f32| -> [f32; 3] { std::array::from_fn(|k| blended(under[k], CYAN[k])) };
        let front = [0.0, 0.0, 1.0];
        let cases: [(&str, &dyn Fn(&mut Matcap), fn(f32, f32) -> f32); 9] = [
            ("replace", &|matcap| matcap.replace = 0.5, |under, over| (under + over) * 0.5),
            ("multiply", &|matcap| matcap.multiply = 1.0, |under, over| under * over),
            ("add", &|matcap| matcap.add = 0.5, |under, over| under + over * 0.5),
            ("screen", &|matcap| matcap.screen = 1.0, |under, over| under + over - under * over),
            ("mixed", &|matcap| matcap.mixed = 1.0, |under, over| under + under * over),
            ("intensity", &|matcap| (matcap.add, matcap.intensity) = (1.0, 0.5), |under, over| under + over * 0.5),
            ("the surface's colour mixed in", &|matcap| (matcap.replace, matcap.base_mix) = (1.0, 1.0), |under, over| under * over),
            ("added to the light", &|matcap| matcap.light_add = 0.5, |under, over| under + over * 0.5),
            ("emission", &|matcap| matcap.emission = 0.25, |under, over| under + over * 0.25),
        ];
        for (what, alter, blended) in cases {
            close(drawn(alter, front), laid(blended), what);
        }
        let shaded = |matcap: &mut Matcap| (matcap.replace, matcap.light_mask) = (1.0, 1.0);
        close(drawn(&shaded, TOWARD), CYAN, "one the light masks covers what is lit");
        close(drawn(&shaded, AWAY), under, "and nothing in shade");
        let circled = |matcap: &mut Matcap| (matcap.replace, matcap.circled, matcap.circle_border, matcap.circle_blur) = (1.0, 1, 0.2, 0.1);
        close(drawn(&circled, front), CYAN, "one in a circle covers its middle");
        close(drawn(&circled, [0.8, 0.0, 0.6]), under, "and nothing past its border");
        let clear = |share: f32| drawn(&|matcap| (matcap.color[3], matcap.alpha_override) = (0.5, share), front)[3];
        near(clear(0.0), 1.0, "its alpha leaves the surface's");
        near(clear(1.0), 0.5, "but where it overrides it");
    }

    /// A material's emission through its own map, or with none whole, by its mask, hue and theme colour.
    #[test]
    fn emission_glows_unlit_through_its_map_and_mask_and_turns_by_its_hue() {
        let surface = |emission: Emission| Surface::flat([0; 3]).with(|surface| (surface.features.emissions, surface.look.emissions[0]) = (1, emission));
        let red = Emission { color: [1.0, 0.0, 0.0, 0.5], on: 1, ..Look::plain().emissions[0] };
        close(surface(red).drawn(), [0.5, 0.0, 0.0], "with no map it glows whole");
        close(surface(red).mapped(Map::Emission0, [128, 255, 255, 255], true).drawn(), [0.5 * linear(128), 0.0, 0.0], "its map scales it in linear light");
        close(surface(red).mapped(Map::EmissionMasks, [128, 0, 0, 0], false).drawn(), [0.5 * 128.0 / 255.0, 0.0, 0.0], "its mask by its bytes, in its slot's channel alone");
        let hue = Hue { shift: 1.0 / 3.0, space: 1.0, select: 1.0, ..Hue::default() };
        close(surface(Emission { hued: 1, hue, ..red }).drawn(), [0.0, 0.5, 0.0], "a third of a turn takes red to green");
        let animated = surface(Emission { hued: 1, hue: Hue { shift: 0.0, speed: 1.0, ..hue }, ..red });
        let masked = |lighting: Lighting| surface(Emission { hued: 1, hue, ..red }).mapped(Map::Adjust, [0, 255, 255, 255], false).with(|surface| (surface.features.adjust, surface.features.lighting) = (true, lighting)).drawn();
        close(masked(Lighting::Flat), [0.0, 0.5, 0.0], "whatever the mask of the colour adjustments");
        close(masked(Lighting::ToonStandard), [0.5, 0.0, 0.0], "but for Toon Standard, whose one mask covers every hue shift");
        close(animated.seen(&View { seconds: LATER, ..View::default() })[0], [0.0, 0.5, 0.0], "as does a speed of one in a third of twenty seconds");
        let replacing = Surface::flat([0, 0, 255]).with(|surface| (surface.features.emissions, surface.look.emissions[0]) = (1, Emission { replace: 1.0, color: [1.0, 0.0, 0.0, 1.0], ..red }));
        assert_eq!(replacing.drawn(), [255, 0, 0, 255], "one that replaces the lit colour takes its place");
    }

    #[test]
    fn an_emission_follows_each_of_its_settings() {
        let red = Emission { color: [1.0, 0.0, 0.0, 0.5], on: 1, ..Look::plain().emissions[0] };
        let drawn = |map: Image, seconds: f64, emission: Emission, scale: f32| {
            Surface::flat(BROWN).with(|surface| {
                (surface.features.emissions, surface.look.emissions[0], surface.look.emission_scale) = (1, emission, scale);
                surface.maps.push((Map::Emission0, map, true));
            }).seen(&View { seconds, uv: [0.25, 0.5], ..View::default() })[0]
        };
        let [r, g, b] = light(BROWN);
        let white = one([255; 4]);
        close(drawn(white.clone(), 0.0, Emission { base_mix: 1.0, ..red }, 1.0), [r * 1.5, g, b], "tinted by the surface");
        close(drawn(white.clone(), 0.0, red, 0.5), [r + 0.25, g, b], "scaled with the rest of the glow");
        close(drawn(white, 0.0, Emission { color: [1.0, 0.0, 0.0, -0.5], ..red }, 1.0), [r, g, b], "one of negative strength takes nothing away");
        let faint = one([255, 255, 255, 128]);
        close(drawn(faint.clone(), 0.0, red, 1.0), [r + 0.5 * HALF, g, b], "by its map's alpha");
        close(drawn(faint, 0.0, Emission { opaque: 1, ..red }, 1.0), [r + 0.5, g, b], "unless it is ignored");
        let panned = Emission { pan: [0.5, 0.0], ..red };
        close(drawn(halved(), 0.0, panned, 1.0), [r, g, b], "dark where its map is");
        close(drawn(halved(), 20.0, panned, 1.0), [r + 0.5, g, b], "until its pan moves it");
        close(drawn(halved(), 0.0, Emission { centre_out: 1, st: [0.75, 0.75, 0.0, 0.0], ..red }, 1.0), [r + 0.5, g, b], "a ring from its centre reads the map by how far the surface faces the view");
    }

    #[test]
    fn post_processing_scales_the_light_then_the_lit_colour_and_leaves_the_glow() {
        let plain = Look::plain().post;
        let [r, g, b] = light(BROWN);
        let drawn = |post: look::Post| {
            Surface::flat(BROWN).with(|surface| {
                (surface.features.emissions, surface.look.emissions[0]) = (1, Emission { color: [0.0, 0.0, 1.0, 0.25], on: 1, ..Look::plain().emissions[0] });
                (surface.features.post, surface.look.post) = (true, post);
            }).drawn()
        };
        let glowing = |[r, g, b]: [f32; 3]| [r, g, b + 0.25];
        let grey = r * 0.3 + g * 0.59 + b * 0.11;
        let curve = |v: f32| linear((v * 255.0).round() as u8);
        for (post, lit, why) in [
            (plain, [r, g, b], "nothing set"),
            (look::Post { light_scale: 0.5, ..plain }, [r * 0.5, g * 0.5, b * 0.5], "the light halved"),
            (look::Post { light_add: 1.0, ..plain }, [r * 2.0, g * 2.0, b * 2.0], "light added"),
            (look::Post { light_scale: 0.5, light_add: 1.0, ..plain }, [r * 1.5, g * 1.5, b * 1.5], "after the scale"),
            (look::Post { light_add: -2.0, ..plain }, [0.0; 3], "down to none"),
            (look::Post { color_scale: 0.5, ..plain }, [r * 0.5, g * 0.5, b * 0.5], "the colour halved"),
            (look::Post { hue: Hue { shift: 1.0 / 3.0, space: 1.0, select: 1.0, ..Hue::default() }, tint: [1.0, 0.5, 1.0, 1.0], ..plain }, [b, r * 0.5, g], "the hue turned, then tinted"),
            (look::Post { saturation: 0.0, ..plain }, [grey; 3], "greyed"),
            (look::Post { hdr: 1.0, ..plain }, [curve(r), curve(g), curve(b)], "put through the sRGB curve"),
            (look::Post { contrast: 0.5, ..plain }, [r, g, b].map(|v| 0.25 + v * 0.5), "drawn toward the middle"),
            (look::Post { brightness: 2.0, lightness: 0.1, contrast: 0.5, ..plain }, [r, g, b].map(|v| 0.6 + v), "brightened after it, then lightened"),
        ] {
            close(drawn(post), glowing(lit), why);
        }
        let shadow = Multilayer { first: [1.0; 4], borders: [2.0, 2.0, 2.0, 0.0], strength: 1.0, ..Multilayer::default() };
        let ambient = ((Lights::PAGE.sky + Lights::PAGE.ground) * 0.5).to_array();
        let shaded = Surface::flat(BROWN).with(|surface| {
            (surface.features.lighting, surface.look.multilayer) = (Lighting::Multilayer, shadow);
            (surface.look.post.light_scale, surface.look.post.light_add) = (0.5, 0.25);
        });
        close(shaded.drawn(), std::array::from_fn(|k| [r, g, b][k] * (ambient[k].min(1.0) * 0.5 + 0.25)), "the light in shadow as the light on it");
        let turned = |post: look::Post| Surface::lit(BROWN).with(|surface| (surface.features.lighting, surface.look.post) = (Lighting::Lambert, post)).seen(&facing([0.0, 0.0, 1.0], AWAY))[1];
        let (key, dark) = (Lights::PAGE.key_color.to_array(), look::Post { light_scale: 0.0, light_add: 0.1, ..plain });
        close(turned(dark), [r * 0.1, g * 0.1, b * 0.1], "the ambient light alone where the surface turns from the key");
        let toward = Surface::lit(BROWN).with(|surface| (surface.features.lighting, surface.look.post) = (Lighting::Lambert, look::Post { light_scale: 0.5, ..plain })).seen(&facing([0.0, 0.0, 1.0], TOWARD))[1];
        close(toward, std::array::from_fn(|k| [r, g, b][k] * 0.5 * (key[k] + ambient[k])), "and the key's with it where it faces the light");
    }

    /// A third of the twenty seconds a hue shifting at a speed of one turns once in.
    const LATER: f64 = 20.0 / 3.0;

    #[test]
    fn a_theme_colours_offsets_recolour_what_is_drawn_in_it() {
        let theme = Theme { hsv: [0.0, 1.0, 0.5, 2.0], ..Theme::default() };
        let glowing = |theme: Theme| Surface::flat([0; 3]).with(|surface| {
            (surface.features.emissions, surface.look.emissions[0]) = (1, Emission { color: [0.0, 0.0, 0.0, 1.0], on: 1, theme: 3, ..surface.look.emissions[0] });
            surface.look.themes[2] = theme;
        });
        let third = 1.0 / 3.0;
        for (theme, expected, why) in [
            (theme, [1.0, 0.0, 0.0], "its own colour at its exposure"),
            (Theme { saturation: -1.0, ..theme }, [1.0; 3], "its saturation taken to nothing"),
            (Theme { value: -0.5, ..theme }, [0.0; 3], "its value taken down by its own"),
            (Theme { hue: third, ..theme }, [0.0, 1.0, 0.0], "a third of a turn of its hue"),
        ] {
            close(glowing(theme).drawn(), expected, why);
        }
        close(glowing(Theme { speed: 1.0, ..theme }).seen(&View { seconds: LATER, ..View::default() })[0], [0.0, 1.0, 0.0], "a hue speed of one, a third of twenty seconds on");
        let matcap = Surface::flat([255, 0, 0]).with(|surface| {
            (surface.features.matcaps, surface.look.matcaps[0]) = (1, Matcap { on: 1, replace: 1.0, theme: 2, ..surface.look.matcaps[0] });
            surface.look.themes[1] = Theme { hsv: [0.0, 1.0, 1.0, 1.0], hue: 2.0 * third, ..Theme::default() };
        });
        close(matcap.drawn(), [0.0, 0.0, 1.0], "a matcap takes them as an emission does");
    }

    /// An image of `side` texels, red over its top half, blue over its lower right and green over its lower left.
    fn quartered(side: u32) -> Image {
        let rgba = (0..side * side).flat_map(|at| match (at % side, at / side) {
            (_, row) if row < side / 2 => [255, 0, 0, 255],
            (column, _) if column >= side / 2 => [0, 0, 255, 255],
            _ => [0, 255, 0, 255],
        }).collect();
        Image { width: side, height: side, rgba }
    }

    /// Poiyomi's reflection matcap reads the view reflected in Unity's axes, these mirrored through X: a surface turned
    /// right reflects the view right here, which is left there.
    #[test]
    fn a_matcap_shows_the_part_of_it_the_normal_or_the_reflected_view_turns_to() {
        let surface = |matcap: Matcap| Surface::flat([128; 3]).with(|surface| {
            (surface.features.matcaps, surface.matcaps) = (0b100, vec![quartered(256)]);
            surface.look.matcaps[2] = Matcap { on: 1, texture: 0, replace: 1.0, ..matcap };
        });
        let plain = Look::plain().matcaps[0];
        let (red, green, blue) = ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]);
        let [up, right] = surface(plain).seen(&facing([0.0, 0.7, 0.7], [0.7, -0.3, 0.65]));
        close(up, red, "a normal turned up takes its top");
        close(right, blue, "one turned right its lower right");
        let [up, right] = surface(Matcap { reflection: 1, ..plain }).seen(&facing([0.0, 0.38, 0.92], [0.3, -0.2, 0.93]));
        close(up, red, "a normal turned up reflects into its top");
        close(right, green, "one turned right into its lower left");
        let [up, _] = surface(Matcap { rotation: 1.0, ..plain }).seen(&facing([0.4, 0.6, 0.7], [0.0, 0.0, 1.0]));
        close(up, green, "a rotation of one turns it half round");
        let hued = surface(Matcap { hued: 1, hue: Hue { shift: 1.0 / 3.0, space: 1.0, select: 1.0, ..Hue::default() }, ..plain }).seen(&facing([0.0, 0.7, 0.7], [0.0, 0.0, 1.0]));
        close(hued[0], green, "and its hue turns");
    }

    #[test]
    fn a_matcaps_mask_covers_by_its_bytes() {
        let surface = Surface::flat([0; 3]).with(|surface| (surface.features.matcaps, surface.look.matcaps[0]) = (1, Matcap { on: 1, replace: 1.0, ..surface.look.matcaps[0] }));
        close(surface.drawn(), [1.0; 3], "a matcap of no texture draws white");
        close(surface.mapped(Map::MatcapMasks, [128, 255, 255, 255], false).drawn(), [128.0 / 255.0; 3], "a mask of 128 lays it half on");
    }

    mod heard_test {
        use avatar_core::audio_link::poiyomi::{texel, Band, CenterOut, Emission, Matcap, Term, Terms};
        use avatar_core::audio_link::{FILTERED, TEXELS, VU, WIDTH};

        pub fn terms(emission: Option<Emission>, matcaps: [Option<Matcap>; 4]) -> Terms {
            let smoothing = [0.0, 0.5, 0.0, 0.25];
            Terms { anim_toggle: 1.0, anim_toggle_property: "_AudioLinkAnimToggle".into(), smoothing, texels: [Band::Bass, Band::LowMid, Band::HighMid, Band::Treble, Band::Volume].map(|band| texel(band, smoothing.get(band as usize).copied().unwrap_or(0.0))), overrides: None, emissions: std::array::from_fn(|_| emission.clone()), matcaps }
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

    /// What `alter`'s part of a black surface glows, white, while a world sends AudioLink's texture `sent`, or none.
    fn glowed(terms: &avatar_core::audio_link::poiyomi::Terms, sent: Option<&[f32; avatar_core::audio_link::TEXELS]>, alter: impl FnOnce(&mut Surface)) -> f32 {
        let surface = Surface::flat([0; 3]).with(|surface| {
            (surface.features.audio_link, surface.look.heard) = (true, crate::vrm::material_records::heard(terms));
            alter(surface);
        });
        linear(surface.seen(&View { heard: sent, ..View::default() })[0][0])
    }

    fn glow_at(strength: f32) -> impl Fn(&mut Surface) {
        move |surface| (surface.features.emissions, surface.look.emissions[0]) = (1, Emission { color: [1.0, 1.0, 1.0, strength], on: 1, ..surface.look.emissions[0] })
    }

    /// The first emission's strength drawn as avatar-core's `Terms::emission_strength` computes it from the texture a
    /// world sends, the levels through each band's smoothing; as saved while the anim toggle is off or no world sends one;
    /// from the overrides, the volume silent, where it overrides them and no world sends one.
    #[test]
    fn audio_link_moves_the_first_emissions_strength_as_avatar_core_computes_it() {
        use avatar_core::audio_link::poiyomi::{Emission, Terms};
        let texture = heard_test::texture();
        let strength = 0.2;
        let terms = heard_test::terms(Some(heard_test::emission()), Default::default());
        let drawn = |terms: &Terms, sent: bool| glowed(terms, sent.then_some(&*texture), glow_at(strength));
        let near = |drawn: f32, expected: f32, why: &str| assert!((drawn - expected).abs() < 0.01, "{why}: drawn {drawn}, expected {expected}");
        let expected = terms.emission_strength(0, Some(&texture), 1.0, strength, 1.0);
        assert!((expected - strength).abs() > 0.2, "the texture moves the strength: {expected}");
        near(drawn(&terms, true), expected, "heard");
        near(drawn(&Terms { anim_toggle: 0.0, ..terms.clone() }, true), strength, "the anim toggle off keeps the saved strength");
        near(drawn(&terms, false), strength, "as does no world sending AudioLink");
        let overridden = Terms { overrides: Some([0.3, 0.9, 0.0, 0.0]), ..heard_test::terms(Some(Emission { center_out: None, ..heard_test::emission() }), Default::default()) };
        near(drawn(&overridden, false), overridden.emission_strength(0, None, 1.0, strength, 1.0), "with no world sending AudioLink the overrides are the levels, the volume silent");
        near(drawn(&overridden, true), overridden.emission_strength(0, Some(&texture), 1.0, strength, 1.0), "a world sending AudioLink overrides the overrides");
    }

    /// Silent overrides put out the second emission alone, whose terms multiply it by nothing.
    #[test]
    fn audio_link_moves_each_emission_by_its_own_terms() {
        use avatar_core::audio_link::poiyomi::{Band, Emission, Terms};
        let mut terms = Terms { overrides: Some([0.0; 4]), ..heard_test::terms(None, Default::default()) };
        terms.emissions[1] = Some(Emission { add: None, multiply: heard_test::term(Band::Bass, [0.0, 1.0]), center_out: None });
        let lit = |slot: usize| glowed(&terms, None, |surface| {
            surface.features.emissions = 0b11;
            surface.look.emissions[slot] = look::Emission { color: [1.0, 1.0, 1.0, 0.5], on: 1, ..surface.look.emissions[slot] };
        });
        assert!((lit(0) - 0.5).abs() < 0.01 && lit(1) == 0.0, "{} {}", lit(0), lit(1));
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
            let center_out = Some(CenterOut { band: Band::LowMid, range: [0.0, 1.0], size: 0.0, duration });
            glowed(&heard_test::terms(Some(Emission { add: None, multiply: None, center_out }), Default::default()), Some(&texture), glow_at(0.0))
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
            glowed(terms, Some(&texture), |surface| {
                surface.features.matcaps = 0b100;
                surface.look.matcaps[2] = look::Matcap { on: 1, color: [1.0, 1.0, 1.0, alpha], intensity, emission, ..surface.look.matcaps[2] };
            })
        };
        let expected = |terms: &Terms| {
            let levels = terms.levels(Some(&texture), terms.anim_toggle).unwrap_or_default();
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
    fn a_flat_material_draws_its_albedo_between_its_lights_floor_and_cap_whichever_way_it_faces() {
        let flat = |floor: f32, cap: f32| Surface::flat(BROWN).with(|surface| (surface.look.light_floor, surface.look.light_cap) = (floor, cap)).seen(&facing(TOWARD, AWAY));
        let whole = Lights::PAGE.key_color + (Lights::PAGE.sky + Lights::PAGE.ground) * 0.5;
        for (floor, cap) in [(0.0, f32::MAX), (0.0, 0.5), (1.2, f32::MAX)] {
            let [toward, away] = flat(floor, cap);
            assert_eq!(toward, away);
            close(toward, by(light(BROWN), whole.to_array().map(|light| light.clamp(floor, cap))), &format!("from {floor} to {cap}"));
        }
        let under = |alter: &dyn Fn(&mut Look)| Surface::flat(BROWN).with(|surface| {
            (surface.look.light_floor, surface.look.light_cap) = (0.0, f32::MAX);
            alter(&mut surface.look);
        }).drawn();
        let luminance = Vec3::new(0.299, 0.587, 0.114);
        close(under(&|look| look.monochrome = 1.0), light(BROWN).map(|value| value * whole.dot(luminance)), "greyed");
        close(under(&|look| look.unlit = 1.0), light(BROWN), "or taken to white");
        let ambient = (Lights::PAGE.sky + Lights::PAGE.ground) * 0.5;
        let (dim, bright) = (ambient.dot(luminance), whole.dot(luminance));
        close(under(&|look| look.weighed = 1), by(light(BROWN), ((ambient + whole) * (dim * dim + bright * bright) / (dim + bright).powi(2)).to_array()), "Poiyomi weighs the ambient light and the whole by their luminance");
        let [toward, away] = Surface::lit(BROWN).seen(&facing(TOWARD, AWAY));
        assert!(toward[0] > away[0] + 40, "a lit material is shaded by its lights' angles: {toward:?} {away:?}");
    }

    #[test]
    fn a_shadowed_flat_material_takes_its_shade_colour_turned_from_the_key_light() {
        let shadow = Shadow { color: [0.5, 0.25, 1.0, 1.0], st: look::PLAIN_ST, second_st: look::PLAIN_ST, border: 0.5, blur: 0.1, strength: 1.0, normal: 1.0, on: 1, ..Shadow::default() };
        let surface = Surface::flat(BROWN).with(|surface| (surface.features.shadow, surface.look.shadow) = (true, shadow));
        let shaded = |surface: &Surface| surface.seen(&facing(TOWARD, AWAY));
        const NONE: [u8; 4] = [0; 4];
        let plain = surface.mapped(Map::Shade, NONE, true);
        let tinted = by(light(BROWN), [0.5, 0.25, 1.0]);
        let [lit, dark] = shaded(&plain);
        close(lit, light(BROWN), "the side facing the key light draws the albedo");
        close(dark, tinted, "the side turned from it, with no shade texture, the albedo tinted");
        let [_, textured] = shaded(&surface.mapped(Map::Shade, [40, 40, 20, 255], true));
        close(textured, by(light([40, 40, 20]), [0.5, 0.25, 1.0]), "or its shade texture tinted");
        let [_, brighter] = shaded(&surface.mapped(Map::Shade, [255; 4], true));
        close(brighter, [light(BROWN)[0], light(BROWN)[1], light(BROWN)[2]], "never brighter than the albedo");
        let darkened = |alter: &dyn Fn(&mut Shadow)| shaded(&plain.with(|surface| alter(&mut surface.look.shadow)))[1];
        close(darkened(&|shadow| shadow.main = 1.0), by(tinted, light(BROWN)), "tinted by the albedo again as far as it says");
        close(darkened(&|shadow| (shadow.edge, shadow.edge_range) = ([1.0, 0.0, 0.0, 0.0], 1.0)), {
            let turn = (0.5 + 0.5 * Vec3::from(AWAY).normalize().dot(Vec3::from(TOWARD).normalize())) / 0.55;
            [tinted[0] + (light(BROWN)[0] - tinted[0]) * turn, tinted[1], tinted[2]]
        }, "its border's colour gives back the albedo across the widened border");
        let second = plain.mapped(Map::SecondShade, NONE, true).with(|surface| {
            surface.features.second_shadow = true;
            (surface.look.shadow.second, surface.look.shadow.second_border, surface.look.shadow.second_blur) = ([0.1, 0.1, 0.1, 1.0], 0.5, 0.1);
        });
        close(shaded(&second)[1], light(BROWN).map(|channel| channel * 0.1), "past a second border, its second shade");
        let half = plain.mapped(Map::Masks, [255, 255, 255, 128], false);
        close(shaded(&half)[1], std::array::from_fn(|k| light(BROWN)[k] + (tinted[k] - light(BROWN)[k]) * 128.0 / 255.0), "its strength mask takes it that far");
        const DECAL: [u8; 3] = [128, 230, 128];
        let laid = plain.mapped(Map::Decal0, [128, 230, 128, 255], true).with(|surface| (surface.features.decals, surface.look.decals[0]) = (1, Look::decal()));
        let [lit, dark] = shaded(&laid);
        close(lit, light(DECAL), "a layer lies over the albedo");
        close(dark, by(light(DECAL), [0.5, 0.25, 1.0]), "and is shaded with it");
    }

    #[test]
    fn a_multilayer_material_turns_from_the_key_light_to_its_tint_by_its_shadow_strength() {
        let plain = Multilayer { first: [0.5, 0.25, 1.0, 1.0], borders: [0.5; 4], blurs: [0.1, 0.3, 0.1, 0.0], ignore_ambient: 1.0, strength: 1.0, nonlinear: 1, ..Multilayer::default() };
        let drawn = |shadow: Multilayer| {
            let surface = Surface::flat(BROWN).with(|surface| (surface.features.lighting, surface.look.multilayer) = (Lighting::Multilayer, shadow));
            surface.seen(&facing(TOWARD, AWAY))
        };
        let lit_by = |light: [f32; 3]| by(BROWN.map(linear), light);
        let dark = |shadow: Multilayer, expected: [f32; 3], why: &str| close(drawn(shadow)[1], lit_by(expected), why);
        close(drawn(plain)[0], light(BROWN), "the side facing the key light draws the albedo under the capped light");
        dark(plain, [0.5, 0.25, 1.0], "the side turned from it draws the albedo lit by the tint");
        dark(Multilayer { strength: 0.5, ..plain }, [0.75, 0.625, 1.0], "shadow strength takes the tint that far");
        dark(Multilayer { second: [1.0, 0.0, 0.5, 0.5], ..plain }, [0.75, 0.125, 0.75], "past its border a deeper layer takes the tint by its weight");
        dark(Multilayer { main: 1.0, ..plain }, by(light(BROWN), [0.5, 0.25, 1.0]), "base colour blend tints the shadow by the albedo");
        let toward = (0.5 + 0.5 * Vec3::from(AWAY).normalize().dot(Vec3::from(TOWARD).normalize())) / 0.55;
        dark(Multilayer { edge: [1.0, 0.0, 0.0, 0.0], edge_range: 1.0, ..plain }, [0.5 + 0.5 * toward * toward * (3.0 - 2.0 * toward), 0.25, 1.0], "the border colour lifts the tint towards white across the widened border");
        dark(Multilayer { nonlinear: 0, ..plain }, [0.5, 0.25, 1.0], "a linear border reaches the same end");
        let (low, narrow) = ([0.25, 0.5, 0.5, 0.5], [0.02, 0.3, 0.1, 0.0]);
        dark(Multilayer { eased: 1, borders: low, blurs: narrow, ..plain }, [0.5, 0.25, 1.0], "an eased light map falls below a border");
        dark(Multilayer { borders: low, blurs: narrow, ..plain }, [1.0; 3], "the half-Lambert term clears");
        dark(Multilayer { third: [0.0, 1.0, 0.0, 1.0], ..plain }, [0.0, 1.0, 0.0], "the third layer takes the tint past its border");
        dark(Multilayer { second: [1.0, 0.0, 0.5, 1.0], borders: [0.5, 0.1, 0.5, 0.5], blurs: [0.1, 0.02, 0.1, 0.0], ..plain }, [0.5, 0.25, 1.0], "a deeper layer short of its own border leaves the tint");
        let ambient = ((Lights::PAGE.sky + Lights::PAGE.ground) * 0.5).to_array();
        dark(Multilayer { ignore_ambient: 0.0, ..plain }, by([0.5, 0.25, 1.0], ambient), "a shadow ignoring no ambient light is lit by it");
        let shade = by([0.5, 0.25, 1.0], ambient);
        dark(Multilayer { ignore_ambient: 0.0, environment: 1.0, ..plain }, std::array::from_fn(|k| shade[k] + (1.0 - shade[k]) * ambient[k]), "env strength moves the shadow towards the light by the ambient light");
    }

    #[test]
    fn a_rim_shade_darkens_the_surface_turning_from_the_view() {
        let shade = LilRim { shade: [1.0, 0.25, 0.0, 1.0], shade_border: 0.5, shade_blur: 0.8, shade_power: 1.0, shade_normal: 1.0, ..LilRim::default() };
        let flat = Surface::flat(BROWN);
        let shaded = |shade: LilRim| flat.with(|surface| (surface.features.rim_shade, surface.look.lil_rim) = (true, shade));
        let drawn = |shade: LilRim| shaded(shade).seen(&facing([0.0, 0.0, 1.0], [1.0, 0.0, 0.5]));
        let plain = flat.drawn();
        let [square, part] = drawn(shade);
        assert_eq!(square, plain, "a surface square to the view takes no rim shade");
        assert!(part[0] == plain[0] && part[1] + 20 < plain[1] && part[2] + 10 < plain[2] && part[2] > 0, "a surface part of the way across the band is multiplied part of the way to the rim shade's colour: {part:?} under {plain:?}");
        let between = |pixel: [u8; 4], why: &str| assert!(pixel[0] == plain[0] && pixel[1] > part[1] + 5 && pixel[1] + 5 < plain[1], "{why}: {pixel:?} between {part:?} and {plain:?}");
        between(drawn(LilRim { shade_power: 2.0, ..shade })[1], "a higher power lowers the fresnel term and so darkens less");
        between(drawn(LilRim { shade: [1.0, 0.25, 0.0, 0.5], ..shade })[1], "half its strength darkens half as far");
        assert_eq!(drawn(LilRim { shade_border: 1.0, shade_blur: 0.0, ..shade })[1], plain, "a band no turn reaches leaves it as it was");
        close(drawn(LilRim { shade_border: 0.0, shade_blur: 0.0, ..shade })[1], by(light(BROWN), [1.0, 0.25, 0.0]), "past the band the colour is multiplied by the rim shade's whole");
        let [_, behind] = shaded(shade).seen(&View { back: true, ..facing([0.0, 0.0, -1.0], [-1.0, 0.0, -0.5]) });
        assert!(behind[1] + 20 < plain[1], "a back face turning from the view is darkened too: {behind:?} under {plain:?}");
    }

    #[test]
    fn a_liltoon_rim_brightens_the_surface_turning_from_the_view() {
        let flat = Surface::flat(BROWN);
        let plain = flat.drawn();
        let rim = LilRim { color: [0.0, 0.0, 1.0, 1.0], st: look::PLAIN_ST, border: 0.5, blur: 0.1, power: 1.0, lit: 1.0, ..LilRim::default() };
        let rimmed = |rim: LilRim| flat.with(|surface| (surface.features.lil_rim, surface.look.lil_rim) = (true, rim));
        let view = facing([0.0, 0.0, 1.0], [1.0, 0.0, 0.15]);
        let [square, grazing] = rimmed(rim).seen(&view);
        assert_eq!(square, plain, "a surface square to the view takes no rim");
        assert!(grazing[2] > plain[2] + 100 && grazing[..2] == plain[..2], "the grazing surface adds the rim's colour: {grazing:?} over {plain:?}");
        let tinted = |blue: u8| rimmed(rim).mapped(Map::Rim0, [255, 255, blue, 255], true).seen(&view)[1];
        assert_eq!(tinted(0), plain, "a rim texture without the rim's colour takes the rim away");
        let half = tinted(128);
        assert!(half[2] > plain[2] + 20 && half[2] + 20 < grazing[2], "one of part of it adds that part: {half:?} between {plain:?} and {grazing:?}");
        let behind = View { back: true, ..facing([0.0, 0.0, -1.0], [-1.0, 0.0, -0.15]) };
        assert_eq!(rimmed(rim).seen(&behind)[1], plain, "a rim hidden on back faces leaves a grazing one as it was");
        let [_, shown] = rimmed(LilRim { backface: 1, ..rim }).seen(&behind);
        assert!(shown[2] > plain[2] + 100 && shown[..2] == plain[..2], "one drawn on back faces adds its colour there: {shown:?} over {plain:?}");
    }

    #[test]
    fn a_poiyomi_rim_lies_over_the_grazing_surface_by_its_blend() {
        let rim = Rim { color: [0.0, 0.0, 1.0, 1.0], st: look::PLAIN_ST, low: 0.3, high: 0.8, power: 1.0, strength: 1.0, brightness: 1.0, normal: 1.0, on: 1, blend: ColorBlend::Add as u32, ..Rim::default() };
        let drawn = |rim: Rim| Surface::flat(BROWN).with(|surface| (surface.features.rims, surface.look.rims[1]) = (0b10, rim)).seen(&facing([0.0, 0.0, 1.0], [1.0, 0.0, 0.15]));
        let brown = light(BROWN);
        let [square, added] = drawn(rim);
        close(square, brown, "a surface square to the view takes none");
        close(added, [brown[0], brown[1], brown[2] + 1.0], "added");
        close(drawn(Rim { blend: ColorBlend::Replace as u32, ..rim })[1], [0.0, 0.0, 1.0], "in its place");
        close(drawn(Rim { blend: ColorBlend::Multiply as u32, ..rim })[1], [0.0, 0.0, brown[2]], "multiplied");
        close(drawn(Rim { strength: 0.0, emission: 0.5, ..rim })[1], [brown[0], brown[1], brown[2] + 0.5], "or glowing alone");
        close(drawn(Rim { inverted: 1, ..rim })[0], [brown[0], brown[1], brown[2] + 1.0], "inverted, it lies where the surface faces the view");
    }

    #[test]
    fn a_rim_follows_each_of_its_settings() {
        let rim = Rim { color: [0.0, 0.0, 1.0, 1.0], st: look::PLAIN_ST, low: 0.3, high: 0.4, power: 1.0, strength: 1.0, brightness: 1.0, on: 1, blend: ColorBlend::Replace as u32, ..Rim::default() };
        let brown = light(BROWN);
        let drawn = |rim: Rim, normal: [f32; 3], masks: [u8; 4]| Surface::flat(BROWN).mapped(Map::RimMasks, masks, false).with(|surface| (surface.features.rims, surface.look.rims[1]) = (0b10, rim)).seen(&facing([0.0, 0.0, 1.0], normal))[1];
        let grazing = |rim: Rim| drawn(rim, [1.0, 0.0, 0.0], [255; 4]);
        close(grazing(rim), [0.0, 0.0, 1.0], "whole at a glance");
        close(drawn(rim, [1.0, 0.0, 0.0], [255, 0, 255, 255]), brown, "but where its own channel of the mask covers none");
        close(grazing(Rim { color: [0.0, 0.0, 1.0, 0.5], ..rim }), [brown[0] * 0.75, brown[1] * 0.75, brown[2] * 0.75 + 0.25], "its alpha counts twice");
        close(grazing(Rim { base_mix: 1.0, ..rim }), [0.0, 0.0, brown[2]], "tinted by the surface");
        close(grazing(Rim { hued: 1, hue: Hue { shift: 1.0 / 3.0, space: 1.0, select: 1.0, ..Hue::default() }, ..rim }), [1.0, 0.0, 0.0], "its hue turned a third of the way round");
        let slanted = |power: f32| drawn(Rim { power, ..rim }, [0.7, 0.0, 0.7], [255; 4]);
        close(slanted(1.0), brown, "a slanted surface takes none");
        close(slanted(5.0), [0.0, 0.0, 1.0], "but by a higher power");
        let ambient = (Lights::PAGE.sky + Lights::PAGE.ground) * 0.5;
        let glowing = Rim { strength: 0.0, emission: 0.25, ..rim };
        close(grazing(glowing), [brown[0], brown[1], brown[2] + 0.25], "it glows as it is");
        close(grazing(Rim { environmental: 1, ..glowing }), [brown[0], brown[1], brown[2] + 0.25 * (Lights::PAGE.key_color.z + ambient.z)], "or by the scene's light");
        let old: [f32; 3] = std::array::from_fn(|k| (brown[k] + rim.color[k]) * 0.5 * 1.5);
        close(grazing(Rim { legacy: 1, strength: 0.5, brightness: 0.5, ..rim }), old, "an old one leans the surface toward its colour and brightens it");
    }

    /// Where the middle of each quad lies in the model, and which way the viewer is from it.
    fn middles() -> [(Vec3, Vec3); 2] {
        [8.5, 24.5].map(|column| {
            let at = Vec3::new(column / 80.0 - 0.2, 0.2 - 16.5 / 80.0, 0.0);
            ((at - Vec3::new(0.0, crate::FLOOR, 0.0)) / crate::HEIGHT, (Vec3::new(0.0, 0.0, 0.4) - at).normalize())
        })
    }

    /// A black surface under a light of `level`, on which only what glows shows.
    fn dark(level: f32) -> Surface {
        Surface::flat([0; 3]).with(|surface| (surface.look.light_floor, surface.look.light_cap) = (level, level))
    }

    #[test]
    fn an_emission_scrolls_over_the_model_by_the_clock() {
        let seen = |scroll: [f32; 4], width: f32, offset: f32, seconds: f64| {
            let emission = Emission { on: 1, color: [1.0, 1.0, 1.0, 1.0], scrolls: 1, scroll, scroll_width: width, scroll_offset: offset, ..Look::plain().emissions[0] };
            Surface::flat([0; 3]).with(|surface| (surface.features.emissions, surface.features.scroll, surface.look.emissions[0]) = (1, true, emission)).seen(&View { seconds, ..View::default() })
        };
        let band = |phase: f32, width: f32| [(phase.rem_euclid(1.0).powf(width) + (1.0 - phase.rem_euclid(1.0)).powf(width * 4.0)) * 0.5; 3];
        for (quad, (at, _)) in middles().into_iter().enumerate() {
            close(seen([0.5, 0.0, 0.0, 0.0], 1.0, 0.0, 0.0)[quad], band(at.x * 0.5, 1.0), "banded across the model");
            close(seen([0.0, 0.5, 0.0, 0.0], 2.0, 0.0, 0.0)[quad], band(at.y * 0.5, 2.0), "or up it, its bands narrower");
            close(seen([0.5, 0.0, 0.0, 0.25], 1.0, 0.0, 1.5)[quad], band(at.x * 0.5 - 0.375, 1.0), "moving by the second");
            close(seen([0.5, 0.0, 0.0, 0.25], 1.0, 0.5, 1.0)[quad], band(at.x * 0.5 - 0.375, 1.0), "from its offset");
        }
    }

    #[test]
    fn an_emission_answers_the_light_it_lies_in() {
        let seen = |level: f32, emission: Emission| dark(level).with(|surface| (surface.features.emissions, surface.features.light_emission, surface.look.emissions[0]) = (1, true, Emission { on: 1, color: [1.0; 4], ..emission })).drawn();
        let plain = Look::plain().emissions[0];
        close(seen(0.25, Emission { fluorescence: 1.0, ..plain }), [0.75 * 0.5; 3], "fluorescing, by the light it lacks");
        close(seen(1.0, Emission { fluorescence: 1.0, ..plain }), [0.0; 3], "not at all in full light");
        close(seen(0.25, Emission { fluorescence: 0.5, ..plain }), [0.5 + 0.5 * 0.375; 3], "or half so");
        let waning = Emission { dark: [-0.5, 2.0], glows: [0.75, 0.25], ..plain };
        close(seen(0.0, waning), [0.75; 3], "whole in the dark");
        close(seen(0.5, waning), [0.5; 3], "less as the light grows");
        close(seen(1.0, waning), [0.25; 3], "to its least");
    }

    #[test]
    fn a_matcap_takes_the_lights_colour_and_a_normal_map_of_its_own() {
        let tinted = |lit: f32| dark(0.25).with(|surface| (surface.features.matcaps, surface.look.matcaps[0]) = (1, Matcap { on: 1, emission: 1.0, lit, ..Look::plain().matcaps[0] })).drawn();
        close(tinted(0.0), [1.0; 3], "it glows as it is");
        close(tinted(0.5), [0.625; 3], "or half tinted by the light");
        let turned = |slot: usize, own_normal: u32, normal_scale: f32| {
            Surface::flat([0; 3]).mapped([Map::MatcapNormal0, Map::MatcapNormal1, Map::MatcapNormal2, Map::MatcapNormal3][slot], [128, 230, 200, 255], false).with(|surface| {
                (surface.features.matcaps, surface.features.matcap_normals, surface.matcaps) = (1 << slot, 1 << slot, vec![quartered(256)]);
                surface.look.matcaps[slot] = Matcap { on: 1, texture: 0, replace: 1.0, own_normal, normal_scale, ..Look::plain().matcaps[0] };
            }).seen(&View { tangent: Some([1.0, 0.0, 0.0, 1.0]), ..facing([0.3, -0.4, 0.85], [0.3, -0.4, 0.85]) })[0]
        };
        for slot in 0..4 {
            close(turned(slot, 1, 1.0), [1.0, 0.0, 0.0], "its own normal map turns it up");
            close(turned(slot, 1, -1.0), [0.0, 0.0, 1.0], "or down by its scale");
            close(turned(slot, 0, 1.0), [0.0, 0.0, 1.0], "switched off, it lies as the surface does");
        }
        let halves = Image { width: 2, height: 1, rgba: [[128, 128, 255, 255], [128, 230, 200, 255]].concat() };
        let placed = |matcap: Matcap, own: Image, seconds: f64| Surface::flat([0; 3]).mapped(Map::Normal, [128, 230, 200, 255], false).with(|surface| {
            surface.maps.push((Map::MatcapNormal0, own, false));
            (surface.features.normal, surface.features.matcaps, surface.features.matcap_normals, surface.matcaps) = (true, 1, 1, vec![quartered(256)]);
            surface.look.matcaps[0] = Matcap { on: 1, texture: 0, replace: 1.0, own_normal: 1, ..matcap };
        }).seen(&View { tangent: Some([1.0, 0.0, 0.0, 1.0]), uv: [0.25, 0.5], seconds, ..facing([0.3, -0.4, 0.85], [0.3, -0.4, 0.85]) })[0];
        let plain = Look::plain().matcaps[0];
        let (blue, red) = ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        close(placed(plain, halves.clone(), 0.0), blue, "where it is flat");
        close(placed(Matcap { normal_pan: [5.0, 0.0], ..plain }, halves.clone(), 2.0), red, "until its pan moves it");
        close(placed(Matcap { normal_st: [1.0, 1.0, 0.5, 0.0], ..plain }, halves, 0.0), red, "or its offset");
        close(placed(Matcap { normal: 1.0, ..plain }, one([128, 128, 255, 255]), 0.0), red, "over the surface's normal map");
    }

    #[test]
    fn light_masks_read_the_light_map_the_material_names() {
        let masked = |lit: look::LitMap, normal: [f32; 3]| {
            Surface::flat([0; 3]).with(|surface| {
                (surface.features.matcaps, surface.features.lit_map) = (1, lit);
                surface.look.matcaps[0] = Matcap { on: 1, replace: 1.0, light_mask: 1.0, ..Look::plain().matcaps[0] };
                (surface.look.multilayer.borders[0], surface.look.multilayer.blurs[0]) = (0.5, 0.5);
            }).seen(&facing(normal, normal))[0]
        };
        let step = |low: f32, high: f32, at: f32| { let t = ((at - low) / (high - low)).clamp(0.0, 1.0); t * t * (3.0 - 2.0 * t) };
        let key = Lights::PAGE.key_direction;
        let slight = (key.normalize() * -0.1 + key.any_orthonormal_vector() * 0.99f32.sqrt()).to_array();
        for normal in [TOWARD, AWAY, [0.5, -0.4, 0.768], [0.3, -0.2, 0.93], slight] {
            let angle = Vec3::from(normal).normalize().dot(key);
            let half = angle * 0.5 + 0.5;
            let bordered = |alter: fn(&mut Look)| Surface::flat([0; 3]).with(|surface| {
                (surface.features.matcaps, surface.features.lit_map) = (1, look::LitMap::Border);
                surface.look.matcaps[0] = Matcap { on: 1, replace: 1.0, light_mask: 1.0, ..Look::plain().matcaps[0] };
                (surface.look.multilayer.borders[0], surface.look.multilayer.blurs[0]) = (0.5, 0.5);
                alter(&mut surface.look);
            }).seen(&facing(normal, normal))[0];
            close(bordered(|look| look.multilayer.eased = 1), [((step(0.0, 1.0, half) - 0.25) / 0.5).clamp(0.0, 1.0); 3], "by its border over an eased term");
            close(bordered(|look| look.multilayer.nonlinear = 1), [step(0.25, 0.75, half); 3], "or through an eased one");
            close(masked(look::LitMap::Whole, normal), [1.0; 3], "lit whole");
            close(masked(look::LitMap::Step, normal), [step(0.4, 0.6, half); 3], "stepped");
            close(masked(look::LitMap::Angle, normal), [angle.clamp(0.0, 1.0); 3], "by the angle");
            close(masked(look::LitMap::Border, normal), [((half - 0.25) / 0.5).clamp(0.0, 1.0); 3], "by the shadow's own border");
        }
    }

    #[test]
    fn a_rim_is_held_back_in_shadow() {
        let seen = |rim: Rim, normal: [f32; 3]| Surface::flat([0; 3]).with(|surface| {
            surface.features.lit_map = look::LitMap::Angle;
            (surface.features.rims, surface.look.rims[0]) = (1, Rim { color: [1.0; 4], st: look::PLAIN_ST, low: 0.0, high: 2.0, power: 1.0, strength: 1.0, brightness: 1.0, on: 1, blend: ColorBlend::Replace as u32, ..rim });
        }).seen(&facing(normal, normal))[0];
        let cover = |turned: f32| { let edge = (turned / 2.0).clamp(0.0, 1.0); 1.0 - edge * edge * (3.0 - 2.0 * edge) };
        for normal in [TOWARD, AWAY, [0.5, -0.4, 0.768]] {
            let normal_at = Vec3::from(normal).normalize();
            let (facing, angle) = (normal_at.dot(middles()[0].1).abs(), normal_at.dot(Lights::PAGE.key_direction).min(1.0));
            let half = angle * 0.5 + 0.5;
            close(seen(Rim::default(), normal), [cover(facing); 3], "none of it unasked");
            close(seen(Rim { shadow: 1.0, ..Rim::default() }, normal), [cover(facing) * angle.max(0.0); 3], "by the light map");
            close(seen(Rim { shadow: 0.5, ..Rim::default() }, normal), [cover(facing) * (0.5 + 0.5 * angle.max(0.0)); 3], "by half of it");
            close(seen(Rim { shadow: 1.0, shadow_inverted: 1, ..Rim::default() }, normal), [cover(facing) * (1.0 - angle.max(0.0)); 3], "or in light instead");
            let stepped = { let t = ((half - 0.2) / 0.6).clamp(0.0, 1.0); t * t * (3.0 - 2.0 * t) };
            close(seen(Rim { shadow_stepped: 1, shadow: 1.0, shadow_step: [0.2, 0.8], ..Rim::default() }, normal), [cover(facing) * stepped; 3], "or by a step of its own");
            let inverted = { let t = ((0.9 - half) / 0.6).clamp(0.0, 1.0); t * t * (3.0 - 2.0 * t) };
            close(seen(Rim { shadow_stepped: 1, shadow: 1.0, shadow_step: [0.1, 0.7], shadow_inverted: 1, ..Rim::default() }, normal), [cover(facing) * inverted; 3], "that of its reverse");
            close(seen(Rim { shadow_width: 0.2, ..Rim::default() }, normal), [cover(facing + (1.0 - half) * 0.6); 3], "which narrows it too");
        }
    }

    /// Where the glitter of Poiyomi 9.2.80 puts the grain of `cell`.
    fn grain(cell: [f32; 2]) -> [f32; 2] {
        let mut p = [cell[0], cell[1], cell[0]].map(|value| (value * 0.1031).fract());
        let by = p[0] * (p[1] + 33.33) + p[1] * (p[2] + 33.33) + p[2] * (p[0] + 33.33);
        p = p.map(|value| value + by);
        [((p[0] + p[1]) * p[2]).fract(), ((p[0] + p[2]) * p[1]).fract()]
    }

    #[test]
    fn glitter_shines_where_its_grains_lie_and_turn_to_the_view() {
        let whole = look::Glitter { color: [1.0; 4], color_st: look::PLAIN_ST, sizes: [9.0; 2], frequency: 4.0, layers: 1, contrast: 1.0, brightness: 0.25, sineless: 1, ..Default::default() };
        let seen = |glitter: look::Glitter, view: &View, alter: &dyn Fn(&mut Surface)| Surface::flat([0; 3]).with(|surface| {
            (surface.features.glitter, surface.look.glitter) = (true, glitter);
            alter(surface);
        }).seen(view)[0];
        let plain = |glitter: look::Glitter| seen(glitter, &View::default(), &|_| ());
        let toward = middles()[0].1.z;
        close(plain(whole), [0.25 * toward; 3], "an unturned grain mirrors the view as the surface faces it");
        close(plain(look::Glitter { layers: 2, ..whole }), [0.5 * toward; 3], "each layer adds its own");
        close(plain(look::Glitter { least: 1.0, ..whole }), [0.25 * (1.0 + toward); 3], "over its least brightness");
        close(plain(look::Glitter { contrast: 20.0, ..whole }), [0.25 * toward.powi(20); 3], "sharper by its contrast");
        close(plain(look::Glitter { bias: 1.0, turn: 90.0, ..whole }), [0.25; 3], "or facing the view by its bias");
        close(plain(look::Glitter { color: [1.0, 0.5, 0.0, 0.5], ..whole }), [0.125 * toward, 0.0625 * toward, 0.0], "in its colour, by its alpha");
        close(seen(whole, &View::default(), &|surface| surface.maps.push((Map::PartMasks, one([128, 0, 0, 0]), false))), [0.25 * toward * HALF; 3], "under its mask");
        close(seen(whole, &View::default(), &|surface| surface.maps.push((Map::GlitterColor, one([128, 255, 255, 255]), true))), [0.25 * toward * linear(128), 0.25 * toward, 0.25 * toward], "and its colour map");
        close(seen(whole, &View::default(), &|surface| surface.maps.push((Map::GlitterGrain, one([255, 128, 255, 128]), true))), [0.25 * toward * HALF, 0.25 * toward * HALF * linear(128), 0.25 * toward * HALF], "each grain by its texture");
        close(seen(look::Glitter { light_mask: 1.0, ..whole }, &facing(AWAY, AWAY), &|surface| surface.features.lit_map = look::LitMap::Angle), [0.0; 3], "none in shadow");
        for cell in [[1.0, 2.0], [2.0, 1.0], [3.0, 2.0]] {
            let [x, y] = grain(cell);
            let at = |away: f32, seconds: f64, pan: [f32; 2]| seen(look::Glitter { sizes: [0.02; 2], pan, ..whole }, &View { uv: [(cell[0] + x + away) / 4.0, 1.0 - (cell[1] + y) / 4.0], seconds, ..View::default() }, &|_| ())[0];
            let [on, off, panned] = [at(0.0, 0.0, [0.0; 2]), at(0.04, 0.0, [0.0; 2]), at(0.04, 20.0, [-0.01, 0.0])];
            assert!(on > 100 && off == 0 && panned > 100, "a grain lies at {cell:?} {x} {y}, and moves by its pan: {on} {off} {panned}");
        }
        for size in [0.45_f32, 0.62] {
            for at in (0..10_000).step_by(173) {
                let point = [1.02 + (at % 100) as f32 / 10.0, 2.02 + (at / 100) as f32 / 10.0];
                let [column, row] = point.map(f32::floor);
                let away = |x: i32, y: i32| { let [a, b] = grain([column + x as f32, row + y as f32]); (column + x as f32 + a - point[0]).hypot(row + y as f32 + b - point[1]) };
                let nearest = (-1..=1).flat_map(|x| (-1..=1).map(move |y| (x, y))).map(|(x, y)| away(x, y)).fold(f32::MAX, f32::min);
                if (nearest - size).abs() > 0.01 {
                    let shown = seen(look::Glitter { sizes: [size; 2], ..whole }, &View { uv: [point[0] / 4.0, 1.0 - point[1] / 4.0], ..View::default() }, &|_| ())[0] > 0;
                    assert_eq!(shown, nearest < size, "a grain of {size} reaches {point:?} from any cell around it: {nearest}");
                }
            }
        }
        // Many cells to a pixel, the grains cover as much as every cell around each point says.
        let nearest = |at: usize| {
            let point = [at as f32 * 7.317, at as f32 * 3.771].map(|value| value % 500.0);
            let [column, row] = point.map(f32::floor);
            (0..9).map(|cell| { let [x, y] = [column + (cell % 3) as f32 - 1.0, row + (cell / 3) as f32 - 1.0]; let [a, b] = grain([x, y]); (x + a - point[0]).hypot(y + b - point[1]) }).fold(f32::MAX, f32::min)
        };
        for size in [0.3_f32, 0.5] {
            let covers = |at: usize| { let [here, right, down] = [0, 1, 2].map(|by| nearest(at * 3 + by)); ((size - here) / ((right - here).abs() + (down - here).abs()).clamp(1e-4, 1.0)).clamp(0.0, 1.0) };
            let expected = (0..5000).map(covers).sum::<f32>() / 5000.0;
            let far = Surface::flat([0; 3]).with(|surface| (surface.features.glitter, surface.look.glitter) = (true, look::Glitter { sizes: [size; 2], bias: 1.0, brightness: 0.5, frequency: 997.0, ..whole }));
            let lit: Vec<f32> = (0..8).flat_map(|at| {
                let pixels = far.pixels(&View { uv: [at as f32 * 0.713, at as f32 * 0.291], spread: 0.37, ..View::default() });
                (7..28).flat_map(|y| (2..14).map(move |x| (x, y))).map(|(x, y)| linear(pixel(&pixels, 64, x, y)[0]) / 0.5).collect::<Vec<_>>()
            }).collect();
            let shown = lit.iter().sum::<f32>() / lit.len() as f32;
            assert!((shown / expected - 1.0).abs() < 0.12, "grains of {size} cover {expected} of a surface far off, not {shown}");
        }
        let turning = |seconds: f64| seen(look::Glitter { turn: 60.0, speed: 10.0, contrast: 30.0, ..whole }, &View { seconds, ..View::default() }, &|_| ());
        assert!((1..8).map(|at| turning(at as f64)).any(|seen| seen != turning(0.0)), "a turning grain glints by the clock");
        close(Surface::flat([128; 3]).with(|surface| (surface.features.glitter, surface.look.glitter) = (true, look::Glitter { base_mix: 1.0, ..whole })).drawn(), [linear(128) * (1.0 + 0.25 * toward); 3], "tinted by the surface");
        let slant = [0.3, -0.4, 0.85];
        let by_map = Surface::flat([0; 3]).mapped(Map::Normal, [218, 128, 218, 255], false).with(|surface| (surface.features.normal, surface.features.glitter, surface.look.glitter) = (true, true, look::Glitter { normal: 1.0, ..whole }));
        close(by_map.seen(&View { tangent: Some([1.0, 0.0, 0.0, 1.0]), ..View::default() })[0], [0.25 * Vec3::new(0.71, 0.0, 0.704).normalize().dot(middles()[0].1); 3], "facing as the normal map does");
        let at = |x: f32, y: f32| [x / 4.0, 1.0 - y / 4.0];
        let share = |[x, y]: [f32; 2]| {
            let mut p = [x, y, x].map(|value| (value * 0.1031).fract());
            let by = p[0] * (p[1] + 33.33) + p[1] * (p[2] + 33.33) + p[2] * (p[0] + 33.33);
            p = p.map(|value| value + by);
            p
        };
        let place = grain([1.0, 2.0]);
        let turn = { let p = share(place); [(p[0] + p[1]) * p[2], (p[0] + p[2]) * p[1], (p[1] + p[2]) * p[0]].map(|value| ((value.fract() * 2.0 - 1.0) * 60.0).to_radians()) };
        let mirror = |v: Vec3| Vec3::new(-v.x, v.y, v.z);
        let turned = mirror(Quat::from_rotation_y(turn[1]) * (Quat::from_rotation_z(turn[2]) * mirror(Vec3::from(slant).normalize())));
        let turned = mirror(Quat::from_rotation_x(turn[0]) * mirror(turned));
        close(seen(look::Glitter { turn: 60.0, ..whole }, &View { uv: at(1.0 + place[0], 2.0 + place[1]), ..facing(slant, slant) }, &|_| ()), [0.25 * turned.dot(middles()[0].1).max(0.0); 3], "a grain turned about each axis");
        let second = grain([1.5141, 2.5141]);
        let under = |layers: u32| seen(look::Glitter { layers, sizes: [0.02; 2], ..whole }, &View { uv: at(1.0 + second[0], 2.0 + second[1]), ..View::default() }, &|_| ())[0];
        assert!(under(1) == 0 && under(2) > 100, "the second layer's grains lie elsewhere: {} {}", under(1), under(2));
        let size = { let p = share(place); 0.02 + 0.1 * ((p[0] + p[1]) * p[2]).fract() };
        let edge = |away: f32| seen(look::Glitter { sizes: [0.02, 0.12], ..whole }, &View { uv: at(1.0 + place[0], 2.0 + place[1] + away * size), ..View::default() }, &|_| ())[0];
        assert!(edge(0.9) > 0 && edge(1.1) == 0, "each grain has a size of its own: {} {}", edge(0.9), edge(1.1));
        let upright = Image { width: 1, height: 2, rgba: [[255; 4], [0, 0, 0, 255]].concat() };
        let half = |away: f32| seen(look::Glitter { sizes: [0.2; 2], ..whole }, &View { uv: at(1.0 + place[0], 2.0 + place[1] + away), ..View::default() }, &|surface| surface.maps.push((Map::GlitterGrain, upright.clone(), true)));
        assert!(half(-0.1)[0] > 100 && half(0.1)[0] == 0, "its texture stands upright on it: {:?} {:?}", half(-0.1), half(0.1));
        let random = grain([place[0] + place[1], (place[0] + place[1]) * 1.3]);
        let tinted = seen(look::Glitter { colored: 1, saturations: [0.1, 0.6], values: [0.2, 1.0], ..whole }, &View { uv: at(1.0 + place[0], 2.0 + place[1]), ..View::default() }, &|_| ());
        let (bright, faded) = (0.25 * toward * (0.2 + 0.8 * random[1]), 1.0 - (0.1 + 0.5 * random[0]));
        let [most, least] = [tinted[..3].iter().max(), tinted[..3].iter().min()].map(|byte| *byte.unwrap() as f32);
        assert!((most - encoded(bright)).abs() <= 3.0 && (least - encoded(bright * faded)).abs() <= 3.0, "as bright and as pure as its own chance: {tinted:?}, {bright} {faded}");
        let hues = |cell: f32| seen(look::Glitter { colored: 1, saturations: [1.0; 2], values: [1.0; 2], ..whole }, &View { uv: [cell / 4.0 + 0.125, 0.375], ..View::default() }, &|_| ());
        let shown = [0.0, 1.0, 2.0, 3.0].map(hues);
        assert!(shown.iter().all(|[r, g, b, _]| r.min(g).min(b) == &0) && shown.iter().any(|&seen| seen != shown[0]), "each grain takes a pure hue of its own: {shown:?}");
    }

    #[test]
    fn an_anisotropic_highlight_runs_across_its_strand() {
        let strand = look::Strand { color: [1.0; 4], strength: 0.5, ..Default::default() };
        let seen = |anisotropy: look::Anisotropy, normal: [f32; 3], rgb: [u8; 3]| {
            let on = Surface::flat(rgb).with(|surface| {
                (surface.features.anisotropy, surface.look.anisotropy, surface.features.lit_map) = (true, anisotropy, look::LitMap::Angle);
            });
            on.seen(&View { tangent: Some([1.0, 0.0, 0.0, 1.0]), ..facing(normal, normal) })[0]
        };
        let one = look::Anisotropy { strands: [strand, look::Strand::default()], add: 1.0, ..Default::default() };
        let square = [0.0, 0.0, 1.0];
        close(seen(one, square, [0; 3]), [0.5; 3], "by its strength");
        close(seen(look::Anisotropy { strands: [strand; 2], add: 0.5, ..one }, square, [0; 3]), [0.5; 3], "the two adding");
        close(seen(look::Anisotropy { strands: [look::Strand { strength: 1.0, ..strand }; 2], ..one }, square, [0; 3]), [1.0; 3], "to no more than white");
        close(seen(look::Anisotropy { strands: [look::Strand { strength: 1.0, ..strand }; 2], add: 0.5, ..one }, square, [0; 3]), [0.5; 3], "before it is dimmed");
        close(seen(look::Anisotropy { strands: [look::Strand { color: [1.0, 0.5, 0.0, 1.0], ..strand }, look::Strand::default()], ..one }, square, [0; 3]), [0.5, 0.25, 0.0], "in its colour");
        close(seen(look::Anisotropy { base_mix: 1.0, ..one }, square, [128; 3]), [linear(128) * 1.5; 3], "tinted by the surface");
        close(seen(look::Anisotropy { light_mask: 1.0, ..one }, AWAY, [0; 3]), [0.0; 3], "none in shadow");
        close(seen(look::Anisotropy { light_mask: 1.0, ..one }, square, [0; 3]), [0.5 * Lights::PAGE.key_direction.z; 3], "by how lit it is");
        let colored = |monochrome: f32| Surface::flat([128; 3]).with(|surface| (surface.look.light_floor, surface.look.light_cap, surface.look.monochrome) = (0.0, f32::MAX, monochrome));
        for (light_mix, monochrome) in [(1.0, 0.0), (0.0, 1.0)] {
            let shine = Surface::flat([0; 3]).with(|surface| {
                (surface.look.light_floor, surface.look.light_cap) = (0.0, f32::MAX);
                (surface.features.anisotropy, surface.look.anisotropy) = (true, look::Anisotropy { strands: [look::Strand { strength: linear(128), ..strand }, look::Strand::default()], light_mix, ..one });
            }).seen(&View { tangent: Some([1.0, 0.0, 0.0, 1.0]), ..View::default() })[0];
            assert!(shine.iter().zip(colored(monochrome).drawn()).all(|(&a, b)| a.abs_diff(b) <= 2), "in the light's colour, or its grey");
        }
        let half_way = (Lights::PAGE.key_direction + middles()[0].1).normalize();
        for (along, run) in [(0.0, Vec3::Y), (1.0, Vec3::X)] {
            for offset in [0.0, -0.5, -2.0] {
                let at = (run + offset * Vec3::Z).normalize().dot(half_way);
                let edge = { let t = (at + 1.0).clamp(0.0, 1.0); t * t * (3.0 - 2.0 * t) };
                let expected = 0.5 * edge * (1.0 - at * at).sqrt().powi(3);
                close(seen(look::Anisotropy { strands: [look::Strand { along, offset, power: 0.003, ..strand }, look::Strand::default()], ..one }, square, [0; 3]), [expected; 3], &format!("along {along} at {offset}"));
            }
        }
    }

    #[test]
    fn a_parallax_shows_its_layers_shifted_below_the_surface() {
        let one_layer = look::Parallax { near: [0.5, 0.0, 0.0, 1.0], far: [0.0, 0.0, 0.5, 1.0], st: look::PLAIN_ST, fades: [1.0; 2], layers: 1, added: 1, blend: ColorBlend::Add as u32, ..Default::default() };
        let seen = |parallax: look::Parallax, map: Image, mask: u8, seconds: f64| Surface::flat([0; 3]).with(|surface| {
            (surface.features.parallax, surface.look.parallax) = (true, parallax);
            surface.maps.extend([(Map::Parallax, map, false), (Map::PartMasks, one([0, 0, mask, 0]), false)]);
        }).seen(&View { tangent: Some([1.0, 0.0, 0.0, 1.0]), uv: [0.25, 0.5], seconds, ..View::default() });
        let white = || one([255; 4]);
        let two = look::Parallax { layers: 2, ..one_layer };
        close(seen(one_layer, white(), 255, 0.0)[0], [0.5, 0.0, 0.0], "its one layer in the near colour");
        close(seen(two, white(), 255, 0.0)[0], [0.5, 0.0, 0.5], "two from the near one to the far one, added");
        close(seen(look::Parallax { added: 0, far: [0.25, 0.0, 0.5, 1.0], ..two }, white(), 255, 0.0)[0], [0.5, 0.0, 0.5], "or the brightest of each");
        close(seen(look::Parallax { fades: [0.5, 1.0], ..two }, white(), 255, 0.0)[0], [0.5 * 0.5f32.powf(2.2), 0.0, 0.5], "each faded");
        close(seen(one_layer, white(), 128, 0.0)[0], [0.5 * HALF, 0.0, 0.0], "under its mask");
        let shifted = |parallax: look::Parallax, seconds: f64| seen(look::Parallax { ..parallax }, halved(), 255, seconds).map(|pixel| pixel[0] > 0);
        assert_eq!(shifted(one_layer, 0.0), [false; 2], "where its map is dark");
        assert_eq!(shifted(look::Parallax { pan: [0.25, 0.0], ..one_layer }, 2.0), [true; 2], "until its pan moves it, by the second");
        close(seen(look::Parallax { pan_by: [0.25, 0.0], ..two }, halved(), 255, 2.0)[0], [0.0, 0.0, 0.5], "the last layer further");
        let below = |parallax: look::Parallax, map: Image, tangent: [f32; 4]| Surface::flat([0; 3]).with(|surface| {
            (surface.features.parallax, surface.look.parallax) = (true, parallax);
            surface.maps.push((Map::Parallax, map, false));
        }).seen(&View { tangent: Some(tangent), uv: [0.5; 2], ..View::default() });
        // Each quad is seen from the other's side, so what lies below it is read from its own side.
        let past = middles().map(|(_, view)| 0.5 - 0.8 * view.x / view.z > 0.5);
        assert_ne!(past[0], past[1]);
        // The map's halves blend between their middles, so at its centre it is half bright.
        let middle = 137;
        let near = look::Parallax { depths: [0.8, 0.0], ..one_layer };
        let across = Image { width: 1, height: 2, rgba: [[0, 0, 0, 255], [255; 4]].concat() };
        assert_eq!(below(near, halved(), [1.0, 0.0, 0.0, 1.0]).map(|pixel| pixel[0] > middle), past, "or its depth does, by where it is seen from");
        assert_eq!(below(near, across, [0.0, 1.0, 0.0, 1.0]).map(|pixel| pixel[0] > middle), past, "up the surface too");
        assert_eq!(below(look::Parallax { depths: [0.0, 0.8], ..two }, halved(), [1.0, 0.0, 0.0, 1.0]).map(|pixel| pixel[2] > middle), past, "the last layer by its own");
    }

    #[test]
    fn a_flow_distorts_the_colour_and_the_normal_map() {
        let slanted = Image { width: 2, height: 1, rgba: [[128, 128, 255, 255], [218, 128, 218, 255]].concat() };
        let lambert = Surface::lit([200; 3]).with(|surface| surface.features.lighting = Lighting::Lambert);
        let drawn = |distortion: look::Distortion, [color, normal]: [bool; 2], flow: [u8; 4], mask: u8, seconds: f64| lambert.with(|surface| {
            (surface.features.normal, surface.features.distortion, surface.features.distorted_normal, surface.look.distortion) = (true, color, normal, look::Distortion { st: look::PLAIN_ST, second_st: look::PLAIN_ST, ..distortion });
            surface.maps.extend([(Map::Normal, slanted.clone(), false), (Map::Flow, one(flow), false), (Map::PartMasks, one([0, mask, 0, 0]), false)]);
        }).seen(&View { tangent: Some([1.0, 0.0, 0.0, 1.0]), uv: [0.25, 0.5], seconds, ..View::default() })[0];
        let seen = |distortion: look::Distortion, flow: [u8; 4], mask: u8, seconds: f64| drawn(distortion, [false, true], flow, mask, seconds);
        let turned = |x: f32| lambert.seen(&facing([x * 0.71, 0.0, 0.704], [0.0, 0.0, 1.0]))[0];
        let square = lambert.drawn();
        let near = |drawn: [u8; 4], expected: [u8; 4], why: &str| assert!(drawn.iter().zip(expected).all(|(&a, b)| a.abs_diff(b) <= 3), "{why}: {drawn:?}, expected {expected:?}");
        let first = look::Distortion { strengths: [1.0, 0.0], ..Default::default() };
        near(seen(first, [255, 128, 0, 0], 255, 0.0), turned(1.0), "the first flow moves it to the map's other half");
        near(drawn(first, [true, false], [255, 128, 0, 0], 255, 0.0), square, "but where only the colour is distorted");
        let stacked = Image { width: 1, height: 2, rgba: [[128, 128, 255, 255], [218, 128, 218, 255]].concat() };
        let upward = |strength: f32| lambert.with(|surface| {
            (surface.features.normal, surface.features.distorted_normal, surface.look.distortion) = (true, true, look::Distortion { strengths: [strength, 0.0], st: look::PLAIN_ST, second_st: look::PLAIN_ST, ..Default::default() });
            surface.maps.extend([(Map::Normal, stacked.clone(), false), (Map::Flow, one([128, 255, 0, 0]), false)]);
        }).seen(&View { tangent: Some([1.0, 0.0, 0.0, 1.0]), uv: [0.5; 2], ..View::default() })[0];
        near(upward(0.5), square, "up is up in Unity's V");
        near(upward(-0.5), turned(1.0), "and down is down");
        for (strengths, flow) in [([1.0, 0.0], [255, 128, 0, 0]), ([0.0, 1.0], [0, 0, 255, 128])] {
            let flowing = |seconds: f64| lambert.with(|surface| {
                (surface.features.normal, surface.features.distorted_normal, surface.look.distortion) = (true, true, look::Distortion { strengths, st: look::PLAIN_ST, second_st: look::PLAIN_ST, pan: [5.0, 0.0], second_pan: [5.0, 0.0], ..Default::default() });
                surface.maps.extend([(Map::Normal, slanted.clone(), false), (Map::Flow, Image { width: 2, height: 1, rgba: [[128; 4], flow].concat() }, false)]);
            }).seen(&View { tangent: Some([1.0, 0.0, 0.0, 1.0]), uv: [0.25, 0.5], seconds, ..View::default() })[0];
            near(flowing(0.0), square, "where the flow is still");
            near(flowing(2.0), turned(1.0), "until its pan moves it");
        }
        near(seen(first, [255, 128, 0, 0], 0, 0.0), square, "or its mask leaves it out");
        let halves = Surface { base: Some(halved()), ..Surface::flat([0; 3]) };
        for (distorts, expected) in [(false, [0.0; 3]), (true, [1.0; 3])] {
            let drawn = halves.with(|surface| {
                (surface.features.distortion, surface.look.distortion) = (distorts, look::Distortion { st: look::PLAIN_ST, second_st: look::PLAIN_ST, ..first });
                surface.maps.push((Map::Flow, one([255, 128, 0, 0]), false));
            });
            close(drawn.seen(&View { uv: [0.25, 0.5], ..View::default() })[0], expected, "the colour, by its own switch");
        }
        near(seen(look::Distortion { strengths: [0.0, 1.0], ..first }, [0, 0, 255, 128], 255, 0.0), turned(1.0), "as the second does by its own strength");
        near(seen(look::Distortion { strengths: [1.0, 1.0], ..first }, [255, 128, 0, 128], 255, 0.0), square, "the two undoing each other");
    }

    #[test]
    fn light_from_behind_scatters_through_the_surface() {
        let seen = |subsurface: look::Subsurface, rgb: [u8; 3]| Surface::flat(rgb).with(|surface| (surface.features.subsurface, surface.look.subsurface) = (true, subsurface)).drawn();
        let through = look::Subsurface { color: [1.0, 0.5, 0.0, 1.0], distortion: -9.0, spread: 1.0, strength: 0.5, base_mix: 0.0 };
        close(seen(through, [0; 3]), [0.5, 0.25, 0.0], "in its colour, by its strength");
        close(seen(look::Subsurface { distortion: 0.0, ..through }, [0; 3]), [0.0; 3], "none where the light is before it");
        close(seen(look::Subsurface { base_mix: 1.0, ..through }, [128; 3]), by([linear(128); 3], [1.5, 1.25, 1.0]), "tinted by the surface");
        let dim = dark(0.25).with(|surface| (surface.features.subsurface, surface.look.subsurface) = (true, through)).drawn();
        close(dim, [0.125, 0.0625, 0.0], "by the light it lies in");
        let view = middles()[0].1;
        let slight = -view.dot(Lights::PAGE.key_direction - 1.2 * Vec3::Z);
        close(seen(look::Subsurface { distortion: -1.2, spread: 2.0, ..through }, [0; 3]), [0.5 * slight * slight, 0.25 * slight * slight, 0.0], "narrower by its spread");
    }

    /// A clip may switch a part off in a material whose shader holds it.
    #[test]
    fn a_part_that_is_off_leaves_the_surface_as_it_is() {
        let plain = Surface::lit(BROWN).drawn();
        let off = Surface::lit(BROWN).with(|surface| {
            surface.features = look::Features { scroll: true, light_emission: true, glitter: true, anisotropy: true, parallax: true, distortion: true, subsurface: true, emissions: 1, ..surface.features };
        });
        assert_eq!(off.drawn(), plain);
        assert_eq!(off.seen(&View { tangent: Some([1.0, 0.0, 0.0, 1.0]), ..View::default() })[0], plain);
    }

    #[test]
    fn a_mesh_without_tangents_keeps_its_normal_and_has_no_anisotropic_highlight() {
        let strand = look::Strand { color: [1.0; 4], strength: 1.0, ..Default::default() };
        let brushed = Surface::flat([128; 3]).with(|surface| {
            (surface.features.anisotropy, surface.look.anisotropy) = (true, look::Anisotropy { strands: [strand; 2], add: 1.0, ..Default::default() });
        });
        assert_eq!(brushed.drawn(), Surface::flat([128; 3]).drawn());
        let matcap = |own_normal: u32| Surface::flat([0; 3]).mapped(Map::MatcapNormal0, [255, 128, 128, 255], false).with(|surface| {
            (surface.features.matcaps, surface.features.matcap_normals, surface.matcaps) = (1, 1, vec![quartered(256)]);
            surface.look.matcaps[0] = Matcap { on: 1, texture: 0, replace: 1.0, own_normal, normal_scale: 3.0, ..surface.look.matcaps[0] };
        }).seen(&facing([0.3, -0.4, 0.85], [0.3, -0.4, 0.85]))[0];
        assert_eq!(matcap(1), matcap(0));
    }

    #[test]
    fn a_toon_standard_material_takes_its_main_light_through_its_ramp() {
        let ramped = |level: u8, tint: f32, cap: f32| {
            Surface::lit(BROWN).mapped(Map::Ramp, [level, level, level, 255], false).with(|surface| {
                surface.features.lighting = Lighting::ToonStandard;
                (surface.look.ramp.tint, surface.look.light_cap) = (tint, cap);
            }).drawn()
        };
        let (key, ambient, brown) = (Lights::PAGE.key_color.to_array(), ((Lights::PAGE.sky + Lights::PAGE.ground) * 0.5).to_array(), light(BROWN));
        close(ramped(255, 0.5, 1.0), std::array::from_fn(|k| brown[k] * (key[k] + ambient[k]).min(1.0)), "a ramp whole at every angle draws the albedo as a flat light does");
        close(ramped(0, 0.0, f32::MAX), by(brown, ambient), "one dark at every angle with no shadow tint leaves the ambient alone");
        close(ramped(0, 1.0, f32::MAX), std::array::from_fn(|k| brown[k] * (key[k] * brown[k] + ambient[k])), "a whole shadow tint lends the shade the albedo");
        let ramp = |alter: &dyn Fn(&mut Look)| Surface::lit(BROWN).mapped(Map::Ramp, [0, 0, 0, 255], false).with(|surface| {
            (surface.features.lighting, surface.look.light_cap) = (Lighting::ToonStandard, f32::MAX);
            alter(&mut surface.look);
        }).drawn();
        close(ramp(&|look| look.ramp.boost = 0.5), std::array::from_fn(|k| brown[k] * (key[k] * 0.5 + ambient[k])), "a boost lifts the shade");
        close(ramp(&|look| look.least_brightness = 0.5), std::array::from_fn(|k| brown[k] * (0.5 + ambient[k])), "and a least brightness adds the albedo");
    }

    #[test]
    fn a_poiyomi_ramp_turns_to_the_shade_its_lighting_type_names() {
        let ramped = |level: u8, alter: &dyn Fn(&mut look::Ramp)| {
            Surface::lit(BROWN).mapped(Map::Ramp, [level, level, level, 255], false).with(|surface| {
                surface.features.lighting = Lighting::Ramp;
                surface.look.ramp = look::Ramp { strength: 1.0, kind: 1, start: [1.0, 0.5, 0.0, 1.0], end: [0.0, 0.5, 1.0, 1.0], ..look::Ramp::default() };
                alter(&mut surface.look.ramp);
            })
        };
        let (key, ambient, brown) = (Lights::PAGE.key_color.to_array(), ((Lights::PAGE.sky + Lights::PAGE.ground) * 0.5).to_array(), light(BROWN));
        let direct: [f32; 3] = std::array::from_fn(|k| (ambient[k] + key[k].min(1.0)).min(1.0));
        let indirect = ambient.map(|value| value.min(1.0));
        let under = |light: [f32; 3]| by(brown, light);
        close(ramped(255, &|_| ()).drawn(), under(direct), "a white ramp takes the direct light");
        close(ramped(0, &|ramp| ramp.least = 0.25).drawn(), under([0.25; 3]), "a black one none of it, down to the least");
        close(ramped(0, &|ramp| ramp.strength = 0.0).drawn(), under(direct), "a ramp of no strength is white");
        close(ramped(0, &|_| ()).mapped(Map::Masks, [255, 255, 255, 0], false).drawn(), under(direct), "as is one its shadow mask leaves out");
        close(ramped(0, &|ramp| ramp.kind = 0).drawn(), under(indirect), "type 0 turns to the indirect light");
        close(ramped(0, &|ramp| ramp.kind = 0).mapped(Map::Masks, [255, 51, 255, 255], false).drawn(), under(indirect.map(|value| value * 0.2)), "which is occluded");
        close(ramped(0, &|ramp| (ramp.kind, ramp.dark) = (0, [1.0, 0.5])).drawn(), under(direct.map(|value| value * 0.5)), "or where that is dark, to a share of the direct");
        close(ramped(255, &|ramp| (ramp.kind, ramp.gradient) = (3, [2.0, 3.0])).drawn(), under(by(direct, [1.0, 0.5, 0.0])), "type 3 starts from its own colour");
        close(ramped(255, &|ramp| (ramp.kind, ramp.gradient) = (3, [-2.0, -1.0])).drawn(), under(by(indirect, [0.0, 0.5, 1.0])), "and ends in its other");
    }

    #[test]
    fn a_standard_back_face_is_lit_by_its_own_normal() {
        let turned = Surface::lit([200; 3]).with(|surface| surface.features.lighting = Lighting::Lambert);
        let own = turned.with(|surface| surface.features.keeps_back_normal = true);
        // Both lean from the viewer, the first toward the key light.
        let normals = [[0.4685, 0.7496, -0.5622], [-0.4685, -0.7496, -0.5622]];
        let back = View { back: true, ..facing(normals[0], normals[1]) };
        let key = Lights::PAGE.key_direction.normalize();
        let lit = |toward: f32| (Lights::PAGE.key_color * toward.max(0.0) + (Lights::PAGE.sky + Lights::PAGE.ground) * 0.5).to_array();
        let (drawn, drawn_turned) = (own.seen(&back), turned.seen(&back));
        for (at, normal) in normals.into_iter().enumerate() {
            let toward = Vec3::from(normal).normalize().dot(key);
            close(drawn[at], by(light([200; 3]), lit(toward)), &format!("{normal:?} lit by its own normal"));
            close(drawn_turned[at], by(light([200; 3]), lit(-toward)), &format!("{normal:?} lit by its normal turned to the viewer"));
        }
        // 218 leans the normal along the bitangent by 0.71.
        let bumped = own.mapped(Map::Normal, [128, 218, 0, 255], false).with(|surface| surface.features.normal = true);
        let square = View { back: true, tangent: Some([1.0, 0.0, 0.0, -1.0]), ..facing([0.0, 0.0, -1.0], [0.0, 0.0, -1.0]) };
        close(bumped.seen(&square)[0], by(light([200; 3]), lit(Vec3::new(0.0, 0.71, -0.704).dot(key))), "its normal map leans it along its own bitangent");
        // A metal keeps none of its diffuse light.
        let metal = own.with(|surface| {
            surface.features.brdf = true;
            surface.look.brdf = Brdf { levels: [1.0, 0.5, 1.0, 1.0], specular_tint: [1.0; 4], reflection_tint: [0.0; 4], cube: -1, form: BrdfForm::Grazing as u32, ..Brdf::default() };
        });
        let normal = Vec3::from(normals[0]).normalize();
        let view = Vec3::new(0.1, 0.0, 0.4).normalize();
        let half_way = (key + view).normalize();
        let (nl, nv, nh, lh, rough) = (normal.dot(key), normal.dot(view).abs(), normal.dot(half_way), key.dot(half_way), 0.25f32);
        let visible = 0.5 / (nl * (nv * (1.0 - rough) + rough) + nv * (nl * (1.0 - rough) + rough) + 1e-5);
        let spread = (nh * rough * rough - nh) * nh + 1.0;
        let fresnel = linear(200) + (1.0 - linear(200)) * (1.0 - lh).powi(5);
        let highlight = Lights::PAGE.key_color * (visible * rough * rough / (spread * spread) * nl * nl * fresnel);
        close(metal.seen(&back)[0], highlight.to_array(), "its highlight takes the magnitude of its lean from the view");
    }

    #[test]
    fn a_normal_map_turns_the_light_as_a_mesh_turned_that_way_does() {
        let lambert = Surface::lit([200; 3]).with(|surface| surface.features.lighting = Lighting::Lambert);
        let mapped = |texel: [u8; 4]| lambert.mapped(Map::Normal, texel, false).with(|surface| surface.features.normal = true);
        let view = |sign: f32| View { tangent: Some([1.0, 0.0, 0.0, sign]), ..View::default() };
        // 218 is 0.71 of the way to an axis, its square half.
        let slant = |x: f32, y: f32| lambert.seen(&facing([x * 0.71, y * 0.71, 0.704], [0.0, 0.0, 1.0]))[0];
        for (texel, sign, expected, why) in [
            ([128, 128, 255, 255], 1.0, slant(0.0, 0.0), "a flat map leaves the normal"),
            ([218, 128, 0, 255], 1.0, slant(1.0, 0.0), "red leans it along the tangent"),
            ([128, 218, 0, 255], 1.0, slant(0.0, 1.0), "green along the bitangent"),
            ([128, 218, 0, 255], -1.0, slant(0.0, -1.0), "which a mirrored tangent turns over"),
        ] {
            let drawn = mapped(texel).seen(&view(sign))[0];
            assert!(drawn.iter().zip(expected).all(|(&a, b)| a.abs_diff(b) <= 3), "{why}: {drawn:?}, expected {expected:?}");
        }
        assert!(slant(0.0, 1.0)[0] > slant(0.0, -1.0)[0] + 60, "the leans differ in light");
        let unscaled = mapped([218, 218, 0, 255]).with(|surface| surface.look.normal_scale = 0.0).seen(&view(1.0))[0];
        assert!(unscaled.iter().zip(slant(0.0, 0.0)).all(|(&a, b)| a.abs_diff(b) <= 1), "a map at no scale leaves it flat: {unscaled:?}");
    }

    #[test]
    fn a_dissolve_turns_the_surface_to_its_colour_where_its_noise_is_passed() {
        let dissolving = |amount: f32| {
            Surface::flat(BROWN).mapped(Map::DissolveNoise, [128, 128, 128, 255], false).with(|surface| {
                surface.features.dissolve = true;
                surface.look.dissolve = Dissolve { color: [0.0, 1.0, 0.0, 1.0], noise_st: look::PLAIN_ST, detail_st: look::PLAIN_ST, amount, ..Dissolve::default() };
            })
        };
        close(dissolving(0.0).drawn(), light(BROWN), "undissolved");
        close(dissolving(0.4).drawn(), light(BROWN), "short of its noise");
        close(dissolving(0.6).drawn(), [0.0, 1.0, 0.0], "past it");
        let edged = dissolving(0.45).with(|surface| (surface.look.dissolve.width, surface.look.dissolve.hardness, surface.look.dissolve.edge) = (0.5, 1.0, [1.0, 0.0, 0.0, 1.0]));
        close(edged.drawn(), [1.0, 0.0, 0.0], "within its edge");
        let under = dissolving(0.6).mapped(Map::Decal0, [0, 0, 255, 255], true).with(|surface| (surface.features.decals, surface.look.decals[0]) = (1, Look::decal()));
        close(under.drawn(), [0.0, 0.0, 1.0], "a decal lies over what has dissolved");
        close(dissolving(0.6).mapped(Map::RimMasks, [255, 255, 0, 255], false).drawn(), light(BROWN), "where its mask covers none it stays");
    }

    /// Black over its left half and white over its right.
    fn halved() -> Image {
        Image { width: 2, height: 1, rgba: [[0, 0, 0, 255], [255; 4]].concat() }
    }

    #[test]
    fn a_dissolve_follows_each_of_its_settings() {
        const GREEN: [f32; 3] = [0.0, 1.0, 0.0];
        let drawn = |noise: Image, seconds: f64, alter: &dyn Fn(&mut Surface)| {
            let surface = Surface::flat(BROWN).with(|surface| {
                surface.maps.push((Map::DissolveNoise, noise, false));
                (surface.features.dissolve, surface.alpha) = (true, Alpha::Blend);
                surface.look.dissolve = Dissolve { color: [0.0, 1.0, 0.0, 1.0], noise_st: look::PLAIN_ST, detail_st: look::PLAIN_ST, ..Dissolve::default() };
                surface.look.themes[1] = Theme { hsv: [2.0 / 3.0, 1.0, 1.0, 1.0], ..Theme::default() };
                alter(surface);
            });
            surface.seen(&View { seconds, uv: [0.25, 0.5], ..View::default() })[0]
        };
        let (brown, low, high) = (light(BROWN), one([128; 4]), one([230; 4]));
        let of = |noise: &Image, alter: &dyn Fn(&mut Dissolve)| drawn(noise.clone(), 0.0, &|surface| alter(&mut surface.look.dissolve));
        close(of(&high, &|dissolve| dissolve.amount = 0.3), brown, "short of its noise");
        close(of(&high, &|dissolve| (dissolve.amount, dissolve.noise_inverted) = (0.3, 1)), GREEN, "past it inverted");
        let clear = of(&low, &|dissolve| (dissolve.amount, dissolve.color[3]) = (1.0, 0.25));
        near(clear[3], 0.25, "what has dissolved takes its colour's alpha");
        close(of(&low, &|dissolve| (dissolve.amount, dissolve.color, dissolve.emission) = (1.0, [0.0, 0.25, 0.0, 1.0], 1.0)), [0.0, 0.5, 0.0], "and glows");
        close(of(&low, &|dissolve| (dissolve.amount, dissolve.width, dissolve.hardness, dissolve.edge, dissolve.edge_emission) = (0.45, 0.5, 1.0, [0.25, 0.0, 0.0, 1.0], 1.0)), [0.5, 0.0, 0.0], "as its edge does");
        close(of(&low, &|dissolve| (dissolve.amount, dissolve.color_theme) = (1.0, 2)), [0.0, 0.0, 1.0], "its colour may be a theme's");
        let returning = |seconds: f64| drawn(low.clone(), seconds, &|surface| surface.look.dissolve.continuous = std::f32::consts::PI);
        close(returning(10.0), GREEN, "on its own it dissolves");
        close(returning(30.0), brown, "and returns");
        let panned = |seconds: f64| drawn(halved(), seconds, &|surface| (surface.look.dissolve.amount, surface.look.dissolve.noise_pan) = (0.5, [0.5, 0.0]));
        close(panned(0.0), GREEN, "over the dark of its noise");
        close(panned(20.0), brown, "which its pan carries away");
        let detailed = |smoothing: f32, detail: f32| drawn(high.clone(), 0.0, &|surface| {
            surface.maps.push((Map::DissolveDetail, one([255; 4]), false));
            (surface.look.dissolve.amount, surface.look.dissolve.detail, surface.look.dissolve.smoothing) = (0.05, detail, smoothing);
        });
        close(detailed(0.0, 0.0), brown, "with no detail");
        close(detailed(0.0, 1.0), GREEN, "its detail noise wears its noise down");
        close(detailed(1.0, 1.0), brown, "less where it has barely begun, smoothed");
    }

    #[test]
    fn vertices_of_a_dropped_uv_tile_are_not_drawn() {
        // Tile 6 is the third column of the second row up; glTF's V of a tile's middle there is -0.5.
        let covered = |dropped: u32, second_uv: [f32; 2]| Surface::flat(BROWN).with(|surface| surface.look.dropped = dropped).seen(&View { second_uv, ..View::default() })[0][3];
        assert_eq!([covered(1 << 6, [2.5, -0.5]), covered(!(1 << 6), [2.5, -0.5]), covered(!0, [4.5, 0.5])], [0, 255, 255]);
    }

    #[test]
    fn a_material_draws_its_alpha_with_its_alpha_added() {
        let drawn = |(alpha, cutoff): (Alpha, f32), alpha_add: f32| {
            let mut builder = crate::vrm::tests::Builder::figure(serde_json::json!({}));
            let position = builder.accessor("VEC3", &[-0.5, 0.0, 0.0, 0.5, 0.0, 0.0, 0.5, 1.0, 0.0, -0.5, 1.0, 0.0]);
            let normal = builder.accessor("VEC3", &[0.0, 0.0, 1.0].repeat(4));
            let indices = builder.indices(&[0, 1, 2, 0, 2, 3]);
            builder.set("nodes", serde_json::json!([{"mesh": 0}]));
            builder.set("meshes", serde_json::json!([{"primitives": [{"attributes": {"POSITION": position, "NORMAL": normal}, "indices": indices, "material": 0}]}]));
            builder.set("materials", serde_json::json!([{"pbrMetallicRoughness": {"baseColorFactor": [1.0, 1.0, 1.0, 0.75]}}]));
            let mut model = Model::parse(&builder.glb()).unwrap();
            (model.materials[0].alpha, model.materials[0].cutoff, model.materials[0].discards) = (alpha, cutoff, alpha == Alpha::Cutout || cutoff > 0.0);
            model.materials[0].alpha_add = alpha_add;
            let pixels = draw(&model, &model.rest(), [64, 64], [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None], Vec3::ZERO);
            pixel(&pixels, 128, 32, 32)[3]
        };
        assert_eq!(drawn((Alpha::Blend, 0.0), 0.0), 191, "a blended surface covers by its colour's alpha");
        assert_eq!(drawn((Alpha::Blend, 0.0), -0.5), 64, "lowered by what is added");
        assert_eq!(drawn((Alpha::Blend, 0.0), 0.5), 255, "and no further than whole");
        assert_eq!(drawn((Alpha::Cutout, 0.5), 0.0), 255);
        assert_eq!(drawn((Alpha::Cutout, 0.5), -0.5), 0, "a cutout tests its cutoff against the alpha with the addition");
        assert_eq!(drawn((Alpha::Cutout, 0.0), -1.0), 255, "clamped before the cutoff reads it");
        assert_eq!([0.7, 0.8].map(|cutoff| drawn((Alpha::Blend, cutoff), 0.0)), [191, 0], "a blended surface leaves out what its cutoff does");
    }

    fn coated(coat: Coat) -> Surface {
        Surface::lit([64; 3]).with(|surface| (surface.features.coat, surface.look.coat) = (true, Coat { specular_tint: [1.0; 4], reflection_tint: [1.0; 4], st: look::PLAIN_ST, cube: -1, ..coat }))
    }

    #[test]
    fn a_clear_coat_brightens_its_material_where_its_map_masks_it_and_follows_its_offset() {
        let coat = |strength: f32, offset: f32| {
            let mut surface = coated(Coat { levels: [strength, 0.9, 1.0, 1.0], fresnel: 1.0, gsaa: [0.15, 0.1], ..Coat::default() });
            surface.look.coat.st[2] = offset;
            surface.maps.push((Map::Coat, Image { width: 2, height: 1, rgba: vec![255, 255, 255, 255, 0, 255, 255, 255] }, false));
            surface.seen(&View { uv: [0.25, 0.5], ..View::default() })[0]
        };
        let plain = Surface::lit([64; 3]).drawn();
        let near = |a: [u8; 4], b: [u8; 4]| a.iter().zip(b).all(|(&a, b)| a.abs_diff(b) <= 1);
        let (bare, wet, dry) = (coat(0.0, 0.0), coat(1.0, 0.0), coat(1.0, 0.5));
        assert!(near(bare, plain), "a coat of no strength draws as no coat: {bare:?} {plain:?}");
        assert!(wet[..3].iter().zip(&bare[..3]).all(|(&a, &b)| a > b + 8), "the coat adds its sheen where the map's mask is full: {wet:?} over {bare:?}");
        assert!(near(dry, bare), "half the map over, its mask is empty: {dry:?}");
    }

    #[test]
    fn a_reflecting_metal_reflects_its_cube_through_its_albedo_and_a_dielectric_keeps_most_of_its_light() {
        let brdf = |levels: [f32; 4], tint: [f32; 4]| Brdf { levels, specular_tint: tint, reflection_tint: [1.0; 4], cube: -1, form: BrdfForm::Grazing as u32, ..Brdf::default() };
        let (white, green) = ([1.0; 4], [0.0, 1.0, 0.0, 1.0]);
        let red = Surface::lit([255, 0, 0]);
        let surface = |brdf: Brdf| red.with(|surface| (surface.features.brdf, surface.look.brdf) = (true, brdf));
        let plain = red.drawn();
        let lit = |k: usize| linear(plain[k]);
        let unassigned = Lights::PAGE.unassigned_reflection.x;
        close(surface(brdf([0.0, 1.0, 0.0, 0.0], white)).drawn(), std::array::from_fn(lit), "a surface neither reflecting nor highlighted draws as one without");
        // The cube Unity hands a material naming none, met square on: a metal's reflectance is its albedo and it keeps none of its light.
        let metal = surface(brdf([1.0, 1.0, 1.0, 0.0], white));
        close(metal.drawn(), [unassigned, 0.0, 0.0], "a smooth red metal reflects the unassigned cube in red alone");
        let dark = Lights { unassigned_reflection: Vec3::ZERO, ..Lights::PAGE };
        close(metal.seen(&View { shader: Arc::new(dark.shader(BINDINGS)), ..View::default() })[0], [0.0; 3], "and reflects the unassigned cube the lights hand it");
        close(metal.mapped(Map::Brdf, [255, 255, 128, 255], false).drawn(), [unassigned * 128.0 / 255.0 + lit(0) * (1.0 - 128.0 / 255.0), 0.0, 0.0], "its map scales its reflection, which gives back the light it does not take");
        let reflected = 0.04 * unassigned;
        let kept = |mirror: f32| [lit(0) * 0.96 + mirror, mirror, mirror];
        close(surface(brdf([0.0, 1.0, 1.0, 0.0], white)).drawn(), kept(reflected), "a dielectric keeps 96% of its light and reflects 4% of the cube");
        let shone = surface(brdf([0.0, 0.3, 0.0, 4.0], green)).drawn();
        assert!(shone[1] > plain[1] + 8 && shone[0].abs_diff(plain[0]) <= 1 && shone[2].abs_diff(plain[2]) <= 1, "a green-tinted highlight of the key light adds green alone: {shone:?} over {plain:?}");
        let unlit = surface(brdf([0.0, 0.3, 0.0, 4.0], green)).with(|surface| surface.look.post.light_scale = 0.0).drawn();
        assert_eq!(unlit, plain, "and none where the light is scaled to nothing");
        let exposed = surface(Brdf { form: BrdfForm::Exposed as u32, ..brdf([0.0, 0.3, 0.0, 4.0], green) }).drawn();
        assert!((exposed[1] as f32 - encoded(lit(1) + (linear(shone[1]) - lit(1)) / std::f32::consts::PI)).abs() <= 2.0, "a shader with exposure occlusion lights its highlight a π dimmer: {exposed:?} against {shone:?}");
        let visibility = Lights::PAGE.key_color.length() / 4.0;
        let seen = ((1.0 + visibility).powf((-16.0f32 * 0.002 - 1.0).exp2()) - 1.0 + visibility).clamp(0.0, 1.0);
        assert!(seen < 0.9, "the case below dims: {seen}");
        let mirror = brdf([0.0, 1.0, 1.0, 0.0], white);
        close(surface(Brdf { form: BrdfForm::Exposed as u32, exposure_occlusion: 4.0, ..mirror }).drawn(), kept(reflected * seen), "and dims its reflection under a key light below its exposure occlusion");
        let fresnel = |front: f32, back: f32| surface(Brdf { form: BrdfForm::Fresnel as u32, fresnel: [front, back], ..mirror }).drawn();
        close(fresnel(0.0, 1.0), kept(unassigned), "a shader up to 9.1 whose Fresnel takes a front face none of the way reflects the whole cube there");
        close(fresnel(1.0, 0.0), kept(reflected), "and all of the way reflects the dielectric's 4% square on");
    }

    // Red tells the quarter of longitudes a direction lies in, about +X, +Z, -X and -Z in turn; green the top third of
    // latitudes from the rest; blue the level, in no order a wrong level or mix could match.
    const QUARTERS: [u8; 4] = [26, 51, 77, 102];
    const TOP: u8 = 77;
    const REST: u8 = 26;
    const LEVELS: [u8; 7] = [0, 77, 13, 102, 26, 128, 51];
    const CUBE_ALPHA: u8 = 2;

    fn telling_cube() -> Image {
        Image {
            width: FALLBACK_WIDTH,
            height: FALLBACK_LEVELS * FALLBACK_LEVEL_HEIGHT,
            rgba: (0..FALLBACK_LEVELS * FALLBACK_LEVEL_HEIGHT).flat_map(|y| (0..FALLBACK_WIDTH).flat_map(move |x| {
                let quarter = (x + FALLBACK_WIDTH / 8) % FALLBACK_WIDTH / (FALLBACK_WIDTH / 4);
                [QUARTERS[quarter as usize], if y % FALLBACK_LEVEL_HEIGHT < FALLBACK_LEVEL_HEIGHT / 3 { TOP } else { REST }, LEVELS[(y / FALLBACK_LEVEL_HEIGHT) as usize], CUBE_ALPHA]
            })).collect(),
        }
    }

    /// The light a byte of `telling_cube` holds.
    fn told(byte: u8) -> f32 {
        byte as f32 / 255.0 * CUBE_ALPHA as f32 / 255.0 * FALLBACK_RANGE
    }

    #[test]
    fn a_cube_map_lays_its_cube_over_the_albedo_by_its_blend_and_glows_along_its_direction() {
        use std::f32::consts::PI;
        const VIEW: u32 = 0;
        const REFLECTION: u32 = 1;
        const NORMAL: u32 = 2;
        let layer = CubeMap { color: [1.0; 4], intensity: 1.0, direction: REFLECTION, normal: 1.0, cube: -1, ..CubeMap::default() };
        let laid = |rgb: [u8; 3], layer: CubeMap| Surface::flat(rgb).with(|surface| {
            (surface.features.cube_map, surface.look.cube_map, surface.cubes) = (true, layer, vec![telling_cube()]);
        });
        let grey = [linear(64); 3];
        close(laid([64; 3], layer).drawn(), grey, "a cube map laid at no amount and glowing by none draws as none");
        for (direction, turn, quarter, why) in [
            (REFLECTION, Quat::IDENTITY, 1, "a surface facing the eye along model +Z reflects +Z"),
            (NORMAL, Quat::IDENTITY, 1, "its normal is +Z"),
            (VIEW, Quat::IDENTITY, 3, "and the view runs on to -Z"),
            (REFLECTION, Quat::from_rotation_y(PI / 2.0), 2, "a quarter turn left reflects model -X"),
        ] {
            let glowing = laid([0; 3], CubeMap { direction, emission: 1.0, cube: 0, ..layer }).seen(&View { turn, ..View::default() })[0];
            close(glowing, [told(QUARTERS[quarter]), told(REST), told(LEVELS[0])], why);
        }
        let [x, y, z, w] = Lights::PAGE.unassigned_cube_map.to_array();
        let whole = |blend: ColorBlend| CubeMap { blend: blend as u32, amount: 1.0, ..layer };
        close(laid([64; 3], whole(ColorBlend::Replace)).drawn(), std::array::from_fn(|k| grey[k] + ([x, y, z][k] - grey[k]) * w), "a material naming no cube takes the unassigned one in its place");
        close(laid([64; 3], whole(ColorBlend::Multiply)).drawn(), std::array::from_fn(|k| grey[k] * (1.0 + ([x, y, z][k] - 1.0) * w)), "or multiplied by it");
        close(laid([64; 3], whole(ColorBlend::Add)).drawn(), std::array::from_fn(|k| grey[k] + [x, y, z][k] * w), "or it added");
        let unlaid = Lights { unassigned_cube_map: Vec4::new(1.0, 1.0, 1.0, 0.0), ..Lights::PAGE };
        close(laid([64; 3], whole(ColorBlend::Replace)).seen(&View { shader: Arc::new(unlaid.shader(BINDINGS)), ..View::default() })[0], grey, "at the alpha the lights hand it");
        close(laid([64; 3], CubeMap { amount: 1.0, cube: 0, ..layer }).mapped(Map::Masks, [0, 255, 255, 255], false).drawn(), grey, "where its mask covers none it is not laid");
    }

    #[test]
    fn every_figure_entry_compiles_with_every_feature_and_with_none() {
        for shading in Shading::every() {
            for (stage, entry) in [(naga::ShaderStage::Vertex, "vertex"), (naga::ShaderStage::Fragment, "depth"), (naga::ShaderStage::Fragment, "fragment"), (naga::ShaderStage::Fragment, "cutout")] {
                spirv(&AVATAR_SHADER, stage, entry, &shading.constants()).unwrap();
            }
        }
    }

    #[test]
    fn a_clear_coat_reflects_its_fallback_along_the_reflection_in_model_space_at_its_roughness() {
        use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, PI};
        // `Surface::seen` reads the pixel at (8, 16) of 32 across a 0.4 m window, from an eye 0.4 m before its centre,
        // and the figure is HEIGHT times its model's size.
        let place = |pixel: f32| -0.2 + (pixel + 0.5) * 0.4 / 32.0;
        let normal_at = |[left, right]: [Vec3; 2], pixel: f32| {
            let x = place(pixel) / crate::HEIGHT;
            (right * (1.0 + x) - left * x).normalize()
        };
        let view = (Vec3::new(0.0, 0.0, 0.4) - Vec3::new(place(8.0), -place(16.0), 0.0)).normalize();
        const F0: f32 = 0.220916301;
        let reflected = |quarter: usize, top: bool, smoothness: f32, gsaa: [f32; 2], normal: [Vec3; 2], fresnel_strength: Option<f32>, exposure_occlusion: f32| {
            let perceptual = 1.0 - smoothness;
            let curvature = (normal_at(normal, 9.0) - normal_at(normal, 8.0)).length_squared();
            let widened = (perceptual.powi(4) + (2.0 * gsaa[0] * curvature).min(gsaa[1])).clamp(0.0, 1.0).powf(0.25);
            let rough = (widened * widened).max(0.002);
            let nv = normal_at(normal, 8.0).dot(view).clamp(0.0, 1.0);
            let (roughness, mirror) = match fresnel_strength {
                None => (perceptual * (1.7 - 0.7 * perceptual), 1.0),
                Some(strength) => {
                    let visibility = (Lights::PAGE.key_color.length() / exposure_occlusion).clamp(0.0, 1.0);
                    let seen = if exposure_occlusion > 0.0 { ((nv + visibility).powf((-16.0 * rough - 1.0).exp2()) - 1.0 + visibility).clamp(0.0, 1.0) } else { 1.0 };
                    (widened, (F0 + (F0 + (1.0 - F0) * strength) * 0.5 * (1.0 - nv).powi(5)) * seen)
                }
            };
            let lod = (6.0 * roughness).clamp(0.0, 6.0);
            let (low, high) = (lod.floor() as usize, (lod.floor() as usize + 1).min(6));
            let level = told(LEVELS[low]) + (told(LEVELS[high]) - told(LEVELS[low])) * lod.fract();
            [told(QUARTERS[quarter]), told(if top { TOP } else { REST }), level].map(|channel| channel * mirror / (rough * rough + 1.0))
        };
        let flat_light = (Lights::PAGE.key_color + (Lights::PAGE.sky + Lights::PAGE.ground) * 0.5).to_array();
        let facing = [Vec3::Z; 2];
        // Bent 40 degrees across the left quad, so the normal changes from each pixel to the next.
        let bent = [Vec3::new(-0.839, 0.0, 1.0).normalize(), Vec3::Z];
        // Seen at a glance, which is where the Fresnel strength shows.
        let glanced = [Vec3::new(-0.906, 0.0, 0.423); 2];
        const OFF: [f32; 2] = [0.0, 0.0];
        const WIDENING: [f32; 2] = [25.0, 0.1];
        let old = |quarter, top, smoothness| reflected(quarter, top, smoothness, OFF, facing, None, 0.0);
        let mut drawn_sheens = Vec::new();
        // The quad faces the viewer along the placed +Z, so it reflects the model direction its turn takes there.
        for (smoothness, gsaa, fresnel_strength, exposure_occlusion, cube, lit_cube, turn, normal, sheen, why) in [
            (1.0, OFF, None, 0.0, 0, false, Quat::IDENTITY, facing, old(1, false, 1.0), "a smooth coat reflects model +Z at the sharpest level"),
            (1.0, OFF, None, 0.0, 0, false, Quat::from_rotation_y(FRAC_PI_2), facing, old(2, false, 1.0), "a quarter turn left reflects model -X"),
            (1.0, OFF, None, 0.0, 0, false, Quat::from_rotation_y(-FRAC_PI_2), facing, old(0, false, 1.0), "a quarter turn right reflects model +X, across the image's seam"),
            (1.0, OFF, None, 0.0, 0, false, Quat::from_rotation_y(PI), facing, old(3, false, 1.0), "a half turn reflects model -Z"),
            (1.0, OFF, None, 0.0, 0, false, Quat::from_rotation_x(FRAC_PI_4), facing, old(1, true, 1.0), "a figure tipped forward reflects what is above it"),
            (1.0, OFF, None, 0.0, 0, false, Quat::from_rotation_x(-FRAC_PI_4), facing, old(1, false, 1.0), "and tipped back, what is below"),
            (0.5, OFF, None, 0.0, 0, false, Quat::IDENTITY, facing, old(1, false, 0.5), "a half-smooth coat mixes the two levels about its roughness"),
            (0.0, OFF, None, 0.0, 0, false, Quat::IDENTITY, facing, old(1, false, 0.0), "a rough coat reflects the blurriest level"),
            (1.5, OFF, None, 0.0, 0, false, Quat::IDENTITY, facing, old(1, false, 1.5), "a smoothness past one stays on the sharpest level"),
            (1.0, OFF, None, 0.0, -1, false, Quat::IDENTITY, facing, [Lights::PAGE.unassigned_reflection.x; 3], "a coat without a fallback reflects the unassigned cube"),
            (1.0, OFF, None, 0.0, -1, true, Quat::IDENTITY, facing, flat_light.map(|light| Lights::PAGE.unassigned_reflection.x * light), "a lit fallback takes the light the albedo is multiplied by"),
            (1.0, WIDENING, None, 0.0, 0, false, Quat::IDENTITY, bent, reflected(1, false, 1.0, WIDENING, bent, None, 0.0), "a smooth coat without a Fresnel strength stays sharp over a bend"),
            (1.0, WIDENING, Some(1.0), 0.0, 0, false, Quat::IDENTITY, bent, reflected(1, false, 1.0, WIDENING, bent, Some(1.0), 0.0), "with one, the bend blurs it by its widened roughness"),
            (1.0, WIDENING, Some(1.0), 0.0, 0, false, Quat::IDENTITY, facing, reflected(1, false, 1.0, WIDENING, facing, Some(1.0), 0.0), "and a flat surface stays sharp"),
            (0.5, OFF, Some(1.0), 0.0, 0, false, Quat::IDENTITY, facing, reflected(1, false, 0.5, OFF, facing, Some(1.0), 0.0), "its level is its roughness, not Unity's curve of it"),
            (1.0, OFF, Some(0.0), 0.0, 0, false, Quat::IDENTITY, glanced, reflected(3, false, 1.0, OFF, glanced, Some(0.0), 0.0), "a glance with no Fresnel strength"),
            (1.0, OFF, Some(1.0), 0.0, 0, false, Quat::IDENTITY, glanced, reflected(3, false, 1.0, OFF, glanced, Some(1.0), 0.0), "a glance at full Fresnel strength"),
            (1.0, OFF, Some(1.0), 4.0, 0, false, Quat::IDENTITY, facing, reflected(1, false, 1.0, OFF, facing, Some(1.0), 4.0), "an exposure occlusion above the key light dims the reflection"),
        ] {
            let drawn = |strength: f32| {
                coated(Coat { levels: [strength, smoothness, 1.0, 0.0], gsaa, fresnel: fresnel_strength.unwrap_or(0.0), grazing: fresnel_strength.is_some() as u32, exposure_occlusion, lit_cube: lit_cube as u32, ..Coat::default() })
                    .with(|surface| {
                        (surface.look.coat.cube, surface.cubes) = (cube, vec![telling_cube()]);
                        if lit_cube {
                            surface.features.lighting = Lighting::Flat;
                        }
                    })
                    .seen(&View { normals: [normal; 2], turn, ..View::default() })[0]
            };
            let (bare, wet) = (drawn(0.0), drawn(1.0));
            close(wet, std::array::from_fn(|channel| linear(bare[channel]) + sheen[channel]), why);
            drawn_sheens.push(wet);
        }
        let apart = |a: usize, b: usize| drawn_sheens[a].iter().zip(drawn_sheens[b]).any(|(&a, b)| a.abs_diff(b) > 8);
        assert!(apart(11, 12), "over a bend the widened roughness draws another level than the unwidened: {:?} {:?}", drawn_sheens[11], drawn_sheens[12]);
        assert!(apart(15, 16), "the Fresnel strength shows at a glance: {:?} {:?}", drawn_sheens[15], drawn_sheens[16]);
        assert!(apart(13, 17), "the exposure occlusion shows: {:?} {:?}", drawn_sheens[13], drawn_sheens[17]);
    }

    #[test]
    fn a_cube_of_another_size_is_refused_at_upload() {
        let mut model = Model::parse(&figure()).unwrap();
        model.looks.cubes = vec![Image { width: 2, height: 2, rgba: vec![0; 16] }];
        let renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [16, 16], 1.0).unwrap();
        assert!(renderer.appearance(&model, &model.skinned().unwrap()).is_err());
    }

    #[test]
    fn a_material_is_drawn_baked_only_while_its_numbers_are_the_baked_ones() {
        let model = Model::parse(&figure()).unwrap();
        let mut skinned = model.skinned().unwrap();
        let changed = skinned.morph(&model.rest().weights);
        let (worlds, placement) = crate::vrm::Fit::new(&model, &skinned, crate::HEIGHT).stand(&model, &mut model.rest(), crate::FLOOR);
        let gpu = Rc::new(Gpu::new(None).unwrap());
        let renderer = || Renderer::new(gpu.clone(), [64; 2], crate::HEIGHT / PAGE_HEIGHT).unwrap();
        let read = |renderer: &mut Renderer, appearance: &mut Appearance| {
            appearance.update(&skinned, &worlds, placement, &changed);
            renderer.render(appearance, [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None], Mat4::IDENTITY, 64).unwrap();
            renderer.read().unwrap()
        };
        let mut moved = model.materials[0].clone();
        (moved.base, moved.shade) = ([0.1, 0.7, 0.2, 1.0], [0.1, 0.7, 0.2]);
        let show = |appearance: &mut Appearance, material: &crate::vrm::Material| appearance.rematerial(&mut crate::evaluated::Shown { materials: vec![(0, material.clone())], moved: [0].into(), ..Default::default() });
        let mut plain = renderer();
        let mut unbaked = plain.appearance(&model, &skinned).unwrap();
        let rest = read(&mut plain, &mut unbaked);
        show(&mut unbaked, &moved);
        let green = read(&mut plain, &mut unbaked);
        assert_ne!(rest, green);

        let alike = |a: &[u8], b: &[u8]| a.iter().zip(b).all(|(a, b)| a.abs_diff(*b) <= 1);
        let mut renderer = renderer();
        let mut appearance = renderer.appearance(&model, &skinned).unwrap();
        let settle = |renderer: &mut Renderer, appearance: &mut Appearance| {
            for _ in 0..3000 {
                renderer.bake(appearance);
                if appearance.fits.iter().all(|fits| *fits) { return; }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("never baked");
        };
        (0..STILL - 1).for_each(|_| renderer.bake(&mut appearance));
        assert!(renderer.baker.is_none(), "none is asked for before it has stood still for long enough");
        settle(&mut renderer, &mut appearance);
        let baked = |appearance: &Appearance| appearance.scene.draws(Vec3::ZERO).into_iter().any(|(drawn, place)| drawn.material == 0 && appearance.pipeline(0, place) != appearance.pipelines[place]);
        assert!(baked(&appearance) && alike(&read(&mut renderer, &mut appearance), &rest));
        show(&mut appearance, &moved);
        assert!(!baked(&appearance) && alike(&read(&mut renderer, &mut appearance), &green), "a moved one is drawn by its numbers");
        show(&mut appearance, &model.materials[0]);
        assert!(baked(&appearance) && alike(&read(&mut renderer, &mut appearance), &rest), "and by its bake once they are back");
        show(&mut appearance, &moved);
        settle(&mut renderer, &mut appearance);
        assert!(baked(&appearance));
        for _ in 0..RING + 1 {
            assert!(alike(&read(&mut renderer, &mut appearance), &green), "one that stays moved is baked again");
        }
        let late = appearance.order(0).fill(&renderer.tailor.maker, &AtomicBool::new(false)).unwrap().unwrap();
        let order = appearance.order(0);
        show(&mut appearance, &model.materials[0]);
        assert!(order.fill(&renderer.tailor.maker, &AtomicBool::new(false)).unwrap().is_none(), "one for numbers it has left is not made");
        settle(&mut renderer, &mut appearance);
        appearance.arrivals.0.send((0, late)).unwrap();
        renderer.bake(&mut appearance);
        assert!(baked(&appearance), "nor does one that comes late put out the one it has");
    }

    #[test]
    fn a_slot_draws_the_material_a_clip_has_put_in_it() {
        let model = Model::parse(&crate::vrm::tests::exporter_fixture()).unwrap();
        let skinned = model.skinned().unwrap();
        let renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [16, 16], 1.0).unwrap();
        let mut appearance = renderer.appearance(&model, &skinned).unwrap();
        appearance.scene.hidden.clear();
        let filled = |appearance: &Appearance, slot: (usize, usize)| appearance.scene.draws(Vec3::ZERO).into_iter().filter(|(drawn, pipeline)| drawn.slot == Some(slot) && !drawn.outline && *pipeline == drawn.pipeline).map(|(drawn, _)| drawn.material).collect::<Vec<_>>();
        let slot = skinned.draws.iter().find_map(|draw| draw.slot).expect("the fixture's clips swap a drawn slot");
        let rest = model.slots()[&slot];
        assert_eq!(filled(&appearance, slot), [rest]);
        let other = skinned.draws.iter().find(|draw| draw.slot == Some(slot) && draw.material != rest).unwrap().material;
        appearance.rematerial(&mut crate::evaluated::Shown { slots: HashMap::from([(slot, other)]), ..Default::default() });
        assert_eq!(filled(&appearance, slot), [other], "in place of the one it held");
    }

    #[test]
    fn a_layered_material_draws_in_a_clips_colour_from_a_resting_channel_of_0_or_above_1() {
        use avatar_core::model::{Binding, Material, MaterialProperty::{self, Color, Float}, ShaderFamily, TextureIndex, TextureProperty};
        use crate::vrm::expressions::Parameters;
        let bytes = crate::vrm::tests::unity_fixture();
        let texture = || MaterialProperty::Texture(TextureProperty { texture: Some(TextureIndex(0)), cubemap: None, tiling: [1.0; 2], offset: [0.0; 2] });
        let drawn = |dress: &dyn Fn(&mut Material), saved: [f32; 4], clip: Option<[f32; 4]>| {
            let mut avatar = avatar_core::read(&bytes).unwrap();
            let recolours = |binding: &Binding| matches!(binding, Binding::MaterialProperty { property, .. } if property.starts_with("_Color."));
            let body = avatar.model.clips.iter().flat_map(|clip| &clip.curves).find_map(|curve| match &curve.binding {
                Binding::MaterialProperty { node, .. } if recolours(&curve.binding) => Some(*node),
                _ => None,
            }).expect("the fixture's clips recolour a renderer");
            for material in avatar.model.renderers.iter().find(|renderer| renderer.node == body).unwrap().materials.clone() {
                let record = &mut avatar.model.materials[material.0 as usize];
                dress(record);
                record.declared.extend([("_Color".to_owned(), Color(saved)), ("_MainTex".to_owned(), texture())]);
            }
            for own in &mut avatar.model.clips {
                let Some(clip) = clip else {
                    own.curves.retain(|curve| !recolours(&curve.binding));
                    continue;
                };
                // Another of the fixture's layers adds the resting colour to what these clips hold.
                let held: [f32; 4] = std::array::from_fn(|at| if own.name == "Hue4" { clip[at] - saved[at] } else { 0.0 });
                for curve in own.curves.iter_mut().filter(|curve| recolours(&curve.binding)) {
                    if let Binding::MaterialProperty { property, .. } = &curve.binding {
                        let value = held[["_Color.r", "_Color.g", "_Color.b", "_Color.a"].iter().position(|name| name == property).unwrap()];
                        curve.curve.keys.iter_mut().for_each(|key| key.value = value);
                    }
                }
            }
            let (model, live) = Model::worn(&avatar_core::write(&avatar).unwrap()).unwrap();
            let resting = std::array::from_fn(|at| if at < 3 { crate::vrm::srgb_to_linear(saved[at]) } else { saved[at] });
            assert_eq!(model.materials.iter().filter(|material| material.base == resting && material.base_image.is_some()).count(), 2, "the body's skin and cloth rest in {saved:?}");
            let mut live = live.unwrap();
            let skinned = model.skinned().unwrap();
            let mut renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [64, 64], crate::HEIGHT / PAGE_HEIGHT).unwrap();
            let mut appearance = renderer.appearance(&model, &skinned).unwrap();
            let (_, placement) = crate::vrm::Fit::new(&model, &skinned, crate::HEIGHT).stand(&model, &mut model.rest(), crate::FLOOR);
            let mut render = |appearance: &mut Appearance| {
                appearance.update(&skinned, &model.worlds(&model.rest()), placement, &[]);
                renderer.render(appearance, [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None], Mat4::IDENTITY, 64).unwrap();
                renderer.read().unwrap()
            };
            let rest = render(&mut appearance);
            live.set("Hue", 1.0);
            live.step(&model, &mut model.rest(), Mat4::IDENTITY, &[], crate::evaluated::Inputs::default(), 1.0 / 90.0, &mut Default::default());
            appearance.rematerial(&mut live.targets.shown);
            [rest, render(&mut appearance)]
        };
        let differ = |a: &[u8], b: &[u8], by: u8| a.iter().zip(b).filter(|(a, b)| a.abs_diff(**b) > by).count();
        let floats = |record: &mut Material, values: &[(&str, f32)]| record.declared.extend(values.iter().map(|&(name, value)| (name.to_owned(), Float(value))));
        let toon_standard = |record: &mut Material| (record.shader, record.shader_name) = (ShaderFamily::VrchatMobile, "VRChat/Mobile/Toon Standard".into());
        let liltoon = |record: &mut Material| (record.shader, record.shader_name) = (ShaderFamily::Liltoon, "lilToon".into());
        let poiyomi = |record: &mut Material| (record.shader, record.shader_name) = (ShaderFamily::Poiyomi, ".poiyomi/Poiyomi Toon".into());
        type Dress<'a> = &'a dyn Fn(&mut Material);
        let layered: [(&str, Dress, Dress); 4] = [
            ("lilToon with a shadow", &liltoon, &|record| {
                liltoon(record);
                floats(record, &[("_UseShadow", 1.0), ("_ShadowBorder", 0.9)]);
            }),
            ("Toon Standard with a detail map", &toon_standard, &|record| {
                toon_standard(record);
                record.keywords = vec!["USE_DETAIL_MAPS".into()];
                floats(record, &[("_DetailMode", 3.0)]);
                record.declared.insert("_DetailAlbedoMap".into(), texture());
            }),
            ("Toon Standard with a hue shift", &toon_standard, &|record| {
                toon_standard(record);
                record.keywords = vec!["USE_HUE_SHIFT".into()];
                floats(record, &[("_HueShift", 0.3)]);
            }),
            ("Poiyomi with its Color Adjust", &poiyomi, &|record| {
                poiyomi(record);
                floats(record, &[("_MainColorAdjustToggle", 1.0), ("_MainHueShiftToggle", 1.0), ("_MainHueShift", 0.3)]);
            }),
        ];
        let set = [0.4, 0.3, 0.35, 1.0];
        for (name, plain, layered) in layered {
            let [authored, _] = drawn(layered, set, None);
            assert!(differ(&authored, &drawn(plain, set, None)[0], 2) > 100, "{name}: its layer shows");
            for saved in [[0.0, 0.3, 0.35, 1.0], [0.4, 2.0, 0.35, 1.0]] {
                let [rest, moved] = drawn(layered, saved, Some(set));
                assert!(differ(&rest, &authored, 2) > 100, "{name}: at rest in {saved:?} it draws otherwise");
                assert_eq!(differ(&moved, &authored, 1), 0, "{name}: from {saved:?} at rest it draws as one authored in the clip's colour");
            }
        }
    }

    /// Unity blends the farthest renderer of a queue first, whatever order the file holds them in, and a later queue
    /// after an earlier one whichever is nearer.
    #[test]
    fn blended_renderers_of_a_queue_draw_from_the_farthest() {
        let over = |[first, second]: [f32; 2], queues: [i32; 2]| {
            let mut builder = crate::vrm::tests::Builder::figure(serde_json::json!({}));
            let position = builder.accessor("VEC3", &[-1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, -1.0, 1.0, 0.0]);
            let normal = builder.accessor("VEC3", &[0.0, 0.0, 1.0].repeat(4));
            let indices = builder.indices(&[0, 1, 2, 0, 2, 3]);
            let node = |mesh: usize, z: f32| serde_json::json!({ "mesh": mesh, "translation": [0.0, 0.0, z] });
            builder.set("nodes", serde_json::json!([node(0, first), node(1, second)]));
            builder.set("meshes", Value::from([0, 1].map(|material| serde_json::json!({ "primitives": [{ "attributes": { "POSITION": position, "NORMAL": normal }, "indices": indices, "material": material }] }))));
            builder.set("materials", Value::from([[1.0, 0.0, 0.0, 0.5], [0.0, 0.0, 1.0, 0.5]].map(|color| serde_json::json!({ "alphaMode": "BLEND", "pbrMetallicRoughness": { "baseColorFactor": color } }))));
            let mut model = Model::parse(&builder.glb()).unwrap();
            for (material, queue) in model.materials.iter_mut().zip(queues) {
                (material.queue, material.features.lighting) = (queue, Lighting::Flat);
            }
            let pixels = draw(&model, &model.rest(), [32, 32], [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None], Vec3::ZERO);
            let [red, _, blue, _] = pixel(&pixels, 64, 16, 16);
            red > blue
        };
        assert!(over([0.5, 0.0], [3000; 2]) && !over([0.0, 0.5], [3000; 2]), "the nearer lies over the farther");
        assert!(!over([0.5, 0.0], [3000, 3001]) && over([0.0, 0.5], [3001, 3000]), "a later queue lies over an earlier one");
    }

    #[test]
    fn a_picture_drawn_from_its_bottom_row_is_the_same_but_at_its_edges() {
        let mut builder = crate::vrm::tests::Builder::figure(serde_json::json!({}));
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.3, 1.0, 0.0]);
        let normal = builder.accessor("VEC3", &[0.0, 0.0, 1.0].repeat(3));
        let indices = builder.indices(&[0, 1, 2]);
        builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position, "NORMAL": normal }, "indices": indices, "material": 0 }] }]));
        builder.set("materials", serde_json::json!([{}]));
        let model = Model::parse(&builder.glb()).unwrap();
        let skinned = model.skinned().unwrap();
        let [down, up] = [false, true].map(|bottom_up| {
            let mut renderer = Renderer::shaded(Rc::new(Gpu::new(None).unwrap()), [32, 32], 1.0, AVATAR_SHADER.clone(), bottom_up).unwrap();
            let mut appearance = renderer.appearance(&model, &skinned).unwrap();
            appearance.update(&skinned, &model.worlds(&model.rest()), Mat4::IDENTITY, &[]);
            renderer.render(&appearance, [eye_projection(Vec3::new(0.3, 0.3, 2.0), 0.7, 0.7), None], Mat4::IDENTITY, 32).unwrap();
            left_eye(&renderer.read().unwrap(), 32)
        });
        let whole = |pixels: &[u8]| -> Vec<bool> { pixels.chunks_exact(4).map(|texel| texel[3] == 255).collect() };
        let (down_whole, up_whole) = (whole(&down), whole(&up));
        assert!(down_whole.iter().filter(|whole| **whole).count() > 50, "the triangle is drawn");
        let inside = (0..32 * 32).filter(|&at| down_whole[at] && up_whole[at]);
        assert!(inside.clone().count() > 50 && inside.flat_map(|at| 4 * at..4 * at + 4).all(|at| down[at].abs_diff(up[at]) <= 1), "the same way up, its front drawn");
        assert!(down != up, "its slanting edges cover other samples");
    }

    /// Of two or three squares one behind another, named nearest first, which is seen in the middle.
    #[test]
    fn a_nearer_surface_gives_way_to_a_farther_one_that_wrote_the_stencil() {
        use avatar_core::model::CompareFunction;

        use crate::vrm::Stencil;
        const NAMES: [&str; 3] = ["nearest", "second", "third"];
        let seen = |squares: &[(i32, Alpha, Option<Stencil>)]| {
            let mut builder = crate::vrm::tests::Builder::figure(serde_json::json!({}));
            let position = builder.accessor("VEC3", &[-1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, -1.0, 1.0, 0.0]);
            let normal = builder.accessor("VEC3", &[0.0, 0.0, 1.0].repeat(4));
            let indices = builder.indices(&[0, 1, 2, 0, 2, 3]);
            let range = 0..squares.len();
            builder.set("nodes", range.clone().map(|at| serde_json::json!({ "mesh": at, "translation": [0.0, 0.0, -0.25 * at as f32] })).collect());
            builder.set("meshes", range.clone().map(|material| serde_json::json!({ "primitives": [{ "attributes": { "POSITION": position, "NORMAL": normal }, "indices": indices, "material": material }] })).collect());
            builder.set("materials", range.map(|at| serde_json::json!({ "pbrMetallicRoughness": { "baseColorFactor": std::array::from_fn::<f32, 4, _>(|channel| (channel == at || channel == 3) as u8 as f32) } })).collect());
            let mut model = Model::parse(&builder.glb()).unwrap();
            for (material, &(queue, alpha, stencil)) in model.materials.iter_mut().zip(squares) {
                (material.queue, material.alpha, material.stencil, material.features.lighting) = (queue, alpha, stencil, Lighting::Flat);
            }
            let pixels = draw(&model, &model.rest(), [32, 32], [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None], Vec3::ZERO);
            let drawn = pixel(&pixels, 64, 16, 16);
            NAMES.into_iter().zip(drawn).max_by_key(|(_, channel)| *channel).filter(|(_, channel)| *channel > 0).map_or("none", |(name, _)| name)
        };
        let keeps = Stencil { reference: 150, compare: CompareFunction::Always, replaces_drawn: false, replaces_hidden: false };
        let writes = Some(Stencil { replaces_drawn: true, ..keeps });
        let tests = |compare| Some(Stencil { compare, ..keeps });
        let behind = (2450, Alpha::Opaque, writes);
        for alpha in [Alpha::Opaque, Alpha::Blend] {
            assert_eq!(seen(&[(2460, alpha, None), behind]), "nearest", "{alpha:?}: the nearer hides one that only writes");
            assert_eq!(seen(&[(2460, alpha, tests(CompareFunction::Greater)), behind]), "second", "{alpha:?}: and gives way where its own value is held");
            assert_eq!(seen(&[(2460, alpha, tests(CompareFunction::Greater)), (2450, Alpha::Opaque, None)]), "nearest", "{alpha:?}: but not where nothing is");
            assert_eq!(seen(&[(2460, alpha, tests(CompareFunction::Equal)), (2450, Alpha::Opaque, None)]), "second", "{alpha:?}: one for where it is held draws nowhere else");
            assert_eq!(seen(&[(2460, alpha, tests(CompareFunction::Equal)), behind]), "nearest", "{alpha:?}: and there");
        }
        assert_eq!(seen(&[(3000, Alpha::Opaque, tests(CompareFunction::Greater)), (3000, Alpha::Opaque, writes)]), "second", "the farther of a queue past the opaque ones draws first, whatever order the file holds them in");
        assert_eq!(seen(&[(2450, Alpha::Opaque, Some(Stencil { compare: CompareFunction::NotEqual, replaces_drawn: true, ..keeps }))]), "nearest", "one that gives way to what it writes is drawn once");
        assert_eq!(seen(&[(2450, Alpha::Opaque, tests(CompareFunction::Equal)), (2460, Alpha::Opaque, tests(CompareFunction::Equal))]), "none", "one that fails its test writes nothing");
        assert_eq!(seen(&[(2470, Alpha::Opaque, tests(CompareFunction::Greater)), (2460, Alpha::Opaque, None), behind]), "second", "a later surface does not keep the one it hides from writing");
        let over = |writer| seen(&[(2470, Alpha::Opaque, tests(CompareFunction::Greater)), (2440, Alpha::Opaque, None), (2450, Alpha::Opaque, Some(writer))]);
        assert_eq!(over(Stencil { replaces_drawn: true, ..keeps }), "nearest", "a hidden surface writes nothing");
        assert_eq!(over(Stencil { replaces_hidden: true, ..keeps }), "second", "but for one that writes where it is hidden");
    }

    #[test]
    fn the_texture_reaches_the_screen_unmixed() {
        let (pixels, row) = rendered([Vec3::new(0.0, 0.0, 0.4); 2]);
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
            let mut builder = crate::vrm::tests::Builder::figure(serde_json::json!({}));
            let position = builder.accessor("VEC3", corners.as_flattened());
            let normal = builder.accessor("VEC3", corners.as_flattened());
            let indices = builder.indices(&[0, 2, 4, 2, 1, 4, 1, 3, 4, 3, 0, 4, 2, 0, 5, 1, 2, 5, 3, 1, 5, 0, 3, 5]);
            builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
            builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position, "NORMAL": normal }, "indices": indices, "material": 0 }] }]));
            builder.set("materials", serde_json::json!([{ "doubleSided": true, "pbrMetallicRoughness": { "baseColorFactor": [1.0, 1.0, 1.0, 1.0] } }]));
            let mut model = Model::parse(&builder.glb()).unwrap();
            model.materials[0].outline = Some(crate::vrm::Outline { width: crate::vrm::OutlineWidth::Screen, factor, width_image: None, color: [0.0; 3], lighting_mix: 0.0, layer: None, tint: 0.0, stencil: None });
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

    /// A renderer of 64 texels and a blue figure two metres wide, a metre high, standing on the origin with `particles` to draw.
    fn behind_particles(particles: crate::vrm::particles::Definition) -> (Renderer, Appearance) {
        let mut builder = crate::vrm::tests::Builder::figure(serde_json::json!({}));
        let position = builder.accessor("VEC3", &[-1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, -1.0, 1.0, 0.0]);
        let indices = builder.indices(&[0, 1, 2, 0, 2, 3]);
        builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position }, "indices": indices, "material": 0 }] }]));
        builder.set("materials", serde_json::json!([{ "pbrMetallicRoughness": { "baseColorFactor": [0.2, 0.2, 0.9, 1.0], "metallicFactor": 0.0 } }]));
        let mut model = Model::parse(&builder.glb()).unwrap();
        model.particles = particles;
        let skinned = model.skinned().unwrap();
        let worlds = model.worlds(&model.rest());
        let renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [64, 64], 1.0).unwrap();
        let mut appearance = renderer.appearance(&model, &skinned).unwrap();
        appearance.update(&skinned, &worlds, Mat4::IDENTITY, &[]);
        (renderer, appearance)
    }

    #[test]
    fn particle_systems_draw_as_they_look_in_their_blend() {
        use crate::vrm::particles::tests::{plain, still};
        use avatar_core::particles::{Alignment, Look, RenderMode};
        let look = |mode, max_size| Look { mode, alignment: Alignment::World, pivot: Default::default(), mesh: None, length_scale: 2.0, speed_scale: 0.0, max_size };
        let at = |x: f32, z: f32| Instance { position: [x, -0.6, z], roll: 0.0, size: [0.3, 0.3, 0.3, 0.0], rotation: [0.0, 0.0, 0.0, 1.0], color: [1.0; 4], velocity: [0.0; 4] };
        let corners = [Vec3::new(-0.5, -0.5, 0.0), Vec3::new(0.5, -0.5, 0.0), Vec3::new(0.5, 0.5, 0.0), Vec3::new(-0.5, 0.5, 0.0)];
        let mesh = crate::vrm::particles::Mesh { positions: corners.to_vec(), uvs: vec![glam::Vec2::ZERO; 4], indices: vec![0, 1, 2, 0, 2, 3] };
        let (white, billboard) = ([1.0; 4], RenderMode::Billboard);
        let pivoted = Look { pivot: <[f32; 3]>::into([0.0, 1.0, 0.0]), ..look(RenderMode::Mesh, 0.5) };
        let (definition, mut particles) = still(vec![
            (look(billboard, 0.5), None, plain(Blend::Opaque, white), at(-0.8, 0.5)),
            (look(RenderMode::Mesh, 0.5), Some(0), plain(Blend::Cutout, [0.0, 1.0, 0.0, 1.0]), at(0.8, 0.5)),
            (look(billboard, 0.02), None, plain(Blend::Opaque, white), at(0.4, 0.5)),
            (look(billboard, 0.5), None, plain(Blend::Opaque, white), at(-0.4, 0.5)),
            (look(RenderMode::Stretch, 0.5), None, plain(Blend::Opaque, white), Instance { position: [-1.15, -0.2, 0.5], size: [0.1; 4], velocity: [0.0, 1.0, 0.0, 0.0], ..at(0.0, 0.0) }),
            (pivoted, Some(0), plain(Blend::Opaque, white), Instance { position: [1.15, 0.0, 0.5], size: [0.1, 0.3, 0.1, 0.0], ..at(0.0, 0.0) }),
            (look(billboard, 0.5), None, plain(Blend::Add, [1.0, 0.0, 0.0, 1.0]), at(0.0, 0.5)),
            (look(billboard, 0.5), None, plain(Blend::Multiply, [1.0, 0.0, 0.0, 0.5]), at(-0.4, 0.7)),
        ], vec![mesh]);
        let (mut renderer, mut appearance) = behind_particles(definition);
        appearance.place_particles(&particles, Mat4::IDENTITY);
        renderer.render(&appearance, [eye_projection(Vec3::new(0.0, 0.0, 3.0), 1.5, 1.5), None], Mat4::IDENTITY, 64).unwrap();
        let pixels = renderer.read().unwrap();
        let place = |x: f32, y: f32| (((x * 1.2 + 1.5) / 3.0 * 64.0) as u32, ((1.5 - y * 1.2) / 3.0 * 64.0) as u32);
        let row = place(0.0, -0.6).1;
        let column = |x: f32| place(x, 0.0).0;
        let seen = |x: f32| pixel(&pixels, 128, column(x), row);
        let covered = |x: f32, y: f32| { let (column, row) = place(x, y); pixel(&pixels, 128, column, row)[3] == 255 };
        assert_eq!(seen(-0.8), [255, 255, 255, 255], "an opaque billboard covers its spot");
        assert_eq!(pixel(&pixels, 128, column(-0.8) + 3, row)[3], 255);
        assert!(seen(0.4)[3] > 0 && pixel(&pixels, 128, column(0.4) + 3, row)[3] == 0, "a quad past its share of the view's height is held to it");
        assert!(covered(-1.15, -0.35) && !covered(-1.15, -0.1), "a stretched one trails twice its size behind where it is");
        assert!(covered(1.15, -0.3) && !covered(1.15, 0.0), "a mesh's pivot sits where the particle is");
        let added = seen(0.0);
        assert!(added[0] > 250 && added[1] < 5 && added[3] == 0, "an additive one adds its light and no coverage: {added:?}");
        let cut = seen(0.8);
        assert!(cut[1] > 250 && cut[0] < 5 && cut[3] == 255, "a cutout mesh covers its spot: {cut:?}");
        let multiplied = seen(-0.4);
        assert!(multiplied[0] > 250 && (100..220).contains(&multiplied[1]) && multiplied[1] == multiplied[2] && multiplied[3] == 255, "a half-covering multiply halves the white behind it toward red: {multiplied:?}");
        assert_eq!(pixel(&pixels, 128, 32, 63), [0; 4], "nothing below them");
        let behind = pixel(&pixels, 128, 32, 20);
        assert!(behind[2] > 100, "the figure still draws behind them: {behind:?}");
        particles.shown.clear();
        appearance.place_particles(&particles, Mat4::IDENTITY);
        renderer.render(&appearance, [eye_projection(Vec3::new(0.0, 0.0, 3.0), 1.5, 1.5), None], Mat4::IDENTITY, 64).unwrap();
        assert_eq!(pixel(&renderer.read().unwrap(), 128, column(-0.8), row), [0; 4], "a frame that shows none draws none");
    }

    /// Unity's HDR camera draws these two as 1.0, 0.584 and 1.0 in sRGB; blended in an image that clamps, red comes to 0.77.
    #[test]
    fn light_above_white_is_clamped_only_once_all_is_blended() {
        use crate::vrm::particles::tests::{plain, still};
        use avatar_core::particles::{Alignment, Look, RenderMode};
        let look = Look { mode: RenderMode::Billboard, alignment: Alignment::View, pivot: Default::default(), mesh: None, length_scale: 1.0, speed_scale: 0.0, max_size: 1.0 };
        let at = |z: f32| Instance { position: [0.0, 0.0, z], roll: 0.0, size: [0.5, 0.5, 0.5, 0.0], rotation: [0.0, 0.0, 0.0, 1.0], color: [1.0; 4], velocity: [0.0; 4] };
        let (definition, particles) = still(vec![
            (look, None, plain(Blend::Opaque, [3.0, 0.5, 0.25, 1.0]), at(0.5)),
            (look, None, plain(Blend::Alpha, [0.1, 0.1, 2.0, 0.5]), at(0.7)),
        ], vec![]);
        let (mut renderer, mut appearance) = behind_particles(definition);
        appearance.place_particles(&particles, Mat4::IDENTITY);
        renderer.render(&appearance, [eye_projection(Vec3::new(0.0, 0.0, 3.0), 1.5, 1.5), None], Mat4::IDENTITY, 64).unwrap();
        close(pixel(&renderer.read().unwrap(), 128, 32, 32), [1.0, 0.3, 1.0], "a bright one behind a see-through one");
    }

    #[test]
    fn a_layered_outline_takes_its_colour_from_the_layer_lit_flat() {
        let corners = [[1.0, 0.0, 0.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0, -1.0]];
        let toned = |texel: [u8; 4], factor: f32, tint: f32, hued: bool, hull: look::Hull| {
            let mut builder = crate::vrm::tests::Builder::figure(serde_json::json!({}));
            let position = builder.accessor("VEC3", corners.as_flattened());
            let normal = builder.accessor("VEC3", corners.as_flattened());
            let indices = builder.indices(&[0, 2, 4, 2, 1, 4, 1, 3, 4, 3, 0, 4, 2, 0, 5, 1, 2, 5, 3, 1, 5, 0, 3, 5]);
            builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
            builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position, "NORMAL": normal }, "indices": indices, "material": 0 }] }]));
            builder.set("materials", serde_json::json!([{ "pbrMetallicRoughness": { "baseColorFactor": [1.0, 0.0, 0.0, 1.0] } }]));
            let mut model = Model::parse(&builder.glb()).unwrap();
            model.looks.images.push(MapImage { image: one(texel), srgb: true });
            model.materials[0].outline = Some(crate::vrm::Outline { width: crate::vrm::OutlineWidth::World, factor, width_image: None, color: [1.0; 3], lighting_mix: 0.0, layer: Some(0), tint, stencil: None });
            model.materials[0].features.adjust = hued;
            (model.materials[0].look.hued, model.materials[0].look.hue) = (1, Hue { shift: 1.0 / 3.0, space: 1.0, select: 1.0, ..Hue::default() });
            let look = &mut model.materials[0].look;
            (look.hull, look.light_floor, look.light_cap) = (hull, 1.0, 1.0);
            let skinned = model.skinned().unwrap();
            let worlds = model.worlds(&model.rest());
            let mut renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [64, 64], crate::HEIGHT / PAGE_HEIGHT).unwrap();
            let mut appearance = renderer.appearance(&model, &skinned).unwrap();
            appearance.update(&skinned, &worlds, Mat4::from_scale(Vec3::splat(0.08)), &[]);
            renderer.render(&appearance, [eye_projection(Vec3::new(0.05, 0.15, 0.4), 0.2, 0.2), None], Mat4::IDENTITY, 64).unwrap();
            renderer.read().unwrap().chunks_exact(4).map(|texel| [texel[0], texel[1], texel[2], texel[3]]).collect::<Vec<[u8; 4]>>()
        };
        let drawn = |share: u8, tint: f32, hued: bool| toned([0, 255, 0, share], 0.2, tint, hued, look::Hull::default());
        let bare = drawn(0, 0.0, false);
        let hull_of = |tint: f32, hued: bool| -> Vec<[u8; 4]> { bare.iter().zip(drawn(255, tint, hued)).filter(|(bare, _)| bare[3] == 0).map(|(_, outlined)| outlined).filter(|texel| texel[3] == 255).collect() };
        let hull = hull_of(0.0, false);
        assert!(hull.len() > 100, "the layer's alpha widens the figure by {} texels", hull.len());
        assert!(hull.iter().all(|texel| texel[0] < 8 && texel[1] > 240), "the hull is the layer's green, lit flat to white and not by the red albedo: {:?}", &hull[..4]);
        assert!(hull_of(1.0, false).iter().all(|texel| texel[..3].iter().all(|&light| light < 8)), "tinted by the red albedo it is black");
        assert!(hull_of(1.0, true).iter().all(|texel| texel[0] < 8 && texel[1] > 240), "and by one a hue shift turns green, green");
        let plain = look::Hull { toned: 1, saturation: 1.0, value: 1.0, gamma: 1.0, ..look::Hull::default() };
        let half = linear(128);
        for (hull, expected, why) in [
            (look::Hull { shift: 1.0 / 3.0, ..plain }, [half, 1.0, half], "a third of a turn of its hue"),
            (look::Hull { saturation: 0.0, ..plain }, [1.0; 3], "none of its saturation"),
            (look::Hull { saturation: 0.5, ..plain }, [1.0, (1.0 + half) * 0.5, (1.0 + half) * 0.5], "half of it"),
            (look::Hull { value: 0.5, ..plain }, [0.5, half * 0.5, half * 0.5], "half its value"),
            (look::Hull { gamma: 2.0, ..plain }, [1.0, half * half, half * half], "squared by its gamma"),
            (look::Hull { toned: 0, ..look::Hull { value: 0.5, ..plain } }, [1.0, half, half], "and as it is where nothing tones it"),
        ] {
            let texels = toned([255, 128, 128, 255], 0.2, 0.0, false, hull);
            let (_, texel) = bare.iter().zip(texels).find(|(bare, texel)| bare[3] == 0 && texel[3] == 255).unwrap();
            close(texel, expected, why);
        }
        let wide = |factor: f32, fixed: f32, reach: f32| toned([0, 255, 0, 255], factor, 0.0, false, look::Hull { fixed, reach, ..look::Hull::default() });
        assert_eq!(wide(0.2, 1.0, 0.5), wide(0.1, 0.0, 0.0), "a width fixed to the view is scaled by the distance, up to its reach");
        assert_eq!(wide(0.2, 0.5, 0.0), wide(0.1, 0.0, 0.0), "by the share of it that is");
        let covered = |texels: Vec<[u8; 4]>| texels.iter().filter(|texel| texel[3] != 0).count();
        assert!(covered(wide(0.1, 1.0, 100.0)) > covered(wide(0.1, 0.0, 0.0)) + 20, "and past a metre is wider");
    }

    #[test]
    fn a_layered_outline_draws_no_hull_where_the_layer_gives_no_width() {
        let drawn = |share: u8| {
            let mut builder = crate::vrm::tests::Builder::figure(serde_json::json!({}));
            let position = builder.accessor("VEC3", &[-1.0, -1.0, 0.0, 0.0, 1.0, 0.0, 1.0, -1.0, 0.0]);
            let normal = builder.accessor("VEC3", &[0.0, 0.0, -1.0, 0.0, 0.0, -1.0, 0.0, 0.0, -1.0]);
            builder.set("nodes", serde_json::json!([{ "mesh": 0 }]));
            builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position, "NORMAL": normal }, "material": 0 }] }]));
            builder.set("materials", serde_json::json!([{ "pbrMetallicRoughness": { "baseColorFactor": [1.0, 1.0, 1.0, 1.0] } }]));
            let mut model = Model::parse(&builder.glb()).unwrap();
            model.looks.images.push(MapImage { image: one([0, 255, 0, share]), srgb: true });
            model.materials[0].outline = Some(crate::vrm::Outline { width: crate::vrm::OutlineWidth::World, factor: 0.2, width_image: None, color: [1.0; 3], lighting_mix: 0.0, layer: Some(0), tint: 0.0, stencil: None });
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
        let (pixels, row) = rendered([Vec3::new(-0.032, 0.0, 0.4), Vec3::new(0.032, 0.0, 0.4)]);
        let [left, right] = [0, 1].map(|eye| covered_columns(&pixels, row, eye, 58));
        assert!(!left.is_empty() && left.len() == right.len());
        assert_eq!(left, right, "geometry on the window plane has no disparity");
        let model = Model::parse(&figure()).unwrap();
        let pixels = draw(&model, &model.rest(), [64, 64], [Vec3::new(-0.032, 0.0, 0.4), Vec3::new(0.032, 0.0, 0.4)].map(|eye| eye_projection(eye, 0.2, 0.2)), Vec3::new(0.0, 0.0, 0.05));
        let [left, right] = [0, 1].map(|eye| covered_columns(&pixels, row, eye, 58));
        assert!(left[0] > right[0], "in front of the window the left eye sees it further right: {left:?} {right:?}");
    }

    #[test]
    fn a_transparent_surface_that_writes_depth_hides_a_later_one_behind_it() {
        let mut builder = crate::vrm::tests::Builder::figure(serde_json::json!({}));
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
        let toon = |zwrite: bool, color: [f32; 4]| crate::vrm::tests::toon(serde_json::json!({ "alphaMode": "BLEND", "pbrMetallicRoughness": { "baseColorFactor": color } }), serde_json::json!({ "transparentWithZWrite": zwrite }));
        builder.set("materials", serde_json::json!([toon(true, [1.0, 0.0, 0.0, 0.5]), toon(false, [0.0, 0.0, 1.0, 0.5])]));
        let model = Model::parse(&builder.glb()).unwrap();
        let pixels = draw(&model, &model.rest(), [32, 32], [eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2), None], Vec3::ZERO);
        let center = pixel(&pixels, 64, 16, 16);
        assert!(center[0] > 100 && center[2] == 0, "only the near surface shows: {center:?}");
    }

    #[test]
    fn a_plain_puppet_material_is_lit_by_the_key_light() {
        let mut builder = crate::vrm::tests::Builder::figure(serde_json::json!({}));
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
            let (worlds, placement) = fit.stand(model, &mut model.rest(), crate::FLOOR);
            let loaded = renderer.appearance(model, &skinned).unwrap();
            let shown = appearance.insert(loaded);
            shown.update(&skinned, &worlds, placement, &[]);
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
        // The figure's one blendshape shuts its eyes.
        pose.weights = crate::vrm::Weights::new([[1.0].as_slice()]);
        let eyes = [eye_projection(Vec3::from(golden.eye), golden.quad / 2.0, golden.quad / 2.0), None];
        let pixels = draw_at(model, &pose, [golden.size; 2], eyes, Vec3::ZERO, golden.height, golden.floor);
        left_eye(&pixels, golden.size)
    }

    /// A recorded transcript, through the overlay's driver and the real classifier, to the figure on screen.
    #[test]
    fn a_recorded_transcript_waves_the_figure() {
        use glam::Quat;
        assert!(crate::played("wave") && crate::played("idle"), "the overlay loads the gesture clips beside its idles");
        let decisions = crate::action::tests::replay(crate::action::tests::WAVE);
        assert!(decisions.iter().any(|action| action.name == "wave"), "{decisions:?}");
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
            (humanoid.rotations.get("rightUpperArm"), left_eye(&pixels, golden.size))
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
