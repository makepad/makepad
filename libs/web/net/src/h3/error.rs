use std::{fmt, io};

pub(super) const MESSAGE_ERROR: u64 = 0x10e;
#[derive(Debug)]
struct Failure {
    code: u64,
    detail: io::Error,
}
impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.detail.fmt(f)
    }
}
impl std::error::Error for Failure {}
pub(super) fn with_code(code: u64, error: impl Into<io::Error>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, Failure { code, detail: error.into() })
}
pub(super) fn code(e: &io::Error) -> u64 {
    e.get_ref().and_then(|e| e.downcast_ref::<Failure>()).map_or(0x101, |e| e.code)
}
