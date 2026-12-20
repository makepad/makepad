//! Compute and draw resources through the real compilers: spirv-val with
//! Vulkan 1.2 rules on Linux, Metal on macOS, and D3DCompile on Windows.
//! Each platform requires its native validator; no missing tool is a pass.
use makepad_script::shader_ir_compute::*;
use makepad_script::*;

#[path = "support/compute_programs.rs"]
mod programs;
#[path = "support/native_shader.rs"]
mod native_shader;

#[test]
fn ai_kernel_corpus() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../libs/ai/vulkan/kernels");
    let mut files: Vec<_> = std::fs::read_dir(root).unwrap().map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "splash")).collect();
    files.sort();
    let host = Box::leak(Box::new(ScriptVmHost::new(0i32, ())));
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    for file in files {
        let source = std::fs::read_to_string(&file).unwrap();
        let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{source}");
        let value = vm.with_instruction_limit(50_000_000, |vm| vm.eval(ScriptMod::new("", "", "corpus", 0, 0, &code, &[])));
        assert!(vm.take_errors().is_empty(), "{}", file.display());
        for field in vm.bx.heap.map_entries_ordered(value.as_object().unwrap()) {
            let name = format!("{}-{}", file.file_stem().unwrap().to_str().unwrap(), field.key.as_id().unwrap());
            let result = compile_compute_kernel(&mut vm, field.value.as_object().unwrap(), ComputeTarget::Spirv);
            let errors = vm.take_errors();
            if name.contains("-reject_") {
                assert!(result.is_err() || !errors.is_empty(), "{name}");
                continue;
            }
            assert!(errors.is_empty(), "{name}: {errors:?}");
            let k = result.unwrap_or_else(|e| panic!("{name}: {e}"));
            let bytes: Vec<u8> = k.code.as_spirv().unwrap().iter().flat_map(|w| w.to_le_bytes()).collect();
            for (variable, compare) in [("MAKEPAD_CORPUS_DUMP", false), ("MAKEPAD_CORPUS_BASE", true)] {
                if let Ok(dir) = std::env::var(variable) {
                    let path = std::path::Path::new(&dir).join(format!("{name}.spv"));
                    if compare {
                        assert_eq!(bytes, std::fs::read(path).unwrap(), "SPIR-V changed: {name}");
                    } else {
                        std::fs::create_dir_all(dir).unwrap();
                        std::fs::write(path, &bytes).unwrap();
                    }
                }
            }
            validate(&k);
            for target in [ComputeTarget::Msl, ComputeTarget::Hlsl] {
                let text = compile_compute_kernel(&mut vm, field.value.as_object().unwrap(), target);
                assert!(vm.take_errors().is_empty(), "{name} {target:?}");
                if !k.layout.cooperative_matrices.is_empty() && target == ComputeTarget::Hlsl {
                    assert!(text.unwrap_err().contains("cooperative matrices"), "{name}");
                    continue;
                }
                if target == ComputeTarget::Msl && k.layout.cooperative_matrices.iter().any(|m| !m.scalar.is_float()) {
                    assert!(text.unwrap_err().contains("Metal simdgroup_matrix"), "{name}");
                    continue;
                }
                if let Err(e) = &text {
                    assert!(target == ComputeTarget::Hlsl && e.contains("subgroup ops need shader model 6"), "{name} {target:?}: {e}");
                    continue;
                }
                let text = text.unwrap();
                validate_text(&text, &name);
            }
            println!("validated {name}");
        }
    }
}

fn validate_text(k: &CompiledKernel, name: &str) {
    let text = k.code.as_text().unwrap();
    assert!(!text.contains("compute_kernel_builtin_unsupported"), "{name}");
    #[cfg(target_os = "macos")]
    if k.layout.target == ComputeTarget::Msl { native_shader::metal(text, k.layout.precise_math).unwrap_or_else(|e| panic!("{name}: {e}")); }
    #[cfg(target_os = "windows")]
    if k.layout.target == ComputeTarget::Hlsl { native_shader::hlsl(text, "kernel_main", "cs_5_0", k.layout.precise_math).unwrap_or_else(|e| panic!("{name}: {e}")); }
    if let Ok(dir) = std::env::var("MAKEPAD_TEXT_DUMP") {
        std::fs::create_dir_all(&dir).unwrap();
        let ext = if k.layout.target == ComputeTarget::Msl { "metal" } else { "hlsl" };
        std::fs::write(std::path::Path::new(&dir).join(format!("{name}.{ext}")), text).unwrap();
    }
}

fn kernel(body: &str) -> Result<CompiledKernel, String> {
    kernel_target(body, ComputeTarget::Spirv)
}

fn kernel_target(body: &str, target: ComputeTarget) -> Result<CompiledKernel, String> {
    let host = Box::leak(Box::new(ScriptVmHost::new(0i32, ())));
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.bx.captured_errors = Some(Vec::new());
    let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\nlet k = {{\n{body}\n}}\nk");
    let value = vm.with_instruction_limit(50_000_000, |vm| vm.eval(ScriptMod::new("", "", "x", 0, 0, &code, &[])));
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "{errors:?}");
    let obj = value.as_object().expect("kernel object");
    let r = compile_compute_kernel_result(&mut vm, obj, target).view().to_kernel();
    let errors = vm.take_errors();
    if !errors.is_empty() {
        return Err(format!("{errors:?}"));
    }
    r
}

fn validate(k: &CompiledKernel) {
    validate_spirv(k.code.as_spirv().unwrap());
}

#[test]
fn short_circuit_tail_kernel() {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let value = vm.eval(ScriptMod::new("", "", "short_circuit", 0, 0, include_str!("support/short_circuit.splash"), &[]));
    assert!(vm.take_errors().is_empty());
    for target in [ComputeTarget::Spirv, ComputeTarget::Hlsl, ComputeTarget::Msl] {
        let k = compile_compute_kernel(&mut vm, value.as_object().unwrap(), target).unwrap();
        assert!(vm.take_errors().is_empty());
        if target == ComputeTarget::Spirv { validate(&k); }
        else { validate_text(&k, "short-circuit"); }
        if target == ComputeTarget::Hlsl {
            let text = k.code.as_text().unwrap();
            assert!(text.contains("[branch] if"), "{text}");
            assert!(!text.lines().any(|line| (line.contains("||") || line.contains("&&")) && line.contains("src")), "{text}");
        }
    }
}

fn validate_spirv(words: &[u32]) {
    let mut bytes = Vec::new();
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    static SERIAL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("makepad-kernel-{}-{serial}.spv", std::process::id()));
    std::fs::write(&path, &bytes).unwrap();
    // MAKEPAD_KERNEL_DUMP=dir keeps the modules for spirv-dis.
    if let Ok(dir) = std::env::var("MAKEPAD_KERNEL_DUMP") {
        std::fs::write(std::path::Path::new(&dir).join(format!("kernel-{serial}.spv")), &bytes).unwrap();
    }
    let out = std::process::Command::new("spirv-val").arg("--target-env").arg("vulkan1.2").arg(&path).output();
    if cfg!(target_os = "linux") || out.is_ok() {
        let o = out.expect("spirv-val unavailable: required Linux validation did not run");
        assert!(o.status.success(), "spirv-val: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn text_targets_resources_params_and_precise() {
    for target in [ComputeTarget::Spirv, ComputeTarget::Msl, ComputeTarget::Hlsl] {
        for (scalar, vector) in [("f32", "f"), ("u32", "u"), ("i32", "i")] {
            for lanes in 1..=4 {
                let (ty, body) = programs::resource_params(scalar, vector, lanes);
                let k = kernel_target(&body, target).unwrap();
                assert!(k.layout.precise_math);
                assert_eq!(k.layout.buffers[0].stride, if lanes == 3 { 16 } else { lanes * 4 });
                if target == ComputeTarget::Spirv { validate(&k); } else { validate_text(&k, &format!("params-{ty}")); }
            }
        }
        let k = kernel_target(programs::ATOMIC_BARRIER, target).unwrap();
        assert_eq!(k.layout.shared_bytes, 128);
        if target == ComputeTarget::Hlsl { assert_eq!(k.layout.group_count_offset, Some(16)); }
        if target == ComputeTarget::Spirv { validate(&k); } else { validate_text(&k, "atomic-barrier"); }
        let k = kernel_target(programs::ATOMIC_MIN_MAX, target).unwrap();
        if target == ComputeTarget::Spirv { validate(&k); } else { validate_text(&k, "atomic-min-max"); }
        let k = kernel_target(programs::STORAGE_TEXTURES, target).unwrap();
        assert_eq!(k.layout.storage_textures.len(), 6);
        if target == ComputeTarget::Spirv { validate(&k); } else { validate_text(&k, "storage-textures"); }
    }
}

#[test]
fn invalid_kernel_resources_are_rejected() {
    for target in [ComputeTarget::Spirv, ComputeTarget::Msl, ComputeTarget::Hlsl] {
        for body in [
            "a: shader.texture_2d_rw(@r16f)\n main: fn() { let x = self.a.read(vec2u(0)) }",
            "a: shader.texture_2d_rw(@r16f)\n main: fn() { self.a.write(vec2u(0), vec4f(1.0)) }",
            "a: shader.buffer(u32)\n main: fn() { let x = atomic_add(self.a[0], u32(1)) }",
            "a: shader.buffer(u32)\n main: fn() { let x = atomic_min(self.a[0], u32(1)) }",
            "a: shader.buffer_rw(f32)\n main: fn() { let x = atomic_max(self.a[0], 1.0) }",
            "a: shader.buffer(vec4f)\n main: fn() { self.a[0].x = 1.0 }",
            "a: shader.buffer(vec4f)\n main: fn() { self.a[0].xy += vec2f(1.0) }",
        ] { assert!(kernel_target(body, target).is_err()); }
    }
    let mut body = String::new();
    for i in 0..8 { body.push_str(&format!("b{i}: shader.buffer_rw(u32)\n")); }
    body.push_str("tex: shader.texture_2d_rw(@r32uint)\n main: fn() {\n");
    for i in 0..8 { body.push_str(&format!("self.b{i}[0] = u32(1)\n")); }
    body.push_str("self.tex.write(vec2u(0), u32(1)) }");
    assert!(kernel_target(&body, ComputeTarget::Hlsl).unwrap_err().contains("8 compute UAVs"));
    let k = kernel_target(&body, ComputeTarget::Msl).unwrap();
    assert_eq!(k.layout.param_binding, Some(8));
    assert_eq!(k.layout.storage_textures[0].index, 0);
    validate_text(&k, "separate-metal-bindings");
}

#[test]
fn draw_storage_buffers_both_stages() {
    use makepad_script::shader_backend::ShaderBackend;
    for (backend, vulkan) in [(ShaderBackend::Metal, false), (ShaderBackend::Hlsl, false), (ShaderBackend::Glsl, true), (ShaderBackend::Glsl, false), (ShaderBackend::Wgsl, false)] {
        for count in [2, 17] {
            let host = Box::leak(Box::new(ScriptVmHost::new(0i32, ())));
            let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
            vm.capture_errors();
            let source = programs::draw_buffers(count);
            let obj = vm.eval(ScriptMod::new("", "", "draw_buffers", 0, 0, &source, &[])).as_object().unwrap();
            assert!(vm.take_errors().is_empty());
            let opts = shader_ir_draw::IrCompileOptions::new(backend, false, vulkan, false, false);
            let output = shader_ir_draw::compile_draw_shader_ir_with(&mut vm, obj, &opts);
            if !vulkan && matches!(backend, ShaderBackend::Glsl | ShaderBackend::Wgsl) {
                assert!(output.errors.iter().any(|e| e.contains("storage buffers in draw shaders need Metal, Vulkan or D3D11")));
                continue;
            }
            if vulkan && count > 16 {
                assert!(output.errors.iter().any(|e| e.contains("128 every Vulkan device has")));
                continue;
            }
            assert!(!output.has_errors, "{:?}", output.errors);
            assert!(vm.take_errors().is_empty());
            assert_eq!(output.storage_buffers.len(), count);
            assert_eq!(output.storage_buffers[0].name, makepad_live_id::id!(a));
            if vulkan {
                let compiled = makepad_shader::shader_ir_draw::draw_spirv(&output, &vm).unwrap();
                assert_eq!(output.storage_push_size, 16);
                let masks = compiled[0].info.sampler_textures();
                assert!(masks.contains(&1) && masks.iter().all(|m| *m <= 1), "the sampler that reads tex names texture 0 alone (the Vulkan backend picks a blend-free twin by it): {masks:?}");
                for compiled in compiled { validate_spirv(&compiled.vertex); validate_spirv(&compiled.fragment); }
            } else if backend == ShaderBackend::Metal {
                let (source, info) = makepad_shader::shader_ir_metal::metal_draw(&output, &vm, true);
                assert_eq!(info.storage_buffers[0].index, 4);
                assert!(source.contains("const device float4 *kernel_a [[buffer(4)]]"));
                #[cfg(target_os = "macos")]
                native_shader::metal(&source, false).unwrap();
            } else {
                let (source, info) = makepad_shader::shader_ir_hlsl::hlsl_draw(&output, &vm, true);
                assert_eq!(info.storage_buffers[0].index, 3);
                assert!(source.contains("ByteAddressBuffer kernel_a : register(t3)"));
                #[cfg(target_os = "windows")]
                for (entry, target) in [("vertex_main", "vs_5_0"), ("pixel_main", "ps_5_0")] { native_shader::hlsl(&source, entry, target, false).unwrap(); }
            }
        }
    }
}

#[test]
fn scale_kernel_compiles_and_validates() {
    let k = kernel(programs::SCALE).unwrap();
    assert_eq!(k.layout.workgroup, [64, 1, 1]);
    let names: Vec<String> = k.layout.slots.iter().map(|s| format!("{}@{}", s.name, s.offset)).collect();
    assert_eq!(names, ["dst@0", "src@8", "n@16", "scale@20"].map(String::from).to_vec(), "{:?}", k.layout);
    assert_eq!(k.layout.push_size, 24);
    validate(&k);
}

#[test]
fn row_sum_with_workgroup_memory_and_subgroups_validates() {
    let k = kernel(programs::ROW_SUM).unwrap();
    validate(&k);
}

#[test]
fn packed_words_unpack_and_dot() {
    let k = kernel(programs::PACKED).unwrap();
    validate(&k);
}

#[test]
fn writing_a_read_only_buffer_is_refused() {
    let r = kernel(
        "src: shader.buffer(f32)\n\
         main: fn() { self.src[0] = 1.0 }",
    );
    assert!(r.is_err(), "{r:?}");
}

#[test]
fn cooperative_matrices_validate_and_reject_invalid_operands() {
    let host = Box::leak(Box::new(ScriptVmHost::new(0i32, ())));
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.bx.captured_errors = Some(Vec::new());
    let source = include_str!("../../../libs/ai/vulkan/kernels/cooperative_test.splash");
    let value = vm.eval(ScriptMod::new("", "", "cooperative_test.splash", 0, 0, source, &[]));
    assert!(vm.take_errors().is_empty());
    for field in vm.bx.heap.map_entries_ordered(value.as_object().unwrap()) {
        let name = format!("{}", field.key.as_id().unwrap());
        let compiled = compile_compute_kernel(&mut vm, field.value.as_object().unwrap(), ComputeTarget::Spirv);
        let errors = vm.take_errors();
        if name.starts_with("reject_") {
            assert!(compiled.is_err() || !errors.is_empty(), "{name} compiled");
        } else {
            assert!(errors.is_empty(), "{name}: {errors:?}");
            let k = compiled.unwrap_or_else(|e| panic!("{name}: {e}"));
            validate(&k);
            assert!(!k.layout.cooperative_matrices.is_empty());
            if name == "float_matrices" {
                let mut output = shader_output::ShaderOutput::default();
                output.mode = shader::ShaderMode::Vertex;
                let obj = field.value.as_object().unwrap();
                let main = vm.bx.heap.object_method(obj, makepad_live_id::id!(main).into(), NoTrap).as_object().unwrap();
                shader_lower::IrFnCompiler::compile_shader_def(&mut vm, &mut output, NoTrap, makepad_live_id::id!(main), main, shader::ShaderType::IoSelf(obj), vec![]);
                assert!(output.has_errors && output.compiled.errors.iter().any(|e| e.contains("cooperative matrices exist only in compute kernels")));
                vm.take_errors();
            }
        }
    }
}

#[test]
fn sampled_textures_in_kernels() {
    // two textures and three samplers (clamped linear, nearest, repeating), a read-only and a
    // writable buffer and a storage image beside them, as a simulation step reads its last state
    let body = programs::SAMPLES;
    let hlsl = kernel_target(body, ComputeTarget::Hlsl).unwrap();
    // HLSL: textures in the t registers after the read-only buffer, samplers at s0..
    assert_eq!(hlsl.layout.textures.iter().map(|t| t.index).collect::<Vec<_>>(), vec![1, 2]);
    assert_eq!(hlsl.layout.samplers, vec![ComputeSampler { filter: 1, address: 1 }, ComputeSampler { filter: 0, address: 1 }, ComputeSampler { filter: 1, address: 0 }]);
    assert!(hlsl.code.as_text().unwrap().contains("Texture2D<float4> tex_state : register(t1);"));
    validate_text(&hlsl, "sampled-textures");
    let msl = kernel_target(body, ComputeTarget::Msl).unwrap();
    // Metal: textures after the storage image, samplers declared in the kernel
    assert_eq!(msl.layout.textures.iter().map(|t| t.index).collect::<Vec<_>>(), vec![1, 2]);
    let text = msl.code.as_text().unwrap();
    assert!(text.contains("constexpr sampler _s2(filter::linear, mip_filter::linear, address::repeat"), "{text}");
    assert!(text.contains("texture2d<float> tex_image [[texture(2)]]"), "{text}");
    validate_text(&msl, "sampled-textures");
    // an implicit sample has no derivatives in a kernel: it reads the top level
    let implicit = programs::IMPLICIT;
    assert!(kernel_target(implicit, ComputeTarget::Msl).unwrap().code.as_text().unwrap().contains("level(0.0)"));
    validate_text(&kernel_target(implicit, ComputeTarget::Hlsl).unwrap(), "sampled-implicit");
    validate(&kernel_target(implicit, ComputeTarget::Spirv).unwrap());
    // Vulkan: the textures bind after the storage image (0), the samplers after them (3..=5)
    let spirv = kernel_target(body, ComputeTarget::Spirv).unwrap();
    assert_eq!(spirv.layout.textures.iter().map(|t| t.index).collect::<Vec<_>>(), vec![1, 2]);
    assert_eq!((spirv.layout.samplers.len(), spirv.layout.param_binding), (3, None));
    validate(&spirv);
}

#[test]
fn params_past_the_push_constants() {
    // a buffer address and ten vec4 params (176 bytes): past the 128 bytes of Vulkan push
    // constants, every target takes them in a parameter block; past 4096 bytes none does
    use programs::params as body;
    let spirv = kernel_target(&body(10), ComputeTarget::Spirv).unwrap();
    // the block binds after the texture and its sampler
    assert_eq!((spirv.layout.push_size, spirv.layout.param_binding), (176, Some(2)));
    validate(&spirv);
    let msl = kernel_target(&body(10), ComputeTarget::Msl).unwrap();
    assert_eq!(msl.layout.param_binding, Some(1));
    validate_text(&msl, "params-block");
    let hlsl = kernel_target(&body(10), ComputeTarget::Hlsl).unwrap();
    assert_eq!((hlsl.layout.param_binding, hlsl.layout.param_binding_size), (Some(0), 176));
    validate_text(&hlsl, "params-block");
    for target in [ComputeTarget::Spirv, ComputeTarget::Msl, ComputeTarget::Hlsl] {
        assert!(kernel_target(&body(256), target).unwrap_err().contains("over the 4096"), "{target:?}");
    }
}

/// The SPIR-V module's instructions as (opcode, operands).
fn spirv_instructions(words: &[u32]) -> Vec<(u32, Vec<u32>)> {
    let mut out = Vec::new();
    let mut at = 5;
    while at < words.len() {
        let len = (words[at] >> 16) as usize;
        assert!(len > 0);
        out.push((words[at] & 0xffff, words[at + 1..at + len].to_vec()));
        at += len;
    }
    out
}

#[test]
fn workgroup_barrier_emits_shared_only_fences() {
    use programs::WORKGROUP_BARRIER as BODY;
    let k = kernel(BODY).unwrap();
    validate(&k);
    let ins = spirv_instructions(k.code.as_spirv().unwrap());
    // OpControlBarrier (224): AcquireRelease | WorkgroupMemory (0x108), never UniformMemory (0x40).
    let barriers: Vec<_> = ins.iter().filter(|(op, _)| *op == 224).collect();
    assert_eq!(barriers.len(), 1, "one OpControlBarrier");
    let sem = barriers[0].1[2];
    let value = ins.iter().find(|(op, a)| *op == 43 && a[1] == sem).map(|(_, a)| a[2]).expect("semantics constant");
    assert_eq!(value, 0x108, "workgroup_barrier semantics");
    let msl = kernel_target(BODY, ComputeTarget::Msl).unwrap();
    validate_text(&msl, "workgroup_barrier");
    let text = msl.code.as_text().unwrap();
    assert!(text.contains("threadgroup_barrier(mem_flags::mem_threadgroup)") && !text.contains("mem_device"), "{text}");
    let hlsl = kernel_target(BODY, ComputeTarget::Hlsl).unwrap();
    validate_text(&hlsl, "workgroup_barrier");
    let text = hlsl.code.as_text().unwrap();
    assert!(text.contains("GroupMemoryBarrierWithGroupSync()") && !text.contains("AllMemoryBarrierWithGroupSync"), "{text}");
    let ptx = kernel_target(BODY, ComputeTarget::Ptx).unwrap();
    assert!(ptx.code.as_text().unwrap().contains("bar.sync"), "PTX workgroup_barrier");
}

#[test]
fn const_if_pruning_eliminates_dead_branches_and_helpers() {
    let source = include_str!("../../../libs/ai/vulkan/kernels/llm.splash");
    let host = Box::leak(Box::new(ScriptVmHost::new(0i32, ())));
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{source}");
    let root = vm.with_instruction_limit(50_000_000, |vm| vm.eval(ScriptMod::new("", "", "llm", 0, 0, &code, &[])));
    assert!(vm.take_errors().is_empty());
    let root = root.as_object().unwrap();
    for (name, op) in [("glu_v4", 2u32), ("unary_v4", 10)] {
        let base = vm.bx.heap.value(root, LiveId::from_str(name).into(), NoTrap).as_object().unwrap();
        let obj = vm.bx.heap.new_with_proto(base.into());
        vm.bx.heap.set_value(obj, makepad_live_id::id!(op).into(), (op as f64).into(), NoTrap);
        let spirv = compile_compute_kernel(&mut vm, obj, ComputeTarget::Spirv).unwrap();
        assert!(vm.take_errors().is_empty(), "{name}");
        validate(&spirv);
        for target in [ComputeTarget::Msl, ComputeTarget::Hlsl] {
            let k = compile_compute_kernel(&mut vm, obj, target).unwrap_or_else(|e| panic!("{name} {target:?}: {e}"));
            assert!(vm.take_errors().is_empty(), "{name} {target:?}");
            validate_text(&k, &format!("{name}-op{op}"));
            // (HLSL's prelude defines `_mp_atanh`; the dead GeGLU arm would add a `tanh(` call.)
            let text = k.code.as_text().unwrap().replace("atanh", "");
            for dead in ["_mp_erf", "tanh", "if (false)", "if (true)"] {
                assert!(!text.contains(dead), "{name} {target:?} keeps `{dead}`:\n{text}");
            }
        }
    }
}
