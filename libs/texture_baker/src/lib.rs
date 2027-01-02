//! Bakes [`makepad_texture_recipe`] graphs on the GPU: float maps in fragment
//! passes, their mip chains, and BC7, BC5 or ASTC 4x4 blocks ready to upload.
//!
//! [`BakePlan::new`] lowers a recipe and may run on any thread. A [`Baker`]
//! draws the plans a few passes a frame below the pass being drawn, reads the
//! blocks back and hands out each finished [`BakedSet`].
//!
//! A baked tile is open: texel 0 follows the last one. The CPU evaluator's
//! tile of side `n + 1`, whose last row and column repeat the first, holds the
//! same texels.

#![forbid(unsafe_code)]

mod baker;
mod lower;
mod maps;
mod shaders;

pub use baker::{BakeId, BakePlan, Baker, Encoding};
pub use maps::{texture_2d, texture_array, BakedMap, BakedSet, MapFormat};
pub use shaders::script_mod;

#[cfg(test)]
mod tests;
