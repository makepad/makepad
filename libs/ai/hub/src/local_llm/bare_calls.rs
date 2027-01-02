//! Gemma 4 calls without their markers.
//!
//! The model writes `<|tool_call>call:name{key:value}<tool_call|>`, and sometimes leaves out the
//! opening marker, `call:`, or both. What is left reads as its answer. The node and its clients
//! both find such calls here, in the text of a framed reply, so they agree on what is one.
//!
//! Only a declared tool can be called this way, only at the start of a word, and only with a sign
//! that the model meant a call: its quote token around a string, `call:`, or the closing marker.

use super::{check_call_name, push_json_string, unescape_markup};
use makepad_strict_json::{parse, Value};

const QUOTE: &str = "<|\"|>";
const CALL: &str = "call:";
const CLOSE: &str = "<tool_call|>";
/// What a node writes in front of a marked call it could not read.
pub(crate) const UNREADABLE: &str = "[unreadable tool call] ";
/// Deeper arguments are text: the reader recurses.
const MAX_DEPTH: usize = 128;

type Call = (String, Vec<(String, String)>);

#[derive(Debug, PartialEq)]
pub(crate) enum Piece<'a> {
    Said(&'a str),
    Call(Call),
}

/// Why a text is not a call.
enum Not {
    /// It ends before it can be told.
    Yet,
    Ever,
}

/// Where a piece of a reply's text continues.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) enum Place {
    #[default]
    WordStart,
    MidWord,
    /// In what the node shows of a call it could not read, where nothing is one.
    Unreadable,
}

/// Gives `each` the pieces of `text`, a framed reply's visible part with its escapes. Returns the
/// tail that more text could make a call, which is empty unless the text is still `growing`.
/// `place` is where the text starts, and then where the next one does.
pub(crate) fn split<'a>(
    text: &'a str, tools: &[String], place: &mut Place, growing: bool, mut each: impl FnMut(Piece<'a>),
) -> &'a str {
    let (mut said, mut at) = (0, 0);
    let mut held = text.len();
    while at < text.len() && *place != Place::Unreadable {
        let rest = &text[at..];
        let found = if *place == Place::WordStart { shown_call_at(rest, tools, growing) } else { Err(Not::Ever) };
        match found {
            Ok((len, call)) => {
                if said < at {
                    each(Piece::Said(&text[said..at]));
                }
                each(Piece::Call(call));
                at += len;
                said = at;
            }
            Err(Not::Yet) if growing => {
                held = at;
                break;
            }
            Err(_) if *place == Place::WordStart && rest.starts_with(UNREADABLE) => *place = Place::Unreadable,
            Err(_) => match rest.char_indices().find(|(_, c)| c.is_whitespace()) {
                Some((space, c)) => {
                    at += space + c.len_utf8();
                    *place = Place::WordStart;
                }
                None => {
                    at = text.len();
                    *place = Place::MidWord;
                }
            },
        }
    }
    if said < held {
        each(Piece::Said(&text[said..held]));
    }
    &text[held..]
}

/// The call that is all there is between two markers, whose own reader wants `call:` in it.
#[cfg(any(feature = "llm", test))]
pub(crate) fn marked_call(body: &str, tools: &[String]) -> Option<Call> {
    let marked = format!("{}{CLOSE}", body.trim());
    call_at(&marked, tools, false).ok().filter(|(len, _)| *len == marked.len()).map(|(_, call)| call)
}

/// The call a reply's visible text starts with, and its length. An older node shows a marked call
/// that lacks only its `call:` as unreadable: that is one if it is all there is. The node could
/// read one that has `call:`, so what it refused is none.
fn shown_call_at(text: &str, tools: &[String], growing: bool) -> Result<(usize, Call), Not> {
    let Some(body) = text.strip_prefix(UNREADABLE) else {
        return if UNREADABLE.starts_with(text) { Err(Not::Yet) } else { call_at(text, tools, growing) };
    };
    if body.starts_with(CALL) {
        return Err(Not::Ever);
    }
    let (len, call) = call_at(body, tools, growing)?;
    if !body[len..].trim().is_empty() {
        return Err(Not::Ever);
    }
    if growing { Err(Not::Yet) } else { Ok((UNREADABLE.len() + len, call)) }
}

/// The call `text` starts with, and its length.
fn call_at(text: &str, tools: &[String], growing: bool) -> Result<(usize, Call), Not> {
    if CALL.starts_with(text) {
        return Err(Not::Yet);
    }
    let (rest, meant) = text.strip_prefix(CALL).map_or((text, false), |rest| (rest, true));
    let named = |tool: &&String| rest.strip_prefix(tool.as_str()).is_some_and(|args| args.starts_with('{'));
    let Some(name) = tools.iter().find(named) else {
        return Err(if tools.iter().any(|tool| tool.starts_with(rest)) { Not::Yet } else { Not::Ever });
    };
    check_call_name(name).map_err(|_| Not::Ever)?;
    let mut reader = Reader { rest: &rest[name.len()..], quoted: false };
    let mut args = Vec::new();
    reader.entries(|reader, key| {
        check_call_name(&key).map_err(|_| Not::Ever)?;
        let value = if matches!(reader.peek()?, '<' | '"') {
            reader.string()?
        } else {
            let mut json = String::new();
            reader.value(&mut json, 1)?;
            json
        };
        args.push((key, value));
        Ok(())
    })?;
    let after = reader.rest.trim_start();
    if growing && after.len() < CLOSE.len() && CLOSE.starts_with(after) {
        return Err(Not::Yet);
    }
    let closed = after.strip_prefix(CLOSE);
    if !(meant || reader.quoted || closed.is_some()) {
        return Err(Not::Ever);
    }
    Ok((text.len() - closed.unwrap_or(reader.rest).len(), (name.clone(), args)))
}

/// Reads Gemma 4's argument syntax from a reply's text.
struct Reader<'a> {
    rest: &'a str,
    /// Whether a string had the model's own quotes.
    quoted: bool,
}

impl<'a> Reader<'a> {
    /// The next character that is not a space.
    fn peek(&mut self) -> Result<char, Not> {
        self.rest = self.rest.trim_start();
        self.rest.chars().next().ok_or(Not::Yet)
    }

    fn expect(&mut self, c: char) -> Result<(), Not> {
        if self.peek()? != c {
            return Err(Not::Ever);
        }
        self.rest = &self.rest[c.len_utf8()..];
        Ok(())
    }

    /// An unquoted key, number or constant.
    fn word(&mut self) -> Result<&'a str, Not> {
        self.peek()?;
        let end = self.rest.find(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-' | '+' | '.' | '$'));
        let (word, rest) = self.rest.split_at(end.ok_or(Not::Yet)?);
        self.rest = rest;
        if word.is_empty() { Err(Not::Ever) } else { Ok(word) }
    }

    fn string(&mut self) -> Result<String, Not> {
        if self.peek()? == '"' {
            let mut escaped = false;
            let end = self.rest[1..].find(|c| {
                let ends = c == '"' && !escaped;
                escaped = c == '\\' && !escaped;
                ends
            });
            let (string, rest) = self.rest.split_at(end.ok_or(Not::Yet)? + 2);
            self.rest = rest;
            return match parse(string.as_bytes()) {
                Ok(Value::Str(text)) => Ok(unescape_markup(&text).into_owned()),
                _ => Err(Not::Ever),
            };
        }
        let Some(body) = self.rest.strip_prefix(QUOTE) else {
            return Err(if QUOTE.starts_with(self.rest) { Not::Yet } else { Not::Ever });
        };
        let (text, rest) = body.split_once(QUOTE).ok_or(Not::Yet)?;
        self.rest = rest;
        self.quoted = true;
        Ok(unescape_markup(text).into_owned())
    }

    /// The entries of a map; `value` reads each one's value.
    fn entries(&mut self, mut value: impl FnMut(&mut Self, String) -> Result<(), Not>) -> Result<(), Not> {
        self.expect('{')?;
        let mut first = true;
        while self.peek()? != '}' {
            if !std::mem::take(&mut first) {
                self.expect(',')?;
            }
            let key = if matches!(self.peek()?, '<' | '"') { self.string()? } else { self.word()?.to_string() };
            self.expect(':')?;
            value(self, key)?;
        }
        self.expect('}')
    }

    /// Appends a value as JSON, numbers as they were spelled.
    fn value(&mut self, json: &mut String, depth: usize) -> Result<(), Not> {
        if depth > MAX_DEPTH {
            return Err(Not::Ever);
        }
        match self.peek()? {
            '<' | '"' => push_json_string(json, &self.string()?),
            '{' => {
                json.push('{');
                self.entries(|reader, key| {
                    if !json.ends_with('{') {
                        json.push(',');
                    }
                    push_json_string(json, &key);
                    json.push(':');
                    reader.value(json, depth + 1)
                })?;
                json.push('}');
            }
            '[' => {
                self.expect('[')?;
                json.push('[');
                let mut first = true;
                while self.peek()? != ']' {
                    if !std::mem::take(&mut first) {
                        self.expect(',')?;
                        json.push(',');
                    }
                    self.value(json, depth + 1)?;
                }
                self.expect(']')?;
                json.push(']');
            }
            _ => {
                let word = self.word()?;
                match parse(word.as_bytes()) {
                    Ok(Value::Null | Value::Bool(_) | Value::Int(_) | Value::F64(_)) => json.push_str(word),
                    _ => return Err(Not::Ever),
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> (String, Vec<Call>) {
        let tools = ["walk", "walk_to"].map(String::from);
        let (mut said, mut calls) = (String::new(), Vec::new());
        let held = split(text, &tools, &mut Place::default(), false, |piece| match piece {
            Piece::Said(text) => said.push_str(text),
            Piece::Call(call) => calls.push(call),
        });
        assert_eq!(held, "");
        (said, calls)
    }

    #[test]
    fn arguments_read_as_the_model_writes_them() {
        let (said, calls) = read(
            "Ok. call:walk_to{a:<|\"|>x, \"y\"}<|\"|>, n:-1.50,b:true,z:null,l:[1,{<|\"|>k k<|\"|>:<|\"|>v\"<|\"|>,m:{}},[]],s:\"q\\\"}\"} \
             <tool_call|>\nwalk{a:<|\"|><|\"|>}walk{}<tool_call|>.",
        );
        assert_eq!(said, "Ok. \n.");
        let args = [
            ("a", "x, \"y\"}"), ("n", "-1.50"), ("b", "true"), ("z", "null"), ("l", r#"[1,{"k k":"v\"","m":{}},[]]"#), ("s", "q\"}"),
        ].map(|(k, v)| (k.to_string(), v.to_string()));
        assert_eq!(calls, [
            ("walk_to".to_string(), args.to_vec()), ("walk".to_string(), vec![("a".into(), String::new())]), ("walk".to_string(), Vec::new()),
        ]);
    }

    #[test]
    fn anything_else_is_text() {
        let deep = format!("call:walk{{a:{}", "[".repeat(100_000));
        for text in [
            "walk over there", "walk{a:1}", "walk{}", "walk{a:\"b\"}", "walk{ display: none; }", "call: walk{}", "call:run{}",
            "run{a:<|\"|>b<|\"|>}", "`walk{a:<|\"|>b<|\"|>}`", "sidewalk{a:<|\"|>b<|\"|>}", "walk{a:<|\"|>b", "walk{a:<|\"|>b<|\"|>",
            "walk {a:<|\"|>b<|\"|>}", "call:walk{a:01}", "call:walk{a:nope}", "call:walk{a:1 b:2}", "call:walk{a b:1}", "call:walk{:1}",
            "call:walk{<|\"|>a>b<|\"|>:1}", "[unreadable tool call] no walk{a:<|\"|>b<|\"|>} walk{a:<|\"|>b<|\"|>}", &deep,
        ] {
            assert_eq!(read(text), (text.to_string(), Vec::new()));
        }
    }

    #[test]
    fn a_call_its_node_refused_stays_text() {
        let tools = ["walk".to_string()];
        // Whole, and one character at a time.
        let read_both = |text: &str| {
            let whole = read(text);
            let (mut said, mut calls) = (String::new(), Vec::new());
            let (mut place, mut held) = (Place::default(), String::new());
            for c in text.chars().map(Some).chain([None]) {
                held.extend(c);
                let left = split(&held, &tools, &mut place, c.is_some(), |piece| match piece {
                    Piece::Said(text) => said.push_str(text),
                    Piece::Call(call) => calls.push(call),
                }).len();
                held.drain(..held.len() - left);
            }
            assert_eq!((&said, &calls), (&whole.0, &whole.1), "{text}");
            whole
        };
        let walk = "walk{a:<|\"|>b<|\"|>}";
        let call = ("walk".to_string(), vec![("a".to_string(), "b".to_string())]);
        assert_eq!(read_both(&format!("{UNREADABLE}{walk}")), (String::new(), vec![call.clone()]));
        for body in [
            format!("call:{walk} extra"), format!("{walk} extra"), format!("call:{walk}"), format!("{walk}{walk}"),
            format!("{walk}<tool_call|> extra"), format!("{UNREADABLE}{walk}"), format!("extra {walk}"),
        ] {
            let text = format!("{UNREADABLE}{body}");
            assert_eq!(read_both(&text), (text, Vec::new()));
        }
        assert_eq!(marked_call(walk, &tools), Some(call));
        for body in [format!("{walk} extra"), format!("call:{walk} extra"), format!("{UNREADABLE}{walk}")] {
            assert_eq!(marked_call(&body, &tools), None, "{body}");
        }
    }

    #[test]
    fn a_value_loses_only_the_escapes_a_node_adds() {
        let value = "<\u{1}/parameter> </parameter> <\u{1}think> <tool_call>";
        let shown = super::super::escape_markup(value);
        for text in [format!("walk{{a:<|\"|>{shown}<|\"|>}}"), format!("call:walk{{a:\"{}\"}}", shown.replace('\u{1}', "\\u0001"))] {
            assert_eq!(read(&text), (String::new(), vec![("walk".to_string(), vec![("a".to_string(), value.to_string())])]));
        }
    }
}
