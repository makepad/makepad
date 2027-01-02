// A tokenizer over a large text.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Word,
    Number,
    Text,
    Mark,
}

#[derive(Clone, Copy)]
struct Token {
    kind: Kind,
    start: u32,
    len: u32,
}

fn letter(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn tokenize(s: &Vec<u8>) -> Vec<Token> {
    let mut out: Vec<Token> = Vec::new();
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if c == b' ' || c == b'\n' {
            i += 1;
            continue;
        }
        let start = i;
        let kind = if letter(c) {
            while i < s.len() && (letter(s[i]) || s[i].is_ascii_digit()) {
                i += 1;
            }
            Kind::Word
        } else if c.is_ascii_digit() {
            while i < s.len() && (s[i].is_ascii_digit() || s[i] == b'.') {
                i += 1;
            }
            Kind::Number
        } else if c == b'"' {
            i += 1;
            while i < s.len() && s[i] != b'"' {
                if s[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            i += 1;
            Kind::Text
        } else {
            i += 1;
            Kind::Mark
        };
        out.push(Token { kind, start: start as u32, len: (i - start) as u32 });
    }
    out
}

fn source(n: usize) -> Vec<u8> {
    let line = b"fn area_of(shape_1: Rect, scale: f32) { let x = shape_1.w * 12.75 + \"a \\\" b\"; }\n".to_vec();
    let mut out: Vec<u8> = Vec::new();
    for _ in 0..n {
        for c in line.iter() {
            out.push(*c);
        }
    }
    out
}

pub fn run() -> String {
    let s = source(4000);
    let mut sum: u64 = 0;
    for _ in 0..5 {
        let ts = tokenize(&s);
        for t in ts.iter() {
            let k = if t.kind == Kind::Word { 3 } else if t.kind == Kind::Number { 5 } else if t.kind == Kind::Text { 7 } else { 11 };
            sum += k * t.len as u64 + (t.start & 7) as u64;
        }
    }
    format!("{}", sum)
}
