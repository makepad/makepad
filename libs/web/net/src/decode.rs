use crate::NetError;
use makepad_fast_inflate::{deflate_decompress, gzip_decompress, zlib_decompress, DecompressError};
use std::io::{self, Write};

type Inflate = fn(&[u8], &mut [u8]) -> Result<(usize, usize), DecompressError>;

fn inflate(data: &[u8], limit: usize, decoder: Inflate, gzip: bool) -> Result<Vec<u8>, NetError> {
    let mut buffer = vec![0; limit.min(data.len().clamp(256, 8192))];
    let mut pos = 0;
    let mut written = 0;
    loop {
        match decoder(&data[pos..], &mut buffer[written..]) {
            Ok((used, n)) => {
                pos += used;
                written += n;
                if pos == data.len() {
                    buffer.truncate(written);
                    return Ok(buffer);
                }
                if !gzip || used == 0 {
                    return Err(NetError::InvalidEncoding);
                }
            }
            Err(DecompressError::InsufficientSpace) => {
                if buffer.len() == limit {
                    return Err(NetError::ResponseTooLarge);
                }
                buffer.resize(buffer.len().saturating_mul(2).min(limit), 0);
            }
            Err(_) => return Err(NetError::InvalidEncoding),
        }
    }
}
struct LimitedWriter {
    data: Vec<u8>,
    limit: usize,
    exceeded: bool,
}
impl Write for LimitedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > self.limit - self.data.len() {
            self.exceeded = true;
            return Err(io::Error::other("Brotli output exceeds limit"));
        }
        self.data.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn decode_body(mut body: Vec<u8>, encodings: &str, limit: usize) -> Result<Vec<u8>, NetError> {
    // An empty body has no coded stream to undo (servers label 0-byte replies).
    if body.is_empty() {
        return Ok(body);
    }
    if !encodings.trim_matches([' ', '\t']).is_empty() {
        // RFC 9110 §5.6.1.2: recipients ignore empty list elements.
        for coding in encodings
            .split(',')
            .rev()
            .map(|c| c.trim_matches([' ', '\t']))
            .filter(|c| !c.is_empty())
        {
            body = match coding.to_ascii_lowercase().as_str() {
                "identity" => body,
                "gzip" | "x-gzip" => inflate(&body, limit, gzip_decompress, true)?,
                "deflate" => match inflate(&body, limit, zlib_decompress, false) {
                    Err(NetError::InvalidEncoding) => inflate(&body, limit, deflate_decompress, false)?,
                    result => result?,
                },
                "br" => {
                    // RFC 7932 reserves this window prefix for the large-window extension.
                    if body.first().is_some_and(|b| b & 0x7f == 0x11) {
                        return Err(NetError::InvalidEncoding);
                    }
                    let mut w = LimitedWriter {
                        data: Vec::new(),
                        limit,
                        exceeded: false,
                    };
                    brotli_decompressor::BrotliDecompress(&mut body.as_slice(), &mut w).map_err(
                        |_| {
                            if w.exceeded {
                                NetError::ResponseTooLarge
                            } else {
                                NetError::InvalidEncoding
                            }
                        },
                    )?;
                    w.data
                }
                "zstd" => makepad_zstd_decode::decode(&body, limit).map_err(|e| {
                    if e.contains("limit") {
                        NetError::ResponseTooLarge
                    } else {
                        NetError::InvalidEncoding
                    }
                })?,
                _ => return Err(NetError::UnsupportedEncoding),
            };
        }
    }
    if body.len() > limit {
        return Err(NetError::ResponseTooLarge);
    }
    Ok(body)
}
