#![forbid(unsafe_code)]

//! Web render programs for the Apple AGX HAL, whose driver compiles SPIR-V to machine code as
//! it makes a pipeline. The payload is a [`SpirvPipeline`] whose interface names what the HAL
//! binds, so the driver needs no other table:
//! - a uniform block's binding is the draw's uniform source: 0 the pass, 1..=4 `Draw::uniforms`
//!   (draw call, list, dynamic, scope), 5.. the custom uniform buffers,
//! - texture `i` is `texture_base + i` and sampler `i` is `sampler_base + i`, in draw order,
//! - vertex inputs are the f32 words of the repacked streams, four to a location: the vertex
//!   stream from location 0, the instance stream from [`INSTANCE_LOCATION`]. The last location of
//!   a stream holds just the words left, so the locations give the strides.
//!
//! What the HAL cannot do is refused here, before a page can lose draws to it. It copies between
//! colour images of one format, which is how a 2D canvas presents, but not between buffers, nor
//! depth. It keeps one level per texture: a mipmapped texture samples its largest, and whatever
//! writes, copies or names another level is refused.

use makepad_hal::spirv::SpirvPipeline;
use makepad_hal::types::{format as hal_fmt, draw_ext_flags, pipeline_binding, render_state_flags, Draw, RenderStateDesc};
use makepad_shader::{shader_ir::*, shader_ir_draw::SASS_MAX_ATTRIBUTES};
use makepad_web_gpu_shader::emit::ShaderInterface;
use makepad_web_types::{
    GpuColorAttachment, GpuDepthStencilAttachment, GpuError, GpuPrimitiveTopology, GpuRenderTarget, GpuTextureDesc, GpuTextureDimension,
    GpuTextureFormat,
};

use crate::pipeline::{PreparedDraw, VertexFetchLayout};
use crate::spirv::{render_payload, DrawAbi};

/// The location of the instance stream's first four words.
pub const INSTANCE_LOCATION: u32 = 32;

/// The payload of render program `ir`, whose uniform blocks sit on the HAL slots `bindings` names.
pub fn render_program(ir: &IrModule, interface: &ShaderInterface, fetch: &VertexFetchLayout, bindings: &[u32],
    topology: GpuPrimitiveTopology) -> Result<SpirvPipeline, GpuError>
{
    check_streams(fetch)?;
    check_levels(ir)?;
    let mut m = ir.clone();
    complete_outputs(&mut m)?;
    render_payload(&m, interface, fetch, topology, DrawAbi::Agx { bindings })
}

/// The uniform source of a draw that the pipeline binding table puts on `slot`.
pub(crate) fn uniform_source(bindings: &[u32], slot: u32) -> Result<u32, GpuError> {
    use pipeline_binding::*;
    let source = [PASS, DRAW_CALL, DRAW_LIST, DYN, SCOPE].iter().position(|&b| bindings.get(b) == Some(&slot))
        .or_else(|| bindings.iter().skip(BUFFERS).position(|&b| b == slot).map(|i| 5 + i));
    source.map(|s| s as u32).ok_or_else(|| GpuError::ShaderCompile("a uniform block without a HAL slot".into()))
}

/// Triangles and lines have no point size, and a colour target takes a value even from a
/// fragment stage that writes none (WebGL leaves it undefined, WebGPU masks it).
fn complete_outputs(m: &mut IrModule) -> Result<(), GpuError> {
    let vec4 = m.vec_ty(4, IrScalar::F32);
    if !m.functions.iter().any(|f| f.entry.as_ref().is_some_and(|e| e.stage == IrStage::Fragment)) {
        return Err(GpuError::Unsupported("this GPU draws no pipelines without a fragment stage".into()));
    }
    for f in &mut m.functions {
        let Some(entry) = &mut f.entry else { continue };
        match entry.stage {
            IrStage::Vertex => {
                let Some(size) = entry.outputs.iter().position(|o| o.binding == IrIoBinding::Builtin(IrBuiltinIo::PointSize)) else { continue };
                let io = entry.outputs.remove(size);
                let local = f.local(makepad_web_gpu_shader::shader_ident_id("_mp_unused_point_size"), 0, io.ty, false, LocalKind::Temp);
                for e in &mut f.exprs {
                    if let ExprKind::EntryOut(i) = &mut e.kind {
                        match (*i as usize).cmp(&size) {
                            std::cmp::Ordering::Equal => e.kind = ExprKind::Local(local),
                            std::cmp::Ordering::Greater => *i -= 1,
                            std::cmp::Ordering::Less => {}
                        }
                    }
                }
                let zero = f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
                f.body.insert(0, Stmt::Local(local, zero));
            }
            IrStage::Fragment if !entry.outputs.iter().any(|o| o.binding == IrIoBinding::Location(0)) => {
                let index = entry.outputs.len() as u32;
                entry.outputs.push(IrEntryIo { name: "_mp_color0".into(), ty: vec4, binding: IrIoBinding::Location(0) });
                let out = f.expr(ExprKind::EntryOut(index), vec4);
                let zero = f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
                let zeros = f.expr(ExprKind::Construct(vec![zero; 4]), vec4);
                f.body.insert(0, Stmt::Assign(out, zeros));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Refuses the records whose words the payload has no locations for: the vertex stream's would run
/// into the instance stream's, or both together past the attributes of a draw.
fn check_streams(fetch: &VertexFetchLayout) -> Result<(), GpuError> {
    let [vertex, instance] = fetch.strides;
    let attributes = u64::from(vertex.div_ceil(4)) + u64::from(instance.div_ceil(4));
    if vertex > 4 * INSTANCE_LOCATION || attributes > SASS_MAX_ATTRIBUTES as u64 {
        return Err(GpuError::Unsupported(format!("this GPU draws no records of {vertex} words a vertex and {instance} an instance")));
    }
    Ok(())
}

/// Refuses the texture reads that name a level, unless it is the constant zero.
fn check_levels(ir: &IrModule) -> Result<(), GpuError> {
    for f in &ir.functions {
        for e in &f.exprs {
            let lod = match &e.kind {
                ExprKind::Sample(s) if s.kind == SampleKind::Lod => s.lod,
                ExprKind::TexLoad(.., lod) => *lod,
                _ => continue,
            };
            if lod != NO_EXPR && !f.is_const_zero(lod) { return Err(no_levels()); }
        }
    }
    Ok(())
}

/// Refuses the pipeline state the HAL has no encoding for. `color` is the first target's HAL format.
pub(crate) fn check_pipeline(outputs: u32, color: u32, samples: u32, sample_mask: u32, topology: GpuPrimitiveTopology, state: &RenderStateDesc) -> Result<(), GpuError> {
    let refuse = |what: &str| Err(GpuError::Unsupported(format!("this GPU draws no pipelines with {what}")));
    if outputs != 1 { return refuse("other than one colour target"); }
    if hal_fmt::is_integer(color) { return refuse("an integer colour target"); }
    if state.state_flags & render_state_flags::ALPHA_TO_COVERAGE != 0 { return refuse("alpha to coverage"); }
    if samples > 1 { return refuse("multisampled targets"); }
    if sample_mask & 1 == 0 { return refuse("a sample mask that leaves nothing"); }
    // The driver's primitive record rasterizes triangles alone.
    if !matches!(topology, GpuPrimitiveTopology::TriangleList | GpuPrimitiveTopology::TriangleStrip) { return refuse("points or lines"); }
    // Factors 11 and 12 are the blend constant and its complement.
    let [src, dst, _, src_alpha, dst_alpha, _] = state.blend_params[0];
    if state.blend_enable[0] != 0 && [src, dst, src_alpha, dst_alpha].iter().any(|f| matches!(f, 11 | 12)) {
        return refuse("a blend constant");
    }
    if state.depth_bias != 0 || f32::from_bits(state.depth_bias_slope_bits) != 0.0 { return refuse("a depth bias"); }
    Ok(())
}

/// The format the HAL keeps a texture of `format` in, `formats` being those it says it has. It drops
/// a texture of any other, and every draw that reads it. Its depth formats are all 32-bit floats,
/// and it takes a stencil plane beside one without saying so.
pub(crate) fn texture_format(format: u32, formats: u64) -> Result<u32, GpuError> {
    match format {
        hal_fmt::DEPTH16 | hal_fmt::DEPTH32F => Ok(hal_fmt::DEPTH32F),
        hal_fmt::DEPTH24_STENCIL8 | hal_fmt::DEPTH32F_STENCIL8 => Ok(hal_fmt::DEPTH24_STENCIL8),
        f if f < u64::BITS && formats & (1u64 << f) != 0 => Ok(f),
        f => Err(GpuError::Unsupported(format!("this GPU has no {} textures", hal_fmt::name(f)))),
    }
}

/// Refuses the textures the HAL has no storage for: it keeps one 2D image of one sample.
pub(crate) fn check_texture(desc: &GpuTextureDesc) -> Result<(), GpuError> {
    if desc.dimension == GpuTextureDimension::D3 || desc.depth_or_array_layers > 1 || desc.sample_count > 1 {
        return Err(GpuError::Unsupported("this GPU has no layered, 3D or multisampled textures".into()));
    }
    Ok(())
}

/// Refuses the attachments of a render pass the HAL cannot draw into. Without a colour
/// attachment it would take the pass for a window's, and a view in another format than its
/// target's (`format`) is drawn through copies.
pub(crate) fn check_attachments(color: &[GpuColorAttachment], depth: Option<&GpuDepthStencilAttachment>,
    format: impl Fn(GpuRenderTarget) -> Result<GpuTextureFormat, GpuError>) -> Result<(), GpuError>
{
    let targets = color.iter().map(|a| a.target).chain(depth.map(|a| a.target));
    if color.len() != 1 || color[0].target == GpuRenderTarget::None {
        return Err(GpuError::Unsupported("this GPU draws only passes with one colour attachment".into()));
    }
    for target in targets {
        if matches!(target, GpuRenderTarget::Texture { mip_level: 1.., .. }) { return Err(no_levels()); }
    }
    let kept = format(color[0].target)?;
    // A clear or load needs no pipeline for `check_pipeline` to refuse, and encodes its colour as floats.
    if hal_fmt::is_integer(crate::texture::map_texture_format(kept)?) {
        return Err(GpuError::Unsupported("this GPU draws into no integer textures".into()));
    }
    if let Some(view) = color[0].view_format {
        if view != kept {
            return Err(GpuError::Unsupported("this GPU draws into a texture in its own format only".into()));
        }
    }
    Ok(())
}

/// Refuses the draws whose dynamic state the HAL has no register for.
pub(crate) fn check_draws(draws: &[PreparedDraw]) -> Result<(), GpuError> {
    for d in draws {
        if d.draw.flags & Draw::WIREFRAME != 0 {
            return Err(GpuError::Unsupported("this GPU draws no triangles as lines".into()));
        }
        if d.ext.is_some_and(|e| e.flags & draw_ext_flags::HAS_DEPTH_RANGE != 0 && e.depth_range != [0.0, 1.0]) {
            return Err(GpuError::Unsupported("this GPU has no depth range".into()));
        }
        // Its count would read as zero: everything hidden.
        if d.ext.is_some_and(|e| e.flags & draw_ext_flags::HAS_OCCLUSION_QUERY != 0) {
            return Err(GpuError::Unsupported("this GPU has no occlusion queries".into()));
        }
        if d.inst_range.is_some() {
            return Err(GpuError::Unsupported("this GPU counts instances from zero".into()));
        }
    }
    Ok(())
}

/// Refuses a sampled view of anything but the level a texture has. Depth is GPU-tiled, which the
/// HAL cannot sample.
pub(crate) fn check_sampled(texture: &GpuTextureDesc, base_mip: u32) -> Result<(), GpuError> {
    if base_mip > 0 { return Err(no_levels()); }
    if texture.format.is_depth_stencil() { return Err(GpuError::Unsupported("this GPU cannot sample depth textures".into())); }
    Ok(())
}

/// Refuses the end of an image copy the HAL has no linear texels for. A texture has one layer,
/// so its bounds refuse any other.
pub(crate) fn check_copied(texture: &GpuTextureDesc, mip: u32) -> Result<(), GpuError> {
    if mip > 0 { return Err(no_levels()); }
    if texture.format.is_depth_stencil() { return Err(GpuError::Unsupported("this GPU cannot copy depth textures".into())); }
    Ok(())
}

pub(crate) fn no_levels() -> GpuError { GpuError::Unsupported("this GPU keeps only a texture's largest level".into()) }

pub(crate) fn no_copies() -> GpuError { GpuError::Unsupported("this GPU has no copies between buffers".into()) }

#[test]
fn a_texture_gets_a_format_the_driver_has_or_none() {
    use hal_fmt::*;
    let formats = 1 << RGBA8 | 1 << RGBA16F | 1 << DEPTH32F;
    for (asked, kept) in [(RGBA8, RGBA8), (RGBA16F, RGBA16F), (DEPTH16, DEPTH32F), (DEPTH32F, DEPTH32F),
        (DEPTH24_STENCIL8, DEPTH24_STENCIL8), (DEPTH32F_STENCIL8, DEPTH24_STENCIL8)] {
        assert_eq!(texture_format(asked, formats), Ok(kept));
    }
    for asked in [RGBA8_SRGB, RGB10A2UNORM, R32SINT, RG11B10F, 64, u32::MAX] {
        assert!(matches!(texture_format(asked, formats), Err(GpuError::Unsupported(_))));
    }
}

#[test]
fn a_draw_reads_each_block_from_the_source_its_slot_names() {
    use pipeline_binding::*;
    // Slots in the order a program declares them, not the HAL's.
    let mut bindings = vec![NONE; BUFFERS];
    (bindings[DRAW_CALL], bindings[SCOPE]) = (2, 0);
    bindings.extend([1, 3]);
    assert_eq!([0, 1, 2, 3].map(|slot| uniform_source(&bindings, slot).unwrap()), [4, 5, 1, 6]);
    assert!(uniform_source(&bindings, 4).is_err());
}

#[test]
fn state_without_an_encoding_is_refused() {
    use GpuPrimitiveTopology::*;
    let state = RenderStateDesc::default();
    let rgba8 = hal_fmt::RGBA8;
    for topology in [TriangleList, TriangleStrip] { check_pipeline(1, rgba8, 1, u32::MAX, topology, &state).unwrap(); }
    let mut constant = state;
    (constant.blend_enable[0], constant.blend_params[0]) = (1, [11, 0, 0, 1, 0, 0]);
    let refused = [
        check_pipeline(3, rgba8, 1, u32::MAX, TriangleList, &state), check_pipeline(1, rgba8, 4, u32::MAX, TriangleList, &state),
        check_pipeline(1, rgba8, 1, 0, TriangleList, &state), check_pipeline(1, rgba8, 1, u32::MAX, PointList, &state),
        check_pipeline(1, rgba8, 1, u32::MAX, LineList, &state), check_pipeline(1, rgba8, 1, u32::MAX, TriangleList, &constant),
        check_pipeline(1, rgba8, 1, u32::MAX, TriangleList, &RenderStateDesc { depth_bias: 1, ..state }),
        check_pipeline(1, hal_fmt::R32UINT, 1, u32::MAX, TriangleList, &state),
        check_pipeline(1, rgba8, 1, u32::MAX, TriangleList, &RenderStateDesc { state_flags: render_state_flags::ALPHA_TO_COVERAGE, ..state }),
    ];
    assert!(refused.iter().all(|r| matches!(r, Err(GpuError::Unsupported(_)))));
}

#[test]
fn a_record_past_the_attributes_of_a_draw_is_refused() {
    let check = |strides| check_streams(&VertexFetchLayout { attrs: Vec::new(), strides });
    for fits in [[0, 0], [128, 0], [0, 128], [5, 120], [64, 64]] { check(fits).unwrap(); }
    for over in [[129, 0], [0, 129], [128, 1], [5, 121], [u32::MAX, u32::MAX]] {
        assert!(matches!(check(over), Err(GpuError::Unsupported(_))), "{over:?}");
    }
}

#[cfg(test)]
mod device_tests {
    use super::*;
    use crate::bind_state::{buffer_view, PassViews, ViewCharge};
    use crate::hal_session::HalHost;
    use crate::texture::{build_render_pass_desc, PreparedPassDesc, ASPECT_DEPTH, ASPECT_STENCIL};
    use crate::{HalGpuBackend, HalGpuDevice};
    use makepad_hal::types::{buffer_kind, pass_load, pass_stencil_load, readback};
    use makepad_web_types::*;

    fn device() -> HalGpuDevice {
        let backend = HalGpuBackend { host: std::sync::Arc::new(HalHost::agx_in_process()), ..HalGpuBackend::new_headless() };
        backend.create_hal_device("https://agx.test", Web3dApi::WebGl2).unwrap()
    }

    fn texture(dev: &mut HalGpuDevice, format: GpuTextureFormat, mip_level_count: u32) -> GpuTextureId {
        dev.create_texture(GpuTextureDesc { width: 4, height: 4, mip_level_count, format,
            usage: GpuTextureUsage(GpuTextureUsage::RENDER_ATTACHMENT.0 | GpuTextureUsage::TEXTURE_BINDING.0 | GpuTextureUsage::COPY_DST.0), ..Default::default() }).unwrap()
    }

    fn target(texture: GpuTextureId) -> GpuRenderTarget { GpuRenderTarget::Texture { texture, mip_level: 0, array_layer: 0 } }

    fn color(texture: GpuTextureId) -> GpuColorAttachment {
        GpuColorAttachment { view_format: None, target: target(texture), resolve_target: None,
            load_op: GpuLoadOp::Clear([0.0; 4]), store_op: GpuStoreOp::Store }
    }

    fn unsupported<T>(r: Result<T, GpuError>) -> bool { matches!(r, Err(GpuError::Unsupported(_))) }

    #[test]
    fn levels_a_texture_does_not_have_are_refused_and_stay_undefined() {
        let mut dev = device();
        let id = texture(&mut dev, GpuTextureFormat::Rgba8Unorm, 3);
        let mut write = |mip_level: u32| {
            let size = 4 >> mip_level;
            dev.write_texture(GpuTextureWriteDst { texture: id, mip_level, origin: [0; 3], aspect: GpuTextureAspect::All }, &[1; 64],
                GpuTexDataLayout { offset: 0, bytes_per_row: None, rows_per_image: None, width: size, height: size,
                    depth_or_array_layers: 1, flip_y: false, premultiply_alpha: false })
        };
        write(0).unwrap();
        assert!(unsupported(write(1)));
        assert!(unsupported(dev.generate_mipmaps(id)));
        // Sampling needs the first level alone, and defines no other.
        crate::texture::ensure_all_texture_mips_initialized(&mut dev.textures, &mut dev.session, id).unwrap();
        assert_eq!([0, 1, 2].map(|mip| dev.textures[&id].is_initialized(mip, 0)), [true, false, false]);
        let flat = texture(&mut dev, GpuTextureFormat::Rgba8Unorm, 1);
        dev.generate_mipmaps(flat).unwrap();
    }

    /// The HAL answers a readback of R8 or RG8 with RGBA8 rows. A page, a buffer copy and the mip
    /// filter all get the texture's own texels, as from the backends that never widen them.
    #[test]
    fn narrow_texels_are_read_back_in_their_own_layout() {
        for (format, hal_format, texel) in [(GpuTextureFormat::R8Unorm, hal_fmt::R8, 1), (GpuTextureFormat::Rg8Unorm, hal_fmt::RG8, 2)] {
            let own: Vec<u8> = (0..16 * texel).map(|i| 7 * i as u8 + 1).collect();
            let widened: Vec<u8> = own.chunks_exact(texel).flat_map(|t| [t[0], t.get(1).copied().unwrap_or(0), 0, 255]).collect();
            for texels in [(readback::OK, widened), (readback::NATIVE, own.clone())] {
                let mut dev = device();
                dev.session.texels = Some(texels);
                let desc = GpuTextureDesc { width: 4, height: 4, format, mip_level_count: 2,
                    usage: GpuTextureUsage::COPY_SRC.union(GpuTextureUsage::COPY_DST), ..Default::default() };
                let id = dev.create_texture(desc.clone()).unwrap();
                let read = dev.readback_texture(ReadbackTarget::Texture { id, mip_level: 0, array_layer: 0 }, [0, 0, 4, 4]);
                assert_eq!(read.unwrap(), own);

                let buffer = dev.create_buffer(GpuBufferDesc { size: 1024, usage: GpuBufferUsage::COPY_DST.union(GpuBufferUsage::MAP_READ), label: None }).unwrap();
                dev.copy_texture_to_buffer(id, 0, [0; 3], GpuTextureAspect::All, buffer, 0, Some(256), None, [4, 4, 1]).unwrap();
                let copied = dev.read_buffer(buffer, 0, 1024).unwrap();
                let rows: Vec<u8> = copied.chunks_exact(256).flat_map(|row| &row[..4 * texel]).copied().collect();
                assert_eq!(rows, own);

                let volume = GpuTextureDesc { dimension: GpuTextureDimension::D3, ..desc };
                let entry = crate::texture::TextureEntry::allocate(&mut dev.session, hal_format, volume, 0, &dev.limits);
                crate::texture_copy::generate_slice_mips(&mut dev.session, &entry).unwrap();
            }
        }
    }

    /// The session has no rasterizer: this checks what the HAL is asked for, and that its answer
    /// to the readback is the page's.
    #[test]
    fn a_2d_canvas_draws_presents_by_copy_and_reads_back() {
        let backend = HalGpuBackend { host: std::sync::Arc::new(HalHost::agx_in_process()), ..HalGpuBackend::new_headless() };
        let mut dev = backend.create_hal_device("https://agx.test", Web3dApi::WebGpu).unwrap();
        assert!(dev.supports_canvas2d());
        for (format, alpha) in [(GpuTextureFormat::Rgba8Unorm, true), (GpuTextureFormat::Bgra8Unorm, false)] {
            let desc = CanvasSurfaceDesc { width: 4, height: 2, format, alpha, depth: false, antialias: false, ..Default::default() };
            let id = dev.create_canvas2d_surface(desc).unwrap();
            let draw = |filters| GpuCanvas2dDraw { filters, ..Default::default() };
            let ops = [vec![], vec![FilterOp::Blur(1.0)]].map(|filters|
                GpuCanvas2dOp::FillRect { rect: [0., 0., 2., 2.], color: [1., 0., 0., 0.5], draw: draw(filters) });
            let drawn = dev.canvas2d_stats().draws;
            dev.canvas2d_execute(id, &ops).unwrap();
            assert!(dev.canvas2d_stats().draws >= drawn + 2, "the fill, and the blur in passes of its own");
            dev.session.copies.clear();

            let pixels: Vec<u8> = (0..32).map(|i| if i % 4 == 3 { 255 } else { i }).collect();
            dev.session.texels = Some((readback::OK, pixels.clone()));
            let frame = dev.present_canvas(id).unwrap();
            let slot = dev.surface_broker().texture(frame.lease_token().unwrap().backing_alloc).unwrap();
            let [(from, to, p)] = dev.session.copies[..] else { panic!("a present is one copy: {:?}", dev.session.copies) };
            assert!(to == slot && from != slot, "into the slot the frame publishes");
            assert_eq!((p.src_mip, p.src_layer, p.src_origin, p.dst_mip, p.dst_layer, p.dst_origin, p.extent),
                (0, 0, [0; 3], 0, 0, [0; 3], [4, 2, 1]));
            assert_eq!(dev.readback_texture(ReadbackTarget::Canvas(id), [0, 0, 4, 2]).unwrap(), pixels);
            drop(frame);
            dev.session.texels = None;
        }
    }

    /// `gpu_core_canvas2d.rs` counts on these refusals where it runs on a real AGX.
    #[test]
    fn ten_bit_planes_and_passes_into_a_smaller_level_are_refused() {
        let backend = HalGpuBackend { host: std::sync::Arc::new(HalHost::agx_in_process()), ..HalGpuBackend::new_headless() };
        let mut dev = backend.create_hal_device("https://agx.test", Web3dApi::WebGpu).unwrap();
        assert_eq!(backend.backend_name(), "hal-agx");
        for format in [GpuTextureFormat::R16Uint, GpuTextureFormat::Rg16Uint] {
            let desc = GpuTextureDesc { width: 4, height: 4, format, usage: GpuTextureUsage::TEXTURE_BINDING, ..Default::default() };
            assert!(unsupported(dev.create_texture(desc)));
        }
        // The pass an upload runs. This session shares no image to upload from.
        let texture = texture(&mut dev, GpuTextureFormat::Rgba8Unorm, 2);
        let mut draw = |mip_level| dev.execute_render_pass(&[GpuColorAttachment { load_op: GpuLoadOp::Load,
            target: GpuRenderTarget::Texture { texture, mip_level, array_layer: 0 }, ..color(texture) }], None, &[]);
        draw(0).unwrap();
        assert!(unsupported(draw(1)));
    }

    #[test]
    fn colour_images_copy_but_no_other_level_layer_or_depth_and_no_buffer_on_the_gpu() {
        let mut dev = device();
        let make = |dev: &mut HalGpuDevice, format| dev.create_texture(GpuTextureDesc { width: 4, height: 4, mip_level_count: 2, format,
            usage: GpuTextureUsage::COPY_SRC.union(GpuTextureUsage::COPY_DST).union(GpuTextureUsage::RENDER_ATTACHMENT), ..Default::default() }).unwrap();
        let [a, b] = [(); 2].map(|()| make(&mut dev, GpuTextureFormat::Rgba8Unorm));
        let [c, d] = [(); 2].map(|()| make(&mut dev, GpuTextureFormat::Depth32Float));
        // A pass gives both depth textures their values: only the copy is left to refuse.
        for depth in [c, d] {
            let ds = GpuDepthStencilAttachment { target: target(depth), depth_load_op: Some(GpuLoadOp::Clear(1.0)), depth_store_op: Some(GpuStoreOp::Store),
                depth_read_only: false, stencil_load_op: None, stencil_store_op: None, stencil_read_only: true };
            dev.execute_render_pass(&[color(a)], Some(&ds), &[]).unwrap();
        }
        let end = |texture, mip_level, layer| GpuTextureCopyEndpoint::Texture { texture, mip_level, origin: [1, 0, layer], aspect: GpuTextureAspect::All };
        let mut copy = |src, dst| {
            dev.session.copies.clear();
            let result = dev.copy_texture(GpuTextureCopyOp { src, dst, extent: [1, 1, 1], linear_filter: false });
            (result, dev.session.copies.len())
        };
        assert!(matches!(copy(end(a, 0, 0), end(b, 0, 0)), (Ok(()), 1)));
        for (src, dst) in [(end(a, 1, 0), end(b, 0, 0)), (end(a, 0, 0), end(b, 1, 0)), (end(c, 0, 0), end(d, 0, 0))] {
            let (result, copies) = copy(src, dst);
            assert!(unsupported(result) && copies == 0, "{src:?} to {dst:?}");
        }
        for (src, dst) in [(end(a, 0, 1), end(b, 0, 0)), (end(a, 0, 0), end(b, 0, 1))] {
            let (result, copies) = copy(src, dst);
            assert!(result.is_err() && copies == 0, "{src:?} to {dst:?}");
        }
        // The bytes of a buffer no shader writes come from the CPU. Any other needs the GPU.
        let mut buffer = |usage: GpuBufferUsage| dev.create_buffer(GpuBufferDesc { size: 16,
            usage: usage.union(GpuBufferUsage::COPY_SRC).union(GpuBufferUsage::COPY_DST), label: None }).unwrap();
        let (vertex, storage) = (buffer(GpuBufferUsage::VERTEX), buffer(GpuBufferUsage::STORAGE));
        dev.copy_buffer(vertex, 0, storage, 0, 16).unwrap();
        assert!(unsupported(dev.copy_buffer(storage, 0, vertex, 0, 16)));
    }

    #[test]
    fn a_view_in_another_format_is_refused_before_it_takes_memory() {
        let mut dev = device();
        let id = texture(&mut dev, GpuTextureFormat::Rgba8Unorm, 1);
        let used = dev.quota.stats_snapshot("").total_vram_bytes;
        let mut draw = |view_format| dev.execute_render_pass(&[GpuColorAttachment { view_format, ..color(id) }], None, &[]);
        assert!(unsupported(draw(Some(GpuTextureFormat::Rgba8UnormSrgb))));
        draw(Some(GpuTextureFormat::Rgba8Unorm)).unwrap();
        draw(None).unwrap();
        assert_eq!(dev.quota.stats_snapshot("").total_vram_bytes, used);
    }

    #[test]
    fn integer_targets_are_refused_without_a_draw() {
        let mut dev = device();
        let id = texture(&mut dev, GpuTextureFormat::R32Uint, 1);
        for load_op in [GpuLoadOp::Clear([7.0; 4]), GpuLoadOp::Load] {
            for view_format in [None, Some(GpuTextureFormat::R32Uint)] {
                assert!(unsupported(dev.execute_render_pass(&[GpuColorAttachment { load_op, view_format, ..color(id) }], None, &[])));
            }
        }
        assert!(!dev.textures[&id].is_initialized(0, 0));
        use GpuTextureFormat::*;
        let check = |format| check_attachments(&[color(id)], None, |_| Ok(format));
        for format in [R8Sint, Rg16Uint, R32Uint, R32Sint, Rgba8Uint, Rgba32Uint, Rgba32Sint, Rgb10a2Uint] {
            assert!(unsupported(check(format)), "{format:?}");
        }
        for format in [Rgba8Unorm, R32Float, Rgba16Float] { check(format).unwrap(); }
    }

    #[test]
    fn a_binding_that_needs_a_copy_leaves_no_view_behind() {
        let mut dev = device();
        let mut buffer = |usage| dev.create_buffer(GpuBufferDesc { size: 1024, usage, label: None }).unwrap();
        let (uniform, storage) = (buffer(GpuBufferUsage::UNIFORM), buffer(GpuBufferUsage(GpuBufferUsage::UNIFORM.0 | GpuBufferUsage::STORAGE.0)));
        let mut views = PassViews::new(ViewCharge { quota: dev.quota.clone(), origin: dev.origin.clone(), limits: dev.limits });
        views.begin_immediate();
        let used = dev.quota.stats_snapshot("").total_vram_bytes;
        let mut view = |id, kind, writable| buffer_view(&mut dev.session, &mut dev.buffers, &mut views, id, 256, Some(256), kind, writable);
        for _ in 0..3 {
            assert!(unsupported(view(storage, buffer_kind::UNIFORM, false)));
            assert!(unsupported(view(uniform, buffer_kind::STORAGE, true)));
        }
        assert_eq!(dev.quota.stats_snapshot("").total_vram_bytes, used);
        assert!([uniform, storage].iter().all(|id| dev.buffers[id].views.is_empty() && dev.buffers[id].view_bytes == 0));
        // The refused write left the shadow current: the same range still binds from it.
        let mut view = |id, kind, writable| buffer_view(&mut dev.session, &mut dev.buffers, &mut views, id, 256, Some(256), kind, writable);
        view(uniform, buffer_kind::UNIFORM, false).unwrap();
        assert_eq!(dev.quota.stats_snapshot("").total_vram_bytes, used + 256);
    }

    #[test]
    fn a_large_clear_zeroes_its_range_alone() {
        let mut dev = device();
        let size = 700_000;
        let id = dev.session.create_buffer(buffer_kind::VERTEX, size);
        dev.session.update_buffer(id, 0, &vec![0xaa; size as usize]);
        dev.session.clear_buffer(id, 4, size - 8);
        let bytes = dev.session.read_buffer(id, 0, size).unwrap();
        let (head, tail) = (&bytes[..4], &bytes[size as usize - 4..]);
        assert_eq!((head, tail), (&[0xaa; 4][..], &[0xaa; 4][..]));
        assert!(bytes[4..size as usize - 4].iter().all(|b| *b == 0));
    }

    #[test]
    fn a_discarded_aspect_is_cleared_by_the_next_pass_and_the_other_kept() {
        use {pass_load as d, pass_stencil_load as s, GpuStoreOp::*};
        let mut dev = device();
        let (rgba, depth) = (texture(&mut dev, GpuTextureFormat::Rgba8Unorm, 1), texture(&mut dev, GpuTextureFormat::Depth24PlusStencil8, 1));
        let load = |depth_store_op, stencil_store_op| GpuDepthStencilAttachment { target: target(depth),
            depth_load_op: Some(GpuLoadOp::Load), depth_store_op: Some(depth_store_op), depth_read_only: false,
            stencil_load_op: Some(GpuLoadOp::Load), stencil_store_op: Some(stencil_store_op), stencil_read_only: false };
        let read_only = GpuDepthStencilAttachment { depth_load_op: None, depth_store_op: None, depth_read_only: true,
            stencil_load_op: None, stencil_store_op: None, stencil_read_only: true, ..load(Store, Store) };
        // What the HAL is told to do with each aspect, and which are defined after the pass.
        let mut pass = |ds: GpuDepthStencilAttachment| {
            let mut views = PassViews::new(ViewCharge { quota: dev.quota.clone(), origin: dev.origin.clone(), limits: dev.limits });
            let PreparedPassDesc { pass, .. } = build_render_pass_desc(dev.limits, &dev.surfaces, &mut dev.textures, &mut dev.session,
                &mut views, &[color(rgba)], Some(&ds)).unwrap();
            dev.execute_render_pass(&[color(rgba)], Some(&ds), &[]).unwrap();
            assert_eq!((pass.clear_depth, pass.clear_stencil), (0.0, 0));
            (pass.load[4], pass.stencil_load, dev.textures[&depth].initialized_aspects(0, 0))
        };
        let both = ASPECT_DEPTH | ASPECT_STENCIL;
        assert_eq!(pass(load(Store, Store)), (d::CLEAR, s::CLEAR, both), "a new texture");
        assert_eq!(pass(load(Discard, Store)), (d::LOAD, s::LOAD, ASPECT_STENCIL));
        assert_eq!(pass(load(Store, Discard)), (d::CLEAR, s::LOAD, ASPECT_DEPTH));
        assert_eq!(pass(load(Discard, Discard)), (d::LOAD, s::CLEAR, 0));
        // A pass that only reads an undefined aspect gives it its zeros too.
        assert_eq!(pass(read_only), (d::CLEAR, s::CLEAR, both));
        assert_eq!(pass(read_only), (d::LOAD, s::LOAD, both));
    }
}
