//! The kernel executive: the policy layer above the architecture primitives that every board
//! shares. It owns time ([`timer`]); scheduling, admission and supervision join it as their
//! first consumers move over.

pub mod timer;
