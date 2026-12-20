#![forbid(unsafe_code)]

use makepad_os_v3d_isa::{
    decode, golden, golden_interpolated_triangle, golden_solid_quad, golden_textured_quad,
    isa::{Add, Dst, Instruction, Magic, Sig}, ColorFormat, CompiledV3dProgram, ShaderBuilder, UniformSource,
};

#[test]
fn smoke_programs_match_their_stage_interfaces() {
    let solid = golden_solid_quad();
    let triangle = golden_interpolated_triangle();
    let texture = golden_textured_quad();
    for p in [&solid, &triangle, &texture] {
        assert_eq!(p.cs.code, golden::CS);
        p.validate().unwrap();
        let blob = p.encode().unwrap();
        assert_eq!(&CompiledV3dProgram::decode(&blob).unwrap(), p);
    }
    assert_eq!(triangle.vs.code, golden::VS);
    assert_eq!(triangle.fs.code, golden::COLOR_FS);
    assert_eq!(texture.fs.code, golden::TEXTURE_FS);
    assert_eq!(texture.varying_count, 2);
    assert_eq!(texture.vs.vpm_output_words, 5);
    assert_eq!(texture.vs.vpm_input_words, 4);
}

#[test]
fn damaged_payloads_fail_closed() {
    let mut p = golden_textured_quad();
    let mut bytes = p.encode().unwrap();
    for cut in 0..bytes.len() {
        assert!(CompiledV3dProgram::decode(&bytes[..cut]).is_err());
    }
    bytes.push(0);
    assert!(CompiledV3dProgram::decode(&bytes).is_err());
    bytes.pop();
    bytes[30..34].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(CompiledV3dProgram::decode(&bytes).is_err());
    p.fs.uniforms.pop();
    assert!(p.encode().is_err());
    p = golden_solid_quad();
    p.vs.code[0] = 0;
    assert!(p.encode().is_err());
}

#[test]
fn draw_payload_requires_matching_streams_and_vpm_rows() {
    let mut p = golden_textured_quad();
    p.fs.uniforms[0] = UniformSource::Constant(0);
    assert!(p.validate().unwrap_err().contains("wrtmuc"));
    let mut p = golden_interpolated_triangle();
    p.cs.code[0] = golden::VS[5];
    assert!(p.validate().unwrap_err().contains("VPM inputs"));
    let mut p = golden_solid_quad();
    p.fs.uniforms[0] = UniformSource::TlbColor { target: 0, format: ColorFormat::Rgba16F };
    assert!(p.validate().is_err());
}

#[test]
fn register_pressure_and_wide_vpm_output() {
    let mut b = ShaderBuilder::default();
    let clip = [b.attribute(0), b.attribute(1), b.float(0.), b.float(1.)];
    let varyings: Vec<_> = (2..37).map(|row| b.attribute(row)).collect();
    b.vertex_outputs(false, clip, &varyings);
    let vs = b.finish().unwrap();
    assert_eq!((vs.threads, vs.vpm_input_words, vs.vpm_output_words), (2, 37, 38));
    // Indexed stores and the sequential cursor need independent setup.
    assert_eq!(vs.code.iter().filter(|&&w| matches!(decode(w),
        Ok(Instruction::Alu(a)) if a.mul.dst == Dst::Magic(Magic::Vpm))).count(), 38);
}

#[test]
fn loop_sampling_hoists_config_and_preserves_uniform_pointer() {
    let mut b = ShaderBuilder::default();
    let uv = [b.float(0.5), b.float(1.)];
    let stop = b.bits(0);
    b.start_loop();
    let rgba = b.sample(0, uv, None);
    b.repeat_while_any(stop).unwrap();
    b.color(0, ColorFormat::Rgba8, rgba);
    let fs = b.finish().unwrap();
    assert_eq!(fs.uniforms[..2], [UniformSource::Texture(0), UniformSource::Sampler(0)]);
    let ops: Vec<_> = fs.code.iter().map(|&word| decode(word).unwrap()).collect();
    let branch = ops.iter().position(|op| matches!(op, Instruction::Branch(_))).unwrap();
    let Instruction::Branch(back) = ops[branch] else { unreachable!() };
    let head = (branch as i32 + 4 + back.offset as i32 / 8) as usize;
    let mut config = 0;
    for op in &ops[head..branch] {
        let Instruction::Alu(a) = op else { panic!("unexpected nested branch") };
        assert!(!matches!(a.sig, Sig::Wrtmuc | Sig::Ldunifrf));
        config += usize::from(a.mul.dst == Dst::Magic(Magic::Tmuc));
    }
    assert_eq!(config, 2);
    assert!(matches!(ops[branch-1], Instruction::Alu(a) if a.add.op == Add::Mov));
}
