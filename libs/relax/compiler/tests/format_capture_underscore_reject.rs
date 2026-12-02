//! A lone `_` is no argument name in a format string (rustc_parse_format: "invalid argument name
//! `_`"), though a name may start with one.
// rejects: invalid argument name `_`
pub fn run() -> String {
    let _x = 1;
    format!("{_x} {_}")
}
