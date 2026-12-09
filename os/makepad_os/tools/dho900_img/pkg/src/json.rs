//! A small, strict JSON reader and writer for the package manifest.
//!
//! Reading accepts RFC 8259 JSON with these restrictions, each a refusal rather than a guess:
//! numbers are non-negative integers that fit a `u64` (no sign, fraction, exponent or leading
//! zero); object keys are unique; nesting is at most `MAX_DEPTH` deep; an object or array
//! holds at most `MAX_ITEMS` members; nothing but whitespace follows the value. The work is
//! linear in the input: duplicate keys are found through a set, not by rescanning. Strings must be valid UTF-8 with escaped control characters, and `\u`
//! escapes must pair their surrogates.
//!
//! Writing emits the compact canonical form: no whitespace, the caller's key order, `"` `\`
//! and control characters escaped, everything else as UTF-8.

pub const MAX_DEPTH: usize = 8;
pub const MAX_ITEMS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Null,
    Bool(bool),
    Num(u64),
    Str(String),
    Arr(Vec<Value>),
    /// Keys in document order (unique).
    Obj(Vec<(String, Value)>),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Value::Num(n) => Some(*n),
            _ => None,
        }
    }
}

pub fn parse(bytes: &[u8]) -> Result<Value, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("manifest is not UTF-8: {e}"))?;
    let mut p = Parser { s: text.as_bytes(), at: 0 };
    let v = p.value(0)?;
    p.ws();
    if p.at != p.s.len() {
        return Err(p.err("trailing data after the JSON value"));
    }
    Ok(v)
}

struct Parser<'a> {
    s: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn err(&self, what: &str) -> String {
        format!("manifest JSON at byte {}: {what}", self.at)
    }

    fn ws(&mut self) {
        while matches!(self.s.get(self.at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        if self.s.get(self.at) == Some(&c) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn literal(&mut self, word: &str, v: Value) -> Result<Value, String> {
        if self.s[self.at..].starts_with(word.as_bytes()) {
            self.at += word.len();
            Ok(v)
        } else {
            Err(self.err("unknown literal"))
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value, String> {
        self.ws();
        match self.s.get(self.at) {
            None => Err(self.err("unexpected end")),
            Some(b'{') => self.object(depth + 1),
            Some(b'[') => self.array(depth + 1),
            Some(b'"') => Ok(Value::Str(self.string()?)),
            Some(b't') => self.literal("true", Value::Bool(true)),
            Some(b'f') => self.literal("false", Value::Bool(false)),
            Some(b'n') => self.literal("null", Value::Null),
            Some(b'0'..=b'9') => self.number(),
            Some(_) => Err(self.err("expected a value (numbers must be non-negative integers)")),
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value, String> {
        if depth > MAX_DEPTH {
            return Err(self.err("nested too deeply"));
        }
        self.at += 1;
        let mut fields: Vec<(String, Value)> = Vec::new();
        let mut keys = std::collections::BTreeSet::new();
        self.ws();
        if self.eat(b'}') {
            return Ok(Value::Obj(fields));
        }
        loop {
            self.ws();
            if self.s.get(self.at) != Some(&b'"') {
                return Err(self.err("expected a string key"));
            }
            let key = self.string()?;
            if !keys.insert(key.clone()) {
                return Err(self.err(&format!("duplicate key {key:?}")));
            }
            if fields.len() == MAX_ITEMS {
                return Err(self.err("too many object members"));
            }
            self.ws();
            if !self.eat(b':') {
                return Err(self.err("expected ':'"));
            }
            let v = self.value(depth)?;
            fields.push((key, v));
            self.ws();
            if self.eat(b'}') {
                return Ok(Value::Obj(fields));
            }
            if !self.eat(b',') {
                return Err(self.err("expected ',' or '}'"));
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Value, String> {
        if depth > MAX_DEPTH {
            return Err(self.err("nested too deeply"));
        }
        self.at += 1;
        let mut items = Vec::new();
        self.ws();
        if self.eat(b']') {
            return Ok(Value::Arr(items));
        }
        loop {
            if items.len() == MAX_ITEMS {
                return Err(self.err("too many array items"));
            }
            items.push(self.value(depth)?);
            self.ws();
            if self.eat(b']') {
                return Ok(Value::Arr(items));
            }
            if !self.eat(b',') {
                return Err(self.err("expected ',' or ']'"));
            }
        }
    }

    fn number(&mut self) -> Result<Value, String> {
        let start = self.at;
        while matches!(self.s.get(self.at), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        if matches!(self.s.get(self.at), Some(b'.' | b'e' | b'E')) {
            return Err(self.err("numbers must be whole"));
        }
        let digits = &self.s[start..self.at];
        if digits.len() > 1 && digits[0] == b'0' {
            return Err(self.err("leading zero"));
        }
        let text = std::str::from_utf8(digits).unwrap();
        text.parse::<u64>().map(Value::Num).map_err(|_| self.err("number does not fit 64 bits"))
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let digits = self.s.get(self.at..self.at + 4).ok_or_else(|| self.err("short \\u escape"))?;
        let mut v = 0;
        for &d in digits {
            v = v << 4 | (d as char).to_digit(16).ok_or_else(|| self.err("bad \\u escape"))?;
        }
        self.at += 4;
        Ok(v)
    }

    fn string(&mut self) -> Result<String, String> {
        self.at += 1; // the opening quote
        let mut out = String::new();
        loop {
            let start = self.at;
            while let Some(&c) = self.s.get(self.at) {
                if c == b'"' || c == b'\\' || c < 0x20 {
                    break;
                }
                self.at += 1;
            }
            // The input is valid UTF-8 and the stops are ASCII, so the run is too.
            out.push_str(std::str::from_utf8(&self.s[start..self.at]).unwrap());
            match self.s.get(self.at) {
                None => return Err(self.err("unterminated string")),
                Some(b'"') => {
                    self.at += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.at += 1;
                    let e = *self.s.get(self.at).ok_or_else(|| self.err("unterminated escape"))?;
                    self.at += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            let code = match hi {
                                0xd800..=0xdbff => {
                                    if !(self.eat(b'\\') && self.eat(b'u')) {
                                        return Err(self.err("unpaired high surrogate"));
                                    }
                                    let lo = self.hex4()?;
                                    if !(0xdc00..=0xdfff).contains(&lo) {
                                        return Err(self.err("unpaired high surrogate"));
                                    }
                                    0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00)
                                }
                                0xdc00..=0xdfff => return Err(self.err("unpaired low surrogate")),
                                c => c,
                            };
                            out.push(char::from_u32(code).ok_or_else(|| self.err("bad code point"))?);
                        }
                        _ => return Err(self.err("unknown escape")),
                    }
                }
                Some(_) => return Err(self.err("unescaped control character in string")),
            }
        }
    }
}

/// Appends `s` as a JSON string literal.
pub fn write_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_reader_round_trips_the_writer_and_refuses_the_rest() {
        let tricky = "line\nquote\" back\\ tab\t bell\u{7} del\u{7f} é 🦀";
        let mut doc = String::from("{\"s\":");
        write_str(&mut doc, tricky);
        doc.push_str(",\"n\":18446744073709551615,\"a\":[true,false,null,0]}");
        let v = parse(doc.as_bytes()).unwrap();
        let Value::Obj(fields) = v else { panic!("object") };
        assert_eq!(fields[0].1.as_str(), Some(tricky));
        assert_eq!(fields[1].1.as_u64(), Some(u64::MAX));
        assert_eq!(fields[2].1, Value::Arr(vec![Value::Bool(true), Value::Bool(false), Value::Null, Value::Num(0)]));
        assert_eq!(parse(br#" { "k" : "\ud83e\udd80\u00e9\/" } "#).unwrap(), Value::Obj(vec![("k".into(), Value::Str("🦀é/".into()))]));
        for bad in [
            &b"{\"a\":1,\"a\":2}"[..],
            b"-1",
            b"1.5",
            b"1e3",
            b"01",
            b"18446744073709551616",
            b"\"raw\ncontrol\"",
            b"\"\\ud800\"",
            b"\"\\udc00\"",
            b"\"\\x\"",
            b"[1,]",
            b"{}x",
            b"[[[[[[[[[1]]]]]]]]]",
            b"\"unterminated",
            b"tru",
            b"\xff",
        ] {
            assert!(parse(bad).is_err(), "{:?} must be refused", String::from_utf8_lossy(bad));
        }
        assert!(parse(b"[[[[[[[[1]]]]]]]]").is_ok(), "depth {MAX_DEPTH} is allowed");
        let many = |n: usize| format!("[{}]", vec!["0"; n].join(","));
        assert!(parse(many(MAX_ITEMS).as_bytes()).is_ok());
        assert!(parse(many(MAX_ITEMS + 1).as_bytes()).unwrap_err().contains("too many"));
        let keys = |n: usize| format!("{{{}}}", (0..n).map(|i| format!("\"k{i}\":0")).collect::<Vec<_>>().join(","));
        assert!(parse(keys(MAX_ITEMS).as_bytes()).is_ok());
        assert!(parse(keys(MAX_ITEMS + 1).as_bytes()).unwrap_err().contains("too many"));
    }
}
