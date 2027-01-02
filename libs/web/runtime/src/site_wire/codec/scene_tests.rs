#![forbid(unsafe_code)]
//! Scene commits on the wire: what comes back as it was sent, and what a hostile site cannot
//! get installed.
use super::*;
use wt::display_list::{CompositorAnimTrack, CompositorKeyframe, CompositorValue, TimelineBinding};
use wt::{
    BlendMode, BlockSpliceOp, BorderRadii, BorderStyle, BoxShadowData, CanvasHandle, ClipNode, ClipNodeId, ClipShape, ClipValue,
    Color, DecorationStyle, DisplayItem, EdgeSizes, EffectNode, EffectValue, ExternalSurfaceId, FilterOp, FontTableId,
    FormControlData, FormControlKind, GradientFill, GradientKind, GradientStop, ImageHandle, InternedFontId, LayoutBoxId,
    PaintBlock, PaintBlockId, PaintPlan3d, PictureRef, Plane3d, Point, PropertyNodeKey, PropertyRef, PropertyTree, Rect,
    ResourceGenRef, Scene, SceneCommit, SceneDelta, SceneHead, SceneLimits, SceneRejection, SceneResource, ScrollKey, ScrollNode,
    ScrollNodeId, ScrollRangeAndOffset, ScrollSync, ScrollportCoverage, Size, StickyConstraint, StickyInsets, SurfaceId, SvgHandle,
    SyncScrolls, TextDecoration, TextSpan, TransformNode, TransformNodeId, TransformOp, TransformValue, VideoHandle,
    WheelHandling, WheelRegion,
};

const PLACEMENT: u64 = 7;
const LIMITS: SceneLimits = SceneLimits::DEFAULT;
const IDENTITY: [f32; 16] = TransformValue::IDENTITY.matrix;

fn matrix_node(key: u32, parent: Option<u32>) -> TransformNode {
    TransformNode {
        key: PropertyNodeKey(key), parent: parent.map(TransformNodeId), op: TransformOp::Matrix(TransformValue::IDENTITY),
        flattens: true, backface_hidden: false,
    }
}

/// A root scroller that scrolls leftwards from zero, a nested scroller with a sticky header
/// and a held one, and a blurred group clipped to the nested scrollport.
fn tree() -> PropertyTree {
    let scroll = |node: u32, parent: Option<u32>, space: Option<u32>| ScrollNode {
        key: ScrollKey { placement_id: PLACEMENT, scroll_node: node }, parent: parent.map(ScrollNodeId),
        transform: space.map(TransformNodeId), container: Rect::new(0., 0., 300., 200.),
        state: ScrollRangeAndOffset { min: Point::new(-400., 0.), max: Point::new(0., 900.), offset: Point::new(-120., 10.) },
        wheel: if parent.is_some() { [wt::WheelAxis::PassThrough, wt::WheelAxis::Block] }
            else { [wt::WheelAxis::Scroll, wt::WheelAxis::Contain] },
    };
    let ports = [None, Some(ScrollNodeId(1))];
    PropertyTree {
        transforms: vec![
            TransformNode { op: TransformOp::Scroll(ScrollNodeId(0)), ..matrix_node(1, None) },
            matrix_node(2, Some(0)),
            TransformNode { op: TransformOp::Scroll(ScrollNodeId(1)), ..matrix_node(3, Some(1)) },
            TransformNode {
                op: TransformOp::Sticky(StickyConstraint {
                    scrollports: ports, natural_rect: Rect::new(0., 40., 300., 20.), containing_rect: Rect::new(0., 0., 300., 1100.),
                    insets: StickyInsets { top: Some(0.), end_wins_y: true, ..Default::default() },
                }),
                ..matrix_node(4, Some(2))
            },
            TransformNode { op: TransformOp::StickyHeld { offset: Point::new(0., 12.), scrollports: ports }, ..matrix_node(5, Some(2)) },
        ],
        clips: vec![ClipNode {
            key: PropertyNodeKey(1), parent: None, transform: Some(TransformNodeId(1)),
            value: ClipValue { rect: Rect::new(0., 0., 300., 200.), radii: BorderRadii::all(4.) },
        }],
        effects: vec![EffectNode {
            key: PropertyNodeKey(1), parent: None, transform: Some(TransformNodeId(1)), clip: Some(ClipNodeId(0)),
            value: EffectValue {
                opacity: 0.5, blend: BlendMode::Multiply, isolate: true, filters: vec![FilterOp::Blur(2.)],
                backdrop_filters: vec![FilterOp::ColorMatrix([0.25; 20])],
            },
        }],
        scrolls: vec![scroll(0, None, None), scroll(9, Some(0), Some(1))],
    }
}

fn property() -> PropertyRef {
    PropertyRef { transform: Some(PropertyNodeKey(3)), clip: Some(PropertyNodeKey(1)), effect: Some(PropertyNodeKey(1)) }
}

/// One of every paint item a block may hold, balanced, with the resources they draw.
fn every_item() -> (Vec<DisplayItem>, Vec<ResourceGenRef>) {
    let r = Rect::new(1., 2., 30., 40.);
    let radii = BorderRadii::all(2.);
    let svg = SvgHandle(3);
    let surface = SurfaceId(12);
    let items = vec![
        DisplayItem::PushClip { rect: r, radii },
        DisplayItem::push_clip_shape(ClipShape::Polygon { points: vec![Point::ZERO, Point::new(4., 0.), Point::new(0., 4.)], even_odd: true }),
        DisplayItem::push_clip_shape(ClipShape::Ellipse { center: Point::new(2., 2.), radii: Size::new(1., 2.) }),
        DisplayItem::push_svg_clip_path(r, svg, "clip"),
        DisplayItem::PopClip, DisplayItem::PopClip, DisplayItem::PopClip,
        DisplayItem::push_filter(r, vec![
            FilterOp::Blur(2.), FilterOp::ColorMatrix([0.5; 20]),
            FilterOp::DropShadow { offset: Point::new(1., 1.), blur: 3., color: Color::BLACK },
        ]),
        DisplayItem::push_svg_filter(r, r, svg, "url(#f)", Color::WHITE),
        DisplayItem::PopFilter, DisplayItem::PopFilter,
        DisplayItem::backdrop_filter(r, radii, vec![FilterOp::Blur(4.)]),
        DisplayItem::PushOpacity(0.5),
        DisplayItem::SetImageRendering { pixelated: true },
        DisplayItem::PushMask { bounds: r }, DisplayItem::MaskSource { luminance: true }, DisplayItem::PopMask,
        DisplayItem::push_svg_mask(r, r, svg, "mask", Some(false)), DisplayItem::PopMask,
        DisplayItem::PushGroup { blend: BlendMode::Luminosity, isolate: true },
        DisplayItem::PushTransform([1., 0., 0., 1., 5., 6.]),
        DisplayItem::push_transform_3d(IDENTITY, true),
        DisplayItem::PushScene3D, DisplayItem::begin_plane_3d(IDENTITY, r, false), DisplayItem::EndPlane3D, DisplayItem::PopScene3D,
        DisplayItem::PopTransform3D, DisplayItem::PopTransform, DisplayItem::PopGroup, DisplayItem::PopOpacity,
        DisplayItem::FillRect { rect: r, color: Color::rgba(1, 2, 3, 4), radii },
        DisplayItem::fill_gradient(r, radii, r, Size::new(30., 40.), GradientFill {
            kind: GradientKind::Conic { center: Point::new(1., 1.), from_deg: 30. },
            stops: vec![GradientStop { offset: 0., color: Color::BLACK }, GradientStop { offset: 1., color: Color::WHITE }],
            repeating: true,
        }),
        DisplayItem::fill_gradient(r, radii, r, Size::ZERO, GradientFill {
            kind: GradientKind::Radial { center: Point::new(1., 1.), radii: Size::new(2., 3.) }, stops: Vec::new(), repeating: false,
        }),
        DisplayItem::fill_gradient(r, radii, r, Size::ZERO, GradientFill {
            kind: GradientKind::Linear { angle_deg: 90. }, stops: Vec::new(), repeating: false,
        }),
        DisplayItem::fill_image(r, radii, r, Size::ZERO, PictureRef::Svg(svg)),
        DisplayItem::fill_image(r, radii, r, Size::ZERO, PictureRef::Image(ImageHandle(5))),
        BoxShadowData { rect: r, offset: Point::new(1., 2.), blur: 3., spread: 4., color: Color::BLACK, radii, inset: true }.into(),
        DisplayItem::border(r, EdgeSizes::all(1.), [Color::BLACK, Color::WHITE, Color::BLACK, Color::WHITE],
            [BorderStyle::Solid, BorderStyle::Dashed, BorderStyle::Dotted, BorderStyle::Double], radii),
        DisplayItem::TextRun {
            pos: Point::new(1., 2.), max_width: 90., span: TextSpan { start: 0, len: 6 }, font_id: FontTableId(1), color: Color::BLACK,
            decoration: TextDecoration { underline: true, style: DecorationStyle::Wavy, thickness: Some(1.5), ..Default::default() }.boxed(),
        },
        DisplayItem::TextRun {
            pos: Point::ZERO, max_width: 0., span: TextSpan { start: 6, len: 6 }, font_id: FontTableId(0), color: Color::WHITE, decoration: None,
        },
        DisplayItem::DrawImage { rect: r, image: ImageHandle(5) },
        DisplayItem::DrawSvg { rect: r, svg },
        DisplayItem::SurfaceHitRegion { surface_id: surface, rect: r, radii },
        DisplayItem::EmbedSurface { surface_id: surface, rect: r, clip_radii: radii },
        DisplayItem::DrawCanvas { rect: r, canvas: CanvasHandle(8) },
        DisplayItem::DrawVideo { rect: r, video: VideoHandle(9) },
        FormControlData {
            rect: r, font_size: 13., disabled: false, face: true, accent: Some(Color::BLACK), ink: Color::BLACK,
            kind: FormControlKind::TextInput { value: "v".into(), placeholder: "p".into(), password: false, focused: true, caret: 1 },
        }.into(),
        FormControlData {
            rect: r, font_size: 13., disabled: true, face: false, accent: None, ink: Color::WHITE,
            kind: FormControlKind::Range { value: 0.5, focused: false, active: true },
        }.into(),
        DisplayItem::PopClip,
    ];
    let resources = [
        SceneResource::Image(ImageHandle(5)), SceneResource::Svg(svg),
        SceneResource::Surface(ExternalSurfaceId::Embedded(surface)), SceneResource::Surface(ExternalSurfaceId::Canvas(CanvasHandle(8))),
        SceneResource::Surface(ExternalSurfaceId::Video(VideoHandle(9))),
    ];
    (items, resources.into_iter().zip(1u64..).map(|(resource, gen)| ResourceGenRef { resource, gen }).collect())
}

fn block(id: u64) -> PaintBlock {
    let (items, resource_gens) = every_item();
    PaintBlock {
        block_id: PaintBlockId(id), stacking_owner: LayoutBoxId { slot: id as u32, gen: 3 }, property: property(),
        local_bounds: Rect::new(0., 0., 300., 40.), items, text: "héllowörld".into(),
        fonts: vec![InternedFontId { catalog_gen: 2, index: 0 }, InternedFontId { catalog_gen: 2, index: 7 }], resource_gens,
        subplan_3d: Some(Box::new(PaintPlan3d {
            clip: Some(Rect::new(0., 0., 30., 40.)),
            planes: vec![Plane3d { matrix: IDENTITY, bounds: Rect::new(0., 0., 30., 40.), backface_hidden: true, items: (23, 25) }],
        })),
    }
}

fn blocks(ids: &[u64]) -> Vec<Arc<PaintBlock>> {
    ids.iter().map(|&id| Arc::new(block(id))).collect()
}

fn scene(ids: &[u64]) -> Scene {
    let frame = |offset: f32| CompositorKeyframe {
        offset, value: CompositorValue::Transform([1., 0., 0., 1., offset * 40., 0.]), easing: [0., 0., 1., 1.],
    };
    Scene {
        viewport: Size::new(300., 200.), dpi: 2., background: Color::WHITE, blocks: blocks(ids).into(), property_tree: Arc::new(tree()),
        scrollbars: wt::Scrollbars { tracks: [wt::ScrollTrack::Never, wt::ScrollTrack::Always], thickness: 6., colors: Some([Color::WHITE, Color::BLACK]),
            left: true, gutters: Size::new(6., 0.), reversed: [true, false] },
        wheel_regions: Arc::from([WheelRegion { rect: Rect::new(0., 0., 300., 50.), property: property(), handling: WheelHandling::Cancelable }]),
        embedded_surfaces: Arc::from([wt::scene::EmbeddedSurfacePlacement {
            surface_id: SurfaceId(12), frame_id: 4, content_rect: Rect::new(1., 2., 30., 40.), clip_radii: BorderRadii::all(2.),
            property: property(), block: PaintBlockId(ids[0]), hit_test_exempt: true,
        }]),
        anim_tracks: Arc::from([CompositorAnimTrack {
            id: 1, node: 2, timeline: TimelineBinding::ViewTimeline { scroller_node: 9, horizontal: true, start_px: 0., end_px: 900. },
            elapsed_ms: 1.5, duration_ms: 100., playback_rate: 1., iterations: Some(2.), reverse: false, alternate: true,
            easing: [0., 0., 1., 1.], keyframes: vec![frame(0.), frame(1.)],
        }]),
        paint_coverage: Arc::from([ScrollportCoverage {
            key: ScrollKey { placement_id: PLACEMENT, scroll_node: 9 }, covered: Rect::new(-400., 0., 700., 600.),
        }]),
    }
}

fn commit(base: u64, new: u64, delta: SceneDelta) -> SceneCommit {
    SceneCommit {
        placement_id: PLACEMENT, doc_incarnation: 2, nav_epoch: 3, surface_id: SurfaceId(11), base_scene_rev: base, new_scene_rev: new,
        resource_rev: 5, render_cycle: 20, ack_scroll_seq: 6, ack_wheel_seq: 8, scroll_epoch: 1, delta,
    }
}

fn full(ids: &[u64]) -> SceneCommit {
    commit(0, 5, SceneDelta::Full(Arc::new(scene(ids))))
}

fn patch(ops: Vec<BlockSpliceOp>) -> SceneDelta {
    let base = scene(&[1]);
    SceneDelta::PatchBlocks {
        property_tree: base.property_tree, ops, wheel_regions: base.wheel_regions, embedded_surfaces: Arc::from([]),
        anim_tracks: base.anim_tracks, paint_coverage: base.paint_coverage,
    }
}

fn properties() -> SceneDelta {
    SceneDelta::PropertiesOnly {
        transform_updates: vec![(PropertyNodeKey(2), TransformValue { matrix: [2.; 16] })],
        clip_updates: vec![(PropertyNodeKey(1), ClipValue { rect: Rect::new(1., 2., 3., 4.), radii: BorderRadii::ZERO })],
        effect_updates: vec![(PropertyNodeKey(1), EffectValue {
            opacity: 0.25, blend: BlendMode::Multiply, isolate: true, filters: vec![FilterOp::Blur(6.)],
            backdrop_filters: vec![FilterOp::ColorMatrix([0.75; 20])],
        })],
        scroll_updates: vec![(ScrollKey { placement_id: PLACEMENT, scroll_node: 9 }, ScrollRangeAndOffset {
            min: Point::new(-900., 0.), max: Point::new(0., 10.), offset: Point::new(-880., 0.),
        })],
        anim_tracks: Some(Arc::from([])),
    }
}

/// Why the decoder refuses the commit once it is on the wire.
fn refused(commit: &SceneCommit) -> String {
    match decode_scene_commit(&encode_scene_commit(commit).unwrap()) {
        Err(SiteError::InvalidMessage(why)) => why,
        other => panic!("{other:?}"),
    }
}

/// A whole-scene commit after `edit` changed its scene.
fn full_with(edit: impl FnOnce(&mut Scene)) -> SceneCommit {
    let mut scene = scene(&[1, 2]);
    edit(&mut scene);
    commit(0, 5, SceneDelta::Full(Arc::new(scene)))
}

fn with_tree(edit: impl FnOnce(&mut PropertyTree)) -> SceneCommit {
    full_with(|scene| edit(Arc::make_mut(&mut scene.property_tree)))
}

fn with_block(edit: impl FnOnce(&mut PaintBlock)) -> SceneCommit {
    full_with(|scene| {
        let mut first = block(1);
        edit(&mut first);
        scene.blocks = [Arc::new(first), Arc::new(block(2))].into();
    })
}

/// The frame with its first `find` replaced by `put`.
fn spliced(frame: &[u8], find: &[u8], put: &[u8]) -> Vec<u8> {
    let at = frame.windows(find.len()).position(|window| window == find).expect("pattern in frame");
    [&frame[..at], put, &frame[at + find.len()..]].concat()
}

#[test]
fn scene_commits_round_trip_in_their_own_wire_version_and_install_in_order() {
    let first = full(&[1, 2, 3]);
    let bytes = encode_scene_commit(&first).unwrap();
    assert_eq!(bytes[..4], [SITE_WIRE_MAGIC, SCENE_WIRE_VERSION, WIRE_KIND_SCENE_COMMIT, 0]);
    let decoded = decode_scene_commit(&bytes).unwrap();
    assert_eq!(decoded, first);
    let SceneDelta::Full(installed) = &decoded.delta else { panic!() };

    let replace = |start, end, ids: &[u64]| BlockSpliceOp::ReplaceRange { start, end, blocks: blocks(ids) };
    let moved = commit(5, 6, patch(vec![BlockSpliceOp::KeepBlock(PaintBlockId(3)), replace(1, 3, &[7])]));
    let tweaked = commit(6, 7, properties());
    let mut head = SceneHead { placement_id: PLACEMENT, doc_incarnation: 2, nav_epoch: 3, surface_id: SurfaceId(11), scene_rev: 5, resource_rev: 5 };
    let mut scene = Scene::clone(installed);
    for sent in [&moved, &tweaked] {
        let arrived = decode_scene_commit(&encode_scene_commit(sent).unwrap()).unwrap();
        assert_eq!(&arrived, sent);
        assert_eq!(head.admits(&arrived), Ok(()));
        scene = scene.apply(PLACEMENT, &arrived.delta, &LIMITS).unwrap();
        head.scene_rev = arrived.new_scene_rev;
    }
    assert_eq!(scene.blocks.iter().map(|block| block.block_id.0).collect::<Vec<_>>(), [3, 1, 7]);
    assert!(Arc::ptr_eq(&scene.blocks[1], &installed.blocks[0]), "a block the patches kept was never sent again");
    assert_eq!(scene.property_tree.scrolls[1].state.offset.x, -880., "an offset below zero survives the wire");
    // The first patch again: its base is two revisions back, so the receiver asks for a whole scene.
    assert_eq!(head.admits(&decode_scene_commit(&encode_scene_commit(&moved).unwrap()).unwrap()),
        Err(SceneRejection::MissingBase { installed: 7, base: 5 }));

    let sync = SyncScrolls {
        placement_id: PLACEMENT, doc_incarnation: 2, nav_epoch: 3, scroll_epoch: 1, scroll_seq: 9,
        updates: vec![ScrollSync { key: ScrollKey { placement_id: PLACEMENT, scroll_node: 9 }, offset: Point::new(-350.5, 12.), seq: 4 }],
    };
    let sync_bytes = encode_sync_scrolls(&sync).unwrap();
    assert_eq!(sync_bytes[..4], [SITE_WIRE_MAGIC, SCENE_WIRE_VERSION, WIRE_KIND_SYNC_SCROLLS, 0]);
    assert_eq!(decode_sync_scrolls(&sync_bytes).unwrap(), sync);

    // Scene records and the frames before them never pass for each other.
    let mut older = bytes.clone();
    older[1] = SITE_WIRE_VERSION;
    assert_eq!(decode_scene_commit(&older), Err(SiteError::ProtocolMismatch { expected: SCENE_WIRE_VERSION, found: SITE_WIRE_VERSION }));
    assert!(matches!(decode_event(&bytes), Err(SiteError::ProtocolMismatch { expected: SITE_WIRE_VERSION, found: SCENE_WIRE_VERSION })));
    assert!(decode_sync_scrolls(&bytes).is_err() && decode_scene_commit(&sync_bytes).is_err(), "one kind is not the other");
    let legacy = SiteEvent::Frame(CommittedFrame { frame_rev: 5, surface_id: SurfaceId(11), ..Default::default() });
    let legacy_bytes = encode_event(&legacy).unwrap();
    assert_eq!(legacy_bytes[1], SITE_WIRE_VERSION, "a display-list frame is written as it always was");
    assert!(matches!(decode_event(&legacy_bytes), Ok(SiteEvent::Frame(frame)) if frame.frame_rev == 5));
    assert!(decode_scene_commit(&legacy_bytes).is_err());
}

#[test]
fn a_hostile_property_tree_never_decodes() {
    assert_eq!(refused(&with_tree(|t| t.transforms[1].parent = Some(TransformNodeId(1)))), "transform node 1 does not follow its parent");
    assert_eq!(refused(&with_tree(|t| t.transforms[0].parent = Some(TransformNodeId(4)))), "transform node 0 does not follow its parent",
        "a parent further on closes a loop");
    assert_eq!(refused(&with_tree(|t| t.clips[0].parent = Some(ClipNodeId(0)))), "clip node 0 does not follow its parent");
    assert_eq!(refused(&with_tree(|t| t.scrolls[0].parent = Some(ScrollNodeId(1)))), "scroll node 0 does not follow its parent");
    assert_eq!(refused(&with_tree(|t| t.scrolls[1].transform = Some(TransformNodeId(2)))), "transform node 2 does not follow its parent",
        "a scrollport inside the content it scrolls");
    let chain = |len: u32| with_tree(|t| t.transforms.extend((0..len).map(|i| matrix_node(100 + i, Some(4 + i)))));
    // The chain hangs under a node four deep.
    let deepest = LIMITS.max_property_depth - 4;
    assert!(decode_scene_commit(&encode_scene_commit(&chain(deepest)).unwrap()).is_ok());
    assert_eq!(refused(&chain(deepest + 1)), format!("transform node {} is nested too deep", 5 + deepest));

    let nan = |t: &mut PropertyTree| t.transforms[1].op = TransformOp::Matrix(TransformValue { matrix: [f32::NAN; 16] });
    assert_eq!(refused(&with_tree(nan)), "scene transform is not finite");
    assert_eq!(refused(&with_tree(|t| t.clips[0].value.rect.width = f32::INFINITY)), "scene clip is not finite");
    assert_eq!(refused(&with_tree(|t| t.effects[0].value.filters = vec![FilterOp::Blur(f32::NEG_INFINITY)])), "scene effect filter is not finite");
    assert_eq!(refused(&with_tree(|t| t.effects[0].value.opacity = 2.)), "scene effect opacity is out of range");
    assert_eq!(refused(&with_tree(|t| t.scrolls[1].state.max.y = f32::NAN)), "scene scroll range is not finite");
    assert_eq!(refused(&with_tree(|t| t.scrolls[1].state.offset.x = 1.)), "scene scroll range is out of range");
    assert_eq!(refused(&with_tree(|t| t.scrolls[1].key.placement_id = 8)), "scene scroll placement names nothing",
        "another placement's scroller");
    assert_eq!(refused(&with_tree(|t| t.transforms[2].op = TransformOp::Scroll(ScrollNodeId(2)))), "scene transform scroll node names nothing");
    assert_eq!(refused(&with_tree(|t| t.effects[0].clip = Some(ClipNodeId(9)))), "scene effect clip names nothing");
    assert_eq!(refused(&with_tree(|t| t.transforms[4].key = PropertyNodeKey(1))), "scene transform key appears twice");

    let mut update = properties();
    let SceneDelta::PropertiesOnly { transform_updates, .. } = &mut update else { panic!() };
    transform_updates[0].1.matrix[5] = f32::INFINITY;
    assert_eq!(refused(&commit(6, 7, update)), "scene transform is not finite");
}

#[test]
fn a_hostile_block_or_splice_never_decodes() {
    let run = |span| DisplayItem::TextRun { pos: Point::ZERO, max_width: 0., span, font_id: FontTableId(0), color: Color::BLACK, decoration: None };
    assert_eq!(refused(&with_block(|b| b.items.push(run(TextSpan { start: 6, len: 60 })))), "text span 6+60 is not a whole UTF-8 slice of block 1");
    assert_eq!(refused(&with_block(|b| b.items.push(run(TextSpan { start: 2, len: 3 })))), "text span 2+3 is not a whole UTF-8 slice of block 1",
        "a span that starts inside é");
    assert_eq!(refused(&with_block(|b| b.items.push(run(TextSpan { start: u32::MAX, len: 2 })))),
        format!("text span {}+2 is not a whole UTF-8 slice of block 1", u32::MAX));
    assert_eq!(refused(&with_block(|b| { b.fonts.pop(); })), "font 1 is not in the table of block 1");
    assert_eq!(refused(&with_block(|b| { b.items.pop(); b.items.push(DisplayItem::PushOpacity(1.)); })), "block 1 is not balanced",
        "an opacity left open would reach into the next block");
    assert_eq!(refused(&with_block(|b| b.items.insert(0, DisplayItem::PopClip))), "block 1 is not balanced");
    assert_eq!(refused(&with_block(|b| b.items.push(DisplayItem::PushTransform([f32::NAN; 6])))), "scene item transform is not finite");
    assert_eq!(refused(&with_block(|b| b.items.push(DisplayItem::PushScroll { id: wt::ScrollId(1), offset: Point::ZERO }))),
        "scene block scroll item is out of range");
    assert_eq!(refused(&with_block(|b| { b.resource_gens.pop(); })), "block 1 misstates its resources", "a video it does not list");
    assert_eq!(refused(&with_block(|b| b.resource_gens[0].gen = 6)), "block 1 misstates its resources",
        "a generation past the commit's resource revision");
    assert_eq!(refused(&with_block(|b| b.subplan_3d.as_mut().unwrap().planes[0].items = (3, 4000))), "scene plane items names nothing");
    assert_eq!(refused(&with_block(|b| b.block_id = PaintBlockId(2))), "scene block id appears twice");
    assert_eq!(refused(&with_block(|b| b.property.transform = Some(PropertyNodeKey(99)))), "scene block property names nothing");
    // The text is checked as UTF-8 before a span can slice it.
    let bytes = encode_scene_commit(&full(&[1])).unwrap();
    assert!(matches!(decode_scene_commit(&spliced(&bytes, "héllowörld".as_bytes(), b"h\xffllow\xc3\xb6rld!")),
        Err(SiteError::InvalidMessage(why)) if why == "UTF-8"));

    let replace = |start, end, ids: &[u64]| BlockSpliceOp::ReplaceRange { start, end, blocks: blocks(ids) };
    let spliced_commit = |ops| commit(5, 6, patch(ops));
    assert_eq!(refused(&spliced_commit(vec![replace(2, 3, &[7]), replace(1, 2, &[8])])), "block splice: ranges out of order");
    assert_eq!(refused(&spliced_commit(vec![replace(0, 2, &[7]), replace(1, 3, &[8])])), "block splice: ranges out of order", "overlapping");
    assert_eq!(refused(&spliced_commit(vec![replace(3, 1, &[])])), "block splice: ranges out of order");
    assert_eq!(refused(&spliced_commit(vec![replace(0, 1, &[7]), BlockSpliceOp::KeepBlock(PaintBlockId(7))])), "scene block id appears twice");
    assert_eq!(refused(&commit(0, 6, patch(Vec::new()))), "scene revision: base does not fit the delta");
    assert_eq!(refused(&SceneCommit { base_scene_rev: 4, ..full(&[1]) }), "scene revision: base does not fit the delta");
    assert_eq!(refused(&SceneCommit { new_scene_rev: 0, ..full(&[1]) }), "scene revision: a scene revision is never zero");
    // A range that fits a commit by itself can still leave the scene it lands on.
    let installed = scene(&[1, 2]);
    for (ops, why) in [
        (vec![replace(1, u32::MAX, &[7])], "range leaves the base"),
        (vec![replace(1, 3, &[7])], "range leaves the base"),
        (vec![BlockSpliceOp::KeepBlock(PaintBlockId(2))], "kept block is not being moved"),
    ] {
        let arrived = decode_scene_commit(&encode_scene_commit(&spliced_commit(ops)).unwrap()).unwrap();
        assert_eq!(installed.apply(PLACEMENT, &arrived.delta, &LIMITS), Err(wt::SceneError::Splice(why)));
    }

    let sync = |updates| SyncScrolls { placement_id: PLACEMENT, doc_incarnation: 2, nav_epoch: 3, scroll_epoch: 1, scroll_seq: 9, updates };
    let at = |placement_id, x| ScrollSync { key: ScrollKey { placement_id, scroll_node: 9 }, offset: Point::new(x, 0.), seq: 1 };
    for hostile in [vec![at(PLACEMENT, f32::NAN)], vec![at(PLACEMENT, 1.), at(PLACEMENT, 2.)], vec![at(8, 1.)]] {
        assert!(decode_sync_scrolls(&encode_sync_scrolls(&sync(hostile)).unwrap()).is_err());
    }
}

#[test]
fn oversized_truncated_and_mutated_scene_frames_fail_without_allocating_or_panicking() {
    let plain = |id, items| Arc::new(PaintBlock {
        block_id: PaintBlockId(id), stacking_owner: LayoutBoxId { slot: id as u32, gen: 1 }, property: PropertyRef::default(),
        local_bounds: Rect::ZERO, items, text: String::new(), fonts: Vec::new(), resource_gens: Vec::new(), subplan_3d: None,
    });
    let of = |blocks| commit(0, 5, SceneDelta::Full(Arc::new(Scene { blocks, ..Scene::default() })));
    let reason = |frame: &[u8]| match decode_scene_commit(frame) {
        Err(SiteError::InvalidMessage(why)) => why,
        other => panic!("{other:?}"),
    };

    // Two one-byte items, whose count an attacker rewrites.
    let small = of([plain(1, vec![DisplayItem::PushScene3D, DisplayItem::PopScene3D])].into());
    let bytes = encode_scene_commit(&small).unwrap();
    assert_eq!(decode_scene_commit(&bytes).unwrap(), small);
    let count = [2, 0, 0, 0, 0, 0, 0, 0, 21, 24];
    let claimed = spliced(&bytes, &count, &[&(1u64 << 31).to_le_bytes()[..], &[21, 24]].concat());
    assert_eq!(reason(&claimed), "count exceeds remaining bytes", "a count no frame of this size holds");
    // Six million one-byte items that are all there, and would decode into 288 MB.
    let items = 6_000_000usize;
    let mut flood = [&(items as u64).to_le_bytes()[..], &[21, 24]].concat();
    flood.resize(8 + items, 24);
    let flood = spliced(&bytes, &count, &flood);
    assert!(flood.len() < MAX_WIRE_MESSAGE_BYTES && items * std::mem::size_of::<DisplayItem>() > LIMITS.max_table_bytes);
    assert_eq!(reason(&flood), "collection memory");

    // More small tables than a display-list frame may hold are still one scene.
    let many = 17_000u64;
    assert!(many as usize * 4 > MAX_WIRE_COLLECTIONS_PER_FRAME);
    let wide = of((0..many).map(|id| plain(id, Vec::new())).collect());
    assert_eq!(decode_scene_commit(&encode_scene_commit(&wide).unwrap()).unwrap(), wide);

    let bytes = encode_scene_commit(&full(&[1])).unwrap();
    for cut in 0..bytes.len() { assert!(decode_scene_commit(&bytes[..cut]).is_err(), "cut at {cut}"); }
    assert_eq!(reason(&[&bytes[..], &[0]].concat()), "trailing bytes");
    // Every byte turned over, and nudged: a frame decodes to a sound commit or not at all.
    for at in 0..bytes.len() {
        for flip in [0xff, 0x01, 0x80] {
            let mut mutated = bytes.clone();
            mutated[at] ^= flip;
            if let Ok(decoded) = decode_scene_commit(&mutated) { assert_eq!(decoded.validate(&LIMITS), Ok(())); }
        }
    }
}
