//! Vulkan straight to a monitor through VK_KHR_display: no window system, no DRM, the
//! GPU driver's own display engine (on kellos: NVIDIA's closed ICD on the RTX 2080 Ti).
//! Input is evdev (evdev.rs), as with fb.
//!
//! The GPU composites. comp.rs hands over a scene: layers bottom to top (background,
//! window surfaces, cursor), each with the rectangles that changed since the last one.
//! Every layer lives in a texture here; per frame:
//!
//!   changed rects of a layer --memcpy--> its staging buffer (host-visible, a mirror of
//!   the texture) --vkCmdCopyBufferToImage, changes only--> its texture (device-local)
//!
//! then one render pass into the swapchain image draws each layer as a quad, scaled by
//! an integer (--scale: a 3840x2160 mode shows a 1920x1080 desktop with sharp pixels,
//! so the 8x16 font stays readable). The fragment shader fetches texels exactly, no
//! filtering, so the result is what the CPU compositor would draw, bit for bit but for
//! the rounding of translucent shell pixels (the test below checks that). The shell's
//! layers have textures `scale` times their size, so they are drawn at the monitor's
//! own resolution. Moving a window or the cursor uploads nothing. One frame in
//! flight; FIFO present, so frames are paced by vblank.
//!
//! The Vulkan loader (libvulkan.so.1) is opened at run time (dlopen), so the compositor
//! starts without it and --backend auto falls back to fb. That also means the
//! compositor must be dynamically linked: a static glibc binary cannot load the driver.
//! Every line logged here also goes to /dev/kmsg, so a bare-metal run ends up in
//! kellos's USB-stick log.
use super::{console, evdev::Inputs, Backend};
use crate::comp::{Input, Scene};
use ash::{khr, vk};
use gfx::Rect;
use std::collections::HashMap;
use std::ffi::CStr;
use std::io::Write;
use std::os::fd::RawFd;
use std::time::Duration;

/// Textures hold pixels as they are in memory (0xAARRGGBB little-endian = B, G, R, A).
const TEX_FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;
/// Most layers (descriptor sets) at once.
const MAX_LAYERS: u32 = 1024;
/// More changed rectangles than this in one texture become one bounding box.
const MAX_REGIONS: usize = 32;

static VERT: &[u8] = include_bytes!("../../shaders/layer.vert.spv");
static FRAG: &[u8] = include_bytes!("../../shaders/layer.frag.spv");

/// The shaders' push constants.
#[repr(C)]
struct Push { rect: [f32; 4], target: [f32; 2], tex: [i32; 2], opaque: i32 }

pub struct Opts {
    /// Display mode to use (default: the largest, then the fastest).
    pub mode: Option<(u32, u32)>,
    /// Pixels per desktop pixel (default: mode height / 1080, at least 1).
    pub scale: Option<u32>,
}

fn say(msg: std::fmt::Arguments) {
    eprintln!("compositor: vk: {}", msg);
    if let Ok(mut k) = std::fs::OpenOptions::new().write(true).open("/dev/kmsg") {
        let _ = k.write_all(format!("compositor: vk: {}\n", msg).as_bytes());
    }
}
macro_rules! say { ($($t:tt)*) => { say(format_args!($($t)*)) } }

fn err(what: &str, r: vk::Result) -> std::io::Error { std::io::Error::other(format!("{}: {:?}", what, r)) }
fn fail(msg: String) -> std::io::Error { std::io::Error::other(msg) }

fn find_memory(props: &vk::PhysicalDeviceMemoryProperties, bits: u32, want: vk::MemoryPropertyFlags) -> Option<u32> {
    (0..props.memory_type_count).find(|&i| bits & (1 << i) != 0 && props.memory_types[i as usize].property_flags.contains(want))
}

fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange { aspect_mask: vk::ImageAspectFlags::COLOR, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 }
}

fn layers() -> vk::ImageSubresourceLayers {
    vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 }
}

fn barrier(image: vk::Image, from: vk::ImageLayout, to: vk::ImageLayout, src: vk::AccessFlags, dst: vk::AccessFlags) -> vk::ImageMemoryBarrier<'static> {
    vk::ImageMemoryBarrier::default().image(image).old_layout(from).new_layout(to).src_access_mask(src).dst_access_mask(dst)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED).dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .subresource_range(color_range())
}

/// One layer's texture and the staging buffer that mirrors it.
struct Tex {
    w: u32,
    h: u32,
    image: vk::Image,
    mem: vk::DeviceMemory,
    view: vk::ImageView,
    staging: vk::Buffer,
    staging_mem: vk::DeviceMemory,
    ptr: *mut u32,
    set: vk::DescriptorSet,
    /// Never written yet (layout UNDEFINED).
    fresh: bool,
    /// In the staging buffer, not yet copied into the image.
    pending: Vec<Rect>,
    /// In the current scene.
    used: bool,
}

/// The device, the layer textures and the pipeline that draws them; everything that
/// does not depend on where frames go. Also used by the tests, rendering into an
/// offscreen image in place of the swapchain.
struct Gpu {
    device: ash::Device,
    queue: vk::Queue,
    mem: vk::PhysicalDeviceMemoryProperties,
    pool: vk::CommandPool,
    cb: vk::CommandBuffer,
    fence: vk::Fence,
    /// A submission is in flight on `fence`.
    armed: bool,
    render_pass: vk::RenderPass,
    set_layout: vk::DescriptorSetLayout,
    desc_pool: vk::DescriptorPool,
    sampler: vk::Sampler,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    textures: HashMap<u64, Tex>,
    /// Desktop size.
    w: u32,
    h: u32,
}

impl Gpu {
    /// `format` and `final_layout`: the images frames are drawn into, and the layout
    /// they are left in.
    unsafe fn new(instance: &ash::Instance, pdev: vk::PhysicalDevice, fam: u32, device_exts: &[*const std::ffi::c_char], w: u32, h: u32,
                  format: vk::Format, final_layout: vk::ImageLayout) -> std::io::Result<Gpu> {
        let prio = [1.0f32];
        let qci = [vk::DeviceQueueCreateInfo::default().queue_family_index(fam).queue_priorities(&prio)];
        let dci = vk::DeviceCreateInfo::default().queue_create_infos(&qci).enabled_extension_names(device_exts);
        let device = instance.create_device(pdev, &dci, None).map_err(|r| err("vkCreateDevice", r))?;
        let queue = device.get_device_queue(fam, 0);
        // From here on, a failure leaks into process exit; fine for a display server.
        let pool = device.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(fam)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None).map_err(|r| err("vkCreateCommandPool", r))?;
        let cb = device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool)
            .level(vk::CommandBufferLevel::PRIMARY).command_buffer_count(1)).map_err(|r| err("vkAllocateCommandBuffers", r))?[0];
        let fence = device.create_fence(&vk::FenceCreateInfo::default(), None).map_err(|r| err("vkCreateFence", r))?;
        let mem = instance.get_physical_device_memory_properties(pdev);

        // Clear (the strip a non-multiple mode leaves is black), draw, leave in final_layout.
        let att = [vk::AttachmentDescription::default().format(format).samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR).store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE).stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED).final_layout(final_layout)];
        let color = [vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL }];
        let sub = [vk::SubpassDescription::default().pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS).color_attachments(&color)];
        let deps = [
            // The image is ours once acquire's semaphore (waited at this stage) says so.
            vk::SubpassDependency::default().src_subpass(vk::SUBPASS_EXTERNAL).dst_subpass(0)
                .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT).dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE),
            // Whatever reads it next (present, or a test's copy).
            vk::SubpassDependency::default().src_subpass(0).dst_subpass(vk::SUBPASS_EXTERNAL)
                .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT).dst_stage_mask(vk::PipelineStageFlags::TRANSFER)
                .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE).dst_access_mask(vk::AccessFlags::TRANSFER_READ),
        ];
        let render_pass = device.create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&att).subpasses(&sub).dependencies(&deps), None)
            .map_err(|r| err("vkCreateRenderPass", r))?;

        let binding = [vk::DescriptorSetLayoutBinding::default().binding(0).descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT)];
        let set_layout = device.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding), None)
            .map_err(|r| err("vkCreateDescriptorSetLayout", r))?;
        let sizes = [vk::DescriptorPoolSize { ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER, descriptor_count: MAX_LAYERS }];
        let desc_pool = device.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(MAX_LAYERS).pool_sizes(&sizes)
            .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET), None).map_err(|r| err("vkCreateDescriptorPool", r))?;
        // texelFetch ignores filtering; a sampler is only needed for the descriptor type.
        let sampler = device.create_sampler(&vk::SamplerCreateInfo::default().mag_filter(vk::Filter::NEAREST).min_filter(vk::Filter::NEAREST)
            .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE).address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE), None).map_err(|r| err("vkCreateSampler", r))?;
        let ranges = [vk::PushConstantRange { stage_flags: vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
            offset: 0, size: std::mem::size_of::<Push>() as u32 }];
        let set_layouts = [set_layout];
        let layout = device.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts).push_constant_ranges(&ranges), None)
            .map_err(|r| err("vkCreatePipelineLayout", r))?;

        let module = |bytes: &[u8]| -> std::io::Result<vk::ShaderModule> {
            let code = ash::util::read_spv(&mut std::io::Cursor::new(bytes))?;
            device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None).map_err(|r| err("vkCreateShaderModule", r))
        };
        let (vs, fs) = (module(VERT)?, module(FRAG)?);
        let stages = [
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(c"main"),
        ];
        let vertex = vk::PipelineVertexInputStateCreateInfo::default();
        let assembly = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_STRIP);
        let viewport = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
        let raster = vk::PipelineRasterizationStateCreateInfo::default().polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE).front_face(vk::FrontFace::COUNTER_CLOCKWISE).line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
        // Straight alpha (the cursor); opaque layers come out with alpha 1, which copies.
        let blend_att = [vk::PipelineColorBlendAttachmentState::default().blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA).dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD).src_alpha_blend_factor(vk::BlendFactor::ONE)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA).alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_att);
        let dynamic = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic);
        let pci = [vk::GraphicsPipelineCreateInfo::default().stages(&stages).vertex_input_state(&vertex).input_assembly_state(&assembly)
            .viewport_state(&viewport).rasterization_state(&raster).multisample_state(&multisample).color_blend_state(&blend)
            .dynamic_state(&dynamic).layout(layout).render_pass(render_pass).subpass(0)];
        let pipeline = device.create_graphics_pipelines(vk::PipelineCache::null(), &pci, None).map_err(|(_, r)| err("vkCreateGraphicsPipelines", r))?[0];
        device.destroy_shader_module(vs, None);
        device.destroy_shader_module(fs, None);

        Ok(Gpu { device, queue, mem, pool, cb, fence, armed: false, render_pass, set_layout, desc_pool, sampler, layout, pipeline,
            textures: HashMap::new(), w, h })
    }

    unsafe fn new_tex(&self, w: u32, h: u32) -> Result<Tex, vk::Result> {
        let d = &self.device;
        let bytes = w as u64 * h as u64 * 4;
        let staging = d.create_buffer(&vk::BufferCreateInfo::default().size(bytes).usage(vk::BufferUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE), None)?;
        let req = d.get_buffer_memory_requirements(staging);
        let ty = find_memory(&self.mem, req.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT)
            .ok_or(vk::Result::ERROR_FEATURE_NOT_PRESENT)?;
        let staging_mem = d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None)?;
        d.bind_buffer_memory(staging, staging_mem, 0)?;
        let ptr = d.map_memory(staging_mem, 0, bytes, vk::MemoryMapFlags::empty())? as *mut u32;

        let image = d.create_image(&vk::ImageCreateInfo::default().image_type(vk::ImageType::TYPE_2D).format(TEX_FORMAT)
            .extent(vk::Extent3D { width: w, height: h, depth: 1 }).mip_levels(1).array_layers(1).samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL).usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE).initial_layout(vk::ImageLayout::UNDEFINED), None)?;
        let req = d.get_image_memory_requirements(image);
        let ty = find_memory(&self.mem, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| find_memory(&self.mem, req.memory_type_bits, vk::MemoryPropertyFlags::empty()))
            .ok_or(vk::Result::ERROR_FEATURE_NOT_PRESENT)?;
        let mem = d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None)?;
        d.bind_image_memory(image, mem, 0)?;
        let view = d.create_image_view(&vk::ImageViewCreateInfo::default().image(image).view_type(vk::ImageViewType::TYPE_2D)
            .format(TEX_FORMAT).subresource_range(color_range()), None)?;
        let sl = [self.set_layout];
        let set = d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.desc_pool).set_layouts(&sl))?[0];
        let info = [vk::DescriptorImageInfo { sampler: self.sampler, image_view: view, image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL }];
        d.update_descriptor_sets(&[vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(&info)], &[]);
        Ok(Tex { w, h, image, mem, view, staging, staging_mem, ptr, set, fresh: true, pending: Vec::new(), used: true })
    }

    /// Only once the GPU is done with it.
    unsafe fn free_tex(&self, t: Tex) {
        let d = &self.device;
        let _ = d.free_descriptor_sets(self.desc_pool, &[t.set]);
        d.destroy_image_view(t.view, None);
        d.destroy_image(t.image, None);
        d.free_memory(t.mem, None);
        d.unmap_memory(t.staging_mem);
        d.destroy_buffer(t.staging, None);
        d.free_memory(t.staging_mem, None);
    }

    /// Wait for the last submission (it may still be reading staging buffers and textures).
    unsafe fn wait(&mut self) -> Result<(), vk::Result> {
        if self.armed {
            self.device.wait_for_fences(&[self.fence], true, 2_000_000_000)?;
            self.armed = false;
        }
        Ok(())
    }

    /// After wait(): bring the textures in line with `scene` (new ones, resized ones,
    /// gone ones) and copy what changed into their staging buffers.
    unsafe fn prepare(&mut self, scene: &Scene) -> Result<(), vk::Result> {
        for t in self.textures.values_mut() { t.used = false; }
        for l in &scene.layers {
            let (w, h) = (l.tex_w.max(1) as u32, l.tex_h.max(1) as u32);
            if self.textures.get(&l.id).is_some_and(|t| (t.w, t.h) != (w, h)) {
                let t = self.textures.remove(&l.id).unwrap();
                self.free_tex(t);
            }
            let new = !self.textures.contains_key(&l.id);
            if new {
                let t = self.new_tex(w, h)?;
                self.textures.insert(l.id, t);
            }
            let t = self.textures.get_mut(&l.id).unwrap();
            t.used = true;
            let full = Rect::new(0, 0, w as i32, h as i32);
            let rects: Vec<Rect> = if new { vec![full] } else { l.dirty.iter().map(|r| r.intersect(&full)).filter(|r| !r.is_empty()).collect() };
            for r in &rects {
                for y in r.y as usize..r.bottom() as usize {
                    let (a, b) = (y * w as usize + r.x as usize, y * w as usize + r.right() as usize);
                    std::ptr::copy_nonoverlapping(l.pixels[a..b].as_ptr(), t.ptr.add(a), b - a);
                }
            }
            t.pending.extend(rects);
            if t.pending.len() > MAX_REGIONS { t.pending = vec![t.pending.iter().fold(Rect::default(), |a, r| a.union(r))]; }
        }
        let gone: Vec<u64> = self.textures.iter().filter(|(_, t)| !t.used).map(|(&k, _)| k).collect();
        for k in gone { let t = self.textures.remove(&k).unwrap(); self.free_tex(t); }
        Ok(())
    }

    unsafe fn begin(&self) -> Result<(), vk::Result> {
        self.device.reset_command_buffer(self.cb, vk::CommandBufferResetFlags::empty())?;
        self.device.begin_command_buffer(self.cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))
    }

    /// Record (into self.cb, already begun): pending uploads, then the scene drawn into
    /// `fb` (`extent`), each desktop pixel `scale` x `scale` framebuffer pixels.
    unsafe fn record(&mut self, scene: &Scene, fb: vk::Framebuffer, extent: vk::Extent2D, scale: u32) {
        let (d, cb) = (&self.device, self.cb);
        let mut to_dst = Vec::new();
        let mut to_read = Vec::new();
        for t in self.textures.values().filter(|t| !t.pending.is_empty()) {
            let (from, access, ) = if t.fresh { (vk::ImageLayout::UNDEFINED, vk::AccessFlags::empty()) }
                else { (vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::AccessFlags::SHADER_READ) };
            to_dst.push(barrier(t.image, from, vk::ImageLayout::TRANSFER_DST_OPTIMAL, access, vk::AccessFlags::TRANSFER_WRITE));
            to_read.push(barrier(t.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::SHADER_READ));
        }
        if !to_dst.is_empty() {
            d.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::FRAGMENT_SHADER, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &to_dst);
            for t in self.textures.values_mut().filter(|t| !t.pending.is_empty()) {
                let regions: Vec<vk::BufferImageCopy> = t.pending.iter().map(|r| vk::BufferImageCopy {
                    buffer_offset: (r.y as u64 * t.w as u64 + r.x as u64) * 4,
                    buffer_row_length: t.w,
                    buffer_image_height: 0,
                    image_subresource: layers(),
                    image_offset: vk::Offset3D { x: r.x, y: r.y, z: 0 },
                    image_extent: vk::Extent3D { width: r.w as u32, height: r.h as u32, depth: 1 },
                }).collect();
                d.cmd_copy_buffer_to_image(cb, t.staging, t.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &regions);
            }
            d.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::FRAGMENT_SHADER, vk::DependencyFlags::empty(), &[], &[], &to_read);
        }

        let clear = [vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } }];
        let area = vk::Rect2D { offset: vk::Offset2D::default(), extent };
        d.cmd_begin_render_pass(cb, &vk::RenderPassBeginInfo::default().render_pass(self.render_pass).framebuffer(fb)
            .render_area(area).clear_values(&clear), vk::SubpassContents::INLINE);
        d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
        d.cmd_set_viewport(cb, 0, &[vk::Viewport { x: 0.0, y: 0.0, width: extent.width as f32, height: extent.height as f32, min_depth: 0.0, max_depth: 1.0 }]);
        // Only the scaled desktop: the strip a non-multiple mode leaves stays black.
        let desk = vk::Extent2D { width: (self.w * scale).min(extent.width), height: (self.h * scale).min(extent.height) };
        d.cmd_set_scissor(cb, 0, &[vk::Rect2D { offset: vk::Offset2D::default(), extent: desk }]);
        let s = scale as f32;
        for l in &scene.layers {
            let Some(t) = self.textures.get(&l.id) else { continue };
            let r = l.rect;
            let p = Push { rect: [r.x as f32 * s, r.y as f32 * s, r.w as f32 * s, r.h as f32 * s],
                target: [extent.width as f32, extent.height as f32], tex: [t.w as i32, t.h as i32], opaque: l.opaque as i32 };
            let bytes = std::slice::from_raw_parts(&p as *const Push as *const u8, std::mem::size_of::<Push>());
            d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, self.layout, 0, &[t.set], &[]);
            d.cmd_push_constants(cb, self.layout, vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT, 0, bytes);
            d.cmd_draw(cb, 4, 1, 0, 0);
        }
        d.cmd_end_render_pass(cb);
    }

    /// The recorded uploads were submitted.
    fn submitted(&mut self) {
        self.armed = true;
        for t in self.textures.values_mut() {
            if !t.pending.is_empty() { t.pending.clear(); t.fresh = false; }
        }
    }

    unsafe fn framebuffer(&self, view: vk::ImageView, extent: vk::Extent2D) -> Result<vk::Framebuffer, vk::Result> {
        let views = [view];
        self.device.create_framebuffer(&vk::FramebufferCreateInfo::default().render_pass(self.render_pass).attachments(&views)
            .width(extent.width).height(extent.height).layers(1), None)
    }

    unsafe fn destroy(&mut self) {
        let _ = self.device.device_wait_idle();
        for (_, t) in std::mem::take(&mut self.textures) { self.free_tex(t); }
        let d = &self.device;
        d.destroy_pipeline(self.pipeline, None);
        d.destroy_pipeline_layout(self.layout, None);
        d.destroy_sampler(self.sampler, None);
        d.destroy_descriptor_pool(self.desc_pool, None);
        d.destroy_descriptor_set_layout(self.set_layout, None);
        d.destroy_render_pass(self.render_pass, None);
        d.destroy_fence(self.fence, None);
        d.destroy_command_pool(self.pool, None);
        d.destroy_device(None);
    }
}

/// What probe() picked.
struct Choice { pdev: vk::PhysicalDevice, mode: vk::DisplayModeKHR, extent: vk::Extent2D, plane: u32, stack: u32, alpha: vk::DisplayPlaneAlphaFlagsKHR }

/// Log every GPU, display, mode and plane; pick a GPU with a display, its mode and a
/// free plane that can show it.
unsafe fn probe(instance: &ash::Instance, disp: &khr::display::Instance, want: Option<(u32, u32)>) -> std::io::Result<Choice> {
    let gpus = instance.enumerate_physical_devices().map_err(|r| err("vkEnumeratePhysicalDevices", r))?;
    if gpus.is_empty() { return Err(fail("no Vulkan devices".into())); }
    let mut pick: Option<(vk::PhysicalDevice, Vec<vk::DisplayKHR>)> = None;
    for (i, &g) in gpus.iter().enumerate() {
        let p = instance.get_physical_device_properties(g);
        let name = CStr::from_ptr(p.device_name.as_ptr()).to_string_lossy();
        let ds = disp.get_physical_device_display_properties(g);
        say!("GPU {}: {} (Vulkan {}.{}.{}): {}", i, name, vk::api_version_major(p.api_version), vk::api_version_minor(p.api_version),
            vk::api_version_patch(p.api_version), match &ds { Ok(d) => format!("{} display(s)", d.len()), Err(e) => format!("display query failed: {:?}", e) });
        if let Ok(ds) = ds {
            for (n, d) in ds.iter().enumerate() {
                let dn = if d.display_name.is_null() { "?".into() } else { CStr::from_ptr(d.display_name).to_string_lossy() };
                say!("  display {}: \"{}\" {}x{}", n, dn, d.physical_resolution.width, d.physical_resolution.height);
            }
            if pick.is_none() && !ds.is_empty() { pick = Some((g, ds.iter().map(|d| d.display).collect())); }
        }
    }
    let (pdev, displays) = pick.ok_or_else(|| fail("no GPU reports a connected display".into()))?;

    // The largest mode (then the fastest) on the first display that has one, or exactly `want`.
    let mut best: Option<(vk::DisplayKHR, vk::DisplayModeKHR, vk::Extent2D, u32)> = None;
    for &d in &displays {
        let modes = disp.get_display_mode_properties(pdev, d).map_err(|r| err("vkGetDisplayModePropertiesKHR", r))?;
        for m in &modes {
            let (e, hz) = (m.parameters.visible_region, m.parameters.refresh_rate);
            if want.is_some_and(|(w, h)| (e.width, e.height) != (w, h)) { continue; }
            if best.is_some_and(|b| b.0 != d) { continue; }
            let area = e.width as u64 * e.height as u64;
            let better = match best { None => true, Some((_, _, be, bhz)) => {
                let ba = be.width as u64 * be.height as u64;
                area > ba || (area == ba && hz > bhz)
            } };
            if better { best = Some((d, m.display_mode, e, hz)); }
        }
        let list: Vec<String> = modes.iter().map(|m| format!("{}x{}@{}", m.parameters.visible_region.width,
            m.parameters.visible_region.height, (m.parameters.refresh_rate + 500) / 1000)).collect();
        say!("  modes: {}", list.join(" "));
    }
    let (display, mode, extent, hz) = best.ok_or_else(|| fail(match want {
        Some((w, h)) => format!("no {}x{} mode", w, h), None => "no display modes".into() }))?;
    say!("mode {}x{} @ {}.{:03} Hz", extent.width, extent.height, hz / 1000, hz % 1000);

    let planes = disp.get_physical_device_display_plane_properties(pdev).map_err(|r| err("vkGetPhysicalDeviceDisplayPlanePropertiesKHR", r))?;
    for (i, p) in planes.iter().enumerate() {
        let i = i as u32;
        let sup = disp.get_display_plane_supported_displays(pdev, i).map_err(|r| err("vkGetDisplayPlaneSupportedDisplaysKHR", r))?;
        let busy = p.current_display != vk::DisplayKHR::null() && p.current_display != display;
        if !sup.contains(&display) || busy { continue; }
        let caps = disp.get_display_plane_capabilities(pdev, mode, i).map_err(|r| err("vkGetDisplayPlaneCapabilitiesKHR", r))?;
        let alpha = [vk::DisplayPlaneAlphaFlagsKHR::OPAQUE, vk::DisplayPlaneAlphaFlagsKHR::GLOBAL,
            vk::DisplayPlaneAlphaFlagsKHR::PER_PIXEL, vk::DisplayPlaneAlphaFlagsKHR::PER_PIXEL_PREMULTIPLIED]
            .into_iter().find(|a| caps.supported_alpha.contains(*a)).unwrap_or(vk::DisplayPlaneAlphaFlagsKHR::OPAQUE);
        say!("plane {} (stack index {}), alpha {:?}", i, p.current_stack_index, alpha);
        return Ok(Choice { pdev, mode, extent, plane: i, stack: p.current_stack_index, alpha });
    }
    Err(fail("no free plane can show the display".into()))
}

unsafe fn make_instance(entry: &ash::Entry, exts: &[*const std::ffi::c_char]) -> std::io::Result<ash::Instance> {
    let app = vk::ApplicationInfo::default().application_name(c"kellos-gui compositor").api_version(vk::API_VERSION_1_1);
    entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app).enabled_extension_names(exts), None)
        .map_err(|r| err("vkCreateInstance", r))
}

unsafe fn load() -> std::io::Result<ash::Entry> {
    ash::Entry::load().map_err(|e| fail(format!("can't load the Vulkan loader: {}", e)))
}

/// `compositor --vk-list`: what probe() sees, nothing touched.
pub fn list() -> std::io::Result<()> {
    unsafe {
        let entry = load()?;
        let instance = make_instance(&entry, &[khr::surface::NAME.as_ptr(), khr::display::NAME.as_ptr()])?;
        let r = probe(&instance, &khr::display::Instance::new(&entry, &instance), None);
        instance.destroy_instance(None);
        r.map(|_| ())
    }
}

pub struct Vk {
    _entry: ash::Entry,
    instance: ash::Instance,
    surface_fn: khr::surface::Instance,
    swapchain_fn: khr::swapchain::Device,
    surface: vk::SurfaceKHR,
    swapchain: vk::SwapchainKHR,
    views: Vec<vk::ImageView>,
    framebuffers: Vec<vk::Framebuffer>,
    extent: vk::Extent2D,
    scale: u32,
    gpu: Gpu,
    acquired: vk::Semaphore,
    /// One per swapchain image: presentation may still hold the last one.
    rendered: Vec<vk::Semaphore>,
    errors: u32,
    inputs: Inputs,
}

impl Vk {
    pub fn open(o: &Opts) -> std::io::Result<Vk> {
        unsafe { Self::open_inner(o) }
    }

    unsafe fn open_inner(o: &Opts) -> std::io::Result<Vk> {
        let entry = load()?;
        let instance = make_instance(&entry, &[khr::surface::NAME.as_ptr(), khr::display::NAME.as_ptr()])?;
        let disp = khr::display::Instance::new(&entry, &instance);
        let c = match probe(&instance, &disp, o.mode) {
            Ok(c) => c,
            Err(e) => { instance.destroy_instance(None); return Err(e); }
        };
        let surface_fn = khr::surface::Instance::new(&entry, &instance);
        let sci = vk::DisplaySurfaceCreateInfoKHR::default().display_mode(c.mode).plane_index(c.plane).plane_stack_index(c.stack)
            .transform(vk::SurfaceTransformFlagsKHR::IDENTITY).global_alpha(1.0).alpha_mode(c.alpha).image_extent(c.extent);
        let surface = disp.create_display_plane_surface(&sci, None).map_err(|r| err("vkCreateDisplayPlaneSurfaceKHR", r))?;

        let fams = instance.get_physical_device_queue_family_properties(c.pdev);
        let fam = (0..fams.len() as u32).find(|&i| fams[i as usize].queue_flags.contains(vk::QueueFlags::GRAPHICS)
            && surface_fn.get_physical_device_surface_support(c.pdev, i, surface).unwrap_or(false))
            .ok_or_else(|| fail("no graphics queue family can present to the display".into()))?;

        let caps = surface_fn.get_physical_device_surface_capabilities(c.pdev, surface).map_err(|r| err("vkGetPhysicalDeviceSurfaceCapabilitiesKHR", r))?;
        if !caps.supported_usage_flags.contains(vk::ImageUsageFlags::COLOR_ATTACHMENT) {
            return Err(fail(format!("swapchain images can't be render targets (usage {:?})", caps.supported_usage_flags)));
        }
        let formats = surface_fn.get_physical_device_surface_formats(c.pdev, surface).map_err(|r| err("vkGetPhysicalDeviceSurfaceFormatsKHR", r))?;
        let renders = |f: vk::Format| instance.get_physical_device_format_properties(c.pdev, f).optimal_tiling_features
            .contains(vk::FormatFeatureFlags::COLOR_ATTACHMENT | vk::FormatFeatureFlags::COLOR_ATTACHMENT_BLEND);
        // UNORM: the pixels are already what the screen should get (an sRGB format would encode them again).
        let fmt = formats.iter().find(|f| [vk::Format::B8G8R8A8_UNORM, vk::Format::R8G8B8A8_UNORM, vk::Format::A2B10G10R10_UNORM_PACK32].contains(&f.format) && renders(f.format))
            .or_else(|| formats.iter().find(|f| renders(f.format)))
            .copied().ok_or_else(|| fail(format!("no surface format can be rendered to ({:?})", formats)))?;
        if !instance.get_physical_device_format_properties(c.pdev, TEX_FORMAT).optimal_tiling_features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE) {
            return Err(fail("B8G8R8A8_UNORM can't be sampled".into()));
        }
        let extent = if caps.current_extent.width == u32::MAX { c.extent } else { caps.current_extent };
        let scale = o.scale.unwrap_or((extent.height / 1080).max(1)).clamp(1, 8);
        let (w, h) = (extent.width / scale, extent.height / scale);
        let mut gpu = Gpu::new(&instance, c.pdev, fam, &[khr::swapchain::NAME.as_ptr()], w, h, fmt.format, vk::ImageLayout::PRESENT_SRC_KHR)?;

        let swapchain_fn = khr::swapchain::Device::new(&instance, &gpu.device);
        let mut n = caps.min_image_count + 1;
        if caps.max_image_count != 0 { n = n.min(caps.max_image_count); }
        let alpha = if caps.supported_composite_alpha.contains(vk::CompositeAlphaFlagsKHR::OPAQUE) { vk::CompositeAlphaFlagsKHR::OPAQUE }
            else { vk::CompositeAlphaFlagsKHR::INHERIT };
        let swci = vk::SwapchainCreateInfoKHR::default().surface(surface).min_image_count(n).image_format(fmt.format)
            .image_color_space(fmt.color_space).image_extent(extent).image_array_layers(1).image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE).pre_transform(vk::SurfaceTransformFlagsKHR::IDENTITY)
            .composite_alpha(alpha).present_mode(vk::PresentModeKHR::FIFO).clipped(true);
        let swapchain = match swapchain_fn.create_swapchain(&swci, None) {
            Ok(s) => s,
            Err(r) => { gpu.destroy(); return Err(err("vkCreateSwapchainKHR", r)); }
        };
        let images = swapchain_fn.get_swapchain_images(swapchain).map_err(|r| err("vkGetSwapchainImagesKHR", r))?;
        let mut views = Vec::new();
        let mut framebuffers = Vec::new();
        for &img in &images {
            let v = gpu.device.create_image_view(&vk::ImageViewCreateInfo::default().image(img).view_type(vk::ImageViewType::TYPE_2D)
                .format(fmt.format).subresource_range(color_range()), None).map_err(|r| err("vkCreateImageView", r))?;
            views.push(v);
            framebuffers.push(gpu.framebuffer(v, extent).map_err(|r| err("vkCreateFramebuffer", r))?);
        }
        let sem = || gpu.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None).map_err(|r| err("vkCreateSemaphore", r));
        let acquired = sem()?;
        let rendered = images.iter().map(|_| sem()).collect::<Result<Vec<_>, _>>()?;
        say!("swapchain {}x{}, {} images, format {:?}; desktop {}x{} at scale {}, composited on the GPU",
            extent.width, extent.height, images.len(), fmt.format, w, h, scale);
        console::graphics();
        Ok(Vk { _entry: entry, instance, surface_fn, swapchain_fn, surface, swapchain, views, framebuffers, extent, scale, gpu, acquired, rendered,
            errors: 0, inputs: Inputs::open() })
    }

    unsafe fn frame(&mut self, scene: &Scene) -> Result<(), (&'static str, vk::Result)> {
        self.gpu.wait().map_err(|r| ("vkWaitForFences", r))?;
        // Changes go to the staging buffers now, and stay pending there if this frame fails.
        self.gpu.prepare(scene).map_err(|r| ("creating a layer texture", r))?;
        let (idx, _) = self.swapchain_fn.acquire_next_image(self.swapchain, 1_000_000_000, self.acquired, vk::Fence::null())
            .map_err(|r| ("vkAcquireNextImageKHR", r))?;
        let d = self.gpu.device.clone();
        d.reset_fences(&[self.gpu.fence]).map_err(|r| ("vkResetFences", r))?;
        self.gpu.begin().map_err(|r| ("vkBeginCommandBuffer", r))?;
        self.gpu.record(scene, self.framebuffers[idx as usize], self.extent, self.scale);
        d.end_command_buffer(self.gpu.cb).map_err(|r| ("vkEndCommandBuffer", r))?;
        let (wait, stages, cbs, sig) = ([self.acquired], [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT], [self.gpu.cb], [self.rendered[idx as usize]]);
        let si = vk::SubmitInfo::default().wait_semaphores(&wait).wait_dst_stage_mask(&stages).command_buffers(&cbs).signal_semaphores(&sig);
        d.queue_submit(self.gpu.queue, &[si], self.gpu.fence).map_err(|r| ("vkQueueSubmit", r))?;
        self.gpu.submitted();
        let (scs, idxs) = ([self.swapchain], [idx]);
        self.swapchain_fn.queue_present(self.gpu.queue, &vk::PresentInfoKHR::default().wait_semaphores(&sig).swapchains(&scs).image_indices(&idxs))
            .map_err(|r| ("vkQueuePresentKHR", r))?;
        Ok(())
    }
}

impl Drop for Vk {
    fn drop(&mut self) {
        unsafe {
            let d = self.gpu.device.clone();
            let _ = d.device_wait_idle();
            for &s in &self.rendered { d.destroy_semaphore(s, None); }
            d.destroy_semaphore(self.acquired, None);
            for &f in &self.framebuffers { d.destroy_framebuffer(f, None); }
            for &v in &self.views { d.destroy_image_view(v, None); }
            self.swapchain_fn.destroy_swapchain(self.swapchain, None);
            self.gpu.destroy();
            self.surface_fn.destroy_surface(self.surface, None);
            self.instance.destroy_instance(None);
        }
        console::restore();
    }
}

impl Backend for Vk {
    fn size(&self) -> (i32, i32) { (self.gpu.w as i32, self.gpu.h as i32) }

    /// Never called: composites() is true.
    fn present(&mut self, _frame: &[u32], _damage: &[Rect]) {}

    fn composites(&self) -> bool { true }
    fn ui_scale(&self) -> u32 { self.scale }

    fn present_scene(&mut self, scene: &Scene) {
        if let Err((what, r)) = unsafe { self.frame(scene) } {
            // Keep going (the next frame may work); don't flood the log.
            self.errors += 1;
            if self.errors <= 10 { say!("{} failed: {:?}{}", what, r, if self.errors == 10 { " (not logging more)" } else { "" }); }
        }
    }

    fn fds(&self) -> Vec<RawFd> { self.inputs.fds() }
    fn input(&mut self, out: &mut Vec<Input>) { self.inputs.input(out) }
    fn timeout(&self) -> Option<Duration> { self.inputs.timeout() }
}

#[cfg(test)]
mod tests {
    //! The GPU compositor against the CPU one, on whatever Vulkan devices the host has
    //! (every one of them): the same compositor state drawn both ways must match bit
    //! for bit, at scale 1 and 2, after the first frame and after changes. Rendered
    //! into an offscreen image read back to memory. Skipped when there is no Vulkan.
    use super::*;
    use crate::comp::Comp;

    struct Target { img: vk::Image, im: vk::DeviceMemory, view: vk::ImageView, fb: vk::Framebuffer, buf: vk::Buffer, bm: vk::DeviceMemory, extent: vk::Extent2D }

    const TARGET_FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;

    unsafe fn target(gpu: &Gpu, scale: u32) -> Target {
        let d = &gpu.device;
        // Not a multiple of the desktop: exercises the black strip.
        let extent = vk::Extent2D { width: gpu.w * scale + 3, height: gpu.h * scale + 1 };
        let img = d.create_image(&vk::ImageCreateInfo::default().image_type(vk::ImageType::TYPE_2D).format(TARGET_FORMAT)
            .extent(vk::Extent3D { width: extent.width, height: extent.height, depth: 1 }).mip_levels(1).array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1).tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC), None).unwrap();
        let req = d.get_image_memory_requirements(img);
        let im = d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size)
            .memory_type_index(find_memory(&gpu.mem, req.memory_type_bits, vk::MemoryPropertyFlags::empty()).unwrap()), None).unwrap();
        d.bind_image_memory(img, im, 0).unwrap();
        let view = d.create_image_view(&vk::ImageViewCreateInfo::default().image(img).view_type(vk::ImageViewType::TYPE_2D)
            .format(TARGET_FORMAT).subresource_range(color_range()), None).unwrap();
        let fb = gpu.framebuffer(view, extent).unwrap();
        let bytes = extent.width as u64 * extent.height as u64 * 4;
        let buf = d.create_buffer(&vk::BufferCreateInfo::default().size(bytes).usage(vk::BufferUsageFlags::TRANSFER_DST), None).unwrap();
        let req = d.get_buffer_memory_requirements(buf);
        let bm = d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(
            find_memory(&gpu.mem, req.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT).unwrap()), None).unwrap();
        d.bind_buffer_memory(buf, bm, 0).unwrap();
        Target { img, im, view, fb, buf, bm, extent }
    }

    unsafe fn drop_target(gpu: &Gpu, t: Target) {
        let d = &gpu.device;
        d.destroy_framebuffer(t.fb, None);
        d.destroy_image_view(t.view, None);
        d.destroy_image(t.img, None);
        d.free_memory(t.im, None);
        d.destroy_buffer(t.buf, None);
        d.free_memory(t.bm, None);
    }

    /// Draw comp's scene into the target and read it back (R8G8B8A8 as little-endian u32s).
    unsafe fn draw(gpu: &mut Gpu, t: &Target, comp: &mut Comp, scale: u32) -> Vec<u32> {
        let d = gpu.device.clone();
        gpu.wait().unwrap();
        {
            let scene = comp.scene();
            gpu.prepare(&scene).unwrap();
            d.reset_fences(&[gpu.fence]).unwrap();
            gpu.begin().unwrap();
            gpu.record(&scene, t.fb, t.extent, scale);
        }
        comp.scene_done();
        d.cmd_copy_image_to_buffer(gpu.cb, t.img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, t.buf, &[vk::BufferImageCopy {
            buffer_offset: 0, buffer_row_length: 0, buffer_image_height: 0, image_subresource: layers(),
            image_offset: vk::Offset3D::default(), image_extent: vk::Extent3D { width: t.extent.width, height: t.extent.height, depth: 1 } }]);
        d.end_command_buffer(gpu.cb).unwrap();
        d.queue_submit(gpu.queue, &[vk::SubmitInfo::default().command_buffers(&[gpu.cb])], gpu.fence).unwrap();
        gpu.submitted();
        gpu.wait().unwrap();
        let n = (t.extent.width * t.extent.height) as usize;
        let p = d.map_memory(t.bm, 0, n as u64 * 4, vk::MemoryMapFlags::empty()).unwrap() as *const u32;
        let out = std::slice::from_raw_parts(p, n).to_vec();
        d.unmap_memory(t.bm);
        out
    }

    fn check(name: &str, what: &str, out: &[u32], comp: &mut Comp, scale: u32, dw: u32) {
        let (w, h) = (comp.width as u32, comp.height as u32);
        let frame = comp.cpu_frame().to_vec();
        for (i, &px) in out.iter().enumerate() {
            let (x, y) = (i as u32 % dw, i as u32 / dw);
            let want = if x >= w * scale || y >= h * scale { 0xFF00_0000 } else {
                let p = frame[((y / scale) * w + x / scale) as usize];
                0xFF00_0000 | (p & 0xFF) << 16 | (p & 0xFF00) | (p >> 16 & 0xFF)
            };
            // Where translucent shell layers are blended, a GPU may round a channel the
            // other way (llvmpipe does): 1 either way is allowed.
            let close = (0..4).all(|k| ((px >> (8 * k)) & 0xFF).abs_diff((want >> (8 * k)) & 0xFF) <= 1);
            assert!(px == want || close, "{}: scale {}, {}: pixel {},{}: {:08x} != {:08x}", name, scale, what, x, y, px, want);
        }
    }

    fn pattern(seed: u32) -> impl Fn(i32, i32) -> u32 {
        move |x, y| ((x as u32).wrapping_mul(0x9E37_79B9) ^ (y as u32).wrapping_mul(0x85EB_CA6B) ^ seed) >> 8
    }

    #[test]
    fn shell_is_drawn_at_device_resolution() {
        // At scale 2 the shell's textures are twice its size: each of their texels must
        // land on one screen pixel (the top bar is opaque, so exactly).
        unsafe {
            let Ok(entry) = ash::Entry::load() else { eprintln!("no Vulkan loader, skipped"); return };
            let instance = make_instance(&entry, &[]).unwrap();
            for pdev in instance.enumerate_physical_devices().unwrap() {
                let name = CStr::from_ptr(instance.get_physical_device_properties(pdev).device_name.as_ptr()).to_string_lossy().into_owned();
                let fams = instance.get_physical_device_queue_family_properties(pdev);
                let fam = fams.iter().position(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS)).unwrap() as u32;
                let (w, h, scale) = (300u32, 200u32, 2u32);
                let mut gpu = Gpu::new(&instance, pdev, fam, &[], w, h, TARGET_FORMAT, vk::ImageLayout::TRANSFER_SRC_OPTIMAL).unwrap();
                let t = target(&gpu, scale);
                let dw = t.extent.width as usize;
                let mut comp = Comp::new(w as i32, h as i32);
                comp.set_ui_scale(scale as i32);
                let out = draw(&mut gpu, &t, &mut comp, scale);
                let top = &comp.shell.top;
                let (tw, th) = top.tex();
                assert_eq!((tw as u32, th as u32), (w * scale, top.rect.h as u32 * scale));
                let mut differ = 0;
                for y in 0..th as usize {
                    for x in 0..tw as usize {
                        let p = top.px[y * tw as usize + x];
                        let want = 0xFF00_0000 | (p & 0xFF) << 16 | (p & 0xFF00) | (p >> 16 & 0xFF);
                        if out[y * dw + x] != want { differ += 1; }
                    }
                }
                assert_eq!(differ, 0, "{}: top bar pixels not drawn 1:1", name);
                // And it has detail finer than a desktop pixel: text edges.
                let fine = (0..th as usize).any(|y| (0..tw as usize - 1).step_by(2).any(|x| out[y * dw + x] != out[y * dw + x + 1]));
                assert!(fine, "{}: top bar looks pixel-doubled", name);
                drop_target(&gpu, t);
                gpu.destroy();
            }
            instance.destroy_instance(None);
        }
    }

    #[test]
    fn gpu_matches_cpu() {
        unsafe {
            let Ok(entry) = ash::Entry::load() else { eprintln!("no Vulkan loader, skipped"); return };
            let instance = make_instance(&entry, &[]).unwrap();
            for pdev in instance.enumerate_physical_devices().unwrap() {
                let name = CStr::from_ptr(instance.get_physical_device_properties(pdev).device_name.as_ptr()).to_string_lossy().into_owned();
                eprintln!("testing on {}", name);
                let fams = instance.get_physical_device_queue_family_properties(pdev);
                let fam = fams.iter().position(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS)).unwrap() as u32;
                let (w, h) = (300u32, 200u32);
                for scale in [1, 2] {
                    let mut gpu = Gpu::new(&instance, pdev, fam, &[], w, h, TARGET_FORMAT, vk::ImageLayout::TRANSFER_SRC_OPTIMAL).unwrap();
                    let t = target(&gpu, scale);
                    let dw = t.extent.width;
                    let mut comp = Comp::new(w as i32, h as i32);
                    comp.test_window(1, "First window", 20, 40, 120, 80, pattern(1));
                    comp.test_window(2, "Second, with a long title", 90, 70, 150, 90, pattern(2));
                    // Partly off the left and bottom edges.
                    comp.test_window(3, "Off", -30, 150, 100, 80, pattern(3));
                    // The cursor on window 2's close button (hover colour), then near the edge.
                    comp.input(crate::comp::Input::MoveTo { x: 90 + 150 - 12, y: 70 - 12 });
                    let out = draw(&mut gpu, &t, &mut comp, scale);
                    check(&name, "first frame", &out, &mut comp, scale, dw);

                    // Changes: new content in window 1, focus moves to it (title bars
                    // redrawn), the cursor moves, window 3 goes, a new window comes.
                    comp.test_paint(1, Rect::new(10, 10, 30, 20), pattern(7));
                    comp.test_window(4, "Fourth", 200, 120, 60, 50, pattern(4));
                    comp.test_destroy(3);
                    comp.input(crate::comp::Input::MoveTo { x: w as i32 - 5, y: h as i32 - 3 });
                    let out = draw(&mut gpu, &t, &mut comp, scale);
                    check(&name, "after changes", &out, &mut comp, scale, dw);
                    // Background, cursor, top bar, dock and the three windows.
                    assert_eq!(gpu.textures.len(), 4 + 3, "{}: textures left over", name);

                    // Nothing changed: drawing again must give the same frame.
                    let again = draw(&mut gpu, &t, &mut comp, scale);
                    assert!(again == out, "{}: scale {}: unchanged scene drew differently", name, scale);
                    drop_target(&gpu, t);
                    gpu.destroy();
                }
            }
            instance.destroy_instance(None);
        }
    }
}
