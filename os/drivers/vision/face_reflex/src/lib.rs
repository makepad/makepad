//! A fast reflex for a robot's head: it finds faces, sees whose lips move with the sound it hears, and turns the head
//! to them. Who somebody is, and what they say, is for larger models elsewhere.
//!
//! - [`UltraFace`] finds the faces in a picture.
//! - [`LipSyncTracker`] follows them from picture to picture and compares each mouth with the sound.
//! - [`ActiveSpeakerReflex`] decides whom to look at, and [`HeadGazeController`] turns the head there smoothly.
//!
//! The first two belong to whoever has the pictures, and the last two to the loop that moves the head, which may be
//! on another core: an [`Observation`] is all that passes between them.
//!
//! DOD budget:
//! - Layout: weights and values in flat buffers, tracks and bearings in fixed arrays of small `Copy` structs.
//! - Alloc/lock: none for a picture or a step. Only [`UltraFace::from_onnx`] and [`UltraFace::scratch`] allocate.
//! - Reuse: values that are not alive at the same time share a buffer.
//! - Forbid: copies of a picture, pictures between that only change the format, name lookups after the file is read.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod gaze;
pub mod lip_sync;
mod math;
pub mod ultraface;

#[cfg(test)]
mod tests;
/// What the tests in here and those in `tests/` share.
#[cfg(test)]
mod test_onnx;

pub use gaze::{ActiveSpeakerReflex, HeadGazeController, Phase, ReflexConfig, ReflexStatus};
pub use lip_sync::{LipSyncTracker, LipVerdict, Observation, Seen, MAX_TRACKS};
pub use math::sqrt_f32;
pub use ultraface::{FaceBox, Faces, UltraFace, UltraFaceScratch, MAX_FACES};
