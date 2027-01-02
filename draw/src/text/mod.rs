#![cfg_attr(relax, relax(hot))]

pub mod color;
pub mod font;
pub mod font_family;
pub mod fonts;
pub mod layouter;
pub mod line_break;
mod line_break_data;
pub mod loader;
mod lru;
#[cfg(target_arch = "wasm32")]
pub mod rasterizer;
#[cfg(not(target_arch = "wasm32"))]
#[path = "rasterizer_hal.rs"]
pub mod rasterizer;
pub mod scan;
pub mod selection;
pub mod shaper;
#[cfg(any(target_arch = "wasm32", test))]
pub mod web_fallback;
pub mod slice;
pub mod slug_atlas;
pub mod system_fallback;
pub(crate) mod system_faces;

// The font tables, outlines and rasterisation live in `makepad-font-core`, shared with the HAL's
// font service; these paths stay the text stack's.
pub use makepad_font_core::{font_atlas, font_face, font_files, geom, glyph_outline, glyph_raster_image, image, intern, msdfer, num, sdfer, system_fonts};
pub mod substr;

pub mod async_labels;
