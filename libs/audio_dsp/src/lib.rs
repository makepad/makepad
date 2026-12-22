//! Dependency-free DSP for scores and decks. The synths and the state-variable
//! filter are in `libs/audio_synth`.
//!
//! [`loudness`] is the one BS.1770 loudness meter; [`grain`] is the two-grain
//! time stretch.

pub mod grain;
pub mod loudness;
