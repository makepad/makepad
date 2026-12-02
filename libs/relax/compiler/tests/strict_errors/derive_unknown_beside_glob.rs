//~ msg: cannot find derive macro `DefaultNone` in this scope
//! A derive no macro in scope answers, in a crate with a glob import of a module that exports
//! no such derive: rustc's "cannot find derive macro". The glob let any derive name through
//! Relax's check (a removed derive, `DefaultNone`, passed it and failed at rustc).
mod widgets {
    pub struct Button;
}
use widgets::*;

#[derive(DefaultNone)]
pub enum Action {
    None,
}

fn main() {
    let _ = Button;
    let _ = Action::None;
}
