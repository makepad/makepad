//! relax-lex: Rust lexer and token model for Relax and native procedural macros.
//! `lexer` is Relax's lexer (source bytes -> flat `Tok` list); `tokens` is Relax's proc-macro token model
//! (TokenStream/Group/Ident/Punct/Literal/Span). Std only; this directory is copied verbatim into Relax.

// thread-locals take no pthread key each on Android (libs/thread_local)
#[macro_use(thread_local)]
extern crate makepad_thread_local;

#[macro_use]
#[path = "../../print_direct.rs"]
mod _print;

pub mod lexer;
pub mod skip_body;
pub mod packed;
pub mod tokens;
pub mod validate;

// The lexer builds independently of relax-session.
const fn parse_src_stamp(s: &str) -> u128 {
    let bytes = s.as_bytes();
    assert!(bytes.len() == 32, "source stamp must have 32 hex digits");
    let mut stamp = 0u128;
    let mut i = 0;
    while i < 32 {
        let byte = bytes[i];
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => panic!("invalid source stamp hex digit"),
        };
        stamp = (stamp << 4) | digit as u128;
        i += 1;
    }
    stamp
}

/// This crate's source stamp, folded into relax-compiler's codegen identity.
pub const SRC_STAMP: u128 = parse_src_stamp(env!("RELAX_SRC_STAMP"));

#[cfg(test)]
fn for_each_relax_source(mut check: impl FnMut(&std::path::Path, &[u8])) {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut dirs = vec![root.to_owned()];
    let mut files = 0;
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                if entry.file_name() != "target" { dirs.push(path); }
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                check(&path, &std::fs::read(&path).unwrap());
                files += 1;
            }
        }
    }
    assert!(files > 0, "missing Relax source tree");
}
