#![forbid(unsafe_code)]

//! The CSS conformance runner end to end: the software rasterizer and its
//! diffs, the WPT test formats, CSSOM under a stressed collector, the
//! file transport's containment, discovery, the scoreboard, and the
//! built-in corpus.
use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, Url};
use makepad_web_paint::{
    ahem_glyph_shape, diff_framebuffers, encode_ppm, is_ahem_font, parse_fuzzy_meta, rasterize_display_list, render_diff_image,
    AhemGlyphShape, AhemTextMeasurer, FuzzyRange, FuzzySpec, PixelDiff, RgbaFramebuffer, SoftwareResources,
};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{
    BorderData, BorderRadii, BorderStyle, ClipShape, Color, DisplayItem, DisplayList, EdgeSizes, FillGradientData, FilterOp, FontSpec,
    GradientFill, GradientKind, GradientStop, PageCommand, PageEvent, Point, Rect, Size, TextDecoration, TextMeasurer, WebInputEvent,
};
use makepad_web_wpt::{
    builtin_corpus, case_for, compare_reports, discover_wpt_dir, parse_metadata, run_wpt_cases, wpt_root_from_env, WptCase,
    WptCaseResult, WptFsTransport, WptOutcome, WptReport, WptRunConfig, WptSubtestResult, WptTestKind,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Passes of the built-in corpus (Wave 4: every case). Raise it as waves
/// land; a run below it is a regression.
const BASELINE_FLOOR: usize = 632;

const GREEN: Color = Color::rgb(0, 128, 0);

fn raster(w: f32, h: f32, items: Vec<DisplayItem>) -> RgbaFramebuffer {
    let list = DisplayList { items, ..DisplayList::new(Size::new(w, h), Size::ZERO, Color::WHITE) };
    rasterize_display_list(&list, &SoftwareResources::default())
}

fn fill(x: f32, y: f32, w: f32, h: f32, color: Color, radius: f32) -> DisplayItem {
    DisplayItem::FillRect { rect: Rect::new(x, y, w, h), color, radii: BorderRadii::all(radius) }
}

#[test]
fn software_rasterizer_solid_rounded_clipped_and_group_opacity() {
    let red = Color::rgb(255, 0, 0);
    let blue = Color::rgb(0, 0, 255);
    let items = vec![
        fill(10.0, 10.0, 20.0, 20.0, red, 0.0),
        DisplayItem::PushClip { rect: Rect::new(50.0, 0.0, 50.0, 50.0), radii: BorderRadii::ZERO },
        fill(40.0, 0.0, 40.0, 40.0, blue, 0.0),
        DisplayItem::PopClip,
        fill(0.0, 60.0, 40.0, 40.0, GREEN, 20.0),
        DisplayItem::PushOpacity(0.5),
        fill(60.0, 60.0, 20.0, 20.0, red, 0.0),
        fill(70.0, 70.0, 20.0, 20.0, red, 0.0),
        DisplayItem::PopOpacity,
    ];
    let fb = raster(100.0, 100.0, items.clone());
    assert_eq!(fb.pixel(15, 15), red, "solid fill");
    assert_eq!(fb.pixel(45, 10), Color::WHITE, "clipped away");
    assert_eq!(fb.pixel(55, 10), blue, "inside the clip");
    assert_eq!(fb.pixel(80, 10), Color::WHITE, "the fill ends at 80");
    assert_eq!(fb.pixel(0, 60), Color::WHITE, "rounded corner left out");
    assert_eq!(fb.pixel(20, 80), GREEN, "rounded rect inside");
    assert_eq!(fb.pixel(75, 75), Color::rgb(255, 128, 128), "the group's overlap blends once, not twice");
    assert_eq!(fb.pixel(65, 65), Color::rgb(255, 128, 128), "half-transparent red over white");

    let mut more = items;
    more.push(fill(0.0, 0.0, 2.0, 3.0, Color::BLACK, 0.0));
    let diff = diff_framebuffers(&fb, &raster(100.0, 100.0, more));
    assert_eq!(diff.diff_pixels, 6);
    assert_eq!(diff.max_channel_delta, 255);
    assert_eq!(diff.diff_bbox, Some([0, 0, 1, 2]));
    assert_eq!(diff_framebuffers(&fb, &fb).diff_pixels, 0);
}

#[test]
fn software_rasterizer_borders_miter_gradient_and_transform() {
    let clear = Color::TRANSPARENT;
    let triangle = raster(100.0, 100.0, vec![DisplayItem::from(BorderData {
        rect: Rect::new(0.0, 0.0, 100.0, 100.0),
        widths: EdgeSizes::all(50.0),
        colors: [GREEN, clear, clear, clear],
        styles: [BorderStyle::Solid; 4],
        radii: BorderRadii::ZERO,
    })]);
    assert_eq!(triangle.pixel(50, 10), GREEN, "top triangle");
    assert_eq!(triangle.pixel(20, 10), GREEN, "above the left miter");
    assert_eq!(triangle.pixel(10, 20), Color::WHITE, "below the left miter");
    assert_eq!(triangle.pixel(88, 10), GREEN, "left of the right miter");
    assert_eq!(triangle.pixel(90, 20), Color::WHITE, "right of the right miter");
    assert_eq!(triangle.pixel(50, 60), Color::WHITE, "bottom half");

    let gradient = raster(100.0, 10.0, vec![DisplayItem::from(FillGradientData {
        rect: Rect::new(0.0, 0.0, 100.0, 10.0),
        radii: BorderRadii::ZERO,
        tile: Rect::new(0.0, 0.0, 100.0, 10.0),
        pitch: Size::new(0.0, 0.0),
        fill: GradientFill {
            kind: GradientKind::Linear { angle_deg: 90.0 },
            stops: vec![GradientStop { offset: 0.0, color: Color::rgb(255, 0, 0) }, GradientStop { offset: 1.0, color: Color::rgb(0, 0, 255) }],
            repeating: false,
        },
    })]);
    let (left, mid, right) = (gradient.pixel(0, 5), gradient.pixel(50, 5), gradient.pixel(99, 5));
    assert!(left.r > 245 && left.b < 10, "red at the left: {left:?}");
    assert!(right.b > 245 && right.r < 10, "blue at the right: {right:?}");
    assert!(mid.r.abs_diff(128) < 8 && mid.b.abs_diff(128) < 8, "half way: {mid:?}");
    assert!(gradient.pixel(25, 5).r > gradient.pixel(75, 5).r, "red falls off along x");

    let moved = raster(100.0, 100.0, vec![
        DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, 30.0, 40.0]),
        fill(0.0, 0.0, 10.0, 10.0, GREEN, 0.0),
        DisplayItem::PopTransform,
        // A quarter turn: (x, y) -> (100 - y, x).
        DisplayItem::PushTransform([0.0, 1.0, -1.0, 0.0, 100.0, 0.0]),
        fill(0.0, 0.0, 20.0, 10.0, GREEN, 0.0),
        DisplayItem::PopTransform,
        DisplayItem::PushTransform([2.0, 0.0, 0.0, 2.0, 0.0, 60.0]),
        fill(0.0, 0.0, 5.0, 5.0, GREEN, 0.0),
        DisplayItem::PushClip { rect: Rect::new(10.0, 0.0, 5.0, 5.0), radii: BorderRadii::ZERO },
        fill(0.0, 0.0, 40.0, 40.0, GREEN, 0.0),
        DisplayItem::PopClip,
        DisplayItem::PopTransform,
    ]);
    assert_eq!(moved.pixel(35, 45), GREEN, "translated");
    assert_eq!(moved.pixel(25, 45), Color::WHITE, "not at the origin any more");
    assert_eq!(moved.pixel(95, 15), GREEN, "rotated");
    assert_eq!(moved.pixel(85, 5), Color::WHITE, "rotated: outside");
    assert_eq!(moved.pixel(9, 69), GREEN, "scaled 2x");
    assert_eq!(moved.pixel(11, 71), Color::WHITE, "scaled: outside");
    assert_eq!(moved.pixel(25, 65), GREEN, "transformed clip: inside");
    assert_eq!(moved.pixel(35, 65), Color::WHITE, "transformed clip: outside");
}

#[test]
fn max_state_depth_does_not_corrupt_raster_state() {
    let mut items = Vec::new();
    for _ in 0..140 {
        items.push(DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]));
        items.push(DisplayItem::PushClip { rect: Rect::new(0.0, 0.0, 100.0, 100.0), radii: BorderRadii::ZERO });
    }
    for _ in 0..140 {
        items.push(DisplayItem::PopClip);
        items.push(DisplayItem::PopTransform);
    }
    items.push(fill(0.0, 0.0, 20.0, 20.0, GREEN, 0.0));
    let fb = raster(100.0, 100.0, items);
    assert_eq!(fb.pixel(10, 10), GREEN, "pushes past the depth limit pop back to the base state");
}

#[test]
fn ahem_metrics_and_glyph_shapes_exact() {
    let font = FontSpec { families: FontSpec::families_from_strs(&["AHEM"]), size_px: 20.0, ..FontSpec::default() };
    assert!(is_ahem_font(&font));
    assert!(!is_ahem_font(&FontSpec::default()));
    let mut m = AhemTextMeasurer;
    let metrics = m.font_metrics(&font);
    assert_eq!((metrics.ascent, metrics.descent, metrics.line_height), (16.0, 4.0, 20.0));
    assert_eq!(m.measure_width(&font, "XpÉ "), 80.0);
    assert_eq!(ahem_glyph_shape('X'), AhemGlyphShape::FullSquare);
    assert_eq!(ahem_glyph_shape('É'), AhemGlyphShape::AscenderBar);
    assert_eq!(ahem_glyph_shape('p'), AhemGlyphShape::DescenderBar);
    assert_eq!(ahem_glyph_shape(' '), AhemGlyphShape::Blank);

    let mut list = DisplayList::new(Size::new(100.0, 20.0), Size::ZERO, Color::WHITE);
    list.push_text_run(Point::ZERO, 100.0, "XÉxp ", &font, Color::BLACK, TextDecoration::default());
    let fb = rasterize_display_list(&list, &SoftwareResources::default());
    let column = |x: u32| (0..20).map(|y| fb.pixel(x, y) == Color::BLACK).collect::<Vec<_>>();
    let rows = |from: usize, to: usize| (0..20).map(|y| (from..to).contains(&y)).collect::<Vec<_>>();
    assert_eq!(column(10), rows(0, 20), "X fills the em square");
    assert_eq!(column(30), rows(0, 16), "É fills the ascent");
    // Official WPT `fonts/Ahem.ttf` `glyf` bbox for `x` (U+0078) is (0, -200, 1000, 800),
    // a full 1em x 1em square identical to `X`; only `É` (U+00C9) is (0, 0, 1000, 800).
    assert_eq!(column(50), rows(0, 20), "x fills the em square");
    assert_eq!(column(70), rows(16, 20), "p fills the descent");
    assert_eq!(column(90), rows(0, 0), "a space draws nothing");
}

#[test]
fn fuzzy_meta_parser_and_matcher() {
    let diff = |max: u8, pixels: u32| PixelDiff { max_channel_delta: max, diff_pixels: pixels, ..PixelDiff::default() };
    assert!(FuzzySpec::EXACT.matches(&diff(0, 0)));
    assert!(!FuzzySpec::EXACT.matches(&diff(1, 1)));

    let short = parse_fuzzy_meta("0-2;0-50").expect("positional ranges");
    assert_eq!(short.ref_href, None);
    assert_eq!(short.spec.max_difference, FuzzyRange { min: 0, max: 2 });
    assert!(short.spec.matches(&diff(2, 50)));
    assert!(!short.spec.matches(&diff(3, 50)));
    assert!(!short.spec.matches(&diff(2, 51)));

    let keyed = parse_fuzzy_meta("maxDifference=0-3; totalPixels=10-100").expect("keyed ranges").spec;
    assert_eq!(keyed.total_pixels, FuzzyRange { min: 10, max: 100 });
    assert!(keyed.matches(&diff(3, 10)));
    assert!(!keyed.matches(&diff(3, 9)), "below the minimum pixel count");

    let single = parse_fuzzy_meta("maxDifference=2; totalPixels=4").expect("single values").spec;
    assert_eq!(single.max_difference, FuzzyRange { min: 2, max: 2 });
    assert!(single.matches(&diff(2, 4)));
    assert!(!single.matches(&diff(1, 4)));

    let named = parse_fuzzy_meta("ref.html:0-1;0-5").expect("a per-reference rule");
    assert_eq!(named.ref_href.as_deref(), Some("ref.html"));
    assert_eq!(named.spec.total_pixels, FuzzyRange { min: 0, max: 5 });

    let meta = parse_metadata("<meta name=fuzzy content='ref.html:0-1;0-5'><meta name=fuzzy content='0-9;0-99'>");
    assert_eq!(meta.fuzzy_for("ref.html").total_pixels.max, 5);
    assert_eq!(meta.fuzzy_for("other.html").total_pixels.max, 99);
}

const HEAD: &str = "<!DOCTYPE html><style>body { margin: 0 }</style>\n";
const HARNESS: &str = "<script src=/resources/testharness.js></script><script src=/resources/testharnessreport.js></script>\n";

/// Cases and files for pages given as `(path, html)`; pages that are no
/// test are served only.
fn pages(list: &[(&str, String)]) -> (Vec<WptCase>, Arc<HashMap<String, (Vec<u8>, &'static str)>>) {
    let mut files = HashMap::new();
    let mut cases = Vec::new();
    for (path, html) in list {
        if !path.contains("ref") {
            cases.extend(case_for(path, &parse_metadata(html)));
        }
        files.insert(path.to_string(), (html.clone().into_bytes(), "text/html"));
    }
    (cases, Arc::new(files))
}

fn result<'a>(report: &'a WptReport, id: &str) -> &'a WptCaseResult {
    report.results.iter().find(|r| r.id == id).unwrap_or_else(|| panic!("no result for {id}"))
}

fn config() -> WptRunConfig {
    WptRunConfig { threads: 2, ..WptRunConfig::default() }
}

#[test]
fn reftest_match_mismatch_and_reftest_wait() {
    let green = "<div style='width:100px;height:100px;background:green'></div>";
    let matching = |link: &str, body: &str| format!("{HEAD}<link rel={link} href=ref.html>{body}");
    let (cases, files) = pages(&[
        ("t/ref.html", format!("{HEAD}{green}")),
        ("t/match.html", matching("match", "<div style='width:50px;height:100px;border-right:50px solid green;background:green'></div>")),
        ("t/wrong.html", matching("match", "<div style='margin-left:10px;width:100px;height:100px;background:green'></div>")),
        ("t/mismatch-pass.html", matching("mismatch", "<div style='width:100px;height:100px;background:red'></div>")),
        ("t/mismatch-fail.html", matching("mismatch", green)),
        ("t/wait.html", format!(
            "<!DOCTYPE html><html class=reftest-wait><style>body {{ margin: 0 }}</style><link rel=match href=ref.html>\
             <div id=b style='width:100px;height:100px;background:red'></div>\
             <script>requestAnimationFrame(function () {{ document.getElementById('b').style.background = 'green'; \
             requestAnimationFrame(function () {{ document.documentElement.classList.remove('reftest-wait'); }}); }});</script>"
        )),
    ]);
    assert_eq!(cases.len(), 5);
    assert!(cases.iter().all(|c| c.kind == WptTestKind::Reftest));
    let report = run_wpt_cases(&cases, files, &config());
    assert_eq!(result(&report, "t/match").outcome, WptOutcome::Pass, "{}", result(&report, "t/match").detail);
    let wrong = result(&report, "t/wrong");
    assert_eq!(wrong.outcome, WptOutcome::Fail);
    let d = wrong.diff.expect("a failing reftest reports its diff");
    assert_eq!(d.diff_pixels, 2000, "a 10 px strip on each side");
    assert_eq!(d.diff_bbox, Some([0, 0, 109, 99]));
    assert_eq!(result(&report, "t/mismatch-pass").outcome, WptOutcome::Pass);
    assert_eq!(result(&report, "t/mismatch-fail").outcome, WptOutcome::Fail);
    let wait = result(&report, "t/wait");
    assert_eq!(wait.outcome, WptOutcome::Pass, "the snapshot waits for reftest-wait: {}", wait.detail);
}

#[test]
fn check_layout_th_geometry_and_ahem_sync_layout() {
    let page = format!(
        "{HEAD}{HARNESS}<script src=/resources/check-layout-th.js></script>
<div id=target style='font:20px/1 Ahem'>
  <div style='position:relative;margin:10px 0 0 20px;padding:5px;border:3px solid black;width:200px;height:100px'
       data-offset-x=20 data-offset-y=10 data-expected-width=216 data-expected-height=116 data-expected-client-width=210>
    <div style='position:absolute;left:7px;top:9px;width:10px;height:10px;border-left:4px solid;border-top:2px solid'
         data-offset-x=7 data-offset-y=9 data-total-x=11 data-total-y=11 data-expected-width=14></div>
  </div>
  <div style='display:inline-block' data-offset-x=0 data-offset-y=126 data-expected-width=60 data-expected-height=20>XXX</div>
</div>
<script>checkLayout('#target')</script>"
    );
    // data-total-x/y are offsetLeft + clientLeft and offsetTop + clientTop,
    // as upstream check-layout-th.js reads them: 7 + 4 and 9 + 2.
    let borders = format!(
        "{HEAD}{HARNESS}<div style='position:relative'><div id=b style='position:absolute;left:7px;top:9px;width:10px;height:10px;border-left:4px solid;border-top:2px solid'></div></div>
<script>test(function () {{ var b = document.getElementById('b'); assert_true(b.clientLeft === 4 && b.clientTop === 2, b.clientLeft + ' ' + b.clientTop); }}, 'border widths');</script>"
    );
    let (cases, files) = pages(&[("t/layout.html", page), ("t/borders.html", borders)]);
    assert_eq!(cases.iter().find(|c| c.id == "t/layout").unwrap().kind, WptTestKind::CheckLayout);
    let report = run_wpt_cases(&cases, files, &config());
    let r = result(&report, "t/layout");
    assert_eq!(r.outcome, WptOutcome::Pass, "{}", r.detail);
    assert_eq!(r.subtests.len(), 1);
    let b = result(&report, "t/borders");
    assert_eq!(b.outcome, WptOutcome::Pass, "clientLeft === 4 && clientTop === 2: {}", b.detail);
}

#[test]
fn testharness_cssom_supports_style_validation_and_pseudo() {
    let page = format!(
        r#"{HEAD}{HARNESS}<style id=st>#el::before {{ content: "hi" }}</style>
<style id=names>@namespace shape "http://www.w3.org/2000/svg"; shape|rect {{ fill: blue }}
@namespace late "urn:late"; late|rect {{ fill: red }}</style>
<div id=el></div><div style="display:none;color:rgb(0,128,0)"><span id=hidden></span></div>
<script>
var el = document.getElementById('el');
test(function () {{
  assert_true(CSS.supports('display', 'flex'));
  assert_false(CSS.supports('display', 'bogus'));
  assert_true(CSS.supports('(width: 10px) and (not (color: nope))'));
}}, 'CSS.supports');
test(function () {{ assert_equals(CSS.escape('1a:b'), '\\31 a\\:b'); }}, 'CSS.escape');
test(function () {{ el.style.width = '100px'; el.style.width = 'bogus'; assert_equals(el.style.width, '100px'); }}, 'an invalid value is ignored');
test(function () {{ assert_equals(getComputedStyle(el, '::before').content, '"hi"'); }}, '::before');
test(function () {{ assert_equals(getComputedStyle(document.getElementById('hidden')).color, 'rgb(0, 128, 0)'); }}, 'inside display: none');
test(function () {{
  var sheet = document.getElementById('st').sheet;
  assert_equals(sheet.cssRules.length, 1);
  sheet.insertRule('#x {{ color: red }}', 1);
  assert_equals(sheet.cssRules.length, 2);
  assert_equals(sheet.cssRules[1].selectorText, '#x');
  sheet.deleteRule(0);
  assert_equals(sheet.cssRules.length, 1);
  assert_throws_dom('IndexSizeError', function () {{ sheet.deleteRule(5); }});
}}, 'style sheet rules');
test(function () {{
  var sheet = document.getElementById('names').sheet;
  assert_equals(sheet.cssRules.length, 2);
  var ns = sheet.cssRules[0];
  assert_equals(ns.prefix, 'shape');
  assert_equals(ns.namespaceURI, 'http://www.w3.org/2000/svg');
  assert_equals(ns.cssText, '@namespace shape url("http://www.w3.org/2000/svg");');
  sheet.insertRule('shape|circle {{ fill: green }}', 2);
  assert_equals(sheet.cssRules[2].selectorText, 'shape|circle');
}}, 'namespace bindings survive CSSOM serialization and insertion');
</script>"#
    );
    let single = |body: &str| format!("{HEAD}{HARNESS}<script>setup({{single_test:true}});{body}</script>");
    let (cases, files) = pages(&[
        ("t/cssom.html", page),
        ("t/single-pass.html", single("assert_true(CSS.supports('display', 'grid'));done();")),
        ("t/single-fail.html", single("assert_equals(getComputedStyle(document.documentElement).display, 'bogus');done();")),
    ]);
    assert_eq!(cases[0].kind, WptTestKind::Testharness);
    let report = run_wpt_cases(&cases, files, &config());
    for (id, verdict) in [("t/single-pass", WptOutcome::Pass), ("t/single-fail", WptOutcome::Fail)] {
        let single = result(&report, id);
        assert_eq!(single.outcome, verdict, "{id}: {}", single.detail);
        assert_eq!(single.subtests.len(), 1);
    }
    let r = result(&report, "t/cssom");
    let failed: Vec<_> = r.subtests.iter().filter(|t| !t.passed).collect();
    assert_eq!(r.subtests.len(), 7, "{}", r.detail);
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(r.outcome, WptOutcome::Pass);
}

fn eval(s: &mut PageSession, m: &mut AhemTextMeasurer, id: u64, source: &str) -> String {
    let events = s.handle_command(PageCommand::EvalJs { id, source: source.into() }, m);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { id: i, ok, value }) if i == id => {
            assert!(ok, "{source} threw: {value}");
            Some(value)
        }
        _ => None,
    }).expect("an eval result")
}

#[test]
fn cssom_stress_gc_detached_stylesheet_and_computed_style() {
    let transport = WptFsTransport::new(None, Arc::new(HashMap::new()), true);
    let config = RuntimeConfig { enable_ahem_font: true, fetch_workers: 1, ..RuntimeConfig::default() };
    let mut s = PageSession::with_transport(Size::new(800.0, 600.0), config, transport);
    s.set_stress_gc(true);
    let mut m = AhemTextMeasurer;
    let html = "<!DOCTYPE html><div id=p></div><script>
window.held = [];
for (var i = 0; i < 12; i++) {
  var st = document.createElement('style');
  st.textContent = '.c' + i + ' { color: red }';
  document.body.appendChild(st);
  held.push({ sheet: st.sheet, rules: st.sheet.cssRules, rule: st.sheet.cssRules[0] });
  st.remove();
}
window.pseudo = getComputedStyle(document.getElementById('p'), '::before');
</script>";
    s.handle_command(PageCommand::LoadHtml { base_url: "http://wpt.test/gc.html".into(), html: html.into() }, &mut m);
    s.poll_until_idle(&mut m, Duration::from_secs(5));
    s.collect_garbage();
    let rules = "held.map(function (h) { return h.rule.selectorText + h.rules.length; }).join(',')";
    let expected: Vec<String> = (0..12).map(|i| format!(".c{i}1")).collect();
    assert_eq!(eval(&mut s, &mut m, 1, rules), expected.join(","));
    assert_eq!(eval(&mut s, &mut m, 2, "typeof pseudo.color"), "string");
    eval(&mut s, &mut m, 3, "document.getElementById('p').remove(); held.length = 6; 0");
    s.collect_garbage();
    assert_eq!(eval(&mut s, &mut m, 4, "typeof pseudo.color + held[5].sheet.cssRules.length"), "string1");
    assert_eq!(eval(&mut s, &mut m, 5, "held[0].sheet.cssRules[0].style.color"), "red");
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("makepad-wpt-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn write(path: &PathBuf, text: &str) {
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("dirs");
    std::fs::write(path, text).expect("write");
}

#[test]
fn wpt_fs_transport_path_containment_and_no_network() {
    let dir = scratch_dir("transport");
    let root = dir.join("wpt");
    write(&root.join("css/a/test.css"), "div { color: green }");
    write(&root.join("css/a/img.png"), "png");
    write(&dir.join("secret.txt"), "outside");
    #[cfg(unix)]
    std::os::unix::fs::symlink(dir.join("secret.txt"), root.join("css/a/link.txt")).expect("symlink");
    let mut files = HashMap::new();
    files.insert("corpus/x.html".to_string(), (b"<p>x".to_vec(), "text/html"));
    let t = WptFsTransport::new(Some(&root), Arc::new(files), true);

    let get = |url: &str| {
        let req = RawHttpRequest { method: "GET".into(), url: Url::parse(url).expect("url"), headers: Vec::new(), body: Vec::new() };
        t.round_trip(&req, &NetLimits::default())
    };
    for external in ["https://example.com/", "http://example.com/css/a/test.css", "http://wpt.test:8080/css/a/test.css"] {
        assert!(matches!(get(external), Err(NetError::NoMockRoute)), "{external} must not be reachable");
    }
    let ok = |url: &str| get(url).map(|r| (r.status, r.headers.iter().find(|(k, _)| k == "Content-Type").map(|(_, v)| v.clone())));
    assert_eq!(ok("http://wpt.test/css/a/test.css").unwrap(), (200, Some("text/css".into())));
    assert_eq!(ok("http://wpt.test/css/a/img.png?x=1#y").unwrap(), (200, Some("image/png".into())));
    assert_eq!(ok("http://wpt.test/corpus/x.html").unwrap().0, 200);
    assert_eq!(ok("http://wpt.test/resources/testharnessreport.js").unwrap().0, 200);
    assert_eq!(ok("http://wpt.test/fonts/ahem.css").unwrap().0, 200);
    assert_eq!(ok("http://wpt.test/resources/testharness.js").unwrap().0, 200);
    assert_eq!(ok("http://wpt.test/css/a/missing.css").unwrap().0, 404);
    assert_eq!(ok("http://wpt.test/css/a/%2e%2e/%2e%2e/../secret.txt").unwrap().0, 404);
    assert!(t.resolve("../secret.txt").is_none(), "a parent path leaves the root");
    assert!(t.resolve("css/../../secret.txt").is_none());
    #[cfg(unix)]
    assert!(t.resolve("css/a/link.txt").is_none(), "a symlink out of the root");
    let css = t.resolve("css/a/test.css").expect("a file in the root");
    assert_eq!(css.0, b"div { color: green }");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wpt_directory_discovery_classifies_all_three_formats() {
    let dir = scratch_dir("discovery");
    let css = dir.join("css");
    let pages: &[(&str, &str)] = &[
        ("CSS2/box/a.html", "<link rel=match href=a-ref.html><meta name=fuzzy content='0-2;0-10'>"),
        ("CSS2/box/a-ref.html", "<link rel=match href=never.html>"),
        ("CSS2/box/reference/r.html", "<script src=/resources/testharness.js></script>"),
        ("css-flexbox/b.html", "<script src=/resources/check-layout-th.js></script>"),
        ("css-flexbox/c.html", "<link rel=mismatch href=support/m.html>"),
        ("css-flexbox/support/m.html", "<link rel=match href=x.html>"),
        ("css-namespaces/case.xml", "<html xmlns='http://www.w3.org/1999/xhtml'><head>\
            <link rel='match' href='reference/target.xml'/></head><body>test</body></html>"),
        ("css-namespaces/reference/target.xml", "<html xmlns='http://www.w3.org/1999/xhtml'><body>test</body></html>"),
        ("css-namespaces/plain.xml", "<root/>"),
        ("css-namespaces/tree.xml", "<Root xmlns='urn:example'><head xmlns='http://www.w3.org/1999/xhtml'>\
            <script src='/resources/testharness.js'></script><script src='/resources/testharnessreport.js'></script>\
            <script>test(function () { assert_equals(document.documentElement.localName, 'Root');\
            assert_equals(document.documentElement.namespaceURI, 'urn:example'); }, 'XML root');</script></head></Root>"),
        ("css-values/d.html", "<script src=/resources/testharness.js></script>"),
        ("css-values/e.html", "<meta name=flags content='ahem interact'><script src=/resources/testharness.js></script>"),
        ("css-values/plain.html", "<p>no test here"),
        ("css-values/f.html", "<link rel=match href=linked.html>"),
        ("css-values/linked.html", "<link rel=match href=f.html>"),
        ("css-values/g.html", "<link rel=match href=../reference/bold.html>"),
        ("reference/bold.html", "<link rel=mismatch href=plain.html><b>text</b>"),
        ("reference/plain.html", "<p>text"),
        ("reference/plain-ref.html", "<link rel=mismatch href=bold.html>"),
        ("reference/support/x.html", "<link rel=match href=plain.html>"),
    ];
    for (path, html) in pages {
        write(&css.join(path), html);
    }
    let cases = discover_wpt_dir(&dir, None).expect("discovery");
    let ids: Vec<&str> = cases.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["CSS2/box/a", "css-flexbox/b", "css-flexbox/c", "css-namespaces/case", "css-namespaces/tree", "css-values/d", "css-values/e", "css-values/g", "reference/bold"],
        "f and linked reference each other, so both count as references; only css/reference/ holds pages that are both");
    assert_eq!(discover_wpt_dir(&dir, Some("css/reference")).unwrap().len(), 1);
    let by = |id: &str| cases.iter().find(|c| c.id == id).expect(id);
    assert_eq!(by("CSS2/box/a").module, "CSS2/box");
    assert_eq!(by("CSS2/box/a").kind, WptTestKind::Reftest);
    assert_eq!(by("CSS2/box/a").refs[0].ref_path, "css/CSS2/box/a-ref.html");
    assert_eq!(by("CSS2/box/a").refs[0].fuzzy.total_pixels.max, 10);
    assert_eq!(by("css-flexbox/b").kind, WptTestKind::CheckLayout);
    assert_eq!(by("css-flexbox/c").refs[0].ref_path, "css/css-flexbox/support/m.html");
    assert_eq!(by("css-namespaces/case").refs[0].ref_path, "css/css-namespaces/reference/target.xml");
    let config = WptRunConfig { wpt_root: Some(dir.clone()), module_filter: Some("css-namespaces".into()), ..config() };
    let report = run_wpt_cases(&cases, Arc::new(HashMap::new()), &config);
    assert_eq!(result(&report, "css-namespaces/case").outcome, WptOutcome::Pass);
    let xml = result(&report, "css-namespaces/tree");
    assert_eq!(xml.outcome, WptOutcome::Pass, "{}", xml.detail);
    assert_eq!(xml.subtests.len(), 1);
    assert_eq!(by("css-values/d").kind, WptTestKind::Testharness);
    assert_eq!(by("css-values/e").skip_reason.as_deref(), Some("flags: interact"));
    assert!(cases.iter().all(|c| c.skip_reason.is_none() || c.id == "css-values/e"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn css_script_globals_and_variants_run_in_their_own_realms() {
    let dir = scratch_dir("script-globals");
    let css = dir.join("css/t");
    write(&css.join("both.any.js"), "// META: script=helper.js\n\
        test(() => { assert_equals(typeof document, GLOBAL.isWindow() ? 'object' : 'undefined'); \
        assert_equals(helper, 42); }, GLOBAL.isWindow() ? 'window' : 'worker');");
    write(&css.join("helper.js"), "self.helper = 42;");
    write(&css.join("only.any.js"), "// META: global=worker,!window\n// META: variant=?x\n\
        test(() => { assert_equals(location.search, '?x'); assert_true(GLOBAL.isWorker()); }, 'worker only');");
    write(&css.join("one.window.js"), "// META: variant=\n// META: variant=?x\n\
        test(() => assert_equals(location.search, '?x'), 'window query');");
    write(&css.join("excluded.any.js"), "// META: global=sharedworker,serviceworker\n");
    write(&css.join("hash.html"), &format!("{HEAD}<meta name=variant content='#a'><meta name=variant content='#b'>{HARNESS}\
        <script>test(() => assert_true(location.hash.length > 1), location.hash);</script>"));
    write(&css.join("variants.html"), &format!("{HEAD}<meta name=variant content='?a'><meta name=variant content='?b'>{HARNESS}\
        <script>test(() => assert_equals(location.search, '?a'), 'search');</script>"));
    let cases = discover_wpt_dir(&dir, None).unwrap();
    let ids: Vec<_> = cases.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["t/both.any", "t/both.any.worker", "t/hash#a", "t/hash#b", "t/one.window", "t/one.window?x", "t/only.any.worker?x", "t/variants?a", "t/variants?b"]);
    let report = run_wpt_cases(&cases, Arc::default(), &WptRunConfig { threads: 1, wpt_root: Some(dir.clone()), ..config() });
    assert_eq!(result(&report, "t/hash#b").subtests[0].name, "#b");
    assert_eq!(result(&report, "t/both.any").subtests[0].name, "window");
    let worker = result(&report, "t/both.any.worker");
    assert_eq!(worker.outcome, WptOutcome::Pass, "{worker:?}");
    assert_eq!(worker.subtests[0].name, "worker");
    assert_eq!(result(&report, "t/variants?b").outcome, WptOutcome::Fail);
    assert_eq!(result(&report, "t/one.window").outcome, WptOutcome::Fail);
    assert_eq!((report.passed, report.failed), (7, 2), "{:?}", report.results);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn css_svg_documents_run_scripts_and_compare_pixels() {
    let dir = scratch_dir("svg-documents");
    let css = dir.join("css/t");
    let root = "<svg xmlns='http://www.w3.org/2000/svg' xmlns:h='http://www.w3.org/1999/xhtml' width='100' height='100'>";
    write(&css.join("script.svg"), &format!("{root}<h:script src='/resources/testharness.js'/>\
        <h:script src='/resources/testharnessreport.js'/><script>test(() => {{ \
        assert_equals(document.documentElement.localName, 'svg'); \
        assert_equals(document.documentElement.namespaceURI, 'http://www.w3.org/2000/svg'); }}, 'SVG root');</script></svg>"));
    write(&css.join("green-ref.svg"), &format!("{root}<rect width='100' height='100' fill='green'/></svg>"));
    for color in ["green", "red"] {
        write(&css.join(format!("{color}.svg")), &format!("{root}<h:link rel='match' href='green-ref.svg'/>\
            <rect width='100' height='100' fill='{color}'/></svg>"));
    }
    let cases = discover_wpt_dir(&dir, None).unwrap();
    assert_eq!(cases.len(), 3);
    let report = run_wpt_cases(&cases, Arc::default(), &WptRunConfig { wpt_root: Some(dir.clone()), ..config() });
    let script = result(&report, "t/script.svg");
    assert_eq!(script.outcome, WptOutcome::Pass, "{script:?}");
    assert_eq!(result(&report, "t/green.svg").outcome, WptOutcome::Pass);
    assert_eq!(result(&report, "t/red.svg").outcome, WptOutcome::Fail);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn css_crash_requires_a_loaded_document_without_script_errors_or_waits() {
    let dir = scratch_dir("crash");
    let css = dir.join("css/t");
    write(&css.join("crashtests/a.html"), "<html class=test-wait><script>requestAnimationFrame(() => \
        document.documentElement.classList.remove('test-wait'));</script><p>paint");
    write(&css.join("b-crash-001.html"), "<html class=reftest-wait><script>setTimeout(() => \
        document.documentElement.classList.remove('reftest-wait'), 100);</script>");
    write(&css.join("c-crash.html"), "<html class=test-wait>");
    write(&css.join("d-crash.html"), "<script>throw new Error('test failed')</script>");
    write(&css.join("crashtests/support/f.html"), "<p>support");
    write(&dir.join("other/crashtests/a.html"), "<p>other");
    assert!(discover_wpt_dir(&dir, Some("other")).unwrap().is_empty());
    let mut cases = discover_wpt_dir(&dir, Some("css/t")).unwrap();
    cases.push(case_for("css/t/missing-crash.html", &parse_metadata("")).unwrap());
    assert_eq!(cases.len(), 5);
    assert!(cases.iter().all(|c| c.kind == WptTestKind::Crashtest));
    // Only the page that waits for ever needs a short deadline.
    let (waits, rest): (Vec<_>, Vec<_>) = cases.into_iter().partition(|c| c.id == "t/c-crash");
    let report = run_wpt_cases(&rest, Arc::default(), &WptRunConfig { wpt_root: Some(dir.clone()), ..config() });
    let back = WptReport::from_json(&report.to_json()).unwrap();
    assert_eq!(back.modules, report.modules);
    assert_eq!(back.harness_subtests_total, 0);
    assert_eq!((back.modules[0].crashtest_pass, back.modules[0].crashtest_total), (2, 4), "{:?}", back.results);
    let waiting = run_wpt_cases(&waits, Arc::default(), &WptRunConfig {
        wpt_root: Some(dir.clone()), per_test_timeout: Duration::from_millis(350), ..config()
    });
    assert_eq!((waiting.modules[0].crashtest_pass, waiting.modules[0].crashtest_total), (0, 1));
    assert_eq!(result(&waiting, "t/c-crash").outcome, WptOutcome::Timeout);
    assert_eq!(result(&back, "t/d-crash").outcome, WptOutcome::Error);
    assert_eq!(result(&back, "t/missing-crash").outcome, WptOutcome::Error);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ppm_diff_encoder_valid_header_and_pixels() {
    let a = RgbaFramebuffer::new(3, 2, Color::WHITE);
    let mut b = a.clone();
    b.rgba[4..8].copy_from_slice(&[0, 0, 0, 255]);
    let ppm = encode_ppm(&b);
    let header = b"P6\n3 2\n255\n";
    assert_eq!(&ppm[..header.len()], header);
    assert_eq!(ppm.len(), header.len() + 3 * 2 * 3);
    assert_eq!(&ppm[header.len()..header.len() + 6], &[255, 255, 255, 0, 0, 0]);
    let diff = render_diff_image(&a, &b);
    assert_eq!(diff.pixel(1, 0), Color::rgb(255, 0, 255), "the differing pixel is highlighted");
    assert_ne!(diff.pixel(0, 0), Color::rgb(255, 0, 255));
    let d = diff_framebuffers(&a, &b);
    assert_eq!((d.diff_pixels, d.max_channel_delta, d.diff_bbox), (1, 255, Some([1, 0, 1, 0])));
}

#[test]
fn multi_match_reftest_no_false_diff_dump() {
    let green = "<div style='width:100px;height:100px;background:green'></div>";
    let (cases, files) = pages(&[
        ("m/ref-red.html", format!("{HEAD}<div style='width:100px;height:100px;background:red'></div>")),
        ("m/ref-green.html", format!("{HEAD}{green}")),
        ("m/two.html", format!("{HEAD}<link rel=match href=ref-red.html><link rel=match href=ref-green.html>{green}")),
    ]);
    let dir = scratch_dir("multi-match-dump");
    let config = WptRunConfig { dump_diff_dir: Some(dir.clone()), ..config() };
    let report = run_wpt_cases(&cases, files, &config);
    let r = result(&report, "m/two");
    assert_eq!(r.outcome, WptOutcome::Pass, "either reference may match: {}", r.detail);
    let ppms = std::fs::read_dir(&dir).map(|d| d.filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "ppm")).count()).unwrap_or(0);
    assert_eq!(ppms, 0, "a passing case writes no diff images");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn discovery_skips_html_comments() {
    let meta = parse_metadata("<!DOCTYPE html><!-- <link rel=match href=fake.html> <script src=/resources/testharness.js></script> -->\n<link rel=match href=real.html><p>x</p>");
    assert_eq!(meta.links.iter().map(|(_, h)| h.as_str()).collect::<Vec<_>>(), ["real.html"]);
    assert!(!meta.has_script, "a commented-out script is no script");
    assert!(meta.scripts.is_empty());
}

fn case_result(id: &str, module: &str, kind: WptTestKind, outcome: WptOutcome) -> WptCaseResult {
    WptCaseResult {
        id: id.into(), module: module.into(), kind, outcome, elapsed_us: 10, detail: "d \"q\"\n".into(), diff: None, subtests: Vec::new(),
    }
}

#[test]
fn scoreboard_json_markdown_and_regression_diff() {
    use WptOutcome::*;
    use WptTestKind::*;
    let before = WptReport::from_results(vec![
        case_result("m/a", "m", Reftest, Pass),
        case_result("m/b", "m", CheckLayout, Fail),
        case_result("n/c", "n", Testharness, Skip),
    ], 5);
    assert_eq!((before.total, before.passed, before.failed, before.skipped), (3, 1, 1, 1));
    assert_eq!(before.pass_rate_pct(), 50.0);
    assert_eq!(before.modules.iter().map(|m| m.module.as_str()).collect::<Vec<_>>(), ["m", "n"]);
    assert_eq!((before.modules[0].reftest_pass, before.modules[0].check_layout_total), (1, 1));

    let json = before.to_json();
    assert!(json.contains("\"total\":3") && json.contains("\"detail\":\"d \\\"q\\\"\\n\""), "{json}");
    let back = WptReport::from_json(&json).expect("the JSON reads back");
    assert_eq!(back.results.iter().map(|r| (r.id.clone(), r.outcome)).collect::<Vec<_>>(),
        before.results.iter().map(|r| (r.id.clone(), r.outcome)).collect::<Vec<_>>());
    assert_eq!(back.results[1].detail, "d \"q\"\n");
    let md = before.to_markdown();
    assert!(md.contains("| m | 1 | 1 | 0 | 0 | 0 | 2 | 50.0 | 1/1 | 0/1 | 0/0 | 1/2 | 50.0 |"), "{md}");

    let after = WptReport::from_results(vec![
        case_result("m/a", "m", Reftest, Fail),
        case_result("m/b", "m", CheckLayout, Pass),
        case_result("n/c", "n", Testharness, Pass),
        case_result("n/d", "n", Testharness, Timeout),
    ], 5);
    let diff = compare_reports(&before, &after);
    assert_eq!(diff.fixed, ["m/b", "n/c"], "a skip that now passes counts as fixed");
    assert_eq!(diff.regressions, ["m/a"]);
    assert_eq!(diff.module_deltas, [("m".to_string(), 50.0, 50.0), ("n".to_string(), 0.0, 50.0)]);
    assert!(diff.to_markdown().contains("Regressions (1):\n- m/a"));
}

fn with_subtests(mut c: WptCaseResult, results: &[bool]) -> WptCaseResult {
    c.subtests = results.iter().enumerate().map(|(i, &passed)| WptSubtestResult {
        name: format!("t{i} \"q\""), passed, message: (!passed).then(|| "assert_equals: x\ny".to_owned()),
    }).collect();
    c
}

#[test]
fn subtests_count_as_wpt_fyi_through_json_markdown_and_diff() {
    use WptOutcome::*;
    use WptTestKind::*;
    let before = WptReport::from_results(vec![
        case_result("m/ref-pass", "m", Reftest, Pass),
        case_result("m/ref-fail", "m", Reftest, Fail),
        with_subtests(case_result("m/th", "m", Testharness, Fail), &[true, true, false]),
        with_subtests(case_result("m/layout", "m", CheckLayout, Pass), &[true, true]),
        case_result("n/no-report", "n", Testharness, Timeout),
        with_subtests(case_result("n/partial", "n", Testharness, Timeout), &[true, false]),
        case_result("n/layout-error", "n", CheckLayout, Error),
        with_subtests(case_result("n/skipped", "n", Testharness, Skip), &[true]),
        with_subtests(case_result("n/variants", "n", Reftest, Fail), &[true, false]),
    ], 5);
    let scores: Vec<_> = before.results.iter().map(WptCaseResult::subtest_score).collect();
    assert_eq!(scores, [(1, 1), (0, 1), (2, 3), (2, 2), (0, 1), (1, 2), (0, 1), (0, 0), (1, 2)]);
    let (m, n) = (&before.modules[0], &before.modules[1]);
    assert_eq!((m.subtests_passed, m.subtests_total, m.harness_subtests_passed, m.harness_subtests_total), (5, 7, 4, 5));
    assert_eq!((n.subtests_passed, n.subtests_total, n.harness_subtests_passed, n.harness_subtests_total), (2, 6, 1, 4));
    assert_eq!((before.subtests_passed, before.subtests_total, before.harness_subtests_passed, before.harness_subtests_total), (7, 13, 5, 9));
    assert_eq!(format!("{:.2}", before.subtest_pass_rate_pct()), "53.85");
    assert_eq!((before.passed, before.total, before.skipped), (2, 9, 1), "test-file counts stay per page");

    let json = before.to_json();
    assert!(json.contains("\"subtests_passed\":7,\"subtests_total\":13,\"subtest_pass_rate_pct\":53.85,\"harness_subtests_passed\":5,\"harness_subtests_total\":9"), "{json}");
    assert!(json.contains("\"testharness\":[0,1],\"subtests_passed\":5,\"subtests_total\":7,\"subtest_pass_rate_pct\":71.43"), "{json}");
    let back = WptReport::from_json(&json).expect("the JSON reads back");
    assert_eq!(back.modules, before.modules, "per-module scores, subtests included, read back exactly");
    assert_eq!((back.subtests_passed, back.subtests_total, back.harness_subtests_passed, back.harness_subtests_total), (7, 13, 5, 9));
    assert_eq!(back.results[2].subtests, before.results[2].subtests, "names and messages survive escaping");

    let md = before.to_markdown();
    assert!(md.contains("| m | 2 | 2 | 0 | 0 | 0 | 4 | 50.0 | 1/2 | 1/1 | 0/1 | 5/7 | 71.4 |"), "{md}");
    assert!(md.contains("| **All** | **2** | **3** | **1** | **2** | **1** | **9** | **25.0** | | | | **7/13** | **53.8** |"), "{md}");
    assert!(md.contains("Subtests (as wpt.fyi counts them): 7/13 (53.8%): reftest 2/4, check-layout and testharness 5/9"), "{md}");

    let after = WptReport::from_results(vec![
        case_result("m/ref-pass", "m", Reftest, Pass),
        with_subtests(case_result("m/th", "m", Testharness, Pass), &[true, true, true, true]),
    ], 5);
    let diff = compare_reports(&back, &after);
    assert_eq!((diff.before_subtests_passed, diff.before_subtests_total, diff.after_subtests_passed, diff.after_subtests_total), (7, 13, 5, 5));
    assert!(diff.to_markdown().contains("Subtests passed 7/13 -> 5/5 (-2 passed, -8 total)"), "{}", diff.to_markdown());
}

#[test]
fn variants_timeouts_and_setup_errors_count_as_upstream() {
    let (cases, files) = pages(&[
        ("t/variants.html", format!(
            "{HEAD}<meta name=variant content='?fail'><meta name=variant content='?pass'>{HARNESS}\
             <script>test(function () {{ assert_equals(location.search, '?pass'); }}, 'search'); test(function () {{}}, 'always');</script>"
        )),
        ("t/ref.html", format!("{HEAD}<div style='width:10px;height:10px;background:green'></div>")),
        ("t/variant-shots.html", format!(
            "{HEAD}<meta name=variant content='?a'><meta name=variant content='?b'><link rel=match href=ref.html>\
             <div style='width:10px;height:10px;background:green'></div>"
        )),
        ("t/stalled.html", format!("{HEAD}{HARNESS}<script>test(function () {{}}, 'done'); async_test('never done');</script>")),
        ("t/setup-throws.html", format!(
            "{HEAD}{HARNESS}<script>setup(function () {{ assert_implements(false, 'feature'); }}); test(function () {{}}, 'after setup');</script>"
        )),
    ]);
    let report = run_wpt_cases(&cases, files, &config());
    let v = result(&report, "t/variants");
    assert_eq!(v.outcome, WptOutcome::Fail, "{}", v.detail);
    assert!(v.detail.starts_with("t/variants.html?fail: "), "{}", v.detail);
    let names: Vec<_> = v.subtests.iter().map(|t| (t.name.as_str(), t.passed)).collect();
    assert_eq!(names, [
        ("t/variants.html?fail: search", false), ("t/variants.html?fail: always", true),
        ("t/variants.html?pass: search", true), ("t/variants.html?pass: always", true),
    ], "a failing variant does not hide the next");
    let r = result(&report, "t/variant-shots");
    assert_eq!(r.outcome, WptOutcome::Pass, "{}", r.detail);
    assert_eq!(r.subtest_score(), (2, 2), "one per reftest variant: {:?}", r.subtests);
    let s = result(&report, "t/stalled");
    assert_eq!(s.outcome, WptOutcome::Timeout, "{}", s.detail);
    assert_eq!(s.subtests.iter().map(|t| (t.name.as_str(), t.passed)).collect::<Vec<_>>(), [("done", true), ("never done", false)]);
    assert_eq!(s.subtests[1].message.as_deref(), Some("Test timed out"));
    assert_eq!(s.subtest_score(), (1, 2));
    let e = result(&report, "t/setup-throws");
    assert_eq!(e.outcome, WptOutcome::Error, "{}", e.detail);
    assert!(e.subtests.is_empty(), "as upstream, a failed setup runs no later test: {:?}", e.subtests);
    assert_eq!(e.subtest_score(), (0, 1));
    assert_eq!((report.subtests_passed, report.subtests_total, report.harness_subtests_total), (6, 9, 7));
}

fn check_clean(report: &WptReport) {
    let bad: Vec<String> = report.results.iter()
        .filter(|r| matches!(r.outcome, WptOutcome::Timeout | WptOutcome::Error))
        .map(|r| format!("{} {}: {}", r.id, r.outcome.name(), r.detail)).collect();
    assert!(bad.is_empty(), "timeouts or errors:\n{}", bad.join("\n"));
}

#[test]
fn builtin_corpus_css2_modules_run_cleanly() {
    let corpus = builtin_corpus();
    let config = WptRunConfig { module_filter: Some("CSS2/".into()), ..WptRunConfig::default() };
    let report = run_wpt_cases(&corpus.cases, Arc::new(corpus.files), &config);
    println!("{}", report.to_markdown());
    assert_eq!(report.total, 98);
    assert_eq!(report.modules.len(), 5);
    assert!(report.modules.iter().all(|m| m.total() >= 16), "at least sixteen tests per CSS 2 module");
    check_clean(&report);
}

#[test]
fn builtin_corpus_modern_css_modules_run_cleanly() {
    let corpus = builtin_corpus();
    let modern: Vec<WptCase> = corpus.cases.iter().filter(|c| !c.module.starts_with("CSS2/")).cloned().collect();
    let report = run_wpt_cases(&modern, Arc::new(corpus.files), &WptRunConfig::default());
    println!("{}", report.to_markdown());
    assert_eq!(report.total, 534);
    assert_eq!(report.modules.len(), 26);
    check_clean(&report);
}

#[test]
fn builtin_corpus_full_baseline_scoreboard_and_speed() {
    let corpus = builtin_corpus();
    let kinds = |k: WptTestKind| corpus.cases.iter().filter(|c| c.kind == k).count();
    println!("reftest {} / check-layout {} / testharness {}", kinds(WptTestKind::Reftest), kinds(WptTestKind::CheckLayout), kinds(WptTestKind::Testharness));
    let files = Arc::new(corpus.files);
    let config = WptRunConfig { threads: 4, ..WptRunConfig::default() };
    let first = run_wpt_cases(&corpus.cases, files.clone(), &config);
    println!("{}", first.to_markdown());
    for r in first.results.iter().filter(|r| r.outcome != WptOutcome::Pass) {
        println!("{} {}: {}", r.outcome.name(), r.id, r.detail);
    }
    assert_eq!(first.total, 632);
    assert_eq!(first.modules.len(), 31);
    check_clean(&first);
    assert!(first.passed >= BASELINE_FLOOR, "{} passed, the floor is {BASELINE_FLOOR}", first.passed);
    let second = run_wpt_cases(&corpus.cases, files, &WptRunConfig { verify_scenes: true, ..config });
    check_clean(&second);
    let outcomes = |r: &WptReport| r.results.iter().map(|c| (c.id.clone(), c.outcome, c.diff.map(|d| d.diff_pixels))).collect::<Vec<_>>();
    assert_eq!(outcomes(&first), outcomes(&second), "two runs agree case by case");
    let back = WptReport::from_json(&first.to_json()).expect("the scoreboard reads back");
    assert!(compare_reports(&back, &second).regressions.is_empty());
}

#[test]
fn optional_external_wpt_root_smoke() {
    let Some(root) = wpt_root_from_env() else {
        println!("MAKEPAD_WPT_ROOT is not set; nothing to run");
        return;
    };
    let limit = std::env::var("MAKEPAD_WPT_LIMIT").ok().and_then(|v| v.parse().ok()).unwrap_or(200);
    let cases = discover_wpt_dir(&root, None).expect("the checkout's css folder");
    let config = WptRunConfig { wpt_root: Some(root), max_tests: Some(limit), ..WptRunConfig::default() };
    let report = run_wpt_cases(&cases, Arc::new(HashMap::new()), &config);
    println!("{}", report.to_markdown());
    assert_eq!(report.total, cases.len().min(limit));
    let panics: Vec<&str> = report.results.iter().filter(|r| r.detail.starts_with("panic:")).map(|r| r.id.as_str()).collect();
    assert!(panics.is_empty(), "the engine panicked on {panics:?}");
}

fn assert_all_pass(report: &WptReport) {
    for r in &report.results {
        assert_eq!(r.outcome, WptOutcome::Pass, "{}: {}", r.id, r.detail);
    }
}

#[test]
fn used_tracks_preceding_fixed_before_auto_fill_no_drop() {
    let page = format!(
        "{HEAD}{HARNESS}<div id=a style='display:grid;width:200px;grid-template-columns:30px repeat(auto-fill, 50px)'><div></div></div>
<div id=b style='display:grid;width:300px;grid-template-columns:30px 40px repeat(auto-fill, 100px)'><div></div></div>
<script>
function cols(id) {{ return getComputedStyle(document.getElementById(id)).gridTemplateColumns; }}
test(function () {{ assert_equals(cols('a'), '30px 50px 50px 50px'); }}, 'one fixed track keeps all three repeats');
test(function () {{ assert_equals(cols('b'), '30px 40px 100px 100px'); }}, 'two fixed tracks keep both repeats');
</script>"
    );
    let (cases, files) = pages(&[("g/tracks.html", page)]);
    let report = run_wpt_cases(&cases, files, &config());
    assert_all_pass(&report);
    assert_eq!(result(&report, "g/tracks").subtests.len(), 2);
}

#[test]
fn non_positioned_opacity_and_isolation_trap_negative_z_index() {
    let green = "<div style='width:100px;height:100px;background:green'></div>";
    let capture = |trap: &str| format!(
        "{HEAD}<link rel=match href=ref.html><meta name=fuzzy content='0-2;0-10000'><div style='{trap};width:100px;height:100px;background:red'>\
         <div style='position:absolute;z-index:-1;width:100px;height:100px;background:green'></div></div>");
    let (cases, files) = pages(&[
        ("z/ref.html", format!("{HEAD}{green}")),
        ("z/opacity.html", capture("opacity:0.999")),
        ("z/isolation.html", capture("isolation:isolate")),
        ("z/escapes.html", format!(
            "{HEAD}<link rel=mismatch href=ref.html><div style='width:100px;height:100px;background:red'>\
             <div style='position:absolute;z-index:-1;width:100px;height:100px;background:green'></div></div>")),
    ]);
    assert_eq!(cases.len(), 3);
    let report = run_wpt_cases(&cases, files, &config());
    assert_all_pass(&report);
}

#[test]
fn overflow_x_clip_does_not_trap_sticky_or_establish_bfc() {
    let sticky = format!(
        "{HEAD}<html class=reftest-wait><link rel=match href=ref.html><div id=s style='width:100px;height:100px;overflow:hidden'>\
         <div style='overflow-x:clip'><div style='height:50px'></div><div style='position:sticky;top:0;height:50px;background:green'></div>\
         <div style='height:500px'></div></div></div>\
         <script>requestAnimationFrame(function () {{ document.getElementById('s').scrollTop = 100; \
         requestAnimationFrame(function () {{ document.documentElement.className = ''; }}); }});</script>"
    );
    let computed = format!(
        "{HEAD}{HARNESS}<div style='width:100px'><div style='float:left;width:50px;height:50px'></div><div id=c style='overflow-x:clip;height:10px'></div></div>
<script>
test(function () {{ assert_equals(getComputedStyle(document.getElementById('c')).overflowY, 'visible'); }}, 'visible beside clip stays visible');
test(function () {{ var c = document.getElementById('c'); assert_equals(c.offsetWidth, 100); assert_equals(c.offsetLeft, 0); }}, 'no BFC: the box does not avoid the float');
</script>"
    );
    let (cases, files) = pages(&[
        ("o/ref.html", format!("{HEAD}<div style='width:100px;height:50px;background:green'></div>")),
        ("o/sticky.html", sticky),
        ("o/computed.html", computed),
        ("o/tall-ref.html", format!("{HEAD}<div style='width:100px;height:200px;background:green'></div>")),
        ("o/tall.html", format!(
            "{HEAD}<link rel=match href=tall-ref.html><div style='width:100px;height:100px;overflow-x:clip'>\
             <div style='width:200px;height:200px;background:green'></div></div>")),
    ]);
    assert_eq!(cases.len(), 3);
    let report = run_wpt_cases(&cases, files, &config());
    assert_all_pass(&report);
    assert_eq!(result(&report, "o/computed").subtests.len(), 2);
}

#[test]
fn font_face_inside_layer_block_discovered() {
    let page = format!(
        "{HEAD}{HARNESS}<style>@layer fonts {{ @font-face {{ font-family: \"LayeredFont\"; src: url(\"x.ttf\"); }} }}
@font-face {{ font-family: \"PlainFont\"; src: url(\"y.ttf\"); }}</style>
<script>
test(function () {{
  var it = document.fonts.values(), n, names = [];
  while (!(n = it.next()).done) names.push(n.value.family);
  assert_equals(document.fonts.size, 2, names.join());
  assert_true(names.join().indexOf('LayeredFont') >= 0, names.join());
  assert_true(names.join().indexOf('PlainFont') >= 0, names.join());
}}, 'a face inside @layer joins the document font set');
</script>"
    );
    let (cases, files) = pages(&[("f/layered.html", page)]);
    let report = run_wpt_cases(&cases, files, &config());
    assert_all_pass(&report);
}

#[test]
fn nested_ampersand_bomb_is_bounded() {
    let nest = |depth: usize| format!("{}color: rgb(0, 128, 0); {}", "& & { ".repeat(depth), "} ".repeat(depth));
    let page = format!(
        "{HEAD}{HARNESS}<style>#a {{ color: rgb(0, 128, 0) }} .x, .y {{ {} }} #b {{ color: rgb(0, 128, 0) }} .s {{ {} }}</style>
<div id=a></div><div id=b></div><div class=s><div class=s><div class=s><div class=s id=c></div></div></div></div>
<script>
function green(id) {{ return getComputedStyle(document.getElementById(id)).color === 'rgb(0, 128, 0)'; }}
test(function () {{ assert_true(green('a')); assert_true(green('b')); }}, 'the rules before and after a 31-level nest apply');
test(function () {{ assert_true(green('c')); }}, 'a two-level nest (.s .s .s .s) is kept whole');
</script>",
        nest(31), nest(2)
    );
    let (cases, files) = pages(&[("n/bomb.html", page)]);
    let report = run_wpt_cases(&cases, files, &config());
    assert_all_pass(&report);
    assert_eq!(result(&report, "n/bomb").subtests.len(), 2);
}

#[test]
fn collapsed_row_and_spanning_cell_borders_resolve_per_edge() {
    let cell = |attrs: &str, w: u32| format!("<td {attrs} style='padding:0'><div style='width:{w}px;height:20px'></div></td>");
    // A row border stops at a cell that spans the rows; a row group's
    // border runs under a cell that spans the columns.
    let tables = format!(
        "<table id=a style='border-collapse:collapse'><tr style='border-bottom:4px solid green'>{}{}</tr><tr>{}</tr></table>\
         <table id=b style='border-collapse:collapse'><tbody style='border-bottom:6px solid green'><tr>{}</tr></tbody>\
         <tbody><tr>{}<td style='padding:0;border-left:2px solid green'><div style='width:50px;height:20px'></div></td></tr></tbody></table>",
        cell("rowspan=2", 50), cell("", 50), cell("", 50), cell("colspan=2", 100), cell("", 50)
    );
    let rect = |x: u32, y: u32, w: u32, h: u32| format!("<div style='position:absolute;left:{x}px;top:{y}px;width:{w}px;height:{h}px;background:green'></div>");
    let sizes = format!(
        "{HEAD}{HARNESS}{tables}<script>
function box(id) {{ var t = document.getElementById(id); return t.offsetWidth + 'x' + t.offsetHeight; }}
test(function () {{ assert_equals(box('a'), '100x44'); }}, 'each row takes half of the 4px edge');
test(function () {{ assert_equals(box('b'), '102x46'); }}, 'half of the 6px and of the 2px edge on each side');
</script>"
    );
    let (cases, files) = pages(&[
        ("t/ref.html", format!("{HEAD}{}{}{}", rect(50, 20, 50, 4), rect(0, 64, 102, 6), rect(50, 70, 2, 20))),
        ("t/edges.html", format!("{HEAD}<link rel=match href=ref.html>{tables}")),
        ("t/sizes.html", sizes),
    ]);
    let report = run_wpt_cases(&cases, files, &config());
    assert_all_pass(&report);
    assert_eq!(result(&report, "t/sizes").subtests.len(), 2);
}

/// A page loaded into its own session and laid out.
fn session(html: &str) -> (PageSession, AhemTextMeasurer) {
    let transport = WptFsTransport::new(None, Arc::new(HashMap::new()), true);
    let config = RuntimeConfig { enable_ahem_font: true, fetch_workers: 1, ..RuntimeConfig::default() };
    let mut s = PageSession::with_transport(Size::new(800.0, 600.0), config, transport);
    let mut m = AhemTextMeasurer;
    s.handle_command(PageCommand::LoadHtml { base_url: "http://wpt.test/page.html".into(), html: format!("{HEAD}{html}") }, &mut m);
    s.poll_until_idle(&mut m, Duration::from_secs(5));
    s.tick(true, &mut m);
    (s, m)
}

#[test]
fn tiled_and_repeating_gradients_have_no_tile_or_stop_cap() {
    const BLUE: Color = Color::rgb(0, 0, 255);
    let rect = Rect::new(0.0, 0.0, 4000.0, 2.0);
    let halves = |period: f32| -> Vec<GradientStop> {
        [(0.0, GREEN), (0.5, GREEN), (0.5, BLUE), (1.0, BLUE)].iter().map(|&(o, color)| GradientStop { offset: o * period, color }).collect()
    };
    let item = |tile: Rect, pitch: Size, stops: Vec<GradientStop>, repeating: bool| DisplayItem::from(FillGradientData {
        rect, radii: BorderRadii::ZERO, tile, pitch,
        fill: GradientFill { kind: GradientKind::Linear { angle_deg: 90.0 }, stops, repeating },
    });
    // 4000 tiles of 2x1, and 2000 periods of 2px along one 4000px line
    // (the old caps were 256 tiles and 128 stops).
    let tiled = raster(4000.0, 2.0, vec![item(Rect::new(0.0, 0.0, 2.0, 1.0), Size::new(2.0, 1.0), halves(1.0), false)]);
    let repeating = raster(4000.0, 2.0, vec![item(rect, Size::ZERO, halves(2.0 / 4000.0), true)]);
    for (name, fb) in [("tiled", &tiled), ("repeating", &repeating)] {
        for (x, color) in [(0, GREEN), (1, BLUE), (2000, GREEN), (3998, GREEN), (3999, BLUE)] {
            assert_eq!(fb.pixel(x, 1), color, "{name} at x = {x}");
        }
    }
    // A tiled layer is one item, however many tiles it has.
    let (s, _) = session("<div style='width:3000px;height:3000px;background:linear-gradient(90deg, green 4px, transparent 4px) 0 0 / 8px 8px'></div>");
    let list = s.display_list().expect("a painted page");
    let gradients: Vec<_> = list.items.iter().filter(|i| matches!(i, DisplayItem::FillGradient(_))).collect();
    assert!(matches!(gradients.as_slice(), [DisplayItem::FillGradient(g)] if (g.tile.width, g.tile.height) == (8.0, 8.0) && g.pitch == Size::new(8.0, 8.0)),
        "one FillGradient for 140 625 tiles: {gradients:?}");
}

#[test]
fn filter_and_clip_path_software_reference() {
    let red = Color::rgb(255, 0, 0);
    let mut gray = [0.0f32; 20];
    for row in 0..3 {
        gray[row * 5..row * 5 + 3].copy_from_slice(&[0.2126, 0.7152, 0.0722]);
    }
    gray[18] = 1.0;
    let filtered = |x: f32, op: FilterOp, color: Color| [
        DisplayItem::push_filter(Rect::new(x, 0.0, 40.0, 40.0), vec![op]),
        fill(x + 10.0, 10.0, 20.0, 20.0, color, 0.0),
        DisplayItem::PopFilter,
    ];
    let mut items = Vec::new();
    items.extend(filtered(0.0, FilterOp::ColorMatrix(gray), red));
    items.extend(filtered(40.0, FilterOp::DropShadow { offset: Point::new(5.0, 5.0), blur: 0.0, color: Color::rgb(0, 0, 255) }, GREEN));
    items.extend(filtered(80.0, FilterOp::Blur(3.0), Color::BLACK));
    items.extend([
        DisplayItem::push_clip_shape(ClipShape::Ellipse { center: Point::new(150.0, 20.0), radii: Size::new(20.0, 10.0) }),
        fill(120.0, 0.0, 60.0, 40.0, GREEN, 0.0),
        DisplayItem::PopClip,
        DisplayItem::push_clip_shape(ClipShape::Polygon {
            points: [(180.0, 0.0), (220.0, 0.0), (220.0, 40.0), (180.0, 40.0), (180.0, 0.0), (200.0, 0.0), (200.0, 20.0), (180.0, 20.0)].map(|(x, y)| Point::new(x, y)).to_vec(),
            even_odd: true,
        }),
        fill(180.0, 0.0, 40.0, 40.0, GREEN, 0.0),
        DisplayItem::PopClip,
    ]);
    let fb = raster(220.0, 40.0, items);
    let p = fb.pixel(20, 20);
    assert!(p.r.abs_diff(54) <= 1 && p.r == p.g && p.g == p.b, "grayscale(1) of red is the luminance grey: {p:?}");
    assert_eq!(fb.pixel(5, 5), Color::WHITE, "a colour matrix leaves the transparent layer alone");
    assert_eq!((fb.pixel(60, 20), fb.pixel(72, 32), fb.pixel(52, 12)), (GREEN, Color::rgb(0, 0, 255), GREEN), "drop-shadow: the box, its shadow, the box above it");
    let (inside, edge, outside, far) = (fb.pixel(100, 20), fb.pixel(89, 20), fb.pixel(86, 20), fb.pixel(81, 2));
    assert!(inside.r < 60 && edge.r > inside.r && outside.r > edge.r && outside.r < 255, "blur falls off across the edge: {inside:?} {edge:?} {outside:?}");
    assert_eq!((fb.pixel(86, 20), far), (fb.pixel(113, 20), Color::WHITE), "blur is symmetric and stays inside three deviations");
    assert_eq!((fb.pixel(150, 20), fb.pixel(150, 12), fb.pixel(150, 8), fb.pixel(132, 12)), (GREEN, GREEN, Color::WHITE, Color::WHITE), "ellipse clip");
    assert_eq!((fb.pixel(210, 10), fb.pixel(190, 30), fb.pixel(190, 10)), (GREEN, GREEN, Color::WHITE), "evenodd leaves the doubly wound square out");

    // A clip-path also clips hit testing.
    let (mut s, mut m) = session(
        "<div id=t style='width:100px;height:100px;background:green;clip-path:circle(40px at 50px 50px)'></div>\
         <script>window.hits = 0; document.getElementById('t').addEventListener('click', function () { hits++; });</script>");
    let mut click = |x: f32, y: f32| {
        s.handle_command(PageCommand::Input(WebInputEvent::MouseDown { x, y, button: 0, clicks: 1 }), &mut m);
        s.handle_command(PageCommand::Input(WebInputEvent::MouseUp { x, y, button: 0 }), &mut m);
        eval(&mut s, &mut m, 1, "String(hits)")
    };
    assert_eq!(click(5.0, 5.0), "0", "the corner of the box is outside the circle");
    assert_eq!(click(50.0, 50.0), "1", "the centre is inside");
}

#[test]
fn container_query_converges_in_depth_plus_one_passes() {
    // Container `i` is 100px narrower than the one around it, but only once that one's query matches.
    for depth in 0..=3usize {
        let (mut css, mut open) = (String::from("#c0{width:400px}#t{color:red}"), String::new());
        for i in 0..depth {
            css += &format!("#c{i}{{container:n{i}/inline-size}}");
            open += &format!("<div id=c{i}>");
            let (to, w) = (if i + 1 == depth { "t".into() } else { format!("c{}", i + 1) }, 400 - 100 * i);
            css += &format!("#c{}{{width:10px}}@container n{i} (min-width:{w}px){{#{to}{{width:{}px;color:green}}}}", i + 1, w - 100);
        }
        let (mut s, mut m) = session(&format!("<style>{css}</style>{open}<div id=t></div>{}", "</div>".repeat(depth)));
        assert_eq!(s.last_layout_passes(), depth + 1, "{depth} nested containers settle in depth + 1 passes");
        let colour = eval(&mut s, &mut m, 1, "getComputedStyle(document.getElementById('t')).color");
        assert_eq!(colour, if depth == 0 { "rgb(255, 0, 0)" } else { "rgb(0, 128, 0)" }, "the innermost query at depth {depth}");
    }
}

#[test]
fn counters_scope_and_marker_numbering() {
    let (s, _) = session(
        "<style>#s, section { counter-reset: c } #s div { counter-increment: c } #s div::before { content: counters(c, '.') ':' }\
         ol ol { list-style-type: lower-roman } .m::marker { content: '<' counter(list-item) '>' }</style>\
         <ol start=3><li>A<li value=7>B<li>C<ol><li>D</ol><li class=m>E</ol>\
         <div id=s><div>X<section><div>Y</div><div>Z</div></section></div><div>W</div></div>");
    let text: String = s.display_list().expect("a frame").text_runs().map(|run| run.text).collect();
    for (want, what) in [
        ("3.", "start=3 numbers the first item"), ("7.", "value=7 sets the counter"), ("8.", "the next item continues from the set value"),
        ("i.", "a nested list numbers in its own scope"), ("<9>", "::marker content reads list-item, untouched by the nested list"),
        ("1:X", "the first increment"), ("1.1:Y", "a nested reset opens a nested counter"), ("1.2:Z", "siblings share the nested counter"),
        ("2:W", "the nested counter ends with its parent, the outer one continues"),
    ] {
        assert!(text.contains(want), "{what}: {want} in {text}");
    }
}
