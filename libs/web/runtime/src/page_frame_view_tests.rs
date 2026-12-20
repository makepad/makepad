//! The incremental pipeline does the same for the page and for a document in a frame, and what
//! it does is what a restyle and layout from scratch do.

use crate::js_host::WebHost;
use crate::tree_build::{layout_id, Styles};
use crate::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_css::ComputedStyle;
use makepad_web_dom::NodeId;
use makepad_web_layout::{PaintContent, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Rect, Size, WebInputEvent};
use std::sync::Arc;

pub(crate) fn load(html: &str) -> PageSession {
    let mut p = PageSession::new(Size::new(640., 480.), RuntimeConfig::default());
    p.handle_command(PageCommand::LoadHtml { base_url: "https://shadow.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    p
}

/// The value of `source`, run in the page, which is then laid out.
pub(crate) fn run(p: &mut PageSession, source: &str) -> String {
    let events = p.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some(if ok { value } else { panic!("{source}: {value}") }),
        _ => None,
    }).expect("EvalResult")
}

/// The value of `source`, run in the document under test, which is then laid out.
pub(crate) fn eval(p: &mut PageSession, framed: bool, source: &str) -> String {
    run(p, &format!("{}.run({source:?})", if framed { "f.contentWindow" } else { "window" }))
}

/// A page that is the document under test, or holds it in an iframe at its top left corner.
pub(crate) fn page_of(html: &str, framed: bool) -> String {
    if !framed { return html.to_owned(); }
    format!("<!doctype html><style>body{{margin:0}}</style><iframe id=f width=600 height=400 style='border:0;display:block' srcdoc=\"{}\"></iframe>",
        html.replace('&', "&amp;").replace('"', "&quot;"))
}

/// The document under test: its styles, boxes and full restyles so far.
pub(crate) fn document(host: &WebHost, framed: bool) -> (NodeId, &Styles, &PaintableTree, usize) {
    if !framed { return (host.page.doc, &host.styles, &host.paint_tree, host.page.full_restyles); }
    let frame = host.frames.by_iframe.values().next().expect("the iframe");
    (frame.doc, &frame.render.styles, &frame.render.paint_tree, frame.render.view.full_restyles)
}

type Rendered = (String, Option<(Rect, String)>, [Option<ComputedStyle>; 4]);

/// Every element in and under the shadow trees, with its styles, and the border box and form
/// control it shows.
fn rendered(p: &PageSession, framed: bool) -> Vec<Rendered> {
    let (doc, styles, tree, _) = document(&p.host, framed);
    let dom = &p.host.page.dom;
    let (mut stack, mut out) = (vec![doc], Vec::new());
    while let Some(n) = stack.pop() {
        stack.extend(dom.children(n).chain(dom.shadow_root(n)));
        let Some(data) = dom.element_data(n) else { continue };
        let maps = [&styles.elements, &styles.before, &styles.after, &styles.marker];
        let shown = tree.find(layout_id(n)).map(|b| (b.border_box, if let PaintContent::Form(kind) = &b.content { format!("{kind:?}") } else { String::new() }));
        out.push((data.tag.to_string(), shown, maps.map(|m| m.get(&n).cloned())));
    }
    out
}

pub(crate) fn assert_renders_as(p: &PageSession, reference: &PageSession, framed: bool, what: &str) {
    let (shown, expected) = (rendered(p, framed), rendered(reference, framed));
    assert_eq!(shown.len(), expected.len(), "framed {framed}, {what}");
    for (a, b) in shown.into_iter().zip(expected) {
        // Boxes moved in place can end up within a rounding error of where a layout puts them.
        let near = |a: Rect, b: Rect| [a.x - b.x, a.y - b.y, a.width - b.width, a.height - b.height].iter().all(|d| d.abs() < 1. / 64.);
        let same_box = match (&a.1, &b.1) {
            (Some((r, form)), Some((s, other))) => near(*r, *s) && form == other,
            (shown, expected) => shown.is_none() && expected.is_none(),
        };
        assert!(a.0 == b.0 && same_box, "framed {framed}, {what}: {:?} {:?}, expected {:?} {:?}", a.0, a.1, b.0, b.1);
        assert!(a.2 == b.2, "framed {framed}, {what}: the style of <{}>\n{:?}\n{:?}", a.0, a.2, b.2);
    }
}

/// The pointer goes to the middle of the element `id` in or under the shadow trees of the document
/// under test; with `press`, its button goes down and up there.
fn point_at(p: &mut PageSession, framed: bool, id: &str, press: bool) {
    let (doc, _, tree, _) = document(&p.host, framed);
    let dom = &p.host.page.dom;
    let mut stack = vec![doc];
    let node = loop {
        let n = stack.pop().expect("an element with the id");
        if dom.get_attr(n, "id") == Some(id) { break n; }
        stack.extend(dom.children(n).chain(dom.shadow_root(n)));
    };
    let b = tree.find(layout_id(node)).expect("a box").border_box;
    let (x, y, button) = (b.x + b.width / 2., b.y + b.height / 2., 0);
    let mut inputs = vec![WebInputEvent::MouseMove { x, y }];
    if press { inputs.extend([WebInputEvent::MouseDown { x, y, button, clicks: 1 }, WebInputEvent::MouseUp { x, y, button }]); }
    for input in inputs { p.handle_command(PageCommand::Input(input), &mut FixedTextMeasurer); }
}

#[test]
fn state_changes_restyle_what_reads_them_as_the_full_pass_does() {
    const STATES: &str = "<!doctype html><style>
            body{margin:0} a,x-box,button,input,textarea{display:block;box-sizing:border-box;width:200px;height:20px;padding:0;border:0}
            a:hover{color:rgb(255,0,0)} a:hover + a{color:rgb(0,0,255)} #group:hover > p{height:30px} button:focus{height:24px}
            input:focus{background:rgb(1,1,1)} form:focus-within{color:rgb(2,2,2)} x-box:focus-within{margin-left:4px}
            x-box{height:80px} x-box:hover::part(cap){text-decoration:underline} #out:has(+ x-box:hover){font-weight:700}
        </style><a id=a>one</a><a id=b>two</a><div id=group><p id=inner>grows</p></div>
        <form><input id=field value=text><textarea id=area>lines</textarea></form><p id=out>before</p>
        <x-box id=x><u id=light>light</u></x-box><button id=far>far</button><script>
        x.attachShadow({ mode: 'open' }).innerHTML = `<style>:host(:hover){background:rgb(3,3,3)} ::slotted(:hover){color:rgb(4,4,4)}
            button:hover{color:rgb(5,5,5)} button:hover + b{letter-spacing:2px} button:focus{height:30px}
            :host(:focus-within) b{color:rgb(6,6,6)}</style><button id=cap part=cap>cap</button><b id=bold>bold</b><slot></slot>`;
        window.run = source => { const value = eval(source); document.body.offsetHeight; return String(value); };
        </script>";
    let steps = ["a", "b", "inner", "x", "cap", "bold", "light", "field", "far"].map(|id| (id, false)).into_iter()
        .chain(["field", "area", "cap", "far", "a", "light"].map(|id| (id, true)));
    for framed in [false, true] {
        let html = page_of(STATES, framed);
        let (mut p, mut reference) = (load(&html), load(&html));
        for p in [&mut p, &mut reference] { eval(p, framed, "0"); }
        let restyles = |p: &PageSession| (p.host.page.full_restyles, document(&p.host, framed).3);
        let before = restyles(&p);
        for (id, press) in steps.clone() {
            for p in [&mut p, &mut reference] {
                point_at(p, framed, id, press);
                eval(p, framed, "0");
            }
            reference.invalidate_render_tree();
            eval(&mut reference, framed, "0");
            assert_renders_as(&p, &reference, framed, &format!("{id}, pressed {press}"));
            assert_eq!(restyles(&p), before, "framed {framed}, {id}, pressed {press}: restyled in full");
        }
    }
}

#[test]
fn the_focus_lays_out_no_document_it_is_not_in() {
    let mut p = load("<!doctype html><input id=here><iframe id=f srcdoc=\"<style>input:focus{height:50px}</style>
        <input id=field value=text>\"></iframe><iframe id=g srcdoc='<input>'></iframe>");
    let layouts = |p: &PageSession| {
        let mut frames: Vec<_> = p.host.frames.by_iframe.iter().map(|(n, f)| (n.0, f.render.layout_count)).collect();
        frames.sort();
        (p.host.page.work.boxes_laid_out, frames[0].1, frames[1].1)
    };
    run(&mut p, "window.field = f.contentDocument.getElementById('field'); field.offsetHeight");
    let (_, first, second) = layouts(&p);
    for step in ["here.focus()", "here.value = 'typed'", "here.setSelectionRange(1, 1)", "here.blur()"] {
        run(&mut p, &format!("{step}; field.offsetHeight"));
        let (_, frame, other) = layouts(&p);
        assert_eq!((frame, other), (first, second), "{step}");
    }
    let (page, ..) = layouts(&p);
    assert_eq!(run(&mut p, "field.focus(); field.offsetHeight"), "56");
    let (_, focused, _) = layouts(&p);
    assert!(focused > first);
    // The caret moves in the field's box.
    run(&mut p, "field.setSelectionRange(1, 1); field.offsetHeight");
    assert_eq!(layouts(&p), (page, focused, second));
}

#[test]
fn a_control_shows_its_state_without_a_restyle_of_the_document() {
    const CONTROLS: &str = "<!doctype html><style>
            body{margin:0} nav{position:relative;display:flex;height:30px} #menu{display:none;position:absolute;top:30px;width:100%}
            #toggle:checked ~ #menu{display:flex;flex-direction:column} #toggle:checked + b{transform:rotate(45deg)} b{transition:all 1000s step-start}
            li{display:flex} li input:checked + label{text-decoration:line-through} #text:placeholder-shown{color:rgb(1,1,1)}
        </style><nav><input id=toggle type=checkbox><b>menu</b><div id=menu><a>one</a><a>two</a></div></nav>
        <ul><li><input type=checkbox><label>first</label></li><li><input type=checkbox><label>second</label></li></ul>
        <p><input id=text placeholder=hint><input id=range type=range><input id=push type=button value=ok>
        <input id=r1 type=radio name=r><input id=r2 type=radio name=r checked><input id=hidden hidden></p>
        <textarea id=area>text</textarea><p>after</p><script>
        window.run = source => { const value = eval(source); document.body.offsetHeight; return String(value); };</script>";
    let steps = ["toggle.click()", "toggle.click()", "document.querySelectorAll('li input').forEach(e => e.click())", "text.value = 'typed'",
        "text.focus(); text.setSelectionRange(2, 2)", "text.value = ''", "range.value = 80", "r1.checked = true", "r2.click()", "text.size = 40",
        "push.value = 'a longer label'", "area.value = 'one\\ntwo\\nthree\\nfour'", "hidden.value = 'unseen'", "text.blur()"];
    for framed in [false, true] {
        let html = page_of(CONTROLS, framed);
        let (mut p, mut reference) = (load(&html), load(&html));
        for p in [&mut p, &mut reference] { eval(p, framed, "0"); }
        let before = document(&p.host, framed).3;
        for step in steps {
            for p in [&mut p, &mut reference] { eval(p, framed, step); }
            reference.invalidate_render_tree();
            eval(&mut reference, framed, "0");
            assert_renders_as(&p, &reference, framed, step);
            assert_eq!(document(&p.host, framed).3, before, "framed {framed}, {step}: restyled in full");
        }
    }
}

#[test]
fn edits_beside_transitions_restyle_and_start_them_as_the_full_pass_does() {
    const LIST: &str = "<!doctype html><style>
            body{margin:0} ul{width:200px} li{background:rgb(0,0,0);transition:background-color 1000s step-end,margin-left 1000s step-end}
            li:last-child{background:rgb(9,9,9)} li:nth-child(2){margin-left:8px} li:empty{display:none} li.mark{background:rgb(5,5,5)}
            li:empty + li{background:rgb(7,7,7)} ul:has(> :nth-child(5)){color:rgb(3,3,3)}
        </style><ul id=list><li id=a>one<li id=b>two<li id=c>three</ul><p>after</p><script>
        const $ = id => document.getElementById(id);
        const item = id => Object.assign(document.createElement('li'), { id, textContent: id });
        window.run = source => { const value = eval(source); document.body.offsetHeight; return String(value); };</script>";
    const RUNNING: &str = "document.getAnimations().map(a => [a.effect.target.id, a.transitionProperty, ...a.effect.getKeyframes().map(k => k.backgroundColor ?? k.marginLeft)].join()).sort().join(';')";
    let steps = ["$('list').append(item('d'))", "$('a').remove()", "$('c').textContent = ''", "$('c').textContent = 'back'", "$('b').className = 'mark'",
        "$('list').prepend(item('e'), item('f'))", "$('c').textContent = ''; $('d').before(item('g'))", "$('list').append($('c')); $('c').append('again')",
        "document.body.append('text')", "document.body.prepend(document.createElement('hr'))", "$('list').replaceChildren(item('h'))",
        "$('h').className = 'mark'", "$('list').append($('h'))"];
    for framed in [false, true] {
        let html = page_of(LIST, framed);
        let (mut p, mut reference) = (load(&html), load(&html));
        for p in [&mut p, &mut reference] { eval(p, framed, "0"); }
        let before = document(&p.host, framed).3;
        for step in steps {
            reference.invalidate_render_tree();
            for p in [&mut p, &mut reference] { eval(p, framed, step); }
            assert_renders_as(&p, &reference, framed, step);
            assert_eq!(eval(&mut p, framed, RUNNING), eval(&mut reference, framed, RUNNING), "framed {framed}, {step}");
            // What leaves or moves with its transitions ends them without a full restyle.
            assert_eq!(document(&p.host, framed).3, before, "framed {framed}, {step}: restyled in full");
        }
    }
}

fn frame(p: &PageSession, id: &str) -> NodeId {
    p.host.page.dom.get_element_by_id(p.host.page.doc, id).expect("the iframe")
}

/// `(restyles in full, boxes laid out)` of the frame so far.
fn work(p: &PageSession, f: NodeId) -> (usize, usize) {
    let view = &p.host.frames.by_iframe[&f].render.view;
    (view.full_restyles, view.work.boxes_laid_out + view.local_layout_boxes.get())
}

/// Every element of the frame with its border box and colour, in tree order.
fn boxes(p: &PageSession, f: NodeId) -> Vec<(NodeId, Option<Rect>, String)> {
    let frame = &p.host.frames.by_iframe[&f];
    p.host.page.dom.descendants(frame.doc).filter(|&n| p.host.page.dom.element_data(n).is_some()).map(|n| {
        let style = frame.render.styles.elements.get(&n);
        (n, frame.render.paint_tree.find(layout_id(n)).map(|b| b.border_box), format!("{:?}", style.map(|s| s.inherited.color)))
    }).collect()
}

const LIST: &str = r#"<!doctype html><p id=top>top</p>
        <iframe id=f width=300 height=400 srcdoc="<!doctype html><style>
            body{margin:0} li{height:20px} .on{color:rgb(255,0,0)} .tall{height:50px} li:last-child{color:rgb(0,0,255)}
        </style><ul id=l></ul><p id=after>after</p><script>
            for (let i = 0; i < 60; i++) { const e = document.createElement('li'); e.id = 'i' + i; e.textContent = 'item ' + i; l.append(e); }
        </script>"></iframe>"#;

#[test]
fn changes_in_a_frame_restyle_and_lay_out_only_their_own_subtrees() {
    let mut p = load(LIST);
    let f = frame(&p, "f");
    run(&mut p, "window.d = f.contentDocument; window.$ = id => d.getElementById(id); String($('l').offsetHeight)");
    let (top, (full, _)) = (p.host.page.full_restyles, work(&p, f));
    // Each step: the edit and a read of it, and its answer.
    for (step, answer) in [
        ("$('i3').className = 'on'; getComputedStyle($('i3')).color", "rgb(255, 0, 0)"),
        ("$('i4').style.color = 'green'; getComputedStyle($('i4')).color", "rgb(0, 128, 0)"),
        ("$('i5').className = 'tall'; String($('l').offsetHeight)", "1230"),
        ("$('i5').className = ''; String($('after').offsetTop)", "1232"),
        ("$('l').append(Object.assign(d.createElement('li'), { id: 'n', textContent: 'new' })); $('l').offsetHeight + getComputedStyle($('n')).color", "1220rgb(0, 0, 255)"),
        ("getComputedStyle($('i59')).color", "rgb(0, 0, 0)"),
        ("$('i7').firstChild.data = 'other'; $('i8').remove(); String($('n').offsetTop)", "1196"),
    ] {
        assert_eq!(run(&mut p, step), answer, "{step}");
    }
    let before = work(&p, f).1;
    run(&mut p, "$('i9').firstChild.data = 'one row'; String($('i9').offsetWidth)");
    assert!(work(&p, f).1 - before < 10, "{} boxes laid out for a text edit in one row", work(&p, f).1 - before);
    assert_eq!((p.host.page.full_restyles, work(&p, f).0), (top, full), "neither document restyled in full");
    let incremental = boxes(&p, f);
    p.invalidate_render_tree();
    run(&mut p, "String($('l').offsetHeight)");
    assert_eq!(work(&p, f).0, full + 1);
    assert_eq!(incremental, boxes(&p, f), "the same boxes and colours as from scratch");
}

#[test]
fn a_change_in_one_document_leaves_the_others_alone() {
    let mut p = load(r#"<!doctype html><p id=top class=a>top</p>
            <iframe id=f srcdoc="<style>.on{color:red}</style><p id=x>one</p><iframe id=inner srcdoc='<p id=y>two</p>'></iframe>"></iframe>
            <iframe id=g srcdoc="<p id=z>three</p>"></iframe>"#);
    let (f, g) = (frame(&p, "f"), frame(&p, "g"));
    run(&mut p, "window.d = f.contentDocument; window.e = d.getElementById('inner').contentDocument; d.body.offsetHeight + e.body.offsetHeight; ''");
    let inner = p.host.page.dom.get_element_by_id(p.host.frames.by_iframe[&f].doc, "inner").unwrap();
    let layouts = |p: &PageSession| [f, g, inner].map(|i| p.host.frames.by_iframe[&i].render.layout_count);
    let top = p.host.page.full_restyles;
    // Each edit and read, and which of the three frames lay out for it.
    for (edit, expected) in [
        ("top.document.getElementById('top').className = 'b'; document.getElementById('top').offsetHeight", [false, false, false]),
        ("d.getElementById('x').textContent = 'other'; d.body.offsetHeight", [true, false, false]),
        ("e.getElementById('y').textContent = 'other'; e.body.offsetHeight", [false, false, true]),
    ] {
        let before = layouts(&p);
        run(&mut p, &format!("{edit}; ''"));
        let after = layouts(&p);
        assert_eq!([0, 1, 2].map(|i| after[i] != before[i]), expected, "{edit}");
    }
    assert_eq!(p.host.page.full_restyles, top);
    // The page still paints the nested tree through both holders.
    let held = &p.host.paint_tree.subframes[&layout_id(f)];
    assert!(Arc::ptr_eq(held, &p.host.frames.by_iframe[&f].render.paint_tree));
    assert!(Arc::ptr_eq(&held.subframes[&layout_id(inner)], &p.host.frames.by_iframe[&inner].render.paint_tree));
}

#[test]
fn shadow_trees_and_adopted_sheets_style_a_frame() {
    let mut p = load(r#"<!doctype html><p id=top>top</p><iframe id=f srcdoc="<p id=x>one</p><div id=h></div>"></iframe>"#);
    let color = |p: &mut PageSession, edit: &str, of: &str| run(p, &format!("{edit}; getComputedStyle({of}).color"));
    run(&mut p, "window.d = f.contentDocument; window.s = d.getElementById('h').attachShadow({ mode: 'open' }); window.c = new f.contentWindow.CSSStyleSheet(); ''");
    assert_eq!(color(&mut p, "s.innerHTML = '<style>p { color: rgb(1, 0, 0) }</style><p>in</p>'", "s.lastChild"), "rgb(1, 0, 0)");
    let top = p.host.page.full_restyles;
    for (edit, inner, outer) in [
        ("s.firstChild.textContent = 'p { color: rgb(2, 0, 0) }'", "rgb(2, 0, 0)", "rgb(0, 0, 0)"),
        ("c.replaceSync('p { color: rgb(3, 0, 0) }'); s.adoptedStyleSheets = [c]", "rgb(3, 0, 0)", "rgb(0, 0, 0)"),
        ("c.replaceSync('p { color: rgb(4, 0, 0) }'); d.adoptedStyleSheets = [c]", "rgb(4, 0, 0)", "rgb(4, 0, 0)"),
        ("c.insertRule('p { color: rgb(5, 0, 0) }', 1)", "rgb(5, 0, 0)", "rgb(5, 0, 0)"),
        ("s.adoptedStyleSheets = []", "rgb(2, 0, 0)", "rgb(5, 0, 0)"),
        ("c.disabled = true", "rgb(2, 0, 0)", "rgb(0, 0, 0)"),
    ] {
        assert_eq!(color(&mut p, edit, "s.lastChild"), inner, "{edit}");
        assert_eq!(color(&mut p, "", "d.getElementById('x')"), outer, "{edit}");
    }
    assert_eq!(p.host.page.full_restyles, top, "the page did not restyle");
}

#[test]
fn changes_queued_in_two_documents_keep_what_each_was() {
    let mut p = load(r#"<!doctype html><style>.on{color:red}</style><p id=a>a</p>
            <iframe id=f srcdoc="<style>.on{color:red} .on ~ p{color:blue}</style><p id=x class=on>x</p><p id=y>y</p>"></iframe>"#);
    run(&mut p, "window.d = f.contentDocument; window.x = d.getElementById('x'); window.y = d.getElementById('y'); d.body.offsetHeight; ''");
    // The page's restyle takes its own snapshots only: the frame's class was there before the second edit.
    assert_eq!(run(&mut p, "a.className = 'on'; x.className = 'off'; getComputedStyle(a).color"), "rgb(255, 0, 0)");
    assert_eq!(run(&mut p, "x.className = 'none'; getComputedStyle(y).color"), "rgb(0, 0, 0)");
}
