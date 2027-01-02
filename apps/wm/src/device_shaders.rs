//! What the active GPU changes in the desk's shaders. A GPU without backdrop blur is a small one:
//! its programs have few registers and every instruction shows in the frame time, so the window
//! shadow blurs with a cubic instead of an error function there, and the edge row of a phone
//! app is read in loops instead of all at once. A `..` leaves a key that is already there alone,
//! so a shader takes its device's before `DrawQuad`'s.

use makepad_widgets::*;

mod full {
    use makepad_widgets::*;
    script_mod! {
        use mod.prelude.widgets_internal.*

        mod.draw._WindowShadowDevice = {
            pixel: fn() { return self.exact_pixel() }
        }

        mod.draw._PhoneAppDevice = {
            // The colour of the band beside the app's edge row.
            edge_row: fn() -> vec4 {
                    // Sixteen samples across the edge row. A smooth row (a sky's
                    // gradient) is drawn as itself, stretched; a row with
                    // content in it (a list's text) as its dominant colour, so
                    // it never streaks and scrolling text barely moves it.
                    let y=self.uv_pos.y+0.5*self.uv_size.y
                    let x0=self.uv_pos.x
                    let dx=self.uv_size.x/16.0
                    let s0=self.image.sample(vec2(x0+0.5*dx,y))
                    let s1=self.image.sample(vec2(x0+1.5*dx,y))
                    let s2=self.image.sample(vec2(x0+2.5*dx,y))
                    let s3=self.image.sample(vec2(x0+3.5*dx,y))
                    let s4=self.image.sample(vec2(x0+4.5*dx,y))
                    let s5=self.image.sample(vec2(x0+5.5*dx,y))
                    let s6=self.image.sample(vec2(x0+6.5*dx,y))
                    let s7=self.image.sample(vec2(x0+7.5*dx,y))
                    let s8=self.image.sample(vec2(x0+8.5*dx,y))
                    let s9=self.image.sample(vec2(x0+9.5*dx,y))
                    let s10=self.image.sample(vec2(x0+10.5*dx,y))
                    let s11=self.image.sample(vec2(x0+11.5*dx,y))
                    let s12=self.image.sample(vec2(x0+12.5*dx,y))
                    let s13=self.image.sample(vec2(x0+13.5*dx,y))
                    let s14=self.image.sample(vec2(x0+14.5*dx,y))
                    let s15=self.image.sample(vec2(x0+15.5*dx,y))
                    // The biggest step between neighbours: a gradient moves in
                    // small steps, text in big ones.
                    let jumps=max(max(max(max(max(max(max(max(max(max(max(max(max(max(abs(s0.xyz-s1.xyz),abs(s1.xyz-s2.xyz)),abs(s2.xyz-s3.xyz)),abs(s3.xyz-s4.xyz)),abs(s4.xyz-s5.xyz)),abs(s5.xyz-s6.xyz)),abs(s6.xyz-s7.xyz)),abs(s7.xyz-s8.xyz)),abs(s8.xyz-s9.xyz)),abs(s9.xyz-s10.xyz)),abs(s10.xyz-s11.xyz)),abs(s11.xyz-s12.xyz)),abs(s12.xyz-s13.xyz)),abs(s13.xyz-s14.xyz)),abs(s14.xyz-s15.xyz))
                    // Opaque: the edge row can be partly transparent (the app's
                    // clear showing through its root's edge).
                    if max(jumps.x,max(jumps.y,jumps.z))<0.1 {
                        // A smooth row (a sky): its mean, flat. Never the row's
                        // pixels stretched down, nor its gradient across: either
                        // extruded whatever crossed the row (a cloud, an icon)
                        // into vertical streaks.
                        let own=(s0+s1+s2+s3+s4+s5+s6+s7+s8+s9+s10+s11+s12+s13+s14+s15)/16.0
                        return vec4(own.xyz/max(own.w,0.001),1.0)
                    }
                    // Content in the row: its most common colour — the sample
                    // nearest to the others (a list's ground, not the grey mean
                    // of its ground and its text).
                    let d0=length(s0.xyz-s1.xyz)+length(s0.xyz-s2.xyz)+length(s0.xyz-s3.xyz)+length(s0.xyz-s4.xyz)+length(s0.xyz-s5.xyz)+length(s0.xyz-s6.xyz)+length(s0.xyz-s7.xyz)+length(s0.xyz-s8.xyz)+length(s0.xyz-s9.xyz)+length(s0.xyz-s10.xyz)+length(s0.xyz-s11.xyz)+length(s0.xyz-s12.xyz)+length(s0.xyz-s13.xyz)+length(s0.xyz-s14.xyz)+length(s0.xyz-s15.xyz)
                    let d1=length(s1.xyz-s0.xyz)+length(s1.xyz-s2.xyz)+length(s1.xyz-s3.xyz)+length(s1.xyz-s4.xyz)+length(s1.xyz-s5.xyz)+length(s1.xyz-s6.xyz)+length(s1.xyz-s7.xyz)+length(s1.xyz-s8.xyz)+length(s1.xyz-s9.xyz)+length(s1.xyz-s10.xyz)+length(s1.xyz-s11.xyz)+length(s1.xyz-s12.xyz)+length(s1.xyz-s13.xyz)+length(s1.xyz-s14.xyz)+length(s1.xyz-s15.xyz)
                    let d2=length(s2.xyz-s0.xyz)+length(s2.xyz-s1.xyz)+length(s2.xyz-s3.xyz)+length(s2.xyz-s4.xyz)+length(s2.xyz-s5.xyz)+length(s2.xyz-s6.xyz)+length(s2.xyz-s7.xyz)+length(s2.xyz-s8.xyz)+length(s2.xyz-s9.xyz)+length(s2.xyz-s10.xyz)+length(s2.xyz-s11.xyz)+length(s2.xyz-s12.xyz)+length(s2.xyz-s13.xyz)+length(s2.xyz-s14.xyz)+length(s2.xyz-s15.xyz)
                    let d3=length(s3.xyz-s0.xyz)+length(s3.xyz-s1.xyz)+length(s3.xyz-s2.xyz)+length(s3.xyz-s4.xyz)+length(s3.xyz-s5.xyz)+length(s3.xyz-s6.xyz)+length(s3.xyz-s7.xyz)+length(s3.xyz-s8.xyz)+length(s3.xyz-s9.xyz)+length(s3.xyz-s10.xyz)+length(s3.xyz-s11.xyz)+length(s3.xyz-s12.xyz)+length(s3.xyz-s13.xyz)+length(s3.xyz-s14.xyz)+length(s3.xyz-s15.xyz)
                    let d4=length(s4.xyz-s0.xyz)+length(s4.xyz-s1.xyz)+length(s4.xyz-s2.xyz)+length(s4.xyz-s3.xyz)+length(s4.xyz-s5.xyz)+length(s4.xyz-s6.xyz)+length(s4.xyz-s7.xyz)+length(s4.xyz-s8.xyz)+length(s4.xyz-s9.xyz)+length(s4.xyz-s10.xyz)+length(s4.xyz-s11.xyz)+length(s4.xyz-s12.xyz)+length(s4.xyz-s13.xyz)+length(s4.xyz-s14.xyz)+length(s4.xyz-s15.xyz)
                    let d5=length(s5.xyz-s0.xyz)+length(s5.xyz-s1.xyz)+length(s5.xyz-s2.xyz)+length(s5.xyz-s3.xyz)+length(s5.xyz-s4.xyz)+length(s5.xyz-s6.xyz)+length(s5.xyz-s7.xyz)+length(s5.xyz-s8.xyz)+length(s5.xyz-s9.xyz)+length(s5.xyz-s10.xyz)+length(s5.xyz-s11.xyz)+length(s5.xyz-s12.xyz)+length(s5.xyz-s13.xyz)+length(s5.xyz-s14.xyz)+length(s5.xyz-s15.xyz)
                    let d6=length(s6.xyz-s0.xyz)+length(s6.xyz-s1.xyz)+length(s6.xyz-s2.xyz)+length(s6.xyz-s3.xyz)+length(s6.xyz-s4.xyz)+length(s6.xyz-s5.xyz)+length(s6.xyz-s7.xyz)+length(s6.xyz-s8.xyz)+length(s6.xyz-s9.xyz)+length(s6.xyz-s10.xyz)+length(s6.xyz-s11.xyz)+length(s6.xyz-s12.xyz)+length(s6.xyz-s13.xyz)+length(s6.xyz-s14.xyz)+length(s6.xyz-s15.xyz)
                    let d7=length(s7.xyz-s0.xyz)+length(s7.xyz-s1.xyz)+length(s7.xyz-s2.xyz)+length(s7.xyz-s3.xyz)+length(s7.xyz-s4.xyz)+length(s7.xyz-s5.xyz)+length(s7.xyz-s6.xyz)+length(s7.xyz-s8.xyz)+length(s7.xyz-s9.xyz)+length(s7.xyz-s10.xyz)+length(s7.xyz-s11.xyz)+length(s7.xyz-s12.xyz)+length(s7.xyz-s13.xyz)+length(s7.xyz-s14.xyz)+length(s7.xyz-s15.xyz)
                    let d8=length(s8.xyz-s0.xyz)+length(s8.xyz-s1.xyz)+length(s8.xyz-s2.xyz)+length(s8.xyz-s3.xyz)+length(s8.xyz-s4.xyz)+length(s8.xyz-s5.xyz)+length(s8.xyz-s6.xyz)+length(s8.xyz-s7.xyz)+length(s8.xyz-s9.xyz)+length(s8.xyz-s10.xyz)+length(s8.xyz-s11.xyz)+length(s8.xyz-s12.xyz)+length(s8.xyz-s13.xyz)+length(s8.xyz-s14.xyz)+length(s8.xyz-s15.xyz)
                    let d9=length(s9.xyz-s0.xyz)+length(s9.xyz-s1.xyz)+length(s9.xyz-s2.xyz)+length(s9.xyz-s3.xyz)+length(s9.xyz-s4.xyz)+length(s9.xyz-s5.xyz)+length(s9.xyz-s6.xyz)+length(s9.xyz-s7.xyz)+length(s9.xyz-s8.xyz)+length(s9.xyz-s10.xyz)+length(s9.xyz-s11.xyz)+length(s9.xyz-s12.xyz)+length(s9.xyz-s13.xyz)+length(s9.xyz-s14.xyz)+length(s9.xyz-s15.xyz)
                    let d10=length(s10.xyz-s0.xyz)+length(s10.xyz-s1.xyz)+length(s10.xyz-s2.xyz)+length(s10.xyz-s3.xyz)+length(s10.xyz-s4.xyz)+length(s10.xyz-s5.xyz)+length(s10.xyz-s6.xyz)+length(s10.xyz-s7.xyz)+length(s10.xyz-s8.xyz)+length(s10.xyz-s9.xyz)+length(s10.xyz-s11.xyz)+length(s10.xyz-s12.xyz)+length(s10.xyz-s13.xyz)+length(s10.xyz-s14.xyz)+length(s10.xyz-s15.xyz)
                    let d11=length(s11.xyz-s0.xyz)+length(s11.xyz-s1.xyz)+length(s11.xyz-s2.xyz)+length(s11.xyz-s3.xyz)+length(s11.xyz-s4.xyz)+length(s11.xyz-s5.xyz)+length(s11.xyz-s6.xyz)+length(s11.xyz-s7.xyz)+length(s11.xyz-s8.xyz)+length(s11.xyz-s9.xyz)+length(s11.xyz-s10.xyz)+length(s11.xyz-s12.xyz)+length(s11.xyz-s13.xyz)+length(s11.xyz-s14.xyz)+length(s11.xyz-s15.xyz)
                    let d12=length(s12.xyz-s0.xyz)+length(s12.xyz-s1.xyz)+length(s12.xyz-s2.xyz)+length(s12.xyz-s3.xyz)+length(s12.xyz-s4.xyz)+length(s12.xyz-s5.xyz)+length(s12.xyz-s6.xyz)+length(s12.xyz-s7.xyz)+length(s12.xyz-s8.xyz)+length(s12.xyz-s9.xyz)+length(s12.xyz-s10.xyz)+length(s12.xyz-s11.xyz)+length(s12.xyz-s13.xyz)+length(s12.xyz-s14.xyz)+length(s12.xyz-s15.xyz)
                    let d13=length(s13.xyz-s0.xyz)+length(s13.xyz-s1.xyz)+length(s13.xyz-s2.xyz)+length(s13.xyz-s3.xyz)+length(s13.xyz-s4.xyz)+length(s13.xyz-s5.xyz)+length(s13.xyz-s6.xyz)+length(s13.xyz-s7.xyz)+length(s13.xyz-s8.xyz)+length(s13.xyz-s9.xyz)+length(s13.xyz-s10.xyz)+length(s13.xyz-s11.xyz)+length(s13.xyz-s12.xyz)+length(s13.xyz-s14.xyz)+length(s13.xyz-s15.xyz)
                    let d14=length(s14.xyz-s0.xyz)+length(s14.xyz-s1.xyz)+length(s14.xyz-s2.xyz)+length(s14.xyz-s3.xyz)+length(s14.xyz-s4.xyz)+length(s14.xyz-s5.xyz)+length(s14.xyz-s6.xyz)+length(s14.xyz-s7.xyz)+length(s14.xyz-s8.xyz)+length(s14.xyz-s9.xyz)+length(s14.xyz-s10.xyz)+length(s14.xyz-s11.xyz)+length(s14.xyz-s12.xyz)+length(s14.xyz-s13.xyz)+length(s14.xyz-s15.xyz)
                    let d15=length(s15.xyz-s0.xyz)+length(s15.xyz-s1.xyz)+length(s15.xyz-s2.xyz)+length(s15.xyz-s3.xyz)+length(s15.xyz-s4.xyz)+length(s15.xyz-s5.xyz)+length(s15.xyz-s6.xyz)+length(s15.xyz-s7.xyz)+length(s15.xyz-s8.xyz)+length(s15.xyz-s9.xyz)+length(s15.xyz-s10.xyz)+length(s15.xyz-s11.xyz)+length(s15.xyz-s12.xyz)+length(s15.xyz-s13.xyz)+length(s15.xyz-s14.xyz)
                    let mut best=s0
                    let mut bd=d0
                    if d1<bd {best=s1 bd=d1}
                    if d2<bd {best=s2 bd=d2}
                    if d3<bd {best=s3 bd=d3}
                    if d4<bd {best=s4 bd=d4}
                    if d5<bd {best=s5 bd=d5}
                    if d6<bd {best=s6 bd=d6}
                    if d7<bd {best=s7 bd=d7}
                    if d8<bd {best=s8 bd=d8}
                    if d9<bd {best=s9 bd=d9}
                    if d10<bd {best=s10 bd=d10}
                    if d11<bd {best=s11 bd=d11}
                    if d12<bd {best=s12 bd=d12}
                    if d13<bd {best=s13 bd=d13}
                    if d14<bd {best=s14 bd=d14}
                    if d15<bd {best=s15 bd=d15}
                    return vec4(best.xyz/max(best.w,0.001),1.0)
            }
        }
    }
}

mod lean {
    use makepad_widgets::*;
    script_mod! {
        use mod.prelude.widgets_internal.*

        mod.draw._WindowShadowDevice = {
            // Both layers fall off as a smoothstep 3.76 sigma wide (`shadow_reach`), which has
            // a blurred edge's slope at the edge and stays within 0.02 of it. One distance to
            // the window serves its cut-out, its outline and, shifted, the ambient layer. What is
            // linear across a strip, or the same all over it, comes from the vertices.
            // The pixel from the window's centre, and from its shifted key light in key widths.
            from: varying(vec4(0.0))
            // Half the window's size within its corners, and half of it in key widths.
            half: varying(vec4(0.0))
            // The ambient light's scale, one over half the window's height, the pixels a point has,
            // the corner.
            scale: varying(vec4(0.0))
            // The ambient light's shift in its widths.
            shift: varying(0.0)
            // How strong the two lights, the outline and the whole shadow are.
            light: varying(vec4(0.0))
            vertex: fn() {
                let at = self.clip_and_transform_vertex(self.rect_pos, self.rect_size)
                let half = self.window_box.zw * 0.5
                let c = self.pos * self.rect_size - self.window_box.xy - half
                let corner = min(self.shape.x, min(half.x, half.y))
                let k = 0.266 / max(self.key.x, 0.001)
                self.from = vec4(c.x, c.y, c.x * k, (c.y - self.key.y) * k)
                self.half = vec4(half.x - corner, half.y - corner, 0.5 + half.x * k, 0.5 + half.y * k)
                let a = 0.266 / max(self.ambient.x, 0.001)
                self.scale = vec4(a, 1.0 / half.y, self.draw_pass.dpi_factor, corner)
                self.shift = self.ambient.y * a
                self.light = vec4(self.key.z, self.ambient.z, self.shape.y, self.shape.z)
                return at
            }
            pixel: fn() {
                let q = abs(self.from.xy) - self.half.xy
                let d = min(max(q.x, q.y), 0.0) + length(max(q, vec2(0.0, 0.0))) - self.scale.w
                let near = d * self.scale.z
                let outside = clamp(0.5 + near, 0.0, 1.0)
                let r = clamp(self.half.zw - abs(self.from.zw), vec2(0.0), vec2(1.0))
                let s = r * r * (vec2(3.0) - 2.0 * r)
                let key = self.light.x * s.x * s.y
                let shift = clamp(self.from.y * self.scale.y, -1.0, 1.0) * self.shift
                let t = clamp(0.5 - (d * self.scale.x - shift), 0.0, 1.0)
                let shadow = key + (1.0 - key) * self.light.y * t * t * (3.0 - 2.0 * t)
                let edge = clamp(1.5 - near, 0.0, 1.0) * self.light.z
                return vec4(0.0, 0.0, 0.0, mix(shadow, 1.0, edge) * outside * self.light.w)
            }
        }

        mod.draw._PhoneAppDevice = {
            // The most common colour of eight samples: the one nearest to the others.
            edge_row: fn() -> vec4 {
                let y = self.uv_pos.y + 0.5 * self.uv_size.y
                let dx = self.uv_size.x / 8.0
                var best = vec4(0.0)
                var least = 1e10
                for i in 0..8 {
                    let one = self.image.sample_lod(vec2(self.uv_pos.x + (float(i) + 0.5) * dx, y), 0.0)
                    var away = 0.0
                    for j in 0..8 {
                        let other = self.image.sample_lod(vec2(self.uv_pos.x + (float(j) + 0.5) * dx, y), 0.0)
                        away += length(one.xyz - other.xyz)
                    }
                    if away < least {
                        least = away
                        best = one
                    }
                }
                return vec4(best.xyz / max(best.w, 0.001), 1.0)
            }
        }
    }
}

/// How far a window's shadow reaches past the window, in sigmas of its key light.
pub const SHADOW_REACH: f64 = 4.0;

/// `SHADOW_REACH`, or less on a GPU whose falloff ends sooner: the shadow's strips are most of
/// what a moving window adds to a frame.
pub fn shadow_reach(cx: &Cx) -> f64 {
    if cx.supports_backdrop_blur() { SHADOW_REACH } else { 1.88 }
}

pub fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
    if vm.cx().supports_backdrop_blur() {
        full::script_mod(vm)
    } else {
        lean::script_mod(vm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{desk::phone::DrawPhoneApp, window_frame::DrawWindowShadow};

    /// The desk's shaders compile for every kind of GPU, each with its own shadow and edge row.
    #[test]
    fn the_desks_shaders_compile_for_each_device() {
        use makepad_widgets::makepad_platform::makepad_hal::{backend_id, HalInfo};
        for (backend, exact) in [(backend_id::METAL, true), (backend_id::MALI, false)] {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            cx.hal_attach_session(HalInfo { backend, ..Default::default() });
            assert_eq!(cx.supports_backdrop_blur(), exact);
            assert_eq!(shadow_reach(&cx) == SHADOW_REACH, exact);
            let (mut shadow, mut phone) = cx.with_vm(|vm| {
                makepad_widgets::script_mod(vm);
                script_mod(vm);
                crate::window_frame::script_mod(vm);
                crate::desk::phone::script_mod(vm);
                (DrawWindowShadow::script_new_with_default(vm), DrawPhoneApp::script_new_with_default(vm))
            });
            for (name, vars, only_exact) in [("shadow", &mut shadow.draw_vars, "exact_pixel"), ("phone", &mut phone.draw_vars, "s15")] {
                vars.ensure_compiled(&mut cx);
                let id = vars.draw_shader_id.expect(name);
                cx.with_vm(|vm| {
                    let program = vm.cx().draw_shaders[id.index].mapping.source.as_object();
                    let source = script_eval!(vm, {mod.shader.test_compile_draw_source(#(program), "metal", false)});
                    let source = vm.heap().string_with(source, |_, s| s.to_string()).expect("shader source");
                    assert!(!source.starts_with("ERRORS"), "{name}: {source}");
                    assert_eq!(source.contains(only_exact), exact, "{name} on backend {backend}");
                });
            }
        }
    }
}
