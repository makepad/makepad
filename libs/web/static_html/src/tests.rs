use crate::css_sanitize::{sanitize_declarations, sanitize_stylesheet};
use crate::sanitize::sanitize;
use crate::{safe_href, ColorSchemeMode, InlineResources, StaticHtmlDocument, StaticHtmlPolicy};
use makepad_web_layout::LineItem;
use makepad_web_types::{Color, CursorKind, DisplayItem, FixedTextMeasurer, ImageHandle, Point, Rect, Size};

/// A 4x4 PNG, every pixel `rgba(200, 30, 40, 255)`.
const LOGO_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAYAAACp8Z5+AAAAEklEQVR4nGM4IafxHxkzkC4AAFaoINHFgNW/AAAAAElFTkSuQmCC";

const SAFE_URL: &str = "https://safe.example/full/path?x=1&y=2#frag";

fn logo() -> Vec<u8> {
    makepad_base64::base64_decode(LOGO_PNG.as_bytes()).unwrap()
}

fn inline_logo() -> InlineResources {
    let mut inline = InlineResources::new();
    inline.insert_cid("<logo@test>", logo());
    inline
}

/// The layout rect of the first text run containing `needle`.
fn run_rect(doc: &StaticHtmlDocument, needle: &str) -> Rect {
    doc.tree.nodes.iter()
        .flat_map(|node| node.lines.iter())
        .flat_map(|line| line.items.iter())
        .find_map(|item| match item {
            LineItem::Text(run) if run.text.contains(needle) => Some(run.rect),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no text run with {needle:?}"))
}

fn center(rect: Rect) -> Point {
    Point::new(rect.x + rect.width * 0.5, rect.y + rect.height * 0.5)
}

#[test]
fn manifest_keeps_the_crate_graph_free_of_runtime_script_and_network() {
    let manifest = include_str!("../Cargo.toml");
    let mut deps = Vec::new();
    let mut in_deps = false;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            in_deps = line.contains("dependencies");
        } else if in_deps && !line.is_empty() && !line.starts_with('#') {
            deps.push(line.split('=').next().unwrap().trim());
        }
    }
    assert_eq!(deps, [
        "makepad-web-dom", "makepad-web-css", "makepad-web-layout", "makepad-web-paint",
        "makepad-web-renderer", "makepad-web-types", "makepad-widgets", "makepad-base64",
    ]);
    for forbidden in ["web-runtime", "web-js", "web-net", "makepad-network", "media-host", "gpu-core"] {
        assert!(!manifest.contains(forbidden), "Cargo.toml names {forbidden}");
    }
    let sources = [
        include_str!("lib.rs"), include_str!("policy.rs"), include_str!("css_sanitize.rs"), include_str!("images.rs"),
        include_str!("sanitize.rs"), include_str!("pipeline.rs"), include_str!("widget.rs"), include_str!("colors.rs"),
    ];
    for source in sources {
        for forbidden in [concat!("std", "::net"), concat!("makepad_web_", "runtime"), concat!("makepad_", "network"), concat!("makepad_web_", "net")] {
            assert!(!source.contains(forbidden), "a source file uses {forbidden}");
        }
    }
}

const HOSTILE: &str = r##"<!doctype html><html><head>
<meta http-equiv="refresh" content="0;url=https://evil.invalid/refresh">
<base href="https://evil.invalid/">
<link rel="stylesheet" href="https://evil.invalid/x.css">
<title>title text</title>
<style>
@import url(https://evil.invalid/import.css);
@font-face { font-family: Evil; src: url(https://evil.invalid/f.woff2); }
@keyframes spin { from { opacity: 0 } to { opacity: 1 } }
.bg { background: url(https://track.invalid/bg.png); color: #123456; }
.pin { position: fixed; top: 0; left: 0; z-index: 2147483647; }
.stick { position: sticky; top: 0; }
.anim { animation: spin 1s infinite; transition: all 1s; }
.hdr { background-color: #e0f0ff; border-collapse: collapse; }
td { padding: 4px; border: 1px solid #888888; }
</style>
<script>alert(1)</script>
</head>
<body onload="alert(2)">
<script src="https://evil.invalid/x.js"></script>
<img src="x" onerror="alert(3)">
<div onclick="alert(4)" class="pin">pinned box</div>
<div class="stick anim bg">stuck box</div>
<svg onload="alert(5)"><script>alert(6)</script></svg>
<iframe src="https://evil.invalid/frame" srcdoc="<script>alert(7)</script>"></iframe>
<form action="https://evil.invalid/post" method="post"><p>form text</p><input name="q" value="v"><button>Go</button></form>
<p><a href="javascript:alert(8)">js link</a> <a href="file:///etc/passwd">file link</a></p>
<img src="https://track.invalid/px.gif" width="1" height="1">
<img src="data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=">
<table class="hdr" cellpadding="4"><tr>
<td bgcolor="#ffcc00"><a href="https://safe.example/full/path?x=1&amp;y=2#frag">safe link</a></td>
<td style="color: #aa0000; background: url(https://track.invalid/cell.png)">red cell</td>
</tr></table>
<p><img src="cid:logo@test" alt="logo"></p>
</body></html>"##;

#[test]
fn hostile_document_keeps_only_static_content() {
    let doc = sanitize(HOSTILE, &inline_logo(), &StaticHtmlPolicy::strict());
    let html = doc.to_html().to_ascii_lowercase();
    for forbidden in [
        "<script", "<svg", "<iframe", "<meta", "<base", "<link", "<title", "<form", "<input", "<button",
        "onload", "onerror", "onclick", "srcdoc", "alert(", "javascript:", "file:", "evil.invalid",
        "track.invalid", "url(", "@import", "@font-face", "@keyframes", "fixed", "sticky", "animation",
        "transition", "svg+xml", "2147483647", "title text",
    ] {
        assert!(!html.contains(forbidden), "{forbidden:?} survived in {html}");
    }
    for kept in [
        "pinned box", "stuck box", "form text", "js link", "file link", "red cell",
        "href=\"https://safe.example/full/path?x=1&amp;y=2#frag\"", "src=\"inline:0\"",
        "position:static", "z-index:1000", "bgcolor=\"#ffcc00\"", "color:#aa0000",
    ] {
        assert!(html.contains(kept), "{kept:?} missing from {html}");
    }
    assert!(doc.blocked_remote_resources >= 4, "blocked {}", doc.blocked_remote_resources);
    assert_eq!(doc.links(), [SAFE_URL]);
    assert!(!doc.truncated);
    let [image] = doc.images() else { panic!("{} pictures", doc.images().len()) };
    assert_eq!((image.width, image.height), (4, 4));
    assert_eq!(&image.rgba[..4], &[200, 30, 40, 255]);
}

#[test]
fn hostile_document_paints_tables_colours_and_its_inline_picture() {
    let mut measurer = FixedTextMeasurer;
    let doc = StaticHtmlDocument::render(HOSTILE, "", &inline_logo(), &StaticHtmlPolicy::strict(), Size::new(640.0, 900.0), &mut measurer);
    let items = &doc.display_list.items;
    assert!(!items.is_empty());
    assert!(items.iter().any(|item| matches!(item, DisplayItem::DrawImage { image: ImageHandle(1), .. })), "no inline picture drawn");
    let fill = |c: Color| items.iter().any(|item| matches!(item, DisplayItem::FillRect { color, .. } if *color == c));
    assert!(fill(Color { r: 0xff, g: 0xcc, b: 0x00, a: 0xff }), "no bgcolor cell");
    assert!(fill(Color { r: 0xe0, g: 0xf0, b: 0xff, a: 0xff }), "no styled table background");
    // The table collapses its borders: the cell grid is drawn as edge runs of the cells' colour.
    let grey = Color { r: 0x88, g: 0x88, b: 0x88, a: 0xff };
    let edge = |item: &DisplayItem| match item {
        DisplayItem::FillRect { color, .. } => *color == grey,
        DisplayItem::Border(border) => border.colors.contains(&grey),
        _ => false,
    };
    assert!(items.iter().any(edge), "no cell borders");
    let red = items.iter().filter_map(|item| doc.display_list.text_run_of(item)).find(|run| run.text.contains("red"));
    assert_eq!(red.map(|run| run.color), Some(Color { r: 0xaa, g: 0, b: 0, a: 0xff }));
    assert!(doc.blocked_remote_resources() >= 4);

    let safe = center(run_rect(&doc, "safe"));
    assert_eq!(doc.link_at(safe), Some(SAFE_URL));
    assert_eq!(doc.hover_at(safe), (Some(SAFE_URL), CursorKind::Pointer));
    for dead in ["js link", "file link"] {
        let at = center(run_rect(&doc, dead));
        assert_eq!(doc.hover_at(at), (None, CursorKind::Text), "{dead}");
    }
}

#[test]
fn only_web_and_mail_links_survive() {
    for bad in [
        "javascript:alert(1)", " JavaScript:alert(1)", "java\tscript:alert(1)", "vbscript:x", "file:///etc/passwd",
        "data:text/html,<b>", "blob:https://a.example/1", "//evil.example/x", "/relative", "relative.html",
        "https://user@evil.example/", "https://good.example\\@evil.example/", "https://", "http:///x",
        "https://a.example/\u{202e}fdp.exe", "https://a.example/\u{200b}", "mailto:", "ftp://a.example/",
    ] {
        assert_eq!(safe_href(bad), None, "{bad:?}");
    }
    assert_eq!(safe_href(SAFE_URL).as_deref(), Some(SAFE_URL));
    assert_eq!(safe_href(" http://a.example:8080/x y ").as_deref(), Some("http://a.example:8080/x%20y"));
    assert_eq!(safe_href("mailto:someone@example.com?subject=Hi").as_deref(), Some("mailto:someone@example.com?subject=Hi"));
}

#[test]
fn style_sheets_lose_every_fetch_animation_and_overlay() {
    let mut blocked = 0;
    let css = sanitize_stylesheet(r#"
        @import "https://evil.invalid/a.css";
        @font-face { font-family: X; src: url(https://evil.invalid/x.woff); }
        @-webkit-keyframes k { to { color: red } }
        @property --x { syntax: '<length>'; inherits: false; initial-value: 0px; }
        @page { margin: 0 } @namespace svg url(http://www.w3.org/2000/svg);
        @layer base { p { color: red } } @counter-style c { system: cyclic; symbols: x; }
        @media (max-width: 600px) { .m { color: #010203; background: image-set("https://evil.invalid/a.png" 1x); } }
        .a { color: #0a0b0c; background: u\72l(https://evil.invalid/esc.png); }
        .b { width: expression(alert(1)); behavior: url(x.htc); -moz-binding: url(x.xml#b); }
        .c { position: fixed; z-index: -99999; font-size: 9999px; filter: blur(2px); cursor: none;
             pointer-events: none; clip-path: circle(); -webkit-mask-image: none; will-change: top;
             backdrop-filter: blur(1px); transition-duration: 1s; animation-name: k; }
        .d { position: -webkit-sticky !important; font-size: 3em; font: 900px serif; }
        .e { background: cross-fade(a, b); content: element(#x); }
    "#, &mut blocked);
    for forbidden in [
        "@import", "@font-face", "keyframes", "@property", "@page", "@namespace", "@layer", "@counter-style",
        "url(", "\\72", "image-set", "expression", "behavior", "binding", "fixed", "sticky", "filter",
        "cursor", "pointer-events", "clip-path", "mask", "will-change", "transition", "animation",
        "cross-fade", "element(", "900px", "evil.invalid",
    ] {
        assert!(!css.contains(forbidden), "{forbidden:?} survived in {css}");
    }
    for kept in [
        "@media (max-width: 600px)", ".m{color:#010203}", ".a{color:#0a0b0c}",
        "position:static", "z-index:-1000", "font-size:160px", "position:static !important", "font-size:3em",
    ] {
        assert!(css.contains(kept), "{kept:?} missing from {css}");
    }
    assert!(blocked >= 5, "blocked {blocked}");

    let mut blocked = 0;
    assert_eq!(sanitize_declarations("color: red; background-image: url('https://t.invalid/p'); margin: 2px", &mut blocked), "color:red;margin:2px");
    assert_eq!(blocked, 1);
}

#[test]
fn stylesheet_boundaries_skip_quoted_delimiters_and_roll_back_empty_rules() {
    let mut blocked = 0;
    let css = sanitize_stylesheet(r#"
        @media print {
            .empty { cursor: auto }
            @supports (display:grid) {
                .drop { animation: x }
                .a { Co/**/lor: ReD !IMPORTANT; content: "x/*keep*/"; width:calc(10px + 1px) }
            }
        }
        @font-face { src:u\72 l(//example.invalid/a) }
        .x { content:"}"; & .drop { color:cyan } padding:2px; background:u\72 l(foo) }
        @import "x.css"
    "#, &mut blocked);
    assert_eq!(css, concat!(
        "@media print{@supports (display:grid){",
        ".a{color:ReD !important;content:\"x/*keep*/\";width:calc(10px + 1px)}\n}\n}\n",
        ".x{padding:2px}\n",
    ));
    assert_eq!(blocked, 3);
    let declarations = r#"x:a\;b; content:'/*ok*/'; color:teal; position:sticky; z-index:2000; /*cut"#;
    assert_eq!(sanitize_declarations(declarations, &mut blocked),
        "content:'/*ok*/';color:teal;position:static;z-index:1000");
    assert_eq!(blocked, 3);
}

#[test]
fn deep_and_oversized_documents_stay_bounded() {
    let policy = StaticHtmlPolicy::strict();
    let mut measurer = FixedTextMeasurer;

    for levels in [500, 2000] {
        let html = format!("{}deep text{}", "<div>".repeat(levels), "</div>".repeat(levels));
        let doc = StaticHtmlDocument::render(&html, "", &InlineResources::new(), &policy, Size::new(400.0, 300.0), &mut measurer);
        assert!(doc.prepared.doc().depth() <= policy.max_dom_depth, "{levels} levels kept {}", doc.prepared.doc().depth());
        assert!(doc.prepared.doc().to_html().contains("deep text"));
        run_rect(&doc, "deep");
    }

    let huge = format!("<p>{}</p>", "x".repeat(policy.max_html_bytes + 4096));
    let doc = sanitize(&huge, &InlineResources::new(), &policy);
    assert!(doc.truncated);
    assert!(doc.to_html().len() <= policy.max_html_bytes + 64);

    // Sixteen bytes a rule, so the bound falls between two rules.
    let css = format!("<style>{}</style><p class=ab>styled</p>", ".ab{color:#123}\n".repeat(policy.max_css_bytes / 16 + 500));
    let doc = sanitize(&css, &InlineResources::new(), &policy);
    assert!(doc.truncated);
    assert_eq!(doc.css().len(), policy.max_css_bytes);
    assert!(doc.css().starts_with(".ab{color:#123}\n"));

    let small = StaticHtmlPolicy { max_dom_nodes: 300, ..StaticHtmlPolicy::strict() };
    let doc = sanitize(&"<p>row</p>".repeat(5000), &InlineResources::new(), &small);
    assert!(doc.truncated);
    assert!(doc.node_count() <= small.max_dom_nodes);
}

#[test]
fn kept_tree_preserves_text_order_and_counts_each_removed_element_once() {
    use crate::sanitize::bounded;
    assert_eq!(bounded("aéz", 2), ("a", true));
    assert_eq!(bounded("aéz", 4), ("aéz", false));
    let html = r#"<html lang="fr"><head><meta http-equiv="refresh" content="url=https://a.invalid"></head>
        <body><p title="A&amp;B">a<x-box src="//b.invalid" href="HTTP://c.invalid">b</x-box>c</p>"#;
    let doc = sanitize(html, &InlineResources::new(), &StaticHtmlPolicy::strict());
    assert_eq!(doc.blocked_remote_resources, 2);
    let text = doc.to_html();
    assert!(text.contains(r#"<html lang="fr">"#));
    assert!(text.contains(r#"<p title="A&amp;B">abc</p>"#));
}

#[test]
fn pictures_stay_inside_their_caps() {
    let tight = StaticHtmlPolicy { max_image_dim: 2, ..StaticHtmlPolicy::strict() };
    let doc = sanitize("<img src=\"cid:logo@test\">", &inline_logo(), &tight);
    assert!(doc.images().is_empty(), "a picture over the size cap was decoded");

    let mut parts = inline_logo();
    parts.insert_cid(" logo@test ", vec![1u8, 2, 3]);
    assert_eq!(parts.len(), 1);
    assert_eq!(parts.get_cid("%3Clogo%40test%3E"), Some(&[1, 2, 3][..]));
    assert_eq!(parts.get_cid("LOGO@test"), None);
    parts.insert_cid("a\u{fffd}b%xx", vec![7]);
    assert_eq!(parts.get_cid("a%FFb%xx"), Some(&[7][..]));
    let spaced = format!("data:image/png;base64, {}\n{}", &LOGO_PNG[..8], &LOGO_PNG[8..]);
    assert_eq!(crate::images::data_url_bytes(&spaced, 1024), Some(logo()));
    let data = format!("data:image/png;base64,{LOGO_PNG}");
    let few = StaticHtmlPolicy { max_inline_images: 2, ..StaticHtmlPolicy::strict() };
    let doc = sanitize(&format!("<img src=\"{data}\">").repeat(5), &InlineResources::new(), &few);
    assert_eq!(doc.images().len(), 2);

    let doc = sanitize("<img src=\"cid:missing@test\"><img src=\"data:image/png;base64,AAAA\">", &inline_logo(), &StaticHtmlPolicy::strict());
    assert!(doc.images().is_empty());
    assert_eq!(doc.blocked_remote_resources, 2);
}

#[test]
fn selection_copies_the_text_it_covers() {
    let mut measurer = FixedTextMeasurer;
    let mut doc = StaticHtmlDocument::render("<p>alpha beta gamma</p><p>delta</p>", "", &InlineResources::new(),
        &StaticHtmlPolicy::strict(), Size::new(600.0, 400.0), &mut measurer);
    let (start, end) = doc.whole_text().unwrap();
    assert_eq!(doc.selected_text(start, end), "alpha beta gamma\ndelta");
    let beta = doc.text_position(center(run_rect(&doc, "beta")), &mut measurer).unwrap();
    let (a, b) = doc.word_at(beta);
    assert_eq!(doc.selected_text(a, b), "beta");
    doc.set_selection(Some((a, b)), &mut measurer);
    let list = doc.repaint();
    assert!(list.items.len() > doc.display_list.items.len(), "no selection painted");
}

#[test]
fn scrolling_is_held_inside_the_document() {
    let mut measurer = FixedTextMeasurer;
    let html = "<p>line</p>".repeat(200);
    let mut doc = StaticHtmlDocument::render(&html, "", &InlineResources::new(), &StaticHtmlPolicy::strict(), Size::new(300.0, 200.0), &mut measurer);
    let max = doc.max_scroll();
    assert!(max.y > 1000.0, "content {:?}", doc.content_size());
    let mut list = doc.display_list.clone();
    assert_eq!(doc.scroll_to(&mut list, Point::new(0.0, 1.0e9)), Point::new(0.0, max.y));
    assert_eq!(doc.scroll_to(&mut list, Point::new(-5.0, -5.0)), Point::new(0.0, 0.0));
}

const DARK: ColorSchemeMode = ColorSchemeMode::AutoDark {
    surface: [0x1b, 0x1f, 0x26], text: [0xe6, 0xed, 0xf3], accent: [0x58, 0xa6, 0xff],
};

fn themed(html: &str, color_scheme: ColorSchemeMode) -> StaticHtmlDocument {
    let policy = StaticHtmlPolicy { color_scheme, ..StaticHtmlPolicy::strict() };
    StaticHtmlDocument::render(html, "html{background:white;color:#1a1a1a}body{margin:0}", &inline_logo(),
        &policy, Size::new(560.0, 360.0), &mut FixedTextMeasurer)
}

fn ink(doc: &StaticHtmlDocument, word: &str) -> Color {
    let list = &doc.display_list;
    list.items.iter().filter_map(|item| list.text_run_of(item)).find(|run| run.text.contains(word))
        .unwrap_or_else(|| panic!("missing {word}")).color
}

#[test]
fn dark_paper_preserves_brand_colours_nested_labels_and_inline_pixels() {
    use crate::colors::luminance;
    let html = r##"<body bgcolor="#ffffff"><table width="100%" bgcolor="#e7f3ff" style="border:1px solid #dadde1">
        <tr><td style="padding:12px;color:#1c1e21"><img src="cid:logo@test"> Notification
        <p style="color:#65676b">Details</p><a style="color:#1877f2" href="https://example.org">Preferences</a></td></tr>
        <tr><td bgcolor="#1877f2"><a style="color:white" href="https://example.org"><b>View</b></a></td></tr>
        </table></body>"##;
    let original = themed(html, StaticHtmlPolicy::strict().color_scheme);
    let dark = themed(html, DARK);
    assert_eq!(original.display_list.background, Color::WHITE);
    assert_eq!(ink(&original, "Notification"), Color::rgb(28, 30, 33));
    assert_eq!(dark.display_list.background, Color::rgb(27, 31, 38));
    let items = &dark.display_list.items;
    let blue = Color::rgb(24, 119, 242);
    let card = items.iter().find_map(|item| match item {
        DisplayItem::FillRect { color, .. } if color.b.saturating_sub(color.r) > 10 && luminance(*color) < 0.06 => Some(*color),
        _ => None,
    }).expect("blue tint on dark card");
    let contrast = |word| (luminance(ink(&dark, word)) + 0.05) / (luminance(card) + 0.05);
    assert!(contrast("Notification") >= 7.0 && contrast("Details") >= 4.5);
    assert!(contrast("Notification") > contrast("Details") && ink(&dark, "Notification") != Color::WHITE);
    let link = ink(&dark, "Preferences");
    assert!(link.b > link.g && link.g > link.r && contrast("Preferences") >= 4.5);
    assert!(items.iter().any(|item| matches!(item, DisplayItem::FillRect { color, .. } if *color == blue)));
    assert_eq!(ink(&dark, "View"), Color::WHITE);
    assert!(items.iter().any(|item| matches!(item, DisplayItem::Border(b)
        if b.colors.iter().all(|c| luminance(*c) > luminance(card) && luminance(*c) < 0.1))));
    assert!(items.iter().any(|item| matches!(item, DisplayItem::DrawImage { image: ImageHandle(1), .. })));
    assert_eq!(dark.prepared.doc().images()[0].rgba, original.prepared.doc().images()[0].rgba);
    assert_eq!(dark.prepared.doc().images()[0].rgba[..], [200, 30, 40, 255].repeat(16));
    assert_eq!(dark.repaint().background, dark.display_list.background);
}

#[test]
fn author_dark_canvas_and_media_preference_take_priority() {
    for html in [
        "<body style='background:#121212;color:#eee'>Native</body>",
        "<div><table style='background:#121212;color:#eee'><tr><td>Native</td></tr></table></div>",
        "<style>@media (prefers-color-scheme: dark) {body{background:#121212;color:#eee}}</style>Native",
    ] {
        let doc = themed(html, DARK);
        assert_eq!(doc.display_list.background, Color::rgb(18, 18, 18));
        assert_eq!(ink(&doc, "Native"), Color::rgb(238, 238, 238));
    }
    let html = "<style>@media (prefers-color-scheme: dark){html{background:black;color:white}}</style>Default";
    assert_eq!(ink(&themed(html, ColorSchemeMode::Original), "Default"), Color::rgb(26, 26, 26));
    assert_eq!(ink(&themed(html, DARK), "Default"), Color::WHITE);
    let navy = themed("<body style='background:#12182a;color:#a7c7ff'><div style='background:#fff;color:#123'>Badge</div></body>", DARK);
    assert_eq!(navy.display_list.background, Color::rgb(18, 24, 42));
    assert_eq!(ink(&navy, "Badge"), Color::rgb(17, 34, 51));
}

#[test]
fn a_button_is_not_the_canvas_and_transparent_paper_has_contrast() {
    let html = "<table><tr><td style='background:#1877f2;color:white'>Continue</td></tr></table>";
    let policy = StaticHtmlPolicy { color_scheme: DARK, ..StaticHtmlPolicy::strict() };
    let doc = StaticHtmlDocument::render(html, "", &InlineResources::new(), &policy, Size::new(300., 200.), &mut FixedTextMeasurer);
    assert_eq!(doc.display_list.background, Color::rgb(27, 31, 38));
    assert_eq!(ink(&doc, "Continue"), Color::WHITE);
    let doc = themed("<div style='background:#f0f2f5'><span style='color:#999'>Muted</span>
        <span style='color:#c00'>Error</span><span style='color:#080'>Success</span></div>", DARK);
    let muted = ink(&doc, "Muted");
    let panel = doc.tree.nodes.iter().map(|n| n.style.box_style.paint.background_color)
        .find(|c| c.a == 255 && *c != doc.display_list.background).unwrap();
    assert!((crate::colors::luminance(muted) + 0.05) / (crate::colors::luminance(panel) + 0.05) >= 4.5);
    let (red, green) = (ink(&doc, "Error"), ink(&doc, "Success"));
    assert!(red.r > red.g && green.g > green.r);
}

#[test]
fn light_gradients_shadows_and_rules_do_not_leave_bright_strips() {
    use crate::colors::luminance;
    let doc = themed("<div style='color:#1b2635;background:linear-gradient(white,#f0f2f5);box-shadow:0 2px 6px #eee'>News</div>
        <hr style='border:1px solid #ccc'><svg><path stroke='white'/></svg>", DARK);
    let body = ink(&doc, "News");
    assert!(body.r > 170 && body.b.abs_diff(body.r) < 48, "charcoal body turned into an accent: {body:?}");
    let items = &doc.display_list.items;
    assert!(items.iter().any(|item| matches!(item, DisplayItem::FillGradient(g)
        if g.fill.stops.iter().all(|stop| luminance(stop.color) < 0.1))));
    assert!(items.iter().any(|item| matches!(item, DisplayItem::BoxShadow(s) if luminance(s.color) < 0.1)));
    assert!(items.iter().any(|item| matches!(item, DisplayItem::Border(b) if luminance(b.colors[0]) < 0.1)));
    assert!(!doc.prepared.doc().to_html().contains("<svg"));
}

#[test]
fn pending_document_reserves_space_without_drawing_a_surface() {
    use makepad_widgets::makepad_draw::cx_draw::CxDraw;
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
    use makepad_widgets::*;
    on_test_cx(|| {
        let mut cx = checkout_test_cx(|vm| {
            makepad_widgets::script_mod(vm);
            makepad_web_renderer::script_mod(vm);
            crate::script_mod(vm);
        });
        let mut view = cx.with_vm(crate::StaticHtmlView::script_new_with_default);
        let pass = DrawPass::new(&mut cx);
        let size = dvec2(320., 120.);
        pass.set_size(&mut cx, size);
        let mut draws = DrawList2d::new(&mut cx);
        for html in ["first", "replacement"] {
            view.set_document(&mut cx, html, "", &InlineResources::new(), &StaticHtmlPolicy::strict());
            {
                let event = DrawEvent::default();
                let mut draw = CxDraw::new(&mut cx, &event);
                let mut cx2d = Cx2d::new(&mut draw);
                cx2d.begin_pass(&pass, Some(1.));
                draws.begin_always(&mut cx2d);
                cx2d.begin_root_turtle(size, Layout::flow_down());
                assert!(view.draw_walk(&mut cx2d, &mut Scope::empty(), Walk::fixed(320., 100.)).is_ok());
                assert_eq!(cx2d.walk_turtle(Walk::fixed(1., 1.)).pos.y, 100.);
                cx2d.end_pass_sized_turtle();
                draws.end(&mut cx2d);
                cx2d.end_pass(&pass);
            }
            assert!(view.document().is_none());
            assert_eq!(view.area().draw_list_id(), Some(draws.id()), "the first frame needs a redraw target");
            assert_eq!(cx.draw_lists[draws.id()].draw_items.len(), 0, "a pending surface emitted a draw");
        }
    });
}
