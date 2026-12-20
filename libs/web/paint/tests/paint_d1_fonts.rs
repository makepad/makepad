#![forbid(unsafe_code)]

use makepad_web_paint::{rasterize_display_list, AhemTextMeasurer, RgbaFramebuffer, SfntFace, SoftwareResources, SoftwareTextMeasurer};
use makepad_web_types::{spacing_clusters, Color, DisplayItem, DisplayList, FontSpec, Point, Rect, Size, SvgHandle, TextDecoration, TextMeasurer};

fn words(values: &[u16]) -> Vec<u8> {
    values.iter().flat_map(|w| w.to_be_bytes()).collect()
}

fn put16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_be_bytes());
}

fn put32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

fn cmap4() -> Vec<u8> {
    // space -> 1, A..B -> 2..3 via idRangeOffset plus delta, X -> 4, a -> 5.
    words(&[4, 60, 0, 10, 8, 2, 2,
        0x20, 0x42, 0x58, 0x61, 0xffff, 0,
        0x20, 0x41, 0x58, 0x61, 0xffff,
        1u16.wrapping_sub(0x20), 1, 4u16.wrapping_sub(0x58), 5u16.wrapping_sub(0x61), 1,
        0, 8, 0, 0, 0, 1, 2])
}

fn cmap12(groups: &[(u32, u32, u32)]) -> Vec<u8> {
    let mut sub = vec![0; 16];
    put16(&mut sub, 0, 12);
    put32(&mut sub, 4, (16 + 12 * groups.len()) as u32);
    put32(&mut sub, 12, groups.len() as u32);
    for (start, end, id) in groups {
        for value in [start, end, id] { sub.extend(value.to_be_bytes()); }
    }
    sub
}

fn cmap(records: &[(u16, u16, Vec<u8>)]) -> Vec<u8> {
    let mut table = vec![0; 4 + 8 * records.len()];
    put16(&mut table, 2, records.len() as u16);
    for (i, (platform, encoding, sub)) in records.iter().enumerate() {
        let at = 4 + 8 * i;
        let start = table.len() as u32;
        put16(&mut table, at, *platform);
        put16(&mut table, at + 2, *encoding);
        put32(&mut table, at + 4, start);
        table.extend(sub);
    }
    table
}

fn name_record(platform: u16, family: &str) -> Vec<u8> {
    let bytes = if platform == 1 { family.as_bytes().to_vec() } else {
        family.encode_utf16().flat_map(u16::to_be_bytes).collect()
    };
    let mut name = words(&[0, 1, 18, platform, u16::from(platform == 3), 0, 1, bytes.len() as u16, 0]);
    name.extend(bytes);
    name
}

fn sfnt(cmap: Vec<u8>, advances: &[u16], name: Option<(u16, &str)>) -> Vec<u8> {
    sfnt_tables(cmap, advances, name, Vec::new())
}

fn sfnt_tables(cmap: Vec<u8>, advances: &[u16], name: Option<(u16, &str)>, extra: Vec<(&[u8; 4], Vec<u8>)>) -> Vec<u8> {
    let glyphs = advances.len().max(6);
    let mut head = vec![0; 54];
    put16(&mut head, 18, 1000);
    let mut hhea = vec![0; 36];
    put16(&mut hhea, 34, advances.len() as u16);
    let mut maxp = vec![0; 32];
    put32(&mut maxp, 0, 0x00010000);
    put16(&mut maxp, 4, glyphs as u16);
    let mut hmtx = Vec::new();
    for &advance in advances { hmtx.extend(words(&[advance, 0])); }
    hmtx.resize(hmtx.len() + (glyphs - advances.len()) * 2, 0); // remaining left side bearings
    let mut tables = vec![(b"cmap", cmap), (b"head", head), (b"hhea", hhea), (b"hmtx", hmtx), (b"maxp", maxp)];
    tables.extend(extra);
    if let Some((platform, family)) = name { tables.push((b"name", name_record(platform, family))); }
    tables.sort_by_key(|(tag, _)| **tag);
    let mut data = vec![0; 12 + tables.len() * 16];
    put32(&mut data, 0, 0x00010000);
    put16(&mut data, 4, tables.len() as u16);
    for (i, (tag, bytes)) in tables.iter().enumerate() {
        data.resize(data.len().next_multiple_of(4), 0);
        let start = data.len() as u32;
        let rec = 12 + 16 * i;
        data[rec..rec + 4].copy_from_slice(*tag);
        put32(&mut data, rec + 8, start);
        put32(&mut data, rec + 12, bytes.len() as u32);
        data.extend(bytes);
    }
    data
}

fn bmp_face(advance: u16, family: &str) -> Vec<u8> {
    sfnt(cmap(&[(3, 1, cmap4())]), &[1000, advance], Some((3, family)))
}

fn record(data: &[u8], tag: &[u8; 4]) -> usize {
    let count = u16::from_be_bytes(data[4..6].try_into().unwrap());
    (0..usize::from(count)).map(|i| 12 + 16 * i).find(|&at| data[at..at + 4] == *tag).unwrap()
}

fn offset(data: &[u8], rec: usize) -> usize {
    u32::from_be_bytes(data[rec + 8..rec + 12].try_into().unwrap()) as usize
}

#[test]
fn sfnt_face_reads_cmap4_cmap12_hmtx_and_name() {
    let mut data = sfnt(cmap(&[(3, 1, cmap4())]), &[1000, 250, 500], None);
    let face = SfntFace::parse(&data).unwrap();
    assert_eq!((face.glyph(' '), face.glyph('A'), face.glyph('B')), (Some(1), Some(2), Some(3)));
    assert_eq!((face.glyph('C'), face.glyph('\u{ffff}'), face.glyph('\u{10041}')), (None, None, None));
    assert_eq!((face.advance_em(1), face.advance_em(2), face.advance_em(5)), (0.25, 0.5, 0.5));
    assert!(!face.is_ahem());

    // The first face's directory moves, but its offsets still start at the TTC header.
    for tag in [b"cmap", b"head", b"hhea", b"hmtx", b"maxp"] {
        let rec = record(&data, tag);
        let start = offset(&data, rec);
        put32(&mut data, rec + 8, (start + 16) as u32);
    }
    let mut collection = b"ttcf\x00\x01\x00\x00\x00\x00\x00\x01\x00\x00\x00\x10".to_vec();
    collection.extend(data);
    assert_eq!(SfntFace::parse(&collection).unwrap().glyph('a'), Some(5));

    let astral = cmap12(&[(0x1f680, 0x1f681, 4)]);
    for (platform, family, ahem) in [(0, "Ahem", true), (3, "aHeM", true), (1, "AHEM", true), (3, "Ahém", false)] {
        let mut data = sfnt(cmap(&[(3, 1, cmap4()), (3, 10, astral.clone())]), &[750], Some((platform, family)));
        data[..4].copy_from_slice(b"OTTO");
        let face = SfntFace::parse(&data).unwrap();
        assert_eq!((face.glyph('A'), face.glyph('🚀'), face.glyph('🚁'), face.glyph('🚂')), (None, Some(4), Some(5), None));
        assert_eq!(face.advance_em(5), 0.75);
        assert_eq!(face.is_ahem(), ahem);
    }
    let data = sfnt(cmap(&[(0, 4, astral.clone()), (3, 1, cmap4())]), &[500], None);
    assert_eq!(SfntFace::parse(&data).unwrap().glyph('A'), Some(2), "Windows BMP precedes Unicode");
    let mut data = sfnt(cmap(&[(0, 4, astral)]), &[500], None);
    data[..4].copy_from_slice(b"true");
    assert_eq!(SfntFace::parse(&data).unwrap().glyph('🚀'), Some(4));
}

#[test]
fn sfnt_face_rejects_truncated_and_hostile_tables() {
    let data = bmp_face(500, "Ahem");
    for end in 0..data.len() {
        assert!(SfntFace::parse(&data[..end]).is_none(), "truncated at {end}");
    }
    for tag in [b"cmap", b"head", b"hhea", b"hmtx", b"maxp"] {
        let rec = record(&data, tag);
        let mut bad = data.clone();
        bad[rec..rec + 4].copy_from_slice(b"xxxx");
        assert!(SfntFace::parse(&bad).is_none(), "missing {tag:?}");
        for at in [8, 12] {
            let mut bad = data.clone();
            put32(&mut bad, rec + at, u32::MAX);
            assert!(SfntFace::parse(&bad).is_none(), "invalid offset or length in {tag:?}");
        }
    }
    let head = offset(&data, record(&data, b"head"));
    let hmtx = record(&data, b"hmtx");
    let sub = offset(&data, record(&data, b"cmap")) + 12;
    for (at, value) in [(head + 18, 0), (head + 18, 16385), (sub + 6, 65534)] {
        let mut bad = data.clone();
        put16(&mut bad, at, value);
        assert!(SfntFace::parse(&bad).is_none());
    }
    let mut short = data.clone();
    put32(&mut short, hmtx + 12, 3);
    assert!(SfntFace::parse(&short).is_none(), "no complete horizontal metric");
    put32(&mut short, hmtx + 12, 4);
    assert_eq!(SfntFace::parse(&short).unwrap().advance_em(5), 1.0, "clamp to complete metrics");
    // Out-of-bounds, unaligned and in-header offsets, inverted segment, and glyph zero before idDelta.
    for (at, value) in [(sub + 48, 65534), (sub + 48, 9), (sub + 48, 2), (sub + 28, 0x43), (sub + 56, 0)] {
        let mut bad = data.clone();
        put16(&mut bad, at, value);
        assert_eq!(SfntFace::parse(&bad).unwrap().glyph('A'), None);
    }
    let mut groups = cmap12(&[(0x40, 0x42, u32::MAX)]);
    let face = SfntFace::parse(&sfnt(cmap(&[(3, 10, groups.clone())]), &[500], None)).unwrap();
    assert_eq!((face.glyph('@'), face.glyph('A')), (None, None), "glyph ID narrowing and addition");
    put32(&mut groups, 12, u32::MAX);
    assert!(SfntFace::parse(&sfnt(cmap(&[(3, 10, groups)]), &[500], None)).is_none());
    let name = offset(&data, record(&data, b"name"));
    let mut bad_name = data;
    put16(&mut bad_name, name + 16, u16::MAX);
    assert!(!SfntFace::parse(&bad_name).unwrap().is_ahem(), "bad optional name is ignored");
    assert!(SfntFace::parse(b"ttcf\0\x01\0\0\0\0\0\0").is_none());
    assert!(SfntFace::parse(b"ttcf\0\x01\0\0\0\0\0\x01\xff\xff\xff\xff").is_none());
}

fn font(families: &[&str], em: f32) -> FontSpec {
    FontSpec { families: families.iter().map(|&name| name.into()).collect(), size_px: em, ..FontSpec::default() }
}

#[test]
fn measurer_uses_face_advances_and_falls_back_per_char() {
    let half = bmp_face(500, "Example");
    let quarter = bmp_face(250, "Example");
    let mut m = SoftwareTextMeasurer::default();
    let mut spec = font(&["  \"MPLUS-Test\" ", "monospace"], 20.0);
    assert!(m.fonts.put(1, "'mplus-test'", 400, 400, false, &[], &half));
    assert_eq!(m.measure_width(&spec, "AB"), 20.0);
    assert_eq!(m.measure_width(&spec, "א"), 12.0, "missing cmap entry");
    assert_eq!(m.measure_width(&spec, "A\u{301}\u{200d}B"), 20.0);
    let mut snapshot = m.clone();
    assert!(m.fonts.put(2, "mplus-test", 600, 800, false, &[], &quarter));
    assert_eq!(m.measure_width(&spec, "B"), 10.0, "weight distance beats document order");
    spec.weight = 700;
    assert_eq!(m.measure_width(&spec, "B"), 5.0);
    assert!(m.fonts.put(3, "mplus-test", 400, 400, true, &[], &half));
    spec.italic = true;
    assert_eq!(m.measure_width(&spec, "B"), 10.0, "italic takes precedence over weight");
    spec.italic = false;
    assert!(m.fonts.put(1, "mplus-test", 800, 600, false, &[], &half));
    assert_eq!(m.measure_width(&spec, "B"), 5.0, "re-put preserves the handle's place");
    assert!(m.fonts.set_order(&[2, 2, 99]));
    assert!(!m.fonts.set_order(&[2, 99]));
    assert_eq!(m.measure_width(&spec, "B"), 10.0, "later equal-rank face wins");
    assert!(!m.fonts.put(1, "mplus-test", 400, 400, false, &[], b"invalid"));
    assert_eq!(m.measure_width(&spec, "B"), 10.0, "invalid re-put preserves the old face");
    assert!(m.fonts.remove(1));
    assert!(m.fonts.remove(3));
    assert!(!m.fonts.remove(3));
    assert!(m.fonts.put(2, "mplus-test", 600, 800, false, &[(65, 65)], &quarter));
    assert_eq!(m.measure_width(&spec, "AB"), 17.0, "B falls outside unicode-range");
    let families = spec.families.clone();
    spec.families = families.iter().cloned().chain([std::sync::Arc::from("Ahem")]).collect();
    assert_eq!(m.measure_width(&spec, "AB"), 25.0, "B falls through to the next family");
    assert_eq!(m.font_metrics(&spec).line_height, 20.0, "Ahem is the first face covering space");
    spec.families = families;
    assert!(m.fonts.remove(2));
    assert_eq!(m.measure_width(&spec, "AB"), 24.0, "removed the last downloaded face");
    assert_eq!(snapshot.measure_width(&spec, "AB"), 20.0, "measurer snapshot retained its faces");
    // A later face of the same family supplies marks and spaces from its own hmtx.
    let sub = cmap12(&[(0x301, 0x301, 1), (0x2009, 0x2009, 1), (0x200d, 0x200d, 1)]);
    let data = sfnt(cmap(&[(3, 10, sub)]), &[250], None);
    assert!(snapshot.fonts.put(4, "mplus-test", 400, 400, false, &[], &data));
    assert_eq!(snapshot.measure_width(&spec, "A\u{301}\u{2009}\u{200d}"), 20.0,
        "A falls through the cmap, mapped mark and thin space each use 0.25em, ZWJ stays zero");
    assert!(snapshot.fonts.clear());
    assert!(!snapshot.fonts.clear());
}

fn run(list: &mut DisplayList, x: f32, text: &str, font: &FontSpec, decoration: TextDecoration) {
    list.push_text_run(Point::new(x, 0.0), f32::INFINITY, text, font, Color::BLACK, decoration);
}

/// Draws the items `fill` adds to an empty white list of the given size.
fn draw(res: &SoftwareResources, width: f32, height: f32, fill: impl FnOnce(&mut DisplayList)) -> RgbaFramebuffer {
    let mut list = DisplayList::new(Size::new(width, height), Size::ZERO, Color::WHITE);
    fill(&mut list);
    rasterize_display_list(&list, res)
}

#[test]
fn raster_places_glyphs_at_measured_advances() {
    let mut res = SoftwareResources::default();
    let data = bmp_face(500, "Example");
    assert!(res.fonts.put(1, "Example", 400, 400, false, &[], &data));
    let spec = font(&["Example"], 24.0);
    let mut m = res.text_measurer();
    let next = m.measure_width(&spec, "a") as u32;
    let end = m.measure_width(&spec, "aB") as u32;
    assert_eq!((next, end), (12, 24));
    let deco = TextDecoration { underline: true, thickness: Some(1.0), underline_offset: Some(0.8),
        ..Default::default() };
    let fb = draw(&res, 40.0, 24.0, |l| run(l, 0.0, "aB", &spec, deco));
    assert_eq!(fb.pixel(next - 1, 3), Color::WHITE);
    assert_eq!(fb.pixel(next, 3), Color::BLACK, "B begins at the measured pen");
    for x in 0..fb.width {
        assert_eq!(fb.pixel(x, 20), if x < end { Color::BLACK } else { Color::WHITE }, "underline at {x}");
    }

    // Two different glyph kinds in one run, separated by the gap after the base and mark.
    assert!(res.fonts.put(1, "Example", 400, 400, false, &[(97, 97), (0x301, 0x301)], &data));
    let mixed = FontSpec { letter_spacing: 2.0, ..font(&["Example", "Ahem"], 24.0) };
    let fb = draw(&res, 70.0, 24.0, |l| run(l, 0.0, "a\u{301}X", &mixed, Default::default()));
    // The unmapped mark falls through to Ahem and occupies [12, 36). X begins after the cluster gap.
    for x in 0..70 {
        let square = (12..36).contains(&x) || (38..62).contains(&x);
        assert_eq!(fb.pixel(x, 23), if square { Color::BLACK } else { Color::WHITE }, "mixed run at {x}");
    }
}

#[test]
fn ahem_face_alias_draws_ahem_squares() {
    let mut res = SoftwareResources::default();
    // The Ahem name selects its glyph shapes and metrics even through a CSS alias.
    assert!(res.fonts.put(1, "DelayedAhem", 400, 400, false, &[], &bmp_face(1000, "Ahem")));
    let alias = font(&["DelayedAhem"], 100.0);
    let mut m = res.text_measurer();
    assert_eq!(m.measure_width(&alias, "X"), 100.0);
    let metrics = m.font_metrics(&alias);
    assert_eq!((metrics.ascent, metrics.descent, metrics.line_height), (80.0, 20.0, 100.0));
    let fb = draw(&res, 101.0, 100.0, |l| run(l, 0.0, "X", &alias, Default::default()));
    for (x, y) in [(0, 0), (50, 50), (99, 99)] { assert_eq!(fb.pixel(x, y), Color::BLACK); }
    assert_eq!(fb.pixel(100, 50), Color::WHITE);

    let svg = SvgHandle((1 << 63) | 1);
    res.put_svg(svg, r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><text x="30" y="16" font-family="DelayedAhem" font-size="20" text-anchor="end">X</text></svg>"#);
    let fb = draw(&res, 40.0, 20.0, |l| l.push(DisplayItem::DrawSvg { rect: Rect::new(0.0, 0.0, 40.0, 20.0), svg }));
    for x in 0..40 {
        assert_eq!(fb.pixel(x, 10), if (10..30).contains(&x) { Color::BLACK } else { Color::WHITE }, "SVG text-anchor at {x}");
    }
}

#[test]
fn no_faces_matches_ahem_measurer_and_raster() {
    let empty = SoftwareResources::default();
    let mut unrelated = SoftwareResources::default();
    assert!(unrelated.fonts.put(1, "Other", 400, 400, false, &[], &bmp_face(500, "Other")));
    let mut measurer = SoftwareTextMeasurer::default();
    for mut spec in [font(&["sans-serif"], 20.0), font(&["missing", "'AhEm'"], 20.0)] {
        spec.letter_spacing = 1.0;
        spec.word_spacing = 3.0;
        // Ahem can compose the acute accent with e, but has no corresponding
        // glyph for X. The fallback bitmap has only the base ASCII glyphs.
        let accented = if makepad_web_paint::is_ahem_font(&spec) { "é水" } else { "e\u{301}水" };
        for (text, glyphs) in [("", ""), ("a X", "a X"), ("e\u{301}水", accented),
            ("X\u{301}水", "X\u{301}水"), ("pÉ\u{2009}\u{200b}", "pÉ\u{2009}\u{200b}")] {
            let width = AhemTextMeasurer.measure_width(&spec, text);
            assert_eq!(width, AhemTextMeasurer.measure_width(&spec, glyphs));
            assert_eq!(measurer.measure_width(&spec, text), width);
            assert_eq!(measurer.font_metrics(&spec), AhemTextMeasurer.font_metrics(&spec));
            let plain = FontSpec { letter_spacing: 0.0, word_spacing: 0.0, ..spec.clone() };
            let expected = draw(&empty, 100.0, 20.0, |list| {
                let mut x = 0.0;
                for cluster in spacing_clusters(glyphs) {
                    for ch in cluster.chars() {
                        let mut buf = [0; 4];
                        let s = ch.encode_utf8(&mut buf);
                        run(list, x, s, &plain, Default::default());
                        x += AhemTextMeasurer.measure_width(&plain, s);
                    }
                    x += spec.cluster_spacing(cluster);
                }
            });
            for res in [&empty, &unrelated] {
                let fb = draw(res, 100.0, 20.0, |l| run(l, 0.0, text, &spec, Default::default()));
                assert_eq!(fb, expected, "glyph positions for {text:?} in {:?}", spec.families);
            }
        }
    }
}

/// A one-contour TrueType rectangle in font units (y up), four on-curve points.
fn rect_glyph(x0: i16, y0: i16, x1: i16, y1: i16) -> Vec<u8> {
    let mut g = words(&[1, x0 as u16, y0 as u16, x1 as u16, y1 as u16, 3, 0]);
    g.extend([1; 4]);
    g.extend(words(&[x0, 0, x1 - x0, 0, y0, y1 - y0, 0, y0 - y1].map(|d| d as u16)));
    g
}

/// A TrueType face with short `loca` offsets: `(advance, outline)` per glyph from ID 0.
fn glyf_face(cmap: Vec<u8>, glyphs: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let (mut loca, mut glyf) = (vec![0u16], Vec::new());
    for (_, g) in glyphs {
        glyf.extend(g);
        loca.push((glyf.len() / 2) as u16);
    }
    let advances: Vec<u16> = glyphs.iter().map(|g| g.0).collect();
    sfnt_tables(cmap, &advances, None, vec![(b"loca", words(&loca)), (b"glyf", glyf)])
}

#[test]
fn cff_charstrings_distinguish_blank_and_filled_glyphs() {
    // Type 2 charstrings. Only B (glyph 3) draws a half-em square.
    let cff = vec![
        1, 0, 4, 4, 0, 1, 1, 1, 2, b'F', // header and Name INDEX
        0, 1, 1, 1, 3, 160, 17, 0, 0, 0, 0, // Top DICT points at offset 21
        0, 6, 1, 1, 2, 3, 4, 21, 22, 23, 14, 14, 14,
        139, 139, 21, 248, 136, 139, 139, 248, 136, 252, 136, 139, 139, 252, 136, 5, 14, 14, 14,
    ];
    let mut data = sfnt_tables(cmap(&[(3, 1, cmap4())]), &[500; 6], None, vec![(b"CFF ", cff)]);
    data[..4].copy_from_slice(b"OTTO");
    let mut res = SoftwareResources::default();
    assert!(res.fonts.put(1, "Example", 400, 400, false, &[], &data));
    let spec = font(&["Example"], 20.0);
    let fb = draw(&res, 20.0, 20.0, |list| run(list, 0.0, "AB", &spec, Default::default()));
    assert_eq!(fb.pixel(1, 10), Color::WHITE);
    assert_eq!(fb.pixel(18, 10), Color::BLACK);
}

#[test]
fn variation_sequence_matching_precedes_base_character_fallback() {
    // VS1 selects the normal glyph for A, an alternate for B, and has no X entry.
    let variations = vec![
        0, 14, 0, 0, 0, 38, 0, 0, 0, 1,
        0, 0xfe, 0, 0, 0, 0, 21, 0, 0, 0, 29,
        0, 0, 0, 1, 0, 0, b'A', 0,
        0, 0, 0, 1, 0, 0, b'B', 0, 4,
    ];
    let map = cmap(&[(3, 1, cmap4()), (0, 5, variations)]);
    let alternate = sfnt(map, &[500, 500, 500, 500, 1000, 500], None);
    let mut m = SoftwareTextMeasurer::default();
    assert!(m.fonts.put(1, "Plain", 400, 400, false, &[], &bmp_face(250, "Plain")));
    assert!(m.fonts.put(2, "Variants", 400, 400, false, &[], &alternate));
    let spec = font(&["Plain", "Variants"], 20.0);
    assert_eq!(m.measure_width(&spec, "AB"), 10.0);
    assert_eq!(m.measure_width(&spec, "A\u{fe00}B\u{fe00}"), 30.0);
    assert_eq!(m.measure_width(&spec, "A\u{fe01}X\u{fe00}"), 10.0);
    assert!(m.fonts.put(2, "Variants", 400, 400, false, &[(65, 65)], &alternate));
    assert_eq!(m.measure_width(&spec, "A\u{fe00}B\u{fe00}"), 15.0);
}

#[test]
fn shaping_tries_a_composed_glyph_before_mark_fallback() {
    let rect = rect_glyph(0, 0, 100, 500);
    let len = (rect.len() / 2) as u16;
    let map = cmap12(&[(0x63, 0x63, 2), (0x10d, 0x10d, 3)]);
    let data = sfnt_tables(cmap(&[(3, 10, map)]), &[500, 500, 500, 800], None, vec![
        (b"GPOS", words(&[1, 0, 10, 12, 14, 0, 0, 0])),
        (b"glyf", rect.repeat(2)), (b"loca", words(&[0, 0, 0, len, 2 * len, 2 * len, 2 * len])),
    ]);
    let mut res = SoftwareResources::default();
    assert!(res.fonts.put(1, "Example", 400, 400, false, &[], &data));
    let spec = font(&["Example", "Ahem"], 20.0);
    let mut m = res.text_measurer();
    assert_eq!(m.measure_width(&spec, "c\u{30c}"), 16.0);
    assert_eq!(m.measure_width(&spec, "c\u{30a}"), 30.0);
}

#[test]
fn shaped_marks_without_a_space_anchor_stay_over_the_space() {
    // A blank half-em space, two zero-advance marks and no applicable GPOS lookup.
    let rect = rect_glyph(0, 0, 100, 500);
    let len = (rect.len() / 2) as u16;
    let map = cmap12(&[(0xa0, 0xa0, 1), (0x654, 0x654, 2), (0x670, 0x670, 3)]);
    let data = sfnt_tables(cmap(&[(3, 10, map)]), &[500, 500, 0, 0, 0, 0], None, vec![
        (b"GPOS", words(&[1, 0, 10, 12, 14, 0, 0, 0])),
        (b"glyf", rect.repeat(2)), (b"loca", words(&[0, 0, 0, len, 2 * len, 2 * len, 2 * len])),
    ]);
    let mut res = SoftwareResources::default();
    assert!(res.fonts.put(1, "Example", 400, 400, false, &[], &data));
    let spec = font(&["Example"], 20.0);
    for text in ["\u{a0}\u{654}\u{670}", "\u{a0}\u{670}\u{654}"] {
        assert_eq!(res.text_measurer().measure_width(&spec, text), 10.0);
        let fb = draw(&res, 20.0, 20.0, |list| run(list, 0.0, text, &spec, Default::default()));
        assert_eq!(fb.pixel(4, 10), Color::BLACK);
        assert_eq!(fb.pixel(10, 10), Color::WHITE);
    }
}

#[test]
fn shaped_faces_keep_the_display_lists_visual_hebrew_order() {
    let left = rect_glyph(0, 0, 100, 500);
    let right = rect_glyph(400, 0, 500, 500);
    let len = (left.len() / 2) as u16;
    let data = sfnt_tables(cmap(&[(3, 10, cmap12(&[(0x05d0, 0x05d1, 2)]))]), &[500; 6], None, vec![
        (b"kern", words(&[0, 1, 0, 20, 1, 1, 6, 0, 0, 2, 3, (-200i16) as u16])),
        (b"glyf", [left, right].concat()), (b"loca", words(&[0, 0, 0, len, 2 * len, 2 * len, 2 * len])),
    ]);
    let mut res = SoftwareResources::default();
    assert!(res.fonts.put(1, "Example", 400, 400, false, &[], &data));
    let spec = font(&["Example"], 20.0);
    let fb = draw(&res, 20.0, 20.0, |list| run(list, 0.0, "אב", &spec, Default::default()));
    assert_eq!(fb.pixel(0, 10), Color::BLACK);
    assert_eq!(fb.pixel(18, 10), Color::BLACK);
}

#[test]
fn kerning_adjusts_both_width_and_second_glyph_position() {
    // A and B have identical outlines and a horizontal kern pair of -0.2em.
    let kern = words(&[0, 1, 0, 20, 1, 1, 6, 0, 0, 2, 3, (-200i16) as u16]);
    let rect = rect_glyph(0, 0, 100, 500);
    let len = (rect.len() / 2) as u16;
    let data = sfnt_tables(cmap(&[(3, 1, cmap4())]), &[500; 6], None, vec![
        (b"kern", kern), (b"glyf", rect.repeat(2)), (b"loca", words(&[0, 0, 0, len, 2 * len, 2 * len, 2 * len])),
    ]);
    let mut res = SoftwareResources::default();
    assert!(res.fonts.put(1, "Example", 400, 400, false, &[], &data));
    let spec = font(&["Example"], 20.0);
    let mut m = res.text_measurer();
    assert_eq!(m.measure_width(&spec, "AB"), 16.0);
    assert_eq!(m.measure_width(&spec, "BA"), 20.0);
    let fb = draw(&res, 20.0, 20.0, |list| run(list, 0.0, "AB", &spec, Default::default()));
    assert_eq!(fb.pixel(6, 10), Color::BLACK);
    assert_eq!(fb.pixel(10, 10), Color::WHITE);
}

#[test]
fn fallback_ink_uses_weight_and_stance_at_fixed_advance() {
    let res = SoftwareResources::default();
    let regular = font(&["sans-serif"], 40.0);
    let draw_i = |spec: &FontSpec| draw(&res, 30.0, 40.0, |list| run(list, 0.0, "I", spec, Default::default()));
    let plain = draw_i(&regular);
    let bold = draw_i(&FontSpec { weight: 700, ..regular.clone() });
    let italic = draw_i(&FontSpec { italic: true, ..regular });
    let ink = |fb: &RgbaFramebuffer| fb.rgba.chunks_exact(4).map(|p| u32::from(255 - p[0])).sum::<u32>();
    assert!(ink(&bold) > ink(&plain));
    assert_ne!(italic, plain);
}

#[test]
fn sfnt_context_selects_same_face_and_equal_advance_forms_have_distinct_ink() {
    // Ar: beh isolated (left half ink) and initial (right half ink) share one advance; final
    // is wider; no medial. Its unicode-range covers only source letters, not their forms.
    let ar = glyf_face(cmap(&[(3, 10, cmap12(&[(0x627, 0x627, 5), (0x628, 0x628, 1), (0x644, 0x644, 4),
        (0xFE90, 0xFE90, 3), (0xFE91, 0xFE91, 2), (0xFEFB, 0xFEFB, 6)]))]), &[(1000, Vec::new()),
        (500, rect_glyph(0, 0, 250, 500)), (500, rect_glyph(250, 0, 500, 500)), (750, rect_glyph(0, 0, 750, 500)),
        (300, rect_glyph(0, 0, 300, 800)), (200, rect_glyph(0, 0, 200, 700)), (400, rect_glyph(0, 0, 400, 900))]);
    let wide = sfnt(cmap(&[(3, 10, cmap12(&[(0x627, 0x628, 1), (0xFE91, 0xFE92, 1)]))]), &[1000, 900], None);
    let mut res = SoftwareResources::default();
    assert!(res.fonts.put(1, "Ar", 400, 400, false, &[(0x627, 0x628), (0x644, 0x644)], &ar));
    assert!(res.fonts.put(2, "Wide", 400, 400, false, &[], &wide));
    let spec = font(&["Ar", "Wide"], 20.0);
    let mut m = res.text_measurer();
    for (text, width, why) in [("ب", 10.0, "isolated"), ("ب\u{200D}", 10.0, "initial form from the source face"),
        ("\u{200D}ب", 15.0, "final"), ("\u{200D}ب\u{200D}", 10.0, "a missing medial keeps the base, never Wide's"),
        ("\u{FE91}", 18.0, "a literal form selects a face by its own scalar"), ("بب", 25.0, "initial + final"),
        ("لا", 8.0, "lam-alef ligature, alef consumed"), ("ل\u{200C}ا", 10.0, "ZWNJ keeps both letters")] {
        assert_eq!(m.measure_width(&spec, text), width, "{why}: {text:?}");
    }
    // Ink on row 10 (baseline at 0.8em = 16, outlines 0.5em tall): equal advances, distinct outlines.
    let black = |res: &SoftwareResources, text: &str| -> Vec<u32> {
        let fb = draw(res, 30.0, 20.0, |l| run(l, 0.0, text, &spec, Default::default()));
        (0..30).filter(|&x| fb.pixel(x, 10) == Color::BLACK).collect()
    };
    assert_eq!(black(&res, "ب"), (0..5).collect::<Vec<_>>());
    assert_eq!(black(&res, "ب\u{200D}"), (5..10).collect::<Vec<_>>(), "the initial form has its own ink");
    assert_eq!(black(&res, "بب"), [(0..15).collect::<Vec<_>>(), (20..25).collect()].concat(),
        "logical order arrives at the left edge; the first (initial) cluster ends at the right");
    assert_eq!(black(&res, "لا"), (0..8).collect::<Vec<_>>(), "the ligature draws once");
    // An alef that selects another face does not ligate with Ar's lam.
    assert!(res.fonts.put(1, "Ar", 400, 400, false, &[(0x628, 0x628), (0x644, 0x644)], &ar));
    assert_eq!(res.text_measurer().measure_width(&spec, "لا"), 24.0, "initial lam base 6 + Wide alef 18");
}
