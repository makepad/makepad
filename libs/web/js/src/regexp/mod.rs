#![forbid(unsafe_code)]
//! ECMAScript regular expression grammar and directional bytecode compiler.
use std::rc::Rc;

mod class_set;
mod emoji;
pub mod exec;
pub(crate) mod scan;
pub use class_set::ClassSetOp;
pub use scan::StartHint;
pub const MAX_REGEX_PATTERN_LEN: usize = 32 << 20;
pub const MAX_REGEX_CAPTURES: u16 = 256;
pub const MAX_REGEX_NESTING: u16 = 256;
pub const MAX_REGEX_OPS: usize = 65_536;
pub const MAX_REGEX_BACKTRACK_STACK: usize = 131_072;
pub const MAX_REGEX_REGISTERS: u16 = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegExpError { pub message: String }
type Result<T> = std::result::Result<T, RegExpError>;
fn error(message: &str) -> RegExpError { RegExpError { message: message.into() } }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RegExpFlags(pub u8);
impl RegExpFlags {
    pub const HAS_INDICES: u8 = 1;
    pub const GLOBAL: u8 = 2;
    pub const IGNORE_CASE: u8 = 4;
    pub const MULTILINE: u8 = 8;
    pub const DOT_ALL: u8 = 16;
    pub const UNICODE: u8 = 32;
    pub const STICKY: u8 = 64;
    pub const UNICODE_SETS: u8 = 128;
    /// Every flag and its bit, in the order the `flags` getter prints them.
    const TABLE: [(char, u8); 8] = [
        ('d', Self::HAS_INDICES), ('g', Self::GLOBAL), ('i', Self::IGNORE_CASE), ('m', Self::MULTILINE),
        ('s', Self::DOT_ALL), ('u', Self::UNICODE), ('v', Self::UNICODE_SETS), ('y', Self::STICKY),
    ];
    pub fn parse(raw: &str) -> Result<Self> {
        let mut flags = Self(0);
        for c in raw.chars() {
            let &(_, bit) = Self::TABLE.iter().find(|(f, _)| *f == c).ok_or_else(|| error("Invalid regular expression flags"))?;
            if flags.has(bit) { return Err(error("Duplicate regular expression flag")); }
            flags.0 |= bit;
        }
        if flags.has(Self::UNICODE) && flags.has(Self::UNICODE_SETS) { return Err(error("Invalid regular expression flags")); }
        Ok(flags)
    }
    pub fn has(self, bit: u8) -> bool { self.0 & bit != 0 }
    /// Whether the pattern and its input are read as code points: `u` or `v`.
    pub fn unicode_mode(self) -> bool { self.has(Self::UNICODE | Self::UNICODE_SETS) }
    pub fn to_canonical_string(self) -> String {
        Self::TABLE.iter().filter(|(_, bit)| self.has(*bit)).map(|(c, _)| *c).collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CharClassBuiltin { Digit, NotDigit, Word, NotWord, Space, NotSpace }
pub use exec::UnicodeProp;

#[derive(Clone, Debug, Default)]
pub struct CharClass {
    pub negated: bool,
    pub ranges: Vec<(u32, u32)>,
    pub builtins: Vec<CharClassBuiltin>,
    pub props: Vec<(UnicodeProp, bool)>,
    /// `v` flag: how `nested` (indices into the program's classes) combine,
    /// and the multi-character strings the class also matches.
    pub set_op: ClassSetOp,
    pub nested: Vec<u32>,
    pub strings: Vec<Vec<u32>>,
    /// The indices in `strings`, in order, of the strings that start with
    /// each code point; built by the first match of a large class.
    pub(crate) by_first: std::sync::OnceLock<std::collections::HashMap<u32, Vec<u32>>>,
}

#[derive(Clone, Copy, Debug)]
pub enum ReOp {
    Match, Fail, Char { ch: u32, backward: bool, icase: bool }, Any { dot_all: bool, backward: bool },
    /// Bytes in source order, including for lookbehind.
    LitAscii { off: u32, len: u16, backward: bool, icase: bool },
    Class { idx: u32, backward: bool, icase: bool },
    /// One of the multi-character strings of class `idx`, longest first.
    Strings { idx: u32, backward: bool, icase: bool }, BackRef { group: u16, backward: bool, icase: bool },
    LineStart { multiline: bool }, LineEnd { multiline: bool }, WordBoundary { negated: bool, icase: bool },
    SaveStart(u16), SaveEnd(u16), ClearCaps { start: u16, end: u16 },
    Jump(u32), Split { first: u32, second: u32 },
    LoopInit { reg: u16, count: u32 }, LoopDecJump { reg: u16, target: u32 },
    SavePos(u16), CheckAdvance(u16), LoopInc(u16),
    JumpIfLt { reg: u16, limit: u32, target: u32 },
    JumpIfGe { reg: u16, limit: u32, target: u32 },
    CheckAdvanceIfGt { pos_reg: u16, count_reg: u16, min: u32 },
    Assert { positive: bool, target: u32, end_pc: u32 }, AssertEnd,
    /// A greedy repeat of the one-character instruction after it, `min` to
    /// `max` times (`u32::MAX`: unbounded). `reg` holds the position after
    /// the first `min` matches, below which backtracking cannot give back.
    Run { reg: u16, min: u32, max: u32 },
    /// No shorter prefix can improve this greedy run.
    RunPossessive { min: u32, max: u32 },
    /// A forward run whose last character is captured in `group`.
    RunCapture { reg: u16, group: u16, min: u32, max: u32 },
}

#[derive(Clone, Debug)]
pub struct CompiledRegExp {
    pub pattern: Rc<str>, pub escaped_source: Rc<str>, pub flags: RegExpFlags, pub flags_str: Rc<str>,
    pub(crate) pattern_utf16: Option<Rc<[u16]>>, pub(crate) escaped_source_utf16: Option<Rc<[u16]>>,
    pub capture_count: u16, pub named_groups: Vec<(Rc<str>, Vec<u16>)>,
    pub register_count: u16, pub ops: Vec<ReOp>, pub classes: Vec<CharClass>,
    /// Accepted initial ASCII units, also used to reject a split's first arm.
    pub(crate) op_ascii: Vec<[u64; 2]>,
    pub(crate) lit_pool: Box<[u8]>,
    pub(crate) fast: scan::FastMatcher,
    pub(crate) try_first: bool,
    pub(crate) anchored_start: bool,
    pub(crate) end_anchor_max_len: Option<usize>,
    pub start_hint: StartHint,
    pub(crate) literal: Option<scan::RequiredLiteral>,
}
impl CompiledRegExp {
    pub fn approx_bytes(&self) -> usize {
        use std::mem::size_of;
        size_of::<Self>() + self.pattern.len() + self.escaped_source.len() + self.flags_str.len()
            + self.ops.capacity() * size_of::<ReOp>() + self.classes.capacity() * size_of::<CharClass>()
            + self.op_ascii.capacity() * size_of::<[u64; 2]>() + self.lit_pool.len()
            + self.start_hint.approx_bytes() + self.literal.as_ref().map_or(0, scan::RequiredLiteral::approx_bytes)
            + self.classes.iter().map(|c| c.ranges.capacity() * 8 + c.builtins.capacity()
                + c.props.capacity() * size_of::<(UnicodeProp,bool)>() + c.nested.capacity() * 4
                + c.strings.iter().map(|s| size_of::<Vec<u32>>() + s.capacity() * 4).sum::<usize>()
                + c.by_first.get().map_or(0, |m| m.len() * 48 + c.strings.len() * 4)).sum::<usize>()
            + self.named_groups.iter().map(|(s,v)| size_of::<(Rc<str>,Vec<u16>)>() + s.len() + 2*v.capacity()).sum::<usize>()
    }
}

#[derive(Debug)]
enum Node {
    Seq(Vec<Node>), Alt(Vec<Node>), Char(u32), Class(u32), Strings(u32), Dot, Ref(u16), Anchor(char),
    Group(u16, Box<Node>), Assert { positive: bool, behind: bool, body: Box<Node> },
    Repeat { body: Box<Node>, min: u32, max: Option<u32>, lazy: bool, caps: (u16,u16) },
    /// `(?ims-ims:body)`: flag bits switched on and off for the body.
    Modifiers { add: u8, remove: u8, body: Box<Node> },
}
impl Node {
    /// A one-term sequence has the same width and effects as its term.
    fn term(&self) -> &Self {
        let mut node = self;
        while let Self::Seq(nodes) = node {
            let [only] = nodes.as_slice() else { break };
            node = only;
        }
        node
    }

    fn single(&self) -> bool { matches!(self.term(), Self::Char(_) | Self::Dot | Self::Class(_)) }

    fn consumes(&self) -> bool {
        match self {
            Self::Char(_) | Self::Dot | Self::Class(_) | Self::Strings(_) => true,
            Self::Seq(nodes) => nodes.iter().any(Self::consumes),
            Self::Alt(nodes) => nodes.iter().all(Self::consumes),
            Self::Group(_,body) | Self::Modifiers { body,.. } => body.consumes(),
            Self::Repeat { body,min,.. } => *min > 0 && body.consumes(),
            Self::Anchor(_) | Self::Assert { .. } | Self::Ref(_) => false,
        }
    }
}
/// `Named` is `\\k<name>`: an index into the parser's names.
enum Item { Char(u32), Builtin(CharClassBuiltin), Prop(UnicodeProp, bool), Strings(emoji::StringProp), Ref(u16), Named(usize) }
impl CharClass {
    fn add(&mut self, item: Item) {
        match item {
            Item::Char(c) => self.ranges.push((c,c)),
            Item::Builtin(b) => self.builtins.push(b),
            Item::Prop(p,n) => self.props.push((p,n)),
            Item::Strings(p) => {
                let (singles, strings) = p.sets();
                self.ranges.extend(singles);
                self.strings.extend(strings);
            }
            Item::Ref(_) | Item::Named(_) => unreachable!(),
        }
    }
    fn normalize(&mut self) {
        self.ranges.sort_unstable();
        let mut write = 0;
        for i in 0..self.ranges.len() {
            let (lo, hi) = self.ranges[i];
            if write > 0 && lo <= self.ranges[write-1].1 + 1 {
                self.ranges[write-1].1 = self.ranges[write-1].1.max(hi);
            } else {
                self.ranges[write] = (lo,hi);
                write += 1;
            }
        }
        self.ranges.truncate(write);
    }
}

struct Parser {
    input: Vec<u32>, at: usize, unicode: bool, sets: bool, dot_all: bool, total: u16, seen: u16,
    names: Vec<(Rc<str>, Vec<u16>)>, classes: Vec<CharClass>,
}
impl Parser {
    fn peek(&self) -> Option<char> { self.input.get(self.at).and_then(|&c| char::from_u32(c)) }
    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) { self.at += 1; true } else { false }
    }
    fn take(&mut self) -> Result<u32> {
        let c = self.input.get(self.at).copied().ok_or_else(|| error("Unexpected end of regular expression"))?;
        self.at += 1;
        Ok(c)
    }
    fn expect(&mut self, c: char) -> Result<()> {
        if self.eat(c) { Ok(()) } else { Err(error(&format!("Expected '{c}' in regular expression"))) }
    }
    /// Counts the capture groups and lists the named ones. Two groups may
    /// share a name only in different alternatives of one disjunction
    /// (ES2025): no match can then set both. O(pattern length x nesting).
    fn count_groups(&mut self) -> Result<()> {
        let mut class = false;
        // The (disjunction id, alternative index) of every open group, from
        // the pattern's own disjunction `(0, 0)`.
        let (mut path, mut next_id) = (vec![(0u32, 0u32)], 1u32);
        // Each named group: its slot in `names` and the path around it.
        let mut named_paths: Vec<(usize, Vec<(u32, u32)>)> = Vec::new();
        while self.at < self.input.len() {
            if self.eat('\\') { self.at += 1; continue; }
            if self.eat('[') { class = true; continue; }
            if self.eat(']') { class = false; continue; }
            if class { self.at += 1; continue; }
            if self.eat(')') { if path.len() > 1 { path.pop(); } continue; }
            if self.eat('|') { if let Some(last) = path.last_mut() { last.1 += 1; } continue; }
            if !self.eat('(') { self.at += 1; continue; }
            if path.len() > MAX_REGEX_NESTING as usize + 1 { return Err(error("Regular expression nested too deeply")); }
            path.push((next_id, 0));
            next_id += 1;
            let named = self.eat('?');
            if named && (!self.eat('<') || matches!(self.peek(), Some('='|'!'))) { continue; }
            self.total += 1;
            if self.total > MAX_REGEX_CAPTURES { return Err(error("Too many regular expression captures")); }
            if named {
                let name = self.name()?;
                let outer = &path[..path.len() - 1];
                let slot = self.names.iter().position(|(n,_)| **n == *name).unwrap_or(self.names.len());
                for (_, other) in named_paths.iter().filter(|(s,_)| *s == slot) {
                    // Where the paths part: the same disjunction means two
                    // of its alternatives. A prefix nests one in the other.
                    let parted = other.iter().zip(outer).find(|(a,b)| a != b);
                    if !parted.is_some_and(|(a,b)| a.0 == b.0) { return Err(error("Duplicate capture group name")); }
                }
                if slot == self.names.len() { self.names.push((name, Vec::new())); }
                self.names[slot].1.push(self.total);
                named_paths.push((slot, outer.to_vec()));
            }
        }
        self.at = 0;
        Ok(())
    }
    fn hex(&mut self, count: usize) -> Option<u32> {
        let mut n = 0;
        for &c in self.input.get(self.at..self.at+count)? { n = n*16 + char::from_u32(c)?.to_digit(16)?; }
        self.at += count;
        Some(n)
    }
    fn unicode_escape(&mut self, full: bool) -> Option<u32> {
        if full && self.eat('{') {
            let start = self.at;
            let mut n = 0u32;
            while let Some(d) = self.peek().and_then(|c| c.to_digit(16)) {
                n = n.checked_mul(16)?.checked_add(d)?;
                self.at += 1;
            }
            return (self.at > start && self.eat('}') && n <= 0x10ffff).then_some(n);
        }
        let hi = self.hex(4)?;
        if full && (0xd800..=0xdbff).contains(&hi) {
            let save = self.at;
            if self.eat('\\') && self.eat('u') {
                if let Some(lo @ 0xdc00..=0xdfff) = self.hex(4) { return Some(pair(hi,lo)); }
            }
            self.at = save;
        }
        Some(hi)
    }
    fn name(&mut self) -> Result<Rc<str>> {
        let mut name = String::new();
        while !self.eat('>') {
            let mut cp = if self.eat('\\') {
                self.expect('u')?;
                self.unicode_escape(true).ok_or_else(|| error("Invalid group name escape"))?
            } else { self.take()? };
            if (0xd800..=0xdbff).contains(&cp) {
                if let Some(&lo @ 0xdc00..=0xdfff) = self.input.get(self.at) { self.at += 1; cp = pair(cp,lo); }
            }
            let c = char::from_u32(cp).ok_or_else(|| error("Invalid capture group name"))?;
            let prop = if name.is_empty() { UnicodeProp::IdStart } else { UnicodeProp::IdContinue };
            if !matches!(c,'_'|'$') && !(prop == UnicodeProp::IdContinue && matches!(cp,0x200c|0x200d))
                && !prop.contains(cp) { return Err(error("Invalid capture group name")); }
            name.push(c);
        }
        if name.is_empty() { return Err(error("Empty capture group name")); }
        Ok(name.into())
    }
    fn decimal(&mut self) -> Option<u32> {
        let start = self.at;
        let mut n = 0u32;
        while let Some(d) = self.peek().and_then(|c| c.to_digit(10)) {
            n = n.saturating_mul(10).saturating_add(d);
            self.at += 1;
        }
        (self.at != start).then_some(n)
    }
    fn bounds(&mut self) -> Result<Option<(u32,Option<u32>)>> {
        let saved = self.at;
        let mut reversed = false;
        let out = (|| {
            if !self.eat('{') { return None; }
            let lo_start = self.at;
            let min = self.decimal()?;
            let lo_end = self.at;
            let max = if self.eat(',') {
                let hi_start = self.at;
                let max = self.decimal();
                // Counters saturate above any executable match length. Grammar
                // validation still compares both complete decimal integers.
                if max == Some(u32::MAX) && min == u32::MAX {
                    let digits = |a,b| {
                        let s = &self.input[a..b];
                        &s[s.iter().position(|&d| d != u32::from('0')).unwrap_or(s.len())..]
                    };
                    let (lo, hi) = (digits(lo_start,lo_end), digits(hi_start,self.at));
                    reversed = (lo.len(),lo) > (hi.len(),hi);
                }
                max
            } else { Some(min) };
            self.eat('}').then_some((min,max))
        })();
        if out.is_none() { self.at = saved; }
        if out.is_some() && reversed { return Err(error("Quantifier range out of order")); }
        Ok(out)
    }
    fn disjunction(&mut self, depth: u16) -> Result<Node> {
        if depth > MAX_REGEX_NESTING { return Err(error("Regular expression nested too deeply")); }
        let mut branches = Vec::new();
        loop {
            let mut seq = Vec::new();
            while self.at < self.input.len() && !matches!(self.peek(),Some(')'|'|')) {
                seq.push(self.term(depth)?);
            }
            branches.push(Node::Seq(seq));
            if !self.eat('|') { break; }
        }
        if branches.len() == 1 { return Ok(branches.pop().unwrap()); }
        // All branches consume one code point and have no capture effects.
        // Preserve negation and set operations inside the union.
        if !branches.iter().all(Node::single) { return Ok(Node::Alt(branches)); }
        let mut cc = CharClass::default();
        for branch in &branches {
            match *branch.term() {
                Node::Dot if self.dot_all => return Ok(Node::Dot),
                Node::Dot => cc.ranges.extend([(0,9), (11,12), (14,0x2027), (0x202a,0x10ffff)]),
                Node::Char(c) => cc.ranges.push((c,c)),
                Node::Class(i) => {
                    let part = &self.classes[i as usize];
                    if !part.strings.is_empty() { return Ok(Node::Alt(branches)); }
                    if !part.negated && part.set_op == ClassSetOp::Union && part.nested.is_empty() {
                        cc.ranges.extend_from_slice(&part.ranges);
                        cc.props.extend_from_slice(&part.props);
                        cc.builtins.extend_from_slice(&part.builtins);
                    } else { cc.nested.push(i); }
                }
                _ => unreachable!(),
            }
        }
        cc.normalize();
        Ok(self.store_class(cc))
    }
    fn term(&mut self, depth: u16) -> Result<Node> {
        let start = self.seen+1;
        let mut atom = match self.peek() {
            Some('*'|'+'|'?') => return Err(error("Nothing to repeat")),
            Some('{') if self.bounds()?.is_some() => return Err(error("Nothing to repeat")),
            Some('{'|'}'|']') if self.unicode => return Err(error("Unexpected regular expression delimiter")),
            Some('^'|'$') => { let c = self.peek().unwrap(); self.at += 1; Node::Anchor(c) }
            Some('.') => { self.at += 1; Node::Dot }
            Some('[') if self.sets => { self.at += 1; let idx = self.class_set(depth)?; self.class_set_node(idx) }
            Some('[') => { self.at += 1; self.class()? }
            Some('(') => { self.at += 1; self.group(depth)? }
            Some('\\') => {
                self.at += 1;
                if self.eat('b') { Node::Anchor('b') } else if self.eat('B') { Node::Anchor('B') } else {
                    match self.escape(false)? {
                        Item::Char(c) => Node::Char(c),
                        Item::Ref(i) => Node::Ref(i),
                        // One back-reference per group of the name: at most
                        // one of them is set, and an unset one matches empty.
                        Item::Named(slot) => Node::Seq(self.names[slot].1.iter().map(|&i| Node::Ref(i)).collect()),
                        item => {
                            let mut cc = CharClass::default();
                            cc.add(item);
                            if cc.strings.is_empty() { self.store_class(cc) } else {
                                // A property of strings: the longest string first.
                                cc.normalize();
                                cc.strings.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
                                self.classes.push(cc);
                                self.class_set_node(self.classes.len() as u32 - 1)
                            }
                        }
                    }
                }
            }
            _ => Node::Char(self.take()?),
        };
        let bounds = if self.eat('*') { Some((0,None)) } else if self.eat('+') { Some((1,None)) }
            else if self.eat('?') { Some((0,Some(1))) } else { self.bounds()? };
        if let Some((min,max)) = bounds {
            if max.is_some_and(|n| n < min) { return Err(error("Quantifier range out of order")); }
            if matches!(atom,Node::Anchor(_)) || matches!(atom,Node::Assert { behind, .. } if behind || self.unicode) {
                return Err(error("Cannot quantify assertion"));
            }
            atom = Node::Repeat { body: Box::new(atom), min, max, lazy: self.eat('?'), caps: (start,self.seen) };
        }
        Ok(atom)
    }
    fn group(&mut self, depth: u16) -> Result<Node> {
        let mut capture = true;
        let mut assertion = None;
        let mut modifiers = (0, 0);
        if self.eat('?') {
            capture = false;
            let behind = self.eat('<');
            if self.eat('=') { assertion = Some((true,behind)); }
            else if self.eat('!') { assertion = Some((false,behind)); }
            else if behind { self.name()?; capture = true; } else { modifiers = self.modifiers()?; }
        }
        let start = self.seen+1;
        if capture { self.seen += 1; }
        let dot_all = self.dot_all;
        if modifiers.0 & RegExpFlags::DOT_ALL != 0 { self.dot_all = true; }
        if modifiers.1 & RegExpFlags::DOT_ALL != 0 { self.dot_all = false; }
        let body = self.disjunction(depth+1)?;
        self.dot_all = dot_all;
        self.expect(')')?;
        Ok(if let Some((positive,behind)) = assertion {
            Node::Assert { positive, behind, body: Box::new(body) }
        } else if capture { Node::Group(start,Box::new(body)) }
        else if modifiers != (0, 0) { Node::Modifiers { add: modifiers.0, remove: modifiers.1, body: Box::new(body) } }
        else { body })
    }
    /// The flags of `(?ims-ims:` up to its colon: the bits to add and to
    /// remove. A flag appears once, and `(?-:` names none.
    fn modifiers(&mut self) -> Result<(u8, u8)> {
        let (mut add, mut remove, mut minus) = (0u8, 0u8, false);
        while !self.eat(':') {
            let bit = match self.peek() {
                Some('i') => RegExpFlags::IGNORE_CASE,
                Some('m') => RegExpFlags::MULTILINE,
                Some('s') => RegExpFlags::DOT_ALL,
                Some('-') if !minus => 0,
                _ => return Err(error("Expected ':' in regular expression")),
            };
            self.at += 1;
            if (add | remove) & bit != 0 { return Err(error("Repeated flag in regular expression modifiers")); }
            if bit == 0 { minus = true; } else if minus { remove |= bit; } else { add |= bit; }
        }
        if minus && add | remove == 0 { return Err(error("Regular expression modifiers name no flag")); }
        Ok((add, remove))
    }
    fn store_class(&mut self, cc: CharClass) -> Node {
        let idx = self.classes.len() as u32;
        self.classes.push(cc);
        Node::Class(idx)
    }
    fn class_item(&mut self) -> Result<Item> {
        if self.eat('\\') { self.escape(true) } else { Ok(Item::Char(self.take()?)) }
    }
    fn class(&mut self) -> Result<Node> {
        let mut cc = CharClass { negated: self.eat('^'), ..Default::default() };
        while !self.eat(']') {
            let left = self.class_item()?;
            if self.peek() == Some('-') && self.input.get(self.at+1) != Some(&u32::from(']')) {
                self.at += 1;
                let right = self.class_item()?;
                match (left,right) {
                    (Item::Char(lo),Item::Char(hi)) if lo <= hi => cc.ranges.push((lo,hi)),
                    (Item::Char(_),Item::Char(_)) => return Err(error("Character class range out of order")),
                    _ if self.unicode => return Err(error("Invalid range endpoint")),
                    (l,r) => { cc.add(l); cc.add(Item::Char(45)); cc.add(r); }
                }
            } else { cc.add(left); }
        }
        cc.normalize();
        Ok(self.store_class(cc))
    }
    fn escape(&mut self, class: bool) -> Result<Item> {
        use CharClassBuiltin::*;
        let cp = self.take()?;
        let Some(c) = char::from_u32(cp) else {
            return if self.unicode { Err(error("Invalid escape")) } else { Ok(Item::Char(cp)) };
        };
        let builtin = match c { 'd'=>Some(Digit),'D'=>Some(NotDigit),'s'=>Some(Space),'S'=>Some(NotSpace),
            'w'=>Some(Word),'W'=>Some(NotWord),_=>None };
        if let Some(b) = builtin { return Ok(Item::Builtin(b)); }
        let after = self.at;
        let value = match c {
            'b'=>8,'t'=>9,'n'=>10,'v'=>11,'f'=>12,'r'=>13,
            'p'|'P' if self.unicode || (self.peek()==Some('{') &&
                self.input.get(self.at + 1).and_then(|&cp| char::from_u32(cp)).is_some_and(|c| c.is_ascii_alphabetic())) => {
                if !self.unicode { return Err(error("Unicode property escape requires u flag")); }
                self.expect('{')?;
                let mut name = String::new();
                while self.peek().is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c,'_'|'=')) {
                    name.push(self.peek().unwrap()); self.at += 1;
                }
                self.expect('}')?;
                if let Some(strings) = emoji::StringProp::parse(&name).filter(|_| self.sets) {
                    if c == 'P' { return Err(error("A property of strings cannot be negated")); }
                    return Ok(Item::Strings(strings));
                }
                return Ok(Item::Prop(UnicodeProp::parse(&name).ok_or_else(|| error("Unknown Unicode property"))?, c=='P'));
            }
            'k' if !class && (self.unicode || !self.names.is_empty()) => {
                self.expect('<')?;
                let name = self.name()?;
                let slot = self.names.iter().position(|(n,_)| *n == name).ok_or_else(|| error("Unknown capture group"))?;
                return Ok(Item::Named(slot));
            }
            '0'..='9' => {
                self.at -= 1;
                if !class && c != '0' {
                    let n = self.decimal().unwrap();
                    if n <= self.total as u32 { return Ok(Item::Ref(n as u16)); }
                }
                self.at = after;
                if self.unicode {
                    if c != '0' || self.peek().is_some_and(|d| d.is_ascii_digit()) { return Err(error("Invalid decimal escape")); }
                    0
                } else if let Some(mut n) = c.to_digit(8) {
                    for _ in 0..if n < 4 { 2 } else { 1 } {
                        let Some(d) = self.peek().and_then(|c| c.to_digit(8)) else { break };
                        n = n*8+d; self.at += 1;
                    }
                    n
                } else { cp }
            }
            'x'|'u' => {
                let n = if c=='x' { self.hex(2) } else { self.unicode_escape(self.unicode) };
                match n { Some(n)=>n, None if !self.unicode => { self.at = after; cp }, _=>return Err(error("Invalid hexadecimal escape")) }
            }
            'c' => match self.peek() {
                Some(d) if d.is_ascii_alphabetic() || (class && !self.unicode && (d=='_' || d.is_ascii_digit())) => {
                    self.at += 1; d as u32 % 32
                }
                _ if !self.unicode => { self.at -= 1; 92 }
                _ => return Err(error("Invalid control escape")),
            },
            _ if !self.unicode || "^$\\.*+?()[]{}|/".contains(c) || (class && c=='-') => cp,
            _ => return Err(error("Invalid identity escape")),
        };
        Ok(Item::Char(value))
    }
}

fn pair(hi: u32, lo: u32) -> u32 { 0x10000 + ((hi-0xd800)<<10) + lo-0xdc00 }

struct Emitter {
    ops: Vec<ReOp>, literals: Vec<u8>, cost: usize,
    flags: RegExpFlags, used: u16, peak: u16,
}
impl Emitter {
    fn pc(&self) -> u32 { self.ops.len() as u32 }
    fn emit(&mut self, op: ReOp) -> Result<usize> {
        // Account for every character even when emitted in a single instruction.
        self.cost += match op { ReOp::LitAscii { len,.. } => len as usize, _ => 1 };
        if self.cost > MAX_REGEX_OPS { return Err(error("Regular expression program too large")); }
        self.ops.push(op);
        Ok(self.ops.len()-1)
    }
    fn reg(&mut self) -> Result<u16> {
        if self.used >= MAX_REGEX_REGISTERS { return Err(error("Too many regular expression registers")); }
        self.used += 1;
        self.peak = self.peak.max(self.used);
        Ok(self.used-1)
    }
    fn node(&mut self, node: &Node, backward: bool) -> Result<()> {
        use ReOp::*;
        let multiline = self.flags.has(RegExpFlags::MULTILINE);
        let icase = self.flags.has(RegExpFlags::IGNORE_CASE);
        let op = match node {
            Node::Modifiers { add, remove, body } => {
                let outer = self.flags;
                self.flags = RegExpFlags((outer.0 | add) & !remove);
                let emitted = self.node(body, backward);
                self.flags = outer;
                return emitted;
            }
            Node::Seq(nodes) => {
                let mut rest = &nodes[..];
                while !rest.is_empty() {
                    let term = |i| &rest[if backward { rest.len()-1-i } else { i }];
                    let len = (0..rest.len()).take_while(|&i| matches!(term(i), Node::Char(0..=127))).count();
                    if len >= 2 {
                        let off = self.literals.len() as u32;
                        let n = u16::try_from(len).map_err(|_| error("Regular expression program too large"))?;
                        self.emit(LitAscii { off, len:n, backward, icase })?;
                        let run = if backward { &rest[rest.len()-len..] } else { &rest[..len] };
                        self.literals.extend(run.iter().map(|n| {
                            let Node::Char(c) = n else { unreachable!() };
                            *c as u8
                        }));
                    } else { self.node(term(0),backward)?; }
                    let n = len.max(1);
                    rest = if backward { &rest[..rest.len()-n] } else { &rest[n..] };
                }
                return Ok(());
            }
            Node::Alt(nodes) => {
                let mut ends = Vec::new();
                for (i,n) in nodes.iter().enumerate() {
                    if i+1 == nodes.len() { self.node(n,backward)?; break; }
                    let at = self.emit(Fail)?;
                    self.node(n,backward)?;
                    ends.push(self.emit(Fail)?);
                    self.ops[at] = Split { first: at as u32+1, second: self.pc() };
                }
                for at in ends { self.ops[at] = Jump(self.pc()); }
                return Ok(());
            }
            Node::Char(ch) => Char { ch:*ch, backward, icase },
            Node::Dot => Any { dot_all:self.flags.has(RegExpFlags::DOT_ALL), backward },
            Node::Ref(i) => BackRef { group:*i, backward, icase },
            Node::Class(idx) => Class { idx:*idx, backward, icase },
            Node::Strings(idx) => Strings { idx:*idx, backward, icase },
            Node::Anchor('^') => LineStart { multiline }, Node::Anchor('$') => LineEnd { multiline },
            Node::Anchor(c) => WordBoundary { negated:*c=='B', icase },
            Node::Group(i,n) => {
                self.emit(if backward { SaveEnd(*i) } else { SaveStart(*i) })?;
                self.node(n,backward)?;
                if backward { SaveStart(*i) } else { SaveEnd(*i) }
            }
            Node::Assert { positive, behind, body } => {
                let at = self.emit(Fail)?;
                self.node(body,*behind)?;
                self.emit(AssertEnd)?;
                self.ops[at] = Assert { positive:*positive, target:at as u32+1, end_pc:self.pc() };
                return Ok(());
            }
            Node::Repeat { body, min, max, lazy, caps } => {
                // A nonempty optional body can run at most once. Enclosing
                // iterations clear its captures and a failed branch undoes
                // its writes. No loop counter or progress check is needed.
                if *min == 0 && *max == Some(1) && !body.single() && body.consumes() {
                    let at = self.emit(Fail)?;
                    let start = self.pc();
                    self.node(body,backward)?;
                    let end = self.pc();
                    self.ops[at] = if *lazy { Split { first:end, second:start } } else { Split { first:start, second:end } };
                    return Ok(());
                }
                let saved = self.used;
                let counter = self.reg()?;
                let position = self.reg()?;
                let clear = |e: &mut Self| -> Result<()> {
                    if caps.0 <= caps.1 { e.emit(ClearCaps { start:caps.0, end:caps.1 })?; }
                    Ok(())
                };
                // A greedy repeat of one character keeps a single backtrack
                // entry for the whole run instead of one per character.
                let greedy = !*lazy && *max != Some(*min);
                let capture = match body.term() {
                    Node::Group(g,inner) if !backward && greedy && *caps == (*g,*g) && inner.single() => Some((*g,inner)),
                    _ => None,
                };
                if let Some((group,inner)) = capture {
                    self.emit(RunCapture { reg:position, group, min:*min, max:max.unwrap_or(u32::MAX) })?;
                    self.node(inner,false)?;
                } else if body.single() && greedy {
                    self.emit(Run { reg: position, min: *min, max: max.unwrap_or(u32::MAX) })?;
                    self.node(body, backward)?;
                } else if *min > 0 && *max != Some(*min) {
                    self.emit(LoopInit { reg: counter, count: 0 })?;
                    let head = self.pc();
                    self.emit(SavePos(position))?;
                    clear(self)?;
                    self.node(body, backward)?;
                    self.emit(LoopInc(counter))?;
                    self.emit(JumpIfLt { reg: counter, limit: *min, target: head })?;
                    self.emit(CheckAdvanceIfGt { pos_reg: position, count_reg: counter, min: *min })?;
                    if let Some(limit) = *max {
                        self.emit(JumpIfGe { reg: counter, limit, target: self.pc()+2 })?;
                    }
                    let end = self.pc()+1;
                    self.emit(if *lazy { Split { first: end, second: head } } else { Split { first: head, second: end } })?;
                } else if *min > 0 {
                    self.emit(LoopInit { reg:counter, count:*min })?;
                    let target = self.pc();
                    clear(self)?;
                    self.node(body,backward)?;
                    self.emit(LoopDecJump { reg:counter,target })?;
                } else if *max != Some(*min) {
                    if let Some(max) = max { self.emit(LoopInit { reg:counter, count:max-min })?; }
                    let split = self.emit(Fail)?;
                    self.emit(SavePos(position))?;
                    clear(self)?;
                    self.node(body,backward)?;
                    self.emit(CheckAdvance(position))?;
                    self.emit(if max.is_some() { LoopDecJump { reg:counter, target:split as u32 } } else { Jump(split as u32) })?;
                    let (body,end) = (split as u32+1,self.pc());
                    self.ops[split] = if *lazy { Split { first:end,second:body } } else { Split { first:body,second:end } };
                }
                self.used = saved;
                return Ok(());
            }
        };
        self.emit(op)?;
        Ok(())
    }
}

/// What a suffix can do before it consumes a character. A forward greedy
/// run need not give a character back if no suffix can start on that
/// character, or if the suffix already succeeds at the greedy end.
#[derive(Clone, Copy)]
enum Follow {
    Unknown, Accept, Ascii([u64; 2]), Builtin(CharClassBuiltin, bool),
}

fn promote_runs(ops: &mut [ReOp], bits: &[[u64;2]], classes: &[CharClass]) {
    use ReOp::*;
    use Follow::*;
    use CharClassBuiltin::*;
    if !ops.iter().any(|op| matches!(op, Run { .. })) { return; }
    let builtin = |idx: u32| {
        let c = &classes[idx as usize];
        if !c.negated && c.set_op == ClassSetOp::Union && c.props.is_empty()
            && c.ranges.is_empty() && c.nested.is_empty() && c.strings.is_empty() {
            if let [b] = c.builtins[..] { return Some(b); }
        }
        None
    };
    let mut follow = vec![Unknown; ops.len()];
    for pc in (0..ops.len()).rev() {
        follow[pc] = match ops[pc] {
            Match | AssertEnd => Accept,
            LineEnd { multiline:false } => Ascii([0;2]),
            SaveStart(_) | SaveEnd(_) | SavePos(_) | ClearCaps { .. } => follow[pc+1],
            Jump(t) => follow[t as usize],
            Split { first,second } => match (follow[first as usize],follow[second as usize]) {
                (Accept,_) | (_,Accept) => Accept,
                (Ascii(a),Ascii(b)) => Ascii([a[0]|b[0],a[1]|b[1]]),
                _ => Unknown,
            },
            Char { ch:0..=127, backward:false, icase:false }
            | LitAscii { backward:false, icase:false, .. } => Ascii(bits[pc]),
            Class { idx, backward:false, icase } => builtin(idx).map_or(Unknown,|b| Builtin(b,icase)),
            Run { min,max,.. } => {
                let body = ops[pc+1];
                let forward = matches!(body, Char { backward:false,.. } | Any { backward:false,.. } | Class { backward:false,.. });
                let disjoint = match follow[pc+2] {
                    Accept => true,
                    Ascii(next) => bits[pc+1][0] & next[0] == 0 && bits[pc+1][1] & next[1] == 0,
                    Builtin(next,fold) => matches!(body, Class { idx,icase,.. } if icase == fold &&
                        matches!((builtin(idx),next), (Some(Digit),NotDigit) | (Some(NotDigit),Digit)
                            | (Some(Word),NotWord) | (Some(NotWord),Word)
                            | (Some(Space),NotSpace) | (Some(NotSpace),Space))),
                    Unknown => false,
                };
                if forward && disjoint { ops[pc] = RunPossessive { min,max }; }
                if min == 0 && matches!(follow[pc+2], Accept) { Accept } else { Unknown }
            }
            _ => Unknown,
        };
    }
}

fn escaped_source(pattern: &str) -> Rc<str> {
    if pattern.is_empty() { return "(?:)".into(); }
    let mut out = String::new();
    let (mut class, mut escaped) = (false,false);
    for c in pattern.chars() {
        let line = match c { '\n'=>Some("n"),'\r'=>Some("r"),'\u{2028}'=>Some("u2028"),'\u{2029}'=>Some("u2029"),_=>None };
        if let Some(s) = line {
            if !escaped { out.push('\\'); }
            out.push_str(s);
        } else {
            if !escaped {
                if c=='/' && !class { out.push('\\'); }
                if c=='[' { class=true; } else if c==']' { class=false; }
            }
            out.push(c);
        }
        escaped = !escaped && c=='\\';
    }
    out.into()
}

fn escaped_source_utf16(pattern: &[u16]) -> Rc<[u16]> {
    if pattern.is_empty() { return Rc::from([b'(' as u16, b'?' as u16, b':' as u16, b')' as u16]); }
    let mut out = Vec::with_capacity(pattern.len());
    let (mut class, mut escaped) = (false, false);
    for &u in pattern {
        let line: Option<&str> = match u { 0x0A => Some("n"), 0x0D => Some("r"), 0x2028 => Some("u2028"), 0x2029 => Some("u2029"), _ => None };
        if let Some(s) = line {
            if !escaped { out.push(b'\\' as u16); }
            out.extend(s.bytes().map(u16::from));
        } else {
            if !escaped {
                if u == b'/' as u16 && !class { out.push(b'\\' as u16); }
                if u == b'[' as u16 { class = true; } else if u == b']' as u16 { class = false; }
            }
            out.push(u);
        }
        escaped = !escaped && u == b'\\' as u16;
    }
    Rc::from(out)
}

pub fn compile(pattern: &str, flags: &str) -> Result<Rc<CompiledRegExp>> {
    compile_with_flags(pattern, RegExpFlags::parse(flags)?)
}
pub(crate) fn compile_js(pattern: crate::wtf16::JsStr<'_>, flags: &str) -> Result<Rc<CompiledRegExp>> {
    match pattern {
        crate::wtf16::JsStr::Utf8(s) => compile(s, flags),
        crate::wtf16::JsStr::Utf16(u) => {
            let flags = RegExpFlags::parse(flags)?;
            if u.len() > MAX_REGEX_PATTERN_LEN { return Err(error("Regular expression pattern too long")); }
            let input = if flags.unicode_mode() { pattern.code_points() } else { u.iter().copied().map(u32::from).collect() };
            let lossy = String::from_utf16_lossy(u);
            compile_input(&lossy, Some(Rc::from(u)), input, flags)
        }
    }
}
pub fn compile_with_flags(pattern: &str, flags: RegExpFlags) -> Result<Rc<CompiledRegExp>> {
    if pattern.len() > MAX_REGEX_PATTERN_LEN { return Err(error("Regular expression pattern too long")); }
    let unicode = flags.unicode_mode();
    let input = if unicode { pattern.chars().map(u32::from).collect() } else { pattern.encode_utf16().map(u32::from).collect() };
    compile_input(pattern, None, input, flags)
}
fn compile_input(pattern: &str, pattern_utf16: Option<Rc<[u16]>>, input: Vec<u32>, flags: RegExpFlags) -> Result<Rc<CompiledRegExp>> {
    let unicode = flags.unicode_mode();
    let sets = flags.has(RegExpFlags::UNICODE_SETS);
    let mut p = Parser { input, at:0, unicode, sets, dot_all:flags.has(RegExpFlags::DOT_ALL),
        total:0, seen:0, names:Vec::new(), classes:Vec::new() };
    p.count_groups()?;
    let tree = p.disjunction(0)?;
    if p.at != p.input.len() { return Err(error("Unmatched parenthesis")); }
    let mut e = Emitter { ops:Vec::new(), literals:Vec::new(), cost:0, flags, used:0, peak:0 };
    e.node(&tree,false)?;
    e.emit(ReOp::Match)?;
    let escaped_source_utf16 = pattern_utf16.as_deref().map(escaped_source_utf16);
    let lit_pool = e.literals.into_boxed_slice();
    let op_ascii = scan::compute_op_ascii(&e.ops, &p.classes, unicode, &lit_pool);
    promote_runs(&mut e.ops, &op_ascii, &p.classes);
    let start_hint = scan::compute_start_hint(&e.ops, &op_ascii, &lit_pool);
    let (literal,anchored_start,end_anchor_max_len) = scan::required_literal(&tree, flags);
    // Without loops the preferred path visits each instruction at most
    // once. Even with choices and undo entries it must fit the stack.
    const { assert!(2 * MAX_REGEX_OPS <= MAX_REGEX_BACKTRACK_STACK); }
    let try_first = p.total > 0 && e.ops.iter().any(|op| matches!(op, ReOp::Split { .. }))
        && e.ops.iter().enumerate().all(|(pc,op)| match *op {
            ReOp::Split { first,second } => first as usize > pc && second as usize > pc,
            ReOp::Jump(target) => target as usize > pc,
            ReOp::Match | ReOp::Char { backward:false,.. } | ReOp::Any { backward:false,.. }
            | ReOp::Class { backward:false,.. } | ReOp::LitAscii { backward:false,.. } | ReOp::Run { .. } | ReOp::RunPossessive { .. }
            | ReOp::SaveStart(_) | ReOp::SaveEnd(_) | ReOp::LineStart { .. } | ReOp::LineEnd { .. }
            | ReOp::WordBoundary { .. } => true,
            _ => false,
        });
    let mut re = CompiledRegExp { pattern:pattern.into(), escaped_source:escaped_source(pattern), flags,
        flags_str:flags.to_canonical_string().into(), pattern_utf16, escaped_source_utf16,
        capture_count:p.total, named_groups:p.names, register_count:e.peak, ops:e.ops, classes:p.classes,
        op_ascii, lit_pool, start_hint, literal, anchored_start, end_anchor_max_len, try_first, fast:scan::FastMatcher::default() };
    if re.capture_count == 0 { re.fast = scan::FastMatcher::compile(&re); }
    Ok(Rc::new(re))
}
