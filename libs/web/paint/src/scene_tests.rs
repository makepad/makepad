#![forbid(unsafe_code)]
//! The scene emitter, the scene rasterizer and the spatial evaluator against the full painter.

use super::*;
use std::collections::HashMap;
use crate::{
    build_display_list, flatten_scene, rasterize_display_list, rasterize_scene, FallbackOrder, FontFaceBytes, SceneHit,
    SceneIndex, SceneOverrides, SceneSpatial, ViewTransform,
};
use makepad_web_css::{BoxStyle, ComputedStyle, Direction, Display, Filter, LengthOrAuto, LengthPercentage, Overflow, Position};
use makepad_web_layout::{compute_layout, LayoutInputNode};
use makepad_web_types::{BorderRadii, Color, FixedTextMeasurer, Plane3DData};

const PLACEMENT: u64 = 7;
const RED: Color = Color::rgb(220, 30, 30);
const GREEN: Color = Color::rgb(30, 160, 60);
const BLUE: Color = Color::rgb(30, 60, 220);

fn catalog() -> Arc<ShaperCatalog> {
    ShaperCatalog::new(std::array::from_fn(|_| FontFaceBytes::empty("test")), FallbackOrder::BundledFirst)
}

fn el(id: u32, bs: BoxStyle, children: Vec<LayoutInputNode>) -> LayoutInputNode {
    LayoutInputNode::element(id, "div", ComputedStyle { box_style: bs, ..Default::default() }, children)
}

fn sized(w: f32, h: f32, color: Color) -> BoxStyle {
    BoxStyle { display: Display::Block, width: LengthOrAuto::px(w), height: LengthOrAuto::px(h), ..Default::default() }
        .with_paint(|g| g.background_color = color)
}

/// An absolutely positioned box at `(x, y)`.
fn placed(x: f32, y: f32, w: f32, h: f32, color: Color) -> BoxStyle {
    BoxStyle { position: Position::Absolute, ..sized(w, h, color) }.with_pos(|g| {
        g.inset.left = LengthOrAuto::px(x);
        g.inset.top = LengthOrAuto::px(y);
    })
}

fn translate(x: f32, y: f32) -> Vec<makepad_web_css::TransformOp> {
    vec![makepad_web_css::TransformOp::Translate(LengthPercentage::Px(x), LengthPercentage::Px(y))]
}

fn layout(root: &LayoutInputNode, w: f32, h: f32) -> PaintableTree {
    compute_layout(root, Size::new(w, h), &mut FixedTextMeasurer)
}

fn emit(emitter: &mut SceneEmitter, fonts: &ShaperCatalog, tree: &PaintableTree, damage: PaintDamage<'_>) -> SceneEmission {
    let index = PaintIndex::build(tree);
    assert_eq!(crate::stacking::build_scene_ops(tree, &index, None).0,
        crate::stacking::build_ops_with(tree, crate::stacking_order::StickyOps::All));
    emitter.emit(tree, tree.viewport, &SceneInputs {
        placement_id: PLACEMENT, dpi: 1.0, fonts, index: &index, resource_gen: &|_| 1, resource_rev: 0,
        wheel_listeners: &[], embedded_frames: &[], anim_tracks: &[], damage,
    })
}

fn pixels_of(scene: &Scene, fonts: &ShaperCatalog, live: &SceneOverrides) -> crate::RgbaFramebuffer {
    let index = SceneIndex::new(scene);
    rasterize_scene(&SceneSpatial::new(scene, &index, live), fonts, &Default::default())
}

/// A valid scene that draws the pixels of the painter's list for `tree`.
fn assert_draws_as_painted(scene: &Scene, fonts: &ShaperCatalog, tree: &PaintableTree) {
    scene.validate(PLACEMENT, &SceneLimits::DEFAULT).expect("the scene is valid");
    let ours = pixels_of(scene, fonts, &SceneOverrides::default());
    let theirs = rasterize_display_list(&build_display_list(tree, tree.viewport), &Default::default());
    assert_eq!((ours.width, ours.height), (theirs.width, theirs.height));
    let differing = ours.rgba.chunks(4).zip(theirs.rgba.chunks(4)).filter(|(a, b)| a != b).count();
    assert_eq!(differing, 0, "pixels differ from the painter's list");
}

/// Emits `tree` on top of the emitter's last scene and checks the three ways to the same
/// scene: the delta applied to the old one, the emitter's own, and one emitted from nothing.
fn step(emitter: &mut SceneEmitter, fonts: &ShaperCatalog, tree: &PaintableTree, damage: PaintDamage<'_>) -> SceneEmission {
    let old = emitter.scene().cloned().expect("a scene to build on");
    let out = emit(emitter, fonts, tree, damage);
    let applied = match &out.delta {
        Some(delta) => old.apply(PLACEMENT, delta, &SceneLimits::DEFAULT).expect("the delta applies"),
        None => Scene::clone(&old),
    };
    assert!(applied == *out.scene, "the delta does not lead to the emitted scene");
    assert_eq!(out.stats.stale, 0, "a kept block was stale");
    let whole = emit(&mut SceneEmitter::new(SceneLimits::DEFAULT), fonts, tree, PaintDamage::All).scene;
    let ink = |scene: &Scene| scene.blocks.iter().map(|b| (b.items.clone(), b.text.clone(), b.local_bounds)).collect::<Vec<_>>();
    assert!(ink(&applied) == ink(&whole), "the patched scene and a whole one hold different ink");
    assert_draws_as_painted(&applied, fonts, tree);
    out
}

fn verifying() -> SceneEmitter {
    let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
    emitter.set_verify(true);
    emitter
}

fn node_of(tree: &PaintableTree, id: u32) -> usize {
    tree.index_of(LayoutNodeId(id)).expect("the box is laid out")
}

/// The block whose items fill a rectangle with `color`.
fn block_filled(scene: &Scene, color: Color) -> &PaintBlock {
    scene.blocks.iter()
        .find(|b| b.items.iter().any(|item| matches!(item, DisplayItem::FillRect { color: c, .. } if *c == color)))
        .expect("a block painted with the colour")
}

fn assert_refresh(old: &Scene, new: &Scene, fonts: &ShaperCatalog) {
    use crate::scene_raster::{refresh_scene_properties, SceneRefresh};
    let (before, after) = (SceneIndex::new(old), SceneIndex::new(new));
    let live = SceneOverrides::default();
    let mut ranges = Vec::new();
    let mut list = crate::flatten_scene_with_blocks(&SceneSpatial::new(old, &before, &live), fonts, 0..old.blocks.len(),
        |at, items| ranges.push((items.start, at)));
    let spatial = SceneSpatial::new(new, &after, &live);
    let mut show: Vec<_> = (0..new.blocks.len()).collect();
    let mut opacity = Vec::new();
    assert_ne!(refresh_scene_properties(&spatial, show.iter().copied(), &old.blocks, &ranges, &mut list, &mut opacity), SceneRefresh::Rebuild);
    assert_eq!(list, flatten_scene(&spatial, fonts, None));
    let mut changed = old.blocks.to_vec();
    changed[0] = Arc::new((*changed[0]).clone());
    assert_eq!(refresh_scene_properties(&spatial, show.iter().copied(), &changed, &ranges, &mut list, &mut opacity), SceneRefresh::Rebuild);
    show.remove(0);
    assert_eq!(refresh_scene_properties(&spatial, show.iter().copied(), &old.blocks, &ranges, &mut list, &mut opacity), SceneRefresh::Rebuild);
}

fn transform_of<'s>(scene: &'s Scene, block: &PaintBlock) -> &'s TransformNode {
    let key = block.property.transform.expect("the block has a transform");
    scene.property_tree.transforms.iter().find(|node| node.key == key).expect("the transform is in the tree")
}

#[test]
fn a_missing_family_keeps_the_scene_but_a_new_face_stamps_the_text_again() {
    let fonts = catalog();
    let tree = layout(&el(1, sized(100., 500., Color::WHITE), vec![LayoutInputNode::text(2, "text")]), 100., 100.);
    let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
    let first = emit(&mut emitter, &fonts, &tree, PaintDamage::All);
    assert!(fonts.lookup_system_family("Missing", 400, false).is_none());
    for request in fonts.pending_lookups() {
        assert!(fonts.settle_system_family(&request, Vec::new()));
    }
    let same = emit(&mut emitter, &fonts, &tree, PaintDamage::Viewport);
    assert!(same.delta.is_none() && Arc::ptr_eq(&first.scene, &same.scene));
    assert_eq!((same.stats.stacking_ops, same.stats.paint_ops), (0, 0));
    fonts.set_fallback_faces(vec![FontFaceBytes::empty("Extra")]);
    let next = emit(&mut emitter, &fonts, &tree, PaintDamage::Viewport);
    assert!(next.delta.is_some() && next.stats.paint_ops > 0);
    let font = |s: &Scene| s.blocks.iter().flat_map(|b| b.fonts.iter()).next().unwrap().catalog_gen;
    assert!(font(&first.scene) < font(&next.scene));
}

#[test]
fn scene_draws_the_painters_pixels_and_flattens_to_its_items() {
    let fonts = catalog();
    let page = |scroll: Point| {
        let root = el(1, sized(200., 400., Color::WHITE), vec![
            el(2, sized(80., 40., RED).with_fx(|g| g.opacity = 0.5), vec![LayoutInputNode::text(3, "abc")]),
            el(4, BoxStyle { overflow_x: Overflow::Hidden, overflow_y: Overflow::Hidden, ..sized(60., 30., GREEN) },
                vec![el(5, sized(120., 60., BLUE), vec![])]),
            el(6, sized(50., 50., Color::BLACK).with_fx(|g| g.transform = vec![makepad_web_css::TransformOp::Rotate(0.3)]), vec![]),
            el(7, sized(40., 20., RED).with_fx(|g| g.filter = vec![Filter::Blur(2.), Filter::DropShadow { x: 4., y: 4., blur: 1., color: Color::BLACK }]), vec![]),
            el(8, BoxStyle { position: Position::Fixed, ..placed(150., 5., 30., 10., BLUE) }, vec![]),
            el(9, BoxStyle { position: Position::Relative, ..sized(30., 30., GREEN) }.with_pos(|g| g.z_index = Some(-1)), vec![]),
        ]);
        let mut tree = layout(&root, 200., 150.);
        tree.viewport_scroll = scroll;
        tree
    };
    let tree = page(Point::new(0., 40.));
    let scene = emit(&mut SceneEmitter::new(SceneLimits::DEFAULT), &fonts, &tree, PaintDamage::All).scene;
    assert_draws_as_painted(&scene, &fonts, &tree);
    assert!(scene.blocks.len() > 4, "stacking contexts and property changes cut the paint into blocks");
    assert!(scene.blocks.iter().all(|b| !b.items.iter().any(|i| matches!(i, DisplayItem::PushScroll { .. }))));
    let text_block = scene.blocks.iter().find(|b| !b.text.is_empty()).expect("the text is in a block");
    assert_eq!((text_block.text.as_str(), text_block.fonts.len()), ("abc", 1));

    // A text-free, filter-free page flattens back to the painter's items exactly.
    let plain = el(1, sized(100., 300., Color::WHITE), vec![
        el(2, sized(40., 40., RED).with_fx(|g| { g.opacity = 0.5; g.transform = translate(10., 5.); }), vec![]),
        el(3, BoxStyle { position: Position::Fixed, ..placed(60., 0., 20., 20., BLUE) }, vec![]),
        el(4, BoxStyle { overflow_y: Overflow::Scroll, ..sized(50., 40., GREEN) }, vec![el(5, sized(30., 90., Color::BLACK), vec![])]),
    ]);
    let mut tree = layout(&plain, 100., 100.);
    tree.viewport_scroll = Point::new(0., 25.);
    let scroller = node_of(&tree, 4);
    tree.nodes[scroller].scroll_offset = Point::new(0., 12.);
    let scene = emit(&mut SceneEmitter::new(SceneLimits::DEFAULT), &fonts, &tree, PaintDamage::All).scene;
    let index = SceneIndex::new(&scene);
    let mut ranges = Vec::new();
    let flat = crate::flatten_scene_with_blocks(&SceneSpatial::new(&scene, &index, &SceneOverrides::default()), &fonts, 0..scene.blocks.len(),
        |at, items| ranges.push((at, items)));
    assert_eq!(flat.items, build_display_list(&tree, tree.viewport).items);
    assert_eq!(ranges.len(), scene.blocks.len());
    for (i, (at, items)) in ranges.into_iter().enumerate() {
        assert_eq!(i, at);
        assert_eq!(&flat.items[items], &scene.blocks[i].items[..]);
    }
    assert_eq!(scene.property_tree.scrolls.len(), 2, "the viewport and the scroller are scroll nodes");
    // The box fixed to the viewport hangs off the placement's root, not the root scroll.
    assert_eq!(transform_of(&scene, block_filled(&scene, BLUE)).parent, None);
}

#[test]
fn scene_visibility_splices_both_edges_and_rebases_utf8_and_fonts() {
    let fonts = catalog();
    let children = ["é", "abc", "東京", "λ", "tail"].into_iter().enumerate().map(|(i, text)| {
        let id = (2 * i + 2) as u32;
        el(id, sized(90., 40., RED).with_fx(|g| g.opacity = 0.6), vec![LayoutInputNode::text(id + 1, text)])
    }).collect();
    let tree = layout(&el(1, sized(100., 400., Color::WHITE), children), 100., 100.);
    let emitted = emit(&mut SceneEmitter::new(SceneLimits::DEFAULT), &fonts, &tree, PaintDamage::All);
    let mut scene = (*emitted.scene).clone();
    let mut text = Vec::new();
    for (i, block) in Arc::make_mut(&mut scene.blocks).iter_mut().enumerate() {
        if block.text.is_empty() { continue; }
        let spec = makepad_web_types::FontSpec { size_px: 10. + text.len() as f32, ..Default::default() };
        Arc::make_mut(block).fonts[0] = fonts.intern_font(&spec);
        text.push(i);
    }
    assert_eq!(text.len(), 5);
    let (index, live) = (SceneIndex::new(&scene), SceneOverrides::default());
    let spatial = SceneSpatial::new(&scene, &index, &live);
    let select = |lo: usize, hi: usize| (text[lo]..=text[hi]).collect::<Vec<_>>();
    let full = |show: &[usize]| {
        let mut ranges = Vec::new();
        let list = crate::flatten_scene_with_blocks(&spatial, &fonts, show.iter().copied(), |at, items| ranges.push((items.start, at)));
        (list, ranges)
    };
    let (mut list, mut ranges) = full(&select(0, 2));
    let mut opacity = Vec::new();
    for (lo, hi) in [(1, 3), (2, 4), (0, 4), (1, 2), (0, 3), (0, 3)] {
        let show = select(lo, hi);
        assert_ne!(crate::refresh_scene_visibility(&spatial, &fonts, &show, &scene.blocks, &mut ranges, &mut list, &mut opacity), crate::SceneRefresh::Rebuild);
        let (expected, provenance) = full(&show);
        assert_eq!(list, expected);
        assert_eq!(ranges, provenance);
        assert_eq!(list.fonts.len(), hi - lo + 1);
    }
    // Fixed ink can remain on either side while body rows enter, leave
    // or come back in the middle.
    for hidden in [1, 2, 1, 3] {
        let mut show = select(0, 4);
        show.retain(|&at| at != text[hidden]);
        assert_eq!(crate::refresh_scene_visibility(&spatial, &fonts, &show, &scene.blocks, &mut ranges, &mut list, &mut opacity), crate::SceneRefresh::Updated);
        let (expected, provenance) = full(&show);
        assert_eq!(list, expected);
        assert_eq!(ranges, provenance);
        assert_eq!(list.fonts.len(), 4);
    }
    let show = select(3, 3);
    assert_eq!(crate::refresh_scene_visibility(&spatial, &fonts, &show, &scene.blocks, &mut ranges, &mut list, &mut opacity), crate::SceneRefresh::Rebuild);
}

#[test]
fn scene_resource_replacement_touches_just_its_own_block_without_a_paint_walk() {
    use makepad_web_css::{BackgroundImage, BgPicture};
    use makepad_web_types::ImageHandle;
    let fonts = catalog();
    let image = ImageHandle(7);
    let mut picture = sized(80., 40., GREEN).with_fx(|g| g.opacity = 0.6);
    picture.paint_mut().background_images.push(BackgroundImage::Url("paper.png".into()));
    picture.paint_mut().background_pictures.push(Some(BgPicture {
        picture: PictureRef::Image(image), natural: Size::new(4., 4.),
    }));
    let page = |root| layout(&el(1, root, vec![
        el(2, picture.clone(), vec![]), el(3, sized(90., 20., BLUE), vec![LayoutInputNode::text(4, "other")]),
    ]), 100., 100.);
    let mut tree = page(sized(100., 500., Color::WHITE));
    let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
    let first = emit(&mut emitter, &fonts, &tree, PaintDamage::All);
    let old = &first.scene;
    let at = old.blocks.iter().position(|b| b.resource_gens.iter().any(|r| r.resource == SceneResource::Image(image))).unwrap();
    let viewport = Rect::new(0., 0., tree.viewport.width, tree.viewport.height);
    let reference = build_display_list(&tree, tree.viewport);
    let mut resources = crate::SoftwareResources::default();
    resources.images.insert(image, crate::RgbaFramebuffer::new(4, 4, RED));
    let red = rasterize_display_list(&reference, &resources);
    let old_index = SceneIndex::new(old);
    let live = SceneOverrides::default();
    let before = SceneSpatial::new(old, &old_index, &live);
    assert!(rasterize_scene(&before, &fonts, &resources).rgba == red.rgba);
    tree.viewport_scroll.y = 145.;
    let repaint = |emitter: &mut SceneEmitter, tree: &PaintableTree, resource_rev, damage| emitter.emit(tree, tree.viewport, &SceneInputs {
        placement_id: PLACEMENT, dpi: 1., fonts: &fonts, index: &PaintIndex::build(tree),
        resource_gen: &|r| if r == SceneResource::Image(image) { 2 } else { 1 }, resource_rev,
        wheel_listeners: &[], embedded_frames: &[], anim_tracks: &[], damage,
    });
    let update = repaint(&mut emitter, &tree, 2, PaintDamage::Nodes(&[]));
    assert_eq!((update.stats.paint_ops, update.stats.rebuilt), (0, 1));
    assert!(update.stats.kept_clean > 0);
    assert_ne!(old.blocks[at].block_id, update.scene.blocks[at].block_id);
    assert_eq!(old.blocks[at].resource_gens[0].gen, 1);
    assert_eq!(update.scene.blocks[at].resource_gens[0].gen, 2);
    let applied = old.apply(PLACEMENT, update.delta.as_ref().unwrap(), &SceneLimits::DEFAULT).unwrap();
    assert_eq!(applied, *update.scene);
    let (patched, _) = old_index.patched(old, &applied);
    assert!(!SceneSpatial::new(&applied, &patched, &live).visible_blocks(viewport)[at]);
    resources.images.insert(image, crate::RgbaFramebuffer::new(4, 4, BLUE));
    let key = applied.property_tree.scrolls.iter().find(|s| s.key.scroll_node == 0).unwrap().key;
    let reveal = SceneOverrides { scrolls: HashMap::from([(key, Point::ZERO)]), ..Default::default() };
    let shown = SceneSpatial::new(&applied, &patched, &reveal);
    let visible = shown.visible_blocks(viewport);
    assert!(visible[at]);
    let blue = rasterize_display_list(&reference, &resources);
    assert!(blue.rgba != red.rgba, "the image participates in the reference pixels");
    let drawn = rasterize_display_list(&flatten_scene(&shown, &fonts, Some(&visible)), &resources);
    assert!(drawn.rgba == blue.rgba, "an offscreen replacement appears when its block re-enters");
    let unrelated = repaint(&mut emitter, &tree, 3, PaintDamage::Nodes(&[]));
    assert_eq!(unrelated.stats.paint_ops, 0);
    assert!(unrelated.delta.is_none());
    let full = repaint(&mut emitter, &tree, 3, PaintDamage::All);
    assert!(full.delta.is_none());
    assert_eq!(full.scene, update.scene);

    // A styled root scrollbar is no ink: the viewport scrolls under it by its property alone.
    let mut root = sized(100., 500., Color::WHITE);
    root.ext.get_or_insert_with(Default::default).set_extra(PropId::ScrollbarWidth, Some("thin".into()));
    let mut tree = page(root);
    let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
    let old = emit(&mut emitter, &fonts, &tree, PaintDamage::All);
    tree.viewport_scroll.y = 25.;
    let both = repaint(&mut emitter, &tree, 2, PaintDamage::Viewport);
    assert_eq!((both.stats.paint_ops, both.stats.rebuilt), (0, 1), "only the image's resource");
    let port = &both.scene.paint_coverage[0];
    assert_eq!((port.covered.y, port.covered.height > tree.viewport.height), (0., true), "the ink covers the whole scroll range");
    let applied = old.scene.apply(PLACEMENT, both.delta.as_ref().unwrap(), &SceneLimits::DEFAULT).unwrap();
    assert_eq!(applied, *both.scene);
    let index = SceneIndex::new(&applied);
    let drawn = rasterize_scene(&SceneSpatial::new(&applied, &index, &live), &fonts, &resources);
    let reference = rasterize_display_list(&build_display_list(&tree, tree.viewport), &resources);
    assert!(drawn.rgba == reference.rgba);
    let mut bs = tree.nodes[0].style.box_style.clone();
    bs.ext.get_or_insert_with(Default::default).set_extra(PropId::ScrollbarWidth, Some("none".into()));
    Arc::make_mut(&mut tree.nodes[0].style).box_style = bs;
    let hidden = repaint(&mut emitter, &tree, 2, PaintDamage::Colors(&[]));
    assert!(matches!(&hidden.delta, Some(SceneDelta::Full(scene)) if scene.scrollbars.tracks[1] == makepad_web_types::ScrollTrack::Never),
        "a change of the bars alone reaches the compositor");
}

#[test]
fn scene_resizing_an_auto_width_context_repaints_its_unchanged_sources() {
    let fonts = catalog();
    let root = el(1, BoxStyle { display: Display::Block, ..Default::default() }, vec![
        el(2, BoxStyle { display: Display::Block, height: LengthOrAuto::px(80.), ..Default::default() }
            .with_paint(|g| g.background_color = RED).with_fx(|g| g.opacity = 0.6), vec![]),
    ]);
    let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
    let first = emit(&mut emitter, &fonts, &layout(&root, 87., 100.), PaintDamage::All);
    let resized = step(&mut emitter, &fonts, &layout(&root, 153., 100.), PaintDamage::Nodes(&[]));
    assert!(matches!(resized.delta, Some(SceneDelta::Full(_))));
    assert_ne!(block_filled(&first.scene, RED).items, block_filled(&resized.scene, RED).items);
}

#[test]
fn scene_scroll_updates_only_offsets_without_painting() {
    let fonts = catalog();
    let root = el(1, sized(100., 500., Color::WHITE), vec![
        el(2, BoxStyle { overflow_y: Overflow::Scroll, ..sized(50., 40., GREEN) }, vec![el(3, sized(30., 90., RED), vec![])]),
        el(4, BoxStyle { position: Position::Fixed, ..placed(60., 0., 20., 20., BLUE) }, vec![]),
    ]);
    let mut tree = layout(&root, 100., 100.);
    let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
    let first = emit(&mut emitter, &fonts, &tree, PaintDamage::All);
    assert!(first.stats.paint_ops > 0);
    assert_eq!(PaintDamage::Viewport.scrolls_to_check(&first.scene).len(), 1);
    assert!(PaintDamage::Nodes(&[]).scrolls_to_check(&first.scene).len() > 1);
    tree.viewport_scroll = Point::new(0., 12.);
    let scroller = node_of(&tree, 2);
    tree.nodes[scroller].scroll_offset = Point::new(0., 26.);
    let out = step(&mut emitter, &fonts, &tree, PaintDamage::Nodes(&[]));
    assert_eq!(out.stats.paint_ops, 0);
    assert!(matches!(&out.delta, Some(SceneDelta::PropertiesOnly { scroll_updates, .. }) if scroll_updates.len() == 2));
    assert!(Arc::ptr_eq(&first.scene.blocks, &out.scene.blocks));
    assert_refresh(&first.scene, &out.scene, &fonts);
    let noop = step(&mut emitter, &fonts, &tree, PaintDamage::Nodes(&[]));
    assert_eq!(noop.stats.paint_ops, 0);
    assert!(noop.delta.is_none());
    assert!(Arc::ptr_eq(&out.scene, &noop.scene));
    assert_eq!(first.scene.property_tree.scrolls[0].state.offset, Point::ZERO, "published values stay valid");
    let private = Arc::as_ptr(&out.scene.property_tree);
    drop((out, noop));
    tree.viewport_scroll = Point::new(0., 20.);
    let next = emit(&mut emitter, &fonts, &tree, PaintDamage::Viewport);
    assert_eq!(private, Arc::as_ptr(&next.scene.property_tree), "the emitter alone holds its base");
    assert_eq!(next.scene.property_tree.scrolls[0].state.offset, tree.viewport_scroll);
}

#[test]
fn scene_wheel_locks_follow_root_and_propagated_body_overflow() {
    let fonts = catalog();
    for propagated in [false, true] {
        let open = sized(180., 300., Color::WHITE);
        let locked = BoxStyle { overflow_x: Overflow::Auto, overflow_y: Overflow::Hidden, ..open.clone() };
        let (html, body) = if propagated { (open, locked) } else { (locked, open) };
        let inner = el(3, BoxStyle { overflow_y: Overflow::Scroll, ..sized(50., 60., GREEN) },
            vec![el(4, sized(30., 150., BLUE), vec![])]);
        let body = LayoutInputNode::element(2, "body", ComputedStyle { box_style: body, ..Default::default() }, vec![inner]);
        let root = LayoutInputNode::element(1, "html", ComputedStyle { box_style: html, ..Default::default() }, vec![body]);
        let mut tree = layout(&root, 100., 100.);
        assert_eq!(tree.body_overflow.is_some(), propagated);
        let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
        let first = emit(&mut emitter, &fonts, &tree, PaintDamage::All);
        assert_eq!(tree.set_viewport_scroll(Point::new(0., 20.)).y, 20.);
        let moved = step(&mut emitter, &fonts, &tree, PaintDamage::Viewport);
        for (scene, y) in [(&first.scene, 0.), (&moved.scene, 20.)] {
            let ports = &scene.property_tree.scrolls;
            assert!(ports[0].state.min.y < ports[0].state.max.y, "script can move the viewport");
            let s = ports[0].wheel_range();
            assert_eq!((s.min.y, s.offset.y, s.max.y), (y, y, y));
            assert!(s.min.x < s.max.x);
            let index = SceneIndex::new(scene);
            let spatial = SceneSpatial::new(scene, &index, &SceneOverrides::default());
            let route = spatial.wheel_route(Point::new(15., 10.), Point::new(0., 10.));
            assert!(!route.site_targets && route.steps[0].scroll == ports[1].key && ports[1].state.max.y > 0.);
            let list = flatten_scene(&spatial, &fonts, None);
            assert_eq!(list.content_size.height, list.viewport.height, "no thumb for the locked axis");
            assert!(list.content_size.width > list.viewport.width);
        }
    }
}

#[test]
fn an_empty_scrollport_can_stop_scroll_chaining() {
    let fonts = catalog();
    for overflow in [Overflow::Auto, Overflow::Hidden, Overflow::Clip] {
        let mut pane = BoxStyle { overflow_x: overflow, overflow_y: overflow, ..sized(50., 40., GREEN) };
        pane.ext.get_or_insert_with(Default::default).set_extra(PropId::OverscrollBehaviorY, Some("contain".into()));
        let root = el(1, sized(100., 300., Color::WHITE), vec![el(2, pane, vec![])]);
        let tree = layout(&root, 100., 100.);
        let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
        let scene = emit(&mut emitter, &fonts, &tree, PaintDamage::All).scene;
        let index = SceneIndex::new(&scene);
        let spatial = SceneSpatial::new(&scene, &index, &SceneOverrides::default());
        let at = Point::new(12., 12.);
        let route = spatial.wheel_route(at, Point::new(0., 10.));
        let contained = overflow != Overflow::Clip;
        assert!(!route.site_targets);
        assert_eq!(route.steps.len(), if contained { 2 } else { 1 });
        assert_eq!(route.steps[0].chain, [true, !contained]);
        let rects = crate::collect_nested_scroll_rects(&tree);
        assert_eq!(rects.iter().any(|r| r.contains_for_wheel(at, Point::ZERO, 0., -1.)), contained);
        assert!(!rects.iter().any(|r| r.may_take_wheel(at, Point::ZERO, 1., 0.)));
        assert_draws_as_painted(&scene, &fonts, &tree);
    }
}

#[test]
fn scene_wheel_ranges_follow_script_scroll_on_hidden_axes() {
    let fonts = catalog();
    let strip = BoxStyle { overflow_x: Overflow::Auto, overflow_y: Overflow::Hidden, ..sized(50., 40., GREEN) };
    let root = el(1, sized(100., 300., Color::WHITE), vec![
        el(2, strip, vec![el(3, sized(120., 130., BLUE), vec![])]),
        el(4, placed(60., 0., 20., 20., RED), vec![]),
        el(5, placed(0., 50., 20., 20., RED), vec![]),
    ]);
    let mut tree = layout(&root, 100., 100.);
    let at = node_of(&tree, 2);
    let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
    tree.nodes[at].scroll_offset = Point::new(0., 8.);
    let first = emit(&mut emitter, &fonts, &tree, PaintDamage::All);
    tree.nodes[at].scroll_offset = Point::new(12., 22.);
    let next = step(&mut emitter, &fonts, &tree, PaintDamage::Nodes(&[]));
    assert_eq!(next.stats.paint_ops, 0);
    assert!(Arc::ptr_eq(&first.scene.blocks, &next.scene.blocks));
    for (scene, y) in [(&first.scene, 8.), (&next.scene, 22.)] {
        let port = &scene.property_tree.scrolls[1];
        assert_eq!((port.state.min.y, port.state.max.y), (0., 90.), "retain all script-visible overflow");
        let s = port.wheel_range();
        assert_eq!((s.min.y, s.offset.y, s.max.y), (y, y, y));
        assert!(s.min.x < s.max.x);
        let index = SceneIndex::new(scene);
        let spatial = SceneSpatial::new(scene, &index, &SceneOverrides::default());
        let point = Point::new(25., 20.);
        assert!(!spatial.wheel_route(point, Point::new(0., 10.)).site_targets, "both candidates pass vertical motion to the root");
        assert!(spatial.wheel_route(point, Point::new(10., 0.)).site_targets, "only the strip takes horizontal motion");
    }
}

#[test]
fn scene_compositor_scroll_draws_what_a_repaint_draws() {
    let fonts = catalog();
    let page = |scroll: f32| {
        let mut sticky = BoxStyle { position: Position::Sticky, ..sized(60., 20., RED) };
        sticky.pos_mut().inset.top = LengthOrAuto::px(0.);
        let root = el(1, sized(100., 600., Color::WHITE), vec![
            el(2, sized(100., 50., GREEN), vec![]),
            el(3, sticky, vec![]),
            el(4, BoxStyle { position: Position::Fixed, ..placed(70., 80., 20., 10., BLUE) }, vec![]),
            el(5, sized(40., 300., Color::BLACK), vec![]),
        ]);
        let mut tree = layout(&root, 100., 100.);
        tree.viewport_scroll = Point::new(0., scroll);
        tree
    };
    let mut emitter = verifying();
    let scene = emit(&mut emitter, &fonts, &page(0.), PaintDamage::All).scene;
    assert!(matches!(transform_of(&scene, block_filled(&scene, RED)).op, TransformOp::Sticky(_)),
        "a sticky box under the root scroll is clamped by the compositor");

    // The compositor scrolls the installed scene; the site repaints at the same offset.
    let root_key = ScrollKey { placement_id: PLACEMENT, scroll_node: 0 };
    for scroll in [30., 75., 180.] {
        let live = SceneOverrides { scrolls: HashMap::from([(root_key, Point::new(0., scroll))]), ..Default::default() };
        let repainted = page(scroll);
        let theirs = rasterize_display_list(&build_display_list(&repainted, repainted.viewport), &Default::default());
        assert!(pixels_of(&scene, &fonts, &live).rgba == theirs.rgba, "scrolled to {scroll}");
    }

    // The site's own commit for a scroll carries the new offset and nothing else.
    let out = step(&mut emitter, &fonts, &page(75.), PaintDamage::Nodes(&[]));
    let Some(SceneDelta::PropertiesOnly { transform_updates, clip_updates, effect_updates, scroll_updates, anim_tracks }) = &out.delta else {
        panic!("a scroll is a properties-only commit: {:?}", out.delta)
    };
    assert_eq!(scroll_updates.len(), 1);
    assert_eq!(scroll_updates[0].1.offset, Point::new(0., 75.));
    assert!(transform_updates.is_empty() && clip_updates.is_empty() && effect_updates.is_empty() && anim_tracks.is_none());
    assert_eq!(out.stats.rebuilt, 0);

    // In a scroller of its own the box is the site's to clamp: its node names that scroller
    // while it is still at rest.
    let mut held = BoxStyle { position: Position::Sticky, ..sized(20., 10., RED) };
    held.pos_mut().inset.top = LengthOrAuto::px(0.);
    let nested = el(1, sized(100., 100., Color::WHITE), vec![
        el(2, BoxStyle { overflow_y: Overflow::Scroll, ..sized(50., 40., GREEN) }, vec![
            el(3, held, vec![]),
            el(4, sized(30., 90., BLUE), vec![]),
        ]),
    ]);
    let tree = layout(&nested, 100., 100.);
    let scene = emit(&mut verifying(), &fonts, &tree, PaintDamage::All).scene;
    let scroller = scene.property_tree.scrolls.iter().position(|node| node.key.scroll_node != 0).map(|at| ScrollNodeId(at as u32));
    assert!(scroller.is_some());
    assert_eq!(transform_of(&scene, block_filled(&scene, RED)).op, TransformOp::StickyHeld { offset: Point::ZERO, scrollports: [scroller; 2] });
    assert_draws_as_painted(&scene, &fonts, &tree);
    let index = SceneIndex::new(&scene);
    let route = SceneSpatial::new(&scene, &index, &SceneOverrides::default()).wheel_route(Point::new(25., 20.), Point::new(0., 10.));
    assert_eq!(route.steps.iter().map(|step| step.held).collect::<Vec<_>>(), [true, false], "the site resolves the inner scroll");
    assert!(!route.site_targets, "only the scroller's own blocks may be under the point");

    // A scroller's positioned boxes paint later in the order, under the same scroll node:
    // the compositor moves them with the rest.
    let boxes = |scroll: f32| {
        let raised = BoxStyle { position: Position::Relative, ..sized(20., 10., RED) }.with_pos(|g| g.z_index = Some(1));
        let root = el(1, sized(100., 100., Color::WHITE), vec![
            el(2, BoxStyle { overflow_y: Overflow::Scroll, ..sized(50., 40., GREEN) }, vec![
                el(3, raised, vec![]),
                el(4, sized(30., 90., BLUE), vec![]),
            ]),
        ]);
        let mut tree = layout(&root, 100., 100.);
        let scroller = node_of(&tree, 2);
        tree.nodes[scroller].scroll_offset = Point::new(0., scroll);
        tree
    };
    let scene = emit(&mut verifying(), &fonts, &boxes(0.), PaintDamage::All).scene;
    assert_eq!(scene.property_tree.scrolls.len(), 2);
    let inner = scene.property_tree.scrolls[1].key;
    let covered = scene.paint_coverage.iter().find(|c| c.key == inner).expect("the scroller is covered").covered;
    assert_eq!(covered.height, 100., "all of its range is painted");
    let live = SceneOverrides { scrolls: HashMap::from([(inner, Point::new(0., 20.))]), ..Default::default() };
    let repainted = boxes(20.);
    let theirs = rasterize_display_list(&build_display_list(&repainted, repainted.viewport), &Default::default());
    assert!(pixels_of(&scene, &fonts, &live).rgba == theirs.rgba);
}

#[test]
fn scene_wheel_keeps_root_sticky_live_under_an_ancestor_transform() {
    let fonts = catalog();
    let sticky = |color| BoxStyle { position: Position::Sticky, ..sized(20., 10., color) }
        .with_pos(|p| p.inset.top = LengthOrAuto::px(0.));
    let root = el(1, sized(100., 500., Color::WHITE), vec![
        el(2, sized(80., 180., GREEN).with_fx(|g| g.transform = translate(4., 3.)), vec![
            el(3, sized(80., 40., GREEN), vec![]),
            el(4, sticky(RED), vec![]),
        ]),
        el(5, BoxStyle { overflow_y: Overflow::Scroll, ..sized(50., 40., GREEN) }, vec![
            el(6, sticky(BLUE), vec![]), el(7, sized(30., 90., Color::BLACK), vec![]),
        ]),
    ]);
    let mut tree = layout(&root, 100., 100.);
    let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
    let scene = emit(&mut emitter, &fonts, &tree, PaintDamage::All).scene;
    assert!(matches!(transform_of(&scene, block_filled(&scene, RED)).op, TransformOp::Sticky(_)));
    assert!(matches!(transform_of(&scene, block_filled(&scene, BLUE)).op, TransformOp::StickyHeld { .. }));
    let index = SceneIndex::new(&scene);
    let route = SceneSpatial::new(&scene, &index, &SceneOverrides::default()).wheel_route(Point::new(25., 20.), Point::new(0., 10.));
    assert!(!route.site_targets && !route.steps[0].held);
    let key = scene.property_tree.scrolls[0].key;
    for y in [20., 80., 175.] {
        tree.viewport_scroll.y = y;
        let live = SceneOverrides { scrolls: HashMap::from([(key, tree.viewport_scroll)]), ..Default::default() };
        let fresh = rasterize_display_list(&build_display_list(&tree, tree.viewport), &Default::default());
        assert!(pixels_of(&scene, &fonts, &live).rgba == fresh.rgba, "viewport at {y}");
        let moved = step(&mut emitter, &fonts, &tree, PaintDamage::Viewport);
        assert_eq!(moved.stats.paint_ops, 0);
        assert!(Arc::ptr_eq(&scene.blocks, &moved.scene.blocks));
    }
}

#[test]
fn scene_splicing_rows_reuses_independent_blocks_through_append_and_removal() {
    let fonts = catalog();
    let page = |count: u32| {
        let rows = (0..count).map(|i| {
            let style = sized(100., 18., if i % 2 == 0 { GREEN } else { BLUE }).with_fx(|g| g.opacity = 0.6);
            el(2 * i + 2, style, vec![LayoutInputNode::text(2 * i + 3, "row")])
        }).collect();
        let mut tree = layout(&el(1, sized(100., 18. * count as f32, Color::WHITE), rows), 100., 100.);
        tree.viewport_scroll.y = 450.;
        tree
    };
    let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
    let before = page(32);
    let first = emit(&mut emitter, &fonts, &before, PaintDamage::All);
    let damage = PaintDamage::Splice { parent: 0, tail: before.nodes.len(), moved: &[] };
    let appended = step(&mut emitter, &fonts, &page(34), damage);
    assert!(appended.stats.kept_clean >= 32 && appended.stats.paint_ops < first.stats.paint_ops, "{:?}", appended.stats);
    let restored = step(&mut emitter, &fonts, &before, damage);
    assert!(restored.stats.kept_clean >= 32 && restored.stats.paint_ops < first.stats.paint_ops, "{:?}", restored.stats);
    assert_eq!(restored.stats.display_items, first.stats.display_items);
}

#[test]
fn scene_flow_replay_respects_order_clips_sticky_and_a_retired_fade() {
    let fonts = catalog();
    let page = |count: u32, order, clipped, opacity, top| {
        let mut rows = vec![el(2, BoxStyle { position: Position::Sticky, ..sized(100., 8., GREEN) }
            .with_pos(|p| p.inset.top = LengthOrAuto::px(2.)), vec![])];
        for i in 0..count {
            let id = 4 * i + 3;
            let row = BoxStyle { display: Display::Flex, ..sized(100., 22., Color::WHITE) }
                .with_fx(|g| g.opacity = if i == 5 { opacity } else { 0.6 });
            let mut first = sized(40., 20., BLUE).with_pos(|p| p.order = order);
            if clipped { first.overflow_y = Overflow::Hidden; }
            rows.push(el(id, row, vec![
                el(id + 1, first, vec![el(id + 2, sized(30., 24., GREEN), vec![])]),
                el(id + 3, sized(40., 20., RED), vec![]),
            ]));
        }
        let mut root = sized(100., 8. + 22. * count as f32, Color::WHITE);
        root.padding.top = LengthPercentage::Px(top);
        let mut tree = layout(&el(1, root, rows), 100., 100.);
        tree.viewport_scroll.y = 56.;
        tree
    };
    let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
    for (order, clipped) in [(0, false), (1, false), (-1, true)] {
        let first = page(8, order, clipped, 0., 0.);
        emit(&mut emitter, &fonts, &first, PaintDamage::All);
        let fade = step(&mut emitter, &fonts, &page(8, order, clipped, 0.4, 0.), PaintDamage::Opacities(&[LayoutNodeId(23)]));
        assert_eq!((fade.stats.stacking_ops, fade.stats.paint_ops), (0, 0));
        let damage = PaintDamage::Splice { parent: 0, tail: first.nodes.len(), moved: &first.nodes[0].children };
        let grown = step(&mut emitter, &fonts, &page(10, order, clipped, 0.4, 2.5), damage);
        let smaller = step(&mut emitter, &fonts, &page(8, order, clipped, 0.4, 0.), damage);
        for stats in [grown.stats, smaller.stats] {
            assert_eq!(stats.replayed != 0, !clipped, "{stats:?}");
            assert!(stats.replayed < stats.stacking_ops);
        }
    }
}

#[test]
fn scene_moved_runs_take_exact_layout_positions_and_repaint_complex_ink() {
    let fonts = catalog();
    let page = |top| {
        let rows = (0..64).map(|i| {
            let mut style = sized(100., 18.3, GREEN).with_fx(|g| g.opacity = 0.6);
            if i == 31 {
                style.border_width.top = 2.;
                style.paint_mut().border_style[0] = makepad_web_types::BorderStyle::Solid;
                style.paint_mut().border_color[0] = RED;
            }
            el(2 * i + 2, style, vec![LayoutInputNode::text(2 * i + 3, "row")])
        }).collect();
        let mut root = sized(100., 1200., Color::WHITE);
        root.padding.top = LengthPercentage::Px(top);
        let mut tree = layout(&el(1, root, rows), 100., 100.);
        tree.viewport_scroll.y = 525.;
        tree
    };
    let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
    let before = page(0.);
    let first = emit(&mut emitter, &fonts, &before, PaintDamage::All);
    let damage = PaintDamage::Splice { parent: 0, tail: before.nodes.len(), moved: &before.nodes[0].children };
    for top in [11.2, 2.8, 0.] {
        let out = step(&mut emitter, &fonts, &page(top), damage);
        assert!(out.stats.repositioned >= 63 && out.stats.paint_ops < first.stats.paint_ops, "{:?}", out.stats);
        assert!(out.stats.rebuilt > out.stats.repositioned, "a border with a fill needs the painter");
        assert_eq!(out.stats.display_items, first.stats.display_items);
    }
}

#[test]
fn scene_local_color_changes_replay_the_painters_runs_only_for_affected_blocks() {
    let fonts = catalog();
    let page = |color| {
        let rows = (0..256).map(|i| {
            let mut style = ComputedStyle { box_style: sized(100., 20., if i == 127 { color } else { BLUE }), ..Default::default() };
            Arc::make_mut(&mut style.inherited).color = if i == 127 { color } else { RED };
            LayoutInputNode::element(i * 2 + 2, "div", style, vec![LayoutInputNode::text(i * 2 + 3, "row")])
        }).collect();
        let mut tree = layout(&el(1, sized(100., 5120., Color::WHITE), rows), 100., 100.);
        tree.viewport_scroll.y = 2500.;
        tree
    };
    let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
    let first = emit(&mut emitter, &fonts, &page(RED), PaintDamage::All);
    assert!(first.stats.blocks > 4);
    let damage = PaintDamage::Colors(&[LayoutNodeId(256)]);
    for color in [GREEN, RED, BLUE] {
        let tree = page(color);
        let update = step(&mut emitter, &fonts, &tree, damage);
        assert!(update.stats.paint_ops > 0 && update.stats.paint_ops < first.stats.paint_ops / 2, "{:?}", update.stats);
        assert!(update.stats.rebuilt > 0 && update.stats.kept_clean > 0);
        assert!(matches!(update.delta, Some(SceneDelta::PatchBlocks { .. })));
        assert!(emit(&mut emitter, &fonts, &tree, PaintDamage::All).delta.is_none());
    }
}

#[test]
fn scene_contained_moves_refresh_ink_transforms_and_bounds_together() {
    use makepad_web_css::TransformOp::{Rotate, Scale};
    let fonts = catalog();
    let page = |x, angle, clipped, sticky| {
        let track = BoxStyle { position: if sticky { Position::Sticky } else { Position::Relative },
            ..sized(100., 12., GREEN) };
        let mut bar = placed(x, 0., 60., 12., RED).with_fx(|g| g.transform = vec![Scale(0.25, 1.)]);
        if clipped { bar.overflow_x = Overflow::Hidden; }
        layout(&el(1, sized(100., 500., Color::WHITE), vec![
            el(2, track, vec![el(3, bar, vec![])]),
            el(4, placed(30., 30., 20., 20., BLUE).with_fx(|g| g.transform = vec![Rotate(angle)]), vec![]),
        ]), 100., 100.)
    };
    let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
    for (clipped, sticky) in [(false, false), (true, false), (false, true)] {
        let first = emit(&mut emitter, &fonts, &page(0., 0.1, clipped, sticky), PaintDamage::All);
        for (x, angle) in [(17.25, 0.25), (29.5, 0.5), (0., 0.1)] {
            let damage = PaintDamage::Positions { leaves: &[LayoutNodeId(3)], transforms: &[LayoutNodeId(4)] };
            let moved = step(&mut emitter, &fonts, &page(x, angle, clipped, sticky), damage);
            assert_eq!(moved.stats.stacking_ops == 0, !clipped && !sticky, "{:?}", moved.stats);
            if !clipped && !sticky {
                assert!(moved.stats.paint_ops > 0 && moved.stats.paint_ops < first.stats.paint_ops);
                assert_eq!(moved.stats.rebuilt, 1);
            }
        }
    }
}

#[test]
fn scene_matrix_updates_move_existing_ink_and_restack_at_a_singular_sample() {
    use makepad_web_css::TransformOp::{Rotate, Scale};
    let fonts = catalog();
    let page = |op| layout(&el(1, sized(100., 500., Color::WHITE), vec![
        el(2, placed(34., 30., 30., 20., GREEN).with_fx(|g| g.transform = vec![op]),
            vec![el(3, sized(8., 10., RED), vec![])]),
    ]), 100., 100.);
    let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
    let first = emit(&mut emitter, &fonts, &page(Rotate(0.01)), PaintDamage::All);
    let damage = PaintDamage::Transforms(&[LayoutNodeId(2)]);
    for op in [Rotate(0.7), Scale(-1., 1.), Rotate(-0.2)] {
        let changed = step(&mut emitter, &fonts, &page(op), damage);
        assert_eq!((changed.stats.stacking_ops, changed.stats.paint_ops, changed.stats.rebuilt), (0, 0, 0));
        assert!(matches!(&changed.delta, Some(SceneDelta::PropertiesOnly { transform_updates, .. }) if transform_updates.len() == 1));
        assert!(Arc::ptr_eq(&first.scene.blocks, &changed.scene.blocks));
        assert_refresh(&first.scene, &changed.scene, &fonts);
    }
    let collapsed = step(&mut emitter, &fonts, &page(Scale(0., 1.)), damage);
    assert!(collapsed.stats.paint_ops > 0);
    let back = step(&mut emitter, &fonts, &page(Rotate(0.01)), damage);
    assert!(back.stats.paint_ops > 0);
}

#[test]
fn a_pulse_moves_and_fades_its_ink_without_painting() {
    use makepad_web_css::TransformOp::Scale;
    let fonts = catalog();
    let page = |scale, opacity, turn| layout(&el(1, sized(100., 500., Color::WHITE), vec![
        el(2, placed(34., 30., 30., 20., GREEN).with_fx(|g| { g.transform = vec![Scale(scale, scale)]; g.opacity = opacity; }), vec![]),
        el(3, placed(4., 60., 30., 20., RED).with_fx(|g| g.transform = vec![Scale(turn, 1.)]), vec![]),
        el(4, sized(50., 9., RED).with_fx(|g| g.opacity = opacity), vec![]),
    ]), 100., 100.);
    let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
    let first = emit(&mut emitter, &fonts, &page(1.1, 0.9, 1.1), PaintDamage::All);
    let damage = PaintDamage::Effects(&[LayoutNodeId(2), LayoutNodeId(3), LayoutNodeId(4)]);
    for (scale, opacity, turn, moved, faded) in [(1.5, 0.5, 1.5, 2, 2), (2., 0., 1.5, 1, 2), (2., 0.4, 0.5, 1, 2)] {
        let step = step(&mut emitter, &fonts, &page(scale, opacity, turn), damage);
        assert_eq!((step.stats.stacking_ops, step.stats.paint_ops, step.stats.rebuilt), (0, 0, 0));
        assert!(matches!(&step.delta, Some(SceneDelta::PropertiesOnly { transform_updates, effect_updates, .. })
            if transform_updates.len() == moved && effect_updates.len() == faded));
        assert!(Arc::ptr_eq(&first.scene.blocks, &step.scene.blocks));
    }
    // Opaque again, the scope closes.
    assert!(step(&mut emitter, &fonts, &page(2., 1., 0.5), damage).stats.paint_ops > 0);
}

#[test]
fn scene_fades_and_track_updates_preserve_ink_without_painting() {
    use makepad_web_types::display_list::CompositorKeyframe;
    let fonts = catalog();
    let page = |opacity| layout(&el(1, sized(100., 500., Color::WHITE), vec![
        el(2, sized(90., 40., GREEN).with_fx(|g| g.opacity = opacity), vec![LayoutInputNode::text(3, "fading")]),
    ]), 100., 100.);
    let mut emitter = SceneEmitter::new(SceneLimits::DEFAULT);
    let original = emit(&mut emitter, &fonts, &page(0.7), PaintDamage::All);
    let hidden = step(&mut emitter, &fonts, &page(0.), PaintDamage::Opacities(&[LayoutNodeId(2)]));
    assert_eq!((hidden.stats.stacking_ops, hidden.stats.paint_ops), (0, 0));
    assert!(Arc::ptr_eq(&original.scene.blocks, &hidden.scene.blocks));
    let faded = step(&mut emitter, &fonts, &page(0.3), PaintDamage::Opacities(&[LayoutNodeId(2)]));
    assert_eq!(faded.stats.paint_ops, 0);
    assert!(Arc::ptr_eq(&original.scene.blocks, &faded.scene.blocks));
    let Some(SceneDelta::PropertiesOnly { effect_updates, .. }) = &faded.delta else { panic!("no opacity delta") };
    assert_eq!(effect_updates[0].1.opacity, 0.3);
    let easing = [0., 0., 1., 1.];
    let key = |offset, amount| CompositorKeyframe { offset, value: CompositorValue::Opacity(amount), easing };
    let track = CompositorAnimTrack {
        id: 8, node: 2, timeline: TimelineBinding::DocumentTime, elapsed_ms: 0., duration_ms: 100., playback_rate: 1.,
        iterations: Some(1.), reverse: false, alternate: false, easing, keyframes: vec![key(0., 0.3), key(1., 0.8)],
    };
    let mut tree = page(0.3);
    tree.viewport_scroll.y = 20.;
    let index = PaintIndex::build(&tree);
    let next = emitter.emit(&tree, tree.viewport, &SceneInputs {
        placement_id: PLACEMENT, dpi: 1., fonts: &fonts, index: &index, resource_gen: &|_| 1, resource_rev: 0,
        wheel_listeners: &[], embedded_frames: &[], anim_tracks: &[track], damage: PaintDamage::Nodes(&[]),
    });
    assert_eq!(next.stats.paint_ops, 0);
    assert!(next.unresolved_tracks.is_empty());
    assert_eq!(next.scene.anim_tracks[0].node, effect_updates[0].0.0);
    assert_eq!(faded.scene.apply(PLACEMENT, next.delta.as_ref().unwrap(), &SceneLimits::DEFAULT).unwrap(), *next.scene);
    assert_draws_as_painted(&next.scene, &fonts, &tree);
    let restacked = step(&mut emitter, &fonts, &page(1.), PaintDamage::Nodes(&[LayoutNodeId(2)]));
    assert!(restacked.stats.paint_ops > 0);
    assert!(restacked.scene.anim_tracks.is_empty());
}

#[test]
fn scene_value_changes_are_properties_only_and_shape_changes_patch() {
    let fonts = catalog();
    let page = |opacity: f32, shift: Option<f32>, blur: f32| {
        let boxed = sized(40., 40., RED).with_fx(|g| {
            g.opacity = opacity;
            if let Some(shift) = shift { g.transform = translate(shift, 0.); }
        });
        let blurred = sized(30., 30., BLUE).with_fx(|g| g.filter = vec![Filter::Blur(blur)]);
        layout(&el(1, sized(100., 200., Color::WHITE), vec![el(2, boxed, vec![]), el(3, blurred, vec![])]), 100., 100.)
    };
    let mut emitter = verifying();
    let first = emit(&mut emitter, &fonts, &page(0.5, Some(10.), 2.), PaintDamage::All);
    assert!(matches!(first.delta, Some(SceneDelta::Full(_))));
    assert_draws_as_painted(&first.scene, &fonts, &page(0.5, Some(10.), 2.));

    let damage = [LayoutNodeId(2), LayoutNodeId(3)];
    // Nothing changed: nothing to commit.
    assert!(step(&mut emitter, &fonts, &page(0.5, Some(10.), 2.), PaintDamage::Nodes(&damage)).delta.is_none());

    // An amount of opacity and a transform's matrix are values of installed nodes.
    let out = step(&mut emitter, &fonts, &page(0.7, Some(25.), 2.), PaintDamage::Nodes(&damage));
    let Some(SceneDelta::PropertiesOnly { transform_updates, effect_updates, .. }) = &out.delta else {
        panic!("value changes are properties-only: {:?}", out.delta)
    };
    assert_eq!((transform_updates.len(), effect_updates.len()), (1, 1));
    assert_eq!(effect_updates[0].1.opacity, 0.7);
    assert_refresh(&first.scene, &out.scene, &fonts);

    // A filter's amount moves the effect's bounds: never a properties-only commit.
    let out = step(&mut emitter, &fonts, &page(0.7, Some(25.), 6.), PaintDamage::Nodes(&damage));
    assert!(matches!(out.delta, Some(SceneDelta::PatchBlocks { .. })), "{:?}", out.delta);

    // A transform that appears or goes away changes the tree's shape, whatever its value.
    for shift in [None, Some(3.), None] {
        let out = step(&mut emitter, &fonts, &page(0.7, shift, 6.), PaintDamage::Nodes(&damage));
        assert!(matches!(out.delta, Some(SceneDelta::PatchBlocks { .. })), "{shift:?}: {:?}", out.delta);
    }
    // A group that stops fading loses its layer.
    let out = step(&mut emitter, &fonts, &page(1.0, None, 6.), PaintDamage::Nodes(&damage));
    assert!(matches!(out.delta, Some(SceneDelta::PatchBlocks { .. })));
}

#[test]
fn scene_stacking_reorder_moves_blocks_and_order_changes_repaint_their_context() {
    let fonts = catalog();
    // Two stacking contexts over each other: their z order decides which shows.
    let layered = |z_red: i32| {
        let layer = |x: f32, color: Color, z: i32| placed(x, 10., 50., 50., color).with_pos(|g| g.z_index = Some(z)).with_fx(|g| g.opacity = 0.9);
        layout(&el(1, sized(100., 100., Color::WHITE), vec![
            el(2, layer(10., RED, z_red), vec![el(4, sized(20., 20., Color::BLACK), vec![])]),
            el(3, layer(30., BLUE, 2), vec![]),
        ]), 100., 100.)
    };
    let mut emitter = verifying();
    emit(&mut emitter, &fonts, &layered(1), PaintDamage::All);
    let out = step(&mut emitter, &fonts, &layered(3), PaintDamage::Nodes(&[LayoutNodeId(2)]));
    let Some(SceneDelta::PatchBlocks { ops, .. }) = &out.delta else { panic!("a reorder patches the blocks: {:?}", out.delta) };
    assert!(ops.iter().any(|op| matches!(op, BlockSpliceOp::KeepBlock(_))), "the moved context's blocks are kept: {ops:?}");
    assert!(ops.iter().all(|op| !matches!(op, BlockSpliceOp::ReplaceRange { blocks, .. } if !blocks.is_empty())), "no ink is sent: {ops:?}");
    assert_eq!(out.stats.rebuilt, 0);

    // Under a wrong damage report the same change still commits the right scene: the context
    // moved in its parent's order, which the emitter sees for itself.
    let out = step(&mut emitter, &fonts, &layered(1), PaintDamage::Nodes(&[]));
    assert!(matches!(out.delta, Some(SceneDelta::PatchBlocks { .. })));

    // Flex `order` reorders items inside one stacking context: that context is repainted.
    let flexed = |first: i32| {
        let item = |color: Color, order: i32| sized(30., 20., color).with_pos(|g| g.order = order);
        let row = BoxStyle { display: Display::Flex, width: LengthOrAuto::px(100.), height: LengthOrAuto::px(20.), ..Default::default() };
        layout(&el(1, sized(100., 100., Color::WHITE), vec![
            el(2, row, vec![el(3, item(RED, first), vec![]), el(4, item(GREEN, 2), vec![]), el(5, item(BLUE, 3), vec![])]),
            el(6, sized(40., 40., Color::BLACK).with_fx(|g| g.opacity = 0.5), vec![]),
        ]), 100., 100.)
    };
    let mut emitter = verifying();
    emit(&mut emitter, &fonts, &flexed(1), PaintDamage::All);
    let out = step(&mut emitter, &fonts, &flexed(4), PaintDamage::Nodes(&[LayoutNodeId(3), LayoutNodeId(4), LayoutNodeId(5)]));
    assert!(matches!(out.delta, Some(SceneDelta::PatchBlocks { .. })));
    assert!(out.stats.rebuilt >= 1 && out.stats.kept_clean >= 1, "only the flex container's context is rebuilt: {:?}", out.stats);
}

#[test]
fn scene_fixed_boxes_follow_their_containing_block() {
    let fonts = catalog();
    let page = |scroll: f32| {
        let fixed = |x: f32, color: Color| BoxStyle { position: Position::Fixed, ..placed(x, 10., 20., 20., color) };
        let root = el(1, sized(100., 500., Color::WHITE), vec![
            el(2, fixed(70., BLUE), vec![]),
            // A transformed ancestor is the containing block of the fixed box inside it.
            el(3, sized(60., 60., GREEN).with_fx(|g| g.transform = translate(5., 30.)), vec![el(4, fixed(10., RED), vec![])]),
        ]);
        let mut tree = layout(&root, 100., 100.);
        tree.viewport_scroll = Point::new(0., scroll);
        tree
    };
    let mut emitter = verifying();
    let scene = emit(&mut emitter, &fonts, &page(0.), PaintDamage::All).scene;
    assert_draws_as_painted(&scene, &fonts, &page(0.));
    let ancestor = transform_of(&scene, block_filled(&scene, GREEN));
    assert!(matches!(ancestor.op, TransformOp::Matrix(_)) && ancestor.parent.is_some(), "the ancestor scrolls with the page");
    assert_eq!(transform_of(&scene, block_filled(&scene, RED)).key, ancestor.key, "the fixed box inside it paints in its space");
    assert_eq!(transform_of(&scene, block_filled(&scene, BLUE)).parent, None, "the viewport's fixed box does not scroll");

    // Both stay right under a compositor scroll, and the site's commit for it is values only.
    let root_key = ScrollKey { placement_id: PLACEMENT, scroll_node: 0 };
    let live = SceneOverrides { scrolls: HashMap::from([(root_key, Point::new(0., 45.))]), ..Default::default() };
    let repainted = page(45.);
    let theirs = rasterize_display_list(&build_display_list(&repainted, repainted.viewport), &Default::default());
    assert!(pixels_of(&scene, &fonts, &live).rgba == theirs.rgba);
    let out = step(&mut emitter, &fonts, &repainted, PaintDamage::Nodes(&[]));
    assert!(matches!(out.delta, Some(SceneDelta::PropertiesOnly { .. })), "{:?}", out.delta);
}

#[test]
fn scene_right_to_left_scrollers_cover_their_negative_range() {
    let fonts = catalog();
    let page = |offset: f32| {
        let mut style = ComputedStyle {
            box_style: BoxStyle { overflow_x: Overflow::Scroll, overflow_y: Overflow::Hidden, ..sized(60., 40., GREEN) },
            ..Default::default()
        };
        Arc::make_mut(&mut style.inherited).direction = Direction::Rtl;
        let scroller = LayoutInputNode::element(2, "div", style, vec![el(3, sized(150., 20., RED), vec![])]);
        let mut tree = layout(&el(1, sized(100., 100., Color::WHITE), vec![scroller]), 100., 100.);
        let at = node_of(&tree, 2);
        tree.nodes[at].scroll_offset = Point::new(offset, 0.);
        tree
    };
    let mut emitter = verifying();
    let scene = emit(&mut emitter, &fonts, &page(0.), PaintDamage::All).scene;
    assert_draws_as_painted(&scene, &fonts, &page(0.));
    let node = scene.property_tree.scrolls.iter().find(|node| node.key.scroll_node != 0).expect("the scroller is a scroll node");
    assert!(node.state.min.x < 0.0 && node.state.max.x == 0.0, "overflow grows to the left: {:?}", node.state);
    let covered = scene.paint_coverage.iter().find(|c| c.key == node.key).expect("its coverage").covered;
    assert_eq!((covered.x, covered.width), (node.container.x + node.state.min.x, node.container.width - node.state.min.x));

    let out = step(&mut emitter, &fonts, &page(-40.), PaintDamage::Nodes(&[]));
    let Some(SceneDelta::PropertiesOnly { scroll_updates, .. }) = &out.delta else { panic!("{:?}", out.delta) };
    assert_eq!(scroll_updates.iter().map(|(key, state)| (key.scroll_node, state.offset.x)).collect::<Vec<_>>(), [(node.key.scroll_node, -40.)]);
}

#[test]
fn scene_planes_of_a_3d_context_stay_in_one_block_with_its_plan() {
    let fonts = catalog();
    let turned = |id: u32, color: Color, angle: f32| {
        let bs = sized(60., 60., color).with_fx(|g| g.transform = vec![makepad_web_css::TransformOp::RotateAxis { axis: [0., 1., 0.], angle }]);
        el(id, BoxStyle { position: Position::Absolute, ..bs }, vec![])
    };
    let mut stage = sized(80., 80., Color::WHITE);
    let ext = stage.ext.get_or_insert_with(Default::default);
    ext.set_extra(PropId::TransformStyle, Some("preserve-3d".into()));
    ext.set_extra(PropId::Perspective, Some("200px".into()));
    // Two planes that cross: each is in front on one side.
    let page = |color| layout(&el(1, sized(100., 100., Color::WHITE), vec![
        el(2, stage.clone(), vec![turned(3, RED, 0.6), turned(4, color, -0.6)]),
    ]), 100., 100.);
    let tree = page(BLUE);
    let mut emitter = verifying();
    let scene = emit(&mut emitter, &fonts, &tree, PaintDamage::All).scene;
    assert_draws_as_painted(&scene, &fonts, &tree);
    let block = scene.blocks.iter().find(|b| b.subplan_3d.is_some()).expect("the 3D context is a block with a plan");
    let plan = block.subplan_3d.as_deref().expect("its plan");
    assert!(plan.planes.len() >= 2, "{plan:?}");
    assert!(matches!(block.items.first(), Some(DisplayItem::PushScene3D)) && matches!(block.items.last(), Some(DisplayItem::PopScene3D)),
        "the context is the whole block");
    for plane in &plan.planes {
        assert!(matches!(block.items[plane.items.0 as usize - 1], DisplayItem::BeginPlane3D(_)));
        assert!(matches!(block.items[plane.items.1 as usize], DisplayItem::EndPlane3D));
    }
    assert_eq!(scene.blocks.iter().filter(|b| b.subplan_3d.is_some()).count(), 1);
    assert!(step(&mut emitter, &fonts, &tree, PaintDamage::Nodes(&[])).delta.is_none());
    let changed = step(&mut emitter, &fonts, &page(GREEN), PaintDamage::Nodes(&[LayoutNodeId(4)]));
    assert_eq!(changed.stats.rebuilt, 1, "an inner plane dirties the containing 3D block");
}

#[test]
fn scene_culling_keeps_what_filters_and_backdrops_read() {
    let fonts = catalog();
    let layer = |id: u32, y: f32, style: BoxStyle| el(id, BoxStyle { position: Position::Absolute, ..style }.with_pos(|g| g.inset.top = LengthOrAuto::px(y)), vec![]);
    let page = |backdrop: bool| {
        let glass = sized(100., 20., Color::TRANSPARENT).with_fx(|g| if backdrop { g.backdrop_filter = vec![Filter::Blur(10.)] });
        layout(&el(1, sized(100., 8000., Color::WHITE), vec![
            layer(2, 60., sized(50., 10., RED).with_fx(|g| g.opacity = 0.9)),
            layer(3, 200., sized(50., 10., GREEN).with_fx(|g| g.opacity = 0.9)),
            // A shadow thrown from far below the view, further than any fixed reach.
            layer(4, 6000., sized(50., 10., BLUE).with_fx(|g| g.filter = vec![Filter::DropShadow { x: 0., y: -5990., blur: 1., color: Color::BLACK }])),
            layer(5, 40., glass.with_pos(|g| g.z_index = Some(5))),
        ]), 100., 50.)
    };
    let view = Rect::new(0., 0., 100., 50.);
    let shown = |tree: &PaintableTree, color: Color| {
        let scene = emit(&mut SceneEmitter::new(SceneLimits::DEFAULT), &fonts, tree, PaintDamage::All).scene;
        let index = SceneIndex::new(&scene);
        let show = SceneSpatial::new(&scene, &index, &SceneOverrides::default()).visible_blocks(view);
        let at = scene.blocks.iter().position(|b| std::ptr::eq(&**b, block_filled(&scene, color))).expect("the block");
        // Drawing only what is kept gives the view's pixels.
        let culled = flatten_scene(&SceneSpatial::new(&scene, &index, &SceneOverrides::default()), &fonts, Some(&show));
        let whole = rasterize_display_list(&build_display_list(tree, tree.viewport), &Default::default());
        assert!(rasterize_display_list(&culled, &Default::default()).rgba == whole.rgba, "culling changed the view");
        show[at]
    };
    let with_glass = page(true);
    assert!(shown(&with_glass, RED), "the backdrop filter reads the box just under the view");
    assert!(!shown(&with_glass, GREEN), "a box out of every filter's reach is culled");
    assert!(shown(&with_glass, BLUE), "a filter's ink is followed as far as it goes");
    assert!(!shown(&page(false), RED), "without the backdrop filter the box under the view is culled");
    let glass = |z| sized(100., 20., Color::TRANSPARENT)
        .with_fx(|g| g.backdrop_filter = vec![Filter::Blur(10.)]).with_pos(|g| g.z_index = Some(z));
    let chain = layout(&el(1, sized(100., 8000., Color::WHITE), vec![
        layer(2, 101., sized(50., 10., RED).with_fx(|g| g.opacity = 0.9)),
        layer(3, 160., sized(50., 10., GREEN).with_fx(|g| g.opacity = 0.9)),
        layer(4, 55., glass(4)),
        layer(5, 40., glass(5)),
    ]), 100., 50.);
    assert!(shown(&chain, RED), "the visible glass reads the next glass, which reads the red box");
    assert!(!shown(&chain, GREEN), "the filter chain still has finite reach");
}

fn region(surface: u64, rect: Rect) -> DisplayItem {
    DisplayItem::SurfaceHitRegion { surface_id: SurfaceId(surface), rect, radii: BorderRadii::ZERO }
}

fn hand_block(id: u64, transform: Option<u32>, bounds: Rect, items: Vec<DisplayItem>) -> Arc<PaintBlock> {
    Arc::new(PaintBlock {
        block_id: PaintBlockId(id), stacking_owner: LayoutBoxId { slot: 0, gen: 0 },
        property: PropertyRef { transform: transform.map(PropertyNodeKey), ..Default::default() },
        local_bounds: bounds, items, text: String::new(), fonts: Vec::new(), resource_gens: Vec::new(), subplan_3d: None,
    })
}

#[test]
fn scene_scroll_rows_skip_distant_runs_and_match_each_blocks_projected_bounds() {
    let view = Rect::new(0., 0., 64., 83.);
    let root = ScrollKey { placement_id: PLACEMENT, scroll_node: 0 };
    let row = |i: u64, y: f32| hand_block(i, Some(1), Rect::new(0., y, 80., 17.375), vec![]);
    let mut blocks: Vec<_> = (1..=513).map(|i| row(i, 17.375 * (i - 1) as f32)).collect();
    blocks[14] = hand_block(15, None, view, vec![]);
    blocks[511] = hand_block(512, Some(1), UNBOUNDED_INK, vec![]);
    let scene = Scene {
        viewport: Size::new(view.width, view.height), blocks: blocks.into(),
        property_tree: Arc::new(PropertyTree {
            transforms: vec![TransformNode {
                key: PropertyNodeKey(1), parent: None, op: TransformOp::Scroll(ScrollNodeId(0)),
                flattens: false, backface_hidden: false,
            }],
            scrolls: vec![ScrollNode {
                key: root, parent: None, transform: None, container: view,
                state: ScrollRangeAndOffset { min: Point::ZERO, max: Point::new(16., 9000.), offset: Point::ZERO },
                wheel: [makepad_web_types::WheelAxis::Scroll; 2],
            }],
            ..Default::default()
        }),
        ..Default::default()
    };
    let check = |scene: &Scene, index: &SceneIndex| {
        scene.validate(PLACEMENT, &SceneLimits::DEFAULT).unwrap();
        let mut live = SceneOverrides::default();
        for y in [0., 17.375, 18.875, 199.333, 4087.5, 8672., 9000.] {
            live.scrolls.insert(root, Point::new(5.5, y));
            let spatial = SceneSpatial::new(scene, index, &live);
            let expected = scene.blocks.iter().enumerate().filter_map(|(i, b)| {
                spatial.block_view_bounds(b).is_none_or(|r| r.intersects(view)).then_some(i)
            }).collect::<Vec<_>>();
            let mut candidates = 0;
            spatial.visit_candidates(view, |_| candidates += 1);
            assert!(candidates < scene.blocks.len() / 2, "{candidates} checked at {y}");
            assert_eq!(spatial.visible_block_indices(view), expected, "scroll {y}");
            let mask = spatial.visible_blocks(view);
            assert_eq!(mask.iter().enumerate().filter_map(|(i,&shown)| shown.then_some(i)).collect::<Vec<_>>(), expected);
        }
    };
    let index = SceneIndex::new(&scene);
    check(&scene, &index);
    let mut patched = scene.clone();
    Arc::make_mut(&mut patched.blocks)[168] = row(169, 12.25);
    check(&patched, &index.patched(&scene, &patched).0);

    // A clipped sidebar has its own moving space. Its descendants must
    // still be culled after a patch, but never by a stale translation
    // when an animation starts scaling or projecting the same run.
    let tree = Arc::make_mut(&mut patched.property_tree);
    tree.transforms.push(TransformNode {
        key: PropertyNodeKey(2), parent: Some(TransformNodeId(0)),
        op: TransformOp::Sticky(StickyConstraint {
            scrollports: [None, Some(ScrollNodeId(0))], natural_rect: Rect::new(0., 2224., 80., 5560.),
            containing_rect: Rect::new(0., 0., 80., 9000.),
            insets: StickyInsets { top: Some(4.5), ..Default::default() },
        }),
        flattens: false, backface_hidden: false,
    });
    tree.transforms.push(TransformNode {
        key: PropertyNodeKey(3), parent: Some(TransformNodeId(1)),
        op: TransformOp::Matrix(TransformValue::IDENTITY), flattens: false, backface_hidden: false,
    });
    tree.clips.push(ClipNode {
        key: PropertyNodeKey(4), parent: None, transform: Some(TransformNodeId(2)),
        value: ClipValue { rect: Rect::new(0., 0., 80., 9000.), radii: BorderRadii::ZERO },
    });
    for block in &mut Arc::make_mut(&mut patched.blocks)[128..448] {
        let property = &mut Arc::make_mut(block).property;
        property.transform = Some(PropertyNodeKey(3));
        property.clip = Some(PropertyNodeKey(4));
    }
    let (sidebar, _) = index.patched(&scene, &patched);
    check(&patched, &sidebar);
    let mut live = SceneOverrides::default();
    live.scrolls.insert(root, Point::new(0., 2358.5));
    live.clips.insert(PropertyNodeKey(4), ClipValue {
        rect: Rect::new(0., 2219.125, 80., 100.), radii: BorderRadii::ZERO,
    });
    for (scale, perspective) in [(1., 0.), (0.25, 0.), (1., -0.0004)] {
        let mut transform = TransformValue::IDENTITY;
        transform.matrix[5] = scale;
        transform.matrix[7] = perspective;
        transform.matrix[13] = (1. - scale) * 2224. - 19.875;
        live.transforms.insert(PropertyNodeKey(3), transform);
        let spatial = SceneSpatial::new(&patched, &sidebar, &live);
        for view in [view, Rect::new(0., -7.375, 64., 83.), Rect::new(0., 11.111, 64., 83.)] {
            let expected = patched.blocks.iter().enumerate().filter_map(|(i, b)| {
                spatial.block_view_bounds(b).is_none_or(|r| r.width > 0. && r.height > 0. && r.intersects(view)).then_some(i)
            }).collect::<Vec<_>>();
            assert_eq!(spatial.visible_block_indices(view), expected, "{scale} {perspective} {view:?}");
        }
    }
}

#[test]
fn a_sheared_backdrop_reads_both_axes_of_a_diagonal_shadow() {
    let view = Rect::new(0., 0., 10., 10.);
    let mut shear = TransformValue::IDENTITY;
    shear.matrix[4] = 1.;
    let filter = DisplayItem::BackdropFilter(Box::new(makepad_web_types::BackdropFilterData {
        rect: view, radii: BorderRadii::ZERO, ops: vec![FilterOp::DropShadow {
            offset: Point::new(-28., -28.), blur: 0., color: RED,
        }],
    }));
    let source = |id, x| {
        let rect = Rect::new(x, 30., 2., 2.);
        hand_block(id, None, rect, vec![DisplayItem::FillRect { rect, color: BLUE, radii: BorderRadii::ZERO }])
    };
    let scene = Scene {
        viewport: Size::new(10., 10.),
        property_tree: Arc::new(PropertyTree { transforms: vec![TransformNode {
            key: PropertyNodeKey(1), parent: None, op: TransformOp::Matrix(shear), flattens: false, backface_hidden: false,
        }], ..Default::default() }),
        blocks: vec![source(1, 63.), source(2, 72.), hand_block(3, Some(1), view, vec![filter])].into(),
        ..Default::default()
    };
    scene.validate(PLACEMENT, &SceneLimits::DEFAULT).expect("valid");
    let index = SceneIndex::new(&scene);
    let spatial = SceneSpatial::new(&scene, &index, &SceneOverrides::default());
    // The local offset (-28,-28) maps to (-56,-28), so (63,30) paints at (7,2).
    assert_eq!(spatial.visible_blocks(view), [true, false, true]);
}

#[test]
fn scene_hits_come_topmost_first_through_planes_and_skip_what_is_excluded() {
    let plane = |z: f32, flip: bool, backface_hidden: bool| {
        let mut matrix = TransformValue::IDENTITY.matrix;
        matrix[14] = z;
        if flip { (matrix[0], matrix[10], matrix[12]) = (-1., -1., 100.); }
        DisplayItem::from(Plane3DData { matrix, bounds: Rect::new(0., 0., 100., 100.), backface_hidden })
    };
    let all = Rect::new(0., 0., 100., 100.);
    let items = vec![
        region(1, all),
        DisplayItem::PushScene3D,
        // The near plane is painted first and still on top of the far one painted after it.
        plane(10., false, false), region(2, all), DisplayItem::EndPlane3D,
        plane(-10., false, false), region(3, all), DisplayItem::EndPlane3D,
        // Turned away with its back hidden: nothing to hit.
        plane(50., true, true), region(4, all), DisplayItem::EndPlane3D,
        DisplayItem::PopScene3D,
        DisplayItem::PushClip { rect: Rect::new(0., 0., 10., 10.), radii: BorderRadii::ZERO }, region(5, all), DisplayItem::PopClip,
    ];
    let scene = Scene {
        viewport: Size::new(100., 100.),
        blocks: vec![hand_block(1, None, all, vec![region(9, all)]), hand_block(2, None, all, items)].into(),
        ..Default::default()
    };
    scene.validate(PLACEMENT, &SceneLimits::DEFAULT).expect("valid");
    let index = SceneIndex::new(&scene);
    let spatial = SceneSpatial::new(&scene, &index, &SceneOverrides::default());
    let surfaces = |at: Point| spatial.hits(at).map(|hit| hit.surface.0).collect::<Vec<_>>();
    assert_eq!(surfaces(Point::new(50., 50.)), [2, 3, 1, 9], "outside the clip, back to front reversed, nearer plane first");
    assert_eq!(surfaces(Point::new(5., 5.)), [5, 2, 3, 1, 9]);

    // What is under the things already seen, with no copy of the scene.
    let mut seen: Vec<SceneHit> = Vec::new();
    while let Some(hit) = spatial.hit_excluding(Point::new(5., 5.), |hit| seen.contains(hit)) {
        seen.push(hit);
    }
    assert_eq!(seen.iter().map(|hit| hit.surface.0).collect::<Vec<_>>(), [5, 2, 3, 1, 9]);
    assert_eq!(spatial.hit_excluding(Point::new(50., 50.), |hit| hit.block == 1).map(|hit| hit.surface.0), Some(9));
}

#[test]
fn scene_wheels_reach_scrollers_through_rotation_and_perspective() {
    let viewport = Size::new(300., 300.);
    let scene_with = |matrix: [f32; 16]| {
        let scroll = |node: u32, parent: Option<u32>, transform: Option<u32>, container: Rect| ScrollNode {
            key: ScrollKey { placement_id: PLACEMENT, scroll_node: node },
            parent: parent.map(ScrollNodeId), transform: transform.map(TransformNodeId), container,
            state: ScrollRangeAndOffset { min: Point::ZERO, max: Point::new(500., 500.), offset: Point::ZERO }, wheel: [makepad_web_types::WheelAxis::Scroll, makepad_web_types::WheelAxis::Contain],
        };
        let transform = |key: u32, parent: Option<u32>, op: TransformOp| {
            TransformNode { key: PropertyNodeKey(key), parent: parent.map(TransformNodeId), op, flattens: false, backface_hidden: false }
        };
        let tree = PropertyTree {
            transforms: vec![
                transform(1, None, TransformOp::Scroll(ScrollNodeId(0))),
                transform(2, Some(0), TransformOp::Matrix(TransformValue { matrix })),
                transform(3, Some(1), TransformOp::Scroll(ScrollNodeId(1))),
            ],
            scrolls: vec![
                scroll(0, None, None, Rect::new(0., 0., 300., 300.)),
                scroll(1, Some(0), Some(1), Rect::new(0., 0., 100., 100.)),
            ],
            ..Default::default()
        };
        let inner = PropertyRef { transform: Some(PropertyNodeKey(3)), ..Default::default() };
        Scene {
            viewport,
            blocks: vec![hand_block(1, Some(1), Rect::new(0., 0., 300., 300.), Vec::new()), hand_block(2, Some(3), Rect::new(0., 0., 50., 50.), Vec::new())].into(),
            property_tree: Arc::new(tree),
            wheel_regions: vec![WheelRegion { rect: Rect::new(0., 0., 50., 50.), property: inner, handling: WheelHandling::Cancelable }].into(),
            ..Default::default()
        }
    };
    // A quarter turn about the origin, moved 200 right: (x, y) lands on (200 - y, x).
    let turned = scene_with([0., 1., 0., 0., -1., 0., 0., 0., 0., 0., 1., 0., 200., 0., 0., 1.]);
    turned.validate(PLACEMENT, &SceneLimits::DEFAULT).expect("valid");
    let index = SceneIndex::new(&turned);
    let spatial = SceneSpatial::new(&turned, &index, &SceneOverrides::default());
    let keys = |route: &crate::WheelRoute| route.steps.iter().map(|step| step.scroll.scroll_node).collect::<Vec<_>>();
    // Over the scroller's content: a wheel down the screen runs along the scroller's x.
    let route = spatial.wheel_route(Point::new(180., 10.), Point::new(0., 10.));
    assert_eq!((keys(&route), route.handling), (vec![1, 0], Some(WheelHandling::Cancelable)));
    let near = |a: Point, b: Point| (a.x - b.x).abs() < 1e-3 && (a.y - b.y).abs() < 1e-3;
    assert!(near(route.steps[0].delta, Point::new(10., 0.)), "{:?}", route.steps[0]);
    assert!(near(route.steps[1].delta, Point::new(0., 10.)));
    assert_eq!(route.steps[0].chain, [true, false]);
    // Over the scrollport where it has no content: still the scroller, and no region.
    let route = spatial.wheel_route(Point::new(120., 80.), Point::new(0., 10.));
    assert_eq!((keys(&route), route.handling), (vec![1, 0], None));
    // Outside it: the document.
    assert_eq!(keys(&spatial.wheel_route(Point::new(250., 250.), Point::new(0., 10.))), [0]);

    // Under perspective the same wheel is a different length at different places: each end
    // of its vector is carried back through the transform.
    let tilted = scene_with([1., 0., 0., 0.004, 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.]);
    tilted.validate(PLACEMENT, &SceneLimits::DEFAULT).expect("valid");
    let index = SceneIndex::new(&tilted);
    let spatial = SceneSpatial::new(&tilted, &index, &SceneOverrides::default());
    let space = spatial.space(Some(PropertyNodeKey(2)));
    for at in [Point::new(10., 10.), Point::new(40., 30.)] {
        let delta = Point::new(6., 8.);
        let route = spatial.wheel_route(at, delta);
        let (from, to) = (crate::unproject(&space, at).expect("in front").0, crate::unproject(&space, Point::new(at.x + delta.x, at.y + delta.y)).expect("in front").0);
        assert_eq!(keys(&route), [1, 0]);
        assert!(near(route.steps[0].delta, Point::new(to.x - from.x, to.y - from.y)));
        assert!(!near(route.steps[0].delta, delta), "perspective stretches the wheel");
    }
    let (a, b) = (spatial.wheel_route(Point::new(10., 10.), Point::new(6., 8.)), spatial.wheel_route(Point::new(40., 30.), Point::new(6., 8.)));
    assert!(!near(a.steps[0].delta, b.steps[0].delta), "and by a different amount at each place");
}

#[test]
fn scene_wheels_over_painted_scrollers_are_settled_or_the_sites() {
    let fonts = catalog();
    let scroller = |id: u32| {
        el(id, BoxStyle { overflow_y: Overflow::Scroll, ..sized(50., 40., GREEN) }, vec![el(id + 1, sized(30., 90., BLUE), vec![])])
    };
    let route = |scene: &Scene, at: Point| {
        let index = SceneIndex::new(scene);
        SceneSpatial::new(scene, &index, &SceneOverrides::default()).wheel_route(at, Point::new(0., 10.))
    };
    let keys = |route: &crate::WheelRoute| route.steps.iter().map(|step| step.scroll.scroll_node).collect::<Vec<_>>();
    let painted = |root: &LayoutInputNode| {
        let tree = layout(root, 100., 100.);
        let scene = emit(&mut SceneEmitter::new(SceneLimits::DEFAULT), &fonts, &tree, PaintDamage::All).scene;
        assert_draws_as_painted(&scene, &fonts, &tree);
        scene
    };

    // Two boxes painted after the scroller, one on each side of it: their block may have ink
    // over it, so the site targets a wheel there. Away from them the document scrolls at once.
    let scene = painted(&el(1, sized(100., 300., Color::WHITE), vec![
        scroller(2),
        el(4, placed(60., 0., 20., 20., RED), vec![]),
        el(5, placed(0., 50., 20., 20., RED), vec![]),
    ]));
    assert_eq!(scene.property_tree.scrolls.len(), 2);
    let over = route(&scene, Point::new(25., 20.));
    assert!(over.site_targets && over.handling.is_none());
    let away = route(&scene, Point::new(90., 90.));
    assert_eq!((keys(&away), away.site_targets, away.handling), (vec![0], false, None));

    // The port extends farther than its ancestor's clip. Its clipped
    // part cannot take the wheel, even where the port itself is blank.
    let narrow = BoxStyle { overflow_x: Overflow::Clip, overflow_y: Overflow::Clip, ..sized(20., 40., GREEN) };
    let scene = painted(&el(1, sized(100., 300., Color::WHITE), vec![el(2, narrow, vec![scroller(3)])]));
    assert_eq!(route(&scene, Point::new(10., 20.)).steps.len(), 2);
    let clipped = route(&scene, Point::new(42., 20.));
    assert_eq!((keys(&clipped), clipped.site_targets), (vec![0], false));

    // A scroller under a clip path is written into the items: only the site can scroll it,
    // and a wheel over it is the site's.
    let square = [(0., 0.), (100., 0.), (100., 100.), (0., 100.)].map(|(x, y)| (LengthPercentage::Px(x), LengthPercentage::Px(y)));
    let clipped = sized(100., 100., Color::WHITE)
        .with_fx(|g| g.clip_path = makepad_web_css::ClipPath::Polygon { even_odd: false, points: square.to_vec() });
    let scene = painted(&el(1, sized(100., 300., Color::WHITE), vec![el(2, clipped, vec![scroller(3)])]));
    assert_eq!(scene.property_tree.scrolls.len(), 1, "the viewport alone is a scroll node");
    let over = route(&scene, Point::new(25., 20.));
    assert_eq!((keys(&over), over.handling), (vec![0], Some(WheelHandling::SiteScroll)));
}

#[test]
fn scene_page_zoom_scales_and_pinch_also_moves() {
    let page = ViewTransform { dpi: 2.0, page_zoom: 1.5, pinch_scale: 1.0, pinch_origin: Point::ZERO };
    let pinch = ViewTransform { dpi: 2.0, page_zoom: 1.0, pinch_scale: 1.5, pinch_origin: Point::new(40., 10.) };
    assert_eq!(page.scale(), pinch.scale());
    assert_eq!(page.to_scene(Point::new(300., 150.)), Point::new(100., 50.));
    assert_eq!(pinch.to_scene(Point::new(300., 150.)), Point::new(140., 60.));
    assert_eq!(pinch.to_device(Point::new(140., 60.)), Point::new(300., 150.));
    assert_eq!(pinch.delta_to_scene(Point::new(30., 0.)), page.delta_to_scene(Point::new(30., 0.)));
}

#[test]
fn scene_splices_reach_every_reordering_without_resending_kept_blocks() {
    let block = |id: u64| hand_block(id, None, Rect::ZERO, Vec::new());
    let old: Vec<Arc<PaintBlock>> = (1..=4).map(block).collect();
    let fresh = block(9);
    let base = Scene { blocks: old.clone().into(), ..Default::default() };
    let mut orders = vec![vec![0usize, 1, 2, 3]];
    for at in 0..4 {
        for order in orders.clone() {
            for swap in at + 1..4 {
                let mut order = order.clone();
                order.swap(at, swap);
                orders.push(order);
            }
        }
    }
    assert_eq!(orders.len(), 24);
    for order in &orders {
        for kept in 0u32..16 {
            for insert in 0..=4usize {
                let mut new: Vec<Arc<PaintBlock>> = order.iter().filter(|at| kept & (1 << **at) != 0).map(|at| old[*at].clone()).collect();
                if insert <= new.len() { new.insert(insert, fresh.clone()); }
                let ops = splice(&old, &new);
                let sent = ops.iter().flat_map(|op| match op {
                    BlockSpliceOp::ReplaceRange { blocks, .. } => blocks.clone(),
                    BlockSpliceOp::KeepBlock(_) => Vec::new(),
                }).all(|sent| sent.block_id == PaintBlockId(9));
                assert!(sent, "a kept block was sent again: {ops:?}");
                let delta = SceneDelta::PatchBlocks {
                    property_tree: Arc::default(), ops, wheel_regions: Arc::from([]), embedded_surfaces: Arc::from([]),
                    anim_tracks: Arc::from([]), paint_coverage: Arc::from([]),
                };
                let applied = base.apply(PLACEMENT, &delta, &SceneLimits::DEFAULT).expect("the splice applies");
                let ids = |blocks: &[Arc<PaintBlock>]| blocks.iter().map(|b| b.block_id.0).collect::<Vec<_>>();
                assert_eq!(ids(&applied.blocks), ids(&new));
            }
        }
    }
}

#[test]
fn scene_node_hit_test_passes_over_excluded_elements_without_a_copy() {
    let root = el(1, sized(100., 100., Color::WHITE), vec![
        el(2, placed(10., 10., 60., 60., RED), vec![el(3, sized(30., 30., BLUE), vec![LayoutInputNode::text(4, "ab")])]),
        el(5, placed(40., 40., 50., 50., GREEN), vec![]),
    ]);
    let tree = layout(&root, 100., 100.);
    let fresh = PaintIndex::build(&tree);
    // An index of another tree sends the test down the plain walk: both pass over the same.
    let stale = PaintIndex::build(&layout(&el(1, sized(10., 10., Color::WHITE), vec![]), 100., 100.));
    for index in [&fresh, &stale] {
        let stack = |at: Point| {
            let mut found: Vec<u32> = Vec::new();
            loop {
                let seen = found.clone();
                match crate::hit_test_excluding(&tree, index, at, &mut |id| seen.contains(&id.0)) {
                    Some(hit) => found.push(hit.node.0),
                    None => break found,
                }
            }
        };
        assert_eq!(stack(Point::new(50., 50.)), [5, 2, 1]);
        assert_eq!(stack(Point::new(20., 20.)), [3, 2, 1]);
        assert_eq!(crate::hit_test_indexed(&tree, index, Point::new(50., 50.)).map(|hit| hit.node.0), Some(5));
    }
}
