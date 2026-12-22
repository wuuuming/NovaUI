//! Vulkan backend. Same WGSL source (SPIR-V compiled when novaui is built), same instance
//! encoding and batches as D3D11, same resource semantics: render targets in 256-px buckets
//! reused while they fit, immutable images shared by alias, a dual-Kawase chain for the
//! material, damage-only presentation.
//!
//! Synchronisation model: every image tracks its optimal layout (`COLOR_ATTACHMENT_OPTIMAL`,
//! `SHADER_READ_ONLY_OPTIMAL`, `TRANSFER_SRC_OPTIMAL`, `TRANSFER_DST_OPTIMAL`) so hardware color
//! compression (DCC/AFBC) stays active. Narrow per-image pipeline barriers are batched per pass
//! outside render passes right before each pass or transfer; binding 0 is a dynamic uniform buffer
//! and binding 4 is an immutable linear-clamp sampler, so descriptor sets depend only on
//! `(tex_a, tex_b)` per frame slot and are reused across frames (entries are evicted into the
//! frame's deferred free list when their backing image view is retired). Up to `FRAMES_IN_FLIGHT`
//! (2) frames may be in flight simultaneously, each with its own command buffer, fence, uniform
//! ring, instance ring, staging ring, descriptor cache, and deferred free queues. Device memory
//! is sub-allocated from 16 MiB slabs partitioned by `(memory_type_index, mapped, linear)` so
//! image/buffer churn stays well below driver allocation limits; large resources fall back to
//! dedicated allocations.
//!
//! The contract of every `unsafe fn` here, and what each `unsafe` block below relies on unless
//! its comment says more: `Vulkan` is used through `&mut self` (or `&self`), so from one thread at
//! a time and never concurrently; `dev` and `inst` live until `Drop`, which destroys everything
//! else first and waits for the device to go idle; every handle passed was created by this
//! device and not yet destroyed (retired resources go to the current frame's `dead` queues and are
//! destroyed only once the fence says the GPU is done with them); commands are recorded only
//! between `begin` and `submit`; and every create-info is a live local for the call.

use crate::geom::*;
use crate::render::batch::{self as gpu, Batch, DepthMode, Inst, Tex as TexRef, INST_SIZE};
use crate::render::primitive::*;
use ash::vk::{self, Handle};
use std::sync::{Arc, Mutex};

type HashMap<K, V> = std::collections::HashMap<K, V, foldhash::fast::RandomState>;

const FMT: vk::Format = vk::Format::R8G8B8A8_UNORM;
const DEPTH_FMT: vk::Format = vk::Format::D16_UNORM;
const FRAMES_IN_FLIGHT: usize = 2;
const UBO_SLOT: usize = 256;
const UBO_SLOTS: usize = 4096;
const MAX_SETS: u32 = 8192;
const STAGING: usize = 8 << 20;
const SLAB_SIZE: u64 = 16 << 20;
const SLAB_THRESHOLD: u64 = SLAB_SIZE / 2;
/// Ring entries one material uses: 2 per Kawase level (at most 6) plus its own draw.
const BACKDROP_ROOM: usize = 13;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct SlabKey {
    mem_type: u32,
    mapped: bool,
    linear: bool,
}

#[derive(Clone, Copy)]
struct MemBlock {
    mem: vk::DeviceMemory,
    offset: u64,
    size: u64,
    ptr: *mut u8,
    slab: Option<(SlabKey, usize)>,
}

impl MemBlock {
    const fn null() -> Self {
        Self { mem: vk::DeviceMemory::null(), offset: 0, size: 0, ptr: std::ptr::null_mut(), slab: None }
    }
}

// SAFETY: `ptr` points into a mapped `VkDeviceMemory` range owned exclusively by this `MemBlock`
// (or is null). Whichever thread holds the block is the only one that accesses its range.
unsafe impl Send for MemBlock {}

/// Sorted, coalescing free-range list over `[0, cap)`.
struct FreeList {
    free: Vec<(u64, u64)>,
}

impl FreeList {
    fn new(cap: u64) -> Self {
        Self { free: if cap > 0 { vec![(0, cap)] } else { Vec::new() } }
    }

    fn alloc(&mut self, size: u64, align: u64) -> Option<u64> {
        let align = align.max(1);
        for idx in 0..self.free.len() {
            let (off, len) = self.free[idx];
            let rem = off % align;
            let pad = if rem == 0 { 0 } else { align - rem };
            let aligned = off.checked_add(pad)?;
            let end = aligned.checked_add(size)?;
            let range_end = off.checked_add(len)?;
            if end <= range_end {
                let tail_len = range_end - end;
                if pad == 0 && tail_len == 0 {
                    self.free.remove(idx);
                } else if pad == 0 {
                    self.free[idx] = (end, tail_len);
                } else if tail_len == 0 {
                    self.free[idx] = (off, pad);
                } else {
                    self.free[idx] = (off, pad);
                    self.free.insert(idx + 1, (end, tail_len));
                }
                return Some(aligned);
            }
        }
        None
    }

    fn dealloc(&mut self, offset: u64, size: u64) {
        if size == 0 {
            return;
        }
        let pos = self.free.partition_point(|&(off, _)| off < offset);
        self.free.insert(pos, (offset, size));
        // Coalesce with next range if adjacent.
        if pos + 1 < self.free.len() {
            let (off, len) = self.free[pos];
            let (next_off, next_len) = self.free[pos + 1];
            if off.saturating_add(len) == next_off {
                self.free[pos].1 = len.saturating_add(next_len);
                self.free.remove(pos + 1);
            }
        }
        // Coalesce with previous range if adjacent.
        if pos > 0 {
            let (prev_off, prev_len) = self.free[pos - 1];
            let (off, len) = self.free[pos];
            if prev_off.saturating_add(prev_len) == off {
                self.free[pos - 1].1 = prev_len.saturating_add(len);
                self.free.remove(pos);
            }
        }
    }
}

struct Slab {
    mem: vk::DeviceMemory,
    ptr: *mut u8,
    free: FreeList,
    used_blocks: usize,
}

// SAFETY: `Slab` is only accessed while holding `Allocator`'s mutex; `dev` outlives it and
// sub-allocated `MemBlock`s own disjoint byte ranges of the persistently mapped `VkDeviceMemory`.
unsafe impl Send for Slab {}

/// Block-based `VkDeviceMemory` sub-allocator keyed by `(memory_type_index, mapped, linear)`.
/// Keeping linear buffers and optimal images in separate slab families honors Vulkan's
/// `bufferImageGranularity` rule unconditionally.
#[derive(Default)]
struct Allocator {
    slabs: HashMap<SlabKey, Vec<Option<Slab>>>,
}

impl Allocator {
    unsafe fn alloc(
        &mut self,
        dev: &ash::Device,
        req: vk::MemoryRequirements,
        mem_type: u32,
        mapped: bool,
        linear: bool,
    ) -> Result<MemBlock, String> {
        let size = req.size.max(1);
        let align = req.alignment.max(1);
        if size <= SLAB_THRESHOLD && align <= SLAB_SIZE {
            let key = SlabKey { mem_type, mapped, linear };
            let list = self.slabs.entry(key).or_default();
            for (idx, slot) in list.iter_mut().enumerate() {
                let Some(slab) = slot.as_mut() else { continue };
                if let Some(offset) = slab.free.alloc(size, align) {
                    slab.used_blocks += 1;
                    let ptr = if slab.ptr.is_null() { std::ptr::null_mut() } else { slab.ptr.add(offset as usize) };
                    return Ok(MemBlock { mem: slab.mem, offset, size, ptr, slab: Some((key, idx)) });
                }
            }
            // No existing slab fit: try allocating a new 16 MiB slab.
            if let Ok(mem) = dev.allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(SLAB_SIZE).memory_type_index(mem_type),
                None,
            ) {
                let ptr = if mapped {
                    match dev.map_memory(mem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()) {
                        Ok(p) => p as *mut u8,
                        Err(e) => {
                            dev.free_memory(mem, None);
                            return Err(format!("{e}"));
                        }
                    }
                } else {
                    std::ptr::null_mut()
                };
                let mut slab = Slab { mem, ptr, free: FreeList::new(SLAB_SIZE), used_blocks: 0 };
                if let Some(offset) = slab.free.alloc(size, align) {
                    slab.used_blocks = 1;
                    let bptr = if ptr.is_null() { std::ptr::null_mut() } else { ptr.add(offset as usize) };
                    let idx = if let Some(empty_idx) = list.iter().position(Option::is_none) {
                        list[empty_idx] = Some(slab);
                        empty_idx
                    } else {
                        let i = list.len();
                        list.push(Some(slab));
                        i
                    };
                    return Ok(MemBlock { mem, offset, size, ptr: bptr, slab: Some((key, idx)) });
                }
                dev.free_memory(mem, None);
            }
        }
        // Dedicated fallback for large resources or when slab allocation failed.
        let mem = dev
            .allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(size).memory_type_index(mem_type), None)
            .map_err(|e| format!("{e}"))?;
        let ptr = if mapped {
            match dev.map_memory(mem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()) {
                Ok(p) => p as *mut u8,
                Err(e) => {
                    dev.free_memory(mem, None);
                    return Err(format!("{e}"));
                }
            }
        } else {
            std::ptr::null_mut()
        };
        Ok(MemBlock { mem, offset: 0, size, ptr, slab: None })
    }

    unsafe fn free(&mut self, dev: &ash::Device, block: &MemBlock) {
        if block.mem == vk::DeviceMemory::null() {
            return;
        }
        if let Some((key, idx)) = block.slab {
            if let Some(Some(slab)) = self.slabs.get_mut(&key).and_then(|v| v.get_mut(idx)) {
                slab.free.dealloc(block.offset, block.size);
                slab.used_blocks = slab.used_blocks.saturating_sub(1);
            }
        } else {
            dev.free_memory(block.mem, None);
        }
    }

    /// Frees completely empty slabs while keeping at most one per family to avoid thrashing.
    unsafe fn release_empty(&mut self, dev: &ash::Device) {
        for list in self.slabs.values_mut() {
            let mut kept_empty = false;
            for slot in list.iter_mut() {
                if slot.as_ref().is_some_and(|s| s.used_blocks == 0) {
                    if kept_empty {
                        if let Some(slab) = slot.take() {
                            dev.free_memory(slab.mem, None);
                        }
                    } else {
                        kept_empty = true;
                    }
                }
            }
        }
    }

    unsafe fn destroy_all(&mut self, dev: &ash::Device) {
        for list in self.slabs.values_mut() {
            for slot in list.iter_mut() {
                if let Some(slab) = slot.take() {
                    dev.free_memory(slab.mem, None);
                }
            }
        }
        self.slabs.clear();
    }
}

struct Img {
    img: vk::Image,
    mem: MemBlock,
    view: vk::ImageView,
    fb: vk::Framebuffer,
    /// Cached framebuffer for `rp_depth`, paired with the `DepthImg::view` it references.
    fb_depth: (vk::ImageView, vk::Framebuffer),
    w: i32,
    h: i32,
    layout: vk::ImageLayout,
}

struct DepthImg {
    img: vk::Image,
    mem: MemBlock,
    view: vk::ImageView,
    w: i32,
    h: i32,
}

struct Buf {
    buf: vk::Buffer,
    mem: MemBlock,
    ptr: *mut u8,
    cap: usize,
}

struct Frame {
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    in_flight: bool,
    recording: bool,
    ubo: Buf,
    ubo_slot: usize,
    insts_buf: Buf,
    inst_used: usize,
    staging: Buf,
    staging_used: usize,
    set_cache: HashMap<(u64, u64), vk::DescriptorSet>,
    dead_sets: Vec<vk::DescriptorSet>,
    dead_bufs: Vec<Buf>,
    dead: Vec<Img>,
    dead_fbs: Vec<vk::Framebuffer>,
    dead_depths: Vec<DepthImg>,
}

/// Textures of large images, made on a thread of their own as D3D11's are: there the image, its
/// memory and a staging buffer holding its pixels are made (the copy of megabytes and the
/// allocations), and the UI thread only records the transfer when it takes one in
/// (`images_made`). Creating, allocating and mapping need external synchronisation of nothing
/// but the objects they make, which are the thread's alone until it sends them.
struct Maker {
    /// `None` once the backend is going (`Drop`): the thread ends.
    jobs: Option<std::sync::mpsc::Sender<(crate::image::ImageHandle, u64, Wake)>>,
    done: std::sync::mpsc::Receiver<(u32, u64, Option<Made>)>,
    /// Next ticket generation.
    next_gen: u64,
    /// Asked for and not taken in yet, paired with its ticket generation so a stale result
    /// cannot replace a newer request for the same image id.
    making: HashMap<u32, u64>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// An image the maker made, and the buffer its pixels wait in.
struct Made {
    img: Img,
    staging: Buf,
}
// SAFETY: plain Vulkan handles and a mapping of the staging buffer's own memory, owned by the one
// `Made`: whichever thread holds it is the only one that uses them.
unsafe impl Send for Made {}

impl Maker {
    fn start(
        dev: &ash::Device,
        mem: vk::PhysicalDeviceMemoryProperties,
        alloc: Arc<Mutex<Allocator>>,
    ) -> Option<Maker> {
        let (jobs, rx) = std::sync::mpsc::channel::<(crate::image::ImageHandle, u64, Wake)>();
        let (tx, done) = std::sync::mpsc::channel();
        let dev = dev.clone();
        let thread = std::thread::Builder::new()
            .name("novaui-images".into())
            .spawn(move || {
                // Ends when the backend drops the sender; `Drop` joins it before the device goes.
                for (img, gen, wake) in rx {
                    let (w, h, px) = (img.width(), img.height(), img.pixels());
                    // SAFETY: the device outlives this thread (`Drop` joins it first); everything
                    // made here is this thread's until sent; the copy writes at most the
                    // buffer's `n` bytes, read from `px`, which holds at least as many.
                    let made = unsafe {
                        let n = (w.max(1) * h.max(1) * 4) as usize;
                        new_image(&dev, &mem, &alloc, w, h, FMT, false).ok().and_then(|img| {
                            match new_buffer(&dev, &mem, &alloc, n, vk::BufferUsageFlags::TRANSFER_SRC) {
                                Ok(staging) => {
                                    std::ptr::copy_nonoverlapping(px.as_ptr(), staging.ptr, n.min(px.len()));
                                    Some(Made { img, staging })
                                }
                                Err(_) => {
                                    destroy_image(&dev, &alloc, &img);
                                    None
                                }
                            }
                        })
                    };
                    if tx.send((img.id(), gen, made)).is_err() {
                        return;
                    }
                    wake();
                }
            })
            .ok()?;
        Some(Maker { jobs: Some(jobs), done, next_gen: 1, making: HashMap::default(), thread: Some(thread) })
    }
}

fn mem_type(props: &vk::PhysicalDeviceMemoryProperties, bits: u32, flags: vk::MemoryPropertyFlags) -> Option<u32> {
    (0..props.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && props.memory_types[i as usize].property_flags.contains(flags))
}

/// A host-visible, mapped buffer sub-allocated from `alloc`.
unsafe fn new_buffer(
    dev: &ash::Device,
    props: &vk::PhysicalDeviceMemoryProperties,
    alloc: &Mutex<Allocator>,
    size: usize,
    usage: vk::BufferUsageFlags,
) -> Result<Buf, String> {
    let buf = dev
        .create_buffer(&vk::BufferCreateInfo::default().size(size as u64).usage(usage), None)
        .map_err(|e| format!("{e}"))?;
    let req = dev.get_buffer_memory_requirements(buf);
    let Some(mt) = mem_type(
        props,
        req.memory_type_bits,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
    ) else {
        dev.destroy_buffer(buf, None);
        return Err("no host-visible memory".into());
    };
    let mem = match alloc.lock().unwrap_or_else(|e| e.into_inner()).alloc(dev, req, mt, true, true) {
        Ok(m) => m,
        Err(e) => {
            dev.destroy_buffer(buf, None);
            return Err(e);
        }
    };
    let b = Buf { buf, mem, ptr: mem.ptr, cap: size };
    if let Err(e) = dev.bind_buffer_memory(buf, b.mem.mem, b.mem.offset) {
        free_buffer(dev, alloc, &b);
        return Err(format!("{e}"));
    }
    Ok(b)
}

unsafe fn free_buffer(dev: &ash::Device, alloc: &Mutex<Allocator>, b: &Buf) {
    if b.buf != vk::Buffer::null() {
        dev.destroy_buffer(b.buf, None);
        alloc.lock().unwrap_or_else(|e| e.into_inner()).free(dev, &b.mem);
    }
}

/// A device-local image with its view, in UNDEFINED layout (no framebuffer, no commands): what
/// any thread can make.
unsafe fn new_image(
    dev: &ash::Device,
    props: &vk::PhysicalDeviceMemoryProperties,
    alloc: &Mutex<Allocator>,
    w: i32,
    h: i32,
    fmt: vk::Format,
    rt: bool,
) -> Result<Img, String> {
    let mut usage =
        vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC;
    if rt {
        usage |= vk::ImageUsageFlags::COLOR_ATTACHMENT;
    }
    let (w, h) = (w.max(1), h.max(1));
    let ci = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(fmt)
        .extent(vk::Extent3D { width: w as u32, height: h as u32, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(usage)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    let img = dev.create_image(&ci, None).map_err(|e| format!("image {w}x{h}: {e}"))?;
    let req = dev.get_image_memory_requirements(img);
    let Some(mt) = mem_type(props, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL) else {
        dev.destroy_image(img, None);
        return Err("no device memory".into());
    };
    let mem = match alloc.lock().unwrap_or_else(|e| e.into_inner()).alloc(dev, req, mt, false, false) {
        Ok(m) => m,
        Err(e) => {
            dev.destroy_image(img, None);
            return Err(format!("image memory: {e}"));
        }
    };
    let fail = |e: vk::Result| {
        dev.destroy_image(img, None);
        alloc.lock().unwrap_or_else(|e| e.into_inner()).free(dev, &mem);
        format!("{e}")
    };
    dev.bind_image_memory(img, mem.mem, mem.offset).map_err(fail)?;
    let view = dev
        .create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(img)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(fmt)
                .subresource_range(RANGE),
            None,
        )
        .map_err(fail)?;
    Ok(Img {
        img,
        mem,
        view,
        fb: vk::Framebuffer::null(),
        fb_depth: (vk::ImageView::null(), vk::Framebuffer::null()),
        w,
        h,
        layout: vk::ImageLayout::UNDEFINED,
    })
}

/// A device-local `D16_UNORM` depth image with its view (cleared to 1.0 on each `rp_depth` begin).
unsafe fn new_depth_image(
    dev: &ash::Device,
    props: &vk::PhysicalDeviceMemoryProperties,
    alloc: &Mutex<Allocator>,
    w: i32,
    h: i32,
) -> Result<DepthImg, String> {
    let (w, h) = (w.max(1), h.max(1));
    let ci = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(DEPTH_FMT)
        .extent(vk::Extent3D { width: w as u32, height: h as u32, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    let img = dev.create_image(&ci, None).map_err(|e| format!("depth {w}x{h}: {e}"))?;
    let req = dev.get_image_memory_requirements(img);
    let Some(mt) = mem_type(props, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL) else {
        dev.destroy_image(img, None);
        return Err("no device memory for depth".into());
    };
    let mem = match alloc.lock().unwrap_or_else(|e| e.into_inner()).alloc(dev, req, mt, false, false) {
        Ok(m) => m,
        Err(e) => {
            dev.destroy_image(img, None);
            return Err(format!("depth memory: {e}"));
        }
    };
    let fail = |e: vk::Result| {
        dev.destroy_image(img, None);
        alloc.lock().unwrap_or_else(|e| e.into_inner()).free(dev, &mem);
        format!("{e}")
    };
    dev.bind_image_memory(img, mem.mem, mem.offset).map_err(fail)?;
    let view = dev
        .create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(img)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(DEPTH_FMT)
                .subresource_range(DEPTH_RANGE),
            None,
        )
        .map_err(fail)?;
    Ok(DepthImg { img, mem, view, w, h })
}

unsafe fn destroy_depth_image(dev: &ash::Device, alloc: &Mutex<Allocator>, d: &DepthImg) {
    if d.view != vk::ImageView::null() {
        dev.destroy_image_view(d.view, None);
        dev.destroy_image(d.img, None);
        alloc.lock().unwrap_or_else(|e| e.into_inner()).free(dev, &d.mem);
    }
}

/// Returns the layout transition barrier and stage masks for `img -> dst`, or `None` for a
/// read-only no-op. Updates `img.layout` immediately.
fn img_barrier(
    img: &mut Img,
    dst: vk::ImageLayout,
) -> Option<(vk::PipelineStageFlags, vk::PipelineStageFlags, vk::ImageMemoryBarrier<'static>)> {
    use vk::AccessFlags as A;
    use vk::ImageLayout as L;
    use vk::PipelineStageFlags as S;

    let old = img.layout;
    if old == dst && matches!(dst, L::SHADER_READ_ONLY_OPTIMAL | L::TRANSFER_SRC_OPTIMAL) {
        return None;
    }

    let (ss, src_access) = match old {
        L::UNDEFINED => (S::TOP_OF_PIPE, A::empty()),
        L::COLOR_ATTACHMENT_OPTIMAL => (S::COLOR_ATTACHMENT_OUTPUT, A::COLOR_ATTACHMENT_WRITE),
        L::TRANSFER_DST_OPTIMAL => (S::TRANSFER, A::TRANSFER_WRITE),
        L::TRANSFER_SRC_OPTIMAL => (S::TRANSFER, A::empty()),
        L::SHADER_READ_ONLY_OPTIMAL => (S::FRAGMENT_SHADER, A::empty()),
        _ => (S::ALL_COMMANDS, A::MEMORY_WRITE),
    };

    let (ds, dst_access) = match dst {
        L::SHADER_READ_ONLY_OPTIMAL => (S::FRAGMENT_SHADER, A::SHADER_READ),
        L::COLOR_ATTACHMENT_OPTIMAL => {
            (S::COLOR_ATTACHMENT_OUTPUT, A::COLOR_ATTACHMENT_READ | A::COLOR_ATTACHMENT_WRITE)
        }
        L::TRANSFER_SRC_OPTIMAL => (S::TRANSFER, A::TRANSFER_READ),
        L::TRANSFER_DST_OPTIMAL => (S::TRANSFER, A::TRANSFER_WRITE),
        _ => (S::ALL_COMMANDS, A::MEMORY_READ | A::MEMORY_WRITE),
    };

    let barrier = vk::ImageMemoryBarrier::default()
        .old_layout(old)
        .new_layout(dst)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(img.img)
        .subresource_range(RANGE)
        .src_access_mask(src_access)
        .dst_access_mask(dst_access);
    img.layout = dst;
    Some((ss, ds, barrier))
}

/// Appends a layout transition barrier for `img` into `out` and widens `src_stage`/`dst_stage`.
fn push_transition(
    img: &mut Img,
    dst: vk::ImageLayout,
    src_stage: &mut vk::PipelineStageFlags,
    dst_stage: &mut vk::PipelineStageFlags,
    out: &mut Vec<vk::ImageMemoryBarrier<'static>>,
) {
    if let Some((ss, ds, barrier)) = img_barrier(img, dst) {
        *src_stage |= ss;
        *dst_stage |= ds;
        out.push(barrier);
    }
}

/// Submits a batch of image memory barriers outside any active render pass.
unsafe fn flush_barriers(
    dev: &ash::Device,
    cmd: vk::CommandBuffer,
    src_stage: vk::PipelineStageFlags,
    dst_stage: vk::PipelineStageFlags,
    barriers: &[vk::ImageMemoryBarrier<'_>],
) {
    if !barriers.is_empty() {
        dev.cmd_pipeline_barrier(cmd, src_stage, dst_stage, vk::DependencyFlags::empty(), &[], &[], barriers);
    }
}

/// Transitions a single image without heap allocation.
unsafe fn transition_img(dev: &ash::Device, cmd: vk::CommandBuffer, img: &mut Img, dst: vk::ImageLayout) {
    if let Some((ss, ds, barrier)) = img_barrier(img, dst) {
        dev.cmd_pipeline_barrier(cmd, ss, ds, vk::DependencyFlags::empty(), &[], &[], &[barrier]);
    }
}

unsafe fn destroy_image(dev: &ash::Device, alloc: &Mutex<Allocator>, i: &Img) {
    if i.fb != vk::Framebuffer::null() {
        dev.destroy_framebuffer(i.fb, None);
    }
    if i.fb_depth.1 != vk::Framebuffer::null() {
        dev.destroy_framebuffer(i.fb_depth.1, None);
    }
    if i.view != vk::ImageView::null() {
        dev.destroy_image_view(i.view, None);
        dev.destroy_image(i.img, None);
        alloc.lock().unwrap_or_else(|e| e.into_inner()).free(dev, &i.mem);
    }
}

/// A window surface as the host hands it over.
pub enum Window {
    #[cfg(target_os = "linux")]
    Xlib { display: *mut std::ffi::c_void, window: u64 },
    #[cfg(target_os = "linux")]
    Wayland { display: *mut std::ffi::c_void, surface: *mut std::ffi::c_void },
    #[cfg(windows)]
    Win32 { hinstance: isize, hwnd: isize },
}

struct Wsi {
    surface_i: ash::khr::surface::Instance,
    surface: vk::SurfaceKHR,
    sc_d: ash::khr::swapchain::Device,
    sc: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    /// Damage image i has not yet received; `None`: never written, needs a full copy.
    pending: Vec<Option<Damage>>,
    /// One acquire semaphore per in-flight frame slot (`FRAMES_IN_FLIGHT`).
    acquire: [vk::Semaphore; FRAMES_IN_FLIGHT],
    /// One per swap chain image: a present may still wait on image i's semaphore.
    done: Vec<vk::Semaphore>,
    format: vk::Format,
    extent: (i32, i32),
    stale: bool,
    /// How the swap chain composes the canvas's alpha.
    alpha: vk::CompositeAlphaFlagsKHR,
}

/// The loader stays mapped for the life of the process: drivers keep threads that run loader code
/// after the last device is destroyed (unloading it crashed the NVIDIA driver on teardown).
fn entry() -> Result<&'static ash::Entry, String> {
    static ENTRY: std::sync::OnceLock<Result<ash::Entry, String>> = std::sync::OnceLock::new();
    ENTRY
        // SAFETY: loads the system's Vulkan loader once, kept for the life of the process (see
        // above), so no function it hands out outlives it.
        .get_or_init(|| unsafe { ash::Entry::load() }.map_err(|e| format!("vulkan loader: {e}")))
        .as_ref()
        .map_err(|e| e.clone())
}

/// The surface and instance outlive every device tried on them.
struct Display {
    inst: ash::Instance,
    surface: Option<(ash::khr::surface::Instance, vk::SurfaceKHR)>,
}

impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: all devices and swap chains are gone before their last display reference.
        unsafe {
            if let Some((api, surface)) = &self.surface {
                api.destroy_surface(*surface, None);
            }
            self.inst.destroy_instance(None);
        }
    }
}

pub struct Vulkan {
    _display: std::rc::Rc<Display>,
    pdev: vk::PhysicalDevice,
    dev: ash::Device,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    alloc: Arc<Mutex<Allocator>>,
    queue: vk::Queue,
    pool: vk::CommandPool,
    frames: [Frame; FRAMES_IN_FLIGHT],
    frame_idx: usize,
    rp: vk::RenderPass,
    rp_depth: vk::RenderPass,
    sampler: vk::Sampler,
    dsl: vk::DescriptorSetLayout,
    pl: vk::PipelineLayout,
    pipes: Vec<vk::Pipeline>,
    pipes_depth: Vec<vk::Pipeline>,
    /// Image effects the pipelines cover (`image::effect`); more registered later are added at
    /// the next draw.
    effects: usize,
    dpool: vk::DescriptorPool,
    sets_used: u32,
    barriers: Vec<vk::ImageMemoryBarrier<'static>>,
    depth: Option<DepthImg>,
    atlas: Img,
    slug: Img,
    dummy: Img,
    canvas: Img,
    cw: i32,
    ch: i32,
    layers: HashMap<u32, Img>,
    images: HashMap<u32, Img>,
    /// Makes large images' textures off the UI thread; started by the first.
    maker: Option<Maker>,
    blur: Vec<Img>,
    insts: Vec<Inst>,
    batches: Vec<Batch>,
    present_rects: Vec<Rect>,
    present_copies: Vec<vk::ImageCopy>,
    present_blits: Vec<vk::ImageBlit>,
    wsi: Option<Wsi>,
    adapter: String,
    lost: bool,
    /// The window shows what is under it where the canvas is transparent (an overlay): the swap
    /// chain composes premultiplied alpha.
    transparent: bool,
}

/// Same policy as D3D11: 256-px buckets, reused while not more than twice too large.
/// The presentation surface's size for a `want`-sized window when it is now `cur`: it only
/// changes when the window outgrows it or becomes much smaller, in 256-px steps, so a live
/// resize rebuilds the swap chain (8-10 ms on NVIDIA/X11) once per step instead of every frame.
/// The X11 host keeps a child window of this size; the canvas is copied into its top-left.
pub fn surface_fit(cur: (i32, i32), want: (i32, i32)) -> (i32, i32) {
    let axis = |c: i32, w: i32| if c >= w && c <= bucket(w) + 256 { c } else { bucket(w) };
    (axis(cur.0, want.0), axis(cur.1, want.1))
}

use gpu::bucket;

/// Whether `i` is reused for a `w`×`h` target (`batch::fits`).
fn fits(i: &Img, w: i32, h: i32) -> bool {
    gpu::fits((i.w, i.h), w, h)
}

const RANGE: vk::ImageSubresourceRange = vk::ImageSubresourceRange {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    base_mip_level: 0,
    level_count: 1,
    base_array_layer: 0,
    layer_count: 1,
};
const DEPTH_RANGE: vk::ImageSubresourceRange = vk::ImageSubresourceRange {
    aspect_mask: vk::ImageAspectFlags::DEPTH,
    base_mip_level: 0,
    level_count: 1,
    base_array_layer: 0,
    layer_count: 1,
};
const LAYERS: vk::ImageSubresourceLayers = vk::ImageSubresourceLayers {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    mip_level: 0,
    base_array_layer: 0,
    layer_count: 1,
};

fn rect2d(r: Rect) -> vk::Rect2D {
    vk::Rect2D {
        offset: vk::Offset2D { x: r.x, y: r.y },
        extent: vk::Extent2D { width: r.w.max(0) as u32, height: r.h.max(0) as u32 },
    }
}

impl Vulkan {
    /// Headless device (offscreen canvas).
    pub fn new(w: i32, h: i32) -> Result<Self, String> {
        // SAFETY: creation has no precondition beyond the module contract; it starts from the
        // loader alone.
        unsafe { Self::create(w, h, None, false) }
    }

    pub(crate) fn window(window: Window, w: i32, h: i32, transparent: bool) -> Result<Self, String> {
        // SAFETY: the host keeps both handles alive until it drops the backend.
        unsafe { Self::create(w, h, Some(window), transparent) }
    }

    unsafe fn create(w: i32, h: i32, window: Option<Window>, transparent: bool) -> Result<Self, String> {
        let entry = entry()?;
        let available: Vec<String> = entry
            .enumerate_instance_extension_properties(None)
            .unwrap_or_default()
            .iter()
            .filter_map(|e| e.extension_name_as_c_str().ok().map(|c| c.to_string_lossy().into_owned()))
            .collect();
        let mut iexts = Vec::new();
        let want = |n: &std::ffi::CStr| available.iter().any(|a| a.as_bytes() == n.to_bytes());
        let has_surface_ext = want(ash::khr::surface::NAME);
        if has_surface_ext {
            iexts.push(ash::khr::surface::NAME.as_ptr());
            #[cfg(target_os = "linux")]
            if want(ash::khr::xlib_surface::NAME) {
                iexts.push(ash::khr::xlib_surface::NAME.as_ptr());
            }
            #[cfg(target_os = "linux")]
            if want(ash::khr::wayland_surface::NAME) {
                iexts.push(ash::khr::wayland_surface::NAME.as_ptr());
            }
            #[cfg(windows)]
            if want(ash::khr::win32_surface::NAME) {
                iexts.push(ash::khr::win32_surface::NAME.as_ptr());
            }
        }
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
        let inst = entry
            .create_instance(
                &vk::InstanceCreateInfo::default().application_info(&app).enabled_extension_names(&iexts),
                None,
            )
            .map_err(|e| format!("vkCreateInstance: {e}"))?;
        let mut ctx = Display { inst, surface: None };
        if let Some(window) = window {
            let ext = match &window {
                #[cfg(target_os = "linux")]
                Window::Xlib { .. } => ash::khr::xlib_surface::NAME,
                #[cfg(target_os = "linux")]
                Window::Wayland { .. } => ash::khr::wayland_surface::NAME,
                #[cfg(windows)]
                Window::Win32 { .. } => ash::khr::win32_surface::NAME,
            };
            if !has_surface_ext || !want(ext) {
                return Err("Vulkan window surface extension unavailable".into());
            }
            let surface = match window {
                #[cfg(target_os = "linux")]
                Window::Xlib { display, window } => {
                    let ci = vk::XlibSurfaceCreateInfoKHR::default().dpy(display as _).window(window as _);
                    ash::khr::xlib_surface::Instance::new(entry, &ctx.inst)
                        .create_xlib_surface(&ci, None)
                        .map_err(|e| format!("xlib surface: {e}"))?
                }
                #[cfg(target_os = "linux")]
                Window::Wayland { display, surface } => {
                    let ci = vk::WaylandSurfaceCreateInfoKHR::default().display(display as _).surface(surface as _);
                    ash::khr::wayland_surface::Instance::new(entry, &ctx.inst)
                        .create_wayland_surface(&ci, None)
                        .map_err(|e| format!("wayland surface: {e}"))?
                }
                #[cfg(windows)]
                Window::Win32 { hinstance, hwnd } => {
                    let ci = vk::Win32SurfaceCreateInfoKHR::default().hinstance(hinstance).hwnd(hwnd);
                    ash::khr::win32_surface::Instance::new(entry, &ctx.inst)
                        .create_win32_surface(&ci, None)
                        .map_err(|e| format!("win32 surface: {e}"))?
                }
            };
            ctx.surface = Some((ash::khr::surface::Instance::new(entry, &ctx.inst), surface));
        }
        let ctx = std::rc::Rc::new(ctx);
        let inst = &ctx.inst;
        let pick = std::env::var("NOVAUI_VULKAN_DEVICE").unwrap_or_default().to_lowercase();
        let mut candidates = Vec::new();
        for (i, p) in inst.enumerate_physical_devices().map_err(|e| e.to_string())?.into_iter().enumerate() {
            let props = inst.get_physical_device_properties(p);
            let name = props.device_name_as_c_str().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            if !pick.is_empty()
                && !pick.parse::<usize>().map_or_else(|_| name.to_lowercase().contains(&pick), |n| n == i)
            {
                continue;
            }
            let family = inst.get_physical_device_queue_family_properties(p).iter().enumerate().find_map(|(i, q)| {
                (q.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                    && ctx.surface.as_ref().is_none_or(|(api, s)| {
                        api.get_physical_device_surface_support(p, i as u32, *s).unwrap_or(false)
                    }))
                .then_some(i as u32)
            });
            if let Some(qf) = family {
                let rank = match props.device_type {
                    vk::PhysicalDeviceType::INTEGRATED_GPU => 0,
                    vk::PhysicalDeviceType::DISCRETE_GPU => 1,
                    _ => 2,
                };
                candidates.push((rank, p, qf, name));
            }
        }
        candidates.sort_by_key(|c| c.0);
        let mut error = "no suitable Vulkan graphics queue".to_string();
        for (_, pdev, qf, adapter) in candidates {
            match Self::device(&ctx, pdev, qf, &adapter, (w, h), transparent) {
                Ok(v) => {
                    if ctx.surface.is_some() {
                        eprintln!("novaui: Vulkan: {adapter}");
                    }
                    return Ok(v);
                }
                Err(e) => {
                    error = format!("{adapter}: {e}");
                    eprintln!("novaui: {error}");
                }
            }
        }
        Err(error)
    }

    unsafe fn device(
        ctx: &std::rc::Rc<Display>,
        pdev: vk::PhysicalDevice,
        qf: u32,
        adapter: &str,
        (w, h): (i32, i32),
        transparent: bool,
    ) -> Result<Self, String> {
        let inst = &ctx.inst;
        let props = inst.get_physical_device_properties(pdev);
        let align = props.limits.min_uniform_buffer_offset_alignment as usize;
        if align == 0 || !align.is_power_of_two() || align > UBO_SLOT {
            return Err(format!("minUniformBufferOffsetAlignment {align} unsupported"));
        }
        let prio = [1.0];
        let qci = [vk::DeviceQueueCreateInfo::default().queue_family_index(qf).queue_priorities(&prio)];
        let dexts = [ash::khr::swapchain::NAME.as_ptr()];
        let dexts: &[*const std::ffi::c_char] = if ctx.surface.is_some() { &dexts } else { &[] };
        let dev = inst
            .create_device(
                pdev,
                &vk::DeviceCreateInfo::default().queue_create_infos(&qci).enabled_extension_names(dexts),
                None,
            )
            .map_err(|e| format!("vkCreateDevice: {e}"))?;
        let queue = dev.get_device_queue(qf, 0);
        let mem_props = inst.get_physical_device_memory_properties(pdev);
        let pool = dev
            .create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(qf)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
            .map_err(|e| format!("{e}"))?;
        let cmds = dev
            .allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .command_buffer_count(FRAMES_IN_FLIGHT as u32),
            )
            .map_err(|e| format!("{e}"))?;
        let fence0 = dev.create_fence(&vk::FenceCreateInfo::default(), None).map_err(|e| format!("{e}"))?;
        let fence1 = dev.create_fence(&vk::FenceCreateInfo::default(), None).map_err(|e| format!("{e}"))?;
        let alloc = Arc::new(Mutex::new(Allocator::default()));

        // LOAD/STORE in COLOR_ATTACHMENT_OPTIMAL (preserving hardware color compression): a draw
        // touches only its scissor, the rest of the target survives.
        let att = [vk::AttachmentDescription::default()
            .format(FMT)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::LOAD)
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
        let cref = [vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL }];
        let sub = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&cref)];
        let rp = dev
            .create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&att).subpasses(&sub), None)
            .map_err(|e| format!("{e}"))?;

        // Color LOAD/STORE + depth CLEAR/DONT_CARE for painter's-order Early-Z segments.
        // The external subpass dependency orders prior passes' depth reads/writes before this
        // pass's depth layout transition and clear.
        let att_depth = [
            att[0],
            vk::AttachmentDescription::default()
                .format(DEPTH_FMT)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::DONT_CARE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL),
        ];
        let dref = vk::AttachmentReference { attachment: 1, layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL };
        let sub_depth = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&cref)
            .depth_stencil_attachment(&dref)];
        let dep_depth = [vk::SubpassDependency::default()
            .src_subpass(vk::SUBPASS_EXTERNAL)
            .dst_subpass(0)
            .src_stage_mask(vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS)
            .dst_stage_mask(vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS)
            .src_access_mask(vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE)
            .dst_access_mask(
                vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_READ | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
            )
            .dependency_flags(vk::DependencyFlags::BY_REGION)];
        let rp_depth = dev
            .create_render_pass(
                &vk::RenderPassCreateInfo::default()
                    .attachments(&att_depth)
                    .subpasses(&sub_depth)
                    .dependencies(&dep_depth),
                None,
            )
            .map_err(|e| format!("{e}"))?;

        let sampler = dev
            .create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .unnormalized_coordinates(false),
                None,
            )
            .map_err(|e| format!("{e}"))?;

        // The WGSL bindings: g (dynamic uniform), atlas, tex_a, tex_b, samp_lin (immutable),
        // slug_tex.
        let samplers = [sampler];
        let binds = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(1)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(2)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(3)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(4)
                .descriptor_type(vk::DescriptorType::SAMPLER)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)
                .immutable_samplers(&samplers),
            vk::DescriptorSetLayoutBinding::default()
                .binding(5)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        ];
        let dsl = dev
            .create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&binds), None)
            .map_err(|e| format!("{e}"))?;
        let pl = dev
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]), None)
            .map_err(|e| format!("{e}"))?;
        let sizes = [
            vk::DescriptorPoolSize { ty: vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC, descriptor_count: MAX_SETS },
            vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLED_IMAGE, descriptor_count: 4 * MAX_SETS },
            vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLER, descriptor_count: MAX_SETS },
        ];
        let dpool = dev
            .create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                    .max_sets(MAX_SETS)
                    .pool_sizes(&sizes),
                None,
            )
            .map_err(|e| format!("{e}"))?;
        // The built-in pipelines; image effects come with the first draw, one by one, so one that
        // does not compile here costs only its own draws (`draw`).
        let pipes = Self::pipelines(&dev, rp, pl, false, None)?;
        let pipes_depth = Self::pipelines(&dev, rp_depth, pl, true, None)?;

        let null_buf = || Buf { buf: vk::Buffer::null(), mem: MemBlock::null(), ptr: std::ptr::null_mut(), cap: 0 };
        let null_img = || Img {
            img: vk::Image::null(),
            mem: MemBlock::null(),
            view: vk::ImageView::null(),
            fb: vk::Framebuffer::null(),
            fb_depth: (vk::ImageView::null(), vk::Framebuffer::null()),
            w: 0,
            h: 0,
            layout: vk::ImageLayout::UNDEFINED,
        };
        let make_frame = |cmd: vk::CommandBuffer, fence: vk::Fence| Frame {
            cmd,
            fence,
            in_flight: false,
            recording: false,
            ubo: null_buf(),
            ubo_slot: 0,
            insts_buf: null_buf(),
            inst_used: 0,
            staging: null_buf(),
            staging_used: 0,
            set_cache: HashMap::default(),
            dead_sets: Vec::new(),
            dead_bufs: Vec::new(),
            dead: Vec::new(),
            dead_fbs: Vec::new(),
            dead_depths: Vec::new(),
        };
        let mut v = Vulkan {
            _display: ctx.clone(),
            pdev,
            dev,
            mem_props,
            alloc,
            queue,
            pool,
            frames: [make_frame(cmds[0], fence0), make_frame(cmds[1], fence1)],
            frame_idx: 0,
            rp,
            rp_depth,
            sampler,
            dsl,
            pl,
            pipes,
            pipes_depth,
            effects: 0,
            dpool,
            sets_used: 0,
            barriers: Vec::new(),
            depth: None,
            atlas: null_img(),
            slug: null_img(),
            dummy: null_img(),
            canvas: null_img(),
            cw: w,
            ch: h,
            layers: HashMap::default(),
            images: HashMap::default(),
            maker: None,
            blur: Vec::new(),
            insts: Vec::new(),
            batches: Vec::new(),
            present_rects: Vec::new(),
            present_copies: Vec::new(),
            present_blits: Vec::new(),
            wsi: None,
            adapter: adapter.to_owned(),
            lost: false,
            transparent,
        };
        for fi in 0..FRAMES_IN_FLIGHT {
            let ubo = v.buffer(UBO_SLOT * UBO_SLOTS, vk::BufferUsageFlags::UNIFORM_BUFFER)?;
            let insts_buf = v.buffer(INST_SIZE * 16384, vk::BufferUsageFlags::VERTEX_BUFFER)?;
            let staging = v.buffer(STAGING, vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST)?;
            v.frames[fi].ubo = ubo;
            v.frames[fi].insts_buf = insts_buf;
            v.frames[fi].staging = staging;
        }
        v.atlas = v.image(crate::text::ATLAS, crate::text::ATLAS, vk::Format::R8_UNORM, false)?;
        v.dummy = v.image(1, 1, FMT, false)?;
        v.canvas = v.image(bucket(w), bucket(h), FMT, true)?;
        // Clear and transition permanently sampled images (`dummy`, `atlas`) into
        // SHADER_READ_ONLY_OPTIMAL before any descriptor set binds them (`slug` is allocated
        // lazily on first `upload_slug`).
        v.begin();
        let cmd = v.frames[v.frame_idx].cmd;
        let zero = vk::ClearColorValue { float32: [0.0; 4] };
        let mut barriers = Vec::with_capacity(2);
        let (mut ss, mut ds) = (vk::PipelineStageFlags::empty(), vk::PipelineStageFlags::empty());
        push_transition(&mut v.dummy, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &mut ss, &mut ds, &mut barriers);
        push_transition(&mut v.atlas, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &mut ss, &mut ds, &mut barriers);
        flush_barriers(&v.dev, cmd, ss, ds, &barriers);
        v.dev.cmd_clear_color_image(cmd, v.dummy.img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &zero, &[RANGE]);
        v.dev.cmd_clear_color_image(cmd, v.atlas.img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &zero, &[RANGE]);
        barriers.clear();
        ss = vk::PipelineStageFlags::empty();
        ds = vk::PipelineStageFlags::empty();
        push_transition(&mut v.dummy, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, &mut ss, &mut ds, &mut barriers);
        push_transition(&mut v.atlas, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, &mut ss, &mut ds, &mut barriers);
        flush_barriers(&v.dev, cmd, ss, ds, &barriers);
        v.barriers = barriers;
        if let Some((api, surface)) = &ctx.surface {
            let acq0 = v.dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None).map_err(|e| e.to_string())?;
            let acq1 = v.dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None).map_err(|e| e.to_string())?;
            v.wsi = Some(Wsi {
                surface_i: api.clone(),
                surface: *surface,
                sc_d: ash::khr::swapchain::Device::new(inst, &v.dev),
                sc: vk::SwapchainKHR::null(),
                images: Vec::new(),
                pending: Vec::new(),
                acquire: [acq0, acq1],
                done: Vec::new(),
                format: vk::Format::B8G8R8A8_UNORM,
                extent: (0, 0),
                stale: true,
                alpha: vk::CompositeAlphaFlagsKHR::OPAQUE,
            });
            v.make_swapchain(w, h)?;
            if transparent && v.wsi.as_ref().is_some_and(|ws| ws.alpha == vk::CompositeAlphaFlagsKHR::OPAQUE) {
                return Err("surface composes no alpha".into());
            }
        }
        Ok(v)
    }

    /// The pipelines of the built-in kinds, or (`effect`) of image effect `k` alone, for either
    /// the color-only render pass (`depth_pass == false`) or the depth-enabled pass.
    unsafe fn pipelines(
        dev: &ash::Device,
        rp: vk::RenderPass,
        pl: vk::PipelineLayout,
        depth_pass: bool,
        effect: Option<(usize, &'static crate::image::effect::EffectProgram)>,
    ) -> Result<Vec<vk::Pipeline>, String> {
        // The SPIR-V of an entry point, compiled when the program was built: the renderer's
        // (novaui's build) or the effect's (the app's, `effect_shaders!`).
        let code = |entry: &str| -> Result<&'static [u8], String> {
            match effect {
                None => gpu::spirv(entry).ok_or_else(|| format!("no SPIR-V for {entry}")),
                Some((_, p)) if entry == "vs" => Ok(p.gpu.vs),
                Some((_, p)) => Ok(p.gpu.fs),
            }
        };
        let spv = |entry: &str| -> Result<vk::ShaderModule, String> {
            let words = ash::util::read_spv(&mut std::io::Cursor::new(code(entry)?))
                .map_err(|e| format!("spv {entry}: {e}"))?;
            dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)
                .map_err(|e| format!("{e}"))
        };
        let vs = spv("vs")?;
        let attrs: Vec<vk::VertexInputAttributeDescription> = (0..gpu::INST_ATTRS)
            .map(|i| vk::VertexInputAttributeDescription {
                location: i,
                binding: 0,
                format: vk::Format::R32G32B32A32_SFLOAT,
                offset: i * 16,
            })
            .collect();
        let vb = [vk::VertexInputBindingDescription {
            binding: 0,
            stride: INST_SIZE as u32,
            input_rate: vk::VertexInputRate::INSTANCE,
        }];
        let vi = vk::PipelineVertexInputStateCreateInfo::default()
            .vertex_binding_descriptions(&vb)
            .vertex_attribute_descriptions(&attrs);
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_STRIP);
        let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
        let rs = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .line_width(1.0);
        let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let dyns = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let ds = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyns);
        let mut out = Vec::new();
        let kinds: Vec<(u8, String)> = match effect {
            None => gpu::FS.iter().enumerate().map(|(k, e)| (k as u8, e.to_string())).collect(),
            Some((k, _)) => vec![(gpu::K_EFFECT + k as u8, gpu::EFFECT_ENTRY.to_string())],
        };
        for (k, e) in &kinds {
            if (!depth_pass && *k == gpu::K_OPAQUE)
                || (depth_pass && matches!(*k, gpu::K_BACKDROP | gpu::K_DOWN | gpu::K_UP))
            {
                out.push(vk::Pipeline::null());
                continue;
            }
            let fs = spv(e)?;
            let fs_name = std::ffi::CString::new(e.as_str()).map_err(|_| format!("entry name {e:?}"))?;
            let stages = [
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"vs"),
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::FRAGMENT)
                    .module(fs)
                    .name(&fs_name),
            ];
            // Clears, opaque interiors, and blur passes replace; everything else is premultiplied
            // source-over.
            let blend = gpu::blends(*k);
            let cba = [vk::PipelineColorBlendAttachmentState::default()
                .blend_enable(blend)
                .src_color_blend_factor(vk::BlendFactor::ONE)
                .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .color_blend_op(vk::BlendOp::ADD)
                .src_alpha_blend_factor(vk::BlendFactor::ONE)
                .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .alpha_blend_op(vk::BlendOp::ADD)
                .color_write_mask(vk::ColorComponentFlags::RGBA)];
            let cb = vk::PipelineColorBlendStateCreateInfo::default().attachments(&cba);
            let dss = match *k {
                gpu::K_CLEAR => vk::PipelineDepthStencilStateCreateInfo::default()
                    .depth_test_enable(false)
                    .depth_write_enable(false)
                    .depth_compare_op(vk::CompareOp::ALWAYS),
                gpu::K_OPAQUE => vk::PipelineDepthStencilStateCreateInfo::default()
                    .depth_test_enable(true)
                    .depth_write_enable(true)
                    .depth_compare_op(vk::CompareOp::LESS),
                _ => vk::PipelineDepthStencilStateCreateInfo::default()
                    .depth_test_enable(true)
                    .depth_write_enable(false)
                    .depth_compare_op(vk::CompareOp::LESS),
            };
            let mut ci = vk::GraphicsPipelineCreateInfo::default()
                .stages(&stages)
                .vertex_input_state(&vi)
                .input_assembly_state(&ia)
                .viewport_state(&vp)
                .rasterization_state(&rs)
                .multisample_state(&ms)
                .color_blend_state(&cb)
                .dynamic_state(&ds)
                .layout(pl)
                .render_pass(rp)
                .subpass(0);
            if depth_pass {
                ci = ci.depth_stencil_state(&dss);
            }
            let p = dev
                .create_graphics_pipelines(vk::PipelineCache::null(), &[ci], None)
                .map_err(|e| format!("pipeline {e:?}", e = e.1))?[0];
            dev.destroy_shader_module(fs, None);
            out.push(p);
        }
        dev.destroy_shader_module(vs, None);
        Ok(out)
    }

    unsafe fn make_swapchain(&mut self, w: i32, h: i32) -> Result<(), String> {
        self.retire_all();
        let _ = self.dev.device_wait_idle();
        let ws = self.wsi.as_mut().ok_or("no window attached")?;
        let caps = ws
            .surface_i
            .get_physical_device_surface_capabilities(self.pdev, ws.surface)
            .map_err(|e| format!("surface caps: {e}"))?;
        let fmts =
            ws.surface_i.get_physical_device_surface_formats(self.pdev, ws.surface).map_err(|e| format!("{e}"))?;
        let f = fmts
            .iter()
            .find(|f| f.format == FMT)
            .or_else(|| fmts.iter().find(|f| f.format == vk::Format::B8G8R8A8_UNORM))
            .copied()
            .ok_or("no 8-bit UNORM surface format")?;
        ws.format = f.format;
        let extent = if caps.current_extent.width != u32::MAX {
            caps.current_extent
        } else {
            vk::Extent2D { width: w.max(1) as u32, height: h.max(1) as u32 }
        };
        if extent.width == 0 || extent.height == 0 {
            // Minimised: keep the old chain; present is skipped until the next size.
            ws.stale = true;
            return Ok(());
        }
        let count =
            (caps.min_image_count + 1).min(if caps.max_image_count == 0 { u32::MAX } else { caps.max_image_count });
        // Opaque where offered; NVIDIA's Wayland surface offers only INHERIT (the compositor
        // takes the buffer as the surface says, and ours is opaque). A transparent window's
        // alpha is premultiplied, as the canvas is drawn.
        let order: &[vk::CompositeAlphaFlagsKHR] = if self.transparent {
            &[vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED, vk::CompositeAlphaFlagsKHR::INHERIT]
        } else {
            &[vk::CompositeAlphaFlagsKHR::OPAQUE, vk::CompositeAlphaFlagsKHR::INHERIT]
        };
        let alpha = order
            .iter()
            .copied()
            .find(|a| caps.supported_composite_alpha.contains(*a))
            .unwrap_or(vk::CompositeAlphaFlagsKHR::OPAQUE);
        let old = ws.sc;
        let ci = vk::SwapchainCreateInfoKHR::default()
            .surface(ws.surface)
            .min_image_count(count)
            .image_format(f.format)
            .image_color_space(f.color_space)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(caps.current_transform)
            .composite_alpha(alpha)
            .present_mode(vk::PresentModeKHR::FIFO)
            .clipped(true)
            .old_swapchain(old);
        let sc = ws.sc_d.create_swapchain(&ci, None).map_err(|e| format!("swapchain: {e}"))?;
        ws.alpha = alpha;
        if old != vk::SwapchainKHR::null() {
            ws.sc_d.destroy_swapchain(old, None);
        }
        ws.sc = sc;
        ws.images = ws.sc_d.get_swapchain_images(sc).map_err(|e| format!("{e}"))?;
        ws.pending = vec![None; ws.images.len()];
        for s in ws.done.drain(..) {
            self.dev.destroy_semaphore(s, None);
        }
        for _ in 0..ws.images.len() {
            match self.dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) {
                Ok(s) => ws.done.push(s),
                Err(e) => {
                    // A chain short of its semaphores is not presented to: the next present
                    // remakes it.
                    ws.stale = true;
                    return Err(format!("semaphore: {e}"));
                }
            }
        }
        ws.extent = (extent.width as i32, extent.height as i32);
        ws.stale = false;
        Ok(())
    }

    unsafe fn buffer(&self, size: usize, usage: vk::BufferUsageFlags) -> Result<Buf, String> {
        new_buffer(&self.dev, &self.mem_props, &self.alloc, size, usage)
    }

    unsafe fn free_buf(&self, b: &Buf) {
        free_buffer(&self.dev, &self.alloc, b);
    }

    /// A device-local image in UNDEFINED layout (transitioned lazily before first use).
    unsafe fn image(&self, w: i32, h: i32, fmt: vk::Format, rt: bool) -> Result<Img, String> {
        let mut img = new_image(&self.dev, &self.mem_props, &self.alloc, w, h, fmt, rt)?;
        if rt {
            let atts = [img.view];
            img.fb = match self.dev.create_framebuffer(
                &vk::FramebufferCreateInfo::default()
                    .render_pass(self.rp)
                    .attachments(&atts)
                    .width(img.w as u32)
                    .height(img.h as u32)
                    .layers(1),
                None,
            ) {
                Ok(fb) => fb,
                Err(e) => {
                    destroy_image(&self.dev, &self.alloc, &img);
                    return Err(format!("{e}"));
                }
            };
        }
        Ok(img)
    }

    unsafe fn destroy(&self, i: &Img) {
        destroy_image(&self.dev, &self.alloc, i);
    }

    fn rt(&mut self, w: i32, h: i32) -> Option<Img> {
        // SAFETY: the module contract.
        match unsafe { self.image(bucket(w), bucket(h), FMT, true) } {
            Ok(i) => Some(i),
            Err(_) => {
                self.lost = true;
                None
            }
        }
    }

    /// Retires an image into the current frame's deferred queue and evicts any cached descriptor
    /// sets referencing its view across all frame slots.
    fn retire_image(&mut self, img: Img) {
        let raw = img.view.as_raw();
        if raw != 0 {
            for f in &mut self.frames {
                f.set_cache.retain(|&(a, b), &mut set| {
                    if a == raw || b == raw {
                        f.dead_sets.push(set);
                        false
                    } else {
                        true
                    }
                });
            }
        }
        self.frames[self.frame_idx].dead.push(img);
    }

    /// Waits for frame slot `fi` (if in flight) and recycles its rings and retired resources.
    unsafe fn retire_frame(&mut self, fi: usize) {
        if !self.frames[fi].in_flight {
            return;
        }
        let fence = self.frames[fi].fence;
        if let Err(vk::Result::ERROR_DEVICE_LOST) = self.dev.wait_for_fences(&[fence], true, u64::MAX) {
            self.lost = true;
        }
        let _ = self.dev.reset_fences(&[fence]);
        let cmd = self.frames[fi].cmd;
        self.frames[fi].in_flight = false;
        let _ = self.dev.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty());
        self.frames[fi].ubo_slot = 0;
        self.frames[fi].inst_used = 0;
        self.frames[fi].staging_used = 0;
        self.drain_frame_dead(fi);
    }

    /// Waits for all in-flight frame slots and drains all deferred destruction queues.
    unsafe fn retire_all(&mut self) {
        for fi in 0..FRAMES_IN_FLIGHT {
            self.retire_frame(fi);
        }
    }

    /// Destroys retired descriptor sets, images, framebuffers, depth images, and buffers for slot
    /// `fi`. Caller guarantees no command buffer referencing them is recording or in flight.
    unsafe fn drain_frame_dead(&mut self, fi: usize) {
        let f = &mut self.frames[fi];
        if !f.dead_sets.is_empty() {
            let _ = self.dev.free_descriptor_sets(self.dpool, &f.dead_sets);
            self.sets_used = self.sets_used.saturating_sub(f.dead_sets.len() as u32);
            f.dead_sets.clear();
        }
        for d in f.dead.drain(..) {
            destroy_image(&self.dev, &self.alloc, &d);
        }
        for fb in f.dead_fbs.drain(..) {
            self.dev.destroy_framebuffer(fb, None);
        }
        for d in f.dead_depths.drain(..) {
            destroy_depth_image(&self.dev, &self.alloc, &d);
        }
        for b in f.dead_bufs.drain(..) {
            free_buffer(&self.dev, &self.alloc, &b);
        }
    }

    /// Destroys retired resources immediately when no frame is recording or in flight.
    unsafe fn reap_dead(&mut self) {
        if self.frames.iter().any(|f| f.in_flight || f.recording) {
            return;
        }
        for fi in 0..FRAMES_IN_FLIGHT {
            self.drain_frame_dead(fi);
        }
        self.alloc.lock().unwrap_or_else(|e| e.into_inner()).release_empty(&self.dev);
    }

    unsafe fn begin(&mut self) {
        let fi = self.frame_idx;
        if !self.frames[fi].recording {
            self.retire_frame(fi);
            let cmd = self.frames[fi].cmd;
            let _ = self.dev.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            );
            self.frames[fi].recording = true;
        }
    }

    /// Submits the current frame slot, optionally waiting/signalling presentation semaphores, and
    /// advances `frame_idx` to the next slot so CPU recording can overlap GPU execution.
    unsafe fn submit(&mut self, wait: Option<vk::Semaphore>, signal: Option<vk::Semaphore>) {
        let fi = self.frame_idx;
        if !self.frames[fi].recording {
            return;
        }
        let cmd = self.frames[fi].cmd;
        let fence = self.frames[fi].fence;
        let _ = self.dev.end_command_buffer(cmd);
        self.frames[fi].recording = false;
        let cmds = [cmd];
        let waits: &[vk::Semaphore] = wait.as_slice();
        let stages = [vk::PipelineStageFlags::TRANSFER];
        let sigs: &[vk::Semaphore] = signal.as_slice();
        let si = vk::SubmitInfo::default()
            .command_buffers(&cmds)
            .wait_semaphores(waits)
            .wait_dst_stage_mask(&stages[..waits.len()])
            .signal_semaphores(sigs);
        match self.dev.queue_submit(self.queue, &[si], fence) {
            Ok(()) => self.frames[fi].in_flight = true,
            Err(_) => self.lost = true,
        }
        self.frame_idx = (fi + 1) % FRAMES_IN_FLIGHT;
    }

    /// Submits and waits for all in-flight frames: the CPU may read results afterward.
    unsafe fn flush_wait(&mut self) {
        self.submit(None, None);
        self.retire_all();
    }

    /// Room for `n` more instances in the current frame's ring.
    unsafe fn reserve_insts(&mut self, n: usize) -> bool {
        let fi = self.frame_idx;
        if (self.frames[fi].inst_used + n) * INST_SIZE > self.frames[fi].insts_buf.cap {
            if self.frames[fi].inst_used > 0 {
                return false;
            }
            let Ok(b) = self.buffer((n * INST_SIZE).next_power_of_two(), vk::BufferUsageFlags::VERTEX_BUFFER) else {
                return false;
            };
            let old = std::mem::replace(&mut self.frames[fi].insts_buf, b);
            self.frames[fi].dead_bufs.push(old);
        }
        true
    }

    /// Callers made room first (`ensure_room`, which marks the device lost when it cannot).
    unsafe fn push_insts(&mut self, insts: &[Inst]) -> u32 {
        let f = &mut self.frames[self.frame_idx];
        let first = f.inst_used;
        debug_assert!((first + insts.len()) * INST_SIZE <= f.insts_buf.cap, "instance ring overrun");
        std::ptr::copy_nonoverlapping(
            insts.as_ptr() as *const u8,
            f.insts_buf.ptr.add(first * INST_SIZE),
            insts.len() * INST_SIZE,
        );
        f.inst_used += insts.len();
        first as u32
    }

    unsafe fn push_globals(&mut self, g: [f32; 4]) -> u32 {
        let f = &mut self.frames[self.frame_idx];
        debug_assert!(f.ubo_slot < UBO_SLOTS, "ubo ring overrun");
        let slot = f.ubo_slot.min(UBO_SLOTS - 1);
        let off = slot * UBO_SLOT;
        std::ptr::copy_nonoverlapping(g.as_ptr() as *const u8, f.ubo.ptr.add(off), 16);
        f.ubo_slot = (f.ubo_slot + 1).min(UBO_SLOTS);
        off as u32
    }

    /// The current frame's rings can take one more draw call (else the frame so far is submitted).
    /// `false` when the instance ring could not grow (out of device memory): the device is then
    /// marked lost and the draw is dropped, since writing on would run past the mapped buffer.
    unsafe fn ensure_room(&mut self, insts: usize, sets: u32, ubos: usize) -> bool {
        let fi = self.frame_idx;
        if self.frames[fi].ubo_slot + ubos > UBO_SLOTS
            || (self.frames[fi].inst_used + insts) * INST_SIZE > self.frames[fi].insts_buf.cap
        {
            self.submit(None, None);
        }
        if self.sets_used + sets > MAX_SETS {
            self.submit(None, None);
            self.retire_all();
            // Overflow fallback when live distinct texture pairs exceed `MAX_SETS`.
            if self.sets_used + sets > MAX_SETS {
                let _ = self.dev.reset_descriptor_pool(self.dpool, vk::DescriptorPoolResetFlags::empty());
                for f in &mut self.frames {
                    f.set_cache.clear();
                    f.dead_sets.clear();
                }
                self.sets_used = 0;
            }
        }
        self.begin();
        if !self.reserve_insts(insts) {
            self.lost = true;
            return false;
        }
        true
    }

    /// Cached descriptor set for `(atlas, a, b, slug)` bound to the current frame slot's dynamic
    /// UBO at binding 0 and immutable linear-clamp sampler at binding 4; reused across frames
    /// until an image view is retired. `None` when full or when the pool refuses.
    unsafe fn set(&mut self, a: vk::ImageView, b: vk::ImageView) -> Option<vk::DescriptorSet> {
        let key = (a.as_raw(), b.as_raw());
        let fi = self.frame_idx;
        if let Some(&set) = self.frames[fi].set_cache.get(&key) {
            return Some(set);
        }
        if self.sets_used >= MAX_SETS {
            return None;
        }
        let layouts = [self.dsl];
        let set = match self.dev.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.dpool).set_layouts(&layouts),
        ) {
            Ok(sets) => sets[0],
            Err(_) => {
                self.lost = true;
                return None;
            }
        };
        self.sets_used += 1;
        let ubi = [vk::DescriptorBufferInfo { buffer: self.frames[fi].ubo.buf, offset: 0, range: 16 }];
        let imgs = [
            vk::DescriptorImageInfo {
                sampler: vk::Sampler::null(),
                image_view: self.atlas.view,
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            },
            vk::DescriptorImageInfo {
                sampler: vk::Sampler::null(),
                image_view: a,
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            },
            vk::DescriptorImageInfo {
                sampler: vk::Sampler::null(),
                image_view: b,
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            },
            vk::DescriptorImageInfo {
                sampler: vk::Sampler::null(),
                image_view: if self.slug.view != vk::ImageView::null() { self.slug.view } else { self.dummy.view },
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            },
        ];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC)
                .buffer_info(&ubi),
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(&imgs[0..1]),
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(2)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(&imgs[1..2]),
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(3)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(&imgs[2..3]),
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(5)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(&imgs[3..4]),
        ];
        self.dev.update_descriptor_sets(&writes, &[]);
        self.frames[fi].set_cache.insert(key, set);
        Some(set)
    }

    fn view(&self, t: TexRef) -> Option<vk::ImageView> {
        match t {
            TexRef::None => Some(self.dummy.view),
            TexRef::Layer(id) => self.layers.get(&id).map(|i| i.view),
            TexRef::Image(id) | TexRef::ImageHdr(id) => self.images.get(&id).map(|i| i.view),
        }
    }

    fn target(&self, t: Target) -> Option<(vk::Framebuffer, vk::Image, i32, i32)> {
        let i = match t {
            Target::Canvas => &self.canvas,
            Target::Layer(id) => self.layers.get(&id)?,
        };
        Some((i.fb, i.img, i.w, i.h))
    }

    fn retire_depth_fbs(&mut self) {
        let dead_fbs = &mut self.frames[self.frame_idx].dead_fbs;
        for img in std::iter::once(&mut self.canvas).chain(self.layers.values_mut()) {
            if img.fb_depth.1 != vk::Framebuffer::null() {
                dead_fbs.push(img.fb_depth.1);
                img.fb_depth = (vk::ImageView::null(), vk::Framebuffer::null());
            }
        }
    }

    /// Ensures `self.depth` is at least `tw`×`th` (grown in 256-px buckets). Returns its view, or
    /// `None` (marking the device lost) if allocation fails.
    unsafe fn ensure_depth(&mut self, tw: i32, th: i32) -> Option<vk::ImageView> {
        if let Some(d) = &self.depth {
            if tw <= d.w && th <= d.h {
                return Some(d.view);
            }
        }
        let (cur_w, cur_h) = self.depth.as_ref().map_or((0, 0), |d| (d.w, d.h));
        let w = cur_w.max(bucket(tw)).max(self.canvas.w);
        let h = cur_h.max(bucket(th)).max(self.canvas.h);
        let Ok(d) = new_depth_image(&self.dev, &self.mem_props, &self.alloc, w, h) else {
            self.lost = true;
            return None;
        };
        let view = d.view;
        self.retire_depth_fbs();
        if let Some(old) = self.depth.replace(d) {
            self.frames[self.frame_idx].dead_depths.push(old);
        }
        Some(view)
    }

    /// Returns the cached `rp_depth` framebuffer pairing `target` with `depth_view`, creating it
    /// on first use.
    unsafe fn target_fb_depth(&mut self, target: Target, depth_view: vk::ImageView) -> Option<vk::Framebuffer> {
        let dead_fbs = &mut self.frames[self.frame_idx].dead_fbs;
        let img = match target {
            Target::Canvas => &mut self.canvas,
            Target::Layer(id) => self.layers.get_mut(&id)?,
        };
        if img.fb_depth.0 == depth_view && img.fb_depth.1 != vk::Framebuffer::null() {
            return Some(img.fb_depth.1);
        }
        if img.fb_depth.1 != vk::Framebuffer::null() {
            dead_fbs.push(img.fb_depth.1);
            img.fb_depth = (vk::ImageView::null(), vk::Framebuffer::null());
        }
        let atts = [img.view, depth_view];
        match self.dev.create_framebuffer(
            &vk::FramebufferCreateInfo::default()
                .render_pass(self.rp_depth)
                .attachments(&atts)
                .width(img.w as u32)
                .height(img.h as u32)
                .layers(1),
            None,
        ) {
            Ok(fb) => {
                img.fb_depth = (depth_view, fb);
                Some(fb)
            }
            Err(_) => {
                self.lost = true;
                None
            }
        }
    }

    unsafe fn begin_pass(&self, fb: vk::Framebuffer, tw: i32, th: i32, clip: Rect) {
        let f = &self.frames[self.frame_idx];
        let rp = vk::RenderPassBeginInfo::default().render_pass(self.rp).framebuffer(fb).render_area(rect2d(clip));
        self.dev.cmd_begin_render_pass(f.cmd, &rp, vk::SubpassContents::INLINE);
        self.dev.cmd_set_viewport(
            f.cmd,
            0,
            &[vk::Viewport { x: 0.0, y: 0.0, width: tw as f32, height: th as f32, min_depth: 0.0, max_depth: 1.0 }],
        );
        self.dev.cmd_set_scissor(f.cmd, 0, &[rect2d(clip)]);
        self.dev.cmd_bind_vertex_buffers(f.cmd, 0, &[f.insts_buf.buf], &[0]);
    }

    unsafe fn begin_pass_depth(&self, fb: vk::Framebuffer, tw: i32, th: i32, clip: Rect) {
        let f = &self.frames[self.frame_idx];
        let clears = [
            vk::ClearValue::default(),
            vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 } },
        ];
        let rp = vk::RenderPassBeginInfo::default()
            .render_pass(self.rp_depth)
            .framebuffer(fb)
            .render_area(rect2d(clip))
            .clear_values(&clears);
        self.dev.cmd_begin_render_pass(f.cmd, &rp, vk::SubpassContents::INLINE);
        self.dev.cmd_set_viewport(
            f.cmd,
            0,
            &[vk::Viewport { x: 0.0, y: 0.0, width: tw as f32, height: th as f32, min_depth: 0.0, max_depth: 1.0 }],
        );
        self.dev.cmd_set_scissor(f.cmd, 0, &[rect2d(clip)]);
        self.dev.cmd_bind_vertex_buffers(f.cmd, 0, &[f.insts_buf.buf], &[0]);
    }

    unsafe fn end_pass(&self) {
        self.dev.cmd_end_render_pass(self.frames[self.frame_idx].cmd);
    }

    /// Blurs the target under one Backdrop instance and draws the material over it. Called with
    /// no render pass open; leaves none open.
    unsafe fn backdrop(&mut self, target: Target, clip: Rect, i: &Inst) {
        let Some((fb, img, tw, th)) = self.target(target) else { return };
        let (rect, levels, extent) = gpu::backdrop_of(i);
        let region = backdrop_region(rect, extent, clip.intersect(&Rect::new(0, 0, tw, th)));
        if region.is_empty() {
            return;
        }
        let levels = levels.min(6);
        let (sizes_arr, sizes_len) = kawase_sizes(region.w, region.h, levels);
        let sizes = &sizes_arr[..sizes_len];
        for (k, &(w, h)) in sizes.iter().enumerate() {
            // Same reuse rule as the canvas: a chain grown for a large window is let go when the
            // window shrinks to under half of it.
            if !self.blur.get(k).is_some_and(|t| fits(t, w, h)) {
                let Some(t) = self.rt(w, h) else { return };
                if k < self.blur.len() {
                    let old = std::mem::replace(&mut self.blur[k], t);
                    self.retire_image(old);
                } else {
                    self.blur.push(t);
                }
            }
        }
        // Ring room was reserved by `draw` (BACKDROP_ROOM): submitting here would recycle the
        // instances the rest of this draw still refers to.
        let cmd = self.frames[self.frame_idx].cmd;
        let mut barriers = std::mem::take(&mut self.barriers);
        barriers.clear();
        let (mut ss, mut ds) = (vk::PipelineStageFlags::empty(), vk::PipelineStageFlags::empty());
        match target {
            Target::Canvas => {
                push_transition(
                    &mut self.canvas,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    &mut ss,
                    &mut ds,
                    &mut barriers,
                );
            }
            Target::Layer(id) => {
                if let Some(t) = self.layers.get_mut(&id) {
                    push_transition(t, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, &mut ss, &mut ds, &mut barriers);
                }
            }
        }
        push_transition(&mut self.blur[0], vk::ImageLayout::TRANSFER_DST_OPTIMAL, &mut ss, &mut ds, &mut barriers);
        flush_barriers(&self.dev, cmd, ss, ds, &barriers);
        let copy = vk::ImageCopy {
            src_subresource: LAYERS,
            src_offset: vk::Offset3D { x: region.x, y: region.y, z: 0 },
            dst_subresource: LAYERS,
            dst_offset: vk::Offset3D::default(),
            extent: vk::Extent3D { width: region.w as u32, height: region.h as u32, depth: 1 },
        };
        self.dev.cmd_copy_image(
            cmd,
            img,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            self.blur[0].img,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &[copy],
        );
        let dummy_view = self.dummy.view;
        for (from, to, up) in kawase_passes(levels) {
            let (w, h) = sizes[to];
            let kind = if up { gpu::K_UP } else { gpu::K_DOWN };
            barriers.clear();
            ss = vk::PipelineStageFlags::empty();
            ds = vk::PipelineStageFlags::empty();
            push_transition(
                &mut self.blur[from],
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                &mut ss,
                &mut ds,
                &mut barriers,
            );
            push_transition(
                &mut self.blur[to],
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                &mut ss,
                &mut ds,
                &mut barriers,
            );
            flush_barriers(&self.dev, cmd, ss, ds, &barriers);
            let first = self.push_insts(&[gpu::kawase_pass(sizes, from, to)]);
            let ubo = self.push_globals([w as f32, h as f32, 0.0, 0.0]);
            let from_view = self.blur[from].view;
            let to_fb = self.blur[to].fb;
            let Some(set) = self.set(from_view, dummy_view) else {
                self.barriers = barriers;
                return;
            };
            self.begin_pass(to_fb, w, h, Rect::new(0, 0, w, h));
            self.dev.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipes[kind as usize]);
            self.dev.cmd_bind_descriptor_sets(cmd, vk::PipelineBindPoint::GRAPHICS, self.pl, 0, &[set], &[ubo]);
            self.dev.cmd_draw(cmd, 4, 1, 0, first);
            self.end_pass();
        }
        barriers.clear();
        ss = vk::PipelineStageFlags::empty();
        ds = vk::PipelineStageFlags::empty();
        push_transition(&mut self.blur[0], vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, &mut ss, &mut ds, &mut barriers);
        match target {
            Target::Canvas => {
                push_transition(
                    &mut self.canvas,
                    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    &mut ss,
                    &mut ds,
                    &mut barriers,
                );
            }
            Target::Layer(id) => {
                if let Some(t) = self.layers.get_mut(&id) {
                    push_transition(t, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, &mut ss, &mut ds, &mut barriers);
                }
            }
        }
        flush_barriers(&self.dev, cmd, ss, ds, &barriers);
        self.barriers = barriers;
        let first = self.push_insts(std::slice::from_ref(i));
        let ubo = self.push_globals([tw as f32, th as f32, region.x as f32, region.y as f32]);
        let blur0_view = self.blur[0].view;
        let Some(set) = self.set(blur0_view, dummy_view) else { return };
        self.begin_pass(fb, tw, th, clip);
        self.dev.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipes[gpu::K_BACKDROP as usize]);
        self.dev.cmd_bind_descriptor_sets(cmd, vk::PipelineBindPoint::GRAPHICS, self.pl, 0, &[set], &[ubo]);
        self.dev.cmd_draw(cmd, 4, 1, 0, first);
        self.end_pass();
    }

    /// Acquire, copy exactly what this swap chain image is missing, present.
    unsafe fn present_window(&mut self, damage: &[Rect]) {
        let (cw, ch) = (self.cw, self.ch);
        let frame_idx = self.frame_idx;
        if !self.frames[frame_idx].recording {
            // Ensure this slot's previous submit completed before reusing its acquire semaphore.
            self.retire_frame(frame_idx);
        }
        let Some(ws) = self.wsi.as_mut() else { return };
        if ws.stale && (self.make_swapchain(cw, ch).is_err() || self.wsi.as_ref().is_none_or(|w| w.stale)) {
            self.submit(None, None);
            return;
        }
        let Some(ws) = self.wsi.as_mut() else { return };
        for p in ws.pending.iter_mut().flatten() {
            for r in damage {
                p.add(*r);
            }
        }
        let acquire = ws.acquire[frame_idx];
        let idx = match ws.sc_d.acquire_next_image(ws.sc, 1_000_000_000, acquire, vk::Fence::null()) {
            Ok((i, suboptimal)) => {
                if suboptimal {
                    ws.stale = true;
                }
                i as usize
            }
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) | Err(vk::Result::SUBOPTIMAL_KHR) => {
                ws.stale = true;
                self.submit(None, None);
                return;
            }
            Err(vk::Result::ERROR_DEVICE_LOST) => {
                self.lost = true;
                return;
            }
            Err(_) => {
                self.submit(None, None);
                return;
            }
        };
        let full = Rect::new(0, 0, cw.min(ws.extent.0).min(self.canvas.w), ch.min(ws.extent.1).min(self.canvas.h));
        self.present_rects.clear();
        let fresh = match ws.pending[idx].as_mut() {
            Some(d) => {
                for &r in d.as_slice() {
                    let r = r.intersect(&full);
                    if !r.is_empty() {
                        self.present_rects.push(r);
                    }
                }
                d.clear();
                false
            }
            None => {
                if !full.is_empty() {
                    self.present_rects.push(full);
                }
                ws.pending[idx] = Some(Damage::default());
                true
            }
        };
        let (img, done, format, sc) = (ws.images[idx], ws.done[idx], ws.format, ws.sc);
        self.begin();
        let cmd = self.frames[self.frame_idx].cmd;
        let mut barriers = std::mem::take(&mut self.barriers);
        barriers.clear();
        let mut ss = vk::PipelineStageFlags::TRANSFER;
        let mut ds = vk::PipelineStageFlags::TRANSFER;
        barriers.push(
            vk::ImageMemoryBarrier::default()
                .old_layout(if fresh { vk::ImageLayout::UNDEFINED } else { vk::ImageLayout::PRESENT_SRC_KHR })
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(img)
                .subresource_range(RANGE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE),
        );
        if !self.present_rects.is_empty() {
            push_transition(&mut self.canvas, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, &mut ss, &mut ds, &mut barriers);
        }
        flush_barriers(&self.dev, cmd, ss, ds, &barriers);
        self.barriers = barriers;
        if !self.present_rects.is_empty() {
            if format == FMT {
                self.present_copies.clear();
                self.present_copies.extend(self.present_rects.iter().map(|r| vk::ImageCopy {
                    src_subresource: LAYERS,
                    src_offset: vk::Offset3D { x: r.x, y: r.y, z: 0 },
                    dst_subresource: LAYERS,
                    dst_offset: vk::Offset3D { x: r.x, y: r.y, z: 0 },
                    extent: vk::Extent3D { width: r.w as u32, height: r.h as u32, depth: 1 },
                }));
                self.dev.cmd_copy_image(
                    cmd,
                    self.canvas.img,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    img,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &self.present_copies,
                );
            } else {
                // BGRA swap chain: a 1:1 nearest blit swizzles the channels.
                self.present_blits.clear();
                self.present_blits.extend(self.present_rects.iter().map(|r| {
                    let o = [vk::Offset3D { x: r.x, y: r.y, z: 0 }, vk::Offset3D { x: r.r(), y: r.b(), z: 1 }];
                    vk::ImageBlit { src_subresource: LAYERS, src_offsets: o, dst_subresource: LAYERS, dst_offsets: o }
                }));
                self.dev.cmd_blit_image(
                    cmd,
                    self.canvas.img,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    img,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &self.present_blits,
                    vk::Filter::NEAREST,
                );
            }
        }
        let to_present = vk::ImageMemoryBarrier::default()
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(img)
            .subresource_range(RANGE)
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE);
        self.dev.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[to_present],
        );
        self.submit(Some(acquire), Some(done));
        if self.lost {
            return;
        }
        let Some(ws) = self.wsi.as_mut() else { return };
        let scs = [sc];
        let idxs = [idx as u32];
        let sigs = [done];
        match ws.sc_d.queue_present(
            self.queue,
            &vk::PresentInfoKHR::default().wait_semaphores(&sigs).swapchains(&scs).image_indices(&idxs),
        ) {
            Ok(false) => {}
            Ok(true) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => ws.stale = true,
            Err(vk::Result::ERROR_DEVICE_LOST) => self.lost = true,
            Err(_) => {}
        }
    }

    /// `n` bytes of upload space for this frame; `None` (and the device lost) when a buffer for
    /// it cannot be had.
    unsafe fn stage(&mut self, n: usize) -> Option<(vk::Buffer, *mut u8, u64)> {
        let f = &mut self.frames[self.frame_idx];
        if f.staging_used + n <= f.staging.cap {
            let off = f.staging_used;
            f.staging_used = (off + n + 15) & !15;
            return Some((f.staging.buf, f.staging.ptr.add(off), off as u64));
        }
        // Larger than what is left: a one-frame buffer, freed when this frame retires.
        let Ok(b) = new_buffer(&self.dev, &self.mem_props, &self.alloc, n, vk::BufferUsageFlags::TRANSFER_SRC) else {
            self.lost = true;
            return None;
        };
        let r = (b.buf, b.ptr, 0);
        f.dead_bufs.push(b);
        Some(r)
    }
}

impl Backend for Vulkan {
    fn name(&self) -> &'static str {
        "vk"
    }
    fn resize(&mut self, w: i32, h: i32) {
        if !fits(&self.canvas, w, h) {
            if let Some(c) = self.rt(w, h) {
                let old = std::mem::replace(&mut self.canvas, c);
                self.retire_image(old);
            }
        }
        self.cw = w;
        self.ch = h;
        if let Some(ws) = self.wsi.as_mut() {
            if surface_fit(ws.extent, (w, h)) != ws.extent {
                ws.stale = true;
            }
        }
    }
    fn atlas_size(&self) -> i32 {
        crate::text::ATLAS
    }
    fn upload_atlas(&mut self, r: Rect, atlas: &[u8], aw: i32) {
        // Each of `r`'s rows is read from `atlas` (`aw` pixels a row): they must lie inside it.
        if !atlas_rows_fit(r, aw, atlas.len()) {
            return;
        }
        // SAFETY: the module contract; `stage` gives `r.area()` writable bytes and each row copy
        // writes `r.w` of them at its own row, reading `r.w` bytes inside `atlas` (checked above).
        unsafe {
            self.begin();
            let Some((buf, p, off)) = self.stage(r.area() as usize) else { return };
            for y in 0..r.h {
                let s = ((r.y + y) * aw + r.x) as usize;
                std::ptr::copy_nonoverlapping(atlas[s..].as_ptr(), p.add((y * r.w) as usize), r.w as usize);
            }
            let reg = vk::BufferImageCopy {
                buffer_offset: off,
                buffer_row_length: 0,
                buffer_image_height: 0,
                image_subresource: LAYERS,
                image_offset: vk::Offset3D { x: r.x, y: r.y, z: 0 },
                image_extent: vk::Extent3D { width: r.w as u32, height: r.h as u32, depth: 1 },
            };
            transition_img(
                &self.dev,
                self.frames[self.frame_idx].cmd,
                &mut self.atlas,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            );
            self.dev.cmd_copy_buffer_to_image(
                self.frames[self.frame_idx].cmd,
                buf,
                self.atlas.img,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[reg],
            );
            transition_img(
                &self.dev,
                self.frames[self.frame_idx].cmd,
                &mut self.atlas,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            );
        }
    }
    fn upload_slug(&mut self, y0: i32, y1: i32, data: &[[f32; 4]], width: i32) {
        use crate::render::slug::{SLUG_TEX_H, SLUG_TEX_W};
        const CHUNK_ROWS: i32 = 64;
        if width != SLUG_TEX_W || y0 < 0 || y1 <= y0 || y1 > SLUG_TEX_H {
            return;
        }
        let end = (y1 as usize).saturating_mul(SLUG_TEX_W as usize);
        if end > data.len() {
            return;
        }
        // SAFETY: the module contract; `y0..y1` lies within `[0, SLUG_TEX_H]` and `data` holds
        // at least `y1 * SLUG_TEX_W` texels (checked above); each chunk copies `rows * SLUG_TEX_W`
        // `[f32; 4]` texels (16 bytes each) into `bytes` writable staging bytes from `stage`, and
        // `stage` aligns `off` to 16 bytes as required for `R32G32B32A32_SFLOAT`.
        unsafe {
            if self.slug.img == vk::Image::null() {
                let Ok(img) = self.image(SLUG_TEX_W, SLUG_TEX_H, vk::Format::R32G32B32A32_SFLOAT, false) else {
                    return;
                };
                self.slug = img;
                for f in &mut self.frames {
                    f.dead_sets.extend(f.set_cache.drain().map(|(_, s)| s));
                }
            }
            self.begin();
            let cmd = self.frames[self.frame_idx].cmd;
            transition_img(&self.dev, cmd, &mut self.slug, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
            let mut cy0 = y0;
            while cy0 < y1 {
                let cy1 = (cy0 + CHUNK_ROWS).min(y1);
                let rows = cy1 - cy0;
                let start = (cy0 as usize) * (SLUG_TEX_W as usize);
                let bytes = (rows as usize) * (SLUG_TEX_W as usize) * std::mem::size_of::<[f32; 4]>();
                let Some((buf, p, off)) = self.stage(bytes) else {
                    break;
                };
                std::ptr::copy_nonoverlapping(data[start..].as_ptr().cast::<u8>(), p, bytes);
                let reg = vk::BufferImageCopy {
                    buffer_offset: off,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: LAYERS,
                    image_offset: vk::Offset3D { x: 0, y: cy0, z: 0 },
                    image_extent: vk::Extent3D { width: SLUG_TEX_W as u32, height: rows as u32, depth: 1 },
                };
                self.dev.cmd_copy_buffer_to_image(
                    cmd,
                    buf,
                    self.slug.img,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[reg],
                );
                cy0 = cy1;
            }
            transition_img(&self.dev, cmd, &mut self.slug, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        }
    }
    fn layer_alloc(&mut self, id: u32, w: i32, h: i32) {
        if self.layers.get(&id).is_some_and(|t| fits(t, w, h)) {
            return;
        }
        if let Some(t) = self.rt(w, h) {
            if let Some(old) = self.layers.insert(id, t) {
                self.retire_image(old);
            }
        }
    }
    fn layer_free(&mut self, id: u32) {
        if let Some(old) = self.layers.remove(&id) {
            self.retire_image(old);
        }
    }
    fn image_upload(&mut self, id: u32, w: i32, h: i32, rgba: &[u8]) {
        let (w, h) = (w.max(1), h.max(1));
        let n = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        // SAFETY: the module contract; `stage(n)` gives `n` writable bytes and at most `n` are
        // copied from `rgba` (with any remaining tail zeroed), never reading past `rgba`.
        unsafe {
            let Ok(mut img) = self.image(w, h, FMT, false) else {
                self.lost = true;
                return;
            };
            self.begin();
            let Some((buf, p, off)) = self.stage(n) else {
                self.destroy(&img);
                return;
            };
            let copied = n.min(rgba.len());
            std::ptr::copy_nonoverlapping(rgba.as_ptr(), p, copied);
            if copied < n {
                std::ptr::write_bytes(p.add(copied), 0, n - copied);
            }
            let reg = vk::BufferImageCopy {
                buffer_offset: off,
                buffer_row_length: 0,
                buffer_image_height: 0,
                image_subresource: LAYERS,
                image_offset: vk::Offset3D::default(),
                image_extent: vk::Extent3D { width: w as u32, height: h as u32, depth: 1 },
            };
            let cmd = self.frames[self.frame_idx].cmd;
            transition_img(&self.dev, cmd, &mut img, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
            self.dev.cmd_copy_buffer_to_image(cmd, buf, img.img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[reg]);
            transition_img(&self.dev, cmd, &mut img, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
            if let Some(old) = self.images.insert(id, img) {
                self.retire_image(old);
            }
        }
    }
    fn image_make(&mut self, img: &crate::image::ImageHandle, wake: Option<&Wake>) {
        let (id, w, h) = (img.id(), img.width(), img.height());
        if let Some(wake) = wake.filter(|_| make_apart(w, h)) {
            if self.maker.is_none() {
                self.maker = Maker::start(&self.dev, self.mem_props, self.alloc.clone());
            }
            if let Some(m) = &mut self.maker {
                let gen = m.next_gen;
                m.next_gen = m.next_gen.wrapping_add(1).max(1);
                if m.jobs.as_ref().is_some_and(|j| j.send((img.clone(), gen, wake.clone())).is_ok()) {
                    m.making.insert(id, gen);
                    return;
                }
            }
        }
        self.image_upload(id, w, h, img.pixels());
    }
    fn images_made(&mut self, made: &mut Vec<u32>) {
        let Some(m) = &mut self.maker else { return };
        let mut came = Vec::new();
        while let Ok((id, gen, t)) = m.done.try_recv() {
            if m.making.get(&id).copied() == Some(gen) {
                m.making.remove(&id);
                if let Some(t) = t {
                    came.push((id, t));
                }
            } else if let Some(t) = t {
                // Stale or freed before it came: never used by the GPU, gone at once.
                // SAFETY: the module contract; the maker made both with this device.
                unsafe {
                    destroy_image(&self.dev, &self.alloc, &t.img);
                    free_buffer(&self.dev, &self.alloc, &t.staging);
                }
            }
        }
        if came.is_empty() {
            return;
        }
        // SAFETY: the module contract; each copy reads its staging buffer's `w * h * 4` bytes
        // (the maker filled them) into the image in TRANSFER_DST_OPTIMAL and transitions all of
        // them to SHADER_READ_ONLY_OPTIMAL; staging buffers are freed when this frame retires.
        unsafe {
            self.begin();
            let cmd = self.frames[self.frame_idx].cmd;
            let mut barriers = std::mem::take(&mut self.barriers);
            barriers.clear();
            let (mut ss, mut ds) = (vk::PipelineStageFlags::empty(), vk::PipelineStageFlags::empty());
            for (_, item) in &mut came {
                push_transition(&mut item.img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &mut ss, &mut ds, &mut barriers);
            }
            flush_barriers(&self.dev, cmd, ss, ds, &barriers);
            for (_, item) in &came {
                let reg = vk::BufferImageCopy {
                    buffer_offset: 0,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: LAYERS,
                    image_offset: vk::Offset3D::default(),
                    image_extent: vk::Extent3D { width: item.img.w as u32, height: item.img.h as u32, depth: 1 },
                };
                self.dev.cmd_copy_buffer_to_image(
                    cmd,
                    item.staging.buf,
                    item.img.img,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[reg],
                );
            }
            barriers.clear();
            ss = vk::PipelineStageFlags::empty();
            ds = vk::PipelineStageFlags::empty();
            for (_, item) in &mut came {
                push_transition(
                    &mut item.img,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    &mut ss,
                    &mut ds,
                    &mut barriers,
                );
            }
            flush_barriers(&self.dev, cmd, ss, ds, &barriers);
            self.barriers = barriers;
        }
        for (id, Made { img, staging }) in came {
            self.frames[self.frame_idx].dead_bufs.push(staging);
            if let Some(old) = self.images.insert(id, img) {
                self.retire_image(old);
            }
            made.push(id);
        }
    }
    fn image_free(&mut self, id: u32) {
        if let Some(m) = &mut self.maker {
            m.making.remove(&id);
        }
        if let Some(old) = self.images.remove(&id) {
            self.retire_image(old);
        }
    }
    fn draw(&mut self, target: Target, clip: Rect, off: (i32, i32), clear: Color, draws: &[Draw]) {
        for (k, p) in crate::image::effect::added_since(&mut self.effects) {
            // SAFETY: the module contract; the render passes and layout are this device's.
            match unsafe { Self::pipelines(&self.dev, self.rp, self.pl, false, Some((k, p))) } {
                Ok(ps) => self.pipes.extend(ps),
                Err(e) => {
                    // The app's program does not compile here: its draws are skipped (a null
                    // pipeline), the rest of the frame is drawn.
                    eprintln!("novaui[vk] image effect {k} pipeline: {e}");
                    self.pipes.push(vk::Pipeline::null());
                }
            }
            // SAFETY: the module contract; the depth render pass and layout are this device's.
            match unsafe { Self::pipelines(&self.dev, self.rp_depth, self.pl, true, Some((k, p))) } {
                Ok(ps) => self.pipes_depth.extend(ps),
                Err(e) => {
                    eprintln!("novaui[vk] image effect {k} depth pipeline: {e}");
                    self.pipes_depth.push(vk::Pipeline::null());
                }
            }
        }
        let Some((fb, _, tw, th)) = self.target(target) else { return };
        let clip = clip.intersect(&Rect::new(0, 0, tw, th));
        if clip.is_empty() {
            return;
        }
        let clear = target.clear(clear);
        let mut insts = std::mem::take(&mut self.insts);
        let mut batches = std::mem::take(&mut self.batches);
        gpu::encode(clear, clip, off, draws, true, &mut insts, &mut batches);
        let self_layer = match target {
            Target::Canvas => None,
            Target::Layer(id) => Some(TexRef::Layer(id)),
        };
        // SAFETY: the module contract; `ensure_room` makes the frame's rings hold every instance,
        // descriptor set and uniform this draw and its materials push (or the draw is dropped),
        // so each push writes inside its mapped buffer.
        unsafe {
            let backdrops = batches.iter().filter(|b| b.kind == gpu::K_BACKDROP).count();
            if !self.ensure_room(
                insts.len() + backdrops * BACKDROP_ROOM,
                (batches.len() + backdrops * BACKDROP_ROOM) as u32,
                1 + backdrops * BACKDROP_ROOM,
            ) {
                self.insts = insts;
                self.batches = batches;
                return;
            }
            let base = self.push_insts(&insts);
            let ubo = self.push_globals([tw as f32, th as f32, 0.0, 0.0]);
            let mut idx = 0;
            while idx < batches.len() {
                if batches[idx].kind == gpu::K_BACKDROP {
                    let i = insts[batches[idx].first as usize];
                    self.backdrop(target, clip, &i);
                    idx += 1;
                    if self.lost {
                        break;
                    }
                    continue;
                }
                let mut seg_end = idx + 1;
                let mut use_depth = batches[idx].depth != DepthMode::Off;
                while seg_end < batches.len() && batches[seg_end].kind != gpu::K_BACKDROP {
                    if batches[seg_end].clear_depth && use_depth {
                        break;
                    }
                    use_depth |= batches[seg_end].depth != DepthMode::Off;
                    seg_end += 1;
                }
                let seg = &batches[idx..seg_end];
                idx = seg_end;

                // Pre-scan the render-pass segment outside the pass: batch every sampled texture
                // and target layout transition into a single `cmd_pipeline_barrier`.
                let mut barriers = std::mem::take(&mut self.barriers);
                barriers.clear();
                let (mut ss, mut ds) = (vk::PipelineStageFlags::empty(), vk::PipelineStageFlags::empty());
                let mut any_drawable = false;
                for b in seg {
                    if self_layer.is_some_and(|s| b.tex.0 == s || b.tex.1 == s) {
                        continue;
                    }
                    if !gpu::drawable(b.tex, |t| self.view(t).is_some()) {
                        continue;
                    }
                    let pipes = if use_depth { &self.pipes_depth } else { &self.pipes };
                    if pipes.get(b.kind as usize).copied().unwrap_or(vk::Pipeline::null()) == vk::Pipeline::null() {
                        continue;
                    }
                    any_drawable = true;
                    for tex in [b.tex.0, b.tex.1] {
                        match tex {
                            TexRef::None => {}
                            TexRef::Layer(id) => {
                                if let Some(t) = self.layers.get_mut(&id) {
                                    push_transition(
                                        t,
                                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                                        &mut ss,
                                        &mut ds,
                                        &mut barriers,
                                    );
                                }
                            }
                            TexRef::Image(id) | TexRef::ImageHdr(id) => {
                                if let Some(t) = self.images.get_mut(&id) {
                                    push_transition(
                                        t,
                                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                                        &mut ss,
                                        &mut ds,
                                        &mut barriers,
                                    );
                                }
                            }
                        }
                    }
                }
                if !any_drawable {
                    self.barriers = barriers;
                    continue;
                }

                let fb_depth = if use_depth {
                    let Some(depth_view) = self.ensure_depth(tw, th) else {
                        self.barriers = barriers;
                        break;
                    };
                    let Some(fb_d) = self.target_fb_depth(target, depth_view) else {
                        self.barriers = barriers;
                        break;
                    };
                    Some(fb_d)
                } else {
                    None
                };
                match target {
                    Target::Canvas => {
                        push_transition(
                            &mut self.canvas,
                            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                            &mut ss,
                            &mut ds,
                            &mut barriers,
                        );
                    }
                    Target::Layer(id) => {
                        if let Some(t) = self.layers.get_mut(&id) {
                            push_transition(
                                t,
                                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                                &mut ss,
                                &mut ds,
                                &mut barriers,
                            );
                        }
                    }
                }
                let cmd = self.frames[self.frame_idx].cmd;
                flush_barriers(&self.dev, cmd, ss, ds, &barriers);
                self.barriers = barriers;
                if let Some(fb_d) = fb_depth {
                    self.begin_pass_depth(fb_d, tw, th, clip);
                } else {
                    self.begin_pass(fb, tw, th, clip);
                }
                let mut bound: Option<(TexRef, TexRef)> = None;
                let mut bound_pipe = vk::Pipeline::null();
                for b in seg {
                    if self_layer.is_some_and(|s| b.tex.0 == s || b.tex.1 == s) {
                        continue;
                    }
                    if !gpu::drawable(b.tex, |t| self.view(t).is_some()) {
                        continue;
                    }
                    let (Some(a), Some(bb)) = (self.view(b.tex.0), self.view(b.tex.1)) else { continue };
                    let pipes = if use_depth { &self.pipes_depth } else { &self.pipes };
                    let pipe = pipes.get(b.kind as usize).copied().unwrap_or(vk::Pipeline::null());
                    if pipe == vk::Pipeline::null() {
                        continue;
                    }
                    if bound != Some(b.tex) {
                        let Some(set) = self.set(a, bb) else {
                            if self.lost {
                                break;
                            }
                            continue;
                        };
                        self.dev.cmd_bind_descriptor_sets(
                            cmd,
                            vk::PipelineBindPoint::GRAPHICS,
                            self.pl,
                            0,
                            &[set],
                            &[ubo],
                        );
                        bound = Some(b.tex);
                    }
                    if pipe != bound_pipe {
                        self.dev.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipe);
                        bound_pipe = pipe;
                    }
                    self.dev.cmd_draw(cmd, 4, b.count, 0, base + b.first);
                }
                self.end_pass();
                if self.lost {
                    break;
                }
            }
        }
        self.insts = insts;
        self.batches = batches;
    }
    fn trim(&mut self) {
        if let Some(d) = self.depth.take() {
            if !gpu::fits((d.w, d.h), self.cw, self.ch) {
                self.retire_depth_fbs();
                self.frames[self.frame_idx].dead_depths.push(d);
            } else {
                self.depth = Some(d);
            }
        }
        if !self.blur.is_empty() {
            let blur = std::mem::take(&mut self.blur);
            for img in blur {
                self.retire_image(img);
            }
        }
        // SAFETY: the module contract; `reap_dead` checks that no command buffer is recording or
        // in flight before destroying retired resources.
        unsafe { self.reap_dead() };
    }
    fn release_pools(&mut self) {
        // SAFETY: the module contract; `reap_dead` checks GPU idleness.
        unsafe { self.reap_dead() };
    }
    fn present(&mut self, damage: &[Rect]) {
        // SAFETY: the module contract.
        unsafe {
            if self.wsi.is_some() {
                self.present_window(damage);
            } else {
                self.submit(None, None);
            }
        }
    }
    fn end_frame(&mut self) {
        // Resource-only turns (uploads, frees) still go to the GPU, so retired memory is freed.
        if self.frames[self.frame_idx].recording {
            // SAFETY: the module contract; a command buffer is being recorded.
            unsafe { self.submit(None, None) };
        } else {
            // SAFETY: the module contract; `reap_dead` checks GPU idleness.
            unsafe { self.reap_dead() };
        }
    }
    fn wait_frame(&mut self) {
        // SAFETY: the module contract.
        unsafe { self.retire_frame(self.frame_idx) };
    }
    fn frame_ready(&mut self) -> bool {
        let f = &self.frames[self.frame_idx];
        // SAFETY: the module contract; the fence is this device's.
        !f.in_flight || unsafe { self.dev.get_fence_status(f.fence).unwrap_or(true) }
    }
    fn finish(&mut self) {
        // SAFETY: the module contract.
        unsafe { self.flush_wait() };
    }
    fn adapter(&self) -> String {
        self.adapter.clone()
    }
    fn lost(&self) -> bool {
        self.lost
    }
    #[cfg(test)]
    fn resources(&self) -> Option<BackendResources> {
        let b = |i: &Img| i.w as u64 * i.h as u64 * 4;
        let image_bytes = self.images.values().map(b).sum::<u64>();
        let atlas_bytes = self.atlas.w as u64 * self.atlas.h as u64;
        let canvas_bytes = b(&self.canvas);
        let layer_bytes = self.layers.values().map(b).sum::<u64>();
        let scratch_bytes = self.blur.iter().map(b).sum::<u64>();
        Some(BackendResources {
            texture_bytes: atlas_bytes + canvas_bytes + layer_bytes + image_bytes + scratch_bytes,
            canvas_bytes,
            atlas_bytes,
            layer_bytes,
            image_bytes,
            scratch_bytes,
        })
    }
    fn readback(&mut self) -> Vec<u32> {
        let (w, h) = (self.cw, self.ch);
        if w <= 0 || h <= 0 {
            return Vec::new();
        }
        let px_count = (w as usize).saturating_mul(h as usize);
        if w > self.canvas.w || h > self.canvas.h {
            return vec![0; px_count];
        }
        let n = px_count.saturating_mul(4);
        // SAFETY: the module contract; the buffer is host-visible, `n` bytes, mapped at `ptr`, and
        // read only after `flush_wait` has seen the copy into it complete.
        unsafe {
            let Ok(buf) = self.buffer(n, vk::BufferUsageFlags::TRANSFER_DST) else { return vec![0; px_count] };
            self.begin();
            let cmd = self.frames[self.frame_idx].cmd;
            transition_img(&self.dev, cmd, &mut self.canvas, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
            let reg = vk::BufferImageCopy {
                buffer_offset: 0,
                buffer_row_length: 0,
                buffer_image_height: 0,
                image_subresource: LAYERS,
                image_offset: vk::Offset3D::default(),
                image_extent: vk::Extent3D { width: w as u32, height: h as u32, depth: 1 },
            };
            self.dev.cmd_copy_image_to_buffer(
                cmd,
                self.canvas.img,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                buf.buf,
                &[reg],
            );
            let barrier = vk::BufferMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .buffer(buf.buf)
                .offset(0)
                .size(vk::WHOLE_SIZE);
            self.dev.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[],
                &[barrier],
                &[],
            );
            self.flush_wait();
            let px = std::slice::from_raw_parts(buf.ptr, n);
            let out = px.chunks_exact(4).map(argb_of_rgba8).collect();
            self.free_buf(&buf);
            out
        }
    }
}

impl Drop for Vulkan {
    fn drop(&mut self) {
        // SAFETY: the module contract; recording is ended and the device idle before anything is
        // destroyed, children before the device, the device before the instance.
        unsafe {
            for f in &mut self.frames {
                if f.recording {
                    let _ = self.dev.end_command_buffer(f.cmd);
                    f.recording = false;
                }
            }
            self.retire_all();
            let _ = self.dev.device_wait_idle();
            // The maker's thread uses the device: it ends before anything goes, and what it made
            // and nobody took goes with the rest.
            if let Some(mut m) = self.maker.take() {
                m.jobs = None;
                if let Some(t) = m.thread.take() {
                    let _ = t.join();
                }
                for (_, _, made) in m.done.try_iter() {
                    if let Some(made) = made {
                        self.destroy(&made.img);
                        self.free_buf(&made.staging);
                    }
                }
            }
            for (_, l) in std::mem::take(&mut self.layers) {
                self.destroy(&l);
            }
            for (_, i) in std::mem::take(&mut self.images) {
                self.destroy(&i);
            }
            for b in std::mem::take(&mut self.blur) {
                self.destroy(&b);
            }
            self.destroy(&self.canvas);
            self.destroy(&self.atlas);
            self.destroy(&self.slug);
            self.destroy(&self.dummy);
            if let Some(d) = self.depth.take() {
                destroy_depth_image(&self.dev, &self.alloc, &d);
            }
            for fi in 0..FRAMES_IN_FLIGHT {
                self.drain_frame_dead(fi);
            }
            for f in &self.frames {
                for b in [&f.ubo, &f.insts_buf, &f.staging] {
                    self.free_buf(b);
                }
            }
            for &p in self.pipes.iter().chain(self.pipes_depth.iter()) {
                if p != vk::Pipeline::null() {
                    self.dev.destroy_pipeline(p, None);
                }
            }
            self.dev.destroy_pipeline_layout(self.pl, None);
            self.dev.destroy_descriptor_set_layout(self.dsl, None);
            self.dev.destroy_descriptor_pool(self.dpool, None);
            self.dev.destroy_sampler(self.sampler, None);
            self.dev.destroy_render_pass(self.rp_depth, None);
            self.dev.destroy_render_pass(self.rp, None);
            for f in &self.frames {
                self.dev.destroy_fence(f.fence, None);
            }
            self.dev.destroy_command_pool(self.pool, None);
            if let Some(ws) = self.wsi.take() {
                ws.sc_d.destroy_swapchain(ws.sc, None);
                for acq in ws.acquire {
                    self.dev.destroy_semaphore(acq, None);
                }
                for s in ws.done {
                    self.dev.destroy_semaphore(s, None);
                }
            }
            self.alloc.lock().unwrap_or_else(|e| e.into_inner()).destroy_all(&self.dev);
            self.dev.destroy_device(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::slug::{push_cubic_as_quads, QuadCurve, SlugAtlas, SLUG_TEX_W};
    use crate::render::software::Software;

    fn assert_matches_sw(label: &str, w: i32, gpu_px: &[u32], sw_px: &[u32]) {
        assert_eq!(gpu_px.len(), sw_px.len());
        let mut max_diff = 0u32;
        let mut worst = (0, 0, 0u32, 0u32);
        for (idx, (&g, &s_px)) in gpu_px.iter().zip(sw_px).enumerate() {
            for shift in [0, 8, 16, 24] {
                let d = ((g >> shift) & 255).abs_diff((s_px >> shift) & 255);
                if d > max_diff {
                    max_diff = d;
                    worst = (idx as i32 % w, idx as i32 / w, g, s_px);
                }
            }
        }
        assert!(
            max_diff <= 2,
            "{label}: Vulkan vs Software max channel diff {max_diff} at ({}, {}): gpu={:#010x} sw={:#010x}",
            worst.0,
            worst.1,
            worst.2,
            worst.3
        );
    }

    #[test]
    fn slug_gpu_matches_software_reference() {
        let (w, h) = (192, 64);
        let Ok(mut gpu) = Vulkan::new(w, h) else {
            eprintln!("no Vulkan device; skipped");
            return;
        };
        let mut sw = Software::new(w, h);

        let line =
            |a: [f32; 2], b: [f32; 2]| QuadCurve { p0: a, p1: [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])], p2: b };
        let rect_loop = |x0: f32, y0: f32, x1: f32, y1: f32, cw: bool| -> Vec<QuadCurve> {
            if cw {
                vec![
                    line([x0, y0], [x1, y0]),
                    line([x1, y0], [x1, y1]),
                    line([x1, y1], [x0, y1]),
                    line([x0, y1], [x0, y0]),
                ]
            } else {
                vec![
                    line([x0, y0], [x0, y1]),
                    line([x0, y1], [x1, y1]),
                    line([x1, y1], [x1, y0]),
                    line([x1, y0], [x0, y0]),
                ]
            }
        };

        let mut atlas = SlugAtlas::new();
        let mut ring_curves = rect_loop(0.0, 0.0, 100.0, 100.0, true);
        ring_curves.extend(rect_loop(25.0, 25.0, 75.0, 75.0, false));
        let ring = atlas.insert_curves(&ring_curves).expect("ring entry");

        let r = 50.0_f32;
        let k = 0.552_284_8 * r;
        let mut circle_curves = Vec::new();
        push_cubic_as_quads([r, 0.0], [r + k, 0.0], [2.0 * r, r - k], [2.0 * r, r], 0.05, 0, &mut circle_curves);
        push_cubic_as_quads(
            [2.0 * r, r],
            [2.0 * r, r + k],
            [r + k, 2.0 * r],
            [r, 2.0 * r],
            0.05,
            0,
            &mut circle_curves,
        );
        push_cubic_as_quads([r, 2.0 * r], [r - k, 2.0 * r], [0.0, r + k], [0.0, r], 0.05, 0, &mut circle_curves);
        push_cubic_as_quads([0.0, r], [0.0, r - k], [r - k, 0.0], [r, 0.0], 0.05, 0, &mut circle_curves);
        let circle = atlas.insert_curves(&circle_curves).expect("circle entry");

        let (y0, y1) = atlas.take_dirty().expect("dirty slug rows");
        gpu.upload_slug(y0, y1, atlas.data(), SLUG_TEX_W);
        sw.upload_slug(y0, y1, atlas.data(), SLUG_TEX_W);

        let (s, c) = 0.42_f32.sin_cos();
        let sz = 40.0_f32;
        let rot_m = [c * sz, s * sz, -s * sz, c * sz];
        let rot_o = [156.0 - 0.5 * (rot_m[0] + rot_m[2]), 32.0 - 0.5 * (rot_m[1] + rot_m[3])];

        let clip = Rect::new(0, 0, w, h);
        let bg = [0.08, 0.10, 0.14, 1.0];
        let draws = [
            Draw {
                prim: Prim::Slug {
                    o: [8.0, 8.0],
                    m: [48.0, 0.0, 0.0, 48.0],
                    header: ring.header,
                    color: [1.0, 1.0, 1.0, 1.0],
                    lit: [1.0, 1.0, 1.0, 1.0],
                    sweep: 0.0,
                },
                clip,
            },
            Draw {
                prim: Prim::Slug {
                    o: [68.0, 8.0],
                    m: [48.0, 0.0, 0.0, 48.0],
                    header: circle.header,
                    color: [0.25, 0.78, 0.96, 1.0],
                    lit: [0.25, 0.78, 0.96, 1.0],
                    sweep: 0.0,
                },
                clip,
            },
            Draw {
                prim: Prim::Slug {
                    o: rot_o,
                    m: rot_m,
                    header: ring.header,
                    color: [0.25, 0.45, 0.95, 1.0],
                    lit: [1.0, 0.82, 0.15, 1.0],
                    sweep: 0.55,
                },
                clip,
            },
        ];

        gpu.draw(Target::Canvas, clip, (0, 0), bg, &draws);
        sw.draw(Target::Canvas, clip, (0, 0), bg, &draws);
        let gpu_px = gpu.readback();
        let sw_px = sw.readback();
        assert_matches_sw("slug", w, &gpu_px, &sw_px);

        let bg_px = gpu_px[0];
        assert_eq!(gpu_px[(32 * w + 32) as usize], bg_px, "ring center hole must stay empty");
        assert_eq!(gpu_px[(32 * w + 156) as usize], bg_px, "rotated ring hole must stay empty");
    }

    #[test]
    fn early_z_depth_and_backdrop_match_software_reference() {
        let (w, h) = (256, 192);
        let Ok(mut gpu) = Vulkan::new(w, h) else {
            eprintln!("no Vulkan device; skipped");
            return;
        };
        let mut sw = Software::new(w, h);
        let clip = Rect::new(0, 0, w, h);
        let bg = [0.06, 0.07, 0.09, 1.0];

        // 10+ overlapping opaque/rounded/translucent quads + shadow + backdrop split + post-backdrop
        // opaque stack to exercise both depth-enabled segments, D16 Early-Z, and Kawase transitions.
        let mut draws = Vec::new();
        for i in 0..5 {
            draws.push(Draw {
                prim: Prim::Quad {
                    rect: Rect::new(10 + i * 14, 10 + i * 10, 120, 90),
                    radius: if i % 2 == 0 { 0.0 } else { 12.0 },
                    square: 0,
                    fill: [0.15 + i as f32 * 0.12, 0.25, 0.55 - i as f32 * 0.06, 1.0],
                    border: 0.0,
                    border_color: TRANSPARENT,
                },
                clip,
            });
        }
        draws.push(Draw {
            prim: Prim::Shadow {
                rect: Rect::new(40, 32, 160, 100),
                radius: 12.0,
                sigma: 8.0,
                color: [0.0, 0.0, 0.0, 0.55],
                cut: None,
            },
            clip,
        });
        for i in 0..4 {
            draws.push(Draw {
                prim: Prim::Quad {
                    rect: Rect::new(20 + i * 18, 40 + i * 12, 110, 72),
                    radius: 10.0,
                    square: 0,
                    fill: [0.75, 0.35 + i as f32 * 0.1, 0.2, 0.65],
                    border: 1.5,
                    border_color: [1.0, 1.0, 1.0, 0.5],
                },
                clip,
            });
        }
        draws.push(Draw {
            prim: Prim::Backdrop {
                rect: Rect::new(36, 36, 184, 120),
                radius: 14.0,
                levels: 3,
                extent: 24,
                tint: [0.17, 0.17, 0.17, 0.25],
                lum: [0.17, 0.17, 0.17, 0.85],
                opacity: 1.0,
            },
            clip,
        });
        for i in 0..8 {
            draws.push(Draw {
                prim: Prim::Quad {
                    rect: Rect::new(48 + i * 12, 48 + i * 8, 84, 60),
                    radius: if i % 2 == 0 { 0.0 } else { 8.0 },
                    square: 0,
                    fill: [0.2 + i as f32 * 0.08, 0.65 - i as f32 * 0.05, 0.35, 1.0],
                    border: 0.0,
                    border_color: TRANSPARENT,
                },
                clip,
            });
        }

        gpu.draw(Target::Canvas, clip, (0, 0), bg, &draws);
        sw.draw(Target::Canvas, clip, (0, 0), bg, &draws);
        assert_matches_sw("early_z_backdrop", w, &gpu.readback(), &sw.readback());
    }

    #[test]
    fn slab_freelist_aligns_splits_and_coalesces() {
        let mut fl = FreeList::new(1024);
        assert_eq!(fl.alloc(100, 16), Some(0));
        // Next aligned offset after 100 with align 64 is 128 (leaves [100, 128) hole).
        assert_eq!(fl.alloc(256, 64), Some(128));
        assert_eq!(fl.alloc(2000, 16), None);
        // Freeing middle then head coalesces cleanly back to one block [0, 1024).
        fl.dealloc(128, 256);
        fl.dealloc(0, 100);
        assert_eq!(fl.free, vec![(0, 1024)]);
        assert_eq!(fl.alloc(1024, 16), Some(0));
        assert!(fl.free.is_empty());
        fl.dealloc(0, 1024);
        assert_eq!(fl.free, vec![(0, 1024)]);
    }
}
