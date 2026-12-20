#![forbid(unsafe_code)]

use makepad_os_agx_isa::binary::Interpolation;
use makepad_os_agx_isa::{AgxArch, AgxDrawBinary, Blend, DrawOptions, TileFormat};
use makepad_script::shader_backend::ShaderBackend;
use makepad_script::shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions};
use makepad_script::{ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost};

fn compile_splash(src: &str, blend: Option<Blend>) -> Result<AgxDrawBinary, String> {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{src}");
    let value = vm.eval(ScriptMod::new("", "", "splash_ui.splash", 0, 0, &code, &[]));
    let errors = vm.take_errors();
    if !errors.is_empty() {
        return Err(format!("splash eval errors: {errors:?}"));
    }
    let obj = value.as_object().ok_or("expected draw shader object")?;
    let output = compile_draw_shader_ir_with(
        &mut vm,
        obj,
        &IrCompileOptions::new(ShaderBackend::Metal, false, false, false, false),
    );
    if output.has_errors {
        return Err(output.errors.join("\n"));
    }
    AgxDrawBinary::compile(
        &output,
        &output.ir,
        &vm,
        DrawOptions { blend, format: TileFormat::Unorm8, arch: AgxArch::Apple9 },
    )
}

/// 1. Animated atmospheric Makepad Studio desktop backdrop with ambient aurora glows,
/// subtle precision dot grid, and spatial dither (eliminates 8-bit gradient banding).
/// Aurora lobe centers are hoisted to the vertex stage (4 evaluations instead of 2M fragments),
/// and squared distances + Interleaved Gradient Noise eliminate all fragment trig/sqrt ops.
/// Uniforms: `params = vec4f(screen_w, screen_h, time, grid_alpha)`.
pub const SPLASH_BACKDROP: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    params: shader.uniform(vec4f)
    uv: shader.varying(vec2f)
    lobe1: shader.varying(vec2f)
    lobe2: shader.varying(vec2f)
    lobe3: shader.varying(vec2f)
    vertex: fn() {
        let t = self.params.z
        self.uv = self.geom
        self.lobe1 = vec2f(0.24 + sin(t * 0.37) * 0.08, 0.26 + cos(t * 0.29) * 0.06)
        self.lobe2 = vec2f(0.76 + cos(t * 0.31) * 0.08, 0.72 + sin(t * 0.23) * 0.07)
        self.lobe3 = vec2f(0.52 + sin(t * 0.19) * 0.12, 0.48 + cos(t * 0.27) * 0.09)
        self.vertex_pos = vec4f(self.geom.x * 2.0 - 1.0, 1.0 - self.geom.y * 2.0, 0.0, 1.0)
    }
    fragment: fn() {
        let p = self.uv
        // Deep midnight Makepad studio vertical gradient
        let base_top = vec3f(0.043, 0.055, 0.094)
        let base_mid = vec3f(0.055, 0.078, 0.137)
        let base_bot = vec3f(0.031, 0.041, 0.072)
        var col = mix(base_top, base_mid, smoothstep(0.0, 0.55, p.y))
        col = mix(col, base_bot, smoothstep(0.45, 1.0, p.y))
        // Animated radial aurora lobes (electric cyan + studio violet, zero fragment trig/sqrt)
        let v1 = (p - self.lobe1) * vec2f(1.5, 1.0)
        col = col + vec3f(0.045, 0.165, 0.280) * exp(-dot(v1, v1) * 4.2)
        let v2 = (p - self.lobe2) * vec2f(1.4, 1.0)
        col = col + vec3f(0.160, 0.065, 0.245) * exp(-dot(v2, v2) * 3.8)
        let v3 = (p - self.lobe3) * vec2f(1.6, 1.0)
        col = col + vec3f(0.025, 0.095, 0.145) * exp(-dot(v3, v3) * 6.5)
        // Subtle 32px precision studio alignment dots (squared distance, zero sqrt)
        let px = p * self.params.xy
        let cell = fract(px * 0.03125) - vec2f(0.5, 0.5)
        let dot_m = 1.0 - smoothstep(0.0016, 0.0056, dot(cell, cell))
        col = col + vec3f(0.16, 0.24, 0.38) * (dot_m * self.params.w)
        // Interleaved Gradient Noise 1/255 spatial dither (zero sin)
        let dith = fract(52.9829189 * fract(dot(px, vec2f(0.06711056, 0.00583715)))) - 0.5
        col = clamp(col + vec3f(dith * 0.0045), vec3f(0.0), vec3f(1.0))
        self.fb0 = vec4f(col, 1.0)
    }
}"#;

/// 2. Makepad `RoundedShadowView` / `ElevatedView` card, window, dock, and glass panel shader.
/// Per-instance: `rect_pos(2), rect_size(2), color_top(4), color_bot(4), border_top(4), border_bot(4), style(4)`
/// where `style = (corner_radius_px, border_width_px, shadow_pad_px, shadow_alpha)`.
/// Uniform: `screen_size: vec2f`.
pub const SPLASH_CARD: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    rect_pos: shader.instance(vec2f)
    rect_size: shader.instance(vec2f)
    color_top: shader.instance(vec4f)
    color_bot: shader.instance(vec4f)
    border_top: shader.instance(vec4f)
    border_bot: shader.instance(vec4f)
    style: shader.instance(vec4f)
    screen_size: shader.uniform(vec2f)
    pos: shader.varying(vec2f)
    vertex: fn() {
        self.pos = self.geom
        let px = self.rect_pos + self.geom * self.rect_size
        let ndc = px / self.screen_size * 2.0 - vec2f(1.0, 1.0)
        self.vertex_pos = vec4f(ndc.x, -ndc.y, 0.0, 1.0)
    }
    fragment: fn() {
        let sz = self.rect_size
        let p = self.pos * sz
        let pad = self.style.z
        let r = self.style.x
        let bw = self.style.y
        let inner = max(sz - vec2f(pad * 2.0), vec2f(2.0))
        let half = inner * 0.5 - vec2f(r)
        let q = abs(p - sz * 0.5) - half
        let d = length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - r
        // Smooth 1px anti-aliased card fill
        let fill_cov = clamp(0.5 - d, 0.0, 1.0)
        // Only evaluate drop-shadow SDF + exp() on outer shadow halo pixels (skips ~92% of card interior!)
        var out_a = 0.0
        if d > -1.0 {
            let sp = p - vec2f(sz.x * 0.5, sz.y * 0.5 + pad * 0.25)
            let sq = abs(sp) - half
            let sd = length(max(sq, vec2f(0.0))) + min(max(sq.x, sq.y), 0.0) - r
            let sh_a = exp(-max(sd, 0.0) * (2.6 / max(pad, 1.0))) * self.style.w * clamp(1.0 - smoothstep(-2.0, 0.0, -sd), 0.0, 1.0)
            out_a = sh_a * (1.0 - fill_cov)
        }
        let ty = clamp((p.y - pad) / inner.y, 0.0, 1.0)
        let fill = mix(self.color_top, self.color_bot, ty)
        let fa = fill.w * fill_cov
        // Top-to-bottom specular bevel border along inner perimeter
        let b_cov = clamp(1.0 - abs(d + bw * 0.5) / max(bw * 0.5, 0.55), 0.0, 1.0) * fill_cov * step(0.05, bw)
        let bcol = mix(self.border_top, self.border_bot, ty)
        let ba = bcol.w * b_cov
        // Premultiplied source-over composition: shadow -> fill -> bevel border
        var out_rgb = vec3f(0.0)
        out_rgb = fill.xyz * fa + out_rgb * (1.0 - fa)
        out_a = fa + out_a * (1.0 - fa)
        out_rgb = bcol.xyz * ba + out_rgb * (1.0 - ba)
        out_a = ba + out_a * (1.0 - ba)
        self.fb0 = vec4f(out_rgb, out_a)
    }
}"#;

/// 3. Makepad beveled gradient `Button` (Primary Accent, Dark Secondary, Danger Switch OS, Window Dots).
/// Per-instance: `rect_pos(2), rect_size(2), color_top(4), color_bot(4), border_col(4), state(4)`
/// where `state = (corner_radius_px, hover, down, active_glow)`.
pub const SPLASH_BUTTON: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    rect_pos: shader.instance(vec2f)
    rect_size: shader.instance(vec2f)
    color_top: shader.instance(vec4f)
    color_bot: shader.instance(vec4f)
    border_col: shader.instance(vec4f)
    state: shader.instance(vec4f)
    screen_size: shader.uniform(vec2f)
    pos: shader.varying(vec2f)
    vertex: fn() {
        self.pos = self.geom
        let px = self.rect_pos + self.geom * self.rect_size
        let ndc = px / self.screen_size * 2.0 - vec2f(1.0, 1.0)
        self.vertex_pos = vec4f(ndc.x, -ndc.y, 0.0, 1.0)
    }
    fragment: fn() {
        let sz = self.rect_size
        let p = self.pos * sz
        let pad = 3.0
        let r = self.state.x
        let hover = self.state.y
        let down = self.state.z
        let active = self.state.w
        let inner = max(sz - vec2f(pad * 2.0), vec2f(2.0))
        let half = inner * 0.5 - vec2f(r)
        let q = abs(p - sz * 0.5) - half
        let d = length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - r
        let cov = clamp(0.5 - d, 0.0, 1.0)
        // Subtle contact shadow
        let sq = abs(p - vec2f(sz.x * 0.5, sz.y * 0.5 + 1.5)) - half
        let sd = length(max(sq, vec2f(0.0))) + min(max(sq.x, sq.y), 0.0) - r
        let sh = exp(-max(sd, 0.0) * 0.9) * 0.38 * (1.0 - cov)
        // Vertical gradient + hover lift + pressed darkening + top specular sheen
        let ty = clamp((p.y - pad) / inner.y, 0.0, 1.0)
        var rgb = mix(self.color_top.xyz, self.color_bot.xyz, ty)
        rgb = rgb + vec3f(0.075, 0.085, 0.110) * hover - vec3f(0.07, 0.07, 0.07) * down
        let sheen = exp(-ty * 5.0) * (0.14 + 0.08 * hover) * (1.0 - down * 0.7)
        rgb = rgb + vec3f(sheen)
        // Crisp 1.2px bevel border + active halo
        let bdr = clamp(1.0 - abs(d + 0.7) * 1.15, 0.0, 1.0)
        let bcol = mix(self.border_col.xyz, vec3f(0.45, 0.85, 1.0), active * 0.75)
        let top_boost = mix(1.25, 0.65, ty)
        rgb = mix(rgb, bcol * top_boost, bdr * (0.65 + 0.35 * active))
        let fa = self.color_top.w * cov
        let out_rgb = clamp(rgb, vec3f(0.0), vec3f(1.0)) * fa
        let out_a = fa + sh * (1.0 - fa)
        self.fb0 = vec4f(out_rgb, out_a)
    }
}"#;

/// 4. Makepad glowing beveled horizontal `Slider` (inset track, gradient value fill, circular thumb).
/// Per-instance: `rect_pos(2), rect_size(2), accent_a(4), accent_b(4), params(4)`
/// where `params = (value 0..1, hover 0..1, track_h_px, thumb_r_px)`.
pub const SPLASH_SLIDER: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    rect_pos: shader.instance(vec2f)
    rect_size: shader.instance(vec2f)
    accent_a: shader.instance(vec4f)
    accent_b: shader.instance(vec4f)
    params: shader.instance(vec4f)
    screen_size: shader.uniform(vec2f)
    pos: shader.varying(vec2f)
    vertex: fn() {
        self.pos = self.geom
        let px = self.rect_pos + self.geom * self.rect_size
        let ndc = px / self.screen_size * 2.0 - vec2f(1.0, 1.0)
        self.vertex_pos = vec4f(ndc.x, -ndc.y, 0.0, 1.0)
    }
    fragment: fn() {
        let sz = self.rect_size
        let p = self.pos * sz
        let val = clamp(self.params.x, 0.0, 1.0)
        let hover = self.params.y
        let th = self.params.z
        let tr = self.params.w + hover * 1.5
        let cy = sz.y * 0.5
        let pad = tr + 3.0
        let span = max(sz.x - pad * 2.0, 4.0)
        let tx = pad + val * span
        // Recessed capsule track SDF
        let t_half = vec2f(span * 0.5, th * 0.5)
        let t_r = th * 0.5
        let tq = abs(p - vec2f(sz.x * 0.5, cy)) - (t_half - vec2f(t_r))
        let td = length(max(tq, vec2f(0.0))) + min(max(tq.x, tq.y), 0.0) - t_r
        let track_cov = clamp(0.5 - td, 0.0, 1.0)
        // Inset bevel shading on track
        let track_ty = clamp((p.y - (cy - th * 0.5)) / max(th, 1.0), 0.0, 1.0)
        let track_rgb = mix(vec3f(0.055, 0.070, 0.105), vec3f(0.115, 0.140, 0.195), track_ty)
        // Glowing gradient value bar clipped cleanly to track & left of thumb
        let fill_x = clamp((p.x - pad) / span, 0.0, 1.0)
        let fill_mask = clamp(tx - p.x + 0.5, 0.0, 1.0) * track_cov
        let bar_rgb = mix(self.accent_a.xyz, self.accent_b.xyz, fill_x) * (1.0 + 0.18 * (1.0 - track_ty))
        // Soft outer glow around active value bar
        let glow_d = max(td, max(0.0, p.x - tx))
        let glow = exp(-glow_d * 0.28) * (0.28 + 0.14 * hover) * step(pad - 4.0, p.x)
        var rgb = mix(track_rgb, bar_rgb, fill_mask) * track_cov + self.accent_b.xyz * glow * (1.0 - track_cov)
        var a = max(track_cov, glow * 0.65)
        // Soft drop shadow + circular machined thumb
        let thumb_d = length(p - vec2f(tx, cy)) - tr
        let thumb_sh = exp(-max(length(p - vec2f(tx, cy + 2.0)) - tr, 0.0) * 0.45) * 0.45
        let thumb_cov = clamp(0.5 - thumb_d, 0.0, 1.0)
        let thumb_ty = clamp((p.y - (cy - tr)) / max(tr * 2.0, 1.0), 0.0, 1.0)
        var thumb_rgb = mix(vec3f(0.95, 0.97, 1.0), vec3f(0.68, 0.74, 0.84), thumb_ty)
        let center_dot = 1.0 - smoothstep(tr * 0.30, tr * 0.42, length(p - vec2f(tx, cy)))
        thumb_rgb = mix(thumb_rgb, self.accent_b.xyz, center_dot * 0.9)
        // Composite shadow then thumb
        let sa = thumb_sh * (1.0 - thumb_cov)
        rgb = rgb * (1.0 - sa)
        a = sa + a * (1.0 - sa)
        rgb = thumb_rgb * thumb_cov + rgb * (1.0 - thumb_cov)
        a = thumb_cov + a * (1.0 - thumb_cov)
        self.fb0 = vec4f(clamp(rgb, vec3f(0.0), vec3f(1.0)), clamp(a, 0.0, 1.0))
    }
}"#;

/// 5. Makepad studio circular `Rotary` knob with `atan2` 270-degree glowing arc, metallic body, and needle.
/// Per-instance: `rect_pos(2), rect_size(2), accent(4), params(4)`
/// where `params = (value 0..1, hover 0..1, ring_width_px, glow_gain)`.
pub const SPLASH_ROTARY: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    rect_pos: shader.instance(vec2f)
    rect_size: shader.instance(vec2f)
    accent: shader.instance(vec4f)
    params: shader.instance(vec4f)
    screen_size: shader.uniform(vec2f)
    pos: shader.varying(vec2f)
    needle_dir: shader.varying(vec2f)
    vertex: fn() {
        self.pos = self.geom
        let px = self.rect_pos + self.geom * self.rect_size
        let ndc = px / self.screen_size * 2.0 - vec2f(1.0, 1.0)
        self.vertex_pos = vec4f(ndc.x, -ndc.y, 0.0, 1.0)
        let val = clamp(self.params.x, 0.0, 1.0)
        let target_ang = -2.3561945 + val * 4.712389
        self.needle_dir = vec2f(sin(target_ang), -cos(target_ang))
    }
    fragment: fn() {
        let sz = self.rect_size
        let q = (self.pos - vec2f(0.5, 0.5)) * sz
        let r = length(q)
        let rad = min(sz.x, sz.y) * 0.44
        let val = clamp(self.params.x, 0.0, 1.0)
        let hover = self.params.y
        let rw = self.params.z
        // 270-degree sweep: -135 deg (-2.3561945) to +135 deg (+2.3561945), 0 at 12 o'clock
        let ang = atan2(q.x, -q.y)
        let sweep = (ang + 2.3561945) * 0.2122066
        let in_arc = step(0.0, sweep) * step(sweep, 1.0)
        let in_val = step(0.0, sweep) * step(sweep, val)
        let arc_r = rad
        let ring_d = abs(r - arc_r) - rw * 0.5
        let ring_cov = clamp(0.5 - ring_d, 0.0, 1.0) * in_arc
        let val_cov = clamp(0.5 - ring_d, 0.0, 1.0) * in_val
        // Subtle glow bloom around active arc
        let arc_glow = exp(-max(ring_d, 0.0) * 0.32) * in_val * (0.38 + 0.16 * hover) * self.params.w
        var rgb = vec3f(0.11, 0.14, 0.21) * ring_cov
        var a = ring_cov * 0.85
        let active_col = mix(self.accent.xyz * 0.75, self.accent.xyz * 1.25, sweep)
        rgb = mix(rgb, active_col, val_cov) + self.accent.xyz * arc_glow * (1.0 - val_cov)
        a = max(a, max(val_cov, arc_glow * 0.7))
        // Machined dark-metal inner dial body with drop shadow and specular bevel
        let body_r = rad - rw - 4.0
        let body_d = r - body_r
        let body_cov = clamp(0.5 - body_d, 0.0, 1.0)
        let sh_d = length(q - vec2f(0.0, 2.5)) - body_r
        let body_sh = exp(-max(sh_d, 0.0) * 0.35) * 0.55 * (1.0 - body_cov)
        let ty = clamp((q.y + body_r) / max(body_r * 2.0, 1.0), 0.0, 1.0)
        var body_rgb = mix(vec3f(0.19, 0.23, 0.31), vec3f(0.085, 0.105, 0.155), ty)
        let rim = clamp(1.0 - abs(body_d + 1.0) * 1.1, 0.0, 1.0)
        body_rgb = mix(body_rgb, vec3f(0.42, 0.48, 0.60) * mix(1.2, 0.5, ty), rim * 0.75)
        // Rotating glowing indicator needle inside body (direction hoisted to VS)
        let dir = self.needle_dir
        let proj = dot(q, dir)
        let perp = abs(q.x * dir.y - q.y * dir.x)
        let needle_mask = step(body_r * 0.22, proj) * step(proj, body_r * 0.82) * clamp(1.6 - perp, 0.0, 1.0)
        body_rgb = mix(body_rgb, mix(self.accent.xyz, vec3f(1.0), 0.45), needle_mask)
        // Composite body shadow -> body
        rgb = rgb * (1.0 - body_sh)
        a = body_sh + a * (1.0 - body_sh)
        rgb = body_rgb * body_cov + rgb * (1.0 - body_cov)
        a = body_cov + a * (1.0 - body_cov)
        self.fb0 = vec4f(clamp(rgb, vec3f(0.0), vec3f(1.0)), clamp(a, 0.0, 1.0))
    }
}"#;

/// 6. Makepad animated pill `Toggle` switch.
/// Per-instance: `rect_pos(2), rect_size(2), accent(4), params(4)` where `params = (state 0..1, hover 0..1, 0, 0)`.
pub const SPLASH_TOGGLE: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    rect_pos: shader.instance(vec2f)
    rect_size: shader.instance(vec2f)
    accent: shader.instance(vec4f)
    params: shader.instance(vec4f)
    screen_size: shader.uniform(vec2f)
    pos: shader.varying(vec2f)
    vertex: fn() {
        self.pos = self.geom
        let px = self.rect_pos + self.geom * self.rect_size
        let ndc = px / self.screen_size * 2.0 - vec2f(1.0, 1.0)
        self.vertex_pos = vec4f(ndc.x, -ndc.y, 0.0, 1.0)
    }
    fragment: fn() {
        let sz = self.rect_size
        let p = self.pos * sz
        let st = clamp(self.params.x, 0.0, 1.0)
        let hover = self.params.y
        let pad = 2.0
        let inner = max(sz - vec2f(pad * 2.0), vec2f(4.0))
        let r = inner.y * 0.5
        let q = abs(p - sz * 0.5) - (inner * 0.5 - vec2f(r))
        let d = length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - r
        let cov = clamp(0.5 - d, 0.0, 1.0)
        let ty = clamp((p.y - pad) / inner.y, 0.0, 1.0)
        let off_col = mix(vec3f(0.09, 0.11, 0.16), vec3f(0.14, 0.17, 0.24), ty)
        let on_col = mix(self.accent.xyz * 0.85, self.accent.xyz * 1.15, 1.0 - ty)
        var rgb = mix(off_col, on_col, st) + vec3f(0.05) * hover
        let rim = clamp(1.0 - abs(d + 0.7), 0.0, 1.0)
        rgb = mix(rgb, mix(vec3f(0.32, 0.38, 0.50), vec3f(0.85, 0.95, 1.0), st), rim * 0.55)
        // Sliding circular thumb
        let tr = r - 3.0
        let tx = mix(pad + r, sz.x - pad - r, st)
        let cy = sz.y * 0.5
        let td = length(p - vec2f(tx, cy)) - tr
        let t_cov = clamp(0.5 - td, 0.0, 1.0)
        let t_sh = exp(-max(length(p - vec2f(tx, cy + 1.5)) - tr, 0.0) * 0.65) * 0.42 * (1.0 - t_cov) * cov
        let t_ty = clamp((p.y - (cy - tr)) / max(tr * 2.0, 1.0), 0.0, 1.0)
        let t_rgb = mix(vec3f(0.98, 0.99, 1.0), vec3f(0.78, 0.84, 0.92), t_ty)
        var out_rgb = rgb * cov * (1.0 - t_sh)
        out_rgb = t_rgb * t_cov + out_rgb * (1.0 - t_cov)
        let out_a = max(cov, t_cov)
        self.fb0 = vec4f(clamp(out_rgb, vec3f(0.0), vec3f(1.0)), out_a)
    }
}"#;

/// 7. Real Makepad animated GPU `DrawPlasma` glass shader viewport (modeled directly on `examples/skeuomorph/src/plasma.rs`).
/// Uniforms: `params = vec4f(screen_w, screen_h, time, speed)`.
/// Per-instance: `rect_pos(2), rect_size(2), palette(4)` where `palette = (hue_shift, freq_scale, glow_gain, scanlines)`.
pub const SPLASH_PLASMA: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    rect_pos: shader.instance(vec2f)
    rect_size: shader.instance(vec2f)
    palette: shader.instance(vec4f)
    params: shader.uniform(vec4f)
    pos: shader.varying(vec2f)
    c1: shader.varying(vec2f)
    vertex: fn() {
        self.pos = self.geom
        let px = self.rect_pos + self.geom * self.rect_size
        let ndc = px / self.params.xy * 2.0 - vec2f(1.0, 1.0)
        self.vertex_pos = vec4f(ndc.x, -ndc.y, 0.0, 1.0)
        let t = self.params.z * self.params.w
        let f = self.palette.y
        self.c1 = vec2f(1.7 * f + sin(t * 0.53) * 1.1, 0.9 * f + cos(t * 0.41) * 0.5)
    }
    fragment: fn() {
        let sz = self.rect_size
        let px = self.pos * sz
        let r = 12.0
        let q = abs(px - sz * 0.5) - (sz * 0.5 - vec2f(r))
        let d = length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - r
        let cov = clamp(0.5 - d, 0.0, 1.0)
        // Multi-harmonic animated plasma field (native Apple9 FSIN_FACTOR + hoisted lobe)
        let t = self.params.z * self.params.w
        let f = self.palette.y
        let p = self.pos * vec2f(3.4 * f, 1.8 * f)
        let v = sin(p.x * 2.4 + t)
            + sin(p.y * 4.1 - t * 1.27)
            + sin((p.x + p.y) * 1.9 + t * 0.71)
            + sin(length(p - self.c1) * 4.6 - t * 1.6)
        let a = v * 0.9 + t * 0.25 + self.palette.x
        let base = vec3f(
            0.35 + 0.35 * sin(a + 2.6),
            0.28 + 0.32 * sin(a + 0.5),
            0.62 + 0.38 * sin(a)
        )
        let h = max(v * 0.25, 0.0)
        let hot = h * h * h * self.palette.z
        var col = base * base * 1.15 + vec3f(hot * 0.95, hot * 0.85, hot * 1.15)
        // Glass scanlines + inner vignette + curved top glass sheen + bezel rim
        let line = mix(1.0, 0.91 + 0.09 * sin(px.y * 3.14159), self.palette.w)
        let vig = 1.0 - smoothstep(-28.0, 0.0, d) * 0.52
        let sheen = smoothstep(0.55, 0.0, self.pos.y) * 0.085
        col = col * line * vig + vec3f(0.75, 0.88, 1.0) * sheen
        let rim = clamp(1.0 - abs(d + 1.0) * 1.1, 0.0, 1.0)
        col = mix(col, vec3f(0.32, 0.44, 0.64), rim * 0.75)
        self.fb0 = vec4f(clamp(col, vec3f(0.0), vec3f(1.0)) * cov, cov)
    }
}"#;

/// 8. Live GPU Dual-Trace Oscilloscope & Harmonic Spectrum Analyzer canvas.
/// Uniforms: `params = vec4f(screen_w, screen_h, time, gain)`.
/// Per-instance: `rect_pos(2), rect_size(2), style(4)` where `style = (corner_radius, freq, bar_gain, pad)`.
pub const SPLASH_SCOPE: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    rect_pos: shader.instance(vec2f)
    rect_size: shader.instance(vec2f)
    style: shader.instance(vec4f)
    params: shader.uniform(vec4f)
    pos: shader.varying(vec2f)
    vertex: fn() {
        self.pos = self.geom
        let px = self.rect_pos + self.geom * self.rect_size
        let ndc = px / self.params.xy * 2.0 - vec2f(1.0, 1.0)
        self.vertex_pos = vec4f(ndc.x, -ndc.y, 0.0, 1.0)
    }
    fragment: fn() {
        let sz = self.rect_size
        let px = self.pos * sz
        let r = self.style.x
        let q = abs(px - sz * 0.5) - (sz * 0.5 - vec2f(r))
        let d = length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - r
        let cov = clamp(0.5 - d, 0.0, 1.0)
        let u = self.pos.x
        let v = self.pos.y
        let t = self.params.z
        // Deep dark instrument screen with precision graticule
        var col = mix(vec3f(0.032, 0.048, 0.078), vec3f(0.020, 0.030, 0.052), v)
        let gx = abs(fract(u * 8.0 + 0.5) - 0.5)
        let gy = abs(fract(v * 4.0 + 0.5) - 0.5)
        let grid = max(1.0 - smoothstep(0.0, 0.025, gx), 1.0 - smoothstep(0.0, 0.035, gy))
        col = col + vec3f(0.045, 0.095, 0.145) * grid * 0.65
        // Center zero-axis line
        let axis = 1.0 - smoothstep(0.0, 0.009, abs(v - 0.45))
        col = col + vec3f(0.08, 0.18, 0.28) * axis
        // 24 animated luminous vertical spectrum bars at bottom
        let bi = floor(u * 24.0)
        let bf = fract(u * 24.0)
        let bar_gap = step(0.14, bf) * step(bf, 0.86)
        let bn = (bi + 0.5) * 0.0416667
        let env = (0.28 + 0.24 * sin(bn * 9.5 + t * 2.1) + 0.16 * cos(bn * 17.0 - t * 3.3)) * self.style.z
        let bh = clamp(env * (1.0 - bn * 0.25), 0.06, 0.55)
        let bar_y = 1.0 - v
        let in_bar = step(bar_y, bh) * bar_gap
        let bar_col = mix(vec3f(0.08, 0.52, 0.85), vec3f(0.55, 0.30, 0.98), clamp(bar_y / max(bh, 0.01), 0.0, 1.0))
        col = col + bar_col * in_bar * 0.42
        let cap = (1.0 - smoothstep(0.0, 0.022, abs(bar_y - bh))) * bar_gap
        col = col + vec3f(0.45, 0.92, 1.0) * cap * 0.85
        // Dual anti-aliased glowing phosphor traces
        let freq = self.style.y
        let amp = self.params.w
        let w1 = 0.42 + (sin(u * freq + t * 2.7) * 0.18 + sin(u * freq * 2.1 - t * 1.4) * 0.06) * amp
        let dw1 = abs(v - w1)
        let trace1 = exp(-dw1 * 55.0) + exp(-dw1 * 14.0) * 0.35
        col = col + vec3f(0.16, 0.88, 1.0) * trace1
        let w2 = 0.46 + (cos(u * freq * 1.35 - t * 2.1) * 0.13 + sin(u * 5.0 + t * 1.8) * 0.04) * amp
        let dw2 = abs(v - w2)
        let trace2 = exp(-dw2 * 60.0) + exp(-dw2 * 16.0) * 0.28
        col = col + vec3f(0.92, 0.34, 0.96) * trace2
        // Subtle bezel rim
        let rim = clamp(1.0 - abs(d + 1.0) * 1.1, 0.0, 1.0)
        col = mix(col, vec3f(0.24, 0.36, 0.54), rim * 0.8)
        self.fb0 = vec4f(clamp(col, vec3f(0.0), vec3f(1.0)) * cov, cov)
    }
}"#;

/// 9. Real `DrawText` SDF glyph shader (`IBMPlexSans-Text.ttf` 512x512 atlas, `dFdx`/`dFdy` AA).
/// Uniforms: `params = vec4f(screen_w, screen_h, sharpness, pad)`.
/// Per-instance: `uv_rect(4), rect(4), color(4)` (ordered by `SassDrawInfo`).
pub const SPLASH_TEXT: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    rect: shader.instance(vec4f)
    uv_rect: shader.instance(vec4f)
    color: shader.instance(vec4f)
    atlas: shader.texture_2d(float)
    params: shader.uniform(vec4f)
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = self.uv_rect.xy + self.geom * self.uv_rect.zw
        let px = self.rect.xy + self.geom * self.rect.zw
        let ndc = px / self.params.xy * 2.0 - vec2f(1.0, 1.0)
        self.vertex_pos = vec4f(ndc.x, -ndc.y, 0.0, 1.0)
    }
    fragment: fn() {
        let texel = self.atlas.sample(self.uv)
        let dx = abs(dFdx(self.uv.x))
        let dy = abs(dFdy(self.uv.y))
        // Screen-space AA half-width for 512x512 SDF atlas with 6px spread:
        // 1 atlas px = 0.5/6.0 = 0.0833 SDF; half-pixel AA ~ (dx + dy) * 14.0 * sharpness.
        let width = clamp((dx + dy) * 14.0 * self.params.z, 0.015, 0.22)
        let cov = smoothstep(0.5 - width, 0.5 + width, texel.x)
        let a = self.color.w * cov
        self.fb0 = vec4f(self.color.xyz * a, a)
    }
}"#;

/// 10. Crisp anti-aliased SDF vector arrow cursor with drop shadow.
/// Per-instance: `pos_size = vec4f(x_px, y_px, w_px, h_px)`.
/// Uniform: `screen_size: vec2f`.
pub const SPLASH_CURSOR: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    pos_size: shader.instance(vec4f)
    screen_size: shader.uniform(vec2f)
    pos: shader.varying(vec2f)
    vertex: fn() {
        self.pos = self.geom
        let px = self.pos_size.xy + self.geom * self.pos_size.zw
        let ndc = px / self.screen_size * 2.0 - vec2f(1.0, 1.0)
        self.vertex_pos = vec4f(ndc.x, -ndc.y, 0.0, 1.0)
    }
    fragment: fn() {
        // Evaluate signed distance to a crisp modern pointer arrow in normalized [0..1] coords
        let p = self.pos * self.pos_size.zw
        let h = self.pos_size.w
        let w = self.pos_size.z
        // Main arrow body bounded by 3 half-planes + notch cutout
        let e1 = -(p.x - 2.0)
        let e2 = (p.x - 2.0) * 0.84 - (p.y - 2.0) * 0.54
        let e3 = (p.y - 2.0) - h * 0.72 + (p.x - 2.0) * 0.35
        let notch = max(p.y - h * 0.58 - (p.x - 2.0) * 0.22, (p.x - 2.0) - w * 0.45)
        let body = max(max(e1, e2), min(e3, notch))
        let fill_cov = clamp(0.5 - body, 0.0, 1.0)
        let out_cov = clamp(0.5 - (body - 1.4), 0.0, 1.0)
        let sh = exp(-max(body - 1.0, 0.0) * 0.45) * 0.35 * (1.0 - out_cov)
        let rgb = mix(vec3f(0.06, 0.08, 0.12), vec3f(0.98, 0.99, 1.0), fill_cov)
        let out_rgb = rgb * out_cov
        let out_a = out_cov + sh * (1.0 - out_cov)
        self.fb0 = vec4f(out_rgb, out_a)
    }
}"#;

#[test]
fn splash_ui_suite_matches_embedded_apple9_binaries_byte_for_byte() {
    use apple_agx::{
        Apple9CompiledShader, SPLASH_BACKDROP as EMB_BACKDROP, SPLASH_BUTTON as EMB_BUTTON,
        SPLASH_CARD as EMB_CARD, SPLASH_CURSOR as EMB_CURSOR, SPLASH_PLASMA as EMB_PLASMA,
        SPLASH_ROTARY as EMB_ROTARY, SPLASH_SCOPE as EMB_SCOPE, SPLASH_SLIDER as EMB_SLIDER,
        SPLASH_TEXT as EMB_TEXT, SPLASH_TOGGLE as EMB_TOGGLE,
    };
    use apple_agx::apple9::desc::Apple9ShadeModel;

    // Enforce exact SassDrawInfo instance field order so vertex edits can never silently reorder
    // instance buffers expected by `apple_wm.rs`.
    let suite: [(&str, &str, Option<Blend>, &Apple9CompiledShader, &[(&str, u32, u32)]); 10] = [
        ("SPLASH_BACKDROP", SPLASH_BACKDROP, None, &EMB_BACKDROP, &[]),
        ("SPLASH_CARD", SPLASH_CARD, Some(Blend::PREMULTIPLIED), &EMB_CARD, &[
            ("rect_pos", 0, 2), ("rect_size", 2, 2), ("style", 4, 4),
            ("color_top", 8, 4), ("color_bot", 12, 4), ("border_top", 16, 4), ("border_bot", 20, 4),
        ]),
        ("SPLASH_BUTTON", SPLASH_BUTTON, Some(Blend::PREMULTIPLIED), &EMB_BUTTON, &[
            ("rect_pos", 0, 2), ("rect_size", 2, 2), ("state", 4, 4),
            ("color_top", 8, 4), ("color_bot", 12, 4), ("border_col", 16, 4),
        ]),
        ("SPLASH_SLIDER", SPLASH_SLIDER, Some(Blend::PREMULTIPLIED), &EMB_SLIDER, &[
            ("rect_pos", 0, 2), ("rect_size", 2, 2), ("params", 4, 4),
            ("accent_a", 8, 4), ("accent_b", 12, 4),
        ]),
        ("SPLASH_ROTARY", SPLASH_ROTARY, Some(Blend::PREMULTIPLIED), &EMB_ROTARY, &[
            ("rect_pos", 0, 2), ("rect_size", 2, 2), ("params", 4, 4), ("accent", 8, 4),
        ]),
        ("SPLASH_TOGGLE", SPLASH_TOGGLE, Some(Blend::PREMULTIPLIED), &EMB_TOGGLE, &[
            ("rect_pos", 0, 2), ("rect_size", 2, 2), ("params", 4, 4), ("accent", 8, 4),
        ]),
        ("SPLASH_PLASMA", SPLASH_PLASMA, Some(Blend::PREMULTIPLIED), &EMB_PLASMA, &[
            ("rect_pos", 0, 2), ("rect_size", 2, 2), ("palette", 4, 4),
        ]),
        ("SPLASH_SCOPE", SPLASH_SCOPE, Some(Blend::PREMULTIPLIED), &EMB_SCOPE, &[
            ("rect_pos", 0, 2), ("rect_size", 2, 2), ("style", 4, 4),
        ]),
        ("SPLASH_TEXT", SPLASH_TEXT, Some(Blend::PREMULTIPLIED), &EMB_TEXT, &[
            ("uv_rect", 0, 4), ("rect", 4, 4), ("color", 8, 4),
        ]),
        ("SPLASH_CURSOR", SPLASH_CURSOR, Some(Blend::PREMULTIPLIED), &EMB_CURSOR, &[
            ("pos_size", 0, 4),
        ]),
    ];
    for (name, src, blend, emb, want_inst) in suite {
        let bin = compile_splash(src, blend)
            .unwrap_or_else(|e| panic!("{name} Apple9 compile failed: {e}"));
        assert_eq!(bin.options.arch, AgxArch::Apple9, "{name}");
        assert_eq!(emb.name, name);
        assert_eq!(bin.instances.len(), want_inst.len(), "{name} instance field count: {:?}", bin.instances);
        for (got, &(wname, woff, wwords)) in bin.instances.iter().zip(want_inst.iter()) {
            assert_eq!(
                (format!("{}", got.name).as_str(), got.offset, got.words),
                (wname, woff, wwords),
                "{name} instance layout drift: {:?}",
                bin.instances
            );
        }
        assert_eq!(
            bin.vertex.publication_count,
            bin.vertex_output_words(),
            "{name}: disjoint cr(uvs_slot) invariant"
        );
        apple_agx::apple9::isa::validate_apple9_stage(&bin.vertex.code)
            .unwrap_or_else(|e| panic!("{name} VS validate failed: {e:?}"));
        apple_agx::apple9::isa::validate_apple9_stage(&bin.fragment.code)
            .unwrap_or_else(|e| panic!("{name} FS validate failed: {e:?}"));

        let smooth: u8 = bin.coefficients.iter()
            .filter(|c| c.coefficient != 0 && c.interpolation == Interpolation::Perspective)
            .map(|c| c.count).sum();
        let flat: u8 = bin.coefficients.iter()
            .filter(|c| c.coefficient != 0 && c.interpolation == Interpolation::Flat)
            .map(|c| c.count).sum();
        let linear: u8 = bin.coefficients.iter()
            .filter(|c| c.coefficient != 0 && c.interpolation == Interpolation::Linear)
            .map(|c| c.count).sum();
        let disable_tri = bin.fragment.uses_discard || !bin.textures.is_empty();

        assert_eq!(emb.vs_code, bin.vertex.code.as_slice(), "{name} VS bytecode drift");
        assert_eq!(emb.fs_code, bin.fragment.code.as_slice(), "{name} FS bytecode drift");
        assert_eq!(emb.vs_publication_count, bin.vertex.publication_count, "{name} VS pub count");
        assert_eq!(emb.fs_publication_count, bin.fragment.publication_count, "{name} FS pub count");
        assert_eq!(emb.uses_discard, bin.fragment.uses_discard, "{name} discard flag");
        assert_eq!(emb.disable_tri_merging, disable_tri, "{name} disable_tri_merging");
        assert_eq!(emb.ordered_tile_access, blend.is_some(), "{name} ordered tile access");
        assert_eq!(emb.smooth_components, smooth, "{name} smooth count");
        assert_eq!(emb.flat_components, flat, "{name} flat count");
        assert_eq!(emb.linear_components, linear, "{name} linear count");

        let live_cfs: Vec<_> = bin.coefficients.iter().filter(|c| c.coefficient != 0).collect();
        assert_eq!(emb.cf_entries.len(), live_cfs.len(), "{name} CF entry count");
        for (got, want) in emb.cf_entries.iter().zip(live_cfs.iter()) {
            assert_eq!(got.uv_slot, want.uv_slot, "{name} cf uv_slot");
            assert_eq!(got.cf_slot, want.coefficient, "{name} cf slot");
            assert_eq!(got.count, want.count, "{name} cf count");
            let want_shade = match want.interpolation {
                Interpolation::Perspective => Apple9ShadeModel::Perspective,
                Interpolation::Flat => Apple9ShadeModel::FlatVertex0,
                Interpolation::Linear => Apple9ShadeModel::Linear,
            };
            assert_eq!(got.shade, want_shade, "{name} cf shade");
        }
    }
}
