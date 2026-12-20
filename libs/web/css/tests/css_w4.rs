#![forbid(unsafe_code)]
use makepad_web_css::{
    parse_stylesheet, PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};
use makepad_web_types::Color;

#[derive(Clone, Copy)]
struct Element<'a> {
    tag: &'a str,
    attrs: &'a [(&'a str, &'a str)],
    // A flat family, with its parent at index zero.
    index: usize,
    child_count: usize,
}

impl<'a> Element<'a> {
    fn new(tag: &'a str) -> Self {
        Self { tag, attrs: &[], index: 0, child_count: 0 }
    }
}

impl SelectorElement for Element<'_> {
    fn local_name(&self) -> &str { self.tag }
    fn id(&self) -> Option<&str> { self.attr("id") }
    fn has_class(self, name: &str) -> bool {
        self.attr("class").is_some_and(|v| v.split_ascii_whitespace().any(|c| c == name))
    }
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| *k == name).map(|(_, v)| *v)
    }
    fn parent_element(self) -> Option<Self> { (self.index > 0).then_some(Self { index: 0, ..self }) }
    fn prev_element_sibling(self) -> Option<Self> {
        (self.index > 1).then(|| Self { index: self.index - 1, ..self })
    }
    fn next_element_sibling(self) -> Option<Self> {
        (self.index > 0 && self.index < self.child_count).then(|| Self { index: self.index + 1, ..self })
    }
    fn first_element_child(self) -> Option<Self> {
        (self.index == 0 && self.child_count > 0).then_some(Self { index: 1, ..self })
    }
    fn is_empty(self) -> bool { self.first_element_child().is_none() }
    fn is_root(self) -> bool { self.index == 0 }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
}

#[test]
fn nested_selector_expansion_preserves_surrounding_rules() {
    let css = format!("p {{ color: red; {} color: blue; {} background-color: lime }}",
        "& & {".repeat(31), "}".repeat(31));
    let sheet = parse_stylesheet(&css);
    assert_eq!(sheet.rules.len(), 2, "oversize nested subtree is dropped");
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(sheet);
    let style = engine.compute_style(Element::new("p"), None, &[], ViewportCtx::default());
    assert_eq!(style.inherited.color, Color::rgb(255, 0, 0));
    assert_eq!(style.box_style.paint.background_color, Color::rgb(0, 255, 0));
}

#[test]
fn relational_and_form_states() {
    let list = Element { child_count: 4097, ..Element::new("div") };
    assert!(StyleEngine::matches_selector_list(":has(:last-child)", list).unwrap());
    for (tag, attrs, required, optional, writable) in [
        ("input", &[][..], false, true, true),
        ("textarea", &[("required", ""), ("readonly", "")], true, false, false),
        ("select", &[("required", "")], true, false, false),
        ("input", &[("disabled", "")], false, true, false),
        ("div", &[("required", "")], false, false, false),
        ("div", &[("contenteditable", "")], false, false, true),
    ] {
        let el = Element { attrs, ..Element::new(tag) };
        for (selector, expected) in [
            (":required", required), (":optional", optional), (":read-write", writable), (":read-only", !writable),
        ] {
            assert_eq!(StyleEngine::matches_selector_list(selector, el).unwrap(), expected, "{tag} {attrs:?} {selector}");
        }
    }
}

#[test]
fn declarations_consume_the_whole_grammar() {
    use makepad_web_css::validate_declaration;
    for (name, valid, invalid) in [
        ("font-style", "oblique 10deg", "italic 10deg"),
        ("font-style", "oblique -90deg", "oblique 20deg 30deg"),
        ("border-top-left-radius", "10px 20px", "10px 20px 30px"),
        ("border-top-right-radius", "10px", "10px auto"),
        ("border-bottom-left-radius", "50% 1em", "1em 2em 3em"),
        ("border-bottom-right-radius", "0 0", "0 0 red"),
        ("cursor", "url(a) 1 2, url('b'), pointer", "url(a) 1, pointer"),
        ("cursor", "url(a), auto", "url('a' garbage), auto"),
        ("background-image", "url('a')", "url('a' garbage)"),
        ("font-family", "Open Sans, 'Font B', serif", "Open Sans,"),
        ("font-family", "'Font B'", "'Font B' suffix"),
        ("box-shadow", "inset 1px 2px red", "0 0 red blue"),
        ("box-shadow", "red 0 0 inset, blue 1px 2px", "inset 0 0 inset"),
        ("text-decoration-line", "underline overline blink", "underline underline"),
        ("text-decoration-line", "none", "none line-through"),
        ("justify-content", "safe left", "bogus center"),
        ("justify-content", "space-between", "unsafe space-between"),
        ("align-items", "first baseline", "safe stretch"),
        ("align-items", "unsafe self-start", "first center"),
        ("align-self", "last baseline", "foo baseline"),
        ("align-self", "safe center", "safe unsafe center"),
        ("align-content", "last baseline", "safe space-evenly"),
        ("align-content", "unsafe flex-end", "last flex-end"),
    ] {
        assert!(validate_declaration(name, valid).is_some(), "{name}: {valid}");
        assert!(validate_declaration(name, invalid).is_none(), "{name}: {invalid}");
    }
}

#[test]
fn container_chains_select_the_nearest_eligible_ancestor() {
    use makepad_web_css::{ContainerEntry, ContainerScope, ContainerType, CssRule, PseudoElement, ShadowStyleCtx};
    use makepad_web_types::Size;

    let sheet = parse_stylesheet("
        @container Outer (min-height: 100px) {
            @media screen {
                @container (150px <= inline-size < 250px) { p { --chain: yes } }
            }
        }
        p {
            @container Rail (max-width: 200px) { --nested: yes; &::before { content: 'ok' } }
            @container Rail (height > 0px) { --wrong-axis: yes }
            @container outer (width) { --wrong-case: yes }
            @container (width > 250px) { --far-width: yes }
            @container (max-block-size: 200px) and (aspect-ratio >= 3/2) and (orientation: landscape) { --both: yes }
            @container (width > 250px) or (height > 250px) { --same-box: yes }
            @container not (width) { --zero: yes }
        }");
    let CssRule::Container(outer) = &sheet.rules[0] else { panic!("top-level query") };
    assert_eq!(outer.name(), Some("Outer"));
    assert!(matches!(outer.rules[0], CssRule::Media(_)));
    assert!(matches!(&sheet.rules[1], CssRule::Container(c) if c.name() == Some("Rail") && c.rules.len() == 2));

    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(sheet);
    let vp = ViewportCtx::default();
    let el = Element::new("p");
    let entries = [
        ContainerEntry { tree: None, names: vec!["Outer".into()], kind: ContainerType::Size, size: Some(Size::new(300.0, 200.0)), ..Default::default() },
        ContainerEntry { tree: None, names: vec!["Rail".into()], kind: ContainerType::InlineSize, size: Some(Size::new(200.0, 400.0)), ..Default::default() },
        ContainerEntry { tree: None, names: vec!["Rail".into()], kind: ContainerType::Normal, size: Some(Size::ZERO), ..Default::default() },
    ];
    let compute = |ancestors| engine.compute_style_scoped_cq(
        el, None, &[], vp, None, ShadowStyleCtx::default(), ContainerScope { ancestors },
    );
    let style = compute(&entries);
    for name in ["--chain", "--nested", "--both", "--same-box"] {
        assert!(style.custom_properties.contains_key(name), "{name} should match");
    }
    for name in ["--wrong-axis", "--wrong-case", "--far-width", "--zero"] {
        assert!(!style.custom_properties.contains_key(name), "{name} should fail");
    }
    let before = |scope| engine.compute_pseudo_style_scoped_cq(el, PseudoElement::Before, &style, vp, ShadowStyleCtx::default(), scope);
    assert!(before(ContainerScope { ancestors: &entries }).is_some());
    assert!(before(ContainerScope::EMPTY).is_none());
    assert!(compute(&[]).custom_properties.is_empty());
    assert!(engine.compute_style(el, None, &[], vp).custom_properties.is_empty());

    let unknown = [entries[0].clone(), ContainerEntry { size: None, ..entries[1].clone() }];
    let style = engine.compute_style_scoped_cq(el, None, &[], vp, None, ShadowStyleCtx::default(), ContainerScope { ancestors: &unknown });
    for name in ["--far-width", "--chain", "--nested", "--zero"] {
        assert!(!style.custom_properties.contains_key(name), "{name}: unknown size must fail even under not");
    }
    assert!(style.custom_properties.contains_key("--both"), "block axis skips an inline-size container");
}

#[test]
fn wave_four_computed_values_and_list_item_reset() {
    use makepad_web_css::{parse_inline_style, serialize_computed_property, validate_declaration};
    use makepad_web_types::Size;
    let properties = [
        ("clip-path", "inset(1em)", "inset(16px)"),
        ("filter", "brightness(50%) blur(2px)", "brightness(0.5) blur(2px)"),
        ("backdrop-filter", "hue-rotate(.5turn)", "hue-rotate(180deg)"),
        ("container-type", "inline-size", "inline-size"),
        ("container-name", "Rail Card", "Rail Card"),
        ("counter-reset", "part", "part 0"),
        ("counter-increment", "part", "part 1"),
        ("counter-set", "index 4", "index 4"),
        ("text-decoration-style", "wavy", "wavy"),
        ("text-decoration-thickness", ".25em", "4px"),
        ("text-underline-offset", ".125em", "2px"),
        ("text-wrap", "balance", "balance"),
        ("hyphens", "auto", "auto"),
    ];
    let mut css = String::new();
    for (name, value, _) in properties {
        assert!(validate_declaration(name, value).is_some(), "{name}: {value}");
        css.push_str(&format!("{name}: {value};"));
    }
    let engine = StyleEngine::new();
    let vp = ViewportCtx::default();
    let style = engine.compute_style(Element::new("div"), None, &parse_inline_style(&css), vp);
    for (name, _, expected) in properties {
        assert_eq!(serialize_computed_property(&style, None, None, Size::ZERO, name), expected, "{name}");
    }
    let short = engine.compute_style(Element::new("div"), None, &parse_inline_style("container: Box / size"), vp);
    assert_eq!(short.box_style.fx.container_names, ["Box"]);
    assert_eq!(short.box_style.fx.container_type, makepad_web_css::ContainerType::Size);

    for tag in ["ol", "ul", "menu"] {
        let list = engine.compute_style(Element::new(tag), None, &[], vp);
        assert_eq!(list.box_style.misc.counter_reset, [("list-item".into(), 0)], "{tag}");
    }
    let explicit = engine.compute_style(Element::new("ul"), None, &parse_inline_style("counter-reset: none"), vp);
    assert!(explicit.box_style.misc.counter_reset.is_empty());
}

#[test]
fn radial_extents_pass_through_the_requested_side_or_corner() {
    use makepad_web_css::{parse_inline_style, BackgroundImage};
    use makepad_web_types::{GradientKind, Point, Size};
    // For a 90 x 120 tile centred at (30, 40), the near and far corners
    // are 3-4-5 triangles scaled by 10 and 20 respectively.
    let sqrt2 = std::f32::consts::SQRT_2;
    let cases = [
        ("circle closest-side", 30.0, 30.0),
        ("circle farthest-side", 80.0, 80.0),
        ("circle closest-corner", 50.0, 50.0),
        ("circle farthest-corner", 100.0, 100.0),
        ("ellipse closest-side", 30.0, 40.0),
        ("ellipse farthest-side", 60.0, 80.0),
        ("ellipse closest-corner", 30.0 * sqrt2, 40.0 * sqrt2),
        ("ellipse farthest-corner", 60.0 * sqrt2, 80.0 * sqrt2),
    ];
    let images = cases.iter().map(|(extent, _, _)| format!("radial-gradient({extent} at 30px 40px, red, blue)"))
        .collect::<Vec<_>>().join(", ");
    let inline = parse_inline_style(&format!("background-image: {images}"));
    let style = StyleEngine::new().compute_style(Element::new("div"), None, &inline, ViewportCtx::default());
    assert_eq!(style.box_style.paint.background_images.len(), cases.len());
    for (image, (extent, rx, ry)) in style.box_style.paint.background_images.iter().zip(cases) {
        let BackgroundImage::Gradient(g) = image else { panic!("{extent} must parse") };
        let GradientKind::Radial { center, radii } = g.resolve(Size::new(90.0, 120.0)).kind else { panic!("{extent}") };
        assert_eq!(center, Point::new(30.0, 40.0), "{extent}");
        assert!((radii.width - rx).abs() < 0.001 && (radii.height - ry).abs() < 0.001, "{extent}: {radii:?}");
    }
}

#[test]
fn rebase_urls_rewrites_declaration_urls() {
    let source = r#"@import url(sheet.css);
        p { background: url(a.png) red; --custom: url(keep); mask: url(m.png) }
        @layer theme { @media screen { p { & b { background-image: url( "b.svg" ), url(unresolved) } } } }
        @keyframes paint { to { background-image: url(c.png) } }"#;
    let mut sheet = parse_stylesheet(source);
    let mut calls = Vec::new();
    sheet.rebase_urls(&mut |url| {
        calls.push(url.to_owned());
        (url != "unresolved").then(|| format!("https://example.org/css/{url}"))
    });
    let expected = source.replace("a.png", "https://example.org/css/a.png")
        .replace("b.svg", "https://example.org/css/b.svg").replace("c.png", "https://example.org/css/c.png")
        .replace("m.png", "https://example.org/css/m.png");
    assert_eq!(calls, ["a.png", "m.png", "b.svg", "unresolved", "c.png", "keep"]);
    let mut expected = parse_stylesheet(&expected);
    expected.rebase_urls(&mut |url| (url == "keep").then(|| format!("https://example.org/css/{url}")));
    assert_eq!(sheet, expected);
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(sheet);
    assert_eq!(custom(&computed(&engine, "p", None, ""), "--custom"), "url(keep)");
}

#[test]
fn typed_urls_use_the_winning_sheet_after_substitution() {
    let mut engine = StyleEngine::new();
    let mut main = parse_stylesheet(r#"
        @property --init { syntax: '<url>'; initial-value: url(default.png) }
        div { --plain: url(a.png); --direct: url("b.png"); --typed: var(--plain);
              --linked: var(--alt); --list: var(--direct), var(--alt); }
    "#);
    main.rebase_urls(&mut |url| Some(format!("https://example.org/main/{url}")));
    engine.add_author_stylesheet(main);
    let mut alt = parse_stylesheet("@layer theme { div { --alt: url(a.png) } }");
    alt.rebase_urls(&mut |url| Some(format!("https://example.org/alt/{url}")));
    engine.add_author_stylesheet(alt);
    for name in ["--direct", "--typed", "--linked", "--alt"] {
        let rule = makepad_web_css::PropertyRule::new(name, "<url> | none", true, None).unwrap();
        engine.register_property(rule).unwrap();
    }
    let div = computed(&engine, "div", None, "");
    let child = computed(&engine, "span", Some(&div), "");
    for style in [&div, &child] {
        assert_eq!(custom(style, "--plain"), "url(a.png)");
        assert_eq!(custom(style, "--init"), r#"url("https://example.org/main/default.png")"#);
        assert_eq!(custom(style, "--direct"), r#"url("https://example.org/main/b.png")"#);
        assert_eq!(custom(style, "--typed"), r#"url("https://example.org/main/a.png")"#);
        assert_eq!(custom(style, "--linked"), r#"url("https://example.org/alt/a.png")"#);
        assert_eq!(custom(style, "--list"), r#"url("https://example.org/main/b.png"), url("https://example.org/alt/a.png")"#);
    }
}

fn computed(engine: &StyleEngine, tag: &'static str, parent: Option<&makepad_web_css::ComputedStyle>, inline: &str) -> makepad_web_css::ComputedStyle {
    let el = Element { index: usize::from(parent.is_some()), child_count: 1, ..Element::new(tag) };
    engine.compute_style(el, parent, &makepad_web_css::parse_inline_style(inline), ViewportCtx::default())
}

fn custom(style: &makepad_web_css::ComputedStyle, name: &str) -> String {
    makepad_web_css::serialize_computed_property(style, None, None, Default::default(), name)
}

#[test]
fn canvas_text_follows_the_document_root_scheme() {
    let engine = StyleEngine::new();
    let root = computed(&engine, "div", None, "color-scheme: dark");
    assert_eq!(root.inherited.color, Color::WHITE);
    let nested = computed(&engine, "html", Some(&root), "color-scheme: light");
    assert_eq!(nested.inherited.color, Color::WHITE);
}

#[test]
fn registered_properties_supply_initial_and_block_inheritance() {
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(parse_stylesheet(
        "@property --own { syntax: '<length>'; inherits: false; initial-value: 5px }
         @property --down { syntax: '<color>'; inherits: true; initial-value: teal }
         @property --any { syntax: '*'; inherits: false }
         @property --bad { syntax: '<length>'; inherits: false; initial-value: red }
         @property --no-init { syntax: '<length>'; inherits: false }
         div { width: var(--own); border-left-width: var(--bad, 7px); border-left-style: solid }"));
    assert!(engine.registry().get("--bad").is_none(), "an invalid typed initial value drops its rule");
    assert!(engine.registry().get("--no-init").unwrap().initial.is_none());
    let unset = computed(&engine, "div", None, "--no-init: red; width: var(--no-init, 8px)");
    assert_eq!(unset.box_style.width.resolve(0.0), Some(8.0), "an omitted initial value is guaranteed-invalid");
    let root = computed(&engine, "div", None, "--own: 20px; --down: red; --any: x y; --plain: 1");
    assert_eq!([custom(&root, "--own"), custom(&root, "--down"), custom(&root, "--any")], ["20px", "rgb(255, 0, 0)", "x y"]);
    let child = computed(&engine, "div", Some(&root), "");
    assert_eq!(custom(&child, "--own"), "5px", "a non-inheriting registered property restarts at its initial value");
    assert_eq!(custom(&child, "--down"), "rgb(255, 0, 0)", "an inheriting one takes the parent's value");
    assert_eq!(custom(&child, "--any"), "", "the universal syntax has no initial value to restart at");
    assert_eq!(custom(&child, "--plain"), "1", "an unregistered property inherits as before");
    assert_eq!(child.box_style.width.resolve(0.0), Some(5.0), "var() reads the initial value, not a fallback");
    assert_eq!(child.box_style.border_width.left, 7.0, "an unregistered name still takes its fallback");
    // Invalid at computed-value time: the declaration is as if `unset` (Properties and Values 1 §2.4).
    let invalid = computed(&engine, "div", Some(&root), "--own: red; --down: 3px");
    assert_eq!([custom(&invalid, "--own"), custom(&invalid, "--down")], ["5px", "rgb(255, 0, 0)"]);
    let keywords = computed(&engine, "div", Some(&root), "--own: inherit; --down: initial");
    assert_eq!([custom(&keywords, "--own"), custom(&keywords, "--down")], ["20px", "rgb(0, 128, 128)"]);
    let top = computed(&engine, "div", None, "");
    assert_eq!([custom(&top, "--own"), custom(&top, "--down")], ["5px", "rgb(0, 128, 128)"], "the root starts at the initial values");
    // A `var()` in another custom property reads what the name computes to on this element: the
    // initial value of one that does not inherit, never the parent's (the `--tw-*` pattern).
    let through = computed(&engine, "div", Some(&root), "--a: var(--own); --c: var(--down); width: var(--a)");
    assert_eq!([custom(&through, "--a"), custom(&through, "--c")], ["5px", "rgb(255, 0, 0)"]);
    assert_eq!(through.box_style.width.resolve(0.0), Some(5.0), "the parent's 20px does not leak through --a");
    let chained = computed(&engine, "div", Some(&root), "--own: inherit; --a: var(--own); --any: initial; --c: var(--any, none)");
    assert_eq!([custom(&chained, "--a"), custom(&chained, "--c")], ["20px", "none"], "`inherit` still reads the parent's value");
    let invalid = computed(&engine, "div", Some(&root), "--own: red; --a: var(--own); --down: initial; --c: var(--down)");
    assert_eq!([custom(&invalid, "--a"), custom(&invalid, "--c")], ["5px", "rgb(0, 128, 128)"], "its readers see the initial value too");
    // A script registration wins over the rule of the same name and refuses a second one.
    let rule = |initial: &str| makepad_web_css::PropertyRule::new("--own", "<length>", true, Some(&makepad_web_css::tokenize(initial))).unwrap();
    assert_eq!(engine.register_property(rule("9px")), Ok(()));
    assert_eq!(engine.register_property(rule("1px")), Err(makepad_web_css::RegisterError::Duplicate));
    assert_eq!(custom(&computed(&engine, "div", Some(&root), ""), "--own"), "20px", "it now inherits");
}

#[test]
fn env_substitutes_zero_insets_and_fallbacks() {
    let engine = StyleEngine::new();
    let style = computed(&engine, "div", None,
        "padding-top: env(safe-area-inset-top, 9px); padding-right: calc(4px + env(safe-area-inset-right));
         padding-bottom: env(unknown-thing, 6px); padding-left: 3px; padding-left: env(unknown-thing);
         margin-top: env(keyboard-inset-height, 9px); margin-left: env(safe-area-max-inset-left, 9px);
         margin-right: env(safe-area-inset-top 0, 8px); margin-bottom: env(SAFE-AREA-INSET-TOP, 2px);
         --inset: env(safe-area-inset-bottom, 9px); width: calc(10px + var(--inset)); height: env(nothing, env(safe-area-inset-top))");
    let b = &style.box_style;
    let pad = |i| b.padding.side(i).resolve(0.0);
    assert_eq!([pad(0), pad(1), pad(2)], [0.0, 4.0, 6.0], "a known inset is 0px; an unknown name takes its fallback");
    assert_eq!(pad(3), 0.0, "without a fallback the declaration is invalid at computed-value time: padding is unset");
    let margin = |i| b.margin.side(i).resolve(0.0);
    assert_eq!([margin(0), margin(3)], [Some(0.0), Some(0.0)], "keyboard and max insets are known");
    assert_eq!(margin(1), Some(8.0), "an indexed reference to a one-dimensional variable falls back");
    assert_eq!(margin(2), Some(2.0), "names are case-sensitive");
    assert_eq!((b.width.resolve(0.0), b.height.resolve(0.0)), (Some(10.0), Some(0.0)), "through var() and nested fallbacks");
    assert_eq!(custom(&style, "--inset"), "0px");
    for (value, ok) in [("env(safe-area-inset-top)", true), ("env(x, 1px)", true), ("env()", false), ("env(1)", true), ("env(a b)", true),
        ("env(a -1)", true), ("env(a {})", false), ("env({}, red)", false), ("env(a, {1px} 2px)", false)] {
        assert_eq!(makepad_web_css::validate_declaration("width", value).is_some(), ok, "{value}");
    }
    for name in ["1", "a b", "a -1"] {
        let s = computed(&engine, "div", None, &format!("width: 3px; width: env({name})"));
        assert_eq!(s.box_style.width.resolve(0.0), None, "invalid at computed-value time: {name}");
    }
    let s = computed(&engine, "div", None,
        "--edge: safe-area-inset-left; width: env(var(--edge), 7px); height: env(missing, {calc(2px + 3px)})");
    assert_eq!((s.box_style.width.resolve(0.0), s.box_style.height.resolve(0.0)), (Some(0.0), Some(5.0)));
    // `color-scheme` picks the branch of `light-dark()`, and is inherited.
    let dark = computed(&engine, "div", None, "color-scheme: dark; color: light-dark(red, lime); background-color: light-dark(red, lime)");
    assert_eq!((dark.inherited.color, dark.box_style.paint.background_color), (Color::rgb(0, 255, 0), Color::rgb(0, 255, 0)));
    let child = computed(&engine, "div", Some(&dark), "border-left-color: light-dark(red, lime); border-left-style: solid");
    assert_eq!(child.box_style.paint.border_color[3], Color::rgb(0, 255, 0));
    assert_eq!(custom(&child, "color-scheme"), "dark");
    let light = computed(&engine, "div", Some(&dark), "color-scheme: light; color: light-dark(red, lime)");
    assert_eq!(light.inherited.color, Color::rgb(255, 0, 0));
}

#[test]
fn legacy_line_clamp_trio_makes_a_flow_root() {
    use makepad_web_css::Display;
    let engine = StyleEngine::new();
    let style = |css: &str| computed(&engine, "div", None, css);
    // The line count of the clamp, and its own ellipsis text.
    let clamp = |s: &makepad_web_css::ComputedStyle| s.box_style.clamp_lines().map(|c| (c.lines, c.ellipsis.as_deref().map(str::to_string)));
    let dots = Some("\u{2026}".to_string());
    let trio = style("display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: 3");
    assert_eq!((trio.box_style.display, clamp(&trio)), (Display::FlowRoot, Some((Some(3), dots.clone()))), "its children stay in flow");
    assert_eq!((custom(&trio, "display"), custom(&trio, "-webkit-line-clamp"), custom(&trio, "-webkit-box-orient")),
        ("flow-root".into(), "3".into(), "vertical".into()));
    let inline = computed(&engine, "span", Some(&trio), "display: -webkit-inline-box; -webkit-box-orient: block-axis; -webkit-line-clamp: 2");
    assert_eq!((inline.box_style.display, clamp(&inline)), (Display::InlineBlock, Some((Some(2), dots.clone()))));
    for (css, display) in [
        ("display: flex; -webkit-box-orient: vertical; -webkit-line-clamp: 3", Display::Flex),
        ("display: -webkit-box; -webkit-line-clamp: 3", Display::Flex),
        ("display: -webkit-box; -webkit-box-orient: horizontal; -webkit-line-clamp: 3", Display::Flex),
        ("display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: none", Display::Flex),
        ("display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: 0", Display::Flex),
        ("display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: 1.5", Display::Flex),
        ("display: block; -webkit-box-orient: vertical; -webkit-line-clamp: 3", Display::Block),
    ] {
        let s = style(css);
        assert_eq!((s.box_style.display, clamp(&s)), (display, None), "{css}");
    }
    // The standard property needs no trio: a block box becomes a flow root that clamps.
    for (css, display, expected) in [
        ("line-clamp: 2", Display::FlowRoot, Some((Some(2), dots.clone()))),
        ("line-clamp: 2 no-ellipsis", Display::FlowRoot, Some((Some(2), None))),
        ("line-clamp: 3 '(more)'", Display::FlowRoot, Some((Some(3), Some("(more)".to_string())))),
        ("line-clamp: auto; max-height: 40px", Display::FlowRoot, Some((None, dots.clone()))),
        ("line-clamp: 2; -webkit-line-clamp: none", Display::Block, None),
        ("-webkit-line-clamp: 4; line-clamp: 2", Display::FlowRoot, Some((Some(2), dots.clone()))),
        ("line-clamp: 0", Display::Block, None),
    ] {
        let s = style(css);
        assert_eq!((s.box_style.display, clamp(&s)), (display, expected), "{css}");
    }
    let span = computed(&engine, "span", Some(&trio), "display: inline; line-clamp: 2");
    assert_eq!((span.box_style.display, clamp(&span)), (Display::Inline, None), "line-clamp applies to block containers");
    assert_eq!(custom(&style("line-height: 30px; height: 2lh"), "height"), "60px", "lh is the used line height");
}

#[test]
fn css2_content_quotes_counter_styles_and_clip_compute() {
    use makepad_web_css::{counter_text, Content, CounterState, ListStyleType};
    let engine = StyleEngine::new();
    let text = |attrs: &[(&str, &str)], css: &str| {
        let el = Element { attrs, ..Element::new("q") };
        let style = engine.compute_style(el, None, &makepad_web_css::parse_inline_style(css), ViewportCtx::default());
        match &style.box_style.misc.content {
            Content::Text(s) => s.clone(),
            Content::Items(items) => CounterState::default().text(items),
            other => format!("{other:?}"),
        }
    };
    assert_eq!(text(&[("title", "Hi")], "content: attr(title) '!' attr(missing)"), "Hi!", "attr() reads the element; a missing attribute is empty");
    assert_eq!(text(&[], "quotes: '<' '>' '[' ']'; content: open-quote open-quote no-open-quote close-quote close-quote close-quote close-quote"),
        "<[]]>", "marks nest by depth, the last pair repeats, and a close without an open shows nothing");
    assert_eq!(text(&[], "quotes: none; content: open-quote 'a' close-quote"), "a", "quotes: none shows no marks");
    assert_eq!([counter_text(3, ListStyleType::LowerGreek), counter_text(11, ListStyleType::Armenian), counter_text(12, ListStyleType::Georgian)],
        ["\u{3b3}", "\u{53a}\u{531}", "\u{10d8}\u{10d1}"], "additive and alphabetic CSS 2 counter styles");
    assert_eq!(text(&[], "content: counter(c, none)"), "Normal", "none is not a counter style");
    let marker = |css: &str, value: i32| {
        let style = engine.compute_style(Element::new("li"), None, &makepad_web_css::parse_inline_style(css), ViewportCtx::default());
        makepad_web_css::marker_text(value, style.inherited.list_style_type)
    };
    assert_eq!(marker("list-style-type: 'no. '", 3).as_deref(), Some("no. "), "a string is the whole marker");
    assert_eq!(marker("list-style-type: symbols(numeric '0' '1')", 5).as_deref(), Some("101 "));
    assert_eq!(marker("list-style-type: symbols('*' '+')", 3).as_deref(), Some("** "), "symbolic repeats on each pass");
    assert_eq!(marker("list-style-type: disclosure-closed", 1).as_deref(), Some("\u{25B8}"));
    assert_eq!(makepad_web_css::get_inline_property("list-style: none inside none", "list-style"), "inside none");
    assert_eq!(makepad_web_css::get_inline_property("counter-reset: reversed(a) reversed(b) -1", "counter-reset"), "reversed(a) reversed(b) -1");
    let mut reversed = CounterState::default();
    reversed.enter(0, &computed(&engine, "ol", None, "counter-reset: reversed(list-item) 9"), false);
    reversed.enter(1, &computed(&engine, "li", None, ""), true);
    assert_eq!(reversed.value("list-item"), 8, "items of a reversed list count down");
    let mut counters = CounterState::default();
    counters.enter(0, &engine.compute_style(Element::new("div"), None, &makepad_web_css::parse_inline_style("counter-reset: c 2147483520; counter-increment: c 1000"), ViewportCtx::default()), false);
    assert_eq!(counters.value("c"), 2147483520, "an increment that would overflow is ignored");
    let style = |css: &str| computed(&engine, "div", None, css);
    let clipped = style("position: absolute; clip: rect(1px, 20px, 30px, auto)");
    assert_eq!(clipped.box_style.legacy_clip(), Some([Some(1.0), Some(20.0), Some(30.0), None]));
    assert_eq!(style("position: absolute; clip: rect(1px 20px 30px 4px)").box_style.legacy_clip(), Some([Some(1.0), Some(20.0), Some(30.0), Some(4.0)]),
        "the old space separated form");
    assert_eq!(style("clip: rect(1px, 20px, 30px, 4px)").box_style.legacy_clip(), None, "clip applies to absolutely positioned boxes only");
    assert_eq!(style("position: fixed; clip: rect(1px, 2px)").box_style.legacy_clip(), None, "a malformed rect is dropped");
}

#[test]
fn pseudo_selectors_face_metrics_and_border_sides() {
    use makepad_web_css::{get_inline_property, validate_declaration};
    for (css, property, want) in [
        ("size-adjust: 110%", "size-adjust", "110%"),
        ("ascent-override: normal", "ascent-override", "normal"),
        ("size-adjust: -1%", "size-adjust", ""),
        ("size-adjust: calc(3px)", "size-adjust", ""),
        ("descent-override: 25%; descent-override: calc(3)", "descent-override", "25%"),
        ("border-top: thin", "border-top-color", "currentcolor"),
        ("border-left: 1px dotted red", "border-left-style", "dotted"),
    ] {
        assert_eq!(get_inline_property(css, property), want, "{css}");
    }
    assert!(validate_declaration("border", "hairline dotted green").is_some());
    assert!(validate_declaration("font-family", "a, revert-rule").is_none());
    for (selector, valid) in [
        ("::part(a)::selection", true), ("::selection:hover", false), ("::target-text:hover", false),
        ("::search-text:not(:current)", true), ("::search-text:current:hover", false), ("::before::marker", true), ("::file-selector-button:hover", true),
    ] {
        assert_eq!(makepad_web_css::eval_supports_str(&format!("selector({selector})")), valid, "{selector}");
    }
}

#[test]
fn mask_shorthand_expands_like_background() {
    use makepad_web_css::forms_stacking_context;
    let engine = StyleEngine::new();
    let read = |css: &str, names: &[&str]| {
        let style = computed(&engine, "div", None, css);
        names.iter().map(|name| custom(&style, name)).collect::<Vec<_>>().join(" | ")
    };
    let all = ["mask-image", "mask-position", "mask-size", "mask-repeat", "mask-origin", "mask-clip", "mask-composite", "mask-mode"];
    assert_eq!(read("mask: url(a.png) 10px 20px / 30px no-repeat content-box intersect luminance, url(b.png) padding-box no-clip", &all),
        "url(\"a.png\"), url(\"b.png\") | 10px 20px, 0% 0% | 30px auto, auto | no-repeat, repeat | content-box, padding-box \
         | content-box, no-clip | intersect, add | luminance, match-source", "one box sets origin and clip; `no-clip` only the clip");
    assert_eq!(read("mask-mode: alpha; mask-clip: content-box; mask: none", &all),
        "none | 0% 0% | auto | repeat | border-box | border-box | add | match-source", "the shorthand resets what it leaves out");
    assert_eq!(read("-webkit-mask-image: url(a.png); -webkit-mask-composite: source-in; mask-origin: fill-box",
        &["mask-image", "mask-composite", "mask-origin"]), "url(\"a.png\") | intersect | fill-box");
    assert_eq!(read("mask-composite: subtract, exclude", &["mask-composite"]), "subtract, exclude");
    for bad in ["mask: red", "mask: url(a.png) fixed", "mask-composite: source-over",
        "mask: url(a.png) border-box content-box no-clip", "mask-mode: alpha luminance"] {
        assert_eq!(read(&format!("mask-image: url(keep.png); {bad}"), &["mask-image", "mask-composite", "mask-mode"]),
            "url(\"keep.png\") | add | match-source", "{bad} is dropped");
    }
    for (css, stacks) in [("mask: url(a.png)", true), ("mask-image: none; mask-mode: alpha", false),
        ("mix-blend-mode: multiply", true), ("mix-blend-mode: normal", false)] {
        assert_eq!(forms_stacking_context(&computed(&engine, "div", None, css), false, false), stacks, "{css}");
    }
    assert_eq!(read("mix-blend-mode: color-dodge", &["mix-blend-mode"]), "color-dodge");
}

#[test]
fn author_background_or_border_marks_a_control() {
    let engine = StyleEngine::new();
    let button = |css: &str| computed(&engine, "button", None, css);
    let plain = button("color: red; padding: 4px");
    assert!(!plain.box_style.paint.author_face, "the user agent's own border does not count");
    for css in ["background-color: red", "background: none", "border-left-style: dotted", "border: 0", "border-color: inherit"] {
        assert!(button(css).box_style.paint.author_face, "{css}");
    }
    for css in ["background-attachment:scroll", "border-radius:0", "border-image-source:none",
        "border-end-end-radius:0", "background-position:0% 0%", "border-image-repeat:stretch"] {
        assert!(button(css).box_style.paint.author_face, "{css}");
    }
    assert!(!button("border-radius:4px; border-radius:revert; background:revert").box_style.paint.author_face);
    assert!(!button("background-repeat:no-repeat").box_style.paint.author_face);
    assert!(!button("background-color: bogus; outline: 1px solid").box_style.paint.author_face, "a dropped declaration wins nothing");

    let styled = button("appearance: none; accent-color: red; caret-color: lime; color: blue");
    let read = |style: &makepad_web_css::ComputedStyle| ["appearance", "accent-color", "caret-color"].map(|name| custom(style, name)).join(" | ");
    assert_eq!(read(&styled), "none | rgb(255, 0, 0) | rgb(0, 255, 0)");
    let child = computed(&engine, "span", Some(&styled), "-webkit-appearance: textfield");
    assert_eq!(read(&child), "textfield | rgb(255, 0, 0) | rgb(0, 255, 0)", "the colours inherit and the compatibility keyword computes as specified");
    assert!(!child.box_style.paint.appearance_none, "the native face remains enabled");
    assert_eq!(read(&button("appearance: bogus; accent-color: 3px; color: blue")), "auto | auto | rgb(0, 0, 255)",
        "`caret-color: auto` resolves to the text colour");
}

#[test]
fn an_inline_box_in_another_writing_mode_computes_to_inline_block() {
    use makepad_web_css::Display;
    let engine = StyleEngine::new();
    let parent = computed(&engine, "div", None, "");
    let display = |inline| computed(&engine, "span", Some(&parent), inline).box_style.display;
    assert_eq!(display("writing-mode: vertical-rl"), Display::InlineBlock);
    assert_eq!(display("writing-mode: horizontal-tb"), Display::Inline);
}
