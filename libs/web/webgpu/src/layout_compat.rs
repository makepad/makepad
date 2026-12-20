#![forbid(unsafe_code)]

//! Pipeline layouts against shaders: `"auto"` layout synthesis, WebGPU "validating shader
//! binding" for explicit layouts, and the texture access the shared binding types cannot carry
//! (they know only read-write or not, and no external textures).

use std::collections::btree_map::Entry;
use std::collections::BTreeMap;

use makepad_web_types::{
    GpuBindGroupLayoutEntry, GpuBindingType, GpuShaderId, GpuShaderStage, GpuTextureFormat, GpuTextureSampleType,
    WgslEntryPointInfo, WgslModuleReflection,
};

use crate::format_caps::{self, FormatFeatures};
use crate::wgsl_reflect::scan_binding_decls;
use crate::WebGpuHostState;

/// How a binding accesses its texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextureAccess {
    ReadOnly,
    WriteOnly,
    ReadWrite,
    /// An external texture, laid out as a 2D float texture.
    External,
}

/// One bind group's storage and external texture access, by binding.
pub(crate) type GroupAccess = BTreeMap<u32, TextureAccess>;
/// A shader module's storage and external texture access, by `(group, binding)`.
pub(crate) type ModuleAccess = BTreeMap<(u32, u32), TextureAccess>;

/// Whether `binding` is an `externalTexture` entry.
pub(crate) fn is_external(access: &GroupAccess, binding: u32) -> bool {
    access.get(&binding) == Some(&TextureAccess::External)
}

/// Resolve the entry point once, so layout validation and the backend use the same stage.
pub(crate) struct StageUse<'a> {
    pub shader: Option<GpuShaderId>,
    pub access: Option<&'a ModuleAccess>,
    pub entry: Option<&'a WgslEntryPointInfo>,
}

pub(crate) fn pick_entry_point<'a>(
    entries: &'a [WgslEntryPointInfo],
    stage: GpuShaderStage,
    requested: Option<&str>,
) -> Option<&'a WgslEntryPointInfo> {
    if let Some(name) = requested {
        entries.iter().find(|e| e.stage == stage && e.name == name)
    } else {
        let mut candidates = entries.iter().filter(|e| e.stage == stage);
        let first = candidates.next()?;
        candidates.next().is_none().then_some(first)
    }
}

/// Corrects `refl`'s binding types with what `source` declares (a texture's dimension and
/// multisampling, a storage texture's dimension) and returns its textures' access.
pub(crate) fn refine_reflection(refl: &mut WgslModuleReflection, source: &str) -> ModuleAccess {
    use GpuBindingType as T;
    let decls = scan_binding_decls(source);
    for ep in &mut refl.entry_points {
        for (group, entries) in &mut ep.bind_groups {
            for e in entries {
                match (&mut e.ty, decls.get(&(*group, e.binding))) {
                    (T::Texture { dimension, multisampled, .. }, Some((T::Texture { dimension: d, multisampled: m, .. }, _))) => {
                        (*dimension, *multisampled) = (*d, *m);
                    }
                    (T::StorageTexture { dimension, .. }, Some((T::StorageTexture { dimension: d, .. }, _))) => *dimension = *d,
                    _ => {}
                }
            }
        }
    }
    decls.into_iter().filter_map(|(at, (_, access))| Some((at, access?))).collect()
}

/// An `"auto"` layout: per group, the bindings the stages use, each visible to every stage that
/// uses it. A group at or past `max_bind_groups`, or one binding used as two resource types (or
/// with two texture accesses), fails before any group is allocated.
pub(crate) fn synthesize_auto_layouts(
    stages: &[StageUse<'_>],
    max_bind_groups: u32,
) -> Result<(Vec<Vec<GpuBindGroupLayoutEntry>>, Vec<GroupAccess>), String> {
    let mut merged: BTreeMap<u32, BTreeMap<u32, GpuBindGroupLayoutEntry>> = BTreeMap::new();
    let mut access: BTreeMap<u32, GroupAccess> = BTreeMap::new();
    for st in stages {
        let ep = st.entry.ok_or("Missing or ambiguous shader entry point")?;
        for (group, group_entries) in &ep.bind_groups {
            if *group >= max_bind_groups {
                return Err(format!("The shader uses @group({group}), at or past maxBindGroups {max_bind_groups}"));
            }
            let gmap = merged.entry(*group).or_default();
            for &entry in group_entries {
                let conflict = |what: &str| format!("Shader stages use @group({group}) @binding({}) with different {what}", entry.binding);
                let used = st.access.and_then(|m| m.get(&(*group, entry.binding))).copied();
                let group_access = access.entry(*group).or_default();
                let visibility = entry.visibility.union(ep.stage);
                match gmap.entry(entry.binding) {
                    Entry::Vacant(v) => {
                        group_access.extend(used.map(|a| (entry.binding, a)));
                        v.insert(GpuBindGroupLayoutEntry { binding: entry.binding, visibility, ty: entry.ty });
                    }
                    Entry::Occupied(mut o) => {
                        if group_access.get(&entry.binding).copied() != used {
                            return Err(conflict("texture access"));
                        }
                        let e = o.get_mut();
                        e.ty = merge_binding_types(e.ty, entry.ty).ok_or_else(|| conflict("resource types"))?;
                        e.visibility = e.visibility.union(visibility);
                    }
                }
            }
        }
    }
    let group_count = merged.keys().next_back().map_or(0, |&g| g + 1);
    let groups = (0..group_count).map(|g| merged.remove(&g).map(|m| m.into_values().collect()).unwrap_or_default()).collect();
    let access = (0..group_count).map(|g| access.remove(&g).unwrap_or_default()).collect();
    Ok((groups, access))
}

/// Two stages' uses of one binding: the same resource type, with the larger minimum binding size.
fn merge_binding_types(a: GpuBindingType, b: GpuBindingType) -> Option<GpuBindingType> {
    use GpuBindingType as T;
    match (a, b) {
        (T::UniformBuffer { has_dynamic_offset, min_binding_size: x }, T::UniformBuffer { min_binding_size: y, .. }) => {
            Some(T::UniformBuffer { has_dynamic_offset, min_binding_size: x.max(y) })
        }
        (T::StorageBuffer { read_only, has_dynamic_offset, min_binding_size: x }, T::StorageBuffer { read_only: r, min_binding_size: y, .. })
            if read_only == r =>
        {
            Some(T::StorageBuffer { read_only, has_dynamic_offset, min_binding_size: x.max(y) })
        }
        (T::Texture { dimension, multisampled, sample_type: sa }, T::Texture { dimension: d, multisampled: ms, sample_type: sb })
            if dimension == d && multisampled == ms && matches!((sa, sb),
                (GpuTextureSampleType::Float, GpuTextureSampleType::UnfilterableFloat)
                | (GpuTextureSampleType::UnfilterableFloat, GpuTextureSampleType::Float)) =>
        {
            Some(T::Texture { dimension, multisampled, sample_type: GpuTextureSampleType::Float })
        }
        _ => (a == b).then_some(a),
    }
}

/// WebGPU "validating shader binding": every binding the stage's entry point uses must be in the
/// explicit layout `groups`, visible to the stage, and of a compatible type: the same buffer type
/// with a `minBindingSize` of 0 or at least the shader's; the same sampler kind; a texture of the
/// same dimension and multisampling with a matching sample type (float and unfilterable-float
/// match each other), external or not; a storage texture of the same format, dimension and access (a read-write
/// layout also takes a write-only use). A texture read with a filtering sampler must be filterable.
pub(crate) fn check_layout_compat(groups: &[Vec<GpuBindGroupLayoutEntry>], access: &[GroupAccess], st: &StageUse<'_>) -> Result<(), String> {
    use GpuBindingType as T;
    let ep = st.entry.ok_or("Missing or ambiguous shader entry point")?;
    let float = |t: GpuTextureSampleType| matches!(t, GpuTextureSampleType::Float | GpuTextureSampleType::UnfilterableFloat);
    let size_ok = |layout: u64, shader: u64| layout == 0 || layout >= shader;
    for (group, used) in &ep.bind_groups {
        for u in used {
            let at = format!("@group({group}) @binding({})", u.binding);
            let l = groups.get(*group as usize).and_then(|g| g.iter().find(|l| l.binding == u.binding))
                .ok_or_else(|| format!("Shader binding {at} is not in the pipeline layout"))?;
            if !l.visibility.contains(ep.stage) {
                return Err(format!("Pipeline layout binding {at} is not visible to the shader stage"));
            }
            let layout_access = access.get(*group as usize).and_then(|a| a.get(&u.binding)).copied();
            let shader_access = st.access.and_then(|m| m.get(&(*group, u.binding))).copied();
            let ok = match (l.ty, u.ty) {
                (T::UniformBuffer { min_binding_size: lm, .. }, T::UniformBuffer { min_binding_size: sm, .. }) => size_ok(lm, sm),
                (T::StorageBuffer { read_only: a, min_binding_size: lm, .. }, T::StorageBuffer { read_only: b, min_binding_size: sm, .. }) => {
                    a == b && size_ok(lm, sm)
                }
                (T::Sampler { comparison: a, .. }, T::Sampler { comparison: b, .. }) => a == b,
                (T::Texture { dimension: da, sample_type: sa, multisampled: ma }, T::Texture { dimension: db, sample_type: sb, multisampled: mb }) => {
                    da == db && ma == mb && (sa == sb || float(sa) && float(sb)) && layout_access == shader_access
                }
                (T::StorageTexture { format: fa, dimension: da, read_write: ra }, T::StorageTexture { format: fb, dimension: db, read_write: rb }) => {
                    fa == fb && da == db && match (layout_access, shader_access) {
                        (Some(l), Some(s)) => l == s || l == TextureAccess::ReadWrite && s == TextureAccess::WriteOnly,
                        _ => ra || !rb,
                    }
                }
                _ => false,
            };
            if !ok {
                return Err(format!("Pipeline layout binding {at} does not match the shader's resource type"));
            }
        }
    }
    let layout_of = |(group, binding): (u32, u32)| {
        groups.get(group as usize).and_then(|g| g.iter().find(|l| l.binding == binding)).map(|l| l.ty)
    };
    for &(texture, sampler) in &ep.sampled_pairs {
        let filters = matches!(layout_of(sampler), Some(T::Sampler { comparison: false, non_filtering: false }));
        if let (true, Some(T::Texture { sample_type, .. })) = (filters, layout_of(texture)) {
            if sample_type != GpuTextureSampleType::Float {
                return Err(format!(
                    "The shader reads @group({}) @binding({}), a {sample_type:?} texture, with the filtering sampler @group({}) @binding({})",
                    texture.0, texture.1, sampler.0, sampler.1
                ));
            }
        }
    }
    Ok(())
}

/// An explicit pipeline layout's groups and their texture access.
pub(crate) fn explicit_layout_groups(state: &WebGpuHostState, pl_id: u64) -> (Vec<Vec<GpuBindGroupLayoutEntry>>, Vec<GroupAccess>) {
    state.pipeline_layouts.get(&pl_id).map(|p| (p.group_entries.clone(), p.group_access.clone())).unwrap_or_default()
}

/// A storage texture entry's format must support storage binding with its access (WebGPU
/// createBindGroupLayout): read-write access needs a read-write storage format, and `bgra8unorm`
/// (with `bgra8unorm-storage`) is write-only.
pub(crate) fn check_storage_texture_formats(entries: &[GpuBindGroupLayoutEntry], access: &GroupAccess, feat: FormatFeatures) -> Result<(), String> {
    for e in entries {
        if let GpuBindingType::StorageTexture { format, .. } = e.ty {
            let access = access.get(&e.binding).copied().unwrap_or(TextureAccess::WriteOnly);
            let ok = format_caps::storage(format, feat) && match access {
                TextureAccess::ReadWrite => format_caps::read_write_storage(format),
                TextureAccess::ReadOnly => format != GpuTextureFormat::Bgra8Unorm,
                TextureAccess::WriteOnly | TextureAccess::External => true,
            };
            if !ok {
                return Err(format!("Binding {}: format {format:?} is not a {access:?} storage texture format", e.binding));
            }
        }
    }
    Ok(())
}
