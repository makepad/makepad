use super::*;
use crate::planar_mirror::{MirrorKind, MirrorRecord};
use crate::quality_tier::GraphicsTier;
use makepad_scene::{SeaLook, WaterView};

/// A calm pond in front of an eye 2 m above it.
fn pond() -> World {
    let pond = WaterSurface {
        min: vec3f(-20.0, -2.0, -30.0), max: vec3f(20.0, 0.0, 6.0), current: Vec3f::default(), waves: Vec::new(),
        color: Vec4f::default(), entity: 0, draw_sheet: true, look: SeaLook::default(), unbounded: false, mesh: None, sierra: None,
    };
    let mut world = World::default();
    world.water = Some(std::sync::Arc::new(WaterView { rev: 1, volumes: vec![pond], bed: None }));
    world
}

fn looking_from(eye: Vec3f) -> SceneState3D {
    SceneState3D {
        view: Mat4f::look_at(eye, vec3f(eye.x, 0.0, -6.0), vec3f(0.0, 1.0, 0.0)),
        projection: Mat4f::perspective(60.0, 1.5, 0.1, 200.0),
        camera_pos: eye,
        ..Default::default()
    }
}

#[test]
fn submerged_and_dry_views_share_slab_rows_but_bind_their_own_fog() {
    let mut cx = super::variants::tests::shader_cx();
    let mut renderer = Renderer::default();
    renderer.set_hdr_output(true);
    let mut world = pond();
    let submerged = 0.6 / world.water.as_ref().unwrap().volumes[0].look.clarity.max(0.5);
    for id in 1..=2 {
        world.push_entity(Entity {
            id, kind: BodyKind::Static, shape: Shape::Box, alpha_primitive: id == 2,
            pos: vec3f(0.0, 0.0, -6.0), half: Vec3f::all(0.5),
            color: vec4(0.5, 0.6, 0.7, 1.0), ..Default::default()
        }).unwrap();
    }
    let (mut sky, mut cube, mut alpha) = cx.with_vm(|vm| (
        DrawSceneSky::script_new_with_default(vm),
        DrawSceneCube::script_new_with_default(vm),
        DrawSceneAlpha::script_new_with_default(vm),
    ));
    cube.cube.draw_vars.ensure_compiled(&mut cx);
    alpha.cube.cube.draw_vars.ensure_compiled(&mut cx);
    let mut draws = SceneDraws {
        sky: &mut sky, sky_analytic: None, cube: Some(&mut cube), alpha: Some(&mut alpha),
        terrain: None, shadow: None, firework: None, flare: None, shadow_sdf: None, water: None,
        screen: None, screen_instances: &[], view_model: None,
    };
    let pass = DrawPass::new(&mut cx);
    pass.set_size(&mut cx, dvec2(96.0, 64.0));
    let mut list = DrawList::new(&mut cx);
    let event = DrawEvent::default();
    let mut first = None;
    for (height, expected) in [(2.0, 0.0), (-1.0, submerged), (2.0, 0.0)] {
        let state = looking_from(vec3f(0.0, height, 4.0));
        let mut draw = CxDraw::new(&mut cx, &event);
        draw.begin_pass(&pass, Some(1.0));
        renderer.draw_scene(&mut Cx3d::new(&mut draw), &mut list, &mut draws, &world, state);
        draw.end_pass(&pass);
        assert_eq!(draws.cube.as_ref().unwrap().fog_density, expected);
        assert_eq!(draws.alpha.as_ref().unwrap().cube.fog_density, expected);
        let mut ids = Vec::new();
        let items = &draw.draw_lists[list.id()].draw_items;
        for child in (0..items.len()).filter_map(|i| items[i].sub_list()) {
            let children = &draw.draw_lists[child].draw_items;
            for i in 0..children.len() {
                let Some(rows) = &children[i].retained_instances else { continue };
                let call = children[i].draw_call().unwrap();
                let layout = &draw.draw_shaders[call.draw_shader_id.index].mapping;
                let instance = layout.instances.find(live_id!(fog_density)).unwrap().offset;
                let eye = layout.dyn_uniforms.find(live_id!(fog_eye)).unwrap().offset;
                assert_eq!(rows.data()[instance], -1.0);
                assert_eq!(call.dyn_uniforms[eye + 3], expected);
                ids.push(rows.id());
            }
        }
        assert_eq!(ids.len(), 2, "one opaque and one blended publication");
        assert_eq!(first.get_or_insert_with(|| ids.clone()), &ids);
    }

    // An auxiliary map can have the same revisions in a different world.
    // Replacing the slabs must not drop the scene's still-recorded children.
    let publications = |cx: &Cx, list: &DrawList| {
        let items = &cx.draw_lists[list.id()].draw_items;
        (0..items.len()).filter_map(|i| items[i].sub_list()).filter_map(|child| {
            assert!(!cx.draw_lists.is_id_freed(child));
            let items = &cx.draw_lists[child].draw_items;
            (0..items.len()).find_map(|i| items[i].retained_instances.as_ref().map(|r| (child, r.id())))
        }).collect::<Vec<_>>()
    };
    let scene = publications(&cx, &list);
    assert_eq!(scene.len(), 2);
    world.content_generation += 1;
    world.entities[0].pos.x += 0.5;
    let mut aux = DrawList::new(&mut cx);
    let mut draw = CxDraw::new(&mut cx, &event);
    draw.begin_pass(&pass, Some(1.0));
    let state = looking_from(vec3f(0.0, 2.0, 4.0));
    let stats = renderer.draw_scene_aux(&mut Cx3d::new(&mut draw), &mut aux, &mut draws, &world, state, None);
    draw.end_pass(&pass);
    assert_eq!(stats.slab_rebuilds, 1);
    let other = publications(draw.cx, &aux);
    assert_eq!(other.len(), 2);
    assert!(other.iter().all(|(_, id)| !scene.iter().any(|(_, prev)| prev == id)));
    assert_eq!(publications(draw.cx, &list), scene);

    draw.begin_pass(&pass, Some(1.0));
    renderer.draw_scene(&mut Cx3d::new(&mut draw), &mut list, &mut draws, &world, state);
    draw.end_pass(&pass);
    assert!(scene.iter().all(|(child, _)| draw.draw_lists.is_id_freed(*child)));
    assert_eq!(publications(draw.cx, &aux), other);
}

#[test]
fn a_calm_pond_is_mirrored_on_high_drawn_once_while_still_and_released_on_medium() {
    let mut cx = super::variants::tests::shader_cx();
    let mut renderer = Renderer::default();
    renderer.set_hdr_output(true);
    renderer.planar_mirror.assume_float_targets = true;
    renderer.set_graphics_tier(GraphicsTier::High);
    let world = pond();
    let size = dvec2(96.0, 64.0);
    let host = DrawPass::new(&mut cx);
    host.set_size(&mut cx, size);
    let colour = Texture::new_with_format(&mut cx, TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true });
    let depth = Texture::new_with_format(&mut cx, TextureFormat::DepthD32Sampled { size: TextureSize::Auto, initial: true });
    host.add_color_texture(&mut cx, &colour, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 1.0)));
    host.set_depth_texture(&mut cx, &depth, DrawPassClearDepth::ClearWith(1.0));
    host.set_keep_camera_matrix(&mut cx, true);
    let mut scene_list = DrawList::new(&mut cx);
    let mut sky = cx.with_vm(|vm| DrawSceneSky::script_new_with_default(vm));
    let mut draws = SceneDraws {
        sky: &mut sky, sky_analytic: None, cube: None, alpha: None, terrain: None,
        shadow: None, firework: None, flare: None, shadow_sdf: None, water: None,
        screen: None, screen_instances: &[], view_model: None,
    };
    let event = DrawEvent::default();
    let mut frame = |renderer: &mut Renderer, cx: &mut Cx, state: SceneState3D| {
        let mirrored = renderer.prepare_planar_mirror(cx, &world, &state, size, 0);
        let mut draw = CxDraw::new(cx, &event);
        draw.begin_pass(&host, Some(1.0));
        renderer.draw_scene(&mut Cx3d::new(&mut draw), &mut scene_list, &mut draws, &world, state);
        let record = renderer.record_planar_mirror(&mut Cx3d::new(&mut draw), &mut draws, &world, &state, None);
        draw.end_pass(&host);
        (mirrored, record)
    };
    let still = looking_from(vec3f(0.0, 2.0, 8.0));
    let (mirrored, record) = frame(&mut renderer, &mut cx, still);
    assert!(mirrored && matches!(record, MirrorRecord::Drawn(_)), "the pond is mirrored and drawn");
    let plane = renderer.planar_mirror.sample.as_ref().unwrap().plane;
    assert_eq!((plane.kind, plane.y), (MirrorKind::Water(0), 0.0));
    let targets = renderer.planar_mirror.targets.as_ref().unwrap();
    let (pass, list) = (targets.pass.draw_pass_id(), targets.list.id());
    assert!(matches!(cx.passes[pass].parent, CxDrawPassParent::DrawPass(p) if p == host.draw_pass_id()), "painted before its view");
    assert_eq!(cx.passes[pass].color_textures[0].texture.texture_id(), targets.colour.texture_id());
    assert!(renderer.planar_mirror.water().is_none(), "nothing reads a picture before it painted");

    let redraw = cx.draw_lists[list].redraw_id;
    let (mirrored, record) = frame(&mut renderer, &mut cx, still);
    assert!(mirrored && matches!(record, MirrorRecord::Reused), "a still view reuses its picture");
    assert_eq!(cx.draw_lists[list].redraw_id, redraw, "and records nothing");

    let (_, record) = frame(&mut renderer, &mut cx, looking_from(vec3f(0.1, 2.0, 8.0)));
    assert!(matches!(record, MirrorRecord::Drawn(_)), "a step draws it again");
    assert_ne!(cx.draw_lists[list].redraw_id, redraw);

    let (mirrored, record) = frame(&mut renderer, &mut cx, looking_from(vec3f(0.0, -1.0, 8.0)));
    assert!(!mirrored && matches!(record, MirrorRecord::Off), "an eye under the plane has no mirror");
    assert!(matches!(cx.passes[pass].parent, CxDrawPassParent::None), "its pass is withdrawn");

    for tier in [GraphicsTier::Medium, GraphicsTier::Low] {
        renderer.set_graphics_tier(tier);
        let (mirrored, record) = frame(&mut renderer, &mut cx, still);
        assert!(!mirrored && matches!(record, MirrorRecord::Off), "{tier:?} has no mirror");
        assert!(renderer.planar_mirror.targets.is_none(), "{tier:?} holds no mirror targets");
    }
}
