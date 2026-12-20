//! Exercise the real draw entry builder, including instance fetches and pass matrices.
use makepad_draw::*;
use makepad_draw::makepad_script::{shader_backend::ShaderBackend, shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions}};
use makepad_shader::shader_ir_dxbc::{dxbc_draw, dxbc_draw_entries, ir_to_dxbc};

#[cfg(windows)]
#[path = "support/dxbc_windows.rs"]
mod windows;

const ROUNDED: &str = "DrawQuad{
    image: texture_2d(float)
    pixel: fn() {
        let q = abs(self.pos - vec2(0.5)) - vec2(0.35)
        let sd = length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - 0.1
        let aa = max(abs(dFdx(sd)) + abs(dFdy(sd)), 0.0001)
        return self.image.sample(self.pos) * clamp(0.5 - sd / aa, 0.0, 1.0)
    }
}";

// GGX distribution, Schlick Fresnel, Smith masking and a normal map.
const MATERIAL: &str = "DrawQuad{
    albedo: texture_2d(float)
    normals: texture_2d(float)
    material: texture_2d(float)
    view_dir: uniform(vec3(0.0, 0.0, 1.0))
    light_dir: uniform(vec3(0.5, 1.0, 0.3))
    pixel: fn() {
        let uv = self.pos
        let base = self.albedo.sample(uv)
        let mr = self.material.sample(uv)
        let n = normalize(self.normals.sample(uv).xyz * 2.0 - vec3(1.0))
        let v = normalize(self.view_dir)
        let l = normalize(self.light_dir)
        let h = normalize(l + v)
        let nl = max(dot(n,l), 0.0)
        let nv = max(dot(n,v), 0.001)
        let nh = max(dot(n,h), 0.0)
        let vh = max(dot(v,h), 0.0)
        let r = max(mr.y, 0.045)
        let a2 = r*r*r*r
        let d = nh*nh*(a2 - 1.0) + 1.0
        let distribution = a2 / (3.14159265 * d*d)
        let k = (r+1.0)*(r+1.0)*0.125
        let g = nl / (nl*(1.0-k)+k) * nv / (nv*(1.0-k)+k)
        let f0 = mix(vec3(0.04), base.xyz, mr.z)
        let fresnel = f0 + (vec3(1.0)-f0)*pow(1.0-vh,5.0)
        let diffuse = (vec3(1.0)-fresnel)*(1.0-mr.z)*base.xyz/3.14159265
        let specular = fresnel*(distribution*g/max(4.0*nv*nl,0.001))
        return vec4((diffuse+specular)*nl, base.w)
    }
}";

#[test]
fn draw_library_sdf_and_pbr_material() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    #[cfg(windows)]
    let validator = windows::Validator::new();
    cx.with_vm(|vm| {
        makepad_platform::script::script_mod(vm);
        makepad_draw::script_mod(vm);
        for (name, draw) in [("Quad","DrawQuad{}"), ("Color","DrawColor{}"), ("Text","DrawText{}"), ("Rounded",ROUNDED), ("Material",MATERIAL)] {
            let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader.*\nuse mod.draw.*\n{draw}");
            vm.capture_errors();
            let value = vm.eval(ScriptMod::new("", "", name, 0, 0, &code, &[]));
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{name}: {errors:?}");
            let output = compile_draw_shader_ir_with(vm,value.as_object().unwrap(),
                &IrCompileOptions::new(ShaderBackend::Hlsl,false,false,false,false));
            assert!(!output.has_errors, "{name}: {}",output.error_report());
            let (vs, ps) = if name == "Material" {
                let (ir, layout) = dxbc_draw_entries(&output, vm).unwrap();
                let pixel = ir.function_by_name("fragment_main").unwrap();
                let start = std::time::Instant::now();
                let ps = ir_to_dxbc(&ir, pixel, &layout).unwrap();
                let elapsed = start.elapsed();
                if !cfg!(debug_assertions) {
                    println!("uncached GGX pixel stage IR -> DXBC {:.6} ms ({} bytes)", elapsed.as_secs_f64()*1000.0, ps.len());
                    #[cfg(windows)]
                    windows::cold_fxc(&output, vm, elapsed);
                }
                (ir_to_dxbc(&ir, ir.function_by_name("vertex_main").unwrap(), &layout).unwrap(), ps)
            } else {
                dxbc_draw(&output,vm).unwrap_or_else(|e| panic!("{name}: {e}"))
            };
            #[cfg(windows)]
            validator.draw(&vs,&ps);
            for shader in [&vs,&ps] { assert_eq!(&shader[..4],b"DXBC"); }
        }
    });
    #[cfg(windows)]
    validator.compute();
}
