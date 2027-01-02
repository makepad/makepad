use super::*;
use makepad_draw::makepad_platform::makepad_script::script_eval;

#[test]
fn fxaa_filters_the_sdr_composite_without_an_hdr_post_chain() {
    use makepad_render_graph::locked::{Subsystem, Usage};
    let mut cx = Cx::new(Box::new(|_, _| {}));
    let mut draw = cx.with_vm(|vm| {
        makepad_draw::script_mod(vm);
        vm.heap_mut().new_module(id!(prelude));
        script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw: mod.draw } });
        vm.heap_mut().new_module(id!(widgets));
        makepad_render_graph::script_mod(vm);
        makepad_render_graph::DrawSceneTexture::script_new_with_default(vm)
    });
    draw.draw_vars.ensure_compiled(&mut cx);
    assert!(draw.draw_vars.draw_shader_id.is_some());
    let mut renderer = Renderer::default();
    renderer.set_bloom(0.0);
    renderer.set_auto_exposure(false);
    renderer.set_grade(makepad_scene::ColorGrade { tilt: 0.5, ..Default::default() });
    for hdr in [false, true, false] {
        renderer.set_hdr_output(hdr);
        for enabled in [true, false] {
            renderer.set_fxaa(enabled);
            renderer.bind_composite(&cx, &mut draw, vec2(1280.0, 720.0));
            assert_eq!(draw.post.x, if hdr { 1.0 } else { 0.0 });
            assert_eq!(draw.post.z, if enabled { 1.0 } else { 0.0 });
            assert_eq!((draw.post.w, draw.post2.x), (0.0, 0.0));
            if !hdr { assert_eq!(draw.tilt.x, 0.0, "SDR needs no bloom texture"); }
            assert_eq!(draw.texel, vec2(1.0 / 1280.0, 1.0 / 720.0));
            assert_eq!(draw.draw_vars.options.alpha_blend, !hdr);
            let usage = if enabled { Usage::Stateless } else { Usage::Off };
            assert!(renderer.locked_time_usage().contains(&(Subsystem::Fxaa, usage)));
        }
    }
}

#[test]
fn a_second_camera_can_share_exposure_without_replacing_its_grade() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    let mut draw = cx.with_vm(|vm| makepad_render_graph::DrawSceneTexture::script_new(vm));
    let mut live = Renderer::default();
    live.set_hdr_output(true);
    live.hdr_exposure = 1.75;
    let mut camera = live.fork_scene_for_review();
    camera.hdr_exposure = 0.5;
    camera.set_grade(makepad_scene::ColorGrade {
        exposure_ev: -1., contrast: 1.25, saturation: 0.5, ..Default::default()
    });
    camera.bind_composite(&cx, &mut draw, vec2(640., 360.));
    assert_eq!(draw.post.y, 0.5);
    live.bind_live_exposure(&mut draw);
    assert_eq!(draw.post.y, 1.75);
    assert_eq!((draw.grade.x, draw.grade.y, draw.grade.w), (1.25, 0.5, 0.5));
    live.bind_live_look(&mut draw);
    assert_eq!((draw.grade.x, draw.grade.y, draw.grade.w), (1., 1., 1.));
    // A camera whose own renderer bound a temporal resolve keeps FXAA to the
    // resolve's young pixels under the shared exposure, or none with FXAA off.
    draw.post.z = 2.0;
    live.bind_live_exposure(&mut draw);
    assert_eq!(draw.post.z, 2.0);
    live.set_fxaa(false);
    live.bind_live_exposure(&mut draw);
    assert_eq!(draw.post.z, 0.0);
}

#[test]
fn temporal_aa_follows_the_mode_the_tier_and_the_output() {
    use crate::quality_tier::GraphicsTier;
    use makepad_render_graph::locked::{Subsystem, Usage};
    let mut cx = Cx::new(Box::new(|_, _| {}));
    let pass = DrawPass::new(&mut cx);
    let id = pass.draw_pass_id();
    let mut r = Renderer::default();
    assert!(!r.taa_live(&cx, id), "the display-space lane keeps no history");
    r.set_hdr_output(true);
    assert!(r.taa_live(&cx, id), "on by default above Low");
    r.set_graphics_tier(GraphicsTier::Low);
    assert!(!r.taa_live(&cx, id), "Low keeps FXAA alone");
    r.set_taa(crate::TaaSettings { mode: crate::TaaMode::On, ..Default::default() });
    assert!(r.taa_live(&cx, id), "asked for on any tier");
    r.set_graphics_tier(crate::quality_tier::GraphicsTier::High);
    r.set_taa(Default::default());
    r.set_fxaa(false);
    assert!(!r.taa_live(&cx, id), "no anti-aliasing asked for");
    r.set_fxaa(true);
    r.set_csm_fit_projection(Some(Mat4f::identity()));
    assert!(!r.taa_live(&cx, id), "a host that jitters its own camera");
    assert!(r.locked_time_usage().contains(&(Subsystem::Taa, Usage::Off)), "no history kept");
}

/// A frame whose resolve cannot record (its pipeline still builds) leaves
/// the next frame unjittered: the picture never shows an unresolved
/// sub-pixel offset, and still counts as settled.
#[test]
fn an_unresolved_frame_never_leaves_the_camera_jittered() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.with_vm(|vm| {
        makepad_draw::script_mod(vm);
        vm.heap_mut().new_module(id!(prelude));
        script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw: mod.draw } });
        vm.heap_mut().new_module(id!(widgets));
        crate::script_mod(vm);
    });
    let mut renderer = Renderer::default();
    renderer.set_hdr_output(true);
    let size = dvec2(64.0, 48.0);
    let world = World::new();
    let rig = crate::CameraRig { yaw: 0.3, pitch: -0.2, in_test: true, effects: Default::default() };
    let camera = crate::scene_state(&world, Rect { size, ..Default::default() }, 0.0, &rig).unwrap();
    let host = DrawPass::new(&mut cx);
    let scene = DrawPass::new(&mut cx);
    host.set_size(&mut cx, size);
    scene.set_size(&mut cx, size);
    let color = Texture::new_with_format(&mut cx, TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true });
    let depth = Texture::new_with_format(&mut cx, TextureFormat::DepthD32Sampled { size: TextureSize::Auto, initial: true });
    scene.add_color_texture(&mut cx, &color, Default::default());
    scene.set_depth_texture(&mut cx, &depth, DrawPassClearDepth::ClearWith(1.0));
    for frame in 0..3u64 {
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut cx = Cx2d::new(&mut draw);
        cx.begin_pass(&host, Some(1.0));
        cx.make_child_pass(&scene);
        cx.begin_pass(&scene, Some(1.0));
        assert!(renderer.taa_live(cx.cx, scene.draw_pass_id()));
        renderer.set_pass_camera(cx.cx, &scene, &camera);
        assert_eq!(renderer.taa_frame_index(), frame);
        assert_eq!(cx.cx.passes[scene.draw_pass_id()].pass_uniforms.camera_projection, camera.projection, "frame {frame}");
        cx.end_pass(&scene);
        renderer.run_post(&mut cx, size, &color, host.draw_pass_id());
        cx.end_pass(&host);
        assert!(!renderer.taa_active() && renderer.taa.output().is_none());
    }
    assert!(renderer.taa.settled());
}

#[test]
fn wet_floor_reflections_use_the_post_cameras_absolute_coordinates() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    let mut renderer = Renderer::default();
    renderer.set_hdr_output(true);
    renderer.set_camera_relative(true);
    renderer.set_graphics_tier(crate::quality_tier::GraphicsTier::High);
    renderer.set_ssr(crate::SsrSettings { strength: 1.0, ..Default::default() });
    renderer.set_weather(&makepad_scene::WeatherState { wetness: 1.0, ..Default::default() });
    renderer.planar_mirror.assume_float_targets = true;
    renderer.planar_mirror.ready = true;
    let eye = vec3f(4096.0, 2.0, 8.0);
    let camera = SceneState3D {
        view: Mat4f::look_at(eye, vec3f(eye.x, 0.0, -6.0), vec3f(0.0, 1.0, 0.0)),
        projection: Mat4f::perspective(60.0, 1.5, 0.1, 200.0),
        camera_pos: eye,
        ..Default::default()
    };
    assert_ne!(renderer.render_origin_for(eye), Vec3f::default());
    assert!(renderer.prepare_planar_mirror(&mut cx, &World::default(), &camera, dvec2(96.0, 64.0), 0));
    let world = renderer.planar_mirror.floor().unwrap();
    let sample = renderer.ssr.pass.mirror().unwrap();
    assert_eq!(sample.clip, world.clip);
    assert_eq!(sample.unclip, world.unclip);
}

#[test]
fn stock_reflections_and_fog_share_one_apply() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.with_vm(|vm| {
        makepad_draw::script_mod(vm);
        vm.heap_mut().new_module(id!(prelude));
        script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw: mod.draw } });
        vm.heap_mut().new_module(id!(widgets));
        crate::script_mod(vm);
    });
    let mut renderer = Renderer::default();
    renderer.set_hdr_output(true);
    renderer.set_camera_relative(true);
    renderer.set_ssr(crate::SsrSettings { strength: 1.0, ..Default::default() });
    renderer.set_volume_fog(makepad_scene::VolumeFog { density: 0.03, ..Default::default() });

    let size = dvec2(64.25, 48.25);
    let mut world = World::new();
    world.camera.target = vec3f(9000.0, 2.0, -3100.0);
    let rig = crate::CameraRig { yaw: 0.3, pitch: -0.2, in_test: true, effects: Default::default() };
    let camera = crate::scene_state(&world, Rect { size, ..Default::default() }, 0.0, &rig).unwrap();
    assert_ne!(renderer.render_origin_for(camera.camera_pos), Vec3f::default(), "exercise the snapped origin");

    let host = DrawPass::new(&mut cx);
    let scene = DrawPass::new(&mut cx);
    host.set_size(&mut cx, size);
    scene.set_size(&mut cx, size);
    let hdr = TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true };
    let color = Texture::new_with_format(&mut cx, hdr.clone());
    let surface = Texture::new_with_format(&mut cx, TextureFormat::RenderBGRAu8 { size: TextureSize::Auto, initial: true });
    let envspec = Texture::new_with_format(&mut cx, hdr);
    let depth = Texture::new_with_format(&mut cx, TextureFormat::DepthD32Sampled { size: TextureSize::Auto, initial: true });
    for tex in [&color, &surface, &envspec] { scene.add_color_texture(&mut cx, tex, Default::default()); }
    scene.set_depth_texture(&mut cx, &depth, DrawPassClearDepth::ClearWith(1.0));

    let event = DrawEvent::default();
    let mut draw = CxDraw::new(&mut cx, &event);
    let mut cx = Cx2d::new(&mut draw);
    cx.begin_pass(&host, Some(1.0));
    cx.make_child_pass(&scene);
    renderer.run_ssr(&mut cx, &scene, &depth, size);
    renderer.run_volume_fog(&mut cx, &scene, &depth, size);
    cx.begin_pass(&scene, Some(1.0));
    renderer.set_pass_camera(cx.cx, &scene, &camera);
    renderer.prepare_ssr_camera(scene.draw_pass_id(), camera.camera_pos);
    renderer.prepare_volume_fog_lighting(scene.draw_pass_id(), SunLight::default(), camera.camera_pos);
    cx.end_pass(&scene);
    let first = renderer.run_post(&mut cx, size, &color, host.draw_pass_id());
    if let Some(first) = first { scene.set_pass_parent(cx.cx, first); }
    cx.end_pass(&host);

    let counts = renderer.post_apply_counts();
    assert_eq!((counts.merged, counts.apart), (1, 0), "stock reflections and fog must share one apply: {}",
        counts.last_reason.unwrap_or("both effects did not record"));
    let fogged = renderer.volume_fog.pass.applied().unwrap().texture_id();
    let reflected = renderer.ssr.pass.applied().unwrap().texture_id();
    let apply = cx.passes.id_iter().find(|&id| matches!(cx.passes[id].color_textures.as_slice(),
        [fog, ssr] if fog.texture.texture_id() == fogged && ssr.texture.texture_id() == reflected))
        .expect("the merged pass must write fogged colour and reflection history together");
    assert_eq!(cx.get_pass_rect(apply, 1.0).unwrap().size, dvec2(65.0, 49.0), "round to the scene pixel grid");
}

/// The effects quality reaches every pass that spends it, keeps what the host asked, and gives it
/// all back at full.
#[test]
fn the_fx_quality_thins_the_hosts_effects_and_gives_them_back() {
    use crate::gpu_lightmap::GpuLightmapMode::{OnChange, Realtime};
    let mut r = Renderer::default();
    r.set_graphics_tier(crate::quality_tier::GraphicsTier::High);
    r.set_hdr_output(true);
    r.set_gpu_lightmap_mode(Realtime);
    r.set_vfx_pass(true);
    r.set_bloom(0.4);
    r.set_ssr(crate::ssr::SsrSettings { strength: 0.5, max_distance: 30.0 });
    r.set_volume_fog(makepad_scene::VolumeFog { density: 0.02, ..Default::default() });
    r.set_gi_settings(Some(Default::default()));
    let state = |r: &Renderer| (r.gpu_lightmap_mode(), r.vfx_in_pass(), r.bloom_share(), r.ssr.shown().strength,
        r.volume_fog.shown().density, r.gi_mode(), r.csm_config(), r.grass_pixels, r.gi_config());
    let full = state(&r);
    assert_eq!((full.0, full.1, full.2, full.3, full.4, full.5), (Realtime, true, 0.4, 0.5, 0.02, crate::GiMode::Fast));

    r.set_fx_quality(0.72);
    let mid = state(&r);
    assert_eq!((mid.0, mid.1), (Realtime, false));
    assert!(mid.3 > 0.0 && mid.3 < 0.5, "reflections fade while they run: {}", mid.3);
    r.set_fx_quality(0.4);
    assert_eq!((r.gpu_lightmap_mode(), r.gi_mode(), r.ssr.shown().active()), (OnChange, crate::GiMode::Off, false));
    assert!(r.volume_fog.shown().active() && r.volume_fog.shown().density < 0.02 && r.bloom_share() > 0.0);
    r.set_fx_quality(0.0);
    assert!(!r.volume_fog.shown().active() && r.bloom_share() == 0.0 && r.csm_config().far_range < full.6.far_range);
    assert_eq!(r.csm_config().tile_resolution, full.6.tile_resolution, "the cascades keep their target");
    assert_eq!(r.bloom(), 0.4, "the host's own share stands");
    r.set_gpu_lightmap_mode(crate::gpu_lightmap::GpuLightmapMode::Off);
    assert_eq!(r.gpu_lightmap_mode(), crate::gpu_lightmap::GpuLightmapMode::Off);
    r.set_gpu_lightmap_mode(Realtime);
    assert_eq!(r.gpu_lightmap_mode(), OnChange, "a host asking each frame does not undo the cut");
    r.set_fx_quality(1.0);
    assert_eq!(state(&r), full);
}

/// Dropping the attachments changes the scene pass's layout: no draw has a pipeline for it, and
/// the picture stands still until they compile.
#[test]
fn a_low_fx_quality_stops_reflections_but_keeps_their_attachments() {
    let cx = Cx::new(Box::new(|_, _| {}));
    let mut r = Renderer::default();
    r.set_hdr_output(true);
    r.set_ssr(crate::ssr::SsrSettings { strength: 0.5, max_distance: 30.0 });
    let attached = r.ssr_available(&cx);
    assert_eq!(attached, cx.gpu_info().mixed_output_passes);
    for step in 0..=20 {
        r.set_fx_quality(1.0 - step as f32 / 20.0);
        assert_eq!(r.ssr_available(&cx), attached, "FX {}", r.fx_budget().quality);
    }
    assert!(!r.ssr.shown().active(), "the trace itself stops");
    r.set_ssr(Default::default());
    assert!(!r.ssr_available(&cx), "a host that asks for none binds none");
}

/// Under settled lighting OnChange would bake a lightmap: the cascades stay per frame.
#[test]
fn a_settled_world_keeps_its_realtime_cascades_at_any_fx_quality() {
    use crate::gpu_lightmap::GpuLightmapMode::{OnChange, Realtime};
    let mut r = Renderer::default();
    r.set_gpu_lightmap_mode(Realtime);
    r.set_fx_quality(0.2);
    assert_eq!(r.gpu_lightmap_mode(), OnChange);
    r.apply_lighting(&makepad_scene::LightingConfig { mode: makepad_scene::LightingMode::Settled, ..Default::default() });
    assert_eq!(r.gpu_lightmap_mode(), Realtime);
    r.apply_lighting(&Default::default());
    assert_eq!(r.gpu_lightmap_mode(), OnChange);
}
