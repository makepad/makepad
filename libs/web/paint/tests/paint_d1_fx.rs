#![forbid(unsafe_code)]

use makepad_web_paint::{rasterize_display_list, SoftwareResources};
use makepad_web_types::{BorderRadii, BoxShadowData, Color, DisplayItem, DisplayList, Point, Rect, Size};

#[test]
fn shadow_spread_radius_uses_coverage_ratio() {
    // Crop to the top-left shadow arc. The original border box lies wholly outside this viewport.
    let draw = |item| rasterize_display_list(&DisplayList {
        viewport: Size::new(32.0, 32.0),
        content_size: Size::ZERO,
        background: Color::WHITE,
        items: vec![item],
        ..Default::default()
    }, &SoftwareResources::default());
    let draw_shadow = |width, radii| draw(DisplayItem::from(BoxShadowData {
        rect: Rect::new(50.0, 50.0, width, 50.0),
        offset: Point::ZERO,
        blur: 0.0,
        spread: 50.0,
        color: Color::BLACK,
        radii,
        inset: false,
    }));
    let shadow = draw_shadow(300.0, BorderRadii::all(25.0));
    // Coverage = min(50/300, 50/50) = 1/6. The adjusted radius is 75 - 50/8 * (1 - 1/216).
    let expected = draw(DisplayItem::FillRect {
        rect: Rect::new(0.0, 0.0, 400.0, 150.0),
        radii: BorderRadii::all(68.75 + 6.25 / 216.0),
        color: Color::BLACK,
    });
    assert_eq!(shadow.pixel(19, 19), Color::WHITE);
    assert_eq!(shadow.pixel(21, 20), Color::BLACK);
    assert_eq!(shadow, expected, "the antialiased arc follows the spread-adjusted radius");

    // A single rounded corner fits without scaling even when spread expands a zero-width box.
    let degenerate = draw_shadow(0.0, BorderRadii { tl: 25.0, ..BorderRadii::ZERO });
    let linear = draw(DisplayItem::FillRect {
        rect: Rect::new(0.0, 0.0, 100.0, 150.0),
        radii: BorderRadii { tl: 75.0, ..BorderRadii::ZERO },
        color: Color::BLACK,
    });
    assert_eq!(degenerate, linear, "a zero-width border box adds spread linearly to its corner radius");
}
