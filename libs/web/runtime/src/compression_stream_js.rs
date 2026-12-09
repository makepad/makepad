//! Compression Streams with a continuous DEFLATE dictionary across writes.
#![forbid(unsafe_code)]
use crate::js_host::{arg, HostClass};
use crate::transform_stream_js::{create, Algorithm, QueueStrategy};
use makepad_fast_inflate::{self as codec, Crc32, DecompressError, ZlibCompressor};
use makepad_js::{error::JsResult, vm::Vm, JsContext, JsValue, NativeCallback};

const MAX_DECOMPRESSED: usize = 64 << 20;

#[derive(Clone, Copy, PartialEq)]
enum Format { Gzip, Zlib, Raw }

pub(crate) enum Codec {
    Encode(Encoder),
    Decode(Decoder),
}

pub(crate) struct Encoder {
    format: Format,
    compressor: Box<ZlibCompressor>,
    skip_header: usize,
    header_sent: bool,
    crc: Crc32,
    size: u32,
}

pub(crate) struct Decoder {
    format: Format,
    input: Vec<u8>,
}

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    match name {
        "CompressionStream" => Some(|cx, _, a| new_codec(cx, a, false)),
        "DecompressionStream" => Some(|cx, _, a| new_codec(cx, a, true)),
        _ => None,
    }
}

fn new_codec(cx: &mut JsContext, a: &[JsValue], decode: bool) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("Stream constructor requires new")); }
    let format = match &*cx.to_string(arg(a, 0))? {
        "gzip" => Format::Gzip,
        "deflate" => Format::Zlib,
        "deflate-raw" => Format::Raw,
        _ => return Err(cx.vm.type_error("Unsupported compression format")),
    };
    let (class, state) = if decode {
        (HostClass::DecompressionStream, Codec::Decode(Decoder { format, input: Vec::new() }))
    } else {
        (HostClass::CompressionStream, Codec::Encode(Encoder {
            format, compressor: Box::new(ZlibCompressor::new(6)),
            skip_header: if format == Format::Zlib { 0 } else { 2 }, header_sent: false,
            crc: Crc32::new(), size: 0,
        }))
    };
    create(cx, class, Algorithm::Codec(state), QueueStrategy::default(), QueueStrategy::count(0.))
}

impl Codec {
    pub(crate) fn process(&mut self, vm: &mut Vm, chunk: Option<JsValue>) -> JsResult<Option<JsValue>> {
        let bytes = match chunk {
            Some(v) if vm.as_bytes_view(v).is_none() => return Err(vm.type_error("Expected a BufferSource")),
            Some(v) => Some(vm.as_bytes_view(v).unwrap()),
            None => None,
        };
        let out = match self {
            Self::Encode(e) => e.process(bytes),
            Self::Decode(d) => {
                if let Some(bytes) = bytes {
                    let length = d.input.len().saturating_add(bytes.len());
                    if length > vm.budget.max_heap_bytes || d.input.try_reserve(bytes.len()).is_err() {
                        return Err(vm.range_error("Compressed input exceeds available memory"));
                    }
                    d.input.extend_from_slice(bytes);
                    return Ok(None);
                }
                let input = std::mem::take(&mut d.input);
                inflate(d.format, &input, MAX_DECOMPRESSED).map_err(|e| vm.type_error(match e {
                    DecompressError::InsufficientSpace => "Decompressed stream exceeds the output limit",
                    _ => "Invalid compressed stream",
                }))?
            }
        };
        if out.is_empty() { return Ok(None); }
        vm.check_alloc(out.len())?;
        Ok(Some(JsValue::from_obj(vm.new_uint8_array(out))))
    }
}

impl Encoder {
    // All three formats carry the same DEFLATE blocks. Keep the compressor's
    // zlib wrapper for deflate, or replace its two-byte header and Adler trailer.
    fn process(&mut self, bytes: Option<&[u8]>) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(input) = bytes {
            self.compressor.write(input, &mut out);
            if self.format == Format::Gzip {
                self.crc.update(input);
                self.size = self.size.wrapping_add(input.len() as u32);
            }
        } else {
            self.compressor.finish(&mut out);
            if self.format != Format::Zlib { out.truncate(out.len() - 4); }
        }
        let skip = self.skip_header.min(out.len());
        out.drain(..skip);
        self.skip_header -= skip;
        if self.format == Format::Gzip {
            if !self.header_sent {
                out.splice(..0, [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255]);
                self.header_sent = true;
            }
            if bytes.is_none() {
                out.extend_from_slice(&self.crc.sum().to_le_bytes());
                out.extend_from_slice(&self.size.to_le_bytes());
            }
        }
        out
    }
}

fn inflate(format: Format, input: &[u8], limit: usize) -> Result<Vec<u8>, DecompressError> {
    let decode = match format {
        Format::Gzip => { validate_gzip_header(input)?; codec::gzip_decompress }
        Format::Zlib => codec::zlib_decompress,
        Format::Raw => codec::deflate_decompress,
    };
    let mut out = vec![0; input.len().clamp(4096, 65536).next_power_of_two().min(limit)];
    loop {
        match decode(input, &mut out) {
            Ok((used, written)) if used == input.len() => { out.truncate(written); return Ok(out); }
            Ok(_) => return Err(DecompressError::BadData),
            Err(DecompressError::InsufficientSpace) if out.len() < limit => {
                out.resize((out.len() * 2).min(limit), 0);
            }
            Err(e) => return Err(e),
        }
    }
}

// The shared decoder checks the data CRC and ISIZE. Compression Streams
// additionally rejects reserved flags and checks the optional header CRC.
fn validate_gzip_header(input: &[u8]) -> Result<(), DecompressError> {
    let bad = || DecompressError::BadData;
    let flags = *input.get(3).ok_or_else(bad)?;
    if flags & 0xe0 != 0 { return Err(bad()); }
    if flags & 2 == 0 { return Ok(()); }
    let mut pos = 10;
    if flags & 4 != 0 {
        let len = input.get(pos..pos + 2).ok_or_else(bad)?;
        pos += 2 + u16::from_le_bytes([len[0], len[1]]) as usize;
    }
    for flag in [8, 16] {
        if flags & flag != 0 { pos += input.get(pos..).and_then(|b| b.iter().position(|&x| x == 0)).ok_or_else(bad)? + 1; }
    }
    let crc = input.get(pos..pos + 2).ok_or_else(bad)?;
    if (codec::crc32(&input[..pos]) as u16).to_le_bytes() != crc { return Err(bad()); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_inflate_boundary() {
        let input = [0; 8193];
        for (format, compressed) in [
            (Format::Gzip, codec::gzip_compress(&input, 6)),
            (Format::Zlib, codec::zlib_compress(&input, 6)),
            (Format::Raw, codec::deflate_compress(&input, 6)),
        ] {
            assert_eq!(inflate(format, &compressed, input.len()).unwrap(), input);
            assert!(matches!(inflate(format, &compressed, input.len()-1), Err(DecompressError::InsufficientSpace)));
        }
    }
}
