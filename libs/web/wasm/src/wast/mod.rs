//! A WebAssembly spec-test (`.wast`) runner for this engine, with its own text-format encoder.
//!
//! Text modules are encoded to the standard binary format, so every spec module goes through
//! [`crate::compile`] (decode and validate) exactly as a browser-loaded module would. Scripts
//! are executed on [`crate::WasmStore`] with [`crate::Invocation`]; start functions run as
//! ordinary invocations after `link` and `initialize`.
//!
//! Text-level errors are reported as [`WatError::Malformed`]; text the encoder does not
//! implement (GC type definitions and instructions, exceptions, threads) is reported as
//! [`WatError::Unsupported`] and never counts as a pass.

pub mod lexer;
pub mod num;
pub mod opcodes;
pub mod script;
pub mod values;
pub mod wat;
mod instr;
#[cfg(test)]
mod tests;

pub use script::{run_script, run_script_with_jit, trap_matches, Check, ScriptOutcome, Status};

/// Why a text module could not be encoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatError {
    /// The text is not well-formed WebAssembly text.
    Malformed(String),
    /// Well-formed text that uses something this encoder does not implement.
    Unsupported(String),
}

impl std::fmt::Display for WatError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WatError::Malformed(m) => write!(out, "malformed: {m}"),
            WatError::Unsupported(m) => write!(out, "unsupported: {m}"),
        }
    }
}

impl std::error::Error for WatError {}

/// Encodes a text module, either `(module ...)` or a bare list of module fields.
pub fn wat_to_wasm(text: &str) -> Result<Vec<u8>, WatError> {
    let sexprs = lexer::read(text.as_bytes())?;
    if let [m] = sexprs.as_slice() {
        if m.is("module") {
            let list = m.list().unwrap();
            let start = if list.get(1).and_then(lexer::Sexpr::id).is_some() { 2 } else { 1 };
            return wat::encode_module(&list[start..]).map(|e| e.bytes);
        }
    }
    wat::encode_module(&sexprs).map(|e| e.bytes)
}
