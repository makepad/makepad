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
mod painter;
mod painter_box;
mod background;
mod background_clip;
mod clip_path_fn;
mod effects;
mod mask;
pub mod software;
mod software_diff;
mod spatial;
mod stacking;
mod stacking_order;
mod subframe;
mod text_paint;
mod windowed;
mod windowed_emit;

pub use hit_test::{hit_test, hit_test_indexed, HitResult};
pub use painter::{build_display_list, scroll_id};
pub use spatial::PaintIndex;
pub use windowed::{
    build_display_list_windowed, build_display_list_windowed_with_scratch, StickyTransformSlot, WindowPaintScratch,
    WindowedDisplayList,
};
pub use software::{
    ahem_glyph_shape, diff_framebuffers, encode_ppm, is_ahem_font, parse_fuzzy_meta, rasterize_display_list,
    rasterize_svg_document, rasterize_svg_document_with_measurer, render_diff_image, rounded_rect_sdf,
    AhemGlyphShape, AhemTextMeasurer, FuzzyRange, FuzzyRule, FuzzySpec, PixelDiff, RgbaFramebuffer,
    SoftwareResources, SvgPicture,
};
