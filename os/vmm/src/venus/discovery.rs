//! Vulkan 1.1 discovery, single-device and queue creation (venus-wire.md §§4.1,
//! 4.2 and 4.7). All identifiers describe the virtual device.

use super::*;
use resources::DIMENSION;

const FEATURES_2: u32 = 1000059000;
const PROPERTIES_2: u32 = 1000059001;
const FORMAT_2: u32 = 1000059002;
const IMAGE_FORMAT_2: u32 = 1000059003;
const IMAGE_INFO_2: u32 = 1000059004;
const QUEUE_FAMILY_2: u32 = 1000059005;
const MEMORY_2: u32 = 1000059006;
const MEMORY_BUDGET: u32 = 1000237000;
const GROUP: u32 = 1000070000;
const QUEUE_INFO: u32 = 1000145003;
const TIMELINE: u32 = 1000384005;
const FEATURES: &[u32] = &[1000083000, 1000053001, 1000145001, 1000156004, 1000063000, 1000120000];
const DEPTH_RESOLVE: u32 = 1000199000;
const PROPERTIES: &[u32] = &[1000071004, DEPTH_RESOLVE, 1000094000, 1000117000, 1000053002, 1000145002, 1000168000];
pub(super) const VENDOR: u32 = 0x1AF4;
pub(super) const DEVICE_ID: u32 = 0x1050;
const DRIVER_UUID: &[u8; 16] = b"Makepad GpuExec1";

// Extension number, Vulkan name and revision. The transport mask, device
// query and device creation must describe the same set of supported APIs.
const EXTENSIONS: &[(usize, &[u8], u32)] = &[
    (132, b"VK_KHR_storage_buffer_storage_class", 1),
    (238, b"VK_EXT_memory_budget", 1),
    (110, b"VK_KHR_create_renderpass2", 1),
    (200, b"VK_KHR_depth_stencil_resolve", 1),
];

/// The extensions of one device. The last two only serve depth resolves.
fn supported_extensions(caps: &GpuCaps) -> &'static [(usize, &'static [u8], u32)] {
    if caps.images.multisample { EXTENSIONS } else { &EXTENSIONS[..EXTENSIONS.len() - 2] }
}

pub(crate) fn extension_mask() -> [u32; 32] {
    let mut mask = [0; 32];
    mask[0] = 1; // valid
    mask[12] = 3; // command serialization and Venus
    for &(id, _, _) in EXTENSIONS { mask[id / 32] |= 1 << (id % 32); }
    mask
}

fn feature_words(ty: u32) -> Result<usize> {
    match ty {
        FEATURES_2 => Ok(55),
        1000083000 => Ok(4),
        1000053001 => Ok(3),
        1000145001 | 1000156004 | 1000063000 => Ok(1),
        1000120000 => Ok(2),
        _ => Err(Fatal),
    }
}

/// A count query carries the count pointer and a NULL array. For the second
/// call the guest may provide capacity larger than the one available element.
/// Consume all requested _partial bodies, but return only populated entries.
fn enumeration(r: &mut Reader<'_>, w: &mut Writer, available: u32) -> Result<usize> {
    r.ptr()?;
    let capacity = r.u32()? as usize;
    let supplied = r.optional(capacity)?;
    w.u64(1);
    w.u32(available);
    w.u64(if supplied { u64::from(available) } else { 0 });
    Ok(if supplied { capacity } else { 0 })
}

fn fixed_bytes(w: &mut Writer, data: &[u8], size: usize) {
    w.u64(size as u64);
    w.0.extend_from_slice(data);
    w.zeros(size - data.len());
}

fn extensions(r: &mut Reader<'_>, w: &mut Writer, caps: &GpuCaps) -> Result<()> {
    let known = supported_extensions(caps);
    let layer = r.optional_string()?;
    r.ptr()?;
    let capacity = r.u32()? as usize;
    let supplied = r.optional(capacity)?;
    let available = if layer.is_none() { known.len() } else { 0 };
    let count = if supplied { capacity.min(available) } else { available };
    w.u32(if layer.is_some() { (-6i32) as u32 } else if count < available { 5 } else { 0 });
    w.u64(1);
    w.u32(count as u32);
    w.u64(if supplied { count as u64 } else { 0 });
    if supplied {
        for &(_, name, version) in &known[..count] {
            fixed_bytes(w, name, 256);
            w.u32(version);
        }
    }
    Ok(())
}

fn properties(w: &mut Writer, caps: &GpuCaps, budget: u64) {
    w.words(&[API, 1, VENDOR, DEVICE_ID, 3]);
    fixed_bytes(w, b"Makepad Virtual GPU", 256);
    // Pipeline caches hold no programs. Never use the driver UUID as a
    // persistent pipeline cache identity.
    fixed_bytes(w, &[], 16);

    // VkPhysicalDeviceLimits. The six fixed-size arrays include their counts.
    let max_range = budget.min(u64::from(u32::MAX)) as u32;
    w.words(&[1, DIMENSION, 1, 1, 1, 0, max_range.min(65536), max_range, caps.max_push_bytes]);
    w.words(&[MAX_OBJECTS as u32, MAX_OBJECTS as u32]);
    w.u64(caps.allocation_alignment());
    w.u64(0); // sparse address space
    w.words(&[resources::MAX_BOUND_SETS, 16, 12, 4, 16, 0, 0, 48]); // bound sets and per-stage limits
    w.words(&resources::SET_LIMITS);
    w.words(&[16, 2, 2047, 2048, 64]); // vertex input and output
    w.zeros(13 * 4); // no tessellation or geometry stages
    w.words(&[64, 1, 0, 1, caps.max_shared_bytes]);
    w.array(&caps.max_groups);
    w.u32(caps.max_invocations);
    w.array(&caps.max_workgroup);
    w.words(&[4, 4, 4, u32::MAX, 0, 0, 1f32.to_bits(), 1]);
    w.array(&[DIMENSION, DIMENSION]);
    w.array(&[(-32768f32).to_bits(), 32767f32.to_bits()]);
    w.u32(4);
    for _ in 0..4 { w.u64(caps.buffer_alignment); }
    w.words(&[(-8i32) as u32, 7, 0, 0, 0, 0, 0]);
    let samples = if caps.images.multisample { 1 | 4 } else { 1 };
    w.words(&[DIMENSION, DIMENSION, 1, samples, samples, 0, 1, 1]); // framebuffer limits
    w.words(&[1, 0, 1, 0, 0, 1]); // sampled images and sample mask
    w.words(&[0, 1f32.to_bits(), 0, 0, 0, 1]);
    for _ in 0..2 { w.array(&[1f32.to_bits(), 1f32.to_bits()]); }
    w.words(&[0, 0, 0, 1]);
    w.u64(4);
    w.u64(4);
    w.u64(1);
    w.zeros(5 * 4); // VkPhysicalDeviceSparseProperties
}

fn property_chain(w: &mut Writer, chain: &[u32], caps: &GpuCaps, budget: u64) -> Result<()> {
    for &ty in chain.iter().rev() {
        match ty {
            1000071004 => {
                fixed_bytes(w, b"Makepad Venus v1", 16);
                fixed_bytes(w, DRIVER_UUID, 16);
                fixed_bytes(w, &[], 8);
                w.words(&[0, 0]);
            }
            1000094000 => w.words(&[1, 0, 0, 0]),
            // Depth resolves to sample zero, and there is no stencil.
            DEPTH_RESOLVE => w.words(&[u32::from(caps.images.multisample), 0, 0, 0]),
            1000117000 | 1000145002 => w.u32(0),
            1000053002 => w.words(&[1, 0]),
            1000168000 => {
                w.u32(MAX_OBJECTS as u32);
                w.u64(budget);
            }
            _ => return Err(Fatal),
        }
    }
    Ok(())
}

fn memory_properties(r: &mut Reader<'_>, w: &mut Writer, budget: u64) -> Result<()> {
    // Even in _partial form an array of structs contributes its count.
    r.array(32)?;
    r.array(16)?;
    w.u32(2);
    w.u64(32);
    w.words(&[6, 0, 1, 0]); // Host-visible coherent and device-local
    w.zeros(30 * 8);
    w.u32(1);
    w.u64(16);
    w.u64(budget);
    w.u32(1);
    w.zeros(15 * 12);
    Ok(())
}

pub(super) const TRANSIENT: u32 = 0x40;

/// Format features and image usages. Keep format queries and vkCreateImage in
/// agreement. Linear transfers need no engine that knows the format.
fn image_support(format: ImageFormat, caps: &ImageCaps) -> (u32, u32) {
    let blit = if caps.blit { 0x400 | 0x800 } else { 0 };
    match format {
        ImageFormat::Rgba16F if !caps.half_float => (0xC000, 1 | 2),
        ImageFormat::D32F if !caps.depth => (0xC000, 1 | 2),
        ImageFormat::Rgba8 | ImageFormat::Bgra8 | ImageFormat::Rgba16F => (0xD181 | blit, 1 | 2 | 4 | 16 | TRANSIENT),
        // Shaders have no depth textures.
        ImageFormat::D32F => (0xC200 | blit, 1 | 2 | 32 | TRANSIENT),
    }
}

/// VkSampleCountFlags for an image, or zero for a combination that no image has.
pub(super) fn sample_counts(format: ImageFormat, tiling: u32, usage: u32, caps: &ImageCaps) -> u32 {
    const ATTACHMENT: u32 = 16 | 32;
    let (_, usages) = image_support(format, caps);
    if tiling > 1 || usage == 0 || usage & !usages != 0 || usage & TRANSIENT != 0 && usage & ATTACHMENT == 0 { return 0 }
    // Shaders read single samples only.
    if caps.multisample && tiling == 0 && usage & ATTACHMENT != 0 && usage & 4 == 0 { 1 | 4 } else { 1 }
}

fn image_properties(op: u32, r: &mut Reader<'_>, w: &mut Writer, budget: u64, caps: &ImageCaps) -> Result<()> {
    let image = matches!(op, 5 | 150);
    if op == 150 {
        r.ptr()?;
        r.header(IMAGE_INFO_2)?;
    }
    let raw = r.u32()?;
    let format = resources::format(raw).ok();
    let mut samples = 0;
    if image {
        let (kind, tiling, usage, flags) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?);
        if kind == 1 && flags == 0 { samples = format.map_or(0, |f| sample_counts(f, tiling, usage, caps)); }
        w.u32(if samples != 0 { 0 } else { (-11i32) as u32 }); // VK_ERROR_FORMAT_NOT_SUPPORTED
    }
    r.ptr()?;
    w.u64(1);
    if matches!(op, 149 | 150) {
        let ty = if image { IMAGE_FORMAT_2 } else { FORMAT_2 };
        r.header(ty)?;
        w.chain(ty, &[]);
    }
    if !image {
        let vertex = if graphics::vertex_components(raw).is_some() { 0x40 } else { 0 };
        let (features, _) = format.map(|f| image_support(f, caps)).unwrap_or_default();
        w.words(&[features, features, vertex]);
    } else if samples != 0 {
        w.words(&[DIMENSION, DIMENSION, 1, 1, 1, samples]);
        w.u64(budget);
    } else {
        w.zeros(32);
    }
    Ok(())
}

impl Vulkan {
    fn enumerate(&mut self, op: u32, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        self.check(r.u64()?, Kind::Instance)?;
        w.u32(0);
        let capacity = enumeration(r, w, 1)?;
        if capacity == 0 { return Ok(()) }
        if op == 2 {
            let id = r.u64()?;
            if let Some(known) = self.physical {
                ensure(id == known)?;
            } else {
                self.insert(id, Kind::Physical, None)?;
                self.physical = Some(id);
            }
            r.skip((capacity - 1).checked_mul(8).ok_or(Fatal)?)?;
            w.u64(id);
        } else {
            for _ in 0..capacity {
                r.header(GROUP)?;
                r.array(32)?;
                for _ in 0..32 { r.null()?; }
            }
            w.chain(GROUP, &[]);
            w.u32(1);
            w.u64(32);
            w.u64(self.physical.ok_or(Fatal)?);
            w.zeros(31 * 8);
            w.u32(0);
        }
        Ok(())
    }

    fn create_device(&mut self, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        r.ptr()?;
        let mut allowed = FEATURES.to_vec();
        allowed.push(FEATURES_2);
        let chain = r.chain(3, &allowed)?;
        for &ty in chain.iter().rev() {
            for _ in 0..feature_words(ty)? { ensure(r.u32()? == 0)?; }
        }
        ensure(r.u32()? == 0 && r.count()? == 1)?;
        r.header(2)?;
        ensure(r.u32()? == 0 && r.u32()? == 0 && r.count()? == 1)?;
        ensure((0.0..=1.0).contains(&f32::from_bits(r.u32()?)))?;
        ensure(r.count()? == 0)?;
        let mut supported = true;
        for _ in 0..r.count()? {
            let name = r.optional_string()?.ok_or(Fatal)?;
            supported &= supported_extensions(&self.caps).iter().any(|&(_, known, _)| name == known);
        }
        if r.present()? {
            ensure(!chain.contains(&FEATURES_2))?;
            for _ in 0..55 { ensure(r.u32()? == 0)?; }
        }
        let id = r.output()?;
        ensure(!self.objects.values().any(|o| o.kind == Kind::Device))?;
        if !supported {
            w.u32((-7i32) as u32); // VK_ERROR_EXTENSION_NOT_PRESENT
            w.u64(1);
            w.u64(0);
            return Ok(());
        }
        self.insert(id, Kind::Device, None)?;
        w.created(id);
        Ok(())
    }

    pub(super) fn discover(&mut self, op: u32, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        if matches!(op, 3..=8 | 11 | 14 | 147..=152) {
            self.check(r.u64()?, Kind::Physical)?;
        }
        match op {
            137 => {
                r.ptr()?;
                w.u32(0);
                w.u64(1);
                w.u32(API);
            }
            0 => {
                r.ptr()?;
                r.header(1)?;
                ensure(r.u32()? == 0)?;
                if r.present()? {
                    r.header(0)?;
                    r.optional_string()?;
                    r.u32()?;
                    r.optional_string()?;
                    r.skip(8)?;
                }
                ensure(r.count()? == 0 && r.count()? == 0)?;
                let id = r.output()?;
                ensure(!self.objects.values().any(|o| o.kind == Kind::Instance))?;
                self.insert(id, Kind::Instance, None)?;
                w.created(id);
            }
            1 => {
                let id = r.u64()?;
                r.null()?;
                ensure(!self.objects.values().any(|o| o.kind == Kind::Device))?;
                self.remove(id, Kind::Instance)?;
                if let Some(id) = self.physical.take() { self.remove(id, Kind::Physical)?; }
            }
            2 | 143 => self.enumerate(op, r, w)?,
            3 | 6 | 8 | 147 | 148 | 152 => {
                r.ptr()?;
                w.u64(1);
                if op >= 147 {
                    let (ty, types) = match op {
                        147 => (FEATURES_2, FEATURES),
                        148 => (PROPERTIES_2, PROPERTIES),
                        _ => (MEMORY_2, &[MEMORY_BUDGET][..]),
                    };
                    let chain = r.chain(ty, types)?;
                    w.chain(ty, &chain);
                    if op == 147 {
                        for &child in chain.iter().rev() { w.zeros(feature_words(child)? * 4); }
                    } else if op == 152 && !chain.is_empty() {
                        // VkPhysicalDeviceMemoryBudgetPropertiesEXT has two
                        // static scalar arrays: omitted on input, full on output.
                        for bytes in [self.budget, self.resources.heap_usage()] {
                            w.u64(16);
                            w.u64(bytes);
                            w.zeros(15 * 8);
                        }
                    } else {
                        property_chain(w, &chain, &self.caps, self.budget)?;
                    }
                }
                match op {
                    3 | 147 => w.zeros(220),
                    6 | 148 => properties(w, &self.caps, self.budget),
                    _ => memory_properties(r, w, self.budget)?,
                }
            }
            4 | 5 | 149 | 150 => image_properties(op, r, w, self.budget, &self.caps.images)?,
            7 | 151 => {
                let capacity = enumeration(r, w, 1)?;
                if capacity != 0 {
                    if op == 151 {
                        for _ in 0..capacity { r.header(QUEUE_FAMILY_2)?; }
                        w.chain(QUEUE_FAMILY_2, &[]);
                    }
                    w.words(&[7, 1, 0, 1, 1, 1]);
                }
            }
            11 => self.create_device(r, w)?,
            12 => {
                let id = r.u64()?;
                r.null()?;
                self.remove(id, Kind::Device)?;
                for (id, _) in self.queues.drain() { self.objects.remove(&id); }
            }
            14 => extensions(r, w, &self.caps)?,
            17 | 155 => {
                self.device(r)?;
                let mut timeline = 1;
                if op == 155 {
                    r.ptr()?;
                    let chain = r.chain(QUEUE_INFO, &[TIMELINE])?;
                    if !chain.is_empty() {
                        timeline = r.u32()?;
                        ensure((1..=63).contains(&timeline))?;
                    }
                    ensure(r.u32()? == 0)?;
                }
                ensure(r.u32()? == 0 && r.u32()? == 0)?;
                r.ptr()?;
                let id = r.u64()?;
                if let Some(&known) = self.queues.get(&id) {
                    ensure(known == timeline as u8)?;
                } else {
                    ensure(self.queues.is_empty())?;
                    self.insert(id, Kind::Queue, None)?;
                    self.queues.insert(id, timeline as u8);
                }
                w.u64(1);
                w.u64(id);
            }
            _ => return Err(Fatal),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(vk: &mut Vulkan, op: u32, request: &Writer) -> Result<Vec<u8>> {
        let mut r = Reader::new(&request.0);
        let mut w = Writer::default();
        vk.discover(op, &mut r, &mut w)?;
        ensure(r.remaining() == 0)?;
        Ok(w.0)
    }

    #[test]
    fn extension_query_reports_exact_capacity_and_rejects_unknown_device_requests() {
        let mut vk = Vulkan::soft().unwrap();
        vk.insert(17, Kind::Physical, None).unwrap();
        for (capacity, count, result) in [(0, 4, 0), (1, 1, 5), (4, 4, 0), (u32::MAX, 4, 0)] {
            let mut input = Writer::default();
            input.u64(17);
            input.u64(0);
            input.u64(1);
            input.u32(capacity);
            input.u64(capacity.into());
            let bytes = query(&mut vk, 14, &input).unwrap();
            let mut r = Reader::new(&bytes);
            assert_eq!(r.u32(), Ok(result));
            r.ptr().unwrap();
            assert_eq!(r.u32(), Ok(count));
            let n = if capacity == 0 { 0 } else { count as usize };
            r.array(n).unwrap();
            for name in [b"VK_KHR_storage_buffer_storage_class".as_slice(), b"VK_EXT_memory_budget",
                b"VK_KHR_create_renderpass2", b"VK_KHR_depth_stencil_resolve"].into_iter().take(n) {
                let raw = r.blob(256).unwrap();
                assert_eq!(&raw[..name.len()], name);
                assert!(raw[name.len()..].iter().all(|&b| b == 0));
                assert_eq!(r.u32(), Ok(1));
            }
            assert_eq!(r.remaining(), 0);
        }

        let mut input = Writer::default();
        input.u64(17);
        input.u64(1);
        input.chain(3, &[]);
        input.words(&[0, 1]);
        input.u64(1);
        input.chain(2, &[]);
        input.words(&[0, 0, 1]);
        input.u64(1);
        input.words(&[1f32.to_bits(), 0]);
        input.u64(0);
        input.u32(1);
        input.u64(1);
        input.u64(29);
        input.0.extend_from_slice(b"VK_KHR_buffer_device_address\0\0\0\0");
        for n in [0, 0, 1, 18] { input.u64(n); }
        let mut expected = Writer::default();
        expected.u32((-7i32) as u32);
        expected.u64(1);
        expected.u64(0);
        assert_eq!(query(&mut vk, 11, &input), Ok(expected.0));
        assert!(!vk.objects.contains_key(&18));
    }

    #[test]
    fn vertex_formats_only_advertise_supported_fetch_widths() {
        let mut vk = Vulkan::soft().unwrap();
        vk.insert(17, Kind::Physical, None).unwrap();
        for format in 99..=110 {
            for op in [4, 149] {
                let mut input = Writer::default();
                input.u64(17);
                input.u32(format);
                input.u64(1);
                let mut expected = Writer::default();
                expected.u64(1);
                if op == 149 {
                    input.chain(FORMAT_2, &[]);
                    expected.chain(FORMAT_2, &[]);
                }
                expected.words(&[0, 0, if matches!(format, 100 | 103 | 106 | 109) { 0x40 } else { 0 }]);
                assert_eq!(query(&mut vk, op, &input), Ok(expected.0));
            }
        }
    }

    #[test]
    fn formats_samples_and_extensions_follow_the_image_caps() {
        let mut vk = Vulkan::soft().unwrap();
        vk.insert(17, Kind::Physical, None).unwrap();
        let native = ImageCaps::default();
        let full = vk.caps.images;
        for (caps, format, features, usages) in [
            (native, 37, 0xD181, 0x17), (native, 97, 0xC000, 3), (native, 126, 0xC000, 3),
            (ImageCaps { half_float: true, ..native }, 97, 0xD181, 0x17), (ImageCaps { depth: true, ..native }, 126, 0xC200, 0x23),
            (full, 44, 0xDD81, 0x17), (full, 97, 0xDD81, 0x17), (full, 126, 0xCE00, 0x23),
            (full, 129, 0, 0), (full, 130, 0, 0), // D24S8 and D32FS8
        ] {
            vk.caps.images = caps;
            let mut query_format = Writer::default();
            query_format.u64(17);
            query_format.u32(format);
            query_format.u64(1);
            let mut expected = Writer::default();
            expected.u64(1);
            expected.words(&[features, features, 0]);
            assert_eq!(query(&mut vk, 4, &query_format), Ok(expected.0));
            for (usage, tiling) in (0..0x80).flat_map(|usage| [(usage, 0), (usage, 1)]) {
                let mut image = Writer::default();
                image.u64(17);
                image.words(&[format, 1, tiling, usage, 0]);
                image.u64(1);
                let reply = query(&mut vk, 5, &image).unwrap();
                let attachment = usage & 0x30 != 0;
                let ok = usage != 0 && usage & !(usages | 0x40) == 0 && (usage & 0x40 == 0 || attachment);
                assert_eq!(&reply[..4], &(if ok { 0i32 } else { -11 }).to_le_bytes(), "{format} {usage:x}");
                let samples = match ok {
                    false => 0,
                    true if caps == full && attachment && usage & 4 == 0 && tiling == 0 => 5,
                    true => 1,
                };
                assert_eq!(reply[32..36], u32::to_le_bytes(samples), "{format} {usage:x}");
            }
        }
        let mut input = Writer::default();
        input.u64(17);
        input.u64(1);
        input.chain(PROPERTIES_2, &[DEPTH_RESOLVE]);
        for (caps, samples, resolve, extensions) in [(native, 1u32, 0u32, 2u32), (full, 5, 1, 4)] {
            vk.caps.images = caps;
            let properties = query(&mut vk, 148, &input).unwrap();
            let body = properties.len() - 868;
            assert_eq!(properties[body - 16..body - 12], resolve.to_le_bytes());
            // framebufferColorSampleCounts and framebufferDepthSampleCounts.
            let limits = body + 308;
            for at in [400, 404] { assert_eq!(properties[limits + at..limits + at + 4], samples.to_le_bytes()); }
            let mut names = Writer::default();
            names.u64(17);
            names.u64(0);
            names.u64(1);
            names.u32(0);
            names.u64(0);
            assert_eq!(query(&mut vk, 14, &names).unwrap()[12..16], extensions.to_le_bytes());
        }
    }

    #[test]
    fn golden_limits_and_struct_array_partial_lengths() {
        let mut vk = Vulkan::soft().unwrap();
        vk.insert(17, Kind::Physical, None).unwrap();
        let mut input = Writer::default();
        input.u64(17);
        input.u64(1);
        assert_eq!(query(&mut vk, 3, &input).unwrap().len(), 8 + 220);
        let props = query(&mut vk, 6, &input).unwrap();
        assert_eq!(props.len(), 8 + 868);
        assert_eq!(props[8 + 292..8 + 308], [0; 16]);
        let limits = &props[8 + 308..];
        for (byte, len) in [(216, 3u64), (240, 3), (292, 2), (308, 2), (468, 2), (484, 2)] {
            assert_eq!(limits[byte..byte + 8], len.to_le_bytes());
        }
        assert_eq!(query(&mut vk, 8, &input), Err(Fatal));
        input.u64(32);
        input.u64(16);
        let memory = query(&mut vk, 8, &input).unwrap();
        assert_eq!(memory.len(), 8 + 472);
        assert_eq!(memory[20..24], 6u32.to_le_bytes());
        input.0.truncate(16);
        input.chain(MEMORY_2, &[]);
        input.u64(32);
        input.u64(16);
        let memory2 = query(&mut vk, 152, &input).unwrap();
        assert_eq!(memory2.len(), 8 + 484);
        assert_eq!(memory2[20..], memory[8..]);
        input.0.truncate(16);
        input.chain(PROPERTIES_2, PROPERTIES);
        let props2 = query(&mut vk, 148, &input).unwrap();
        assert_eq!(props2.len(), 8 + 880 + 188 + 28);
        // The last pNext is Maintenance3. Its body precedes the ID fields.
        let first = input.0.len() - 8;
        assert_eq!(props2[first + 4..first + 12], vk.budget.to_le_bytes());
        assert_eq!(props2[props2.len() - 868..], props[8..]);
        input.0.truncate(16);
        input.chain(FEATURES_2, FEATURES);
        assert_eq!(query(&mut vk, 147, &input).unwrap().len(), 8 + 232 + 120);
        input.0.truncate(16);
        input.chain(FEATURES_2, &[FEATURES[0], FEATURES[0]]);
        assert_eq!(query(&mut vk, 147, &input), Err(Fatal));
    }

    #[test]
    fn physical_group_uses_guest_handle_and_queue_timeline_checks_its_range() {
        let mut vk = Vulkan::soft().unwrap();
        vk.insert(1, Kind::Instance, None).unwrap();
        let mut input = Writer::default();
        input.u64(1);
        input.u64(1);
        input.u32(1);
        input.u64(1);
        let id = (1u64 << 62) + 2;
        input.u64(id);
        query(&mut vk, 2, &input).unwrap();
        input.0.truncate(28);
        input.chain(GROUP, &[]);
        input.u64(32);
        input.zeros(32 * 8);
        let group = query(&mut vk, 143, &input).unwrap();
        assert_eq!(group.len(), 24 + 284);
        assert_eq!(group[48..56], id.to_le_bytes());
        vk.insert(3, Kind::Device, None).unwrap();
        for index in [0, 64, 63] {
            let mut queue = Writer::default();
            queue.u64(3);
            queue.u64(1);
            queue.chain(QUEUE_INFO, &[TIMELINE]);
            queue.words(&[index, 0, 0, 0]);
            queue.u64(1);
            queue.u64(4);
            let result = query(&mut vk, 155, &queue);
            assert_eq!(result.is_ok(), index == 63);
        }
        assert_eq!(vk.queues.get(&4), Some(&63));
    }
}
