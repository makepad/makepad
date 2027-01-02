//! Immutable compiler metadata. A checked root pins one ordered recipe and its
//! directory. Only the segment selected by a lookup needs to be read.
//! Source text and parsed files belong to the frontend's scoped file handles.
#![forbid(unsafe_code)]

#[macro_use]
mod codec;
mod dictionary;
mod identity;
mod recipe;
mod terms;
mod trait_index;
mod macro_replay;
mod schema;
mod store;
mod reader;
mod bridge;
mod projection;
mod demand;
mod base;
mod writer;

pub use codec::Error;
pub use identity::*;
pub use recipe::*;
pub(crate) use recipe::PoolRevision;
pub use trait_index::*;
pub use macro_replay::*;
pub use schema::*;
pub use store::*;
pub use reader::*;
pub use bridge::*;
pub use projection::*;
pub use demand::*;
pub use writer::*;
pub(crate) use base::StdBase;

#[cfg(test)]
mod tests;
