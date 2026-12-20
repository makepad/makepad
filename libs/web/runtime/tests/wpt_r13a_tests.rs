//! `:focus-visible`, `@starting-style`, `:has-slotted`, shadow parts and keyframes, and the
//! CSSOM of conditional and `@font-face` rules.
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
    page
}

#[test]
fn focus_visible_and_starting_style() {
    let mut page = page(
        "<style>button:focus-visible{order:2}
         #s{width:100px;transition:width 100s linear}
         @starting-style{#s{width:10px}}</style><button id=b></button><div id=s></div>",
    );
    assert_eq!(eval(&mut page, "b.focus(); b.matches(':focus-visible') + ' ' + getComputedStyle(b).order"), "true 2");
    assert_eq!(eval(&mut page, "parseFloat(getComputedStyle(s).width) < 20"), "true");
}

#[test]
fn slots_parts_and_shadow_keyframes() {
    let mut page = page(
        "<style>@keyframes outer{to{order:1}}</style><div id=h></div>
         <script>h.attachShadow({mode:'open'}).innerHTML =
           '<style>slot:has-slotted{order:3} i{animation:outer 9s}</style><slot></slot><i part=a></i>';</script>",
    );
    let slot = "h.shadowRoot.querySelector('slot')";
    assert_eq!(eval(&mut page, &format!("{slot}.matches(':has-slotted')")), "false");
    assert_eq!(eval(&mut page, &format!("h.textContent='x'; getComputedStyle({slot}).order")), "3");
    assert_eq!(eval(&mut page, "const i = h.shadowRoot.querySelector('i'); i.getAnimations().length"), "1");
    assert_eq!(eval(&mut page, "i.part.add('b'); i.getAttribute('part')"), "a b");
    assert_eq!(eval(&mut page, "i.matches(':host i')"), "true");
}

#[test]
fn conditional_and_font_face_rules() {
    let mut page = page(
        "<style>@media (min-width:1px){} @supports (nope:1){} @container n (width>1px), (height>1px){}
         @font-face{font-family:f;src:url(f.woff)}</style>",
    );
    eval(&mut page, "var r = document.styleSheets[0].cssRules");
    assert_eq!(eval(&mut page, "r[0].matches + ' ' + r[1].matches"), "true false");
    assert_eq!(
        eval(&mut page, "r[2].conditions.map(c => c.name + '/' + c.query).join(';') + '|' + r[2].containerName"),
        "n/(width > 1px);/(height > 1px)|"
    );
    assert_eq!(eval(&mut page, "r[3].style.fontWeight = '100 900'; r[3].style.fontWeight"), "100 900");
    assert_eq!(eval(&mut page, "r[3].style.fontStyle = 'auto'; r[3].style.fontStyle = 'bogus'; r[3].style.fontStyle"), "auto");
}
