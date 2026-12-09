//! `Uint8Array` to and from base64 and hex text (ES2026 §23.2: `toBase64`,
//! `fromBase64`, `setFromBase64`, `toHex`, `fromHex`, `setFromHex`).
use super::typed_array::TypedArrayKind;
use super::{arg, methods};
use crate::error::{ErrorKind, JsResult};
use crate::js_string::StrBuf;
use crate::object::{utf16_len, ObjectKind, PropFlags, TypedArrayInfo};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

pub(super) fn install(vm: &mut Vm) {
    let ctor = vm.realm.typed_ctors[TypedArrayKind::Uint8 as usize];
    let proto = vm.realm.typed_protos[TypedArrayKind::Uint8 as usize];
    methods(vm, ctor, &[("fromBase64", 1, from_base64_static), ("fromHex", 1, from_hex_static)]);
    methods(vm, proto, &[
        ("toBase64", 0, to_base64), ("setFromBase64", 1, set_from_base64), ("toHex", 0, to_hex), ("setFromHex", 1, set_from_hex),
    ]);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LastChunk { Loose, Strict, StopBeforePartial }

/// What a decoder read: the bytes, how many code units of the text they
/// came from, and the error that stopped it (the bytes before it stand).
struct Decoded { bytes: Vec<u8>, read: usize, error: Option<&'static str> }

const STANDARD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL_SAFE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn sextet(c: u8, url: bool) -> Option<u8> {
    Some(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' if !url => 62,
        b'/' if !url => 63,
        b'-' if url => 62,
        b'_' if url => 63,
        _ => return None,
    })
}

/// Appends the bytes of a final chunk of 2 or 3 sextets. Its unused low
/// bits must be zero when `strict`.
fn push_partial(bytes: &mut Vec<u8>, chunk: &[u8], strict: bool) -> Result<(), &'static str> {
    let bits = chunk.iter().fold(0u32, |acc, &s| (acc << 6) | s as u32) << (6 * (4 - chunk.len()));
    let whole = chunk.len() - 1;
    if strict && bits & (0xFF_FFFF >> (8 * whole)) != 0 {
        return Err("Extra bits in the last base64 chunk");
    }
    bytes.extend_from_slice(&bits.to_be_bytes()[1..1 + whole]);
    Ok(())
}

/// `FromBase64`: decodes at most `max_len` bytes. ASCII white space is
/// skipped, and a chunk that would pass `max_len` is not read. O(n).
fn from_base64(text: &str, url: bool, last: LastChunk, max_len: usize) -> Decoded {
    let input = text.as_bytes();
    let space = |at: usize| at + input[at..].iter().take_while(|c| matches!(**c, b'\t' | b'\n' | 0x0C | b'\r' | b' ')).count();
    let mut out = Decoded { bytes: Vec::new(), read: 0, error: None };
    if max_len == 0 {
        return out;
    }
    let (mut chunk, mut filled, mut at) = ([0u8; 4], 0usize, 0usize);
    let error = loop {
        at = space(at);
        if at == input.len() {
            if filled > 0 {
                match last {
                    LastChunk::StopBeforePartial => return out,
                    LastChunk::Strict => break "Missing padding in the last base64 chunk",
                    LastChunk::Loose if filled == 1 => break "Incomplete base64 chunk",
                    LastChunk::Loose => {
                        if let Err(e) = push_partial(&mut out.bytes, &chunk[..filled], false) { break e; }
                    }
                }
            }
            out.read = at;
            return out;
        }
        let c = input[at];
        at += 1;
        if c == b'=' {
            if filled < 2 { break "Unexpected base64 padding"; }
            at = space(at);
            if filled == 2 {
                if at == input.len() {
                    if last == LastChunk::StopBeforePartial { return out; }
                    break "Incomplete base64 padding";
                }
                if input[at] == b'=' { at = space(at + 1); }
            }
            if at < input.len() { break "Unexpected character after base64 padding"; }
            if let Err(e) = push_partial(&mut out.bytes, &chunk[..filled], last == LastChunk::Strict) { break e; }
            out.read = at;
            return out;
        }
        let Some(value) = sextet(c, url) else { break "Invalid base64 character" };
        let room = max_len - out.bytes.len();
        if (room == 1 && filled == 2) || (room == 2 && filled == 3) {
            return out;
        }
        chunk[filled] = value;
        filled += 1;
        if filled == 4 {
            let bits = chunk.iter().fold(0u32, |acc, &s| (acc << 6) | s as u32);
            out.bytes.extend_from_slice(&bits.to_be_bytes()[1..]);
            (filled, out.read) = (0, at);
            if out.bytes.len() == max_len { return out; }
        }
    };
    out.error = Some(error);
    out
}

/// `FromHex`: two hex digits a byte, at most `max_len` bytes. O(n).
fn from_hex(text: &str, max_len: usize) -> Decoded {
    let mut out = Decoded { bytes: Vec::new(), read: 0, error: None };
    if utf16_len(text) % 2 != 0 {
        out.error = Some("A hex string has an even length");
        return out;
    }
    for pair in text.as_bytes().chunks(2) {
        if out.bytes.len() == max_len { break; }
        let digit = |c: u8| (c as char).to_digit(16);
        let (Some(hi), Some(lo)) = (digit(pair[0]), pair.get(1).copied().and_then(digit)) else {
            out.error = Some("Invalid hex character");
            break;
        };
        out.bytes.push((hi * 16 + lo) as u8);
        out.read += 2;
    }
    out
}

/// `ValidateUint8Array`: the object, its buffer and its byte offset. The
/// length is read later, with `bounds`, after the options ran script.
fn receiver(cx: &mut JsContext, this: JsValue) -> JsResult<ObjId> {
    match this.as_obj().map(|o| (o, &cx.vm.heap.obj(o).kind)) {
        Some((o, ObjectKind::TypedArray { kind: TypedArrayKind::Uint8, .. })) => Ok(o),
        _ => Err(cx.vm.type_error("Expected a Uint8Array")),
    }
}

/// A TypeError when the array's buffer is immutable.
fn writable(cx: &mut JsContext, array: ObjId) -> JsResult<()> {
    if cx.vm.immutable_view(array) {
        return Err(cx.vm.type_error("The typed array's buffer is immutable"));
    }
    Ok(())
}

/// The buffer and byte range of an attached Uint8Array.
fn bounds(cx: &mut JsContext, array: ObjId) -> JsResult<(ObjId, usize, usize)> {
    if let Some(TypedArrayInfo { buffer, byte_offset, len, .. }) = cx.vm.heap.obj(array).kind.typed_array() {
        let reaches = !(len == 0 && cx.vm.heap.out_of_bounds(buffer, array));
        if reaches && cx.vm.buffer_len(buffer).is_some_and(|n| byte_offset + len <= n) {
            return Ok((buffer, byte_offset, len));
        }
    }
    Err(cx.vm.type_error("Expected an attached typed array that its buffer still reaches"))
}

fn text_arg(cx: &mut JsContext, v: JsValue) -> JsResult<StrBuf> {
    match v.as_str_id() {
        Some(id) => Ok(cx.vm.heap.str_buf(id)),
        None => Err(cx.vm.type_error("Expected a string")),
    }
}

/// `GetOptionsObject`: `undefined` or an object.
fn options(cx: &mut JsContext, v: JsValue) -> JsResult<Option<JsValue>> {
    if v.is_undefined() {
        Ok(None)
    } else if v.is_object() {
        Ok(Some(v))
    } else {
        Err(cx.vm.type_error("Options must be an object"))
    }
}

/// A string option: its index in `allowed`, the first being the default.
fn choice(cx: &mut JsContext, opts: Option<JsValue>, name: &str, allowed: &[&str]) -> JsResult<usize> {
    let Some(opts) = opts else { return Ok(0) };
    let v = cx.get_named(opts, name)?;
    if v.is_undefined() {
        return Ok(0);
    }
    let found = v.as_str_id().and_then(|id| allowed.iter().position(|a| *a == cx.vm.str_of(id)));
    found.ok_or_else(|| cx.vm.type_error(&format!("Invalid {name} option")))
}

const ALPHABETS: [&str; 2] = ["base64", "base64url"];
const LAST_CHUNKS: [(&str, LastChunk); 3] =
    [("loose", LastChunk::Loose), ("strict", LastChunk::Strict), ("stop-before-partial", LastChunk::StopBeforePartial)];

fn to_base64(cx: &mut JsContext, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let array = receiver(cx, this)?;
    let opts = options(cx, arg(a, 0))?;
    let table = if choice(cx, opts, "alphabet", &ALPHABETS)? == 1 { URL_SAFE } else { STANDARD };
    let omit_padding = match opts {
        Some(o) => {
            let v = cx.get_named(o, "omitPadding")?;
            cx.vm.truthy(v)
        }
        None => false,
    };
    let (buffer, start, len) = bounds(cx, array)?;
    cx.vm.charge_fuel(len as u64 / 64 + 1)?;
    cx.vm.check_string_len(len.div_ceil(3).saturating_mul(4))?;
    let mut out = String::with_capacity(len.div_ceil(3) * 4);
    let data = cx.vm.read_buffer_range(buffer, start, len);
    for chunk in data.chunks(3) {
        let bits = chunk.iter().fold(0u32, |acc, &b| (acc << 8) | b as u32) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(table[(bits >> (18 - 6 * i)) as usize & 63] as char);
            } else if !omit_padding {
                out.push('=');
            }
        }
    }
    Ok(cx.vm.new_string(&out))
}

fn to_hex(cx: &mut JsContext, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let array = receiver(cx, this)?;
    let (buffer, start, len) = bounds(cx, array)?;
    cx.vm.charge_fuel(len as u64 / 64 + 1)?;
    cx.vm.check_string_len(len.saturating_mul(2))?;
    let mut out = String::with_capacity(len * 2);
    for b in cx.vm.read_buffer_range(buffer, start, len) {
        out.push(char::from_digit(b as u32 >> 4, 16).unwrap_or('0'));
        out.push(char::from_digit(b as u32 & 15, 16).unwrap_or('0'));
    }
    Ok(cx.vm.new_string(&out))
}

/// The text and decoder settings of `fromBase64` and `setFromBase64`.
fn base64_args(cx: &mut JsContext, a: &[JsValue]) -> JsResult<(StrBuf, bool, LastChunk)> {
    let text = text_arg(cx, arg(a, 0))?;
    let opts = options(cx, arg(a, 1))?;
    let url = choice(cx, opts, "alphabet", &ALPHABETS)? == 1;
    let last = LAST_CHUNKS[choice(cx, opts, "lastChunkHandling", &LAST_CHUNKS.map(|(name, _)| name))?].1;
    Ok((text, url, last))
}

/// Charges a decode of `text` before it runs: its fuel and its bytes.
fn charge(cx: &mut JsContext, text: &str) -> JsResult<()> {
    cx.vm.charge_fuel(text.len() as u64 / 64 + 1)?;
    cx.vm.check_alloc(text.len())
}

fn syntax_error(cx: &mut JsContext, message: &str) -> crate::error::JsException {
    cx.vm.throw_error(ErrorKind::SyntaxError, message)
}

/// A new Uint8Array of the decoded bytes; a decode error is a SyntaxError.
fn finish_new(cx: &mut JsContext, decoded: Decoded) -> JsResult<JsValue> {
    match decoded.error {
        Some(message) => Err(syntax_error(cx, message)),
        None => Ok(JsValue::from_obj(cx.vm.new_uint8_array(decoded.bytes))),
    }
}

/// Writes what decoded into the array, then throws a decode error or
/// returns `{ read, written }`.
fn finish_set(cx: &mut JsContext, target: (ObjId, usize), decoded: Decoded) -> JsResult<JsValue> {
    let (buffer, start) = target;
    cx.vm.write_buffer_range(buffer, start, &decoded.bytes);
    if let Some(message) = decoded.error {
        return Err(syntax_error(cx, message));
    }
    let result = cx.vm.new_object();
    for (name, n) in [("read", decoded.read), ("written", decoded.bytes.len())] {
        let key = cx.vm.atoms.intern(name);
        cx.vm.define_value(result, key, JsValue::number(n as f64), PropFlags::DEFAULT);
    }
    Ok(JsValue::from_obj(result))
}

fn from_base64_static(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (text, url, last) = base64_args(cx, a)?;
    charge(cx, &text)?;
    finish_new(cx, from_base64(&text, url, last, usize::MAX))
}

fn set_from_base64(cx: &mut JsContext, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let array = receiver(cx, this)?;
    writable(cx, array)?;
    let (text, url, last) = base64_args(cx, a)?;
    let (buffer, start, len) = bounds(cx, array)?;
    charge(cx, &text)?;
    finish_set(cx, (buffer, start), from_base64(&text, url, last, len))
}

fn from_hex_static(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let text = text_arg(cx, arg(a, 0))?;
    charge(cx, &text)?;
    finish_new(cx, from_hex(&text, usize::MAX))
}

fn set_from_hex(cx: &mut JsContext, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let array = receiver(cx, this)?;
    writable(cx, array)?;
    let text = text_arg(cx, arg(a, 0))?;
    let (buffer, start, len) = bounds(cx, array)?;
    charge(cx, &text)?;
    finish_set(cx, (buffer, start), from_hex(&text, len))
}
