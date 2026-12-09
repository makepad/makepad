#![forbid(unsafe_code)]
//! CSS Syntax Level 3 tokenizer.
//!
//! [`tokenize`] turns a style sheet (or a declaration list, selector or value)
//! into a flat token stream. Blocks and functions are not nested here: the
//! parser matches their brackets itself.

#[derive(Clone, Debug, PartialEq)]
pub enum Token {
    Ident(String),
    /// A name directly followed by `(`. The matching [`Token::RightParen`] closes it.
    Function(String),
    AtKeyword(String),
    Hash {
        value: String,
        /// True when the value is a valid identifier (an ID selector).
        is_id: bool,
    },
    String(String),
    BadString,
    Url(String),
    BadUrl,
    Delim(char),
    Number {
        value: f32,
        is_integer: bool,
        /// True when the source carried an explicit `+` or `-`.
        has_sign: bool,
    },
    UnicodeRange(u32, u32),
    Percentage(f32),
    Dimension {
        value: f32,
        unit: String,
        is_integer: bool,
        has_sign: bool,
    },
    Whitespace,
    Cdo,
    Cdc,
    Colon,
    Semicolon,
    Comma,
    LeftBracket,
    RightBracket,
    LeftParen,
    RightParen,
    LeftBrace,
    RightBrace,
}

impl Token {
    /// True for a token that opens a block or function.
    pub fn is_open(&self) -> bool {
        matches!(
            self,
            Token::Function(_) | Token::LeftParen | Token::LeftBracket | Token::LeftBrace
        )
    }

    /// True for a token that closes a block or function.
    pub fn is_close(&self) -> bool {
        matches!(self, Token::RightParen | Token::RightBracket | Token::RightBrace)
    }
}

/// Tokenizes `input`. Never fails: malformed input yields `BadString`,
/// `BadUrl` and `Delim` tokens, as the specification asks.
pub fn tokenize(input: &str) -> Vec<Token> {
    tokenize_impl::<false, false>(input, None).0
}

/// Token starts in the original UTF-8 input, followed by its byte length.
pub fn tokenize_with_offsets(input: &str) -> (Vec<Token>, Vec<u32>) {
    tokenize_impl::<true, false>(input, None)
}

pub(crate) fn tokenize_custom_value(input: &str) -> Vec<Token> {
    tokenize_impl::<false, true>(input, None).0
}

/// The optional end positions exclude comments skipped between adjacent tokens.
pub(crate) fn tokenize_spans(input: &str, ends: &mut Vec<u32>) -> (Vec<Token>, Vec<u32>) {
    tokenize_impl::<true, false>(input, Some(ends))
}

fn tokenize_impl<const OFFSETS: bool, const EACH_SPACE: bool>(input: &str, mut ends: Option<&mut Vec<u32>>) -> (Vec<Token>, Vec<u32>) {
    let mut chars = Vec::with_capacity(input.len());
    let mut byte_offsets = Vec::new();
    let mut it = input.char_indices().peekable();
    while let Some((byte, c)) = it.next() {
        if OFFSETS { byte_offsets.push(byte as u32); }
        match c {
            '\r' => {
                if matches!(it.peek(), Some((_, '\n'))) {
                    it.next();
                }
                chars.push('\n');
            }
            '\x0C' => chars.push('\n'),
            '\0' => chars.push('\u{FFFD}'),
            c => chars.push(c),
        }
    }
    let mut t = Tokenizer { chars, pos: 0, ranges: false };
    let mut out = Vec::new();
    let mut descriptor = false;
    let mut offsets = Vec::new();
    loop {
        t.skip_comments();
        let start = t.pos;
        let Some(tok) = t.next_token(EACH_SPACE) else { break };
        if OFFSETS {
            offsets.push(byte_offsets[start]);
            if let Some(ends) = ends.as_mut() {
                ends.push(byte_offsets.get(t.pos).copied().unwrap_or(input.len() as u32));
            }
        }
        match &tok {
            Token::Whitespace => {}
            Token::Colon => { t.ranges = descriptor; descriptor = false; }
            Token::Ident(s) => descriptor = s.eq_ignore_ascii_case("unicode-range"),
            Token::Semicolon | Token::LeftBrace | Token::RightBrace => {
                descriptor = false;
                t.ranges = false;
            }
            _ => descriptor = false,
        }
        out.push(tok);
    }
    if OFFSETS { offsets.push(input.len() as u32); }
    (out, offsets)
}

fn matching_close(t: &Token) -> Option<Token> {
    match t {
        Token::Function(_) | Token::LeftParen => Some(Token::RightParen),
        Token::LeftBracket => Some(Token::RightBracket),
        Token::LeftBrace => Some(Token::RightBrace),
        _ => None,
    }
}

/// Index of the token that closes the block or function opened at `open`,
/// or `tokens.len()` when it is never closed.
pub fn block_end(tokens: &[Token], open: usize) -> usize {
    let Some(want) = tokens.get(open).and_then(matching_close) else {
        return open;
    };
    let mut stack = vec![want];
    let mut i = open + 1;
    while i < tokens.len() {
        if let Some(close) = matching_close(&tokens[i]) {
            stack.push(close);
        } else if stack.last() == Some(&tokens[i]) {
            stack.pop();
            if stack.is_empty() {
                return i;
            }
        }
        i += 1;
    }
    tokens.len()
}

fn needs_comment_sep(prev: &Token, next: &Token) -> bool {
    let starts_plus = matches!(
        next,
        Token::Number { has_sign: true, value, .. } | Token::Dimension { has_sign: true, value, .. } if *value >= 0.0
    );
    let starts_minus = matches!(
        next,
        Token::Number { value, .. } | Token::Dimension { value, .. } if *value < 0.0
    );
    match prev {
        Token::Ident(_) => match next {
            Token::Ident(_) | Token::Function(_) | Token::Url(_) | Token::BadUrl
            | Token::Delim('-') | Token::Percentage(_) | Token::Cdc | Token::LeftParen => true,
            Token::Number { .. } | Token::Dimension { .. } => !starts_plus,
            _ => false,
        },
        Token::AtKeyword(_) | Token::Hash { .. } | Token::Dimension { .. } => match next {
            Token::Ident(_) | Token::Function(_) | Token::Url(_) | Token::BadUrl
            | Token::Delim('-') | Token::Cdc => true,
            Token::Number { .. } | Token::Dimension { .. } => !starts_plus && !starts_minus,
            _ => false,
        },
        Token::Number { .. } => match next {
            Token::Ident(_) | Token::Function(_) | Token::Url(_) | Token::BadUrl
            | Token::Percentage(_) | Token::Delim('%') => true,
            Token::Number { .. } | Token::Dimension { .. } => !starts_plus && !starts_minus,
            _ => false,
        },
        Token::Delim('#') | Token::Delim('-') => matches!(
            next,
            Token::Ident(_) | Token::Function(_) | Token::Url(_) | Token::BadUrl
                | Token::Delim('-') | Token::Number { .. } | Token::Percentage(_) | Token::Dimension { .. }
        ) && !starts_plus,
        Token::Delim('@') => matches!(
            next,
            Token::Ident(_) | Token::Function(_) | Token::Url(_) | Token::BadUrl | Token::Delim('-')
        ),
        Token::Delim('.') | Token::Delim('+') => {
            matches!(next, Token::Number { .. } | Token::Percentage(_) | Token::Dimension { .. })
                && !starts_plus && !starts_minus
        }
        Token::Delim('/') => matches!(next, Token::Delim('*')),
        _ => false,
    }
}

/// Writes tokens back as CSS text.
pub fn serialize(tokens: &[Token]) -> String {
    let mut s = String::new();
    let mut prev: Option<&Token> = None;
    for t in tokens {
        if let Some(p) = prev {
            if needs_comment_sep(p, t) {
                s.push_str("/**/");
            }
        }
        prev = Some(t);
        match t {
            Token::Ident(v) => s.push_str(v),
            Token::Function(v) => {
                s.push_str(v);
                s.push('(');
            }
            Token::AtKeyword(v) => {
                s.push('@');
                s.push_str(v);
            }
            Token::Hash { value, .. } => {
                s.push('#');
                s.push_str(value);
            }
            Token::String(v) => {
                s.push('"');
                for c in v.chars() {
                    if c == '"' || c == '\\' {
                        s.push('\\');
                    }
                    s.push(c);
                }
                s.push('"');
            }
            Token::BadString => s.push_str("\"\""),
            Token::Url(v) => {
                s.push_str("url(");
                for c in v.chars() {
                    let code = c as u32;
                    if matches!(c, ' ' | '\t' | '\n' | '"' | '\'' | '(' | ')' | '\\') {
                        s.push('\\');
                        s.push(c);
                    } else if code <= 0x1F || code == 0x7F {
                        use std::fmt::Write;
                        let _ = write!(s, "\\{code:x} ");
                    } else {
                        s.push(c);
                    }
                }
                s.push(')');
            }
            Token::BadUrl => s.push_str("url()"),
            Token::Delim(c) => s.push(*c),
            Token::Number { value, has_sign, .. } => push_number(&mut s, *value, *has_sign),
            Token::UnicodeRange(start, end) => {
                use std::fmt::Write;
                let _ = write!(s, "U+{start:X}");
                if end != start { let _ = write!(s, "-{end:X}"); }
            }
            Token::Percentage(v) => {
                push_number(&mut s, *v, false);
                s.push('%');
            }
            Token::Dimension { value, unit, has_sign, .. } => {
                push_number(&mut s, *value, *has_sign);
                s.push_str(unit);
            }
            Token::Whitespace => s.push(' '),
            Token::Cdo => s.push_str("<!--"),
            Token::Cdc => s.push_str("-->"),
            Token::Colon => s.push(':'),
            Token::Semicolon => s.push(';'),
            Token::Comma => s.push(','),
            Token::LeftBracket => s.push('['),
            Token::RightBracket => s.push(']'),
            Token::LeftParen => s.push('('),
            Token::RightParen => s.push(')'),
            Token::LeftBrace => s.push('{'),
            Token::RightBrace => s.push('}'),
        }
    }
    s
}

fn push_number(s: &mut String, value: f32, has_sign: bool) {
    if has_sign && value >= 0.0 {
        s.push('+');
    }
    s.push_str(&value.to_string());
}

fn is_whitespace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n')
}

fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || c >= '\u{80}'
}

fn is_name(c: char) -> bool {
    is_name_start(c) || c.is_ascii_digit() || c == '-'
}

fn valid_escape(c1: char, c2: char) -> bool {
    c1 == '\\' && c2 != '\n'
}

fn would_start_ident(c1: char, c2: char, c3: char) -> bool {
    if c1 == '-' {
        is_name_start(c2) || c2 == '-' || valid_escape(c2, c3)
    } else if is_name_start(c1) {
        true
    } else {
        valid_escape(c1, c2)
    }
}

fn starts_number(c1: char, c2: char, c3: char) -> bool {
    if c1 == '+' || c1 == '-' {
        c2.is_ascii_digit() || (c2 == '.' && c3.is_ascii_digit())
    } else if c1 == '.' {
        c2.is_ascii_digit()
    } else {
        c1.is_ascii_digit()
    }
}

struct Tokenizer {
    chars: Vec<char>,
    ranges: bool,
    pos: usize,
}

impl Tokenizer {
    /// The code point `offset` places ahead, or NUL at the end of input
    /// (a NUL in the source was replaced by U+FFFD before tokenizing).
    fn at(&self, offset: usize) -> char {
        self.chars.get(self.pos + offset).copied().unwrap_or('\0')
    }

    fn eof(&self) -> bool {
        self.pos >= self.chars.len()
    }

    fn skip_comments(&mut self) {
        while self.at(0) == '/' && self.at(1) == '*' {
            self.pos += 2;
            loop {
                if self.eof() {
                    return;
                }
                if self.at(0) == '*' && self.at(1) == '/' {
                    self.pos += 2;
                    break;
                }
                self.pos += 1;
            }
        }
    }

    fn next_token(&mut self, each_space: bool) -> Option<Token> {
        if self.eof() {
            return None;
        }
        let c = self.at(0);
        let (c1, c2, c3) = (self.at(1), self.at(2), self.at(3));
        let tok = match c {
            c if is_whitespace(c) => {
                self.pos += 1;
                while !each_space && is_whitespace(self.at(0)) {
                    self.pos += 1;
                }
                Token::Whitespace
            }
            '"' | '\'' => {
                self.pos += 1;
                self.consume_string(c)
            }
            '#' => {
                self.pos += 1;
                if is_name(c1) || (valid_escape(c1, c2) && self.pos < self.chars.len()) {
                    let is_id = would_start_ident(c1, c2, c3);
                    Token::Hash { value: self.consume_name(), is_id }
                } else {
                    Token::Delim('#')
                }
            }
            '(' => self.single(Token::LeftParen),
            ')' => self.single(Token::RightParen),
            '[' => self.single(Token::LeftBracket),
            ']' => self.single(Token::RightBracket),
            '{' => self.single(Token::LeftBrace),
            '}' => self.single(Token::RightBrace),
            ',' => self.single(Token::Comma),
            ':' => self.single(Token::Colon),
            ';' => self.single(Token::Semicolon),
            '+' | '.' => {
                if starts_number(c, c1, c2) {
                    self.consume_numeric()
                } else {
                    self.single(Token::Delim(c))
                }
            }
            '-' => {
                if starts_number(c, c1, c2) {
                    self.consume_numeric()
                } else if c1 == '-' && c2 == '>' {
                    self.pos += 3;
                    Token::Cdc
                } else if would_start_ident(c, c1, c2) {
                    self.consume_ident_like()
                } else {
                    self.single(Token::Delim('-'))
                }
            }
            '<' => {
                if c1 == '!' && c2 == '-' && c3 == '-' {
                    self.pos += 4;
                    Token::Cdo
                } else {
                    self.single(Token::Delim('<'))
                }
            }
            '@' => {
                self.pos += 1;
                if would_start_ident(c1, c2, c3) {
                    Token::AtKeyword(self.consume_name())
                } else {
                    Token::Delim('@')
                }
            }
            '\\' => {
                if valid_escape(c, c1) {
                    self.consume_ident_like()
                } else {
                    self.single(Token::Delim('\\'))
                }
            }
            c if c.is_ascii_digit() => self.consume_numeric(),
            'u' | 'U' if self.ranges && c1 == '+' && (c2.is_ascii_hexdigit() || c2 == '?') => {
                self.consume_range()
            }
            c if is_name_start(c) => self.consume_ident_like(),
            c => self.single(Token::Delim(c)),
        };
        Some(tok)
    }

    fn consume_range(&mut self) -> Token {
        self.pos += 2;
        let mut start = 0;
        let mut digits = 0;
        while digits < 6 {
            let Some(d) = self.at(0).to_digit(16) else { break };
            start = start * 16 + d;
            self.pos += 1;
            digits += 1;
        }
        let mut end = start;
        if self.at(0) == '?' {
            while digits < 6 && self.at(0) == '?' {
                start *= 16;
                end = end * 16 + 15;
                self.pos += 1;
                digits += 1;
            }
        } else if self.at(0) == '-' && self.at(1).is_ascii_hexdigit() {
            self.pos += 1;
            end = 0;
            for _ in 0..6 {
                let Some(d) = self.at(0).to_digit(16) else { break };
                end = end * 16 + d;
                self.pos += 1;
            }
        }
        Token::UnicodeRange(start, end)
    }

    fn single(&mut self, tok: Token) -> Token {
        self.pos += 1;
        tok
    }

    /// Consumes an escape; the backslash is already consumed.
    fn consume_escape(&mut self) -> char {
        if self.eof() {
            return '\u{FFFD}';
        }
        let c = self.at(0);
        self.pos += 1;
        if let Some(first) = c.to_digit(16) {
            let mut v = first;
            let mut n = 1;
            while n < 6 {
                match self.at(0).to_digit(16) {
                    Some(d) if !self.eof() => {
                        v = v * 16 + d;
                        self.pos += 1;
                        n += 1;
                    }
                    _ => break,
                }
            }
            if is_whitespace(self.at(0)) {
                self.pos += 1;
            }
            if v == 0 {
                '\u{FFFD}'
            } else {
                char::from_u32(v).unwrap_or('\u{FFFD}')
            }
        } else {
            c
        }
    }

    fn consume_name(&mut self) -> String {
        let mut s = String::new();
        loop {
            let c = self.at(0);
            if self.eof() {
                break;
            }
            if is_name(c) {
                s.push(c);
                self.pos += 1;
            } else if valid_escape(c, self.at(1)) {
                self.pos += 1;
                s.push(self.consume_escape());
            } else {
                break;
            }
        }
        s
    }

    fn consume_number(&mut self) -> (f32, bool, bool) {
        let start = self.pos;
        let has_sign = matches!(self.at(0), '+' | '-');
        if has_sign {
            self.pos += 1;
        }
        while self.at(0).is_ascii_digit() {
            self.pos += 1;
        }
        let mut is_integer = true;
        if self.at(0) == '.' && self.at(1).is_ascii_digit() {
            self.pos += 2;
            is_integer = false;
            while self.at(0).is_ascii_digit() {
                self.pos += 1;
            }
        }
        if matches!(self.at(0), 'e' | 'E') {
            let signed = matches!(self.at(1), '+' | '-') && self.at(2).is_ascii_digit();
            if self.at(1).is_ascii_digit() || signed {
                self.pos += if signed { 3 } else { 2 };
                is_integer = false;
                while self.at(0).is_ascii_digit() {
                    self.pos += 1;
                }
            }
        }
        let text: String = self.chars[start..self.pos].iter().collect();
        (text.parse::<f32>().unwrap_or(0.0), is_integer, has_sign)
    }

    fn consume_numeric(&mut self) -> Token {
        let (value, is_integer, has_sign) = self.consume_number();
        if would_start_ident(self.at(0), self.at(1), self.at(2)) && !self.eof() {
            Token::Dimension { value, unit: self.consume_name(), is_integer, has_sign }
        } else if self.at(0) == '%' {
            self.pos += 1;
            Token::Percentage(value)
        } else {
            Token::Number { value, is_integer, has_sign }
        }
    }

    fn consume_ident_like(&mut self) -> Token {
        let name = self.consume_name();
        if self.at(0) != '(' {
            return Token::Ident(name);
        }
        self.pos += 1;
        if !name.eq_ignore_ascii_case("url") {
            return Token::Function(name);
        }
        // `url(` followed by a quote is a function holding a string;
        // anything else is an unquoted URL token.
        let mut ahead = 0;
        while is_whitespace(self.at(ahead)) {
            ahead += 1;
        }
        if matches!(self.at(ahead), '"' | '\'') {
            Token::Function(name)
        } else {
            self.consume_url()
        }
    }

    /// Consumes a string; the opening quote is already consumed.
    fn consume_string(&mut self, ending: char) -> Token {
        let mut s = String::new();
        loop {
            if self.eof() {
                return Token::String(s);
            }
            let c = self.at(0);
            self.pos += 1;
            if c == ending {
                return Token::String(s);
            }
            match c {
                '\n' => {
                    self.pos -= 1;
                    return Token::BadString;
                }
                '\\' => {
                    if self.eof() {
                        continue;
                    }
                    if self.at(0) == '\n' {
                        self.pos += 1;
                    } else {
                        s.push(self.consume_escape());
                    }
                }
                c => s.push(c),
            }
        }
    }

    fn consume_url(&mut self) -> Token {
        let mut s = String::new();
        while is_whitespace(self.at(0)) {
            self.pos += 1;
        }
        loop {
            if self.eof() {
                return Token::Url(s);
            }
            let c = self.at(0);
            self.pos += 1;
            match c {
                ')' => return Token::Url(s),
                c if is_whitespace(c) => {
                    while is_whitespace(self.at(0)) {
                        self.pos += 1;
                    }
                    if self.eof() {
                        return Token::Url(s);
                    }
                    if self.at(0) == ')' {
                        self.pos += 1;
                        return Token::Url(s);
                    }
                    self.consume_bad_url();
                    return Token::BadUrl;
                }
                '"' | '\'' | '(' => {
                    self.consume_bad_url();
                    return Token::BadUrl;
                }
                '\\' => {
                    if valid_escape(c, self.at(0)) {
                        s.push(self.consume_escape());
                    } else {
                        self.consume_bad_url();
                        return Token::BadUrl;
                    }
                }
                c => s.push(c),
            }
        }
    }

    fn consume_bad_url(&mut self) {
        while !self.eof() {
            let c = self.at(0);
            self.pos += 1;
            if c == ')' {
                return;
            }
            if valid_escape(c, self.at(0)) {
                self.consume_escape();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_numbers_names_strings_and_urls() {
        let t = tokenize("a.b#c{margin:-1.5e1px 50% +2}/*x*/@media url( x.png ) url(\"y\") 'q\\'s'");
        assert_eq!(t[0], Token::Ident("a".into()));
        assert_eq!(t[1], Token::Delim('.'));
        assert_eq!(t[3], Token::Hash { value: "c".into(), is_id: true });
        assert!(t.contains(&Token::Dimension {
            value: -15.0,
            unit: "px".into(),
            is_integer: false,
            has_sign: true
        }));
        assert!(t.contains(&Token::Percentage(50.0)));
        assert!(t.contains(&Token::Number { value: 2.0, is_integer: true, has_sign: true }));
        assert!(t.contains(&Token::AtKeyword("media".into())));
        assert!(t.contains(&Token::Url("x.png".into())));
        assert!(t.contains(&Token::Function("url".into())));
        assert!(t.contains(&Token::String("q's".into())));
        assert_eq!(serialize(&tokenize("2n+1")), "2n+1");
        assert_eq!(tokenize("\\41 b"), vec![Token::Ident("Ab".into())]);
        assert_eq!(tokenize("\"a\nb")[0], Token::BadString);
    }
}
