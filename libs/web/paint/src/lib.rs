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
mod background;
mod effects;
mod mask;
pub mod software;
mod software_diff;
mod stacking;
mod text_paint;

pub use hit_test::{hit_test, HitResult};
pub use painter::{build_display_list, scroll_id};
pub use software::{
    ahem_glyph_shape, diff_framebuffers, encode_ppm, is_ahem_font, parse_fuzzy_meta, rasterize_display_list,
    render_diff_image, rounded_rect_sdf, AhemGlyphShape, AhemTextMeasurer, FuzzyRange, FuzzyRule, FuzzySpec,
    PixelDiff, RgbaFramebuffer, SoftwareResources,
};
