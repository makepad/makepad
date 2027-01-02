use std::fmt;
use std::ops::Range;

/// Why a computation has no value. Every failure a user's input can cause is one of these.
#[derive(Clone, Debug, PartialEq)]
pub enum MathsError {
    /// Source text that is not an expression, with the bytes at fault.
    Parse { span: Range<usize>, message: String },
    DivisionByZero,
    /// Two dimensions that had to agree, each as text (`m [length]`).
    Dimension { action: &'static str, left: String, right: String },
    UnknownUnit(String),
    /// An argument outside a function's domain.
    Domain(String),
    /// An argument of the wrong shape or type.
    Argument(String),
    /// The evaluation used up its fuel.
    OutOfFuel,
    /// The expression nests deeper than the evaluator follows.
    TooDeep,
    Cancelled,
    /// A method that did not reach an answer.
    NoAnswer(String),
    /// An error of the running text, with its line from 1 (0: unknown).
    Script { line: u32, message: String },
}

impl MathsError {
    pub fn parse(span: Range<usize>, message: impl Into<String>) -> Self {
        MathsError::Parse { span, message: message.into() }
    }

    /// The evaluation was stopped (fuel, depth, cancel): no caller may take it for an answer.
    pub fn is_stop(&self) -> bool {
        matches!(self, MathsError::OutOfFuel | MathsError::TooDeep | MathsError::Cancelled)
    }
}

impl fmt::Display for MathsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MathsError::Parse { span, message } => write!(f, "{message} (at {}..{})", span.start, span.end),
            MathsError::DivisionByZero => f.write_str("division by zero"),
            MathsError::Dimension { action, left, right } => write!(f, "cannot {action}: {left} and {right} have different dimensions"),
            MathsError::UnknownUnit(name) => write!(f, "`{name}` is not a known unit"),
            MathsError::Domain(m) | MathsError::Argument(m) | MathsError::NoAnswer(m) => f.write_str(m),
            MathsError::Script { line: 0, message } => f.write_str(message),
            MathsError::Script { line, message } => write!(f, "{message} (line {line})"),
            MathsError::OutOfFuel => f.write_str("stopped: the evaluation used up its budget"),
            MathsError::TooDeep => f.write_str("stopped: the expression nests too deeply"),
            MathsError::Cancelled => f.write_str("cancelled"),
        }
    }
}

impl std::error::Error for MathsError {}

pub type Result<T> = std::result::Result<T, MathsError>;
