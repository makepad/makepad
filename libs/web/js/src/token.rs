//! Tokens of the ECMAScript lexical grammar (ECMA-262 §12).

use crate::atom::Atom;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kw {
    Var,
    Const,
    Function,
    Return,
    If,
    Else,
    For,
    While,
    Do,
    Break,
    Continue,
    Switch,
    Case,
    Default,
    Throw,
    Try,
    Catch,
    Finally,
    New,
    Delete,
    Typeof,
    Instanceof,
    In,
    Void,
    This,
    Null,
    True,
    False,
    Class,
    Extends,
    Super,
    Debugger,
    Import,
    Export,
    With,
    /// Reserved words without statement grammar.
    Reserved,
}

impl Kw {
    pub fn from_str(s: &str) -> Option<Kw> {
        Some(match s {
            "var" => Kw::Var,
            "const" => Kw::Const,
            "function" => Kw::Function,
            "return" => Kw::Return,
            "if" => Kw::If,
            "else" => Kw::Else,
            "for" => Kw::For,
            "while" => Kw::While,
            "do" => Kw::Do,
            "break" => Kw::Break,
            "continue" => Kw::Continue,
            "switch" => Kw::Switch,
            "case" => Kw::Case,
            "default" => Kw::Default,
            "throw" => Kw::Throw,
            "try" => Kw::Try,
            "catch" => Kw::Catch,
            "finally" => Kw::Finally,
            "new" => Kw::New,
            "delete" => Kw::Delete,
            "typeof" => Kw::Typeof,
            "instanceof" => Kw::Instanceof,
            "in" => Kw::In,
            "void" => Kw::Void,
            "this" => Kw::This,
            "null" => Kw::Null,
            "true" => Kw::True,
            "false" => Kw::False,
            "class" => Kw::Class,
            "extends" => Kw::Extends,
            "super" => Kw::Super,
            "debugger" => Kw::Debugger,
            "import" => Kw::Import,
            "export" => Kw::Export,
            "with" => Kw::With,
            "enum" => Kw::Reserved,
            _ => return None,
        })
    }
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
