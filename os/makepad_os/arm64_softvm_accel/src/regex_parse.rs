//! Regex parser for the accelerator: Rust `regex` syntax (as ripgrep uses it),
//! GNU ERE (`grep -E`) and GNU BRE (`grep`). The parser is iterative (an explicit
//! group stack capped at `MAX_NESTING_DEPTH`) and refuses, with a fallback,
//! every construct whose exact meaning it does not reproduce: the real tool
//! then runs instead and gives the right answer or the right error.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

pub use crate::regex_class::{case_variants, is_word_unit, named_matches, ClassSet, Named, INVALID_UNIT_BASE};
use crate::regex_class::{fold_class, posix_class};
use crate::{AccelFallback, MAX_NESTING_DEPTH, MAX_NFA_INSTS, MAX_PATTERN_BYTES};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegexSyntax {
    /// `rg` and `grep -E`.
    Extended,
    /// `grep` without `-E`/`-F` (POSIX BRE with GNU extensions).
    Basic,
    /// `-F`: every pattern is a literal string.
    Fixed,
}

/// Whose semantics the pattern follows: decides the escapes, the classes, case
/// folding, the text units (chars or bytes) and leftmost-first vs leftmost-longest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    /// Rust `regex` (ripgrep): Unicode classes, leftmost-first.
    Rust,
    /// GNU grep in a UTF-8 locale: glibc classes, leftmost-longest.
    GnuUtf8,
    /// GNU grep in the C/POSIX locale: bytes and ASCII classes, leftmost-longest.
    GnuC,
}

impl Dialect {
    pub fn utf8(self) -> bool {
        self != Dialect::GnuC
    }
    pub fn gnu(self) -> bool {
        self != Dialect::Rust
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    LineStart,
    LineEnd,
    WordBoundary,
    NotWordBoundary,
    WordStart,
    WordEnd,
    /// `-w`: the match is not preceded by a word character.
    NotWordBefore,
    /// `-w`: the match is not followed by a word character.
    NotWordAfter,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Empty,
    Lit(u32),
    Class(ClassSet),
    Any,
    Look(Look),
    Concat(Vec<Node>),
    Alt(Vec<Node>),
    Repeat { node: Box<Node>, min: u32, max: Option<u32>, greedy: bool },
}

pub struct Parsed {
    pub node: Node,
    /// Any literal (or class endpoint) is uppercase: ripgrep's smart-case test.
    pub has_upper_literal: bool,
    /// Any literal (or class endpoint) at all: ripgrep's smart case only folds
    /// a pattern with one (`-S '[[:upper:]]'` stays case-sensitive).
    pub has_literal: bool,
}

fn fb(reason: &'static str) -> AccelFallback {
    AccelFallback::new(reason)
}

struct Frame {
    alts: Vec<Node>,
    concat: Vec<Node>,
    ci: bool,
    /// The last concat item was produced by a quantifier.
    last_quantified: bool,
}

impl Frame {
    fn new(ci: bool) -> Self {
        Frame { alts: Vec::new(), concat: Vec::new(), ci, last_quantified: false }
    }
    fn finish(mut self) -> Node {
        let branch = concat_node(core::mem::take(&mut self.concat));
        if self.alts.is_empty() {
            branch
        } else {
            self.alts.push(branch);
            Node::Alt(self.alts)
        }
    }
}

fn concat_node(mut items: Vec<Node>) -> Node {
    match items.len() {
        0 => Node::Empty,
        1 => items.pop().unwrap_or(Node::Empty),
        _ => Node::Concat(items),
    }
}

struct Parser<'a> {
    chars: &'a [char],
    pos: usize,
    syntax: RegexSyntax,
    dialect: Dialect,
    has_upper: bool,
    has_literal: bool,
    /// Capture group names seen, as char ranges of the pattern.
    names: Vec<(usize, usize)>,
}

/// Parses one pattern. `case_insensitive` is the global `-i` state.
pub fn parse(pattern: &str, syntax: RegexSyntax, dialect: Dialect, case_insensitive: bool) -> Result<Parsed, AccelFallback> {
    if pattern.len() > MAX_PATTERN_BYTES {
        return Err(fb("pattern exceeds MAX_PATTERN_BYTES"));
    }
    let chars: Vec<char> = pattern.chars().collect();
    if !dialect.utf8() && !pattern.is_ascii() {
        return Err(fb("non-ASCII pattern in the C locale"));
    }
    let mut p = Parser { chars: &chars, pos: 0, syntax, dialect, has_upper: false, has_literal: false, names: Vec::new() };
    if syntax == RegexSyntax::Fixed {
        let mut items = Vec::with_capacity(chars.len());
        for &c in chars.iter() {
            items.push(p.literal(c as u32, case_insensitive)?);
        }
        return Ok(Parsed { node: concat_node(items), has_upper_literal: p.has_upper, has_literal: p.has_literal });
    }
    let node = p.run(case_insensitive)?;
    Ok(Parsed { node, has_upper_literal: p.has_upper, has_literal: p.has_literal })
}

impl<'a> Parser<'a> {
    fn peek(&self, off: usize) -> Option<char> {
        self.chars.get(self.pos + off).copied()
    }

    fn literal(&mut self, c: u32, ci: bool) -> Result<Node, AccelFallback> {
        self.has_literal = true;
        if let Some(ch) = char::from_u32(c) {
            if ch.is_uppercase() {
                self.has_upper = true;
            }
        }
        if self.dialect == Dialect::Rust && c == '\n' as u32 {
            return Err(fb("literal newline in an rg pattern"));
        }
        if ci && c >= 0x80 {
            return Err(fb("case-insensitive non-ASCII pattern"));
        }
        if ci && (c as u8 as u32 == c) && (c as u8).is_ascii_alphabetic() {
            let mut set = ClassSet { folded_from: Some(c), ..ClassSet::default() };
            for v in case_variants(c, self.dialect) {
                set.ranges.push((v, v));
            }
            set.normalize();
            return Ok(Node::Class(set));
        }
        Ok(Node::Lit(c))
    }

    fn run(&mut self, ci: bool) -> Result<Node, AccelFallback> {
        let mut stack: Vec<Frame> = Vec::new();
        let mut cur = Frame::new(ci);
        let basic = self.syntax == RegexSyntax::Basic;
        while let Some(c) = self.peek(0) {
            self.pos += 1;
            let escaped_op = if basic && c == '\\' { self.peek(0) } else { None };
            // Group open.
            if (!basic && c == '(') || escaped_op == Some('(') {
                if basic {
                    self.pos += 1;
                }
                if stack.len() >= MAX_NESTING_DEPTH {
                    return Err(fb("regex nesting too deep"));
                }
                let mut inner_ci = cur.ci;
                if !basic && self.peek(0) == Some('?') {
                    if self.dialect.gnu() {
                        return Err(fb("(? in a GNU pattern"));
                    }
                    self.pos += 1;
                    match self.group_flags(&mut inner_ci)? {
                        GroupFlags::Group => {}
                        GroupFlags::SetOnly => {
                            cur.ci = inner_ci;
                            continue;
                        }
                    }
                }
                let parent = core::mem::replace(&mut cur, Frame::new(inner_ci));
                stack.push(parent);
                continue;
            }
            if (!basic && c == ')') || escaped_op == Some(')') {
                if basic {
                    self.pos += 1;
                }
                let Some(parent) = stack.pop() else { return Err(fb("unmatched )")) };
                let done = core::mem::replace(&mut cur, parent);
                cur.concat.push(done.finish());
                cur.last_quantified = false;
                continue;
            }
            if (!basic && c == '|') || escaped_op == Some('|') {
                if basic {
                    self.pos += 1;
                }
                let branch = concat_node(core::mem::take(&mut cur.concat));
                cur.alts.push(branch);
                cur.last_quantified = false;
                continue;
            }
            // Quantifiers.
            let quant = if basic {
                match (c, escaped_op) {
                    ('*', _) => Some((0, None, 0)),
                    ('\\', Some('+')) => Some((1, None, 1)),
                    ('\\', Some('?')) => Some((0, Some(1), 1)),
                    ('\\', Some('{')) => {
                        self.pos += 1;
                        let (min, max) = self.interval(true)?;
                        Some((min, max, 0))
                    }
                    _ => None,
                }
            } else {
                match c {
                    '*' => Some((0, None, 0)),
                    '+' => Some((1, None, 0)),
                    '?' => Some((0, Some(1), 0)),
                    '{' => {
                        let (min, max) = self.interval(false)?;
                        Some((min, max, 0))
                    }
                    _ => None,
                }
            };
            if let Some((min, max, skip)) = quant {
                self.pos += skip;
                let mut greedy = true;
                if self.dialect == Dialect::Rust && self.peek(0) == Some('?') {
                    self.pos += 1;
                    greedy = false;
                }
                if cur.last_quantified {
                    return Err(fb("stacked repetition"));
                }
                let Some(last) = cur.concat.pop() else { return Err(fb("repetition without operand")) };
                if matches!(last, Node::Look(_)) {
                    return Err(fb("repetition of an assertion"));
                }
                // Rust keeps branch priority inside an empty iteration (`(?:|a)*`
                // matches empty at each offset); this NFA does not reproduce that.
                if self.dialect == Dialect::Rust && max != Some(min) && nullable(&last) {
                    return Err(fb("nullable repetition"));
                }
                cur.concat.push(Node::Repeat { node: Box::new(last), min, max, greedy });
                cur.last_quantified = true;
                continue;
            }
            cur.last_quantified = false;
            let atom = match c {
                '.' => Node::Any,
                '[' => self.class(cur.ci)?,
                '^' => {
                    if basic && !cur.concat.is_empty() {
                        self.literal('^' as u32, cur.ci)?
                    } else {
                        Node::Look(Look::LineStart)
                    }
                }
                '$' => {
                    let at_end = match (self.peek(0), self.peek(1)) {
                        (None, _) => true,
                        (Some('\\'), Some(')')) | (Some('\\'), Some('|')) => true,
                        _ => false,
                    };
                    if basic && !at_end {
                        self.literal('$' as u32, cur.ci)?
                    } else {
                        Node::Look(Look::LineEnd)
                    }
                }
                '\\' => self.escape(cur.ci)?,
                other => self.literal(other as u32, cur.ci)?,
            };
            if basic && cur.concat.is_empty() && self.peek(0) == Some('*') && atom == Node::Look(Look::LineStart) {
                return Err(fb("BRE literal * after ^"));
            }
            cur.concat.push(atom);
        }
        if !stack.is_empty() {
            return Err(fb("unclosed group"));
        }
        Ok(cur.finish())
    }

    fn group_flags(&mut self, ci: &mut bool) -> Result<GroupFlags, AccelFallback> {
        match self.peek(0) {
            Some(':') => {
                self.pos += 1;
                return Ok(GroupFlags::Group);
            }
            Some('P') | Some('<') => {
                if self.peek(0) == Some('P') {
                    self.pos += 1;
                }
                if self.peek(0) != Some('<') {
                    return Err(fb("unsupported group"));
                }
                self.pos += 1;
                let start = self.pos;
                while let Some(c) = self.peek(0) {
                    if c == '>' {
                        break;
                    }
                    let ok = c == '_' || c.is_ascii_alphanumeric() || (self.pos > start && matches!(c, '.' | '[' | ']'));
                    if !ok || (self.pos == start && c.is_ascii_digit()) {
                        return Err(fb("invalid group name"));
                    }
                    self.pos += 1;
                }
                if self.pos == start || self.peek(0) != Some('>') {
                    return Err(fb("invalid group name"));
                }
                let name = self.chars.get(start..self.pos).unwrap_or(&[]);
                if self.names.iter().any(|&(a, b)| self.chars.get(a..b) == Some(name)) {
                    return Err(fb("duplicate capture group name"));
                }
                self.names.push((start, self.pos));
                self.pos += 1;
                return Ok(GroupFlags::Group);
            }
            _ => {}
        }
        // Rust refuses a repeated flag (`(?ii)`, `(?i-i)`) and a dangling `-` (`(?i-)`).
        let mut negate = false;
        let mut saw_flag = false;
        let mut flag_after_negate = false;
        loop {
            match self.peek(0) {
                Some('i') if saw_flag => return Err(fb("duplicate inline flag")),
                Some('i') => {
                    *ci = !negate;
                    saw_flag = true;
                    flag_after_negate = negate;
                }
                Some('-') if !negate => negate = true,
                Some(')') | Some(':') if negate && !flag_after_negate => return Err(fb("dangling flag negation")),
                Some(')') if saw_flag => {
                    self.pos += 1;
                    return Ok(GroupFlags::SetOnly);
                }
                Some(':') if saw_flag => {
                    self.pos += 1;
                    return Ok(GroupFlags::Group);
                }
                _ => return Err(fb("unsupported inline flag or lookaround")),
            }
            self.pos += 1;
        }
    }

    /// Parses `m}`, `m,}`, `m,n}` (BRE: terminated by `\}`; GNU also `,n`).
    /// Counts are full `u32`s: an invalid range is refused before the cap is.
    fn interval(&mut self, basic: bool) -> Result<(u32, Option<u32>), AccelFallback> {
        let min = self.number()?;
        let max;
        if self.peek(0) == Some(',') {
            self.pos += 1;
            max = self.number()?;
            if min.is_none() && (self.dialect == Dialect::Rust || max.is_none()) {
                return Err(fb("invalid repetition"));
            }
        } else {
            if min.is_none() {
                return Err(fb("invalid repetition"));
            }
            max = min;
        }
        if basic {
            if self.peek(0) != Some('\\') || self.peek(1) != Some('}') {
                return Err(fb("invalid repetition"));
            }
            self.pos += 2;
        } else {
            if self.peek(0) != Some('}') {
                return Err(fb("invalid repetition"));
            }
            self.pos += 1;
        }
        let min = min.unwrap_or(0);
        if let Some(max) = max {
            if max < min {
                return Err(fb("invalid repetition range"));
            }
        }
        if min as usize > MAX_NFA_INSTS || max.is_some_and(|m| m as usize > MAX_NFA_INSTS) {
            return Err(fb("repetition count exceeds cap"));
        }
        Ok((min, max))
    }

    fn number(&mut self) -> Result<Option<u32>, AccelFallback> {
        let mut value: Option<u32> = None;
        while let Some(d) = self.peek(0).and_then(|c| c.to_digit(10)) {
            let v = value.unwrap_or(0).checked_mul(10).and_then(|v| v.checked_add(d));
            value = Some(v.ok_or(fb("invalid repetition"))?);
            self.pos += 1;
        }
        Ok(value)
    }

    fn hex(&mut self, digits: usize) -> Result<u32, AccelFallback> {
        let mut value: u32 = 0;
        if self.peek(0) == Some('{') {
            self.pos += 1;
            let mut count = 0;
            while let Some(c) = self.peek(0) {
                if c == '}' {
                    break;
                }
                let d = c.to_digit(16).ok_or(fb("invalid hex escape"))?;
                value = value.saturating_mul(16).saturating_add(d);
                count += 1;
                self.pos += 1;
                if count > 8 {
                    return Err(fb("invalid hex escape"));
                }
            }
            if count == 0 || self.peek(0) != Some('}') {
                return Err(fb("invalid hex escape"));
            }
            self.pos += 1;
        } else {
            for _ in 0..digits {
                let d = self.peek(0).and_then(|c| c.to_digit(16)).ok_or(fb("invalid hex escape"))?;
                value = value * 16 + d;
                self.pos += 1;
            }
        }
        if char::from_u32(value).is_none() {
            return Err(fb("invalid code point"));
        }
        Ok(value)
    }

    /// The character after a `\` that yields a single literal (Rust: also in classes).
    fn rust_escape_char(&mut self, c: char) -> Result<Option<u32>, AccelFallback> {
        Ok(Some(match c {
            't' => 9,
            'r' => 13,
            'f' => 12,
            'v' => 11,
            'a' => 7,
            'x' => self.hex(2)?,
            'u' => self.hex(4)?,
            'U' => self.hex(8)?,
            c if c.is_ascii_punctuation() && c != '<' && c != '>' => c as u32,
            _ => return Ok(None),
        }))
    }

    fn escape(&mut self, ci: bool) -> Result<Node, AccelFallback> {
        let Some(c) = self.peek(0) else { return Err(fb("trailing backslash")) };
        self.pos += 1;
        let class = |named: Named, neg: bool| Node::Class(ClassSet { named: vec![(named, neg)], ..ClassSet::default() });
        match c {
            'w' => return Ok(class(Named::Word, false)),
            'W' => return Ok(class(Named::Word, true)),
            's' => return Ok(class(Named::Space, false)),
            'S' => return Ok(class(Named::Space, true)),
            'b' if self.dialect == Dialect::Rust && self.peek(0) == Some('{') => {
                let rest: Vec<char> = self.chars.get(self.pos..).unwrap_or(&[]).iter().take(13).copied().collect();
                for (name, look) in [("{start}", Look::WordStart), ("{end}", Look::WordEnd), ("{start-half}", Look::NotWordBefore), ("{end-half}", Look::NotWordAfter)] {
                    let n: Vec<char> = name.chars().collect();
                    if rest.starts_with(&n) {
                        self.pos += n.len();
                        return Ok(Node::Look(look));
                    }
                }
                return Err(fb("unsupported \\b{...}"));
            }
            'b' => return Ok(Node::Look(Look::WordBoundary)),
            'B' => return Ok(Node::Look(Look::NotWordBoundary)),
            '<' => return Ok(Node::Look(Look::WordStart)),
            '>' => return Ok(Node::Look(Look::WordEnd)),
            _ => {}
        }
        if self.dialect == Dialect::Rust {
            match c {
                'd' => return Ok(class(Named::Digit, false)),
                'D' => return Ok(class(Named::Digit, true)),
                'A' => return Ok(Node::Look(Look::LineStart)),
                'z' => return Ok(Node::Look(Look::LineEnd)),
                'n' => return Err(fb("\\n in an rg pattern")),
                _ => {}
            }
            return match self.rust_escape_char(c)? {
                Some(v) => self.literal(v, ci),
                None => Err(fb("unsupported escape")),
            };
        }
        // GNU: only escapes of the dialect's special characters are plain literals;
        // anything else is a back-reference or draws a "stray \" warning.
        let special: &[char] = if self.syntax == RegexSyntax::Basic {
            &['.', '*', '[', '^', '$', '\\']
        } else {
            &['.', '*', '[', '^', '$', '\\', '+', '?', '(', ')', '{', '|']
        };
        if special.contains(&c) {
            return self.literal(c as u32, ci);
        }
        Err(fb("unsupported GNU escape"))
    }

    fn class(&mut self, ci: bool) -> Result<Node, AccelFallback> {
        let mut set = ClassSet::default();
        if self.peek(0) == Some('^') {
            set.negated = true;
            self.pos += 1;
        }
        let mut first = true;
        loop {
            let Some(c) = self.peek(0) else { return Err(fb("unclosed class")) };
            if c == ']' && !first {
                self.pos += 1;
                break;
            }
            first = false;
            let start = match self.class_atom(&mut set)? {
                Some(v) => v,
                None => continue,
            };
            if self.peek(0) == Some('-') && self.peek(1).is_some_and(|n| n != ']') {
                self.pos += 1;
                let end = match self.class_atom(&mut set)? {
                    Some(v) => v,
                    None => return Err(fb("class range with a class endpoint")),
                };
                if end < start {
                    return Err(fb("invalid class range"));
                }
                set.ranges.push((start, end));
            } else {
                set.ranges.push((start, start));
            }
        }
        self.has_literal |= !set.ranges.is_empty();
        for &(lo, hi) in set.ranges.iter() {
            for v in [lo, hi] {
                if char::from_u32(v).is_some_and(|ch| ch.is_uppercase()) {
                    self.has_upper = true;
                }
                if ci && v >= 0x80 {
                    return Err(fb("case-insensitive non-ASCII pattern"));
                }
            }
            if self.dialect == Dialect::Rust && lo == hi && lo == '\n' as u32 {
                return Err(fb("literal newline in an rg pattern"));
            }
        }
        if ci {
            fold_class(&mut set, self.dialect);
        } else {
            set.normalize();
        }
        Ok(Node::Class(set))
    }

    /// One class item: returns a literal code point, or `None` after adding a named class.
    fn class_atom(&mut self, set: &mut ClassSet) -> Result<Option<u32>, AccelFallback> {
        let Some(c) = self.peek(0) else { return Err(fb("unclosed class")) };
        self.pos += 1;
        if c == '[' {
            match self.peek(0) {
                Some(':') => {
                    self.pos += 1;
                    let start = self.pos;
                    while self.peek(0).is_some_and(|ch| ch.is_ascii_lowercase()) {
                        self.pos += 1;
                    }
                    let name: alloc::string::String = self.chars.get(start..self.pos).unwrap_or(&[]).iter().collect();
                    if self.peek(0) != Some(':') || self.peek(1) != Some(']') {
                        return Err(fb("invalid POSIX class"));
                    }
                    self.pos += 2;
                    let named = posix_class(&name, self.dialect)?;
                    set.named.push((named, false));
                    return Ok(None);
                }
                Some('.') | Some('=') => return Err(fb("unsupported POSIX bracket syntax")),
                _ => {
                    if self.dialect == Dialect::Rust {
                        return Err(fb("nested class"));
                    }
                    return Ok(Some('[' as u32));
                }
            }
        }
        if self.dialect == Dialect::Rust {
            if matches!((c, self.peek(0)), ('&', Some('&')) | ('-', Some('-')) | ('~', Some('~'))) {
                return Err(fb("class set operation"));
            }
            if c == '\\' {
                let Some(e) = self.peek(0) else { return Err(fb("unclosed class")) };
                self.pos += 1;
                let named = match e {
                    'w' => Some((Named::Word, false)),
                    'W' => Some((Named::Word, true)),
                    'd' => Some((Named::Digit, false)),
                    'D' => Some((Named::Digit, true)),
                    's' => Some((Named::Space, false)),
                    'S' => Some((Named::Space, true)),
                    'n' => return Err(fb("\\n in an rg pattern")),
                    _ => None,
                };
                if let Some(item) = named {
                    set.named.push(item);
                    return Ok(None);
                }
                return match self.rust_escape_char(e)? {
                    Some(v) => Ok(Some(v)),
                    None => Err(fb("unsupported escape in class")),
                };
            }
        }
        Ok(Some(c as u32))
    }
}

enum GroupFlags {
    Group,
    SetOnly,
}

/// Whether `node` can match the empty string; iterative over an explicit stack.
fn nullable(root: &Node) -> bool {
    enum Step<'n> {
        Enter(&'n Node),
        /// Fold the last `usize` results: all (concat) or any (alternation).
        Exit(bool, usize),
    }
    let mut todo = vec![Step::Enter(root)];
    let mut vals: Vec<bool> = Vec::new();
    while let Some(step) = todo.pop() {
        match step {
            Step::Enter(node) => match node {
                Node::Empty | Node::Look(_) => vals.push(true),
                Node::Lit(_) | Node::Class(_) | Node::Any => vals.push(false),
                Node::Repeat { min: 0, .. } => vals.push(true),
                Node::Repeat { node, .. } => todo.push(Step::Enter(node)),
                Node::Concat(items) | Node::Alt(items) => {
                    todo.push(Step::Exit(matches!(node, Node::Concat(_)), items.len()));
                    todo.extend(items.iter().map(Step::Enter));
                }
            },
            Step::Exit(all, k) => {
                let start = vals.len().saturating_sub(k);
                let tail = vals.get(start..).unwrap_or(&[]);
                let v = if all { tail.iter().all(|&b| b) } else { tail.iter().any(|&b| b) };
                vals.truncate(start);
                vals.push(v);
            }
        }
    }
    vals.pop().unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regex_nfa::{CaseMode, MatchCache, Regex, RegexConfig};
    use alloc::string::{String, ToString};

    fn re(p: &str, case: CaseMode, word: bool) -> Result<Regex, &'static str> {
        let cfg = RegexConfig { syntax: RegexSyntax::Extended, dialect: Dialect::Rust, case, word, line: false };
        Regex::new(&[p.to_string()], &cfg).map_err(|f| f.reason)
    }

    fn hit(p: &str, case: CaseMode, word: bool, hay: &[u8]) -> bool {
        re(p, case, word).unwrap_or_else(|r| panic!("`{p}`: {r}")).find_at(hay, 0, &mut MatchCache::new()).is_some()
    }

    #[test]
    fn rust_dialect_matches_ripgrep_15_2_and_caps_classes() {
        use CaseMode::{Insensitive as I, Sensitive as S, Smart};
        // ripgrep 15.2 refuses these (or this NFA cannot keep their priority): fall back.
        for (p, why) in [
            ("(?:){5000,4999}", "invalid repetition range"),
            ("a{4294967296}", "invalid repetition"),
            ("a{5000}", "repetition count exceeds cap"),
            ("(?<a>.)(?<a>.)", "duplicate capture group name"),
            ("(?ii)a", "duplicate inline flag"),
            ("(?i-i)a", "duplicate inline flag"),
            ("(?i-)a", "dangling flag negation"),
            ("(?:|a)*", "nullable repetition"),
            ("(a*)*", "nullable repetition"),
            ("[\\<]", "unsupported escape in class"),
        ] {
            assert_eq!(re(p, S, false).err(), Some(why), "`{p}`");
        }
        assert!(re("(?:|a){3}", S, false).is_ok() && re("(?-i)a(?i:b)", S, false).is_ok(), "fixed counts and plain flags");
        // `\<` and `\>` are word-start and word-end assertions in ripgrep 15.2.
        assert!(hit("\\<foo\\>", S, false, b"<foo>") && !hit("\\<foo", S, false, b"xfoo"));
        // Bracket classes are ASCII even where `\d`, `\w` and `\s` are Unicode.
        for (posix, perl, c) in [("[[:digit:]]", "\\d", "\u{663}"), ("[[:word:]]", "\\w", "\u{e9}"), ("[[:space:]]", "\\s", "\u{a0}")] {
            assert!(!hit(posix, S, false, c.as_bytes()) && hit(perl, S, false, c.as_bytes()), "{posix} vs {perl}");
        }
        // Smart case needs a literal: `[[:upper:]]` alone stays case-sensitive.
        assert!(!hit("[[:upper:]]", Smart, false, b"a") && hit("x[[:upper:]]", Smart, false, b"xa") && !hit("\\x41", Smart, false, b"a"));
        // A folded class takes long s and the Kelvin sign whenever it holds s or k.
        for c in ["\u{17f}", "\u{212a}", "q"] {
            assert!(hit("[[:upper:]]", I, false, c.as_bytes()), "(?i)[[:upper:]] on {c}");
        }
        assert!(!hit("[^[:alpha:]]", I, false, "\u{17f}".as_bytes()) && !hit("[[:xdigit:]]", I, false, "\u{212a}".as_bytes()));
        // `\B` and the `-w` halves never match beside invalid UTF-8; `\b` and `\>` do.
        assert!(!hit("-\\B", S, false, b"-\xff") && hit("a\\b", S, false, b"a\xff") && hit("a\\>", S, false, b"a\xff"));
        assert!(!hit("a\\B", S, false, b"a\xff") && !hit("foo", S, true, b"foo\xff") && !hit("foo", S, true, b"\xfefoo"));
        assert!(hit("foo", S, true, b"foo bar"));
        // One stored set per distinct class; their ranges together are capped.
        assert!(re("[a-z]{4000}", S, false).is_ok());
        let alnum: Vec<char> = ('0'..='9').chain('A'..='Z').chain('a'..='z').collect();
        let mut classes = String::new();
        let mut n = 0;
        'all: for i in 0..alnum.len() {
            for j in i + 2..alnum.len() {
                for k in j + 2..alnum.len() {
                    classes.extend(['[', alnum[i], alnum[j], alnum[k], ']']);
                    n += 1;
                    if n == 2_731 {
                        break 'all;
                    }
                }
            }
        }
        assert_eq!(re(&classes, S, false).err(), Some("compiled regex exceeds MAX_NFA_INSTS"), "8,193 distinct ranges");

        // The exported entry points bound their input before allocating for it.
        let long = "a".repeat(MAX_PATTERN_BYTES + 1);
        assert_eq!(parse(&long, RegexSyntax::Extended, Dialect::Rust, false).err().map(|f| f.reason), Some("pattern exceeds MAX_PATTERN_BYTES"));
        let cfg = RegexConfig { syntax: RegexSyntax::Extended, dialect: Dialect::Rust, case: S, word: false, line: false };
        let many = alloc::vec![String::new(); MAX_NFA_INSTS + 1];
        assert_eq!(Regex::new(&many, &cfg).err().map(|f| f.reason), Some("too many patterns"));
    }
}
