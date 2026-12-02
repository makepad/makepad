//! A raw identifier is no name in a format string (rustc_parse_format: "raw identifiers are not
//! supported", with the help to remove the `r#`); the capture of a keyword-named binding is
//! written without it (format_capture_keywords.rs).
// rejects: raw identifiers are not supported
pub fn run() -> String {
    let r#loop = 1;
    format!("{r#loop}")
}
