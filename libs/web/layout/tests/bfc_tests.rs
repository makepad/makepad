#![forbid(unsafe_code)]

use makepad_web_css::{
    AlignItems, AspectRatio, ComputedStyle, ContainerType, Direction, Display, FlexDirection, Float,
    JustifyItems, LengthOrAuto, LengthPercentage, Overflow, Position,
};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
use makepad_web_types::{FixedTextMeasurer, Rect, Size};
use std::sync::Arc;

fn div(id: u32, set: impl FnOnce(&mut ComputedStyle), kids: Vec<LayoutInputNode>) -> LayoutInputNode {
    let mut s = ComputedStyle::default();
    s.box_style.display = Display::Block;
    set(&mut s);
    LayoutInputNode::element(id, "div", s, kids)
}

fn boxes(root: LayoutInputNode) -> impl Fn(u32) -> Rect {
    let tree = compute_layout(&root, Size::new(400.0, 400.0), &mut FixedTextMeasurer);
    move |id| tree.border_box(LayoutNodeId(id)).unwrap()
}

#[test]
fn shaped_float_wraps_against_the_entire_atomic_inline_height() {
    use makepad_web_css::{LineHeight, PropId};
    let float = div(2, |s| {
        let bs = &mut s.box_style;
        bs.float = Float::Left;
        bs.width = LengthOrAuto::px(100.);
        bs.height = LengthOrAuto::px(100.);
        bs.margin.top = LengthOrAuto::px(10.);
        bs.margin.right = LengthOrAuto::px(10.);
        bs.paint_mut().border_radius[1] = LengthPercentage::Px(40.);
        let ext = bs.ext.get_or_insert_with(Default::default);
        ext.set_extra(PropId::ShapeOutside, Some("border-box".into()));
        ext.set_extra(PropId::CornerTopRightShape, Some("superellipse(0)".into()));
    }, vec![]);
    let atomic = |id, w, h| div(id, |s| {
        s.box_style.display = Display::InlineBlock;
        s.box_style.width = LengthOrAuto::px(w);
        s.box_style.height = LengthOrAuto::px(h);
    }, vec![]);
    let rect = boxes(div(1, |s| {
        s.box_style.width = LengthOrAuto::px(160.);
        Arc::make_mut(&mut s.inherited).line_height = LineHeight::Px(0.);
    }, vec![float, atomic(3, 160., 10.), atomic(4, 60., 20.), atomic(5, 60., 30.)]));
    assert_eq!(rect(3), Rect::new(0., 0., 160., 10.));
    assert_eq!(rect(4), Rect::new(80., 10., 60., 20.));
    assert_eq!(rect(5), Rect::new(100., 30., 60., 30.));
}

#[test]
fn inset_shape_uses_its_own_radii_and_reference_box() {
    let float = div(2, |s| {
        let bs = &mut s.box_style;
        bs.float = Float::Left;
        bs.width = LengthOrAuto::px(100.);
        bs.height = LengthOrAuto::px(100.);
        bs.margin.right = LengthOrAuto::px(20.);
        bs.ext.get_or_insert_with(Default::default).set_extra(makepad_web_css::PropId::ShapeOutside,
            Some("inset(10% round 40px) border-box".into()));
    }, vec![]);
    let rect = boxes(div(1, |s| {
        Arc::make_mut(&mut s.inherited).line_height = makepad_web_css::LineHeight::Px(0.);
    }, vec![float, div(3, |s| {
        s.box_style.display = Display::InlineBlock;
        s.box_style.width = LengthOrAuto::px(20.);
        s.box_style.height = LengthOrAuto::px(26.);
    }, vec![])]));
    assert!((rect(3).x - 82.).abs() < 0.01);
}

#[test]
fn size_queries_do_not_suppress_table_or_cell_intrinsic_sizes() {
    for display in [Display::Table, Display::TableCell] {
        let container = div(1, |s| {
            s.box_style.display = display;
            s.box_style.fx_mut().container_type = ContainerType::Size;
        }, vec![div(2, |s| {
            s.box_style.width = LengthOrAuto::px(70.);
            s.box_style.height = LengthOrAuto::px(35.);
        }, vec![])]);
        let r = boxes(div(0, |_| {}, vec![container]));
        assert_eq!((r(1).width, r(1).height), (70., 35.), "{display:?}");
    }
}

#[test]
fn query_containers_isolate_floats_margins_and_intrinsic_sizes() {
    let px = LengthOrAuto::px;
    let float = |id, w, h| {
        div(
            id,
            |s| {
                s.box_style.float = Float::Left;
                s.box_style.width = px(w);
                s.box_style.height = px(h);
            },
            vec![],
        )
    };
    let inline = div(
        2,
        |s| s.box_style.fx_mut().container_type = ContainerType::InlineSize,
        vec![float(3, 10., 50.)],
    );
    let mut kids = vec![float(1, 25., 20.), inline];
    for (i, display) in [Display::Block, Display::Flex, Display::Grid].into_iter().enumerate() {
        let id = 4 + 2 * i as u32;
        kids.push(div(
            id,
            |s| {
                s.box_style.display = display;
                s.box_style.fx_mut().container_type = ContainerType::Size;
                s.box_style.width = LengthOrAuto::MaxContent;
                s.box_style.padding.left = LengthPercentage::Px(4.);
                s.box_style.border_width.top = 2.;
            },
            vec![div(
                id + 1,
                |s| {
                    s.box_style.width = px(80.);
                    s.box_style.height = px(60.);
                },
                vec![],
            )],
        ));
    }
    kids.push(div(
        10,
        |s| {
            s.box_style.width = LengthOrAuto::MinContent;
            s.box_style.fx_mut().container_type = ContainerType::InlineSize;
        },
        vec![div(
            11,
            |s| {
                s.box_style.margin.top = px(12.);
                s.box_style.width = px(90.);
                s.box_style.height = px(5.);
            },
            vec![],
        )],
    ));
    let r = boxes(div(0, |_| {}, kids));
    assert_eq!((r(2).x, r(2).height), (25., 50.), "avoids the sibling float and encloses its own");
    for id in [4, 6, 8] {
        assert_eq!((r(id).width, r(id).height), (4., 2.), "empty intrinsic axes include the edges");
        assert_eq!(r(id + 1).height, 60., "the contained child still has its own layout");
    }
    assert_eq!(r(10).width, 0., "content cannot widen a min-content query container");
    assert_eq!(r(11).y - r(10).y, 12., "the child's margin stays inside the independent context");
}

/// Intrinsic width keywords, `aspect-ratio`, rtl overconstraint and the
/// position of a self-collapsing block, in one 400 px wide tree. "aaaa
/// bb" is 38.4 px wide at min-content and 67.2 px at max-content.
#[test]
fn keywords_ratio_rtl_and_self_collapsing_block() {
    let px = LengthOrAuto::px;
    let words = |id| vec![LayoutInputNode::text(id, "aaaa bb")];
    let ratio = AspectRatio { auto: false, ratio: Some((2.0, 1.0)) };
    let kids = vec![
        div(1, |s| s.box_style.width = LengthOrAuto::MinContent, words(101)),
        div(2, |s| s.box_style.width = LengthOrAuto::MaxContent, words(102)),
        div(
            3,
            |s| s.box_style.width = px(50.0),
            vec![div(4, |s| s.box_style.width = LengthOrAuto::FitContent(None), words(104))],
        ),
        div(
            5,
            |s| {
                s.box_style.width = px(100.0);
                s.box_style.limits_mut().aspect_ratio = ratio;
            },
            vec![],
        ),
        // The content (three lines) outgrows the ratio unless the box clips.
        div(
            6,
            |s| {
                s.box_style.width = px(40.0);
                s.box_style.limits_mut().aspect_ratio = ratio;
            },
            words(106),
        ),
        div(
            7,
            |s| {
                s.box_style.width = px(40.0);
                s.box_style.limits_mut().aspect_ratio = ratio;
                s.box_style.overflow_y = Overflow::Hidden;
            },
            words(107),
        ),
        div(
            12,
            |s| {
                s.box_style.width = px(300.0);
                Arc::make_mut(&mut s.inherited).direction = Direction::Rtl;
            },
            vec![div(
                8,
                |s| {
                    s.box_style.width = px(100.0);
                    s.box_style.margin.right = px(10.0);
                },
                vec![],
            )],
        ),
        div(9, |s| s.box_style.height = px(10.0), vec![]),
        div(
            10,
            |s| {
                s.box_style.margin.top = px(20.0);
                s.box_style.margin.bottom = px(30.0);
            },
            vec![],
        ),
        div(11, |s| s.box_style.height = px(10.0), vec![]),
        div(
            13,
            |s| s.box_style.overflow_x = Overflow::Clip,
            vec![div(
                14,
                |s| {
                    s.box_style.float = Float::Left;
                    s.box_style.height = px(20.0);
                },
                vec![],
            )],
        ),
    ];
    let r = boxes(div(0, |_| {}, kids));
    assert!((r(1).width - 38.4).abs() < 0.01, "min-content width {}", r(1).width);
    assert!((r(2).width - 67.2).abs() < 0.01, "max-content width {}", r(2).width);
    assert_eq!(r(4).width, 50.0, "fit-content fills the space between its two content widths");
    assert_eq!(r(5).height, 50.0, "aspect-ratio gives an auto height");
    assert!(r(6).height > 20.0, "the automatic minimum keeps the content in: {}", r(6).height);
    assert_eq!(r(7).height, 20.0, "a clipping box keeps the ratio");
    assert_eq!(r(12).x, 0.0, "an rtl box in an ltr block keeps its left margin");
    assert_eq!(r(8).x, 190.0, "an rtl block puts the overconstraint on margin-left");
    assert_eq!(r(10).y - r(9).bottom(), 20.0, "a self-collapsing block sits below its own top margin");
    assert_eq!(r(11).y - r(9).bottom(), 30.0, "and the margins through it collapse to the largest");
    assert_eq!(r(13).height, 0.0, "overflow: clip does not establish a BFC enclosing the float");
}

#[test]
fn ratio_transfers_between_axes_for_floats_flex_and_grid() {
    let ratio = AspectRatio { auto: false, ratio: Some((2.0, 1.0)) };
    let px = LengthOrAuto::px;
    let floats = div(
        1,
        |s| s.box_style.display = Display::FlowRoot,
        vec![
            div(
                2,
                |s| {
                    s.box_style.float = Float::Left;
                    s.box_style.limits_mut().aspect_ratio = ratio;
                    s.box_style.limits_mut().min_height = px(25.0);
                },
                vec![],
            ),
            div(
                3,
                |s| {
                    s.box_style.float = Float::Left;
                    s.box_style.limits_mut().aspect_ratio = ratio;
                    s.box_style.limits_mut().max_height = px(15.0);
                },
                vec![div(4, |s| s.box_style.width = px(80.0), vec![])],
            ),
        ],
    );
    let flex = div(
        5,
        |s| {
            s.box_style.display = Display::Flex;
            s.box_style.flex_direction = FlexDirection::Column;
        },
        vec![div(
            6,
            |s| {
                s.box_style.width = px(80.0);
                s.box_style.limits_mut().aspect_ratio = ratio;
            },
            vec![div(7, |s| s.box_style.height = px(90.0), vec![])],
        )],
    );
    let grid = div(
        8,
        |s| {
            s.box_style.display = Display::Grid;
            s.box_style.height = px(35.0);
            s.box_style.grid_mut().justify_items = JustifyItems::Start;
        },
        vec![div(9, |s| s.box_style.limits_mut().aspect_ratio = ratio, vec![])],
    );
    let block = div(
        10,
        |s| s.box_style.width = px(25.),
        vec![
            div(
                11,
                |s| {
                    s.box_style.limits_mut().aspect_ratio = ratio;
                    s.box_style.limits_mut().min_height = px(30.);
                },
                vec![],
            ),
            div(
                12,
                |s| {
                    s.box_style.limits_mut().aspect_ratio = ratio;
                    s.box_style.limits_mut().max_width = px(20.);
                },
                vec![],
            ),
        ],
    );
    let row = |id, content| {
        div(
            id,
            |s| {
                s.box_style.display = Display::Flex;
                s.box_style.width = px(10.);
            },
            vec![div(
                id + 1,
                |s| {
                    s.box_style.limits_mut().aspect_ratio = ratio;
                    s.box_style.height = px(80.);
                    s.box_style.limits_mut().max_height = px(30.);
                },
                vec![div(id + 2, |s| s.box_style.width = px(content), vec![])],
            )],
        )
    };
    let stretch_grid = |id, justify, align| {
        div(
            id,
            |s| {
                s.box_style.display = Display::Grid;
                s.box_style.width = px(100.);
                s.box_style.height = px(80.);
                s.box_style.grid_mut().justify_items = justify;
                s.box_style.align_items = align;
            },
            vec![div(id + 1, |s| s.box_style.limits_mut().aspect_ratio = ratio, vec![])],
        )
    };
    let mut image = div(
        23,
        |s| {
            s.box_style.width = px(90.);
            s.box_style.limits_mut().aspect_ratio = AspectRatio { auto: true, ..ratio };
        },
        vec![],
    );
    if let LayoutInputNode::Element { replaced, .. } = &mut image {
        replaced.intrinsic_size = Some(Size::new(30., 20.));
    }
    let r = boxes(div(
        0,
        |_| {},
        vec![
            floats,
            flex,
            grid,
            block,
            row(13, 100.),
            row(16, 24.),
            stretch_grid(19, JustifyItems::Stretch, AlignItems::Normal),
            stretch_grid(21, JustifyItems::Normal, AlignItems::Stretch),
            image,
        ],
    ));
    assert_eq!(r(2).width, 50.0, "min-height raises the float's fit-content width");
    assert_eq!(r(3).width, 30.0, "max-height caps the float's fit-content width");
    assert_eq!(r(6).height, 90.0, "CSSWG #6794: non-replaced column item auto minimum is max(transferred, intrinsic content)");
    assert_eq!(r(9).width, 70.0, "the stretched grid row gives the fit-content item its width");
    assert_eq!((r(11).width, r(11).height), (60., 30.), "min-height transfers to auto width");
    assert_eq!((r(12).width, r(12).height), (20., 10.), "max-width caps the ratio height");
    assert_eq!(r(14).width, 60., "Flexbox §4.5: transferred max-height (30 * 2 = 60) caps row item content size suggestion (100)");
    assert_eq!(r(17).width, 60., "narrower content does not lower the ratio's min-content size");
    assert_eq!(r(20).height, 50., "the stretched width determines height");
    assert_eq!(r(22).width, 160., "the stretched height determines width");
    assert_eq!(r(23).height, 60., "auto ratio uses the image's natural proportions");
}

/// Relative `%` offsets against an auto height resolve to 0; two auto
/// vertical margins of an overflowing abspos box go negative.
#[test]
fn relative_percent_offsets_and_negative_abspos_centering() {
    let px = LengthOrAuto::px;
    let half = LengthOrAuto::Length(LengthPercentage::Percent(50.0));
    let rel = |id, h: Option<f32>| {
        div(
            id,
            |s| {
                if let Some(h) = h {
                    s.box_style.height = px(h)
                }
            },
            vec![div(
                id + 1,
                |s| {
                    s.box_style.position = Position::Relative;
                    s.box_style.pos_mut().inset.top = half.clone();
                    s.box_style.height = px(10.0);
                },
                vec![],
            )],
        )
    };
    let abs = div(
        5,
        |s| {
            s.box_style.position = Position::Relative;
            s.box_style.height = px(100.0);
        },
        vec![div(
            6,
            |s| {
                s.box_style.position = Position::Absolute;
                s.box_style.pos_mut().inset.top = px(0.0);
                s.box_style.pos_mut().inset.bottom = px(0.0);
                s.box_style.height = px(200.0);
                s.box_style.margin.top = LengthOrAuto::Auto;
                s.box_style.margin.bottom = LengthOrAuto::Auto;
            },
            vec![],
        )],
    );
    let r = boxes(div(0, |_| {}, vec![rel(1, None), rel(3, Some(100.0)), abs]));
    assert_eq!(r(2).y, r(1).y, "50% of an auto height is 0");
    assert_eq!(r(4).y - r(3).y, 50.0, "50% of a definite height");
    assert_eq!(r(6).y - r(5).y, -50.0, "vertical auto margins center even when negative");
}

#[test]
fn out_of_flow_boxes_keep_the_nearest_stacking_context() {
    let negative = |s: &mut ComputedStyle| {
        s.box_style.position = Position::Absolute;
        s.box_style.pos_mut().z_index = Some(-1);
    };
    let opacity = div(
        2,
        |s| {
            s.box_style.fx_mut().opacity = 0.999;
            s.box_style.display = Display::Grid;
        },
        vec![
            div(3, negative, vec![]),
            div(4, |s| s.box_style.pos_mut().z_index = Some(0), vec![div(5, negative, vec![])]),
            div(
                6,
                |s| s.box_style.position = Position::Absolute,
                vec![div(7, |s| s.box_style.position = Position::Fixed, vec![])],
            ),
        ],
    );
    let cb = div(1, |s| s.box_style.position = Position::Relative, vec![opacity, div(8, negative, vec![])]);
    let filtered = |id, backdrop| {
        div(
            id,
            |s| {
                let bs = &mut s.box_style;
                let ops = if backdrop { &mut bs.fx_mut().backdrop_filter } else { &mut bs.fx_mut().filter };
                ops.push(makepad_web_css::Filter::Blur(1.0));
                bs.margin.left = LengthOrAuto::px(30.0);
                bs.border_width.left = 4.0;
            },
            [Position::Absolute, Position::Fixed]
                .into_iter()
                .enumerate()
                .map(|(i, pos)| {
                    div(
                        id + 1 + i as u32,
                        |s| {
                            s.box_style.position = pos;
                            s.box_style.pos_mut().inset.left = LengthOrAuto::px(2.0);
                        },
                        vec![],
                    )
                })
                .collect(),
        )
    };
    let tree = compute_layout(
        &div(0, |_| {}, vec![cb, filtered(9, false), filtered(12, true)]),
        Size::new(200.0, 100.0),
        &mut FixedTextMeasurer,
    );
    let idx = |id| tree.index_of(LayoutNodeId(id)).unwrap();
    let parents = |id| (tree.nodes[idx(id)].parent, tree.nodes[idx(id)].stacking_parent());
    assert_eq!(parents(3), (Some(idx(1)), Some(idx(2))), "opacity supplies the stacking parent");
    assert_eq!(parents(5), (Some(idx(1)), Some(idx(4))), "the static grid item's nearer context wins");
    assert_eq!(parents(7), (Some(idx(0)), Some(idx(2))), "fixed descendant crosses the positioned ancestors");
    assert_eq!(parents(8), (Some(idx(1)), None), "capturing a direct child needs no stacking parent override");
    for id in [9, 12] {
        for child in [id + 1, id + 2] {
            assert_eq!(parents(child), (Some(idx(id)), None));
            assert_eq!(tree.nodes[idx(child)].border_box.x, 36., "inset uses the filter's padding box");
        }
        assert!(!tree.is_viewport_fixed(idx(id + 2)));
    }
}
