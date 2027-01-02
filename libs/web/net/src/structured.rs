#![forbid(unsafe_code)]

//! Structured field values (RFC 9651): the dictionaries that response headers carry.

use crate::http::{joined_values, tchar};
use makepad_compact_str::CompactStr;

#[derive(Debug, PartialEq)]
pub(crate) enum Item {
    Boolean(bool),
    String(String),
    Token(String),
    /// A valid number, date, byte sequence or display string. No field read here takes one.
    Other,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Member {
    Item(Item),
    List(Vec<Item>),
}

impl Member {
    /// The strings of an inner list that holds nothing else.
    pub(crate) fn strings(self) -> Option<Vec<String>> {
        let Self::List(items) = self else { return None };
        items.into_iter().map(|item| match item {
            Item::String(text) => Some(text),
            _ => None,
        }).collect()
    }
}

/// The dictionary that the fields called `name` make up, each key once with its last value and
/// every parameter dropped. `None` without such a field, or when any of it does not parse.
pub(crate) fn dictionary(headers: &[(CompactStr, CompactStr)], name: &str) -> Option<Vec<(String, Member)>> {
    let joined = joined_values(headers, name, ",")?;
    let mut parser = Parser(joined.trim_matches(' '));
    let mut out: Vec<(String, Member)> = Vec::new();
    while !parser.0.is_empty() {
        let key = parser.key()?;
        let member = if !parser.eat('=') {
            Member::Item(Item::Boolean(true))
        } else if parser.eat('(') {
            Member::List(parser.inner_list()?)
        } else {
            Member::Item(parser.item()?)
        };
        parser.parameters()?;
        match out.iter_mut().find(|(k, _)| *k == key) {
            Some((_, value)) => *value = member,
            None => out.push((key, member)),
        }
        parser.space();
        if !parser.0.is_empty() && !(parser.eat(',') && { parser.space(); !parser.0.is_empty() }) {
            return None;
        }
    }
    Some(out)
}

struct Parser<'a>(&'a str);

impl<'a> Parser<'a> {
    fn eat(&mut self, c: char) -> bool {
        let Some(rest) = self.0.strip_prefix(c) else { return false };
        self.0 = rest;
        true
    }

    fn space(&mut self) {
        self.0 = self.0.trim_start_matches([' ', '\t']);
    }

    /// The longest start made of bytes that `accept` takes.
    fn run(&mut self, accept: impl Fn(u8) -> bool) -> &'a str {
        let end = self.0.bytes().position(|b| !accept(b)).unwrap_or(self.0.len());
        let (run, rest) = self.0.split_at(end);
        self.0 = rest;
        run
    }

    fn key(&mut self) -> Option<String> {
        self.0.starts_with(|c: char| c.is_ascii_lowercase() || c == '*').then(|| {
            self.run(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-.*".contains(&b)).to_owned()
        })
    }

    fn parameters(&mut self) -> Option<()> {
        while self.eat(';') {
            self.0 = self.0.trim_start_matches(' ');
            self.key()?;
            if self.eat('=') {
                self.item()?;
            }
        }
        Some(())
    }

    /// The rest of an inner list, after its opening parenthesis.
    fn inner_list(&mut self) -> Option<Vec<Item>> {
        let mut items = Vec::new();
        loop {
            self.0 = self.0.trim_start_matches(' ');
            if self.eat(')') {
                return Some(items);
            }
            items.push(self.item()?);
            self.parameters()?;
            if !self.0.starts_with([' ', ')']) {
                return None;
            }
        }
    }

    fn item(&mut self) -> Option<Item> {
        match self.0.bytes().next()? {
            b'?' => {
                self.0 = &self.0[1..];
                if self.eat('1') { Some(Item::Boolean(true)) } else { self.eat('0').then_some(Item::Boolean(false)) }
            }
            b'"' => self.string().map(Item::String),
            b'*' | b'A'..=b'Z' | b'a'..=b'z' => {
                Some(Item::Token(self.run(|b| tchar(b) || matches!(b, b':' | b'/')).to_owned()))
            }
            b':' => {
                self.0 = &self.0[1..];
                self.run(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b));
                self.eat(':').then_some(Item::Other)
            }
            b'%' => {
                self.0 = &self.0[1..];
                self.string().map(|_| Item::Other)
            }
            b'@' => {
                self.0 = &self.0[1..];
                self.number(false)
            }
            _ => self.number(true),
        }
    }

    fn string(&mut self) -> Option<String> {
        let mut chars = self.0.strip_prefix('"')?.chars();
        let mut out = String::new();
        loop {
            match chars.next()? {
                '"' => break,
                '\\' => out.push(chars.next().filter(|c| matches!(c, '"' | '\\'))?),
                c @ ' '..='~' => out.push(c),
                _ => return None,
            }
        }
        self.0 = chars.as_str();
        Some(out)
    }

    fn number(&mut self, decimal: bool) -> Option<Item> {
        self.eat('-');
        let whole = self.run(|b| b.is_ascii_digit()).len();
        let valid = if decimal && self.eat('.') {
            whole <= 12 && (1..=3).contains(&self.run(|b| b.is_ascii_digit()).len())
        } else {
            whole <= 15
        };
        (valid && whole > 0).then_some(Item::Other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictionaries_parse_whole_or_not_at_all() {
        let parse = |fields: &[&str]| {
            let headers: Vec<_> = fields.iter().map(|v| ("X-Field".into(), (*v).into())).collect();
            dictionary(&headers, "x-field")
        };
        let string = |s: &str| Item::String(s.into());
        assert_eq!(parse(&[r#"a=1, b=("x" "y\"\\";q=2);r, a=raw"#, "c ,d=?0"]), Some(vec![
            ("a".into(), Member::Item(Item::Token("raw".into()))),
            ("b".into(), Member::List(vec![string("x"), string(r#"y"\"#)])),
            ("c".into(), Member::Item(Item::Boolean(true))),
            ("d".into(), Member::Item(Item::Boolean(false))),
        ]));
        for valid in ["a=-1.125", "a=@1659578233", "a=:aGk=:", r#"a=%"caf%c3%a9""#, "a=()", "*k-1.x=*t/a:b"] {
            assert!(parse(&[valid]).is_some(), "{valid}");
        }
        for invalid in [
            "?0", "a,", "a=", "a b", "A=1", "a=(\"x\"", "a=(\"x\"\"y\")", "a=\"\\x\"", "a=\"\u{e9}\"", "a=1.", "a=1.2345",
            "a=1234567890123456", "a=?2", "a=:aGk", "a=\"x", "a;=1",
        ] {
            assert_eq!(parse(&[invalid]), None, "{invalid}");
        }
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&[""]), Some(vec![]));
    }
}
