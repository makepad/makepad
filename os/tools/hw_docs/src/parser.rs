use std::collections::BTreeMap;
use std::fmt;
use std::iter::Peekable;
use std::str::Chars;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Value {
    Str(String),
    Int(i64),
    Bool(bool),
    Array(Vec<Value>),
}

impl Value {
    pub fn string(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn display(&self) -> String {
        match self {
            Self::Str(s) => s.clone(),
            Self::Array(a) => a.iter().map(Value::display).collect::<Vec<_>>().join(", "),
            _ => self.to_string(),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Str(s) => {
                f.write_str("\"")?;
                for c in s.chars() {
                    match c {
                        '"' => f.write_str("\\\"")?,
                        '\\' => f.write_str("\\\\")?,
                        '\n' => f.write_str("\\n")?,
                        '\r' => f.write_str("\\r")?,
                        '\t' => f.write_str("\\t")?,
                        _ => write!(f, "{c}")?,
                    }
                }
                f.write_str("\"")
            }
            Self::Int(n) => write!(f, "{n}"),
            Self::Bool(b) => write!(f, "{b}"),
            Self::Array(a) => write!(
                f,
                "[{}]",
                a.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    pub section: String,
    pub line: usize,
    pub fields: BTreeMap<String, Value>,
}

impl Row {
    pub fn s(&self, key: &str) -> &str {
        self.fields.get(key).and_then(Value::string).unwrap_or("")
    }
    pub fn cell(&self, key: &str) -> String {
        self.fields.get(key).map(Value::display).unwrap_or_default()
    }
}

type Cursor<'a> = Peekable<Chars<'a>>;

fn spaces(c: &mut Cursor<'_>) {
    while matches!(c.peek(), Some(' ' | '\t')) {
        c.next();
    }
}

fn scalar(c: &mut Cursor<'_>) -> Result<Value, String> {
    if c.next_if_eq(&'"').is_some() {
        let mut s = String::new();
        while let Some(ch) = c.next() {
            match ch {
                '"' => return Ok(Value::Str(s)),
                '\\' => s.push(match c.next() {
                    Some(ch @ ('"' | '\\')) => ch,
                    Some('n') => '\n',
                    Some('t') => '\t',
                    Some('r') => '\r',
                    _ => return Err("unsupported string escape".into()),
                }),
                ch if ch.is_control() && ch != '\t' => {
                    return Err("control character in string".into())
                }
                ch => s.push(ch),
            }
        }
        return Err("unclosed string".into());
    }
    let mut word = String::new();
    while c
        .peek()
        .is_some_and(|x| !x.is_whitespace() && !matches!(x, ',' | ']' | '#'))
    {
        word.push(c.next().unwrap());
    }
    match word.as_str() {
        "true" => Ok(Value::Bool(true)),
        "false" => Ok(Value::Bool(false)),
        _ => {
            let digits = word.trim_start_matches(['+', '-']);
            if !digits.bytes().all(|b| b.is_ascii_digit())
                || (digits.len() > 1 && digits.starts_with('0'))
            {
                return Err(format!("invalid scalar {word:?}"));
            }
            word.parse()
                .map(Value::Int)
                .map_err(|_| format!("invalid integer {word:?}"))
        }
    }
}

pub fn value(input: &str) -> Result<Value, String> {
    let mut c = input.chars().peekable();
    spaces(&mut c);
    let result = if c.next_if_eq(&'[').is_some() {
        let mut a = Vec::new();
        loop {
            spaces(&mut c);
            if c.next_if_eq(&']').is_some() {
                break;
            }
            let item = scalar(&mut c)?;
            if matches!(item, Value::Bool(_))
                || a.first()
                    .is_some_and(|v| std::mem::discriminant(v) != std::mem::discriminant(&item))
            {
                return Err("expected homogeneous string or integer array".into());
            }
            a.push(item);
            spaces(&mut c);
            if c.next_if_eq(&']').is_some() {
                break;
            }
            if c.next_if_eq(&',').is_none() {
                return Err("expected comma or closing bracket".into());
            }
        }
        Value::Array(a)
    } else {
        scalar(&mut c)?
    };
    spaces(&mut c);
    if !matches!(c.peek(), None | Some('#')) {
        return Err("trailing characters".into());
    }
    Ok(result)
}

fn bare_key(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub fn parse(input: &str) -> Result<Vec<Row>, String> {
    let mut rows: Vec<Row> = Vec::new();
    for (i, line) in input.lines().enumerate() {
        let n = i + 1;
        let s = line.trim();
        if s.is_empty() || s.starts_with('#') {
            continue;
        }
        if s.starts_with('[') {
            let name = s
                .split('#')
                .next()
                .unwrap()
                .trim_end()
                .strip_prefix("[[")
                .and_then(|s| s.strip_suffix("]]"))
                .filter(|s| bare_key(s));
            rows.push(Row {
                section: name
                    .ok_or_else(|| format!("line {n}: invalid table header"))?
                    .into(),
                line: n,
                fields: BTreeMap::new(),
            });
        } else {
            let (key, raw) = s
                .split_once('=')
                .ok_or_else(|| format!("line {n}: expected key = value"))?;
            let key = key.trim();
            if !bare_key(key) {
                return Err(format!("line {n}: invalid key"));
            }
            let row = rows
                .last_mut()
                .ok_or_else(|| format!("line {n}: field outside table"))?;
            let v = value(raw).map_err(|e| format!("line {n}: {key}: {e}"))?;
            if row.fields.insert(key.into(), v).is_some() {
                return Err(format!("line {n}: duplicate key {key}"));
            }
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn subset_round_trip() {
        let data = r##"[[gpu]] # comment
name = "display #1 \"α\", ="
versions = ["1,2", "#2",]
indexes = [-1, +2]
active = true
empty = []"##;
        let row = parse(data).unwrap().pop().unwrap();
        assert_eq!(row.s("name"), "display #1 \"α\", =");
        for v in row.fields.values() {
            assert_eq!(value(&v.to_string()).unwrap(), *v);
        }
    }

    #[test]
    fn syntax_errors_include_line() {
        for s in [
            "a = [1,,2]",
            "a = [1",
            "a = [1,\"2\"]",
            "a = [true]",
            "a=\"unterminated",
            "a=\"bad\\q\"",
            "a=true false",
            "x=1",
            "[gpu]",
            "a=01",
            "a=9223372036854775808",
        ] {
            assert!(
                parse(&format!("[[gpu]]\nx=0\n{s}"))
                    .unwrap_err()
                    .contains("line 3"),
                "{s}"
            );
        }
        assert!(parse("a=1").is_err());
    }
}
