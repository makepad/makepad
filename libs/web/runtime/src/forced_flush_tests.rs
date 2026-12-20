//! What script reads of styles and geometry flush: no more than the changes before them reach,
//! with the values a full pass gives.
#![forbid(unsafe_code)]

use crate::page::frame_view::tests::{load, run};
use crate::{PageSession, RuntimeEvent};
use makepad_web_types::PageEvent;

/// A list of shadow-DOM components beside clean, hidden and contained parts.
const PAGE: &str = "<!doctype html><style>
    body{margin:0} x-card{display:block;height:20px} #hid{display:none} #hid p{width:50%;margin-right:7px}
    #bound{position:relative;width:200px;height:60px;overflow:hidden}
    </style><div id=list></div><div id=hid><p id=deep>hidden</p></div>
    <div id=bound><p id=inner>contained</p></div><div id=clean dir=rtl style='font-size:13px'>clean</div>
    <script>
    const sheet = new CSSStyleSheet();
    sheet.replaceSync(':host{color:rgb(1,2,3)} b{font-weight:700}');
    window.card = n => { const e = document.createElement('x-card'); const r = e.attachShadow({mode:'open'});
        r.adoptedStyleSheets = [sheet]; r.innerHTML = '<b>card ' + n + '</b>'; return e; };
    for (let i = 0; i < 8; i++) list.append(card(i));
    window.loose = document.createElement('div');
    </script>";

/// `source`'s value, run as one script task: nothing lays out after it.
fn eval(p: &mut PageSession, source: &str) -> String {
    let mut events = Vec::new();
    p.eval_command(1, source, &mut events);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some(if ok { value } else { panic!("{source}: {value}") }),
        _ => None,
    }).expect("EvalResult")
}

/// Full restyles, full layouts and boxes laid out locally so far.
fn work(p: &PageSession) -> (usize, usize, usize) {
    let page = &p.host.page;
    (page.full_restyles, page.full_layouts, page.local_layout_boxes.get())
}

/// `read`'s value after `edit`, and the work both took; the value is checked against a full pass.
fn read_after(p: &mut PageSession, edit: &str, read: &str) -> (String, (usize, usize, usize)) {
    run(p, "0");
    let before = work(p);
    let value = eval(p, &format!("{edit}; {read}"));
    let after = work(p);
    p.invalidate_render_tree();
    run(p, "0");
    assert_eq!(eval(p, read), value, "{edit}; {read}: a full pass reads another value");
    (value, (after.0 - before.0, after.1 - before.1, after.2 - before.2))
}

#[test]
fn computed_style_reads_restyle_only_what_changed_and_lay_out_nothing() {
    let mut p = load(PAGE);
    for edit in [
        "list.append(card('new'))",
        // Moved and replaced components keep their engines and restyle where they land.
        "list.append(list.children[0], list.children[1])",
        "list.children[2].replaceWith(card('other'))",
        "list.lastChild.shadowRoot.firstChild.textContent = 'edited'",
        "deep.append('more')",
        "loose.append(card('loose'))",
    ] {
        for (read, shown) in [("display", "block"), ("direction", "rtl"), ("fontSize", "13px")] {
            let (value, (restyles, layouts, local)) = read_after(&mut p, edit, &format!("getComputedStyle(clean).{read}"));
            assert_eq!(value, shown, "{edit}");
            assert_eq!((restyles, layouts, local), (0, 0, 0), "{edit}, {read}: restyles, layouts, local boxes");
        }
    }
}

#[test]
fn geometry_reads_of_boxless_elements_keep_the_layout_pending() {
    let mut p = load(PAGE);
    // Each read follows a change that leaves a layout due; elements without a box answer without it.
    for (read, shown) in [
        ("hid.clientWidth", "0"), ("deep.offsetWidth", "0"), ("deep.getBoundingClientRect().width", "0"),
        ("deep.offsetTop", "0"), ("String(deep.offsetParent)", "null"), ("loose.clientHeight", "0"),
        ("getComputedStyle(deep).width", "50%"), ("getComputedStyle(deep).marginRight", "7px"),
        ("getComputedStyle(loose).display", ""), ("getComputedStyle(loose).width", ""),
    ] {
        let (value, (restyles, layouts, local)) = read_after(&mut p, "list.append(card('due'))", read);
        assert_eq!(value, shown, "{read}");
        assert_eq!((restyles, layouts, local), (0, 0, 0), "{read}: restyles, layouts, local boxes");
    }
    // A box the pending layout changes is laid out for its read.
    let (value, (_, layouts, local)) = read_after(&mut p, "list.append(card('due'))", "list.offsetHeight / list.children.length");
    assert_eq!((value.as_str(), layouts + local > 0), ("20", true));
}

#[test]
fn size_reads_lay_out_no_more_than_the_changes_reach() {
    let mut p = load(PAGE);
    for edit in ["deep.textContent = 'still hidden'", "loose.append(card('away'))", "clean.style.color = 'red'",
        "list.firstChild.shadowRoot.firstChild.style.color = 'blue'"]
    {
        for read in ["clean.clientWidth", "clean.offsetWidth", "clean.getBoundingClientRect().height"] {
            let (_, (restyles, layouts, local)) = read_after(&mut p, edit, read);
            assert_eq!((restyles, layouts, local), (0, 0, 0), "{edit}; {read}: restyles, layouts, local boxes");
        }
    }
    // Text in a box of fixed size lays out that box alone.
    let (value, (restyles, layouts, local)) = read_after(&mut p, "inner.textContent = 'other contained text'", "clean.offsetWidth");
    assert_eq!((value.as_str(), restyles, layouts), ("640", 0, 0));
    assert!(local > 0 && local < 10, "{local} boxes laid out locally");
}

#[test]
fn inheriting_a_variable_preserves_an_idle_pseudo_transition() {
    let mut p = load("<!doctype html><style>
        @property --progress{syntax:'<number>';inherits:false;initial-value:0}
        main{--label:ready;--alpha:1}
        section::after{content:'';display:block;height:8px;opacity:var(--alpha);transition:all 1s linear}
        </style><main id=panel><section id=badge></section></main>");
    let read = "[getComputedStyle(badge,'::after').getPropertyValue('--label').trim(),badge.offsetHeight].join(',')";
    let (value, (restyles, _, _)) = read_after(&mut p, "panel.style.setProperty('--label','new')", read);
    assert_eq!(value, "new,8");
    assert_eq!(restyles, 0);
    assert!(p.host.animations.transitions.is_empty());
    run(&mut p, "panel.style.setProperty('--alpha','.25');badge.offsetHeight");
    let transition = p.host.animations.transitions.iter().find(|t| t.target == crate::web_anim_engine::AnimTarget::After).unwrap();
    assert_eq!(transition.from.box_style.fx.opacity, 1.);
}

#[test]
fn transition_all_still_starts_a_changed_registered_property() {
    let mut p = load("<!doctype html><style>
        @property --progress{syntax:'<number>';inherits:false;initial-value:0}
        #bar{transition:all 100s steps(2,start)}
        </style><div id=bar></div>");
    run(&mut p, "bar.offsetWidth");
    let before = work(&p);
    assert_eq!(eval(&mut p, "bar.style.setProperty('--label','new');bar.offsetWidth;bar.getAnimations().length"), "0");
    assert_eq!(work(&p).0, before.0);
    let value = eval(&mut p, "bar.style.setProperty('--progress','10');bar.offsetWidth;
        [bar.getAnimations()[0].transitionProperty,getComputedStyle(bar).getPropertyValue('--progress').trim()].join(',')");
    assert_eq!(value, "--progress,5");
}

#[test]
fn a_hidden_elements_variable_is_ready_when_it_is_revealed() {
    let mut p = load("<!doctype html><style>#panel{display:none;--size:20px} #piece{height:var(--size)}</style>
        <div id=panel><div id=piece></div></div>");
    let before = work(&p);
    let value = eval(&mut p, "panel.style.setProperty('--size','42px');getComputedStyle(panel).getPropertyValue('--size').trim()");
    assert_eq!(value, "42px");
    assert_eq!(work(&p), before);
    assert_eq!(run(&mut p, "panel.style.display='block';piece.offsetHeight"), "42");
}

#[test]
fn reading_an_earlier_flex_row_keeps_a_later_rows_layout_pending() {
    let mut p = load("<!doctype html><style>
        body{margin:0} section{display:flex} #btn{width:53px;height:20px} #piece{height:22px}
        </style><main><section><div id=btn></div></section><section id=later><div id=piece></div></section></main>
        <aside id=tail></aside>");
    assert_eq!(run(&mut p, "tail.offsetTop"), "42");
    let before = work(&p);
    let value = eval(&mut p, "piece.style.height='44px';[btn.offsetWidth,btn.clientHeight].join(',')");
    assert_eq!(value, "53,20");
    assert_eq!(work(&p), before);
    let read = "[tail.offsetTop,later.offsetHeight].join(',')";
    assert_eq!(eval(&mut p, read), "64,44");
    p.invalidate_render_tree();
    assert_eq!(run(&mut p, read), "64,44");
}

#[test]
fn repeated_size_reads_measure_the_edited_row_and_leave_positions_pending() {
    let mut p = load("<!doctype html><style>
        body{margin:0} main{width:300px;overflow:hidden} section{display:flex}
        #piece{height:20px;width:80px}
        </style><main><section><div id=info><div id=piece></div></div></section>
        <aside id=tail></aside></main>");
    assert_eq!(run(&mut p, "tail.offsetTop"), "20");
    let before = work(&p);
    let value = eval(&mut p, "piece.style.height='46px';const tall=info.offsetHeight;
        piece.style.height='24px';[tall,info.clientHeight].join(',')");
    assert_eq!(value, "46,24");
    let (styles, layouts, local) = work(&p);
    assert_eq!((styles, layouts), (before.0, before.1));
    assert!((1..=8).contains(&(local - before.2)), "{} boxes", local - before.2);
    assert!(!p.host.dirty.local_layout_roots.is_empty());
    let read = "[tail.offsetTop,info.offsetHeight].join(',')";
    assert_eq!(eval(&mut p, read), "24,24");
    p.invalidate_render_tree();
    assert_eq!(run(&mut p, read), "24,24");
}

#[test]
fn reading_a_row_after_removing_an_absolute_child_defers_external_positions() {
    let mut p = load("<!doctype html><style>
        body{margin:0} section{display:flex} #piece{height:20px;width:80px}
        #popup{position:absolute;top:2px;left:2px;width:10px;height:10px}
        </style><main><section><div id=info><div id=piece></div><div id=popup></div></div></section>
        <aside id=tail></aside></main>");
    assert_eq!(run(&mut p, "tail.offsetTop"), "20");
    let before = work(&p);
    let value = eval(&mut p, "popup.remove();piece.style.height='46px';info.offsetHeight");
    assert_eq!(value, "46");
    assert_eq!(work(&p).1, before.1);
    assert!(!p.host.dirty.local_layout_roots.is_empty());
    let read = "[tail.offsetTop,document.elementFromPoint(3,3) === piece].join(',')";
    assert_eq!(eval(&mut p, read), "46,true");
    p.invalidate_render_tree();
    assert_eq!(run(&mut p, read), "46,true");
}

#[test]
fn an_overflow_gutter_can_resize_both_rows() {
    let mut p = load("<!doctype html><style>
        main{width:200px;height:60px;overflow:auto;scrollbar-width:thin}
        section{display:flex} #piece{height:20px}
        </style><main><section id=first></section><section id=later><div id=piece></div></section></main>");
    let read = "[first.offsetWidth,later.clientWidth].join(',')";
    assert_eq!(run(&mut p, read), "200,200");
    let (value, _) = read_after(&mut p, "piece.style.height='120px'", read);
    assert_eq!(value, "194,194");
}

#[test]
fn only_conditional_viewport_gutters_can_resize_an_earlier_row() {
    for (overflow, width) in [("overflow:scroll", "634"), ("overflow-x:hidden;overflow-y:scroll", "634"), ("", "640")] {
        let mut p = load(&format!("<!doctype html><style>
            html{{scrollbar-width:thin;{overflow}}} body{{margin:0}}
            section{{display:flex}} #piece{{height:20px}}
            </style><main><section id=first></section><section><div id=piece></div></section></main>"));
        assert_eq!(run(&mut p, "first.clientWidth"), width);
        let (value, work) = read_after(&mut p, "piece.style.height='800px'", "first.clientWidth");
        assert_eq!(value, "634");
        if !overflow.is_empty() { assert_eq!(work, (0, 0, 0), "{overflow}"); }
    }
}

#[test]
fn a_horizontal_viewport_gutter_cannot_change_independent_row_widths() {
    let mut p = load("<!doctype html><style>
        html{scrollbar-width:thin} body{margin:0;overflow-y:scroll;overflow-x:auto}
        section{display:flex} #piece{height:20px;flex:none;width:90px}
        </style><main><section id=first></section><section><div id=piece></div></section></main>");
    assert_eq!(run(&mut p, "first.clientWidth"), "634");
    let before = work(&p);
    let height = p.paint_tree().viewport.height;
    assert_eq!(eval(&mut p, "piece.style.width='900px';first.clientWidth"), "634");
    assert_eq!(work(&p), before);
    assert_eq!(run(&mut p, "piece.offsetWidth"), "900");
    assert_eq!(p.paint_tree().viewport.height, height - 6.);
    p.invalidate_render_tree();
    assert_eq!(run(&mut p, "first.clientWidth"), "634");
    assert_eq!(p.paint_tree().viewport.height, height - 6.);
}

#[test]
fn a_changed_query_rechecks_all_containers_but_stops_the_size_probe() {
    let mut p = load("<!doctype html><style>
        body{margin:0} section{container-type:inline-size}
        .label{display:block;height:10px}
        @container (width < 400px){b.label{height:10cqw}}
        </style><section id=first><b class=label></b></section><section id=last><b class=label></b></section>");
    let read = "[first.offsetHeight,last.offsetHeight].join(',')";
    assert_eq!(run(&mut p, read), "10,10");
    let host = &p.host;
    let dom = &host.page.dom;
    let label = dom.descendants(host.page.doc).find(|&n| dom.is_element(n, makepad_web_dom::Namespace::Html, "b")).unwrap();
    let parent = dom.parent(label).unwrap();
    let style = host.base_styles.elements.get_arc(&parent).or_else(|| host.styles.elements.get_arc(&parent)).unwrap();
    let chain = crate::tree_build::container_ancestors_for(host, label);
    assert!(std::sync::Arc::ptr_eq(chain.last().unwrap().style.as_ref().unwrap(), style));
    p.resize(300., 200., 1.);
    p.host.prepare_style_only();
    p.host.engine.set_selector_profiling(true);
    assert_eq!(eval(&mut p, read), "30,30");
    let profile = p.host.engine.selector_profile().unwrap();
    let hot = p.host.engine.summarize_hot_selectors(&profile, usize::MAX);
    let checks: u64 = hot.iter().filter(|s| s.selector == ".label").map(|s| s.matches).sum();
    assert_eq!(checks, 3, "one probe and both labels in the cascade");
    p.host.engine.set_selector_profiling(false);
    p.invalidate_render_tree();
    assert_eq!(run(&mut p, read), "30,30");
}

#[test]
fn nested_flex_rows_measure_text_below_a_positioned_page_locally() {
    let mut p = load("<!doctype html><style>
        html{scrollbar-width:thin} body{margin:0;overflow-y:scroll;overflow-x:auto}
        main{position:absolute;left:0;right:0;min-height:100%}
        article,section{display:flex} article>div{flex:1 1 0px;min-width:0}
        .card{position:relative;flex:1 1 0px;min-width:max(90px,50% - 12px)}
        #preview{overflow:hidden;position:relative;line-height:20px;white-space:pre;max-height:40px}
        </style><main><div><article><div><div id=card><div>
        <section><div id=btn style='width:32px;height:20px'></div></section>
        <section><div class=card><div id=preview><span id=label>one</span></div></div></section>
        <aside id=tail></aside></div></div></div></article></div></main>");
    assert_eq!(run(&mut p, "[preview.clientHeight,card.clientWidth].join(',')"), "20,634");
    let before = work(&p);
    assert_eq!(eval(&mut p, "label.textContent='one\\ntwo\\nthree';[btn.clientWidth,card.clientWidth].join(',')"), "32,634");
    assert_eq!(work(&p), before);
    assert_eq!(eval(&mut p, "preview.innerText"), "one\ntwo\nthree");
    assert_eq!(work(&p), before);
    assert_eq!(eval(&mut p, "[preview.scrollHeight,preview.offsetHeight].join(',')"), "60,40");
    assert_eq!(work(&p).1, before.1);
    assert!(work(&p).2 > before.2);
    let read = "[card.clientWidth,tail.getBoundingClientRect().top,preview.clientHeight,preview.scrollHeight].join(',')";
    assert_eq!(eval(&mut p, read), "634,60,40,60");
    p.invalidate_render_tree();
    assert_eq!(run(&mut p, read), "634,60,40,60");
}

#[test]
fn inner_text_updates_the_cascade_and_lays_out_only_dependent_branches() {
    let mut p = load("<!doctype html><style>
        main{container-type:inline-size;width:300px}
        @container (width < 200px){b{text-transform:uppercase}}
        </style><main id=panel><b>title</b></main><aside id=note>caption</aside>");
    assert_eq!(run(&mut p, "panel.innerText"), "title");
    let before = work(&p);
    assert_eq!(eval(&mut p, "panel.style.width='140px';note.style.textTransform='uppercase';note.innerText"), "CAPTION");
    assert_eq!(work(&p).1, before.1);
    assert_eq!(eval(&mut p, "panel.innerText"), "TITLE");
    p.invalidate_render_tree();
    assert_eq!(run(&mut p, "[note.innerText,panel.innerText].join(',')"), "CAPTION,TITLE");
}

#[test]
fn shrinking_a_positioned_layer_keeps_the_other_scroll_edges() {
    let mut p = load("<!doctype html><style>
        body{margin:0} main{position:relative;width:200px;height:120px;overflow:hidden}
        section{position:relative} #layer,#badge{position:absolute;left:0;top:0;width:320px;height:180px}
        #badge{left:10px;top:10px;width:210px;height:125px}
        </style><main id=panel><section><div id=layer></div></section><div id=badge></div></main>");
    let read = "[panel.scrollWidth,panel.scrollHeight].join(',')";
    assert_eq!(run(&mut p, read), "320,180");
    for (edit, expected) in [
        ("layer.style.width='240px'", "240,180"),
        ("layer.style.cssText='width:180px;height:110px'", "220,135"),
        ("badge.style.width='50px'", "200,135"),
    ] {
        let (value, (_, full, _)) = read_after(&mut p, edit, read);
        assert_eq!(value, expected, "{edit}");
        assert_eq!(full, 0, "{edit}");
    }
}

#[test]
fn sizes_of_rows_that_share_an_intrinsic_width_or_flex_height_stay_current() {
    for (css, read) in [("width:max-content", "first.offsetWidth"), ("display:flex", "first.offsetHeight")] {
        let mut p = load(&format!("<!doctype html><style>
            main{{{css}}} section{{display:flex}} #piece{{width:80px;height:20px}}
            </style><main><section id=first></section><section><div id=piece></div></section></main>"));
        let old = run(&mut p, read);
        let (value, _) = read_after(&mut p, "piece.style.cssText='width:150px;height:40px'", read);
        assert_ne!(value, old, "{css}: {read}");
    }
}

#[test]
fn append_and_reorder_plain_blocks_keep_the_other_rows_and_shift_following_boxes() {
    let mut p = load(PAGE);
    run(&mut p, "window.tracked = list.firstChild");
    let read = "[list.offsetHeight,tracked.offsetTop,bound.offsetTop,clean.offsetTop].join(',')";
    for (edit, expected) in [
        ("list.append(card('new'))", "180,0,180,240"),
        ("list.append(list.children[0], list.children[1])", "180,140,180,240"),
        ("list.insertBefore(tracked, list.firstChild)", "180,0,180,240"),
    ] {
        let (value, (restyles, layouts, local)) = read_after(&mut p, edit, read);
        assert_eq!(value, expected, "{edit}");
        assert_eq!((restyles, layouts), (0, 0), "{edit}");
        assert!(local <= 7, "{edit}: laid out {local} local boxes");
    }
}

#[test]
fn moving_a_sibling_can_reveal_a_box_inside_a_retained_row() {
    let mut p = load("<!doctype html><style>body{margin:0} section{height:20px}
        span{display:none} section:nth-child(2)>span{display:block;height:8px}</style>
        <div id=list><section id=row><span id=cap>Show</span></section><section></section><section></section></div>");
    let read = "[cap.offsetHeight,row.offsetTop,list.offsetHeight].join(',')";
    assert_eq!(run(&mut p, read), "0,0,60");
    let (value, _) = read_after(&mut p, "list.prepend(list.lastChild)", read);
    assert_eq!(value, "8,20,60");
}

#[test]
fn reordering_a_row_edited_while_detached_uses_its_new_height() {
    let mut p = load("<!doctype html><style>body{margin:0} section{height:20px}</style>
        <div id=list><section id=row>One</section><section>Two</section></div>");
    let edit = "const moved = row; moved.remove(); moved.style.height = '35px'; list.append(moved)";
    let read = "[row.offsetTop,row.offsetHeight,list.offsetHeight].join(',')";
    let (value, _) = read_after(&mut p, edit, read);
    assert_eq!(value, "20,35,55");
}

#[test]
fn toggling_a_blocks_transform_keeps_flow_and_updates_scroll_extent() {
    let mut p = load("<!doctype html><style>body{margin:0} #bar{height:20px}</style>
        <div id=bar>Title</div><div id=next>Next</div>");
    let read = "[bar.getBoundingClientRect().x,next.offsetTop,document.documentElement.scrollWidth,
        document.elementFromPoint(2,7) === bar].join(',')";
    for (transform, expected) in [("translateX(12px)", "12,20,652,false"), ("none", "0,20,640,true")] {
        let edit = format!("bar.style.transform = '{transform}'");
        let (value, work) = read_after(&mut p, &edit, read);
        assert_eq!(value, expected, "{edit}");
        assert_eq!(work, (0, 0, 0), "{edit}");
    }
}

#[test]
fn a_transform_that_reparents_a_positioned_shadow_descendant_recomputes_it() {
    let mut p = load(r#"<!doctype html><style>body{margin:0} #card{margin-left:40px;height:20px}</style>
        <div id=card></div><script>
        card.attachShadow({mode:'open'}).innerHTML = '<div style="position:absolute;left:2px">badge</div>';
        </script>"#);
    let read = "card.shadowRoot.firstChild.getBoundingClientRect().x";
    assert_eq!(run(&mut p, read), "2");
    for (transform, x) in [("translateX(12px)", "54"), ("none", "2")] {
        let edit = format!("card.style.transform = '{transform}'");
        assert_eq!(read_after(&mut p, &edit, read).0, x);
    }
}

#[test]
fn text_in_a_shadow_tree_resizes_its_intrinsic_flex_ancestors_locally() {
    let mut p = load("<!doctype html><style>
        body{margin:0} main{width:420px} #intrinsic{width:max-content}
        section,article{display:flex} x-label{display:block}
        </style><main><div id=intrinsic><section><article><x-label id=label></x-label></article>
        <div id=peer>Peer</div></section></div></main><aside>Untouched</aside>
        <script>label.attachShadow({mode:'open'}).innerHTML='<b>Text</b>'</script>");
    let read = "[intrinsic.offsetWidth,peer.offsetLeft,label.offsetWidth].join(',')";
    let start = run(&mut p, read);
    for text in ["A longer string", "Text"] {
        let edit = format!("label.shadowRoot.firstChild.textContent = '{text}'");
        let (value, (restyles, layouts, local)) = read_after(&mut p, &edit, read);
        assert_eq!(value == start, text == "Text", "{edit}");
        assert_eq!((restyles, layouts), (0, 0), "{edit}");
        assert!(local > 0 && local < 12, "{edit}: {local} local boxes");
    }
}
