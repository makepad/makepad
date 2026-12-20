//! Resolve ShaderOutput IO while the host's type and sampler tables are live.
use super::{compile_draw_with_format, AddressMode, ColorFormat, CompiledV3dProgram,
    SamplerState, UniformSource};
use makepad_shader::{
    makepad_live_id::LiveId,
    shader_ids::ShaderTypeId,
    shader_ir::IrModule,
    shader_ir_draw::build_sass_entries,
    shader_output::{SamplerAddress, SamplerCoord, SamplerFilter, ShaderIoKind, ShaderOutput},
    shader_schema::{ShaderTypeData, ShaderTypeKind},
    shader_types::ShaderTypes,
    uniform_packing::UniformPacking,
};

struct Types<'a>(&'a dyn ShaderTypes);

impl ShaderTypes for Types<'_> {
    fn type_data(&self, id: ShaderTypeId) -> &ShaderTypeData { self.0.type_data(id) }
}

// Packed ShaderIR words omit padding. Walk the host layout to recover offsets,
// including the fourth word after each three-row matrix column.
fn host_words(ty: &ShaderTypeKind, base: usize, out: &mut Vec<usize>) -> Result<(), String> {
    match ty {
        ShaderTypeKind::Struct { fields, .. } => {
            let mut cursor = 0usize;
            for field in fields {
                let t = &field.ty.data.ty;
                let align = t.align_of();
                if align == 0 { return Err("invalid uniform alignment".into()); }
                cursor = cursor.next_multiple_of(align);
                host_words(t, base + cursor / 4, out)?;
                cursor += t.size_of();
            }
        }
        ShaderTypeKind::FixedArray { ty, len, size_of, .. } if *len > 0 => {
            for i in 0..*len { host_words(&ty.data.ty, base + i * (size_of / len) / 4, out)?; }
        }
        ShaderTypeKind::Mat(m) => {
            let (cols, rows) = m.dims();
            let stride = m.size_of() / (4 * cols);
            for i in 0..cols {
                let at = base + stride * i;
                out.extend(at..at + rows);
            }
        }
        ShaderTypeKind::Vec(v) if v.elem_ty().size_of() == 4 => out.extend(base..base + v.dims()),
        ShaderTypeKind::F32 | ShaderTypeKind::I32 | ShaderTypeKind::U32 | ShaderTypeKind::Bool
        | ShaderTypeKind::Enum { size_of: 4, .. } => out.push(base),
        _ => return Err("expected 32-bit uniform fields".into()),
    }
    Ok(())
}

impl CompiledV3dProgram {
    /// Matches makepad_script::shader_compile::DrawDialectCompiler.
    pub fn compile_dialect(output: &ShaderOutput, ir: &mut IrModule, types: &dyn ShaderTypes)
        -> Result<Vec<u8>, String>
    {
        Self::compile_dialect_with_format(output, ir, types, ColorFormat::Rgba8)
    }

    pub fn compile_dialect_with_format(output: &ShaderOutput, ir: &mut IrModule, types: &dyn ShaderTypes,
        format: ColorFormat) -> Result<Vec<u8>, String>
    {
        let info = build_sass_entries(output, ir, &Types(types))?;
        let mut program = compile_draw_with_format(ir, &info, format)?;
        let mut uniforms = vec![None; output.io.len()];
        let (mut dynamic, mut scope, mut buffer) = (0, 0, 5u8);
        for (i, io) in output.io.iter().enumerate() {
            if !matches!(io.kind, ShaderIoKind::Uniform | ShaderIoKind::ScopeUniform | ShaderIoKind::UniformBuffer) {
                continue;
            }
            let t = types.type_data(io.ty);
            let (block, first) = match io.kind {
                ShaderIoKind::Uniform => (3, UniformPacking::Std140.place(&mut dynamic, t.ty.slots())),
                ShaderIoKind::ScopeUniform => (4, UniformPacking::Std140.place(&mut scope, t.ty.slots())),
                _ => {
                    let builtin = [("DrawPassUniforms", "draw_pass"), ("DrawCallUniforms", "draw_call"),
                        ("DrawListUniforms", "draw_list")].iter().position(|&(ty, field)|
                            t.name == Some(LiveId::from_str(ty)) || io.name == LiveId::from_str(field));
                    let index = if let Some(b) = builtin { b as u8 } else {
                        if buffer >= 9 { return Err("more than four HAL uniform buffers".into()); }
                        buffer += 1;
                        buffer - 1
                    };
                    (index, 0)
                }
            };
            let mut words = Vec::new();
            host_words(&t.ty, first, &mut words)?;
            uniforms[i] = Some((block, words));
        }
        for stage in [&mut program.cs, &mut program.vs, &mut program.fs] {
            for u in &mut stage.uniforms {
                let UniformSource::User { io, word } = *u else { continue };
                let (block, words) = uniforms[io].as_ref().ok_or("missing uniform IO")?;
                let src = *words.get(word as usize).ok_or("uniform outside host layout")?;
                *u = UniformSource::Word { block: *block, word: u32::try_from(src).map_err(|_| "uniform offset overflow")? };
            }
        }
        for texture in &mut program.textures {
            let binding = output.io[..texture.io].iter().filter(|io| matches!(io.kind, ShaderIoKind::Texture(_))).count();
            let s = match texture.sampler {
                Some(i) => *output.samplers.get(i as usize).ok_or("missing sampler")?,
                None => Default::default(),
            };
            if s.is_video || s.compare || s.coord == SamplerCoord::Pixel {
                return Err("expected a normalized 2D color sampler".into());
            }
            texture.state = Some(SamplerState {
                binding: binding as u32,
                linear: s.filter == SamplerFilter::Linear,
                anisotropy: s.anisotropy,
                address: match s.address {
                    SamplerAddress::ClampToEdge => AddressMode::ClampToEdge,
                    SamplerAddress::ClampToZero => AddressMode::ClampToZero,
                    SamplerAddress::Repeat => AddressMode::Repeat,
                    SamplerAddress::MirroredRepeat => AddressMode::MirroredRepeat,
                },
            });
        }
        program.encode()
    }
}
