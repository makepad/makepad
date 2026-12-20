//! A box out of flow that comes, goes or moves gives the tree a layout from scratch gives.
#![forbid(unsafe_code)]

use crate::page::frame_view::tests::{assert_renders_as, eval, load, page_of};
use crate::relayout_local::{dom_node, PSEUDO_ID_BASE};
use crate::PageSession;
use makepad_web_types::{Rect, Size};
use std::time::Duration;

/// Full layouts of the document under test, in boxes.
fn laid_out(p: &PageSession, framed: bool) -> usize {
    if !framed { return p.host.page.work.boxes_laid_out; }
    p.host.frames.by_iframe.values().next().expect("the iframe").render.view.work.boxes_laid_out
}

#[derive(Debug)]
struct BoxSnapshot {
    name: String,
    border: Rect,
    overflow: Rect,
    out_of_flow: bool,
    children: Vec<String>,
    stacking_parent: Option<String>,
    scroll: Size,
    floats: Vec<String>,
}

/// The boxes of the document under test in tree order, each with its overflow, its place among the
/// out-of-flow boxes and what it holds, in paint order; then the extent of the page.
fn boxes(p: &PageSession, framed: bool) -> (Vec<BoxSnapshot>, Size) {
    let host = &p.host;
    let frame = host.frames.by_iframe.values().next();
    let (tree, owners) = match frame.filter(|_| framed) {
        Some(f) => (&*f.render.paint_tree, &f.render.owners),
        None => (&host.paint_tree, &host.owners),
    };
    let name = |i: usize| {
        let Some(id) = tree.nodes[i].id else { return "anonymous".to_owned() };
        assert_eq!(tree.index_of(id), Some(i));
        let node = dom_node(id, owners).expect("the element of a box");
        let generated = if id.0 >= PSEUDO_ID_BASE { "generated in " } else { "" };
        format!("{generated}{}#{}", host.page.dom.element_data(node).map_or("", |e| e.tag.as_str()), host.page.dom.get_attr(node, "id").unwrap_or(""))
    };
    let (mut live, mut stack) = (Vec::new(), vec![0]);
    while let Some(i) = stack.pop() {
        live.push(i);
        for &c in &tree.nodes[i].children {
            assert!(c > i && tree.nodes[c].parent == Some(i), "{} in {}", name(c), name(i));
            stack.push(c);
        }
    }
    // An anonymous box has no place of its own among the elements.
    live.sort_by_key(|&i| (tree.nodes[i].id.is_none(), tree.nodes[i].tree_order, i));
    let listed = live.iter().map(|&i| {
        let n = &tree.nodes[i];
        BoxSnapshot {
            name: name(i), border: n.border_box, overflow: n.overflow_rect, out_of_flow: tree.out_of_flow_nodes.contains(&i),
            children: n.children.iter().map(|&c| name(c)).collect(), stacking_parent: n.stacking_parent().map(name),
            scroll: n.scroll_size(), floats: tree.floats_in_bfc(i).map(name).collect(),
        }
    }).collect();
    (listed, tree.content_size)
}

pub(crate) fn assert_same_boxes(p: &PageSession, reference: &PageSession, framed: bool, what: &str) {
    let ((shown, size), (expected, full)) = (boxes(p, framed), boxes(reference, framed));
    let near = |a: f32, b: f32| (a - b).abs() < 1. / 64.;
    let same = |a: &Rect, b: &Rect| near(a.x, b.x) && near(a.y, b.y) && near(a.width, b.width) && near(a.height, b.height);
    assert_eq!(shown.iter().map(|b| &b.name).collect::<Vec<_>>(), expected.iter().map(|b| &b.name).collect::<Vec<_>>(), "framed {framed}, {what}");
    for (a, b) in shown.iter().zip(&expected) {
        assert!(same(&a.border, &b.border) && same(&a.overflow, &b.overflow)
            && a.out_of_flow == b.out_of_flow && a.children == b.children && a.stacking_parent == b.stacking_parent
            && a.floats == b.floats && near(a.scroll.width, b.scroll.width) && near(a.scroll.height, b.scroll.height), "framed {framed}, {what}:\n{a:?}\n{b:?}");
    }
    assert!(near(size.width, full.width) && near(size.height, full.height), "framed {framed}, {what}: {size:?}, {full:?}");
}

/// Runs each step a frame after the one before, in a page that keeps its layout and in one that
/// does not; `true`: without a layout of the document.
fn check(html: &str, steps: &[(&str, bool)]) {
    for framed in [false, true] {
        let html = page_of(html, framed);
        let (mut p, mut reference) = (load(&html), load(&html));
        for p in [&mut p, &mut reference] { eval(p, framed, "0"); }
        for &(step, local) in steps {
            let before = laid_out(&p, framed);
            for p in [&mut p, &mut reference] {
                p.host.clock.advance(Duration::from_millis(16));
                eval(p, framed, &format!("{{ {step} }}"));
            }
            reference.invalidate_render_tree();
            eval(&mut reference, framed, "0");
            assert_renders_as(&p, &reference, framed, step);
            assert_same_boxes(&p, &reference, framed, step);
            assert_eq!(laid_out(&p, framed) == before, local, "framed {framed}, {step}: laid out in full");
        }
    }
}

const RUN: &str = "<script>const $ = id => document.getElementById(id);
    window.run = source => { const value = eval(source); document.body.offsetHeight; return String(value); };</script>";

#[test]
fn overlay_padding_updates_the_scroll_area_even_when_ink_stays_put() {
    let html = format!("<!doctype html><style>
        main{{position:relative;width:300px;height:80px}}
        #o{{position:absolute;left:0;top:0;width:40px;height:20px;padding-right:10px}}
        #o div{{width:90px;height:5px}}
        </style><main><div id=o><div></div></div></main>{RUN}");
    check(&html, &[("$('o').style.paddingRight='20px'", true), ("$('o').style.paddingRight='0px'", true)]);
}

#[test]
fn matching_overlays_keep_the_index_and_reordering_changes_paint_order() {
    let html = format!("<!doctype html><style>
        body{{margin:0}}
        #holder{{position:relative;width:300px;height:40px}}
        #a,#b{{position:absolute;left:0;top:0;width:25%;height:20px;background:red}}
        #b{{background:green}}
        </style><div id=holder><div id=a></div><div id=b></div></div>{RUN}");
    let mut p = load(&html);
    eval(&mut p, false, "0");
    let gen = p.host.paint_cache.layout_gen;
    eval(&mut p, false, "$('a').style.width='75%'");
    assert_eq!(p.host.paint_cache.layout_gen, gen);
    check(&html, &[("$('a').style.width='75%'", true),
        ("$('holder').appendChild($('a')); $('a').style.width='40%'", true),
        ("$('a').style.width='120%'", true)]);
}

#[test]
fn matching_overlay_refreshes_legend_and_marker_geometry() {
    let html = format!("<!doctype html><style>
        main{{position:relative;width:400px;height:200px}}
        #layer{{position:absolute;left:0;top:0;width:250px;height:160px}}
        fieldset{{border:3px solid}} legend{{width:40px}} li{{line-height:20px}}
        #layer.wide{{left:10px}} .wide legend{{width:140px}} .wide li{{line-height:48px}}
        </style><main><div id=layer><fieldset><legend>Title</legend></fieldset>
        <ul><li>item</li></ul></div></main>{RUN}");
    let geometry = |p: &PageSession| {
        let nodes = &p.paint_tree().nodes;
        (nodes.iter().find_map(|n| n.fieldset_legend()).unwrap(), nodes.iter().find_map(|n| n.marker_rect()).unwrap())
    };
    let mut p = load(&html);
    eval(&mut p, false, "0");
    let before = geometry(&p);
    let work = laid_out(&p, false);
    eval(&mut p, false, "$('layer').className='wide'");
    assert_eq!(laid_out(&p, false), work);
    let shown = geometry(&p);
    assert!(shown.0.width > before.0.width && shown.1.height > before.1.height);
    p.invalidate_render_tree();
    eval(&mut p, false, "0");
    assert_eq!(shown, geometry(&p));
}

#[test]
fn overlay_table_stops_painting_collapsed_borders() {
    let html = format!("<!doctype html><style>
        main{{position:relative;width:400px;height:200px}}
        #layer{{position:absolute;left:0;top:0;width:250px;height:150px}}
        td{{border:3px solid}} table{{border-collapse:collapse}}
        #layer.move{{left:10px}} .move table{{border-collapse:separate}}
        </style><main><div id=layer><table><tr><td>A</td><td>B</td></tr></table></div></main>{RUN}");
    let mut p = load(&html);
    eval(&mut p, false, "0");
    let edges = |p: &PageSession| p.paint_tree().nodes.iter().map(|n| n.collapsed_edges().len()).sum::<usize>();
    assert!(edges(&p) > 0);
    eval(&mut p, false, "$('layer').className='move'");
    assert_eq!(edges(&p), 0);
    p.invalidate_render_tree();
    eval(&mut p, false, "0");
    assert_eq!(edges(&p), 0);
}

#[test]
fn list_splices_preserve_both_signs_of_the_margins_at_the_edges() {
    let html = format!("<!doctype html><style>
        body{{margin:0}} header,footer{{height:10px;background:blue}} footer{{margin-top:20px}}
        section{{position:relative;height:34px;margin:6px 0 16px}} button{{position:absolute;right:4px;top:3px}}
        </style><header></header><main id=list><section></section><section id=last></section></main><footer></footer>{RUN}");
    check(&html, &[
        ("$('list').innerHTML='<section><button>first</button></section><section id=last></section>'", true),
        ("$('list').insertAdjacentHTML('beforeend','<section id=end></section>')", true),
        ("$('end').style.marginBottom='-2px'", false),
        ("$('list').firstElementChild.style.marginTop='22px'", false),
    ]);
}

#[test]
fn reordered_rows_use_the_final_origin_for_fractional_descendants() {
    // The first margin collapses through the list. Inside a wrapper it
    // places descendants across the 4096px boundary at a coarser precision.
    let html = format!("<!doctype html><style>
        body{{margin:0}} header{{height:3887.7537px}} section{{margin:16px 0;height:104px}}
        .inner{{height:65.9996px}} .label{{height:20px;background:blue}}
        </style><header></header><main id=list><section id=a><div class=inner></div><div class=label></div></section>\
        <section id=b></section></main>{RUN}");
    check(&html, &[("$('list').insertBefore($('b'),$('a'))", true), ("$('list').appendChild($('b'))", true)]);
}

#[test]
fn growing_blocks_respect_step_rounding_padding_and_collapsed_margins() {
    for (css, contents, edit) in [
        ("main{display:flow-root;height:200px} #card{block-step-size:64px} #card div{height:16px} #first{margin-top:8px}",
            "<div id=first></div>", "$('card').insertAdjacentHTML('beforeend','<div></div>')"),
        ("main{height:40px;padding-bottom:8px} #first{height:20px;margin-top:8px}",
            "<div id=first></div>", "$('card').insertAdjacentHTML('beforeend','<div style=height:40px></div>')"),
        ("main{display:flow-root;padding-bottom:4px} #last{height:20px;margin-bottom:-50px}",
            "<div id=last></div>", "$('card').insertAdjacentHTML('afterbegin','<div style=height:10px></div>')"),
        ("#space{height:2097150px} #card div{height:1px} #last{margin-bottom:0.1px}",
            "<div id=first></div><div id=last></div>", "$('first').remove()"),
    ] {
        let html = format!("<!doctype html><style>body{{margin:0}} footer{{height:20px}} {css}</style>
            <div id=space></div><main><div id=card>{contents}</div></main><footer></footer>{RUN}");
        check(&html, &[(edit, false)]);
    }
}

#[test]
fn a_static_list_owns_the_absolute_children_of_its_positioned_rows() {
    let html = format!("<!doctype html><style>
        body{{margin:0}} #list{{height:120px;overflow:hidden}}
        section{{position:relative;height:32px}} .group{{opacity:.8}}
        button{{position:absolute;top:2px;right:5px;width:40px;height:20px}}
        i{{display:block;width:8px;height:8px;transform:rotate(12deg)}}
        </style><main id=list><section id=first><div class=group><button id=b>go</button></div></section></main>
        <footer>outside</footer>{RUN}");
    check(&html, &[("$('list').insertAdjacentHTML('beforeend', '<section id=second><div class=group><button id=c><i></i></button></div></section>')", true),
        ("$('first').remove()", true), ("$('list').textContent='empty'", true)]);
}

#[test]
fn a_clip_margin_exposes_part_of_an_absolute_child_to_the_outer_scroller() {
    let html = format!("<!doctype html><style>
        body{{margin:0}} main{{width:80px;height:20px;overflow:hidden}}
        #list{{height:20px;overflow:clip;overflow-clip-margin:50px}}
        section{{position:relative;height:20px}}
        i{{position:absolute;left:100px;top:2px;width:10px;height:10px;background:blue}}
        </style><main><div id=list></div></main>{RUN}");
    check(&html, &[("$('list').insertAdjacentHTML('beforeend','<section><i></i></section>')", false),
        ("$('list').textContent=''", false)]);
}

#[test]
fn a_clip_margin_can_change_an_outer_gutter_before_a_width_read() {
    let html = format!("<!doctype html><style>
        main{{width:120px;height:60px;overflow:auto;scrollbar-width:thin}}
        #panel{{position:relative;height:40px;overflow:clip;overflow-clip-margin:40px}}
        #tip{{position:absolute;left:0;top:0;width:10px;height:10px}}
        </style><main><div id=panel><div id=tip></div></div></main>{RUN}");
    for framed in [false, true] {
        let mut p = load(&page_of(&html, framed));
        let width = "$('panel').offsetWidth";
        assert_eq!(eval(&mut p, framed, width), "120");
        for (height, expected) in [(90, "114"), (10, "120")] {
            let shown = eval(&mut p, framed, &format!("$('tip').style.height='{height}px'; {width}"));
            p.invalidate_render_tree();
            assert_eq!(shown, eval(&mut p, framed, width));
            assert_eq!(shown, expected);
        }
    }
}

#[test]
fn a_new_row_uses_the_stretched_flex_items_definite_height() {
    for row in ["height:50%", "height:20px;top:50%"] {
        let html = format!("<!doctype html><style>
            body{{margin:0}} main{{display:flex;height:100px}}
            #list{{width:100px;min-width:0;min-height:100px;overflow:hidden}}
            section{{position:relative;background:blue;{row}}}
            i{{position:absolute;bottom:0;left:0;width:8px;height:8px;background:red}}
            </style><main><div id=list></div></main>{RUN}");
        check(&html, &[("$('list').insertAdjacentHTML('beforeend','<section><i></i></section>')", false)]);
    }
}

#[test]
fn a_relative_offset_does_not_move_a_float_exclusion() {
    for shifted in ["aside", "#list", ".float-parent"] {
        let float = if shifted == ".float-parent" { "<section class=float-parent><aside></aside></section>" } else { "<aside></aside>" };
        let html = format!("<!doctype html><style>
            body{{margin:0}} main{{width:200px}} aside{{float:left;width:50px;height:60px}}
            #list{{height:60px}} {shifted}{{position:relative;left:300px}}
            section{{position:relative}} i{{position:absolute;top:0;right:0;width:8px;height:8px}}
            </style><main>{float}<div id=list></div></main>{RUN}");
        check(&html, &[("$('list').insertAdjacentHTML('beforeend','<section><span>text</span><i></i></section>')", false)]);
    }
}

#[test]
fn a_negative_margin_reaches_a_float_outside_the_parent_border() {
    for h in [0, 60] {
        let html = format!("<!doctype html><style>
            body{{margin:0}} main{{width:200px}} aside{{float:left;width:50px;height:60px}}
            #list{{height:{h}px;margin-left:100px}} section{{margin-left:-100px;height:30px}}
            </style><main><aside></aside><div id=list><section></section></div></main>{RUN}");
        check(&html, &[("$('list').insertAdjacentHTML('beforeend','<section><span>text</span></section>')", false)]);
    }
}

#[test]
fn a_static_list_cannot_keep_a_child_that_changes_containing_block() {
    let html = format!("<!doctype html><style>
        body{{margin:0}} #list{{height:120px;overflow:hidden}}
        #outside{{position:relative}} .row{{position:relative;height:32px}}
        i{{position:absolute;top:2px;right:5px;width:40px;height:20px;background:blue}}
        </style><main id=outside><div id=list><section class=row id=entry><i></i></section></div></main>{RUN}");
    check(&html, &[("$('entry').className=''; $('list').appendChild(document.createElement('span'))", false),
        ("$('entry').className='row'; $('list').appendChild(document.createElement('span'))", false)]);
}

#[test]
fn nested_transforms_on_a_positioned_control_keep_exact_overflow() {
    let html = format!("<!doctype html><style>
        body{{margin:0}}
        #holder{{position:relative;width:300px;height:80px;overflow:hidden}}
        #knob{{position:absolute;left:40px;top:20px;width:40px;height:40px;transform:rotate(15deg)}}
        #handle{{width:80px;height:20px;background:blue;transform:rotate(-15deg)}}
        </style><div id=holder><div id=knob><div id=handle></div></div></div>{RUN}");
    check(&html, &[("$('knob').style.left='80px'", true),
        ("$('knob').style.width='45px'", true), ("$('knob').style.left='280px'", true)]);
}

#[test]
fn growing_a_list_can_reserve_and_release_a_viewport_gutter() {
    let html = format!("<!doctype html><style>
        html{{scrollbar-width:thin}} body{{margin:0}}
        #first{{height:20px;margin-top:8px}} #extra{{height:800px}}
        </style><main><div id=card><div id=first></div></div></main>{RUN}");
    check(&html, &[("$('card').insertAdjacentHTML('beforeend','<div id=extra></div>')", false),
        ("$('extra').remove()", false)]);
}

#[test]
fn local_overlays_use_the_viewport_inside_the_documents_gutter() {
    let html = format!("<!doctype html><style>
        html{{scrollbar-width:thin}}
        body{{margin:0;height:1300px}}
        #holder{{position:relative;width:100%;height:100px;overflow:hidden}}
        #bar{{position:absolute;bottom:0;left:0;width:25%;height:4px;background:red}}
        #hud{{position:fixed;right:3px;top:10%;width:40%;height:8px;background:green}}
        </style><div id=holder><div id=bar></div></div><div id=hud></div>{RUN}");
    check(&html, &[("$('bar').style.width='60%'", true), ("$('bar').style.left='15px'", true),
        ("$('hud').style.width='54%'", true), ("$('hud').style.right='12px'", true)]);
}

#[test]
fn revealing_a_multicolumn_overlay_preserves_every_fragment() {
    let html = format!("<!doctype html><style>
        #panel{{position:fixed;left:0;top:0;width:100px;height:30px;column-count:2;column-gap:0;column-fill:auto}}
        #content{{height:60px;background:red}}
        </style><div id=panel style='display:none'><div id=content></div></div>{RUN}");
    let mut p = load(&html);
    eval(&mut p, false, "$('panel').style.display='block'");
    let id = crate::tree_build::layout_id(crate::hover_fast::tests::by_id(&p, "content"));
    let fragments = |p: &PageSession| {
        let tree = p.paint_tree();
        tree.fragments_of(id).iter().map(|&i| {
            let n = &tree.nodes[i];
            (n.fragment_index, n.fragment_count, n.border_box)
        }).collect::<Vec<_>>()
    };
    let shown = fragments(&p);
    p.invalidate_render_tree();
    eval(&mut p, false, "0");
    assert_eq!(shown, fragments(&p));
    assert_eq!(shown.len(), 2);
}

#[test]
fn viewport_and_inset_anchor_overlays_leave_flow_alone() {
    let html = format!("<!doctype html><style>
        body{{margin:0;height:2000px}} .row{{display:flex;align-items:center;padding:8px;gap:12px}}
        button{{anchor-name:--button;height:32px}} .popup{{display:none;z-index:5;padding:4px}} .on{{display:block}}
        #hint{{position:absolute;position-anchor:--button;left:anchor(left);top:anchor(bottom);margin-top:5px}}
        #menu{{position:fixed;right:10px;top:15px;width:86px}} .item{{height:28px;display:flex;align-items:center}}
    </style><div class=row><b>A</b><button>More</button><div class=popup id=hint>Options</div></div>
    <div class=popup id=menu><div class=item>Save</div><div class=item>Open</div></div>{RUN}");
    check(&html, &[
        ("$('hint').classList.add('on')", true), ("$('menu').classList.add('on')", true),
        ("scrollTo(0,200)", true), ("$('hint').classList.remove('on')", true),
        ("$('menu').style.right='25px'", true), ("$('menu').classList.remove('on')", true),
    ]);
}

#[test]
fn a_menu_opens_and_closes_without_a_layout_of_the_page() {
    let menu = |n: usize| format!("<li class=entry id=e{n}><input type=checkbox id=t{n}><b>menu {n}</b><ul class=menu id=m{n}>\
        <li id=a{n}><a>one</a></li><li><a class=deep>two<i class=badge></i></a></li><li><s>float</s>three</li></ul></li>");
    let html = format!("<!doctype html><style>
        body{{margin:0}} nav{{display:flex;padding:4px;height:20px}} .bar{{display:flex;margin:0;padding:0}} li{{list-style:none}}
        .entry{{position:relative;display:flex;align-items:center;padding:0 8px}}
        .menu{{display:none;position:absolute;top:100%;left:0;width:120px;padding:0;margin:0;z-index:3;flex-direction:column}}
        input:checked ~ .menu{{display:flex}} .deep{{position:relative;display:block}} s{{float:left}}
        .badge{{position:absolute;right:0;top:2px;width:6px;height:6px;z-index:1}} .menu.wide{{width:180px}} .menu.away{{left:30px;top:50%}}
        main{{height:400px}} .in::after{{content:'.';position:absolute;bottom:0;right:0}}
    </style><header><nav><ul class=bar>{}{}{}</ul></nav></header><main><p id=p>text</p></main>{RUN}", menu(1), menu(2), menu(3));
    check(&html, &[
        ("$('t2').click()", true),
        ("$('a2').append(' and more')", true),
        ("$('t2').click()", true),
        ("$('t1').click(); $('t3').click()", true),
        ("$('t1').click(); $('t2').click()", true),
        ("$('m2').className = 'menu wide'", true),
        ("$('m2').className = 'menu away'", true),
        ("$('m2').className = 'menu in'", true),
        ("$('m2').style.padding = '5px'", true),
        ("$('m2').lastChild.remove()", true),
        ("$('m2').prepend($('m2').lastChild)", true),
        ("$('t3').click(); $('p').textContent = 'changed'", true),
        ("$('m2').style.display = 'none'", true),
        ("$('m2').style.display = 'grid'", true),
        ("$('m2').scrollTop", true),
        // In flow it takes room.
        ("$('m2').style.position = 'static'", false),
        ("$('m2').style.position = ''", false),
        ("$('e2').style.position = 'static'", false),
        ("$('t2').click()", true),
    ]);
}

#[test]
fn a_menu_opens_alone_while_its_icon_turns() {
    let html = format!("<!doctype html><style>
        body{{margin:0}} nav{{position:relative;padding-bottom:20px}} input{{margin:0}} b{{display:block;width:10px;height:10px;margin:4px;transform:rotate(0deg);transition:all 1000s linear}}
        ul{{display:none;position:absolute;top:100%;left:0;width:90px;margin:0;padding:0}} :checked ~ ul{{display:block}}
        :checked ~ b{{transform:rotate(45deg);background:rgb(9,9,9)}}
    </style><nav><input id=t type=checkbox><b id=icon></b><ul><li>one</li><li>two</li></ul></nav><p>text</p>{RUN}");
    check(&html, &[
        ("$('t').click()", true),
        ("$('t').click()", true),
        // Seeking the icon's transform still leaves the menu independent.
        ("$('t').click(); $('icon').getAnimations()[0].currentTime = 5e5", true),
        ("$('t').click()", true),
    ]);
}

#[test]
fn what_an_overlay_covers_reaches_every_box_around_it() {
    let html = format!("<!doctype html><style>
        body{{margin:0}} #scroller{{overflow:auto;width:200px;height:100px}} #fixed{{height:30px}} #clip{{overflow:hidden;height:60px}}
        #turned{{transform:rotate(10deg);width:100px}} .at{{position:relative;height:20px;width:60px}} .box{{display:none;position:absolute;left:10px;top:10px;width:40px;height:40px}}
        .on > .box{{display:block}} .far > .box{{left:300px;top:50px}} .before > .box{{left:-100px;top:-100px}} .flow{{height:500px}}
    </style><div id=fixed><div class=at id=a><i class=box></i></div></div><div id=scroller><div><div class=at id=b><i class=box></i></div></div></div>
    <div id=clip><div class=at id=c><i class=box></i></div></div><div id=turned><div class=at id=d><i class=box><u style='transform:rotate(3deg);display:block;width:50px'>x</u></i></div></div>
    <div class=flow></div><div class=at id=last><i class=box></i></div>{RUN}");
    let moves = |id: &str| ["at on", "at on far", "at on before", "at on", "at"].map(|c| format!("$('{id}').className = '{c}'"));
    let extents = "[...document.querySelectorAll('div')].map(e => [e.scrollWidth, e.scrollHeight]).join()".to_owned();
    for id in ["a", "b", "c", "d", "last"] {
        // What reaches past the page, or sets how far a box scrolls and leaves, asks for a layout: any is right.
        let steps: Vec<String> = moves(id).into_iter().flat_map(|m| [m, extents.clone()]).collect();
        for framed in [false, true] {
            let html = page_of(&html, framed);
            let (mut p, mut reference) = (load(&html), load(&html));
            for p in [&mut p, &mut reference] { eval(p, framed, "0"); }
            for step in &steps {
                let shown = eval(&mut p, framed, step);
                eval(&mut reference, framed, step);
                reference.invalidate_render_tree();
                assert_eq!(shown, eval(&mut reference, framed, step), "framed {framed}, {id}: {step}");
                assert_same_boxes(&p, &reference, framed, step);
            }
        }
    }
}

#[test]
fn an_overlay_that_needs_more_than_its_own_layout_gets_it() {
    let html = format!("<!doctype html><style>
        body{{margin:0}} #at{{position:relative;height:100px;width:200px}} .box{{display:none;position:absolute;left:5px;top:5px;width:40px;height:40px}}
        .on{{display:block}} #plain{{opacity:.5}} #named{{anchor-name:--a}} #tied{{position:absolute;position-anchor:--a;left:anchor(right);top:0}}
        #auto{{left:auto}} #pinned{{position:fixed;left:0;top:0}} #wrap{{display:inline}}
    </style><div id=at>one <span class=box id=between></span> two<div id=plain><i class=box id=stacked></i></div><i class=box id=named>name</i><i id=tied>tied</i>
    <i class=box id=auto>auto</i><i class=box id=holds>holds<b id=pinned>pinned</b></i><span id=wrap><i class=box id=inline>inline</i></span>
    <details id=closed>more<i class=box id=unseen>unseen</i></details><ol><li>1<div class=box id=list><li id=item>2</li></div><li>3</ol></div>{RUN}");
    let steps: Vec<String> = ["between", "stacked", "named", "auto", "holds", "inline", "unseen", "list"].iter()
        .flat_map(|id| [format!("$('{id}').classList.add('on')"), format!("$('{id}').classList.remove('on')")]).collect();
    for framed in [false, true] {
        let html = page_of(&html, framed);
        let (mut p, mut reference) = (load(&html), load(&html));
        for p in [&mut p, &mut reference] { eval(p, framed, "0"); }
        for step in &steps {
            for p in [&mut p, &mut reference] { eval(p, framed, step); }
            reference.invalidate_render_tree();
            eval(&mut reference, framed, "0");
            assert_renders_as(&p, &reference, framed, step);
            assert_same_boxes(&p, &reference, framed, step);
        }
    }
}
