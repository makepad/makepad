#![forbid(unsafe_code)]

//! HAL slot tables of an emitted render program. They mirror the order in which `emit.rs`
//! numbers resources, so a pipeline's binding table and its draws bind exactly the slots the
//! emitted shader declares: Metal (and the GLSL/SPIR-V numbering the WebGL path shares) puts
//! uniform blocks and storage buffers on buffer slots from 2 in IR global order, HLSL puts
//! uniform blocks on `b` registers and storage buffers and textures on shared `t` registers.

use makepad_shader::shader_ir::{GlobalId, IrGlobalKind, IrIo, IrModule};

use crate::ShaderTargetDialect;

/// First Metal buffer slot of a program's resources (0: vertices, 1: instances).
pub const FIRST_BUFFER_SLOT: u32 = 2;

/// Where each resource global of a render program binds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderSlots {
    /// Uniform blocks in IR order with their HAL buffer slot (Metal buffer, HLSL `b` register).
    pub ubos: Vec<(GlobalId, u32)>,
    /// Storage buffers in IR order with their HAL buffer index (Metal buffer, HLSL `t` register).
    pub storage: Vec<(GlobalId, u32)>,
    /// Sampled and storage textures in IR order: the HAL binds draw texture `i` at texture index `i`.
    pub textures: Vec<GlobalId>,
    /// Samplers with their sampler slot (the HAL binds draw sampler `i` at slot `i`).
    pub samplers: Vec<(GlobalId, u32)>,
}

impl RenderSlots {
    /// The slot of uniform block `global`.
    pub fn ubo_slot(&self, global: GlobalId) -> Option<u32> {
        self.ubos.iter().find(|(g, _)| *g == global).map(|(_, s)| *s)
    }

    /// One past the highest sampler slot.
    pub fn sampler_count(&self) -> u32 {
        self.samplers.iter().map(|(_, s)| s + 1).max().unwrap_or(0)
    }
}

/// The slot table of `ir` as emitted for `target`.
pub fn render_slots(ir: &IrModule, target: ShaderTargetDialect) -> RenderSlots {
    let hlsl = target == ShaderTargetDialect::Hlsl;
    let mut out = RenderSlots::default();
    let (mut buf, mut cb, mut t) = (FIRST_BUFFER_SLOT, 0u32, 0u32);
    fn next(c: &mut u32) -> u32 {
        *c += 1;
        *c - 1
    }
    for (g, glob) in ir.globals.iter().enumerate() {
        let g = g as GlobalId;
        match glob.kind {
            IrGlobalKind::Io(IrIo::UniformBuffer) => {
                let slot = if hlsl { next(&mut cb) } else { next(&mut buf) };
                out.ubos.push((g, slot));
            }
            IrGlobalKind::Io(IrIo::Storage(_)) => {
                let index = if hlsl { next(&mut t) } else { next(&mut buf) };
                out.storage.push((g, index));
            }
            IrGlobalKind::Io(IrIo::Texture(_)) | IrGlobalKind::StorageTexture(_) => {
                if hlsl {
                    next(&mut t);
                }
                out.textures.push(g);
            }
            IrGlobalKind::Sampler(slot) => out.samplers.push((g, slot)),
            _ => {}
        }
    }
    out
}
