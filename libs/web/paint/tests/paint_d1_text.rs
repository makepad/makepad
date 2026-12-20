#![forbid(unsafe_code)]

use makepad_web_paint::{rasterize_display_list, AhemTextMeasurer, RgbaFramebuffer, SoftwareResources, SoftwareTextMeasurer};
use makepad_web_types::{Color, DisplayList, FontSpec, Point, Size, TextMeasurer};

fn draw(text: &str, font: &FontSpec, res: &SoftwareResources) -> RgbaFramebuffer {
    let mut list = DisplayList::new(Size::new(80.0, 20.0), Size::ZERO, Color::WHITE);
    list.push_text_run(Point::ZERO, f32::INFINITY, text, font, Color::BLACK, Default::default());
    rasterize_display_list(&list, res)
}

#[test]
fn composed_latin_cells_keep_their_ink_and_spacing() {
    let font = FontSpec { size_px: 20., letter_spacing: 2., ..FontSpec::with_families(&["Ahem"]) };
    let res = SoftwareResources::default();
    let mut m = res.text_measurer();
    for (pair, single) in [("E\u{301}", "É"), ("a\u{30a}", "å"), ("N\u{303}", "Ñ")] {
        assert_eq!(m.measure_width(&font, pair), 22.);
        assert_eq!(draw(pair, &font, &res), draw(single, &font, &res));
    }
    assert_eq!(m.measure_width(&font, "X\u{301}"), 42.);
}

#[test]
fn non_ahem_combining_marks_take_no_advance() {
    let mut font = FontSpec { size_px: 20.0, letter_spacing: 2.0, ..FontSpec::default() };
    let res = SoftwareResources::default();
    let mut software = SoftwareTextMeasurer::default();
    for measurer in [&mut AhemTextMeasurer as &mut dyn TextMeasurer, &mut software] {
        assert_eq!(measurer.measure_width(&font, "e\u{301}e\u{301}"), measurer.measure_width(&font, "ee"));
    }
    assert_eq!(draw("e\u{301}", &font, &res), draw("e", &font, &res), "the combining mark adds no bitmap ink");
    font.families = FontSpec::families_from_strs(&["Ahem"]);
    font.letter_spacing = 0.0;
    assert_eq!(AhemTextMeasurer.measure_width(&font, "X\u{301}"), 2.0 * font.size_px);
    assert_eq!(software.measure_width(&font, "X\u{301}"), 2.0 * font.size_px);
}

/// A format-12 cmap mapping the four visible components to one 1.2em glyph.
fn emoji_sfnt() -> Vec<u8> {
    let chars = ['♂', '😀', '🟢', '🤷'];
    let mut cmap: Vec<_> = [0u16, 1, 3, 10, 0, 12].into_iter().flat_map(u16::to_be_bytes).collect();
    let groups = chars.len() as u32;
    cmap.extend([12u16, 0].into_iter().flat_map(u16::to_be_bytes));
    cmap.extend([16 + 12 * groups, 0, groups].into_iter().flat_map(u32::to_be_bytes));
    for ch in chars {
        cmap.extend([ch as u32, ch as u32, 1].into_iter().flat_map(u32::to_be_bytes));
    }

    let mut head = vec![0; 54];
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    let mut hhea = vec![0; 36];
    hhea[34..36].copy_from_slice(&2u16.to_be_bytes());
    let mut maxp = vec![0; 32];
    maxp[..4].copy_from_slice(&0x10000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&2u16.to_be_bytes());
    let hmtx = [0u16, 0, 1200, 0].into_iter().flat_map(u16::to_be_bytes).collect();
    let tables = [(b"cmap", cmap), (b"head", head), (b"hhea", hhea), (b"hmtx", hmtx), (b"maxp", maxp)];
    let mut data = vec![0; 12 + 16 * tables.len()];
    data[..4].copy_from_slice(&0x10000u32.to_be_bytes());
    data[4..6].copy_from_slice(&(tables.len() as u16).to_be_bytes());
    for (i, (tag, bytes)) in tables.into_iter().enumerate() {
        data.resize(data.len().next_multiple_of(4), 0);
        let start = data.len() as u32;
        let record = &mut data[12 + 16 * i..][..16];
        record[..4].copy_from_slice(tag);
        record[8..12].copy_from_slice(&start.to_be_bytes());
        record[12..].copy_from_slice(&(bytes.len() as u32).to_be_bytes());
        data.extend(bytes);
    }
    data
}

#[test]
fn zwj_emoji_uses_the_base_glyph_advance_and_ink() {
    let joined = "🟢😀🤷\u{200d}♂\u{fe0f}";
    let standalone = "🟢😀🤷";
    let mut res = SoftwareResources::default();
    assert!(res.fonts.put(1, "Emoji", 400, 400, false, &[], &emoji_sfnt()));
    let font = FontSpec { size_px: 10.0, families: FontSpec::families_from_strs(&["Emoji", "Ahem"]), ..Default::default() };
    let mut measurer = res.text_measurer();
    let single = measurer.measure_width(&font, "🤷");
    assert_eq!(single, 12.0);
    assert_eq!(measurer.measure_width(&font, joined), 3.0 * single);
    for spacing in [0.0, 2.0] {
        let spaced = FontSpec { letter_spacing: spacing, ..font.clone() };
        let width = measurer.measure_width(&spaced, joined);
        assert_eq!(width, 3.0 * (single + spacing));
        // The trailing Ahem X reaches the bottom row, so its left edge records the final pen position.
        let fb = draw(&format!("{joined}X"), &spaced, &res);
        assert_eq!(fb, draw(&format!("{standalone}X"), &spaced, &res));
        assert_eq!(fb.pixel(width as u32 - 1, 9), Color::WHITE);
        assert_eq!(fb.pixel(width as u32, 9), Color::BLACK);
    }

    let synthetic = FontSpec { size_px: 10.0, ..Default::default() };
    assert_eq!(AhemTextMeasurer.measure_width(&synthetic, joined), AhemTextMeasurer.measure_width(&synthetic, standalone));
    assert_eq!(draw(joined, &synthetic, &res), draw(standalone, &synthetic, &res));
    assert_eq!(measurer.measure_width(&synthetic, "ب\u{200d}ت"), 12.0, "both Arabic letters advance");
    assert_eq!(draw("ب\u{200d}ت", &synthetic, &res), draw("بت", &synthetic, &res));

    let ahem = FontSpec { families: FontSpec::families_from_strs(&["Ahem"]), ..synthetic };
    assert_eq!(AhemTextMeasurer.measure_width(&ahem, joined), 4.0 * ahem.size_px);
    assert_eq!(measurer.measure_width(&ahem, joined), 4.0 * ahem.size_px);
    assert_eq!(draw(joined, &ahem, &res), draw("XXXX", &ahem, &res));
}
