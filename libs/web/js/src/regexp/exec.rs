//! Directional RegExp interpreter. Positions, including backtrack checkpoints,
//! are UTF-16 offsets. The undo log is shared across nested assertions.
use super::{pair, CharClass, CharClassBuiltin, ClassSetOp, CompiledRegExp, ReOp, RegExpFlags as F, MAX_REGEX_BACKTRACK_STACK};
use std::borrow::Cow;
use std::sync::OnceLock;

#[derive(Clone, Debug)]
pub struct MatchResult { pub captures: Vec<Option<(usize, usize)>> }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecError { BudgetExceeded }
type Result<T> = std::result::Result<T, ExecError>;

pub(crate) enum Input<'a> { Ascii(&'a str), Utf16(Cow<'a, [u16]>) }
impl<'a> Input<'a> {
    pub(crate) fn new(s: &'a str) -> Self {
        if s.is_ascii() { Self::Ascii(s) } else { Self::Utf16(Cow::Owned(s.encode_utf16().collect())) }
    }
    pub(crate) fn from_utf8_hint(s: &'a str, is_ascii: bool) -> Self {
        if is_ascii { Self::Ascii(s) } else { Self::Utf16(Cow::Owned(s.encode_utf16().collect())) }
    }
    pub(crate) fn from_utf16(u: &'a [u16]) -> Self { Self::Utf16(Cow::Borrowed(u)) }
    pub(crate) fn len(&self) -> usize { match self { Self::Ascii(s) => s.len(), Self::Utf16(u) => u.len() } }
    pub(super) fn unit(&self, i: usize) -> Option<u32> {
        match self { Self::Ascii(s) => s.as_bytes().get(i).copied().map(u32::from), Self::Utf16(u) => u.get(i).copied().map(u32::from) }
    }
    #[inline]
    pub(crate) fn ascii_value(vm: &mut crate::vm::Vm, piece: &str) -> crate::value::JsValue {
        use crate::js_string::JsString;
        use crate::value::{JsValue, StrId};
        let text = piece.as_bytes();
        let hash = match *text {
            [] => return JsValue::from_str_id(vm.empty_str),
            [b] => return vm.ascii_char_val(b),
            [head, .., tail] => usize::from(head) * 7 + usize::from(tail) + text.len(),
        };
        // Repeated fields and tokens share immutable strings. Slots are weak:
        // after a sweep even a recycled id is usable only on full byte equality.
        let slots = &mut vm.regexp_scratch.piece_slots;
        let index = hash % slots.len();
        let same = match vm.heap.strings.get(slots[index]) {
            Some(JsString::Inline { byte_len, bytes, .. }) => text == &bytes[..*byte_len as usize],
            Some(JsString::Flat { text: s, .. }) => text == s.as_bytes(),
            _ => false,
        };
        if same { return JsValue::from_str_id(StrId(slots[index])); }
        let id = vm.heap.alloc_str_meta(piece, piece.len() as u32, true);
        slots[index] = id.0;
        JsValue::from_str_id(id)
    }
    pub(crate) fn slice_value(&self, vm: &mut crate::vm::Vm, start: usize, end: usize) -> crate::error::JsResult<crate::value::JsValue> {
        match self {
            Self::Ascii(s) => {
                let piece = &s[start..end];
                vm.check_string_len(piece.len())?;
                Ok(Self::ascii_value(vm,piece))
            }
            Self::Utf16(u) => { let s = &u[start..end]; vm.check_string_len(s.len().saturating_mul(2))?; Ok(vm.new_string_utf16(s)) }
        }
    }
    pub(crate) fn push_slice(&self, vm: &mut crate::vm::Vm, start: usize, end: usize, out: &mut crate::wtf16::Utf16Builder) -> crate::error::JsResult<()> {
        match self {
            Self::Ascii(s) => { let p = &s[start..end]; vm.check_string_len(out.approx_bytes().saturating_add(p.len()))?; out.push_str(p); }
            Self::Utf16(u) => { let s = &u[start..end]; vm.check_string_len(out.approx_bytes().saturating_add(s.len().saturating_mul(2)))?; out.push_js_str(crate::wtf16::JsStr::Utf16(s)); }
        }
        Ok(())
    }
    pub(crate) fn read(&self, pos: usize, backward: bool, unicode: bool) -> Option<(u32,usize)> {
        if let Self::Ascii(s) = self {
            let b = s.as_bytes();
            return if backward { let at = pos.checked_sub(1)?; Some((*b.get(at)? as u32, at)) }
            else { Some((*b.get(pos)? as u32, pos + 1)) };
        }
        if backward {
            let at = pos.checked_sub(1)?;
            let lo = self.unit(at)?;
            if unicode && (0xdc00..=0xdfff).contains(&lo) && at > 0 {
                if let Some(hi @ 0xd800..=0xdbff) = self.unit(at-1) { return Some((pair(hi,lo),at-1)); }
            }
            Some((lo,at))
        } else {
            let hi = self.unit(pos)?;
            if unicode && (0xd800..=0xdbff).contains(&hi) {
                if let Some(lo @ 0xdc00..=0xdfff) = self.unit(pos+1) { return Some((pair(hi,lo),pos+2)); }
            }
            Some((hi,pos+1))
        }
    }
    pub(crate) fn advance(&self, pos: usize, unicode: bool) -> usize {
        self.read(pos,false,unicode).map_or_else(|| pos.saturating_add(1),|(_,next)| next)
    }
}
pub fn advance_string_index(input: &str, index_u16: usize, unicode: bool) -> usize {
    if !unicode { return index_u16.saturating_add(1); }
    Input::new(input).advance(index_u16,true)
}

fn line(cp: u32) -> bool { matches!(cp, 10|13|0x2028|0x2029) }
fn ascii_word(cp: u32) -> bool { matches!(cp, 48..=57|65..=90|95|97..=122) }

fn equivalents(cp: u32, unicode: bool) -> &'static [u32] {
    use std::collections::HashMap;
    type Groups = (HashMap<u32,usize>,Vec<Vec<u32>>);
    static CASE: [OnceLock<Groups>;2] = [OnceLock::new(), OnceLock::new()];
    let (keys,groups) = CASE[unicode as usize].get_or_init(|| {
        let mut keys = HashMap::new();
        let mut groups = Vec::new();
        let mut iter = numbers(if unicode { SIMPLE_FOLD } else { LEGACY_FOLD });
        while let Some(len) = iter.next() {
            let mut group = Vec::with_capacity(len as usize);
            let mut cp = 0;
            for delta in (&mut iter).take(len as usize) {
                cp += delta;
                keys.insert(cp,groups.len());
                group.push(cp);
            }
            groups.push(group);
        }
        (keys,groups)
    });
    keys.get(&cp).map_or(&[], |&i| groups[i].as_slice())
}
fn word(cp: u32, ignore: bool, unicode: bool) -> bool {
    ascii_word(cp) || (unicode && ignore && (cp == 0x17f || cp == 0x212a))
}
pub(crate) fn equal(a: u32, b: u32, ignore: bool, unicode: bool) -> bool {
    if a==b { return true; }
    if !ignore { return false; }
    if a<128 && b<128 { return (a as u8).eq_ignore_ascii_case(&(b as u8)); }
    equivalents(a,unicode).contains(&b)
}
impl CharClass {
    /// Whether the class matches `cp`; `classes` holds the classes a `v`
    /// flag class nests.
    pub(crate) fn accepts(&self, cp: u32, classes: &[CharClass], ignore: bool, unicode: bool) -> bool {
        let nested = |i: &u32| classes[*i as usize].accepts(cp, classes, ignore, unicode);
        let matched = match self.set_op {
            ClassSetOp::Union => self.own(cp, ignore, unicode) || self.nested.iter().any(nested),
            ClassSetOp::Intersect => self.nested.iter().all(nested),
            ClassSetOp::Subtract => self.nested.split_first().is_some_and(|(first, rest)| nested(first) && !rest.iter().any(nested)),
        };
        matched != self.negated
    }
    /// The class's own ranges, escapes and properties, before negation.
    fn own(&self, cp: u32, ignore: bool, unicode: bool) -> bool {
        use CharClassBuiltin::*;
        let raw = |c| {
            let idx = self.ranges.partition_point(|&(_,hi)| hi < c);
            self.ranges.get(idx).is_some_and(|&(lo,_)| lo <= c)
                || self.props.iter().any(|&(prop,negated)| prop.contains(c) != negated)
        };
        let matched = raw(cp) || self.builtins.iter().any(|b| match b {
            Digit|NotDigit => matches!(cp,48..=57) != (*b==NotDigit),
            Word|NotWord => word(cp,ignore,unicode) != (*b==NotWord),
            Space|NotSpace => char::from_u32(cp).is_some_and(crate::value::is_js_whitespace) != (*b==NotSpace),
        }) || (ignore && equivalents(cp,unicode).iter().copied().any(raw));
        matched
    }
}

/// Positions fit below UNSET, and the backtrack stack bounds every undo mark.
pub(crate) struct Choice { pc: u32, pos: u32, undo: u32, run: bool }
const _: () = assert!(std::mem::size_of::<Choice>() == 16);
const UNSET: u32 = u32::MAX;

/// Keep the last success across a failed global search. The full match,
/// $1 through $9 and lastParen are contiguous for the legacy statics.
#[derive(Default)]
pub(crate) struct Captures {
    legacy: [Option<(u32,u32)>; 11],
    middle: Vec<Option<(u32,u32)>>,
    len: usize,
}
impl Captures {
    pub(crate) fn len(&self) -> usize { self.len }
    pub(crate) fn legacy(&self) -> &[Option<(u32,u32)>] { &self.legacy[..self.len.min(11)] }

    #[inline]
    pub(crate) fn get(&self, i: usize) -> Option<(usize,usize)> {
        debug_assert!(i < self.len);
        let span = if i < 10 { self.legacy[i] }
            else if i+1 == self.len { self.legacy[10] }
            else { self.middle[i-10] };
        span.map(|(lo,hi)| (lo as usize,hi as usize))
    }

    #[inline]
    fn save(&mut self, start: usize, end: usize, slots: &[u32]) {
        self.legacy[0] = Some((start as u32,end as u32));
        self.len = 1 + slots.len()/2;
        if slots.is_empty() { return; }
        let mut spans = slots.chunks_exact(2).map(|s| (s[0]!=UNSET && s[1]!=UNSET).then_some((s[0],s[1])));
        if self.len > 10 { self.legacy[10] = spans.next_back().unwrap(); }
        for (dst,span) in self.legacy[1..10].iter_mut().zip(&mut spans) { *dst = span; }
        if self.len > 11 {
            self.middle.clear();
            self.middle.extend(spans);
        }
    }
}

#[derive(Default)]
pub(crate) struct RegExpScratch {
    slots: Vec<u32>, undo: Vec<(u32,u32)>, choices: Vec<Choice>,
    piece_slots: [u32; 32],
    pub(crate) proto_cache: Option<crate::builtins::regexp::RegExpProtoCache>,
    pub(crate) out_ascii: String,
    pub(crate) captures: Captures,
    ends: Vec<usize>,
}
struct Machine<'a,'s,'m> {
    re: &'a CompiledRegExp, input: &'a Input<'s>, fuel: u64,
    slots: &'m mut [u32], undo: &'m mut Vec<(u32,u32)>, choices: &'m mut Vec<Choice>,
    ends: &'m mut Vec<usize>,
    unicode: bool, registers: usize, retry: usize,
}
impl Machine<'_,'_,'_> {
    #[inline]
    fn tick(&mut self) -> Result<()> {
        self.fuel = self.fuel.checked_sub(1).ok_or(ExecError::BudgetExceeded)?;
        Ok(())
    }
    fn room(&self) -> Result<()> {
        if self.undo.len() + self.choices.len() >= MAX_REGEX_BACKTRACK_STACK { Err(ExecError::BudgetExceeded) } else { Ok(()) }
    }
    fn write(&mut self, slot: usize, val: u32, nested: bool) -> Result<()> {
        // A loop's first store must charge the same undo work regardless
        // of the previous match's scratch contents.
        if slot >= self.registers || self.slots[slot] != val {
            if nested || !self.choices.is_empty() {
                self.room()?;
                self.undo.push((slot as u32,self.slots[slot]));
            }
            self.slots[slot] = val;
        }
        Ok(())
    }
    fn restore(&mut self, mark: usize) -> Result<()> {
        while self.undo.len() > mark {
            self.tick()?;
            let (slot,old) = self.undo.pop().unwrap();
            self.slots[slot as usize] = old;
        }
        Ok(())
    }
    fn backref(&mut self, group: u16, pos: usize, backward: bool, icase: bool) -> Result<Option<usize>> {
        let slot = 2*group as usize;
        let (lo,hi) = (self.slots[slot],self.slots[slot+1]);
        if lo==UNSET || hi==UNSET { return Ok(Some(pos)); }
        let (lo,hi) = (lo as usize,hi as usize);
        let mut at = if backward { hi } else { lo };
        let end = if backward { lo } else { hi };
        let mut cursor = pos;
        while at != end {
            self.tick()?;
            let Some((a,next)) = self.input.read(at,backward,self.unicode) else { return Ok(None) };
            let Some((b,p)) = self.input.read(cursor,backward,self.unicode) else { return Ok(None) };
            if !equal(a,b,icase,self.unicode) { return Ok(None); }
            at = next;
            cursor = p;
        }
        Ok(Some(cursor))
    }
    fn capture_last(&mut self, group: u16, pos: usize, empty: bool, nested: bool) -> Result<()> {
        let slot = 2*group as usize;
        let (lo,hi) = if empty { (UNSET,UNSET) } else {
            let prev = if self.unicode && matches!(self.input,Input::Utf16(_)) { self.input.read(pos,true,true).unwrap().1 } else { pos-1 };
            (prev as u32,pos as u32)
        };
        self.write(slot,lo,nested)?;
        self.write(slot+1,hi,nested)
    }

    /// On ASCII the input bytes and precomputed acceptance bits suffice, even
    /// in Unicode mode. FIRST follows the preferred path without saving choices.
    fn run<const ASCII: bool, const FIRST: bool>(&mut self, bytes: &[u8], mut pc: u32, mut pos: usize, nested: bool) -> Result<Option<usize>> {
        use ReOp::*;
        let choices = self.choices.len();
        let undo = self.undo.len();
        loop {
            self.tick()?;
            let op = self.re.ops[pc as usize];
            pc += 1;
            let ok = match op {
                Match|AssertEnd => {
                    if !FIRST { self.choices.truncate(choices); }
                    return Ok(Some(pos));
                }
                Fail => false,
                Char { backward,.. } | Any { backward,.. } | Class { backward,.. } => {
                    if ASCII {
                        let at = if !FIRST && backward { pos.wrapping_sub(1) } else { pos };
                        bytes.get(at).is_some_and(|&b| {
                            if !super::scan::has_bit(&self.re.op_ascii[pc as usize-1],b) { return false; }
                            pos = if !FIRST && backward { at } else { pos+1 };
                            true
                        })
                    } else { self.single(pc-1,pos).is_some_and(|next| { pos = next; true }) }
                }
                LitAscii { off,len,backward,icase } => {
                    let len = len as usize;
                    let lit = &self.re.lit_pool[off as usize..off as usize+len];
                    let at = if !FIRST && backward { pos.wrapping_sub(len) } else { pos };
                    if ASCII && self.fuel >= (len-1) as u64 && bytes.get(at..).and_then(|s| s.get(..len))
                        .is_some_and(|s| if icase { s.eq_ignore_ascii_case(lit) } else { s == lit }) {
                        self.fuel -= (len-1) as u64;
                        pos = if !FIRST && backward { at } else { pos+len };
                        true
                    } else if FIRST { return Ok(None); }
                    else {
                        // Charge only through the mismatch, in execution order.
                        let mut matched = true;
                        for i in 0..len {
                            if i > 0 { self.tick()?; }
                            let want = lit[if !FIRST && backward { len-1-i } else { i }];
                            let Some((c,next)) = self.input.read(pos,backward,self.unicode) else { matched = false; break };
                            if !equal(c,want as u32,icase,self.unicode) { matched = false; break; }
                            pos = next;
                        }
                        matched
                    }
                }
                Strings { .. } | RunCapture { .. } if FIRST => return Ok(None),
                Strings { idx,backward,icase } => {
                    // The longest string goes first; each shorter one is a
                    // choice that resumes after this instruction.
                    self.string_ends(idx,pos,backward,icase)?;
                    let ends = &self.ends;
                    for &end in ends.iter().skip(1).rev() {
                        self.room()?;
                        self.choices.push(Choice { pc,run:false,pos:end as u32,undo:self.undo.len() as u32 });
                    }
                    ends.first().is_some_and(|&end| { pos = end; true })
                }
                Run { min,max,.. } | RunPossessive { min,max } | RunCapture { min,max,.. } => {
                    let at = pc;
                    let body = self.re.ops[at as usize];
                    pc += 1;
                    let (mut count,mut floor) = (0,pos);
                    if ASCII {
                        let (c, f, p) = self.ascii_run::<FIRST>(bytes, at, pos, min, max)?;
                        count = c; floor = f; pos = p;
                    } else if let Some((c, f, p)) = super::scan::try_run_single_prop(self.re, body, self.input, self.unicode, pos, min, max, &mut self.fuel)? {
                        count = c; floor = f; pos = p;
                    } else {
                        while count < max { self.tick()?; let Some(next) = self.single(at,pos) else { break }; pos = next; count += 1; if count == min { floor = pos; } }
                    }
                    if FIRST {
                        if count < min { return Ok(None); }
                        continue;
                    }
                    // Later starts have a subset of the same ends unless
                    // the suffix can observe an empty capture instead.
                    if pc == 2 && max == u32::MAX && !matches!(op,RunCapture { min:0,.. }) { self.retry = pos; }
                    if count >= min {
                        if let Run { reg,.. } | RunCapture { reg,.. } = op {
                            if pos != floor {
                                self.write(self.registers+reg as usize,floor as u32,nested)?;
                                self.room()?;
                                let next = self.give_back(body,pos,floor);
                                self.choices.push(Choice { pc,run:true,pos:next as u32,undo:self.undo.len() as u32 });
                            }
                        }
                        if let RunCapture { group,.. } = op {
                            self.capture_last(group,pos,count == 0,nested)?;
                        }
                    }
                    count >= min
                }
                BackRef { .. } | ClearCaps { .. } if FIRST => return Ok(None),
                BackRef { group,backward,icase } => self.backref(group,pos,backward,icase)?.is_some_and(|n| { pos=n; true }),
                LineStart { multiline } if ASCII => pos == 0 || (multiline && matches!(bytes[pos-1],b'\n'|b'\r')),
                LineEnd { multiline } if ASCII => pos == bytes.len() || (multiline && matches!(bytes[pos],b'\n'|b'\r')),
                WordBoundary { negated,.. } if ASCII => {
                    super::scan::word_boundary(bytes,pos) != negated
                }
                LineStart { multiline } => pos==0 || (multiline && self.input.unit(pos-1).is_some_and(line)),
                LineEnd { multiline } => pos==self.input.len() || (multiline && self.input.unit(pos).is_some_and(line)),
                WordBoundary { negated,icase } => {
                    let is_word = |back| self.input.read(pos,back,self.unicode).is_some_and(|(c,_)| word(c,icase,self.unicode));
                    (is_word(true) != is_word(false)) != negated
                }
                SaveStart(i) | SaveEnd(i) => {
                    let slot = 2*i as usize + usize::from(matches!(op,SaveEnd(_)));
                    if FIRST {
                        self.slots[slot] = pos as u32;
                        while let next @ (SaveStart(i) | SaveEnd(i)) = self.re.ops[pc as usize] {
                            self.tick()?;
                            self.slots[2*i as usize + usize::from(matches!(next,SaveEnd(_)))] = pos as u32;
                            pc += 1;
                        }
                    } else { self.write(slot,pos as u32,nested)?; }
                    true
                }
                ClearCaps { start,end } => {
                    for i in 2*start as usize..2*(end as usize+1) { self.tick()?; self.write(i,UNSET,nested)?; }
                    true
                }
                Jump(target) => { pc=target; true }
                Split { first,second } => {
                    let guard = &self.re.op_ascii[pc as usize-1];
                    if *guard != [0;2] {
                        let unit = if ASCII { bytes.get(pos).copied().map(u32::from) } else { self.input.unit(pos) };
                        if !unit.is_some_and(|c| c >= 128 || super::scan::has_bit(guard,c as u8)) {
                            // Charge the failed unit and the retry on either input representation.
                            self.fuel = self.fuel.checked_sub(2).ok_or(ExecError::BudgetExceeded)?;
                            pc = second;
                            continue;
                        }
                    }
                    if !FIRST {
                        self.room()?;
                        self.choices.push(Choice { pc:second,run:false,pos:pos as u32,undo:self.undo.len() as u32 });
                    }
                    pc=first; true
                }
                _ if FIRST => return Ok(None),
                LoopInit { reg,count } => { self.write(self.registers+reg as usize,count,nested)?; true }
                LoopDecJump { reg,target } => {
                    let slot = self.registers+reg as usize;
                    let count = self.slots[slot]-1;
                    self.write(slot,count,nested)?;
                    if count > 0 { pc=target; }
                    true
                }
                LoopInc(reg) => {
                    let slot = self.registers + reg as usize;
                    self.write(slot, self.slots[slot].saturating_add(1), nested)?;
                    true
                }
                JumpIfLt { reg, limit, target } => {
                    if self.slots[self.registers + reg as usize] < limit { pc = target; }
                    true
                }
                JumpIfGe { reg, limit, target } => {
                    if self.slots[self.registers + reg as usize] >= limit { pc = target; }
                    true
                }
                CheckAdvanceIfGt { pos_reg, count_reg, min } =>
                    self.slots[self.registers + count_reg as usize] <= min || pos as u32 != self.slots[self.registers + pos_reg as usize],
                SavePos(i) => { self.write(self.registers+i as usize,pos as u32,nested)?; true }
                CheckAdvance(i) => pos as u32 != self.slots[self.registers+i as usize],
                Assert { positive,target,end_pc } => {
                    let boundary = self.undo.len();
                    let found = self.run::<ASCII,false>(bytes,target,pos,true)?.is_some();
                    if !positive { self.restore(boundary)?; }
                    if !nested && self.choices.is_empty() { self.undo.clear(); }
                    pc=end_pc;
                    found == positive
                }
            };
            if ok { continue; }
            if FIRST { return Ok(None); }
            if self.choices.len() == choices {
                if nested { self.restore(undo)?; }
                return Ok(None);
            }
            self.tick()?;
            let choice = self.choices.pop().unwrap();
            self.restore(choice.undo as usize)?;
            pc=choice.pc;
            pos=choice.pos as usize;
            if choice.run {
                // The run continues one character shorter next time.
                let run = self.re.ops[pc as usize-2];
                let (Run { reg,.. } | RunCapture { reg,.. }) = run else { unreachable!() };
                let floor = self.slots[self.registers+reg as usize] as usize;
                if pos != floor {
                    let next = self.give_back(self.re.ops[pc as usize-1],pos,floor);
                    self.choices.push(Choice { pos:next as u32,..choice });
                }
                if let RunCapture { group,min,.. } = run {
                    self.capture_last(group,pos,min == 0 && pos == floor,nested)?;
                }
            }
        }
    }
    /// Where each multi-character string of class `idx` that matches at
    /// `pos` ends, longest string first. A forward, case-sensitive match
    /// compares only the strings that start with the character at `pos`.
    fn string_ends(&mut self, idx: u32, pos: usize, backward: bool, icase: bool) -> Result<()> {
        let re = self.re;
        let class = &re.classes[idx as usize];
        self.ends.clear();
        let try_string = |m: &mut Self, s: &[u32]| -> Result<()> {
            m.tick()?;
            let mut at = pos;
            for i in 0..s.len() {
                let want = s[if backward { s.len()-1-i } else { i }];
                match m.input.read(at,backward,m.unicode) {
                    Some((cp,next)) if equal(cp,want,icase,m.unicode) => at = next,
                    _ => return Ok(()),
                }
            }
            if !s.is_empty() { m.ends.push(at); }
            Ok(())
        };
        if backward || icase || class.strings.len() < 8 {
            for s in &class.strings { try_string(self,s)?; }
        } else if let Some((first,_)) = self.input.read(pos,false,self.unicode) {
            let by_first = class.by_first.get_or_init(|| {
                let mut map = std::collections::HashMap::<u32,Vec<u32>>::new();
                for (i,s) in class.strings.iter().enumerate() {
                    if let Some(&c) = s.first() { map.entry(c).or_default().push(i as u32); }
                }
                map
            });
            for &i in by_first.get(&first).map_or(&[][..],Vec::as_slice) { try_string(self,&class.strings[i as usize])?; }
        }
        Ok(())
    }
    /// A greedy run of the one-character instruction at `at` over an ASCII
    /// input: its count, floor and end, as the general loop finds them. That
    /// loop spends one step per character and one on the miss that stops it
    /// short of `max`; this charges the same total at once.
    #[inline(always)]
    fn ascii_run<const FORWARD: bool>(&mut self, bytes: &[u8], at: u32, pos: usize, min: u32, max: u32) -> Result<(u32, usize, usize)> {
        use ReOp::*;
        let (Char { backward,.. } | Any { backward,.. } | Class { backward,.. }) = self.re.ops[at as usize] else { unreachable!() };
        let backward = !FORWARD && backward;
        let bits = &self.re.op_ascii[at as usize];
        let take = |avail: usize| avail.min(max as usize).min(self.fuel.min(usize::MAX as u64) as usize);
        let count = if backward {
            let n = take(pos);
            bytes[pos-n..pos].iter().rev().position(|&b| !super::scan::has_bit(bits,b)).unwrap_or(n)
        } else {
            let n = take(bytes.len()-pos);
            let hay = &bytes[pos..pos+n];
            if FORWARD {
                hay.iter().position(|&b| !super::scan::has_bit(bits,b)).unwrap_or(n)
            } else {
                super::scan::run_len(bits,hay)
            }
        } as u32;
        let steps = u64::from(count) + u64::from(count < max);
        self.fuel = self.fuel.checked_sub(steps).ok_or(ExecError::BudgetExceeded)?;
        let step = |n: u32| if backward { pos - n as usize } else { pos + n as usize };
        Ok((count, if min > 0 && count >= min { step(min) } else { pos }, step(count)))
    }
    /// The position after the one-character instruction at `at` matches at `pos`.
    fn single(&self, at: u32, pos: usize) -> Option<usize> {
        use ReOp::*;
        let op = self.re.ops[at as usize];
        let (Char { backward,.. } | Any { backward,.. } | Class { backward,.. }) = op else { unreachable!() };
        let (cp,next) = self.input.read(pos,backward,self.unicode)?;
        let ok = match op {
            _ if cp < 128 => super::scan::has_bit(&self.re.op_ascii[at as usize], cp as u8),
            Char { ch,icase,.. } => equal(cp,ch,icase,self.unicode),
            Any { dot_all,.. } => dot_all || !line(cp),
            Class { idx,icase,.. } => self.re.classes[idx as usize].accepts(cp,&self.re.classes,icase,self.unicode),
            _ => unreachable!(),
        };
        ok.then_some(next)
    }
    /// `pos` with the last character a run of `body` matched given back,
    /// never past `floor`.
    fn give_back(&self, body: ReOp, pos: usize, floor: usize) -> usize {
        use ReOp::*;
        let (Char { backward,.. } | Any { backward,.. } | Class { backward,.. }) = body else { unreachable!() };
        if !self.unicode || matches!(self.input,Input::Ascii(_)) {
            return if backward { pos + 1 } else { pos - 1 };
        }
        let prev = self.input.read(pos,!backward,true).map_or(floor,|(_,p)| p);
        if backward { prev.min(floor) } else { prev.max(floor) }
    }
}

/// Find a possible start, retaining the next required literal between retries.
pub(crate) fn next_start(re: &CompiledRegExp, input: &Input<'_>, mut start: usize, found: &mut Option<usize>) -> Option<usize> {
    if let Some(max) = re.end_anchor_max_len {
        let earliest = input.len().saturating_sub(max);
        if earliest > start { start = align_start(input,earliest,re.flags.unicode_mode()); }
    }
    if re.anchored_start { return (start == 0).then_some(0); }
    if let Some(literal) = &re.literal { start = literal.skip(input, start, found, re.flags.unicode_mode())?; }
    if let Input::Ascii(s) = input {
        let bytes = s.as_bytes();
        loop {
            start = super::scan::find_candidate(&re.start_hint, bytes, start)?;
            let ReOp::WordBoundary { negated, .. } = re.ops[0] else { break };
            if super::scan::word_boundary(bytes,start) != negated { break; }
            start += 1;
        }
    }
    Some(start)
}

#[inline]
fn align_start(input: &Input<'_>, start: usize, unicode: bool) -> usize {
    if unicode && start > 0 && matches!(input.unit(start), Some(0xdc00..=0xdfff))
        && matches!(input.unit(start-1),Some(0xd800..=0xdbff)) { start-1 } else { start }
}

/// A miss leaves the previous captures intact for the legacy match record.
pub(crate) fn exec_from(re: &CompiledRegExp, input: &Input<'_>, mut start: usize, sticky: bool, fuel: &mut u64,
                        scratch: &mut RegExpScratch) -> Result<Option<(usize,usize)>> {
    if start > input.len() { return Ok(None); }
    // JS strings are limited to MAX_STRING_BYTES. Keep the public Rust
    // entry point from narrowing an unrepresentable host offset.
    if input.len() >= UNSET as usize { return Err(ExecError::BudgetExceeded); }
    let unicode = re.flags.unicode_mode();
    let ascii = match input {
        Input::Ascii(s) => {
            let bytes = s.as_bytes();
            if let Some(result) = re.fast.exec(re,bytes,start,sticky,fuel) {
                if let Some((lo,hi)) = result { scratch.captures.save(lo,hi,&[]); }
                return Ok(result);
            }
            Some(bytes)
        }
        Input::Utf16(_) => {
            start = align_start(input,start,unicode);
            None
        }
    };
    let mut found = None;
    if sticky || re.anchored_start {
        if re.anchored_start && start > 0 { return Ok(None); }
        if let Some(bytes) = ascii {
            if !super::scan::matches_at(&re.start_hint,bytes,start) { return Ok(None); }
            if re.anchored_start && re.literal.as_ref().is_some_and(|lit| !lit.matches_prefix(bytes)) { return Ok(None); }
        }
    } else {
        let Some(n) = next_start(re,input,start,&mut found) else { return Ok(None) };
        start = n;
    }
    let registers = 2*(re.capture_count as usize+1);
    let needed = registers + re.register_count as usize;
    if scratch.slots.len() < needed { scratch.slots.resize(needed, UNSET); }
    let mut m = Machine { re, input, fuel:*fuel, registers, unicode,
        retry:0, slots:&mut scratch.slots, undo:&mut scratch.undo, choices:&mut scratch.choices, ends:&mut scratch.ends };
    // For forward capture programs a successful first path needs no undo
    // log. On a miss replay once with the original budget and clean slots.
    if let Some(bytes) = ascii.filter(|_| re.try_first) {
        m.slots[2..registers].fill(UNSET);
        if let Ok(Some(end)) = m.run::<true,true>(bytes,0,start,false) {
            *fuel = m.fuel;
            scratch.captures.save(start,end,&m.slots[2..registers]);
            return Ok(Some((start,end)));
        }
        m.fuel = *fuel;
    }
    loop {
        // Loop registers are always initialized by their owning instruction.
        if registers > 2 { m.slots[2..registers].fill(UNSET); }
        m.undo.clear();
        m.choices.clear();
        let result = match ascii {
            Some(bytes) => m.run::<true,false>(bytes,0,start,false),
            None => m.run::<false,false>(&[],0,start,false),
        };
        *fuel = m.fuel;
        if let Some(end) = result? {
            scratch.captures.save(start,end,&m.slots[2..registers]);
            return Ok(Some((start,end)));
        }
        if sticky || re.anchored_start || start == input.len() { break; }
        let retry = if m.retry > start { m.retry } else { input.advance(start,unicode) };
        let Some(n) = next_start(re,input,retry,&mut found) else { break };
        start = n;
    }
    Ok(None)
}
pub fn exec(re: &CompiledRegExp, input: &str, start_u16: usize, steps_remaining: &mut u64) -> Result<Option<MatchResult>> {
    let mut scratch = RegExpScratch::default();
    let result = exec_from(re, &Input::new(input), start_u16, re.flags.has(F::STICKY), steps_remaining, &mut scratch)?;
    Ok(result.map(|_| MatchResult {
        captures: (0..scratch.captures.len()).map(|i| scratch.captures.get(i)).collect(),
    }))
}

#[test]
fn preferred_path_and_replay_preserve_captures_and_budget() {
    for (p, text) in [
        (r"((\w+)::)?([^;]*)(;(\w+))?", "field::body;last"),
        (r"((a+)b)?(a*)", "aaaa"),
        (r"((a+)|(aaa))a!", "baa!"),
        (r"(a+)(ab|a)", "aaaab"),
        (r"((x[yz]+)?q|x[yz]+r)", "xyzr"),
        (r"(?:(z)|(x))?(a)?", "xa"),
        (r"(abc|ab)(d|ef)", "abcef"),
    ] {
        let fast = super::compile(p, "i").unwrap();
        assert!(fast.try_first, "/{p}/");
        let mut plain = (*fast).clone();
        plain.try_first = false;
        let run = |re: &CompiledRegExp, at, mut left| {
            let result = exec(re, text, at, &mut left).map(|m| m.map(|m| m.captures));
            (result, left)
        };
        for at in 0..=text.len() {
            let used = 1_000 - run(&plain,at,1_000).1;
            for fuel in [1_000,used,used.saturating_sub(1)] {
                assert_eq!(run(&fast,at,fuel),run(&plain,at,fuel),"/{p}/ at {at}, budget {fuel}");
            }
        }
    }
}

// Unicode inversion lists use unsigned base-32 varints in the base64 alphabet.
// Each list stores deltas between alternating inclusive starts and exclusive ends.
pub(crate) fn numbers(data: &str) -> impl Iterator<Item=u32> + '_ {
    let mut bytes = data.bytes();
    std::iter::from_fn(move || {
        let mut n = 0;
        for shift in (0..32).step_by(5) {
            let b = bytes.next()?;
            let digit = match b { b'A'..=b'Z'=>b-b'A',b'a'..=b'z'=>b-b'a'+26,b'0'..=b'9'=>b-b'0'+52,b'+'=>62,b'/'=>63,_=>unreachable!() };
            n |= u32::from(digit & 31)<<shift;
            if digit & 32 == 0 { return Some(n); }
        }
        unreachable!("invalid Unicode table")
    })
}
struct Property { family: &'static str, names: &'static str, data: &'static str, boundaries: OnceLock<Vec<u32>> }
impl Property {
    const fn new(family: &'static str, names: &'static str, data: &'static str) -> Self { Self { family, names, data, boundaries:OnceLock::new() } }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnicodeProp {
    Letter, UppercaseLetter, LowercaseLetter, TitlecaseLetter, ModifierLetter, OtherLetter,
    Number, DecimalNumber, LetterNumber, OtherNumber, Punctuation, Symbol,
    Separator, SpaceSeparator, Mark, Control, Ascii, AsciiHexDigit,
    WhiteSpace, Alphabetic, IdStart, IdContinue, HexDigit, Lowercase,
    Uppercase, ScriptLatin, ScriptGreek, ScriptCyrillic, ScriptHan, ScriptHiragana,
    ScriptKatakana,
    Other(u16),
}
const COMMON: &[UnicodeProp] = &[
    UnicodeProp::Letter, UnicodeProp::UppercaseLetter, UnicodeProp::LowercaseLetter,
    UnicodeProp::TitlecaseLetter, UnicodeProp::ModifierLetter, UnicodeProp::OtherLetter,
    UnicodeProp::Number, UnicodeProp::DecimalNumber, UnicodeProp::LetterNumber,
    UnicodeProp::OtherNumber, UnicodeProp::Punctuation, UnicodeProp::Symbol,
    UnicodeProp::Separator, UnicodeProp::SpaceSeparator, UnicodeProp::Mark,
    UnicodeProp::Control, UnicodeProp::Ascii, UnicodeProp::AsciiHexDigit,
    UnicodeProp::WhiteSpace, UnicodeProp::Alphabetic, UnicodeProp::IdStart,
    UnicodeProp::IdContinue, UnicodeProp::HexDigit, UnicodeProp::Lowercase,
    UnicodeProp::Uppercase, UnicodeProp::ScriptLatin, UnicodeProp::ScriptGreek,
    UnicodeProp::ScriptCyrillic, UnicodeProp::ScriptHan, UnicodeProp::ScriptHiragana,
    UnicodeProp::ScriptKatakana,
];
impl UnicodeProp {
    pub(super) fn parse(text: &str) -> Option<Self> {
        let (family, name) = match text.split_once('=') {
            Some(("gc"|"General_Category",v)) => ("gc",v),
            Some(("sc"|"Script",v)) => ("sc",v),
            Some(("scx"|"Script_Extensions",v)) => ("scx",v),
            Some(_) => return None,
            None => ("",text),
        };
        let idx = PROPERTIES.iter().position(|p| (p.family == family || (family.is_empty() && p.family=="gc"))
            && p.names.split_ascii_whitespace().any(|n| n==name))?;
        Some(COMMON.get(idx).copied().unwrap_or(Self::Other(idx as u16)))
    }
    #[inline]
    pub(crate) fn bounds(self) -> &'static [u32] {
        use UnicodeProp::*;
        let idx = match self {
            Letter => 0, UppercaseLetter => 1, LowercaseLetter => 2, TitlecaseLetter => 3, ModifierLetter => 4,
            OtherLetter => 5, Number => 6, DecimalNumber => 7, LetterNumber => 8, OtherNumber => 9,
            Punctuation => 10, Symbol => 11, Separator => 12, SpaceSeparator => 13, Mark => 14, Control => 15,
            Ascii => 16, AsciiHexDigit => 17, WhiteSpace => 18, Alphabetic => 19, IdStart => 20, IdContinue => 21,
            HexDigit => 22, Lowercase => 23, Uppercase => 24, ScriptLatin => 25, ScriptGreek => 26,
            ScriptCyrillic => 27, ScriptHan => 28, ScriptHiragana => 29, ScriptKatakana => 30, Other(i) => i as usize,
        };
        let prop = &PROPERTIES[idx];
        prop.boundaries.get_or_init(|| numbers(prop.data).scan(0, |sum, delta| { *sum += delta; Some(*sum) }).collect())
    }
    pub(crate) fn contains(self, cp: u32) -> bool {
        self.bounds().partition_point(|&b| b <= cp) % 2 == 1
    }
}
// Preserve each family's property index and lazy cache. Scripts with identical
// Script and Script_Extensions sets need only one set of names and boundaries.
macro_rules! properties {
    ($(Property::new($($family:literal)|+, $names:literal, $data:literal),)*) => {
        [$($(Property::new($family, $names, $data),)+)*]
    };
}

// Unicode 17.0.0 property aliases and inversion lists.
static PROPERTIES: [Property; 443] = properties![
    Property::new("gc", "L Letter", "hCaGavBBKBEBFXBfBqOEMOFHBBBhEFBCCEBBGBBDBBBUBzCBrEImFBmBCBGpBnCbEEtBrBjBCBjDBBPCHCKDCBQBBed5CLBYhBJCEBFWEBJBDBXZHLFYBHQqB6B2BDBSBHKPQEICCCWBHBBDEDBQBNCBDOCKBIGECCWBHBCBCBCfEBBTDQJBDBWBHBCBFDBSBPCXBLICCCWBHBCBFDBeCBDPBRBBGDDBEDCBBBCDCDDDMWB0BIBDBXBQDBaDBCCCeBEIBDBXBKBFDBeDBCPCRJBDBpBCBQBFDIDYGFSDYBJBBCH6BwBBCMH6BCBBBFBYBBBKBCJBCFBBVEgBB/BIBkBbFzDrBUBQGEEDBDCHDENMBRmBBBFBCrBBtKBECHBBBECpBBEChBBECHBBBECPB5BBECjClBQQ2CCGDsTCRBaFrCGIHSNTOSONBDP0BjBBEBjC5CHFCiBBBFmCKfxBeCFLsBEa2BXJ1ByCB9CvBRI2BeNCKsBakBpBDKkBCLFrBCDpBEBGBCDBFgGgC2ICGCmBCGCIBBBBBBBfC1BBHBBDDBHDECGENFDBH0DBNBQNlDBEBCKBBDFGBBBBBBEBLCEFFEB0BC7zClHGEDCMmBBBFBC4BHBQXJHBHBHBHBHBHBHBHwCB1OCqBFFCE2CGDB6CBEFrBB+CRgBwBQgQguGgCt0VjCuBCtIDQKCUvBQfCmCxBJCnDCyCURBDBEBXd0BOyB+BGDBBCLcKXZdHvBcBQFBKKFBpBXDBIUXDBDyBBBDCCFCBBBYDCLHDMGCGCGJHBHBrBBOGzDdk9KMXExBkoIuLCqDmBHMFFBBKBNBFBBBCBCBsDhBrLSgCC2BoBM0DFBnEkBaGaL5CDGCGCGCDjBMBaBTBCBPCOiB7DlMdDxBvBgBNUBIGmBKeCkBEIwB+ESkBEkBEoBI0BMLBPBHBCBLBPBHBCD0BM3JJWKIYGBqBBJlCGCBBsBBCDBCXKXJfhCTBCKWKaGamB4BGCgCBPEBDBdqBdDdjBIBcb2BKWKTNSuDpC3BzBNzBNkBmBcJX6HqBGCQG4BdKBIWqBSuBVbXM1B5BCCBNtBgBZakBdBCBIjBDBMwBOEVBBBjBSBZTC/BHBBBEBPBKHvBmBICCCWBHBCBFDBSBMFeKBBCBBmBBBZBBBsB1BSEUDewBUCBB4FvBpBEkBwBUB7BrBNBnCblBH5FsB0DgCfICBCIBCBYPBBB+CICnBQBBBcBKoBHBVBLuBTBSpCnGhBfJBlBRBxBewDHBCBmBVBZGBCBgBOBXsBkITPBBNBiB8DBvC6cmHkGsyChDPwhBRGZ78DFnS51Gei3B5RHfRvCReSwBQEfVFTwNtBzGgCgBZCZsBrCFBiCNgCCBBOCM2mHpBgBhDzD9vIEBHBCBjJPBdDCBOEIsMkoCrDFNDJHKm7F1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCZBZBfBZBfBZBfBZBfBZBI05BfGGlI+ByEtBKHQBhKeSsBkPckHeCBvGfBDBCBHCFJCgHHBEBCBPBlG7BkCHB0lBEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBRkqEg3pBgB+oECu0FCxpHPuTitC+QivBr6EFqpI"),
    Property::new("gc", "Lu Uppercase_Letter", "hCalDXBHhBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBDCBBBCBDCEBCBDDCBCBBBBBCBBCBBCBDBBBCDBHBCBCBCBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBCBCBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBHCBCCBBEBBBBBBBBhJBBBDBIBGBBDBBBCBRBJjBBCDDBBBBBBBBBBBBBBBBBBBBBBBFBCBBCCzBwBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCmBp6CmBBBFByW2CzkCBGrBCDgKBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJIIGKIIIIGLBBBBBBBIIoCEMEMEMFLEmIBEBDDCDCBDFGBBBBBBECEKCFB9BB8zCwBwBBBDCBBBBBBEBBCBIDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBIBBBEBtqeBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBTBBBBBBBBBBBBBBBBBBBBBBBBBBBnEBBBBBBBBBBBBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBKBBBBCBBBBBBBBEBBBCBBBDBBBBBBBBBBBBBBBBBBBBFBFBBBBBBBBBBBBBBBEBBBCBBBBBBBBBBBBBBBBYBr5ValmBoBoEkB8ELBPBHBCq3BzB9EW65CgBgsVgBgCZnqZaaaaaaBBCCBCCCEBIaaaCBECIBHbCBEBFBBDHbaaaaaaaaaaaeZhBZhBZhBZhBZhBB1pEiB"),
    Property::new("gc", "Ll Lowercase_Letter", "hDa6BBpBYBIBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBDCBBBCBDCEBCBDDCBCBBBBBCBBCBBCBDBBBCCCDGBCBCBBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBCCBBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBHCBCCBBEBBBBBBBBlCCahGBBBDBDDSBbjBBCDDBBBBBBBBBBBBBBBBBBBBBBBFBBCBCCzBwBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBwBpBn6CrBCD4XGikCJBB1DsB/BNBiBmDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJIGKIIIIGKIIIIOCIIIIIIFBCGBDDBCIECCIIKDBCyIBDCDBbBEBEBCCIEEB1BBr1CwBBBDCBBBBBBEBBCBGFBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCHBBBEBMmBBBFBzoeBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBTBBBBBBBBBBBBBBBBBBBBBBBBBBBnEBBBBBBBBBBBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBIBBBBCBBBBBBBBBEBBBCBBDBBBBBBBBBBBBBBBBBBBBFBFBBBBBBBBBBBBBBBEBBBCBBBBBBBBBBBBBBBaBDB1ZrBFJHwCg6THMFphBatmBoBoEkB7ELBPBHBCj4BzB9DW65CgBgsVgB7BZmqZaaHBSaaaEBBBHBLaaaaaaaaaaaaaaaaaccZBGaZBGaZBGaZBGaZBGBB05BKBUGG3vCiB"),
    Property::new("gc", "Lt Titlecase_Letter", "lOBCBCBmBB1sHIIIIIMBPBvBB"),
    Property::new("gc", "Lm Modifier_Letter", "wVSEMOFHBBBlEBFB+OBmHBkFCtICEBfBJBDBgFBnFB0mBB/DB1RB62BBrDBjTBwOGuF/BNBiBlBxVBNBQN/+CCxHB/FB1OBrBFFBhDC9CD24bBinBGuIByDBcC5DJwCBXBoDEDC1OBWBpEBsDBVCnDEJBmgVBtBCg/BGBqBBJzsBBgBB1KBz4DBmrTE8PDoBCmRNgCCBBOC8/PEBHBCxhM+BpGHtdBzQBrSB"),
    Property::new("gc", "Lo Other_Letter", "qFBPBgIBEEwGC6ZbEEtBgBBKjBCBjDBBYCKDCBQBBed5CLBYhBVWqBZHLFYBHQpB7B2BDBSBHKQPEICCCWBHBBDEDBQBNCBDOCKBIGECCWBHBCBCBCfEBBTDQJBDBWBHBCBFDBSBPCXBLICCCWBHBCBFDBeCBDPBRBBGDDBEDCBBBCDCDDDMWB0BIBDBXBQDBaDBCCCeBEIBDBXBKBFDBeDBCPCRJBDBpBCBQBFDIDYGFSDYBJBBCH6BwBBCMG7BCBBBFBYBBBKBCJBCFXEgBB/BIBkBbFzDrBUBQGEEDBDCHDENMBxDpKBECHBBBECpBBEChBBECHBBBECPB5BBECjClBQxDsTCRBaFrCGIHSNTOSONBDP0BoBBjCjBB1BHFCiBBBFmCKfxBeCFLsBEa2BXJ1BwFvBRI2BeNCKsBakBpBDKexDEBGBCDB6hBE3/C4BYXJHBHBHBHBHBHBHBHnRB1BBE2CIBB6CEBFrBB+CRgBwBQgQguGgC1wUB3jBjCoBIsIEQKCiCBxBmCpFBnDBDHBDBEBXd0BOyB+BGDBBCLcKXZdHvBtBFCJKFBpBXDBIUQBGDBDyBBBDCCFCBBBYCDLHBOGCGCGJHBHxEjBdk9KMXExBkoIuLCqDjCBBKBNBFBBBCBCBsDhBrLSgCC2BoBM0DFBnEpDKBtBCfDGCGCGCDjBMBaBTBCBPCOiB7DlMdDxBvBgBNUBIGmBKeCkBEIgEuCiDoBI0B8C0BM3JJWKI4EGCBBsBBCDBCXKXJfhCTBCKWKaGamB4BGCgCBPEBDBdqBdDdjBIBcb2BKWKTNSuDpC3FkBmBEBBwJqBGCQDBC4BdKBIWqBSuBVbXM1B5BCCBNtBgBZakBdBCBIjBDBMwBOEVBBBjBSBZTC/BHBBBEBPBKHvBmBICCCWBHBCBFDBSBMFeKBBCBBmBBBZBBBsB1BSEUDewBUCBB4FvBpBEkBwBUB7BrBNBnCblBH5FsBzGICBCIBCBYPBBB+CICnBQBBBcBKoBHBVBLuBTBSpCnGhBfJBlBRBxBewDHBCBmBVBZGBCBgBOBXpBBCkITPBBNBiB8DBvC6cmHkGsyChDPwhBRGZ78DFnS51Gei3B5RHfRvCReSwBzBVFTzNoB1MrCFBvF2mHpBgBhDzDtwIjJPBdDCBOEIsMkoCrDFNDJHKwzIB1PtBhBBhKeSsBkPblHeCBvGfBDBCBHCFJBhHHBEBCBPBlG7pBEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBRkqEg3pBgB+oECu0FCxpHPuTitC+QivBr6EFqpI"),
    Property::new("gc", "N Number", "wBK4DCFBCDhtBKmEKmGK8MK2DKEGsDK2DK2DKCGuDNzDKIHnDKoDHHTtDKgDK2DKmCUsIKmCKvWUxbDvHKGKWKsJKgELlFKGK2FK2CKmEKGK2gBBDGGKmGzBCF2W8BuCW2TeprBBpYBZJOD3KEqEKeIBPgBKnBPg7cK8FKgKG6EKmBKmGKWK2CK2MK24UKtPtBM5BRC1KbkBEdBIBmEFqGKudIZHnBJrCFWGgFCCQCuBgCJ0BCeDrCFoDIYIpBHqKGwBKGK2If+EKqBEwDHmEegEK8BKwEKHU7HK2KK2DK2LKmDKGUsCMkNT9CK2UK2CdjHKmCK2BKmLKmDVrhBvDhmPKmpCK2CKmEKBHuQKmIX9KD5nXKmuBUMUsDZ1iByBgqCKmNK2PK3HKsWJgEK3Y7BBDBEsCtBBPieNj3CK"),
    Property::new("gc", "Nd Decimal_Number digit", "wBKmxBKmEKmGK8MK2DK2DK2DK2DK2DK2DK2DK2DK2DKgDK2DKmCK2IKmCKm6BKmBKsJKgEKmFKGK2FK2CKmEKGKmuiBKmVKmBKmGKWK2CK2MK24UKmsBKmkCKGK8YKgEK8BKwEK2IK2KK2DK2LKmDKGUsCKmNKmDK2UK2CK2HKmCK2BKmLK2uQKmpCK2CKmEK2QK27XK02CyBgqCKmNK2PK3HK1aK20EK"),
    Property::new("gc", "Nl Letter_Number", "u3FDvzCjBCE+zDBZJODr1dKwyW1BsOBIBmEFqhIvDl8SD"),
    Property::new("gc", "No Other_Number", "yFCFBCD1pCG4LG4DDlEH5GHRJxNK1hBUzjBKgPB10BBDGGKmGQpBB2W8BuCW2TeprBB0kBEqEKeIBPgBKnBPwrdGxmWtBhCERC1KbkBE0pBIZHnBJrCFWGgFCCQCuBgCJ0BCeDrCFoDIYIpBHqKGgLf+EKqBEwDHmEU7LUlqBCuNJnbTzaVm8SH+YXphZUMUsDZuqFJhd7BBDBEsCtBBPieN"),
    Property::new("gc", "P Punctuation punct", "hBDBGBEKCDCaDBBbBBBjBBFBDBKCDBDB+VBIByOGpBCzBBBBCBCBsBCUCBCNBBDqCEmDBrBOpHD2BPfBlICKBsEB4DB5DBmMBMBvLB6CBKCoFPBBlBEnCBqCFECvDGrFBkTJ3EBtTBsBCuCDnCC9EDBDlBL5JC4GCgEHBGgFCKHcD8DE7BF+BCgCILB8ZYIUBNBMeCOC5TEdC9hBOvCCfKzMW/BEgBC7XEBCwDBvEvBBgBCMjNDEKCMQBMBiDB6CBigdCtIDjDBKBzDG8LE2CCoBDBBxBCvBBhDNQC8DE+DCQC5HByqUCwGKWjBBOBBEBBC1EDBGBEKCDCaDBBbBBBBH6MD8UBwBB+MBnXBnGBfBwIJmBBwDHiCH5CExOB+JBiBBkEFsBE9FHtDCBE+DEwBCvCEEBNBBD4CGrDBqJCBCyDFKCBBoDB6HXpDDcNsCBiED8HBoID7EB8CIzCDBF9CK3GB/CFqBClUCqCNvFBwjBF87CC7zOClEBhCFIBoRDnJEnKB8lTBnvHFz7CB+aC"),
    Property::new("gc", "S Symbol", "kBBGBQDfBBBbBBBjBFBCCBBECBDBeBfBqOEMOFHBBBR1DBOCwDBrEBqID2DDCBCCuGBKBTC3HBHCoEBpLCGC1HB+DBiEIkEBvGBpBBlGBhGDPBBDCGUBBBBBlEIBGBCFElGCwXKzWBtLBkLB9EiBhLKJJgiBBBDLDNDNDNClCBNBnBDNDTiB+BCBEBCKBBDFGBBBBBBEBLCEFFEBB6BCE4LEdC/HWLxCuCWoTsBxBCfKzMW/BEgBC2LCqElHGlLCuBaB5CM2GaQEBNCMBVCGC7CCzHCEKgBmBJBQfLeIBPgBKnBPgKguGgCw0V3B5RXJCnDC9EEKE9RDhHBOC99TBoEhBtLQgCC2BIsBEiDBBDCB6EBGBQDfBBBbBBBhEHBHNC5JJ5BRCDBNDBvBtB6zBCvSBlWChKImjCB1kCdq6SEFB2qUBj7DwHKDD0NGXPR/C0D8B2HKnBC8BFDWCHeE9BViCDB6F3CqbBZBfBZBfBZBfBZBfBZB8BgQ3BEyBIBOBCo2BBvNBstCBDB9DBhOCuIsBEkDMPCPBPBlBXhF4BdNsBEJHCOG6E5eDRDND6GGMEBPME4BIKGoBIeCMECOJnB4KIOCNDLD5BBBEQCMEKHzEB8CKB"),
    Property::new("gc", "Z Separator", "gBB/DB/uFB/rCLdCFBvBBg9DB"),
    Property::new("gc", "Zs Space_Separator", "gBB/DB/uFB/rCLkBBvBBg9DB"),
    Property::new("gc", "M Mark Combining_Mark", "gYwDzIHnItBBBBCBCBBoCLwBVQBlDHCGCCBEjBBeb7CL6BJJBYEBJBDBFrBD7BJqBYBhB2BDBSBHKCdD4BBBHCCCDJBKCaBCD4BBBFECCDDBeCDBLD4BBBIBDBDUCWGBD4BBBHCCCDHDKCeB7BFDDBEJBoBF3BBBHBDBEHCLCdD4BBBHBDBEHCLCPBME3BCBHBDBEJBKCdDmCBEGBBBISC9BBCHMIiDBCJLHpCCbBBBBBECxBUBCFLBkBJBkDUXEEDBDCHDENMBBKE/VDydEcDdCeCgCgBJBtBDBB1DCiBB2DMEM7GF5BKBdCBwBuBCMUFvBRmBJMDeN4BOwBU4EDBVEBGBCDmGgCwWhB+/CDtEBgDgBqRGpDC0udEBKgBCwCCwIBDBEBXFEBzCCyBSaSNBmBIZNsBEvBOkBBjCOMBICtBDyBBBDCCFCBBpBFFCsHIBCw5TBhXQQQteBiHB1EFm0BDBCFEoBDEBlFC9REhCF9JCtCGmCLxBE6DD1BPpBBCCKEtBLHB9BDkBOQCsBBMDwBOIEBC8CMGBCB9EMVE3BCBHCCCDJBKCCHDFjCJBBCBBEBFBBOCyCSXBxCUrHHCJbCyCRqDNlDPgIP1HGBCCEBBBCtEHCHDBcKoBHBEIBJLuBQmGInGIBIyCWBO6DGDBBCBHBBiCFBCBF7KEJCBBwBHDFXBlnFBGPomLSguCF7BH4gBBB3BHExCBLCrlTChzEuBCX+QFDGIICHeE0ED79B3BEyBIBOBWFBPwqBHBRCHBCBFkDBgFH3LB9BE8PE+HCzHBCBHCFB6OHtDH19lYwH"),
    Property::new("gc", "Cc Control cntrl", "AgB/ChB"),
    Property::new("", "ASCII", "AgE"),
    Property::new("", "AHex ASCII_Hex_Digit", "wBKHGaG"),
    Property::new("", "WSpace White_Space space", "JFSBkDBaB/uFB/rCLdCFBvBBg9DB"),
    Property::new("", "Alpha Alphabetic", "hCaGavBBKBEBFXBfBqOEMOFHBBB2CBdSBCCEBBGBBDBBBUBzCBrEImFBmBCBGpBnBOBBBCBCBBIbEEdLF4BBHOmDBIEIEDKDCBQwBNlDYhBJCEBFYCTTZHLFYBHHBIqBKMDHGsCBQBDEPNTBICCCWBHBBDEDICCCCBBIBECBFMCKBEDBGECCWBHBCBCBCEFECCCEBHEBBRGLDBJBDBWBHBCBFDJBDBCDBPEVEEDBICCCWBHBCBFDICCCCJCECBFNBQCBGDDBEDCBBBCDCDDDMEFDDBDDBGBoBNBDBXBQDIBDBDICBDBCCEcEBIBDBXBKBFDIBDBDICFDBENDMNBDBpBCIBDBDBBFEHFWGBDBSDYBJBBCHIGBBBISCN6BFHGBzBCBBBFBYBBBTBDCFBBGBOEgBB/BIBkBETEQBkBjC3BBBCFQgCKECmBBBFBCrBBtKBECHBBBECpBBEChBBECHBBBECPB5BBECjClBQQ2CCGDsTCRBaFrCDLHULVMUMNBDBCM0BCTOBEBjC5CHrBFmCKfBMEJXeCFLsBEa2BcE/BCUyBBXCLDxB0BBPBIzBqBCEKsBBLO3BWDKkBCLFrBCDpBEBGBCDBFgGTiBL2ICGCmBCGCIBBBBBBBfC1BBHBBDDBHDECGENFDBH0DBNBQNlDBEBCKBBDFGBBBBBBEBLCEFFEBRpBtZ0B24BlHGEDCMmBBBFBC4BHBQXJHBHBHBHBHBHBHBHBgBvBB1ODZJHFCFE2CGDB6CBEFrBB+CRgBwBQgQguGgCt0VjCuBCtIDQKCUvBFIDxDnBJCnDCyCUVBhBY0BMkCBBsBGDBBDKhBFjBNdDzBBMPBQQKFB3BJOSXDlCBBBBYDCQCELGCGCGJHBHBrBBOG7DVk9KMXExBkoIuLCqDmBHMFFMBNBFBBBCBCBsDhBrLSgCC2BoBM0DFBnEkBaGaL5CDGCGCGCDjBMBaBTBCBPCOiB7DlC1BrIdDxBvBgBNeFrBFeCkBEIBFqB+ESkBEkBEoBI0BMLBPBHBCBLBPBHBCD0BM3JJWKIYGBqBBJlCGCBBsBBCDBCXKXJfhCTBCKWKaGamB4BGCgCEBCFIBDBdqBdDdjBIBcb2BKWKTNSuDpC3BzBNzBNoBiBcDBFX6HqBBCDCQGyBDDdKBIWqBSuBVbXJmCrBFK5BJBNZXzBREIjBDBJgCBEJCKBBBjBSBiBCBGE+BHBBBEBPBKH5BXEBICCCWBHBCBFDICCCCDBGBFHcKBBCBBmBBKBBCBBEBCDBBBsBiCBDBEUDeiCCCBB4F2BCHZGiB/BBBDB7B2BCBnCbCOVH5F5BnDgCfICBCIBCBeBCCCCE9CICuBCGBBBCbzBCKRoCFBSpCnDI4ChBfJBtBBHBBxBeCWBOpCHBCBsBDBBCBDBBCCYGBCBlBBCBEBBXsBkIXJRBpBDDvDBvC6cmDvDRkGsyChDPwhBRGZ78DFnS51GvBx2B5RHfRvCReSwBQEfVFTwNtBzGgCgBZCZsBrCE5BHRgCCBBMHJ2mHpBgBhDzD9vIEBHBCBjJPBdDCBOEIsMkoCrDFNDJHKEBh7F1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCZBZBfBZBfBZBfBZBfBZBI05BfGG1GHBRCHBCBFF+BhBBwDtBKHQBhKeSsBkPckHeCBvGfBWICgHHBEBCBPBlG7BkCDBDB0lBEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBR0TaGaGa2zDg3pBgB+oECu0FCxpHPuTitC+QivBr6EFqpI"),
    Property::new("", "IDS ID_Start", "hCaGavBBKBEBFXBfBqOEMOFHBBBhEFBCCEBBGBBDBBBUBzCBrEImFBmBCBGpBnCbEEtBrBjBCBjDBBPCHCKDCBQBBed5CLBYhBJCEBFWEBJBDBXZHLFYBHQqB6B2BDBSBHKPQEICCCWBHBBDEDBQBNCBDOCKBIGECCWBHBCBCBCfEBBTDQJBDBWBHBCBFDBSBPCXBLICCCWBHBCBFDBeCBDPBRBBGDDBEDCBBBCDCDDDMWB0BIBDBXBQDBaDBCCCeBEIBDBXBKBFDBeDBCPCRJBDBpBCBQBFDIDYGFSDYBJBBCH6BwBBCMH6BCBBBFBYBBBKBCJBCFBBVEgBB/BIBkBbFzDrBUBQGEEDBDCHDENMBRmBBBFBCrBBtKBECHBBBECpBBEChBBECHBBBECPB5BBECjClBQQ2CCGDsTCRBaFrCDLHSNTOSONBDP0BjBBEBjC5CHpBBBFmCKfxBeCFLsBEa2BXJ1ByCB9CvBRI2BeNCKsBakBpBDKkBCLFrBCDpBEBGBCDBFgGgC2ICGCmBCGCIBBBBBBBfC1BBHBBDDBHDECGENFDBH0DBNBQNlDBEBCKBBCGGBBBBBBQCEFFEBRpB3zClHGEDCMmBBBFBC4BHBQXJHBHBHBHBHBHBHBHmRDZJHFCFE2CEFB6CBEFrBB+CRgBwBQgQguGgCt0VjCuBCtIDQKCUvBQfCwCnBJCnDCyCURBDBEBXd0BOyB+BGDBBCLcKXZdHvBcBQFBKKFBpBXDBIUXDBDyBBBDCCFCBBBYDCLHDMGCGCGJHBHBrBBOGzDdk9KMXExBkoIuLCqDmBHMFFBBKBNBFBBBCBCBsDhBrLSgCC2BoBM0DFBnEkBaGaL5CDGCGCGCDjBMBaBTBCBPCOiB7DlC1BrIdDxBvBgBNeFmBKeCkBEIBFqB+ESkBEkBEoBI0BMLBPBHBCBLBPBHBCD0BM3JJWKIYGBqBBJlCGCBBsBBCDBCXKXJfhCTBCKWKaGamB4BGCgCBPEBDBdqBdDdjBIBcb2BKWKTNSuDpC3BzBNzBNkBmBcJX6HqBGCQG4BdKBIWqBSuBVbXM1B5BCCBNtBgBZakBdBCBIjBDBMwBOEVBBBjBSBZTC/BHBBBEBPBKHvBmBICCCWBHBCBFDBSBMFeKBBCBBmBBBZBBBsB1BSEUDewBUCBB4FvBpBEkBwBUB7BrBNBnCblBH5FsB0DgCfICBCIBCBYPBBB+CICnBQBBBcBKoBHBVBLuBTBSpCnGhBfJBlBRBxBewDHBCBmBVBZGBCBgBOBXsBkITPBBNBiB8DBvC6cmDvDRkGsyChDPwhBRGZ78DFnS51Gei3B5RHfRvCReSwBQEfVFTwNtBzGgCgBZCZsBrCFBiCNgCCBBOFJ2mHpBgBhDzD9vIEBHBCBjJPBdDCBOEIsMkoCrDFNDJHKm7F1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCZBZBfBZBfBZBfBZBfBZBI05BfGGlI+ByEtBKHQBhKeSsBkPckHeCBvGfBDBCBHCFJCgHHBEBCBPBlG7BkCHB0lBEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBRkqEg3pBgB+oECu0FCxpHPuTitC+QivBr6EFqpI"),
    Property::new("", "IDC ID_Continue", "wBKHaEBBavBBKBBBCBFXBfBqOEMOFHBBBR1DBCCEBBGFBBBUBzCBrEBFCmFBmBCBGpBItBBBBCBCBBIbEEdLFqCEmDBICKBTCBQ7BClDO2BEBCBCuBScELFYBHHrCBhECKBTBICCCWBHBBDECJCCCEIBECBFCMKBBBCDBGECCWBHBCBCBCCBBFECCDDBHEBBHQLDBJBDBWBHBCBFCKBDBDCBPECKJHBDBICCCWBHBCBFCJCCCDHDECBFCKBBQCBGDDBEDCBBBCDCDDDMEFDDBECBGBOKQNBDBXBQCJBDBEHCBDBCCECKQEBIBDBXBKBFCJBDBEHCFDBECKBDMNBDBzBBDBFFEHFCKKGBDBSDYBJBBCHDBEGBBBIGKCCN6BFPBKnBCBBBFBYBBBXCFBBBHBKCEgBBXCGKLBBBBBEKBkBEUBSBkBJB5BqCGuCCmBBBFBCrBBtKBECHBBBECpBBEChBBECHBBBECPB5BBECjCCDJJOQQ2CCGDsTCRBaFrCDLHWJWLUMNBDBCM0CDBECCKhBDBLG5CHrBFmCKfBMEMKoBCFLsBEaGLlBcE/BBdCLGKNBIOBfCMUtCDKRJM0DM4BIKDxBCLFrBCDQDBnBF2QCGCmBCGCIBBBBBBBfC1BBHBBDDBHDECGENFDBHPCxBCTBcBNBQNzBNEBDMRBEBCKBBCGGBBBBBBQCEFFEBRpB3zClHGJMmBBBFBC4BHBPYJHBHBHBHBHBHBHBHBgBlQDZPBFCFE2CCHB/CFrBB+CRgBwBQgQguGgCt0VjCuBCtIDcUwBEKBzDlBJCnDCyCU3BEBT0BMmCKKGYDBBxBCkBMdDhCOLGfB3BJOCKGXDpCYDCQCFKGCGCGJHBHBrBBOG7DBCCKGk9KMXExBkoIuLCqDmBHMFFMBNBFBBBCBCBsDhBrLSgCC2BoBMEQQQDCYDgBFBnETKHaEBBaK6CDGCGCGCDjBMBaBTBCBPCOiB7DlC1BoEBiEdDxBPBfgBNeFrBFeCkBEIBFqB+ECKGkBEkBEoBI0BMLBPBHBCBLBPBHBCD0BM3JJWKIYGBqBBJlCGCBBsBBCDBCXKXJfhCTBCKWKaGamB4BGCgCEBCFIBDBdCDEBgBdDdjBIBeZ2BKWKTNSuDpC3BzBNzBNoBIKGmBDFBX6HqBBCDCQGyBjBKBIhBfWqBVbXJnCfQJ8BHBNZHKG1BBKEEIkBCBJlCEEBNBBjBSBlBGE+BHBBBEBPBKH7BFKGEBICCCWBHBCBFBKCCCDCBGBFHCHDFLKBBCBBmBBKBBCBBEBINCdrCFKEEemCBBIKmF2BCJXGiBhCDBLKmB5BHKGUcbCPEKGH5F7BlDqCVICBCIBCBeBCCJMKmCICuBCIBCb/BIBIqCDBSpCnDI4ChBPKGJBtBBJPKYeCWBOpCHBCBsBDBBCBJIKGGBCBlBBCBGHKGsBEK2HXJRBpBDFNL1CBvC6cmDvDRkGsyChDPwhBQWK78DFnS51G6Bm2B5RHfBKGvCBKGeCFL3BJEMKJVFTwNtBDKmGgCgBZCZsBrCE5BHRgCCBCLHJ2mHpBgBhDzD9vIEBHBCBjJPBdDCBOEIsMkoCrDFNDJHKDCxiEKmQuBCX+QFDGIICHeE0ED7N1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCZBZBfBZBfBZBfBZBfBZBICyBgQ3BEyBIBOBWFBPwiBfGG1GHBRCHBCBFF+BhBBwDtBDOCKEBhKfR6B2OqB2GrBlGfBWICgHHBEBCBPBlGLHpBsCEKmlBEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBR0pDKmgBg3pBgB+oECu0FCxpHPuTitC+QivBr6EFqpImkzVwH"),
    Property::new("", "Hex Hex_Digit", "wBKHGaGp1/BKHGaG"),
    Property::new("", "Lower Lowercase", "hDavBBKBEBkBYBIBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBDCBBBCBDCEBCBDDCBCBBBBBCBBCBBCBDBBBCCCDGBCBCBBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBCCBBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBHCBCCBBEBBBBBBBBlCCjBHCeFgDBrBBBBDBCESBbjBBCDDBBBBBBBBBBBBBBBBBBBBBBBFBBCBCCzBwBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBwBpBn6CrBBE4XGikCJBB1DgGhCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJIGKIIIIGKIIIIOCIIIIIIFBCGBDDBCIECCIIKDBC5DBNBQNtDBDCDBbBEBEBCCIEEBhBQEBraam6BwBBBDCBBBBBBEBBCBIDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCHBBBEBMmBBBFBzoeBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBTBBBBBBBBBBBBBBBBBBBBBBBBBBDlEBBBBBBBBBBBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBKBBBBCBBBBBBBBBEBBBCBBDBBBBBBBBBBBBBBBBBBBBFBFBBBBBBBBBBBBBBBEBBBCBBBBBBBBBBBBBBBVEBBBD1ZrBBOGwCg6THMFphBatmBoBoEkB7ELBPBHBCjOBCDBqBBJloBzB9DW65CgBgsVgB7BZmqZaaHBSaaaEBBBHBLaaaaaaaaaaaaaaaaaccZBGaZBGaZBGaZBGaZBGBB05BKBUGGlI+B0lCiB"),
    Property::new("", "Upper Uppercase", "hCalDXBHhBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBDCBBBCBDCEBCBDDCBCBBBBBCBBCBBCBDBBBCDBHBCBCBCBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBCBCBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBHCBCCBBEBBBBBBBBhJBBBDBIBGBBDBBBCBRBJjBBCDDBBBBBBBBBBBBBBBBBBBBBBBFBCBBCCzBwBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCmBp6CmBBBFByW2CzkCBGrBCDgKBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJIIGKIIIIGLBBBBBBBIIoCEMEMEMFLEmIBEBDDCDCBDFGBBBBBBECEKCFBaQTByZaw5BwBwBBBDCBBBBBBEBBCBIDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBIBBBEBtqeBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBTBBBBBBBBBBBBBBBBBBBBBBBBBBBnEBBBBBBBBBBBBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBKBBBBCBBBBBBBBEBBBCBBBDBBBBBBBBBBBBBBBBBBBBFBFBBBBBBBBBBBBBBBEBBBCBBBBBBBBBBBBBBBBYBr5ValmBoBoEkB8ELBPBHBCq3BzB9EW65CgBgsVgBgCZnqZaaaaaaBBCCBCCCEBIaaaCBECIBHbCBEBFBBDHbaaaaaaaaaaaeZhBZhBZhBZhBZhBB1pEiBugCaGaGa"),
    Property::new("sc", "Latn Latin", "hCaGavBBPBFXBfBhOnBF7wGmBGxBFEFNBmChCgIxLBNBQNtECGBbBRpB32CgBi1emDDyCUPwZrBBJBE28TH6gBaGalhCGBqBBJl61BfGG"),
    Property::new("sc", "Grek Greek", "wbEBDCEBBEBBBBDBBBUB/BOQmpGFyBFEF0CBgKWCGCmBCGCIBBBBBBBfC1BBPBOCGBTCDBJnJB+xiBB6uVvCRB/i0BmC"),
    Property::new("sc", "Cyrl Cyrillic", "ggBlECpFw6FLgFBsCBnjEgBgiegDu8VCgw4B+BhBB"),
    Property::new("sc", "Hani Han", "g0LaB5CM2GvBBBBZJOEkeguGgCgwUgoWuLCqDoodCMHpgkBg3pBgB+oECu0FCxpHPuTitC+QivBr6EFqpI"),
    Property::new("sc", "Hira Hiragana", "hiM2CGDh7/C/ISBdDtlQB"),
    Property::new("sc", "Kana Katakana", "hlM6CCDwHQwGvBB4CugzBKBtByisBEBHBCBB/IDyBBOE"),
    Property::new("", "Bidi_C Bidi_Control", "8wBBxvGCaF3BE"),
    Property::new("", "Bidi_M Bidi_Mirrored", "oBCSBBBcBBBdBBBtBBPB+zDE96BC8sCCKC2BCOCxFBgGEDGDBDCDEBEBBBBEJFBBSFEJCBBBIBgBCEFBJCCTFCJFCCEYCQIEUCHC9hBOqCBCEBCBDFEFDDOzMWCGBOIBHGDBEFBCCFEBBDCCKGCCMTBECBBBCBBEFCGDYCLCEEBCCCErBCIBoBFBBBDFFDEBDFBBgIBjQEDCBCOCCKrBIrNKCI9xzBGFCiFCSBBBcBBBdBBBBCBC371BB5BB5BB5BB5BB"),
    Property::new("", "CI Case_Ignorable", "nBBGBLBjBBBBnCBEBBBEBCC3PgGECEBJCBB7HHvGBFBxBtBBBBCBCBBsBBLGKLBBjBBKVQBlDIBKBEhBBBBeb7CL6BLEBCBYYrBDsBBHCFJpB6B3BBBBEIEBDHKCNBPB6BBEEIBUCaBCC5BBECECCDDBeCDBLC5BBEFBCEBUCWGBB6BBCBBEIBHCLCeB9BBMByBBDB3BBBDFDBEHCLCdB6BBCBGBFCUCcC5BCEEIBUCdBoCBHDBB6CBCHLJiDBCJJBBHpCCbBBBBB3BOBFBCFLBkBJBmDEBGBCCCZCEDQENBCCGBPB+CBgTDydDdCeCeCgCCBHIBCLDBFBtBFzBBhCCiBB2DDECJBGD7GCCB6BBBHBBBBCIGKCBnBBIuBCMUEwBBBFBBFBoBJMCgBECCBD4BBBCDBBD6BICCgCGyCDBNBHEBGBDCyB/BNBiBlD9NBBDLDNDNDNCMFICKBCBCFxBFBKBBNBQNzBhBr8CCxDD9DBPBgDgBvBB1OBkBEDFFB9CG9CD24bBinBGuIBiDEBKBBcEwCCOiBuCBXDmDEDCIBDBEBZCFB3ECaSNBmBIZLuBDwBBCECCRBVCiCGCCCCMBIBjBBLBzBBBDCCFCBBbBOCFCBBkDFJD5DBCBEBw5TBzER9RQDBMQiBBCBpFBHBGBLBjBBBBvBBtBCjCBVDhQBiHB1EFlgBGBqBBJmSDBCFEoBDEBlFC9REmBBaFBB7JCYB0BGmCLxBE7DB2BPpBBCCKDxBECCCBEBKByBDkBFBI+BBMC0BJKECB/CDCBBCGBCB9EBDIVC5BCDBlBHDFmCGNBBBBBOC1CICDBBXB0CGBBECBCuHEGCBCbC1CICBBCqDBBBCGBBlDBBBCEBFjIJBCgICBBEBwEECCEBgBKoBGCEIBJGCDuBNBCmGBBDBBpGHBGBByCWCHBCBC6DGDBBCBHBBoCCDBBBhCB5ICLC0BFFBBBXB1mFRGPomLMDDguCF7BHJE8PDoBCiPB/BRgCCBCNC8/PEBHBC+kDCBE8yEuBCXgRDJQCHeE0ED79B3BEyBIBOBWFBPwqBHBRCHBCBFF+BhBBgFOwLB9BE7PF+HCzHBCBHCFBJBwOHtDIv1CFhgjYBegDgEwH"),
    Property::new("", "Cased", "hCaGavBBKBEBFXBfBjGBEEwGCjBHCeFgDBqBECCCEBBGBBDBBBUBzCBrEImFBmBJpB34CmBBBFBCrBBEgV2CCGikCLFrBCDgCgGgC2ICGCmBCGCIBBBBBBBfC1BBHBBDDBHDECGENFDBH0DBNBQNlDBEBCKBBDFGBBBBBBEBGEBCEFFEBRgBDCxZ0B24BlHGEDCMmBBBFByoeuBSekEmDDEBtCUGBD1ZrBBOGwCg6THMFpgBaGallBwCgDkBEkB0DLBPBHBCBLBPBHBCjOBCDBqBBJlmBzBNzB9CWKW64CgCgrVgCgBZCZspZ1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCZBZBfBZBfBZBfBZBfBZBI05BKBUGGlI+BykCkCs/BaGaGa"),
    Property::new("", "CWCF Changes_When_Casefolded", "hCa6CBKXBIgBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBCBBBCBDCEBCBDDCBCBBBBBCBBCBBCBDBBBCDBHCBCBCBBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBCCBBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBHCBCCBBEBBBBBBBB2HBqBBBBDBIBGBBDBBBCBRBJWBMDDCBBBBBBBBBBBBBBBBBBBBBBBBBCCCBBBCCzBwBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCmBwBB44CmBBBFBqZGikCKGrBCDgKBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBFCCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJIIGKIIIIGLBBBBBBBIIQwBCDCGFDCGLEMFFDCGpJBDCGBtBQTByZaw5BwBwBBBDCBBBBBBEBBCBIDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBIBBBEBtqeBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBTBBBBBBBBBBBBBBBBBBBBBBBBBBBnEBBBBBBBBBBBBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBKBBBBCBBBBBBBBEBBBCBBBDBBBBBBBBBBBBBBBBBBBBFBFBBBBBBBBBBBBBBBEBBBCBBBBBBBBBBBBBBBBYB6bwCg6THMFpgBalmBoBoEkB8ELBPBHBCq3BzB9EW65CgBgsVgBgCZnyeiB"),
    Property::new("", "CWCM Changes_When_Casemapped", "hCaGa6BBKXBfBgCB0CBcCOCCBBE9CBSGbBCBBBCDCBEBFCBBCCBHBCBBCDGFBKCmFBqBECCDDBBGBBDBBBUBvBDhBBFBlEImFBmBKnB44CmBBBFBCrBCDgV2CCGikCLFrBCD5FBDBQBxD8ECBB2DCGCmBCGCIBBBBBBBfC1BBHBBDDBHDECGENFDBHpJBDCGBbBRgBDCxZ0B24BxDBCBCHmDHEDCMmBBBFByoeuBScmEOC+BJPDDCFBZBtBYC8aBcwCg6THMFpgBaGallBwCgDkBEkB0DLBPBHBCBLBPBHBCj2BzBNzB9CWKW64CgCgrVgCgBZCZsxekC"),
    Property::new("", "CWL Changes_When_Lowercased", "hCalDXBHhBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBDCBBBCBDCEBCBDDCBCBBBBBCBBCBBCBDBBBCDBHCBCBCBBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBCCBBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBHCBCCBBEBBBBBBBBhJBBBDBIBGBBDBBBCBRBJjBBIBBBBBBBBBBBBBBBBBBBBBBBFBCBBCCzBwBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCmBp6CmBBBFByW2CzkCBGrBCDgKBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJIIGKIIIIGLBBBBBBBIIYIIIIIIFLFLEMFLFpJBDCGBtBQTByZaw5BwBwBBBDCBBBBBBEBBCBIDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBIBBBEBtqeBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBTBBBBBBBBBBBBBBBBBBBBBBBBBBBnEBBBBBBBBBBBBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBKBBBBCBBBBBBBBEBBBCBBBDBBBBBBBBBBBBBBBBBBBBFBFBBBBBBBBBBBBBBBEBBBCBBBBBBBBBBBBBBBBYBr5ValmBoBoEkB8ELBPBHBCq3BzB9EW65CgBgsVgBgCZnyeiB"),
    Property::new("", "CWKCF Changes_When_NFKC_Casefolded", "hCalCBHBBBCBBBCECDBDBXBIgBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBDBBCBBBBBBDBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBCBBBCBDCEBCBDDCBCBBBBBCBBCBBCBDBBBCDBHKBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBCEBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBHCBCCBBEBBBBBBBBhDJfGCF7CCBDJBgBBBBBBBBDBDCEHBBBCBRBJWBMIBBBBBBBBBBBBBBBBBBBBBBBBBDBCBBBCCzBwBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCmBwBB0EB4CE/WI8DCBBzCBCBiBDCB9HC1WB/DBoBCuBB2BBJBEBEBEBMBJBBFHBRBJBEBEBEBMBmHmBBBFBuBBiDC3UG2dC1CFwjBKGrBCDsDDBLBSBcNBiBlBgCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBFCCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJIIGKIIIIGLBBBBBBBIIBBBBBBBBBBBBBBCwBCDCOCJDBEEBDDBEICDCIBQBBFBMDDGDCBCEBBBIDNBHTCbBNLB3CEBDBLBCCFCDBBBBBBBEBLBGEFGwBDBFBiFCBC4HC1JrEhpBBnDDlDBjJwBwBBBDCBBBBBBEBBCBGFBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBIBBBEB8DBvJBzCBM2GqBB1BBBDgDCCB/CBxB+CDOgDfBoBIvBBgMgycBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBTBBBBBBBBBBBBBBBBBBBBBBBBBBBBCkEBBBBBBBBBBBBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBIBBBBCBBBBBBBBEBBBCBBBDBBBBBBBBBBBBBBBBBBBBFBFBBBBBBBBBBBBBBBEBBBCBBBBBBBBBBBBBBBBUFCCibEJBGwCgqTuICBBBCKBBBBCCDkCCqDmBHMFFBBYBFBBBCBCBsDhBrLSgCC2BoBNDaWVCMBTBEEDBBBnECBB+FDGCGCGCDDHBHBJngBoBoEkB8ELBPBHBCrPFBqBBJlmBzB9EW65CgBgsVgBgCZnvTEyhEkBkjBHOIgCG/R1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCkJCyBwhC+BykCiB+mBEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBRkSLFfBgBaDjBBvDDNsBEJHC+sCKmg/B+QivhWggE"),
    Property::new("", "CWT Changes_When_Titlecased", "hDa6BBpBYBIBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBDCBBBCBDBFBCBDDCBCBBBBBCBEBCBDBBBCBDBBBEBBCBCBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBDBBBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBDBBBBBBBBBBBBBBBBBIBCCBBEBBBBBBBBGBCBBBCDCBEBFCBBCCBHBCBBCDGFBKCmFBrBBBBDBDDSBbjBBCDDBBBBBBBBBBBBBBBBBBBBBBBFBBCBCB0BwBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBxBnBwzDGikCJBBuHBDBQByDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBHFBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJIGKIIIIGKIIIIOCIIIIIIFBCGBDDBCIECCIIKDBC2KBhBQEBraam6BwBBBDCBBBBBBGBCBKBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBIBBBEBMmBBBFBzoeBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBTBBBBBBBBBBBBBBBBBBBBBBBBBBBnEBBBBBBBBBBBBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBKBBBCBBBBBBBBBEBEBBCCBBBBBBBBBBBBBBBBBBBLBBBBBBBBBBBBBBBEBBBCBBBBBBBBBBBBBBBaB8aBcwCg6THMFphBatmBoBoEkB7ELBPBHBCj4BzB9DW65CgBgsVgB7BZuyeiB"),
    Property::new("", "CWU Changes_When_Uppercased", "hDa6BBpBYBIBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBDCBBBCBDBFBCBDDCBCBBBBBCBEBCBDBBBCBDBBBFCBCBCBBBBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBCBCBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBDBBBBBBBBBBBBBBBBBIBCCBBEBBBBBBBBGBCBBBCDCBEBFCBBCCBHBCBBCDGFBKCmFBrBBBBDBDDSBbjBBCDDBBBBBBBBBBBBBBBBBBBBBBBFBBCBCB0BwBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBCBBBBBBBBBBBBCBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBxBnBo6CrBCD4XGikCJBBuHBDBQByDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBHFBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBJIGKIIIIGKIIIIOC1BBCEBBBDDBCEBDECCIIKDBCEBxKBhBQEBraam6BwBBBDCBBBBBBGBCBKBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBIBBBEBMmBBBFBzoeBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBTBBBBBBBBBBBBBBBBBBBBBBBBBBBnEBBBBBBBBBBBBBDBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBKBBBCBBBBBBBBBEBEBBCCBBBBBBBBBBBBBBBBBBBLBBBBBBBBBBBBBBBEBBBCBBBBBBBBBBBBBBBaB8aBcwCg6THMFphBatmBoBoEkB7ELBPBHBCj4BzB9DW65CgBgsVgB7BZuyeiB"),
    Property::new("", "Dash", "tBB8qBBzBBhyDBlgBBpgCG9BBnBBPBmMBkgDBCBfCEBcB+NBTBvDBwszBClBBKBpFBgzDB+JB"),
    Property::new("", "DI Default_Ignorable_Code_Point", "tFBhVBsWBi6CCzyBC1CF7/BFaFxBQ0nEB7kzBQvHBgFBvCJnlvBEvmFIl0rYggE"),
    Property::new("", "Dep Deprecated", "pKBppBBjoCBBBphCClmCG5VC2m3bB"),
    Property::new("", "Dia Diacritic", "+CBBBnCBGBEBCC3P/EBIFGRCEBJC9HFxGB3BtBBBBCBCBBjEIECmECECDDjCb7CL6BLiBC+DIpBKQc9BBQBDEcBqCBQBuDBQBuDBQBvBD8BBQBHB3DBuDBQBuDBQBtDCQB8DBvDBMGBBrDBNFrCCbBBBBBECiCDBC+BBwDBBCoBCEFZHBBKChWD0dCeB0ELJB7KDkJBUICBwBPCLDPCMoCBPBmBJ2BC6BBLCiCCgCGyCZEBGBCDyB/BwBkBFMlBL9NBBDLDNDNDNCwnDD9JB6PGpDE/CByrdBMCBBcCyCCOiBmDDmDBGCMBlBB3EBbS5BEkBB/CBMBkBB1EDhCEzBBkDFJDgECw5TBhYQuIBBBvBBtBCjCB8XB/kBGBqBBJ9TDEBlFC7RGmBBaFsMBCDmCLxBEgGBpBBoCC4DC+BBsCBJDoDCyFCwCCQBYHDF5CDBCNC/CBDB7DC7HC+DB2DCzDBtICiICEB8EBzCBSBxCBlNBiIBBCxCBhCBnLCXBsnFP5mLBguCF7BH0RCiRRwCC+/PEBHBCh4HuBCXgRDDGIICHeEi0D+BiGH3LB9BE+XCgXHtDDBD"),
    Property::new("", "Emoji", "jBBGBFKvDBEBt8HBMB4GBWB6CGPCvLCMBmFBZLEDnGBnHCKBJB6BEBFJBCBCCCBEBCBBCCBDBDCIDFBBBFMLCCBBCBBSBCCSGBBBCDCFBCCECLCFCCBFCBBBCUCFGBECBEBCBCGBBCBBBBBGBDBGBKCPBCBEBBBEDBBLCwBDJBOBOB0LCvODTCzBBEB6mBBMB5SBBBqrvDBqGBgFCMCOBCKrCaBCXBUBCJVCuFiBCwDCCBDCzCCDBnIB/BLGBYHCCIMBCECBECNCCBICJBFDMDIDCBBBEBGBDBG2CwBmCFICEDKDBBCDBCKjHMEB7IvBBKB5FwDNDLD5BBBEQCMEK"),
    Property::new("", "EComp Emoji_Component", "jBBGBFKz+HB1GBrp3BB2+8Ba7PFwtBEszhYgD"),
    Property::new("", "EMod Emoji_Modifier", "7/8DF"),
    Property::new("", "EBase Emoji_Modifier_Base", "9wJB7GBQE3jzDB8BDCBCD1DCCLVTDBEDBDHBBBYBpGCEBVBECuFDDFzCBQDJBLB/RBCBIIGBJKCD4BB9BCBCBBRDBNlHDqBJ"),
    Property::new("", "EPres Emoji_Presentation", "64ICtGEDBCBpQCVCyBMrBBTBNBICRCFCIBFBVBHCBBEBCBHBECcBjBBBBEDBB9BDYBOB7aCzBBEBulxDBqGB+FBCKrCaBBYBUBCFBDVCuFhBMJBmCBWMrBEFMRDBDnCBBB7FC/BNEBYSBaCNB2C1CwBmCGBDDCEDELCHJjHMEB7IvBBKB5FwDNDLD5BBBEQCMEK"),
    Property::new("", "ExtPict Extended_Pictographic", "pFBEBt8HBMB4GBWB6CGPCvLCMBmFBZLEDnGBnHCKBJB6BEBFJBCBCCCBEBCBBCCBDBDCIDFBBBFMLCCBBCBBSBCCSGBBBCDCFBCCECLCFCCBFCBBBCUCFGBECBEBCBCGBBCBBBBBGBDBGBKCPBCBEBBBEDBBLCwBDJBOBOB0LCvODTCzBBEB6mBBMB5SBBBqrvDBnBEkDMPCPBOClBKwDCMCOBCKT4BbPKBUBCJBEJXG8FCwDCCBDCzCCDBEF+HB/BLGBYHCCIMBCECBECNCCBICJBFDMDIDCBBBEBGBDBG2CwBmCFICRDBBGCN6GmBME4BIKGoBIeCMECOJnBMvBBKB5F4CIOyEgI+f"),
    Property::new("", "Ext Extender", "3FB4QCubB5NB2TBpEB5CBwXB/DBjqCB4BBjTBuMBkCBp8EBrBFnDC9CD24bB2vBBieBWBpEBsDBVC7jVBwgCCruBBbBEBnmBBlJB0DCyPDvmBBgaBorTC8kBCBBOCoqcCxlBB0aD"),
    Property::new("", "Gr_Base Grapheme_Base", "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"),
    Property::new("", "Gr_Ext Grapheme_Extend", "gYwDzIHnItBBBBCBCBBoCLwBVQBlDHCGCCBEjBBeb7CL6BJJBYEBJBDBFrBD7BJqBYBgB3BBBBEIEBDHKCdB6BBBBCEIBJBKCaBCC5BBECECCDDBeCDBLC5BBEFBCEBUCWGBB6BBBCBEIBHDKCeB7BBBBMBJBoBBDB3BBBDFDBEHCLCdB6BBCCBBDDBEHCLCcC5BCBBCEIBJBKCdBoCBEBCDBBIBxCBCHMIiDBCJLHpCCbBBBBB3BOBFBCFLBkBJBmDEBGBCCCZCEDQENBCCGBPB/VDydEcDdCeCgCCBHIBCLJBtBDBB1DCiBB2DDECJBGD7GCCB6BBBHBBBBCIGKCBwBuBCMUEwBKEDmBJMCgBECG4BBBCDBBF4BICC4EDBNBHEBGBDCmGgCsQBjGhB+/CDtEBgDgBqRGpDC0udEBKgBCwCCwIBDBEBZCFB3ECaSNBmBIZLBBsBDwBBCECCCBkBBjCGCCCCMBIBvBBzBBBDCCFCBBqBCIBuHBCBEBw5TBhXQQQuLC9SBiHB1EFm0BDBCFEoBDEBlFC9REhCF9JCtCGmCLxBE7DB2BPpBBCCKDxBECCHB9BDkBFBI+BBMC0BJBBIECB/CDCEGBCB9EBDIVC5BCBBBBMBJBOHDFjCBCGBBCBBDEDBBOC1CICDBBXBxCBCGBBCBBCBCrHBCEGCBCbC1CICBBCqDBBBCIlDBBBCEBFjIJBC1HBKEEBwEECCEBgBKoBGCEIBJGCDuBNBCmGBBDBBpGHBGBByCWCHBCBC6DGDBBCBHBBoCCDBBB7KCLC0BFFDXBlnFBGPomLMDDguCF7BH4gBB/BExCBLCrlTChzEuBCX+QFDGIICHeE0ED79B3BEyBIBOBWFBPwqBHBRCHBCBFkDBgFH3LB9BE8PE+HCzHBCBHCFB6OHtDH12lYgDgEwH"),
    Property::new("", "IDSB IDS_Binary_Operator", "w/LCCKxPB"),
    Property::new("", "IDST IDS_Trinary_Operator", "y/LC"),
    Property::new("", "Ideo Ideographic", "mgMCZJODleguGgCgwUgoWuLCqDqodBNFJ2mHpBgBhDzD97IsMkoTg3pBgB+oECu0FCxpHPuTitC+QivBr6EFqpI"),
    Property::new("", "Join_C Join_Control", "sgIC"),
    Property::new("", "LOE Logical_Order_Exception", "gyDF7DFw3CDCB6nkBCCBBC"),
    Property::new("", "Math", "rBBQDfBdBBBtBBEBlBBfB4WDCBaCCDvQDtwGBbDLBDBNBOEVFLFhCNEBDCEFSBEBCKBBCGGBDCCCBDBGDOBBkCYBGBCECEgBBBGCOsIIEUC6CBebBBYBLH9NCMKEGECCCDFOBBBCGLIFC5BBBBdEJDwKgCgIgQwBVCG8+zBB3ZGBBiFBQDdBBBdBBBjEBGEhtDCgrwBBvoB1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCkJCyBgwFEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBR0BC+uCJ"),
    Property::new("", "NChar Noncharacter_Code_Point", "wu/BgBuQC+//BC+//BC+//BC+//BC+//BC+//BC+//BC+//BC+//BC+//BC+//BC+//BC+//BC+//BC+//BC+//BC"),
    Property::new("", "Pat_Syn Pattern_Syntax", "hBPKHaEBBaEiBHBBBCBBBCEBEBDBXBfB44HYIPCTBKxJwWgF2TesjBgQgEhMDEZPBtozBClIC"),
    Property::new("", "Pat_WS Pattern_White_Space", "JFSBkDBo8HCYC"),
    Property::new("", "QMark Quotation_Mark", "iBBEBjEBPB86HIZCnwDBpOENDhxzBE9FBEB6CC"),
    Property::new("", "Radical", "g0LaB5CM2G"),
    Property::new("", "RI Regional_Indicator", "mv8Da"),
    Property::new("", "STerm Sentence_Terminal", "hBBMBQBpqBBzED0FBrBD2HB9BBBBDClJCk3BC2YBEClYBmGC9ECtBBFB6JCiLEiFCKCCCdD7FChCCkdBXCJDvlDDyJBNBWCtNB8ndBuICjHBDB+LC2CC/CB4ECzEDwEC5HBmxUBCC7BBDCpFBMBQBhCB03CC9nBFsBE9FC1DE/DDhECGBQC4CCBCsDBqJC1DC1LCFPpDC5HDlQBBB7HC3CCkNC0VCqCCp5SClEBhCCLBpRCoJBmwTBovHB"),
    Property::new("", "SD Soft_Dotted", "pDCkGB5IBeB0BBUBgKBiDBBBpoGBzBBNBDBkEB9EBlNB2GCy5CBl9pDCyBCyBCyBCyBCyBCyBCyBCyBCyBCyBCyBCyBCmkCBxJCaB"),
    Property::new("", "Term Terminal_Punctuation", "hBBKBBBLCDB+ZBIBhQB5BBoCBOBBD0FBrBLBBrHC2BGBIfBlIC0nBCsFBEG3JC1YIlYB8DDnCC9EDDBnBECC6JCiLEiFCKCBDdD7FF+BCkdBXCJDvlDDyJBNBEBKBBCDCsNC7ndCtIDjHF+LC2CC/CB3EDzED/DBQC5HBmxUBCC5BDBEpFBKBBBLCDBhCBCB6hBBwBBmkBBnGB2JC4EGkCG5CE4dFsBE9FHwDE/DDhECGBQC4CFsDBqJC1DDMCmLEDPpDC5HDlQBBB7HC3CCEC+MDtBBlUCqCCrpBF5vRClEBhCDKBpRCnJCmwTBnvHE"),
    Property::new("", "UIdeo Unified_Ideograph", "ggNguGgCgwUuwWCBBBCKBBBBCCD2uhCg3pBgB+oECu0FCxpHPuTitEr6EFqpI"),
    Property::new("", "VS Variation_Selector", "rgGDBBwv5BQw3gawH"),
    Property::new("", "XIDC XID_Continue", "wBKHaEBBavBBKBBBCBFXBfBqOEMOFHBBBR1DBCDDBBGFBBBUBzCBrEBFCmFBmBCBGpBItBBBBCBCBBIbEEdLFqCEmDBICKBTCBQ7BClDO2BEBCBCuBScELFYBHHrCBhECKBTBICCCWBHBBDECJCCCEIBECBFCMKBBBCDBGECCWBHBCBCBCCBBFECCDDBHEBBHQLDBJBDBWBHBCBFCKBDBDCBPECKJHBDBICCCWBHBCBFCJCCCDHDECBFCKBBQCBGDDBEDCBBBCDCDDDMEFDDBECBGBOKQNBDBXBQCJBDBEHCBDBCCECKQEBIBDBXBKBFCJBDBEHCFDBECKBDMNBDBzBBDBFFEHFCKKGBDBSDYBJBBCHDBEGBBBIGKCCN6BFPBKnBCBBBFBYBBBXCFBBBHBKCEgBBXCGKLBBBBBEKBkBEUBSBkBJB5BqCGuCCmBBBFBCrBBtKBECHBBBECpBBEChBBECHBBBECPB5BBECjCCDJJOQQ2CCGDsTCRBaFrCDLHWJWLUMNBDBCM0CDBECCKhBDBLG5CHrBFmCKfBMEMKoBCFLsBEaGLlBcE/BBdCLGKNBIOBfCMUtCDKRJM0DM4BIKDxBCLFrBCDQDBnBF2QCGCmBCGCIBBBBBBBfC1BBHBBDDBHDECGENFDBHPCxBCTBcBNBQNzBNEBDMRBEBCKBBCGGBBBBBBQCEFFEBRpB3zClHGJMmBBBFBC4BHBPYJHBHBHBHBHBHBHBHBgBlQDZPBFCFE2CCCCDB/CFrBB+CRgBwBQgQguGgCt0VjCuBCtIDcUwBEKBzDlBJCnDCyCU3BEBT0BMmCKKGYDBBxBCkBMdDhCOLGfB3BJOCKGXDpCYDCQCFKGCGCGJHBHBrBBOG7DBCCKGk9KMXExBkoIuLCqDmBHMFFMBNBFBBBCBCBsDhBrEG6GSgCC2BoBKGQQQDCYDhBBBBDBBBBBBBB+DTKHaEBBaK6CDGCGCGCDjBMBaBTBCBPCOiB7DlC1BoEBiEdDxBPBfgBNeFrBFeCkBEIBFqB+ECKGkBEkBEoBI0BMLBPBHBCBLBPBHBCD0BM3JJWKIYGBqBBJlCGCBBsBBCDBCXKXJfhCTBCKWKaGamB4BGCgCEBCFIBDBdCDEBgBdDdjBIBeZ2BKWKTNSuDpC3BzBNzBNoBIKGmBDFBX6HqBBCDCQGyBjBKBIhBfWqBVbXJnCfQJ8BHBNZHKG1BBKEEIkBCBJlCEEBNBBjBSBlBGE+BHBBBEBPBKH7BFKGEBICCCWBHBCBFBKCCCDCBGBFHCHDFLKBBCBBmBBKBBCBBEBINCdrCFKEEemCBBIKmF2BCJXGiBhCDBLKmB5BHKGUcbCPEKGH5F7BlDqCVICBCIBCBeBCCJMKmCICuBCIBCb/BIBIqCDBSpCnDI4ChBPKGJBtBBJPKYeCWBOpCHBCBsBDBBCBJIKGGBCBlBBCBGHKGsBEK2HXJRBpBDFNL1CBvC6cmDvDRkGsyChDPwhBQWK78DFnS51G6Bm2B5RHfBKGvCBKGeCFL3BJEMKJVFTwNtBDKmGgCgBZCZsBrCE5BHRgCCBCLHJ2mHpBgBhDzD9vIEBHBCBjJPBdDCBOEIsMkoCrDFNDJHKDCxiEKmQuBCX+QFDGIICHeE0ED7N1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCZBZBfBZBfBZBfBZBfBZBICyBgQ3BEyBIBOBWFBPwiBfGG1GHBRCHBCBFF+BhBBwDtBDOCKEBhKfR6B2OqB2GrBlGfBWICgHHBEBCBPBlGLHpBsCEKmlBEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBR0pDKmgBg3pBgB+oECu0FCxpHPuTitC+QivBr6EFqpImkzVwH"),
    Property::new("", "XIDS XID_Start", "hCaGavBBKBEBFXBfBqOEMOFHBBBhEFBCDDBBGBBDBBBUBzCBrEImFBmBCBGpBnCbEEtBrBjBCBjDBBPCHCKDCBQBBed5CLBYhBJCEBFWEBJBDBXZHLFYBHQqB6B2BDBSBHKPQEICCCWBHBBDEDBQBNCBDOCKBIGECCWBHBCBCBCfEBBTDQJBDBWBHBCBFDBSBPCXBLICCCWBHBCBFDBeCBDPBRBBGDDBEDCBBBCDCDDDMWB0BIBDBXBQDBaDBCCCeBEIBDBXBKBFDBeDBCPCRJBDBpBCBQBFDIDYGFSDYBJBBCH6BwBBBNH6BCBBBFBYBBBKBBKBCFBBVEgBB/BIBkBbFzDrBUBQGEEDBDCHDENMBRmBBBFBCrBBtKBECHBBBECpBBEChBBECHBBBECPB5BBECjClBQQ2CCGDsTCRBaFrCDLHSNTOSONBDP0BjBBEBjC5CHpBBBFmCKfxBeCFLsBEa2BXJ1ByCB9CvBRI2BeNCKsBakBpBDKkBCLFrBCDpBEBGBCDBFgGgC2ICGCmBCGCIBBBBBBBfC1BBHBBDDBHDECGENFDBH0DBNBQNlDBEBCKBBCGGBBBBBBQCEFFEBRpB3zClHGEDCMmBBBFBC4BHBQXJHBHBHBHBHBHBHBHmRDZJHFCFE2CGDB6CBEFrBB+CRgBwBQgQguGgCt0VjCuBCtIDQKCUvBQfCwCnBJCnDCyCURBDBEBXd0BOyB+BGDBBCLcKXZdHvBcBQFBKKFBpBXDBIUXDBDyBBBDCCFCBBBYDCLHDMGCGCGJHBHBrBBOGzDdk9KMXExBkoIuLCqDmBHMFFBBKBNBFBBBCBCBsDhBrEG6GSgCC2BoBK3DBBBDBBBBBBBB+DkBaGaL4BCfDGCGCGCDjBMBaBTBCBPCOiB7DlC1BrIdDxBvBgBNeFmBKeCkBEIBFqB+ESkBEkBEoBI0BMLBPBHBCBLBPBHBCD0BM3JJWKIYGBqBBJlCGCBBsBBCDBCXKXJfhCTBCKWKaGamB4BGCgCBPEBDBdqBdDdjBIBcb2BKWKTNSuDpC3BzBNzBNkBmBcJX6HqBGCQG4BdKBIWqBSuBVbXM1B5BCCBNtBgBZakBdBCBIjBDBMwBOEVBBBjBSBZTC/BHBBBEBPBKHvBmBICCCWBHBCBFDBSBMFeKBBCBBmBBBZBBBsB1BSEUDewBUCBB4FvBpBEkBwBUB7BrBNBnCblBH5FsB0DgCfICBCIBCBYPBBB+CICnBQBBBcBKoBHBVBLuBTBSpCnGhBfJBlBRBxBewDHBCBmBVBZGBCBgBOBXsBkITPBBNBiB8DBvC6cmDvDRkGsyChDPwhBRGZ78DFnS51Gei3B5RHfRvCReSwBQEfVFTwNtBzGgCgBZCZsBrCFBiCNgCCBBOFJ2mHpBgBhDzD9vIEBHBCBjJPBdDCBOEIsMkoCrDFNDJHKm7F1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCZBZBfBZBfBZBfBZBfBZBI05BfGGlI+ByEtBKHQBhKeSsBkPckHeCBvGfBDBCBHCFJCgHHBEBCBPBlG7BkCHB0lBEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBRkqEg3pBgB+oECu0FCxpHPuTitC+QivBr6EFqpI"),
    Property::new("", "Any", "AgggiB"),
    Property::new("", "Assigned", "A4bCGEHBBBUBtMBmBCyBCDB3BIbEGLuIB8BClDO7BCxBCPBcCBBLFiBFtHBICCCWBHBBDECJCCCEIBECBFCZCDBGECCWBHBCBCBCCBBFECCDDBHEBBHRKDBJBDBWBHBCBFCKBDBDCBPECMHHBDBICCCWBHBCBFCJCCCDHDECBFCSKCBGDDBEDCBBBCDCDDDMEFDDBECBGBOVFNBDBXBQCJBDBEHCBDBCCECKHWBDBXBKBFCJBDBEHCFDBECKBDMNBDBzBBDBGEQCaBDBSDYBJBBCHDBEGBBBIGKCDM6BEdlBCBBBFBYBBBXCFBBBHBKCEgBoCBkBEnBBkBBPBNlBmGBBFBC5LBECHBBBECpBBEChBBECHBBBECPB5BBECjCCgBDaG2CCGC9UD5CHWJYJUMNBDBCM+CCKGKGaG5CHrBFmCKfBMEMEBDqBCFLsBEaGLD+BChCBdCLGKGOCuBCMUtCBmFI8BDPD+BFrBCLIrBF2QCGCmBCGCIBBBBBBBfC1BBPBOCGBTCDBJBlDBMCbBNDiBOhBPsEE6UWLV04BC+LFtBBBFBC4BHCOYJHBHBHBHBHBHBHBHB+DiBaB5CM2GawCB2CCnDFrBB+CB2CJwBBtzcD3BJ8KU4FI9GU8BDKG4BImCIMG0DLeDuCBLEhBB3BJOCKCnDYcKGCGCGJHBHB8BE+DCKGk9KMXExBEuzICqDmBHMFFaBFBBBCBCBqUgBqBGzBBTBEEFBnECBB+FDGCGCGCDDHBHKFCMBaBTBCBPCOiB7DFDEtBD4CBNDBvBuBiEdDxBPcEkBJeFrBFeBlBEOqB+ECKGkBEkBEoBI0BLMBPBHBCBLBPBHBCD0BM3JJWKIYGBqBBJlCGCBBsBBCDBCXBoCIJwBTBCFhBDbFbmB4BEUCyBBCFIBDBdCDEKHJHgCgBnBEMJ2BDdCbFaHEMHwCpC3BzBNzBHuBIKGmBDdICwGfBqBBDCCQGIJhBuBIqBWamBcUXJuCEkBJkCKBCZHKG1BBSInBJgDBULSBvB+BHBBBEBPBLG7BFKGEBICCCWBHBCBFBKCCCDCBGBFHCHDFLKBBCBBmBBKBBCBBEBKBCICd8CBFeoCIKmF2BCmBiBlCLKGNT6BGKGUcbCPEX5F8BkDzCMICBCIBCBeBCCMJKmCICuBCLboCIzCNpCHK2CI4CiBOKGJBtBBOKdDgBCWBOpCHBCBsBDBBCBJIKGGBCBlBBCBGHKGsBEK2HZHRBpBDd1CBPyBN7cmDvDBFLkGsyCjDN2iBK78DFnS51G6Bm2B5RHfBKExCBKGeCGKmCKKBHBVFTwN6BmG7CFZCZsBrCE5BHRgCFLHJ2mHpBgBhDzD9vIEBHBCBjJPBdDCBOEIsMkoCrDFNDJHKCI86D9HD0NGXPRPuBCXJ0D8B2HKnBCiGVmC6DUMUM3CJZnE1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCkJC+VPFBPwiBfGG1GHBRCHBCBFF+BhBBwDtBDOCKECgKfR6BFBwOqB2GrBEBgGfBWICgHHBEBCBPBlGCQpBsCEKECxYkCsC9BiGEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBR0BCuIsBEkDMPCPBPBlBKuF4BdNsBEJHCOG6E5eDRDND6GGMEBPME4BIKGoBIeCMECOJnB4KIOCNDLD5BBBEQCMEKHzEBnDlgBg3pBgB+oECu0FCxpHPuTitC+QivBr6EFqpIn8yVBegDgEwHww/B+//BC+//B"),
    Property::new("gc", "C Other", "AgB/ChBNBqWCGEHBBBUBtMBmBCyBCDB3BIbEGRWBgGBwBC7BClDO7BCxBCPBcCBBLFgBHrCBhFBICCCWBHBBDECJCCCEIBECBFCZCDBGECCWBHBCBCBCCBBFECCDDBHEBBHRKDBJBDBWBHBCBFCKBDBDCBPECMHHBDBICCCWBHBCBFCJCCCDHDECBFCSKCBGDDBEDCBBBCDCDDDMEFDDBECBGBOVFNBDBXBQCJBDBEHCBDBCCECKHWBDBXBKBFCJBDBEHCFDBECKBDMNBDBzBBDBGEQCaBDBSDYBJBBCHDBEGBBBIGKCDM6BEdlBCBBBFBYBBBXCFBBBHBKCEgBoCBkBEnBBkBBPBNlBmGBBFBC5LBECHBBBECpBBEChBBECHBBBECPB5BBECjCCgBDaG2CCGC9UD5CHWJYJUMNBDBCM+CCKGKGOBLG5CHrBFmCKfBMEMEBDqBCFLsBEaGLD+BChCBdCLGKGOCuBCMUtCBmFI8BDPD+BFrBCLIrBF2QCGCmBCGCIBBBBBBBfC1BBPBOCGBTCDBJBLFaFxBQCCbBNDiBOhBPsEE6UWLV04BC+LFtBBBFBC4BHCOYJHBHBHBHBHBHBHBHB+DiBaB5CM2GawCB2CCnDFrBB+CB2CJwBBtzcD3BJ8KU4FI9GU8BDKG4BImCIMG0DLeDuCBLEhBB3BJOCKCnDYcKGCGCGJHBHB8BE+DCKGk9KMXExBkoIuLCqDmBHMFFaBFBBBCBCBqUgBqBGzBBTBEEFBnEE+FDGCGCGCDDHBHNCCMBaBTBCBPCOiB7DFDEtBD4CBNDBvBuBiEdDxBPcEkBJeFrBFeBlBEOqB+ECKGkBEkBEoBI0BLMBPBHBCBLBPBHBCD0BM3JJWKIYGBqBBJlCGCBBsBBCDBCXBoCIJwBTBCFhBDbFbmB4BEUCyBBCFIBDBdCDEKHJHgCgBnBEMJ2BDdCbFaHEMHwCpC3BzBNzBHuBIKGmBDdICwGfBqBBDCCQGIJhBuBIqBWamBcUXJuCEkBJ+BBFNZHKG1BBSInBJgDBULSBvB+BHBBBEBPBLG7BFKGEBICCCWBHBCBFBKCCCDCBGBFHCHDFLKBBCBBmBBKBBCBBEBKBCICd8CBFeoCIKmF2BCmBiBlCLKGNT6BGKGUcbCPEX5F8BkDzCMICBCIBCBeBCCMJKmCICuBCLboCIzCNpCHK2CI4CiBOKGJBtBBOKdDgBCWBOpCHBCBsBDBBCBJIKGGBCBlBBCBGHKGsBEK2HZHRBpBDd1CBPyBN7cmDvDBFLkGsyCjDNwhBQWK78DFnS51G6Bm2B5RHfBKExCBKGeCGKmCKKBHBVFTwN6BmG7CFZCZsBrCE5BHRgCFLHJ2mHpBgBhDzD9vIEBHBCBjJPBdDCBOEIsMkoCrDFNDJHKCEg7D9HD0NGXPRPuBCXJ0D8B2HKnBCqCIwDVmC6DUMUM3CJZnE1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCkJC+VPFBPwiBfGG1GHBRCHBCBFF+BhBBwDtBDOCKECgKfR6BFBwOqB2GrBEBgGfBWICgHHBEBCBPBlGCQpBsCEKECxYkCsC9BiGEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBR0BCuIsBEkDMPCPBPBlBKuF4BdNsBEJHCOG6E5eDRDND6GGMEBPME4BIKGoBIeCMECOJnB4KIOCNDLD5BBBEQCMEKHzEBnDlgBg3pBgB+oECu0FCxpHPuTitC+QivBr6EFqpImkzVwHww/F"),
    Property::new("gc", "Cf Format", "tFByqBGWBgGBxBBgMCwCBr5DB8/BFaFxBFBKv03BB5HDhmEBPBi7IQgjiBEvmFIm0rYBegD"),
    Property::new("gc", "Cn Unassigned", "4bCGEHBBBUBtMBmBCyBCDB3BIbEGLuIB8BClDO7BCxBCPBcCBBLFiBFtHBICCCWBHBBDECJCCCEIBECBFCZCDBGECCWBHBCBCBCCBBFECCDDBHEBBHRKDBJBDBWBHBCBFCKBDBDCBPECMHHBDBICCCWBHBCBFCJCCCDHDECBFCSKCBGDDBEDCBBBCDCDDDMEFDDBECBGBOVFNBDBXBQCJBDBEHCBDBCCECKHWBDBXBKBFCJBDBEHCFDBECKBDMNBDBzBBDBGEQCaBDBSDYBJBBCHDBEGBBBIGKCDM6BEdlBCBBBFBYBBBXCFBBBHBKCEgBoCBkBEnBBkBBPBNlBmGBBFBC5LBECHBBBECpBBEChBBECHBBBECPB5BBECjCCgBDaG2CCGC9UD5CHWJYJUMNBDBCM+CCKGKGaG5CHrBFmCKfBMEMEBDqBCFLsBEaGLD+BChCBdCLGKGOCuBCMUtCBmFI8BDPD+BFrBCLIrBF2QCGCmBCGCIBBBBBBBfC1BBPBOCGBTCDBJBlDBMCbBNDiBOhBPsEE6UWLV04BC+LFtBBBFBC4BHCOYJHBHBHBHBHBHBHBHB+DiBaB5CM2GawCB2CCnDFrBB+CB2CJwBBtzcD3BJ8KU4FI9GU8BDKG4BImCIMG0DLeDuCBLEhBB3BJOCKCnDYcKGCGCGJHBHB8BE+DCKGk9KMXExBEuzICqDmBHMFFaBFBBBCBCBqUgBqBGzBBTBEEFBnECBB+FDGCGCGCDDHBHKFCMBaBTBCBPCOiB7DFDEtBD4CBNDBvBuBiEdDxBPcEkBJeFrBFeBlBEOqB+ECKGkBEkBEoBI0BLMBPBHBCBLBPBHBCD0BM3JJWKIYGBqBBJlCGCBBsBBCDBCXBoCIJwBTBCFhBDbFbmB4BEUCyBBCFIBDBdCDEKHJHgCgBnBEMJ2BDdCbFaHEMHwCpC3BzBNzBHuBIKGmBDdICwGfBqBBDCCQGIJhBuBIqBWamBcUXJuCEkBJkCKBCZHKG1BBSInBJgDBULSBvB+BHBBBEBPBLG7BFKGEBICCCWBHBCBFBKCCCDCBGBFHCHDFLKBBCBBmBBKBBCBBEBKBCICd8CBFeoCIKmF2BCmBiBlCLKGNT6BGKGUcbCPEX5F8BkDzCMICBCIBCBeBCCMJKmCICuBCLboCIzCNpCHK2CI4CiBOKGJBtBBOKdDgBCWBOpCHBCBsBDBBCBJIKGGBCBlBBCBGHKGsBEK2HZHRBpBDd1CBPyBN7cmDvDBFLkGsyCjDN2iBK78DFnS51G6Bm2B5RHfBKExCBKGeCGKmCKKBHBVFTwN6BmG7CFZCZsBrCE5BHRgCFLHJ2mHpBgBhDzD9vIEBHBCBjJPBdDCBOEIsMkoCrDFNDJHKCI86D9HD0NGXPRPuBCXJ0D8B2HKnBCiGVmC6DUMUM3CJZnE1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCkJC+VPFBPwiBfGG1GHBRCHBCBFF+BhBBwDtBDOCKECgKfR6BFBwOqB2GrBEBgGfBWICgHHBEBCBPBlGCQpBsCEKECxYkCsC9BiGEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBR0BCuIsBEkDMPCPBPBlBKuF4BdNsBEJHCOG6E5eDRDND6GGMEBPME4BIKGoBIeCMECOJnB4KIOCNDLD5BBBEQCMEKHzEBnDlgBg3pBgB+oECu0FCxpHPuTitC+QivBr6EFqpIn8yVBegDgEwHww/B+//BC+//BC"),
    Property::new("gc", "Co Private_Use", "gg4BgoGg4hc+//BC+//B"),
    Property::new("gc", "Cs Surrogate", "gg2BggC"),
    Property::new("gc", "LC Cased_Letter", "hCaGa6BBKXBfBjGBEEwGCagGECCDDBBGBBDBBBUBzCBrEImFBmBJpB34CmBBBFBCrBCDgV2CCGikCLFrBCDgCsB/BNBiBlD2ICGCmBCGCIBBBBBBBfC1BBHBBDDBHDECGENFDBHlIBEBCKBBDFGBBBBBBEBGEBCEFFEB0BC7zC8DCnDGEDCMmBBBFByoeuBScmEuCBXDEBtCYCDB1ZrBFJHwCg6THMFpgBaGallBwCgDkBEkB0DLBPBHBCBLBPBHBCj2BzBNzB9CWKW64CgCgrVgCgBZCZspZ1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCZBZBfBZBfBZBfBZBfBZBI05BKBUGG1uCkC"),
    Property::new("gc", "Mc Spacing_Mark", "joCB3BBCDIEBCyBC6BDGCCCKBrBB6BDiCB6BDIBBC1BC6BBBBGCCCKBmDCBCDDBDKBpBD9BE9BC6BBBFCCBCJCcBOC6BDFDBDKBqBCrCDGISCqKC/BBrFCEBGBCCZCKDCHVCCGCBKD4zBBeBhEBHIBC6KECDECBGgHC6BBBBJBBCIGxEBwBBFBBFBC9BBeBECCB8BBCDBBDCwBIICrFBVB25ECz/dCCB4CCyBQuECvBBwBCECCDuDCCCYBtBBBBtDBCCFBtHCBCBCBBzgZBBB/DBtBDECzDBYC7BBwBDJCNB9CDDCBBqFDfC6BCBECCCDJBKC0CDHBCBBEBCBBlDDICDBqDDGBBECBtHDGECBxDDICBBtDBBCGBnDBBCEBlIDJB3HGBCEBCBBBuEDIEEB0CBdC+BBpGBDBBBnGBOBqDBHBCB1GFECBB+KCMBwBCICBBovQDkxD3BoDCzrYCGG"),
    Property::new("gc", "Me Enclosing_Mark", "okBC0xFB+wBEBDrshBD"),
    Property::new("gc", "Mn Nonspacing_Mark", "gYwDzIFpItBBBBCBCBBoCLwBVQBlDHCGCCBEjBBeb7CL6BJJBYEBJBDBFrBD7BJqBYBgB3BBBBEIEBDHKCdB6BBEEIBUCaBCC5BBECECCDDBeCDBLC5BBEFBCEBUCWGBB6BBCBBEIBHCLCeB9BBMByBBDB3BBBDFDBEHCLCdB6BBCBGBFCUCcC5BCEEIBUCdBoCBHDBB6CBCHMIiDBCJLHpCCbBBBBB3BOBFBCFLBkBJBmDEBGBCCCZCEDQENBCCGBPB/VDydDdCeCeCgCCBHIBCLJBtBDBB1DCiBB2DDECJBGD7GCCB6BBBHBBBBCIGKCBwBOBfCMUEwBBBFBBFBoBJMCgBECCBD4BBBCDBBD6BICC4EDBNBHEBGBDCmGgCwWNEBDM+/CDtEBgDgBqRErDC0udBEKgBCwCCwIBDBEBZCFB3ECaSNBmBIZLuBDwBBCECCnBBjCGCCCCMBIBvBBzBBBDCCFCBBqBCIBuHBCBEBw5TBhXQQQteBiHB1EFm0BDBCFEoBDEBlFC9REhCF9JCtCGmCLxBE7DB2BPpBBCCKDxBECCHB9BDkBFBI+BBMC0BJKECB/CDCBBCGBCB9EBDIVC5BCDBlBHDFmCGNBBBBBOC1CICDBBXB0CGBBECBCuHEGCBCbC1CICBBCqDBBBCGBBlDBBBCEBFjIJBCgICBBEBwEECCEBgBKoBGCEIBJGCDuBNBCmGBBDBBpGHBGBByCWCHBCBC6DGDBBCBHBBoCCDBBB7KCLC0BFFBBBXBlnFBGPomLMDDguCF7BH4gBB/BExCB4lTChzEuBCXgRDRICHeE0ED79B3BEyBIBOBWFBPwqBHBRCHBCBFkDBgFH3LB9BE8PE+HCzHBCBHCFB6OHtDH19lYwH"),
    Property::new("gc", "Pc Connector_Punctuation", "/CB/+HCTB+u3BCYDvHB"),
    Property::new("gc", "Pd Dash_Punctuation", "tBB8qBBzBBhyDBlgBBpgCGhwDBCBfCEBcB+NBTBvDBwszBClBBKBpFBgzDB+JB"),
    Property::new("gc", "Pe Close_Punctuation", "pBBzBBfB91DBBB+6BBptCB3BBPB6TBBBeB+hBBBBBBBBBBBBBBwCBgBBBBBBBBBB0MBBBBBBBBBBBBBBBBBBBBBgCBBBhBBlhBBBBBBBBsBBBBBBBBsNBBBBBBBBBDBBBBBBBCC+ozBB5GBdBBBBBBBBBBBBBBBDBRBBBBBqFBzBBfBCBCB"),
    Property::new("gc", "Pf Final_Punctuation", "7FB96HBDBcBouDBBBEBCBPBDB"),
    Property::new("gc", "Pi Initial_Punctuation", "rFBs7HBCCCBZBouDBBBEBCBPBDB"),
    Property::new("gc", "Po Other_Punctuation", "hBDBDCBBBBCKCDCbBkCBFBOCHB+VBIByOGpBB2BBCBCBsBCUCBCNBBDqCEmDBrBOpHD2BPfBlICKBsEB4DB5DBmMBMBvLB6CBKCoFPBBwDBqCFECvDGrFBkTJlYB8DDnCC9EDBDlBGBE5JC4GCgEHBGgFCKHcD8DE7BF+BCgCILBiaCIIIJCECDDLBBBK6kDEBCwDBvECEDCBCJBCBBCCKFBKCEBBBNCDsND5BB9FBigdCtIDjDBKBzDG8LE2CCoBDBBxBCvBBhDNQC8DE+DCQC5HBkxUHCBWBUCCEDDBEHDGBBC1EDBDCBBBBCKCDCbBkBBCC6MD8UBwBB+MBnXBnGBfBwIJmBBwDHiCH5CEzZBkEFsBE9FHtDCBE+DEwBCvCEEBNBBD4CGrDBqJCBCyDFKCBBoDB6HXpDDcNsCBiED8HBoID7EB8CIzCDBF9CK3GB/CFqBClUCqCNvFBwjBF87CC7zOClEBhCFIBoRDnJEnKB8lTBnvHFz7CB+aC"),
    Property::new("gc", "Ps Open_Punctuation", "oBByBBfB+1DBBB+6BB+rCBDBmBB3BBPB6TBBBeB+hBBBBBBBBBBBBBBwCBgBBBBBBBBBB0MBBBBBBBBBBBBBBBBBBBBBgCBBBhBBlhBBBBBBBBZBSBBBBBBBsNBBBBBBBBBDBBBBBBBCBhpzBB3GBdBBBBBBBBBBBBBBBDBRBBBBBqFByBBfBDBCB"),
    Property::new("gc", "Sc Currency_Symbol", "kBB9DEpnBB7DByPCyPCHB1HBnIBlSB7sCBkmCiB27hBBjuVBsDB6EB7GCDC2/HE+4wBBwtCB"),
    Property::new("gc", "Sk Modifier_Symbol", "+CBBBnCBGBEBDBpQEMOFHBBBR1DBOCioBB05FBBDLDNDNDNC8kECjzdXJCnDCweBOCmiUR7bBBBiFB3g9BF"),
    Property::new("gc", "Sm Math_Symbol", "rBBQD9BBBBtBBEBlBBfB+XBvQD7xGBNBnBDNDrEBnBFGBkCFFCEBCBCBHBfCCBBBfsIgBC6CBeZoBG1OBJB2BIvDBwKFCfKQgIjEW/BEgBCiIwBVCG8+zBB4ZBBDkFBQD9BBBBjEBGEhtDCgrwBBw+BBZBfBZBfBZBfBZBfBZBs5FC+uCJ"),
    Property::new("gc", "So Other_Symbol", "mFBCBEBBBxeBqIC/DCuGBKBTC3HBjQB1LBiEGBBkEBvGBpBBnMDPBBDCGUBBBBBlEIBGBCFElGCwXKzWByWB9EiBhLKJJjsBCBEBCKBBCGGBBBBBBEBLCOBBCBB6BCJFCEBCBCBHBfCCBBBfsIIEUCHCxCBeZoBGoCWLxCuCW3FBJB2BIvDB4HsBsBgCgIgQwBVCGnBCqElHGlLCuBaB5CM2GaQEBNCMBVCGCwKCEKgBmBJBQfLeIBPgBKnBPgKguGgCw0V3BhbEKCBB9RDpqUQtLQgCC2BItBDkPBDBECNC5JJ5BRCDBNDBvBtB6zBCvSBogBImjCB1kCIERq6SEFB2qUBj7DwHKDD0NGXPQgD0D8B2HKnBC8BFDWCHeE9BViCDB6F3CplBgQ3BEyBIBOBCo2BB86CBhEBxWsBEkDMPCPBPBlBXhF4BdNsBEJHCOG6E7HF5WDRDND6GGMEBPME4BIKGoBIeCMEC+B4KIOCNDLD5BBBEQCMEKHzEB8CKB"),
    Property::new("gc", "Zl Line_Separator", "ohIB"),
    Property::new("gc", "Zp Paragraph_Separator", "phIB"),
    Property::new("sc", "Zyyy Common", "AhCaGavBBPBFXBfBhOnBFFCU0DBJBGBBB9TBGBOBDBgBB8EBkQBhEC5mBB1MEiJBvvBDnCCrGCBBtmBBNBHEBGBDCBlYMC3CBLDLBPRiB+BmBBDCGBbBRpBDE6UWLVgdgI0TCqEgQ+CyMVBBBZPIEE7CCDB6CCzEQgBmBJBwBgCfxCvBB4CoFguGgCgoWiBmDDlFK0HBgFBrMBOCyuUCwGKWjBBTBEzEBBgBaGaLKBtBCgCHBHKFiIDEtBDJwCNzBtBkHbktuBE86D9HD0NGXPR/C0D8B2HKnBC+BDRICHeE9B1GUMUM3CJZnE1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCkJCyBxjFkCsC9BiWsBEkDMPCPBPBlBKuF4BaBCNsBEJHCOG6E5eDRDND6GGMEBPME4BIKGoBIeCMECOJnB4KIOCNDLD5BBBEQCMEKHzEBnDmghYBegD"),
    Property::new("scx", "Zyyy Common", "AhCaGavBBMBCBFXBfBhODBKBBDBBJBBBGFFCU+DBGBBB9TB3GBkQB8qBB1MEnhEMChBBfBKBCBHBLDLBPRiB+BmBBDCGBbBRpBDE6UWLVgdgI0TCqEgQXBYCKBEBBBaiNBDBNBNBVBxQYfBxBPMEhFKFgDfBguGgCooWamDDweBOCk1UKWVCMBTBEzEBBgBaGaG/DHBHKFyMNzBtBjwyB9HD0NGXPR/C0D8B2HKnBC+BDRICHeE9B1GUMUM3CbHnE1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCkJCyBxjFkCsC9BiWsBEkDMPCPBPBlBKuF4BaBCNsBEJXG6E5eDRDND6GGMEBPME4BIKGoBIeCMECOJnB4KIOCNDLD5BBBEQCMEKHzEBnDmghYBegD"),
    Property::new("sc", "Zinh Inherited Qaai", "gYwD1ICkOLaBgXE7qEuBCMkPDBNBHEBGBDCmGgCsQCiGhB55DErDClrzBQQOveBiHB6iEBk+uBuBCXgRDRICHeEy6rYwH"),
    Property::new("scx", "Zinh Inherited Qaai", "vYBCBBPDHCBCQBCBSBFBEwvBC7qEuBCM2W2BBBBFsQCiGgBwo3BQQOveBiozBuBCXgRDRICHeEy6rYwH"),
    Property::new("sc", "Arab Arabic", "gwBFBGBOBDBgBBKLaBsDBiBwCwBwHiBFrCBdwy8BuPCwEgBQwDFBnEj7DfjCGIJhBGg43BEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBR0BC"),
    Property::new("scx", "Arab Arabic", "gwBFB3GBiBwCwBwHiBFrCBdv6FBxvDBuozBgUgBQwDFBnEjfck7CfjCGIJhBGg43BEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBR0BC"),
    Property::new("sc", "Armn Armenian", "xpBmBCyBCDjs9BF"),
    Property::new("scx", "Armn Armenian", "oYBoRmBCyBCDjs9BF"),
    Property::new("sc", "Beng Bengali", "gsCEBICCCWBHBBDECJCCCEIBECBFCZ"),
    Property::new("scx", "Beng Bengali", "8VB00BCRCaEBICCCWBHBBDECJCCCEIBECBFCZx2EBBBCCBBIBIBCBEBCD5/iBB"),
    Property::new("sc", "Bopo Bopomofo", "qXC5wLrBwDgB"),
    Property::new("scx", "Bopo Bopomofo", "nWBBDNBQC1oLDEKBNKECBGBjGBJrBwDgBlkzBC6IF"),
    Property::new("sc", "Cher Cherokee", "g9E2CCGy7lBwC"),
    Property::new("scx", "Cher Cherokee", "gYDBBGCWCLCujE2CCGy7lBwC"),
    Property::new("sc", "Copt Coptic Qaac", "ifOwkK0DFH"),
    Property::new("scx", "Copt Coptic Qaac", "3FBoSBDCBBsDCsDOwkK0DFH3IBom1Bc"),
    Property::new("scx", "Cyrl Cyrillic", "8VBjCDBBBBBBCBFBuHwJw6FLgFBsCB/DBn/DgBjCB8/dgDu8VCgw4B+BhBB"),
    Property::new("sc" | "scx", "Dsrt Deseret", "gghCwC"),
    Property::new("sc", "Deva Devanagari", "goCxCEPCag7nBgBgwcK"),
    Property::new("scx", "Deva Devanagari", "8VBjyBzCCrBw6EnBBC2fB/5hBKmFgBgwcK"),
    Property::new("sc", "Ethi Ethiopic", "gwEpCBECHBBBECpBBEChBBECHBBBECPB5BBECjCCgBDamvGXJHBHBHBHBHBHBHBHipfGCGCGJHBHxlvCHBEBCBP"),
    Property::new("scx", "Ethi Ethiopic", "uYBx3DpCBECHBBBECpBBEChBBECHBBBECPB5BBECjCCgBDamvGXJHBHBHBHBHBHBHBHipfGCGCGJHBHxlvCHBEBCBP"),
    Property::new("sc", "Geor Georgian", "glEmBBBFBCrBBEw8CrBCDgiEmBBBFB"),
    Property::new("scx", "Geor Georgian", "3FBxmBB24CmBBBFBCwBw8CrBCD6cBllDmBBBFBjIB"),
    Property::new("sc", "Goth Gothic", "w5gCb"),
    Property::new("scx", "Goth Gothic", "3FBsSCCBoBB+//Bb"),
    Property::new("scx", "Grek Greek", "3FBoSCCBBBBBKBuBBCBqBICEBBEBBBBDBBBUB/BOQmpGFyBFEF0CD+JWCGCmBCGCIBBBBBBBfC1BBPBOCGBTCDBJ+CBoGB+xiBB6uVvCRB/i0BmC"),
    Property::new("sc", "Gujr Gujarati", "h0CDBJBDBWBHBCBFCKBDBDCBPECMHH"),
    Property::new("scx", "Gujr Gujarati", "xqCCRC7IDBJBDBWBHBCBFCKBDBDCBPECMHHwpnBK"),
    Property::new("sc", "Guru Gurmukhi", "hwCDBGECCWBHBCBCBCCBBFECCDDBHEBBHR"),
    Property::new("scx", "Guru Gurmukhi", "xqCCRC7EDBGECCWBHBCBCBCCBBFECCDDBHEBBHR5tnBK"),
    Property::new("scx", "Hani Han", "3FBouLaB5CM2GaQBDBNBNBNCBGJ7FB0EQgBmBJBwBoB4BxBPMzBB4CZKFgDfBguGgCgwUg4BI4vUuLCqDrbC6IF8jcCMHp7YS+2HCutDg3pBgB+oECu0FCxpHPuTitC+QivBr6EFqpI"),
    Property::new("sc", "Hang Hangul", "goEgIuxHChI+CxDfhCfh3ddjUk9KMXExBk9JfDGCGCGCD"),
    Property::new("scx", "Hang Hangul", "goEgIhwHDEKBNODGBjGB1B+CxDfhCfh3ddjUk9KMXExBpyJC6IF6BfDGCGCGCD"),
    Property::new("sc", "Hebr Hebrew", "xsB3BIbEGop9BaBFBBBCBCBK"),
    Property::new("scx", "Hebr Hebrew", "nYCoU3BIbEGop9BaBFBBBCBCBK"),
    Property::new("scx", "Hira Hiragana", "hgMDEKBNQGBBECD2CCI6CCoqzBC6IFKBtBChjsB/ISBdDtlQB"),
    Property::new("sc", "Knda Kannada", "gkDNBDBXBKBFCJBDBEHCFDBECKBD"),
    Property::new("scx", "Knda Kannada", "xqCCRC6YNBDBXBKBFCJBDBEHCFDBECKBD8+DBBCGBXBBB75iBG"),
    Property::new("scx", "Kana Katakana", "lYBdB9mLDEKBNQGBBEC7CEDgDwHQwGvBB4Ct3yBC6I/BwisBEBHBCBB/IDyBBOE"),
    Property::new("sc" | "scx", "Khmr Khmer", "g8F+CCKGKmPgB"),
    Property::new("sc" | "scx", "Laoo Lao", "h0DCBBBFBYBBBXCFBBBHBKCE"),
    Property::new("scx", "Latn Latin", "hCaGavBBMBCBFXBfBhODBKBBDBBJBBBGFbPBCBBPDHCBCmBBFBEN1ICqmBCo9BBkgDmBGxBFEFNBmC5BBHgIvJBhCBNBQNzCB5BCGBbBRpB32CgB3MBoneIamDDyCUPuJBhQrBBJBE28TH6gBaGalhCGBqBBJl61BfGG"),
    Property::new("sc", "Mlym Malayalam", "goDNBDBzBBDBGEQCa"),
    Property::new("scx", "Mlym Malayalam", "xqCCRC6cNBDBzBBDBGEQCa66DBXB95iBD"),
    Property::new("sc", "Mong Mongolian", "ggGCCBBUG5CHrB1t/BN"),
    Property::new("scx", "Mong Mongolian", "ggGaG5CHrBk8BBx+DCFE0y5BN"),
    Property::new("sc", "Mymr Myanmar", "ggEgFgqmBfhDgBwibU"),
    Property::new("scx", "Mymr Myanmar", "ggEgFukmBBxFfhDgBwibU"),
    Property::new("sc" | "scx", "Ogam Ogham", "g0Fd"),
    Property::new("sc" | "scx", "Ital Old_Italic", "g4gCkBJD"),
    Property::new("sc", "Orya Oriya", "h4CDBICCCWBHBCBFCJCCCDHDECBFCS"),
    Property::new("scx", "Orya Oriya", "xqCCRC7MDBICCCWBHBCBFCJCCCDHDECBFCSirEBXB"),
    Property::new("sc", "Runr Runic", "g1FrCDL"),
    Property::new("scx", "Runr Runic", "g1F5C"),
    Property::new("sc", "Sinh Sinhala", "hsDDBSDYBJBBCHDBEGBBBIGKCDs/gCU"),
    Property::new("scx", "Sinh Sinhala", "krCC7gBDBSDYBJBBCHDBEGBBBIGKCD93DBun9BU"),
    Property::new("sc", "Syrc Syriac", "g4BOB8BCDwIL"),
    Property::new("scx", "Syrc Syriac", "jYCCCBBYDHCBC6WBOCCBgBBKLaBvEOB8BCDwILtsFBBB"),
    Property::new("sc", "Taml Tamil", "i8CCBGDDBEDCBBBCDCDDDMEFDDBECBGBOVl+kCyBNB"),
    Property::new("scx", "Taml Tamil", "xqCCRC8QCBGDDBEDCBBBCDCDDDMEFDDBECBGBOV/mEB4gjBBtwaBBB3BCjkDyBNB"),
    Property::new("sc", "Telu Telugu", "ggDNBDBXBQCJBDBEHCBDBCCECKHJ"),
    Property::new("scx", "Telu Telugu", "xqCCRC6UNBDBXBQCJBDBEHCBDBCCECKHJ1iECBBBBXB"),
    Property::new("sc", "Thaa Thaana", "g8ByB"),
    Property::new("scx", "Thaa Thaana", "swBBOCCBgCK2IyBgy9BBKB"),
    Property::new("sc", "Thai", "hwD6BFc"),
    Property::new("scx", "Thai", "8VBaBrBBtBBv2C6BFc"),
    Property::new("sc", "Tibt Tibetan", "g4DoCBkBEnBBkBBPBHEC"),
    Property::new("scx", "Tibt Tibetan", "g4DoCBkBEnBBkBBPBHECthIE"),
    Property::new("sc" | "scx", "Cans Canadian_Aboriginal", "ggFgUwRmC6tgCQ"),
    Property::new("sc", "Yiii Yi", "ggoBtkBD3B"),
    Property::new("scx", "Yiii Yi", "hgMCFKCI/GBk4btkBD3B60WF"),
    Property::new("sc", "Tglg Tagalog", "g4FWJB"),
    Property::new("scx", "Tglg Tagalog", "g4FWJBVC"),
    Property::new("sc", "Hano Hanunoo", "g5FV"),
    Property::new("scx", "Hano Hanunoo", "g5FX"),
    Property::new("sc", "Buhd Buhid", "g6FU"),
    Property::new("scx", "Buhd Buhid", "15FCJU"),
    Property::new("sc", "Tagb Tagbanwa", "g7FNBDBC"),
    Property::new("scx", "Tagb Tagbanwa", "15FCpBNBDBC"),
    Property::new("sc" | "scx", "Brai Braille", "ggKgI"),
    Property::new("sc", "Cprt Cypriot", "ggiCGCBBsBBCDBCB"),
    Property::new("scx", "Cprt Cypriot", "gogCDEtBDJg2BGCBBsBBCDBCB"),
    Property::new("sc", "Limb Limbu", "goGfBMEMEBDM"),
    Property::new("scx", "Limb Limbu", "lrCB68DfBMEMEBDM"),
    Property::new("sc", "Linb Linear_B", "gggCMBaBTBCBPCOiB7D"),
    Property::new("scx", "Linb Linear_B", "gggCMBaBTBCBPCOiB7DFDEtBDJ"),
    Property::new("sc" | "scx", "Osma Osmanya", "gkhCeCK"),
    Property::new("sc", "Shaw Shavian", "wihCwB"),
    Property::new("scx", "Shaw Shavian", "3FB48gCwB"),
    Property::new("sc", "Tale Tai_Le", "wqGeCF"),
    Property::new("scx", "Tale Tai_Le", "gYCFCDBzpDKmoCeCF"),
    Property::new("sc" | "scx", "Ugar Ugaritic", "g8gCeBB"),
    Property::new("sc" | "scx", "Hrkt Katakana_Or_Hiragana", ""),
    Property::new("sc", "Bugi Buginese", "gwGcCC"),
    Property::new("scx", "Bugi Buginese", "gwGcCCv9jBB"),
    Property::new("sc", "Glag Glagolitic", "ggLgDg9sDHBRCHBCBF"),
    Property::new("scx", "Glag Glagolitic", "3FBrSBBB+LBCBhIBx7CB+6DBl9CgDjPBrheBwsuCHBRCHBCBF"),
    Property::new("sc" | "scx", "Khar Kharoshthi", "gwiCEBCFIBDBdCDEKHJ"),
    Property::new("sc", "Sylo Syloti_Nagri", "ggqBtB"),
    Property::new("scx", "Sylo Syloti_Nagri", "krCCgEKwwnBtB"),
    Property::new("sc" | "scx", "Talu New_Tai_Lue", "gsGsBEaGLDC"),
    Property::new("sc", "Tfng Tifinagh", "wpL4BHCOB"),
    Property::new("scx", "Tfng Tifinagh", "iYBBBBEZBswK4BHCOB"),
    Property::new("sc" | "scx", "Xpeo Old_Persian", "g9gCkBEO"),
    Property::new("sc" | "scx", "Bali Balinese", "g4GtCByB"),
    Property::new("sc" | "scx", "Batk Batak", "g+G0BIE"),
    Property::new("sc" | "scx", "Brah Brahmi", "ggkCuCEkBJB"),
    Property::new("sc" | "scx", "Cham", "gwqB3BJOCKCE"),
    Property::new("sc" | "scx", "Egyp Egyptian_Hieroglyphs", "ggsC2iBK78D"),
    Property::new("sc" | "scx", "Hmng Pahawh_Hmong", "g46CmCKKBHBVFT"),
    Property::new("sc", "Hung Old_Hungarian", "gkjCzBNzBHG"),
    Property::new("scx", "Hung Old_Hungarian", "6iIBCBzuDBPB+x3BzBNzBHG"),
    Property::new("sc", "Java Javanese", "gsqBuCCKEC"),
    Property::new("scx", "Java Javanese", "gsqBuCBLEC"),
    Property::new("sc", "Kali Kayah_Li", "goqBuBBB"),
    Property::new("scx", "Kali Kayah_Li", "goqBwB"),
    Property::new("sc" | "scx", "Lepc Lepcha", "ggH4BDPDD"),
    Property::new("sc", "Lina Linear_A", "gwhC3JJWKI"),
    Property::new("scx", "Lina Linear_A", "nogCtBsmB3JJWKI"),
    Property::new("sc", "Mand Mandaic", "giCcCB"),
    Property::new("scx", "Mand Mandaic", "gyBB/PcCB"),
    Property::new("sc", "Mero Meroitic_Hieroglyphs", "gsiCgB"),
    Property::new("scx", "Mero Meroitic_Hieroglyphs", "9iIBip6BgB"),
    Property::new("sc", "Nkoo Nko", "g+B7BCD"),
    Property::new("scx", "Nkoo Nko", "swBBOBDBgN7BCD+p9BC"),
    Property::new("sc", "Orkh Old_Turkic", "ggjCpC"),
    Property::new("scx", "Orkh Old_Turkic", "6iIB1uDBvu3BpC"),
    Property::new("sc", "Perm Old_Permic", "w6gCrB"),
    Property::new("scx", "Perm Old_Permic", "3FBoSBFDKBvLBs2/BrB"),
    Property::new("sc", "Phag Phags_Pa", "giqB4B"),
    Property::new("scx", "Phag Phags_Pa", "igGCBBphCBy+DB9he4B"),
    Property::new("sc" | "scx", "Phnx Phoenician", "goiCcDB"),
    Property::new("sc" | "scx", "Plrd Miao", "g47CrCE5BHR"),
    Property::new("sc" | "scx", "Vaii Vai", "gopBsJ"),
    Property::new("sc" | "scx", "Xsux Cuneiform", "ggoC6cmDvDBFLkG"),
    Property::new("sc" | "scx", "Zzzz Unknown", "4bCGEHBBBUBtMBmBCyBCDB3BIbEGLuIB8BClDO7BCxBCPBcCBBLFiBFtHBICCCWBHBBDECJCCCEIBECBFCZCDBGECCWBHBCBCBCCBBFECCDDBHEBBHRKDBJBDBWBHBCBFCKBDBDCBPECMHHBDBICCCWBHBCBFCJCCCDHDECBFCSKCBGDDBEDCBBBCDCDDDMEFDDBECBGBOVFNBDBXBQCJBDBEHCBDBCCECKHWBDBXBKBFCJBDBEHCFDBECKBDMNBDBzBBDBGEQCaBDBSDYBJBBCHDBEGBBBIGKCDM6BEdlBCBBBFBYBBBXCFBBBHBKCEgBoCBkBEnBBkBBPBNlBmGBBFBC5LBECHBBBECpBBEChBBECHBBBECPB5BBECjCCgBDaG2CCGC9UD5CHWJYJUMNBDBCM+CCKGKGaG5CHrBFmCKfBMEMEBDqBCFLsBEaGLD+BChCBdCLGKGOCuBCMUtCBmFI8BDPD+BFrBCLIrBF2QCGCmBCGCIBBBBBBBfC1BBPBOCGBTCDBJBlDBMCbBNDiBOhBPsEE6UWLV04BC+LFtBBBFBC4BHCOYJHBHBHBHBHBHBHBHB+DiBaB5CM2GawCB2CCnDFrBB+CB2CJwBBtzcD3BJ8KU4FI9GU8BDKG4BImCIMG0DLeDuCBLEhBB3BJOCKCnDYcKGCGCGJHBHB8BE+DCKGk9KMXExBkoIuLCqDmBHMFFaBFBBBCBCBqUgBqBGzBBTBEEFBnECBB+FDGCGCGCDDHBHKFCMBaBTBCBPCOiB7DFDEtBD4CBNDBvBuBiEdDxBPcEkBJeFrBFeBlBEOqB+ECKGkBEkBEoBI0BLMBPBHBCBLBPBHBCD0BM3JJWKIYGBqBBJlCGCBBsBBCDBCXBoCIJwBTBCFhBDbFbmB4BEUCyBBCFIBDBdCDEKHJHgCgBnBEMJ2BDdCbFaHEMHwCpC3BzBNzBHuBIKGmBDdICwGfBqBBDCCQGIJhBuBIqBWamBcUXJuCEkBJkCKBCZHKG1BBSInBJgDBULSBvB+BHBBBEBPBLG7BFKGEBICCCWBHBCBFBKCCCDCBGBFHCHDFLKBBCBBmBBKBBCBBEBKBCICd8CBFeoCIKmF2BCmBiBlCLKGNT6BGKGUcbCPEX5F8BkDzCMICBCIBCBeBCCMJKmCICuBCLboCIzCNpCHK2CI4CiBOKGJBtBBOKdDgBCWBOpCHBCBsBDBBCBJIKGGBCBlBBCBGHKGsBEK2HZHRBpBDd1CBPyBN7cmDvDBFLkGsyCjDN2iBK78DFnS51G6Bm2B5RHfBKExCBKGeCGKmCKKBHBVFTwN6BmG7CFZCZsBrCE5BHRgCFLHJ2mHpBgBhDzD9vIEBHBCBjJPBdDCBOEIsMkoCrDFNDJHKCI86D9HD0NGXPRPuBCXJ0D8B2HKnBCiGVmC6DUMUM3CJZnE1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCkJC+VPFBPwiBfGG1GHBRCHBCBFF+BhBBwDtBDOCKECgKfR6BFBwOqB2GrBEBgGfBWICgHHBEBCBPBlGCQpBsCEKECxYkCsC9BiGEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBR0BCuIsBEkDMPCPBPBlBKuF4BdNsBEJHCOG6E5eDRDND6GGMEBPME4BIKGoBIeCMECOJnB4KIOCNDLD5BBBEQCMEKHzEBnDlgBg3pBgB+oECu0FCxpHPuTitC+QivBr6EFqpIn8yVBegDgEwHww/F"),
    Property::new("sc", "Cari Carian", "g1gCxB"),
    Property::new("scx", "Cari Carian", "3FBi9HBCBzuDBuj1BxB"),
    Property::new("sc" | "scx", "Lana Tai_Tham", "gxG/BBdCLGKGO"),
    Property::new("sc", "Lyci Lycian", "g0gCd"),
    Property::new("scx", "Lyci Lycian", "6iIBlx4Bd"),
    Property::new("sc", "Lydi Lydian", "gpiCaFB"),
    Property::new("scx", "Lydi Lydian", "3FB5rLBu32BaFB"),
    Property::new("sc" | "scx", "Olck Ol_Chiki", "wiHwB"),
    Property::new("sc" | "scx", "Rjng Rejang", "wpqBkBLB"),
    Property::new("sc" | "scx", "Saur Saurashtra", "gkqBmCIM"),
    Property::new("sc" | "scx", "Sgnw SignWriting", "gg2DsUPFBP"),
    Property::new("sc" | "scx", "Sund Sundanese", "g8GgCgII"),
    Property::new("sc" | "scx", "Mtei Meetei_Mayek", "g3qBXpGuBCK"),
    Property::new("sc" | "scx", "Armi Imperial_Aramaic", "giiCWBJ"),
    Property::new("sc", "Avst Avestan", "g4iC2BDH"),
    Property::new("scx", "Avst Avestan", "3FB4rLCum3B2BDH"),
    Property::new("sc", "Cakm Chakma", "gokC1BBS"),
    Property::new("scx", "Cakm Chakma", "mvCKwyBK2lgC1BBS"),
    Property::new("sc", "Kthi Kaithi", "gkkCjCKB"),
    Property::new("scx", "Kthi Kaithi", "mrCKhmJB+veKmiajCKB"),
    Property::new("sc", "Mani Manichaean", "g2iCnBEM"),
    Property::new("scx", "Mani Manichaean", "gyBB/jhCnBEM"),
    Property::new("sc" | "scx", "Phli Inscriptional_Pahlavi", "g7iCTFI"),
    Property::new("sc", "Phlp Psalter_Pahlavi", "g8iCSHEMH"),
    Property::new("scx", "Phlp Psalter_Pahlavi", "gyBB/phCSHEMH"),
    Property::new("sc" | "scx", "Prti Inscriptional_Parthian", "g6iCWCI"),
    Property::new("sc", "Samr Samaritan", "ggCuBCP"),
    Property::new("scx", "Samr Samaritan", "ggCuBCPyvJB"),
    Property::new("sc" | "scx", "Tavt Tai_Viet", "g0qBjCYF"),
    Property::new("sc" | "scx", "Bamu Bamum", "g1pB4CoowB5R"),
    Property::new("sc", "Lisu", "wmpBwBw1eB"),
    Property::new("scx", "Lisu", "8VBQB8pLCkmdwBw1eB"),
    Property::new("sc" | "scx", "Sarb Old_South_Arabian", "gziCgB"),
    Property::new("sc" | "scx", "Bass Bassa_Vah", "w26CeCG"),
    Property::new("sc", "Dupl Duployan", "ggvDrDFNDJHKCE"),
    Property::new("scx", "Dupl Duployan", "3FBvSCBBYC34KBjujDrDFNDJHKCI"),
    Property::new("sc", "Elba Elbasan", "gohCoB"),
    Property::new("scx", "Elba Elbasan", "3FBtSB6vgCoB"),
    Property::new("sc", "Gran Grantha", "g4kCEBICCCWBHBCBFCJCCCDCBGBFHCHDF"),
    Property::new("scx", "Gran Grantha", "xqCCRCgUO8mEBBCeDDC2fBvw8BEBICCCWBHBCBFBKCCCDCBGBFHCHDF7iDCBB"),
    Property::new("sc" | "scx", "Mend Mende_Kikakui", "gg6DlGCQ"),
    Property::new("sc" | "scx", "Merc Meroitic_Cursive", "gtiCYEUCuB"),
    Property::new("sc" | "scx", "Narb Old_North_Arabian", "g0iCgB"),
    Property::new("sc" | "scx", "Nbat Nabataean", "gkiCfIJ"),
    Property::new("sc" | "scx", "Palm Palmyrene", "gjiCgB"),
    Property::new("sc", "Sind Khudawadi", "w1kC7BFK"),
    Property::new("scx", "Sind Khudawadi", "krCCq2nBK2za7BFK"),
    Property::new("sc" | "scx", "Wara Warang_Citi", "glmCzCMB"),
    Property::new("sc" | "scx", "Mroo Mro", "gy6CfBKEC"),
    Property::new("sc" | "scx", "Nshu Nushu", "h/7CBusQsM"),
    Property::new("sc", "Shrd Sharada", "gskCgDgsCI"),
    Property::new("scx", "Shrd Sharada", "xqCBl8EBBBCCCBJBCBi6iBGCBnqagDgsCI"),
    Property::new("sc" | "scx", "Sora Sora_Sompeng", "wmkCZHK"),
    Property::new("sc", "Takr Takri", "g0lC6BGK"),
    Property::new("scx", "Takr Takri", "krCCq2nBKmyb6BGK"),
    Property::new("sc", "Tang Tangut", "g/7CBfg4GgQfhDzD"),
    Property::new("scx", "Tang Tangut", "w/LQvPBwvvCBfg4GgQfhDzD"),
    Property::new("sc" | "scx", "Hluw Anatolian_Hieroglyphs", "ggxCnS"),
    Property::new("sc", "Khoj Khojki", "gwkCSBvB"),
    Property::new("scx", "Khoj Khojki", "m3CKgqnBKmuaSBvB"),
    Property::new("sc", "Tirh Tirhuta", "gklCoCIK"),
    Property::new("scx", "Tirh Tirhuta", "xqCCRCv7EBMBPB95iBKmiboCIK"),
    Property::new("sc", "Aghb Caucasian_Albanian", "wphC0BLB"),
    Property::new("scx", "Aghb Caucasian_Albanian", "kYBsBBsBBxugC0BLB"),
    Property::new("sc", "Mahj Mahajani", "wqkCnB"),
    Property::new("scx", "Mahj Mahajani", "3FBslCMg2nBK2oanB"),
    Property::new("sc" | "scx", "Ahom", "g4lCbCPEX"),
    Property::new("sc" | "scx", "Hatr Hatran", "gniCTBCFF"),
    Property::new("sc", "Modi", "gwlClCLK"),
    Property::new("scx", "Modi", "whqBKmublCLK"),
    Property::new("sc", "Mult Multani", "g0kCHBBBEBPBL"),
    Property::new("scx", "Mult Multani", "mzCKwgiCHBBBEBPBL"),
    Property::new("sc" | "scx", "Pauc Pau_Cin_Hau", "g2mC5B"),
    Property::new("sc" | "scx", "Sidd Siddham", "gslC2BCmB"),
    Property::new("sc", "Adlm Adlam", "go6DsCEKEC"),
    Property::new("scx", "Adlm Adlam", "/wBBgBBuwGBxvDB+1uDsCEKEC"),
    Property::new("sc" | "scx", "Bhks Bhaiksuki", "ggnCJBtBBOKd"),
    Property::new("sc" | "scx", "Marc Marchen", "wjnCgBCWBO"),
    Property::new("sc", "Newa", "gglC8CBF"),
    Property::new("scx", "Newa", "xqCCi8EBBCJBGBBBBBy49B8CBF"),
    Property::new("sc", "Osge Osage", "wlhCkBEkB"),
    Property::new("scx", "Osge Osage", "hYBCBGBsCB3qgCkBEkB"),
    Property::new("sc", "Gonm Masaram_Gondi", "gonCHBCBsBDBBCBJIK"),
    Property::new("scx", "Gonm Masaram_Gondi", "krCC68kCHBCBsBDBBCBJIK"),
    Property::new("sc" | "scx", "Soyo Soyombo", "wymCzC"),
    Property::new("sc" | "scx", "Zanb Zanabazar_Square", "gwmCoC"),
    Property::new("sc", "Dogr Dogra", "ggmC8B"),
    Property::new("scx", "Dogr Dogra", "krCMg2nBKm+b8B"),
    Property::new("sc", "Gong Gunjala_Gondi", "grnCGBCBlBBCBGHK"),
    Property::new("scx", "Gong Gunjala_Gondi", "3FBslCC6/kCGBCBlBBCBGHK"),
    Property::new("sc" | "scx", "Maka Makasar", "g3nCZ"),
    Property::new("sc" | "scx", "Medf Medefaidrin", "gy7C7C"),
    Property::new("sc", "Rohg Hanifi_Rohingya", "gojCoBIK"),
    Property::new("scx", "Rohg Hanifi_Rohingya", "swBBOBDBgBBzEBrxhCoBIK"),
    Property::new("sc", "Sogd Sogdian", "w5jCqB"),
    Property::new("scx", "Sogd Sogdian", "gyBBvniCqB"),
    Property::new("sc" | "scx", "Sogo Old_Sogdian", "g4jCoB"),
    Property::new("sc" | "scx", "Elym Elymaic", "g/jCX"),
    Property::new("sc" | "scx", "Hmnp Nyiakeng_Puachue_Hmong", "go4DtBDOCKEC"),
    Property::new("sc", "Nand Nandinagari", "gtmCICuBCL"),
    Property::new("scx", "Nand Nandinagari", "xqCBSCgcK5/DBIBHB15iBGqrcICuBCL"),
    Property::new("sc" | "scx", "Wcho Wancho", "g24D6BFB"),
    Property::new("sc" | "scx", "Chrs Chorasmian", "w9jCc"),
    Property::new("sc" | "scx", "Diak Dives_Akuru", "gomCHCBCIBCBeBCCMJK"),
    Property::new("sc" | "scx", "Kits Khitan_Small_Script", "k/7CB74G2OpBB"),
    Property::new("sc", "Yezi Yezidi", "g0jCqBBDCC"),
    Property::new("scx", "Yezi Yezidi", "swBBOBDBgCK2giCqBBDCC"),
    Property::new("sc", "Cpmn Cypro_Minoan", "w8rCjD"),
    Property::new("scx", "Cpmn Cypro_Minoan", "gogCCu0LjD"),
    Property::new("sc", "Ougr Old_Uyghur", "w7jCa"),
    Property::new("scx", "Ougr Old_Uyghur", "gyBBxlhCB9jBa"),
    Property::new("sc" | "scx", "Tnsa Tangsa", "wz6CvCBK"),
    Property::new("sc", "Toto", "w04Df"),
    Property::new("scx", "Toto", "8VBz+3Df"),
    Property::new("sc" | "scx", "Vith Vithkuqi", "wrhCLBPBHBCBLBPBHBC"),
    Property::new("sc" | "scx", "Kawi", "g4nCRBpBDd"),
    Property::new("sc" | "scx", "Nagm Nag_Mundari", "wm5DqB"),
    Property::new("sc", "Gara Garay", "gqjCmBDdIC"),
    Property::new("scx", "Gara Garay", "swBBOBDBg5hCmBDdIC"),
    Property::new("sc", "Gukh Gurung_Khema", "go4C6B"),
    Property::new("scx", "Gukh Gurung_Khema", "lrCB681C6B"),
    Property::new("sc" | "scx", "Krai Kirat_Rai", "gq7C6B"),
    Property::new("sc", "Onao Ol_Onal", "wu5DrBEB"),
    Property::new("scx", "Onao Ol_Onal", "krCCqj3DrBEB"),
    Property::new("sc", "Sunu Sunuwar", "g+mCiBOK"),
    Property::new("scx", "Sunu Sunuwar", "gYCBBJBCBcBDBukmCiBOK"),
    Property::new("sc", "Todr Todhri", "guhC0B"),
    Property::new("scx", "Todr Todhri", "hYBCBCBJBBBqCBhzgC0B"),
    Property::new("sc", "Tutg Tulu_Tigalari", "g8kCKBBCBBmBBKBBCBBEBKBCIC"),
    Property::new("scx", "Tutg Tulu_Tigalari", "mnDKigEBBB75iBG7FBu0aKBBCBBmBBKBBCBBEBKBCIC"),
    Property::new("sc" | "scx", "Berf Beria_Erfe", "g17CZCZ"),
    Property::new("sc" | "scx", "Sidt Sidetic", "gqiCa"),
    Property::new("sc" | "scx", "Tayo Tai_Yo", "g25DfBWIC"),
    Property::new("sc" | "scx", "Tols Tolong_Siki", "wtnCsBEK"),
];
const LEGACY_FOLD: &str = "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C1qBwBC2qBwBCwmEg+CCxmEg+CCymEg+CCzmEg+CC0mEg+CC1mEg+CC2mEg+CC3mEg+CC4mEg+CC5mEg+CC6mEg+CC7mEg+CC8mEg+CC9mEg+CC+mEg+CC/mEg+CCgnEg+CChnEg+CCinEg+CCjnEg+CCknEg+CClnEg+CCmnEg+CCnnEg+CConEg+CCpnEg+CCqnEg+CCrnEg+CCsnEg+CCtnEg+CCunEg+CCvnEg+CCwnEg+CCxnEg+CCynEg+CCznEg+CC0nEg+CC1nEg+CC2nEg+CC3nEg+CC4nEg+CC5nEg+CC6nEg+CC9nEg+CC+nEg+CC/nEg+CCw/EICx/EICy/EICz/EIC0/EIC1/EIDokHiuiBBCpkHBC5rHkwiBC9rHm3DCusH4xiBCgwHBCiwHBCkwHBCmwHBCowHBCqwHBCswHBCuwHBCwwHBCywHBC0wHBC2wHBC4wHBC6wHBC8wHBC+wHBCgxHBCixHBCkxHBCmxHBCoxHBCqxHBCsxHBCuxHBCwxHBCyxHBC0xHBC2xHBC4xHBC6xHBC8xHBC+xHBCgyHBCiyHBCkyHBCmyHBCoyHBCqyHBCsyHBCuyHBCwyHBCyyHBC0yHBC2yHBC4yHBC6yHBC8yHBC+yHBDgzHB6BCizHBCkzHBCmzHBCozHBCqzHBCszHBCuzHBCwzHBCyzHBC0zHBC2zHBC4zHBC6zHBC8zHBC+zHBCg0HBCi0HBCk0HBCm0HBCo0HBCq0HBCs0HBCu0HBCw0HBCy0HBC00HBCg1HBCi1HBCk1HBCm1HBCo1HBCq1HBCs1HBCu1HBCw1HBCy1HBC01HBC21HBC41HBC61HBC81HBC+1HBCg2HBCi2HBCk2HBCm2HBCo2HBCq2HBCs2HBCu2HBCw2HBCy2HBC02HBC22HBC42HBC62HBC82HBC+2HBCg3HBCi3HBCk3HBCm3HBCo3HBCq3HBCs3HBCu3HBCw3HBCy3HBC03HBC23HBC43HBC63HBC83HBC+3HBCg4HICh4HICi4HICj4HICk4HICl4HICm4HICn4HICw4HICx4HICy4HICz4HIC04HIC14HICg5HICh5HICi5HICj5HICk5HICl5HICm5HICn5HICw5HICx5HICy5HICz5HIC05HIC15HIC25HIC35HICg6HICh6HICi6HICj6HICk6HICl6HICx6HICz6HIC16HIC36HICg7HICh7HICi7HICj7HICk7HICl7HICm7HICn7HICw7HqCCx7HqCCy7H2CCz7H2CC07H2CC17H2CC27HkDC37HkDC47HgEC57HgEC67HwDC77HwDC87H+DC97H+DCw9HICx9HICw+HICx+HICg/HICh/HICl/HHCypIcCgrIQChrIQCirIQCjrIQCkrIQClrIQCmrIQCnrIQCorIQCprIQCqrIQCrrIQCsrIQCtrIQCurIQCvrIQCjsIBC2lJaC3lJaC4lJaC5lJaC6lJaC7lJaC8lJaC9lJaC+lJaC/lJaCgmJaChmJaCimJaCjmJaCkmJaClmJaCmmJaCnmJaComJaCpmJaCqmJaCrmJaCsmJaCtmJaCumJaCvmJaCggLwBChgLwBCigLwBCjgLwBCkgLwBClgLwBCmgLwBCngLwBCogLwBCpgLwBCqgLwBCrgLwBCsgLwBCtgLwBCugLwBCvgLwBCwgLwBCxgLwBCygLwBCzgLwBC0gLwBC1gLwBC2gLwBC3gLwBC4gLwBC5gLwBC6gLwBC7gLwBC8gLwBC9gLwBC+gLwBC/gLwBCghLwBChhLwBCihLwBCjhLwBCkhLwBClhLwBCmhLwBCnhLwBCohLwBCphLwBCqhLwBCrhLwBCshLwBCthLwBCuhLwBCvhLwBCgjLBC6RrxKC+RoxKCnjLBCpjLBCrjLBCyjLBC1jLBCgkLBCikLBCkkLBCmkLBCokLBCqkLBCskLBCukLBCwkLBCykLBC0kLBC2kLBC4kLBC6kLBC8kLBC+kLBCglLBCilLBCklLBCmlLBColLBCqlLBCslLBCulLBCwlLBCylLBC0lLBC2lLBC4lLBC6lLBC8lLBC+lLBCgmLBCimLBCkmLBCmmLBComLBCqmLBCsmLBCumLBCwmLBCymLBC0mLBC2mLBC4mLBC6mLBC8mLBC+mLBCgnLBCinLBCrnLBCtnLBCynLBCglEgjHChlEgjHCilEgjHCjlEgjHCklEgjHCllEgjHCmlEgjHCnlEgjHColEgjHCplEgjHCqlEgjHCrlEgjHCslEgjHCtlEgjHCulEgjHCvlEgjHCwlEgjHCxlEgjHCylEgjHCzlEgjHC0lEgjHC1lEgjHC2lEgjHC3lEgjHC4lEgjHC5lEgjHC6lEgjHC7lEgjHC8lEgjHC9lEgjHC+lEgjHC/lEgjHCgmEgjHChmEgjHCimEgjHCjmEgjHCkmEgjHClmEgjHCnmEgjHCtmEgjHCgypBBCiypBBCkypBBCmypBBCoypBBCsypBBCuypBBCwypBBCyypBBC0ypBBC2ypBBC4ypBBC6ypBBC8ypBBC+ypBBCgzpBBCizpBBCkzpBBCmzpBBCozpBBCqzpBBCszpBBCg0pBBCi0pBBCk0pBBCm0pBBCo0pBBCq0pBBCs0pBBCu0pBBCw0pBBCy0pBBC00pBBC20pBBC40pBBC60pBBCi5pBBCk5pBBCm5pBBCo5pBBCq5pBBCs5pBBCu5pBBCy5pBBC05pBBC25pBBC45pBBC65pBBC85pBBC+5pBBCg6pBBCi6pBBCk6pBBCm6pBBCo6pBBCq6pBBCs6pBBCu6pBBCw6pBBCy6pBBC06pBBC26pBBC46pBBC66pBBC86pBBC+6pBBCg7pBBCi7pBBCk7pBBCm7pBBCo7pBBCq7pBBCs7pBBCu7pBBC57pBBC77pBBC+7pBBCg8pBBCi8pBBCk8pBBCm8pBBCr8pBBCw8pBBCy8pBBC08pBwBC28pBBC48pBBC68pBBC88pBBC+8pBBCg9pBBCi9pBBCk9pBBCm9pBBCo9pBBC09pBBC29pBBC49pBBC69pBBC89pBBC+9pBBCg+pBBCi+pBBCn+pBBCp+pBBCs+pBBCu+pBBCw+pBBCy+pBBC0+pBBC2+pBBC4+pBBC6+pBBC1/pBBCz9pBgdCg9Ew+lBCh9Ew+lBCi9Ew+lBCj9Ew+lBCk9Ew+lBCl9Ew+lBCm9Ew+lBCn9Ew+lBCo9Ew+lBCp9Ew+lBCq9Ew+lBCr9Ew+lBCs9Ew+lBCt9Ew+lBCu9Ew+lBCv9Ew+lBCw9Ew+lBCx9Ew+lBCy9Ew+lBCz9Ew+lBC09Ew+lBC19Ew+lBC29Ew+lBC39Ew+lBC49Ew+lBC59Ew+lBC69Ew+lBC79Ew+lBC89Ew+lBC99Ew+lBC+9Ew+lBC/9Ew+lBCg+Ew+lBCh+Ew+lBCi+Ew+lBCj+Ew+lBCk+Ew+lBCl+Ew+lBCm+Ew+lBCn+Ew+lBCo+Ew+lBCp+Ew+lBCq+Ew+lBCr+Ew+lBCs+Ew+lBCt+Ew+lBCu+Ew+lBCv+Ew+lBCw+Ew+lBCx+Ew+lBCy+Ew+lBCz+Ew+lBC0+Ew+lBC1+Ew+lBC2+Ew+lBC3+Ew+lBC4+Ew+lBC5+Ew+lBC6+Ew+lBC7+Ew+lBC8+Ew+lBC9+Ew+lBC++Ew+lBC/+Ew+lBCg/Ew+lBCh/Ew+lBCi/Ew+lBCj/Ew+lBCk/Ew+lBCl/Ew+lBCm/Ew+lBCn/Ew+lBCo/Ew+lBCp/Ew+lBCq/Ew+lBCr/Ew+lBCs/Ew+lBCt/Ew+lBCu/Ew+lBCv/Ew+lBCh5/BgBCi5/BgBCj5/BgBCk5/BgBCl5/BgBCm5/BgBCn5/BgBCo5/BgBCp5/BgBCq5/BgBCr5/BgBCs5/BgBCt5/BgBCu5/BgBCv5/BgBCw5/BgBCx5/BgBCy5/BgBCz5/BgBC05/BgBC15/BgBC25/BgBC35/BgBC45/BgBC55/BgBC65/BgB";
const SIMPLE_FOLD: &str = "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gjHCulEgjHCvlEgjHCwlEgjHCxlEgjHCylEgjHCzlEgjHC0lEgjHC1lEgjHC2lEgjHC3lEgjHC4lEgjHC5lEgjHC6lEgjHC7lEgjHC8lEgjHC9lEgjHC+lEgjHC/lEgjHCgmEgjHChmEgjHCimEgjHCjmEgjHCkmEgjHClmEgjHCnmEgjHCtmEgjHCw/EICx/EICy/EICz/EIC0/EIC1/EIDokHiuiBBCpkHBCwmEg+CCxmEg+CCymEg+CCzmEg+CC0mEg+CC1mEg+CC2mEg+CC3mEg+CC4mEg+CC5mEg+CC6mEg+CC7mEg+CC8mEg+CC9mEg+CC+mEg+CC/mEg+CCgnEg+CChnEg+CCinEg+CCjnEg+CCknEg+CClnEg+CCmnEg+CCnnEg+CConEg+CCpnEg+CCqnEg+CCrnEg+CCsnEg+CCtnEg+CCunEg+CCvnEg+CCwnEg+CCxnEg+CCynEg+CCznEg+CC0nEg+CC1nEg+CC2nEg+CC3nEg+CC4nEg+CC5nEg+CC6nEg+CC9nEg+CC+nEg+CC/nEg+CCgwHBCiwHBCkwHBCmwHBCowHBCqwHBCswHBCuwHBCwwHBCywHBC0wHBC2wHBC4wHBC6wHBC8wHBC+wHBCgxHBCixHBCkxHBCmxHBCoxHBCqxHBCsxHBCuxHBCwxHBCyxHBC0xHBC2xHBC4xHBC6xHBC8xHBC+xHBCgyHBCiyHBCkyHBCmyHBCoyHBCqyHBCsyHBCuyHBCwyHBCyyHBC0yHBC2yHBC4yHBC6yHBC8yHBC+yHBDgzHB6BCizHBCkzHBCmzHBCozHBCqzHBCszHBCuzHBCwzHBCyzHBC0zHBC2zHBC4zHBC6zHBC8zHBC+zHBCg0HBCi0HBCk0HBCm0HBCo0HBCq0HBCs0HBCu0HBCw0HBCy0HBC00HBC/G/tHCg1HBCi1HBCk1HBCm1HBCo1HBCq1HBCs1HBCu1HBCw1HBCy1HBC01HBC21HBC41HBC61HBC81HBC+1HBCg2HBCi2HBCk2HBCm2HBCo2HBCq2HBCs2HBCu2HBCw2HBCy2HBC02HBC22HBC42HBC62HBC82HBC+2HBCg3HBCi3HBCk3HBCm3HBCo3HBCq3HBCs3HBCu3HBCw3HBCy3HBC03HBC23HBC43HBC63HBC83HBC+3HBCg4HICh4HICi4HICj4HICk4HICl4HICm4HICn4HICw4HICx4HICy4HICz4HIC04HIC14HICg5HICh5HICi5HICj5HICk5HICl5HICm5HICn5HICw5HICx5HICy5HICz5HIC05HIC15HIC25HIC35HICg6HICh6HICi6HICj6HICk6HICl6HICx6HICz6HIC16HIC36HICg7HICh7HICi7HICj7HICk7HICl7HICm7HICn7HICg8HICh8HICi8HICj8HICk8HICl8HICm8HICn8HICw8HICx8HICy8HICz8HIC08HIC18HIC28HIC38HICg9HICh9HICi9HICj9HICk9HICl9HICm9HICn9HICw9HICx9HICw7HqCCx7HqCCz9HJCy7H2CCz7H2CC07H2CC17H2CCj+HJCwcjiHCw+HICx+HIC27HkDC37HkDCwdzhHCg/HICh/HIC67HwDC77HwDCl/HHC47HgEC57HgEC87H+DC97H+DCz/HJCypIcCgrIQChrIQCirIQCjrIQCkrIQClrIQCmrIQCnrIQCorIQCprIQCqrIQCrrIQCsrIQCtrIQCurIQCvrIQCjsIBC2lJaC3lJaC4lJaC5lJaC6lJaC7lJaC8lJaC9lJaC+lJaC/lJaCgmJaChmJaCimJaCjmJaCkmJaClmJaCmmJaCnmJaComJaCpmJaCqmJaCrmJaCsmJaCtmJaCumJaCvmJaCggLwBChgLwBCigLwBCjgLwBCkgLwBClgLwBCmgLwBCngLwBCogLwBCpgLwBCqgLwBCrgLwBCsgLwBCtgLwBCugLwBCvgLwBCwgLwBCxgLwBCygLwBCzgLwBC0gLwBC1gLwBC2gLwBC3gLwBC4gLwBC5gLwBC6gLwBC7gLwBC8gLwBC9gLwBC+gLwBC/gLwBCghLwBChhLwBCihLwBCjhLwBCkhLwBClhLwBCmhLwBCnhLwBCohLwBCphLwBCqhLwBCrhLwBCshLwBCthLwBCuhLwBCvhLwBCgjLBCrT3vKC9rHm3DC9TnvKCnjLBCpjLBCrjLBCxS8wKCxT9vKCwS/wKCyS+wKCyjLBC1jLBC/R/xKCgS/xKCgkLBCikLBCkkLBCmkLBCokLBCqkLBCskLBCukLBCwkLBCykLBC0kLBC2kLBC4kLBC6kLBC8kLBC+kLBCglLBCilLBCklLBCmlLBColLBCqlLBCslLBCulLBCwlLBCylLBC0lLBC2lLBC4lLBC6lLBC8lLBC+lLBCgmLBCimLBCkmLBCmmLBComLBCqmLBCsmLBCumLBCwmLBCymLBC0mLBC2mLBC4mLBC6mLBC8mLBC+mLBCgnLBCinLBCrnLBCtnLBCynLBCgypBBCiypBBCkypBBCmypBBCoypBBCsypBBCuypBBCwypBBCyypBBC0ypBBC2ypBBC4ypBBC6ypBBC8ypBBC+ypBBCgzpBBCizpBBCkzpBBCmzpBBCozpBBCqzpBBCszpBBCg0pBBCi0pBBCk0pBBCm0pBBCo0pBBCq0pBBCs0pBBCu0pBBCw0pBBCy0pBBC00pBBC20pBBC40pBBC60pBBCi5pBBCk5pBBCm5pBBCo5pBBCq5pBBCs5pBBCu5pBBCy5pBBC05pBBC25pBBC45pBBC65pBBC85pBBC+5pBBCg6pBBCi6pBBCk6pBBCm6pBBCo6pBBCq6pBBCs6pBBCu6pBBCw6pBBCy6pBBC06pBBC26pBBC46pBBC66pBBC86pBBC+6pBBCg7pBBCi7pBBCk7pBBCm7pBBCo7pBBCq7pBBCs7pBBCu7pBBC57pBBC77pBBC5rHkwiBC+7pBBCg8pBBCi8pBBCk8pBBCm8pBBCr8pBBClToppBCw8pBBCy8pBBC28pBBC48pBBC68pBBC88pBBC+8pBBCg9pBBCi9pBBCk9pBBCm9pBBCo9pBBCmTkqpBC8SvqpBChTrqpBCsThqpBCqTkqpBC+UyopBCnUqppBC9U1opBCz9pBgdC09pBBC29pBBC49pBBC69pBBC89pBBC+9pBBCg+pBBCi+pBBC08pBwBCiUjqpBCusH4xiBCn+pBBCp+pBBCkTnrpBCs+pBBCu+pBBCw+pBBCy+pBBC0+pBBC2+pBBC4+pBBC6+pBBC7MhypBC1/pBBCg9Ew+lBCh9Ew+lBCi9Ew+lBCj9Ew+lBCk9Ew+lBCl9Ew+lBCm9Ew+lBCn9Ew+lBCo9Ew+lBCp9Ew+lBCq9Ew+lBCr9Ew+lBCs9Ew+lBCt9Ew+lBCu9Ew+lBCv9Ew+lBCw9Ew+lBCx9Ew+lBCy9Ew+lBCz9Ew+lBC09Ew+lBC19Ew+lBC29Ew+lBC39Ew+lBC49Ew+lBC59Ew+lBC69Ew+lBC79Ew+lBC89Ew+lBC99Ew+lBC+9Ew+lBC/9Ew+lBCg+Ew+lBCh+Ew+lBCi+Ew+lBCj+Ew+lBCk+Ew+lBCl+Ew+lBCm+Ew+lBCn+Ew+lBCo+Ew+lBCp+Ew+lBCq+Ew+lBCr+Ew+lBCs+Ew+lBCt+Ew+lBCu+Ew+lBCv+Ew+lBCw+Ew+lBCx+Ew+lBCy+Ew+lBCz+Ew+lBC0+Ew+lBC1+Ew+lBC2+Ew+lBC3+Ew+lBC4+Ew+lBC5+Ew+lBC6+Ew+lBC7+Ew+lBC8+Ew+lBC9+Ew+lBC++Ew+lBC/+Ew+lBCg/Ew+lBCh/Ew+lBCi/Ew+lBCj/Ew+lBCk/Ew+lBCl/Ew+lBCm/Ew+lBCn/Ew+lBCo/Ew+lBCp/Ew+lBCq/Ew+lBCr/Ew+lBCs/Ew+lBCt/Ew+lBCu/Ew+lBCv/Ew+lBCl4+BBCh5/BgBCi5/BgBCj5/BgBCk5/BgBCl5/BgBCm5/BgBCn5/BgBCo5/BgBCp5/BgBCq5/BgBCr5/BgBCs5/BgBCt5/BgBCu5/BgBCv5/BgBCw5/BgBCx5/BgBCy5/BgBCz5/BgBC05/BgBC15/BgBC25/BgBC35/BgBC45/BgBC55/BgBC65/BgBCgghCoBChghCoBCighCoBCjghCoBCkghCoBClghCoBCmghCoBCnghCoBCoghCoBCpghCoBCqghCoBCrghCoBCsghCoBCtghCoBCughCoBCvghCoBCwghCoBCxghCoBCyghCoBCzghCoBC0ghCoBC1ghCoBC2ghCoBC3ghCoBC4ghCoBC5ghCoBC6ghCoBC7ghCoBC8ghCoBC9ghCoBC+ghCoBC/ghCoBCghhCoBChhhCoBCihhCoBCjhhCoBCkhhCoBClhhCoBCmhhCoBCnhhCoBCwlhCoBCxlhCoBCylhCoBCzlhCoBC0lhCoBC1lhCoBC2lhCoBC3lhCoBC4lhCoBC5lhCoBC6lhCoBC7lhCoBC8lhCoBC9lhCoBC+lhCoBC/lhCoBCgmhCoBChmhCoBCimhCoBCjmhCoBCkmhCoBClmhCoBCmmhCoBCnmhCoBComhCoBCpmhCoBCqmhCoBCrmhCoBCsmhCoBCtmhCoBCumhCoBCvmhCoBCwmhCoBCxmhCoBCymhCoBCzmhCoBCwrhCnBCxrhCnBCyrhCnBCzrhCnBC0rhCnBC1rhCnBC2rhCnBC3rhCnBC4rhCnBC5rhCnBC6rhCnBC8rhCnBC9rhCnBC+rhCnBC/rhCnBCgshCnBChshCnBCishCnBCjshCnBCkshCnBClshCnBCmshCnBCnshCnBCoshCnBCpshCnBCqshCnBCsshCnBCtshCnBCushCnBCvshCnBCwshCnBCxshCnBCyshCnBC0shCnBC1shCnBCgkjCgCChkjCgCCikjCgCCjkjCgCCkkjCgCClkjCgCCmkjCgCCnkjCgCCokjCgCCpkjCgCCqkjCgCCrkjCgCCskjCgCCtkjCgCCukjCgCCvkjCgCCwkjCgCCxkjCgCCykjCgCCzkjCgCC0kjCgCC1kjCgCC2kjCgCC3kjCgCC4kjCgCC5kjCgCC6kjCgCC7kjCgCC8kjCgCC9kjCgCC+kjCgCC/kjCgCCgljCgCChljCgCCiljCgCCjljCgCCkljCgCClljCgCCmljCgCCnljCgCColjCgCCpljCgCCqljCgCCrljCgCCsljCgCCtljCgCCuljCgCCvljCgCCwljCgCCxljCgCCyljCgCCwqjCgBCxqjCgBCyqjCgBCzqjCgBC0qjCgBC1qjCgBC2qjCgBC3qjCgBC4qjCgBC5qjCgBC6qjCgBC7qjCgBC8qjCgBC9qjCgBC+qjCgBC/qjCgBCgrjCgBChrjCgBCirjCgBCjrjCgBCkrjCgBClrjCgBCglmCgBChlmCgBCilmCgBCjlmCgBCklmCgBCllmCgBCmlmCgBCnlmCgBColmCgBCplmCgBCqlmCgBCrlmCgBCslmCgBCtlmCgBCulmCgBCvlmCgBCwlmCgBCxlmCgBCylmCgBCzlmCgBC0lmCgBC1lmCgBC2lmCgBC3lmCgBC4lmCgBC5lmCgBC6lmCgBC7lmCgBC8lmCgBC9lmCgBC+lmCgBC/lmCgBCgy7CgBChy7CgBCiy7CgBCjy7CgBCky7CgBCly7CgBCmy7CgBCny7CgBCoy7CgBCpy7CgBCqy7CgBCry7CgBCsy7CgBCty7CgBCuy7CgBCvy7CgBCwy7CgBCxy7CgBCyy7CgBCzy7CgBC0y7CgBC1y7CgBC2y7CgBC3y7CgBC4y7CgBC5y7CgBC6y7CgBC7y7CgBC8y7CgBC9y7CgBC+y7CgBC/y7CgBCg17CbCh17CbCi17CbCj17CbCk17CbCl17CbCm17CbCn17CbCo17CbCp17CbCq17CbCr17CbCs17CbCt17CbCu17CbCv17CbCw17CbCx17CbCy17CbCz17CbC017CbC117CbC217CbC317CbC417CbCgo6DiBCho6DiBCio6DiBCjo6DiBCko6DiBClo6DiBCmo6DiBCno6DiBCoo6DiBCpo6DiBCqo6DiBCro6DiBCso6DiBCto6DiBCuo6DiBCvo6DiBCwo6DiBCxo6DiBCyo6DiBCzo6DiBC0o6DiBC1o6DiBC2o6DiBC3o6DiBC4o6DiBC5o6DiBC6o6DiBC7o6DiBC8o6DiBC9o6DiBC+o6DiBC/o6DiBCgp6DiBChp6DiB";
