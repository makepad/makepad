pub use makepad_svg::document;
pub use makepad_svg::paint::*;
pub use makepad_svg::parse;
pub use makepad_svg::path::*;
pub use makepad_svg::tessellate::*;

pub(crate) mod bands;
pub(crate) mod feather;
pub mod gradient;
pub use feather::FeatherSide;
pub use gradient::*;
mod triangulate;
pub use triangulate::*;
