//! `querySelector` / `matches` and computed style for Selectors 4 and CSS
//! Nesting 1: grammar, directionality, language, headings and top layer.
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

fn eval(page: &mut PageSession, source: &str) -> String {
    page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer)
        .into_iter()
        .find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                assert!(ok, "{value} while evaluating {source}");
                Some(value)
            }
            _ => None,
        })
        .unwrap()
}

fn page(body: &str) -> PageSession {
    let mut page = PageSession::new(Size::new(400., 200.), RuntimeConfig::default());
    page.handle_command(
        PageCommand::LoadHtml { base_url: "https://page.test/".into(), html: format!("<!doctype html><body>{body}") },
        &mut FixedTextMeasurer,
    );
    eval(
        &mut page,
        r#"
        function ids(s) { return Array.from(document.querySelectorAll(s), e => e.id).join(' '); }
        function valid(s) { try { document.querySelector(s); return true; } catch (e) { return false; } }
        function color(id) { return getComputedStyle(document.getElementById(id)).color; }
        "#,
    );
    page
}

#[test]
fn query_selector_grammar() {
    let mut page = page("<meta charset=utf-8><div id=p><span id=a class=m></span></div>");
    for selector in [
        "::part(a)::before", "::part(a)::file-selector-button", "::part(a):lang(en)", "::part(a):disabled", "::part(a):is(ul)", "::part(a):state(b)::after",
        ":has-slotted(a):hover", ":state(--0)", "::highlight(x)", ":-webkit-autofill", "::-webkit-thing",
        "span:not([class]", "meta[charset=\"utf-8\"", "a:before",
    ] {
        assert_eq!(eval(&mut page, &format!("valid('{selector}')")), "true", "{selector}");
    }
    for selector in [
        "::slotted()", "::slotted(0)", "::slotted(a):hover", "::slotted(a) + b", "::before a", ":state()", ":state(0)",
        ":state(f(1))", "::after:state(a)", "::part(a)::before:state(b)", "::part(a):has(li)", "::nope(x)",
        ":-webkit-full-screen-document", ":-moz-focusring", ":heading()", ":heading(1.0)", ":heading(2n)", ":host(::before)",
    ] {
        assert_eq!(eval(&mut page, &format!("valid('{selector}')")), "false", "{selector}");
    }
    assert_eq!(eval(&mut page, "document.querySelector('a:before, #a').id"), "a");
    let amp = "const p = document.getElementById('p'); \
        Array.from(p.querySelectorAll('& .m'), e => e.id) + '|' + p.querySelectorAll('& > div').length";
    assert_eq!(eval(&mut page, amp), "a|0");
}

#[test]
fn dom_queries_keep_their_grammar_inside_selector_lists() {
    let mut page = page("<ul id=p><li class=x id=a></li><li id=b></li><li class=x id=c></li></ul>");
    for selector in ["[foo=3]", "[foo=1px]", ".row-*", ":animated-image", ":future", "unbound|li",
        ":has(:has(li))", ":not(li::after)", "li:nth-child(1 of ::before)"] {
        assert_eq!(eval(&mut page, &format!("valid('{selector}')")), "false", "{selector}");
    }
    for (selector, expected) in [
        ("li:is([foo=3], ::after, .x)", "a c"),
        ("li:nth-last-child(1 of .x)", "c"),
        ("li:nth-child(2 n + 1)", "a c"),
        ("ul:has(> li + li ~ .x)", "p"),
        ("li:has(+ li:not(.x))", "a"),
        (":where(.bogus, #a, ::after), :dir(other)", "a"),
        ("[foo=3]::before, #b", "b"),
        ("li:host-context(.x)", ""),
    ] {
        assert_eq!(eval(&mut page, &format!("ids('{selector}')")), expected, "{selector}");
    }
}

#[test]
fn open_and_heading() {
    let mut page = page(
        "<style>:open { color: rgb(0,128,0) } #s:has(:heading(3)) ~ #t { color: rgb(1,2,3) } .x:open { color: rgb(4,5,6) }</style>\
         <details id=d open></details><details id=e></details><dialog id=f open></dialog><div id=g open></div>\
         <div id=s><h1 id=h></h1></div><div id=t></div><div headingoffset=2><h1 id=i></h1><h2 id=j headingreset></h2></div>",
    );
    assert_eq!(eval(&mut page, "ids(':open')"), "d f");
    assert_eq!(eval(&mut page, "color('d') + '|' + color('g')"), "rgb(0, 128, 0)|rgb(0, 0, 0)");
    assert_eq!(eval(&mut page, "ids(':heading(3)') + '|' + ids(':heading(1, 2)')"), "i|h j");
    assert_eq!(eval(&mut page, "color('t')"), "rgb(0, 0, 0)");
    eval(&mut page, "document.getElementById('h').setAttribute('headingoffset', '2')");
    assert_eq!(eval(&mut page, "color('t')"), "rgb(1, 2, 3)");
}

#[test]
fn attribute_names_and_values_on_html_elements() {
    let mut page = page("<div id=a lang=A-B></div><div id=b></div>");
    eval(&mut page, "document.getElementById('b').setAttributeNS(null, 'FOO', 'bar')");
    assert_eq!(eval(&mut page, "ids('[lang|=a]') + '|' + ids('[LANG=a-b]') + '|' + ids('[foo=bar]') + '|' + ids('[lang=a-b s]')"), "a|a||");
}

#[test]
fn language_and_direction() {
    let mut page = page(
        "<div id=a lang=fr-Latn-FR></div><div id=b lang=fr-ninechars></div>\
         <div dir=rtl><input id=tel type=tel><span id=in></span><bdi id=bdi>abc</bdi></div>\
         <div id=auto dir=auto><bdi>abc</bdi><script></script>\u{5d0}</div>\
         <input id=field dir=auto value='\u{5d0}'><textarea id=area dir=auto>123 abc</textarea>",
    );
    assert_eq!(eval(&mut page, "ids(':lang(fr-FR)') + '|' + ids(':lang(fr)')"), "a|a");
    let rtl = |page: &mut PageSession, id: &str| eval(page, &format!("document.getElementById('{id}').matches(':dir(rtl)')"));
    for (id, expected) in [("tel", "false"), ("in", "true"), ("bdi", "false"), ("auto", "true"), ("field", "true"), ("area", "false")] {
        assert_eq!(rtl(&mut page, id), expected, "{id}");
    }
    eval(&mut page, "document.getElementById('field').value = 'abc'");
    assert_eq!(rtl(&mut page, "field"), "false");
}

#[test]
fn top_layer_bounds_focus_within_and_modal() {
    let mut page = page("<div id=outer><dialog id=d><button id=b></button></dialog></div>");
    eval(&mut page, "const d = document.getElementById('d'); d.showModal(); document.getElementById('b').focus()");
    assert_eq!(eval(&mut page, "ids('div:focus-within, dialog:focus-within') + '|' + ids(':modal')"), "d|d");
    eval(&mut page, "d.remove()");
    assert_eq!(eval(&mut page, "d.matches(':modal')"), "false");
}

#[test]
fn nesting_at_top_level_and_in_scope() {
    let mut page = page(
        "<style>.b { color: rgb(255,0,0) } & { @media screen { &.b { color: rgb(0,0,1) } } }\
         & #c { color: rgb(0,128,0) }\
         .outer { div:where(&) { color: rgb(1,2,3) } @scope (&) { color: rgb(4,5,6) } }\
         @supports (selector(&)) { #s { color: rgb(7,8,9) } } @supports selector(> a) { #s { color: rgb(9,9,9) } }</style>\
         <div id=a class='a b'></div><div id=c></div><div id=o class=outer></div><div id=s></div>",
    );
    // `&.b` is `:root.b` here, so the div keeps its own colour; `& #c` reaches below the root.
    assert_eq!(eval(&mut page, "color('a') + '|' + color('c')"), "rgb(255, 0, 0)|rgb(0, 128, 0)");
    assert_eq!(eval(&mut page, "color('o')"), "rgb(1, 2, 3)");
    assert_eq!(eval(&mut page, "color('s')"), "rgb(7, 8, 9)");
}

#[test]
fn nested_rules_serialize_as_cssom_writes_them() {
    let mut page = page("<style id=s></style>");
    eval(&mut page, "var sheet = document.getElementById('s').sheet; \
        function text(css) { while (sheet.cssRules.length) sheet.deleteRule(0); sheet.insertRule(css); return sheet.cssRules[0].cssText; }");
    for (css, expected) in [
        (".a { .b, > .c, .d & {} :is(.e, &) {} }", ".a {\\n  & .b, & > .c, .d & { }\\n  :is(.e, &) { }\\n}"),
        ("div { @media screen { color: red; &:hover { } } }", "div {\\n  @media screen {\\n  color: red;\\n  &:hover { }\\n}\\n}"),
        ("div { @media screen {} }", "div {\\n  @media screen {\\n}\\n}"),
        ("div { @font-face { } @keyframes k { } @layer x; @media screen { @font-face { } } }", "div {\\n  @media screen {\\n}\\n}"),
        (".visible\\\\! { }", ".visible\\\\! { }"),
        (":nth-child(2n+99999999999999999999) { }", ":nth-child(2n+2147483647) { }"),
        (":nth-child(99999999999999999999n) { }", ":nth-child(2147483647n) { }"),
    ] {
        assert_eq!(eval(&mut page, &format!("JSON.stringify(text('{css}'))")), format!("\"{expected}\""), "{css}");
    }
    eval(&mut page, "text('.a { color: red; .b {} }'); sheet.cssRules[0].style = 'color: blue; &.d { color: red; }'");
    assert_eq!(eval(&mut page, "JSON.stringify(sheet.cssRules[0].cssText)"), "\".a {\\n  color: blue;\\n  & .b { }\\n}\"");
    eval(&mut page, "text('& { @media screen { &.b { color: red; } } }')");
    assert_eq!(eval(&mut page, "sheet.cssRules[0].selectorText + '|' + sheet.cssRules.length"), "&|1");
}

#[test]
fn form_state_pseudo_classes() {
    let mut page = page(
        "<style>#n:out-of-range { color: rgb(1,2,3) } #t:placeholder-shown { color: rgb(4,5,6) }</style>\
         <form><input id=n type=number min=1 max=10 value=5><input id=t placeholder=x>\
         <input id=r type=radio name=g><input id=r2 type=radio name=g><input id=c type=checkbox checked>\
         <button id=s1></button><button id=s2></button><progress id=p></progress></form>\
         <div contenteditable><b id=e></b></div><input id=ro readonly><input id=range type=range required>",
    );
    assert_eq!(eval(&mut page, "ids(':in-range') + '|' + ids(':out-of-range')"), "n range|");
    assert_eq!(eval(&mut page, "ids(':placeholder-shown') + '|' + color('t')"), "t|rgb(4, 5, 6)");
    assert_eq!(eval(&mut page, "ids(':indeterminate') + '|' + ids(':default')"), "r r2 p|c s1");
    assert_eq!(eval(&mut page, "ids('b:read-write') + '|' + ids('input:required') + '|' + ids('#ro:read-only')"), "e||ro");
    eval(&mut page, "document.getElementById('n').value = 12; document.getElementById('t').value = 'a'; \
        document.getElementById('r').checked = true");
    assert_eq!(eval(&mut page, "ids(':out-of-range') + '|' + color('n') + '|' + color('t')"), "n|rgb(1, 2, 3)|rgb(0, 0, 0)");
    assert_eq!(eval(&mut page, "ids(':invalid:not(form)') + '|' + ids('input:indeterminate')"), "n|");
}

#[test]
fn shadow_host_reaches_its_tree_and_context() {
    let mut page = page("<div class=ctx><div id=host><i class=light></i></div></div><div class=sibling></div>");
    eval(&mut page, "const root = document.getElementById('host').attachShadow({mode:'open'}); root.innerHTML = \
        '<style>:host:has(.deep) { color: rgb(1,2,3) } :host:has(.light), :host:has(~ .sibling), :has(.deep) \
        { background-color: rgb(9,9,9) } :host-context(.ctx) { border-top-color: rgb(4,5,6) }</style><p><i></i></p>'; window.root = root");
    let host = "[getComputedStyle(document.getElementById('host'))].map(s => s.color + '|' + s.borderTopColor + '|' + s.backgroundColor)[0]";
    assert_eq!(eval(&mut page, host), "rgb(0, 0, 0)|rgb(4, 5, 6)|rgba(0, 0, 0, 0)");
    eval(&mut page, "root.querySelector('i').className = 'deep'");
    assert_eq!(eval(&mut page, host), "rgb(1, 2, 3)|rgb(4, 5, 6)|rgba(0, 0, 0, 0)");
}

#[test]
fn direction_and_language_follow_their_own_shadow_tree_rules() {
    let mut page = page("<div id=h lang=fr dir=rtl><span lang=es>abc</span></div>");
    assert_eq!(eval(&mut page, r#"
        const host = document.getElementById('h'), root = host.attachShadow({mode:'open'});
        root.innerHTML = '<div dir=auto><slot></slot></div>';
        const slot = root.querySelector('slot'), child = host.firstChild;
        const values = [slot.matches(':lang(fr)'), child.matches(':lang(es)'), slot.parentNode.matches(':dir(rtl)')];
        slot.dir = 'auto';
        values.push(slot.matches(':dir(ltr)'));
        child.textContent = 'א';
        values.push(slot.matches(':dir(rtl)'));
        child.dir = 'ltr';
        values.push(slot.matches(':dir(ltr)'));
        const foreign = document.createElementNS('urn:example', 'child');
        foreign.setAttribute('lang', 'es');
        host.append(foreign);
        values.push(foreign.matches(':lang(fr)'));
        host.setAttribute('xml:lang', 'it');
        values.push(host.matches(':lang(fr)'));
        host.setAttributeNS('http://www.w3.org/XML/1998/namespace', 'xml:lang', 'de');
        values.push(host.matches(':lang(de)'));
        values.join()
    "#), "true,true,true,true,true,true,true,true,true");
}

#[test]
fn language_disabledness_and_compound_arguments() {
    let mut page = page("<div id=h lang=fr></div><select disabled><optgroup id=g><option id=o></option></optgroup></select>");
    eval(&mut page, "const root = document.getElementById('h').attachShadow({mode:'open'}); \
        root.innerHTML = '<style>p:lang(fr) { color: rgb(1,2,3) }</style><p></p>'; window.root = root");
    assert_eq!(eval(&mut page, "[getComputedStyle(root.querySelector('p'))].map(s => s.color)[0]"), "rgb(1, 2, 3)");
    assert_eq!(eval(&mut page, "ids('select :disabled')"), "g o");
    assert_eq!(eval(&mut page, "valid(':host(:not(.a .b))') + '|' + valid(':host(:not(.a))')"), "false|true");
}
