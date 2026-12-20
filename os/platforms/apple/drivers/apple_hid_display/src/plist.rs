//! A small XML property-list reader for what the DCP streams to the AP (`D127`..`D129`): the
//! exported `TimingElements` and `ColorElements`.
//!
//! It accepts the plist XML vocabulary (`dict`, `array`, `key`, `string`, `integer`, `real`,
//! `true`, `false`, `data`, `date`), empty elements (`<dict/>`), the XML prologue, comments and
//! DOCTYPE, the five predefined entities, decimal and `0x` hexadecimal integers, and the
//! `ID` / `IDREF` attributes some serializers use to share repeated objects.
//!
//! Cost: O(input) time; the tree holds one copy of every key and value. Nesting deeper than
//! [`MAX_DEPTH`] is refused rather than recursed into.
#![forbid(unsafe_code)]

use alloc::string::String;
use alloc::vec::Vec;

/// Nesting limit for `dict` / `array`: the parser recurses once per level.
pub const MAX_DEPTH: usize = 32;
/// Total `Value` nodes (including `IDREF` expansions) allowed in one parsed plist.
pub const MAX_NODES: usize = 131_072;
/// Total expanded payload bytes (strings, data, dict keys) allowed in one parsed plist.
pub const MAX_BYTES: usize = 24 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Dict(Vec<(String, Value)>),
    Array(Vec<Value>),
    String(String),
    Integer(i128),
    Real(String),
    Bool(bool),
    Data(Vec<u8>),
    Date(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlistError {
    /// Input ended inside an element.
    Eof,
    /// A tag this reader does not know, or a closing tag that does not match.
    Syntax(usize),
    /// An integer that does not parse.
    Number(usize),
    TooDeep,
    /// Total expanded nodes exceed [`MAX_NODES`].
    TooLarge,
    /// An `IDREF` to an object not seen yet.
    UnknownRef(usize),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Dict(kv) => kv.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    /// Like [`Value::get`], ignoring ASCII case.
    pub fn get_ci(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Dict(kv) => kv.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn as_int(&self) -> Option<i128> {
        match self {
            Value::Integer(i) => Some(*i),
            Value::Bool(b) => Some(i128::from(*b)),
            Value::Real(r) => r.split('.').next()?.trim().parse().ok(),
            _ => None,
        }
    }
    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        let kv: &[(String, Value)] = match self {
            Value::Dict(kv) => kv,
            _ => &[],
        };
        kv.iter().map(|(k, _)| k.as_str())
    }
}

/// Parses one plist document (XML or `OSSerializeBinary` `0x000000d3`).
pub fn parse(text: &[u8]) -> Result<Value, PlistError> {
    if text.starts_with(&[0xd3, 0x00, 0x00, 0x00]) {
        return parse_binary(text);
    }
    let mut p = Parser { s: text, at: 0, ids: Vec::new(), nodes: 0, bytes: 0 };
    let mut wrapped = false;
    let val = loop {
        let tag = p.next_tag()?;
        match tag.name {
            "plist" if !tag.closing && !wrapped => {
                if tag.empty {
                    return Err(PlistError::Eof);
                }
                wrapped = true;
            }
            _ => break p.value(tag, 0)?,
        }
    };
    if wrapped {
        let close = p.next_tag()?;
        if !(close.closing && close.name == "plist") {
            return Err(PlistError::Syntax(close.at));
        }
    }
    if p.try_next_tag()?.is_some() {
        return Err(PlistError::Syntax(p.at));
    }
    Ok(val)
}

struct Tag<'a> {
    name: &'a str,
    closing: bool,
    empty: bool,
    id: Option<usize>,
    idref: Option<usize>,
    at: usize,
}

struct Parser<'a> {
    s: &'a [u8],
    at: usize,
    ids: Vec<(usize, usize, usize, Value)>,
    nodes: usize,
    bytes: usize,
}

fn value_stats(root: &Value, base_depth: usize) -> Option<(usize, usize)> {
    let mut stack = Vec::new();
    stack.try_reserve(16).ok()?;
    stack.push((root, base_depth));
    let mut count = 0usize;
    let mut bytes = 0usize;
    while let Some((v, d)) = stack.pop() {
        if d > MAX_DEPTH {
            return None;
        }
        count = count.checked_add(1)?;
        if count > MAX_NODES {
            return None;
        }
        match v {
            Value::Dict(kv) => {
                stack.try_reserve(kv.len()).ok()?;
                for (k, child) in kv {
                    bytes = bytes.checked_add(k.len())?;
                    stack.push((child, d + 1));
                }
            }
            Value::Array(items) => {
                stack.try_reserve(items.len()).ok()?;
                for child in items {
                    stack.push((child, d + 1));
                }
            }
            Value::String(s) => bytes = bytes.checked_add(s.len())?,
            Value::Real(s) | Value::Date(s) => bytes = bytes.checked_add(s.len())?,
            Value::Data(b) => bytes = bytes.checked_add(b.len())?,
            Value::Integer(_) | Value::Bool(_) => {}
        }
        if bytes > MAX_BYTES {
            return None;
        }
    }
    Some((count, bytes))
}

impl<'a> Parser<'a> {
    /// Returns the next element tag, or `Ok(None)` if only trailing whitespace/comments remain.
    fn try_next_tag(&mut self) -> Result<Option<Tag<'a>>, PlistError> {
        loop {
            let Some(rel) = self.s[self.at..].iter().position(|&c| c == b'<') else {
                if self.s[self.at..].iter().any(|c| !c.is_ascii_whitespace()) {
                    return Err(PlistError::Syntax(self.at));
                }
                return Ok(None);
            };
            if self.s[self.at..self.at + rel].iter().any(|c| !c.is_ascii_whitespace()) {
                return Err(PlistError::Syntax(self.at));
            }
            let start = self.at + rel;
            let rest = &self.s[start..];
            if rest.starts_with(b"<!--") {
                self.at = find(self.s, start + 4, b"-->").ok_or(PlistError::Eof)? + 3;
                continue;
            }
            let end = self.s[start..].iter().position(|&c| c == b'>').ok_or(PlistError::Eof)? + start;
            self.at = end + 1;
            if rest.starts_with(b"<?") || rest.starts_with(b"<!") {
                continue;
            }
            let inner = core::str::from_utf8(&self.s[start + 1..end]).map_err(|_| PlistError::Syntax(start))?;
            let (closing, inner) = match inner.strip_prefix('/') {
                Some(i) => (true, i),
                None => (false, inner),
            };
            let (empty, inner) = match inner.strip_suffix('/') {
                Some(i) => (true, i),
                None => (false, inner),
            };
            if closing && empty {
                return Err(PlistError::Syntax(start));
            }
            let mut parts = inner.split_ascii_whitespace();
            let name = parts.next().ok_or(PlistError::Syntax(start))?;
            let (mut id, mut idref) = (None, None);
            for attr in parts {
                let Some((k, v)) = attr.split_once('=') else { continue };
                let v = v.trim_matches(|c| c == '"' || c == '\'').parse().ok();
                match k {
                    "ID" => id = v,
                    "IDREF" => idref = v,
                    _ => {}
                }
            }
            return Ok(Some(Tag { name, closing, empty, id, idref, at: start }));
        }
    }

    /// The next element tag, skipping text between tags, the prologue, comments and DOCTYPE.
    fn next_tag(&mut self) -> Result<Tag<'a>, PlistError> {
        self.try_next_tag()?.ok_or(PlistError::Eof)
    }

    /// The text up to the closing tag `name`, entities decoded.
    fn text(&mut self, name: &str) -> Result<String, PlistError> {
        let start = self.at;
        let close = find_close(self.s, start, name).ok_or(PlistError::Eof)?;
        self.at = close + name.len() + 3;
        unescape(&self.s[start..close])
    }

    fn charge(&mut self, nodes: usize, bytes: usize) -> Result<(), PlistError> {
        let next_nodes = self.nodes.checked_add(nodes).filter(|&n| n <= MAX_NODES).ok_or(PlistError::TooLarge)?;
        let next_bytes = self.bytes.checked_add(bytes).filter(|&b| b <= MAX_BYTES).ok_or(PlistError::TooLarge)?;
        self.nodes = next_nodes;
        self.bytes = next_bytes;
        Ok(())
    }

    fn value(&mut self, tag: Tag<'a>, depth: usize) -> Result<Value, PlistError> {
        if depth > MAX_DEPTH {
            return Err(PlistError::TooDeep);
        }
        if tag.closing {
            return Err(PlistError::Syntax(tag.at));
        }
        if let Some(r) = tag.idref {
            let &(_, count, byte_cost, ref orig) = self.ids.iter().rev().find(|(id, _, _, _)| *id == r).ok_or(PlistError::UnknownRef(tag.at))?;
            // Reject expansion that would exceed depth, node, or byte budgets before cloning.
            if value_stats(orig, depth).is_none()
                || self.nodes.checked_add(count).is_none_or(|t| t > MAX_NODES)
                || self.bytes.checked_add(byte_cost).is_none_or(|b| b > MAX_BYTES)
            {
                return Err(PlistError::TooLarge);
            }
            let cloned = try_clone_value(orig).ok_or(PlistError::TooLarge)?;
            self.nodes += count;
            self.bytes += byte_cost;
            if !tag.empty {
                self.text(tag.name)?;
            }
            return Ok(cloned);
        }
        self.charge(1, 0)?;
        let v = match tag.name {
            "dict" => {
                let mut kv = Vec::new();
                if !tag.empty {
                    loop {
                        let t = self.next_tag()?;
                        if t.closing && t.name == "dict" {
                            break;
                        }
                        if t.name != "key" || t.closing {
                            return Err(PlistError::Syntax(t.at));
                        }
                        let key = if t.empty { String::new() } else { self.text("key")? };
                        self.charge(0, key.len())?;
                        let vt = self.next_tag()?;
                        try_push(&mut kv, (key, self.value(vt, depth + 1)?))?;
                    }
                }
                Value::Dict(kv)
            }
            "array" => {
                let mut items = Vec::new();
                if !tag.empty {
                    loop {
                        let t = self.next_tag()?;
                        if t.closing && t.name == "array" {
                            break;
                        }
                        try_push(&mut items, self.value(t, depth + 1)?)?;
                    }
                }
                Value::Array(items)
            }
            "true" | "false" => {
                if !tag.empty {
                    self.text(tag.name)?;
                }
                Value::Bool(tag.name == "true")
            }
            "string" | "integer" | "real" | "data" | "date" => {
                let text = if tag.empty { String::new() } else { self.text(tag.name)? };
                match tag.name {
                    "string" => {
                        self.charge(0, text.len())?;
                        Value::String(text)
                    }
                    "integer" => Value::Integer(parse_int(text.trim()).ok_or(PlistError::Number(tag.at))?),
                    "real" => {
                        let trimmed = text.trim();
                        self.charge(0, trimmed.len())?;
                        Value::Real(try_string(trimmed)?)
                    }
                    "date" => {
                        self.charge(0, text.len())?;
                        Value::Date(text)
                    }
                    _ => {
                        let data = base64(text.as_bytes()).ok_or(PlistError::TooLarge)?;
                        self.charge(0, data.len())?;
                        Value::Data(data)
                    }
                }
            }
            _ => return Err(PlistError::Syntax(tag.at)),
        };
        if let Some(id) = tag.id {
            let (count, byte_cost) = value_stats(&v, 0).ok_or(PlistError::TooLarge)?;
            self.charge(count, byte_cost)?;
            let copy = try_clone_value(&v).ok_or(PlistError::TooLarge)?;
            try_push(&mut self.ids, (id, count, byte_cost, copy))?;
        }
        Ok(v)
    }
}

fn parse_binary(b: &[u8]) -> Result<Value, PlistError> {
    let mut d = BinParser { b, at: 4, objs: Vec::new(), nodes: 0, bytes: 0 };
    let val = d.value(0)?;
    if d.b[d.at..].iter().any(|&x| x != 0) {
        return Err(PlistError::Syntax(d.at));
    }
    Ok(val)
}

struct BinParser<'a> {
    b: &'a [u8],
    at: usize,
    objs: Vec<Option<(usize, usize, Value)>>,
    nodes: usize,
    bytes: usize,
}

impl<'a> BinParser<'a> {
    fn charge(&mut self, nodes: usize, bytes: usize) -> Result<(), PlistError> {
        let next_nodes = self.nodes.checked_add(nodes).filter(|&n| n <= MAX_NODES).ok_or(PlistError::TooLarge)?;
        let next_bytes = self.bytes.checked_add(bytes).filter(|&b| b <= MAX_BYTES).ok_or(PlistError::TooLarge)?;
        self.nodes = next_nodes;
        self.bytes = next_bytes;
        Ok(())
    }

    fn u32le(&mut self) -> Result<u32, PlistError> {
        let s = self.b.get(self.at..self.at + 4).ok_or(PlistError::Eof)?;
        self.at += 4;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn u64le(&mut self) -> Result<u64, PlistError> {
        let s = self.b.get(self.at..self.at + 8).ok_or(PlistError::Eof)?;
        self.at += 8;
        Ok(u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
    }

    fn aligned_slice(&mut self, len: usize) -> Result<&'a [u8], PlistError> {
        let padded = len.checked_add(3).ok_or(PlistError::TooLarge)? & !3;
        let end = self.at.checked_add(padded).ok_or(PlistError::Eof)?;
        if end > self.b.len() {
            return Err(PlistError::Eof);
        }
        let s = &self.b[self.at..self.at + len];
        self.at = end;
        Ok(s)
    }

    fn value(&mut self, depth: usize) -> Result<Value, PlistError> {
        if depth > MAX_DEPTH {
            return Err(PlistError::TooDeep);
        }
        let tag_at = self.at;
        let tag = self.u32le()?;
        let kind = (tag >> 24) & 0x7f;
        let len = (tag & 0x00ff_ffff) as usize;
        if kind == 13 {
            let slot = self.objs.get(len).and_then(|o| o.as_ref()).ok_or(PlistError::UnknownRef(tag_at))?;
            let (count, byte_cost, orig) = (slot.0, slot.1, &slot.2);
            if value_stats(orig, depth).is_none()
                || self.nodes.checked_add(count).is_none_or(|t| t > MAX_NODES)
                || self.bytes.checked_add(byte_cost).is_none_or(|b| b > MAX_BYTES)
            {
                return Err(PlistError::TooLarge);
            }
            let cloned = try_clone_value(orig).ok_or(PlistError::TooLarge)?;
            self.nodes += count;
            self.bytes += byte_cost;
            return Ok(cloned);
        }
        self.charge(1, 0)?;
        let slot = self.objs.len();
        try_push(&mut self.objs, None)?;
        let val = match kind {
            1 => {
                let mut kv = Vec::new();
                kv.try_reserve(len.min(64)).map_err(|_| PlistError::TooLarge)?;
                for _ in 0..len {
                    let key_val = self.value(depth + 1)?;
                    let Value::String(k) = key_val else {
                        return Err(PlistError::Syntax(tag_at));
                    };
                    let v = self.value(depth + 1)?;
                    try_push(&mut kv, (k, v))?;
                }
                Value::Dict(kv)
            }
            2 | 3 => {
                let mut items = Vec::new();
                items.try_reserve(len.min(64)).map_err(|_| PlistError::TooLarge)?;
                for _ in 0..len {
                    try_push(&mut items, self.value(depth + 1)?)?;
                }
                Value::Array(items)
            }
            4 => {
                let bytes = len.div_ceil(8);
                let v = match bytes {
                    1..=4 => i128::from(self.u32le()?),
                    5..=8 => i128::from(self.u64le()?),
                    _ => return Err(PlistError::Syntax(tag_at)),
                };
                Value::Integer(v)
            }
            9 => {
                let raw = self.aligned_slice(len)?;
                let trimmed = raw.strip_suffix(&[0]).unwrap_or(raw);
                let mut s = String::new();
                try_push_lossy(&mut s, trimmed)?;
                self.charge(0, s.len())?;
                Value::String(s)
            }
            10 => {
                let raw = self.aligned_slice(len)?;
                self.charge(0, raw.len())?;
                let mut out = Vec::new();
                out.try_reserve_exact(raw.len()).map_err(|_| PlistError::TooLarge)?;
                out.extend_from_slice(raw);
                Value::Data(out)
            }
            11 => Value::Bool(len != 0),
            _ => return Err(PlistError::Syntax(tag_at)),
        };
        let (count, byte_cost) = value_stats(&val, 0).ok_or(PlistError::TooLarge)?;
        let copy = try_clone_value(&val).ok_or(PlistError::TooLarge)?;
        self.objs[slot] = Some((count, byte_cost, copy));
        Ok(val)
    }
}

fn try_push<T>(v: &mut Vec<T>, item: T) -> Result<(), PlistError> {
    if v.len() == v.capacity() {
        v.try_reserve(1).map_err(|_| PlistError::TooLarge)?;
    }
    v.push(item);
    Ok(())
}

fn try_string(s: &str) -> Result<String, PlistError> {
    let mut out = String::new();
    out.try_reserve_exact(s.len()).map_err(|_| PlistError::TooLarge)?;
    out.push_str(s);
    Ok(out)
}

fn try_clone_value(v: &Value) -> Option<Value> {
    match v {
        Value::Bool(b) => Some(Value::Bool(*b)),
        Value::Integer(n) => Some(Value::Integer(*n)),
        Value::String(s) => {
            let mut out = String::new();
            out.try_reserve_exact(s.len()).ok()?;
            out.push_str(s);
            Some(Value::String(out))
        }
        Value::Real(s) => {
            let mut out = String::new();
            out.try_reserve_exact(s.len()).ok()?;
            out.push_str(s);
            Some(Value::Real(out))
        }
        Value::Date(s) => {
            let mut out = String::new();
            out.try_reserve_exact(s.len()).ok()?;
            out.push_str(s);
            Some(Value::Date(out))
        }
        Value::Data(b) => {
            let mut out = Vec::new();
            out.try_reserve_exact(b.len()).ok()?;
            out.extend_from_slice(b);
            Some(Value::Data(out))
        }
        Value::Array(items) => {
            let mut out = Vec::new();
            out.try_reserve_exact(items.len()).ok()?;
            for item in items {
                out.push(try_clone_value(item)?);
            }
            Some(Value::Array(out))
        }
        Value::Dict(kv) => {
            let mut out = Vec::new();
            out.try_reserve_exact(kv.len()).ok()?;
            for (k, val) in kv {
                let mut kc = String::new();
                kc.try_reserve_exact(k.len()).ok()?;
                kc.push_str(k);
                out.push((kc, try_clone_value(val)?));
            }
            Some(Value::Dict(out))
        }
    }
}

fn find(s: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    s.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|p| p + from)
}

fn find_close(s: &[u8], from: usize, name: &str) -> Option<usize> {
    let mut at = from;
    loop {
        let p = find(s, at, b"</")?;
        let after = &s[p + 2..];
        if after.starts_with(name.as_bytes()) && after.get(name.len()) == Some(&b'>') {
            return Some(p);
        }
        at = p + 2;
    }
}

fn parse_int(t: &str) -> Option<i128> {
    let (neg, t) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t),
    };
    let u = match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(h) => u128::from_str_radix(h, 16).ok()?,
        None => t.parse::<u128>().ok()?,
    };
    if neg {
        if u == i128::MIN.unsigned_abs() {
            Some(i128::MIN)
        } else {
            i128::try_from(u).ok()?.checked_neg()
        }
    } else {
        i128::try_from(u).ok()
    }
}

fn try_push_str(out: &mut String, s: &str) -> Result<(), PlistError> {
    if out.len().checked_add(s.len()).is_none_or(|n| n > MAX_BYTES) {
        return Err(PlistError::TooLarge);
    }
    out.try_reserve(s.len()).map_err(|_| PlistError::TooLarge)?;
    out.push_str(s);
    Ok(())
}

fn try_push_lossy(out: &mut String, raw: &[u8]) -> Result<(), PlistError> {
    for chunk in raw.utf8_chunks() {
        try_push_str(out, chunk.valid())?;
        if !chunk.invalid().is_empty() {
            try_push_str(out, "\u{FFFD}")?;
        }
    }
    Ok(())
}

fn unescape(raw: &[u8]) -> Result<String, PlistError> {
    if raw.len() > MAX_BYTES {
        return Err(PlistError::TooLarge);
    }
    let mut out = String::new();
    out.try_reserve(raw.len()).map_err(|_| PlistError::TooLarge)?;
    if !raw.contains(&b'&') {
        try_push_lossy(&mut out, raw)?;
        return Ok(out);
    }
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'&' {
            let rest = &raw[i..];
            let rep = [
                (&b"&lt;"[..], "<"),
                (&b"&gt;"[..], ">"),
                (&b"&quot;"[..], "\""),
                (&b"&apos;"[..], "'"),
                (&b"&amp;"[..], "&"),
            ].into_iter().find(|(pat, _)| rest.starts_with(pat));
            if let Some((pat, ch)) = rep {
                try_push_str(&mut out, ch)?;
                i += pat.len();
                continue;
            }
        }
        let next_amp = raw[i + 1..].iter().position(|&b| b == b'&').map_or(raw.len(), |p| i + 1 + p);
        let span = if raw[i] == b'&' {
            try_push_str(&mut out, "&")?;
            &raw[i + 1..next_amp]
        } else {
            &raw[i..next_amp]
        };
        try_push_lossy(&mut out, span)?;
        i = next_amp;
    }
    Ok(out)
}

fn base64(text: &[u8]) -> Option<Vec<u8>> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut out = Vec::new();
    out.try_reserve(text.len() / 4 * 3 + 3).ok()?;
    let (mut acc, mut bits) = (0u32, 0);
    for v in text.iter().filter_map(|&c| val(c)) {
        acc = acc << 6 | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn parses_nested_plist_with_prologue_comments_and_entities() {
        let doc = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><!-- exported -->
<array>
  <dict>
    <key>ID</key><integer>5</integer>
    <key>Name</key><string>a &lt;b&gt; &amp; c</string>
    <key>Rate</key><real>60.000</real>
    <key>Flags</key><integer>0x1f</integer>
    <key>Neg</key><integer>-3</integer>
    <key>On</key><true/>
    <key>Blob</key><data>AQID</data>
    <key>Empty</key><dict/>
    <key>List</key><array><integer>1</integer><false/></array>
  </dict>
</array>
</plist>"#;
        let v = parse(doc).unwrap();
        let first = &v.as_array().unwrap()[0];
        assert_eq!(first.get("ID").and_then(Value::as_int), Some(5));
        assert_eq!(first.get("Name").and_then(Value::as_str), Some("a <b> & c"));
        assert_eq!(first.get("Rate").and_then(Value::as_int), Some(60));
        assert_eq!(first.get_ci("flags").and_then(Value::as_int), Some(0x1f));
        assert_eq!(first.get("Neg").and_then(Value::as_int), Some(-3));
        assert_eq!(first.get("On"), Some(&Value::Bool(true)));
        assert_eq!(first.get("Blob"), Some(&Value::Data(vec![1, 2, 3])));
        assert_eq!(first.get("Empty"), Some(&Value::Dict(Vec::new())));
        assert_eq!(first.get("List"), Some(&Value::Array(vec![Value::Integer(1), Value::Bool(false)])));
        assert_eq!(first.keys().collect::<Vec<_>>(), ["ID", "Name", "Rate", "Flags", "Neg", "On", "Blob", "Empty", "List"]);
    }

    #[test]
    fn shared_objects_by_id_and_errors() {
        let doc = br#"<array><dict ID="0"><key>A</key><integer size="32" ID="1">7</integer></dict><dict><key>B</key><integer IDREF="1"/></dict><dict IDREF="0"/></array>"#;
        let v = parse(doc).unwrap();
        let a = v.as_array().unwrap();
        assert_eq!(a[1].get("B").and_then(Value::as_int), Some(7));
        assert_eq!(a[2], a[0]);
        assert_eq!(parse(b"<array><integer IDREF=\"9\"/></array>"), Err(PlistError::UnknownRef(7)));
        assert_eq!(parse(b"<dict><key>A</key><integer>zz</integer></dict>"), Err(PlistError::Number(18)));
        assert_eq!(parse(b"<dict><key>A</key><integer>1</integer>"), Err(PlistError::Eof));
        assert_eq!(parse(b"<dict><integer>1</integer></dict>"), Err(PlistError::Syntax(6)));
        let deep: Vec<u8> = [b"<array>".repeat(MAX_DEPTH + 2), b"</array>".repeat(MAX_DEPTH + 2)].concat();
        assert_eq!(parse(&deep), Err(PlistError::TooDeep));
    }

    #[test]
    fn idref_dag_expansion_respects_node_budget() {
        let mut doc = Vec::from(&b"<array><dict ID=\"0\"><key>A</key><array><integer>1</integer><integer>2</integer></array></dict>"[..]);
        for i in 1..20 {
            let prev = i - 1;
            doc.extend_from_slice(alloc::format!("<array ID=\"{i}\"><dict IDREF=\"{prev}\"/><dict IDREF=\"{prev}\"/><dict IDREF=\"{prev}\"/><dict IDREF=\"{prev}\"/></array>").as_bytes());
        }
        doc.extend_from_slice(b"</array>");
        assert_eq!(parse(&doc), Err(PlistError::TooLarge));
    }

    #[test]
    fn min_int_trailing_tags_unclosed_plist_and_byte_budget() {
        let min_doc = alloc::format!("<plist><integer>{}</integer></plist>", i128::MIN);
        assert_eq!(parse(min_doc.as_bytes()), Ok(Value::Integer(i128::MIN)));
        assert_eq!(parse(b"<plist><integer>1</integer>"), Err(PlistError::Eof));
        assert!(matches!(parse(b"<integer>1</integer><integer>2</integer>"), Err(PlistError::Syntax(_))));
        assert!(matches!(parse(b"<plist><integer>1</integer></plist><true/>"), Err(PlistError::Syntax(_))));
        assert!(matches!(parse(b"<plist><integer>1</integer></plist/>"), Err(PlistError::Syntax(_))));

        // Byte-budget limit stops IDREF duplication of large blobs well within MAX_NODES.
        let big = "A".repeat(4 * 1024 * 1024);
        let bomb = alloc::format!("<array><string ID=\"0\">{big}</string>{}</array>", "<string IDREF=\"0\"/>".repeat(6));
        assert_eq!(parse(bomb.as_bytes()).map(|_| ()), Err(PlistError::TooLarge));
    }
}
