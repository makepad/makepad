#![forbid(unsafe_code)]

//! Binds a pass's `SetBindings` resources to a pipeline's HAL slots: by `(group, binding)`
//! through the pipeline's layout, or in order for precompiled shaders. A buffer bound with an
//! offset or a partial size (WebGL `bindBufferRange`, WebGPU binding ranges and dynamic
//! offsets), or bound where the HAL needs another buffer kind (a uniform buffer read as a
//! compute storage buffer), is bound through a view buffer holding that range. View buffers
//! are charged to the origin's VRAM quota and evicted when unused.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;

use makepad_hal::types::{buffer_kind, format, usage, HalSamplerDesc, Id as HalId, TextureCopyParams};
use makepad_web_types::{
    FastMap, FastSet, GpuAddressMode, GpuFilterMode, GpuBufferId, GpuBufferUsage, GpuError, GpuLimits, GpuResourceBinding, GpuSamplerDesc,
    GpuTextureDimension, GpuTextureId, GpuTextureUsage, GpuTextureViewDimension,
};

use crate::bind_layout::{BindKey, ComputeBindLayout, RenderBindLayout, ViewCount, MAX_DRAW_UBOS};
use crate::buffer::{map_buffer_kind, BufferEntry};
use crate::hal_session::HalSession;
use crate::pipeline::map_sampler_desc;
use crate::quota::QuotaTracker;
use crate::texture::TextureEntry;

/// View buffers a buffer keeps cached. Making another first destroys the ones the running pass
/// does not bind (an application cycling through ranges re-makes views, it never fails).
const MAX_CACHED_VIEWS: usize = 16;

/// Draws index the append-only lists of their pass. Inline blocks borrow the
/// recorded commands unless the backend adds or patches shader data.
#[derive(Default)]
pub struct PassBindings<'cmd> {
    pub textures: Vec<HalId>,
    pub texture_mips: Vec<[u32; 2]>,
    pub storage: Vec<HalId>,
    pub samplers: Vec<HalSamplerDesc>,
    pub inline_uniforms: Vec<(u32, Cow<'cmd, [u8]>)>,
}

#[derive(Clone, Debug, Default)]
pub struct DrawBinds {
    pub ubufs: [HalId; MAX_DRAW_UBOS],
    pub textures: Range<usize>,
    pub texture_mips: Range<usize>,
    pub storage: Range<usize>,
    pub samplers: Range<usize>,
    pub inline_uniforms: Range<usize>,
}

/// The HAL resources and params of one dispatch.
#[derive(Clone, Debug, Default)]
pub struct DispatchBinds {
    pub buffers: Vec<HalId>,
    pub textures: Vec<HalId>,
    pub sampled: Vec<HalId>,
    pub params: Vec<u8>,
}

/// A writable view whose contents go back into its buffer's range after the pass.
#[derive(Clone, Copy, Debug)]
pub struct CopyBack {
    pub view: HalId,
    pub dst: HalId,
    pub offset: u64,
    pub len: u64,
}

/// The VRAM quota view buffers are charged to: their device's origin.
pub struct ViewCharge {
    pub quota: QuotaTracker,
    pub origin: String,
    pub limits: GpuLimits,
}

/// A view refresh a compute pass holds back until the segment that reads it runs.
pub enum Refresh {
    Texture { src: HalId, dst: HalId, params: TextureCopyParams },
    Upload(HalId, Vec<u8>),
    Copy { src: HalId, dst: HalId, offset: u64, len: u64 },
}

/// The views of one pass. A view of a buffer the GPU may write (storage usage) is copied
/// once per pass (per compute segment); others when their buffer's generation moved. A
/// render pass refreshes views at once; a compute pass defers refreshes to their segment.
///
/// A device keeps one and starts it again for each pass, so a pass reuses the tables' storage.
pub struct PassViews {
    pub(crate) charge: ViewCharge,
    refreshed: FastSet<HalId>,
    images: Vec<(HalId, u64)>,
    volumes: FastMap<(GpuTextureId, u32), HalId>,
    sampled: FastMap<(GpuTextureId, u32, u32, [u32; 2], u16, u32), HalId>,
    refreshed_images: FastSet<HalId>,
    pub(crate) written_images: FastSet<HalId>,
    /// Views bound during the pass: never evicted while it runs.
    used: FastSet<HalId>,
    /// Writable views whose copy-back the current segment queued.
    queued: FastSet<HalId>,
    /// Buffers the current segment's dispatches write in place.
    written: FastSet<HalId>,
    pub copy_backs: Vec<CopyBack>,
    /// Whether refreshes wait in `refreshes` for their segment (a compute pass).
    deferred: bool,
    refreshes: Vec<Refresh>,
}

impl PassViews {
    pub fn new(charge: ViewCharge) -> Self {
        Self {
            charge,
            refreshed: FastSet::default(),
            images: Vec::new(),
            volumes: FastMap::default(),
            sampled: FastMap::default(),
            refreshed_images: FastSet::default(),
            written_images: FastSet::default(),
            used: FastSet::default(),
            queued: FastSet::default(),
            written: FastSet::default(),
            copy_backs: Vec::new(),
            deferred: false,
            refreshes: Vec::new(),
        }
    }

    /// Starts a render pass.
    pub fn begin_immediate(&mut self) {
        self.begin(false);
    }

    /// Starts a compute pass, whose refreshes run with their segment.
    pub fn begin_deferred(&mut self) {
        self.begin(true);
    }

    /// Forgets the last pass, also one that failed half-way. Its images are gone already
    /// ([`release`](Self::release)).
    fn begin(&mut self, deferred: bool) {
        debug_assert!(self.images.is_empty(), "the last pass was not released");
        self.clear_segment();
        self.volumes.clear();
        self.sampled.clear();
        self.used.clear();
        self.copy_backs.clear();
        self.refreshes.clear();
        self.deferred = deferred;
    }

    fn clear_segment(&mut self) {
        self.refreshed.clear();
        self.refreshed_images.clear();
        self.written_images.clear();
        self.queued.clear();
        self.written.clear();
    }

    /// The render pass's copy-backs, split into plain copies and per-buffer merges (see
    /// [`plan_copy_backs`]).
    pub fn take_copy_backs(&mut self) -> (Vec<CopyBack>, Vec<(HalId, u64, u64, Vec<CopyBack>)>) {
        plan_copy_backs(std::mem::take(&mut self.copy_backs), &self.written)
    }

    /// Whether a dispatch binding `kbufs` must start a new segment: it reads or writes a
    /// buffer the current segment writes, other than through the very view written there.
    /// A view refreshed before an earlier write would miss it, and a copy-back queued after
    /// the segment would overwrite a later write.
    pub fn conflicts(&self, kbufs: &[KernelBuffer], buffers: &HashMap<GpuBufferId, BufferEntry>) -> bool {
        kbufs.iter().any(|k| {
            let Some(e) = buffers.get(&k.id) else { return false };
            let len = k.size.unwrap_or(e.size.saturating_sub(k.offset));
            let backs = || self.copy_backs.iter().filter(|c| c.dst == e.hal_id);
            if binds_in_place(e, k.offset, len, buffer_kind::STORAGE) {
                return backs().next().is_some();
            }
            let view = e.views.get(&(k.offset, len, buffer_kind::STORAGE)).map(|(v, _)| *v);
            self.written.contains(&e.hal_id) || backs().any(|c| Some(c.view) != view)
        })
    }

    /// Records the buffers a prepared dispatch writes in place.
    pub fn note_writes(&mut self, kbufs: &[KernelBuffer], buffers: &HashMap<GpuBufferId, BufferEntry>) {
        for k in kbufs.iter().filter(|k| k.writable) {
            if let Some(e) = buffers.get(&k.id) {
                let len = k.size.unwrap_or(e.size.saturating_sub(k.offset));
                if binds_in_place(e, k.offset, len, buffer_kind::STORAGE) {
                    self.written.insert(e.hal_id);
                }
            }
        }
    }

    /// Ends a compute segment: its deferred refreshes and copy-backs, after which every view
    /// is refreshed again before it is read.
    pub fn end_segment(&mut self) -> (Vec<Refresh>, Vec<CopyBack>) {
        self.clear_segment();
        (std::mem::take(&mut self.refreshes), std::mem::take(&mut self.copy_backs))
    }
}

pub type BindingResult<T> = Result<T, GpuError>;

fn key_of(b: &GpuResourceBinding) -> Option<BindKey> {
    match b {
        GpuResourceBinding::UniformBuffer { group, binding, .. }
        | GpuResourceBinding::StorageBuffer { group, binding, .. }
        | GpuResourceBinding::Texture { group, binding, .. }
        | GpuResourceBinding::Sampler { group, binding, .. } => Some((*group, *binding)),
        GpuResourceBinding::InlineUniforms { .. } => None,
    }
}

fn find(bindings: &[GpuResourceBinding], key: BindKey, f: fn(&GpuResourceBinding) -> bool) -> Option<&GpuResourceBinding> {
    bindings.iter().find(|b| key_of(b) == Some(key) && f(b))
}

fn is_ubo(b: &GpuResourceBinding) -> bool {
    matches!(b, GpuResourceBinding::UniformBuffer { .. })
}
fn is_buffer(b: &GpuResourceBinding) -> bool {
    matches!(b, GpuResourceBinding::UniformBuffer { .. } | GpuResourceBinding::StorageBuffer { .. })
}
fn is_storage(b: &GpuResourceBinding) -> bool {
    matches!(b, GpuResourceBinding::StorageBuffer { .. })
}
fn is_texture(b: &GpuResourceBinding) -> bool {
    matches!(b, GpuResourceBinding::Texture { .. })
}

fn view_count(bindings: &[GpuResourceBinding], key: BindKey, count: ViewCount) -> BindingResult<u32> {
    let Some(GpuResourceBinding::Texture { mip_count, layer_count, dimension, .. }) = find(bindings, key, is_texture) else {
        return Err(unbound("texture", key));
    };
    Ok(match count {
        ViewCount::Levels => *mip_count,
        // A cube array counts cubes, a view descriptor counts faces.
        ViewCount::Layers if *dimension == GpuTextureViewDimension::CubeArray => layer_count / 6,
        ViewCount::Layers => *layer_count,
    })
}

#[test]
fn dispatch_counts_follow_the_bound_view_without_an_image_descriptor() {
    use makepad_web_gpu_shader::{ShaderCompileLimits, ShaderTargetDialect};
    use makepad_web_types::{GpuComputePipelineDesc, GpuShaderId, GpuTextureViewDimension};
    let src = "@group(0) @binding(1) var view_tex: texture_cube_array<f32>;
        @group(0) @binding(2) var<storage, read_write> dst: array<u32>;
        @compute @workgroup_size(1) fn main() {
            dst[0] = textureNumLayers(view_tex) + textureNumLevels(view_tex);
            dst[1] = textureNumLayers(view_tex);
        }";
    let desc = GpuComputePipelineDesc {
        shader: GpuShaderId(1), entry_point: "main".into(), constants: Vec::new(), label: None,
    };
    let bound = [GpuResourceBinding::Texture {
        sampled_format: None,
        group: 0, binding: 1, texture: GpuTextureId(1), base_mip: 2, mip_count: 3,
        base_layer: 1, layer_count: 12, dimension: GpuTextureViewDimension::CubeArray,
    }];
    for dialect in [ShaderTargetDialect::SpirV, ShaderTargetDialect::Msl, ShaderTargetDialect::Hlsl] {
        let prog = crate::bind_layout::wgsl_compute_program(src, &desc, dialect, &ShaderCompileLimits::DEFAULT).unwrap();
        let slots = &prog.layout.view_counts;
        assert!(prog.layout.sampled.is_empty());
        assert_eq!(slots.len(), 2);
        assert_ne!(slots[0].2, slots[1].2);
        assert_eq!(prog.layout.buffers[0].key, (0, 2));
        for &(key, count, offset) in slots {
            assert_ne!(prog.layout.buffers[0].words_offset, Some(offset));
            assert!(offset + 4 <= prog.compute_desc.push_size);
            let expected = match count { ViewCount::Layers => 2, ViewCount::Levels => 3 };
            assert_eq!(view_count(&bound, key, count).unwrap(), expected);
            assert!(view_count(&[], key, count).is_err());
        }
    }
}
fn is_sampler(b: &GpuResourceBinding) -> bool {
    matches!(b, GpuResourceBinding::Sampler { .. })
}

fn unbound(what: &str, key: BindKey) -> GpuError {
    GpuError::Validation(format!("{what} @group({}) @binding({}) is not bound", key.0, key.1))
}

/// Checks that every buffer and texture a `SetBindings` names exists, and returns the
/// textures it samples (to zero-initialize before the pass reads them).
pub fn validate_bindings<'a>(
    bindings: &'a [GpuResourceBinding],
    buffers: &HashMap<GpuBufferId, BufferEntry>,
    textures: &HashMap<GpuTextureId, TextureEntry>,
) -> BindingResult<impl Iterator<Item = GpuTextureId> + 'a> {
    for b in bindings {
        match b {
            GpuResourceBinding::UniformBuffer { buffer, .. } | GpuResourceBinding::StorageBuffer { buffer, .. } => {
                if !buffers.contains_key(buffer) {
                    return Err(GpuError::Validation("unknown buffer in bindings".into()));
                }
            }
            GpuResourceBinding::Texture { texture, .. } => {
                if !textures.contains_key(texture) {
                    return Err(GpuError::Validation("unknown sampled texture".into()));
                }
            }
            _ => {}
        }
    }
    Ok(bindings.iter().filter_map(|b| match b {
        GpuResourceBinding::Texture { texture, .. } => Some(*texture),
        _ => None,
    }))
}

/// The bound length of `[offset, offset + size)` of `e`, validated against its size.
fn bound_len(e: &BufferEntry, offset: u64, size: Option<u64>) -> BindingResult<u64> {
    if offset > e.size {
        return Err(GpuError::Validation(format!(
            "buffer binding offset {offset} exceeds buffer size {}",
            e.size
        )));
    }
    let len = size.unwrap_or(e.size - offset);
    if len == 0 || offset.checked_add(len).is_none_or(|end| end > e.size) {
        return Err(GpuError::Validation(format!(
            "buffer binding range [{offset}, +{len}) is empty or exceeds buffer size {}",
            e.size
        )));
    }
    Ok(len)
}

/// Whether `[offset, offset + len)` of `e` binds as `kind` through the buffer itself: all of
/// it, allocated as that kind (a storage buffer also serves as a uniform buffer). A vertex or
/// index allocation lacks uniform-buffer capability on D3D11 and Vulkan.
fn binds_in_place(e: &BufferEntry, offset: u64, len: u64, kind: u16) -> bool {
    let own = map_buffer_kind(e.usage) & buffer_kind::KIND_MASK;
    offset == 0
        && len == e.size
        && (own == kind || (kind == buffer_kind::UNIFORM && own == buffer_kind::STORAGE))
}

/// Destroys the cached views of `e` the running pass does not bind and releases their quota.
fn evict_unused(session: &mut HalSession, e: &mut BufferEntry, views: &PassViews) {
    let unused: Vec<((u64, u64, u16), HalId)> =
        e.views.iter().filter(|(_, (v, _))| !views.used.contains(v)).map(|(k, (v, _))| (*k, *v)).collect();
    for (key, view) in unused {
        e.views.remove(&key);
        session.destroy_buffer(view);
        let padded = key.1.div_ceil(16) * 16;
        e.view_bytes = e.view_bytes.saturating_sub(padded);
        views.charge.quota.release_vram_only(&views.charge.origin, padded);
    }
}

/// A new zeroed view buffer of `len` bytes for `e`, charged to the origin's quota.
fn new_view(session: &mut HalSession, e: &mut BufferEntry, views: &PassViews, len: u64, kind: u16) -> BindingResult<HalId> {
    let padded = len.div_ceil(16) * 16;
    if e.views.len() >= MAX_CACHED_VIEWS {
        evict_unused(session, e, views);
    }
    let c = &views.charge;
    if c.quota.reserve_vram_only(&c.origin, padded, c.limits).is_err() {
        evict_unused(session, e, views);
        c.quota.reserve_vram_only(&c.origin, padded, c.limits)?;
    }
    e.view_bytes += padded;
    let v = session.create_buffer(kind, padded);
    session.clear_buffer(v, 0, padded);
    Ok(v)
}

/// The HAL buffer through which `[offset, offset + size)` of `id` binds as `kind`, and the
/// bound length. A whole-buffer binding binds the buffer itself where its allocation serves
/// as `kind` ([`binds_in_place`]). Otherwise the range is copied into a view buffer cached on
/// the buffer: from the CPU shadow while it is current and the GPU never writes the buffer,
/// else by a GPU copy once per pass (segment); a writable view is copied back once per segment.
#[allow(clippy::too_many_arguments)]
pub fn buffer_view(
    session: &mut HalSession,
    buffers: &mut HashMap<GpuBufferId, BufferEntry>,
    views: &mut PassViews,
    id: GpuBufferId,
    offset: u64,
    size: Option<u64>,
    kind: u16,
    writable: bool,
) -> BindingResult<(HalId, u64)> {
    let e = buffers.get_mut(&id).ok_or_else(|| GpuError::Validation("unknown buffer in bindings".into()))?;
    let len = bound_len(e, offset, size)?;
    let gpu_written = e.usage.contains(GpuBufferUsage::STORAGE) || e.cpu_shadow.is_none();
    // AGX packs uniform blocks on the CPU, where it keeps no storage buffer.
    let serves = kind != buffer_kind::UNIFORM || !session.is_agx() || !e.usage.contains(GpuBufferUsage::STORAGE);
    let in_place = serves && binds_in_place(e, offset, len, kind);
    // Without buffer copies a view takes its bytes from the CPU shadow, and nothing takes them back.
    if session.is_agx() && !in_place && (writable || gpu_written || !e.shadow_valid) {
        return Err(crate::agx::no_copies());
    }
    if writable {
        // The shader writes the buffer: its CPU shadow is stale until read back.
        e.mark_gpu_written();
    }
    if in_place {
        if writable {
            views.written.insert(e.hal_id);
        }
        return Ok((e.hal_id, len));
    }
    let key = (offset, len, kind);
    let (view, copied_gen) = match e.views.get(&key) {
        Some(&(v, gen)) => (v, Some(gen)),
        None => (new_view(session, e, views, len, kind)?, None),
    };
    views.used.insert(view);
    let stale = if gpu_written { views.refreshed.insert(view) } else { copied_gen != Some(e.generation) };
    if stale {
        let range = offset as usize..(offset + len) as usize;
        match (&e.cpu_shadow, views.deferred.then_some(&mut views.refreshes)) {
            (Some(sh), None) if !gpu_written && e.shadow_valid => session.update_buffer(view, 0, &sh[range]),
            (Some(sh), Some(q)) if !gpu_written && e.shadow_valid => q.push(Refresh::Upload(view, sh[range].to_vec())),
            (_, None) => session.copy_buffer(e.hal_id, view, offset, 0, len),
            (_, Some(q)) => q.push(Refresh::Copy { src: e.hal_id, dst: view, offset, len }),
        }
    }
    if writable && views.queued.insert(view) {
        views.copy_backs.push(CopyBack { view, dst: e.hal_id, offset, len });
    }
    e.views.insert(key, (view, e.generation));
    Ok((view, len))
}

/// The writable views of one buffer a render pass merges back after its frame, over
/// `[offset, offset + len)` of `dst`: `snapshot` holds that range before the pass.
pub struct MergeBack {
    pub dst: HalId,
    pub offset: u64,
    pub len: u64,
    pub snapshot: Vec<u8>,
    pub views: Vec<CopyBack>,
}

/// Splits a render pass's copy-backs. A buffer whose writable views do not overlap and that
/// the pass does not write in place takes plain GPU copies; the others are merged (see
/// [`merge_view_writes`]): a full copy of one view would restore stale bytes over what another
/// view, or the buffer itself, received. Returns the plain copies and, per merged buffer, its
/// views and the range they cover.
pub fn plan_copy_backs<S: std::hash::BuildHasher>(
    backs: Vec<CopyBack>,
    written: &std::collections::HashSet<HalId, S>,
) -> (Vec<CopyBack>, Vec<(HalId, u64, u64, Vec<CopyBack>)>) {
    let mut by_dst: Vec<(HalId, Vec<CopyBack>)> = Vec::new();
    for c in backs {
        match by_dst.iter_mut().find(|(d, _)| *d == c.dst) {
            Some((_, v)) => v.push(c),
            None => by_dst.push((c.dst, vec![c])),
        }
    }
    let (mut plain, mut merged) = (Vec::new(), Vec::new());
    for (dst, group) in by_dst {
        let overlaps = group.iter().enumerate().any(|(i, a)| {
            group[i + 1..].iter().any(|b| a.offset < b.offset + b.len && b.offset < a.offset + a.len)
        });
        if !overlaps && !written.contains(&dst) {
            plain.extend(group);
            continue;
        }
        let start = group.iter().map(|c| c.offset).min().unwrap_or(0);
        let end = group.iter().map(|c| c.offset + c.len).max().unwrap_or(0);
        merged.push((dst, start, end - start, group));
    }
    (plain, merged)
}

/// The range of a buffer after a render pass from `current` (its contents after the frame,
/// with any in-place writes) and what each writable view held after it (`(offset in the
/// range, bytes)`): a view's byte that differs from `snapshot`, the range before the pass,
/// is a write through that view.
pub fn merge_view_writes(snapshot: &[u8], mut current: Vec<u8>, views: &[(usize, Vec<u8>)]) -> Vec<u8> {
    for (at, bytes) in views {
        for (i, &b) in bytes.iter().enumerate() {
            let k = at + i;
            if k < current.len() && snapshot.get(k) != Some(&b) {
                current[k] = b;
            }
        }
    }
    current
}

/// A bound uniform block shorter than the block the shader declares.
fn check_ubo_len(key: BindKey, len: u64, min: u64) -> BindingResult<()> {
    if len < min {
        return Err(GpuError::Validation(format!(
            "uniform buffer @group({}) @binding({}) binds {len} bytes; the shader's block needs {min}",
            key.0, key.1
        )));
    }
    Ok(())
}

fn sampler_or_default(b: Option<&GpuResourceBinding>) -> HalSamplerDesc {
    match b {
        Some(GpuResourceBinding::Sampler { sampler, .. }) => map_sampler_desc(sampler),
        _ => map_sampler_desc(&GpuSamplerDesc::default()),
    }
}

fn texture_hal(textures: &HashMap<GpuTextureId, TextureEntry>, b: Option<&GpuResourceBinding>) -> HalId {
    match b {
        Some(GpuResourceBinding::Texture { texture, .. }) => textures.get(texture).map_or(HalId::NONE, |t| t.hal_id),
        _ => HalId::NONE,
    }
}

/// The HAL resources a draw of a pipeline with `layout` binds from `bindings`.
pub fn render_binds<'cmd>(
    out: &mut PassBindings<'cmd>,
    session: &mut HalSession,
    layout: Option<&RenderBindLayout>,
    is_webgl: bool,
    bindings: &'cmd [GpuResourceBinding],
    buffers: &mut HashMap<GpuBufferId, BufferEntry>,
    textures: &HashMap<GpuTextureId, TextureEntry>,
    views: &mut PassViews,
) -> BindingResult<DrawBinds> {
    let mut ubufs = [HalId::NONE; MAX_DRAW_UBOS];
    let (tex, mips) = (out.textures.len(), out.texture_mips.len());
    let (storage, samplers, inline) = (out.storage.len(), out.samplers.len(), out.inline_uniforms.len());
    let ranges = |data: &PassBindings<'_>, ubufs| DrawBinds {
        ubufs,
        textures: tex..data.textures.len(),
        texture_mips: mips..data.texture_mips.len(),
        storage: storage..data.storage.len(),
        samplers: samplers..data.samplers.len(),
        inline_uniforms: inline..data.inline_uniforms.len(),
    };
    let Some(layout) = layout else {
        // Precompiled shaders bind in order.
        let mut ubo = 0;
        for b in bindings {
            match b {
                GpuResourceBinding::UniformBuffer { .. } if ubo == MAX_DRAW_UBOS => {
                    return Err(GpuError::Validation(format!(
                        "a draw binds at most {MAX_DRAW_UBOS} uniform buffers"
                    )));
                }
                GpuResourceBinding::UniformBuffer { buffer, offset, size, .. } => {
                    ubufs[ubo] = buffer_view(session, buffers, views, *buffer, *offset, *size, buffer_kind::UNIFORM, false)?.0;
                    ubo += 1;
                }
                GpuResourceBinding::StorageBuffer { buffer, offset, size, .. } => {
                    out.storage.push(buffer_view(session, buffers, views, *buffer, *offset, *size, buffer_kind::STORAGE, false)?.0);
                }
                GpuResourceBinding::Texture { .. } => out.textures.push(texture_hal(textures, Some(b))),
                GpuResourceBinding::Sampler { .. } => out.samplers.push(sampler_or_default(Some(b))),
                GpuResourceBinding::InlineUniforms { slot, bytes } => out.inline_uniforms.push((*slot, Cow::Borrowed(bytes))),
            }
        }
        return Ok(ranges(out, ubufs));
    };
    for (i, key) in layout.ubos.iter().enumerate() {
        match find(bindings, *key, is_ubo) {
            Some(GpuResourceBinding::UniformBuffer { buffer, offset, size, .. }) => {
                let (view, len) = buffer_view(session, buffers, views, *buffer, *offset, *size, buffer_kind::UNIFORM, false)?;
                check_ubo_len(*key, len, layout.ubo_min.get(i).copied().unwrap_or(0))?;
                ubufs[i] = view;
            }
            _ if layout.strict => return Err(unbound("uniform buffer", *key)),
            _ => {}
        }
    }
    let mut words = vec![0u32; layout.bounds_words as usize];
    for &(key, count, field) in &layout.view_counts {
        words[field as usize] = view_count(bindings, key, count)?;
    }
    for (i, (key, field)) in layout.storage.iter().enumerate() {
        let Some(GpuResourceBinding::StorageBuffer { buffer, offset, size, read_only, .. }) = find(bindings, *key, is_storage) else {
            return Err(unbound("storage buffer", *key));
        };
        // A range the shader writes binds through a view copied back after the pass.
        let writable = layout.storage_writable.get(i).copied().unwrap_or(false);
        if writable && *read_only {
            return Err(GpuError::Validation("writable shader storage requires a writable binding".into()));
        }
        let (view, len) = buffer_view(session, buffers, views, *buffer, *offset, *size, buffer_kind::STORAGE, writable)?;
        out.storage.push(view);
        if let Some(w) = field.and_then(|f| words.get_mut(f as usize)) {
            *w = (len / 4) as u32;
        }
    }
    if !words.is_empty() {
        let mut bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        bytes.resize(bytes.len().div_ceil(16) * 16, 0);
        out.inline_uniforms.push((0, Cow::Owned(bytes)));
    }
    let native_mips = matches!(session.info().backend, makepad_hal::types::backend_id::METAL | makepad_hal::types::backend_id::VULKAN);
    let mut volumes = Vec::new();
    for key in &layout.textures {
        let b = find(bindings, *key, is_texture);
        if b.is_none() && layout.strict {
            return Err(unbound("texture", *key));
        }
        if let (true, Some(GpuResourceBinding::Texture { texture, base_mip, .. })) = (session.is_agx(), b) {
            let t = textures.get(texture).ok_or_else(|| GpuError::Validation("unknown texture".into()))?;
            crate::agx::check_sampled(&t.desc, *base_mip)?;
        }
        if is_webgl && session.info().dialect == makepad_hal::types::dialect::SPIRV {
            if let Some(GpuResourceBinding::Texture { texture, base_mip, .. }) = b {
                let t = textures.get(texture).ok_or_else(|| GpuError::Validation("unknown texture".into()))?;
                if let Some(id) = t.sampled_slices(*base_mip)? {
                    let Some(GpuResourceBinding::Sampler { sampler, .. }) = find(bindings, *key, is_sampler) else {
                        return Err(unbound("volume sampler", *key));
                    };
                    let depth = t.mip_slices(*base_mip);
                    if t.desc.mip_level_count > base_mip + 1 && sampler.lod_max_clamp >= 0.5
                        || depth > 1 && (sampler.min_filter != GpuFilterMode::Nearest || sampler.mag_filter != GpuFilterMode::Nearest)
                    {
                        return Err(GpuError::Unsupported("filtered or mipmapped volume sampling".into()));
                    }
                    let wrap = match sampler.address_mode_w {
                        GpuAddressMode::ClampToEdge => 0.0, GpuAddressMode::Repeat => 1.0, GpuAddressMode::MirrorRepeat => 2.0,
                    };
                    volumes.push([depth as f32, wrap, 0.0, 0.0]);
                    out.textures.push(id);
                    continue;
                }
            }
        }
        if let Some(binding) = b {
            if let Some(id) = views.sampled_image(session, textures, binding, native_mips)? {
                out.textures.push(id);
                continue;
            }
        }
        if native_mips {
            if let Some(GpuResourceBinding::Texture { texture, base_mip, mip_count, .. }) = b {
                if textures.get(texture).is_some_and(|t| *base_mip != 0 || *mip_count < t.desc.mip_level_count) {
                    out.texture_mips.resize(mips + (out.textures.len() - tex), [0; 2]);
                    out.texture_mips.push([*base_mip, *mip_count]);
                }
            }
        }
        out.textures.push(texture_hal(textures, b));
    }
    for key in &layout.samplers {
        let b = key.and_then(|k| find(bindings, k, is_sampler));
        if let (None, Some(k), true) = (b, key, layout.strict) {
            return Err(unbound("sampler", *k));
        }
        if is_webgl && !native_mips {
            if let (Some(GpuResourceBinding::Sampler { sampler, .. }), Some(GpuResourceBinding::Texture { base_mip, sampled_format: None, .. })) =
                (b, key.and_then(|k| find(bindings, k, is_texture))) {
                let mut sampler = sampler.clone();
                sampler.lod_min_clamp += *base_mip as f32;
                sampler.lod_max_clamp += *base_mip as f32;
                out.samplers.push(map_sampler_desc(&sampler));
                continue;
            }
        }
        out.samplers.push(sampler_or_default(b));
    }
    for b in bindings {
        if let GpuResourceBinding::InlineUniforms { slot, bytes } = b {
            if !out.inline_uniforms[inline..].iter().any(|(s, _)| s == slot) {
                out.inline_uniforms.push((*slot, Cow::Borrowed(bytes)));
            }
        }
    }
    if !volumes.is_empty() {
        let Some((_, block)) = out.inline_uniforms[inline..].iter_mut().find(|(slot, _)| *slot == 0) else {
            return Err(GpuError::Validation("volume sampling needs WebGL uniforms".into()));
        };
        let block = block.to_mut();
        for view in volumes {
            for n in view { block.extend_from_slice(&n.to_le_bytes()); }
        }
    }
    Ok(ranges(out, ubufs))
}

#[test]
fn webgl_draw_binding_ranges_follow_each_set() {
    use crate::hal_session::{HalBackendMode, HalHost};
    use makepad_web_types::GpuTextureDesc;
    let host = HalHost::new(HalBackendMode::Auto);
    let mut session = host.open_session().unwrap();
    let charge = ViewCharge { quota: QuotaTracker::new(), origin: String::new(), limits: GpuLimits::DEFAULT };
    let mut views = PassViews::new(charge);
    views.begin_immediate();
    let mut buffers = HashMap::new();
    let id = GpuTextureId(1);
    let hal_id = HalId::new(1, 1);
    let textures = HashMap::from([(id, TextureEntry::new(hal_id, format::RGBA8, GpuTextureDesc {
        width: 4, height: 4, mip_level_count: 2, ..Default::default()
    }, 80))]);
    let layout = RenderBindLayout { textures: vec![(0, 0), (0, 1)], samplers: vec![None], ..Default::default() };
    let bindings = |byte, base_mip| [
        GpuResourceBinding::InlineUniforms { slot: 0, bytes: vec![byte; 256] },
        GpuResourceBinding::Texture {
            group: 0, binding: 1, texture: id, sampled_format: None, dimension: GpuTextureViewDimension::D2,
            base_mip, mip_count: 2 - base_mip, base_layer: 0, layer_count: 1,
        },
    ];
    // The second level, where the GPU has one.
    let sets = [bindings(5, 0), bindings(9, u32::from(!session.is_agx()))];
    let start = std::time::Instant::now();
    for _ in 0..128 {
        let mut pass = PassBindings::default();
        let mut draws = Vec::with_capacity(64);
        for i in 0..64 {
            let set = &sets[i % 2];
            assert!(validate_bindings(set, &buffers, &textures).unwrap().eq([id]));
            draws.push(render_binds(&mut pass, &mut session, Some(&layout), true, set, &mut buffers, &textures, &mut views).unwrap());
        }
        std::hint::black_box((&draws, &pass));
    }
    println!("8192 binding sets: {:?}", start.elapsed());

    let mut pass = PassBindings::default();
    for i in 0..8192 {
        render_binds(&mut pass, &mut session, Some(&layout), true, &sets[i % 2], &mut buffers, &textures, &mut views).unwrap();
    }
    assert_eq!(pass.samplers.len(), 8192);
    assert_eq!(pass.textures.len(), 16384);
    assert_eq!(pass.inline_uniforms.len(), 8192);
    for (i, (slot, bytes)) in pass.inline_uniforms.iter().enumerate() {
        let GpuResourceBinding::InlineUniforms { bytes: source, .. } = &sets[i % 2][0] else { unreachable!() };
        assert_eq!((*slot, bytes.as_ptr()), (0, source.as_ptr()));
        assert_eq!(pass.textures[i * 2..][..2], [HalId::NONE, hal_id]);
    }
    if matches!(session.info().backend, makepad_hal::types::backend_id::METAL | makepad_hal::types::backend_id::VULKAN) {
        assert_eq!(pass.texture_mips.len(), 8192);
        assert!(pass.texture_mips.chunks_exact(2).all(|p| p == [[0, 0], [1, 1]]));
    }
    for (i, set) in sets.iter().enumerate() {
        let b = render_binds(&mut pass, &mut session, Some(&layout), true, set, &mut buffers, &textures, &mut views).unwrap();
        let GpuResourceBinding::InlineUniforms { bytes, .. } = &set[0] else { unreachable!() };
        assert_eq!(b.inline_uniforms, 8192 + i..8193 + i);
        assert_eq!(pass.inline_uniforms[b.inline_uniforms][0].1.as_ptr(), bytes.as_ptr());
        assert_eq!(b.samplers, 8192 + i..8193 + i);
        assert_eq!(pass.textures[b.textures], [HalId::NONE, hal_id]);
        if matches!(session.info().backend, makepad_hal::types::backend_id::METAL | makepad_hal::types::backend_id::VULKAN) {
            assert_eq!(b.texture_mips, 8192..8192 + 2 * i);
        }
    }
}

/// One buffer a dispatch binds: the bound range and how the kernel uses it.
#[derive(Clone, Copy, Debug)]
pub struct KernelBuffer {
    pub id: GpuBufferId,
    pub offset: u64,
    pub size: Option<u64>,
    pub writable: bool,
    pub words_offset: Option<u32>,
}

fn kernel_buffer(b: &GpuResourceBinding, writable: bool, words_offset: Option<u32>) -> Option<KernelBuffer> {
    match *b {
        GpuResourceBinding::StorageBuffer { buffer, offset, size, read_only, .. } => {
            Some(KernelBuffer { id: buffer, offset, size, writable: writable && !read_only, words_offset })
        }
        GpuResourceBinding::UniformBuffer { buffer, offset, size, .. } => {
            Some(KernelBuffer { id: buffer, offset, size, writable: false, words_offset })
        }
        _ => None,
    }
}

/// The buffers a dispatch of a pipeline with `layout` binds from `bindings`, in HAL order:
/// a precompiled kernel's buffer bindings in order, a WGSL kernel's by its layout.
pub fn kernel_buffers(layout: Option<&ComputeBindLayout>, bindings: &[GpuResourceBinding]) -> BindingResult<Vec<KernelBuffer>> {
    let Some(layout) = layout else {
        return Ok(bindings.iter().filter_map(|b| kernel_buffer(b, true, None)).collect());
    };
    layout
        .buffers
        .iter()
        .map(|slot| {
            find(bindings, slot.key, is_buffer)
                .and_then(|b| kernel_buffer(b, slot.writable, slot.words_offset))
                .ok_or_else(|| unbound("compute buffer", slot.key))
        })
        .collect()
}

impl PassViews {
    /// A HAL descriptor can select mip levels on some backends but not a
    /// range of layers or a different sRGB encoding. Reuse an exact
    /// image for such views and copy its bytes once per read segment.
    fn sampled_image(&mut self, session: &mut HalSession, textures: &HashMap<GpuTextureId, TextureEntry>,
        binding: &GpuResourceBinding, native_mips: bool) -> BindingResult<Option<HalId>> {
        let &GpuResourceBinding::Texture {
            texture, base_mip, mip_count, base_layer, layer_count, sampled_format: Some(view), dimension, ..
        } = binding else { return Ok(None) };
        let t = textures.get(&texture).ok_or_else(|| GpuError::Validation("unknown sampled texture".into()))?;
        let stencil = view == makepad_web_types::GpuTextureFormat::Stencil8 && t.desc.format.has_stencil();
        // Six layers without `ARRAY` make a cube.
        let shape = match dimension {
            GpuTextureViewDimension::D2 | GpuTextureViewDimension::Cube => 0,
            GpuTextureViewDimension::D2Array | GpuTextureViewDimension::CubeArray => usage::ARRAY,
            GpuTextureViewDimension::D3 if t.is_native_volume() => usage::VOLUME,
            _ => return Ok(None),
        };
        let format = if stencil {
            format::R8_UINT
        } else if t.desc.format == view || t.desc.format.is_depth_stencil() {
            t.hal_format
        } else if t.desc.format.linear() == view.linear() {
            crate::texture::map_texture_format(view)?
        } else {
            return Err(GpuError::Validation("incompatible sampled view format".into()));
        };
        let volume = shape == usage::VOLUME;
        let whole = if dimension == GpuTextureViewDimension::D2 {
            !t.desc.is_array && t.desc.depth_or_array_layers == 1
        } else {
            volume || layer_count == t.desc.depth_or_array_layers
        };
        if format == t.hal_format && base_layer == 0 && whole
            && (native_mips || base_mip == 0 && mip_count == t.desc.mip_level_count)
        {
            return Ok(None);
        }
        if session.is_agx() { return Err(crate::agx::no_copies()); }
        if dimension == GpuTextureViewDimension::D2 && layer_count != 1 || layer_count == 0 || mip_count == 0
            || dimension == GpuTextureViewDimension::Cube && layer_count != 6
            || !volume && base_layer.checked_add(layer_count).is_none_or(|end| end > t.desc.depth_or_array_layers)
            || base_mip.checked_add(mip_count).is_none_or(|end| end > t.desc.mip_level_count)
            || t.desc.dimension != if volume { GpuTextureDimension::D3 } else { GpuTextureDimension::D2 }
        {
            return Err(GpuError::Validation("invalid sampled view range".into()));
        }
        let key = (texture, base_mip, mip_count, [base_layer, layer_count], shape, format);
        let id = if let Some(&id) = self.sampled.get(&key) {
            // Compute cannot write a stencil plane between dispatches.
            if stencil { return Ok(Some(id)); }
            id
        } else {
            let (w, h) = crate::texture::mip_extent(t.desc.width, t.desc.height, base_mip);
            let layers = if volume { t.mip_slices(base_mip) } else { layer_count };
            let id = self.image(session, format, [w, h, layers], mip_count, shape | if format::is_depth(format) { usage::RENDER_TARGET } else { 0 })?;
            self.sampled.insert(key, id);
            id
        };
        if self.refreshed_images.insert(id) {
            for mip in 0..mip_count {
                let (w, h) = crate::texture::mip_extent(t.desc.width, t.desc.height, base_mip + mip);
                if stencil {
                    // Sampling a HAL depth/stencil image always selects depth.
                    // Expose the other plane as unsigned integer texels.
                    if !session.is_headless() {
                        let rect = [0, 0, w, h];
                        let Some((stride, at)) = format::stencil_byte(t.hal_format) else {
                            return Err(GpuError::Unsupported("missing stencil plane".into()));
                        };
                        for layer in 0..layer_count {
                            let (status, mut data) = crate::texture_copy::readback_subresource(session, t, base_mip + mip, base_layer + layer, rect)?;
                            if status != makepad_hal::types::readback::NATIVE || data.len() as u64 != u64::from(w) * u64::from(h) * stride as u64 {
                                return Err(GpuError::Unsupported("incomplete stencil readback".into()));
                            }
                            crate::texture_copy::extract_plane(&mut data, stride, at, 1);
                            session.update_texture(id, mip as u16, rect, layer, &data);
                        }
                    }
                    continue;
                }
                let (layers, depth) = if volume { (1, t.mip_slices(base_mip + mip)) } else { (layer_count, 1) };
                for layer in 0..layers {
                    let params = TextureCopyParams {
                        src_mip: base_mip + mip, src_layer: base_layer + layer, src_origin: [0; 3],
                        dst_mip: mip, dst_layer: layer, dst_origin: [0; 3], extent: [w, h, depth],
                    };
                    if self.deferred {
                        self.refreshes.push(Refresh::Texture { src: t.hal_id, dst: id, params });
                    } else {
                        session.copy_texture(t.hal_id, id, params);
                    }
                }
            }
        }
        Ok(Some(id))
    }

    pub(crate) fn image(&mut self, session: &mut HalSession, format: u32, [w, h, layers]: [u32; 3], levels: u32, flags: u16) -> BindingResult<HalId> {
        let bytes = (0..levels).map(|m| {
            let layers = if flags & usage::VOLUME != 0 { (layers >> m).max(1) } else { layers };
            format::level_bytes(format, (w >> m).max(1), (h >> m).max(1)) * u64::from(layers)
        }).sum();
        let c = &self.charge;
        c.quota.reserve_texture(&c.origin, bytes, c.limits)?;
        let id = session.create_texture(usage::SAMPLED | usage::NO_AUTO_MIPS | flags, format, w, h, layers, levels);
        self.images.push((id, bytes));
        Ok(id)
    }

    /// Ends the pass: its images go back to the session and the quota.
    pub fn release(&mut self, session: &mut HalSession) {
        self.refreshes.clear();
        for (id, bytes) in self.images.drain(..) {
            session.destroy_texture(id);
            self.charge.quota.release_texture(&self.charge.origin, bytes);
        }
    }

    /// A compute pass can sample the same read-only volume view many times.
    /// Pack it once, directly by GPU copies from the backing array slices.
    fn volume(&mut self, session: &mut HalSession, textures: &HashMap<GpuTextureId, TextureEntry>,
        binding: &GpuResourceBinding, params: &mut [u8]) -> BindingResult<HalId> {
        let &GpuResourceBinding::Texture { texture, base_mip, .. } = binding else {
            return Err(GpuError::Validation("expected volume texture".into()));
        };
        let t = textures.get(&texture).ok_or_else(|| GpuError::Validation("unknown volume texture".into()))?;
        if t.desc.dimension != GpuTextureDimension::D3 || base_mip >= t.desc.mip_level_count {
            return Err(GpuError::Validation("invalid volume mip".into()));
        }
        if format::is_block(t.hal_format) {
            return Err(GpuError::Unsupported("compute volume load needs an uncompressed texture".into()));
        }
        let (w, h) = crate::texture::mip_extent(t.desc.width, t.desc.height, base_mip);
        let depth = t.mip_slices(base_mip);
        let max = self.charge.limits.max_texture_dim_2d;
        let cols = depth.min(max / w);
        if cols == 0 || depth.div_ceil(cols) > max / h {
            return Err(GpuError::Unsupported("volume mip exceeds the maximum 2D image extent".into()));
        }
        for (dst, v) in params.chunks_exact_mut(4).zip([w, h, depth, cols]) {
            dst.copy_from_slice(&v.to_le_bytes());
        }
        if let Some(&id) = self.volumes.get(&(texture, base_mip)) { return Ok(id); }
        let (width, height) = (w * cols, h * depth.div_ceil(cols));
        let id = self.image(session, t.hal_format, [width, height, 1], 1, 0)?;
        self.volumes.insert((texture, base_mip), id);
        for z in 0..depth {
            let sub = t.hal_slice(base_mip, z)?;
            let (layer, src_z) = sub.layer_z();
            session.copy_texture(sub.id, id, TextureCopyParams {
                src_mip: sub.mip, src_layer: layer, src_origin: [0, 0, src_z],
                dst_mip: 0, dst_layer: 0, dst_origin: [w * (z % cols), h * (z / cols), 0],
                extent: [w, h, 1],
            });
        }
        Ok(id)
    }
}

#[test]
fn sampled_slices_refresh_per_segment_and_release_their_quota() {
    use crate::hal_session::{HalBackendMode, HalHost};
    use makepad_web_types::{GpuTextureDesc, GpuTextureFormat, GpuTextureViewDimension};
    let mut session = HalHost::new(HalBackendMode::Headless).open_session().unwrap();
    let charge = ViewCharge {
        quota: QuotaTracker::new(), origin: String::new(),
        limits: GpuLimits { max_vram_bytes_per_origin: 80, ..GpuLimits::DEFAULT },
    };
    let quota = charge.quota.clone();
    let mut views = PassViews::new(charge);
    views.begin_deferred();
    let texture = GpuTextureId(1);
    let source = session.create_texture(usage::SAMPLED | usage::ARRAY, format::RGBA8, 8, 8, 3, 3);
    let textures = HashMap::from([(texture, TextureEntry::new(source, format::RGBA8, GpuTextureDesc {
        width: 8, height: 8, depth_or_array_layers: 3, mip_level_count: 3, is_array: true, ..Default::default()
    }, 1008))]);
    let binding = |layer| GpuResourceBinding::Texture {
        group: 0, binding: 0, texture, sampled_format: Some(GpuTextureFormat::Rgba8UnormSrgb),
        base_mip: 1, mip_count: 2, base_layer: layer, layer_count: 1, dimension: GpuTextureViewDimension::D2,
    };
    let id = views.sampled_image(&mut session, &textures, &binding(2), false).unwrap().unwrap();
    assert_ne!(id, source);
    for _ in 0..2 {
        assert_eq!(views.sampled_image(&mut session, &textures, &binding(2), false).unwrap(), Some(id));
        let (copies, _) = views.end_segment();
        assert_eq!(copies.len(), 2);
        for (mip, copy) in copies.into_iter().enumerate() {
            let Refresh::Texture { src, dst, params } = copy else { panic!("expected texture copy") };
            assert_eq!((src, dst), (source, id));
            assert_eq!((params.src_mip, params.src_layer, params.dst_mip), (mip as u32 + 1, 2, mip as u32));
            assert_eq!(params.extent, [4 >> mip, 4 >> mip, 1]);
        }
    }
    assert!(matches!(views.sampled_image(&mut session, &textures, &binding(1), false), Err(GpuError::QuotaExceeded(_))));
    assert_eq!(quota.stats_snapshot("").total_vram_bytes, 80);
    views.release(&mut session);
    assert_eq!(quota.stats_snapshot("").total_vram_bytes, 0);
    // The next pass starts without the last one's images, its queued refreshes or its quota.
    views.begin_deferred();
    let next = views.sampled_image(&mut session, &textures, &binding(2), false).unwrap().unwrap();
    assert_ne!(next, id);
    assert_eq!(views.end_segment().0.len(), 2);
    views.sampled_image(&mut session, &textures, &binding(2), false).unwrap();
    views.release(&mut session);
    views.begin_immediate();
    assert!(views.end_segment().0.is_empty());
    assert_eq!(quota.stats_snapshot("").total_vram_bytes, 0);
    session.destroy_texture(source);
}

/// The HAL resources and params a dispatch of a pipeline with `layout` binds from `bindings`:
/// its `kbufs` (a uniform buffer through a storage-kind view), each buffer's bound word count
/// in its params slot, storage and sampled textures.
#[allow(clippy::too_many_arguments)]
pub fn compute_binds(
    session: &mut HalSession,
    layout: Option<&ComputeBindLayout>,
    push_size: usize,
    bindings: &[GpuResourceBinding],
    kbufs: &[KernelBuffer],
    buffers: &mut HashMap<GpuBufferId, BufferEntry>,
    textures: &HashMap<GpuTextureId, TextureEntry>,
    views: &mut PassViews,
) -> BindingResult<DispatchBinds> {
    let mut out = DispatchBinds { params: vec![0u8; push_size], ..Default::default() };
    for k in kbufs {
        let (view, len) = buffer_view(session, buffers, views, k.id, k.offset, k.size, buffer_kind::STORAGE, k.writable)?;
        out.buffers.push(view);
        if let Some(dst) = k.words_offset.and_then(|off| out.params.get_mut(off as usize..off as usize + 4)) {
            dst.copy_from_slice(&((len / 4) as u32).to_le_bytes());
        }
    }
    let Some(layout) = layout else {
        // Precompiled kernels bind textures in order.
        for b in bindings {
            match b {
                GpuResourceBinding::Texture { texture, .. } => {
                    let Some(t) = textures.get(texture) else { continue };
                    if t.desc.usage.contains(GpuTextureUsage::STORAGE_BINDING) {
                        out.textures.push(t.hal_id);
                    } else {
                        out.sampled.push(t.hal_id);
                    }
                }
                GpuResourceBinding::InlineUniforms { bytes, .. } => {
                    let n = bytes.len().min(push_size);
                    out.params[..n].copy_from_slice(&bytes[..n]);
                }
                _ => {}
            }
        }
        return Ok(out);
    };
    for &(key, count, offset) in &layout.view_counts {
        let word = out.params.get_mut(offset as usize..offset as usize + 4)
            .ok_or_else(|| GpuError::Validation("texture view count exceeds dispatch layout".into()))?;
        word.copy_from_slice(&view_count(bindings, key, count)?.to_le_bytes());
    }
    for key in &layout.storage_textures {
        let b = find(bindings, *key, is_texture).ok_or_else(|| unbound("compute texture", *key))?;
        out.textures.push(texture_hal(textures, Some(b)));
    }
    for key in &layout.sampled {
        let b = find(bindings, *key, is_texture).ok_or_else(|| unbound("compute texture", *key))?;
        out.sampled.push(views.sampled_image(session, textures, b, false)?.unwrap_or_else(|| texture_hal(textures, Some(b))));
    }
    for &(slot, offset) in &layout.volume_params {
        let key = layout.sampled[slot];
        let b = find(bindings, key, is_texture).ok_or_else(|| unbound("compute volume", key))?;
        let params = out.params.get_mut(offset as usize..offset as usize + 16)
            .ok_or_else(|| GpuError::Validation("volume parameters exceed dispatch layout".into()))?;
        out.sampled[slot] = views.volume(session, textures, b, params)?;
    }
    for key in &layout.samplers {
        find(bindings, *key, is_sampler).ok_or_else(|| unbound("compute sampler", *key))?;
    }
    Ok(out)
}
