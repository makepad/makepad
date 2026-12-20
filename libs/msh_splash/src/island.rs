use makepad_msh_core::{ParseDiag, Span};
use makepad_script::{
    tokenizer::{ScriptTokenPos, ScriptTokenizer, ScriptTokenTag},
    AdmissionLimits, ScriptHeap, UnitTable,
};
use std::borrow::Cow;

fn byte_at(src: &str, char_index: usize) -> usize {
    src.char_indices().nth(char_index).map_or(src.len(), |(i, _)| i)
}

fn token_span(src: &str, start: usize, token: &ScriptTokenPos) -> Span {
    Span::new(start + byte_at(src, token.start()), start + byte_at(src, token.end()))
}

fn balance(stack: &mut Vec<ScriptTokenTag>, kind: ScriptTokenTag) -> bool {
    use ScriptTokenTag::*;
    match kind {
        OpenRound => stack.push(CloseRound),
        OpenCurly => stack.push(CloseCurly),
        OpenSquare => stack.push(CloseSquare),
        CloseRound | CloseCurly | CloseSquare => return stack.pop() == Some(kind),
        _ => {}
    }
    true
}

fn comment_end(src: &str, mut pos: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let mut depth = 1;
    while let Some(pair) = bytes.get(pos..pos + 2) {
        match pair {
            b"/*" => depth += 1,
            b"*/" => {
                depth -= 1;
                if depth == 0 { return Some(pos + 2); }
            }
            _ => { pos += 1; continue; }
        }
        pos += 2;
    }
    None
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode { Scan, Expression, Program }

/// On scan, read only up to the first matching close. Token positions are
/// character indices, while all offsets crossing the shell boundary are bytes.
pub fn read<'a>(src: &'a str, start: usize, mode: Mode, units: &UnitTable, limits: AdmissionLimits)
    -> Result<Cow<'a, str>, ParseDiag>
{
    let span = Span::new(start, start + src.len());
    let scanning = mode == Mode::Scan;
    if scanning && !src.starts_with('(') {
        return Err(ParseDiag::new(span, "expected '(' after '@'"));
    }

    let mut heap = ScriptHeap::default();
    let mut lexer = ScriptTokenizer::with_units(units.clone());
    let mut stack = Vec::new();
    let mut adjusted = String::new();
    let mut copied = 0;
    let mut pos = 0;
    let allowance = if scanning { 2 } else { 0 };
    let max_bytes = limits.source_bytes.saturating_add(allowance);
    if !scanning && src.len() > max_bytes {
        return Err(ParseDiag::new(span, "Splash source admission limit exceeded"));
    }
    while pos < src.len() {
        let rest = &src[pos..];
        let count = rest.find(['/', ')']).map_or(rest.len(), |i| i + 1);
        pos += count;
        if pos > max_bytes {
            return Err(ParseDiag::new(span, "Splash source admission limit exceeded"));
        }
        let chunk = &rest[..count];
        for token in lexer.tokenize(chunk, &mut heap) {
            let kind = token.token().kind();
            if mode == Mode::Expression && stack.is_empty() && kind == ScriptTokenTag::Separator {
                return Err(ParseDiag::new(token_span(src, start, token), "expected one Splash expression"));
            }
            if !balance(&mut stack, kind) {
                return Err(ParseDiag::new(token_span(src, start, token), "mismatched Splash delimiter"));
            }
            if scanning && kind == ScriptTokenTag::CloseRound && stack.is_empty() {
                return Ok(Cow::Borrowed(&src[..pos]));
            }
        }
        if lexer.tokens_ref().len() > limits.tokens.saturating_add(allowance) {
            return Err(ParseDiag::new(span, "Splash token admission limit exceeded"));
        }
        if !chunk.ends_with('/') || lexer.tokens_ref().last().is_some_and(|t|
            t.token().kind() == ScriptTokenTag::StringUnfinished) {
            continue;
        }
        let tail = &src[pos..];
        if tail.starts_with('/') {
            let line = tail.split_inclusive('\n').next().unwrap_or(tail);
            if pos + line.len() > max_bytes {
                return Err(ParseDiag::new(span, "Splash source admission limit exceeded"));
            }
            lexer.tokenize(line, &mut heap);
            pos += line.len();
        } else if tail.starts_with('*') {
            let end = comment_end(src, pos + 1)
                .ok_or_else(|| ParseDiag::incomplete(span, "unterminated Splash block comment"))?;
            if end > max_bytes {
                return Err(ParseDiag::new(span, "Splash source admission limit exceeded"));
            }
            // Splash closes on the first */. Mask interior asterisks only
            // inside a comment, keeping byte, character and line positions.
            let body = &src[pos + 1..end - 2];
            if body.contains('*') {
                adjusted.push_str(&src[copied..pos + 1]);
                adjusted.push_str(&body.replace('*', " "));
                adjusted.push_str("*/");
                copied = end;
                lexer.tokenize(&adjusted[pos..end], &mut heap);
            } else {
                lexer.tokenize(&src[pos..end], &mut heap);
            }
            pos = end;
        }
    }
    if scanning {
        return Err(ParseDiag::incomplete(span, "expected ')' to close the Splash island"));
    }
    if !stack.is_empty() {
        return Err(ParseDiag::incomplete(span, "unclosed Splash delimiter"));
    }
    lexer.finish(&mut heap);
    let tokens = lexer.tokens_ref();
    if tokens.is_empty() {
        return Err(ParseDiag::incomplete(span, "expected Splash source"));
    }
    if tokens.last().is_some_and(|t| t.token().kind() == ScriptTokenTag::StringUnfinished) {
        return Err(ParseDiag::incomplete(span, "unterminated Splash string"));
    }
    // A numeric literal followed by an unknown suffix can otherwise
    // parse as two independent expression statements.
    for pair in tokens.windows(2) {
        if pair[0].token().is_number() && pair[0].end() == pair[1].start() && pair[1].token().is_identifier() {
            return Err(ParseDiag::new(token_span(src, start, &pair[1]),
                "unknown unit suffix, use an explicit byte unit such as 1MiB or 1MB"));
        }
    }
    if copied == 0 { return Ok(Cow::Borrowed(src)); }
    adjusted.push_str(&src[copied..]);
    Ok(Cow::Owned(adjusted))
}
