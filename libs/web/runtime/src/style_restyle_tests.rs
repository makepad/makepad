//! Structural edits and the same edits with a fresh cascade and layout.
#![forbid(unsafe_code)]

use crate::hover_fast::tests::{by_id, page};
use crate::page::frame_view::tests::{assert_renders_as, load, run};
use crate::tree_build::layout_id;
use crate::PageSession;
use makepad_web_dom::Namespace;
use makepad_web_layout::PaintContent;
use makepad_web_types::{CanvasHandle, FixedTextMeasurer, Point, Size, VideoHandle};

fn check(html: &str, edit: impl Fn(&mut PageSession)) -> PageSession {
    let (mut p, mut fresh) = (page(html), page(html));
    let before = p.host.page.full_restyles;
    fresh.invalidate_render_tree();
    for tab in [&mut p, &mut fresh] {
        edit(tab);
        tab.host.flush_layout(&mut FixedTextMeasurer);
    }
    assert_eq!(p.host.page.full_restyles, before, "restyled the whole document");
    assert_eq!(p.paint_tree().viewport_scroll, fresh.paint_tree().viewport_scroll);
    assert_renders_as(&p, &fresh, false, "structural restyle");
    p
}

#[test]
fn attributes_below_a_relational_anchor_reuse_clean_row_interiors() {
    // Visiting the clean table in the structural pass would force a full cascade.
    let p = check("<!doctype html><style>
        main:has([hidden]){padding-left:12px}
        [expanded] b{display:block;height:24px}
        </style><main><article><table><tr><td>unchanged</td></tr></table></article>
        <article id=row><b id=label>label</b><i id=more>more</i></article></main>", |p| {
        let [row, more] = ["row", "more"].map(|id| by_id(p, id));
        p.host.page.dom.set_attr(more, "hidden", "");
        p.host.page.dom.set_attr(row, "expanded", "");
    });
    assert_eq!(p.paint_tree().find(layout_id(by_id(&p, "label"))).unwrap().content_box.height, 24.);
}

#[test]
fn nested_structural_tests_only_cross_the_list_containing_their_subject() {
    let p = check("<!doctype html><style>
        .tools:not(:empty) b{display:block;height:12px}
        .tools:where(:not(:last-child)) b{height:30px}
        .tools:not(:has(> .off)) b{width:24px}
        </style><main id=list><article id=row><div class=tools><b id=label></b></div></article></main>", |p| {
        let list = by_id(p, "list");
        let dom = &mut p.host.page.dom;
        let extra = dom.create_element(Namespace::Html, "article");
        dom.append_child(list, extra).unwrap();
    });
    let inv = crate::style_inval::AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    let crosses = |id| inv.structural_descendants.crosses(&p.host.page.dom, by_id(&p, id));
    assert!(!crosses("list"));
    assert!(crosses("row"));
    let label = p.paint_tree().find(layout_id(by_id(&p, "label"))).unwrap();
    assert_eq!((label.content_box.width, label.content_box.height), (24., 12.));
}

#[test]
fn nested_structural_tests_recheck_changed_positions_and_ancestor_paths() {
    for selector in [".row:where(:not(:last-child)) b", ".tools:is(.row:not(:last-child) .tools) b"] {
        let p = check(&format!("<!doctype html><style>b{{display:block;height:12px}} {selector}{{height:30px}}</style>
            <main id=list><article class=row><div class=tools><b id=label></b></div></article></main>"), |p| {
            let list = by_id(p, "list");
            let dom = &mut p.host.page.dom;
            let extra = dom.create_element(Namespace::Html, "article");
            dom.append_child(list, extra).unwrap();
        });
        assert_eq!(p.paint_tree().find(layout_id(by_id(&p, "label"))).unwrap().content_box.height, 30., "{selector}");
    }
}

#[test]
fn nested_structural_tests_keep_implicit_state_dependencies() {
    for selector in [".tools:is(:first-child,:lang(fr))", ".tools:not(:has(> input:checked))"] {
        let p = page(&format!("<!doctype html><style>{selector} b{{color:red}}</style>
            <main id=list><article><div class=tools><input type=checkbox><b>label</b></div></article></main>"));
        let inv = crate::style_inval::AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
        assert!(inv.structural_descendants.crosses(&p.host.page.dom, by_id(&p, "list")), "{selector}");
    }
}

#[test]
fn media_leaves_keep_their_pictures_and_skip_fallback_children() {
    let p = check("<!doctype html><style>video,canvas{display:block;width:40px;height:20px}
        .wide video,.wide canvas{width:80px}</style>
        <main id=m><video id=v><b>fallback</b></video><canvas id=c></canvas><i id=text>label</i></main>", |p| {
        let [m, v, c, text] = ["m", "v", "c", "text"].map(|id| by_id(p, id));
        p.host.page.pictures.videos.insert(v, (Some(VideoHandle(1)), Size::new(120., 60.)));
        p.host.page.pictures.canvases.insert(c, CanvasHandle(2));
        let dom = &mut p.host.page.dom;
        dom.set_attr(m, "class", "wide");
        dom.append_child(c, text).unwrap();
        let audio = dom.create_element(Namespace::Html, "audio");
        dom.append_child(m, audio).unwrap();
    });
    for (id, content) in [("v", PaintContent::Video(VideoHandle(1))), ("c", PaintContent::Canvas(CanvasHandle(2)))] {
        let n = p.paint_tree().find(layout_id(by_id(&p, id))).unwrap();
        assert_eq!(n.content, content);
        assert_eq!(n.content_box.width, 80.);
    }
    assert!(!p.host.styles.elements.contains_key(&by_id(&p, "text")));
}

#[test]
fn taking_a_video_out_of_flow_suppresses_scroll_anchoring() {
    let p = check("<!doctype html><style>body{margin:0} video{display:block;width:60px;height:60px}
        .pinned video{position:absolute;top:0} section{height:100px} footer{height:800px}</style>
        <main id=m><video></video><section>first</section><section>second</section><footer></footer></main>", |p| {
        p.host.paint_tree.set_viewport_scroll(Point::new(0., 160.));
        p.host.page.scroll_state.anchoring.scrolled(None);
        let m = by_id(p, "m");
        let dom = &mut p.host.page.dom;
        dom.set_attr(m, "class", "pinned");
        let sibling = dom.create_element(Namespace::Html, "i");
        dom.append_child(m, sibling).unwrap();
    });
    assert_eq!(p.paint_tree().viewport_scroll.y, 160.);
}

#[test]
fn a_sibling_edit_keeps_an_existing_frame() {
    let p = check("<!doctype html><style>main.on{padding:10px}</style>
        <main id=m><iframe id=f srcdoc='<b>child</b>'></iframe></main>", |p| {
        let m = by_id(p, "m");
        let dom = &mut p.host.page.dom;
        dom.set_attr(m, "class", "on");
        let label = dom.create_element(Namespace::Html, "i");
        dom.append_child(m, label).unwrap();
    });
    assert!(p.paint_tree().subframes.contains_key(&layout_id(by_id(&p, "f"))));
}

#[test]
fn inserting_a_sibling_keeps_the_sample_of_an_unchanged_animation() {
    let p = check("<!doctype html><style>
        @keyframes fade{from{opacity:0}to{opacity:1}}
        canvas{animation:fade 2s linear -1s paused}
        .wide span{display:block;width:60px}
        </style><main id=m><canvas id=c></canvas><span id=s>title</span></main>", |p| {
        let m = by_id(p, "m");
        let dom = &mut p.host.page.dom;
        dom.set_attr(m, "class", "wide");
        let label = dom.create_element(Namespace::Html, "i");
        dom.append_child(m, label).unwrap();
    });
    assert_eq!(p.paint_tree().find(layout_id(by_id(&p, "s"))).unwrap().border_box.width, 60.);
    assert_eq!(p.paint_tree().find(layout_id(by_id(&p, "c"))).unwrap().style.box_style.fx.opacity, 0.5);
}

#[test]
fn clean_animated_sibling_updates_both_style_positions() {
    let p = check("<!doctype html><style>
        @keyframes shift{from,to{transform:translateX(10px)}}
        #box{animation:shift 1s linear paused}
        </style><main id=m><div id=box></div></main>", |p| {
        let [m, b] = ["m", "box"].map(|id| by_id(p, id));
        let dom = &mut p.host.page.dom;
        let label = dom.create_element(Namespace::Html, "i");
        dom.insert_before(m, label, Some(b)).unwrap();
    });
    let b = by_id(&p, "box");
    for styles in [&p.host.base_styles, &p.host.styles] {
        assert_eq!(styles.elements[&b].box_style.ext.as_ref().and_then(|e| e.sibling_info), Some((2, 2)));
    }
}

#[test]
fn sibling_edits_resolve_tree_counting_keyframes_again() {
    let mut p = load("<!doctype html><style>
        body{margin:0}
        @keyframes shift{from,to{transform:translateX(calc(sibling-count() * 10px))}}
        #box{height:10px;animation:shift 1s linear paused}
        </style><main><div id=box></div></main>");
    assert_eq!(run(&mut p, "box.getBoundingClientRect().left"), "10");
    assert_eq!(run(&mut p, "box.after(document.createElement('i')); box.getBoundingClientRect().left"), "20");
}

#[test]
fn slotted_keyframes_see_the_same_parent_changes_as_a_fresh_cascade() {
    let html = "<!doctype html><style>
        @keyframes fade{from,to{opacity:inherit}}
        #box{animation:fade 1s linear paused}
        </style><x-host id=stage style='opacity:.25'><div id=box></div></x-host>
        <script>stage.attachShadow({mode:'open'}).innerHTML = '<slot></slot>'</script>";
    let (mut p, mut fresh) = (load(html), load(html));
    fresh.invalidate_render_tree();
    let change = "stage.style.opacity = '.75'; stage.append(document.createElement('i')); getComputedStyle(box).opacity";
    assert_eq!(run(&mut p, change), run(&mut fresh, change));
    assert_renders_as(&p, &fresh, false, "slotted animation");
}

#[test]
fn hiding_a_shadow_wrapper_ends_animations_on_assigned_children() {
    let mut p = load("<!doctype html><style>
        @keyframes fade{from{opacity:0}to{opacity:1}}
        #box{animation:fade 2s linear -1s paused}
        </style><x-host id=stage><div id=box>caption</div></x-host>
        <script>stage.attachShadow({mode:'open'}).innerHTML = '<div><slot></slot></div>'</script>");
    let id = by_id(&p, "box");
    assert!(p.host.animations.animations.iter().any(|a| a.node == id));
    run(&mut p, "stage.shadowRoot.firstChild.style.display = 'none'");
    assert!(!p.host.animations.animations.iter().any(|a| a.node == id));
    assert!(!p.host.base_styles.elements.contains_key(&id));
    assert!(!p.host.styles.elements.contains_key(&id));
}

#[test]
fn moved_script_animation_resolves_inherit_against_its_new_parent() {
    let mut p = load("<!doctype html><main style='opacity:.25'><div id=box></div></main>
        <section id=dest style='opacity:.75'></section>");
    assert_eq!(run(&mut p, "
        const effect = box.animate({opacity:['inherit','inherit']}, {duration:1000,fill:'both'});
        effect.pause();
        getComputedStyle(box).opacity"), "0.25");
    assert_eq!(run(&mut p, "dest.append(box); getComputedStyle(box).opacity"), "0.75");
}

#[test]
fn inserted_boxes_query_the_nearest_container_for_size_and_starting_style() {
    let p = check("<!doctype html><style>
        section{container-type:inline-size;width:300px} #inner{width:100px}
        b{display:block;width:25cqw;transition:opacity 1s linear}
        @container (width < 200px){@starting-style{b{opacity:.25}}}
        @container (width > 200px){@starting-style{b{opacity:.75}}}
        </style><section id=outer><section id=inner></section></section>", |p| {
        for (parent, id) in [("inner", "a"), ("outer", "b")] {
            let parent = by_id(p, parent);
            let dom = &mut p.host.page.dom;
            let child = dom.create_element(Namespace::Html, "b");
            dom.set_attr(child, "id", id);
            dom.append_child(parent, child).unwrap();
        }
    });
    for (id, width, opacity) in [("a", 25., 0.25), ("b", 75., 0.75)] {
        let n = by_id(&p, id);
        assert_eq!(p.paint_tree().find(layout_id(n)).unwrap().content_box.width, width);
        let t = p.host.animations.transitions.iter().find(|t| t.node == n).unwrap();
        assert_eq!(t.from.box_style.fx.opacity, opacity);
    }
}

#[test]
fn sibling_count_changes_queries_inside_an_unchanged_container() {
    let p = check("<!doctype html><style>
        section{container-type:inline-size;width:200px} b{display:block;height:10px}
        @container (width = calc(100px * sibling-count())){b{height:20px}}
        </style><main id=m><section><b id=child></b></section></main>", |p| {
        let m = by_id(p, "m");
        let dom = &mut p.host.page.dom;
        let sibling = dom.create_element(Namespace::Html, "i");
        dom.append_child(m, sibling).unwrap();
    });
    assert_eq!(p.paint_tree().find(layout_id(by_id(&p, "child"))).unwrap().content_box.height, 20.);
}

#[test]
fn variable_changes_reuse_unaffected_boxes_but_update_their_computed_values() {
    let html = "<!doctype html><style>
        main{container-type:inline-size;--size:20px} main.wide{--size:50px}
        aside{display:flow-root} article{height:12px}
        section{height:var(--size)} section::before{display:block;content:'X';width:var(--size)}
        </style><main id=stage><aside id=stable><article id=label>still</article></aside>
        <section id=depend></section></main>";
    let (mut p, mut fresh) = (load(html), load(html));
    let before = p.host.page.full_restyles;
    let stable = by_id(&p, "stable");
    for class in ["wide", ""] {
        fresh.invalidate_render_tree();
        for tab in [&mut p, &mut fresh] {
            let stage = by_id(tab, "stage");
            tab.host.page.dom.set_attr(stage, "class", class);
            tab.host.flush_layout(&mut FixedTextMeasurer);
        }
        let read = "[getComputedStyle(label).getPropertyValue('--size'), depend.offsetHeight,
             getComputedStyle(depend,'::before').width].join(',')";
        assert_eq!(run(&mut p, read), run(&mut fresh, read));
        assert_eq!(p.host.page.full_restyles, before);
        assert!(p.host.page.layout_reuse.as_ref().unwrap().cache.reused(layout_id(stable)));
        let paint = &p.paint_tree().find(layout_id(stable)).unwrap().style;
        assert_eq!(paint.custom_properties, p.host.styles.elements.get(&stable).unwrap().custom_properties);
        assert_renders_as(&p, &fresh, false, class);
    }
}

#[test]
fn inherited_variables_refresh_local_effects_and_queries_in_one_subtree() {
    let html = "<!doctype html><style>
        main{--amount:.25;--shift:5px} section{container-type:inline-size}
        b{display:block;width:40px;height:12px}
        @container style(--shift:15px){b{width:65px}}
        </style><main id=stage><section><b id=badge></b><i id=label></i></section></main>";
    let (mut p, mut fresh) = (load(html), load(html));
    for tab in [&mut p, &mut fresh] {
        run(tab, "
            const fade = badge.animate({opacity:['var(--amount)','var(--amount)']},1000);
            const move = label.animate({transform:['translateX(var(--shift))','translateX(var(--shift))']},1000);
            fade.pause(); move.pause(); fade.currentTime = move.currentTime = 500;");
    }
    let before = p.host.page.full_restyles;
    for value in ["--amount:.75;--shift:15px", "--amount:.5;--shift:10px"] {
        fresh.invalidate_render_tree();
        let change = format!("stage.style.cssText = '{value}';
            [getComputedStyle(badge).opacity, badge.offsetWidth, getComputedStyle(label).transform].join(',')");
        let expected = run(&mut fresh, &change);
        assert_eq!(run(&mut p, &change), expected);
        assert_renders_as(&p, &fresh, false, value);
        assert_eq!(p.host.page.full_restyles, before, "{value}");
    }
}

#[test]
fn inserting_a_query_container_measures_it_without_recascading_unrelated_effects() {
    let html = "<!doctype html><style>
        section{container-type:inline-size;width:180px} b{display:block;height:16px}
        @container (width > 200px){b{height:40px}}
        </style><div id=badge>badge</div><main id=list></main>";
    let (mut p, mut fresh) = (load(html), load(html));
    for tab in [&mut p, &mut fresh] {
        assert_eq!(run(tab, "const a = badge.animate({opacity:[0,1]},1000);
            a.pause(); a.currentTime=250; getComputedStyle(badge).opacity"), "0.25");
    }
    let before = p.host.page.full_restyles;
    fresh.invalidate_render_tree();
    for tab in [&mut p, &mut fresh] {
        run(tab, "list.innerHTML = '<section id=card><b id=label>caption</b></section>'");
    }
    assert_eq!(p.host.page.full_restyles, before);
    assert_eq!(p.host.styles.max_container_depth, 1);
    let id = by_id(&p, "card");
    assert_eq!(p.host.styles.containers[&id].size, Some(Size::new(180., 16.)));
    assert_renders_as(&p, &fresh, false, "inserted query container");
    assert_eq!(run(&mut p, "card.style.width='201px'; getComputedStyle(label).height"), "40px");
    assert_eq!(run(&mut p, "getComputedStyle(badge).opacity"), "0.25");
}

#[test]
fn inserted_nested_queries_converge_before_new_boxes_start_transitions() {
    let html = "<!doctype html><style>
        section{container-type:inline-size;width:320px} article{container-type:inline-size;width:80px}
        @container (width > 300px){article{width:50cqw}}
        b{display:block;height:10px;transition:opacity 1s linear}
        @container (width > 100px){b{height:25cqw} @starting-style{b{opacity:.5}}}
        </style><main id=list></main>";
    let (mut p, mut fresh) = (load(html), load(html));
    fresh.invalidate_render_tree();
    for tab in [&mut p, &mut fresh] {
        run(tab, "list.innerHTML = '<section><article><b id=label>caption</b></article></section>'");
    }
    assert_renders_as(&p, &fresh, false, "nested new containers");
    assert_eq!(p.host.styles.max_container_depth, 2);
    let id = by_id(&p, "label");
    assert_eq!(p.paint_tree().find(layout_id(id)).unwrap().content_box.height, 40.);
    let t = p.host.animations.transitions.iter().find(|t| t.node == id).unwrap();
    assert_eq!(t.from.box_style.fx.opacity, 0.5);
}

#[test]
fn a_new_container_can_change_only_the_starting_style() {
    let mut p = load("<!doctype html><style>
        section{container-type:inline-size;width:320px} b{display:block;height:10px;transition:opacity 1s linear}
        @container (width > 200px){@starting-style{b{opacity:.5}}}
        </style><main id=list></main>");
    run(&mut p, "list.innerHTML = '<section><b id=label>caption</b></section>'");
    let id = by_id(&p, "label");
    let t = p.host.animations.transitions.iter().find(|t| t.node == id).unwrap();
    assert_eq!(t.from.box_style.fx.opacity, 0.5);
}

#[test]
fn starting_styles_inherit_from_the_slot_on_both_cascade_paths() {
    for fresh in [false, true] {
        let mut p = load("<!doctype html><style>
            b{display:block;transition:opacity 1s linear} @starting-style{b{opacity:var(--start)}}
            </style><x-host style='--start:.25' id=stage></x-host>
            <script>stage.attachShadow({mode:'open'}).innerHTML = '<slot style=--start:.75></slot>'</script>");
        if fresh { p.invalidate_render_tree(); }
        run(&mut p, "stage.innerHTML = '<b id=child>added</b>'");
        let node = by_id(&p, "child");
        let effect = p.host.animations.transitions.iter().find(|t| t.node == node).unwrap();
        assert_eq!(effect.from.box_style.fx.opacity, 0.75, "fresh {fresh}");
    }
}

#[test]
fn inserted_pseudos_query_their_originating_container_for_starting_style() {
    use crate::web_anim_engine::AnimTarget;
    let mut p = load("<!doctype html><style>
        main,section{container-type:inline-size} main{width:80px} section{width:300px}
        section,section::before,section::after{transition:opacity 1s linear}
        section::before,section::after{content:'card';display:block}
        @container (width < 200px){@starting-style{section{opacity:.5}}}
        @container (width > 200px){@starting-style{section::before{opacity:.25} section::after{opacity:.75}}}
        </style><main id=list></main>");
    run(&mut p, "list.innerHTML = '<section id=card></section>'");
    let id = by_id(&p, "card");
    for (target, opacity) in [(AnimTarget::Element, 0.5), (AnimTarget::Before, 0.25), (AnimTarget::After, 0.75)] {
        let t = p.host.animations.transitions.iter().find(|t| t.node == id && t.target == target).unwrap();
        assert_eq!(t.from.box_style.fx.opacity, opacity);
    }
}

#[test]
fn unchanged_children_refresh_the_sibling_position_of_their_pseudos() {
    let mut p = load("<!doctype html><style>
        div::before{content:'';display:block;height:var(--h)}
        </style><main id=m style='--h:calc(10px * sibling-count())'><div id=d></div></main>");
    assert_eq!(run(&mut p, "d.offsetHeight"), "10");
    assert_eq!(run(&mut p, "m.append(document.createElement('span')); d.offsetHeight"), "20");
    assert_eq!(run(&mut p, "m.lastChild.remove(); d.offsetHeight"), "10");
}

#[test]
fn a_script_added_to_the_head_leaves_a_numbered_page_alone() {
    let html = "<!doctype html><style>
        body{counter-reset:note} p{counter-increment:note} p::before{content:counter(note)}
        head:has(meta){display:block} meta{display:block;counter-increment:note 5}
        </style><p>one</p><p>two</p>";
    let add = |tag: &'static str| move |p: &mut PageSession| {
        let dom = &mut p.host.page.dom;
        let head = dom.first_child(dom.document_element(p.host.page.doc).unwrap()).unwrap();
        let node = dom.create_element(Namespace::Html, tag);
        dom.append_child(head, node).unwrap();
    };
    let p = check(html, add("script"));
    assert_eq!(p.host.page.work.boxes_laid_out, page(html).host.page.work.boxes_laid_out, "nothing to lay out");
    assert!(p.host.styles.has_named_counters_or_quotes);
    // What a rule brings into view counts, ahead of the notes.
    let (mut p, mut fresh) = (page(html), page(html));
    fresh.invalidate_render_tree();
    for tab in [&mut p, &mut fresh] {
        add("meta")(tab);
        tab.host.flush_layout(&mut FixedTextMeasurer);
    }
    assert_renders_as(&p, &fresh, false, "a counter in the head");
}
