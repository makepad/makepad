use crate::ipp::wire::MAX_IPP_BYTES;
use crate::transport::{upload, Body, Endpoint, IppTransport, Progress};
use crate::{PrintError, Result};
use std::io::{BufRead, BufReader, Read, Write};

const MAX_HEADERS: u64 = 64 * 1024;

#[derive(Default)]
pub(crate) struct Options {
    pub basic: Option<String>,
    pub expect_continue: bool,
}

fn invalid() -> PrintError {
    PrintError::Invalid("Invalid or oversized printer HTTP response".into())
}

fn line(reader: &mut impl BufRead, remaining: &mut u64) -> Result<String> {
    let mut line = String::new();
    let n = reader.take(*remaining).read_line(&mut line)?;
    *remaining -= n as u64;
    if !line.ends_with("\r\n") { return Err(invalid()); }
    line.truncate(n - 2);
    Ok(line)
}

struct Head {
    status: u16,
    size: Option<usize>,
    chunked: bool,
}

fn head(reader: &mut impl BufRead, remaining: &mut u64) -> Result<Head> {
    let status_line = line(reader, remaining)?;
    let mut fields = status_line.split_ascii_whitespace();
    if !matches!(fields.next(), Some("HTTP/1.1" | "HTTP/1.0")) { return Err(invalid()); }
    let status = fields.next().and_then(|v| v.parse().ok()).ok_or_else(invalid)?;
    let mut size = None;
    let mut chunked = false;
    loop {
        let header = line(reader, remaining)?;
        if header.is_empty() { break; }
        let (key, value) = header.split_once(':').ok_or_else(invalid)?;
        if key.eq_ignore_ascii_case("content-length") {
            if size.is_some() { return Err(invalid()); }
            size = Some(value.trim().parse().map_err(|_| invalid())?);
        } else if key.eq_ignore_ascii_case("transfer-encoding") {
            if chunked || !value.trim().eq_ignore_ascii_case("chunked") { return Err(invalid()); }
            chunked = true;
        }
    }
    if chunked && size.is_some() { return Err(invalid()); }
    Ok(Head { status, size, chunked })
}

fn append(reader: &mut impl Read, out: &mut Vec<u8>, size: usize) -> Result<()> {
    if size > MAX_IPP_BYTES - out.len() { return Err(invalid()); }
    if reader.take(size as u64).read_to_end(out)? != size { return Err(invalid()); }
    Ok(())
}

pub(crate) fn read_body(reader: &mut impl BufRead, size: Option<usize>, chunked: bool) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    if chunked {
        loop {
            let mut budget = MAX_HEADERS;
            let chunk = line(reader, &mut budget)?;
            let len = chunk.split(';').next().ok_or_else(invalid)?;
            let n = usize::from_str_radix(len, 16).map_err(|_| invalid())?;
            if n == 0 {
                while !line(reader, &mut budget)?.is_empty() {}
                break;
            }
            append(reader, &mut body, n)?;
            if !line(reader, &mut budget)?.is_empty() { return Err(invalid()); }
        }
    } else if let Some(size) = size {
        append(reader, &mut body, size)?;
    } else {
        reader.take(MAX_IPP_BYTES as u64 + 1).read_to_end(&mut body)?;
        if body.len() > MAX_IPP_BYTES { return Err(invalid()); }
    }
    Ok(body)
}

fn response(mut reader: impl BufRead, mut headers: Head, mut budget: u64) -> Result<Vec<u8>> {
    while matches!(headers.status, 100 | 102 | 103) {
        headers = head(&mut reader, &mut budget)?;
    }
    if headers.status != 200 { return Err(PrintError::Http(headers.status)); }
    read_body(&mut reader, headers.size, headers.chunked)
}

pub(crate) fn post<T: IppTransport>(
    transport: &mut T, options: &Options, ipp: &[u8],
    document: Option<&mut Body<'_>>, progress: &mut Progress<'_>,
) -> Result<Vec<u8>> {
    let endpoint = Endpoint::parse(transport.uri())?;
    if endpoint.raw { return Err(invalid()); }
    if document.is_some() && !progress(0) { return Err(PrintError::Canceled); }
    let mut reader = BufReader::new(transport.connect()?);
    let stream = reader.get_mut();
    write!(stream, "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/ipp\r\nAccept: application/ipp\r\nConnection: close\r\n",
        endpoint.path, endpoint.authority)?;
    if let Some(basic) = &options.basic { write!(stream, "Authorization: Basic {basic}\r\n")?; }
    let mut budget = MAX_HEADERS;
    if let Some(body) = document {
        stream.write_all(b"Transfer-Encoding: chunked\r\n")?;
        if options.expect_continue {
            stream.write_all(b"Expect: 100-continue\r\n\r\n")?;
            stream.flush()?;
            let first = head(&mut reader, &mut budget)?;
            if first.status != 100 { return response(reader, first, budget); }
        } else {
            stream.write_all(b"\r\n")?;
        }
        let stream = reader.get_mut();
        write!(stream, "{:x}\r\n", ipp.len())?;
        stream.write_all(ipp)?;
        stream.write_all(b"\r\n")?;
        upload(stream, body, progress, true)?;
        stream.write_all(b"0\r\n\r\n")?;
    } else {
        write!(stream, "Content-Length: {}\r\n\r\n", ipp.len())?;
        stream.write_all(ipp)?;
    }
    reader.get_mut().flush()?;
    let headers = head(&mut reader, &mut budget)?;
    response(reader, headers, budget)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_framing_and_limits() {
        let mut input = &b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: Chunked\r\n\r\n2;ext=x\r\nab\r\n1\r\nc\r\n0\r\nX-End: yes\r\n\r\n"[..];
        let mut budget = MAX_HEADERS;
        let h = head(&mut input, &mut budget).unwrap();
        assert_eq!(response(input, h, budget).unwrap(), b"abc");
        assert!(head(&mut &b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n"[..], &mut budget).is_err());
        assert!(read_body(&mut &b"short"[..], Some(6), false).is_err());
        for data in ["1000001\r\n", "0\r\n", "1\r\nx!\r\n", "zz\r\n"] {
            assert!(read_body(&mut data.as_bytes(), None, true).is_err());
        }
    }
}
