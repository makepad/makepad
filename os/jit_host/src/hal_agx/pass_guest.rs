// SPDX-License-Identifier: MIT OR Apache-2.0
//! Resolve one Vulkan pass in its owning context. Only compiled host shaders and
//! snapshots of parameters go into the read-only Apple9 command arena.
#![forbid(unsafe_code)]

use super::*;
use makepad_os_agx_isa::gpu_exec::{self as vk, Cmd, GpuError, GpuMem, MemId};
use std::borrow::Cow;
use std::collections::hash_map::Entry;

fn span(mem: GpuMem, offset: u64, len: u64) -> Result<u64, GpuError> {
    let end = offset.checked_add(len).filter(|&n| n <= mem.len).ok_or(GpuError::OutOfBounds)?;
    if mem.va.checked_add(end).is_none_or(|va| va > EXEC) { return Err(GpuError::OutOfBounds); }
    Ok(mem.va + offset)
}

fn format(image: vk::ImageFormat) -> Result<PixelFormat, GpuError> {
    match image {
        vk::ImageFormat::Rgba8 => Ok(PixelFormat::R8G8B8A8Unorm),
        vk::ImageFormat::Bgra8 => Ok(PixelFormat::B8G8R8A8Unorm),
        vk::ImageFormat::D32F => Err(GpuError::Unsupported),
    }
}

fn sampler(info: vk::SamplerCreateInfo) -> SamplerDesc {
    let filter = |f| match f {
        vk::FilterMode::Linear => FilterMode::Linear,
        vk::FilterMode::Nearest => FilterMode::Nearest,
    };
    let wrap = |w| match w {
        vk::WrapMode::Repeat => AddressMode::Repeat,
        vk::WrapMode::ClampToEdge => AddressMode::ClampToEdge,
    };
    SamplerDesc {
        mag_filter: filter(info.mag_filter), min_filter: filter(info.min_filter),
        wrap_s: wrap(info.wrap_u), wrap_t: wrap(info.wrap_v),
        ..Default::default()
    }
}

/// A checked guest span, consumed only by the CPU after preceding work retires.
/// The VDM receives a separate read-only array of rebased u32 vertex numbers.
pub(crate) struct IndexSource {
    pub va: u64,
    pub ty: vk::IndexType,
    pub count: u32,
    pub base: i32,
    pub vertices: u64,
}

pub(crate) fn record_guest<'a>(
    space: &mut dyn CommandSpace,
    cmds: &[Cmd<'_>],
    memory: impl Fn(MemId) -> Result<GpuMem, GpuError>,
    pipeline: impl Fn(vk::DrawProgId) -> Result<&'a AgxDrawBinary, GpuError>,
    mut reserve_indices: impl FnMut(IndexSource) -> Result<u64, GpuError>,
) -> Result<RecordedPass, GpuError> {
    // Guest D32F images currently have a linear pitch. Before enabling ZLS,
    // probe payload::zls_plane's 64x64 Z32F tiles and ((pages-1)<<14)|1
    // stride on Apple9 with clear, store and reload at 63/64/65 pixels on
    // both axes. Guard both ends of the 16 KiB aligned, tile-rounded span
    // and check depth occlusion and neighboring canaries.
    // Only optimal attachment-only images can use that span until a proven
    // linear transfer conversion exists.
    let [Cmd::BeginPass { color, depth: None, clear }, draws @ .., Cmd::EndPass] = cmds else {
        return Err(GpuError::Unsupported);
    };
    if clear.depth.is_some() { return Err(GpuError::Unsupported); }
    let attachment = memory(color.mem)?;
    let len = color.byte_len()?;
    let start = span(attachment, color.offset, len)?;
    let target = LinearSurfaceTarget::new(start, color.width, color.height, color.row_pitch, format(color.format)?)
        .map_err(|_| GpuError::Unsupported)?;
    let background = clear.color.map_or(Apple9Background::Load, Apple9Background::Clear);
    let mut arena = Arena { space, segments: Vec::new(), entry: None, bulk: None };
    let result = (|| {
        let mut encoder = Encoder::new(&mut arena, &target, background, attachment.va, false)
            .map_err(GpuError::ShaderError)?;
        let mut programs = HashMap::new();
        for cmd in draws {
            // Apple9 direct packets have no starting instance register.
            let Cmd::Draw { prog, state, params, vertex, textures, index, count, instances, first,
                base_vertex, first_instance: 0 } = *cmd else { return Err(GpuError::Unsupported); };
            if index.is_none() && base_vertex != 0 { return Err(GpuError::Unsupported); }
            let [x, y, w, h, near, far] = state.viewport;
            if state.depth_test || state.depth_write || near != 0. || far != 1. {
                return Err(GpuError::Unsupported);
            }
            if ![x, y, x + w, y + h].into_iter().all(f32::is_finite) || w <= 0. || h == 0. {
                return Err(GpuError::OutOfBounds);
            }
            // Apple9 encodes the bounds with positive extents and supplies
            // the sign of the viewport's Y scale separately.
            let flip_y = h < 0.;
            let viewport = [x, if flip_y { y + h } else { y }, w, h.abs()];
            let [sx, sy, sw, sh] = state.scissor;
            let right = sx.checked_add(sw).ok_or(GpuError::OutOfBounds)?.min(target.width());
            let bottom = sy.checked_add(sh).ok_or(GpuError::OutOfBounds)?.min(target.height());
            if sx >= right || sy >= bottom || count == 0 || instances == 0 { continue; }
            let scissor = ScissorDesc { min_x: sx as u16, max_x: right as u16, min_y: sy as u16,
                max_y: bottom as u16, min_z: 0., max_z: 1. };
            let bin = pipeline(prog)?;
            if params.len() != bin.uniform_words as usize * 4 || textures.len() != bin.textures.len() {
                return Err(GpuError::OutOfBounds);
            }
            let mut streams = vertex.iter();
            let mut stream = |words: u32, first: u32, count: u32| -> Result<(u64, u64), GpuError> {
                let end = u64::from(first) + u64::from(count);
                if end > 1 << 32 { return Err(GpuError::OutOfBounds); }
                if words == 0 { return Ok((0, 1 << 32)); }
                let bind = streams.next().ok_or(GpuError::InvalidHandle)?;
                // The shader uses a 32-bit word index and bakes the record width into IMAD.
                if words.checked_mul(4) != Some(bind.stride) { return Err(GpuError::Unsupported); }
                let records = (bind.len / u64::from(bind.stride)).min((1 << 32) / u64::from(words));
                if end > records { return Err(GpuError::OutOfBounds); }
                bind.check_range(first, count, bind.stride)?;
                let mem = memory(bind.mem)?;
                encoder.pass.reads.push(mem.va);
                Ok((span(mem, bind.offset, bind.len)?, records))
            };
            let (vb, vertices) = if index.is_some() { stream(bin.geometry_words, 0, 1)? }
                else { stream(bin.geometry_words, first, count)? };
            let (inst, _) = stream(bin.instance_words, 0, instances)?;
            if streams.next().is_some() { return Err(GpuError::InvalidHandle); }
            let index = if let Some(binding) = index {
                let width = binding.ty.byte_len();
                if binding.offset % width != 0 { return Err(GpuError::InvalidAlignment); }
                first.checked_add(count - 1).ok_or(GpuError::OutOfBounds)?;
                let offset = binding.offset.checked_add(u64::from(first) * width).ok_or(GpuError::OutOfBounds)?;
                let mem = memory(binding.mem)?;
                let va = span(mem, offset, u64::from(count) * width)?;
                encoder.pass.reads.push(mem.va);
                let extent = count.checked_mul(4).ok_or(GpuError::OutOfBounds)?;
                let snapshot = reserve_indices(IndexSource { va, ty: binding.ty, count, base: base_vertex, vertices })?;
                Some((4, snapshot, extent))
            } else { None };

            let mut bank = Cow::Borrowed(params);
            let mut images = Vec::with_capacity(textures.len() * APPLE9_TEXTURE_TABLE_STRIDE);
            let mut samplers = Vec::with_capacity(textures.len() * APPLE9_SAMPLER_TABLE_STRIDE);
            for (tex, slot) in textures.iter().zip(&bin.textures) {
                let mem = memory(tex.mem)?;
                let bytes = tex.target().byte_len()?;
                let va = span(mem, tex.offset, bytes)?;
                if va < start + len && start < va + bytes { return Err(GpuError::OutOfBounds); }
                if slot.size_offset.map(|n| u64::from(n) * 4) != tex.size_cbuf_off.map(u64::from) {
                    return Err(GpuError::InvalidHandle);
                }
                tex.write_params(bank.to_mut(), slot.slot.into())?;
                let desc = Texture2dDesc::new(va, tex.width, tex.height, format(tex.format)?,
                    TextureLayoutKind::Linear { stride_bytes: tex.row_pitch }, bytes).map_err(|_| GpuError::Unsupported)?;
                images.extend(pack_apple9_texture_2d(&desc).map_err(|_| GpuError::Unsupported)?);
                samplers.extend(pack_apple9_sampler(&sampler(tex.sampler)).map_err(|_| GpuError::Unsupported)?);
                encoder.pass.reads.push(mem.va);
            }
            let bindings = [
                arena.table(&images).map_err(GpuError::ShaderError)?,
                arena.table(&samplers).map_err(GpuError::ShaderError)?,
                vb, inst, arena.table(&bank).map_err(GpuError::ShaderError)?,
            ];
            let color = ColorTarget { format: TileFormat::Unorm8,
                blend: state.blend.then_some(Blend::PREMULTIPLIED), write_mask: 0xf };
            let (link, entries) = match programs.entry((prog.0, state.blend)) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let link = Linkage::varyings(bin).map_err(GpuError::ShaderError)?;
                    let variant = bin.fragment_variant(&[color]).map_err(GpuError::ShaderError)?;
                    let fragment = variant.as_deref().unwrap_or(&bin.fragment.code);
                    let vs = Arena::exec_va(arena.bulk(128, &bin.vertex.code).map_err(GpuError::ShaderError)?);
                    let fs = Arena::exec_va(arena.bulk(128, fragment).map_err(GpuError::ShaderError)?);
                    let entries = arena.entries(vs, fs, &link).map_err(GpuError::ShaderError)?;
                    entry.insert((link, entries))
                }
            };
            let packet = DrawPacket {
                bin, link, entries: *entries, color, viewport, flip_y, scissor,
                scissor_index: encoder.scissor(scissor).map_err(GpuError::ShaderError)?,
                raster: Apple9RasterState { cull_front: state.cull == vk::Cull::Front,
                    cull_back: state.cull == vk::Cull::Back, front_ccw: state.front_ccw, ..Default::default() },
                index, first, count,
            };
            encoder.emit(&mut arena, &packet, bindings, instances).map_err(GpuError::ShaderError)?;
        }
        encoder.finish(&mut arena).map_err(GpuError::ShaderError)
    })();
    if result.is_err() { arena.rollback().map_err(GpuError::ShaderError)?; }
    result
}

#[cfg(test)]
#[path = "../../../../platform/shader/tests/ir_draw_bridge.rs"]
pub(crate) mod draw_bridge;

#[test]
fn textured_triangle_uses_private_tables_and_rejects_short_vertex_ranges() {
    use apple_agx::uat::UAT_PAGE_SIZE;
    use makepad_os_agx_isa::{AgxIsaBackend, gpu_exec::IsaBackend};

    #[derive(Default)]
    struct Space(u64);
    impl CommandSpace for Space {
        fn chunk(&mut self, _: bool, bytes: u64) -> Result<Chunk, String> {
            assert!(bytes <= UAT_PAGE_SIZE);
            self.0 += 1;
            Ok(Chunk { off: self.0 * UAT_PAGE_SIZE, bytes: UAT_PAGE_SIZE })
        }
        fn recycle(&mut self, chunks: Vec<Chunk>) -> Result<(), String> {
            self.0 -= chunks.len() as u64;
            Ok(())
        }
    }

    let (ir, info) = draw_bridge::draw(draw_bridge::Case::Textured);
    let native = AgxIsaBackend.compile_draw(&ir, &info).unwrap();
    let bin = AgxDrawBinary::decode(&native.code).unwrap();
    let memory = |id: MemId| Ok(GpuMem {
        id, va: crate::DATA + u64::from(id.0) * UAT_PAGE_SIZE, len: UAT_PAGE_SIZE, host: None,
    });
    let color = vk::Target { mem: MemId(0), offset: 0, width: 64, height: 32, row_pitch: 256, format: vk::ImageFormat::Bgra8 };
    let clear = vk::Clear { color: Some([0.; 4]), depth: None };
    let state = vk::DrawState { viewport: [0., 0., 64., 32., 0., 1.], scissor: [2, 4, 16, 8],
        cull: vk::Cull::None, front_ccw: true, depth_test: false, depth_write: false, blend: true };
    let tex = vk::TextureBind { mem: MemId(2), offset: 0, width: 8, height: 4, row_pitch: 32,
        format: vk::ImageFormat::Rgba8, handle_cbuf_off: 0, size_cbuf_off: Some(4),
        sampler: vk::SamplerCreateInfo { min_filter: vk::FilterMode::Nearest, mag_filter: vk::FilterMode::Linear,
            wrap_u: vk::WrapMode::Repeat, wrap_v: vk::WrapMode::ClampToEdge } };
    let mut space = Space::default();
    let mut submit = |len, state: vk::DrawState| {
        let vb = vk::VertexBind { mem: MemId(1), offset: 32, len, stride: 24 };
        record_guest(&mut space, &[
            Cmd::BeginPass { color, depth: None, clear },
            Cmd::Draw { prog: vk::DrawProgId(0), state: &state, params: &[0; 12], vertex: &[vb],
                textures: &[tex], index: None, count: 3, instances: 1, first: 1, base_vertex: 0, first_instance: 0 },
            Cmd::EndPass,
        ], memory, |_| Ok(&bin), |_| panic!("direct draw reserved indices"))
    };
    assert!(matches!(submit(95, state), Err(GpuError::OutOfBounds)));
    let mut pass = submit(96, state).unwrap();
    let mut flipped = submit(96, vk::DrawState { viewport: [4., 29., 52., -26., 0., 1.], ..state }).unwrap();
    for (recording, transform) in [
        (&pass, [32f32, 32., 16., 16., 0., 1.]),
        (&flipped, [30., 26., 16., -13., 0., 1.]),
    ] {
        let expected = transform.map(f32::to_le_bytes).concat();
        assert!(recording.segments.iter().flat_map(|s| s.bytes.chunks_exact(64)).any(|block|
            block[..4] == 0xc00u32.to_le_bytes() && block[16..40] == expected));
    }
    space.recycle(flipped.take_chunks()).unwrap();
    assert_eq!(pass.reads, [memory(MemId(1)).unwrap().va, memory(MemId(2)).unwrap().va]);
    assert_eq!(pass.writes, [crate::DATA]);
    let bytes = |va: u64| pass.segments.iter().find_map(|s| {
        let at = va.checked_sub(COMMANDS + s.chunk.off)?;
        s.bytes.get(at as usize..)
    }).unwrap();
    let scissor = ScissorDesc { min_x: 2, min_y: 4, max_x: 18, max_y: 12, min_z: 0., max_z: 1. };
    let words = |va| bytes(va).chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect::<Vec<_>>();
    assert_eq!(&words(pass.render.scissor)[..4], &scissor.encode_words().unwrap());
    let vdm = words(pass.render.vdm);
    assert_eq!(&vdm[vdm.len()-11..vdm.len()-8], &[3, 1, 1]);
    let vb = memory(MemId(1)).unwrap().va + 32;
    let roots = pass.segments.iter().flat_map(|s| s.bytes.chunks_exact(64))
        .find(|b| b[16..24] == vb.to_le_bytes()).unwrap();
    let root = |i: usize| u64::from_le_bytes(roots[i * 8..i * 8 + 8].try_into().unwrap());
    let image = Texture2dDesc::new(memory(MemId(2)).unwrap().va, 8, 4, PixelFormat::R8G8B8A8Unorm,
        TextureLayoutKind::Linear { stride_bytes: 32 }, 128).unwrap();
    assert_eq!(&bytes(root(0))[..APPLE9_TEXTURE_TABLE_STRIDE], &pack_apple9_texture_2d(&image).unwrap());
    assert_eq!(&bytes(root(1))[..APPLE9_SAMPLER_TABLE_STRIDE], &pack_apple9_sampler(&sampler(tex.sampler)).unwrap());
    assert_eq!(root(3), 0);
    assert_eq!(&words(root(4))[..3], &[0, 8f32.to_bits(), 4f32.to_bits()]);
    space.recycle(pass.take_chunks()).unwrap();
    assert_eq!(space.0, 0, "including the rejected pass");
}
