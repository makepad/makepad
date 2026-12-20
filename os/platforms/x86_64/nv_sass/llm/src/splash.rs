//! Lower the selected entries of a Splash document to compute IR.
use makepad_script::shader::{ShaderMode, ShaderType};
use makepad_script::shader_ir::{FuncId, IrModule};
use makepad_script::shader_lower::IrFnCompiler;
use makepad_script::shader_output::ShaderOutput;
use makepad_script::*;

/// One kernel of a Splash document, lowered to IR (its `main`, before the entry wrapper).
#[derive(Clone)]
pub struct SplashKernel {
    pub name: String,
    pub ir: IrModule,
    pub main: FuncId,
}

/// Evaluates a Splash document (an object of kernels) and lowers the named kernels to IR.
/// `constants` override compile-time fields (`workgroup_size` ...) of every named kernel.
pub fn lower_document(file: &str, src: &str, names: &[&str], constants: &[(&str, u32)]) -> Result<Vec<SplashKernel>, String> {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{src}");
    let value = vm.with_instruction_limit(50_000_000, |vm| vm.eval(ScriptMod::new("", "", file, 0, 0, &code, &[])));
    let errors = vm.take_errors();
    if !errors.is_empty() {
        return Err(format!("{file}: {errors:?}"));
    }
    let doc = value.as_object().ok_or("the document must evaluate to an object of kernels")?;
    let mut out = Vec::new();
    for &name in names {
        let kernel = vm.bx.heap.value(doc, LiveId::from_str(name).into(), NoTrap).as_object().ok_or_else(|| format!("no kernel `{name}`"))?;
        let kernel = if constants.is_empty() { kernel } else {
            let derived = vm.heap_mut().new_with_proto(kernel.into());
            for &(field, value) in constants {
                vm.heap_mut().set_value(derived, LiveId::from_str(field).into(), f64::from(value).into(), NoTrap);
            }
            derived
        };
        out.push(lower_kernel(&mut vm, kernel, name)?);
    }
    let errors = vm.take_errors();
    if !errors.is_empty() {
        return Err(format!("{file}: {errors:?}"));
    }
    Ok(out)
}

fn size_field(vm: &ScriptVm, kernel: ScriptObject, name: LiveId) -> Result<u32, String> {
    let v = vm.bx.heap.value(kernel, name.into(), NoTrap);
    if v.is_nil() || v.is_err() {
        return Ok(1);
    }
    v.as_number().filter(|n| *n >= 1.0 && n.fract() == 0.0 && *n <= 1024.0).map(|n| n as u32).ok_or_else(|| format!("bad {name}"))
}

fn lower_kernel(vm: &mut ScriptVm, kernel: ScriptObject, name: &str) -> Result<SplashKernel, String> {
    let workgroup = [
        size_field(vm, kernel, id!(workgroup_size))?,
        size_field(vm, kernel, id!(workgroup_size_y))?,
        size_field(vm, kernel, id!(workgroup_size_z))?,
    ];
    let mut output = ShaderOutput::default();
    output.compiled.use_vulkan = true;
    output.mode = ShaderMode::Compute;
    let main = vm.bx.heap.object_method(kernel, id!(main).into(), vm.thread().trap.pass()).as_object().ok_or("a kernel needs a `main: fn() { ... }`")?;
    let (_, main) = IrFnCompiler::compile_shader_def(vm, &mut output, NoTrap, id!(main), main, ShaderType::IoSelf(kernel), vec![]);
    if output.compiled.has_errors {
        return Err(output.compiled.errors.join("\n"));
    }
    let main = main.ok_or("the kernel's main fn did not compile")?;
    output.compiled.ir.refresh_struct_names(&vm.bx.heap);
    let mut ir = output.compiled.ir;
    ir.workgroup = workgroup;
    ir.precise = vm.bx.heap.value(kernel, id!(precise_math).into(), NoTrap).as_bool().unwrap_or(false);
    Ok(SplashKernel { name: name.to_string(), ir, main })
}
