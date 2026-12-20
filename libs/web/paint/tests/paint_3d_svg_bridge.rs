#![forbid(unsafe_code)]
//! HTML boxes that name SVG `<filter>`, `<clipPath>` and `<mask>` elements of the document's
//! `<defs>` picture, through the software rasterizer.

use makepad_web_paint::{rasterize_display_list, RgbaFramebuffer, SoftwareResources};
use makepad_web_types::{BorderRadii, ClipShape, Color, DisplayItem, DisplayList, Plane3DData, Point, Rect, Size, SvgClipPathData, SvgFilterData, SvgHandle, SvgMaskData, Transform3DData};

const GREEN: Color = Color::rgb(0, 128, 0);
const RED: Color = Color::rgb(255, 0, 0);

fn defs(svg: &str) -> SoftwareResources {
    let mut res = SoftwareResources::default();
    res.put_svg(SvgHandle::DOC_DEFS, &format!("<svg xmlns=\"http://www.w3.org/2000/svg\">{svg}</svg>"));
    res
}

fn draw(items: Vec<DisplayItem>, res: &SoftwareResources) -> RgbaFramebuffer {
    let list = DisplayList { viewport: Size::new(120.0, 120.0), content_size: Size::ZERO, background: Color::WHITE, items, ..Default::default() };
    rasterize_display_list(&list, res)
}

fn fill(rect: Rect, color: Color) -> DisplayItem {
    DisplayItem::FillRect { rect, color, radii: BorderRadii::ZERO }
}

fn filter(bbox: Rect, chain: &str) -> DisplayItem {
    DisplayItem::from(SvgFilterData { bounds: bbox, bbox, svg: SvgHandle::DOC_DEFS, filter: chain.into(), current_color: Color::BLACK })
}

#[test]
fn svg_filter_chains_resolve_in_the_document_defs() {
    let res = defs(concat!(
        "<filter id=\"swap\" color-interpolation-filters=\"sRGB\"><feColorMatrix type=\"matrix\" ",
        "values=\"0 1 0 0 0  1 0 0 0 0  0 0 1 0 0  0 0 0 1 0\"/></filter>",
        "<filter id=\"identity\"><feColorMatrix type=\"identity\"/></filter>",
        "<filter id=\"flood\" filterUnits=\"userSpaceOnUse\" x=\"0\" y=\"0\" width=\"50\" height=\"50\" ",
        "color-interpolation-filters=\"sRGB\"><feFlood flood-color=\"green\"/></filter>",
    ));
    let bbox = Rect::new(10.0, 10.0, 40.0, 40.0);
    let run = |chain: &str, color: Color| draw(vec![filter(bbox, chain), fill(bbox, color), DisplayItem::PopFilter], &res);
    assert_eq!(run("url(\"#swap\")", RED).pixel(30, 30), Color::rgb(0, 255, 0), "red and green swap");
    assert_eq!(run("url(\"#identity\") url(\"#identity\")", GREEN).pixel(30, 30), GREEN, "a filter twice in a chain is two steps");
    assert_eq!(run("url(\"#missing\")", GREEN).pixel(30, 30), GREEN, "a missing filter leaves the content as it is");
    assert_eq!(run("url(\"#swap\") url(\"#missing\")", RED).pixel(30, 30), RED, "and so the whole chain");
    // The filter region is in the box's user space: its origin is the border box's corner.
    let flooded = draw(vec![filter(Rect::new(10.0, 10.0, 0.0, 0.0), "url(\"#flood\")"), DisplayItem::PopFilter], &res);
    assert_eq!([flooded.pixel(12, 12), flooded.pixel(58, 58), flooded.pixel(62, 62)], [GREEN, GREEN, Color::WHITE],
        "an empty box still draws what its filter makes, over the region in its user space");
}

fn clip(bbox: Rect, id: &str) -> DisplayItem {
    DisplayItem::from(SvgClipPathData { bbox, svg: SvgHandle::DOC_DEFS, clip_id: id.into() })
}

fn mask(bbox: Rect, id: &str, luminance: Option<bool>) -> DisplayItem {
    DisplayItem::from(SvgMaskData { bounds: bbox, bbox, svg: SvgHandle::DOC_DEFS, mask_id: id.into(), luminance })
}

#[test]
fn svg_clip_paths_and_masks_resolve_in_the_box_user_space() {
    let res = defs(concat!(
        "<clipPath id=\"user\"><rect x=\"10\" y=\"10\" width=\"20\" height=\"20\"/></clipPath>",
        "<clipPath id=\"obb\" clipPathUnits=\"objectBoundingBox\"><rect width=\"0.5\" height=\"1\"/></clipPath>",
        "<clipPath id=\"holes\"><path clip-rule=\"evenodd\" d=\"M0,0h40v40h-40z M10,10h20v20h-20z\"/></clipPath>",
        "<mask id=\"white\" maskUnits=\"userSpaceOnUse\" x=\"0\" y=\"0\" width=\"20\" height=\"40\">",
        "<rect width=\"100\" height=\"100\" fill=\"white\"/></mask>",
        "<mask id=\"black\" style=\"mask-type: alpha\"><rect width=\"100\" height=\"100\" fill=\"black\"/></mask>",
    ));
    let bbox = Rect::new(20.0, 20.0, 40.0, 40.0);
    let with = |push: DisplayItem, pop: DisplayItem| draw(vec![push, fill(bbox, GREEN), pop], &res);
    let user = with(clip(bbox, "user"), DisplayItem::PopClip);
    assert_eq!([user.pixel(25, 25), user.pixel(35, 35), user.pixel(55, 55)], [Color::WHITE, GREEN, Color::WHITE],
        "userSpaceOnUse clips from the border box's corner");
    let obb = with(clip(bbox, "obb"), DisplayItem::PopClip);
    assert_eq!([obb.pixel(30, 50), obb.pixel(50, 50)], [GREEN, Color::WHITE], "objectBoundingBox clips by fractions of the box");
    let holes = with(clip(bbox, "holes"), DisplayItem::PopClip);
    assert_eq!([holes.pixel(25, 25), holes.pixel(40, 40)], [GREEN, Color::WHITE], "clip-rule evenodd leaves the inner square out");
    let missing = with(clip(bbox, "missing"), DisplayItem::PopClip);
    assert_eq!(missing.pixel(40, 40), GREEN, "a missing clipPath does not clip");
    let white = with(mask(bbox, "white", None), DisplayItem::PopMask);
    assert_eq!([white.pixel(30, 40), white.pixel(50, 40)], [GREEN, Color::WHITE], "a white luminance mask shows its region only");
    let black = with(mask(bbox, "black", None), DisplayItem::PopMask);
    assert_eq!(black.pixel(40, 40), GREEN, "mask-type alpha keeps opaque black");
    let black = with(mask(bbox, "black", Some(true)), DisplayItem::PopMask);
    assert_eq!(black.pixel(40, 40), Color::WHITE, "mask-mode luminance overrides mask-type: black hides");
    let missing = with(mask(bbox, "missing", None), DisplayItem::PopMask);
    assert_eq!(missing.pixel(40, 40), Color::WHITE, "a missing mask hides the box");
}

#[test]
fn obb_clip_path_transform_applies_in_user_space() {
    let cp = r#"<clipPath id="cp" clipPathUnits="objectBoundingBox" transform="translate(50,0)"><rect width="0.5" height="1"/></clipPath>"#;
    let mut res = defs(cp);
    let bbox = Rect::new(0.0, 0.0, 100.0, 100.0);
    let html = draw(vec![clip(bbox, "cp"), fill(bbox, GREEN), DisplayItem::PopClip], &res);
    assert_eq!([html.pixel(25, 50), html.pixel(75, 50)], [Color::WHITE, GREEN]);

    let svg = SvgHandle((1 << 63) | 1);
    res.put_svg(svg, &format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="120">
        <defs>{cp}</defs><rect x="20" y="10" width="100" height="80" fill="green" clip-path="url(#cp)"/></svg>"#));
    let content = draw(vec![DisplayItem::DrawSvg { rect: Rect::new(0.0, 0.0, 120.0, 120.0), svg }], &res);
    assert_eq!([content.pixel(69, 50), content.pixel(70, 50), content.pixel(119, 89), content.pixel(119, 90)],
        [Color::WHITE, GREEN, GREEN, Color::WHITE], "the translated clip starts at the SVG element's origin plus 50px");
}

#[test]
fn path_clips_snap_like_the_svg_clip_they_match() {
    let res = defs("<clipPath id=\"c\"><path d=\"M10,10h80v80h-80zM25,25h50v50h-50z\"/></clipPath>");
    let bbox = Rect::new(0.0, 0.25, 100.0, 100.0);
    let url = draw(vec![clip(bbox, "c"), fill(bbox, GREEN), DisplayItem::PopClip], &res);
    // Two closed subpaths joined by bridges, as `clip-path: path()` builds them.
    let pts = [(0., 0.), (10., 10.), (90., 10.), (90., 90.), (10., 90.), (10., 10.), (0., 0.),
        (25., 25.), (75., 25.), (75., 75.), (25., 75.), (25., 25.), (0., 0.)];
    let points = pts.iter().map(|&(x, y)| Point::new(x, y + 0.25)).collect();
    let poly = draw(vec![DisplayItem::push_clip_shape(ClipShape::Polygon { points, even_odd: false }), fill(bbox, GREEN),
        DisplayItem::PopClip], &res);
    for y in [9, 10, 89, 90] {
        assert_eq!(poly.pixel(50, y), url.pixel(50, y), "row {y}: a rectilinear path with bridges snaps to the pixel grid");
    }
}

/// Column-major `T(cx, cy) · perspective(d) · rotateY(deg) · T(-cx, -cy)`; `d = 0` means none.
fn turned(deg: f32, d: f32, cx: f32, cy: f32) -> [f32; 16] {
    let (c, s) = (deg.to_radians().cos(), deg.to_radians().sin());
    let w = if d > 0.0 { -1.0 / d } else { 0.0 };
    // Rows of the product, applied to (x - cx, y - cy, z, 1): x' = c·x + s·z, z' = -s·x + c·z, w = 1 + w·z'.
    let (zx, zz) = (-s, c);
    let ww = |k: f32| w * k;
    let cols = [[c, 0.0, zx, ww(zx)], [0.0, 1.0, 0.0, 0.0], [s, 0.0, zz, ww(zz)]];
    let mut m = [0.0f32; 16];
    for (i, col) in cols.iter().enumerate() {
        m[i * 4..i * 4 + 4].copy_from_slice(col);
    }
    // Translation column: T(cx, cy) · M · (-cx, -cy, 0, 1), with the projective w folded into x and y.
    let wc = 1.0 + ww(zx) * -cx;
    m[12] = c * -cx + cx * wc;
    m[13] = -cy + cy * wc;
    m[14] = zx * -cx;
    m[15] = wc;
    for col in 0..3 {
        m[col * 4] += cx * m[col * 4 + 3];
        m[col * 4 + 1] += cy * m[col * 4 + 3];
    }
    m
}

fn plane(matrix: [f32; 16], bounds: Rect, backface_hidden: bool, color: Color) -> Vec<DisplayItem> {
    vec![DisplayItem::from(Plane3DData { matrix, bounds, backface_hidden }), fill(bounds, color), DisplayItem::EndPlane3D]
}

fn scene(planes: Vec<Vec<DisplayItem>>) -> Vec<DisplayItem> {
    let mut items = vec![DisplayItem::PushScene3D];
    items.extend(planes.into_iter().flatten());
    items.push(DisplayItem::PopScene3D);
    items
}

fn count(fb: &RgbaFramebuffer, x: u32, color: Color) -> usize {
    (0..fb.height).filter(|&y| fb.pixel(x, y) == color).count()
}

#[test]
fn planes_project_clip_at_the_viewer_and_cull_their_backs() {
    let res = SoftwareResources::default();
    let square = Rect::new(10.0, 10.0, 100.0, 100.0);
    let identity: [f32; 16] = std::array::from_fn(|i| if i % 5 == 0 { 1.0 } else { 0.0 });
    assert_eq!(draw(scene(vec![plane(identity, Rect::new(10.5, 10.0, 50.0, 50.0), false, GREEN)]), &res),
        draw(vec![fill(Rect::new(10.5, 10.0, 50.0, 50.0), GREEN)], &res), "an identity plane draws exactly as flat content");
    let fb = draw(scene(vec![plane(turned(45.0, 200.0, 60.0, 60.0), square, false, GREEN)]), &res);
    assert!(count(&fb, 25, GREEN) > count(&fb, 85, GREEN) + 20, "perspective makes a trapezoid, taller on the near side");
    // A wide plane under strong perspective: its left part passes behind the viewer.
    let fb = draw(scene(vec![plane(turned(60.0, 50.0, 60.0, 60.0), Rect::new(-40.0, 10.0, 200.0, 100.0), false, GREEN)]), &res);
    assert_eq!([fb.pixel(5, 60), fb.pixel(70, 60), fb.pixel(100, 60)], [GREEN, GREEN, Color::WHITE],
        "what is in front of the viewer is drawn out to the horizon, the rest is clipped");
    let mut flat_z = identity;
    flat_z[10] = 0.0;
    assert_eq!(draw(scene(vec![plane(flat_z, square, false, GREEN)]), &res).pixel(60, 60), Color::WHITE,
        "a singular plane is not drawn");
    let halves = |hidden| {
        let m = turned(180.0, 0.0, 60.0, 60.0);
        let mut items = vec![DisplayItem::PushScene3D, DisplayItem::from(Plane3DData { matrix: m, bounds: square, backface_hidden: hidden })];
        items.extend([fill(Rect::new(10.0, 10.0, 50.0, 100.0), RED), fill(Rect::new(60.0, 10.0, 50.0, 100.0), GREEN)]);
        items.extend([DisplayItem::EndPlane3D, DisplayItem::PopScene3D]);
        draw(items, &res)
    };
    assert_eq!(halves(false).pixel(30, 60), GREEN, "a visible back face shows the content mirrored");
    assert_eq!(halves(true).pixel(30, 60), Color::WHITE, "a hidden back face is not drawn");
    let lone = draw(vec![DisplayItem::from(Transform3DData { matrix: turned(45.0, 200.0, 60.0, 60.0), backface_hidden: false }),
        fill(square, GREEN), DisplayItem::PopTransform3D], &res);
    assert!(count(&lone, 25, GREEN) > count(&lone, 85, GREEN) + 20, "a lone projective transform projects the same way");
}
