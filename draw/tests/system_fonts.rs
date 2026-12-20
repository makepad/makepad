//! Installed fonts in the text stack: a family member named by system family
//! (`FontMember{system: ...}`), resolved on the task pool and never on the UI
//! thread, and the `System` font set, under which CJK and emoji come from
//! the OS first (the bundled faces only as the last resort). Prints what each
//! machine resolved; asserts only what every machine has.
#![cfg(not(target_arch = "wasm32"))]

use makepad_draw::*;
use std::rc::Rc;

fn new_cx(set: FontSet) -> Cx {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    assert!(cx.set_font_set(set));
    cx.freeze_font_set();
    cx
}

fn draw_text(cx: &mut Cx, member: &'static str) -> DrawText {
    cx.with_vm(|vm| {
        makepad_platform::script::script_mod(vm);
        makepad_draw::script_mod(vm);
        let source = match member {
            "plex" => script! {
                use mod.draw.*
                use mod.text.*
                use mod.res.*
                DrawText{
                    text_style: TextStyle{
                        font_size: 12
                        font_family: FontFamily{
                            latin := FontMember{res: crate_resource("self:../widgets/resources/IBMPlexSans-Text.ttf")}
                        }
                    }
                }
            },
            // The bundled CJK and emoji faces as the family's own lazy members.
            "bundled" => script! {
                use mod.draw.*
                use mod.text.*
                use mod.res.*
                DrawText{
                    text_style: TextStyle{
                        font_size: 12
                        font_family: FontFamily{
                            latin := FontMember{res: crate_resource("self:../widgets/resources/IBMPlexSans-Text.ttf")}
                            cjk := FontMember{res: crate_resource("self:../widgets/resources/LXGWWenKaiRegular.ttf") lazy: 1}
                            emoji := FontMember{res: crate_resource("self:../widgets/resources/NotoColorEmoji.ttf") lazy: 2}
                        }
                    }
                }
            },
            // The bundled emoji face alone, lazy: the family has no face before its first emoji.
            "lazy" => script! {
                use mod.draw.*
                use mod.text.*
                use mod.res.*
                DrawText{
                    text_style: TextStyle{
                        font_size: 12
                        font_family: FontFamily{
                            emoji := FontMember{res: crate_resource("self:../widgets/resources/NotoColorEmoji.ttf") lazy: 2}
                        }
                    }
                }
            },
            name => script! {
                use mod.draw.*
                use mod.text.*
                use mod.res.*
                DrawText{
                    text_style: TextStyle{
                        font_size: 12
                        font_family: FontFamily{
                            sys := FontMember{system: #(name) weight: 700.0}
                            latin := FontMember{res: crate_resource("self:../widgets/resources/IBMPlexSans-Text.ttf")}
                        }
                    }
                }
            },
        };
        let value = vm.eval(source);
        DrawText::script_from_value(vm, value)
    })
}

/// The family names of the faces `text` was laid out with, per glyph
/// (`?` for a missing glyph).
fn faces(laidout: &text::layouter::LaidoutText) -> Vec<String> {
    laidout
        .rows
        .iter()
        .flat_map(|row| &row.glyphs)
        .map(|glyph| {
            if glyph.id == 0 {
                return "?".to_string();
            }
            glyph.font.with_ttf_parser_face(|face| {
                // The US English name first: a CJK face names itself in Chinese too.
                let english = face.names().into_iter().filter(|name| name.name_id == 1 && name.language_id == 0x0409);
                english
                    .chain(face.names().into_iter().filter(|name| name.name_id == 1))
                    .find_map(|name| name.to_string().or_else(|| name.name.is_ascii().then(|| String::from_utf8_lossy(name.name).into_owned())))
                    .unwrap_or_default()
            })
        })
        .collect()
}

/// Builds the installed-font index on this thread, once (a Linux, Windows or
/// Android scan; nothing on Apple's): a first miss submits its lookup at once.
fn index_built() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(makepad_draw::text::system_fonts::prewarm);
}

/// Lays `texts` out until no font lookup is in flight, each draw of a text
/// that still misses a glyph taking in what the pool answered (as the UI
/// thread's signal hook would).
fn layout_retired(cx: &mut Cx, draw: &DrawText, texts: &[&str]) -> Vec<Rc<text::layouter::LaidoutText>> {
    let started = std::time::Instant::now();
    loop {
        let laidout = texts.iter().map(|text| draw.layout(cx, 0.0, 0.0, None, false, Align::default(), text)).collect();
        if font_loads(cx) == 0 {
            return laidout;
        }
        assert!(started.elapsed().as_secs() < 20, "font lookups never retired: {:?}", cx.pending_async_loads());
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// The `Cx`'s asynchronous loads of kind "font" (`Cx::pending_async_loads`).
fn font_loads(cx: &Cx) -> usize {
    cx.pending_async_loads().iter().filter(|(kind, _)| *kind == "font").map(|(_, n)| n).sum()
}

#[test]
fn a_system_family_member_resolves_in_the_background() {
    index_built();
    let mut cx = new_cx(FontSet::Latin);
    let ui = draw_text(&mut cx, "system-ui");
    // Until a draw (or the signal its answer raises) takes it in, the lookup
    // is a load in flight: a step that waits for loads draws its face in the
    // same frame however slowly the pool runs.
    assert_eq!(font_loads(&cx), 1, "{:?}", cx.pending_async_loads());
    let laidout = layout_retired(&mut cx, &ui, &["Hello"]).remove(0);
    let names = faces(&laidout);
    println!("system-ui bold: {names:?}");
    assert!(names.iter().all(|name| name != "?"), "{names:?}");
    assert_eq!(font_loads(&cx), 0, "drawn with its answer, it is no load: {:?}", cx.pending_async_loads());

    // A family not installed anywhere: the member is left out, the family
    // draws with IBM Plex.
    let missing = draw_text(&mut cx, "No Such Family 7f3a");
    assert_eq!(font_loads(&cx), 1, "{:?}", cx.pending_async_loads());
    let laidout = layout_retired(&mut cx, &missing, &["Hello"]).remove(0);
    let names = faces(&laidout);
    println!("missing family: {names:?}");
    assert!(names.iter().all(|name| name.starts_with("IBM Plex")), "{names:?}");
    assert_eq!(font_loads(&cx), 0, "{:?}", cx.pending_async_loads());
}

#[test]
fn the_system_set_draws_cjk_and_emoji_from_the_os_first() {
    index_built();
    for set in [FontSet::Latin, FontSet::System] {
        let mut cx = new_cx(set);
        let draw = draw_text(&mut cx, "plex");
        let laidout = layout_retired(&mut cx, &draw, &["Hi 中文 한국어 😀"]).remove(0);
        let names = faces(&laidout);
        println!("{set:?}: {names:?}");
        // The Latin text is the family's own face under both sets.
        assert!(names[..2].iter().all(|name| name.starts_with("IBM Plex")), "{names:?}");
        // A Mac draws the rest with its own faces, the Han with its Chinese face (the face
        // CoreText names in its variable collection), not the Korean face's Hanja.
        if cfg!(target_vendor = "apple") {
            assert!([3, 4, 6, 7, 8, 10].iter().all(|&i| names[i] != "?" && !names[i].starts_with("IBM Plex")), "{names:?}");
            assert_ne!(names[3], names[6], "{names:?}");
        }
    }
}

#[test]
fn a_family_bundling_cjk_and_emoji_draws_them_from_the_os_first_under_the_system_set() {
    index_built();
    for set in [FontSet::Latin, FontSet::System] {
        let mut cx = new_cx(set);
        let draw = draw_text(&mut cx, "bundled");
        let laidout = layout_retired(&mut cx, &draw, &["Hi 中文 😀"]).remove(0);
        let names = faces(&laidout);
        println!("{set:?}: {names:?}");
        assert!(names[..2].iter().all(|name| name.starts_with("IBM Plex")), "{names:?}");
        // The bundled faces draw what nothing else does; every machine draws all of it.
        assert!(names.iter().all(|name| name != "?"), "{names:?}");
        let bundled = |name: &String| name.starts_with("LXGW") || name.starts_with("Noto Color Emoji");
        match set {
            // The family's own faces first.
            FontSet::Latin => assert!([3, 4, 6].iter().all(|&i| bundled(&names[i])), "{names:?}"),
            // A Mac has its own faces for all of it: the bundled ones never draw.
            _ if cfg!(target_vendor = "apple") => assert!([3, 4, 6].iter().all(|&i| !bundled(&names[i]) && !names[i].starts_with("IBM Plex")), "{names:?}"),
            _ => {}
        }
    }
}

#[test]
fn the_system_set_asks_the_os_for_emoji_a_text_face_draws_plain() {
    index_built();
    for member in ["plex", "bundled"] {
        let mut cx = new_cx(FontSet::System);
        let draw = draw_text(&mut cx, member);
        // IBM Plex has a plain `❌`, and the `#` of a keycap. Each text settles on its own: a
        // later text's draw may take in the answer an earlier one waits for.
        for text in ["\u{274C}", "#\u{FE0F}\u{20E3}"] {
            let names = faces(&layout_retired(&mut cx, &draw, &[text])[0]);
            println!("{member} {text:?}: {names:?}");
            // A Mac has a colour face for them; elsewhere the bundled one draws what the OS has none for.
            if cfg!(target_vendor = "apple") || member == "bundled" {
                assert!(names.iter().all(|name| name.contains("Emoji")), "{member} {text:?}: {names:?}");
            }
        }
    }
}

#[test]
fn a_lone_keycap_and_a_family_without_a_face_yet_draw_their_emoji_in_colour() {
    index_built();
    // `#⃣` sits below the emoji ranges, and its `#` is ASCII: the keycap is asked for whole. A
    // family of a lazy face alone has none to judge its weight by before its first emoji.
    for (member, text) in [("bundled", "#\u{20E3}"), ("lazy", "\u{1F600}")] {
        let mut cx = new_cx(FontSet::System);
        let draw = draw_text(&mut cx, member);
        let names = faces(&layout_retired(&mut cx, &draw, &[text])[0]);
        println!("{member} {text:?}: {names:?}");
        // The OS's colour face draws it, or else the bundled one: never a box or nothing.
        assert!(!names.is_empty() && names.iter().all(|name| name.contains("Emoji")), "{member} {text:?}: {names:?}");
    }
}

#[test]
fn the_os_fallback_runs_on_the_pool_and_is_asked_once() {
    index_built();
    let mut cx = new_cx(FontSet::Latin);
    let draw = draw_text(&mut cx, "plex");
    let text = "Hi \u{0E2A}\u{0E27}\u{0E31}\u{0E2A}\u{0E14}\u{0E35}";
    // The first draw only submits the lookup: one load in flight, never waited for.
    let first = draw.layout(&mut cx, 0.0, 0.0, None, false, Align::default(), text);
    assert!(faces(&first)[3..].iter().all(|name| name == "?"), "{:?}", faces(&first));
    assert_eq!(font_loads(&cx), 1, "{:?}", cx.pending_async_loads());
    // Retired: the face the OS found draws the Thai text (every Mac has one), or the OS has
    // none, a confirmed miss.
    let names = faces(&layout_retired(&mut cx, &draw, &[text])[0]);
    println!("thai: {names:?}");
    assert!(cfg!(not(target_vendor = "apple")) || names[3..].iter().all(|name| name != "?"), "{names:?}");
    // Asked once: the same characters again submit nothing.
    draw.layout(&mut cx, 0.0, 0.0, None, false, Align::default(), text);
    assert_eq!(font_loads(&cx), 0, "{:?}", cx.pending_async_loads());
}

#[test]
fn texts_missing_glyphs_together_share_one_lookup_per_weight() {
    index_built();
    let mut cx = new_cx(FontSet::Latin);
    let draw = draw_text(&mut cx, "plex");
    let texts = ["\u{0915}\u{093E}", "\u{0645}\u{0631}", "\u{10D0}\u{10D1}", "\u{0D05}\u{0D06}", "\u{0F40}\u{0F41}"];
    for text in texts {
        draw.layout(&mut cx, 0.0, 0.0, None, false, Align::default(), text);
    }
    // One lookup on the pool at a time; what the others miss meanwhile goes next, as one.
    assert!(font_loads(&cx) <= 2, "{:?}", cx.pending_async_loads());
    for (text, laidout) in texts.iter().zip(layout_retired(&mut cx, &draw, &texts)) {
        println!("{text}: {:?}", faces(&laidout));
    }
}

#[test]
fn cold_cjk_with_missing_named_face_reaches_fallback() {
    index_built();
    let mut cx = new_cx(FontSet::System);
    let draw = cx.with_vm(|vm| {
        makepad_platform::script::script_mod(vm);
        makepad_draw::script_mod(vm);
        let source = script! {
            use mod.draw.*
            use mod.text.*
            use mod.res.*
            DrawText{text_style: TextStyle{font_size: 12 font_family: FontFamily{
                missing := FontMember{system: "MakepadMissingTestFont"}
                cjk := FontMember{res: crate_resource("self:../widgets/resources/LXGWWenKaiRegular.ttf") lazy: 1}
            }}}
        };
        let value = vm.eval(source);
        DrawText::script_from_value(vm, value)
    });
    let mut cache = makepad_draw::text::async_labels::LabelCache::default();
    let parent = DrawPass::new(&mut cx);
    let event = DrawEvent::default();
    let mut draw_cx = CxDraw::new(&mut cx, &event);
    draw_cx.begin_pass(&parent, Some(1.0));
    let width = {
        let mut cx2d = Cx2d::new(&mut draw_cx);
        let id = draw.text_style.font_family_id();
        let _ = cache.measure(&mut cx2d, &draw, "\u{4E2D}");
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(10) {
            draw.text_style.ensure_fonts_loaded(&mut cx2d);
            let is_loading = cx2d.get_global::<std::rc::Rc<std::cell::RefCell<text::fonts::Fonts>>>().borrow().is_font_family_loading(id);
            let loads = font_loads(&cx2d);
            cache.pump(&mut cx2d);
            if let Some(w) = cache.measure(&mut cx2d, &draw, "\u{4E2D}") {
                if !is_loading && !cache.pending() && loads == 0 && w > 0.0 {
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        cache.measure(&mut cx2d, &draw, "\u{4E2D}")
    };
    draw_cx.end_pass(&parent);
    assert!(width.is_some_and(|w| w > 0.0), "cold CJK width: {width:?}");
}
