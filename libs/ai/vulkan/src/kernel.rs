//! Kernels: Splash compute functions compiled to SPIR-V by our shader
//! compiler (`makepad_script::shader_ir_compute`), each a compute pipeline
//! bound through its push constants.

use crate::device::{vk_err, Device, Result, PUSH_CONSTANT_BYTES};
use makepad_script::makepad_shader::spirv;
use std::collections::HashMap;
use makepad_script::makepad_live_id::LiveId;
use makepad_script::shader_ir::IrScalar;
use makepad_script::shader_ir_compute::{CompiledKernel, ComputeLayout, ComputeSlotKind};
use makepad_vulkan::vk;

pub struct Kernel {
    pub name: String,
    pub(crate) pipeline: vk::Pipeline,
    pub layout: ComputeLayout,
    device: makepad_vulkan::Device,
}

impl Drop for Kernel {
    fn drop(&mut self) {
        unsafe { self.device.destroy_pipeline(self.pipeline, None) };
    }
}

impl Kernel {
    pub fn workgroup(&self) -> [u32; 3] {
        self.layout.workgroup
    }

    /// The push-constant block for one dispatch, filled by name.
    pub fn args(&self) -> Args<'_> {
        Args { kernel: self, bytes: [0; PUSH_CONSTANT_BYTES as usize] }
    }
}

/// Check the actual pointer storage class when a device implements only one
/// half of VK_EXT_shader_atomic_float. Such devices can still run kernels
/// using the supported half. Most modules leave at the end of OpCapability.
fn check_float_atomics(code: &[u32], buffer_add: bool, shared_add: bool) -> Result<()> {
    if buffer_add && shared_add { return Ok(()) }
    let mut body = code.get(5..).ok_or("truncated SPIR-V header")?;
    let mut has_atomic_add = false;
    let mut pointer_types = HashMap::new();
    let mut pointers = HashMap::new();
    let mut in_function = false;
    while let Some(&first) = body.first() {
        let count = (first >> 16) as usize;
        if count == 0 || count > body.len() { return Err("invalid SPIR-V instruction length".into()) }
        let (inst, rest) = body.split_at(count);
        body = rest;
        let op = first & 0xffff;
        if op == spirv::OP_CAPABILITY {
            has_atomic_add |= inst.get(1) == Some(&spirv::CAP_ATOMIC_FLOAT32_ADD_EXT);
            continue;
        }
        if !has_atomic_add { return Ok(()) }
        match (op, &inst[1..]) {
            (spirv::OP_TYPE_POINTER, [id, class, _]) => { pointer_types.insert(*id, *class); }
            (spirv::OP_FUNCTION, _) => in_function = true,
            (spirv::OP_FUNCTION_END, _) => in_function = false,
            (spirv::OP_ATOMIC_F_ADD_EXT, [_, _, ptr, ..]) => match pointers.get(ptr) {
                Some(&spirv::SC_WORKGROUP) if shared_add => {}
                Some(&spirv::SC_WORKGROUP) => return Err("kernel requires shaderSharedFloat32AtomicAdd (VK_EXT_shader_atomic_float)".into()),
                Some(&spirv::SC_PHYSICAL_STORAGE_BUFFER | &spirv::SC_STORAGE_BUFFER) if buffer_add => {}
                Some(&spirv::SC_PHYSICAL_STORAGE_BUFFER | &spirv::SC_STORAGE_BUFFER) => return Err("kernel requires shaderBufferFloat32AtomicAdd (VK_EXT_shader_atomic_float)".into()),
                _ => return Err("unsupported address space for floating-point atomic add".into()),
            },
            (_, [ty, id, ..]) if in_function || op == spirv::OP_VARIABLE => {
                if let Some(&class) = pointer_types.get(ty) { pointers.insert(*id, class); }
            }
            _ => {}
        }
    }
    Ok(())
}

impl Device {
    /// A compute pipeline for `compiled`, optionally running with a
    /// required subgroup size (full subgroups).
    pub fn kernel(&self, name: &str, compiled: &CompiledKernel, subgroup_size: Option<u32>) -> Result<Kernel> {
        if compiled.layout.shared_bytes > self.features.max_shared_bytes {
            return Err(format!("kernel {name} needs {} shared bytes; the device supports {}", compiled.layout.shared_bytes, self.features.max_shared_bytes));
        }
        let code = compiled.code.as_spirv().ok_or("Vulkan requires SPIR-V kernel code")?;
        let mut instructions = code.get(5..).ok_or("truncated SPIR-V header")?;
        while let Some(&first) = instructions.first() {
            if first & 0xffff != spirv::OP_CAPABILITY { break }
            let [_, cap, tail @ ..] = instructions else { return Err("truncated OpCapability".into()) };
            if first >> 16 != 2 { return Err("invalid OpCapability length".into()) }
            match *cap {
                spirv::CAP_COOPERATIVE_MATRIX_KHR if !self.features.cooperative_matrix =>
                    return Err(format!("kernel {name} requires cooperative matrices with the Vulkan memory model")),
                spirv::CAP_BFLOAT16_COOPERATIVE_MATRIX_KHR if !self.features.shader_bfloat16_coopmat =>
                    return Err(format!("kernel {name} requires shaderBFloat16CooperativeMatrix")),
                _ => {}
            }
            instructions = tail;
        }
        check_float_atomics(code, self.features.buffer_atomic_float_add, self.features.shared_atomic_float_add)
            .map_err(|why| format!("kernel {name}: {why}"))?;
        unsafe {
            let module = self
                .device
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(code), None)
                .map_err(vk_err("vkCreateShaderModule"))?;
            let mut required = vk::PipelineShaderStageRequiredSubgroupSizeCreateInfo::default();
            let mut stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(module)
                .name(c"kernel_main");
            if let Some(size) = subgroup_size.filter(|_| self.features.subgroup_size_control) {
                required.required_subgroup_size = size;
                stage = stage
                    .flags(vk::PipelineShaderStageCreateFlags::REQUIRE_FULL_SUBGROUPS)
                    .next_pipeline_shader_stage_required_subgroup_size_create_info(&mut required);
            }
            let info = vk::ComputePipelineCreateInfo::default().stage(stage).layout(self.pipeline_layout);
            let pipelines = self.device.create_compute_pipelines(vk::PipelineCache::null(), &[info], None);
            self.device.destroy_shader_module(module, None);
            let pipeline = pipelines.map_err(|e| format!("kernel {name}: vkCreateComputePipelines: {e:?}"))?[0];
            Ok(Kernel { name: name.to_string(), pipeline, layout: compiled.layout.clone(), device: self.device.clone() })
        }
    }
}

/// One dispatch's push constants.
pub struct Args<'a> {
    kernel: &'a Kernel,
    pub(crate) bytes: [u8; PUSH_CONSTANT_BYTES as usize],
}

impl<'a> Args<'a> {
    /// The slot of `name`; None when the kernel never reads it (the
    /// compiler drops unused params, so a variant may lack one).
    fn slot(&self, name: &str) -> Option<makepad_script::shader_ir_compute::ComputeSlot> {
        self.kernel.layout.slot(LiveId::from_str(name)).cloned()
    }

    /// A buffer's device address.
    pub fn buffer(mut self, name: &str, address: u64) -> Self {
        if let Some(s) = self.slot(name) {
            assert!(matches!(s.kind, ComputeSlotKind::Buffer { .. }), "{name} is not a buffer of {}", self.kernel.name);
            let at = s.offset as usize;
            self.bytes[at..at + 8].copy_from_slice(&address.to_le_bytes());
        }
        self
    }

    pub fn u32(mut self, name: &str, v: u32) -> Self {
        if let Some(s) = self.slot(name) {
            assert!(matches!(s.kind, ComputeSlotKind::Param { scalar: IrScalar::U32 | IrScalar::I32, lanes: 1 }), "{name} of {} is not a u32", self.kernel.name);
            let at = s.offset as usize;
            self.bytes[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        self
    }

    pub fn i32(self, name: &str, v: i32) -> Self {
        self.u32(name, v as u32)
    }

    pub fn u64(mut self, name: &str, v: u64) -> Self {
        if let Some(s) = self.slot(name) {
            assert!(matches!(s.kind, ComputeSlotKind::Param { scalar: IrScalar::U64 | IrScalar::I64, lanes: 1 }), "{name} of {} is not a 64-bit integer", self.kernel.name);
            let at = s.offset as usize;
            self.bytes[at..at + 8].copy_from_slice(&v.to_le_bytes());
        }
        self
    }

    pub fn i64(self, name: &str, v: i64) -> Self {
        self.u64(name, v as u64)
    }

    pub fn f32(mut self, name: &str, v: f32) -> Self {
        if let Some(s) = self.slot(name) {
            assert!(matches!(s.kind, ComputeSlotKind::Param { scalar: IrScalar::F32, lanes: 1 }), "{name} of {} is not an f32", self.kernel.name);
            let at = s.offset as usize;
            self.bytes[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        self
    }

    pub fn kernel(&self) -> &'a Kernel {
        self.kernel
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Library;

    #[test]
    fn float_atomic_features_follow_the_address_space() {
        let sources = r#"{
            shared_add: {
                workgroup_size: 1
                data: shader.workgroup(f32, 1)
                main: fn(){ atomic_add(self.data[0], 1.0) }
            }
            buffer_add: {
                workgroup_size: 1
                data: shader.buffer_rw(f32)
                main: fn(){ atomic_add(self.data[0], 1.0) }
            }
        }"#;
        let mut library = Library::new(&[("float_atomics", sources)]).unwrap();
        for (name, buffer, feature) in [
            ("buffer_add", true, "shaderBufferFloat32AtomicAdd"),
            ("shared_add", false, "shaderSharedFloat32AtomicAdd"),
        ] {
            let kernel = library.compile(name).unwrap();
            let code = kernel.code.as_spirv().unwrap();
            check_float_atomics(code, buffer, !buffer).unwrap();
            assert!(check_float_atomics(code, !buffer, buffer).unwrap_err().contains(feature));
            assert!(check_float_atomics(code, false, false).unwrap_err().contains(feature));
        }
    }
}
