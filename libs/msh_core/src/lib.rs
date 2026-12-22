#![forbid(unsafe_code)]

//! UI-independent shell. Parse and complete without filesystem access. Own a
//! Session on a worker and share immutable result pages and CancelTokens.

pub mod ast;
pub mod lexer;
pub mod parser;
pub mod spec;
pub mod provider;
pub mod value;
pub mod formats;
pub mod http;
mod complete;
mod glob;
mod bind;
mod store;
mod stream;
mod session;
mod tools;
mod walk;
mod visual;
mod text;
mod filter;

pub use ast::*;
pub use complete::*;
pub use parser::{parse, needs_continuation};
pub use provider::*;
pub use spec::{CommandSpec, Shape, Effect, COMMANDS, command};
pub use value::*;
pub use store::*;
pub use session::*;
pub use stream::*;
pub use visual::image;

use std::{collections::BTreeMap, sync::{Arc, atomic::AtomicBool}};

#[derive(Clone, Debug, PartialEq)]
pub struct ExprHandle(pub Arc<str>);
#[derive(Clone, Debug, PartialEq)]
pub struct ProgramHandle(pub Arc<str>);
#[derive(Clone, Debug, PartialEq)]
pub struct EvalErr(pub String);

impl std::fmt::Display for EvalErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for EvalErr {}

#[derive(Clone, Debug, Default)]
pub struct SplashEvalCtx {
    pub vars: BTreeMap<String, MshValue>,
}

pub trait SplashFrontEnd: Send + Sync {
    /// Return the byte immediately following the matching closing parenthesis.
    fn scan_island(&self, src: &str, open_paren_byte: usize) -> Result<usize, ParseDiag>;
    fn check_expression(&self, src: &str, span: Span) -> Result<ExprHandle, ParseDiag>;
    fn check_program(&self, src: &str) -> Result<ProgramHandle, ParseDiag>;
    fn eval_program(&self, prog: ProgramHandle, env: &SplashEvalCtx, cancel: &AtomicBool) -> Result<MshValue, EvalErr>;
    fn eval_predicate(&self, expr: ExprHandle, row: &MshValue, env: &SplashEvalCtx, cancel: &AtomicBool) -> Result<bool, EvalErr>;
    fn eval_map(&self, expr: ExprHandle, row: &MshValue, env: &SplashEvalCtx, cancel: &AtomicBool) -> Result<MshValue, EvalErr>;
    fn interrupt(&self) {}
}
