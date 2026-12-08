//! Compile the stock Splash draw objects on the build host for comparison with the image.
use makepad_draw::makepad_platform;
use makepad_draw::makepad_script::{
    shader_backend::ShaderBackend,
    shader_compile::{compile_shader, register_draw_dialect_slot, ShaderCompileOptions},
    ScriptMod,
};
use makepad_draw::Cx;
use makepad_os_nv::gfx_bin::NvDrawBinary;
use std::path::PathBuf;

fn stock_shaders(cx: &mut Cx, sources: &[(&str, &str)], mut visit: impl FnMut(&str, &[u8]) -> Result<(), String>) -> Result<(), String> {
    let slot = register_draw_dialect_slot(NvDrawBinary::compile_dialect);
    let opts = ShaderCompileOptions::new(ShaderBackend::Metal, false, false, false, true);
    cx.with_vm(|vm| {
        makepad_platform::script::script_mod(vm);
        makepad_widgets::script_mod(vm);
        for &(name, source) in sources {
            let value = vm.eval(ScriptMod::new("", "", name, 0, 0, source, &[]));
            let object = value.as_object().ok_or_else(|| format!("{name}: expected shader object"))?;
            let mut compiled = compile_shader(vm, object, &opts);
            compiled.build_dialect(vm, slot);
            let bytes = compiled.dialect_code().ok_or_else(|| format!("{name}: {}", compiled.dialect_error()))?;
            visit(name, bytes)?;
        }
        Ok(())
    })
}

fn main() -> Result<(), String> {
    let dir = PathBuf::from(std::env::args_os().nth(1).ok_or("expected an output directory")?);
    let mut cx = Cx::new(Box::new(|_, _| {}));
    stock_shaders(&mut cx, &[
            ("DrawQuad", "mod.draw.DrawQuad{}"),
            ("DrawColor", "mod.draw.DrawColor{}"),
            ("DrawText", "mod.draw.DrawText{}"),
            ("ButtonFace", "mod.widgets.Button.draw_bg"),
            ("ButtonText", "mod.widgets.Button.draw_text"),
            ("LabelText", "mod.widgets.Label.draw_text"),
            ("DrawSvg", "mod.draw.DrawSvg{}"),
        ], |name, bytes| {
        let binary = NvDrawBinary::decode(bytes).map_err(|err| format!("{name}: {err}"))?;
        println!("{name}: {} bytes, vertex {} registers, fragment {} registers",
            bytes.len(), binary.vertex.reg_count, binary.fragment.reg_count);
        std::fs::write(dir.join(format!("{name}.gfx")), bytes).map_err(|err| err.to_string())
    })
}

#[cfg(test)]
mod pixels;
