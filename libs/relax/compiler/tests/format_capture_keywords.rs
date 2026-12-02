//! A format string's implicit capture names a binding that is a raw identifier when the name is
//! a keyword: `{loop}` captures `r#loop` (rustc format.rs builds the capture as `expr_ident`, an
//! identifier, never a keyword). `self` stays the path keyword. The synced solidcore kernel's
//! `eval/agreement.rs` writes `write!(f, "face {face} loop {loop}")` for a `r#loop` field.
use std::fmt;

enum Record {
    Use { face: u32, r#loop: u32, position: u32 },
    Loop { face: u32, r#loop: u32 },
}

impl fmt::Display for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Record::Use { face, r#loop, position } => write!(f, "face {face} loop {loop} use {position}"),
            Record::Loop { face, r#loop } => write!(f, "face {face} loop {loop}"),
        }
    }
}

struct Named(&'static str);

impl fmt::Display for Named {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl Named {
    fn shown(&self) -> String {
        format!("[{self}]")
    }
}

#[test]
fn keyword_named_captures_are_raw_identifiers() {
    let r#loop = 3;
    let r#match = "m";
    let r#type = 'T';
    let r#fn = 1.5;
    let r#async = true;
    let r#dyn = -2;
    let r#true = 7;
    assert_eq!(format!("{loop} {match} {type} {fn} {async} {dyn} {true}"), "3 m T 1.5 true -2 7");
    assert_eq!(format!("{loop:>4}|{match:?}|{type:<3}|"), "   3|\"m\"|T  |");
    assert_eq!(Record::Use { face: 1, r#loop: 2, position: 3 }.to_string(), "face 1 loop 2 use 3");
    assert_eq!(Record::Loop { face: 4, r#loop: 5 }.to_string(), "face 4 loop 5");
    assert_eq!(Named("n").shown(), "[n]");
}
