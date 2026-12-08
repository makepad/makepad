// Diagnostics never panic: std's print macros panic when a write fails (ENOSPC on the session
// log in a full tmpfs /tmp aborted a fleet run inside a lazy compile, 2026-10-23), so in this
// crate every print is a write whose error is dropped. Test builds keep std's captured macros.
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! eprintln {
    ($($t:tt)*) => { stderr_line!($($t)*) };
}
/// One stderr line that never panics; for modules whose own `eprintln!` gates on diag::enabled.
/// The line (newline included) is formatted first and written in one call: stderr is
/// unbuffered, and a `write_fmt` there is one write per piece, so another thread's stdout line
/// (a test's `... FAILED`) landed inside a multi-line `report:` message in a shared log.
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! stderr_line {
    () => {{ use ::std::io::Write as _; let _ = ::std::io::stderr().write_all(b"\n"); }};
    ($($t:tt)+) => {{ use ::std::io::Write as _; let _ = ::std::io::stderr().write_all($crate::vfs::shown(&::std::fmt::format(format_args!("{}\n", format_args!($($t)+)))).as_bytes()); }};
}
#[cfg(test)]
#[allow(unused_macros)]
macro_rules! stderr_line {
    ($($t:tt)*) => { ::std::eprintln!($($t)*) };
}
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! eprint {
    ($($t:tt)+) => { $crate::vfs::write_err(format_args!($($t)+)) };
}
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! println {
    () => {{ use ::std::io::Write as _; let _ = ::std::io::stdout().write_all(b"\n"); }};
    ($($t:tt)+) => { $crate::vfs::write_out(format_args!("{}\n", format_args!($($t)+))) };
}
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! print {
    ($($t:tt)+) => { $crate::vfs::write_out(format_args!($($t)+)) };
}
