//! A draw dialect compiler is the host's, and what it keeps (a shader cache) outlives the program
//! whose op asked: `CompiledShader::build_dialect` runs it on the process heap. Under Relax's own
//! allocator an op of a program allocates in that program's domain heap, which goes, unmapped and
//! without drops, when the program ends. A cache entry made there faulted the next program that
//! compiled the same shader (an app closed and opened again).

use makepad_script::makepad_shader::{shader_ir::IrModule, shader_output::ShaderOutput, shader_types::ShaderTypes};
use makepad_script::shader_backend::ShaderBackend;
use makepad_script::shader_compile::{compile_shader, register_draw_dialect_slot, ShaderCompileOptions};
use makepad_script::*;
use relax_base::zone_alloc::{domain::{self, DomainHeap}, RelaxAlloc};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

#[global_allocator]
static ALLOC: RelaxAlloc = RelaxAlloc;

/// The host's memo of payloads, as the GPU dialects' shader caches keep theirs.
static CACHE: LazyLock<Mutex<HashMap<(usize, usize), Arc<[u8]>>>> = LazyLock::new(Default::default);
static COMPILES: AtomicUsize = AtomicUsize::new(0);

fn caching_compiler(output: &ShaderOutput, ir: &mut IrModule, _: &dyn ShaderTypes) -> Result<Vec<u8>, String> {
    if output.has_errors {
        return Err(output.errors.join("\n"));
    }
    let key = (ir.functions.len(), ir.types.len());
    if let Some(hit) = CACHE.lock().unwrap().get(&key).cloned() {
        return Ok(hit.to_vec());
    }
    COMPILES.fetch_add(1, Ordering::Relaxed);
    let payload = format!("payload of {} functions", key.0).into_bytes();
    CACHE.lock().unwrap().insert(key, Arc::from(payload.as_slice()));
    Ok(payload)
}

fn owns(heap: &DomainHeap, p: *const u8) -> bool {
    heap.ranges().any(|(base, len)| (p as usize).wrapping_sub(base) < len)
}

/// `f` as a program's op runs it: on a thread in `heap`'s domain, in the run phase.
fn in_domain<R>(heap: &DomainHeap, f: impl FnOnce() -> R) -> R {
    struct Leave;
    impl Drop for Leave {
        fn drop(&mut self) {
            unsafe { domain::enter(std::ptr::null()) };
        }
    }
    unsafe { domain::enter(heap) };
    let _leave = Leave;
    let _run = relax_api::run_op();
    f()
}

/// One program's life: its own VM compiles the shader and builds the dialect payload, then the
/// program ends without its drops. Returns the payload's bytes (copied on the process heap).
fn program(heap: &DomainHeap, slot: u64) -> Vec<u8> {
    let payload = in_domain(heap, || {
        let host = Box::leak(Box::new(ScriptVmHost::new(0i32, ())));
        let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
        vm.capture_errors();
        let source = "use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{
            vertex_pos: shader.vertex_position(vec4f) pixel: shader.fragment_output(0, vec4f)
            vertex: fn() { self.vertex_pos = vec4(0.0) } fragment: fn() { self.pixel = vec4(1.0, 0.5, 0.0, 1.0) }
        }";
        let shader = vm.eval(ScriptMod::new("", "", "gen://glow", 0, 0, source, &[])).as_object().expect("a shader object");
        let mut options = ShaderCompileOptions::new(ShaderBackend::Glsl, false, false, true, false);
        options.emit_source = false;
        let mut output = compile_shader(&mut vm, shader, &options);
        assert!(!output.has_errors(), "{}", output.error_report());
        output.build_dialect(&vm, slot);
        let code = output.dialect_code().unwrap_or_else(|| panic!("no payload: {}", output.dialect_error()));
        assert!(owns(heap, code.as_ptr()), "the payload is the program's, in its domain heap");
        let payload = relax_api::process_heap(|| code.to_vec());
        std::mem::forget(output);
        std::mem::forget(vm);
        payload
    });
    for entry in CACHE.lock().unwrap().values() {
        assert!(!owns(heap, entry.as_ptr()), "the host's cache keeps a block of the program's domain heap");
    }
    payload
}

#[test]
fn a_dialect_cache_outlives_the_program_that_filled_it() {
    assert!(relax_base::zone_alloc::compiler_arena_enabled(), "routing to domain heaps is on");
    domain::symbol(b"relax_alloc");
    let slot = register_draw_dialect_slot(caching_compiler);
    let first = unsafe { DomainHeap::new(None, (0, 0)) }.unwrap();
    let compiled = program(&first, slot);
    assert_eq!(COMPILES.load(Ordering::Relaxed), 1);
    // The next program's heap exists before the first one's goes, so it cannot reuse its range.
    let second = unsafe { DomainHeap::new(None, (0, 0)) }.unwrap();
    assert!(!first.ranges().any(|(base, _)| owns(&second, base as *const u8)));
    drop(first);
    // The same shader is a cache hit, read from what the first program's end left.
    assert_eq!(program(&second, slot), compiled);
    assert_eq!(COMPILES.load(Ordering::Relaxed), 1, "the second program's compile was a cache hit");
    drop(second);
}
