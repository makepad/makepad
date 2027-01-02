//! SAM3 / BiRefNet / DA3 / Depth-Anything / Real-ESRGAN / Kandinsky ImageSR / FaceNet vision family.
//! Re-exports the shared exec surface so existing `crate::backend` /
//! `crate::emit_progress` / `crate::error` paths inside moved modules
//! keep compiling unchanged.

#![allow(dead_code)] // a lane crate keeps reference and debug paths beside the shipping ones
pub use makepad_ai_common::backend;
pub use makepad_ai_common::error;
pub use makepad_ai_common::metal_accel;
pub use makepad_ai_common::torch_pth;
pub use makepad_ai_common::{
    band_progress, emit_byte_progress, emit_progress, f16_word_to_f32, hook_ref,
    BoxedProgressHook, DiffusionError, ProgressHook, Result, BYTE_PROGRESS_STEP,
};

pub mod birefnet;
mod birefnet_model;
pub mod da3;
pub mod depth_anything;
pub mod face_memory;
pub mod facenet;
pub mod kandinsky_sr;
pub mod kandinsky_sr_model;
pub mod kandinsky_sr_modules;
#[cfg(any(test, feature = "validate"))]
pub mod kandinsky_sr_ref;
pub mod mapanything;
mod mapanything_heads;
pub mod mapanything_prep;
pub mod scan_scenes;
pub mod scan_eval;
mod depth_anything_temporal;
pub mod realesrgan;
mod realesrgan_model;
pub mod sam3;
mod sam3_model;

#[cfg(test)]
#[path = "../../../../../platform/src/test_alloc.rs"]
mod test_alloc;
