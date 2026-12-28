use ash::vk;
use ash::vk::Handle;
use openvr_sys as sys;
use std::ffi::CString;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use crate::board::Canvas;
use crate::openvr::Runtime;

const FORMAT: vk::Format = vk::Format::R8G8B8A8_SRGB;
const RING: usize = 3;

/// The device, for any thread.
pub struct Device {
    _entry: ash::Entry,
    pub instance: ash::Instance,
    pub physical: vk::PhysicalDevice,
    pub device: ash::Device,
    queue: vk::Queue,
    /// Held while the queue is used, by SteamVR's client too: Vulkan lets one thread at a time.
    turn: Arc<Mutex<()>>,
    family: u32,
    /// The device's widest anisotropic filtering, None where it has none.
    pub anisotropy: Option<f32>,
    /// Nanoseconds per timestamp tick on the queue and the mask of the bits it counts, None where it counts none.
    pub timestamp: Option<(f32, u64)>,
    allocations: AtomicUsize,
}

/// The device for the thread that draws with it.
pub struct Gpu {
    pub pool: vk::CommandPool,
    /// Pixels per radian windows are drawn at: the headset's recommended target over its field, a stand-in with no headset.
    pub density: f32,
    /// SteamVR's client creates Vulkan objects of its own on this device and destroys them when its session closes, so the session lives and dies inside the device.
    pub vr: Option<Runtime>,
    pub shared: Arc<Device>,
}

impl std::ops::Deref for Gpu {
    type Target = Device;
    fn deref(&self) -> &Device {
        &self.shared
    }
}

/// Where a buffer's memory is mapped.
#[derive(Clone, Copy)]
pub struct Mapped(pub *mut u8);

// Safety: the memory is mapped for every thread alike; who writes it when is the writer's to order.
unsafe impl Send for Mapped {}

pub type Buffer = (vk::Buffer, vk::DeviceMemory, Mapped);

pub fn vk_error(context: &str) -> impl Fn(vk::Result) -> String + '_ {
    move |error| format!("{context}: {error}")
}

impl Gpu {
    pub fn new(vr: Option<Runtime>) -> Result<Gpu, String> {
        let runtime = vr.as_ref();
        let entry = unsafe { ash::Entry::load() }.map_err(|error| format!("Vulkan loader: {error}"))?;
        let instance_extensions = runtime.map(Runtime::instance_extensions).unwrap_or_default();
        let instance_names: Vec<_> = instance_extensions.iter().map(|name| name.as_ptr()).collect();
        let application = vk::ApplicationInfo::default().api_version(vk::make_api_version(0, 1, 1, 0));
        let instance = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&application).enabled_extension_names(&instance_names), None) }.map_err(vk_error("vkCreateInstance"))?;
        let wanted = runtime.map(|runtime| runtime.output_device(instance.handle().as_raw()));
        let physicals = unsafe { instance.enumerate_physical_devices() }.map_err(vk_error("vkEnumeratePhysicalDevices"))?;
        let physical = physicals.iter().copied().find(|device| Some(device.as_raw()) == wanted).or_else(|| physicals.first().copied()).ok_or("no Vulkan device")?;
        let families = unsafe { instance.get_physical_device_queue_family_properties(physical) };
        let family = families.iter().position(|family| family.queue_flags.contains(vk::QueueFlags::GRAPHICS)).ok_or("no graphics queue")? as u32;
        let bits = families[family as usize].timestamp_valid_bits;
        let timestamp = (bits > 0).then(|| (unsafe { instance.get_physical_device_properties(physical) }.limits.timestamp_period, u64::MAX >> (64 - bits.min(64))));
        let device_extensions: Vec<CString> = runtime.map(|runtime| runtime.device_extensions(physical.as_raw())).unwrap_or_default();
        let device_names: Vec<_> = device_extensions.iter().map(|name| name.as_ptr()).collect();
        let priorities = [1.0];
        let queues = [vk::DeviceQueueCreateInfo::default().queue_family_index(family).queue_priorities(&priorities)];
        let anisotropic = unsafe { instance.get_physical_device_features(physical) }.sampler_anisotropy == vk::TRUE;
        let anisotropy = anisotropic.then(|| unsafe { instance.get_physical_device_properties(physical) }.limits.max_sampler_anisotropy);
        let features = vk::PhysicalDeviceFeatures::default().sampler_anisotropy(anisotropic);
        let device = unsafe { instance.create_device(physical, &vk::DeviceCreateInfo::default().queue_create_infos(&queues).enabled_extension_names(&device_names).enabled_features(&features), None) }.map_err(vk_error("vkCreateDevice"))?;
        let queue = unsafe { device.get_device_queue(family, 0) };
        let density = vr.as_ref().map_or(crate::render::OFF_HEADSET_DENSITY, Runtime::display_density);
        let turn = vr.as_ref().map(|runtime| runtime.turn.clone()).unwrap_or_default();
        let shared = Arc::new(Device { _entry: entry, instance, physical, device, queue, turn, family, anisotropy, timestamp, allocations: Default::default() });
        Ok(Gpu { pool: shared.pool()?, density, vr, shared })
    }
}

impl Device {
    /// Makes a pool for one thread's command buffers.
    fn pool(&self) -> Result<vk::CommandPool, String> {
        unsafe { self.device.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(self.family).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None) }.map_err(vk_error("vkCreateCommandPool"))
    }

    pub fn submit(&self, commands: vk::CommandBuffer, fence: vk::Fence) -> Result<(), String> {
        let _turn = self.turn.lock().unwrap();
        unsafe { self.device.queue_submit(self.queue, &[vk::SubmitInfo::default().command_buffers(&[commands])], fence) }.map_err(vk_error("vkQueueSubmit"))
    }

    /// Waits for everything submitted so far, by any thread.
    pub fn idle(&self) {
        let _turn = self.turn.lock().unwrap();
        let _ = unsafe { self.device.device_wait_idle() };
    }

    pub fn memory_type(&self, bits: u32, flags: vk::MemoryPropertyFlags) -> Result<u32, String> {
        let properties = unsafe { self.instance.get_physical_device_memory_properties(self.physical) };
        (0..properties.memory_type_count)
            .find(|&index| bits & (1 << index) != 0 && properties.memory_types[index as usize].property_flags.contains(flags))
            .ok_or_else(|| format!("no memory type with {flags:?}"))
    }

    fn allocate(&self, requirements: vk::MemoryRequirements, flags: vk::MemoryPropertyFlags) -> Result<vk::DeviceMemory, String> {
        let memory = unsafe { self.device.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(requirements.size).memory_type_index(self.memory_type(requirements.memory_type_bits, flags)?), None) }.map_err(vk_error("vkAllocateMemory"))?;
        self.allocations.fetch_add(1, Relaxed);
        Ok(memory)
    }

    pub fn free_memory(&self, memory: vk::DeviceMemory) {
        unsafe { self.device.free_memory(memory, None) };
        self.allocations.fetch_sub(1, Relaxed);
    }

    pub fn allocations(&self) -> usize {
        self.allocations.load(Relaxed)
    }

    /// An image in device memory; a transient attachment's in lazily allocated memory where the device has it, which a
    /// tiling GPU backs only as far as a render pass needs.
    pub fn image(&self, info: &vk::ImageCreateInfo) -> Result<(vk::Image, vk::DeviceMemory), String> {
        let image = unsafe { self.device.create_image(info, None) }.map_err(vk_error("vkCreateImage"))?;
        let requirements = unsafe { self.device.get_image_memory_requirements(image) };
        let lazy = vk::MemoryPropertyFlags::DEVICE_LOCAL | vk::MemoryPropertyFlags::LAZILY_ALLOCATED;
        let transient = info.usage.contains(vk::ImageUsageFlags::TRANSIENT_ATTACHMENT) && self.memory_type(requirements.memory_type_bits, lazy).is_ok();
        let memory = self.allocate(requirements, if transient { lazy } else { vk::MemoryPropertyFlags::DEVICE_LOCAL })?;
        unsafe { self.device.bind_image_memory(image, memory, 0) }.map_err(vk_error("vkBindImageMemory"))?;
        Ok((image, memory))
    }

    pub fn host_buffer(&self, size: u64, usage: vk::BufferUsageFlags) -> Result<Buffer, String> {
        let buffer = unsafe { self.device.create_buffer(&vk::BufferCreateInfo::default().size(size.max(4)).usage(usage), None) }.map_err(vk_error("vkCreateBuffer"))?;
        let requirements = unsafe { self.device.get_buffer_memory_requirements(buffer) };
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let memory = self.allocate(requirements, host)?;
        unsafe { self.device.bind_buffer_memory(buffer, memory, 0) }.map_err(vk_error("vkBindBufferMemory"))?;
        let mapped = unsafe { self.device.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()) }.map_err(vk_error("vkMapMemory"))? as *mut u8;
        Ok((buffer, memory, Mapped(mapped)))
    }

    pub fn free_buffer(&self, (buffer, memory, _): Buffer) {
        unsafe {
            self.device.unmap_memory(memory);
            self.device.destroy_buffer(buffer, None);
        }
        self.free_memory(memory);
    }

    /// Records and submits commands and waits for them, on any thread.
    pub fn once(&self, record: impl FnOnce(vk::CommandBuffer)) -> Result<(), String> {
        let pool = self.pool()?;
        let run = || unsafe {
            let commands = self.device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1)).map_err(vk_error("vkAllocateCommandBuffers"))?[0];
            self.device.begin_command_buffer(commands, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)).map_err(vk_error("vkBeginCommandBuffer"))?;
            record(commands);
            self.device.end_command_buffer(commands).map_err(vk_error("vkEndCommandBuffer"))?;
            let fence = self.device.create_fence(&vk::FenceCreateInfo::default(), None).map_err(vk_error("vkCreateFence"))?;
            let done = self.submit(commands, fence).and_then(|()| self.device.wait_for_fences(&[fence], true, u64::MAX).map_err(vk_error("vkWaitForFences")));
            self.device.destroy_fence(fence, None);
            done
        };
        let done = run();
        unsafe { self.device.destroy_command_pool(pool, None) };
        done
    }

    pub fn read(&self, image: vk::Image, width: u32, height: u32) -> Result<Vec<u8>, String> {
        let size = (width * height * 4) as u64;
        let buffer = self.host_buffer(size, vk::BufferUsageFlags::TRANSFER_DST)?;
        self.once(|commands| unsafe {
            let region = vk::BufferImageCopy::default().image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1)).image_extent(vk::Extent3D { width, height, depth: 1 });
            self.device.cmd_copy_image_to_buffer(commands, image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, buffer.0, &[region]);
        })?;
        let pixels = unsafe { std::slice::from_raw_parts(buffer.2.0, size as usize) }.to_vec();
        self.free_buffer(buffer);
        Ok(pixels)
    }

    pub fn texture_data(&self, image: vk::Image, width: u32, height: u32, format: vk::Format) -> sys::VRVulkanTextureData_t {
        sys::VRVulkanTextureData_t {
            m_nImage: image.as_raw(),
            m_pDevice: self.device.handle().as_raw() as *mut sys::VkDevice_T,
            m_pPhysicalDevice: self.physical.as_raw() as *mut sys::VkPhysicalDevice_T,
            m_pInstance: self.instance.handle().as_raw() as *mut sys::VkInstance_T,
            m_pQueue: self.queue.as_raw() as *mut sys::VkQueue_T,
            m_nQueueFamilyIndex: self.family,
            m_nWidth: width,
            m_nHeight: height,
            m_nFormat: format.as_raw() as u32,
            m_nSampleCount: 1,
        }
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        self.idle();
        drop(self.vr.take());
        unsafe { self.device.destroy_command_pool(self.pool, None) };
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe {
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

/// A flat image for an overlay, replaced whole at whatever size each upload brings; the compositor may still read the previous ones.
pub struct Flat {
    gpu: Rc<Gpu>,
    images: Vec<(vk::Image, vk::DeviceMemory)>,
    next: usize,
    width: u32,
    height: u32,
}

impl Flat {
    pub fn new(gpu: Rc<Gpu>) -> Flat {
        Flat { gpu, images: Vec::new(), next: 0, width: 0, height: 0 }
    }

    fn allocate(&mut self, width: u32, height: u32) -> Result<(), String> {
        self.release();
        for _ in 0..RING {
            self.images.push(self.gpu.image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(FORMAT)
                    .extent(vk::Extent3D { width, height, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::SAMPLED)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
            )?);
        }
        (self.width, self.height, self.next) = (width, height, 0);
        Ok(())
    }

    fn release(&mut self) {
        if self.images.is_empty() {
            return;
        }
        self.gpu.idle();
        unsafe {
            for (image, memory) in self.images.drain(..) {
                self.gpu.device.destroy_image(image, None);
                self.gpu.free_memory(memory);
            }
        }
    }

    pub fn upload(&mut self, picture: &Canvas) -> Result<sys::VRVulkanTextureData_t, String> {
        let (width, height, rgba) = (picture.width, picture.height, picture.pixels.as_slice());
        assert_eq!(rgba.len(), (width * height * 4) as usize, "one RGBA texel per pixel");
        if (width, height) != (self.width, self.height) || self.images.is_empty() {
            self.allocate(width, height)?;
        }
        let (image, _) = self.images[self.next];
        self.next = (self.next + 1) % RING;
        let staging = self.gpu.host_buffer(rgba.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
        unsafe { std::ptr::copy_nonoverlapping(rgba.as_ptr(), staging.2.0, rgba.len()) };
        let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
        let barrier = |from, to, src, dst| vk::ImageMemoryBarrier::default().old_layout(from).new_layout(to).src_access_mask(src).dst_access_mask(dst).image(image).subresource_range(range);
        let device = &self.gpu.device;
        let copied = self.gpu.once(|commands| unsafe {
            device.cmd_pipeline_barrier(commands, vk::PipelineStageFlags::TOP_OF_PIPE, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &[barrier(vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE)]);
            let region = vk::BufferImageCopy::default().image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1)).image_extent(vk::Extent3D { width, height, depth: 1 });
            device.cmd_copy_buffer_to_image(commands, staging.0, image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[region]);
            device.cmd_pipeline_barrier(commands, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::BOTTOM_OF_PIPE, vk::DependencyFlags::empty(), &[], &[], &[barrier(vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::empty())]);
        });
        self.gpu.free_buffer(staging);
        copied?;
        Ok(self.gpu.texture_data(image, width, height, FORMAT))
    }

    #[cfg(test)]
    pub fn read(&self) -> Result<Vec<u8>, String> {
        self.gpu.read(self.images[(self.next + RING - 1) % RING].0, self.width, self.height)
    }
}

impl Drop for Flat {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flat_image_reaches_the_overlay_texture_as_given_at_each_size() {
        let mut flat = Flat::new(Rc::new(Gpu::new(None).unwrap()));
        for (round, (width, height)) in [(3, 2), (3, 2), (3, 2), (3, 2), (3, 5), (2, 1), (3, 5)].into_iter().enumerate() {
            let pixels: Vec<u8> = (0..width * height * 4).map(|byte| (byte * 10 + round as u32) as u8).collect();
            let texture = flat.upload(&Canvas { pixels: pixels.clone(), width, height }).unwrap();
            assert_eq!((texture.m_nWidth, texture.m_nHeight), (width, height));
            assert_eq!(flat.read().unwrap(), pixels, "round {round}");
        }
    }

    #[test]
    fn the_board_texture_follows_the_board_as_the_log_closes_and_opens() {
        let mut flat = Flat::new(Rc::new(Gpu::new(None).unwrap()));
        let mut board = crate::board::Board::new(6, 0);
        let mut sizes = Vec::new();
        for round in 0..3 {
            if round > 0 {
                board.toggle_log();
            }
            let image = board.take_image().unwrap();
            let texture = flat.upload(&image).unwrap();
            assert_eq!((texture.m_nWidth, texture.m_nHeight), (image.width, image.height));
            assert_eq!(flat.read().unwrap(), image.pixels);
            sizes.push(image.height);
        }
        assert!(sizes[1] < sizes[0] && sizes[2] == sizes[0], "closing the log shrinks the board: {sizes:?}");
    }
}
