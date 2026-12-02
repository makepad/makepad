use std::{error, fmt, result};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    Syntax,
    TooLarge,
}

#[derive(Clone, Debug)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
    pub pos: usize,
}

impl error::Error for Error {}

impl Error {
    pub(crate) fn too_large(pos: usize, max_size: usize) -> Self {
        Self {
            kind: ErrorKind::TooLarge,
            message: format!("regex exceeds size limit of {max_size}"),
            pos,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at position {}", self.message, self.pos)
    }
}

pub type Result<T> = result::Result<T, Error>;
