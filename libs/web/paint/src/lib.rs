#![forbid(unsafe_code)]

//! Painting and hit testing for the MakepadOS web browser.
//!
//! [`build_display_list`] walks a laid-out [`PaintableTree`] in CSS 2.1
//! Appendix E order (stacking contexts, z-index, opacity, overflow clips)
//! and emits a `DisplayList` for the renderer. [`hit_test`] walks the same
//! order, so it returns exactly the topmost thing painted under a point.
//!
//! [`PaintableTree`]: makepad_web_layout::PaintableTree

mod hit_test;
mod inline_tree;
mod painter;
mod painter_box;
mod background;
mod background_clip;
mod clip_path_fn;
mod effects;
mod mask;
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

pub use hit_test::{hit_test, hit_test_indexed, HitResult};
pub use painter::{build_display_list, scroll_id};
pub use spatial::PaintIndex;
pub use windowed::{
    build_display_list_windowed, build_display_list_windowed_with_scratch, StickyTransformSlot, WindowPaintScratch,
    WindowedDisplayList,
};
pub use windowed_shift::{
    collect_nested_scroll_rects, root_scroll_bounds, scroll_bounds, shift_display_list_root_scroll, NestedScrollRect,
    ScrollShiftPlan,
};
pub use software::{
    ahem_glyph_shape, diff_framebuffers, encode_ppm, is_ahem_font, parse_fuzzy_meta, rasterize_display_list,
    rasterize_svg_document, rasterize_svg_document_with_measurer, render_diff_image, rounded_rect_sdf,
    AhemGlyphShape, AhemTextMeasurer, FuzzyRange, FuzzyRule, FuzzySpec, PixelDiff, RgbaFramebuffer,
    SfntFace, SoftwareFonts, SoftwareResources, SoftwareTextMeasurer, SvgPicture,
};
