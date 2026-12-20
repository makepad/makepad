use super::*;
use crate::shader_backend::ShaderBackend::Hlsl;
use crate::shader_ir_compute::{ComputeLayout, ComputeSlotKind, ComputeTarget};
use crate::shader_ir_draw::build_hlsl_entries;
use crate::shader_output::{global_kind_of, ShaderIoKind, ShaderOutput};
use crate::shader_types::ShaderTypes;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DxbcBinding {
    /// Offset in 32-bit lanes from the start of the cbuffer.
    Constant { slot: u32, lane: u32 },
    Texture(u32),
    InstanceWords(u32),
    Raw { slot: u32, stride: u32, writable: bool },
    Structured { slot: u32, stride: u32, writable: bool },
    StorageTexture(u32),
}

/// Derivative quality requested by the shader frontend.
#[derive(Clone, Copy, Default)]
pub enum Derivatives { #[default] Default, Coarse, Fine }

#[derive(Default)]
pub struct DxbcLayout {
    pub globals: HashMap<GlobalId, DxbcBinding>,
    pub vertex_semantics: Vec<String>,
    /// Makepad draw HLSL samples implicit LOD textures at level zero.
    pub implicit_level_zero: bool,
    pub derivatives: Derivatives,
    pub group_count_lane: Option<u32>,
}

impl DxbcLayout {
    pub fn compute(layout: &ComputeLayout) -> Result<Self> {
        if layout.precise_math { return Err(DxbcError::Unsupported("precise compute")); }
        if layout.target != ComputeTarget::Hlsl { return Err(DxbcError::Unsupported("expected HLSL compute layout")); }
        let mut dx = Self { group_count_lane: layout.group_count_offset.map(|b| b / 4), ..Default::default() };
        for s in &layout.slots {
            if matches!(s.kind, ComputeSlotKind::Param { .. }) {
                dx.globals.insert(s.global, DxbcBinding::Constant { slot: 0, lane: s.offset / 4 });
            }
        }
        for b in &layout.buffers {
            dx.globals.insert(b.global, DxbcBinding::Raw { slot: b.index, stride: b.stride, writable: b.writable });
        }
        for t in &layout.textures { dx.globals.insert(t.global, DxbcBinding::Texture(t.index)); }
        for t in &layout.storage_textures { dx.globals.insert(t.global, DxbcBinding::StorageTexture(t.index)); }
        dx.implicit_level_zero = true;
        Ok(dx)
    }
}

/// Prepare linked draw entry points and the resource layout for both direct stages.
pub fn dxbc_draw_entries(output: &ShaderOutput, types: &impl ShaderTypes) -> Result<(IrModule, DxbcLayout)> {
    let mut m = output.ir.clone();
    if m.precise { return Err(DxbcError::Unsupported("precise draw")); }
    let info = build_hlsl_entries(output, &mut m, types);
    let mut layout = DxbcLayout { vertex_semantics: info.vertex_semantics, implicit_level_zero: true, ..Default::default() };
    let scope = output.io.iter().filter(|io| matches!(io.kind, ShaderIoKind::UniformBuffer))
        .filter_map(|io| io.buffer_index).max().map_or(3, |i| i + 1);
    let mut offsets = [0; 2];
    let mut textures = 0;
    for io in &output.io {
        let binding = match io.kind {
            ShaderIoKind::Texture(_) => { textures += 1; DxbcBinding::Texture(textures - 1) }
            ShaderIoKind::UniformBuffer => DxbcBinding::Constant { slot: io.buffer_index.ok_or(DxbcError::Unsupported("unassigned uniform buffer"))? as u32, lane: 0 },
            ShaderIoKind::Uniform | ShaderIoKind::ScopeUniform => {
                let k = usize::from(matches!(io.kind, ShaderIoKind::ScopeUniform));
                let ty = m.pod_ty(types, io.ty);
                let uniform = memory::uniform_layout(&m, ty)?;
                let lane = place_uniform(offsets[k], &uniform, Hlsl);
                offsets[k] = lane + uniform.size;
                DxbcBinding::Constant { slot: if k == 0 { 2 } else { scope as u32 }, lane: lane as u32 }
            }
            _ => continue,
        };
        if let Some(g) = global_kind_of(&io.kind).and_then(|kind| m.find_global(kind, io.name)) {
            layout.globals.insert(g, binding);
        }
    }
    for (i, g) in m.globals.iter().enumerate() {
        let b = match g.kind {
            IrGlobalKind::InstanceBuffer => DxbcBinding::InstanceWords(textures),
            IrGlobalKind::InstanceBase => DxbcBinding::Constant { slot: 13, lane: 0 },
            _ => continue,
        };
        layout.globals.insert(i as u32, b);
    }
    for b in &info.storage_buffers {
        layout.globals.insert(b.global, DxbcBinding::Raw { slot: b.index, stride: b.stride, writable: b.writable });
    }
    Ok((m, layout))
}

/// Emit the regular draw pipeline. The pick variant has additional HLSL-side effects.
pub fn dxbc_draw(output: &ShaderOutput, types: &impl ShaderTypes) -> Result<(Vec<u8>, Vec<u8>)> {
    let (m,layout) = dxbc_draw_entries(output,types)?;
    let vs = m.function_by_name("vertex_main").ok_or(DxbcError::Unsupported("missing vertex entry"))?;
    let ps = m.function_by_name("fragment_main").ok_or(DxbcError::Unsupported("missing pixel entry"))?;
    Ok((ir_to_dxbc(&m, vs, &layout)?, ir_to_dxbc(&m, ps, &layout)?))
}
