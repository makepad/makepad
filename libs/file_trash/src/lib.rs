#![forbid(unsafe_code)]

//! Same-volume Trash operations for file workers. All filesystem work and
//! progress callbacks run on the caller's worker, with no UI dependencies.

#[cfg(any(test, all(target_os = "linux", not(makepad_os))))]
mod freedesktop;
mod host;
mod makepados;
mod model;
mod paths;
mod quarantine;

pub use makepados::TrashStore;
pub use model::*;

/// Platform defaults and explicit roots share the same operation surface.
pub type TrashBackend = TrashStore;

#[cfg(test)]
mod tests;
