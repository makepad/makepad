use super::*;

fn bounds(span: f32) -> (Vec3f, Vec3f) {
    (vec3f(0.0, 0.0, 0.0), vec3f(span, span * 0.5, span))
}

#[test]
fn a_prop_casts_and_a_level_does_not() {
    // A fence, a shed, a kit building: all well under the span.
    for span in [1.0, 4.0, 20.0, 39.9] {
        let (lo, hi) = bounds(span);
        assert!(
            casts_as_caster_only(None, false, lo, hi),
            "a {span} m prop must still cast"
        );
    }
    // A Doom/Duke map arrives as one static hundreds of metres across.
    for span in [40.1, 200.0, 4000.0] {
        let (lo, hi) = bounds(span);
        assert!(
            !casts_as_caster_only(None, false, lo, hi),
            "a {span} m level must not shadow its own interior"
        );
    }
    // A prop's footprint joins the baked ground light field, padded so the
    // shadow it casts beside it lands inside.
    use super::lights::{ground_field_window, GROUND_FIELD_MAX_SPAN};
    let (lo, hi) = bounds(4.0);
    assert_eq!(ground_field_window([(lo, hi)]), Some((-6.0, -6.0, 16.0, 16.0)));
    assert_eq!(ground_field_window(std::iter::empty()), None);
    // Statics spread past the field's span: it centres on the bulk of their
    // footprint (a town), not on the low corner a lone prop far off sets.
    let town = (vec3f(0.0, 0.0, 0.0), vec3f(100.0, 5.0, 100.0));
    let lone = (vec3f(-900.0, 0.0, 0.0), vec3f(-899.0, 1.0, 1.0));
    let (x0, z0, span, full) = ground_field_window([lone, town]).unwrap();
    assert_eq!(span, GROUND_FIELD_MAX_SPAN);
    assert!(full > span, "the cap bit: {full}");
    assert!(x0 <= 0.0 && x0 + span >= 100.0, "the town stays inside along x: {x0}");
    assert!(z0 <= 0.0 && z0 + span >= 100.0, "and along z: {z0}");
}

#[test]
fn a_prelit_model_never_casts() {
    let (lo, hi) = bounds(3.0);
    assert!(!casts_as_caster_only(None, true, lo, hi));
}

/// The host's answer beats the heuristic in both directions.
#[test]
fn an_explicit_answer_wins() {
    let (big_lo, big_hi) = bounds(500.0);
    let (small_lo, small_hi) = bounds(2.0);
    assert!(casts_as_caster_only(Some(true), false, big_lo, big_hi));
    assert!(casts_as_caster_only(Some(true), true, big_lo, big_hi));
    assert!(!casts_as_caster_only(Some(false), false, small_lo, small_hi));
}

#[test]
fn a_known_solid_casts_above_the_fallback_span() {
    let (lo, hi) = bounds(CASTER_ONLY_MAX_SPAN + 1.0);
    assert!(!casts_as_caster_only(None, false, lo, hi));

    let mut renderer = Renderer::default();
    let id = "gen/surface/solid";
    renderer.set_model_casts_shadow(id, true);
    assert!(casts_as_caster_only(
        renderer.model_casts_shadow.get(id).copied(),
        false,
        lo,
        hi,
    ));
}

/// Setting it re-kicks the bake, and setting the same answer twice does
/// not — the bake is expensive and the signature is what gates it.
#[test]
fn changing_the_answer_re_kicks_the_bake() {
    let mut renderer = Renderer::default();
    let rev = renderer.models_rev;
    renderer.set_model_casts_shadow("unused", true);
    assert_eq!(renderer.models_rev, rev);
    let mut placed = ModelInstance::on_body("maps/e1m1".into(), bounds(1.0), 1.0, 1.0, &Mat4f::identity());
    placed.dynamic = false;
    renderer.set_models(vec![placed]);
    let signature = renderer.placed_scene_signature;
    let rev = renderer.models_rev;
    renderer.set_model_casts_shadow("maps/e1m1", false);
    assert_eq!(renderer.placed_scene_signature, signature);
    assert_eq!(renderer.models_rev, rev.wrapping_add(1));

    renderer.set_model_casts_shadow("maps/e1m1", false);
    assert_eq!(renderer.placed_scene_signature, signature, "no needless re-kick");
    assert_eq!(renderer.models_rev, rev.wrapping_add(1));
}

/// The tier moves the cascades' stand-in switch with the visible one: the
/// baker holds the one impostor scale both read.
#[test]
fn the_graphics_tier_reaches_the_shadow_stand_in_switch() {
    use crate::quality_tier::GraphicsTier;
    let mut renderer = Renderer::default();
    for tier in [GraphicsTier::Low, GraphicsTier::Ultra, GraphicsTier::High] {
        renderer.set_graphics_tier(tier);
        assert_eq!(renderer.gpu_baker.impostor_scale(), tier.budget().impostor_scale, "{tier:?}");
    }
}

#[test]
fn the_ground_field_counts_a_partitioned_model_once_at_its_full_extent() {
    use crate::model::tests::{rooms_and_door_glb, Door};
    use crate::gpu_lightmap::BakeTrigger;
    let mut cx = Cx::new(Box::new(|_, _| {}));
    let mut r = Renderer::default();
    let model = StaticModel::parse_glb(&rooms_and_door_glb(Door::Plain)).unwrap();
    let mut upload = r.upload_static_preview(&mut cx, PreparedStaticPreview::prepare(model).unwrap());
    let offset = vec3f(120.0, 0.0, 0.0);
    let (a, b) = bounds(4.0);
    upload.min = a;
    upload.max = b + offset;
    upload.material.cluster_bounds = Some((a, b));
    let mut other = upload.material.clone();
    other.cluster_bounds = Some((a + offset, b + offset));
    let geometry = std::rc::Rc::new(Geometry::new(&mut cx));
    let ids = [upload.geometry.geometry_id(), geometry.geometry_id()];
    upload.extra_draws = vec![(geometry, upload.texture.clone(), upload.detail.clone(), [1.0; 2], other)];
    r.install_uploaded_static("split", upload);
    r.set_model_casts_shadow("split", true);
    let mut copy = ModelInstance::on_body_authored("split".into(), 1.0, Vec3f::default(), &Mat4f::identity());
    copy.dynamic = false;
    copy.transform = Mat4f::identity();
    r.set_models(vec![copy]);
    assert_eq!(r.csm_static_casters.iter().map(|m| (m.min, m.max)).collect::<Vec<_>>(), [(a, b), (a + offset, b + offset)]);
    let job = r.lightmap_bake_job(&World::default(), &SunLight::default(), BakeTrigger::FirstBake).unwrap();
    let rect = job.terrain_world.unwrap();
    assert!(rect.x <= a.x && rect.x + rect.z >= b.x + offset.x);
    assert_eq!(job.casters_only.iter().map(|m| m.geometry).collect::<Vec<_>>(), ids);
}

#[test]
fn changing_a_plate_updates_only_its_number_in_the_shadow_registry() {
    use crate::model::tests::{rooms_and_door_glb, Door};
    use crate::material_surface::MsdfText;
    let mut cx = Cx::new(Box::new(|_, _| {}));
    let mut r = Renderer::default();
    let model = StaticModel::parse_glb(&rooms_and_door_glb(Door::Plain)).unwrap();
    let upload = r.upload_static_preview(&mut cx, PreparedStaticPreview::prepare(model).unwrap());
    r.install_uploaded_static("sign", upload);
    r.set_model_casts_shadow("sign", true);
    let mut copy = ModelInstance::on_body_authored("sign".into(), 1.0, Vec3f::default(), &Mat4f::identity());
    copy.dynamic = false;
    let mut other = copy.clone();
    other.transform.v[12] = 3.0;
    r.set_models(vec![copy, other]);
    let idx = |x| r.csm_static_casters.iter().position(|m| m.transform.v[12] == x).unwrap();
    let (a, b) = (idx(0.0), idx(3.0));
    let digits = MsdfText { fill: [1.0; 4], border: [0.0; 4], border_width: 0.0, range: 3.0, plate_cells: Some([1.0; 4]) };
    for index in [a, b] { r.csm_static_casters[index].msdf = Some((digits, 1.0, 0.0)); }
    let before = r.bake_models_revision();
    r.rebuild_models(|copies| copies[1].color_adjust.w = -213.0);
    assert_eq!(r.bake_models_revision(), before);
    assert_eq!(r.csm_static_casters[a].msdf.unwrap().2, 0.0);
    assert_eq!(r.csm_static_casters[b].msdf.unwrap().2, -213.0);
}
