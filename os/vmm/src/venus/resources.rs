//! Vulkan device objects and host-visible memory (venus-wire.md §§4.3–4.5).
use super::*;
use std::collections::BTreeMap;
use std::ops::Range;

// Keep allocation amplification bounded by the advertised device limits.
pub(super) const MAX_BOUND_SETS: u32 = 4;
pub(super) const SET_LIMITS: [u32; 8] = [64, 48, 8, 16, 4, 64, 0, 0];
pub(super) const DIMENSION: u32 = 16384;

struct Memory {
    handle: Handle,
    size: u64,
    host: Option<SharedBlob>,
}

struct Pool {
    max_sets: u32,
    remaining: HashMap<u32, u32>,
    sets: HashSet<u64>,
}

#[derive(Clone, Copy)]
struct LayoutBinding {
    ty: u32,
    stages: u32,
    immutable: Option<Handle>,
}

type Layout = BTreeMap<u32, LayoutBinding>;

// A write may roll over consecutive bindings of the same kind. The
// executor has one slot per binding, in increasing binding order.
fn descriptor_span(layout: &Layout, first: u32, count: usize, ty: u32)
    -> Result<impl Iterator<Item = (u32, LayoutBinding)> + '_> {
    let start = layout.get(&first).ok_or(Fatal)?;
    ensure(count > 0 && count <= layout.len())?;
    let slots = layout.range(first..).take(count);
    let mut remaining = count;
    for (_, binding) in slots.clone() {
        ensure(binding.ty == ty && binding.stages == start.stages
            && binding.immutable.is_some() == start.immutable.is_some())?;
        remaining -= 1;
    }
    ensure(remaining == 0)?;
    Ok(slots.map(|(&number, &binding)| (number, binding)))
}

struct Set {
    layout: Arc<Layout>,
    entries: HashMap<u32, DescriptorWrite>,
}

#[derive(Default)]
pub(super) struct Resources {
    memory: HashMap<u64, Memory>,
    sizes: HashMap<u64, u64>,
    images: HashMap<u64, ImageCreateInfo>,
    pub shaders: HashMap<u64, Arc<[u32]>>,
    shader_bytes: u64,
    layouts: HashMap<u64, Arc<Layout>>,
    pushes: HashMap<u64, Vec<(u32, Range<u32>)>>,
    pools: HashMap<u64, Pool>,
    sets: HashMap<u64, Set>,
    descriptor_bytes: u64,
}

impl Resources {
    // Report live VkDeviceMemory allocations on this context's one heap.
    // No other VM or native app contributes to the visible usage.
    pub(super) fn heap_usage(&self) -> u64 {
        self.memory.values().fold(0, |used, m| used.saturating_add(m.size))
    }
}

fn usage<T: Copy + std::ops::BitOr<Output = T>>(flags: u32, table: &[(u32, T)]) -> Result<T> {
    let mut remaining = flags;
    let mut value = None;
    for &(flag, target) in table {
        if flags & flag != 0 {
            remaining &= !flag;
            value = Some(value.map_or(target, |old: T| old | target));
        }
    }
    ensure(remaining == 0)?;
    value.ok_or(Fatal)
}

pub(super) fn format(n: u32) -> Result<ImageFormat> {
    match n {
        37 => Ok(ImageFormat::Rgba8),
        44 => Ok(ImageFormat::Bgra8),
        126 => Ok(ImageFormat::D32F),
        _ => Err(Fatal),
    }
}

fn descriptor(ty: u32) -> Result<DescriptorType> {
    match ty {
        0 => Ok(DescriptorType::Sampler),
        1 => Ok(DescriptorType::CombinedImageSampler),
        2 => Ok(DescriptorType::SampledImage),
        6 => Ok(DescriptorType::UniformBuffer),
        7 => Ok(DescriptorType::StorageBuffer),
        8 => Ok(DescriptorType::UniformBufferDynamic),
        9 => Ok(DescriptorType::StorageBufferDynamic),
        _ => Err(Fatal),
    }
}

// ALL and ALL_GRAPHICS include stages which the virtual device cannot run.
fn push_stages(flags: u32) -> Result<u32> {
    const SUPPORTED: u32 = 1 | 16 | 32;
    ensure(flags != 0 && (flags & !SUPPORTED == 0 || matches!(flags, 0x1f | 0x7fff_ffff)))?;
    Ok(flags & SUPPORTED)
}

fn sharing(r: &mut Reader<'_>) -> Result<()> {
    let mode = r.u32()?;
    let count = r.u32()? as usize;
    if mode == 0 { return r.null() }
    ensure(mode == 1)?;
    r.array(count)?;
    for _ in 0..count { ensure(r.u32()? == 0)?; }
    Ok(())
}

impl Vulkan {
    pub(super) fn dynamic_offsets(&self, id: u64) -> Result<usize> {
        let set = self.resources.sets.get(&id).ok_or(Fatal)?;
        Ok(set.layout.values().filter(|b| matches!(b.ty, 8 | 9)).count())
    }

    pub(super) fn check_push(&self, layout_id: u64, stages: u32, offset: u32, size: u32) -> Result<()> {
        let ranges = self.resources.pushes.get(&layout_id).ok_or(Fatal)?;
        let stages = push_stages(stages)?;
        let end = offset.checked_add(size).ok_or(Fatal)?;
        ensure(size != 0 && (offset | size) & 3 == 0)?;
        let mut covered = 0;
        for &(mask, ref range) in ranges {
            if offset < range.end && range.start < end {
                // Every overlapping stage must be updated, and every updated
                // stage must cover every byte. Each stage has at most one range.
                ensure(range.start <= offset && end <= range.end)?;
                covered |= mask;
            }
        }
        ensure(covered == stages)
    }

    pub(super) fn size(&self, id: u64) -> Result<u64> {
        self.resources.sizes.get(&id).copied().ok_or(Fatal)
    }

    pub(super) fn image_info(&self, image: Handle) -> Result<ImageCreateInfo> {
        self.resources.images.get(&image.0).copied().ok_or(Fatal)
    }

    fn allocate(&mut self, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        r.ptr()?;
        let chain = r.chain(5, &[1000384002, 1000127001, 1000072002, 1000060000])?;
        let mut import = None;
        for ty in chain.into_iter().rev() {
            match ty {
                1000384002 => import = Some(r.u32()?),
                1000127001 => {
                    let (image, buffer) = (r.u64()?, r.u64()?);
                    if image != 0 { self.check(image, Kind::Image)?; }
                    if buffer != 0 { self.check(buffer, Kind::Buffer)?; }
                    ensure(image == 0 || buffer == 0)?;
                }
                1000072002 => { r.u32()?; }
                _ => { ensure(r.u32()? <= 1 && r.u32()? <= 1)?; }
            }
        }
        let size = r.u64()?;
        let place = match r.u32()? {
            0 => Placement::HostVisible,
            1 if import.is_none() => Placement::Device,
            _ => return Err(Fatal),
        };
        let id = r.output()?;
        ensure(size != 0 && size <= self.budget)?;
        let align = self.caps.allocation_alignment();
        let host = if place == Placement::HostVisible {
            let rounded = size.checked_next_multiple_of(self.shared.granule()).ok_or(Fatal)?;
            let blob = if let Some(resource) = import {
                let mut registry = self.shared.registry.lock().map_err(|_| Fatal)?;
                let blob = registry.blobs.get(&resource).cloned().ok_or(Fatal)?;
                ensure(blob.len() == rounded && !registry.owners.contains_key(&resource))?;
                registry.owners.insert(resource, id);
                blob
            } else {
                self.shared.allocate(rounded)?
            };
            if let Some(slot) = &self.allocation {
                *slot.0.lock().map_err(|_| Fatal)? = Some((size, blob.clone()));
            }
            Some(blob)
        } else { None };
        let handle = self.create(GpuOp::AllocateMemory { len: size, align, place })?;
        if let Some(blob) = &host {
            if let Some(slot) = &self.allocation {
                ensure(slot.0.lock().map_err(|_| Fatal)?.is_none())?;
            }
            self.shared.registry.lock().map_err(|_| Fatal)?.exports.insert(id, blob.clone());
        }
        self.insert(id, Kind::Memory, Some(handle))?;
        self.resources.memory.insert(id, Memory { handle, size, host });
        w.created(id);
        Ok(())
    }

    // Contexts without direct shared backing stage coherent memory at queue boundaries.
    fn transfer(&mut self, upload: bool) -> Result<()> {
        if self.allocation.is_some() { return Ok(()) }
        let spans: Vec<_> = self.resources.memory.values().filter_map(|m|
            m.host.clone().map(|blob| (m.handle, m.size, blob))).collect();
        for (memory, size, blob) in spans {
            let mut offset = 0;
            while offset < size {
                let len = (size - offset).min(MAX_UPDATE_BYTES as u64) as usize;
                if upload {
                    let mut data = vec![0; len];
                    blob.read(offset, &mut data)?;
                    self.done(GpuOp::WriteMemory { memory, offset, data: data.into() })?;
                } else {
                    let GpuReply::Bytes(data) = self.call(GpuOp::ReadMemory { memory, offset, len })?
                        else { return Err(Fatal) };
                    blob.write(offset, &data)?;
                }
                offset += len as u64;
            }
        }
        Ok(())
    }

    pub(super) fn upload(&mut self) -> Result<()> { self.transfer(true) }
    pub(super) fn download(&mut self) -> Result<()> { self.transfer(false) }

    fn requirements(&self, op: u32, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        let image = op == 31 || op == 144;
        if op >= 144 {
            r.ptr()?;
            r.header(1000146000 + u32::from(image))?;
        }
        let id = r.u64()?;
        self.check(id, if image { Kind::Image } else { Kind::Buffer })?;
        r.ptr()?;
        w.u64(1);
        if op >= 144 {
            let chain = r.chain(1000146003, &[1000127000])?;
            w.chain(1000146003, &chain);
            if !chain.is_empty() { w.words(&[0, 0]); }
        }
        w.u64(self.size(id)?);
        w.u64(if image { self.caps.allocation_alignment() } else { self.caps.buffer_alignment });
        w.u32(3);
        Ok(())
    }

    fn create_image(&mut self, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        r.ptr()?;
        r.header(14)?;
        ensure(r.u32()? == 0 && r.u32()? == 1)?;
        let format = format(r.u32()?)?;
        let (width, height) = (r.u32()?, r.u32()?);
        ensure((1..=DIMENSION).contains(&width) && (1..=DIMENSION).contains(&height))?;
        for _ in 0..4 { ensure(r.u32()? == 1)?; } // depth, mip, layers, samples
        ensure(r.u32()? <= 1)?;
        let flags = r.u32()?;
        ensure(flags & !discovery::image_support(format, self.caps.family).1 == 0)?;
        let usage = usage(flags, &[
            (1, ImageUsage::TRANSFER_SRC), (2, ImageUsage::TRANSFER_DST), (4, ImageUsage::SAMPLED),
            (16, ImageUsage::COLOR_ATTACHMENT), (32, ImageUsage::DEPTH_ATTACHMENT),
        ])?;
        sharing(r)?;
        r.u32()?;
        let id = r.output()?;
        let pitch = u64::from(self.caps.image_pitch(width).ok_or(Fatal)?);
        let info = ImageCreateInfo { width, height, format, row_pitch: None, usage };
        let image = self.create(GpuOp::CreateImage(info))?;
        self.insert(id, Kind::Image, Some(image))?;
        self.resources.images.insert(image.0, info);
        self.resources.sizes.insert(id, pitch.checked_mul(height.into()).ok_or(Fatal)?);
        w.created(id);
        Ok(())
    }

    fn view(&mut self, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        r.ptr()?;
        r.header(15)?;
        ensure(r.u32()? == 0)?;
        let image = self.get(r.u64()?, Kind::Image)?;
        let info = self.image_info(image)?;
        // A single-layer 2D array view covers the same image as its 2D
        // counterpart. Both views are created for ordinary HAL textures.
        ensure(matches!(r.u32()?, 1 | 5) && format(r.u32()?)? == info.format)?;
        for component in 3..=6 {
            let v = r.u32()?;
            ensure(v == 0 || v == component)?;
        }
        ensure(r.u32()? == if info.format == ImageFormat::D32F { 2 } else { 1 })?;
        for _ in 0..2 {
            ensure(r.u32()? == 0 && matches!(r.u32()?, 1 | u32::MAX))?;
        }
        let id = r.output()?;
        self.insert(id, Kind::View, Some(image))?;
        w.created(id);
        Ok(())
    }

    fn sampler(&mut self, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        let filter = |v| match v { 0 => Ok(FilterMode::Nearest), 1 => Ok(FilterMode::Linear), _ => Err(Fatal) };
        let wrap = |v| match v { 0 => Ok(WrapMode::Repeat), 2 => Ok(WrapMode::ClampToEdge), _ => Err(Fatal) };
        r.ptr()?;
        r.header(31)?;
        ensure(r.u32()? == 0)?;
        let (mag_filter, min_filter) = (filter(r.u32()?)?, filter(r.u32()?)?);
        ensure(r.u32()? <= 1)?;
        let (wrap_u, wrap_v) = (wrap(r.u32()?)?, wrap(r.u32()?)?);
        r.skip(8)?;
        ensure(r.u32()? == 0)?;
        r.u32()?;
        ensure(r.u32()? == 0)?;
        r.skip(16)?;
        ensure(r.u32()? == 0)?;
        let id = r.output()?;
        let sampler = self.create(GpuOp::CreateSampler(SamplerCreateInfo { mag_filter, min_filter, wrap_u, wrap_v }))?;
        self.insert(id, Kind::Sampler, Some(sampler))?;
        w.created(id);
        Ok(())
    }

    fn destroy_resource(&mut self, op: u32, r: &mut Reader<'_>) -> Result<()> {
        let id = r.u64()?;
        r.null()?;
        if id == 0 { return Ok(()) }
        let kind = match op {
            22 => Kind::Memory, 51 => Kind::Buffer, 55 => Kind::Image, 58 => Kind::View,
            60 => Kind::Shader, 69 => Kind::PipelineLayout, 71 => Kind::Sampler, 73 => Kind::SetLayout,
            _ => return Err(Fatal),
        };
        let handle = self.remove(id, kind)?.ok_or(Fatal)?;
        self.resources.sizes.remove(&id);
        let release = match kind {
            Kind::Memory => {
                let mut registry = self.shared.registry.lock().map_err(|_| Fatal)?;
                ensure(!registry.owners.values().any(|&v| v == id))?;
                registry.exports.remove(&id);
                self.resources.memory.remove(&id);
                GpuOp::FreeMemory(handle)
            }
            Kind::Buffer => GpuOp::DestroyBuffer(handle),
            Kind::Image => {
                self.resources.images.remove(&handle.0);
                GpuOp::DestroyImage(handle)
            }
            Kind::View => return Ok(()),
            Kind::Shader => {
                let code = self.resources.shaders.remove(&handle.0).ok_or(Fatal)?;
                self.resources.shader_bytes -= code.len() as u64 * 4;
                GpuOp::DestroyShaderModule(handle)
            }
            Kind::PipelineLayout => {
                self.resources.pushes.remove(&id);
                GpuOp::DestroyPipelineLayout(handle)
            }
            Kind::Sampler => GpuOp::DestroySampler(handle),
            Kind::SetLayout => {
                self.resources.layouts.remove(&id);
                GpuOp::DestroyDescriptorSetLayout(handle)
            }
            _ => return Err(Fatal),
        };
        self.done(release)
    }

    fn layout(&mut self, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        r.ptr()?;
        r.header(32)?;
        ensure(r.u32()? == 0)?;
        let mut types = Layout::new();
        let mut bindings = Vec::new();
        let mut available = SET_LIMITS;
        for _ in 0..r.count()? {
            let (binding, ty) = (r.u32()?, r.u32()?);
            ensure(r.u32()? == 1)?;
            let stages = r.u32()?;
            let immutable = if r.optional(1)? {
                ensure(matches!(ty, 0 | 1))?;
                Some(self.get(r.u64()?, Kind::Sampler)?)
            } else { None };
            ensure(types.insert(binding, LayoutBinding { ty, stages, immutable }).is_none())?;
            let ty = descriptor(ty)?;
            let slot = match ty {
                DescriptorType::Sampler => 0,
                DescriptorType::CombinedImageSampler => {
                    // Counts against both sampler and sampled image limits.
                    available[0] = available[0].checked_sub(1).ok_or(Fatal)?;
                    5
                }
                DescriptorType::SampledImage => 5,
                DescriptorType::UniformBuffer => 1,
                DescriptorType::UniformBufferDynamic => 2,
                DescriptorType::StorageBuffer => 3,
                DescriptorType::StorageBufferDynamic => 4,
            };
            available[slot] = available[slot].checked_sub(1).ok_or(Fatal)?;
            bindings.push(DescriptorBinding { binding, ty });
        }
        let id = r.output()?;
        let layout = self.create(GpuOp::CreateDescriptorSetLayout(bindings.into()))?;
        self.insert(id, Kind::SetLayout, Some(layout))?;
        self.resources.layouts.insert(id, Arc::new(types));
        w.created(id);
        Ok(())
    }

    fn pool(&mut self, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        r.ptr()?;
        r.header(33)?;
        ensure(r.u32()? <= 1)?;
        let max_sets = r.u32()?;
        let mut remaining = HashMap::<u32, u32>::new();
        for _ in 0..r.count()? {
            let ty = r.u32()?;
            descriptor(ty)?;
            let count = remaining.entry(ty).or_default();
            *count = count.checked_add(r.u32()?).ok_or(Fatal)?;
        }
        let id = r.output()?;
        self.insert(id, Kind::Pool, None)?;
        self.resources.pools.insert(id, Pool { max_sets, remaining, sets: HashSet::new() });
        w.created(id);
        Ok(())
    }

    fn allocate_sets(&mut self, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        r.ptr()?;
        r.header(34)?;
        let pool = r.u64()?;
        let count = r.count()?;
        let mut layouts = Vec::new();
        for _ in 0..count {
            let id = r.u64()?;
            let handle = self.get(id, Kind::SetLayout)?;
            let layout = self.resources.layouts.get(&id).ok_or(Fatal)?.clone();
            layouts.push((handle, layout));
        }
        r.array(count)?;
        w.u32(0);
        w.u64(count as u64);
        for (handle, layout) in layouts {
            let id = r.u64()?;
            let pool = self.resources.pools.get_mut(&pool).ok_or(Fatal)?;
            ensure(pool.sets.len() < pool.max_sets as usize && pool.sets.insert(id))?;
            let bytes = layout.len() as u64 * std::mem::size_of::<Option<DescriptorWrite>>() as u64;
            ensure(bytes <= self.budget - self.resources.descriptor_bytes)?;
            self.resources.descriptor_bytes += bytes;
            for binding in layout.values() {
                let left = pool.remaining.get_mut(&binding.ty).ok_or(Fatal)?;
                *left = left.checked_sub(1).ok_or(Fatal)?;
            }
            let set = self.create(GpuOp::AllocateDescriptorSet(handle))?;
            self.insert(id, Kind::Set, Some(set))?;
            let mut entries = HashMap::new();
            for (&binding, slot) in layout.iter() {
                if let (0, Some(sampler)) = (slot.ty, slot.immutable) {
                    let write = DescriptorWrite::Sampler { binding, sampler };
                    self.done(GpuOp::UpdateDescriptor { set, write })?;
                    entries.insert(binding, write);
                }
            }
            self.resources.sets.insert(id, Set { layout, entries });
            w.u64(id);
        }
        Ok(())
    }

    fn free_sets(&mut self, op: u32, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        let id = r.u64()?;
        let pool = self.resources.pools.get(&id).ok_or(Fatal)?;
        let mut ids = Vec::new();
        if op == 78 {
            for _ in 0..r.count()? { ids.push(r.u64()?); }
        } else {
            if op == 75 { r.null()?; } else { ensure(r.u32()? == 0)?; }
            ids.extend(pool.sets.iter().copied());
        }
        for set in ids {
            let pool = self.resources.pools.get_mut(&id).ok_or(Fatal)?;
            ensure(pool.sets.remove(&set))?;
            let data = self.resources.sets.remove(&set).ok_or(Fatal)?;
            self.resources.descriptor_bytes -= data.layout.len() as u64 * std::mem::size_of::<Option<DescriptorWrite>>() as u64;
            for binding in data.layout.values() {
                let left = pool.remaining.get_mut(&binding.ty).ok_or(Fatal)?;
                *left = left.checked_add(1).ok_or(Fatal)?;
            }
            let handle = self.remove(set, Kind::Set)?.ok_or(Fatal)?;
            self.done(GpuOp::FreeDescriptorSet(handle))?;
        }
        if op == 75 {
            self.resources.pools.remove(&id);
            self.remove(id, Kind::Pool)?;
        } else { w.u32(0); }
        Ok(())
    }

    fn write_set(&mut self, id: u64, binding: u32, write: DescriptorWrite) -> Result<()> {
        let set = self.get(id, Kind::Set)?;
        self.done(GpuOp::UpdateDescriptor { set, write })?;
        self.resources.sets.get_mut(&id).ok_or(Fatal)?.entries.insert(binding, write);
        Ok(())
    }

    fn update_sets(&mut self, r: &mut Reader<'_>) -> Result<()> {
        for _ in 0..r.count()? {
            r.header(35)?;
            let (id, binding) = (r.u64()?, r.u32()?);
            ensure(r.u32()? == 0)?;
            let count = r.u32()? as usize;
            let ty = r.u32()?;
            let layout = self.resources.sets.get(&id).ok_or(Fatal)?.layout.clone();
            let image = matches!(descriptor(ty)?, DescriptorType::Sampler | DescriptorType::SampledImage
                | DescriptorType::CombinedImageSampler);
            if !image { r.null()?; }
            r.array(count)?;
            for (binding, slot) in descriptor_span(&layout, binding, count, ty)? {
                let write = if image {
                    // VkDescriptorImageInfo carries both handles. Only the
                    // fields selected by descriptorType are initialized.
                    let (sampler_id, view) = (r.u64()?, r.u64()?);
                    r.u32()?;
                    match slot.ty {
                        0 if slot.immutable.is_none() =>
                            DescriptorWrite::Sampler { binding, sampler: self.get(sampler_id, Kind::Sampler)? },
                        1 => {
                            let sampler = match slot.immutable {
                                Some(handle) => handle,
                                None => self.get(sampler_id, Kind::Sampler)?,
                            };
                            DescriptorWrite::Image { binding, image: self.get(view, Kind::View)?, sampler }
                        }
                        2 => DescriptorWrite::SampledImage { binding, image: self.get(view, Kind::View)? },
                        _ => return Err(Fatal),
                    }
                } else {
                    let buffer_id = r.u64()?;
                    let buffer = self.get(buffer_id, Kind::Buffer)?;
                    let (offset, mut range) = (r.u64()?, r.u64()?);
                    if range == u64::MAX { range = self.size(buffer_id)?.checked_sub(offset).ok_or(Fatal)?; }
                    DescriptorWrite::Buffer { binding, buffer, offset, range }
                };
                self.write_set(id, binding, write)?;
            }
            if image { r.null()?; }
            r.null()?;
        }
        for _ in 0..r.count()? {
            r.header(36)?;
            let (src, from) = (r.u64()?, r.u32()?);
            ensure(r.u32()? == 0)?;
            let (dst, binding) = (r.u64()?, r.u32()?);
            ensure(r.u32()? == 0)?;
            let count = r.u32()? as usize;
            let source = self.resources.sets.get(&src).ok_or(Fatal)?.layout.clone();
            let target = self.resources.sets.get(&dst).ok_or(Fatal)?.layout.clone();
            let ty = source.get(&from).ok_or(Fatal)?.ty;
            let reads = descriptor_span(&source, from, count, ty)?;
            let writes = descriptor_span(&target, binding, count, ty)?;
            if src == dst {
                let (lo, hi) = (from.min(binding), from.max(binding));
                ensure(source.range(lo..hi).count() >= count)?;
            }
            for ((from, _), (binding, slot)) in reads.zip(writes) {
                let mut write = *self.resources.sets.get(&src).and_then(|s| s.entries.get(&from)).ok_or(Fatal)?;
                match &mut write {
                    DescriptorWrite::Buffer { binding: b, .. } | DescriptorWrite::SampledImage { binding: b, .. } =>
                        *b = binding,
                    DescriptorWrite::Sampler { binding: b, .. } => {
                        ensure(slot.immutable.is_none())?;
                        *b = binding;
                    }
                    DescriptorWrite::Image { binding: b, sampler, .. } => {
                        *b = binding;
                        if let Some(handle) = slot.immutable { *sampler = handle; }
                    }
                }
                self.write_set(dst, binding, write)?;
            }
        }
        Ok(())
    }

    pub(super) fn resource(&mut self, op: u32, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        self.device(r)?;
        match op {
            21 => self.allocate(r, w)?,
            22 | 51 | 55 | 58 | 60 | 69 | 71 | 73 => self.destroy_resource(op, r)?,
            28 | 29 | 138 | 139 => {
                let image = op == 29 || op == 139;
                let count = if op >= 138 { r.count()? } else { 1 };
                for _ in 0..count {
                    if op >= 138 { r.header(1000157000 + u32::from(image))?; }
                    let resource = self.get(r.u64()?, if image { Kind::Image } else { Kind::Buffer })?;
                    let memory = self.get(r.u64()?, Kind::Memory)?;
                    let offset = r.u64()?;
                    self.done(if image { GpuOp::BindImageMemory { image: resource, memory, offset } }
                        else { GpuOp::BindBufferMemory { buffer: resource, memory, offset } })?;
                }
                w.u32(0);
            }
            30 | 31 | 144 | 145 => self.requirements(op, r, w)?,
            50 => {
                r.ptr()?;
                r.header(12)?;
                ensure(r.u32()? == 0)?;
                let size = r.u64()?;
                let usage = usage(r.u32()?, &[
                    (1, BufferUsage::TRANSFER_SRC), (2, BufferUsage::TRANSFER_DST), (16, BufferUsage::UNIFORM),
                    (32, BufferUsage::STORAGE), (64, BufferUsage::INDEX), (128, BufferUsage::VERTEX),
                ])?;
                sharing(r)?;
                let id = r.output()?;
                let buffer = self.create(GpuOp::CreateBuffer { size, usage })?;
                self.insert(id, Kind::Buffer, Some(buffer))?;
                self.resources.sizes.insert(id, size);
                w.created(id);
            }
            54 => self.create_image(r, w)?,
            57 => self.view(r, w)?,
            59 => {
                r.ptr()?;
                r.header(16)?;
                ensure(r.u32()? == 0)?;
                let bytes = r.u64()?;
                ensure(bytes >= 20 && bytes & 3 == 0 && bytes <= self.budget - self.resources.shader_bytes)?;
                ensure(r.u64()? == bytes / 4 && bytes <= r.remaining() as u64)?;
                let mut words = Vec::new();
                for _ in 0..bytes / 4 { words.push(r.u32()?); }
                ensure(words[0] == 0x07230203)?;
                let id = r.output()?;
                let code: Arc<[u32]> = words.into();
                let shader = self.create(GpuOp::CreateShaderModule(code.clone()))?;
                self.insert(id, Kind::Shader, Some(shader))?;
                self.resources.shaders.insert(shader.0, code);
                self.resources.shader_bytes += bytes;
                w.created(id);
            }
            68 => {
                r.ptr()?;
                r.header(30)?;
                ensure(r.u32()? == 0)?;
                let mut sets = Vec::new();
                let count = r.count()?;
                ensure(count <= MAX_BOUND_SETS as usize)?;
                for _ in 0..count { sets.push(self.get(r.u64()?, Kind::SetLayout)?); }
                let mut start = u32::MAX;
                let mut end = 0;
                let mut seen = 0;
                let mut ranges = Vec::new();
                for _ in 0..r.count()? {
                    let stages = push_stages(r.u32()?)?;
                    ensure(seen & stages == 0)?;
                    seen |= stages;
                    let (offset, size) = (r.u32()?, r.u32()?);
                    ensure(size > 0 && (offset | size) & 3 == 0)?;
                    let limit = offset.checked_add(size).ok_or(Fatal)?;
                    ensure(limit <= self.caps.max_push_bytes)?;
                    start = start.min(offset);
                    end = end.max(limit);
                    ranges.push((stages, offset..limit));
                }
                let push = if end > 0 { Some(PushRange { offset: start, size: end - start }) } else { None };
                let id = r.output()?;
                let layout = self.create(GpuOp::CreatePipelineLayout { sets: sets.into(), push })?;
                self.insert(id, Kind::PipelineLayout, Some(layout))?;
                self.resources.pushes.insert(id, ranges);
                w.created(id);
            }
            70 => self.sampler(r, w)?,
            72 => self.layout(r, w)?,
            74 => self.pool(r, w)?,
            75 | 76 | 78 => self.free_sets(op, r, w)?,
            77 => self.allocate_sets(r, w)?,
            79 => self.update_sets(r)?,
            192 => {
                let blob = self.shared.blob(r.u32()?)?;
                r.ptr()?;
                let chain = r.chain(1000384001, &[1000384003])?;
                w.u32(0);
                w.u64(1);
                w.chain(1000384001, &chain);
                if !chain.is_empty() { w.u64(blob.len()); }
                w.u32(1);
            }
            _ => return Err(Fatal),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_gpu::PinnedFrames;
    use makepad_os_core::hv::HvSharedFrame;
    use std::sync::atomic::AtomicU32;

    #[test]
    fn memory_requirements_distinguish_image_bases_from_buffer_offsets() {
        let mut vk = Vulkan::soft().unwrap();
        vk.caps.image_alignment = 128;
        for (op, kind, alignment) in [(30, Kind::Buffer, 16), (31, Kind::Image, 128),
            (144, Kind::Image, 128), (145, Kind::Buffer, 16)] {
            let id = u64::from(op);
            vk.insert(id, kind, None).unwrap();
            vk.resources.sizes.insert(id, 1280);
            let mut r = Writer::default();
            let mut expected = Writer::default();
            if op >= 144 {
                r.u64(1);
                r.chain(if op == 144 { 1000146001 } else { 1000146000 }, &[]);
            }
            r.u64(id);
            r.u64(1);
            expected.u64(1);
            if op >= 144 {
                r.chain(1000146003, &[]);
                expected.chain(1000146003, &[]);
            }
            expected.u64(1280);
            expected.u64(alignment);
            expected.u32(3);
            let mut got = Writer::default();
            vk.requirements(op, &mut Reader::new(&r.0), &mut got).unwrap();
            assert_eq!(got.0, expected.0);
        }
    }

    #[test]
    fn descriptor_rollover_stops_at_incompatible_slots() {
        let binding = LayoutBinding { ty: 7, stages: 32, immutable: None };
        let mut layout = Layout::from([(1, binding), (2, binding)]);
        assert_eq!(descriptor_span(&layout, 1, 2, 7).unwrap().map(|(i, _)| i).collect::<Vec<_>>(), [1, 2]);
        assert!(descriptor_span(&layout, 1, 0, 7).is_err());
        assert!(descriptor_span(&layout, 2, 2, 7).is_err());
        assert!(descriptor_span(&layout, 1, usize::MAX, 7).is_err());
        assert!(descriptor_span(&layout, 1, 1, 6).is_err());
        for last in [
            LayoutBinding { ty: 9, ..binding },
            LayoutBinding { stages: 16, ..binding },
            LayoutBinding { immutable: Some(Handle(42)), ..binding },
        ] {
            layout.insert(2, last);
            assert!(descriptor_span(&layout, 1, 2, 7).is_err());
        }
    }

    #[test]
    fn push_updates_require_exact_stage_coverage_at_every_byte() {
        let mut vk = Vulkan::soft().unwrap();
        vk.insert(1, Kind::Device, None).unwrap();
        let layout = |vk: &mut Vulkan, id, ranges: &[[u32; 3]]| {
            let mut input = Writer::default();
            input.u64(1);
            input.u64(1);
            input.chain(30, &[]);
            input.words(&[0, 0]);
            input.u64(0);
            input.u32(ranges.len() as u32);
            input.u64(ranges.len() as u64);
            for range in ranges { input.words(range); }
            for n in [0, 1, id] { input.u64(n); }
            vk.resource(68, &mut Reader::new(&input.0), &mut Writer::default())
        };
        layout(&mut vk, 2, &[[1, 0, 16], [16, 8, 8], [32, 24, 4]]).unwrap();
        vk.check_push(2, 1, 0, 8).unwrap();
        vk.check_push(2, 0x1f, 8, 8).unwrap();
        vk.check_push(2, 32, 24, 4).unwrap();
        for (mask, offset, size) in [(0, 0, 4), (1, 0, 12), (1, 8, 4), (17, 0, 12), (32, 16, 4),
            (32, 24, 8), (1, 2, 4), (1, 0, 0), (1, u32::MAX - 3, 4)] {
            assert_eq!(vk.check_push(2, mask, offset, size), Err(Fatal));
        }
        assert_eq!(layout(&mut vk, 3, &[[1, 0, 4], [1, 4, 4]]), Err(Fatal));
        assert_eq!(layout(&mut vk, 3, &[[32, 128, 4]]), Err(Fatal));
        let mut release = Writer::default();
        for n in [1, 2, 0] { release.u64(n); }
        vk.resource(69, &mut Reader::new(&release.0), &mut Writer::default()).unwrap();
        assert_eq!(vk.check_push(2, 32, 24, 4), Err(Fatal));
    }

    struct Frame(HvSharedFrame, [AtomicU32; 4096]);

    impl PinnedFrames for Frame {
        fn count(&self) -> usize { 1 }
        fn frame(&self, index: usize) -> (&HvSharedFrame, &[AtomicU32]) {
            assert_eq!(index, 0);
            (&self.0, &self.1[..(self.0.len / 4) as usize])
        }
    }

    struct Worker {
        slot: SharedAllocation,
        blob: Option<SharedBlob>,
        offset: u64,
    }

    type Exec<T> = std::result::Result<T, GpuError>;

    impl GpuContext for Worker {
        fn caps(&self) -> &GpuCaps {
            static CAPS: OnceLock<GpuCaps> = OnceLock::new();
            CAPS.get_or_init(GpuCaps::default)
        }
        fn budget(&self) -> Budget { Budget { cap: FRAME_SIZE, used: 0 } }
        fn alloc(&mut self, len: u64, _: u64, place: Placement) -> Exec<GpuMem> {
            assert_eq!(place, Placement::HostVisible);
            let blob = self.slot.take(len).unwrap();
            assert_eq!(blob.frame(0).unwrap().pa, 0x8000);
            self.blob = Some(blob);
            Ok(GpuMem { id: MemId(1), va: 0x4000, len, host: None })
        }
        fn host_len(&self, mem: GpuMem) -> Option<u64> { Some(mem.len) }
        fn free(&mut self, _: MemId, _: u64) { self.blob.take(); }
        fn read_host(&self, _: MemId, _: u64, _: &mut [u8]) -> Exec<()> { panic!("staged download") }
        fn write_host(&mut self, _: MemId, _: u64, _: &[u8]) -> Exec<()> { panic!("staged upload") }
        fn load_kernel(&mut self, _: &NativeKernel) -> Exec<KernelId> { Err(GpuError::Unsupported) }
        fn load_draw(&mut self, _: &NativeDraw) -> Exec<DrawProgId> { Err(GpuError::Unsupported) }
        fn try_submit(&mut self, _: &[Cmd<'_>]) -> Exec<Option<u64>> {
            let word = self.blob.as_ref().unwrap().word(self.offset).unwrap();
            assert_eq!(word.fetch_add(1, Ordering::SeqCst), 41);
            Ok(Some(1))
        }
        fn poll(&mut self) -> Progress { Progress { fault: None, done: 1 } }
        fn destroy(self: Box<Self>) -> Teardown { Teardown::default() }
    }

    #[test]
    fn host_memory_import_and_export_share_worker_words_without_transfers() {
        shared_host_memory(FRAME_SIZE, 12288);
    }

    #[test]
    fn shared_host_memory_uses_four_kib_pins_without_staging() {
        shared_host_memory(PAGE, PAGE - 8);
    }

    fn shared_host_memory(granule: u64, offset: u64) {
        for import in [true, false] {
            let factory = move |_, slot| -> Exec<(Worker, Arc<dyn IsaBackend>, BlobAllocator)> {
                let worker = Worker { slot, blob: None, offset };
                Ok((worker, Arc::new(soft::MockIsaBackend), Arc::new(move |size| {
                    assert_eq!(size, granule);
                    SharedBlob::pinned(Frame(HvSharedFrame { pa: 0x8000, len: size, ..Default::default() },
                        [const { AtomicU32::new(0) }; 4096]))
                })))
            };
            let mut venus = if granule == FRAME_SIZE { VenusBackend::new_shared(factory) }
                else { VenusBackend::new_shared_with_granule(granule, factory) };
            let mut vk = (venus.factory)(1).unwrap();
            assert!(matches!(vk.shared.allocate(granule - 1), Err(DeviceError::InvalidParameter)));
            let mut request = Writer::default();
            request.u64(1);
            if import {
                let blob = vk.shared.allocate(granule).unwrap();
                vk.shared.registry.lock().unwrap().blobs.insert(3, blob);
                request.chain(5, &[1000384002]);
                request.u32(3);
            } else {
                request.chain(5, &[]);
            }
            request.u64(offset + 4);
            request.u32(0);
            request.u64(0);
            request.u64(1);
            request.u64(7);
            vk.allocate(&mut Reader::new(&request.0), &mut Writer::default()).unwrap();
            let exported = vk.shared.registry.lock().unwrap().exports[&7].clone();
            let bar = if import { vk.shared.blob(3).unwrap() } else { exported.clone() };
            bar.word(offset).unwrap().store(41, Ordering::Release);
            vk.upload().unwrap();
            let outcome = vk.call(GpuOp::Submit { commands: Arc::from([]), fence: None }).unwrap();
            assert_eq!(outcome, GpuReply::Submit(SubmitOutcome::Submitted(1)));
            vk.download().unwrap();
            assert_eq!(exported.word(offset).unwrap().load(Ordering::Acquire), 42);
        }
    }
}
