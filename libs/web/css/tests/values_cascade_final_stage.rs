use makepad_web_css::{
    decode_stylesheet_bytes, get_inline_property, parse_inline_style, parse_media_query_list,
    parse_stylesheet, serialize_computed_property, tokenize, validate_declaration, BackgroundImage,
    ComputedStyle, CrossFadeSource, PropId, PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};

/// Five element children under a single root; zero denotes that root.
#[derive(Clone, Copy)]
struct Element(u32);

impl SelectorElement for Element {
    fn local_name(&self) -> &str { if self.0 == 0 { "section" } else { "div" } }
    fn id(&self) -> Option<&str> { None }
    fn has_class(self, _: &str) -> bool { false }
    fn attr(&self, _: &str) -> Option<&str> { None }
    fn parent_element(self) -> Option<Self> { (self.0 != 0).then_some(Self(0)) }
    fn prev_element_sibling(self) -> Option<Self> { (self.0 > 1).then(|| Self(self.0 - 1)) }
    fn next_element_sibling(self) -> Option<Self> { (1..5).contains(&self.0).then(|| Self(self.0 + 1)) }
    fn first_element_child(self) -> Option<Self> { (self.0 == 0).then_some(Self(1)) }
    fn is_empty(self) -> bool { self.0 != 0 }
    fn is_root(self) -> bool { self.0 == 0 }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
}

fn read(s: &ComputedStyle, name: &str) -> String {
    serialize_computed_property(s, None, None, Default::default(), name)
}

#[test]
fn css_at_charset_byte_exact_decoding() {
    let decode = |bytes: &[u8]| decode_stylesheet_bytes(bytes, None, None);
    assert_eq!(decode(b"@charset \"iso-8859-1\";\x80"), "@charset \"iso-8859-1\";€");
    for head in [r#" @charset "latin1";"#, "@charset 'latin1';", r#"@charset "latin1" "#, r#"@CHARSET "latin1";"#] {
        let bytes = [head.as_bytes(), &[0xe9]].concat();
        assert_eq!(decode(&bytes), format!("{head}�"));
    }
    assert_eq!(decode_stylesheet_bytes(b"@charset \"utf-8\";\xe9", Some("latin1"), None), "@charset \"utf-8\";é");
    assert_eq!(decode_stylesheet_bytes(b"\xef\xbb\xbf\xc3\xa9", Some("latin1"), None), "é");
    assert_eq!(decode_stylesheet_bytes(b"\xfe\xff\0A", Some("utf-16le"), None), "A");
    assert_eq!(decode(b"\xff\xfeA\0\xff"), "A�");
    assert_eq!(decode_stylesheet_bytes(b"\x82\xa0\x82!", Some("unknown"), Some("shift_jis")), "あ�!");
    assert_eq!(decode(b"@charset \"utf-16be\";\xc3\xa9"), "@charset \"utf-16be\";é");
    let header = format!("@charset \"{}latin1\";", " ".repeat(1024 - b"@charset \"latin1\";".len()));
    assert!(decode(&[header.as_bytes(), &[0xe9]].concat()).ends_with('é'));
    assert!(decode(&[header.replace("latin1", " latin1").as_bytes(), &[0xe9]].concat()).ends_with('�'));
}

#[test]
fn imports_retain_scope_and_layer_per_occurrence() {
    let sheet = parse_stylesheet("@import 'a' layer(theme) scope((.top) to (.stop)) supports(display:grid) screen;
        @import 'a' scope(); @import 'b';");
    let imports: Vec<_> = sheet.imports().collect();
    assert_eq!(imports.len(), 3);
    assert_eq!(imports[0].layer.as_deref().unwrap(), ["theme"]);
    assert!(matches!(imports[0].scope, Some((Some(_), Some(_)))));
    assert_eq!(imports[0].media.queries.len(), 1);
    assert_eq!(imports[1].scope, Some((None, None)));
    assert_eq!(imports[2].scope, None);
    assert!(parse_stylesheet("@import 'bad' scope(to ());").imports().next().is_none());
}

#[test]
fn calc_size_nested_and_any_canonical_serialization() {
    let engine = StyleEngine::new();
    let vp = ViewportCtx::default();
    let parent = engine.compute_style(Element(0), None, &parse_inline_style(
        "interpolate-size:allow-keywords; width:calc-size(calc-size(auto, size + 1in), size + 1em)"), vp);
    let child = engine.compute_style(Element(2), Some(&parent), &parse_inline_style("width:inherit"), vp);
    assert_eq!(read(&child, "interpolate-size"), "allow-keywords");
    assert_eq!(read(&parent, "width"), read(&child, "width"));
    assert!(read(&parent, "width").contains("96px"));
    assert!(read(&child, "width").contains("16px"));
    for input in ["calc-size(auto, size + 20px)", "calc-size(any, 50% + 10px)", "calc-size(auto)"] {
        assert!(validate_declaration("width", input).is_some(), "{input}");
    }
    assert!(validate_declaration("width", "calc-size(any, size)").is_none());
}

#[test]
fn sibling_index_and_sibling_count_in_calc() {
    let style = StyleEngine::new().compute_style(Element(3), None, &parse_inline_style(
        "width:calc(sibling-index() * 10px + sibling-count() * 2px); order:sibling-index()"), Default::default());
    assert_eq!(read(&style, "width"), "40px");
    assert_eq!(read(&style, "order"), "3");
}

#[test]
fn all_revert_and_revert_layer_across_layers_and_custom_props() {
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(parse_stylesheet("@layer base {div {margin:3px}}
        @layer theme {div {margin:8px; direction:rtl; --custom:blue; all:revert-layer}}"));
    let style = engine.compute_style(Element(2), None, &[], Default::default());
    assert_eq!(read(&style, "margin-left"), "3px");
    assert_eq!(read(&style, "--custom").trim(), "blue");
    assert_eq!(read(&style, "direction"), "rtl");
}

#[test]
fn relative_color_powerless_none_and_color_mix() {
    use makepad_web_css::parse_color_str;
    let gray = parse_color_str("hsl(180 0% 50%)").unwrap();
    assert_eq!(parse_color_str("hsl(from hsl(180 0% 50%) h s l)"), Some(gray));
    let mixed = parse_color_str("color-mix(in srgb, transparent, red)").unwrap();
    assert_eq!((mixed.r, mixed.g, mixed.b, mixed.a), (255, 0, 0, 128));
    for (layers, expected) in [
        ("color-layers(rgb(255 0 0 / 50%), blue)", "#800080"),
        ("color-layers(multiply, red, blue)", "black"),
        ("color-layers(screen, red, blue)", "magenta"),
        ("color-layers(rgb(none 0 0 / none), blue)", "blue"),
    ] {
        assert_eq!(parse_color_str(layers), parse_color_str(expected), "{layers}");
    }
    assert!(parse_color_str("color-layers(blue, )").is_none());
}

#[test]
fn desktop_media_queries_hover_pointer_gamut_match() {
    let vp = ViewportCtx::default();
    for (feature, expected) in [("hover:hover", true), ("any-hover:hover", true), ("pointer:fine", true),
        ("any-pointer:coarse", false), ("prefers-reduced-motion:no-preference", true), ("color-gamut:srgb", true),
        ("color-gamut:p3", false), ("update:fast", true), ("scripting:enabled", true)] {
        let q = parse_media_query_list(&tokenize(&format!("({feature})")));
        assert_eq!(q.queries[0].matches(&vp), expected, "{feature}");
    }
}

#[test]
fn extended_properties_copy_reset_and_validate() {
    let engine = StyleEngine::new();
    let mut declarations = String::new();
    let cases = [("empty-cells", "hide", "hide"), ("block-ellipsis", "\"x\"", "\"x\""),
        ("scrollbar-width", "thin", "auto"), ("continue", "discard", "normal"),
        ("flex-line-count", "3", "1"), ("frame-sizing", "content-inline-size", "auto")];
    for (name, value, _) in cases {
        declarations.push_str(&format!("{name}:{value};"));
    }
    let parent = engine.compute_style(Element(0), None, &parse_inline_style(&declarations), Default::default());
    let child = engine.compute_style(Element(1), Some(&parent), &[], Default::default());
    for (name, value, inherited) in cases {
        assert_eq!(read(&parent, name), value, "{name}");
        assert_eq!(read(&child, name), inherited, "{name}");
    }
    assert_eq!(get_inline_property("-webkit-line-clamp:3", "continue"), "-webkit-legacy");
    assert_eq!(get_inline_property("-webkit-line-clamp:3", "block-ellipsis"), "ellipsis");
    for (name, v) in [("continue","auto"), ("block-ellipsis","none"), ("flex-line-count","0"), ("flex-line-count","1.5")] {
        assert!(validate_declaration(name, v).is_none());
    }
}

#[test]
fn text_markers_and_nested_background_layers_survive_inherit() {
    let engine = StyleEngine::new();
    let vp = ViewportCtx::default();
    let parent = engine.compute_style(Element(0), None, &parse_inline_style(
        "background-image:none,cross-fade(25% url(a), cross-fade(red 60%, blue)),url(b);text-overflow:clip ']'"), vp);
    let inherited = engine.compute_style(Element(3), Some(&parent), &parse_inline_style(
        "background-image:inherit;text-overflow:inherit"), vp);
    let ext = inherited.box_style.ext.as_ref().unwrap();
    assert_eq!(ext.text_overflow_str.as_deref(), Some("]"));
    assert_eq!(read(&inherited, "text-overflow"), "clip \"]\"");
    assert_eq!(get_inline_property("text-overflow:CLIP clip", "text-overflow"), "clip");
    let blends = ext.bg_cross_fades.as_ref().unwrap();
    assert!(matches!(blends.as_slice(), [None, Some(_), None]));
    let items = &blends[1].as_ref().unwrap().items;
    assert_eq!(items[0].pct, Some(25.0));
    assert_eq!(items[1].pct, None);
    assert!(matches!(inherited.box_style.paint.background_images[1], BackgroundImage::Url(ref u) if u == "a"));
    assert!(matches!(&items[1].source, CrossFadeSource::Nested(n) if n.items[0].pct == Some(60.0)));
    let reset = engine.compute_style(Element(3), Some(&parent), &parse_inline_style(
        "text-overflow:clip ellipsis;text-overflow:clip;background-image:inherit;background-image:none"), vp);
    assert_eq!(read(&reset, "text-overflow"), "clip");
    assert!(reset.box_style.ext.as_ref().is_none_or(|e| e.extra(PropId::TextOverflow).is_none() && e.bg_cross_fades.is_none()));
}

#[test]
fn clip_corners_keep_the_computed_radius_center_and_geometry_box() {
    let style = StyleEngine::new().compute_style(Element(2), None, &parse_inline_style(
        "clip-path:padding-box ellipse(farthest-corner 1em at left top)"), Default::default());
    assert_eq!(read(&style, "clip-path"), "ellipse(farthest-corner 16px at 0% 0%) padding-box");
    assert_eq!(get_inline_property("clip-path:circle(closest-corner)", "clip-path"), "circle(closest-corner)");
    assert!(validate_declaration("clip-path", "circle(closest-corner farthest-side)").is_none());
}
