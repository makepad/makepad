//! codedb as a library: the inspector surface [`view::CodeDbView`], and for a
//! host that links it the module ([`module`]). The standalone binary
//! (`src/main.rs`, feature `standalone`) is the same crate with a `Window`
//! around `CodeDbView{}`.

#![forbid(unsafe_code)]

pub use makepad_widgets;

pub mod graph;
pub mod lines;
pub mod model;
pub mod module;
pub mod row;
pub mod theme;
pub mod view;
pub mod worker;

pub use module::{CodeDbModule, CODEDB_MODULE};
pub use view::CodeDbView;

use makepad_widgets::*;

/// This crate's widget families. Call after host widget registration and the
/// system stylesheet; do not register `makepad_widgets` again.
pub fn script_mod(vm: &mut ScriptVm) {
    row::script_mod(vm);
    graph::script_mod(vm);
    view::script_mod(vm);
}
