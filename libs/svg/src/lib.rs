#![forbid(unsafe_code)]

// Vector path/paint types, geometry pipeline, and tessellation
pub mod geometry;
pub mod paint;
pub mod path;
pub mod tessellate;

// SVG 2 XML/CSS/values/filter/DOM/resolver/SMIL core
pub mod animate;
pub mod color;
pub mod css;
mod defs;
pub mod document;
pub mod filter;
mod filter_parse_css;
pub mod gradient;
pub mod parse;
mod parse_defs;
pub mod path_data;
pub mod resolve;
mod scene;
pub mod style;
pub mod transform;
pub mod transform_3d;
pub mod units;
pub mod values;
pub mod xml;

pub use document::*;
pub use geometry::eval_radial_t;
pub use paint::*;
pub use parse::{parse_svg, parse_svg_with, SvgError, SvgLimits, SvgParseOptions};
pub use path::*;
pub use tessellate::*;
