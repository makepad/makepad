//! Runtime compilation and named resource binding for Splash compute on Metal.
use crate::{MetalBuffer, MetalBufferBindingRef, MetalPipeline, MetalResult, MetalRuntime, MetalSize};
use makepad_script::shader_ir::IrScalar;
use makepad_script::shader_ir_compute::*;
use makepad_script::*;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc, OnceLock,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplashOpMode {
    Auto = 0,
    Splash = 1,
    Legacy = 2,
}

static MODE_OVERRIDE: AtomicU8 = AtomicU8::new(u8::MAX);

pub fn set_splash_mode_override(mode: Option<SplashOpMode>) {
    MODE_OVERRIDE.store(mode.map_or(u8::MAX, |m| m as u8), Ordering::Release);
}

pub fn splash_mode() -> SplashOpMode {
    static ENV: OnceLock<SplashOpMode> = OnceLock::new();
    match MODE_OVERRIDE.load(Ordering::Acquire) {
        0 => SplashOpMode::Auto,
        1 => SplashOpMode::Splash,
        2 => SplashOpMode::Legacy,
        _ => *ENV.get_or_init(|| match std::env::var("MAKEPAD_SPLASH_ML_OPS").as_deref() {
            Ok("1" | "on" | "true" | "splash") => SplashOpMode::Splash,
            Ok("0" | "off" | "false" | "legacy") => SplashOpMode::Legacy,
            _ => SplashOpMode::Auto,
        }),
    }
}

pub struct SplashMetalKernel {
    pub name: Arc<str>,
    pub pipeline: MetalPipeline,
    pub layout: Arc<ComputeLayout>,
}

pub struct SplashMetalArgs<'a> {
    layout: &'a ComputeLayout,
    bytes: Vec<u8>,
}

impl<'a> SplashMetalArgs<'a> {
    pub fn new(kernel: &'a SplashMetalKernel) -> Self {
        Self { layout: &*kernel.layout, bytes: vec![0; kernel.layout.param_binding_size as usize] }
    }

    fn set(mut self, name: &str, ty: IrScalar, bytes: &[u8]) -> Self {
        let slot = self.layout.slot(LiveId::from_str(name)).expect("unknown Splash uniform");
        assert_eq!(slot.kind, ComputeSlotKind::Param { scalar: ty, lanes: 1 }, "uniform {name}");
        let at = slot.offset as usize;
        self.bytes[at..at + bytes.len()].copy_from_slice(bytes);
        self
    }

    pub fn u32(self, name: &str, v: u32) -> Self {
        self.set(name, IrScalar::U32, &v.to_le_bytes())
    }
    pub fn i32(self, name: &str, v: i32) -> Self {
        self.set(name, IrScalar::I32, &v.to_le_bytes())
    }
    pub fn u64(self, name: &str, v: u64) -> Self {
        self.set(name, IrScalar::U64, &v.to_le_bytes())
    }
    pub fn i64(self, name: &str, v: i64) -> Self {
        self.set(name, IrScalar::I64, &v.to_le_bytes())
    }
    pub fn f32(self, name: &str, v: f32) -> Self {
        self.set(name, IrScalar::F32, &v.to_le_bytes())
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Most pipeline constants one specialization sets.
pub const MAX_SPLASH_CONSTANTS: usize = 6;

/// A kernel and its pipeline constants by id: built on the stack, so a cached
/// specialization is found without allocating.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct KernelKey {
    name: LiveId,
    consts: [(LiveId, u32); MAX_SPLASH_CONSTANTS],
    len: u8,
}

impl KernelKey {
    fn new(name: &str, constants: &[(&str, u32)]) -> Result<Self, String> {
        if constants.len() > MAX_SPLASH_CONSTANTS {
            return Err(format!("kernel {name}: more than {MAX_SPLASH_CONSTANTS} pipeline constants"));
        }
        let mut consts = [(LiveId(0), 0); MAX_SPLASH_CONSTANTS];
        for (slot, &(field, value)) in consts.iter_mut().zip(constants) {
            *slot = (LiveId::from_str(field), value);
        }
        Ok(Self { name: LiveId::from_str(name), consts, len: constants.len() as u8 })
    }
}

struct CompiledEntry {
    name: Arc<str>,
    /// The runtime's pipeline cache key: the kernel name and its MSL's hash.
    cache_key: String,
    kernel: CompiledKernel,
    layout: Arc<ComputeLayout>,
}

pub struct SplashMetalLibrary {
    kernels: HashMap<String, ScriptObjectRef>,
    host: ScriptVmHost<i32, ()>,
    compiled_msl: HashMap<KernelKey, CompiledEntry>,
}

impl SplashMetalLibrary {
    pub fn new_llm() -> Result<Self, String> {
        Self::new(&[("kernels/llm.splash", include_str!("../../vulkan/kernels/llm.splash"))])
    }
    pub fn new(sources: &[(&str, &str)]) -> Result<Self, String> {
        let mut host = ScriptVmHost::new(0i32, ());
        let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
        vm.capture_errors();
        let mut kernels = HashMap::new();
        for (file, text) in sources {
            let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{text}");
            let value = vm.with_instruction_limit(50_000_000, |vm| {
                vm.eval(ScriptMod::new("", "", file, 0, 0, &code, &[]))
            });
            let errors = vm.take_errors();
            if !errors.is_empty() {
                return Err(format!("{file}: {errors:?}"));
            }
            let obj =
                value.as_object().ok_or_else(|| format!("{file} must evaluate to an object of kernels"))?;
            for entry in vm.heap().map_entries_ordered(obj) {
                if let (Some(name), Some(k)) = (entry.key.as_id(), entry.value.as_object()) {
                    kernels.insert(name.to_string(), vm.heap_mut().new_object_ref(k));
                }
            }
        }
        host.script_vm = Some(vm.bx);
        Ok(Self { kernels, host, compiled_msl: HashMap::new() })
    }

    fn compiled(&mut self, name: &str, constants: &[(&str, u32)]) -> Result<&CompiledEntry, String> {
        let key = KernelKey::new(name, constants)?;
        if let std::collections::hash_map::Entry::Vacant(slot) = self.compiled_msl.entry(key) {
            let base = self.kernels.get(name).ok_or_else(|| format!("no kernel `{name}`"))?.as_object();
            let bx = self.host.script_vm.take().unwrap();
            let mut vm = ScriptVm { host: self.host.host_context(), bx };
            let obj = if constants.is_empty() {
                base
            } else {
                let obj = vm.heap_mut().new_with_proto(base.into());
                for &(field, value) in constants {
                    vm.heap_mut().set_value(
                        obj,
                        LiveId::from_str(field).into(),
                        (value as f64).into(),
                        NoTrap,
                    );
                }
                obj
            };
            let opts = ComputeCompileOptions { target: ComputeTarget::Msl, ..Default::default() };
            let result = compile_compute_kernel_with_result(&mut vm, obj, opts).view().to_kernel();
            let errors = vm.take_errors();
            self.host.script_vm = Some(vm.bx);
            if !errors.is_empty() {
                return Err(format!("kernel {name}: {errors:?}"));
            }
            let compiled = result.map_err(|e| format!("kernel {name}: {e}"))?;
            let mut hash = DefaultHasher::new();
            compiled.code.as_text().unwrap().hash(&mut hash);
            let cache_key = format!("{name}-{:016x}", hash.finish());
            let layout = Arc::new(compiled.layout.clone());
            slot.insert(CompiledEntry { name: name.into(), cache_key, kernel: compiled, layout });
        }
        Ok(self.compiled_msl.get(&key).unwrap())
    }

    pub fn compile_msl(&mut self, name: &str, constants: &[(&str, u32)]) -> Result<CompiledKernel, String> {
        Ok(self.compiled(name, constants)?.kernel.clone())
    }

    pub fn get(&mut self, runtime: &MetalRuntime, name: &str) -> MetalResult<SplashMetalKernel> {
        self.get_constants(runtime, name, &[])
    }

    pub fn get_constants(
        &mut self,
        runtime: &MetalRuntime,
        name: &str,
        constants: &[(&str, u32)],
    ) -> MetalResult<SplashMetalKernel> {
        let entry = self.compiled(name, constants)?;
        let pipeline = runtime.compile_msl_pipeline(
            &entry.cache_key,
            entry.kernel.code.as_text().unwrap(),
            "kernel_main",
            entry.kernel.layout.shared_bytes as usize,
        )?;
        Ok(SplashMetalKernel { name: Arc::clone(&entry.name), layout: Arc::clone(&entry.layout), pipeline })
    }
}

pub fn dispatch_splash_metal(
    runtime: &MetalRuntime,
    kernel: &SplashMetalKernel,
    args: &SplashMetalArgs<'_>,
    buffers: &[(&str, &MetalBuffer, usize)],
    threadgroups: MetalSize,
    tracked: bool,
) -> MetalResult<()> {
    if !std::ptr::eq(args.layout, &*kernel.layout) {
        return Err("Metal arguments belong to another kernel".into());
    }
    let mut inputs = Vec::with_capacity(kernel.layout.buffers.len());
    let mut outputs = Vec::new();
    for b in &kernel.layout.buffers {
        let &(_, buffer, offset_bytes) = buffers
            .iter()
            .find(|(name, _, _)| LiveId::from_str(name) == b.name)
            .ok_or_else(|| format!("{} missing buffer {}", kernel.name, b.name))?;
        let binding = MetalBufferBindingRef { index: b.index as u64, buffer, offset_bytes };
        if tracked && b.writable {
            outputs.push(binding);
        } else {
            inputs.push(binding);
        }
    }
    let [x, y, z] = kernel.layout.workgroup;
    let threads = MetalSize { width: x.into(), height: y.into(), depth: z.into() };
    let param = u64::from(kernel.layout.param_binding.unwrap_or(0));
    if tracked {
        runtime.dispatch_compute_tracked_at_param_index(
            &kernel.pipeline,
            args.bytes(),
            param,
            &inputs,
            &outputs,
            &[],
            threadgroups,
            threads,
        )
    } else {
        runtime.dispatch_compute_at_param_index(
            &kernel.pipeline,
            args.bytes(),
            param,
            &inputs,
            &[],
            threadgroups,
            threads,
        )
    }
}
