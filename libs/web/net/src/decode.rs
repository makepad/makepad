use crate::dictionary::{self, Offer};
use crate::NetError;
use makepad_fast_inflate::{deflate_decompress, gzip_decompress, zlib_decompress, DecompressError};
use std::io::{self, Write};
use brotli_decompressor::{BrotliDecompressStream, BrotliResult, BrotliState, StandardAlloc};

pub use makepad_zstd_decode::StreamDecoder as ZstdDecoder;
/// RFC 9659 §3 limits the window of each HTTP frame, not the entire response.
pub const ZSTD_MAX_WINDOW: usize = 8 << 20;

/// Incremental RFC 7932 decoder for a pull body. The caller must take
/// pending output before reading from the socket, even with no input left.
pub struct BrotliDecoder {
    state: BrotliState<StandardAlloc, StandardAlloc, StandardAlloc>,
    output: Box<[u8]>,
    total: usize,
    status: BrotliResult,
}

impl Default for BrotliDecoder {
    fn default() -> Self {
        Self {
            state: BrotliState::new_strict(StandardAlloc::default(), StandardAlloc::default(), StandardAlloc::default()),
            output: vec![0; 32 * 1024].into_boxed_slice(), total: 0, status: BrotliResult::NeedsMoreInput,
        }
    }
}

impl BrotliDecoder {
    pub fn has_output(&self) -> bool { matches!(self.status, BrotliResult::NeedsMoreOutput) }

    pub fn push(&mut self, input: &mut &[u8]) -> Result<&[u8], NetError> {
        if matches!(self.status, BrotliResult::ResultSuccess) { return Err(NetError::InvalidEncoding); }
        let (mut incoming, mut room) = (input.len(), self.output.len());
        let (mut used, mut written) = (0, 0);
        self.status = BrotliDecompressStream(&mut incoming, &mut used, input, &mut room, &mut written,
            &mut self.output, &mut self.total, &mut self.state);
        *input = &input[used..];
        if matches!(self.status, BrotliResult::ResultFailure) ||
            matches!(self.status, BrotliResult::ResultSuccess) && !input.is_empty() {
            return Err(NetError::InvalidEncoding);
        }
        Ok(&self.output[..written])
    }

    pub fn finish(&self) -> Result<(), NetError> {
        if matches!(self.status, BrotliResult::ResultSuccess) { Ok(()) } else { Err(NetError::InvalidEncoding) }
    }
}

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
/// Raw DEFLATE, in one stream or several.
pub(crate) fn inflate_blocks(data: &[u8], limit: usize) -> Result<Vec<u8>, NetError> {
    inflate(data, limit, deflate_decompress, true)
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

/// The HTTP and WOFF2 decoders both give Brotli a hard output budget.
/// Each format reports its own error for a large-window prefix before decoding.
pub(crate) fn brotli(mut input: &[u8], limit: usize) -> Result<Vec<u8>, NetError> {
    let mut writer = LimitedWriter { data: Vec::new(), limit, exceeded: false };
    brotli_decompressor::BrotliDecompress(&mut input, &mut writer).map_err(|_| {
        if writer.exceeded { NetError::ResponseTooLarge } else { NetError::InvalidEncoding }
    })?;
    Ok(writer.data)
}

/// One zstd frame: its blocks as coded, and the checksum after them.
pub(crate) struct ZstdFrame<'a> {
    pub header: makepad_zstd_decode::FrameHeader,
    pub blocks: &'a [u8],
    pub checksum: Option<u32>,
}

/// The frames of `data`, skippable ones left out, each with a window of at most `max_window`.
/// Walks block boundaries without decompressing payloads.
pub(crate) fn zstd_frames(mut data: &[u8], max_window: u64) -> Result<Vec<ZstdFrame<'_>>, NetError> {
    use NetError::InvalidEncoding;
    let mut frames = Vec::new();
    while !data.is_empty() {
        let (magic, rest) = data.split_first_chunk::<4>().ok_or(InvalidEncoding)?;
        match u32::from_le_bytes(*magic) {
            0x184d2a50..=0x184d2a5f => {
                let (size, rest) = rest.split_first_chunk::<4>().ok_or(InvalidEncoding)?;
                data = rest.get(u32::from_le_bytes(*size) as usize..).ok_or(InvalidEncoding)?;
                continue;
            }
            0xfd2fb528 => {}
            _ => return Err(InvalidEncoding),
        }
        let (header, len) = makepad_zstd_decode::read_frame_header(rest).map_err(|_| InvalidEncoding)?;
        if header.window_size > max_window {
            return Err(InvalidEncoding);
        }
        let start = &rest[len..];
        data = start;
        loop {
            let (block, rest) = data.split_first_chunk::<3>().ok_or(InvalidEncoding)?;
            let [lo, mid, hi] = *block;
            let size = match (lo >> 1) & 3 {
                0 | 2 => (u32::from_le_bytes([lo, mid, hi, 0]) >> 3) as usize,
                1 => 1, // RLE stores one byte.
                _ => return Err(InvalidEncoding),
            };
            data = rest.get(size..).ok_or(InvalidEncoding)?;
            if lo & 1 != 0 {
                break;
            }
        }
        let blocks = &start[..start.len() - data.len()];
        let mut checksum = None;
        if header.has_checksum {
            let (sum, rest) = data.split_first_chunk::<4>().ok_or(InvalidEncoding)?;
            checksum = Some(u32::from_le_bytes(*sum));
            data = rest;
        }
        frames.push(ZstdFrame { header, blocks, checksum });
    }
    Ok(frames)
}

pub(crate) fn zstd_error(error: String) -> NetError {
    if error.contains("limit") { NetError::ResponseTooLarge } else { NetError::InvalidEncoding }
}

pub fn decode_body(body: Vec<u8>, encodings: &str, limit: usize) -> Result<Vec<u8>, NetError> {
    decode_offered(body, encodings, limit, None)
}

// RFC 9110 §5.6.1.2: recipients ignore empty list elements.
fn codings(encodings: &str) -> impl DoubleEndedIterator<Item = &str> {
    encodings.split(',').map(|c| c.trim_matches([' ', '\t'])).filter(|c| !c.is_empty())
}

/// Whether `encodings` names a coding that needs the dictionary its request offered.
pub(crate) fn needs_dictionary(encodings: &str) -> bool {
    codings(encodings).any(|c| c.eq_ignore_ascii_case("dcb") || c.eq_ignore_ascii_case("dcz"))
}

/// [`decode_body`] for the answer to a request that offered the server a dictionary.
pub(crate) fn decode_offered(mut body: Vec<u8>, encodings: &str, limit: usize, offer: Option<&Offer>) -> Result<Vec<u8>, NetError> {
    // An empty body has no coded stream to undo (servers label 0-byte replies).
    if body.is_empty() {
        return Ok(body);
    }
    for coding in codings(encodings).rev() {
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
                brotli(&body, limit)?
            }
            "zstd" => {
                zstd_frames(&body, ZSTD_MAX_WINDOW as u64)?;
                makepad_zstd_decode::decode(&body, limit).map_err(zstd_error)?
            }
            coding @ ("dcb" | "dcz") => {
                dictionary::decompress(&body, coding == "dcz", offer.ok_or(NetError::InvalidEncoding)?, limit)?
            }
            _ => return Err(NetError::UnsupportedEncoding),
        };
    }
    if body.len() > limit {
        return Err(NetError::ResponseTooLarge);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brotli_pull_drains_pending_output_and_requires_a_complete_single_stream() {
        fn pull(bytes: &[u8], packet: usize) -> Result<Vec<u8>, NetError> {
            let mut out = Vec::new();
            let mut decoder = BrotliDecoder::default();
            for mut input in bytes.chunks(packet) {
                while !input.is_empty() || decoder.has_output() {
                    let before = input.len();
                    let chunk = decoder.push(&mut input)?;
                    assert!(chunk.len() <= 32768);
                    out.extend_from_slice(chunk);
                    assert!(input.len() < before || !chunk.is_empty() || !decoder.has_output());
                }
            }
            decoder.finish()?;
            Ok(out)
        }

        // A 64 KiB uncompressed meta-block, twice the pull buffer.
        let mut encoded = vec![0xf0, 0xff, 0x1f];
        encoded.extend((0..65536).map(|i| i as u8));
        encoded.push(3);
        for size in [encoded.len(), 137] {
            assert_eq!(pull(&encoded, size).unwrap(), &encoded[3..65539]);
        }
        assert!(pull(&encoded[..encoded.len() - 1], 331).is_err());
        encoded.push(0);
        assert!(pull(&encoded, encoded.len()).is_err());
        assert!(pull(&encoded, encoded.len() - 1).is_err());
        assert!(pull(&[0xff, 0xff], 1).is_err());
    }

    #[test]
    fn zstd_window_limit_applies_to_every_frame() {
        // 8 MiB window, one raw block followed by a run of three bytes.
        let frame = b"\x28\xb5\x2f\xfd\x00\x68\x08\x00\x00a\x1b\x00\x00b";
        let skip = b"\x50\x2a\x4d\x18\x01\x00\x00\x00x";
        let mut data = [frame.as_slice(), skip, frame].concat();
        assert_eq!(decode_body(data.clone(), "zstd", 8).unwrap(), b"abbbabbb");
        data[frame.len() + skip.len() + 5] += 1;
        assert!(matches!(decode_body(data, "zstd", 8), Err(NetError::InvalidEncoding)));
        // A single-segment frame uses its declared content size as the window.
        let large = b"\x28\xb5\x2f\xfd\xa0\x01\x00\x80\x00\x01\x00\x00";
        assert!(matches!(decode_body(large.to_vec(), "zstd", 8), Err(NetError::InvalidEncoding)));
    }
}
