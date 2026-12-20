//! Relax's std: re-exports of Relax's core/alloc at std's paths, plus the OS modules.
//! Module wiring here is the std-core lane's; std-os adds its modules only inside the
//! marked block below (coord.md "Ownership").

pub use core::any;
pub mod arch;
pub use core::array;
pub mod ascii;
pub use core::cell;
pub use core::char;
pub use core::clone;
pub use core::cmp;
pub use core::convert;
pub use core::default;
pub use core::f32;
pub use core::f64;
pub use core::hash;
pub use core::hint;
// rustc's std::simd: core::simd plus portable-simd's std_float (StdFloat); as core::simd, only
// with relax_portable_simd
#[cfg(relax_portable_simd)]
#[allow(dead_code)]
mod std_float;
#[cfg(relax_portable_simd)]
pub mod simd {
    pub use core::simd::*;
    pub use crate::std_float::StdFloat;
}
mod sealed {
    /// This trait being unreachable from outside the crate prevents outside implementations of
    /// std's extension traits (rustc std/src/lib.rs).
    pub trait Sealed {}
}
pub use core::iter;
pub use core::marker;
pub use core::mem;
pub use core::ops;
/// rustc 1.96.0 (new_range_api): range values and their iterators.
pub use core::range;
pub use core::option;
/// std's preludes (library/std/src/prelude): std's own modules over core's (the resolver injects core's
/// into every crate; these are what `std::prelude::..` paths name). They differ from core's in the macro
/// namespace only: their `panic` is `std::panic!`, core's is `core::panic!` (rust#147319; the import
/// replay models the macro bindings, front program/rsim.rs).
pub mod prelude {
    pub mod v1 {
        pub use core::prelude::v1::*;
    }
    pub mod rust_2015 {
        pub use super::v1::*;
    }
    pub mod rust_2018 {
        pub use super::v1::*;
    }
    pub mod rust_2021 {
        pub use core::prelude::rust_2021::*;
    }
    pub mod rust_2024 {
        pub use core::prelude::rust_2024::*;
    }
}
pub use core::primitive;
pub use core::ptr;
pub use core::result;
pub use core::slice;
pub mod str {
    pub use ::alloc::str::from_boxed_utf8_unchecked;
    pub use core::str::*;
}
pub use core::i8;
pub use core::i16;
pub use core::i32;
pub use core::i64;
pub use core::i128;
pub use core::isize;
pub use core::u8;
pub use core::u16;
pub use core::u32;
pub use core::u64;
pub use core::u128;
pub use core::usize;

pub use core::borrow;
pub use core::error;
pub use core::pin;
pub use core::future;
pub use core::task;
pub use alloc::alloc;
pub use ::alloc::boxed;
pub use core::fmt;
pub use ::alloc::rc;
pub use ::alloc::string;
pub use ::alloc::vec;

/// std::intrinsics (unstable module): the intrinsics stabilized under `ptr` stay reachable here
/// (rustc library/core/src/intrinsics/mod.rs: `pub use crate::ptr::{copy, copy_nonoverlapping, write_bytes}`).
pub mod intrinsics {
    pub use core::ptr::{copy, copy_nonoverlapping, write_bytes};
}

pub mod collections {
    pub use core::collections::binary_heap;
    pub use core::collections::btree_map;
    pub use core::collections::btree_set;
    pub use core::collections::hash_map;
    pub use core::collections::hash_set;
    pub use core::collections::linked_list;
    pub use core::collections::vec_deque;
    pub use core::collections::BTreeMap;
    pub use core::collections::BTreeSet;
    pub use core::collections::BinaryHeap;
    pub use core::collections::HashMap;
    pub use core::collections::HashSet;
    pub use core::collections::LinkedList;
    pub use core::collections::TryReserveError;
    pub use core::collections::VecDeque;
    /// std's old home of `ops::Bound` (library/std/src/collections/mod.rs: deprecated since 1.26,
    /// still exported; a use of it gets no warning)
    #[doc(hidden)]
    pub use core::ops::Bound;
}

pub mod num {
    pub use core::num::FpCategory;
    pub use core::num::IntErrorKind;
    pub use core::num::NonZero;
    pub use core::num::NonZeroI128;
    pub use core::num::NonZeroI16;
    pub use core::num::NonZeroI32;
    pub use core::num::NonZeroI64;
    pub use core::num::NonZeroI8;
    pub use core::num::NonZeroIsize;
    pub use core::num::NonZeroU128;
    pub use core::num::NonZeroU16;
    pub use core::num::NonZeroU32;
    pub use core::num::NonZeroU64;
    pub use core::num::NonZeroU8;
    pub use core::num::NonZeroUsize;
    pub use core::num::ParseFloatError;
    pub use core::num::ParseIntError;
    pub use core::num::Saturating;
    pub use core::num::TryFromIntError;
    pub use core::num::Wrapping;
}

// ---- std-os modules ----
// (std-os lane: `pub mod <name>;` lines for std/std/<name>.rs or <name>/mod.rs go here)
pub mod backtrace;
pub mod env;
pub mod ffi;
pub mod fs;
pub mod io;
pub mod net;
pub mod os;
pub mod panic;
pub mod path;
pub mod process;
pub mod sync;
pub(crate) mod sys;
pub mod thread;
pub mod time;
// ---- end std-os modules ----
/// Relax-only: run-time modules (hot-reload lane)
#[cfg(not(any(relax_web, relax_standalone)))]
pub mod relax;
