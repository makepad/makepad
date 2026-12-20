// SPDX-License-Identifier: MIT OR Apache-2.0
//! Apple9 (`G16G` / `G17`, Apple M4) shader ISA, executable launch stubs, descriptors, and
//! offline bring-up payload builders.
//!
//! Added alongside the existing `AGX2` (`G13`/`G14`) modules (`isa`, `desc`, `payload`) so
//! M1/M2/M3 support stays intact while M4 (`t8132`) uses the native `Apple9` ABI documented in
//! `docs/hw-specs/apple-m4-agx-g16g.md` §4.4.
#![forbid(unsafe_code)]

pub mod compute_isa;
pub mod desc;
pub mod hal_pass;
pub mod isa;
pub mod isa_ext;
pub mod makepad_shaders;
pub mod payload;
pub mod splash_shaders;
pub mod wm_pass;

pub use compute_isa::{validate_apple9_compute_stage, ComputeCapability, ComputeError, ComputeInstruction};
pub use desc::{
    build_apple9_cf_bindings, build_apple9_cf_bindings_linear, build_apple9_launch_stub,
    build_apple9_ppp_record, emit_apple9_cdm_direct_dispatch, emit_apple9_vdm_direct_draw,
    pack_apple9_pbe_linear, pack_apple9_sampler, pack_apple9_texture_2d,
    push_apple9_vdm_direct_draw, push_apple9_vdm_indexed_draw, push_apple9_vdm_terminate,
    write_apple9_entry_arena_header, write_apple9_entry_block, Apple9CfEntry, Apple9LaunchParams,
    Apple9LaunchStage, Apple9PppDrawState, Apple9RasterState, Apple9ShadeModel, Apple9StencilFace,
    Apple9StencilOp, Apple9VdmDrawState,
    Apple9VdmIndexedDrawState, APPLE9_CF_BINDINGS_SIZE, APPLE9_COMPUTE_GEOMETRY_GROUPS_OFFSET,
    APPLE9_COMPUTE_LAUNCH_SIZE, APPLE9_COMPUTE_RESOURCE_RECORD_SIZE, APPLE9_ENTRY_BLOCK_SIZE,
    APPLE9_ENTRY_CODE_OFFSET, APPLE9_ENTRY_HEADER_SIZE, APPLE9_GRAPHICS_LAUNCH_SIZE,
    APPLE9_PPP_RECORD_SIZE, APPLE9_SAMPLER_TABLE_STRIDE, APPLE9_TEXTURE_TABLE_STRIDE,
};
pub use hal_pass::{build_apple9_hal_draw_pass, Apple9HalDraw};
pub use isa::{
    apple9_block_export_format, apple9_tile_bytes, pack_apple9_tile_words, build_apple9_bg_clear_shader, build_apple9_compute_fill_shader, build_apple9_eot_store_shader,
    build_apple9_solid_quad_fs, build_apple9_textured_blend_fs, build_apple9_textured_quad_fs,
    build_apple9_textured_quad_vs, build_apple9_wm_quad_vs, Apple9Float2Op, Apple9Program,
};
pub use makepad_shaders::{
    Apple9CompiledShader, DRAW_COLOR_PREMUL, PANEL_STRAIGHT, TEXTURE_REPLACE,
};
pub use payload::{
    build_apple9_clear_3d_pass, build_apple9_clear_3d_pass_at, build_apple9_compute_fill_cdm,
    build_apple9_compute_fill_cdm_at, build_apple9_textured_quad_pass, Apple9Background,
};
pub use splash_shaders::{
    SPLASH_BACKDROP, SPLASH_BUTTON, SPLASH_CARD, SPLASH_CURSOR, SPLASH_PLASMA, SPLASH_ROTARY,
    SPLASH_SCOPE, SPLASH_SLIDER, SPLASH_TEXT, SPLASH_TOGGLE,
};
pub use wm_pass::{
    build_apple9_wm_scene_pass, build_apple9_wm_scene_pass_with_hal, Apple9WmDrawOp,
    Apple9WmScenePayload,
};
