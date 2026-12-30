//! Memory on the GPU that a compositor can draw into, and the shader that turns what is in it into
//! NV12 at the size of the stream. One GPU is opened for each that has a display.

use std::{
    cell::Cell,
    ffi::CStr,
    mem::ManuallyDrop,
    os::fd::{FromRawFd, OwnedFd},
    ptr::NonNull,
    rc::Rc,
};

use ash::{Entry, ext, khr, vk};

use super::wl::{Constraints, Plane};

/// Pixels of eight bits, by their DRM code: `XR24`, `AR24`, `XB24`, `AB24`.
const FORMATS: [(u32, vk::Format); 4] = [
    (u32::from_le_bytes(*b"XR24"), vk::Format::B8G8R8A8_UNORM),
    (u32::from_le_bytes(*b"AR24"), vk::Format::B8G8R8A8_UNORM),
    (u32::from_le_bytes(*b"XB24"), vk::Format::R8G8B8A8_UNORM),
    (u32::from_le_bytes(*b"AB24"), vk::Format::R8G8B8A8_UNORM),
];
const NEEDS: [&CStr; 4] = [
    khr::external_memory_fd::NAME,
    ext::external_memory_dma_buf::NAME,
    ext::image_drm_format_modifier::NAME,
    ext::queue_family_foreign::NAME,
];
const DMABUF: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
#[cfg(not(test))]
const USAGE: vk::ImageUsageFlags = vk::ImageUsageFlags::SAMPLED;
#[cfg(test)]
const USAGE: vk::ImageUsageFlags =
    vk::ImageUsageFlags::from_raw(vk::ImageUsageFlags::SAMPLED.as_raw() | vk::ImageUsageFlags::TRANSFER_DST.as_raw());
const WHOLE: vk::ImageSubresourceRange = vk::ImageSubresourceRange {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    base_mip_level: 0,
    level_count: 1,
    base_array_layer: 0,
    layer_count: 1,
};
/// The most samples for a pixel in each direction. A smaller picture than that loses fine lines anyway.
const MOST_TAPS: u32 = 4;
/// A GPU that takes longer than this for one picture is not coming back.
const PATIENCE: u64 = 2_000_000_000;

type Outcome<T> = Result<T, vk::Result>;

/// `Part` of convert.wgsl.
#[repr(C)]
struct Part {
    place: [u32; 4],
    turn: [f32; 4],
    origin: [f32; 2],
    taps: [u32; 2],
    stride: u32,
    colour: u32,
    unused: [u32; 2],
}

pub struct Gpu {
    device: ash::Device,
    instance: ash::Instance,
    physical: vk::PhysicalDevice,
    memory: vk::PhysicalDeviceMemoryProperties,
    exports: khr::external_memory_fd::Device,
    layouts: ext::image_drm_format_modifier::Device,
    queue: vk::Queue,
    family: u32,
    pool: vk::CommandPool,
    commands: vk::CommandBuffer,
    fence: vk::Fence,
    sampler: vk::Sampler,
    sets: vk::DescriptorSetLayout,
    descriptors: vk::DescriptorPool,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    /// Something it was told to do did not end, or not well. All it has then stays until the process ends.
    is_lost: Cell<bool>,
    /// The library itself, which has to outlive all that is above.
    entry: ManuallyDrop<Entry>,
}

/// What the GPU has of a picture. Whatever of it is null was not made yet.
struct Drawing {
    gpu: Rc<Gpu>,
    image: vk::Image,
    view: vk::ImageView,
    memory: vk::DeviceMemory,
}

/// A picture that the compositor draws into.
pub struct Picture {
    drawing: Drawing,
    pub size: (u32, u32),
    pub format: u32,
    pub modifier: u64,
    pub planes: Vec<Plane>,
    pub shared: OwnedFd,
}

/// NV12 that the processor reads. Rows are `stride` bytes apart, and those of colour begin at `colour`.
pub struct Frame {
    gpu: Rc<Gpu>,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    at: NonNull<u8>,
    /// The `Part` sits behind the picture, at this offset.
    part: usize,
    is_coherent: bool,
    set: vk::DescriptorSet,
    pub stride: usize,
    pub colour: usize,
}

/// Where a display is in the whole, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Place {
    /// The one nearest to these edges that the shader can fill.
    pub fn snapped(left: f64, top: f64, right: f64, bottom: f64) -> Self {
        let to = |value: f64, step: f64| ((value / step).round() * step).max(0.) as u32;
        let (x, y) = (to(left, 4.), to(top, 2.));
        Self { x, y, width: to(right, 4.).saturating_sub(x).max(4), height: to(bottom, 2.).saturating_sub(y).max(2) }
    }
}

/// How a place on the display is found in the picture of it, for a `wl_output.transform`.
fn turned(transform: u32) -> ([f32; 4], [f32; 2]) {
    match transform {
        1 => ([0., 1., -1., 0.], [0., 1.]),
        2 => ([-1., 0., 0., -1.], [1., 1.]),
        3 => ([0., -1., 1., 0.], [1., 0.]),
        4 => ([-1., 0., 0., 1.], [1., 0.]),
        5 => ([0., 1., 1., 0.], [0., 0.]),
        6 => ([1., 0., 0., -1.], [0., 1.]),
        7 => ([0., -1., -1., 0.], [1., 1.]),
        _ => ([1., 0., 0., 1.], [0., 0.]),
    }
}

impl Gpu {
    /// The GPU with this device number, whichever of its nodes that is.
    pub fn open(number: u64) -> Outcome<Self> {
        // SAFETY: the loader is a library that does nothing harmful when it is loaded.
        let entry = unsafe { Entry::load() }.map_err(|_| vk::Result::ERROR_INITIALIZATION_FAILED)?;
        let about = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
        // SAFETY: for all of this function, what is passed was made here and lives until the call returns.
        unsafe {
            let instance = entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&about), None)?;
            let (physical, family, device) = match Self::device(&instance, number) {
                Ok(found) => found,
                Err(error) => {
                    instance.destroy_instance(None);
                    return Err(error);
                }
            };
            // What is still missing when something fails is null, which may be freed as well.
            let mut gpu = Self {
                memory: instance.get_physical_device_memory_properties(physical),
                exports: khr::external_memory_fd::Device::new(&instance, &device),
                layouts: ext::image_drm_format_modifier::Device::new(&instance, &device),
                queue: device.get_device_queue(family, 0),
                device,
                instance,
                physical,
                family,
                pool: vk::CommandPool::null(),
                commands: vk::CommandBuffer::null(),
                fence: vk::Fence::null(),
                sampler: vk::Sampler::null(),
                sets: vk::DescriptorSetLayout::null(),
                descriptors: vk::DescriptorPool::null(),
                layout: vk::PipelineLayout::null(),
                pipeline: vk::Pipeline::null(),
                is_lost: Cell::new(false),
                entry: ManuallyDrop::new(entry),
            };
            gpu.prepare()?;
            Ok(gpu)
        }
    }

    unsafe fn device(instance: &ash::Instance, number: u64) -> Outcome<(vk::PhysicalDevice, u32, ash::Device)> {
        // SAFETY: as in `open`.
        unsafe {
            let (physical, family) = Self::find(instance, number)?.ok_or(vk::Result::ERROR_INCOMPATIBLE_DRIVER)?;
            let queues = [vk::DeviceQueueCreateInfo::default().queue_family_index(family).queue_priorities(&[1.])];
            let needs = NEEDS.map(CStr::as_ptr);
            let wanted = vk::DeviceCreateInfo::default().queue_create_infos(&queues).enabled_extension_names(&needs);
            Ok((physical, family, instance.create_device(physical, &wanted, None)?))
        }
    }

    unsafe fn prepare(&mut self) -> Outcome<()> {
        let device = &self.device;
        // SAFETY: as in `open`.
        unsafe {
            self.pool = device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(self.family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            self.commands = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default().command_pool(self.pool).command_buffer_count(1),
            )?[0];
            self.fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
            self.sampler = device.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )?;
            let kinds = [
                vk::DescriptorType::SAMPLED_IMAGE,
                vk::DescriptorType::SAMPLER,
                vk::DescriptorType::UNIFORM_BUFFER,
                vk::DescriptorType::STORAGE_BUFFER,
            ];
            let bindings: Vec<_> = (0..)
                .zip(kinds)
                .map(|(binding, kind)| {
                    vk::DescriptorSetLayoutBinding::default()
                        .binding(binding)
                        .descriptor_type(kind)
                        .descriptor_count(1)
                        .stage_flags(vk::ShaderStageFlags::COMPUTE)
                })
                .collect();
            self.sets = device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;
            // One set for each `Frame`, of which there are as many as displays, and a few while sizes change.
            const FRAMES: u32 = 64;
            let sizes = kinds.map(|kind| vk::DescriptorPoolSize::default().ty(kind).descriptor_count(FRAMES));
            self.descriptors = device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                    .max_sets(FRAMES)
                    .pool_sizes(&sizes),
                None,
            )?;
            let all_sets = [self.sets];
            self.layout =
                device.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&all_sets), None)?;
            let mut code = std::io::Cursor::new(include_bytes!(concat!(env!("OUT_DIR"), "/convert.spv")));
            let code = ash::util::read_spv(&mut code).map_err(|_| vk::Result::ERROR_INVALID_SHADER_NV)?;
            let shader = device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)?;
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(shader)
                .name(c"main");
            let pipelines = device.create_compute_pipelines(
                vk::PipelineCache::null(),
                &[vk::ComputePipelineCreateInfo::default().stage(stage).layout(self.layout)],
                None,
            );
            device.destroy_shader_module(shader, None);
            self.pipeline = pipelines.map_err(|(_, error)| error)?[0];
        }
        Ok(())
    }

    unsafe fn find(instance: &ash::Instance, number: u64) -> Outcome<Option<(vk::PhysicalDevice, u32)>> {
        // SAFETY: the instance is alive, and every device comes from it.
        unsafe {
            for physical in instance.enumerate_physical_devices()? {
                let has = instance.enumerate_device_extension_properties(physical)?;
                let has = |name: &CStr| has.iter().any(|one| one.extension_name_as_c_str() == Ok(name));
                if !has(ext::physical_device_drm::NAME) || !NEEDS.iter().all(|name| has(name)) {
                    continue;
                }
                let mut nodes = vk::PhysicalDeviceDrmPropertiesEXT::default();
                let mut about = vk::PhysicalDeviceProperties2::default().push_next(&mut nodes);
                instance.get_physical_device_properties2(physical, &mut about);
                let is = |major: i64, minor: i64| libc::makedev(major as u32, minor as u32) == number;
                if !is(nodes.primary_major, nodes.primary_minor) && !is(nodes.render_major, nodes.render_minor) {
                    continue;
                }
                let families = instance.get_physical_device_queue_family_properties(physical);
                let family = families.iter().position(|one| one.queue_flags.contains(vk::QueueFlags::COMPUTE));
                return Ok(family.map(|family| (physical, family as u32)));
            }
            Ok(None)
        }
    }

    /// The layouts of a format that the shader can read, in one plane each.
    fn modifiers(&self, format: vk::Format) -> Vec<u64> {
        // SAFETY: the second call gets room for as many as the first one counted.
        unsafe {
            let ask = |list: &mut vk::DrmFormatModifierPropertiesListEXT| {
                let mut about = vk::FormatProperties2::default().push_next(list);
                self.instance.get_physical_device_format_properties2(self.physical, format, &mut about);
            };
            let mut counted = vk::DrmFormatModifierPropertiesListEXT::default();
            ask(&mut counted);
            let mut all =
                vec![vk::DrmFormatModifierPropertiesEXT::default(); counted.drm_format_modifier_count as usize];
            ask(&mut vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut all));
            let needs = vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR;
            all.retain(|one| {
                one.drm_format_modifier_plane_count == 1 && one.drm_format_modifier_tiling_features.contains(needs)
            });
            all.into_iter().map(|one| one.drm_format_modifier).collect()
        }
    }

    fn allocate(
        &self,
        needs: &vk::MemoryRequirements,
        wanted: &[vk::MemoryPropertyFlags],
        info: vk::MemoryAllocateInfo,
    ) -> Outcome<(vk::DeviceMemory, vk::MemoryPropertyFlags)> {
        let types = &self.memory.memory_types[..self.memory.memory_type_count as usize];
        let fits = |flags: &vk::MemoryPropertyFlags| {
            let mut types = (0u32..).zip(types);
            types.find(|(index, one)| needs.memory_type_bits & (1 << index) != 0 && one.property_flags.contains(*flags))
        };
        let (index, kind) = wanted.iter().find_map(fits).ok_or(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)?;
        let info = info.allocation_size(needs.size).memory_type_index(index);
        // SAFETY: the type is one of this GPU.
        Ok((unsafe { self.device.allocate_memory(&info, None) }?, kind.property_flags))
    }

    /// Memory for a picture of a display with these constraints.
    pub fn picture(self: &Rc<Self>, constraints: &Constraints) -> Outcome<Picture> {
        let (width, height) = constraints.size;
        let choice = FORMATS.iter().find_map(|(code, format)| {
            let (_, offered) = constraints.formats.iter().find(|(offered, _)| offered == code)?;
            let mut both = self.modifiers(*format);
            both.retain(|modifier| offered.contains(modifier));
            (!both.is_empty()).then_some((*code, *format, both))
        });
        let (code, format, modifiers) = choice.ok_or(vk::Result::ERROR_FORMAT_NOT_SUPPORTED)?;
        // SAFETY: every object is made here for this device, and is given to `Drawing` at once, which frees it.
        unsafe {
            let mut shared = vk::ExternalMemoryImageCreateInfo::default().handle_types(DMABUF);
            let mut layouts = vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&modifiers);
            let info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(format)
                .extent(vk::Extent3D { width, height, depth: 1 })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(USAGE)
                .push_next(&mut shared)
                .push_next(&mut layouts);
            let image = self.device.create_image(&info, None)?;
            let (view, memory) = (vk::ImageView::null(), vk::DeviceMemory::null());
            let mut drawing = Drawing { gpu: self.clone(), image, view, memory };
            let needs = self.device.get_image_memory_requirements(image);
            let mut alone = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(DMABUF);
            let info = vk::MemoryAllocateInfo::default().push_next(&mut alone).push_next(&mut export);
            let wanted = [vk::MemoryPropertyFlags::DEVICE_LOCAL, vk::MemoryPropertyFlags::empty()];
            (drawing.memory, _) = self.allocate(&needs, &wanted, info)?;
            self.device.bind_image_memory(image, drawing.memory, 0)?;
            let mut chosen = vk::ImageDrmFormatModifierPropertiesEXT::default();
            self.layouts.get_image_drm_format_modifier_properties(image, &mut chosen)?;
            let plane = vk::ImageSubresource::default().aspect_mask(vk::ImageAspectFlags::MEMORY_PLANE_0_EXT);
            let plane = self.device.get_image_subresource_layout(image, plane);
            let info = vk::MemoryGetFdInfoKHR::default().memory(drawing.memory).handle_type(DMABUF);
            let shared = OwnedFd::from_raw_fd(self.exports.get_memory_fd(&info)?);
            let info = vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(format)
                .subresource_range(WHOLE);
            drawing.view = self.device.create_image_view(&info, None)?;
            self.run(|commands| {
                self.hand(commands, image, vk::ImageLayout::UNDEFINED, (self.family, vk::QUEUE_FAMILY_FOREIGN_EXT));
            })?;
            Ok(Picture {
                drawing,
                size: constraints.size,
                format: code,
                modifier: chosen.drm_format_modifier,
                planes: vec![Plane { offset: plane.offset as u32, stride: plane.row_pitch as u32 }],
                shared,
            })
        }
    }

    /// Gives a picture from one user to another.
    unsafe fn hand(&self, commands: vk::CommandBuffer, image: vk::Image, was: vk::ImageLayout, by: (u32, u32)) {
        let barrier = vk::ImageMemoryBarrier::default()
            .image(image)
            .old_layout(was)
            .new_layout(vk::ImageLayout::GENERAL)
            .src_queue_family_index(by.0)
            .dst_queue_family_index(by.1)
            .dst_access_mask(vk::AccessFlags::SHADER_READ)
            .subresource_range(WHOLE);
        // SAFETY: the commands are being recorded, and the image lives until they have run.
        unsafe {
            self.device.cmd_pipeline_barrier(
                commands,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier],
            );
        }
    }

    /// Runs commands and waits for them. After an error it is not known whether they are over.
    fn run(&self, record: impl FnOnce(vk::CommandBuffer)) -> Outcome<()> {
        if self.is_lost.replace(true) {
            return Err(vk::Result::ERROR_DEVICE_LOST);
        }
        // SAFETY: the one buffer of commands is only used here, and is done when this returns well. If it
        // does not, this is the last time.
        unsafe {
            let once = vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            self.device.begin_command_buffer(self.commands, &once)?;
            record(self.commands);
            self.device.end_command_buffer(self.commands)?;
            let commands = [self.commands];
            let work = vk::SubmitInfo::default().command_buffers(&commands);
            self.device.queue_submit(self.queue, &[work], self.fence)?;
            self.device.wait_for_fences(&[self.fence], true, PATIENCE)?;
            self.device.reset_fences(&[self.fence])?;
        }
        self.is_lost.set(false);
        Ok(())
    }

    /// Room for a picture of this size, black to begin with.
    pub fn frame(self: &Rc<Self>, width: u32, height: u32) -> Outcome<Frame> {
        let stride = width.next_multiple_of(64) as usize;
        let colour = stride * height as usize;
        // 256 is the most that a GPU may ask for between the offsets of buffers.
        let part = (colour + colour / 2).next_multiple_of(256);
        // SAFETY: every object is made here for this device, and is given to `Frame` at once, which frees it.
        unsafe {
            let info = vk::BufferCreateInfo::default()
                .size((part + size_of::<Part>()) as u64)
                .usage(vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::UNIFORM_BUFFER);
            let buffer = self.device.create_buffer(&info, None)?;
            let mut frame = Frame {
                gpu: self.clone(),
                buffer,
                memory: vk::DeviceMemory::null(),
                at: NonNull::dangling(),
                part,
                is_coherent: false,
                set: vk::DescriptorSet::null(),
                stride,
                colour,
            };
            let needs = self.device.get_buffer_memory_requirements(buffer);
            use vk::MemoryPropertyFlags as F;
            // The encoder reads all of it, which is very slow from memory that has no cache.
            let wanted = [
                F::HOST_VISIBLE | F::HOST_CACHED | F::HOST_COHERENT,
                F::HOST_VISIBLE | F::HOST_CACHED,
                F::HOST_VISIBLE,
            ];
            let (memory, kind) = self.allocate(&needs, &wanted, vk::MemoryAllocateInfo::default())?;
            (frame.memory, frame.is_coherent) = (memory, kind.contains(F::HOST_COHERENT));
            self.device.bind_buffer_memory(buffer, memory, 0)?;
            let at = self.device.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())?;
            frame.at = NonNull::new(at.cast::<u8>()).ok_or(vk::Result::ERROR_MEMORY_MAP_FAILED)?;
            frame.at.write_bytes(16, colour);
            frame.at.add(colour).write_bytes(128, colour / 2);
            let layouts = [self.sets];
            let info = vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.descriptors).set_layouts(&layouts);
            frame.set = self.device.allocate_descriptor_sets(&info)?[0];
            let sampler = [vk::DescriptorImageInfo::default().sampler(self.sampler)];
            let uniform = [vk::DescriptorBufferInfo::default()
                .buffer(buffer)
                .offset(part as u64)
                .range(size_of::<Part>() as u64)];
            let storage = [vk::DescriptorBufferInfo::default().buffer(buffer).range((colour + colour / 2) as u64)];
            let to = |binding| vk::WriteDescriptorSet::default().dst_set(frame.set).dst_binding(binding);
            self.device.update_descriptor_sets(
                &[
                    to(1).descriptor_type(vk::DescriptorType::SAMPLER).image_info(&sampler),
                    to(2).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER).buffer_info(&uniform),
                    to(3).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&storage),
                ],
                &[],
            );
            Ok(frame)
        }
    }
}

impl Frame {
    /// Puts a picture into its place, and waits until it is there.
    /// After an error the GPU can still be at it, so nothing of it is used or freed any more.
    pub fn convert(&mut self, picture: &Picture, transform: u32, place: Place) -> Outcome<()> {
        let gpu = &self.gpu;
        // The one before may still be reading what is written below.
        if gpu.is_lost.get() {
            return Err(vk::Result::ERROR_DEVICE_LOST);
        }
        let (turn, origin) = turned(transform);
        let (across, down) =
            if turn[0] == 0. { (picture.size.1, picture.size.0) } else { (picture.size.0, picture.size.1) };
        let taps = [across.div_ceil(place.width), down.div_ceil(place.height)].map(|taps| taps.clamp(1, MOST_TAPS));
        let Place { x, y, width, height } = place;
        let part = Part {
            place: [x, y, width, height],
            turn,
            origin,
            taps,
            stride: self.stride as u32 / 4,
            colour: self.colour as u32 / 4,
            unused: [0; 2],
        };
        // SAFETY: there is room for one behind the picture, and the GPU is not reading it now.
        unsafe { self.at.add(self.part).cast::<Part>().write_unaligned(part) };
        let all = [vk::MappedMemoryRange::default().memory(self.memory).size(vk::WHOLE_SIZE)];
        // SAFETY: the picture is one of this GPU, and nobody else uses either until this is over.
        unsafe {
            if !self.is_coherent {
                gpu.device.flush_mapped_memory_ranges(&all)?;
            }
            let from = [vk::DescriptorImageInfo::default()
                .image_view(picture.drawing.view)
                .image_layout(vk::ImageLayout::GENERAL)];
            let write = vk::WriteDescriptorSet::default()
                .dst_set(self.set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(&from);
            gpu.device.update_descriptor_sets(&[write], &[]);
            gpu.run(|commands| {
                let (us, others) = (gpu.family, vk::QUEUE_FAMILY_FOREIGN_EXT);
                gpu.hand(commands, picture.drawing.image, vk::ImageLayout::GENERAL, (others, us));
                gpu.device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::COMPUTE, gpu.pipeline);
                let sets = [self.set];
                gpu.device.cmd_bind_descriptor_sets(
                    commands,
                    vk::PipelineBindPoint::COMPUTE,
                    gpu.layout,
                    0,
                    &sets,
                    &[],
                );
                gpu.device.cmd_dispatch(commands, width.div_ceil(32), height.div_ceil(16), 1);
                let written = vk::MemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                    .dst_access_mask(vk::AccessFlags::HOST_READ);
                gpu.device.cmd_pipeline_barrier(
                    commands,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::PipelineStageFlags::HOST,
                    vk::DependencyFlags::empty(),
                    &[written],
                    &[],
                    &[],
                );
                gpu.hand(commands, picture.drawing.image, vk::ImageLayout::GENERAL, (us, others));
            })?;
            if !self.is_coherent {
                gpu.device.invalidate_mapped_memory_ranges(&all)?;
            }
        }
        Ok(())
    }

    /// All rows of brightness, and behind them those of colour.
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: it is mapped for as long as the frame lives, and `convert` needs it for itself to write.
        unsafe { std::slice::from_raw_parts(self.at.as_ptr(), self.colour + self.colour / 2) }
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        if self.gpu.is_lost.get() {
            return;
        }
        // SAFETY: nothing runs on the GPU outside `run`, and nobody else has any of these.
        unsafe {
            let _ = self.gpu.device.free_descriptor_sets(self.gpu.descriptors, &[self.set]);
            self.gpu.device.destroy_buffer(self.buffer, None);
            self.gpu.device.free_memory(self.memory, None);
        }
    }
}

impl Drop for Drawing {
    fn drop(&mut self) {
        if self.gpu.is_lost.get() {
            return;
        }
        // SAFETY: nothing runs on the GPU outside `run`. What the compositor has of it is its own reference.
        unsafe {
            self.gpu.device.destroy_image_view(self.view, None);
            self.gpu.device.destroy_image(self.image, None);
            self.gpu.device.free_memory(self.memory, None);
        }
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        if self.is_lost.get() {
            return;
        }
        // SAFETY: every picture and frame has an `Rc` of this, so all of them are gone.
        unsafe {
            self.device.destroy_pipeline(self.pipeline, None);
            self.device.destroy_pipeline_layout(self.layout, None);
            self.device.destroy_descriptor_pool(self.descriptors, None);
            self.device.destroy_descriptor_set_layout(self.sets, None);
            self.device.destroy_sampler(self.sampler, None);
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
            ManuallyDrop::drop(&mut self.entry);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_has_edges_the_shader_can_fill() {
        let place = Place::snapped(1365.3, 100.9, 2730.7, 868.9);
        assert_eq!(place, Place { x: 1364, y: 100, width: 1368, height: 768 });
        // Two displays side by side share an edge, whatever it is rounded to.
        assert_eq!(Place::snapped(0., 0., 1365.3, 10.).width, place.x);
    }

    #[test]
    fn a_turned_display_is_read_from_the_side_it_is_seen_from() {
        // Where the point a quarter along the upper edge of the panel is seen, for each transform.
        let seen = [(0.25, 0.), (1., 0.25), (0.75, 1.), (0., 0.75), (0.75, 0.), (0., 0.25), (0.25, 1.), (1., 0.75)];
        for (transform, (x, y)) in (0..).zip(seen) {
            let (turn, origin) = turned(transform);
            let at = (turn[0] * x + turn[1] * y + origin[0], turn[2] * x + turn[3] * y + origin[1]);
            assert_eq!(at, (0.25, 0.), "{transform}");
        }
    }

    fn first() -> (u64, Rc<Gpu>) {
        use std::os::unix::fs::MetadataExt;
        let number = std::fs::metadata("/dev/dri/renderD128").unwrap().rdev();
        (number, Rc::new(Gpu::open(number).unwrap()))
    }

    /// Needs a GPU: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn nothing_is_written_for_a_gpu_that_did_not_finish() {
        let (device, gpu) = first();
        let formats = FORMATS.map(|(code, format)| (code, gpu.modifiers(format))).to_vec();
        let picture = gpu.picture(&Constraints { size: (300, 200), device, formats }).unwrap();
        let mut frame = gpu.frame(160, 100).unwrap();
        // SAFETY: the `Part` is mapped, and nothing runs on the GPU.
        let part = |frame: &Frame| unsafe { frame.at.add(frame.part).cast::<[u8; size_of::<Part>()]>().read() };
        frame.convert(&picture, 0, Place { x: 0, y: 0, width: 160, height: 100 }).unwrap();
        let before = part(&frame);
        gpu.is_lost.set(true);
        let second = frame.convert(&picture, 0, Place { x: 0, y: 0, width: 80, height: 50 });
        assert_eq!(second, Err(vk::Result::ERROR_DEVICE_LOST));
        assert_eq!(part(&frame), before);
        gpu.is_lost.set(false);
    }

    /// Needs a GPU: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn a_colour_comes_out_as_bt709() {
        let (number, gpu) = first();
        for (code, format) in FORMATS {
            let modifiers = gpu.modifiers(format);
            assert!(!modifiers.is_empty(), "{code:x}");
            for modifier in modifiers {
                let formats = vec![(code, vec![modifier])];
                let picture = gpu.picture(&Constraints { size: (300, 200), device: number, formats }).unwrap();
                // Exact steps of eight bits, since GPUs do not agree on how to round a half.
                let colour = vk::ClearColorValue { float32: [1., 128. / 255., 64. / 255., 1.] };
                // SAFETY: it is a picture of this GPU that nobody else uses.
                gpu.run(|commands| unsafe {
                    gpu.device.cmd_clear_color_image(
                        commands,
                        picture.drawing.image,
                        vk::ImageLayout::GENERAL,
                        &colour,
                        &[WHOLE],
                    );
                })
                .unwrap();
                let mut frame = gpu.frame(150, 100).unwrap();
                frame.convert(&picture, 0, Place { x: 0, y: 0, width: 150, height: 100 }).unwrap();
                let bytes = frame.bytes();
                let last = (99 * frame.stride + 149, frame.colour + 49 * frame.stride + 148);
                let found = [bytes[0], bytes[last.0], bytes[frame.colour], bytes[last.1], bytes[last.1 + 1]];
                println!("{code:x} {modifier:x}: {found:?}");
                assert_eq!(found, [145, 145, 87, 87, 186], "{code:x} {modifier:x}");
            }
        }
    }
}
