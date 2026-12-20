use super::*;
use makepad_scene::{SeaLook, WaterWave};

fn test_volume() -> WaterSurface {
    let mut wave = WaterWave::new(0.6, -0.8, 0.7, 18.0, 5.0);
    wave.phase = 1.25;
    wave.group = 4.0;
    WaterSurface {
        min: vec3f(-10.0, -5.0, -10.0),
        max: vec3f(10.0, 0.0, 10.0),
        current: Vec3f::default(),
        waves: vec![wave],
        color: vec4(0.2, 0.5, 0.8, 0.6),
        entity: 0,
        draw_sheet: true,
        look: SeaLook::default(),
        unbounded: false,
        mesh: None,
        sierra: None,
    }
}

fn water_decl() -> &'static str {
    let src = crate::shaders::SHADER_SOURCE;
    let at = src.find("mod.draw.WaterWaves =").expect("shared wave shader missing");
    let surface = src.find("mod.draw.DrawSceneWater =").expect("water shader missing");
    let end = src[surface..].find("\n    mod.draw.").map_or(src.len(), |e| surface + e);
    assert!(src[surface..end].contains("..mod.draw.WaterWaves,"));
    assert!(src[at..surface].contains("..mod.draw.WaterWaves,"));
    &src[at..end]
}

/// The CPU/GPU agreement gate for the swell, pinned structurally (a
/// headless unit test cannot run the GPU):
///
/// (a) the uniform packer hands the shader the sim's RAW `WaterWave`
///     fields, bit-for-bit, in the documented slot layout;
/// (b) the shader evaluates the EXACT canonical expression the sim
///     documents (`sim::water::wave_terms`: phase, set envelope, height,
///     slope — including the same omission of the envelope derivative)
///     over those slots, asserted as source text, and displaces the
///     vertex by it at the volume's level.
#[test]
fn the_shader_evaluates_the_sims_wave_expression_over_the_sims_coefficients() {
    let volume = test_volume();
    let w = volume.waves[0];
    let (a, b) = pack_wave_uniforms(&volume);
    assert_eq!(a[0], [w.dir_x, w.dir_z, w.k, w.omega], "wave_a slot layout");
    assert_eq!(b[0], [w.amp, w.phase, w.group, 0.0], "wave_b slot layout");
    for i in 1..MAX_WAVES {
        assert_eq!(a[i], [0.0; 4], "unused wave_a slot {i} must stay zero");
        assert_eq!(b[i], [0.0; 4], "unused wave_b slot {i} must stay zero");
    }
    let decl = water_decl();
    for expr in [
        "let phase = wa.z * (wa.x * p.x + wa.y * p.y) - wa.w * t + wb.y",
        "let e = 0.5 + 0.5 * cos(phase / wb.z)",
        "env = e * e",
        "let slope = wb.x * env * cos(phase) * wa.z",
        "return vec3(wb.x * env * sin(phase), slope * wa.x, slope * wa.y)",
        "let t = self.water_params.y",
        "let pos = vec3(xz.x, base + acc.x, xz.y)",
    ] {
        assert!(decl.contains(expr), "water shader lost the canonical expression: {expr}");
    }
    for i in 0..MAX_WAVES {
        assert!(decl.contains(&format!("self.wave_a{i}, self.wave_b{i}, t)")), "wave slot {i} not summed");
    }
}

/// The CPU twin the renderer uses for "is the eye under water" is the
/// same sum the shader displaces by.
#[test]
fn swell_height_matches_the_canonical_sum() {
    let v = test_volume();
    let w = v.waves[0];
    let (x, z, t) = (3.0f32, -2.0f32, 7.5f32);
    let phase = w.k * (w.dir_x * x + w.dir_z * z) - w.omega * t + w.phase;
    let e = 0.5 + 0.5 * (phase / w.group).cos();
    let expect = v.level() + w.amp * e * e * phase.sin();
    assert!((v.swell_height(x, z, t) - expect).abs() < 1.0e-4);
    let view = WaterView { rev: 1, volumes: vec![v], bed: None };
    assert!(eye_under_water(&view, vec3f(x, expect - 0.1, z), t).is_some());
    assert!(eye_under_water(&view, vec3f(x, expect + 0.1, z), t).is_none());
    assert!(eye_under_water(&view, vec3f(50.0, -1.0, 0.0), t).is_none(), "outside the box");
}

/// The surface mesh: indices in range, every triangle facing up, the
/// first ring fine, the last at the horizon, and about as many vertices as
/// one old 128² sheet (the user's GPU budget).
#[test]
fn the_ring_mesh_is_well_formed_and_cheap() {
    let (vertices, indices) = water::water_ring_mesh_data();
    assert_eq!(vertices.len() % 16, 0, "PbrVertex stride");
    let n = vertices.len() / 16;
    assert!(n < 24_000, "{n} vertices");
    assert_eq!(indices.len() % 3, 0);
    assert!(indices.iter().all(|i| (*i as usize) < n));
    let p = |i: u32| {
        let o = i as usize * 16;
        vec3f(vertices[o], vertices[o + 1], vertices[o + 2])
    };
    for tri in indices.chunks(3) {
        let (a, b, c) = (p(tri[0]), p(tri[1]), p(tri[2]));
        let ny = Vec3f::cross(b - a, c - a).y;
        assert!(ny > 0.0, "triangle {tri:?} faces down");
    }
    let far = (0..n).map(|i| p(i as u32).length()).fold(0.0f32, f32::max);
    assert!(far >= 30_000.0, "horizon ring at {far}");
    // Spacing grows with distance.
    assert!(vertices[16 + 3] < 0.05 && vertices[(n - 1) * 16 + 3] > 1000.0);
}

// ------------------------------------------------------------ Sierra water

use makepad_scene::water::{reflectance, FlowCell, FlowField, Sierra, SierraLook, WaterPulse, WaterPulses, WATER_IOR};
use water::sierra::{pack_pulses, sierra_uniforms, PULSE_TEXELS};

fn sierra_decl() -> &'static str {
    let src = crate::shaders::SHADER_SOURCE;
    let at = src.find("mod.draw.SierraWater =").expect("Sierra mixin missing");
    let surface = src.find("mod.draw.DrawSceneWater =").expect("water shader missing");
    let end = src[surface..].find("\n    mod.draw.").map_or(src.len(), |e| surface + e);
    assert!(src[surface..end].contains("..mod.draw.SierraWater,"), "DrawSceneWater must include the Sierra mixin");
    &src[at..end]
}

/// A small field with distinct values in every channel of every cell.
fn test_field() -> FlowField {
    let mut f = FlowField::new([-2.0, 3.0], 0.5, 6, 5, 40.0);
    for j in 0..f.nz {
        for i in 0..f.nx {
            let (x, z) = (i as f32, j as f32);
            f.cells[j * f.nx + i] = FlowCell {
                stage: 1.0 - 0.05 * z + 0.01 * x,
                ux: 0.3 + 0.1 * x,
                uz: -1.2 - 0.2 * z,
                depth: 0.04 * (x + z),
                bow: 0.2 * x - 0.1 * z,
                wake: 0.1 * z,
                rough: 0.02 * (x + 1.0),
                grain: 0.3 - 0.1 * x + 0.05 * z,
            };
        }
    }
    f
}

pub(super) fn sierra_volume(field: Option<FlowField>, look: SierraLook) -> WaterSurface {
    let mut v = test_volume();
    v.waves.clear();
    v.current = vec3f(0.4, 0.0, -0.7);
    v.sierra = Some(Sierra { look, field: field.map(std::sync::Arc::new) });
    v
}

/// The shader's `sierra_raw` + `sierra_derive`, transcribed: nearest texel
/// fetches from the uploaded texels, bilinear, then the derived terms.
fn shader_flow(texels: &[f32], u: &water::sierra::SierraUniforms, x: f32, z: f32) -> [f32; 5] {
    let (nx, nz) = (u.size[0], u.size[1]);
    let texel = |i: f32, j: f32| {
        let o = (j as usize * nx as usize + i as usize) * 4;
        [texels[o], texels[o + 1], texels[o + 2], texels[o + 3]]
    };
    let fx = ((x - u.grid[0]) / u.grid[2] - 0.5).clamp(0.0, nx - 1.0);
    let fz = ((z - u.grid[1]) / u.grid[2] - 0.5).clamp(0.0, nz - 1.0);
    let (i, j) = (fx.floor().min(nx - 2.0), fz.floor().min(nz - 2.0));
    let (s, t) = (fx - i, fz - j);
    let raw = |block: f32| {
        let o = j + block * nz;
        let (a, b, c, d) = (texel(i, o), texel(i + 1.0, o), texel(i, o + 1.0), texel(i + 1.0, o + 1.0));
        let mut out = [0.0; 4];
        for k in 0..4 {
            out[k] = a[k] * ((1.0 - s) * (1.0 - t)) + b[k] * (s * (1.0 - t))
                + c[k] * ((1.0 - s) * t) + d[k] * (s * t);
        }
        out
    };
    let (a, b) = (raw(0.0), raw(1.0));
    let smooth = |e0: f32, e1: f32, v: f32| {
        let q = ((v - e0) / (e1 - e0)).clamp(0.0, 1.0);
        q * q * (3.0 - 2.0 * q)
    };
    let scale = u.ctl[3];
    let intensity = scale.min(1.7);
    let wet = smooth(0.0, 0.18, a[3]);
    let (vx, vz) = (a[1] * scale * wet, a[2] * scale * wet);
    let speed = (vx * vx + vz * vz).sqrt();
    let rough = b[2] + (0.58 * b[1] + 0.48 * b[0]) * intensity;
    let froude2 = speed * speed / (9.81 * a[3].max(0.18));
    let rapid = (0.39 * (0.36 * froude2).min(1.0) + rough).clamp(0.0, 1.0) * wet;
    let stand = ((0.10 * b[0] - 0.045 * b[1]) * intensity + rapid * 0.072 * b[3]).clamp(-0.21, 0.32) * wet;
    [a[0], vx, vz, rapid, stand]
}

/// The field's GPU copy and the shader's reading of it agree with the CPU
/// sample the sim floats boats on: same texels, same bilinear, same
/// turbulence and standing-wave closure, at a discharge off design.
#[test]
fn the_shader_reads_the_sierra_field_the_sim_floats_on() {
    let look = SierraLook { flow: 70.0, ..SierraLook::default() };
    let v = sierra_volume(Some(test_field()), look);
    let field = v.sierra.as_ref().unwrap().field.as_deref().unwrap();
    let mut texels = Vec::new();
    field.texels_into(&mut texels);
    assert_eq!(texels.len(), field.nx * field.nz * 2 * 4, "nx × 2·nz RGBA texels");
    let u = sierra_uniforms(&v, [0, 0]);
    assert_eq!(u.ctl, [1.0, 1.0, 0.0, 70.0 / 40.0]);
    assert_eq!(u.grid, [-2.0, 3.0, 0.5, 0.0]);
    assert_eq!(u.size, [6.0, 5.0, 0.0, 0.0]);
    assert_eq!(u.current, [0.4, -0.7, v.min.y, 0.0]);
    for (x, z) in [(-1.6, 3.3), (-0.9, 4.1), (0.1, 4.9), (0.7, 5.2), (-1.25, 3.75)] {
        let cpu = v.sierra.as_ref().unwrap().sample(x, z).unwrap();
        let gpu = shader_flow(&texels, &u, x, z);
        let want = [cpu.stage, cpu.vx, cpu.vz, cpu.rapid, cpu.stand];
        for k in 0..5 {
            assert!((gpu[k] - want[k]).abs() < 1.0e-5, "({x}, {z}) term {k}: gpu {} cpu {}", gpu[k], want[k]);
        }
        assert!((v.base_height(x, z) - (cpu.stage + cpu.stand)).abs() < 1.0e-6, "vertex base = stage + stand");
    }
    // The eye is under a field's water wherever its wet cells are, even
    // outside the drawing volume's own box (a river's first stretch).
    let mut first_stretch = v.clone();
    first_stretch.min = vec3f(-2.0, -1.0, 3.0);
    first_stretch.max = vec3f(-1.6, 1.0, 3.4);
    let surface = first_stretch.swell_height(0.5, 5.0, 0.0);
    let view = WaterView { rev: 1, volumes: vec![first_stretch], bed: None };
    assert!(eye_under_water(&view, vec3f(0.5, surface - 0.1, 5.0), 0.0).is_some());
    assert!(eye_under_water(&view, vec3f(0.5, surface + 0.1, 5.0), 0.0).is_none());
    assert!(eye_under_water(&view, vec3f(-1.9, 0.0, 3.1), 0.0).is_none(), "a dry cell inside the box is no water");
    let mut pulses = WaterPulses::default();
    let crest = WaterPulse::ripple(0.5, 5.0, 0.0, 1.0, 0.2, [0.0; 2], 0);
    pulses.push(crest);
    let eye = vec3f(0.5, surface + 0.1, 5.0);
    assert!(water::eye_under_surface(&view, eye, 0.0, Some(&pulses)).is_some());
    assert!(water::eye_under_surface(&view, eye, -0.01, Some(&pulses)).is_none());
    assert!(water::eye_under_surface(&view, vec3f(0.5, surface - 0.55, 5.0), 0.0, Some(&pulses)).is_none(), "below the bed");
    let decl = sierra_decl();
    for expr in [
        "let f = clamp((p - self.sierra_grid.xy) / self.sierra_grid.z - vec2(0.5, 0.5), vec2(0.0, 0.0), n - vec2(1.0, 1.0))",
        "let i = min(floor(f.x), n.x - 2.0)",
        "let o = j + block * n.y",
        "let wet = smoothstep(0.0, 0.18, a.w)",
        "let rough = b.z + (0.58 * b.y + 0.48 * b.x) * intensity",
        "let froude2 = speed * speed / (9.81 * max(a.w, 0.18))",
        "let rapid = clamp(0.39 * min(0.36 * froude2, 1.0) + rough, 0.0, 1.0) * wet",
        "let stand = clamp((0.10 * b.x - 0.045 * b.y) * intensity + rapid * 0.072 * b.w, 0.0 - 0.21, 0.32) * wet",
        "base = fa.x + stand",
        "flow = vec4(fd.xy + self.sierra_current.xy, fd.z, base)",
        "wet = smoothstep(0.02, 0.04, field.w)",
        "if self.sierra_ctl.y > 0.5 && colour.w <= 0.0 { discard() }",
    ] {
        assert!(decl.contains(expr), "Sierra shader lost the field expression: {expr}");
    }
}

/// Plain water keeps the mode off, and a lake (no field) turns it on
/// without one, its look clamped into range.
#[test]
fn sierra_uniforms_are_off_for_plain_water_and_clamped_for_sierra() {
    let plain = sierra_uniforms(&test_volume(), [4, 2]);
    assert_eq!(plain.ctl[0], 0.0);
    assert_eq!(plain.pulse, [0.0; 4]);
    let look = SierraLook { clarity: 9.0, wind: -1.0, polar: true, caustics: 0.5, foam: 1.5, ..SierraLook::default() };
    let lake = sierra_uniforms(&sierra_volume(None, look), [4, 2]);
    assert_eq!(lake.ctl, [1.0, 0.0, 1.0, 1.0]);
    assert_eq!(lake.look, [SierraLook::CLARITY.1, SierraLook::WIND.0, 1.5, 0.5]);
    assert_eq!(lake.pulse, [4.0, 2.0, 0.0, 0.0]);
}

/// The shader's `sierra_pulse_term`, transcribed over the packet's three
/// texels.
fn shader_pulse(t3: &[f32], x: f32, z: f32, t: f32) -> [f32; 4] {
    let (a, b, c) = (&t3[0..4], &t3[4..8], &t3[8..12]);
    let age = t - a[2];
    if a[3] <= 0.0 || age < 0.0 {
        return [0.0; 4];
    }
    let life = c[2].max(0.05);
    let d = [x - (a[0] + c[0] * age), z - (a[1] + c[1] * age)];
    let r = (d[0] * d[0] + d[1] * d[1]).sqrt();
    let ring = b[2] * age;
    let width = b[3] * (1.0 + 0.25 * age);
    let u = (r - ring) / width;
    let mut foam = 0.0;
    if c[3] > 0.0 {
        let fr = r / (b[3] * 0.6 + 0.35 * age);
        if fr < 3.0 {
            foam = c[3] * (-age / (0.8 * life)).exp() * (-fr * fr).exp();
        }
    }
    if u * u >= 9.0 {
        return [0.0, 0.0, 0.0, foam];
    }
    let amp = a[3] * (-age / life).exp() * (b[3] / (b[3] + ring)).sqrt() * (-u * u).exp();
    let ph = b[0] * r - b[1] * age;
    let (sn, cs) = ph.sin_cos();
    let g = if r > 0.0001 { amp * (-b[0] * sn - 2.0 * u / width * cs) / r } else { 0.0 };
    [amp * cs, d[0] * g, d[1] * g, foam]
}

/// Wakes and splashes: regrouped per volume in the sim's slot order, each
/// packet's twelve numbers in the documented texel layout, and the shader's
/// packet term over them equal to `WaterPulse::eval`.
#[test]
fn sierra_pulses_pack_per_volume_and_match_the_sim() {
    let mut ring = WaterPulses::default();
    let wake = WaterPulse::wake(1.0, 2.0, 0.5, 0.12, [0.0, -6.0], [0.3, -1.0], 0.6, 1);
    let splash = WaterPulse::ripple(-3.0, 4.0, 0.25, 1.5, 0.4, [0.2, 0.0], 0);
    let other = WaterPulse::ripple(5.0, 5.0, 0.75, 2.0, 0.3, [0.0, 0.0], 1);
    ring.push(wake);
    ring.push(splash);
    ring.push(other);
    let mut out = vec![1.0f32; PULSE_TEXELS * makepad_scene::PULSE_CAP * 4];
    let mut ranges = Vec::new();
    pack_pulses(&ring, 3, &mut out, &mut ranges);
    assert_eq!(ranges, vec![[0, 1], [1, 2], [3, 0]]);
    assert_eq!(&out[0..12], &splash.texels());
    assert_eq!(&out[12..24], &wake.texels());
    assert_eq!(&out[24..36], &other.texels());
    assert!(out[36..].iter().all(|v| *v == 0.0), "unused rows are cleared");
    assert_eq!(wake.texels(), [
        wake.x, wake.z, wake.t0, wake.amp, wake.k, wake.omega, wake.ring, wake.width,
        wake.drift_x, wake.drift_z, wake.life, wake.foam,
    ]);
    for p in [wake, splash] {
        for (x, z, t) in [(1.4, 1.1, 1.3), (0.2, 2.6, 2.0), (-2.2, 4.4, 1.0), (-3.0, 4.0, 0.25), (9.0, 9.0, 1.0)] {
            let cpu = p.eval(x, z, t);
            let gpu = shader_pulse(&p.texels(), x, z, t);
            let want = [cpu.height, cpu.slope_x, cpu.slope_z, cpu.foam];
            for k in 0..4 {
                assert!((gpu[k] - want[k]).abs() < 1.0e-4, "({x}, {z}, {t}) term {k}: gpu {} cpu {}", gpu[k], want[k]);
            }
        }
    }
    let decl = sierra_decl();
    for expr in [
        "let d = p - (a.xy + c.xy * age)",
        "let ring = b.z * age",
        "let width = b.w * (1.0 + 0.25 * age)",
        "if u * u >= 9.0 { return vec4(0.0, 0.0, 0.0, foam) }",
        "let amp = a.w * exp(0.0 - age / life) * sqrt(b.w / (b.w + ring)) * exp(0.0 - u * u)",
        "let ph = b.x * r - b.y * age",
        "g = d * (amp * (0.0 - b.x * sn - 2.0 * u / width * cs) / r)",
        "foam = c.w * exp(0.0 - age / (0.8 * life)) * exp(0.0 - fr * fr)",
        "let wake = self.sierra_pulses_at(xz, t, spacing)",
        "let end = row + self.sierra_pulse.y",
        "while row < end",
    ] {
        assert!(decl.contains(expr), "Sierra shader lost the pulse expression: {expr}");
    }
}

/// The pixel stage's optics are the CPU's: exact Fresnel at n = 1.333 with
/// the polarising filter, and the three-band column transmittance.
#[test]
fn sierra_optics_match_the_cpu_twins() {
    let inv = 1.0 / (WATER_IOR * WATER_IOR);
    assert!((1.0 - inv - 0.43722).abs() < 1.0e-5 && (inv - 0.56278).abs() < 1.0e-5);
    let shader_fresnel = |ndv: f32, s2: Option<f32>| {
        let ct = (0.43722 + 0.56278 * ndv * ndv).sqrt();
        let rs = (ndv - 1.333 * ct) / (ndv + 1.333 * ct);
        let rp = (ct - 1.333 * ndv) / (ct + 1.333 * ndv);
        let fr = 0.5 * (rs * rs + rp * rp);
        match s2 {
            Some(s2) => fr + ((rp * rp + (rs * rs - rp * rp) * s2) - fr) * 0.94,
            None => fr,
        }
    };
    for ndv in [0.02f32, 0.2, 0.6, 1.0] {
        for s2 in [None, Some(0.0), Some(0.4), Some(1.0)] {
            assert!((shader_fresnel(ndv, s2) - reflectance(ndv, s2)).abs() < 1.0e-5, "ndv {ndv} s2 {s2:?}");
        }
    }
    let decl = sierra_decl();
    for expr in [
        "let ct = sqrt(0.43722 + 0.56278 * ndv * ndv)",
        "let rs = (ndv - 1.333 * ct) / (ndv + 1.333 * ct)",
        "let rp = (ct - 1.333 * ndv) / (ct + 1.333 * ndv)",
        "let an = vec3(0.0, 1.0, 0.0) - v * v.y",
        "let sd = cross(v, n)",
        "fr = fr + (mix(rp * rp, rs * rs, s2) - fr) * 0.94",
        "let ray = n * (ndv / 1.333 - ct) - v / 1.333",
        "let path = depth / max(0.0 - ray.y, 0.25)",
        "let loss = 0.22 * path + 0.03 * depth",
        "let tau = vec3(0.298, 0.058, 0.044) * (path + down) + vec3(loss, loss, loss)",
        "let trans = exp((vec3(0.0, 0.0, 0.0) - tau) / clarity)",
        "let through = trans * (factor * (1.0 - fr))",
        "if raw <= clip.z / clip.w || raw >= 1.0 { return fallback }",
        "if offset.y >= (self.v_wp.y - self.water_eye.y) * h.w { return fallback }",
        "let bed_rgb = max(bed - haze, vec3(0.0, 0.0, 0.0)) * (1.0 + boost * vis)",
        "surface + reflected + bed_rgb * through",
        "through * (1.0 - dens), bed, caustic",
    ] {
        assert!(decl.contains(expr), "Sierra shader lost the optics expression: {expr}");
    }
    let (path, down, depth, clarity) = (2.3f32, 1.7f32, 1.4f32, 0.8f32);
    let cpu = makepad_scene::water::lake_transmittance(path, down, depth, clarity);
    for (k, a) in [0.298f32, 0.058, 0.044].iter().enumerate() {
        let tau = a * (path + down) + 0.22 * path + 0.03 * depth;
        assert!(((-tau / clarity).exp() - cpu[k]).abs() < 1.0e-5, "band {k}");
    }
    assert!((makepad_scene::water::refracted_path(depth, 0.5) - depth / (0.43722f32 + 0.56278 * 0.25).sqrt()).abs() < 1.0e-5);
}
