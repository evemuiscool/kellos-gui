//! Vulkan straight to a monitor through VK_KHR_display: no window system, no DRM, the
//! GPU driver's own display engine (on rust-os: NVIDIA's closed ICD on the RTX 2080 Ti).
//! Input is evdev (evdev.rs), as with fb.
//!
//! Compositing stays on the CPU (comp.rs). The GPU's part, per frame:
//!
//!   damaged rects of the frame --memcpy--> staging buffer (host-visible, a mirror of
//!   the frame) --vkCmdCopyBufferToImage, damage only--> canvas image (device-local,
//!   always the whole screen) --vkCmdBlitImage, scaled--> swapchain image --> present
//!
//! Because the canvas always holds the whole screen, swapchain images need no damage
//! history of their own: each one gets the full canvas blitted in (a 4K blit is a
//! fraction of a millisecond). The blit also scales: with --scale 2 a 3840x2160 mode
//! shows a 1920x1080 desktop with sharp (nearest) pixels, so the 8x16 font stays
//! readable. One frame in flight; FIFO present, so frames are paced by vblank.
//!
//! The Vulkan loader (libvulkan.so.1) is opened at run time (dlopen), so the compositor
//! starts without it and --backend auto falls back to fb. That also means the
//! compositor must be dynamically linked: a static glibc binary cannot load the driver.
//! Every line logged here also goes to /dev/kmsg, so a bare-metal run ends up in
//! rust-os's USB-stick log.
use super::{console, evdev::Inputs, Backend};
use crate::comp::Input;
use ash::{khr, vk};
use gfx::Rect;
use std::ffi::CStr;
use std::io::Write;
use std::os::fd::RawFd;
use std::time::Duration;

/// Formats: the canvas holds the frame's pixels as they are in memory (0xAARRGGBB
/// little-endian = B, G, R, A bytes); the blit converts to the swapchain's format.
const CANVAS_FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;
/// More damage rectangles than this become one bounding box.
const MAX_REGIONS: usize = 64;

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

/// The device and everything that does not depend on where frames go: the staging
/// buffer, the canvas, one command buffer and its fence. Also used by the tests,
/// with an offscreen image in place of the swapchain.
struct Gpu {
    device: ash::Device,
    queue: vk::Queue,
    pool: vk::CommandPool,
    cb: vk::CommandBuffer,
    fence: vk::Fence,
    staging: vk::Buffer,
    staging_mem: vk::DeviceMemory,
    staging_ptr: *mut u32,
    canvas: vk::Image,
    canvas_mem: vk::DeviceMemory,
    /// Canvas size = desktop size.
    w: u32,
    h: u32,
    /// The canvas has never been written (layout UNDEFINED).
    fresh: bool,
}

impl Gpu {
    unsafe fn new(instance: &ash::Instance, pdev: vk::PhysicalDevice, fam: u32, device_exts: &[*const std::ffi::c_char], w: u32, h: u32) -> std::io::Result<Gpu> {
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
        let fence = device.create_fence(&vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED), None)
            .map_err(|r| err("vkCreateFence", r))?;
        let mem = instance.get_physical_device_memory_properties(pdev);

        let bytes = w as u64 * h as u64 * 4;
        let staging = device.create_buffer(&vk::BufferCreateInfo::default().size(bytes).usage(vk::BufferUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE), None).map_err(|r| err("vkCreateBuffer", r))?;
        let req = device.get_buffer_memory_requirements(staging);
        let ty = find_memory(&mem, req.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT)
            .ok_or_else(|| fail("no host-visible coherent memory for the staging buffer".into()))?;
        let staging_mem = device.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None)
            .map_err(|r| err("vkAllocateMemory (staging)", r))?;
        device.bind_buffer_memory(staging, staging_mem, 0).map_err(|r| err("vkBindBufferMemory", r))?;
        let staging_ptr = device.map_memory(staging_mem, 0, bytes, vk::MemoryMapFlags::empty()).map_err(|r| err("vkMapMemory", r))? as *mut u32;

        let canvas = device.create_image(&vk::ImageCreateInfo::default().image_type(vk::ImageType::TYPE_2D).format(CANVAS_FORMAT)
            .extent(vk::Extent3D { width: w, height: h, depth: 1 }).mip_levels(1).array_layers(1).samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL).usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE).initial_layout(vk::ImageLayout::UNDEFINED), None)
            .map_err(|r| err("vkCreateImage (canvas)", r))?;
        let req = device.get_image_memory_requirements(canvas);
        let ty = find_memory(&mem, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| find_memory(&mem, req.memory_type_bits, vk::MemoryPropertyFlags::empty()))
            .ok_or_else(|| fail("no memory type for the canvas".into()))?;
        let canvas_mem = device.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None)
            .map_err(|r| err("vkAllocateMemory (canvas)", r))?;
        device.bind_image_memory(canvas, canvas_mem, 0).map_err(|r| err("vkBindImageMemory", r))?;
        Ok(Gpu { device, queue, pool, cb, fence, staging, staging_mem, staging_ptr, canvas, canvas_mem, w, h, fresh: true })
    }

    /// Wait for the last submission (it may still be reading the staging buffer).
    unsafe fn wait(&self) -> Result<(), vk::Result> {
        self.device.wait_for_fences(&[self.fence], true, 2_000_000_000)
    }

    /// Copy the damaged parts of `frame` into the staging buffer, alpha forced opaque
    /// (the frame's top byte is 0; some planes blend by per-pixel alpha).
    unsafe fn upload(&self, frame: &[u32], damage: &[Rect]) {
        let w = self.w as usize;
        for r in damage {
            for y in r.y as usize..r.bottom() as usize {
                let (a, b) = (y * w + r.x as usize, y * w + r.right() as usize);
                let dst = std::slice::from_raw_parts_mut(self.staging_ptr.add(a), b - a);
                for (d, &s) in dst.iter_mut().zip(&frame[a..b]) { *d = s | 0xFF00_0000; }
            }
        }
    }

    /// Record (into self.cb, already begun): damage from the staging buffer into the
    /// canvas, then the canvas blitted, `scale` times, into `dst` (whose old contents
    /// are discarded), left in `final_layout`.
    unsafe fn record(&mut self, damage: &[Rect], dst: vk::Image, dst_extent: vk::Extent2D, scale: u32, final_layout: vk::ImageLayout) {
        let (d, cb) = (&self.device, self.cb);
        let regions: Vec<vk::BufferImageCopy> = damage.iter().map(|r| vk::BufferImageCopy {
            buffer_offset: (r.y as u64 * self.w as u64 + r.x as u64) * 4,
            buffer_row_length: self.w,
            buffer_image_height: 0,
            image_subresource: layers(),
            image_offset: vk::Offset3D { x: r.x, y: r.y, z: 0 },
            image_extent: vk::Extent3D { width: r.w as u32, height: r.h as u32, depth: 1 },
        }).collect();
        let (from, src_access) = if self.fresh { (vk::ImageLayout::UNDEFINED, vk::AccessFlags::empty()) }
            else { (vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::AccessFlags::TRANSFER_READ) };
        self.fresh = false;
        let to_dst = [
            barrier(self.canvas, from, vk::ImageLayout::TRANSFER_DST_OPTIMAL, src_access, vk::AccessFlags::TRANSFER_WRITE),
            barrier(dst, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE),
        ];
        d.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &to_dst);
        if !regions.is_empty() {
            d.cmd_copy_buffer_to_image(cb, self.staging, self.canvas, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &regions);
        }
        let to_src = [barrier(self.canvas, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::TRANSFER_READ)];
        d.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &to_src);
        // A mode that is not a multiple of the scale leaves a strip on the right or
        // bottom: black.
        let (bw, bh) = (self.w * scale, self.h * scale);
        if bw < dst_extent.width || bh < dst_extent.height {
            let black = vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] };
            d.cmd_clear_color_image(cb, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &black, &[color_range()]);
            let clear_to_blit = [barrier(dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::TRANSFER_WRITE)];
            d.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &clear_to_blit);
        }
        let blit = vk::ImageBlit {
            src_subresource: layers(),
            src_offsets: [vk::Offset3D::default(), vk::Offset3D { x: self.w as i32, y: self.h as i32, z: 1 }],
            dst_subresource: layers(),
            dst_offsets: [vk::Offset3D::default(), vk::Offset3D { x: bw as i32, y: bh as i32, z: 1 }],
        };
        d.cmd_blit_image(cb, self.canvas, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[blit], vk::Filter::NEAREST);
        let done = [barrier(dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, final_layout, vk::AccessFlags::TRANSFER_WRITE,
            if final_layout == vk::ImageLayout::PRESENT_SRC_KHR { vk::AccessFlags::empty() } else { vk::AccessFlags::TRANSFER_READ })];
        let dst_stage = if final_layout == vk::ImageLayout::PRESENT_SRC_KHR { vk::PipelineStageFlags::BOTTOM_OF_PIPE } else { vk::PipelineStageFlags::TRANSFER };
        d.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, dst_stage, vk::DependencyFlags::empty(), &[], &[], &done);
    }

    unsafe fn begin(&self) -> Result<(), vk::Result> {
        self.device.reset_command_buffer(self.cb, vk::CommandBufferResetFlags::empty())?;
        self.device.begin_command_buffer(self.cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))
    }

    unsafe fn destroy(&mut self) {
        let d = &self.device;
        let _ = d.device_wait_idle();
        d.destroy_image(self.canvas, None);
        d.free_memory(self.canvas_mem, None);
        d.unmap_memory(self.staging_mem);
        d.destroy_buffer(self.staging, None);
        d.free_memory(self.staging_mem, None);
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
    let app = vk::ApplicationInfo::default().application_name(c"rust-os-gui compositor").api_version(vk::API_VERSION_1_1);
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
    images: Vec<vk::Image>,
    extent: vk::Extent2D,
    scale: u32,
    gpu: Gpu,
    acquired: vk::Semaphore,
    /// One per swapchain image: presentation may still hold the last one.
    rendered: Vec<vk::Semaphore>,
    /// Damage uploaded to the staging buffer but not yet copied into the canvas (a
    /// frame that failed to acquire or submit).
    pending: Vec<Rect>,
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
        if !caps.supported_usage_flags.contains(vk::ImageUsageFlags::TRANSFER_DST) {
            return Err(fail(format!("swapchain images can't be transfer destinations (usage {:?})", caps.supported_usage_flags)));
        }
        let formats = surface_fn.get_physical_device_surface_formats(c.pdev, surface).map_err(|r| err("vkGetPhysicalDeviceSurfaceFormatsKHR", r))?;
        let blit_dst = |f: vk::Format| instance.get_physical_device_format_properties(c.pdev, f).optimal_tiling_features.contains(vk::FormatFeatureFlags::BLIT_DST);
        let fmt = formats.iter().find(|f| [vk::Format::B8G8R8A8_UNORM, vk::Format::R8G8B8A8_UNORM, vk::Format::B8G8R8A8_SRGB].contains(&f.format) && blit_dst(f.format))
            .or_else(|| formats.iter().find(|f| blit_dst(f.format)))
            .copied().ok_or_else(|| fail(format!("no surface format can be blitted to ({:?})", formats)))?;
        if !instance.get_physical_device_format_properties(c.pdev, CANVAS_FORMAT).optimal_tiling_features.contains(vk::FormatFeatureFlags::BLIT_SRC) {
            return Err(fail("B8G8R8A8_UNORM can't be a blit source".into()));
        }
        let extent = if caps.current_extent.width == u32::MAX { c.extent } else { caps.current_extent };
        let scale = o.scale.unwrap_or((extent.height / 1080).max(1)).clamp(1, 8);
        let (w, h) = (extent.width / scale, extent.height / scale);
        let mut gpu = Gpu::new(&instance, c.pdev, fam, &[khr::swapchain::NAME.as_ptr()], w, h)?;

        let swapchain_fn = khr::swapchain::Device::new(&instance, &gpu.device);
        let mut n = caps.min_image_count + 1;
        if caps.max_image_count != 0 { n = n.min(caps.max_image_count); }
        let alpha = if caps.supported_composite_alpha.contains(vk::CompositeAlphaFlagsKHR::OPAQUE) { vk::CompositeAlphaFlagsKHR::OPAQUE }
            else { vk::CompositeAlphaFlagsKHR::INHERIT };
        let swci = vk::SwapchainCreateInfoKHR::default().surface(surface).min_image_count(n).image_format(fmt.format)
            .image_color_space(fmt.color_space).image_extent(extent).image_array_layers(1).image_usage(vk::ImageUsageFlags::TRANSFER_DST)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE).pre_transform(vk::SurfaceTransformFlagsKHR::IDENTITY)
            .composite_alpha(alpha).present_mode(vk::PresentModeKHR::FIFO).clipped(true);
        let swapchain = match swapchain_fn.create_swapchain(&swci, None) {
            Ok(s) => s,
            Err(r) => { gpu.destroy(); return Err(err("vkCreateSwapchainKHR", r)); }
        };
        let images = swapchain_fn.get_swapchain_images(swapchain).map_err(|r| err("vkGetSwapchainImagesKHR", r))?;
        let sem = || gpu.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None).map_err(|r| err("vkCreateSemaphore", r));
        let acquired = sem()?;
        let rendered = images.iter().map(|_| sem()).collect::<Result<Vec<_>, _>>()?;
        say!("swapchain {}x{}, {} images, format {:?}; desktop {}x{} at scale {}", extent.width, extent.height, images.len(), fmt.format, w, h, scale);
        console::graphics();
        Ok(Vk { _entry: entry, instance, surface_fn, swapchain_fn, surface, swapchain, images, extent, scale, gpu, acquired, rendered,
            pending: Vec::new(), errors: 0, inputs: Inputs::open() })
    }

    unsafe fn frame(&mut self, frame: &[u32], damage: &[Rect]) -> Result<(), (&'static str, vk::Result)> {
        self.gpu.wait().map_err(|r| ("vkWaitForFences", r))?;
        self.pending.extend_from_slice(damage);
        if self.gpu.fresh { self.pending = vec![Rect::new(0, 0, self.gpu.w as i32, self.gpu.h as i32)]; }
        if self.pending.len() > MAX_REGIONS {
            self.pending = vec![self.pending.iter().fold(Rect::default(), |a, r| a.union(r))];
        }
        // Rects left over from a failed frame are uploaded again: harmless, the frame is current.
        self.gpu.upload(frame, &self.pending);
        let (idx, _) = self.swapchain_fn.acquire_next_image(self.swapchain, 1_000_000_000, self.acquired, vk::Fence::null())
            .map_err(|r| ("vkAcquireNextImageKHR", r))?;
        let d = self.gpu.device.clone();
        d.reset_fences(&[self.gpu.fence]).map_err(|r| ("vkResetFences", r))?;
        self.gpu.begin().map_err(|r| ("vkBeginCommandBuffer", r))?;
        let pending = std::mem::take(&mut self.pending);
        self.gpu.record(&pending, self.images[idx as usize], self.extent, self.scale, vk::ImageLayout::PRESENT_SRC_KHR);
        d.end_command_buffer(self.gpu.cb).map_err(|r| ("vkEndCommandBuffer", r))?;
        let (wait, stages, cbs, sig) = ([self.acquired], [vk::PipelineStageFlags::TRANSFER], [self.gpu.cb], [self.rendered[idx as usize]]);
        let si = vk::SubmitInfo::default().wait_semaphores(&wait).wait_dst_stage_mask(&stages).command_buffers(&cbs).signal_semaphores(&sig);
        if let Err(r) = d.queue_submit(self.gpu.queue, &[si], self.gpu.fence) {
            self.pending = pending;
            return Err(("vkQueueSubmit", r));
        }
        let (scs, idxs) = ([self.swapchain], [idx]);
        self.swapchain_fn.queue_present(self.gpu.queue, &vk::PresentInfoKHR::default().wait_semaphores(&sig).swapchains(&scs).image_indices(&idxs))
            .map_err(|r| ("vkQueuePresentKHR", r))?;
        Ok(())
    }
}

impl Drop for Vk {
    fn drop(&mut self) {
        unsafe {
            let _ = self.gpu.device.device_wait_idle();
            for &s in &self.rendered { self.gpu.device.destroy_semaphore(s, None); }
            self.gpu.device.destroy_semaphore(self.acquired, None);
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

    fn present(&mut self, frame: &[u32], damage: &[Rect]) {
        if let Err((what, r)) = unsafe { self.frame(frame, damage) } {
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
    //! The GPU half (staging buffer, canvas, damage copies, scaled blit) on whatever
    //! Vulkan device the host has (every one of them), into an
    //! offscreen image read back to memory. Skipped when there is no Vulkan at all.
    use super::*;

    unsafe fn readback(gpu: &mut Gpu, instance: &ash::Instance, pdev: vk::PhysicalDevice, frame: &[u32], damage: &[Rect], scale: u32) -> Vec<u32> {
        let d = gpu.device.clone();
        let (dw, dh) = (gpu.w * scale + 3, gpu.h * scale + 1); // not a multiple: exercises the black strip
        let mem = instance.get_physical_device_memory_properties(pdev);
        let img = d.create_image(&vk::ImageCreateInfo::default().image_type(vk::ImageType::TYPE_2D).format(vk::Format::R8G8B8A8_UNORM)
            .extent(vk::Extent3D { width: dw, height: dh, depth: 1 }).mip_levels(1).array_layers(1).samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL).usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC), None).unwrap();
        let req = d.get_image_memory_requirements(img);
        let im = d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size)
            .memory_type_index(find_memory(&mem, req.memory_type_bits, vk::MemoryPropertyFlags::empty()).unwrap()), None).unwrap();
        d.bind_image_memory(img, im, 0).unwrap();
        let bytes = dw as u64 * dh as u64 * 4;
        let buf = d.create_buffer(&vk::BufferCreateInfo::default().size(bytes).usage(vk::BufferUsageFlags::TRANSFER_DST), None).unwrap();
        let req = d.get_buffer_memory_requirements(buf);
        let bm = d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(
            find_memory(&mem, req.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT).unwrap()), None).unwrap();
        d.bind_buffer_memory(buf, bm, 0).unwrap();

        gpu.wait().unwrap();
        gpu.upload(frame, damage);
        d.reset_fences(&[gpu.fence]).unwrap();
        gpu.begin().unwrap();
        gpu.record(damage, img, vk::Extent2D { width: dw, height: dh }, scale, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
        d.cmd_copy_image_to_buffer(gpu.cb, img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, buf, &[vk::BufferImageCopy {
            buffer_offset: 0, buffer_row_length: 0, buffer_image_height: 0, image_subresource: layers(),
            image_offset: vk::Offset3D::default(), image_extent: vk::Extent3D { width: dw, height: dh, depth: 1 } }]);
        d.end_command_buffer(gpu.cb).unwrap();
        d.queue_submit(gpu.queue, &[vk::SubmitInfo::default().command_buffers(&[gpu.cb])], gpu.fence).unwrap();
        gpu.wait().unwrap();
        let p = d.map_memory(bm, 0, bytes, vk::MemoryMapFlags::empty()).unwrap() as *const u32;
        let out = std::slice::from_raw_parts(p, (dw * dh) as usize).to_vec();
        d.unmap_memory(bm);
        d.destroy_buffer(buf, None);
        d.free_memory(bm, None);
        d.destroy_image(img, None);
        d.free_memory(im, None);
        out
    }

    /// Expected R8G8B8A8 pixel (as a little-endian u32) at destination (x, y).
    fn expect(frame: &[u32], w: u32, h: u32, scale: u32, x: u32, y: u32) -> u32 {
        if x >= w * scale || y >= h * scale { return 0xFF00_0000; }
        let p = frame[((y / scale) * w + x / scale) as usize];
        0xFF00_0000 | (p & 0xFF) << 16 | (p & 0xFF00) | (p >> 16 & 0xFF)
    }

    #[test]
    fn upload_and_scaled_blit() {
        unsafe {
            let Ok(entry) = ash::Entry::load() else { eprintln!("no Vulkan loader, skipped"); return };
            let instance = make_instance(&entry, &[]).unwrap();
            for pdev in instance.enumerate_physical_devices().unwrap() {
                let name = CStr::from_ptr(instance.get_physical_device_properties(pdev).device_name.as_ptr()).to_string_lossy().into_owned();
                eprintln!("testing on {}", name);
                let fams = instance.get_physical_device_queue_family_properties(pdev);
                let fam = fams.iter().position(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS)).unwrap() as u32;
                let (w, h) = (37u32, 23u32);
                let mut gpu = Gpu::new(&instance, pdev, fam, &[], w, h).unwrap();
                let mut frame: Vec<u32> = (0..w * h).map(|i| i.wrapping_mul(0x9E37_79B9) >> 8).collect();
                for scale in [2, 1] {
                    // First frame: whole screen.
                    gpu.fresh = true;
                    let full = [Rect::new(0, 0, w as i32, h as i32)];
                    let out = readback(&mut gpu, &instance, pdev, &frame, &full, scale);
                    let dw = w * scale + 3;
                    for (i, &px) in out.iter().enumerate() {
                        let (x, y) = (i as u32 % dw, i as u32 / dw);
                        assert_eq!(px, expect(&frame, w, h, scale, x, y), "{} scale {} full frame at {},{}", name, scale, x, y);
                    }
                    // Then only two damaged rects change; the rest must come from the canvas as it was.
                    let rects = [Rect::new(3, 2, 5, 4), Rect::new(30, 20, 7, 3)];
                    for r in &rects {
                        for y in r.y..r.bottom() { for x in r.x..r.right() { frame[(y as u32 * w + x as u32) as usize] = 0x123456 + x as u32 * 7 + y as u32; } }
                    }
                    let out = readback(&mut gpu, &instance, pdev, &frame, &rects, scale);
                    for (i, &px) in out.iter().enumerate() {
                        let (x, y) = (i as u32 % dw, i as u32 / dw);
                        assert_eq!(px, expect(&frame, w, h, scale, x, y), "{} scale {} damaged frame at {},{}", name, scale, x, y);
                    }
                }
                gpu.destroy();
            }
            instance.destroy_instance(None);
        }
    }
}
