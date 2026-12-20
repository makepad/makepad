#![forbid(unsafe_code)]

use super::*;
use makepad_web_css::{AlignSelf, JustifySelf, TransformOp};

fn placed(position: Position, width: f32, height: f32, left: f32, top: f32) -> ComputedStyle {
    let mut s = sized(width,height);
    s.box_style.position = position;
    s.box_style.pos_mut().inset.left = LengthOrAuto::px(left);
    s.box_style.pos_mut().inset.top = LengthOrAuto::px(top);
    s
}

fn transformed(s: &mut ComputedStyle) {
    s.box_style.fx_mut().transform.push(TransformOp::Translate(LengthPercentage::ZERO, LengthPercentage::ZERO));
}

#[test]
fn ib_split_wrapper_tree_order_precedes_later_abspos_sibling() {
    for nested in [false, true] {
        let mut relative = ComputedStyle::default();
        relative.box_style.position = Position::Relative;
        let child = element(3, block(), vec![element(5, sized(10., 10.), vec![])]);
        let item = if nested {
            let mut contents = block();
            contents.box_style.display = Display::Contents;
            let mut translucent = ComputedStyle::default();
            translucent.box_style.fx_mut().opacity = 0.5;
            LayoutInputNode::element(6, "span", translucent, vec![
                LayoutInputNode::text(7, "b"), element(8, contents, vec![child]),
            ])
        } else {
            child
        };
        let abs = placed(Position::Absolute, 10., 10., 0., 0.);
        let span = LayoutInputNode::element(1, "span", relative, vec![
            LayoutInputNode::text(2, "a"), item, element(4, abs, vec![]),
        ]);
        let tree = layout(&element(0, columns(160., Some(60.), 0.), vec![span]));
        let node = |id| tree.find(LayoutNodeId(id)).unwrap();
        let child = node(3);
        let wrapper = &tree.nodes[child.parent.unwrap()];
        assert!(wrapper.is_ib_wrapper());
        assert_eq!(wrapper.tree_order + 1, child.tree_order);
        assert_eq!(child.tree_order + 1, node(5).tree_order);
        assert!(node(5).tree_order < node(4).tree_order);
        if nested {
            let outer = &tree.nodes[wrapper.parent.unwrap()];
            assert!(outer.is_ib_wrapper());
            assert!(node(1).tree_order < node(6).tree_order);
            assert!(node(6).tree_order < outer.tree_order);
            assert_eq!(outer.tree_order + 1, wrapper.tree_order);
        } else {
            assert!(node(1).tree_order < wrapper.tree_order);
        }
    }
}

#[test]
fn ib_split_wrapper_keeps_escaping_descendant_in_its_stacking_context() {
    let mut inline = ComputedStyle::default();
    inline.box_style.fx_mut().opacity = 0.5;
    let abs = placed(Position::Absolute, 10., 10., 0., 0.);
    let child = element(3, sized(30., 20.), vec![element(4, abs, vec![])]);
    let span = LayoutInputNode::element(1, "span", inline, vec![LayoutInputNode::text(2, "a"), child]);
    let tree = layout(&element(0, block(), vec![span]));
    let wrapper = tree.find(LayoutNodeId(3)).unwrap().parent.unwrap();
    assert!(tree.nodes[wrapper].is_ib_wrapper());
    assert_eq!(tree.find(LayoutNodeId(4)).unwrap().stacking_parent(), Some(wrapper));
}

fn nest(rel: ComputedStyle, fixed: ComputedStyle) -> LayoutInputNode {
    element(3,rel,vec![element(4,placed(Position::Absolute,10.,10.,0.,0.),vec![element(5,fixed,vec![])])])
}

#[test]
fn multicol_inner_rel_abs_nested_fixed_escapes_to_viewport_and_outer_cb() {
    for transform in [false,true] {
        let mut outer = block();
        let mut m = columns(220.,Some(60.),20.);
        m.box_style.margin.left = LengthOrAuto::px(30.);
        m.box_style.margin.top = LengthOrAuto::px(40.);
        if transform {
            transformed(&mut outer);
            outer.box_style.position = Position::Relative;
            outer.box_style.pos_mut().inset.left = LengthOrAuto::px(35.);
            outer.box_style.pos_mut().inset.top = LengthOrAuto::px(25.);
            outer.box_style.display = Display::FlowRoot;
        }
        let rel = placed(Position::Relative,30.,20.,0.,0.);
        let fixed = placed(Position::Fixed,20.,15.,9.,7.);
        let tree = layout(&element(0,block(),vec![element(1,outer,vec![element(2,m,vec![nest(rel,fixed)])])]));
        let i = tree.index_of(LayoutNodeId(5)).unwrap();
        let f = &tree.nodes[i];
        assert_eq!(f.parent,if transform { tree.index_of(LayoutNodeId(1)) } else {Some(0)});
        assert_eq!(tree.is_viewport_fixed(i),!transform);
        assert_eq!(f.border_box,Rect::new(if transform {44.} else {9.},if transform {32.} else {7.},20.,15.));
    }
    let mut fixed = sized(5.,5.);
    fixed.box_style.position = Position::Fixed;
    let tree = layout(&element(0,block(),vec![element(2,columns(220.,Some(60.),20.),vec![element(1,sized(20.,60.),vec![]),
        nest(placed(Position::Relative,30.,20.,4.,6.),fixed)])]));
    assert_eq!(tree.border_box(LayoutNodeId(3)),Some(Rect::new(124.,6.,30.,20.)));
    assert_eq!(tree.border_box(LayoutNodeId(5)),Some(Rect::new(124.,6.,5.,5.)));
}

#[test]
fn multicol_inner_rel_abs_nested_top_layer_escapes_to_icb() {
    let mut m = columns(100.,Some(40.),0.);
    transformed(&mut m);
    m.box_style.margin.left = LengthOrAuto::px(50.);
    m.box_style.margin.top = LengthOrAuto::px(50.);
    let mut rel = placed(Position::Relative,40.,20.,0.,0.);
    transformed(&mut rel);
    let mut top = sized(20.,10.);
    top.box_style.position = Position::Fixed;
    top.box_style.grid_mut().justify_self = JustifySelf::Center;
    top.box_style.align_self = AlignSelf::Center;
    extra(&mut top,PropId::Overlay,"auto");
    let tree = layout(&element(0,block(),vec![element(2,m,vec![nest(rel,top)])]));
    assert_eq!(tree.border_box(LayoutNodeId(5)),Some(Rect::new(140.,95.,20.,10.)));
    assert_eq!(tree.find(LayoutNodeId(5)).unwrap().parent,Some(0));
}

#[test]
fn multicol_inner_transform_captures_nested_fixed_inside_abspos() {
    let mut r = placed(Position::Relative,50.,30.,11.,13.);
    transformed(&mut r);
    let tree = layout(&element(0,columns(220.,Some(60.),20.),vec![nest(r,placed(Position::Fixed,8.,9.,5.,5.))]));
    let i = tree.index_of(LayoutNodeId(5)).unwrap();
    assert_eq!(tree.nodes[i].parent,tree.index_of(LayoutNodeId(3)));
    assert!(!tree.is_viewport_fixed(i));
    assert_eq!(tree.nodes[i].border_box,Rect::new(16.,18.,8.,9.));
}

#[test]
fn multicol_position_relative_not_double_offset() {
    let rel = placed(Position::Relative,50.,30.,11.,13.);
    let tree = layout(&element(0,columns(220.,Some(60.),20.),vec![nest(rel,placed(Position::Relative,8.,9.,7.,9.))]));
    assert_eq!(tree.border_box(LayoutNodeId(3)),Some(Rect::new(11.,13.,50.,30.)));
    assert_eq!(tree.border_box(LayoutNodeId(5)),Some(Rect::new(18.,22.,8.,9.)));
    let inline = |dx,dy| {
        let mut s = placed(Position::Relative,0.,0.,dx,dy);
        s.box_style.display = Display::Inline;
        let mut a = block();
        a.box_style.position = Position::Absolute;
        a.box_style.pos_mut().inset = makepad_web_css::Edges { left: LengthOrAuto::px(0.), right: LengthOrAuto::px(0.), top: LengthOrAuto::px(0.), bottom: LengthOrAuto::px(0.) };
        let kids = vec![LayoutInputNode::text(2,"A"),LayoutInputNode::element(3,"br",ComputedStyle::default(),vec![]),
            LayoutInputNode::text(4,"A"),element(5,a,vec![])];
        layout(&element(0,columns(100.,Some(20.),0.),vec![element(1,s,kids)]))
    };
    let (a,b) = (inline(0.,0.),inline(5.,3.));
    let rects = |t: &PaintableTree| t.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(5))).map(|n| n.border_box).collect::<Vec<_>>();
    let lines: Vec<_> = a.nodes.iter().flat_map(|node| node.lines.iter().map(|line| line.rect)).collect();
    let columns = a.root().unwrap().column_boxes();
    let (a,b) = (rects(&a),rects(&b));
    assert_eq!(a.len(),2, "lines {lines:?}, columns {columns:?}, abspos {a:?}");
    for (x,y) in a.iter().zip(b) { assert_eq!(y,Rect::new(x.x+5.,x.y+3.,x.width,x.height)); }
}

#[test]
fn multicol_escaping_abspos_static_pos_in_column_two_not_clobbered() {
    for inline in [false,true] {
        let mut root = columns(220.,Some(60.),20.);
        root.box_style.position = Position::Relative;
        let mut a = sized(10.,5.);
        a.box_style.position = Position::Absolute;
        a.box_style.pos_mut().orig_display_inline = inline;
        let tree = layout(&element(0,root,vec![element(1,sized(10.,60.),vec![]),element(2,a,vec![])]));
        assert_eq!(tree.border_box(LayoutNodeId(2)),Some(Rect::new(120.,0.,10.,5.)),"inline={inline}");
    }
}

#[test]
fn multicol_orthogonal_abspos_sizing_and_flex_order_inline_cb_rel_offset() {
    let mut r = placed(Position::Relative,200.,80.,0.,0.);
    writing(&mut r,"vertical-lr");
    let mut a = placed(Position::Absolute,20.,10.,0.,0.);
    a.box_style.padding.left = LengthPercentage::Percent(10.);
    let mut b = block();
    b.box_style.position = Position::Absolute;
    b.box_style.pos_mut().inset = makepad_web_css::Edges { left: LengthOrAuto::px(0.), right: LengthOrAuto::px(0.), top: LengthOrAuto::px(0.), bottom: LengthOrAuto::px(0.) };
    b.box_style.grid_mut().justify_self = JustifySelf::Start;
    b.box_style.align_self = AlignSelf::Stretch;
    let tree = layout(&element(0,columns(400.,Some(100.),0.),vec![element(1,r,vec![
        element(2,a,vec![]),element(3,b,vec![element(4,sized(15.,10.),vec![])])])]));
    assert_eq!(tree.border_box(LayoutNodeId(2)),Some(Rect::new(0.,0.,28.,10.)));
    assert_eq!(tree.find(LayoutNodeId(2)).unwrap().content_box,Rect::new(8.,0.,20.,10.));
    assert_eq!(tree.border_box(LayoutNodeId(3)),Some(Rect::new(0.,0.,200.,10.)));

    let flex = |id,order,w,h| {
        let mut flex = block();
        flex.box_style.display = Display::Flex;
        let mut item = block();
        item.box_style.pos_mut().order = order;
        element(id,flex,vec![element(id+1,item,vec![element(id+2,placed(Position::Absolute,w,h,0.,0.),vec![])])])
    };
    let mut span = placed(Position::Relative,0.,0.,5.,3.);
    span.box_style.display = Display::Inline;
    let tree = layout(&element(10,columns(200.,Some(100.),0.),vec![element(11,placed(Position::Relative,100.,40.,0.,0.),
        vec![element(12,span,vec![LayoutInputNode::text(13,"a"),flex(14,2,12.,8.)]),flex(17,1,14.,6.)])]));
    let (a,b) = (tree.find(LayoutNodeId(16)).unwrap(),tree.find(LayoutNodeId(19)).unwrap());
    assert!(b.tree_order < a.tree_order);
    assert_eq!(a.border_box,Rect::new(5.,tree.find(LayoutNodeId(12)).unwrap().border_box.y,12.,8.));
    assert_eq!(b.border_box,Rect::new(0.,0.,14.,6.));
}

#[test]
fn inline_cb_uses_enclosing_block_direction_and_skips_zero_extent_br_tail() {
    let mut cb = ComputedStyle::default();
    cb.box_style.position = Position::Relative;
    std::sync::Arc::make_mut(&mut cb.inherited).direction = makepad_web_css::Direction::Rtl;
    let mut abs = block();
    abs.box_style.position = Position::Absolute;
    abs.box_style.pos_mut().inset = makepad_web_css::Edges {
        left: LengthOrAuto::px(0.), right: LengthOrAuto::px(0.),
        top: LengthOrAuto::px(0.), bottom: LengthOrAuto::px(0.),
    };
    let br = |id| LayoutInputNode::element(id, "br", ComputedStyle::default(), vec![]);
    let span = element(2, cb, vec![LayoutInputNode::text(3, "bb"), br(4), LayoutInputNode::text(5, "cccccc"),
        element(6, abs, vec![]), br(7)]);
    let tree = layout(&element(0, columns(240., Some(100.), 0.), vec![
        LayoutInputNode::text(1, "aa"), span, LayoutInputNode::text(8, "tail"),
    ]));
    let rect = tree.border_box(LayoutNodeId(6)).unwrap();
    // In the LTR block the stitched box starts after "aa" and ends after "cccccc".
    let advance = 16. * 0.6;
    assert!((rect.x - 2. * advance).abs() < 0.01, "{rect:?}");
    assert!((rect.width - 4. * advance).abs() < 0.01, "{rect:?}");
    assert!((rect.height - 35.2).abs() < 0.01, "{rect:?}");
}
