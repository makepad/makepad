use std::{fmt, io};

pub(super) const REQUEST_CANCELLED: u64 = 0x10c;
pub(super) const MESSAGE_ERROR: u64 = 0x10e;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StreamAbort {
    MessageError(&'static str),
    HeadersTooLarge,
}

impl StreamAbort {
    pub(super) fn wire_code(self) -> u64 {
        match self {
            Self::MessageError(_) => MESSAGE_ERROR,
            Self::HeadersTooLarge => REQUEST_CANCELLED,
        }
    }
}

#[derive(Debug)]
struct Failure {
    code: u64,
    abort: Option<StreamAbort>,
    detail: io::Error,
}
impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.detail.fmt(f)
    }
}
impl std::error::Error for Failure {}
pub(super) fn with_code(code: u64, error: impl Into<io::Error>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, Failure { code, abort: None, detail: error.into() })
}
pub(super) fn code(e: &io::Error) -> u64 {
    e.get_ref().and_then(|e| e.downcast_ref::<Failure>()).map_or(0x101, |e| e.code)
}

pub(super) fn message_error(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, Failure {
        code: MESSAGE_ERROR,
        abort: Some(StreamAbort::MessageError(reason)),
        detail: io::Error::new(io::ErrorKind::InvalidData, reason),
    })
}

pub(super) fn headers_too_large() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, Failure {
        code: REQUEST_CANCELLED,
        abort: Some(StreamAbort::HeadersTooLarge),
        detail: io::Error::new(io::ErrorKind::InvalidData, "HTTP/3 headers too large"),
    })
}

pub(super) fn stream_abort(e: &io::Error) -> Option<StreamAbort> {
    e.get_ref().and_then(|e| e.downcast_ref::<Failure>()).and_then(|f| f.abort)
}
