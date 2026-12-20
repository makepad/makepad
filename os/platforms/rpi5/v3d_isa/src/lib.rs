//! VideoCore VII QPU assembler and Makepad draw compiler.
//! Encoding and execution contracts follow docs/hw-specs/rpi5-v3d-71-qpu-isa.md
//! and GL shader state follows docs/hw-specs/rpi5-v3d-71-gpu.md, section 5.
#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod isa;
pub mod encode;
pub mod decode;
pub mod golden;
pub mod sched;
pub mod validate;
pub mod regalloc;
pub mod compiler;

pub use compiler::*;
pub use decode::{decode, fmt_insn};
pub use encode::encode;
pub use validate::validate;
