//! Heap allocations of tokenizing and parsing CSS. The bounds are for cargo runs: under the JIT
//! the counting allocator sees nothing and only the values are checked.

#[path = "../../../../platform/src/test_alloc.rs"]
mod test_alloc;

use makepad_web_css::{parse_inline_style, parse_selector_str, parse_stylesheet, tokenize};
use std::hint::black_box;
use test_alloc::measured;

/// Twenty copies of a component's rules, as a site's sheet repeats them.
fn sheet() -> String {
    (0..20).map(|i| format!(r#"
/* component {i} */
.card-{i}, .card-{i} > .card__header:first-child {{ margin: 0 auto 1.5em; padding: 12px 16px; display: flex; }}
#panel-{i} .card__title a:hover {{ color: #1a73e8; font: 600 14px/1.4 "Open Sans", Helvetica, sans-serif; }}
.card-{i} input[type="text"]:not(:disabled) {{ border: 1px solid rgba(0, 0, 0, .12); width: calc(100% - 2 * 8px); }}
.icon-{i}::before {{ content: "\f10{}"; background: url(img/i{i}.png) no-repeat; }}
@media (min-width: 768px) {{ .card-{i} {{ transition: opacity .2s ease-in-out; transform: translate(10px, 5%); }} }}
"#, i % 10)).collect()
}

fn inline_styles() -> Vec<String> {
    (0..200).map(|i| match i % 4 {
        0 => format!("width: {i}px; height: 20px"),
        1 => format!("color: red; margin-left: {i}px; font-weight: bold"),
        2 => format!("background-image: url(img/{i}.png); display: inline-block"),
        _ => format!("transform: translate({i}px, 0); opacity: 0.5"),
    }).collect()
}

#[test]
fn names_strings_and_numbers_tokenize_without_an_allocation_each() {
    let (sheet, inline) = (sheet(), inline_styles());
    let crlf = sheet.replace('\n', "\r\n");
    assert_eq!(tokenize(&sheet), tokenize(&crlf), "a CRLF is one newline");
    assert_eq!(tokenize(&sheet).len(), 4021);

    let tokens = [&sheet, &crlf].map(|css| measured(|| { black_box(tokenize(css)); }));
    assert!(tokens.iter().all(|&n| n <= 4), "only the token list grows: {tokens:?}");
    let tokens = measured(|| for css in &inline { black_box(tokenize(css)); });
    assert!(tokens <= 2 * inline.len(), "{tokens} for {} inline styles", inline.len());
}

#[test]
fn parsing_allocates_for_structure_and_not_for_names() {
    let (sheet, inline) = (sheet(), inline_styles());
    assert_eq!(parse_stylesheet(&sheet).rules.len(), 100);
    let rules = measured(|| { black_box(parse_stylesheet(&sheet)); });
    let blocks = measured(|| for css in &inline { black_box(parse_inline_style(css)); });
    let selector = measured(|| { black_box(parse_selector_str("#main .card__title > a[href]").unwrap()); });
    println!("{rules} allocations for 100 rules, {blocks} for {} inline styles, {selector} for a selector", inline.len());
    assert!(rules <= 1250, "{rules} for 100 rules");
    assert!(blocks <= 6 * inline.len(), "{blocks} for {} inline styles", inline.len());
    assert!(selector <= 7, "{selector} for one selector of three compounds");
}
