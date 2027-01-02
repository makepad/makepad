#![forbid(unsafe_code)]

//! Painting and hit testing for the MakepadOS web browser.
//!
//! [`build_display_list`] walks a laid-out [`PaintableTree`] in CSS 2.1
//! Appendix E order (stacking contexts, z-index, opacity, overflow clips)
//! and emits a `DisplayList` for the renderer. [`hit_test`] walks the same
//! order, so it returns exactly the topmost thing painted under a point.
//!
//! [`PaintableTree`]: makepad_web_layout::PaintableTree

mod anchor_scroll;
mod hit_test;
mod inline_tree;
mod painter;
mod painter_box;
mod background;
mod background_clip;
mod border_image;
mod border_shape;
mod clip_path_fn;
mod corner_shape;
mod effects;
mod mask;
mod scene_emit;
mod scene_raster;
mod scene_spatial;
pub mod shaper_catalog;
pub mod software;
mod software_arabic;
mod software_diff;
mod software_glyf;
mod spatial;
mod stacking;
mod stacking_order;
mod frame_isolation;
mod subframe;
mod text_orient;
mod text_paint;
mod windowed;
mod windowed_emit;
mod windowed_shift;

pub use effects::{filtered_bounds, shape_contains};
pub use hit_test::{hit_test, hit_test_excluding, hit_test_indexed, HitResult};
pub use painter::{build_display_list, scroll_id};
pub use painter_box::root_scrollbars;
pub use shaper_catalog::{FallbackOrder, FontFaceBytes, FontLookupRequest, ScriptFace, ShaperCatalog, SiteTextMeasurer};
pub use scene_emit::{
    EmbeddedFrame, EmitStats, PaintDamage, SceneEmission, SceneEmitter, SceneInputs, UNBOUNDED_INK,
};
pub use scene_raster::{flatten_scene, flatten_scene_with_blocks, rasterize_scene, refresh_scene_properties, refresh_scene_visibility, SceneRefresh};
pub use scene_spatial::{
    filter_reach, rounded_contains, LiveTransform, PlacedSurface, SceneHit, SceneIndex, SceneOverrides, SceneSpatial,
    ViewTransform, WheelDelta, WheelRoute, WheelStep,
};
pub use spatial::{clip_bounds, OcclusionIndex, PaintIndex};
pub use windowed::{
    build_display_list_windowed, build_display_list_windowed_with_scratch, StickyTransformSlot, WindowPaintScratch,
    WindowedDisplayList,
};
pub use windowed_shift::{
    collect_nested_scroll_rects, root_scroll_bounds, scroll_bounds, shift_display_list_root_scroll, wheel_policy, NestedScrollRect,
    LayerProperty, LayerSlot, LayoutNodeId, ScrollLayer, ScrollShiftPlan,
};
/// The plane math of 3D paint (column-major, `m[col * 4 + row]`), for renderers that draw a
/// list's planes themselves.
pub use software::transform_3d::{clipped_projection, from_affine, homography, inv3, is_singular_4x4, mul4, projected_bounds, shows_back, unproject, Mat4};
pub use software::{
    ahem_glyph_shape, diff_framebuffers, encode_ppm, is_ahem_font, parse_fuzzy_meta, rasterize_display_list,
    rasterize_surface, rasterize_svg_document, rasterize_svg_document_with_measurer, render_diff_image, rounded_rect_sdf,
    AhemGlyphShape, AhemTextMeasurer, FuzzyRange, FuzzyRule, FuzzySpec, PixelDiff, RgbaFramebuffer,
    SfntFace, SoftwareFonts, SoftwareResources, SoftwareTextMeasurer, SvgPicture,
};

/// Whether `n` skips painting and hit-testing its contents (CSS Containment 2 §4).
///
/// Non-atomic inlines and internal table boxes other than cells are exempt.
pub(crate) fn skips_node_contents(n: &makepad_web_layout::PaintNode) -> bool {
    let bs = &n.style.box_style;
    bs.skips_contents()
        && n.content != makepad_web_layout::PaintContent::Inline
        && !matches!(
            bs.display,
            makepad_web_css::Display::TableRow
                | makepad_web_css::Display::TableRowGroup
                | makepad_web_css::Display::TableHeaderGroup
                | makepad_web_css::Display::TableFooterGroup
                | makepad_web_css::Display::TableColumn
                | makepad_web_css::Display::TableColumnGroup
        )
}
