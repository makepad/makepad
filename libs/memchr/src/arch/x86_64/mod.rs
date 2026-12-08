/*!
Vector algorithms for the `x86_64` target.
*/

// MakepadOS's kernel saves the FXSAVE state only: its image holds no AVX code.
#[cfg(not(makepad_os))]
pub mod avx2;
pub mod sse2;

pub(crate) mod memchr;
