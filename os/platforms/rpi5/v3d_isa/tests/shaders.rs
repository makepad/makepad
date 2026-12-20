//! Compile Splash through the same draw IR used by Makepad's native GPU backends.
#![cfg(feature = "std")]
#![forbid(unsafe_code)]

use makepad_os_v3d_isa::{
    decode, validate, CompiledV3dProgram, UniformSource,
    isa::{Action, Add, Alu, BranchTarget, Dst, Instruction, Magic, Mul, Sig, Src},
};
use makepad_script::{
    shader_backend::ShaderBackend,
    shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions},
    ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost,
};
use makepad_shader::shader_output::ShaderIoKind;

fn alus(code: &[u64]) -> impl Iterator<Item = Alu> + '_ {
    code.iter().filter_map(|&word| match decode(word).unwrap() {
        Instruction::Alu(a) => Some(a),
        Instruction::Branch(_) => None,
    })
}

fn writes(a: &Alu, reg: Magic) -> bool {
    a.destinations().contains(&Dst::Magic(reg))
}

fn uniform_pops(a: Alu) -> usize {
    let from_signal = a.sig.ldunif() || a.sig.wrtmuc()
        || matches!(a.sig, Sig::Ldunifrf | Sig::ThrswLdunifrf | Sig::Ldtlbu);
    let from_writes = a.destinations().into_iter()
        .filter(|d| matches!(d, Dst::Magic(m) if m.consumes_uniform())).count();
    usize::from(from_signal) + from_writes
}

fn compile(source: &str) -> CompiledV3dProgram {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let source = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{source}");
    let obj = vm.eval(ScriptMod::new("", "", "draw.splash", 0, 0, &source, &[]));
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "{errors:?}");
    let opts = IrCompileOptions::new(ShaderBackend::Metal, false, false, false, false);
    let output = compile_draw_shader_ir_with(&mut vm, obj.as_object().unwrap(), &opts);
    assert!(!output.has_errors, "{}", output.errors.join("\n"));
    let p = CompiledV3dProgram::compile(&output, &mut output.ir.clone(), &vm).unwrap();
    p.validate().unwrap();
    let compiler: makepad_script::shader_compile::DrawDialectCompiler = CompiledV3dProgram::compile_dialect;
    let payload = compiler(&output, &mut output.ir.clone(), &vm).unwrap();
    let binary = CompiledV3dProgram::decode(&payload).unwrap();
    assert_eq!(binary.encode().unwrap(), payload);
    for (before, after) in [(&p.cs, &binary.cs), (&p.vs, &binary.vs), (&p.fs, &binary.fs)] {
        assert_eq!(before.code, after.code);
        for (&user, &bound) in before.uniforms.iter().zip(&after.uniforms) {
            if let UniformSource::User { io, .. } = user {
                let expected = match output.io[io].kind {
                    ShaderIoKind::Uniform => 3,
                    ShaderIoKind::UniformBuffer => {
                        let name = output.io[io].name;
                        ["draw_pass", "draw_call", "draw_list"].iter().position(|field|
                            name == makepad_shader::makepad_live_id::LiveId::from_str(field))
                            .map_or(5, |i| i as u8)
                    }
                    _ => panic!("unexpected test uniform"),
                };
                assert!(matches!(bound, UniformSource::Word { block, .. } if block == expected));
                if let UniformSource::User { word: 8, .. } = user {
                    if output.io[io].name == makepad_shader::makepad_live_id::LiveId::from_str("palette") {
                        // mat2 occupies four words before the padded mat3.
                        assert_eq!(bound, UniformSource::Word { block: 3, word: 4 + 2 * 4 + 2 });
                    }
                }
            } else {
                assert_eq!(user, bound);
            }
        }
    }
    assert!(binary.textures.iter().all(|t| t.state.is_some()));
    let half = CompiledV3dProgram::compile_dialect_with_format(&output, &mut output.ir.clone(),
        &vm, makepad_os_v3d_isa::ColorFormat::Rgba16F).unwrap();
    let half = CompiledV3dProgram::decode(&half).unwrap();
    assert_eq!(alus(&half.fs.code).filter(|a| writes(a, Magic::Tlb)).count(), 1);
    assert!(!alus(&half.fs.code).any(|a| a.mul.op == Mul::Vftounorm8));
    assert_eq!(output.instance_record(&vm).1, usize::from(p.instance_words));
    for texture in &p.textures {
        assert!(matches!(output.io[texture.io].kind, ShaderIoKind::Texture(_)));
        assert!((texture.sampler.unwrap() as usize) < output.samplers.len());
    }
    for (name, stage) in [("CS", &p.cs), ("VS", &p.vs), ("FS", &p.fs)] {
        assert!(matches!(stage.threads, 2 | 4));
        validate(&stage.code, stage.threads).unwrap_or_else(|e| panic!("{name} validation failed: {e}"));
        let pops = alus(&stage.code).map(uniform_pops).sum::<usize>();
        assert_eq!(pops, stage.uniforms.len(), "{name} uniform stream length");
        for u in &stage.uniforms {
            if let UniformSource::User { io, .. } = *u {
                assert!(matches!(output.io[io].kind, ShaderIoKind::Uniform | ShaderIoKind::UniformBuffer));
            }
        }
    }

    assert_eq!(p.cs.vpm_input_words, p.attributes.iter().map(|a| u16::from(a.cs_words)).sum::<u16>());
    assert_eq!(p.vs.vpm_input_words, p.attributes.iter().map(|a| u16::from(a.vs_words)).sum::<u16>());
    assert_eq!(p.cs.vpm_output_words, 7);
    assert_eq!(p.vs.vpm_output_words, 3 + u16::from(p.varying_count));
    for stage in [&p.cs, &p.vs] {
        let code = &stage.code;
        assert!(alus(code).any(|a| a.add.op == Add::LdvpmvIn));
        assert!(alus(code).any(|a| a.add.op == Add::Vpmwt));
        assert_eq!(alus(code).filter(|a| a.add.op == Add::Ftoin).count(), 2);
        assert!(alus(code).any(|a| a.add.op == Add::Vpack));
        let stores = alus(code).filter(|a| a.add.op == Add::Stvpmv || writes(a, Magic::Vpm));
        assert_eq!(stores.count(), usize::from(stage.vpm_output_words));
        for u in [UniformSource::ViewportScaleX, UniformSource::ViewportScaleY,
            UniformSource::ViewportScaleZ, UniformSource::ViewportOffsetZ] {
            assert!(stage.uniforms.contains(&u), "missing {u:?}");
        }
    }
    let fs = &p.fs.code;
    assert_eq!(alus(fs).filter(|a| a.sig.ldvary()).count(), usize::from(p.varying_count));
    assert_eq!(alus(fs).filter(|a| a.mul.op == Mul::Vftounorm8).count(), 2);
    assert_eq!(alus(fs).filter(|a| writes(a, Magic::Tlbu)).count(), 1);
    assert!(matches!(p.fs.uniforms.last(), Some(UniformSource::TlbColor { target: 0, .. })));
    p
}

#[test]
fn rounded_box_with_instanced_bounds_and_flat_tint() {
    let p = compile(r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        rect: shader.instance(vec4f)
        tint: shader.instance(vec4f)
        pixel_scale: shader.uniform(vec2f)
        radius: shader.uniform(f32)
        local_px: shader.varying(vec2f)
        half_size: shader.varying(vec2f)
        vertex: fn() {
            self.half_size = self.rect.zw * 0.5
            self.local_px = self.geom * self.rect.zw - self.half_size
            let px = self.rect.xy + self.geom * self.rect.zw
            self.vertex_pos = vec4f(px * self.pixel_scale - vec2f(1.0, 1.0), 0.0, 1.0)
        }
        fragment: fn() {
            let q = abs(self.local_px) - self.half_size + vec2f(self.radius, self.radius)
            let outside = length(max(q, vec2f(0.0, 0.0)))
            let dist = outside + min(max(q.x, q.y), 0.0) - self.radius
            let alpha = (1.0 - smoothstep(-0.5, 0.5, dist)) * self.tint.w
            self.fb0 = vec4f(self.tint.xyz * alpha, alpha)
        }
    }"#);
    assert_eq!((p.geometry_words, p.instance_words), (2, 8));
    let inst = p.attributes.iter().filter(|a| a.instance).map(|a| (a.offset, a.words));
    assert_eq!(inst.collect::<Vec<_>>(), [(0, 4), (4, 4)]);
    assert_eq!(p.vs.vpm_input_words, 10);
    assert_eq!(p.varying_count, 8);
    assert_eq!(p.flat_shade_mask, 0xf0);
    assert!(p.vs.uniforms.iter().any(|u| matches!(u, UniformSource::User { word: 1, .. })));
    assert!(p.fs.uniforms.iter().any(|u| matches!(u, UniformSource::User { word: 0, .. })));
    assert!(!p.uses_discard);
    assert!(p.textures.is_empty());
}

#[test]
fn glyph_atlas_sample_and_screen_derivatives() {
    let p = compile(r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        bounds: shader.instance(vec4f)
        uv_bounds: shader.instance(vec4f)
        atlas: shader.texture_2d(float)
        uv: shader.varying(vec2f)
        vertex: fn() {
            self.uv = self.uv_bounds.xy + self.geom * self.uv_bounds.zw
            self.vertex_pos = vec4f(self.bounds.xy + self.geom * self.bounds.zw, 0.0, 1.0)
        }
        fragment: fn() {
            let texel = self.atlas.sample(self.uv)
            let px = self.uv * self.atlas.size()
            let edge = max(abs(dFdx(px.x)), abs(dFdy(px.y))) * 0.125
            let coverage = smoothstep(0.5 - edge, 0.5 + edge, texel.x)
            self.fb0 = vec4f(coverage, coverage, coverage, coverage)
        }
    }"#);
    assert_eq!(p.varying_count, 2);
    assert_eq!(p.textures.len(), 1);
    let uniforms = &p.fs.uniforms;
    assert!(uniforms.windows(2).any(|w| matches!(w, [UniformSource::Texture(0), UniformSource::Sampler(0)])));
    for axis in 0..2 {
        assert!(uniforms.contains(&UniformSource::TextureSize { slot: 0, axis }));
    }
    let fs = &p.fs.code;
    assert!(alus(fs).any(|a| a.add.op == Add::Fdx));
    assert!(alus(fs).any(|a| a.add.op == Add::Fdy));
    assert_eq!(alus(fs).filter(|a| a.sig.wrtmuc()).count(), 2);
    assert_eq!(alus(fs).filter(|a| a.sig.ldtmu()).count(), 4);
    let t = alus(fs).position(|a| writes(&a, Magic::Tmut)).unwrap();
    let s = alus(fs).position(|a| writes(&a, Magic::Tmus)).unwrap();
    assert!(t < s, "write V before U triggers the sample");
}

#[test]
fn projected_mesh_with_directional_lighting() {
    let p = compile(r#"
    let MeshVertex = struct{ position: vec4f, normal: vec4f }
    let Scene = struct{ view_proj: mat4x4f, light_dir: vec4f }
    {
        geom: shader.vertex_buffer(MeshVertex, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        scene: shader.uniform_buffer(Scene)
        surface_normal: shader.varying(vec3f)
        vertex: fn() {
            self.vertex_pos = self.scene.view_proj * self.geom.position
            self.surface_normal = self.geom.normal.xyz
        }
        fragment: fn() {
            let n = normalize(self.surface_normal)
            let l = normalize(self.scene.light_dir.xyz)
            let diffuse = max(dot(n, l), 0.0)
            let lit = mix(0.15, 1.0, diffuse)
            self.fb0 = vec4f(lit, lit * 0.5, lit * 0.25, 1.0)
        }
    }"#);
    assert_eq!((p.geometry_words, p.instance_words), (8, 0));
    assert_eq!(p.varying_count, 3);
    assert_eq!(p.flat_shade_mask, 0);
    for (uniforms, range) in [(&p.cs.uniforms, 0..16), (&p.vs.uniforms, 0..16), (&p.fs.uniforms, 16..19)] {
        let mut words = uniforms.iter().filter_map(|u| match u {
            UniformSource::User { word, .. } => Some(*word),
            _ => None,
        }).collect::<Vec<_>>();
        words.sort_unstable();
        words.dedup();
        assert_eq!(words, range.collect::<Vec<_>>());
    }
    assert!(alus(&p.fs.code).any(|a| a.add.op == Add::Rsqrt));
}

#[test]
fn dynamic_loop_with_divergent_if_else_and_discard() {
    let p = compile(r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        at: shader.fragment_position()
        count: shader.uniform(u32)
        vertex: fn() {
            self.vertex_pos = vec4f(self.geom, 0.0, 1.0)
        }
        fragment: fn() {
            var alpha = 0.0
            for i in 0..self.count {
                if self.at.x + f32(i) < self.at.y {
                    alpha += 0.25
                } else {
                    alpha += 0.125
                }
            }
            if alpha < 0.5 { discard() }
            self.fb0 = vec4f(alpha, alpha, alpha, alpha)
        }
    }"#);
    assert!(p.uses_discard);
    assert_eq!(p.varying_count, 0);
    let fs = &p.fs.code;
    assert!(alus(fs).any(|a| a.add.op == Add::Fxcd));
    assert!(alus(fs).any(|a| a.add.op == Add::Fycd));
    assert!(alus(fs).any(|a| a.add.op == Add::Setmsf && a.add.a == Src::Imm(0)
        && matches!(a.cond.actions().unwrap().0, Action::If(_))));
    let (pc, offset) = fs.iter().enumerate().find_map(|(pc, &word)| match decode(word).unwrap() {
        Instruction::Branch(b) if b.bdi == BranchTarget::Rel && (b.offset as i32) < 0 => {
            Some((pc, b.offset as i32))
        }
        _ => None,
    }).expect("runtime loop needs a backward branch");
    let start = usize::try_from(pc as i64 + 4 + i64::from(offset) / 8).unwrap();
    assert!(start < pc);
    // Replaying an ordinary uniform load would walk past the stage's stream.
    assert_eq!(alus(&fs[start..pc + 4]).map(uniform_pops).sum::<usize>(), 0);
}

#[test]
fn radial_gradient_with_matrix_transforms_and_while_loop() {
    let p = compile(r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        rotation: shader.uniform(mat2x2f)
        palette: shader.uniform(mat3x3f)
        coord: shader.varying(vec2f)
        vertex: fn() {
            let xy = self.rotation * self.geom
            self.coord = xy
            self.vertex_pos = vec4f(xy, 0.0, 1.0)
        }
        falloff: fn(r: f32) -> f32 {
            return exp(-r) * inverseSqrt(1.0 + r)
        }
        fragment: fn() {
            let r = sqrt(dot(self.coord, self.coord))
            let angle = atan(self.coord.y / max(abs(self.coord.x), 0.001))
            let band = fract(log(1.0 + r) + cos(angle))
            var wave = 0.0
            var k = 1.0
            while k < 4.0 {
                wave += sin(k * angle) * exp2(-k)
                k += 1.0
            }
            let stripe = step(0.25, (r * 4.0) % 1.0)
            let bias = log2(1.0 + ceil(r) - floor(r))
            let c = self.palette * vec3f(pow(band, 2.2), stripe, bias)
            let alpha = clamp(self.falloff(r) + wave, 0.0, 1.0)
            self.fb0 = vec4f(c * alpha, alpha)
        }
    }"#);
    let fs = &p.fs.code;
    for op in [Add::Exp, Add::Log, Add::Sin, Add::Rsqrt, Add::Ffloor, Add::Fceil] {
        assert!(alus(fs).any(|a| a.add.op == op), "missing {op:?}");
    }
    assert!(p.vs.uniforms.iter().any(|u| matches!(u, UniformSource::User { word: 3, .. })));
    assert!(p.fs.uniforms.iter().any(|u| matches!(u, UniformSource::User { word: 8, .. })));
}

// Execute just the vertex operations used by this test, one group of four
// active lanes. Reads in both ALU slots precede all three writes.
fn vertex_result(stage: &makepad_os_v3d_isa::ShaderBinary, geom: [[f32; 2]; 4]) -> [[u32; 4]; 4] {
    use makepad_os_v3d_isa::isa::{small_imm, BranchCond, Cond};
    let mut rf = [[0u32; 64]; 4];
    let mut flags = [false; 4];
    let mut out = [[0; 4]; 4];
    let mut stream = stage.uniforms.iter();
    let mut pc = 0usize;
    let mut back_edges = 0;
    while pc < stage.code.len() {
        let inst = decode(stage.code[pc]).unwrap();
        let a = match inst {
            Instruction::Branch(branch) => {
                assert_eq!(branch.cond, BranchCond::Anyna);
                for i in 1..=3 {
                    assert_eq!(decode(stage.code[pc+i]).unwrap(), Instruction::Alu(Alu::default()));
                }
                pc += 4;
                if !flags.into_iter().all(|v| v) {
                    back_edges += 1;
                    assert!(back_edges <= 5, "loop failed to converge for inputs 0..=5");
                    pc = pc.checked_add_signed((branch.offset as i32 / 8) as isize).unwrap();
                }
                continue;
            }
            Instruction::Alu(a) => a,
        };
        let uniform = a.sig_dst.map(|dst| (dst, match stream.next().unwrap() {
            UniformSource::Constant(bits) => *bits,
            UniformSource::ViewportScaleX => 16f32.to_bits(),
            UniformSource::ViewportScaleY => (-16f32).to_bits(),
            UniformSource::ViewportScaleZ | UniformSource::ViewportOffsetZ => 0.5f32.to_bits(),
            other => panic!("unexpected source {other:?}"),
        }));
        for i in 0..4 {
            let [x, y, z, w] = a.sources().map(|s| match s {
                Src::None => 0,
                Src::Rf(r) => rf[i][r as usize],
                Src::Imm(n) => small_imm(n).unwrap(),
            });
            let (f, g) = (f32::from_bits(x), f32::from_bits(y));
            let add = match a.add.op {
                Add::Nop | Add::Vpmwt => 0,
                Add::Mov => x,
                Add::LdvpmvIn => geom[i][x as usize].to_bits(),
                Add::Stvpmv => { out[i][x as usize] = y; 0 }
                Add::And => x & y,
                Add::Or => x | y,
                Add::Xor => x ^ y,
                Add::Not => !x,
                Add::Add => x.wrapping_add(y),
                Add::Sub => x.wrapping_sub(y),
                Add::Asr => ((x as i32) >> (y & 31)) as u32,
                Add::Shr => x >> (y & 31),
                Add::Umax => x.max(y),
                Add::Vfla => if flags[i] { u32::MAX } else { 0 },
                Add::Vflna => if flags[i] { 0 } else { u32::MAX },
                Add::Fadd => (f + g).to_bits(),
                Add::Fsub | Add::Fcmp => (f - g).to_bits(),
                Add::Ftoin => (f.round_ties_even() as i32) as u32,
                Add::Ftouz => f as u32,
                Add::Ftoiz => (f as i32) as u32,
                Add::Itof => (x as i32 as f32).to_bits(),
                Add::Utof => (x as f32).to_bits(),
                Add::Recip => f.recip().to_bits(),
                Add::Vpack => x & 0xffff | y << 16,
                other => panic!("unexpected add {other:?}"),
            };
            let write = match a.cond {
                Cond::NONE => true,
                Cond::PUSHZ => { flags[i] = add == 0; true }
                Cond::PUSHN => { flags[i] = (add as i32) < 0; true }
                Cond::IFNA => !flags[i],
                other => panic!("unexpected condition {other:?}"),
            };
            if write {
                if let Dst::Rf(r) = a.add.dst { rf[i][r as usize] = add; }
            }
            if let Dst::Rf(r) = a.mul.dst {
                assert_eq!(a.mul.op, Mul::Fmul);
                rf[i][r as usize] = (f32::from_bits(z) * f32::from_bits(w)).to_bits();
            }
            if let Some((Dst::Rf(r), value)) = uniform { rf[i][r as usize] = value; }
        }
        pc += 1;
    }
    assert!(stream.next().is_none());
    out
}

#[test]
fn divergent_vertices_keep_their_own_loop_state() {
    let program = compile(r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        lum: shader.varying(f32)
        vertex: fn() {
            var sum = 0.0
            for i in 0..u32(self.geom.x) {
                if i == 1 { continue }
                if i == 4 { break }
                if self.geom.y < 0.0 { sum += 0.25 } else { sum += 0.5 }
            }
            self.lum = sum
            self.vertex_pos = vec4f(self.geom, 1.0, 2.0)
        }
        fragment: fn() { self.fb0 = vec4f(self.lum, self.lum, self.lum, 1.0) }
    }"#);
    let inputs = [[0., -1.], [1., 1.], [3., -1.], [5., 1.]];
    let output = vertex_result(&program.vs, inputs);
    for (i, lum) in [0f32, 0.5, 0.5, 1.5].into_iter().enumerate() {
        let [x, y] = inputs[i];
        let packed = (x * 8.) as u32 | (((-y * 8.) as i32 as u32) << 16);
        assert_eq!(output[i], [packed, 0.75f32.to_bits(), 0.5f32.to_bits(), lum.to_bits()]);
    }
}

#[test]
fn signed_integer_quotient_and_remainder() {
    let program = compile(r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        ratio: shader.varying(f32)
        vertex: fn() {
            let a = i32(self.geom.x)
            let b = i32(self.geom.y)
            self.ratio = f32(a / b) + f32(a % b) * 0.125
            self.vertex_pos = vec4f(self.geom, 0.0, 1.0)
        }
        fragment: fn() { self.fb0 = vec4f(self.ratio, 0.0, 0.0, 1.0) }
    }"#);
    let inputs = [[19., 3.], [-19., 3.], [19., -3.], [-19., -3.]];
    let output = vertex_result(&program.vs, inputs);
    for (i, [x, y]) in inputs.into_iter().enumerate() {
        let (a, b) = (x as i32, y as i32);
        assert_eq!(f32::from_bits(output[i][3]), (a / b) as f32 + (a % b) as f32 * 0.125);
    }
}

#[test]
fn clipped_quad_uses_pass_list_and_draw_call_blocks() {
    let p = compile(r#"
        use mod.shader.depth_clip
        let DrawPassUniforms = struct{ camera_projection: mat4x4f, camera_view: mat4x4f }
        let DrawListUniforms = struct{ view_transform: mat4x4f, clip: vec4f }
        let DrawCallUniforms = struct{ zbias: f32 }
        {
            geom: shader.vertex_buffer(vec2f, nil)
            vertex_pos: shader.vertex_position(vec4f)
            fb0: shader.fragment_output(0, vec4f)
            draw_pass: shader.uniform_buffer(DrawPassUniforms)
            draw_list: shader.uniform_buffer(DrawListUniforms)
            draw_call: shader.uniform_buffer(DrawCallUniforms)
            bounds: shader.instance(vec4f)
            depth_clip: shader.instance(f32)
            pos: shader.varying(vec2f)
            world: shader.varying(vec4f)
            vertex: fn() {
                let p = self.bounds.xy + self.bounds.zw * self.geom
                let clipped = clamp(p, self.draw_list.clip.xy, self.draw_list.clip.zw)
                self.pos = (clipped - self.bounds.xy) / self.bounds.zw
                self.world = self.draw_list.view_transform * vec4f(clipped, self.draw_call.zbias, 1.0)
                let eye = self.draw_pass.camera_view * self.world
                self.vertex_pos = self.draw_pass.camera_projection * eye
            }
            fragment: fn() {
                let c = vec4f(self.pos, 0.125, 1.0)
                self.fb0 = depth_clip(self.world, c, self.depth_clip)
            }
        }
    "#);
    assert_eq!(p.varying_count, 2);
    assert_eq!(p.vs.vpm_input_words, 6);
    assert_eq!(p.cs.vpm_input_words, 6);
    assert_eq!(p.flat_shade_mask, 0);
}
