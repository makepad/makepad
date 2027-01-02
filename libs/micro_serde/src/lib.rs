pub use makepad_micro_serde_derive::*;

/// A decoded string's text out of the tokenizer's buffer: one allocation of its length, and the
/// buffer stays for the next string. A long text takes the buffer instead of a second copy.
fn take_text(buf: &mut String) -> String {
    if buf.len() < 4096 { buf.as_str().to_owned() } else { std::mem::take(buf) }
}

#[cfg(test)]
#[path = "../../../platform/src/test_alloc.rs"]
mod test_alloc;

mod serde_bin;
pub use crate::serde_bin::*;

mod serde_json;
pub use crate::serde_json::*;

mod serde_ron;
pub use crate::serde_ron::*;
