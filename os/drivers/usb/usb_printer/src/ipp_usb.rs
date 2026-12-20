//! HTTP/1.1 over an IPP-over-USB channel. Each channel is a persistent byte
//! stream, so a response is delimited by its framing alone. The IPP message
//! and document are the caller's bytes.

use crate::{raw_usb, PrinterError, RETRIES};
use alloc::{format, vec, vec::Vec};
use makepad_os_core::safe_hw::UsbDeviceCap;

const MAX_HEADERS: usize = 64 * 1024;
const MAX_BODY: usize = 16 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

const BAD: PrinterError = PrinterError::Protocol("invalid or oversized HTTP response");

pub(crate) fn request_head(path: &str) -> Result<Vec<u8>, PrinterError> {
    if !path.starts_with('/') || path.bytes().any(|b| b <= b' ' || b >= 127) {
        return Err(PrinterError::Protocol("invalid resource path"));
    }
    Ok(format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/ipp\r\nTransfer-Encoding: chunked\r\n\r\n"
    )
    .into_bytes())
}

pub(crate) fn write_chunk(dev: &mut impl UsbDeviceCap, ep: u8, data: &[u8]) -> Result<(), PrinterError> {
    // an empty chunk would end the body
    if data.is_empty() {
        return Ok(());
    }
    raw_usb::write_all(dev, ep, format!("{:x}\r\n", data.len()).as_bytes())?;
    raw_usb::write_all(dev, ep, data)?;
    raw_usb::write_all(dev, ep, b"\r\n")
}

struct Reader<'a, D: UsbDeviceCap> {
    dev: &'a mut D,
    ep: u8,
    buf: Vec<u8>,
    at: usize,
    end: usize,
}

impl<D: UsbDeviceCap> Reader<'_, D> {
    fn fill(&mut self) -> Result<(), PrinterError> {
        if self.at == self.end {
            self.end = raw_usb::read(self.dev, self.ep, &mut self.buf)?;
            self.at = 0;
        }
        Ok(())
    }

    fn line(&mut self, budget: &mut usize) -> Result<Vec<u8>, PrinterError> {
        let mut line = Vec::new();
        while !line.ends_with(b"\r\n") {
            self.fill()?;
            *budget = budget.checked_sub(1).ok_or(BAD)?;
            line.push(self.buf[self.at]);
            self.at += 1;
        }
        line.truncate(line.len() - 2);
        Ok(line)
    }

    fn take(&mut self, out: &mut Vec<u8>, mut n: usize) -> Result<(), PrinterError> {
        if n > MAX_BODY - out.len() {
            return Err(BAD);
        }
        while n > 0 {
            self.fill()?;
            let some = n.min(self.end - self.at);
            out.extend_from_slice(&self.buf[self.at..self.at + some]);
            self.at += some;
            n -= some;
        }
        Ok(())
    }
}

fn ascii(line: &[u8]) -> Result<&str, PrinterError> {
    core::str::from_utf8(line).map_err(|_| BAD)
}

pub(crate) fn read_response(dev: &mut impl UsbDeviceCap, ep: u8) -> Result<HttpResponse, PrinterError> {
    let mut r = Reader { dev, ep, buf: vec![0; raw_usb::TRANSFER], at: 0, end: 0 };
    let mut budget = MAX_HEADERS;
    // interim responses come before the one that counts
    for _ in 0..=RETRIES {
        let status_line = r.line(&mut budget)?;
        let mut fields = ascii(&status_line)?.split_ascii_whitespace();
        if !matches!(fields.next(), Some("HTTP/1.1" | "HTTP/1.0")) {
            return Err(BAD);
        }
        let status: u16 = fields.next().and_then(|v| v.parse().ok()).ok_or(BAD)?;
        let mut size = None;
        let mut chunked = false;
        loop {
            let header = r.line(&mut budget)?;
            if header.is_empty() {
                break;
            }
            let (key, value) = ascii(&header)?.split_once(':').ok_or(BAD)?;
            if key.eq_ignore_ascii_case("content-length") {
                if size.is_some() {
                    return Err(BAD);
                }
                size = Some(value.trim().parse::<usize>().map_err(|_| BAD)?);
            } else if key.eq_ignore_ascii_case("transfer-encoding") {
                if chunked || !value.trim().eq_ignore_ascii_case("chunked") {
                    return Err(BAD);
                }
                chunked = true;
            }
        }
        if (100..200).contains(&status) {
            continue;
        }
        let mut body = Vec::new();
        match (chunked, size) {
            (true, None) => loop {
                let mut chunk_budget = MAX_HEADERS;
                let line = r.line(&mut chunk_budget)?;
                let len = ascii(&line)?.split(';').next().ok_or(BAD)?;
                let n = usize::from_str_radix(len, 16).map_err(|_| BAD)?;
                if n == 0 {
                    while !r.line(&mut chunk_budget)?.is_empty() {}
                    break;
                }
                r.take(&mut body, n)?;
                if !r.line(&mut chunk_budget)?.is_empty() {
                    return Err(BAD);
                }
            },
            (false, Some(n)) => r.take(&mut body, n)?,
            // without a length the stream has no end
            _ => return Err(BAD),
        }
        // bytes past the response would be taken for the next one
        if r.at != r.end {
            return Err(BAD);
        }
        return Ok(HttpResponse { status, body });
    }
    Err(BAD)
}
