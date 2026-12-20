#![forbid(unsafe_code)]
//! Selectors Level 4 parser for DOM selector APIs (`querySelector`,
//! `querySelectorAll`, `Element.matches`, `Element.closest`).
//!
//! Matched against live DOM state by [`crate::selector_match`].
use makepad_web_css::selector::{parse_dom_selectors, ComplexSelector};
use makepad_web_css::tokenizer::tokenize;

pub(crate) struct QueryList {
    pub(crate) selectors: Vec<ComplexSelector>,
}

pub(crate) fn parse_query_selector(input: &str) -> Result<QueryList, ()> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.starts_with(',') || trimmed.ends_with(',') {
        return Err(());
    }
    let tokens = tokenize(&crate::view_transitions_css::rewrite_selector(input));
    let list = parse_dom_selectors(&tokens).ok_or(())?;
    Ok(QueryList { selectors: list.selectors })
}

#[cfg(test)]
#[test]
fn carousel_pseudo_elements_parse_and_reject() {
    for s in ["::scroll-marker", "::scroll-marker-group", "::column", "::column::scroll-marker",
        "::scroll-button(*)", "::scroll-button( UP )", "::scroll-button(inline-end):hover",
        "::scroll-button(up):disabled", "::scroll-marker:target-current", "::scroll-marker:not(:focus)",
        "::column::scroll-marker:where(:target-before,:is(:hover:active,:focus-visible))"] {
        assert!(parse_query_selector(s).is_ok(), "{s}");
    }
    for s in ["::scroll-button()", "::scroll-button(up down)", "::scroll-button(foo)",
        "::scroll-marker:checked", "::scroll-button(up):target-current", "::scroll-marker:is(:focus,:checked)"] {
        assert!(parse_query_selector(s).is_err(), "{s}");
    }
    let mut p = crate::PageSession::new(makepad_web_types::Size::new(100.,100.), Default::default());
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent};
    p.handle_command(PageCommand::LoadHtml { base_url: "about:blank".into(), html: "<div></div>".into() }, &mut FixedTextMeasurer);
    let events = p.handle_command(PageCommand::EvalJs { id: 1, source: "document.querySelector('div::scroll-marker') === null".into() }, &mut FixedTextMeasurer);
    assert!(events.iter().any(|e| matches!(e, crate::RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) if value == "true")));
}
