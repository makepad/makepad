//! Makepad's shared realtime synthesis crate.
//!
//! One DSP vocabulary for every app that makes sound from code: Stage's
//! Ironfish and its filters, the games' sound effects and vehicle engines,
//! and the instruments (piano, drums, SoundFont) a game or a score can play.
//!
//! Layers, bottom up:
//! - [`dsp`], [`delay`], [`svf`]: oscillators (PolyBLEP), ADSR, SVF/ladder
//!   filters, noise colours, delay lines, combs and all-passes.
//! - [`reverb`], [`spatial`], [`dynamics`]: rooms (with a parallel-wall
//!   slap-back), 3D placement (distance, air absorption, ITD/ILD, doppler,
//!   occlusion, per-voice early reflections) and the master bus.
//! - [`acoustics`]: room boxes and portals solved on the control thread into
//!   the bus's reverb, slap-back, early reflections and occlusion: Eyring
//!   RT60, a doorway crossfade, first-order image sources, and portal paths.
//! - [`foley`]: deterministic footsteps on seven surfaces, wet or dry, a
//!   shoe-wetness tracker, and looping rain and draught beds.
//! - [`recipe`]: a small modular sound-recipe format (layers of oscillator/
//!   noise/FM/pluck through filter and envelope) with a built-in library,
//!   writable as text or built field by field from a script object.
//! - [`engine`], [`vehicle`]: firing-pulse engine synthesis (cylinders,
//!   firing order, exhaust/intake resonances, turbo, crackle, shifts,
//!   starter), electric/turbine/rotor models, tyres, road and wind.
//! - [`instrument`], [`poly`]: the [`instrument::Instrument`] trait and a
//!   recipe poly-synth (music is Stage's scores, `makepad-stage-score`).
//! - [`kit`]: the synth kit: wavetable/granular/spectral/sample
//!   oscillators with warps and unison, envelopes, LFOs (drawn, chaos,
//!   paths), the mod matrix, the arp, the filter and effects slots, all
//!   behind one parameter schema; [`morph`]: the wavetable synth layout
//!   over it.
//! - [`bus`]: the game mixer that owns all of the above on the audio
//!   thread with fixed voice pools and graceful stealing.
//!
//! Nothing in the render path allocates, locks or does I/O.

#![cfg_attr(relax, relax(hot))]

pub mod acoustics;
pub mod bus;
#[cfg(feature = "instruments")]
pub mod concert_piano;
pub mod delay;
pub mod dsp;
pub mod dynamics;
pub mod engine;
pub mod foley;
pub mod instrument;
#[cfg(feature = "instruments")]
pub mod instruments;
pub mod ironfish;
pub mod kit;
pub mod morph;
#[cfg(feature = "instruments")]
pub mod phys_adapter;
pub mod poly;
pub mod recipe;
pub mod reverb;
pub mod spatial;
pub mod tandem;
pub mod svf;
pub mod vehicle;
pub mod wav;
#[cfg(feature = "instruments")]
pub mod waveguide_piano;

pub use instrument::{Control, Instrument};
