//! Translate the single-color, optional depth render pass supported by VkExec.
//! The wire carries attachment indices, while the executor takes image handles.

use super::*;

const DEPTH_RESOLVE: u32 = 1000199001;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Attachment {
    format: ImageFormat,
    samples: Samples,
}

/// The attachments of a pass and the index of each one the subpass uses.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Attachments {
    list: [Option<Attachment>; 4],
    color: usize,
    depth: Option<usize>,
    /// Take the resolved samples of the color and the depth attachment.
    resolve: [Option<usize>; 2],
}

impl Attachments {
    fn count(&self) -> usize { self.list.iter().flatten().count() }

    fn targets(&self) -> [Option<Attachment>; 2] { [self.list[self.color], self.depth.and_then(|i| self.list[i])] }

    /// With one subpass, resolve attachments do not take part.
    pub(super) fn compatible(&self, other: &Self) -> bool { self.targets() == other.targets() }

    fn samples(&self) -> Samples { self.list[self.color].map_or(Samples::One, |a| a.samples) }

    /// Every attachment must have one role, formats and samples that suit it,
    /// and a backend that renders to them.
    fn check(&self, caps: &ImageCaps) -> Result<()> {
        let mut roles = [Some(self.color), self.depth, self.resolve[0], self.resolve[1]];
        roles.sort_unstable();
        ensure(roles.windows(2).all(|w| w[0].is_none() || w[0] != w[1]))?;
        ensure(roles.iter().flatten().count() == self.count())?;
        let get = |i: usize| self.list.get(i).copied().flatten().ok_or(Fatal);
        let color = get(self.color)?;
        ensure(!color.format.is_depth() && (caps.half_float || color.format != ImageFormat::Rgba16F))?;
        ensure(caps.multisample || color.samples == Samples::One)?;
        let depth = self.depth.map(get).transpose()?;
        ensure(depth.is_none_or(|d| caps.depth && d.format.is_depth() && d.samples == color.samples))?;
        for (from, to) in [Some(color), depth].into_iter().zip(self.resolve) {
            let Some(to) = to else { continue };
            let from = from.ok_or(Fatal)?;
            ensure(from.samples == Samples::Four)?;
            ensure(get(to)? == Attachment { samples: Samples::One, ..from })?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct Pass {
    pub(super) attachments: Attachments,
    clear: [bool; 4],
}

pub(super) struct Framebuffer {
    attachments: Attachments,
    color: Handle,
    depth: Option<Handle>,
    resolve: [Option<Handle>; 2],
    area: [u32; 4],
}

/// None for VK_ATTACHMENT_UNUSED.
fn reference(r: &mut Reader<'_>, v2: bool) -> Result<Option<usize>> {
    if v2 { r.header(1000109001)?; }
    let index = r.u32()? as usize;
    r.u32()?; // layout
    if v2 { r.u32()?; } // aspect mask
    Ok((index != u32::MAX as usize).then_some(index))
}

impl Pass {
    pub(super) fn read(r: &mut Reader<'_>, v2: bool, caps: &ImageCaps) -> Result<Self> {
        r.ptr()?;
        r.header(if v2 { 1000109004 } else { 38 })?;
        ensure(r.u32()? == 0)?;
        let count = r.count()?;
        ensure((1..=4).contains(&count))?;
        let mut list = [None; 4];
        let mut clear = [false; 4];
        for i in 0..count {
            if v2 { r.header(1000109000)?; }
            ensure(r.u32()? == 0)?;
            list[i] = Some(Attachment { format: resources::format(r.u32()?)?, samples: resources::samples(r.u32()?)? });
            let load = r.u32()?;
            ensure(load <= 2)?;
            clear[i] = load == 1;
            r.skip(5 * 4)?; // store, stencil load/store, layouts
        }
        ensure(r.count()? == 1)?;
        let mut resolve = [None; 2];
        if v2 && !r.chain(1000109002, &[DEPTH_RESOLVE])?.is_empty() {
            let (depth, _stencil) = (r.u32()?, r.u32()?);
            if r.present()? { resolve[1] = reference(r, v2)?; }
            ensure(resolve[1].is_none() || depth == 1)?; // SAMPLE_ZERO, the one mode reported
        }
        ensure(r.u32()? == 0 && r.u32()? == 0)?;
        if v2 { ensure(r.u32()? == 0)?; } // no multiview
        ensure(r.count()? == 0 && r.count()? == 1)?;
        let color = reference(r, v2)?.ok_or(Fatal)?;
        if r.optional(1)? { resolve[0] = reference(r, v2)?; }
        let depth = if r.present()? { reference(r, v2)? } else { None };
        let attachments = Attachments { list, color, depth, resolve };
        attachments.check(caps)?;
        ensure(r.count()? == 0)?;
        for _ in 0..r.count()? {
            if v2 { r.header(1000109003)?; }
            r.skip(if v2 { 32 } else { 28 })?;
        }
        if v2 { ensure(r.count()? == 0)?; }
        Ok(Self { attachments, clear })
    }

    fn clears(&self, r: &mut Reader<'_>) -> Result<Clear> {
        let n = r.count()?;
        ensure(n <= self.attachments.count())?;
        let mut clear = Clear { color: None, depth: None };
        for (index, required) in self.clear.into_iter().enumerate() {
            if index >= n {
                ensure(!required)?;
                continue
            }
            // Both color and depth/stencil travel through the uint32[4] member.
            ensure(r.u32()? == 0 && r.u32()? == 2)?;
            r.array(4)?;
            let words = four_words(r)?;
            // A resolve replaces whatever its target held inside the render area.
            if required && !self.attachments.resolve.contains(&Some(index)) {
                if index == self.attachments.color { clear.color = Some(words.map(f32::from_bits)); }
                else { clear.depth = Some(f32::from_bits(words[0])); }
            }
        }
        Ok(clear)
    }
}

impl Framebuffer {
    pub(super) fn read(vk: &Vulkan, r: &mut Reader<'_>, passes: &FastMap<u64, Pass>) -> Result<Self> {
        r.ptr()?;
        r.header(37)?;
        ensure(r.u32()? == 0)?; // no imageless attachments
        let attachments = passes.get(&r.u64()?).ok_or(Fatal)?.attachments;
        let n = r.count()?;
        ensure(n == attachments.count())?;
        let mut images = Vec::new();
        for _ in 0..n { images.push(vk.get(r.u64()?, Kind::View)?); }
        let (width, height) = (r.u32()?, r.u32()?);
        ensure(r.u32()? == 1)?;
        for (&image, attachment) in images.iter().zip(attachments.list.iter().flatten()) {
            let info = vk.image_info(image)?;
            ensure((width, height) == (info.width, info.height))?;
            ensure((info.format, info.samples) == (attachment.format, attachment.samples))?;
        }
        let color = images[attachments.color];
        let depth = attachments.depth.map(|i| images[i]);
        let resolve = attachments.resolve.map(|i| i.map(|i| images[i]));
        Ok(Self { attachments, color, depth, resolve, area: [0, 0, width, height] })
    }

    pub(super) fn begin(&self, r: &mut Reader<'_>, pass: &Pass, v2: bool) -> Result<(RecordCmd, [u32; 4])> {
        ensure(pass.attachments == self.attachments)?;
        let area @ [x, y, w, h] = four_words(r)?;
        ensure(w > 0 && h > 0 && w <= self.area[2].saturating_sub(x) && h <= self.area[3].saturating_sub(y))?;
        let clear = pass.clears(r)?;
        // A load pass can restrict every draw to the render area. VkExec's
        // attachment clears cover the whole image, including outside scissors.
        ensure(area == self.area || (clear.color.is_none() && clear.depth.is_none()))?;
        if v2 { r.ptr()?; r.header(1000109005)?; }
        ensure(r.u32()? == 0)?; // inline
        let [color, depth] = self.resolve;
        let resolve = (color.is_some() || depth.is_some()).then_some(Resolve { color, depth, area });
        Ok((RecordCmd::BeginRenderPass { color: self.color, depth: self.depth, clear, resolve }, area))
    }
}

/// Vertex and instance streams are separate fixed slots in the executor.
/// Each entry maps a slot to a Vulkan binding and its byte stride.
#[derive(Clone, Copy)]
pub(super) struct DrawConfig {
    pub(super) streams: [Option<(usize, u32)>; 2],
    pub(super) viewport: Option<[f32; 6]>,
    pub(super) scissor: Option<[u32; 4]>,
    pub(super) attachments: Attachments,
}

pub(super) fn four_words(r: &mut Reader<'_>) -> Result<[u32; 4]> {
    Ok([r.u32()?, r.u32()?, r.u32()?, r.u32()?])
}

pub(super) fn viewport(r: &mut Reader<'_>) -> Result<[f32; 6]> {
    Ok([r.u32()?, r.u32()?, r.u32()?, r.u32()?, r.u32()?, r.u32()?].map(f32::from_bits))
}

pub(super) fn stage(vk: &Vulkan, r: &mut Reader<'_>) -> Result<(u32, Handle, String)> {
    r.header(18)?;
    ensure(r.u32()? == 0)?;
    let stage = r.u32()?;
    let shader = vk.get(r.u64()?, Kind::Shader)?;
    let entry = r.string()?;
    if r.present()? {
        // VkExec takes an entry point without specialization overrides.
        ensure(r.count()? == 0 && r.u64()? == 0)?;
        r.array(0)?;
    }
    Ok((stage, shader, entry))
}

fn state(r: &mut Reader<'_>, ty: u32) -> Result<bool> {
    let present = r.present()?;
    if present { r.header(ty)?; ensure(r.u32()? == 0)?; }
    Ok(present)
}

pub(super) fn vertex_components(format: u32) -> Option<u32> {
    match format {
        100 => Some(1), 103 => Some(2), 106 => Some(3), 109 => Some(4), // R32 through R32G32B32A32 SFLOAT
        _ => None,
    }
}

fn vertex_input(r: &mut Reader<'_>, streams: &mut [Option<(usize, u32)>; 2]) -> Result<DrawVertexLayout> {
    let mut layout = DrawVertexLayout::default();
    if !state(r, 19)? { return Ok(layout) }
    let n = r.count()?;
    ensure(n <= streams.len())?;
    for _ in 0..n {
        let binding = r.u32()? as usize;
        let stride = r.u32()?;
        let step = r.u32()? as usize;
        ensure(binding < streams.len() && (4..=2048).contains(&stride) && stride % 4 == 0)?;
        ensure(streams.iter().flatten().all(|&(i, _)| i != binding))?;
        let stream = streams.get_mut(step).ok_or(Fatal)?;
        ensure(stream.replace((binding, stride)).is_none())?;
        if step == 0 { layout.vertex_words = (stride / 4).try_into().map_err(|_| Fatal)?; }
        else { layout.instance_words = (stride / 4).try_into().map_err(|_| Fatal)?; }
    }
    let mut locations = std::collections::HashSet::new();
    for _ in 0..r.count()? {
        let [location, binding, format, offset] = four_words(r)?;
        ensure(location < 16 && locations.insert(location))?;
        let words = vertex_components(format).ok_or(Fatal)?;
        let (step, stride) = streams.iter().enumerate().find_map(|(step, stream)| {
            stream.filter(|&(i, _)| i == binding as usize).map(|(_, stride)| (step, stride))
        }).ok_or(Fatal)?;
        ensure(offset % 4 == 0 && words * 4 <= stride.saturating_sub(offset))?;
        layout.attrs.push(VertexAttr {
            location: location.try_into().map_err(|_| Fatal)?,
            step: if step == 0 { VertexStep::Vertex } else { VertexStep::Instance },
            word_offset: (offset / 4).try_into().map_err(|_| Fatal)?,
            words: words.try_into().map_err(|_| Fatal)?,
        });
    }
    Ok(layout)
}

fn compare(op: u32) -> Result<CompareOp> {
    Ok(match op {
        0 => CompareOp::Never,
        1 => CompareOp::Less,
        2 => CompareOp::Equal,
        3 => CompareOp::LessOrEqual,
        4 => CompareOp::Greater,
        5 => CompareOp::NotEqual,
        6 => CompareOp::GreaterOrEqual,
        7 => CompareOp::Always,
        _ => return Err(Fatal),
    })
}

/// Source factor, destination factor and operation of one half of a blend.
fn blending(equation: [u32; 3]) -> Result<Blend> {
    match equation {
        [1, 0, 0] => Ok(Blend::Replace),
        [1, 7, 0] => Ok(Blend::Over),
        [1, 1, 0] => Ok(Blend::Add),
        [_, _, 4] => Ok(Blend::Max), // factors do not apply
        _ => Err(Fatal),
    }
}

pub(super) fn pipeline(vk: &Vulkan, r: &mut Reader<'_>, passes: &FastMap<u64, Pass>)
    -> Result<(GraphicsPipelineDesc, DrawConfig)> {
    r.header(28)?;
    ensure(r.u32()? & !7 == 0 && r.count()? == 2)?;
    let (mut vertex, mut fragment) = (None, None);
    for _ in 0..2 {
        let (stage, shader, entry) = stage(vk, r)?;
        match stage {
            1 => vertex = Some((shader, entry)),
            16 => fragment = Some((shader, entry)),
            _ => return Err(Fatal),
        }
    }
    let (vertex_module, vertex_entry) = vertex.ok_or(Fatal)?;
    let (fragment_module, fragment_entry) = fragment.ok_or(Fatal)?;
    let mut streams = [None; 2];
    let vertex_layout = vertex_input(r, &mut streams)?;
    if state(r, 20)? { ensure(r.u32()? == 3 && r.u32()? == 0)?; } // triangle list
    r.null()?; // no tessellation
    let mut view = None;
    let mut scissor = None;
    if state(r, 22)? {
        ensure(r.u32()? == 1)?;
        if r.optional(1)? { view = Some(viewport(r)?); }
        ensure(r.u32()? == 1)?;
        if r.optional(1)? { scissor = Some(four_words(r)?); }
    }
    let mut cull = Cull::None;
    let mut front_ccw = true;
    if state(r, 23)? {
        ensure(r.u32()? == 0 && r.u32()? == 0 && r.u32()? == 0)?;
        cull = match r.u32()? {
            0 => Cull::None, 1 => Cull::Front, 2 => Cull::Back, _ => return Err(Fatal),
        };
        let front = r.u32()?;
        ensure(front <= 1 && r.u32()? == 0)?;
        front_ccw = front == 0;
        r.skip(16)?; // depth bias factors and line width
    }
    let mut samples = Samples::One;
    let mut alpha_to_coverage = false;
    if state(r, 24)? {
        samples = resources::samples(r.u32()?)?;
        ensure(r.u32()? == 0)?; // no sample shading
        r.u32()?;
        let every = (1 << samples.count()) - 1;
        if r.optional(1)? { ensure(r.u32()? & every == every)?; }
        alpha_to_coverage = r.u32()? != 0;
        ensure(r.u32()? == 0)?; // no alpha to one
    }
    let (mut depth_test, mut depth_write, mut depth_compare) = (false, false, CompareOp::default());
    if state(r, 25)? {
        depth_test = r.u32()? != 0;
        depth_write = r.u32()? != 0 && depth_test;
        depth_compare = compare(r.u32()?)?;
        ensure(r.u32()? == 0 && r.u32()? == 0)?;
        r.skip(16 * 4)?;
    }
    let mut blend = Blend::Replace;
    if state(r, 26)? {
        ensure(r.u32()? == 0)?;
        r.u32()?; // logicOp
        ensure(r.count()? == 1)?;
        let enabled = r.u32()? != 0;
        let [color, alpha] = [[r.u32()?, r.u32()?, r.u32()?], [r.u32()?, r.u32()?, r.u32()?]];
        if enabled {
            blend = blending(color)?;
            ensure(blend == blending(alpha)?)?;
        }
        ensure(r.u32()? == 15)?;
        r.array(4)?;
        r.skip(16)?;
    }
    if state(r, 27)? {
        for _ in 0..r.count()? {
            match r.u32()? {
                0 => view = None,
                1 => scissor = None,
                _ => return Err(Fatal),
            }
        }
    }
    let layout = vk.get(r.u64()?, Kind::PipelineLayout)?;
    let attachments = passes.get(&r.u64()?).ok_or(Fatal)?.attachments;
    ensure(r.u32()? == 0 && (!depth_test || attachments.depth.is_some()) && samples == attachments.samples())?;
    // The pass has checked the depth and the samples of its attachments.
    ensure(!alpha_to_coverage || vk.caps.images.multisample)?;
    Ok((GraphicsPipelineDesc {
        vertex_module, vertex_entry, fragment_module, fragment_entry, layout, vertex_layout,
        cull, front_ccw, depth_test, depth_write, depth_compare, blend, samples, alpha_to_coverage,
    }, DrawConfig { streams, viewport: view, scissor, attachments }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single(format: ImageFormat) -> Attachments {
        let color = Attachment { format, samples: Samples::One };
        Attachments { list: [Some(color), None, None, None], color: 0, depth: None, resolve: [None; 2] }
    }

    #[test]
    fn partial_render_areas_must_fit_and_cannot_clear_outside_the_rect() {
        let attachments = single(ImageFormat::Bgra8);
        let fb = Framebuffer { attachments, color: Handle(10), depth: None, resolve: [None; 2], area: [0, 0, 32, 16] };
        let begin = |area: [u32; 4], clear, v2| -> Result<_> {
            let pass = Pass { attachments, clear: [clear, false, false, false] };
            let mut w = Writer::default();
            w.words(&area);
            w.u32(1);
            w.u64(1);
            w.words(&[0, 2]);
            w.array(&[0; 4]);
            if v2 { w.u64(1); w.chain(1000109005, &[]); }
            w.u32(0);
            let mut r = Reader::new(&w.0);
            let result = fb.begin(&mut r, &pass, v2)?;
            ensure(r.remaining() == 0)?;
            Ok(result)
        };
        for v2 in [false, true] {
            let area = [8, 2, 24, 8];
            let (cmd, clipped) = begin(area, false, v2).unwrap();
            assert_eq!(clipped, area);
            assert!(matches!(cmd, RecordCmd::BeginRenderPass {
                color: Handle(10), depth: None, clear: Clear { color: None, depth: None }, resolve: None,
            }));
            assert!(begin(area, true, v2).is_err());
            assert!(begin(fb.area, true, v2).is_ok());
            for bad in [[8, 2, 25, 8], [0, 12, 8, 5], [0, 0, 0, 1], [u32::MAX, 0, 1, 1]] {
                assert!(begin(bad, false, v2).is_err());
            }
        }
    }

    #[test]
    fn graphics_stages_and_fixed_state_decode_in_wire_order() {
        let mut vk = Vulkan::soft().unwrap();
        vk.insert(11, Kind::Shader, Some(Handle(101))).unwrap();
        vk.insert(12, Kind::Shader, Some(Handle(102))).unwrap();
        vk.insert(13, Kind::PipelineLayout, Some(Handle(103))).unwrap();
        let attachments = single(ImageFormat::Rgba8);
        let passes = FastMap::from_iter([(14, Pass { attachments, clear: [false; 4] })]);
        let mut w = Writer::default();
        w.chain(28, &[]);
        w.words(&[0, 2]);
        w.u64(2);
        for (stage, shader) in [(16, 12), (1, 11)] {
            w.chain(18, &[]);
            w.words(&[0, stage]);
            w.u64(shader);
            w.u64(5);
            w.0.extend_from_slice(b"main\0\0\0\0");
            w.u64(0);
        }
        w.u64(0); // vertex input
        w.u64(1);
        w.chain(20, &[]);
        w.words(&[0, 3, 0]);
        w.u64(0); // tessellation
        w.u64(1);
        w.chain(22, &[]);
        w.words(&[0, 1]);
        w.u64(0); // dynamic viewport
        w.u32(1);
        w.u64(1); // one VkRect2D, four scalar fields
        w.words(&[0, 0, 32, 16]);
        w.u64(1);
        w.chain(23, &[]);
        w.words(&[0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 1f32.to_bits()]);
        w.u64(1);
        w.chain(24, &[]);
        w.words(&[0, 1, 0, 0]);
        w.u64(0);
        let alpha_to_coverage = w.0.len();
        w.words(&[0, 0]);
        w.u64(0); // depth
        w.u64(1);
        w.chain(26, &[]);
        w.words(&[0, 0, 0, 1]);
        w.u64(1);
        w.words(&[1, 1, 7, 0, 1, 7, 0, 15]);
        w.array(&[0; 4]);
        w.u64(1);
        w.chain(27, &[]);
        w.words(&[0, 1]);
        w.array(&[0]);
        w.u64(13);
        w.u64(14);
        w.u32(0);
        let mut r = Reader::new(&w.0);
        let (desc, draw) = pipeline(&vk, &mut r, &passes).unwrap();
        assert_eq!(r.remaining(), 0);
        assert_eq!((desc.vertex_module, desc.fragment_module), (Handle(101), Handle(102)));
        assert_eq!(desc.vertex_entry, "main");
        assert_eq!(desc.cull, Cull::Back);
        assert!(desc.blend == Blend::Over && desc.front_ccw);
        assert_eq!(draw.viewport, None);
        assert_eq!(draw.scissor, Some([0, 0, 32, 16]));
        assert!(!desc.alpha_to_coverage);
        w.0[alpha_to_coverage] = 1;
        assert!(pipeline(&vk, &mut Reader::new(&w.0), &passes).unwrap().0.alpha_to_coverage);
        vk.caps.images = ImageCaps::default();
        assert!(pipeline(&vk, &mut Reader::new(&w.0), &passes).is_err());
    }

    #[test]
    fn clear_values_follow_attachment_indices_and_require_both_union_tags() {
        let mut w = Writer::default();
        w.u64(1);
        w.chain(38, &[]);
        w.words(&[0, 2]);
        w.u64(2);
        for format in [126, 37] {
            w.words(&[0, format, 1, 1, 0, 2, 1, 0, 1]);
        }
        w.u32(1);
        w.u64(1);
        w.words(&[0, 0, 0]);
        w.u64(0); // input
        w.u32(1);
        w.u64(1);
        w.words(&[1, 2]); // color at 1
        w.u64(0); // resolve
        w.u64(1);
        w.words(&[0, 3]); // depth at 0
        w.zeros(24); // preserve and dependency arrays
        let mut r = Reader::new(&w.0);
        let caps = ImageCaps { depth: true, ..ImageCaps::default() };
        let pass = Pass::read(&mut r, false, &caps).unwrap();
        assert_eq!(r.remaining(), 0);
        assert!(Pass::read(&mut Reader::new(&w.0), false, &ImageCaps::default()).is_err());

        let mut values = Writer::default();
        values.u32(2);
        values.u64(2);
        for color in [[0.25f32, 0., 0., 0.], [1., 0.5, 0., 1.]] {
            values.words(&[0, 2]);
            values.array(&color.map(f32::to_bits));
        }
        assert_eq!(values.0.len(), 12 + 2 * 32);
        let clear = pass.clears(&mut Reader::new(&values.0)).unwrap();
        assert_eq!(clear.color, Some([1., 0.5, 0., 1.]));
        assert_eq!(clear.depth, Some(0.25));
        for offset in [12, 16, 20, 44, 48, 52] {
            values.0[offset] ^= 1;
            assert!(pass.clears(&mut Reader::new(&values.0)).is_err());
            values.0[offset] ^= 1;
        }
    }

    #[test]
    fn vertex_steps_select_host_slots_and_reject_attributes_outside_stride() {
        let mut w = Writer::default();
        w.u64(1);
        w.chain(19, &[]);
        w.words(&[0, 2]);
        w.u64(2);
        w.words(&[0, 16, 1, 1, 8, 0]);
        w.u32(2);
        w.u64(2);
        w.words(&[0, 1, 103, 0, 1, 0, 109, 0]);
        let mut streams = [None; 2];
        let layout = vertex_input(&mut Reader::new(&w.0), &mut streams).unwrap();
        assert_eq!(streams, [Some((1, 8)), Some((0, 16))]);
        assert_eq!((layout.vertex_words, layout.instance_words), (2, 4));
        assert_eq!(layout.attrs.len(), 2);
        let last = w.0.len() - 4;
        w.0[last] = 4;
        assert!(vertex_input(&mut Reader::new(&w.0), &mut [None; 2]).is_err());
    }

    #[test]
    fn multisampled_passes_resolve_color_and_depth_inside_the_render_area() {
        // Color, its resolve, depth and its resolve, as [format, samples, load].
        let usual = [[97, 4, 1], [97, 1, 2], [126, 4, 1], [126, 1, 2]];
        let full = ImageCaps { half_float: true, depth: true, multisample: true, blit: true };
        let read_with = |caps: ImageCaps, list: &[[u32; 3]], refs: [u32; 4], mode: u32| {
            let mut w = Writer::default();
            w.u64(1);
            w.chain(1000109004, &[]);
            w.words(&[0, list.len() as u32]);
            w.u64(list.len() as u64);
            for &[format, samples, load] in list {
                w.chain(1000109000, &[]);
                w.words(&[0, format, samples, load, 0, 2, 1, 0, 1]);
            }
            let [color, resolve, depth, depth_resolve] = refs;
            let reference = |w: &mut Writer, index: u32| {
                w.chain(1000109001, &[]);
                w.words(&[index, 2, 1]);
            };
            w.u32(1);
            w.u64(1);
            w.chain(1000109002, &[DEPTH_RESOLVE]);
            w.words(&[mode, 0]);
            w.u64(1);
            reference(&mut w, depth_resolve);
            w.words(&[0, 0, 0, 0]);
            w.u64(0); // input
            w.u32(1);
            w.u64(1);
            reference(&mut w, color);
            w.u64(1);
            reference(&mut w, resolve);
            w.u64(1);
            reference(&mut w, depth);
            w.zeros(12 * 3); // preserve, dependencies and views
            let mut r = Reader::new(&w.0);
            let pass = Pass::read(&mut r, true, &caps)?;
            assert_eq!(r.remaining(), 0);
            Ok::<_, Fatal>(pass)
        };
        let read = |list: &[[u32; 3]], refs, mode| read_with(full, list, refs, mode);
        let none = u32::MAX;
        for caps in [ImageCaps { half_float: false, ..full }, ImageCaps { depth: false, ..full }, ImageCaps { multisample: false, ..full }] {
            assert!(read_with(caps, &usual, [0, 1, 2, 3], 1).is_err(), "{caps:?}");
        }
        let pass = read(&usual, [0, 1, 2, 3], 1).unwrap();
        let attachments = pass.attachments;
        assert_eq!(attachments.samples(), Samples::Four);
        assert!(attachments.compatible(&read(&[usual[2], usual[0]], [1, none, 0, none], 0).unwrap().attachments));
        assert!(!attachments.compatible(&read(&usual[..2], [0, 1, none, none], 0).unwrap().attachments));
        assert!(!attachments.compatible(&single(ImageFormat::Rgba16F)));
        for (list, refs, mode) in [
            (usual, [0, 1, 2, 3], 2), // AVERAGE
            (usual, [0, 0, 2, 3], 1), (usual, [0, 1, 2, none], 1), (usual, [0, 1, 2, 4], 1), (usual, [2, 1, 0, 3], 1),
            ([[97, 1, 1], usual[1], usual[2], usual[3]], [0, 1, 2, 3], 1),
            ([usual[0], [37, 1, 2], usual[2], usual[3]], [0, 1, 2, 3], 1),
            ([usual[0], [97, 4, 2], usual[2], usual[3]], [0, 1, 2, 3], 1),
            ([[97, 2, 1], usual[1], usual[2], usual[3]], [0, 1, 2, 3], 1),
        ] { assert!(read(&list, refs, mode).is_err(), "{list:?} {refs:?} {mode}"); }

        let fb = Framebuffer { attachments, color: Handle(1), depth: Some(Handle(3)), resolve: [Some(Handle(2)), Some(Handle(4))],
            area: [0, 0, 8, 8] };
        let mut w = Writer::default();
        w.words(&[0, 0, 8, 8, 3]);
        w.u64(3);
        for words in [[2f32.to_bits(); 4], [9; 4], [0.5f32.to_bits(), 0, 0, 0]] {
            w.words(&[0, 2]);
            w.array(&words);
        }
        w.u32(0);
        let (cmd, area) = fb.begin(&mut Reader::new(&w.0), &pass, false).unwrap();
        assert_eq!(area, [0, 0, 8, 8]);
        assert!(matches!(cmd, RecordCmd::BeginRenderPass {
            color: Handle(1), depth: Some(Handle(3)), clear: Clear { color: Some([2., 2., 2., 2.]), depth: Some(0.5) },
            resolve: Some(Resolve { color: Some(Handle(2)), depth: Some(Handle(4)), area: [0, 0, 8, 8] }),
        }));
    }

    #[test]
    fn compare_ops_and_blend_equations_follow_the_vulkan_numbers() {
        use CompareOp::*;
        assert_eq!([0, 1, 2, 3, 4, 5, 6, 7].map(compare),
            [Never, Less, Equal, LessOrEqual, Greater, NotEqual, GreaterOrEqual, Always].map(Ok));
        assert_eq!(compare(8), Err(Fatal));
        for (equation, blend) in [
            ([1, 0, 0], Ok(Blend::Replace)), ([1, 7, 0], Ok(Blend::Over)), ([1, 1, 0], Ok(Blend::Add)), ([6, 7, 4], Ok(Blend::Max)),
            ([6, 7, 0], Err(Fatal)), ([1, 7, 1], Err(Fatal)), ([1, 1, 3], Err(Fatal)),
        ] { assert_eq!(blending(equation), blend, "{equation:?}"); }
    }
}
