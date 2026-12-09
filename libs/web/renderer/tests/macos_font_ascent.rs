#![forbid(unsafe_code)]

use makepad_web_renderer::draw_web_box::DrawWebText;
use makepad_web_renderer::text_measurer::{is_apple_legacy_ascent_family, system_font_ascent_fudge_in_ems};
use makepad_web_renderer::{wt, MakepadTextMeasurer, WebFonts, WebResourceStore};
use makepad_widgets::makepad_draw::text::{font::Font, layouter::LaidoutText};
use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
use makepad_widgets::*;
use std::rc::Rc;
use std::time::{Duration, Instant};
use wt::TextMeasurer;

const TEXT: &str = "Inloggen";

fn register(vm: &mut ScriptVm) {
    makepad_widgets::script_mod(vm);
    makepad_web_renderer::script_mod(vm);
}

fn spec(families: &[&str], size_px: f32, weight: u16, italic: bool) -> wt::FontSpec {
    wt::FontSpec {
        families: families.iter().map(|&name| name.to_owned()).collect(),
        size_px,
        weight,
        italic,
        ..Default::default()
    }
}

fn close(label: &str, actual: f32, expected: f32, tolerance: f32) {
    assert!((actual - expected).abs() < tolerance, "{label}: got {actual}, expected {expected} ± {tolerance}");
}

fn raw_face_metrics(font: &Font) -> (f32, f32, f32) {
    font.with_ttf_parser_face(|face| {
        let em = f32::from(face.units_per_em());
        (f32::from(face.ascender()) / em, f32::from(face.descender()) / em, f32::from(face.line_gap()) / em)
    })
}

#[cfg(target_os = "macos")]
fn assert_family(font: &Font, expected: &str) {
    let found = font.with_ttf_parser_face(|face| {
        face.names().into_iter().filter(|name| matches!(name.name_id, 1 | 16)).any(|name| {
            name.to_string().as_deref() == Some(expected) || name.name == expected.as_bytes()
        })
    });
    assert!(found, "resolved glyph's OpenType family should be {expected}");
}

fn has_pending_font_loads(cx: &Cx) -> bool {
    cx.pending_async_loads().iter().any(|&(kind, count)| kind == "font" && count > 0)
}

fn ready(cx: &mut Cx, gen_before: u64, laidout: &LaidoutText) -> bool {
    gen_before == WebFonts::generation(cx)
        && !has_pending_font_loads(cx)
        && laidout.rows.first().is_some_and(|row| !row.glyphs.is_empty())
}

fn wait_for_font<T>(cx: &mut Cx, spec: &wt::FontSpec, mut sample: impl FnMut(&mut Cx) -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(result) = sample(cx) {
            return result;
        }
        assert!(Instant::now() < deadline, "timed out settling {spec:?}, pending {:?}", cx.pending_async_loads());
        std::thread::sleep(Duration::from_millis(10));
        // A pooled Cx has no event loop to collect completed lookups for its other styles.
        for hook in cx.signal_hooks.clone() {
            hook(cx);
        }
    }
}

fn settle_font(
    cx: &mut Cx,
    fonts: &mut WebFonts,
    spec: &wt::FontSpec,
    res: Option<&WebResourceStore>,
) -> (wt::FontMetrics, Rc<LaidoutText>) {
    let (style, metrics, laidout) = wait_for_font(cx, spec, |cx| {
        let gen_before = WebFonts::generation(cx);
        let (style, laidout) = match res {
            Some(store) => (fonts.style_for_with(cx, spec, store), fonts.layout_with(cx, spec, TEXT, store)),
            None => (fonts.style_for(cx, spec), fonts.layout(cx, spec, TEXT)),
        };
        let metrics = fonts.metrics_with(cx, spec, res);
        // A lookup can finish during layout or measurement. Both must see the same faces.
        ready(cx, gen_before, &laidout).then_some((style, metrics, laidout))
    });
    let mut draw = cx.with_vm(DrawWebText::script_new_with_default);
    draw.text_style = style;
    let drawn = draw.layout(cx, 0.0, 0.0, None, false, Align::default(), TEXT);
    let mut measurer = match res {
        Some(store) => MakepadTextMeasurer::with_resources(cx, fonts, store),
        None => MakepadTextMeasurer::new(cx, fonts),
    };
    let measured = measurer.font_metrics(spec);
    close("measurer vs DrawWebText baseline", measured.ascent, drawn.rows[0].origin_in_lpxs.y, 1e-5);
    close("WebFonts layout baseline", metrics.ascent, laidout.rows[0].origin_in_lpxs.y, 1e-5);
    assert_eq!(laidout.rows[0].glyphs[0].font.id(), drawn.rows[0].glyphs[0].font.id());
    (metrics, laidout)
}

#[test]
fn legacy_apple_family_matching_and_target_guard() {
    for family in ["Helvetica", "helvetica", "HELVETICA", " 'Helvetica' ", "\"Times\"", "times", "Courier", " COURIER "] {
        assert!(is_apple_legacy_ascent_family(family), "{family:?}");
    }
    for family in ["", "Helvetica Neue", "HelveticaNeue", "Helvetica-Bold", "Times New Roman",
        "Courier New", "Arial", "system-ui", "sans-serif", "serif", "monospace", "IBM Plex Sans"] {
        assert!(!is_apple_legacy_ascent_family(family), "{family:?}");
    }
    let expected = if cfg!(target_vendor = "apple") { 0.15 } else { 0.0 };
    assert_eq!(system_font_ascent_fudge_in_ems("Helvetica"), expected);
    assert_eq!(system_font_ascent_fudge_in_ems("Helvetica Neue"), 0.0);
    assert_eq!(system_font_ascent_fudge_in_ems("Arial"), 0.0);
    on_test_cx(move || {
        let mut cx = checkout_test_cx(register);
        let mut fonts = WebFonts::new(&mut cx);
        for (family, asc) in [("Helvetica", expected), ("Helvetica Neue", 0.0), ("Arial", 0.0),
            ("sans-serif", 0.0), ("monospace", 0.0)] {
            let style = fonts.style_for(&mut cx, &spec(&[family], 16.0, 400, false));
            assert_eq!(style.font_family.ascender_fudge_in_ems(), asc, "{family}");
        }
    });
}

#[cfg(target_os = "macos")]
#[test]
fn macos_legacy_families_apply_fifteen_percent_ascent_and_zero_drift() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut fonts = WebFonts::new(&mut cx);
        for (family, size, weight, italic) in [
            ("Helvetica", 14.0, 400, false), ("Helvetica", 14.0, 500, false),
            ("Helvetica", 14.0, 700, true), ("Times", 16.0, 400, false), ("Courier", 16.0, 400, false),
        ] {
            let spec = spec(&[family], size, weight, italic);
            let (metrics, laidout) = settle_font(&mut cx, &mut fonts, &spec, None);
            let row = &laidout.rows[0];
            let font = &row.glyphs[0].font;
            assert_family(font, family);
            let (raw_asc, raw_desc, raw_gap) = raw_face_metrics(font);
            close("glyph ascent", font.ascender_in_ems(), raw_asc + 0.15, 1e-5);
            close("glyph descent", font.descender_in_ems(), raw_desc, 1e-5);
            close("glyph line gap", font.line_gap_in_ems(), raw_gap, 1e-5);
            close("measured ascent", metrics.ascent, (raw_asc + 0.15) * size, 1e-3);
            close("row ascent", metrics.ascent, row.ascender_in_lpxs, 1e-5);
            if family == "Helvetica" && weight == 500 {
                let baseline = |ascent| (24.0 + ascent - metrics.descent) * 0.5;
                let shift = baseline(metrics.ascent) - baseline(raw_asc * size);
                println!("Helvetica 14px/500: raw_asc={raw_asc:?}em ascent={:?}px descent={:?}px line_height={:?}px row_origin_y={:?}px baseline_shift={shift:?}px",
                    metrics.ascent, metrics.descent, metrics.line_height, row.origin_in_lpxs.y);
                close("Inloggen ascent", metrics.ascent, 12.8803, 0.05);
                close("Inloggen line height", metrics.line_height, 16.10, 0.05);
                close("24px box baseline shift", shift, 1.05, 1e-3);

                let large = wt::FontSpec { size_px: 28.0, ..spec };
                let (m28, _) = settle_font(&mut cx, &mut fonts, &large, None);
                close("double-size ascent", m28.ascent, metrics.ascent * 2.0, 1e-4);
                close("double-size line height", m28.line_height, metrics.line_height * 2.0, 1e-4);
            }
        }
    });
}

#[cfg(target_os = "macos")]
#[test]
fn macos_non_legacy_families_remain_unadjusted() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut fonts = WebFonts::new(&mut cx);
        for family in ["Helvetica Neue", "Arial", "Times New Roman", "Courier New"] {
            let spec = spec(&[family], 16.0, 400, false);
            let (metrics, laidout) = settle_font(&mut cx, &mut fonts, &spec, None);
            let font = &laidout.rows[0].glyphs[0].font;
            assert_family(font, family);
            let (raw_asc, _, _) = raw_face_metrics(font);
            close(family, font.ascender_in_ems(), raw_asc, 1e-5);
            close(family, metrics.ascent, raw_asc * spec.size_px, 1e-3);
        }
    });
}

#[cfg(target_os = "macos")]
#[test]
fn macos_google_fallback_chain_applies_ascent_only_when_helvetica_wins() {
    use makepad_widgets::makepad_draw::text::fonts::Fonts;
    use std::cell::RefCell;

    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut fonts = WebFonts::new(&mut cx);
        let google = ["No Such Google Sans 9f1a", "No Such Roboto 9f1a", "Helvetica", "Arial", "sans-serif"];
        for (names, winner, extra) in [
            (&google[..], "Helvetica", 0.15), (&["Arial", "Helvetica", "sans-serif"][..], "Arial", 0.0),
        ] {
            let spec = spec(names, 14.0, 500, false);
            let (_, laidout) = settle_font(&mut cx, &mut fonts, &spec, None);
            let font = &laidout.rows[0].glyphs[0].font;
            let id = fonts.style_for(&mut cx, &spec).font_family_id();
            let resolved = cx.get_global::<Rc<RefCell<Fonts>>>().borrow_mut().get_or_load_font_family(id);
            assert_eq!(font.id(), resolved.fonts().first().unwrap().id(), "first installed face");
            assert_family(font, winner);
            close(winner, font.ascender_in_ems(), raw_face_metrics(font).0 + extra, 1e-5);
        }
    });
}

#[test]
fn webfont_named_helvetica_is_unaffected_and_restores_on_remove() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut fonts = WebFonts::new(&mut cx);
        let mut store = WebResourceStore::new();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../widgets/resources/IBMPlexSans-Text.ttf");
        let bytes = std::fs::read(path).expect("bundled IBM Plex Sans fixture");
        store.put_font(&mut cx, 1, "Helvetica", 400, 400, false, vec![], &bytes).unwrap();
        let spec = spec(&["Helvetica", "sans-serif"], 16.0, 400, false);
        let style = fonts.style_for_with(&mut cx, &spec, &store);
        assert_eq!(style.font_family.ascender_fudge_in_ems(), 0.0);
        let web_id = store.matching_fonts(&spec)[0];
        let (_, web) = settle_font(&mut cx, &mut fonts, &spec, Some(&store));
        let font = &web.rows[0].glyphs[0].font;
        assert_eq!(font.id(), web_id);
        close("webfont ascent", font.ascender_in_ems(), raw_face_metrics(font).0, 1e-5);

        assert!(store.remove_font(&mut cx, 1));
        let (_, restored) = settle_font(&mut cx, &mut fonts, &spec, Some(&store));
        let font = &restored.rows[0].glyphs[0].font;
        assert_ne!(font.id(), web_id, "removed webfont still drawn");
        #[cfg(target_os = "macos")]
        {
            assert_family(font, "Helvetica");
            close("restored Helvetica ascent", font.ascender_in_ems(), raw_face_metrics(font).0 + 0.15, 1e-5);
        }
        #[cfg(not(target_vendor = "apple"))]
        close("restored ascent", font.ascender_in_ems(), raw_face_metrics(font).0, 1e-5);
    });
}

#[cfg(target_os = "macos")]
#[test]
fn macos_web_helvetica_does_not_alias_makepad_ui_helvetica() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut fonts = WebFonts::new(&mut cx);
        let spec = spec(&["Helvetica"], 14.0, 400, false);
        // Match the web member's weight and axes so only the ascent distinguishes the faces.
        let ui = cx.with_vm(|vm| {
            let value = script_eval!(vm, {
                use mod.draw.*
                use mod.text.*
                use mod.res.*
                DrawText{
                    text_style: TextStyle{
                        font_size: 10.5
                        font_family: FontFamily{
                            sys := FontMember{system: "Helvetica" asc: 0.0 weight: 400.0 axes: "opsz 17"}
                            latin := FontMember{res: crate_resource("makepad_widgets:resources/IBMPlexSans-Text.ttf") asc: 0.0 desc: 0.0}
                        }
                    }
                }
            });
            DrawText::script_from_value(vm, value)
        });
        let ui = wait_for_font(&mut cx, &spec, |cx| {
            let gen_before = WebFonts::generation(cx);
            let laidout = ui.layout(cx, 0.0, 0.0, None, false, Align::default(), TEXT);
            ready(cx, gen_before, &laidout).then_some(laidout)
        });
        let (_, web) = settle_font(&mut cx, &mut fonts, &spec, None);
        let ui_font = &ui.rows[0].glyphs[0].font;
        let web_font = &web.rows[0].glyphs[0].font;
        assert_family(ui_font, "Helvetica");
        assert_family(web_font, "Helvetica");
        assert_ne!(web_font.id(), ui_font.id(), "UI and web shared a cached face");
        close("UI Helvetica", ui_font.ascender_in_ems(), raw_face_metrics(ui_font).0, 1e-5);
        close("web Helvetica", web_font.ascender_in_ems(), raw_face_metrics(web_font).0 + 0.15, 1e-5);
    });
}
