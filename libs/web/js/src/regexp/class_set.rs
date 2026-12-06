//! Character classes of the `v` flag (ECMA-262 §22.2.1, `ClassSetExpression`):
//! nested classes, `\q{…}` string alternatives, and the set operators `--`
//! and `&&`.
//!
//! A class uses one operator or none. Its multi-character strings are
//! combined by the same rule as its code points, while the class is parsed.

use super::{error, CharClass, Item, Node, Parser, Result, MAX_REGEX_NESTING};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClassSetOp {
    #[default]
    Union,
    Intersect,
    Subtract,
}

/// One operand: a code point, or a class in `Parser::classes`.
enum Operand {
    Char(u32),
    Class(u32),
}

/// Punctuators that may be written escaped, and those reserved when doubled.
const RESERVED_ESCAPES: &str = "&-!#%,:;<=>@`~";
const RESERVED_DOUBLES: &str = "&!#$%*+,.:;<=>?@^`~";
const SYNTAX_CHARACTERS: &str = "()[]{}/-|";

impl Parser {
    /// The node of class `idx`: its longer strings, longest first, then
    /// its single characters, then the empty string if it has that.
    pub(super) fn class_set_node(&mut self, idx: u32) -> Node {
        let strings = &self.classes[idx as usize].strings;
        if strings.is_empty() {
            return Node::Class(idx);
        }
        let mut branches = Vec::new();
        if strings.iter().any(|s| !s.is_empty()) {
            branches.push(Node::Strings(idx));
        }
        branches.push(Node::Class(idx));
        if strings.iter().any(Vec::is_empty) {
            branches.push(Node::Seq(Vec::new()));
        }
        Node::Alt(branches)
    }

    /// A class after its `[`; the index of the stored class.
    pub(super) fn class_set(&mut self, depth: u16) -> Result<u32> {
        if depth > MAX_REGEX_NESTING {
            return Err(error("Regular expression nested too deeply"));
        }
        let mut cc = CharClass { negated: self.eat('^'), ..Default::default() };
        if !self.eat(']') {
            let first = self.class_set_operand(depth)?;
            if self.at_pair('-') {
                self.class_set_operation(&mut cc, ClassSetOp::Subtract, first, depth)?;
            } else if self.at_pair('&') {
                self.class_set_operation(&mut cc, ClassSetOp::Intersect, first, depth)?;
            } else {
                self.class_set_union(&mut cc, first, depth)?;
            }
        }
        if cc.negated && !cc.strings.is_empty() {
            return Err(error("A negated character class cannot match strings"));
        }
        cc.normalize();
        cc.strings.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        cc.strings.dedup();
        self.classes.push(cc);
        Ok(self.classes.len() as u32 - 1)
    }

    /// Whether the doubled punctuator `c c`, an operator, comes next.
    fn at_pair(&self, c: char) -> bool {
        let unit = Some(&u32::from(c));
        self.input.get(self.at) == unit && self.input.get(self.at + 1) == unit
    }

    /// Operands and ranges up to the closing `]`.
    fn class_set_union(&mut self, cc: &mut CharClass, first: Operand, depth: u16) -> Result<()> {
        let mut operand = first;
        loop {
            match operand {
                Operand::Char(lo) if self.peek() == Some('-') => {
                    self.at += 1;
                    match self.class_set_operand(depth)? {
                        Operand::Char(hi) if lo <= hi => cc.ranges.push((lo, hi)),
                        Operand::Char(_) => return Err(error("Character class range out of order")),
                        Operand::Class(_) => return Err(error("Invalid range endpoint")),
                    }
                }
                Operand::Char(c) => cc.ranges.push((c, c)),
                Operand::Class(idx) => {
                    cc.nested.push(idx);
                    let strings = self.classes[idx as usize].strings.clone();
                    cc.strings.extend(strings);
                }
            }
            if self.eat(']') {
                return Ok(());
            }
            if self.at_pair('-') || self.at_pair('&') {
                return Err(error("Invalid set operation in character class"));
            }
            operand = self.class_set_operand(depth)?;
        }
    }

    /// `first op operand op operand … ]`, from the first operator on.
    fn class_set_operation(&mut self, cc: &mut CharClass, op: ClassSetOp, first: Operand, depth: u16) -> Result<()> {
        cc.set_op = op;
        let pair = if op == ClassSetOp::Subtract { '-' } else { '&' };
        let mut operand = first;
        loop {
            let idx = match operand {
                Operand::Class(idx) => idx,
                Operand::Char(c) => {
                    self.classes.push(CharClass { ranges: vec![(c, c)], ..Default::default() });
                    self.classes.len() as u32 - 1
                }
            };
            let strings = self.classes[idx as usize].strings.clone();
            if cc.nested.is_empty() {
                cc.strings = strings;
            } else {
                // A string stays when every operand has it, or when no
                // subtracted operand does.
                cc.strings.retain(|s| strings.contains(s) == (op == ClassSetOp::Intersect));
            }
            cc.nested.push(idx);
            if self.eat(']') {
                return Ok(());
            }
            if !self.at_pair(pair) {
                return Err(error("Invalid set operation in character class"));
            }
            self.at += 2;
            if self.peek() == Some(pair) {
                return Err(error("Invalid set operation in character class"));
            }
            operand = self.class_set_operand(depth)?;
        }
    }

    fn class_set_operand(&mut self, depth: u16) -> Result<Operand> {
        let Some(c) = self.peek() else { return Err(error("Unterminated character class")) };
        if c == '[' {
            self.at += 1;
            return Ok(Operand::Class(self.class_set(depth + 1)?));
        }
        if c == '\\' {
            self.at += 1;
            if self.eat('q') {
                return Ok(Operand::Class(self.class_string_disjunction()?));
            }
            if let Some(p) = self.peek().filter(|p| RESERVED_ESCAPES.contains(*p)) {
                self.at += 1;
                return Ok(Operand::Char(u32::from(p)));
            }
            return Ok(match self.escape(true)? {
                Item::Char(c) => Operand::Char(c),
                item => {
                    let mut cc = CharClass::default();
                    cc.add(item);
                    self.classes.push(cc);
                    Operand::Class(self.classes.len() as u32 - 1)
                }
            });
        }
        if SYNTAX_CHARACTERS.contains(c) {
            return Err(error("Invalid character in character class"));
        }
        if RESERVED_DOUBLES.contains(c) && self.input.get(self.at + 1) == Some(&u32::from(c)) {
            return Err(error("Invalid set operation in character class"));
        }
        Ok(Operand::Char(self.take()?))
    }

    /// `\q{a|bc}` after its `\q`: a class of the one-character alternatives
    /// that also holds the other strings.
    fn class_string_disjunction(&mut self) -> Result<u32> {
        self.expect('{')?;
        let mut cc = CharClass::default();
        let mut string = Vec::new();
        loop {
            let end = self.eat('}');
            if end || self.eat('|') {
                match string.as_slice() {
                    [c] => cc.ranges.push((*c, *c)),
                    _ => cc.strings.push(std::mem::take(&mut string)),
                }
                string.clear();
                if end {
                    break;
                }
                continue;
            }
            match self.class_set_operand(MAX_REGEX_NESTING)? {
                Operand::Char(c) => string.push(c),
                Operand::Class(_) => return Err(error("Invalid character in class string")),
            }
        }
        cc.normalize();
        self.classes.push(cc);
        Ok(self.classes.len() as u32 - 1)
    }
}
