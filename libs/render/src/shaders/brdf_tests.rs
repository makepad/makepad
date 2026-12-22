//! The scene BRDF's energy (`shaders/brdf.rs` `SceneBrdf`), checked on a CPU
//! twin of its terms whose expressions are pinned in the shader source.

/// The terms as `SceneBrdf` evaluates them, for one channel.
fn env_dfg(rough: f32, ndv: f32) -> [f32; 2] {
    let r = [1.0 - rough, 0.0425 - 0.0275 * rough, 1.04 - 0.572 * rough, 0.022 * rough - 0.04];
    let a004 = (r[0] * r[0]).min((-9.28 * ndv).exp2()) * r[0] + r[1];
    [(-1.04 * a004 + r[2]).max(0.0), (1.04 * a004 + r[3]).max(0.0)]
}
fn multiscatter(f0: f32, dfg: [f32; 2]) -> f32 {
    let ess = (dfg[0] + dfg[1]).max(0.001);
    let favg = f0 + (1.0 - f0) / 21.0;
    1.0 + favg * ((1.0 - ess) / ess)
}
fn multi_bounce_ao(ao: f32, albedo: f32) -> f32 {
    let x = ao.clamp(0.0, 1.0);
    let (a, b, c) = (albedo * 2.0404 - 0.3324, 0.6417 - albedo * 4.7951, albedo * 2.7552 + 0.6903);
    (((a * x + b) * x + c) * x).clamp(x, 1.0)
}
fn spec_occlusion(ndv: f32, ao: f32, rough: f32, horizon_cos: f32) -> f32 {
    let lagarde = ((ndv + ao).powf((-16.0 * rough - 1.0).exp2()) - 1.0 + ao).clamp(0.0, 1.0);
    let horizon = (1.0 + 1.3 * horizon_cos).clamp(0.0, 1.0);
    lagarde * horizon * horizon
}
fn grid() -> impl Iterator<Item = (f32, f32)> {
    (0..=20).flat_map(|i| (1..=20).map(move |j| (i as f32 / 20.0, j as f32 / 20.0)))
}

#[test]
fn the_scene_brdf_is_the_one_these_tests_check() {
    let src = crate::shaders::SHADER_SOURCE;
    for expr in [
        "let r = vec4(-1.0, -0.0275, -0.572, 0.022) * rough + vec4(1.0, 0.0425, 1.04, -0.04)",
        "let a004 = min(r.x * r.x, exp2(-9.28 * ndv)) * r.x + r.y",
        "return max(vec2(-1.04, 1.04) * a004 + r.zw, vec2(0.0, 0.0))",
        "let favg = f0 + (vec3(1.0, 1.0, 1.0) - f0) * (1.0 / 21.0)",
        "return vec3(1.0, 1.0, 1.0) + favg * ((1.0 - ess) / ess)",
        "let a = albedo * 2.0404 - vec3(0.3324, 0.3324, 0.3324)",
        "let b = vec3(0.6417, 0.6417, 0.6417) - albedo * 4.7951",
        "let c = albedo * 2.7552 + vec3(0.6903, 0.6903, 0.6903)",
        "return clamp(((a * x + b) * x + c) * x, vec3(x, x, x), vec3(1.0, 1.0, 1.0))",
        "let lagarde = clamp(pow(ndv + ao, exp2(-16.0 * rough - 1.0)) - 1.0 + ao, 0.0, 1.0)",
        // The lit lanes split the ambient between the lobes with these terms.
        "let kd_env = vec3(1.0, 1.0, 1.0) - clamp(f_env * ms, vec3(0.0, 0.0, 0.0), vec3(1.0, 1.0, 1.0))",
        "let amb_spec = env * (f_env * ms) * (spec_vis * spec_occ)",
    ] {
        assert!(src.contains(expr), "the scene BRDF lost: {expr}");
    }
}

/// Integrate D(h) (n.h) over the hemisphere. Subdivide by slope
/// rather than angle so even a polished lobe samples its narrow peak.
#[test]
fn the_solar_disc_broadens_the_peak_without_removing_light() {
    let source = crate::shaders::SHADER_SOURCE;
    assert!(source.contains("let a2 = a * a + 0.00000541"));
    assert!(source.contains("return (a2 / den) / (3.14159265 * den)"));
    assert!(source.contains("let p = self.v_paint.xyz * 316.0"));
    assert!(source.contains("let sheet = self.sheet_response()"));
    for r in [0.0_f64, 0.045, 0.08, 0.18, 0.3, 0.65, 1.0] {
        let a2 = r.powi(4) + 0.00000541;
        let mut energy = 0.0;
        let mut edge = 0.0;
        // x = sin^2(theta). Its differential absorbs the cosine and
        // the spherical area element, leaving pi times the distribution.
        for i in 1..=1024 {
            let x = (f64::from(i) / 1024.0).powi(5);
            let mid = (x + edge) * 0.5;
            let den = mid + (1.0 - mid) * a2;
            energy += (x - edge) * (a2 / den) / den;
            edge = x;
        }
        assert!((energy - 1.0).abs() < 0.0005, "roughness {r} integrated to {energy}");
    }
}

/// A white furnace: a uniform environment around a white body comes back
/// whole at every roughness and angle. A mirror metal reflects all of it,
/// and a dielectric's specular plus its Fresnel-conserved diffuse sum to it.
#[test]
fn a_white_furnace_comes_back_whole_at_every_roughness() {
    for (rough, ndv) in grid() {
        let dfg = env_dfg(rough, ndv);
        assert!(dfg[0] >= 0.0 && dfg[1] >= 0.0 && dfg[0] + dfg[1] <= 1.0 + 1e-3, "dfg {dfg:?} at rough {rough} ndv {ndv}");
        let mirror = (dfg[0] + dfg[1]) * multiscatter(1.0, dfg);
        assert!((mirror - 1.0).abs() < 1e-4, "a white metal reflects {mirror} at rough {rough} ndv {ndv}");
        for f0 in [0.0, 0.02, 0.04, 0.08, 0.5, 0.9] {
            let spec = (f0 * dfg[0] + dfg[1]) * multiscatter(f0, dfg);
            assert!((0.0..=1.0 + 1e-4).contains(&spec), "f0 {f0} reflects {spec} at rough {rough} ndv {ndv}");
            let total = spec + (1.0 - spec.clamp(0.0, 1.0));
            assert!((total - 1.0).abs() < 1e-4, "f0 {f0} returns {total} at rough {rough} ndv {ndv}");
        }
        // Multi-scattering only ever restores energy, most at full roughness.
        assert!(multiscatter(0.04, dfg) >= 1.0);
    }
    let smooth = multiscatter(1.0, env_dfg(0.0, 1.0));
    let rough = multiscatter(1.0, env_dfg(1.0, 1.0));
    assert!(smooth < 1.01 && rough > 1.5, "compensation {smooth} smooth, {rough} rough");
}

/// Multi-bounce AO: no occlusion stays one, full occlusion stays black, and
/// in between a brighter albedo keeps more of its crease, never less than
/// the plain visibility and never more than one.
#[test]
fn multi_bounce_ao_keeps_colour_in_creases_without_creating_light() {
    for albedo in [0.0, 0.2, 0.5, 0.8, 1.0] {
        assert_eq!(multi_bounce_ao(1.0, albedo), 1.0, "albedo {albedo}");
        assert_eq!(multi_bounce_ao(0.0, albedo), 0.0, "albedo {albedo}");
        let mut last = 0.0;
        for i in 0..=50 {
            let ao = i as f32 / 50.0;
            let v = multi_bounce_ao(ao, albedo);
            assert!(v >= ao && v <= 1.0 && v >= last, "albedo {albedo} ao {ao}: {v}");
            last = v;
        }
    }
    for i in 1..50 {
        let ao = i as f32 / 50.0;
        assert!(multi_bounce_ao(ao, 0.9) > multi_bounce_ao(ao, 0.1), "a bright crease keeps more at ao {ao}");
    }
    assert!((multi_bounce_ao(0.5, 0.0) - 0.5).abs() < 1e-6, "a black crease bounces nothing");
}

/// Specular occlusion: an open surface reflecting along its bent normal
/// keeps all of its reflection; one whose reflection dives under the open
/// cone's horizon keeps none.
#[test]
fn specular_occlusion_spares_the_open_and_closes_the_crease() {
    for (rough, ndv) in grid() {
        assert_eq!(spec_occlusion(ndv, 1.0, rough, 1.0), 1.0, "rough {rough} ndv {ndv}");
        assert_eq!(spec_occlusion(ndv, 1.0, rough, -0.8), 0.0, "rough {rough} ndv {ndv}");
        assert!(spec_occlusion(ndv, 0.3, rough, 1.0) <= spec_occlusion(ndv, 0.6, rough, 1.0));
    }
}
