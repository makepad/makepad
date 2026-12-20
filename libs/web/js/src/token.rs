//! Tokens of the ECMAScript lexical grammar (ECMA-262 §12).

use crate::atom::Atom;
use std::rc::Rc;

// The lexer and the atom table must agree on every keyword's spelling and index.
macro_rules! keywords {
    ($($(#[$attr:meta])* $variant:ident => $word:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Kw {
            $($(#[$attr])* $variant,)*
        }

        impl Kw {
            pub(crate) const WORDS: &[&str] = &[$($word,)*];

            pub fn from_str(s: &str) -> Option<Kw> {
                match s {
                    $($word => Some(Kw::$variant),)*
                    _ => None,
                }
            }
        }
    };
}

keywords! {
    Var => "var",
    Const => "const",
    Function => "function",
    Return => "return",
    If => "if",
    Else => "else",
    For => "for",
    While => "while",
    Do => "do",
    Break => "break",
    Continue => "continue",
    Switch => "switch",
    Case => "case",
    Default => "default",
    Throw => "throw",
    Try => "try",
    Catch => "catch",
    Finally => "finally",
    New => "new",
    Delete => "delete",
    Typeof => "typeof",
    Instanceof => "instanceof",
    In => "in",
    Void => "void",
    This => "this",
    Null => "null",
    True => "true",
    False => "false",
    Class => "class",
    Extends => "extends",
    Super => "super",
    Debugger => "debugger",
    Import => "import",
    Export => "export",
    With => "with",
    /// Reserved words without statement grammar.
    Reserved => "enum",
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum P {
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Dot,
    Semi,
    Comma,
    Colon,
    Question,
    Ellipsis,
    QuestionDot,
    Nullish,
    NullishAssign,
    AndAssign,
    OrAssign,
    Arrow,
    Lt,
    Gt,
    Le,
    Ge,
    EqEq,
    NotEq,
    EqEqEq,
    NotEqEq,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    StarStar,
    PlusPlus,
    MinusMinus,
    Shl,
    Shr,
    UShr,
    Amp,
    Pipe,
    Caret,
    Bang,
    Tilde,
    AmpAmp,
    PipePipe,
    Assign,
    PlusAssign,
    MinusAssign,
    StarAssign,
    SlashAssign,
    PercentAssign,
    StarStarAssign,
    ShlAssign,
    ShrAssign,
    UShrAssign,
    AmpAssign,
    PipeAssign,
    CaretAssign,
    At,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    PrivateIdent(Atom),
    Template { raw: Rc<str>, cooked: Option<crate::wtf16::LiteralStr>, tail: bool },
    Ident(Atom),
    Keyword(Kw, Atom),
    Num(f64),
    /// A BigInt literal without its separators and its `n`.
    BigInt(Rc<str>),
    Str(Rc<str>),
    StrUtf16(Rc<[u16]>),
    Punct(P),
    Eof,
}

#[derive(Clone, Debug)]
pub struct Token {
    pub literal_use_strict: bool,
    /// An identifier written with a `\u` escape: never a keyword, and not a
    /// contextual keyword either.
    pub escaped: bool,
    /// The early error this token is in strict code (legacy octal literals
    /// and escapes); sloppy code accepts it.
    pub strict_error: Option<&'static str>,
    pub tok: Tok,
    pub line: u32,
    pub end_line: u32,
    /// A line terminator sits between the previous token and this one (for
    /// automatic semicolon insertion).
    pub nl_before: bool,
    /// Byte range of the token in the source.
    pub start: usize,
    pub end: usize,
}

/// A SyntaxError found while lexing or parsing.
#[derive(Clone, Debug)]
pub struct ParseError {
    pub message: String,
    pub line: u32,
}
