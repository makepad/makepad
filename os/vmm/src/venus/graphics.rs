//! Translate the single-color, optional depth render pass supported by VkExec.
//! The wire carries attachment indices, while the executor takes image handles.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Attachments {
    formats: [u32; 2],
    color: usize,
    depth: Option<usize>,
}

impl Attachments {
    fn count(&self) -> usize { 1 + usize::from(self.depth.is_some()) }
}

#[derive(Clone, Copy)]
pub(super) struct Pass {
    pub(super) attachments: Attachments,
    clear: [bool; 2],
}

pub(super) struct Framebuffer {
    attachments: Attachments,
    color: Handle,
    depth: Option<Handle>,
    area: [u32; 4],
}

fn reference(r: &mut Reader<'_>, v2: bool) -> Result<usize> {
    if v2 { r.header(1000109001)?; }
    let index = r.u32()? as usize;
    r.u32()?; // layout
    if v2 { r.u32()?; } // aspect mask
    Ok(index)
}

impl Pass {
    pub(super) fn read(r: &mut Reader<'_>, v2: bool) -> Result<Self> {
        r.ptr()?;
        r.header(if v2 { 1000109004 } else { 38 })?;
        ensure(r.u32()? == 0)?;
        let count = r.count()?;
        ensure((1..=2).contains(&count))?;
        let mut formats = [0; 2];
        let mut clear = [false; 2];
        for i in 0..count {
            if v2 { r.header(1000109000)?; }
            ensure(r.u32()? == 0)?;
            formats[i] = r.u32()?;
            ensure(r.u32()? == 1)?; // single sample
            let load = r.u32()?;
            ensure(load <= 2)?;
            clear[i] = load == 1;
            r.skip(5 * 4)?; // store, stencil load/store, layouts
        }
        ensure(r.count()? == 1)?;
        if v2 { r.header(1000109002)?; }
        ensure(r.u32()? == 0 && r.u32()? == 0)?;
        if v2 { ensure(r.u32()? == 0)?; } // no multiview
        ensure(r.count()? == 0 && r.count()? == 1)?;
        let color = reference(r, v2)?;
        ensure(color < count && matches!(formats[color], 37 | 44))?;
        if r.optional(1)? { ensure(reference(r, v2)? == u32::MAX as usize)?; }
        let depth = if r.present()? {
            let index = reference(r, v2)?;
            if index == u32::MAX as usize { None } else {
                ensure(index < count && formats[index] == 126)?;
                Some(index)
            }
        } else { None };
        let attachments = Attachments { formats, color, depth };
        ensure(attachments.count() == count && r.count()? == 0)?;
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
            if required {
                if index == self.attachments.color { clear.color = Some(words.map(f32::from_bits)); }
                else { clear.depth = Some(f32::from_bits(words[0])); }
            }
        }
        Ok(clear)
    }
}

impl Framebuffer {
    pub(super) fn read(vk: &Vulkan, r: &mut Reader<'_>, passes: &HashMap<u64, Pass>) -> Result<Self> {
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
        for (&image, format) in images.iter().zip(attachments.formats) {
            let info = vk.image_info(image)?;
            ensure((width, height) == (info.width, info.height))?;
            ensure(info.format == resources::format(format)?)?;
        }
        let color = images[attachments.color];
        let depth = attachments.depth.map(|i| images[i]);
        Ok(Self { attachments, color, depth, area: [0, 0, width, height] })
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
        Ok((RecordCmd::BeginRenderPass { color: self.color, depth: self.depth, clear }, area))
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

pub(super) fn pipeline(vk: &Vulkan, r: &mut Reader<'_>, passes: &HashMap<u64, Pass>)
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
    if state(r, 24)? {
        ensure(r.u32()? == 1 && r.u32()? == 0)?;
        r.u32()?;
        if r.optional(1)? { ensure(r.u32()? & 1 != 0)?; }
        ensure(r.u32()? == 0 && r.u32()? == 0)?;
    }
    let (mut depth_test, mut depth_write) = (false, false);
    if state(r, 25)? {
        depth_test = r.u32()? != 0;
        depth_write = r.u32()? != 0 && depth_test;
        let compare = r.u32()?;
        ensure(!depth_test || compare == 1)?;
        ensure(r.u32()? == 0 && r.u32()? == 0)?;
        r.skip(16 * 4)?;
    }
    let mut blend = false;
    if state(r, 26)? {
        ensure(r.u32()? == 0)?;
        r.u32()?; // logicOp
        ensure(r.count()? == 1)?;
        blend = r.u32()? != 0;
        for _ in 0..2 {
            let factors = [r.u32()?, r.u32()?, r.u32()?];
            ensure(!blend || factors == [1, 7, 0])?; // premultiplied source over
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
    ensure(r.u32()? == 0 && (!depth_test || attachments.depth.is_some()))?;
    Ok((GraphicsPipelineDesc {
        vertex_module, vertex_entry, fragment_module, fragment_entry, layout, vertex_layout,
        cull, front_ccw, depth_test, depth_write, blend,
    }, DrawConfig { streams, viewport: view, scissor, attachments }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_render_areas_must_fit_and_cannot_clear_outside_the_rect() {
        let attachments = Attachments { formats: [44, 0], color: 0, depth: None };
        let fb = Framebuffer { attachments, color: Handle(10), depth: None, area: [0, 0, 32, 16] };
        let begin = |area: [u32; 4], clear, v2| -> Result<_> {
            let pass = Pass { attachments, clear: [clear, false] };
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
                color: Handle(10), depth: None, clear: Clear { color: None, depth: None },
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
        let attachments = Attachments { formats: [37, 0], color: 0, depth: None };
        let passes = HashMap::from([(14, Pass { attachments, clear: [false; 2] })]);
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
        assert!(desc.blend && desc.front_ccw);
        assert_eq!(draw.viewport, None);
        assert_eq!(draw.scissor, Some([0, 0, 32, 16]));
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
        let pass = Pass::read(&mut r, false).unwrap();
        assert_eq!(r.remaining(), 0);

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
}
