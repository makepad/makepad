#![forbid(unsafe_code)]
//! Wave D2: the used `subgrid` axis in CSSOM, a substituted zero font size,
//! registered zero percentages, color-scheme images and system colors,
//! `light-dark()` around `currentcolor`, `calc-size()` interpolation, upright
//! `ch`, the source spelling of pending substitutions, and the legend's
//! flow-relative UA padding.

use makepad_web_css::{
    get_inline_property, parse_color_str, parse_inline_style, parse_stylesheet, serialize_computed_property,
    serialize_computed_property_with_grid_range, tokenize, validate_declaration, CalcSizeExpr, ComputedStyle, CssRule,
    FaceUnitEntry, FaceUnitMetrics, LengthCtx, LengthOrAuto, LengthPercentage, PropId, PropertyRule, PseudoState,
    SelectorElement, StyleEngine, Token, ViewportCtx,
};
use makepad_web_types::{geom::{Rect, Size}, Color};
use std::ops::Range;

/// A `div` whose tree position the tests pass in through the parent style.
#[derive(Clone, Copy)]
struct Div;

impl SelectorElement for Div {
    fn local_name(&self) -> &str { "div" }
    fn id(&self) -> Option<&str> { None }
    fn has_class(self, _: &str) -> bool { false }
    fn attr(&self, _: &str) -> Option<&str> { None }
    fn parent_element(self) -> Option<Self> { None }
    fn prev_element_sibling(self) -> Option<Self> { None }
    fn next_element_sibling(self) -> Option<Self> { None }
    fn first_element_child(self) -> Option<Self> { None }
    fn is_empty(self) -> bool { true }
    fn is_root(self) -> bool { false }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
}

fn style(engine: &StyleEngine, parent: Option<&ComputedStyle>, css: &str) -> ComputedStyle {
    engine.compute_style(Div, parent, &parse_inline_style(css), ViewportCtx::default())
}

fn read(s: &ComputedStyle, prop: &str) -> String {
    serialize_computed_property(s, None, None, Size::default(), prop)
}

/// Layout's `(columns, rows, explicit columns, explicit rows)` for a laid-out grid.
type UsedGrid<'a> = (&'a [f32], &'a [f32], Range<usize>, Range<usize>);

fn grid(s: &ComputedStyle, used: UsedGrid<'_>, prop: &str) -> String {
    let rect = Rect { x: 0.0, y: 0.0, width: 200.0, height: 200.0 };
    serialize_computed_property_with_grid_range(s, Some(rect), Some(rect), Size { width: 200.0, height: 200.0 }, Some(used), prop)
}

const NONE: [f32; 0] = [];

#[test]
fn subgrid_resolved_lines_reserve_suffix_and_pad() {
    let engine = StyleEngine::new();
    let parent = style(&engine, None, "display: grid; grid-template-columns: repeat(4, 10px); grid-template-rows: 10px");
    let child = style(&engine, Some(&parent), "display: grid; grid-template-columns: subgrid [a] repeat(auto-fill, [x] [y]) [z];
        grid-template-rows: subgrid repeat(auto-fill, [r]) [s] [t]");
    let (cols, rows) = ([10.0; 4], [10.0]);
    let at = |ec: Range<usize>, prop| grid(&child, (&cols, &rows, ec, 0..1), prop);
    assert_eq!(at(0..4, "grid-template-columns"), "subgrid [a] [x] [y] [z] []", "one auto-fill cycle fits beside the fixed groups");
    assert_eq!(at(0..4, "grid-template-rows"), "subgrid [s] [t]", "groups after auto-fill keep their lines");
    assert_eq!(at(0..9, "grid-template-columns"), "subgrid [a] [x] [y] [z] []", "an explicit end past the tracks is clamped");
    assert_eq!(at(7..9, "grid-template-columns"), "subgrid [a]", "a start past the tracks leaves one line");
    assert_eq!(at(1..3, "grid-template-columns"), "subgrid [a] [z] []", "implicit tracks take no lines");
    assert_eq!(read(&child, "grid-template-columns"), "subgrid [a] repeat(auto-fill, [x] [y]) [z]", "without layout the computed value stays");
}

#[test]
fn subgrid_fixed_repeat_truncates_and_escapes_names() {
    let engine = StyleEngine::new();
    let parent = style(&engine, None, "display: grid; grid-template-columns: repeat(2, 10px)");
    let resolve = |template: &str| {
        let child = style(&engine, Some(&parent), &format!("display: grid; grid-template-columns: {template}"));
        grid(&child, (&[10.0, 10.0], &NONE, 0..2, 0..0), "grid-template-columns")
    };
    assert_eq!(resolve("subgrid repeat(2, [a] [b])"), "subgrid [a] [b] [a]", "a fixed repeat ends partway through its last cycle");
    assert_eq!(resolve("subgrid repeat(100000000, [a] [b])"), "subgrid [a] [b] [a]", "only the returned lines are written");
    assert_eq!(resolve(r"subgrid [\31 st a\ b] [c]"), r"subgrid [\31 st a\ b] [c] []", "identifiers are escaped, not split");
    assert_eq!(resolve("subgrid [a b] [] [a b] [d]"), "subgrid [a b] [] [a b]", "groups, empty groups and duplicates keep their place");
    assert_eq!(resolve("subgrid"), "subgrid [] [] []");
}

#[test]
fn subgrid_projects_logical_axis_through_grid_lanes() {
    let engine = StyleEngine::new();
    let both = "display: grid; grid-template-columns: subgrid [a]; grid-template-rows: subgrid [b]";
    let tracks = [100.0, 100.0];
    // `(parent, child, shared child axis)`: the child's other axis is standalone.
    let cases = [
        ("display: grid-lanes; grid-template-columns: repeat(2, 100px)", both.to_owned(), 0),
        ("display: grid-lanes; grid-template-columns: repeat(2, 100px)", format!("{both}; writing-mode: vertical-rl"), 1),
        ("display: grid-lanes; grid-lanes-direction: row; grid-template-rows: repeat(2, 100px)", both.to_owned(), 1),
        ("display: grid-lanes; grid-template-rows: repeat(2, 100px)", both.to_owned(), 1),
        ("display: grid-lanes; grid-template-rows: repeat(2, 100px)", format!("{both}; writing-mode: vertical-lr; direction: rtl"), 0),
        ("display: grid; grid-template-columns: repeat(2, 100px)", "display: grid-lanes; grid-template-columns: subgrid [a]".into(), 0),
        ("display: grid; grid-template-rows: repeat(2, 100px)",
            "display: grid-lanes; grid-lanes-direction: column; grid-template-rows: subgrid [b]".into(), 2),
    ];
    for (parent, child, shared) in cases {
        let parent_style = style(&engine, None, parent);
        let child_style = style(&engine, Some(&parent_style), &child);
        let used = |axis: usize| if axis == shared { (&tracks[..], 0..2) } else { (&NONE[..], 0..0) };
        let ((cols, ec), (rows, er)) = (used(0), used(1));
        let got = ["grid-template-columns", "grid-template-rows"].map(|p| grid(&child_style, (cols, rows, ec.clone(), er.clone()), p));
        for (axis, got) in got.iter().enumerate() {
            let declared = child_style.box_style.ext.as_ref().is_some_and(|e| e.subgrid_lines[axis].is_some());
            let want = match axis == shared {
                true => format!("subgrid [{}] [] []", ["a", "b"][axis]),
                false if declared => "none".to_owned(),
                false => continue,
            };
            assert_eq!(*got, want, "{child} in {parent}, axis {axis}");
        }
    }
    // A standalone axis resolves its real implicit tracks.
    let parent = style(&engine, None, "display: grid-lanes; grid-template-columns: repeat(2, 100px)");
    let child = style(&engine, Some(&parent), both);
    assert_eq!(grid(&child, (&tracks, &[30.0], 0..2, 0..0), "grid-template-rows"), "30px");
}

#[test]
fn subgrid_computed_and_specified_survive_reset_and_contents() {
    let engine = StyleEngine::new();
    let list = "subgrid [p] repeat(2, [q])";
    assert_eq!(get_inline_property(&format!("grid-template-columns: {list}"), "grid-template-columns"), list);
    let escaped = r"subgrid [a\ b] repeat(2, [\31 st])";
    assert_eq!(get_inline_property(&format!("grid-template-columns: {escaped}"), "grid-template-columns"), escaped,
        "a specified identifier stays one identifier");
    // `cssText` and an unrelated inline edit write the declaration back escaped.
    let decl = &parse_inline_style(&format!("grid-template-columns: {escaped}"))[0];
    assert_eq!(decl.declaration_value_text(), escaped, "cssText escapes the decoded names");
    let rewritten = format!("grid-template-columns: {}; color: red", decl.declaration_value_text());
    assert_eq!(parse_inline_style(&rewritten)[0].value, decl.value, "the rewritten text reads back as the same identifiers");
    assert_eq!(get_inline_property(&rewritten, "grid-template-columns"), escaped);
    // A final escaped space or tab is written as a hex escape, so trimming the text
    // keeps it; a pending substitution's source text too. Its backslash at EOF is
    // written as the U+FFFD it decodes to, so it escapes no `;`.
    for (prop, value, text, name) in [("grid-column-start", r"a\ ", r"a\20", "a "),
        ("grid-column-start", r"var(--n, 2) a\ ", r"var(--n, 2) a\20", "a "), ("--x", r"var(--y, 1) a\ ", r"var(--y, 1) a\20", "a "),
        ("grid-column-start", "var(--n, 2) a\\\t", r"var(--n, 2) a\9", "a\t"), ("--x", "var(--y, 1) a\\\t", r"var(--y, 1) a\9", "a\t"),
        ("grid-column-start", r"var(--n, 2) a\", "var(--n, 2) a\u{FFFD}", "a\u{FFFD}"),
        ("--x", r"var(--y, 1) a\", "var(--y, 1) a\u{FFFD}", "a\u{FFFD}")]
    {
        let decl = &parse_inline_style(&format!("{prop}: {value}"))[0];
        assert_eq!(decl.value.last(), Some(&Token::Ident(name.into())), "{value:?}: the decoded name");
        assert_eq!(decl.value, tokenize(text), "{value:?}");
        assert_eq!(decl.declaration_value_text(), text);
        let rewritten = parse_inline_style(&format!("{prop}: {}; color: red;", decl.declaration_value_text().trim()));
        assert_eq!(rewritten.len(), 2, "{value}: the next declaration survives the rewrite");
        assert_eq!((&rewritten[0].value, rewritten[1].name.as_str(), &rewritten[1].value), (&decl.value, "color", &tokenize("red")));
    }
    // A `\` before a line break stays a delim, an unterminated string is closed (minus
    // the backslash it dropped at EOF), and an escaped U+00A0, which Rust's `trim`
    // strips, stays escaped: the trimmed text reads back the same and ends before the `;`.
    let (id, st, bs) = (|v: &str| Token::Ident(v.into()), |v: &str| Token::String(v.into()), Token::Delim('\\'));
    for (prop, value, tail) in [("--x", "var(--y) a\\\n", vec![id("a"), bs.clone()]),
        ("--x", "var(--y) a\\\r\n", vec![id("a"), bs.clone()]), ("--x", "var(--y) a\\\x0c", vec![id("a"), bs.clone()]),
        ("--x", r#"var(--y) "a\"#, vec![st("a")]), ("--x", "var(--y) 'a", vec![st("a")]), ("--x", r"var(--y) 'a\", vec![st("a")]),
        ("--x", r#"var(--y) 'a""#, vec![st("a\"")]), ("--x", "var(--y) a\\\u{a0}", vec![id("a\u{a0}")]),
        ("--x", "var(--y) \"a\\\u{a0}", vec![st("a\u{a0}")]),
        ("grid-column-start", r"var(--n) (a\ ;", vec![id("a "), Token::RightParen]),
        // Every code point of a trailing U+00A0 run is escaped; a U+000B delim keeps a comment.
        ("--x", "var(--y) a\\\u{a0}\u{a0}", vec![id("a\u{a0}\u{a0}")]), ("--x", "var(--y) a\u{a0}", vec![id("a\u{a0}")]),
        ("--x", "var(--y) a\\\u{b}\u{b}", vec![id("a\u{b}"), Token::Delim('\u{b}')]),
        // Line continuations add nothing to a string at EOF; an unquoted URL at EOF is closed.
        ("--x", "var(--y) \"a\\\n", vec![st("a")]), ("--x", "var(--y) \"a\\\r\n", vec![st("a")]),
        ("--x", "var(--y) \"a\\\x0c", vec![st("a")]), ("--x", "var(--y) 'a\\\r\\\n\\", vec![st("a")]),
        ("--x", "var(--y) url(a", vec![Token::Url("a".into())]), ("--x", r"var(--y) url(a\", vec![Token::Url("a\u{FFFD}".into())])]
    {
        let decl = &parse_inline_style(&format!("{prop}: {value}"))[0];
        assert!(decl.value.ends_with(&tail), "{value:?}: {:?}", decl.value);
        let rewritten = parse_inline_style(&format!("{prop}: {}; color: red;", decl.declaration_value_text().trim()));
        assert_eq!(rewritten.len(), 2, "{value:?}: the next declaration survives the rewrite");
        assert_eq!((&rewritten[0].value, rewritten[1].name.as_str(), &rewritten[1].value), (&decl.value, "color", &tokenize("red")),
            "{value:?}");
    }
    for (value, text) in [("var(--y) a\\\u{a0}\u{a0}", r"var(--y) a\a0\a0"), ("var(--y) \"a\\\n", r#"var(--y) "a""#),
        ("var(--y) url(a", "var(--y) url(a)")]
    {
        assert_eq!(parse_inline_style(&format!("--x: {value}"))[0].declaration_value_text(), text, "{value:?}: the written tail");
    }
    // In a block closed at EOF the delim keeps its line break, a whitespace token before the closer.
    let decl = &parse_inline_style("grid-column-start: var(--n) (a\\\n;")[0];
    let rewritten = parse_inline_style(&format!("grid-column-start: {}; color: red;", decl.declaration_value_text().trim()));
    let solid = |v: &[Token]| v.iter().filter(|t| **t != Token::Whitespace).cloned().collect::<Vec<_>>();
    assert_eq!((rewritten.len(), solid(&rewritten[0].value)), (2, solid(&decl.value)), "a delim before a closer");
    assert!(decl.value.ends_with(&[id("a"), bs, Token::RightParen]), "{:?}", decl.value);
    // A grid under `display: none` generates no box: the computed list, escaped, is resolved.
    let hidden = style(&engine, None, "display: none");
    let boxless = style(&engine, Some(&hidden), &format!("display: grid; grid-template-columns: {escaped}"));
    assert_eq!(read(&boxless, "grid-template-columns"), escaped);
    // Without a parent grid `subgrid` is used as `none`, but stays the computed value.
    let root = style(&engine, None, "display: block");
    let orphan = style(&engine, Some(&root), &format!("display: grid; grid-template-columns: {list}"));
    assert_eq!(grid(&orphan, (&NONE, &NONE, 0..0, 0..0), "grid-template-columns"), "none");
    let heir = style(&engine, Some(&orphan), "display: grid; grid-template-columns: inherit");
    assert_eq!(read(&heir, "grid-template-columns"), list, "inherit copies the computed list");
    assert_eq!(grid(&heir, (&[10.0; 3], &NONE, 0..3, 0..0), "grid-template-columns"), "subgrid [p] [q] [q] []");
    let reset = style(&engine, Some(&orphan), "all: inherit; display: grid; grid-template-columns: 10px");
    assert_eq!(read(&reset, "grid-template-columns"), "10px", "a later ordinary template replaces the copied subgrid");
    assert!(reset.box_style.ext.as_ref().is_none_or(|e| e.subgrid_lines[0].is_none()));
    let initial = style(&engine, Some(&orphan), "display: grid; grid-template-columns: initial");
    assert_eq!(read(&initial, "grid-template-columns"), "none");
    // `display: contents` passes its grid through; another box does not.
    let parent = style(&engine, None, "display: grid; grid-template-columns: repeat(3, 10px)");
    let contents = style(&engine, Some(&parent), "display: contents");
    let through = style(&engine, Some(&contents), "display: grid; grid-template-columns: subgrid [c]");
    assert_eq!(grid(&through, (&[10.0; 3], &NONE, 0..3, 0..0), "grid-template-columns"), "subgrid [c] [] [] []");
    let block = style(&engine, Some(&parent), "display: block");
    let under_block = style(&engine, Some(&block), "display: grid; grid-template-columns: subgrid [c]");
    assert_eq!(grid(&under_block, (&NONE, &NONE, 0..0, 0..0), "grid-template-columns"), "none");
    // An independent formatting context is standalone and resolves its own tracks.
    for own in ["contain: layout", "contain: paint", "contain: strict", "content-visibility: hidden", "position: absolute",
        "container-type: inline-size"]
    {
        let child = style(&engine, Some(&parent), &format!("display: grid; {own}; grid-template-columns: subgrid [c]"));
        assert_eq!(grid(&child, (&[25.0], &NONE, 0..0, 0..0), "grid-template-columns"), "25px", "{own}");
        assert_eq!(read(&child, "grid-template-columns"), "subgrid [c]", "{own} without a box keeps the computed value");
    }
    // Explicit tracks made by `grid-template-areas` alone are listed with the implicit ones.
    let areas = style(&engine, Some(&parent),
        r#"display: grid; contain: layout; grid-template-columns: subgrid; grid-template-areas: "a"; grid-auto-columns: 30px"#);
    assert_eq!(grid(&areas, (&[30.0], &NONE, 0..1, 0..0), "grid-template-columns"), "30px");
    assert_eq!(grid(&areas, (&[10.0, 30.0, 20.0], &NONE, 1..2, 0..0), "grid-template-columns"), "10px 30px 20px");
    let sized = style(&engine, Some(&parent), "display: grid; contain: size; grid-template-columns: subgrid [c]");
    assert_eq!(grid(&sized, (&[10.0; 3], &NONE, 0..3, 0..0), "grid-template-columns"), "subgrid [c] [] [] []");
    // A box that is no grid keeps the computed value.
    let not_grid = style(&engine, Some(&parent), "display: block; grid-template-columns: subgrid [c]");
    assert_eq!(read(&not_grid, "grid-template-columns"), "subgrid [c]");
}

#[test]
fn font_shorthand_zero_size_preserves_substituted_family() {
    let engine = StyleEngine::new();
    for (font, family) in [("0 Ahem", "Ahem"), ("-0/1 Ahem", "Ahem"), ("400 0 Ahem", "Ahem"), ("0 Ahem, serif", "Ahem, serif")] {
        assert!(validate_declaration("font", font).is_some(), "{font}");
        for css in [format!("font: {font}"), format!("--f: {font}; font: var(--f)")] {
            let s = style(&engine, None, &css);
            assert_eq!([read(&s, "font-size"), read(&s, "font-family")], ["0px", family], "{css}");
        }
    }
    assert_eq!(read(&style(&engine, None, "font: 400 0 Ahem"), "font-weight"), "400");
    for invalid in ["12 Ahem", "1001 Ahem", "0"] {
        assert!(validate_declaration("font", invalid).is_none(), "{invalid}");
    }
    let s = style(&engine, None, "--f: 0 Ahem; font: var(--f); font-size: 150px");
    assert_eq!([read(&s, "font-size"), read(&s, "font-family")], ["150px", "Ahem"], "a later font-size keeps the family");
}

#[test]
fn registered_length_percentage_keeps_zero_percent_dependency() {
    let mut engine = StyleEngine::new();
    let registered = [("--mixed", "calc(0% + 0px)"), ("--offset", "calc(0% - 5px)"), ("--px", "calc(0px + 0px)"), ("--pct", "0%")];
    for (name, initial) in registered {
        let rule = PropertyRule::new(name, "<length-percentage>", false, Some(&tokenize(initial))).unwrap();
        engine.register_property(rule).unwrap();
    }
    let s = style(&engine, None, "height: var(--mixed); width: var(--pct)");
    for (name, want) in [("--mixed", "calc(0% + 0px)"), ("--offset", "calc(0% - 5px)"), ("--px", "0px"), ("--pct", "0%")] {
        assert_eq!(read(&s, name), want, "{name}");
    }
    let declared = PropertyRule::new("--declared", "<length-percentage>", false, Some(&tokenize("0px"))).unwrap();
    engine.register_property(declared).unwrap();
    let s = style(&engine, None, "--declared: calc(0% + 5px); height: var(--mixed); min-height: var(--px)");
    assert_eq!(read(&s, "--declared"), "calc(0% + 5px)", "a registered declaration keeps its percentage too");
    // The substituted height keeps the mixed calculation layout reads as percentage-based.
    let direct = style(&engine, None, "height: calc(0% + 0px); min-height: 0px");
    assert_eq!(s.box_style.height, direct.box_style.height, "the height still depends on its containing block");
    assert!(matches!(s.box_style.height, LengthOrAuto::Length(LengthPercentage::Calc(_))));
    assert_ne!(s.box_style.height, style(&engine, None, "height: 0px").box_style.height);
    assert_eq!(s.box_style.limits.min_height, direct.box_style.limits.min_height, "a pure length stays a length");
}

#[test]
fn list_and_border_images_follow_computed_color_scheme() {
    let engine = StyleEngine::new();
    let scheme = |scheme: &str, parent: Option<&ComputedStyle>, prop: &str, value: &str| {
        read(&style(&engine, parent, &format!("color-scheme: {scheme}; {prop}: {value}")), prop)
    };
    let transparent = "image(rgba(0, 0, 0, 0))";
    for prop in ["list-style-image", "border-image-source"] {
        for (value, light, dark) in [
            ("light-dark(url(light.png), url(dark.png))", "light.png\")", "dark.png\")"),
            ("light-dark(none, url(dark.png))", transparent, "dark.png\")"),
            ("light-dark(url(light.png), none)", "light.png\")", transparent),
            ("light-dark(linear-gradient(red, blue), none)", "linear-gradient(rgb(255, 0, 0), rgb(0, 0, 255))", transparent),
            ("linear-gradient(light-dark(red, blue), white)", "linear-gradient(rgb(255, 0, 0), rgb(255, 255, 255))",
                "linear-gradient(rgb(0, 0, 255), rgb(255, 255, 255))"),
        ] {
            let (l, d) = (scheme("light", None, prop, value), scheme("dark", None, prop, value));
            assert!(l.ends_with(light), "{prop}: {value} in light gave {l}");
            assert!(d.ends_with(dark), "{prop}: {value} in dark gave {d}");
        }
        assert_eq!(scheme("dark", None, prop, "none"), "none", "a direct none stays none");
        assert!(validate_declaration(prop, "light-dark(url(a.png), 12px)").is_none(), "both branches must be images");
        // A dark parent hands its computed image down; a light child picks its own branch.
        let dark = style(&engine, None, &format!("color-scheme: dark; {prop}: light-dark(url(light.png), url(dark.png))"));
        let heir = style(&engine, Some(&dark), &format!("color-scheme: light; {prop}: inherit"));
        assert!(read(&heir, prop).ends_with("dark.png\")"), "inherit copies the computed image");
        let own = scheme("light", Some(&dark), prop, "light-dark(url(light.png), url(dark.png))");
        assert!(own.ends_with("light.png\")"), "{own}");
    }
    // A `currentcolor` stop resolves against the reading element's color: an
    // inheriting child's, with the scheme branch and `em` lengths of the declaring one.
    let (lime_white, blue_lime) = ("linear-gradient(rgb(0, 255, 0), rgb(255, 255, 255))", "linear-gradient(rgb(0, 0, 255), rgb(0, 255, 0))");
    for prop in ["list-style-image", "border-image-source"] {
        let inherit = if prop == "border-image-source" { format!("; {prop}: inherit") } else { String::new() };
        let heir = |parent: &str, child: &str| {
            let p = style(&engine, None, &format!("color: red; {parent}"));
            read(&style(&engine, Some(&p), &format!("color: lime; {child}{inherit}")), prop)
        };
        let red = style(&engine, None, &format!("color: red; {prop}: linear-gradient(currentcolor, white)"));
        assert_eq!(read(&red, prop), "linear-gradient(rgb(255, 0, 0), rgb(255, 255, 255))", "{prop}");
        assert_eq!(heir(&format!("{prop}: linear-gradient(currentcolor, white)"), ""), lime_white, "{prop}");
        assert_eq!(heir(&format!("color-scheme: dark; {prop}: linear-gradient(light-dark(red, blue), currentcolor)"), "color-scheme: light"),
            blue_lime, "{prop}: the dark branch was picked where declared");
        assert_eq!(heir(&format!("font-size: 10px; {prop}: linear-gradient(currentcolor 2em, white)"), "font-size: 20px"),
            "linear-gradient(rgb(0, 255, 0) 20px, rgb(255, 255, 255))", "{prop}: lengths compute where declared");
        // Only the `currentcolor` stays for the reader: a `none` branch is a transparent image.
        assert_eq!(heir(&format!("{prop}: image-set(light-dark(none, url(x)) 1x, linear-gradient(currentcolor, white) 2x)"), ""),
            format!("image-set({transparent} 1dppx, {lime_white} 2dppx)"), "{prop}");
        assert_eq!(heir(&format!("{prop}: cross-fade(light-dark(linear-gradient(currentcolor, white), url(x)), white)"), ""),
            format!("cross-fade({lime_white}, rgb(255, 255, 255))"), "{prop}: an image-valued light-dark() in cross-fade()");
    }
    let item = style(&engine, None, "color: red; list-style: inside linear-gradient(currentcolor, white)");
    assert!(read(&item, "list-style").contains("linear-gradient(rgb(255, 0, 0), rgb(255, 255, 255))"), "the shorthand resolves it too");
    // A dark viewport with `color-scheme: light dark` selects the dark branch.
    let vp = ViewportCtx { dark_mode: true, ..ViewportCtx::default() };
    let decls = parse_inline_style("color-scheme: light dark; list-style-image: light-dark(url(light.png), url(dark.png))");
    let both = engine.compute_style(Div, None, &decls, vp);
    assert!(read(&both, "list-style-image").ends_with("dark.png\")"));
}

#[test]
fn system_colors_use_scheme_in_shadow_and_column_rule() {
    let engine = StyleEngine::new();
    let decl = "color: Menu; box-shadow: 2px 2px Menu; column-rule-color: Menu";
    let light = style(&engine, None, &format!("color-scheme: light; {decl}"));
    let dark = style(&engine, None, &format!("color-scheme: dark; {decl}"));
    assert_ne!(read(&light, "color"), read(&dark, "color"), "Menu differs between schemes");
    for s in [&light, &dark] {
        let menu = read(s, "color");
        assert_eq!(read(s, "box-shadow"), format!("{menu} 2px 2px 0px 0px"));
        assert_eq!(read(s, "column-rule-color"), menu);
    }
    // Inheritance carries the scheme, and a declared value uses the child's.
    let child = style(&engine, Some(&dark), "box-shadow: 1px 1px Menu; column-rule-color: Menu");
    assert_eq!(read(&child, "box-shadow"), format!("{} 1px 1px 0px 0px", read(&dark, "color")));
    assert_eq!(read(&child, "column-rule-color"), read(&dark, "color"));
    // `currentcolor` keeps resolving against the element's own color.
    let mix = "color: red; column-rule-color: color-mix(in srgb, currentcolor, blue)";
    let (l, d) = (style(&engine, None, &format!("color-scheme: light; {mix}")), style(&engine, None, &format!("color-scheme: dark; {mix}")));
    assert_eq!(read(&l, "column-rule-color"), read(&d, "column-rule-color"));
    let heir = style(&engine, Some(&d), "color: lime; column-rule-color: inherit");
    assert_ne!(read(&heir, "column-rule-color"), read(&d, "column-rule-color"), "inherit re-resolves currentcolor");
}

#[test]
fn light_dark_picks_its_branch_before_deferring_currentcolor() {
    let engine = StyleEngine::new();
    let (red, blue) = ("rgb(255, 0, 0)", "rgb(0, 0, 255)");
    for prop in ["column-rule-color", "-webkit-text-fill-color"] {
        let at = |scheme: &str, value: &str| read(&style(&engine, None, &format!("color-scheme: {scheme}; color: red; {prop}: {value}")), prop);
        assert_eq!(at("light", "light-dark(currentcolor, blue)"), red, "{prop}");
        assert_eq!(at("dark", "light-dark(currentcolor, blue)"), blue, "{prop}: the unpicked currentcolor is ignored");
        assert_eq!(at("light", "light-dark(blue, currentcolor)"), blue, "{prop}");
        assert_eq!(at("dark", "light-dark(blue, currentcolor)"), red, "{prop}: the picked currentcolor is the element's color");
    }
    let rule = |css: &str| style(&engine, None, &format!("color: red; {css}"));
    let nested = rule("color-scheme: dark; column-rule-color: color-mix(in srgb, light-dark(currentcolor, blue), lime)");
    let direct = rule("column-rule-color: color-mix(in srgb, blue, lime)");
    assert_eq!(read(&nested, "column-rule-color"), read(&direct, "column-rule-color"), "a nested light-dark() picks too");
    // A picked `currentcolor` stays deferred, so inheritance re-resolves it.
    let dark = rule("color-scheme: dark; column-rule-color: light-dark(blue, currentcolor)");
    let heir = style(&engine, Some(&dark), "color: lime; column-rule-color: inherit");
    assert_eq!(read(&heir, "column-rule-color"), "rgb(0, 255, 0)");
    // Text painting reads the stored fill color, so a picked expression resolves
    // against the declaring element's color; only a bare `currentcolor` stays.
    let fill = "-webkit-text-fill-color: light-dark(red, contrast-color(currentcolor))";
    let white = style(&engine, None, &format!("color-scheme: dark; color: white; {fill}"));
    assert_eq!(read(&white, "-webkit-text-fill-color"), "rgb(0, 0, 0)", "contrast-color(white) is black");
    let stored = |s: &ComputedStyle| s.inherited.ext.as_deref().and_then(|e| e.extra(PropId::WebkitTextFillColor)).map(str::to_owned);
    let painted = stored(&white).and_then(|v| parse_color_str(&v));
    assert_eq!(painted, Some(Color::BLACK), "the painter's color is the computed one");
    let black = style(&engine, Some(&white), "color: black");
    assert_eq!(read(&black, "-webkit-text-fill-color"), "rgb(0, 0, 0)", "inheritance copies the computed color");
    assert_eq!(stored(&rule("color-scheme: dark; -webkit-text-fill-color: light-dark(blue, currentcolor)")), None,
        "a picked bare currentcolor is the initial value");
    // A color-mix() keeps its color space and precision.
    for prop in ["column-rule-color", "-webkit-text-fill-color"] {
        let mix = style(&engine, None, &format!("color: black; {prop}: color-mix(in srgb, currentcolor, white)"));
        assert_eq!(read(&mix, prop), "color(srgb 0.5 0.5 0.5)", "{prop}");
    }
    // Its system colors resolve in the scheme the branch was picked in.
    let menu = |scheme: &str| read(&style(&engine, None, &format!("color-scheme: {scheme}; color: Menu")), "color");
    let mix = |css: &str| read(&rule(&format!("color-scheme: dark; column-rule-color: {css}")), "column-rule-color");
    let picked = mix("light-dark(red, color-mix(in srgb, currentcolor, Menu))");
    assert_eq!(picked, mix(&format!("color-mix(in srgb, currentcolor, {})", menu("dark"))));
    assert_ne!(picked, mix(&format!("color-mix(in srgb, currentcolor, {})", menu("light"))), "not the light Menu");
}

#[test]
fn calc_size_interpolation_preserves_or_expands_the_common_basis() {
    let engine = StyleEngine::new();
    let fit = "calc-size(calc-size(fit-content, 40px), size)";
    let cases = [
        ("height", "auto", "calc-size(any, 0px)", "calc-size(auto, 0px + (0.25 * size))"),
        ("height", "0px", "calc-size(calc-size(min-content, size + 20px), 2 * size)",
            "calc-size(calc-size(min-content, 20px + size), 0px + (1.5 * size))"),
        ("height", "calc-size(min-content, size * 4)", "calc-size(calc-size(min-content, size + 20px), 2 * size)",
            "calc-size(min-content, size + (1.5 * (20px + size)))"),
        ("width", "calc-size(fit-content, 20px)", fit, "calc-size(fit-content, 35px)"),
        ("width", "calc-size(any, 20px)", fit, "calc-size(fit-content, 35px)"),
        ("width", "calc-size(calc-size(any, 30px), 20px)", fit, "calc-size(fit-content, 35px)"),
        ("width", "calc-size(fit-content, 20px)",
            "calc-size(calc-size(fit-content, 3 * size + 10px), min(size + 20px, 2 * size - 30px) + ((2 * size) + 80px))",
            "calc-size(fit-content, 5px + (0.75 * (80px + min(30px + (3 * size), -30px + (2 * (10px + (3 * size)))) + (2 * (10px + (3 * size))))))"),
        ("width", "calc-size(50%, size)", "calc-size(calc-size(45%, (2 * size)), size + 20px)",
            "calc-size(100%, (0.125 * size) + (0.75 * (20px + (0.9 * size))))"),
        ("width", "calc-size(40%, size)", "calc-size(calc-size(10px, (2 * size)), size + 20px)", "calc-size(100%, 30px + (0.1 * size))"),
        ("width", "calc-size(80px, size)", "calc-size(calc-size(10px, (2 * size)), size + 20px)", "calc-size(any, 50px)"),
        ("width", "calc-size(80px, size)", "calc-size(calc-size(any, 20px), size + 20px)", "calc-size(any, 50px)"),
    ];
    let at_p = |prop: &str, from: &str, to: &str, keywords: bool, p: f32| {
        let id = if prop == "width" { PropId::Width } else { PropId::Height };
        let a = style(&engine, None, &format!("interpolate-size: allow-keywords; {prop}: {from}"));
        let b = style(&engine, None, &format!("interpolate-size: allow-keywords; {prop}: {to}"));
        a.interpolate_size_css(id, &b, keywords, p)
    };
    let at = |prop: &str, from: &str, to: &str, keywords: bool| at_p(prop, from, to, keywords, 0.75);
    for (prop, from, to, want) in cases {
        assert_eq!(at(prop, from, to, true).as_deref(), Some(want), "{prop}: {from} -> {to}");
    }
    // At the endpoints a weight of 1 keeps its factor (`size * 1`), as the interpolate-size
    // WPTs expect: their expectations canonicalize through the same specified-value path.
    let computed = |css: &str| read(&style(&engine, None, &format!("height: {css}")), "height");
    let ends = [
        ("auto", "20px", 0.0, "calc-size(auto, 0px + size * 1)"),
        ("auto", "20px", 1.0, "calc-size(auto, 20px + size * 0)"),
        ("10px", "min-content", 1.0, "calc-size(min-content, 0px + size * 1)"),
        ("calc-size(fit-content, 100px + size)", "calc-size(fit-content, 200px + size)", 0.0,
            "calc-size(fit-content, (100px + size) * 1 + (200px + size) * 0)"),
        ("calc-size(fit-content, 100px + size)", "calc-size(fit-content, 200px + size)", 1.0,
            "calc-size(fit-content, (100px + size) * 0 + (200px + size) * 1)"),
    ];
    for (from, to, p, wpt) in ends {
        let got = at_p("height", from, to, true, p);
        assert_eq!(got.as_deref(), Some(computed(wpt).as_str()), "{from} -> {to} at {p}");
    }
    assert_eq!(at_p("height", "auto", "20px", true, 0.0).as_deref(), Some("calc-size(auto, 0px + (1 * size))"));
    // A mixed numeric basis keeps a percentage basis: 5px + 0.75 × 200px in a 200px block.
    for nested in ["calc-size(calc-size(50% + 10px, size), size)", "calc-size(calc-size(calc(50% + 10px), size), size)"] {
        let mid = at_p("width", nested, "calc-size(100%, size)", true, 0.5).expect(nested);
        let expr = CalcSizeExpr::parse(PropId::Width, &tokenize(&mid), &LengthCtx::default()).expect(&mid);
        assert_eq!(expr.resolve(Some(200.0), &|_| None), Some(155.0), "{nested} gave {mid}");
    }
    // A percentage inside `min()`, or a zero one, keeps the `100%` basis:
    // 0.5 × min(100px, 80px) + 0.5 × 200px, and 0.5 × (0px + 10px) + 0.5 × 200px.
    for (from, want) in [("calc-size(min(50%, 80px), size)", 140.0), ("calc-size(0% + 10px, size)", 105.0)] {
        let mid = at_p("width", from, "calc-size(100%, size)", true, 0.5).expect(from);
        assert!(mid.starts_with("calc-size(100%, "), "{from} gave {mid}");
        let expr = CalcSizeExpr::parse(PropId::Width, &tokenize(&mid), &LengthCtx::default()).expect(&mid);
        assert_eq!(expr.resolve(Some(200.0), &|_| None), Some(want), "{from} gave {mid}");
        assert_eq!(at("width", from, "min-content", true), None, "{from} against an intrinsic basis");
    }
    assert_eq!(at("width", "calc-size(min(10px, 30px), size)", "min-content", true).as_deref(),
        Some("calc-size(min-content, 2.5px + (0.75 * size))"), "a length basis is any: 0.25 × 10px");
    // Incompatible intrinsic bases, and keywords that are not allowed, stay discrete.
    assert_eq!(at("width", "calc-size(min-content, size)", "calc-size(max-content, size)", true), None);
    assert_eq!(at("width", "calc-size(min-content, size)", "calc-size(calc-size(max-content, 1px), size)", true), None);
    assert_eq!(at("height", "auto", "min-content", true), None);
    assert_eq!(at("height", "auto", "10px", false), None);
}

#[test]
fn ch_uses_upright_zero_advance_or_one_em() {
    let width = |engine: &StyleEngine, css: &str| read(&style(engine, None, css), "width");
    let upright = "writing-mode: vertical-rl; text-orientation: upright";
    // Indexed faces: the measured vertical advance, else 1em for a face with the digit.
    let face = |name: &str, zero_h, zero_v| FaceUnitEntry {
        family_lower: name.into(), weight_min: 1, weight_max: 1000, italic: false, unicode_ranges: Vec::new(),
        metrics: Some(FaceUnitMetrics { zero_h, zero_v, ..Default::default() }),
    };
    let mut engine = StyleEngine::new();
    engine.set_font_unit_table(vec![face("v", None, Some(0.25)), face("h", Some(0.5), None), face("both", Some(0.5), Some(0.25))].into());
    for (family, upright_px, sideways_px) in [("v", "20px", "40px"), ("h", "80px", "40px"), ("both", "20px", "40px")] {
        assert_eq!(width(&engine, &format!("font: 80px {family}; width: 1ch; {upright}")), upright_px, "{family} upright");
        let sideways = format!("font: 80px {family}; width: 1ch; writing-mode: vertical-rl; text-orientation: sideways");
        assert_eq!(width(&engine, &sideways), sideways_px, "{family} sideways");
        assert_eq!(width(&engine, &format!("font: 80px {family}; width: 1ch; writing-mode: vertical-rl")), sideways_px, "{family} mixed sets digits sideways");
        assert_eq!(width(&engine, &format!("font: 80px {family}; width: 1ch")), sideways_px, "{family} horizontal");
    }
    assert_eq!(width(&engine, &format!("font: 80px h; width: calc(2ch); {upright}")), "160px", "calc() takes the upright advance");
    // `font-size` measures `ch` in the parent's font and orientation.
    let parent = style(&engine, None, &format!("font: 80px v; {upright}"));
    assert_eq!(read(&style(&engine, Some(&parent), "font-size: 1ch"), "font-size"), "20px");
    assert_eq!(read(&style(&engine, Some(&parent), "font-size: 1ch; writing-mode: horizontal-tb"), "font-size"), "20px");
    let flat = style(&engine, None, "font: 80px v");
    assert_eq!(read(&style(&engine, Some(&flat), &format!("font-size: 1ch; {upright}")), "font-size"), "40px");
}

#[test]
fn pending_relative_color_preserves_function_case_and_number_spelling() {
    let gray = "calc(r * .3 + g * .59 + b * .11)";
    let rgb = format!("rgb(from var(--color) {gray} {gray} {gray})");
    let values = [rgb.as_str(), "LCH(from var(--accent) l c calc(h + 180))", r"rgb(from \76 ar(--color) r g b / .5)"];
    for value in values {
        assert_eq!(get_inline_property(&format!("color: {value}"), "color"), value, "inline");
        assert_eq!(get_inline_property(&format!("color: {value} !important"), "color"), value, "the priority is not part of the value");
        let sheet = parse_stylesheet(&format!("p {{ color: {value} }} q {{ color: {value} ! IMPORTANT }}"));
        for rule in &sheet.rules {
            let CssRule::Style(rule) = rule else { panic!("style rule") };
            assert_eq!(rule.declarations[0].declaration_value_text(), value, "stylesheet");
        }
    }
    let unclosed = "LCH(from var(--accent) l c calc(h + 180";
    // A cssText round trip appends `;`, which the unclosed block absorbs.
    assert_eq!(get_inline_property(&format!("color: {unclosed};"), "color"), "LCH(from var(--accent) l c calc(h + 180))");
    // Custom properties and the other substitution functions keep their spelling too.
    for (prop, value) in [("--x", "var(--y,.50)"), ("--x", "if(style(--y): .50; else: 1E1)"), ("left", "inherit(--x,.50px)"),
        ("left", "if(style(--y): .50PX; else: 1px)")]
    {
        assert_eq!(get_inline_property(&format!("{prop}: {value}"), prop), value, "{prop}");
        let sheet = parse_stylesheet(&format!("p {{ {prop}: {value} }}"));
        let CssRule::Style(rule) = &sheet.rules[0] else { panic!("style rule") };
        assert_eq!(rule.declarations[0].declaration_value_text(), value, "{prop} in a stylesheet");
    }
    assert!(parse_inline_style("--b: 1px")[0].raw.is_none(), "a custom value without substitution or trivia");
    // Values without a pending substitution keep the token fast path and its serialization.
    for css in ["color: RGB(255 0 0 / .5)", "width: CALC(1PX + .5PX) !important", "--x: rgb(from red r g b)"] {
        assert!(parse_inline_style(css)[0].raw.is_none(), "{css}");
    }
}

/// An element with only a tag name, for UA sheet rules.
#[derive(Clone, Copy)]
struct Tag(&'static str);

impl SelectorElement for Tag {
    fn local_name(&self) -> &str { self.0 }
    fn id(&self) -> Option<&str> { None }
    fn has_class(self, _: &str) -> bool { false }
    fn attr(&self, _: &str) -> Option<&str> { None }
    fn parent_element(self) -> Option<Self> { None }
    fn prev_element_sibling(self) -> Option<Self> { None }
    fn next_element_sibling(self) -> Option<Self> { None }
    fn first_element_child(self) -> Option<Self> { None }
    fn is_empty(self) -> bool { true }
    fn is_root(self) -> bool { false }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
}

#[test]
fn legend_ua_padding_is_logical_inline() {
    let engine = StyleEngine::new();
    let legend = |parent: Option<&ComputedStyle>, css: &str| {
        let s = engine.compute_style(Tag("legend"), parent, &parse_inline_style(css), ViewportCtx::default());
        ["padding-top", "padding-right", "padding-bottom", "padding-left"].map(|p| read(&s, p))
    };
    let (two, zero) = ("2px".to_owned(), "0px".to_owned());
    let inline_lr = [zero.clone(), two.clone(), zero.clone(), two.clone()];
    let inline_tb = [two.clone(), zero.clone(), two.clone(), zero.clone()];
    assert_eq!(legend(None, ""), inline_lr, "horizontal-tb pads left and right");
    assert_eq!(legend(None, "writing-mode: vertical-rl"), inline_tb, "vertical-rl pads top and bottom");
    let fieldset = engine.compute_style(Tag("fieldset"), None, &parse_inline_style("writing-mode: vertical-rl"), ViewportCtx::default());
    assert_eq!(legend(Some(&fieldset), ""), inline_tb, "an inherited vertical writing mode maps the inline axis");
    assert_eq!(legend(None, "padding: 5px"), ["5px"; 4].map(String::from), "an author value wins");
    assert_eq!(read(&style(&engine, None, ""), "padding-left"), zero, "the rule is for legend alone");
}
