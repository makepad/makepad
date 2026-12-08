pub mod glyph;
pub mod helpers;
pub mod render;

pub use glyph::emit_svg_to_glyph;
pub use helpers::{
    compute_doc_bounds, doc_base_transform, resolve_svg_walk, walk_svg_scene, ResolvedLeaf,
};
pub use makepad_svg::animate;
pub use makepad_svg::document::*;
pub use makepad_svg::parse::{parse_svg, parse_svg_with, SvgError, SvgLimits, SvgParseOptions};
pub use makepad_svg::path::{FillRule, LineCap, LineJoin};
pub use makepad_svg::path_data::parse_path_data;
pub use makepad_svg::resolve::SvgBudget;
pub use makepad_svg::transform::parse_transform;
pub use makepad_svg::units::viewbox_transform;
pub use makepad_svg::values::viewbox_matrix;
pub use render::{render_svg, render_svg_with_budget};
