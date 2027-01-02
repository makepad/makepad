//! Custom element states (`ElementInternals.states`, `:state()`) and the computed
//! role and name the WPT test driver asks for.
#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

fn session(html: &str) -> PageSession {
    let mut s = PageSession::with_transport(Size::new(800.0, 600.0), RuntimeConfig::default(), MockTransport::default());
    s.handle_command(PageCommand::LoadHtml { base_url: "https://site.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    s
}

fn eval(s: &mut PageSession, code: &str) -> String {
    let events = s.handle_command(PageCommand::EvalJs { id: 1, source: code.into() }, &mut FixedTextMeasurer);
    let result = events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some((ok, value)),
        _ => None,
    });
    match result.expect("EvalJs result") {
        (true, v) => v,
        (false, err) => panic!("JS failed: {code} -> {err}"),
    }
}

#[test]
fn custom_states_drive_state_selectors_and_styles() {
    let mut s = session(r#"<!doctype html><style>x-a{color:rgb(0,0,255)} x-a:state(on){color:rgb(255,0,0)} :not(:state(on)) > b{color:rgb(0,128,0)}</style>
        <x-a id=a></x-a><x-a id=b></x-a><div><b id=c>x</b></div>
        <script>
        customElements.define('x-a', class extends HTMLElement { constructor() { super(); this.i = this.attachInternals(); } });
        </script>"#);
    eval(&mut s, "var a = document.getElementById('a'), b = document.getElementById('b'); 1");
    let color = "getComputedStyle(document.getElementById('a')).color";
    assert_eq!(eval(&mut s, color), "rgb(0, 0, 255)");
    assert_eq!(eval(&mut s, "a.i.states.add('on'), a.matches(':state(on)') + ',' + a.matches(':state(On)') + ',' + b.matches(':state(on)')"), "true,false,false");
    assert_eq!(eval(&mut s, color), "rgb(255, 0, 0)");
    assert_eq!(eval(&mut s, "document.querySelectorAll('x-a:state(on)').length + ',' + (document.querySelectorAll(':not(:state(on))').length > 0)"), "1,true");
    assert_eq!(eval(&mut s, "a.i.states.delete('on'), a.matches(':state(on)')"), "false");
    assert_eq!(eval(&mut s, color), "rgb(0, 0, 255)");
    assert_eq!(eval(&mut s, "a.i.states.add('x').add('y'), a.i.states.size + ',' + a.matches(':state(y)')"), "2,true");
    assert_eq!(eval(&mut s, "a.i.states.clear(), a.matches(':state(x)') || a.matches(':state(y)')"), "false");
    assert_eq!(eval(&mut s, "try { document.body.matches(':state()') } catch (e) { e.name }"), "SyntaxError");
}

fn computed(s: &mut PageSession, path: &[i32]) -> (String, String) {
    s.a11y_computed(path, &mut FixedTextMeasurer).unwrap_or_else(|e| panic!("{path:?}: {e}"))
}

#[test]
fn computed_role_and_name_follow_aria_and_html_aam() {
    // The body is `[1, 1]` of the document: its doctype, then the `html` element.
    let mut s = session(concat!(
        "<!doctype html><html><head></head><body>",
        "<header>x</header>",                                                   // 0
        "<main><header>x</header></main>",                                     // 1
        "<div role='region group'>x</div>",                                    // 2
        "<div role='region group' aria-label='A  b'>x</div>",                  // 3
        "<h1 role=none>x</h1><h1 role=none tabindex=0>x</h1>",                 // 4, 5
        "<ul role=presentation><li>a</li></ul>",                               // 6
        "<table role=grid><tr><td>x</td></tr></table>",                        // 7
        "<img alt=''><img alt='a'>",                                           // 8, 9
        "<button aria-labelledby=l>ignored</button><span id=l>Label</span>",   // 10, 11
        "<div role=img>x</div><div role=directory></div><nav role=widget></nav>", // 12, 13, 14
        "<input type=checkbox switch aria-label=s>",                           // 15
        "<div id=h hidden><b>no</b></div><section>s</section>",                // 16, 17
        "</body></html>",
    ));
    let at = |n: i32| [1, 1, n];
    assert_eq!(computed(&mut s, &at(0)).0, "banner");
    assert_eq!(computed(&mut s, &[1, 1, 1, 0]).0, "generic");
    assert_eq!(computed(&mut s, &at(2)).0, "group");
    assert_eq!(computed(&mut s, &at(3)), ("region".into(), "A b".into()));
    assert_eq!(computed(&mut s, &at(4)).0, "none");
    assert_eq!(computed(&mut s, &at(5)).0, "heading");
    assert_eq!(computed(&mut s, &[1, 1, 6, 0]).0, "generic");
    assert_eq!(computed(&mut s, &[1, 1, 7, 0, 0, 0]).0, "gridcell");
    assert_eq!(computed(&mut s, &at(8)).0, "none");
    assert_eq!(computed(&mut s, &at(9)), ("image".into(), "a".into()));
    assert_eq!(computed(&mut s, &at(10)), ("button".into(), "Label".into()));
    assert_eq!(computed(&mut s, &at(12)).0, "image");
    assert_eq!(computed(&mut s, &at(13)).0, "list");
    assert_eq!(computed(&mut s, &at(14)).0, "navigation");
    assert_eq!(computed(&mut s, &at(15)), ("switch".into(), "s".into()));
    assert_eq!(computed(&mut s, &at(17)).0, "generic");
    assert!(s.a11y_computed(&[1, 1, 99], &mut FixedTextMeasurer).is_err());
}

#[test]
fn aria_references_follow_tree_scope_and_feed_accessible_names() {
    let mut s = session("<!doctype html><body><input aria-labelledby='a missing'><span id=a>First</span><div></div>");
    assert_eq!(eval(&mut s, r#"
        const [input, a, host] = document.body.children;
        const byId = input.ariaLabelledByElements;
        const b = document.createElement('span');
        b.textContent = 'Second';
        input.ariaLabelledByElements = [b, a];
        const shown = input.ariaLabelledByElements;
        [byId[0] === a, shown.length, Object.isFrozen(shown), shown === input.ariaLabelledByElements,
            input.getAttribute('aria-labelledby')].join()
    "#), "true,1,true,true,");
    assert_eq!(computed(&mut s, &[1, 1, 0]).1, "First");
    eval(&mut s, "document.body.append(b)");
    assert_eq!(computed(&mut s, &[1, 1, 0]).1, "Second First");
    assert_eq!(eval(&mut s, r#"
        const shadow = host.attachShadow({mode:'open'});
        shadow.append(b);
        b.ariaActiveDescendantElement = input;
        const log = [input.ariaLabelledByElements.length, b.ariaActiveDescendantElement === input];
        try { input.ariaLabelledByElements = [a, 'invalid'] } catch (e) { log.push(e.name) }
        log.push(input.ariaLabelledByElements[0] === a);
        input.setAttribute('aria-labelledby', '');
        log.push(input.ariaLabelledByElements.length);
        input.ariaLabelledByElements = null;
        log.push(input.ariaLabelledByElements === null, input.hasAttribute('aria-labelledby'));
        log.join()
    "#), "1,true,TypeError,true,0,true,false");
    assert_eq!(computed(&mut s, &[1, 1, 0]).1, "");
}
