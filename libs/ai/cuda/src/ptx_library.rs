//! Compile the same Splash documents used by the Vulkan ML backend.
use crate::ptx_driver::{PtxDevice, PtxModule};
use makepad_script::shader_ir_compute::*;
use makepad_script::*;
use std::collections::HashMap;
use std::sync::Arc;

pub const KERNEL_SOURCES: &[(&str, &str)] = &[
    ("kernels/elementwise.splash", include_str!("../../vulkan/kernels/elementwise.splash")),
    ("kernels/llm.splash", include_str!("../../vulkan/kernels/llm.splash")),
    ("kernels/whisper.splash", include_str!("../../vulkan/kernels/whisper.splash")),
    ("kernels/attention_d64.splash", include_str!("../../vulkan/kernels/attention_d64.splash")),
    ("kernels/kokoro.splash", include_str!("../../vulkan/kernels/kokoro.splash")),
    ("kernels/textdet.splash", include_str!("../../vulkan/kernels/textdet.splash")),
    ("kernels/vision.splash", include_str!("../../vulkan/kernels/vision.splash")),
    ("kernels/gemm.splash", include_str!("../../vulkan/kernels/gemm.splash")),
    ("kernels/gemm_phone.splash", include_str!("../../vulkan/kernels/gemm_phone.splash")),
    ("kernels/gemm_int8.splash", include_str!("../../vulkan/kernels/gemm_int8.splash")),
    ("kernels/splash/nvfp4_mmq.splash", include_str!("../kernels/splash/nvfp4_mmq.splash")),
    ("kernels/splash/kquants.splash", include_str!("../kernels/splash/kquants.splash")),
    ("kernels/splash/q8.splash", include_str!("../kernels/splash/q8.splash")),
    ("kernels/splash/nvfp4.splash", include_str!("../kernels/splash/nvfp4.splash")),
    ("kernels/splash/affine.splash", include_str!("../kernels/splash/affine.splash")),
    ("kernels/splash/sequence_sampling.splash", include_str!("../kernels/splash/sequence_sampling.splash")),
    ("kernels/splash/roformer.splash", include_str!("../kernels/splash/roformer.splash")),
    ("kernels/splash/model_ops.splash", include_str!("../kernels/splash/model_ops.splash")),
];

pub struct Library {
    kernels: HashMap<String, ScriptObjectRef>,
    host: ScriptVmHost<i32, ()>,
    built: HashMap<(i32, String, Vec<(String, u32)>), Arc<PtxModule>>,
}

impl Library {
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
        Ok(Self { kernels, host, built: HashMap::new() })
    }

    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = self.kernels.keys().cloned().collect();
        names.sort();
        names
    }

    pub fn compile(&mut self, name: &str, arch: PtxArch) -> Result<CompiledKernel, String> {
        self.compile_constants(name, arch, &[])
    }

    pub fn compile_constants(
        &mut self,
        name: &str,
        arch: PtxArch,
        constants: &[(&str, u32)],
    ) -> Result<CompiledKernel, String> {
        let base = self.kernels.get(name).ok_or_else(|| format!("no kernel `{name}`"))?.as_object();
        let bx = self.host.script_vm.take().unwrap();
        let mut vm = ScriptVm { host: self.host.host_context(), bx };
        let obj = if constants.is_empty() {
            base
        } else {
            let obj = vm.heap_mut().new_with_proto(base.into());
            for &(field, value) in constants {
                vm.heap_mut().set_value(obj, LiveId::from_str(field).into(), (value as f64).into(), NoTrap);
            }
            obj
        };
        let opts = ComputeCompileOptions { target: ComputeTarget::Ptx, ptx_arch: arch, ..Default::default() };
        let result = compile_compute_kernel_with_result(&mut vm, obj, opts).view().to_kernel();
        let errors = vm.take_errors();
        self.host.script_vm = Some(vm.bx);
        if !errors.is_empty() {
            return Err(format!("kernel {name}: {errors:?}"));
        }
        let compiled = result.map_err(|e| format!("kernel {name}: {e}"))?;
        if let Some(dir) = std::env::var_os("MAKEPAD_DUMP_PTX") {
            use std::hash::{DefaultHasher, Hash, Hasher};
            let mut hash = DefaultHasher::new();
            constants.hash(&mut hash);
            let safe: String =
                name.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
            let path = std::path::Path::new(&dir);
            std::fs::create_dir_all(path).map_err(|e| e.to_string())?;
            std::fs::write(
                path.join(format!("{safe}-{}-{:x}.ptx", arch.target_str(), hash.finish())),
                compiled.code.as_text().unwrap(),
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(compiled)
    }

    pub fn get(&mut self, device: &PtxDevice, name: &str) -> Result<Arc<PtxModule>, String> {
        self.get_constants(device, name, &[])
    }

    pub fn get_constants(
        &mut self,
        device: &PtxDevice,
        name: &str,
        constants: &[(&str, u32)],
    ) -> Result<Arc<PtxModule>, String> {
        let key = (device.ordinal, name.into(), constants.iter().map(|&(s, v)| (s.into(), v)).collect());
        if let Some(module) = self.built.get(&key) {
            return Ok(module.clone());
        }
        let compiled = self.compile_constants(name, device.arch, constants)?;
        let module = Arc::new(device.load_ptx(name, &compiled)?);
        self.built.insert(key, module.clone());
        Ok(module)
    }
}
