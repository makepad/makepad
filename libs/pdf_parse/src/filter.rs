use crate::lexer::{PdfError, PdfResult};
use crate::object::PdfDict;

/// The most one filter may decode a stream to. A PDF can come from anywhere
/// (a mail attachment), and a few kilobytes of it must not ask for gigabytes.
pub const MAX_DECODED_BYTES: usize = 64 * 1024 * 1024;
/// The longest row a predictor works on.
const MAX_PREDICTOR_ROW_BYTES: usize = 16 * 1024 * 1024;

fn too_large(filter: &str, limit: usize) -> PdfError {
    PdfError::new(format!("{filter}: the stream decodes to more than {limit} bytes"))
}

/// Apply a chain of PDF stream filters to decompress data.
pub fn decode_stream(data: &[u8], dict: &PdfDict) -> PdfResult<Vec<u8>> {
    let filters = get_filter_names(dict);
    let decode_parms = get_decode_parms(dict);

    let mut current = data.to_vec();
    for (i, filter) in filters.iter().enumerate() {
        let parms = decode_parms.get(i).and_then(|p| p.as_ref());
        current = apply_filter(filter, &current, parms)?;
    }
    Ok(current)
}

fn get_filter_names(dict: &PdfDict) -> Vec<String> {
    match dict.get("Filter") {
        Some(crate::object::PdfObj::Name(n)) => vec![n.clone()],
        Some(crate::object::PdfObj::Array(arr)) => arr
            .iter()
            .filter_map(|o| o.as_name().map(|s| s.to_string()))
            .collect(),
        _ => vec![],
    }
}

fn get_decode_parms(dict: &PdfDict) -> Vec<Option<PdfDict>> {
    match dict.get("DecodeParms") {
        Some(crate::object::PdfObj::Dict(d)) => vec![Some(d.clone())],
        Some(crate::object::PdfObj::Array(arr)) => arr
            .iter()
            .map(|o| match o {
                crate::object::PdfObj::Dict(d) => Some(d.clone()),
                _ => None,
            })
            .collect(),
        _ => vec![],
    }
}

fn apply_filter(name: &str, data: &[u8], parms: Option<&PdfDict>) -> PdfResult<Vec<u8>> {
    match name {
        "FlateDecode" | "Fl" => decode_flate(data, parms, MAX_DECODED_BYTES),
        "ASCIIHexDecode" | "AHx" => decode_ascii_hex(data),
        "ASCII85Decode" | "A85" => decode_ascii85(data),
        "DCTDecode" => Ok(data.to_vec()), // JPEG: pass through raw
        "JPXDecode" => Ok(data.to_vec()), // JPEG2000: pass through raw
        _ => Err(PdfError::new(format!("unsupported filter: {}", name))),
    }
}

fn decode_flate(data: &[u8], parms: Option<&PdfDict>, limit: usize) -> PdfResult<Vec<u8>> {
    use makepad_zune_inflate::DeflateDecoder;
    let mut decoder = DeflateDecoder::new_with_options(
        data,
        makepad_zune_inflate::DeflateOptions::default().set_confirm_checksum(false).set_limit(limit),
    );
    let decompressed = decoder
        .decode_zlib()
        .map_err(|e| PdfError::new(format!("FlateDecode error: {:?}", e)))?;
    // The decoder checks its limit between blocks, so one block can pass it.
    if decompressed.len() > limit {
        return Err(too_large("FlateDecode", limit));
    }

    // Apply predictor if specified
    if let Some(p) = parms {
        let predictor = p.get_int("Predictor").unwrap_or(1);
        if predictor > 1 {
            return apply_predictor(predictor, &decompressed, p);
        }
    }
    Ok(decompressed)
}

/// A row's layout as `/DecodeParms` gives it: `(bytes per pixel, bytes per
/// row)`. The numbers are the file's own, so each is checked before it sizes
/// anything: positive, a bit depth PDF knows, and a row of a bounded length.
fn predictor_row(parms: &PdfDict) -> PdfResult<(usize, usize)> {
    let bad = || PdfError::new("FlateDecode: bad predictor parameters");
    let dimension = |key: &str, default: i64| -> PdfResult<usize> {
        let value = parms.get_int(key).unwrap_or(default);
        usize::try_from(value).ok().filter(|value| (1..=MAX_PREDICTOR_ROW_BYTES).contains(value)).ok_or_else(bad)
    };
    let (columns, colors, bits) = (dimension("Columns", 1)?, dimension("Colors", 1)?, dimension("BitsPerComponent", 8)?);
    if !matches!(bits, 1 | 2 | 4 | 8 | 16) {
        return Err(bad());
    }
    let pixel_bits = colors.checked_mul(bits).ok_or_else(bad)?;
    let row_bits = columns.checked_mul(pixel_bits).ok_or_else(bad)?;
    let row_bytes = row_bits.div_ceil(8);
    if row_bytes > MAX_PREDICTOR_ROW_BYTES {
        return Err(bad());
    }
    Ok((pixel_bits.div_ceil(8), row_bytes))
}

fn apply_predictor(predictor: i64, data: &[u8], parms: &PdfDict) -> PdfResult<Vec<u8>> {
    let (bytes_per_pixel, row_bytes) = predictor_row(parms)?;

    match predictor {
        // PNG predictors (10-15): each row has a filter byte prefix
        10..=15 => {
            let stride = row_bytes + 1; // +1 for the filter byte
            let num_rows = data.len() / stride;
            let mut result = Vec::with_capacity(num_rows * row_bytes);
            let mut prev_row = vec![0u8; row_bytes];
            for row_idx in 0..num_rows {
                let row_start = row_idx * stride;
                if row_start >= data.len() {
                    break;
                }
                let filter_type = data[row_start];
                let row_data = &data[row_start + 1..row_start + stride.min(data.len() - row_start)];
                let mut decoded_row = vec![0u8; row_bytes];
                let actual_len = row_data.len().min(row_bytes);
                match filter_type {
                    0 => {
                        // None
                        decoded_row[..actual_len].copy_from_slice(&row_data[..actual_len]);
                    }
                    1 => {
                        // Sub
                        for i in 0..actual_len {
                            let left = if i >= bytes_per_pixel {
                                decoded_row[i - bytes_per_pixel]
                            } else {
                                0
                            };
                            decoded_row[i] = row_data[i].wrapping_add(left);
                        }
                    }
                    2 => {
                        // Up
                        for i in 0..actual_len {
                            decoded_row[i] = row_data[i].wrapping_add(prev_row[i]);
                        }
                    }
                    3 => {
                        // Average
                        for i in 0..actual_len {
                            let left = if i >= bytes_per_pixel {
                                decoded_row[i - bytes_per_pixel] as u16
                            } else {
                                0
                            };
                            let up = prev_row[i] as u16;
                            decoded_row[i] = row_data[i].wrapping_add(((left + up) / 2) as u8);
                        }
                    }
                    4 => {
                        // Paeth
                        for i in 0..actual_len {
                            let left = if i >= bytes_per_pixel {
                                decoded_row[i - bytes_per_pixel]
                            } else {
                                0
                            };
                            let up = prev_row[i];
                            let upper_left = if i >= bytes_per_pixel {
                                prev_row[i - bytes_per_pixel]
                            } else {
                                0
                            };
                            decoded_row[i] = row_data[i].wrapping_add(paeth(left, up, upper_left));
                        }
                    }
                    _ => {
                        // Unknown filter: copy raw
                        decoded_row[..actual_len].copy_from_slice(&row_data[..actual_len]);
                    }
                }
                result.extend_from_slice(&decoded_row);
                prev_row = decoded_row;
            }
            Ok(result)
        }
        // TIFF predictor 2: horizontal differencing
        2 => {
            let mut result = data.to_vec();
            for row in 0..(result.len() / row_bytes) {
                let base = row * row_bytes;
                for i in bytes_per_pixel..row_bytes {
                    if base + i < result.len() {
                        result[base + i] =
                            result[base + i].wrapping_add(result[base + i - bytes_per_pixel]);
                    }
                }
            }
            Ok(result)
        }
        _ => Ok(data.to_vec()),
    }
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let a = a as i16;
    let b = b as i16;
    let c = c as i16;
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

pub fn decode_ascii_hex(data: &[u8]) -> PdfResult<Vec<u8>> {
    decode_ascii_hex_within(data, MAX_DECODED_BYTES)
}

fn decode_ascii_hex_within(data: &[u8], limit: usize) -> PdfResult<Vec<u8>> {
    let mut result = Vec::new();
    let mut high: Option<u8> = None;
    for &b in data {
        if b == b'>' {
            break;
        }
        if b.is_ascii_whitespace() {
            continue;
        }
        let val = hex_val(b).ok_or_else(|| PdfError::new("invalid hex digit in ASCIIHexDecode"))?;
        match high {
            None => high = Some(val),
            Some(h) => {
                if result.len() >= limit {
                    return Err(too_large("ASCIIHexDecode", limit));
                }
                result.push((h << 4) | val);
                high = None;
            }
        }
    }
    if let Some(h) = high {
        result.push(h << 4);
    }
    if result.len() > limit {
        return Err(too_large("ASCIIHexDecode", limit));
    }
    Ok(result)
}

pub fn decode_ascii85(data: &[u8]) -> PdfResult<Vec<u8>> {
    decode_ascii85_within(data, MAX_DECODED_BYTES)
}

fn decode_ascii85_within(data: &[u8], limit: usize) -> PdfResult<Vec<u8>> {
    let mut result = Vec::new();
    let mut i = 0;
    let end = data.len();
    while i < end {
        // A `z` is four bytes for one: the only place this filter grows its input.
        if result.len() > limit {
            return Err(too_large("ASCII85Decode", limit));
        }
        let b = data[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'~' {
            break; // end marker ~>
        }
        if b == b'z' {
            // special: 'z' represents four zero bytes
            result.extend_from_slice(&[0, 0, 0, 0]);
            i += 1;
            continue;
        }
        // Collect up to 5 ASCII85 digits
        let mut group = Vec::new();
        while group.len() < 5 && i < end {
            let c = data[i];
            if c == b'~' {
                break;
            }
            if c.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            if c < b'!' || c > b'u' {
                return Err(PdfError::new(format!("invalid ASCII85 char: {}", c)));
            }
            group.push(c - b'!');
            i += 1;
        }
        if group.is_empty() {
            break;
        }
        // Pad with 'u' (84) values to make 5 digits
        let out_count = group.len() - 1;
        while group.len() < 5 {
            group.push(84);
        }
        let mut val: u32 = 0;
        for &d in &group {
            val = val * 85 + d as u32;
        }
        let bytes = val.to_be_bytes();
        for j in 0..out_count {
            result.push(bytes[j]);
        }
    }
    if result.len() > limit {
        return Err(too_large("ASCII85Decode", limit));
    }
    Ok(result)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::PdfObj;

    /// `bytes` as a zlib stream of one stored block.
    fn stored_zlib(bytes: &[u8]) -> Vec<u8> {
        let len = bytes.len() as u16;
        let mut out = vec![0x78, 0x01, 0x01];
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(bytes);
        out.extend_from_slice(&[0; 4]);
        out
    }

    fn parms(entries: &[(&str, i64)]) -> PdfDict {
        let mut dict = PdfDict::new();
        for (key, value) in entries {
            dict.map.insert((*key).to_string(), PdfObj::Int(*value));
        }
        dict
    }

    #[test]
    fn filters_bound_what_an_untrusted_stream_decodes_to() {
        // The limit every stream gets is tens of megabytes, not the decoder's gigabyte.
        assert!((32 << 20..=64 << 20).contains(&MAX_DECODED_BYTES) && MAX_PREDICTOR_ROW_BYTES <= 16 << 20);

        // FlateDecode: within its limit a stream decodes; past it, it is refused.
        let zeros = stored_zlib(&[0u8; 4096]);
        assert_eq!(decode_flate(&zeros, None, 4096).unwrap().len(), 4096);
        let refused = decode_flate(&zeros, None, 1024).unwrap_err();
        assert!(format!("{refused:?}").to_ascii_lowercase().contains("limit") || format!("{refused:?}").contains("more than 1024"), "{refused:?}");

        // A PNG predictor still decodes: Up over two rows of three bytes.
        let rows = stored_zlib(&[2, 1, 2, 3, 2, 1, 1, 1]);
        let up = parms(&[("Predictor", 12), ("Columns", 3)]);
        assert_eq!(decode_flate(&rows, Some(&up), 4096).unwrap(), [1, 2, 3, 2, 3, 4]);
        // TIFF horizontal differencing: two rows of two.
        let tiff = parms(&[("Predictor", 2), ("Columns", 2)]);
        assert_eq!(decode_flate(&stored_zlib(&[1, 1, 5, 2]), Some(&tiff), 4096).unwrap(), [1, 2, 5, 7]);

        // Predictor dimensions are the file's: zero, negative, absurd or
        // overflowing ones are an error before anything is sized by them.
        for bad in [
            vec![("Columns", 0)],
            vec![("Columns", -1)],
            vec![("Columns", i64::MAX)],
            vec![("Columns", 1 << 40)],
            vec![("Colors", 0)],
            vec![("Colors", -3)],
            vec![("BitsPerComponent", 0)],
            vec![("BitsPerComponent", 7)],
            vec![("BitsPerComponent", 1 << 20)],
            vec![("Columns", 1 << 24), ("Colors", 1 << 24), ("BitsPerComponent", 16)],
            vec![("Columns", 1 << 23), ("Colors", 4), ("BitsPerComponent", 8)],
        ] {
            for predictor in [2, 12] {
                let mut entries = bad.clone();
                entries.push(("Predictor", predictor));
                let dict = parms(&entries);
                assert!(decode_flate(&rows, Some(&dict), 4096).is_err(), "{entries:?} was accepted");
            }
        }
        assert_eq!(predictor_row(&parms(&[("Columns", 100), ("Colors", 3), ("BitsPerComponent", 1)])).unwrap(), (1, 38));
        assert_eq!(predictor_row(&parms(&[])).unwrap(), (1, 1), "the defaults are one byte a row");

        // The ASCII filters stop at the same kind of limit; `z` is the one way they grow.
        assert_eq!(decode_ascii_hex_within(b"48656C6C6F>", 5).unwrap(), b"Hello");
        assert!(decode_ascii_hex_within(b"48656C6C6F>", 4).is_err());
        assert_eq!(decode_ascii85_within(b"zz~>", 8).unwrap(), [0u8; 8]);
        assert!(decode_ascii85_within(b"zzz~>", 8).is_err());
        assert!(decode_ascii85_within(b"87cURD]j7BEbo80~>", 11).is_err() && decode_ascii85_within(b"87cURD]j7BEbo80~>", 12).is_ok());
        let bomb = vec![b'z'; 1 << 16];
        assert!(decode_ascii85_within(&bomb, 1 << 12).is_err(), "a run of z is cut off, not decoded");
    }
}
