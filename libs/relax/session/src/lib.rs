//! Compilation inputs shared by every compiler layer.

// memo_local! declares its thread-locals through this path: on Android they take no pthread key
// each (libs/thread_local)
#[doc(hidden)]
pub use ::makepad_thread_local as __thread_local;

pub mod aot;
pub mod clock;
pub mod options;
pub mod phase;
pub mod sip;
pub mod memo_local;
pub mod store_floor;
pub mod store_file;
pub use relax_api_phase::sync;
/// The one Win32 declaration module of makepad run; every relax crate depends on relax-session.
#[cfg(windows)]
pub mod win32;
pub use options::{Options, RuntimeOptions};

/// Immutable compiler and execution policy for one driver invocation.
/// rustc: compiler/rustc_session/src/session.rs:90-93.
#[derive(Default)]
pub struct Session {
    pub options: Options,
    pub runtime: RuntimeOptions,
}

/// Decodes the 32 hexadecimal digits emitted by the source-stamp build script.
pub const fn parse_src_stamp(s: &str) -> u128 {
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

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub unsafe fn reset_statics() {
    sip::reset_statics();
}

/// The statics `reset_static` restored, for the test that runs twice in one process: their padding
/// holds whatever the move left, so comparing their bytes says nothing. `None`: nobody asks.
pub static RESETS: std::sync::Mutex<Option<Vec<(usize, usize)>>> = std::sync::Mutex::new(None);

fn note_reset(at: usize, size: usize) {
    if let Some(list) = RESETS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        list.push((at, size));
    }
}

/// A static back to `value`, what it starts a process with: the old value is dropped. For a run's
/// end in place, when no thread of the run is left that could be using it.
///
/// # Safety
/// Nothing else reads or writes `slot` meanwhile.
pub unsafe fn reset_static<T>(slot: &'static T, value: T) {
    drop(std::ptr::replace(slot as *const T as *mut T, value));
    note_reset(slot as *const T as usize, std::mem::size_of::<T>());
}
