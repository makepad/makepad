//! Linear-time regex matching: a Thompson NFA run as a Pike VM over a
//! `SparseSet` thread list (O(N·M), no backtracking), plus a Two-Way literal
//! finder used for `-F`, for whole-literal patterns and as a required-literal
//! prefilter. Searches are resumable: a search that runs out of its step
//! budget returns [`Search::Paused`] and continues on the next call.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

pub use crate::regex_parse::{Dialect, RegexSyntax};
use crate::regex_parse::{self as parse, case_variants, is_word_unit, ClassSet, Look, Node, INVALID_UNIT_BASE};
use crate::{AccelFallback, MAX_NFA_INSTS, MAX_PATTERN_BYTES};

/// NFA thread steps that cost one unit of fuel.
pub const STEPS_PER_FUEL: u64 = 8;
/// Visits of AST nodes while compiling; bounds compile time for nested empty repeats.
const COMPILE_WORK_CAP: u32 = 1 << 20;
/// Ranges all distinct compiled classes of one regex may hold together.
const MAX_CLASS_RANGES: usize = 8_192;
const END_UNIT: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaseMode {
    Sensitive,
    Insensitive,
    /// ripgrep `-S`: insensitive unless the patterns contain an uppercase literal.
    Smart,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegexConfig {
    pub syntax: RegexSyntax,
    pub dialect: Dialect,
    pub case: CaseMode,
    /// `-w`: wrap as `NotWordBefore (?:pat) NotWordAfter`.
    pub word: bool,
    /// `-x`: wrap as `^(?:pat)$`.
    pub line: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Inst {
    Unit(u32),
    Set(u32),
    Any,
    Look(Look),
    Split(u32, u32),
    Jmp(u32),
    Match,
}

/// Decodes the unit at `pos`: a char in UTF-8 dialects (invalid bytes become
/// `INVALID_UNIT_BASE + byte`), a byte in the C locale. `(END, 0)` past the end.
pub(crate) fn decode(line: &[u8], pos: usize, utf8: bool) -> (u32, usize) {
    let Some(&b0) = line.get(pos) else { return (END_UNIT, 0) };
    if !utf8 || b0 < 0x80 {
        return (b0 as u32, 1);
    }
    let len = match b0 {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => 0,
    };
    if len > 0 {
        if let Some(bytes) = line.get(pos..pos + len) {
            if let Ok(s) = core::str::from_utf8(bytes) {
                if let Some(c) = s.chars().next() {
                    return (c as u32, len);
                }
            }
        }
    }
    (INVALID_UNIT_BASE + b0 as u32, 1)
}

/// The unit that ends at `pos`, if any.
fn prev_unit(line: &[u8], pos: usize, utf8: bool) -> Option<u32> {
    if pos == 0 {
        return None;
    }
    let last = *line.get(pos - 1)?;
    if !utf8 || last < 0x80 {
        return Some(last as u32);
    }
    let mut k = pos - 1;
    let lo = pos.saturating_sub(4);
    while k > lo && line.get(k).is_some_and(|b| b & 0xC0 == 0x80) {
        k -= 1;
    }
    let (unit, len) = decode(line, k, true);
    if k + len == pos {
        Some(unit)
    } else {
        Some(INVALID_UNIT_BASE + last as u32)
    }
}

fn fold_byte(b: u8, ci: bool) -> u8 {
    if ci {
        b.to_ascii_lowercase()
    } else {
        b
    }
}

/// Two-Way (Crochemore–Perrin) substring search: O(n + m) worst case, no
/// allocation per search; `ci` folds ASCII letters on both sides.
#[derive(Clone, Debug)]
pub struct Finder {
    needle: Vec<u8>,
    ci: bool,
    crit_pos: usize,
    period: usize,
    long_period: bool,
    byteset: u64,
}

fn maximal_suffix(arr: &[u8], order_greater: bool) -> (usize, usize) {
    let (mut left, mut right, mut offset, mut period) = (0usize, 1usize, 0usize, 1usize);
    while let Some(&a) = arr.get(right + offset) {
        let b = arr.get(left + offset).copied().unwrap_or(0);
        if (a < b && !order_greater) || (a > b && order_greater) {
            right += offset + 1;
            offset = 0;
            period = right - left;
        } else if a == b {
            if offset + 1 == period {
                right += offset + 1;
                offset = 0;
            } else {
                offset += 1;
            }
        } else {
            left = right;
            right += 1;
            offset = 0;
            period = 1;
        }
    }
    (left, period)
}

impl Finder {
    pub fn new(needle: &[u8], ci: bool) -> Finder {
        let needle: Vec<u8> = needle.iter().map(|&b| fold_byte(b, ci)).collect();
        let n = needle.len();
        let (cp_false, p_false) = maximal_suffix(&needle, false);
        let (cp_true, p_true) = maximal_suffix(&needle, true);
        let (crit_pos, period) = if cp_false > cp_true { (cp_false, p_false) } else { (cp_true, p_true) };
        let byteset = needle.iter().fold(0u64, |acc, &b| acc | (1u64 << (b & 63)));
        let short = period + crit_pos <= n && needle.get(..crit_pos) == needle.get(period..period + crit_pos);
        let (period, long_period) = if short { (period, false) } else { (crit_pos.max(n - crit_pos) + 1, true) };
        Finder { needle, ci, crit_pos, period, long_period, byteset }
    }

    pub fn len(&self) -> usize {
        self.needle.len()
    }

    pub fn is_empty(&self) -> bool {
        self.needle.is_empty()
    }

    pub fn find(&self, hay: &[u8]) -> Option<usize> {
        let n = self.needle.len();
        let ci = self.ci;
        let at = |i: usize| hay.get(i).map(|&b| fold_byte(b, ci));
        if n == 0 {
            return Some(0);
        }
        if hay.len() < n {
            return None;
        }
        if n == 1 {
            let b = self.needle.first().copied()?;
            return hay.iter().position(|&h| fold_byte(h, ci) == b);
        }
        let mut pos = 0usize;
        let mut memory = if self.long_period { usize::MAX } else { 0 };
        'search: loop {
            let tail = at(pos + n - 1)?;
            if (self.byteset >> (tail & 63)) & 1 == 0 {
                pos += n;
                if !self.long_period {
                    memory = 0;
                }
                continue;
            }
            let start = if self.long_period { self.crit_pos } else { self.crit_pos.max(memory) };
            for i in start..n {
                if self.needle.get(i).copied() != at(pos + i) {
                    pos += i - self.crit_pos + 1;
                    if !self.long_period {
                        memory = 0;
                    }
                    continue 'search;
                }
            }
            let start = if self.long_period { 0 } else { memory };
            for i in (start..self.crit_pos).rev() {
                if self.needle.get(i).copied() != at(pos + i) {
                    pos += self.period;
                    if !self.long_period {
                        memory = n - self.period;
                    }
                    continue 'search;
                }
            }
            return Some(pos);
        }
    }
}

#[derive(Default)]
struct Threads {
    dense: Vec<u32>,
    sparse: Vec<u32>,
    starts: Vec<usize>,
    len: usize,
}

impl Threads {
    fn reset(&mut self, n: usize) {
        self.dense.resize(n, 0);
        self.sparse.resize(n, 0);
        self.starts.resize(n, 0);
        self.len = 0;
    }
    fn contains(&self, pc: u32) -> bool {
        match self.sparse.get(pc as usize) {
            Some(&i) => (i as usize) < self.len && self.dense.get(i as usize) == Some(&pc),
            None => true,
        }
    }
    fn insert(&mut self, pc: u32, start: usize) {
        if let (Some(d), Some(s), Some(st)) = (self.dense.get_mut(self.len), self.sparse.get_mut(pc as usize), self.starts.get_mut(pc as usize)) {
            *d = pc;
            *s = self.len as u32;
            *st = start;
            self.len += 1;
        }
    }
}

struct RunState {
    start: usize,
    len: usize,
    /// Prefilter scan offset while `prefilter`, else the NFA position.
    pos: usize,
    best: Option<(usize, usize)>,
    earliest: bool,
    /// Still looking for the required literal.
    prefilter: bool,
}

/// Per-search scratch and resumable state. `steps` counts NFA thread steps.
#[derive(Default)]
pub struct MatchCache {
    clist: Threads,
    nlist: Threads,
    stack: Vec<u32>,
    state: Option<Box<RunState>>,
    pub steps: u64,
}

impl MatchCache {
    pub fn new() -> Self {
        Self::default()
    }
    /// Drops any paused search.
    pub fn clear(&mut self) {
        self.state = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Search {
    Found(Option<(usize, usize)>),
    Paused,
}

pub struct Regex {
    insts: Vec<Inst>,
    sets: Vec<ClassSet>,
    dialect: Dialect,
    longest: bool,
    required: Option<Finder>,
    pure_literal: bool,
    anchored_start: bool,
    case_insensitive: bool,
}

struct Compiler {
    insts: Vec<Inst>,
    sets: Vec<ClassSet>,
    ranges: usize,
    work: u32,
}

fn too_big() -> AccelFallback {
    AccelFallback::new("compiled regex exceeds MAX_NFA_INSTS")
}

impl Compiler {
    fn push(&mut self, inst: Inst) -> Result<u32, AccelFallback> {
        if self.insts.len() >= MAX_NFA_INSTS {
            return Err(too_big());
        }
        self.insts.push(inst);
        Ok(self.insts.len() as u32 - 1)
    }

    fn set(&mut self, at: u32, inst: Inst) {
        if let Some(slot) = self.insts.get_mut(at as usize) {
            *slot = inst;
        }
    }

    fn here(&self) -> u32 {
        self.insts.len() as u32
    }

    fn compile(&mut self, node: &Node) -> Result<(), AccelFallback> {
        self.work += 1;
        if self.work > COMPILE_WORK_CAP {
            return Err(too_big());
        }
        match node {
            Node::Empty => {}
            Node::Lit(u) => {
                self.push(Inst::Unit(*u))?;
            }
            Node::Class(set) => {
                // One stored set per distinct class: `[a-z]{1000}` shares one.
                let idx = match self.sets.iter().rposition(|s| s == set) {
                    Some(i) => i,
                    None => {
                        self.ranges += set.ranges.len() + set.named.len();
                        if self.ranges > MAX_CLASS_RANGES {
                            return Err(too_big());
                        }
                        self.sets.push(set.clone());
                        self.sets.len() - 1
                    }
                };
                self.push(Inst::Set(idx as u32))?;
            }
            Node::Any => {
                self.push(Inst::Any)?;
            }
            Node::Look(look) => {
                self.push(Inst::Look(*look))?;
            }
            Node::Concat(items) => {
                for item in items {
                    self.compile(item)?;
                }
            }
            Node::Alt(items) => {
                let mut jumps = Vec::new();
                for (k, item) in items.iter().enumerate() {
                    if k + 1 < items.len() {
                        let split = self.push(Inst::Split(0, 0))?;
                        self.compile(item)?;
                        jumps.push(self.push(Inst::Jmp(0))?);
                        let next = self.here();
                        self.set(split, Inst::Split(split + 1, next));
                    } else {
                        self.compile(item)?;
                    }
                }
                let end = self.here();
                for j in jumps {
                    self.set(j, Inst::Jmp(end));
                }
            }
            Node::Repeat { node, min, max, greedy } => {
                for _ in 0..*min {
                    let before = self.here();
                    self.compile(node)?;
                    if self.here() == before {
                        break;
                    }
                }
                let split_for = |body: u32, out: u32| if *greedy { Inst::Split(body, out) } else { Inst::Split(out, body) };
                match max {
                    None => {
                        let split = self.push(Inst::Split(0, 0))?;
                        self.compile(node)?;
                        if self.here() == split + 1 {
                            self.insts.truncate(split as usize);
                        } else {
                            self.push(Inst::Jmp(split))?;
                            let out = self.here();
                            self.set(split, split_for(split + 1, out));
                        }
                    }
                    Some(max) => {
                        let mut splits = Vec::new();
                        for _ in *min..*max {
                            let split = self.push(Inst::Split(0, 0))?;
                            self.compile(node)?;
                            if self.here() == split + 1 {
                                self.insts.truncate(split as usize);
                                break;
                            }
                            splits.push(split);
                        }
                        let out = self.here();
                        for split in splits {
                            self.set(split, split_for(split + 1, out));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// Top-level concatenation items, nested concatenations flattened.
fn top_items(node: &Node) -> Vec<&Node> {
    let mut out = Vec::new();
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        match n {
            Node::Concat(items) => stack.extend(items.iter().rev()),
            other => out.push(other),
        }
    }
    out
}

/// The longest literal every match must contain, and whether it is the whole regex.
fn required_literal(node: &Node, dialect: Dialect) -> Option<(Vec<u8>, bool, bool)> {
    let items = top_items(node);
    let mut best: (Vec<u8>, bool) = (Vec::new(), false);
    let mut run: Vec<u8> = Vec::new();
    let (mut run_ci, mut run_cs_letter) = (false, false);
    let mut mixed = false;
    let mut whole = true;
    let mut buf = [0u8; 4];
    for item in items.iter() {
        let piece: Option<(u32, bool)> = match item {
            Node::Lit(u) => Some((*u, false)),
            Node::Class(set) => match set.folded_from {
                Some(c) if case_variants(c, dialect).len() == 2 => Some((c, true)),
                _ => None,
            },
            _ => None,
        };
        match piece {
            Some((u, folded)) => {
                if dialect.utf8() {
                    let Some(ch) = char::from_u32(u) else { return None };
                    run.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                } else {
                    run.push(u as u8);
                }
                run_ci |= folded;
                run_cs_letter |= !folded && (u as u8 as u32 == u) && (u as u8).is_ascii_alphabetic();
            }
            None => {
                whole = false;
                if run.len() > best.0.len() {
                    mixed = run_ci && run_cs_letter;
                    best = (core::mem::take(&mut run), run_ci);
                }
                run.clear();
                run_ci = false;
                run_cs_letter = false;
            }
        }
    }
    if run.len() > best.0.len() {
        mixed = run_ci && run_cs_letter;
        best = (run, run_ci);
    }
    if best.0.is_empty() {
        return None;
    }
    Some((best.0, best.1, whole && !mixed))
}

impl Regex {
    pub fn new(patterns: &[String], cfg: &RegexConfig) -> Result<Regex, AccelFallback> {
        if patterns.len() > MAX_NFA_INSTS {
            return Err(AccelFallback::new("too many patterns"));
        }
        let total = patterns.iter().fold(0usize, |acc, p| acc.saturating_add(p.len()));
        if total > MAX_PATTERN_BYTES {
            return Err(AccelFallback::new("pattern exceeds MAX_PATTERN_BYTES"));
        }
        if patterns.is_empty() {
            return Err(AccelFallback::new("no pattern"));
        }
        // ripgrep joins the patterns into one regex, so a group name may appear once overall.
        if patterns.iter().filter(|p| p.contains("(?<") || p.contains("(?P<")).count() > 1 {
            return Err(AccelFallback::new("named groups in several patterns"));
        }
        let ci = match cfg.case {
            CaseMode::Sensitive => false,
            CaseMode::Insensitive => true,
            CaseMode::Smart => {
                let (mut upper, mut literal) = (false, false);
                for p in patterns {
                    let parsed = parse::parse(p, cfg.syntax, cfg.dialect, false)?;
                    upper |= parsed.has_upper_literal;
                    literal |= parsed.has_literal;
                }
                literal && !upper
            }
        };
        if ci && patterns.iter().any(|p| !p.is_ascii()) {
            return Err(AccelFallback::new("case-insensitive non-ASCII pattern"));
        }
        let mut nodes = Vec::with_capacity(patterns.len());
        for p in patterns {
            nodes.push(parse::parse(p, cfg.syntax, cfg.dialect, ci)?.node);
        }
        let mut node = if nodes.len() == 1 { nodes.pop().unwrap_or(Node::Empty) } else { Node::Alt(nodes) };
        if cfg.word {
            node = Node::Concat(vec![Node::Look(Look::NotWordBefore), node, Node::Look(Look::NotWordAfter)]);
        }
        if cfg.line {
            node = Node::Concat(vec![Node::Look(Look::LineStart), node, Node::Look(Look::LineEnd)]);
        }
        let mut compiler = Compiler { insts: Vec::new(), sets: Vec::new(), ranges: 0, work: 0 };
        compiler.compile(&node)?;
        compiler.push(Inst::Match)?;
        let anchored_start = matches!(top_items(&node).first(), Some(Node::Look(Look::LineStart)));
        let (required, pure_literal) = match required_literal(&node, cfg.dialect) {
            Some((lit, lit_ci, whole)) => (Some(Finder::new(&lit, lit_ci)), whole),
            None => (None, false),
        };
        Ok(Regex {
            insts: compiler.insts,
            sets: compiler.sets,
            dialect: cfg.dialect,
            longest: cfg.dialect.gnu(),
            required,
            pure_literal,
            anchored_start,
            case_insensitive: ci,
        })
    }

    pub fn case_insensitive(&self) -> bool {
        self.case_insensitive
    }

    pub fn inst_count(&self) -> usize {
        self.insts.len()
    }

    pub fn dialect(&self) -> Dialect {
        self.dialect
    }

    /// Convenience: unbounded search for a match starting at or after `start`.
    pub fn find_at(&self, line: &[u8], start: usize, cache: &mut MatchCache) -> Option<(usize, usize)> {
        cache.clear();
        match self.search(line, start, false, cache, u64::MAX) {
            Search::Found(m) => m,
            Search::Paused => None,
        }
    }

    pub fn is_match(&self, line: &[u8], cache: &mut MatchCache) -> bool {
        cache.clear();
        matches!(self.search(line, 0, true, cache, u64::MAX), Search::Found(Some(_)))
    }

    /// Resumable search for the leftmost match (first or longest, per dialect)
    /// starting at or after `start`; `earliest` only answers whether one exists.
    /// Spends at most about `budget` thread steps before returning `Paused`; call
    /// again with the same `line`, `start` and `earliest` to continue.
    pub fn search(&self, line: &[u8], start: usize, earliest: bool, cache: &mut MatchCache, budget: u64) -> Search {
        let resuming = matches!(&cache.state, Some(s) if s.start == start && s.len == line.len() && s.earliest == earliest);
        let spent_at_entry = cache.steps;
        if !resuming {
            cache.state = None;
            if start > line.len() {
                return Search::Found(None);
            }
            let prefilter = self.required.is_some();
            if !prefilter {
                self.reset_lists(cache);
            }
            cache.state = Some(Box::new(RunState { start, len: line.len(), pos: start, best: None, earliest, prefilter }));
        }
        if let Some(paused) = self.prefilter(line, cache, budget) {
            return paused;
        }
        self.run(line, cache, budget, spent_at_entry)
    }

    fn reset_lists(&self, cache: &mut MatchCache) {
        let n = self.insts.len();
        cache.clist.reset(n);
        cache.nlist.reset(n);
    }

    /// Scans for the required literal in budget-sized windows (about 16
    /// bytes per step). Returns the search's answer when it is decided here
    /// or `Paused`; `None` hands over to the NFA from the search start.
    fn prefilter(&self, line: &[u8], cache: &mut MatchCache, budget: u64) -> Option<Search> {
        let st = cache.state.as_mut()?;
        if !st.prefilter {
            return None;
        }
        let finder = self.required.as_ref()?;
        let n = finder.len();
        let chunk = usize::try_from(budget.saturating_mul(16)).unwrap_or(usize::MAX).max(64);
        let from = st.pos;
        let end = from.saturating_add(chunk).saturating_add(n.saturating_sub(1)).min(line.len());
        let hay = line.get(from..end).unwrap_or(&[]);
        match finder.find(hay) {
            Some(i) => {
                cache.steps = cache.steps.saturating_add(1 + (i + n) as u64 / 16);
                if self.pure_literal {
                    cache.state = None;
                    return Some(Search::Found(Some((from + i, from + i + n))));
                }
                st.prefilter = false;
                st.pos = st.start;
                self.reset_lists(cache);
                None
            }
            None => {
                cache.steps = cache.steps.saturating_add(1 + hay.len() as u64 / 16);
                if end >= line.len() {
                    cache.state = None;
                    return Some(Search::Found(None));
                }
                st.pos = end + 1 - n.max(1);
                Some(Search::Paused)
            }
        }
    }

    fn run(&self, line: &[u8], cache: &mut MatchCache, budget: u64, spent_at_entry: u64) -> Search {
        let Some(mut st) = cache.state.take() else { return Search::Found(None) };
        let utf8 = self.dialect.utf8();
        loop {
            if st.best.is_none() && (!self.anchored_start || st.pos == 0) {
                let mut steps = cache.steps;
                self.add(&mut cache.clist, &mut cache.stack, 0, st.pos, st.pos, line, None, &mut steps);
                cache.steps = steps;
            }
            if cache.clist.len == 0 && (st.best.is_some() || st.pos >= line.len() || self.anchored_start) {
                return Search::Found(st.best);
            }
            let (unit, ulen) = decode(line, st.pos, utf8);
            let next_pos = st.pos + ulen;
            let mut i = 0;
            while i < cache.clist.len {
                let pc = cache.clist.dense.get(i).copied().unwrap_or(0);
                let tstart = cache.clist.starts.get(pc as usize).copied().unwrap_or(0);
                i += 1;
                cache.steps = cache.steps.saturating_add(1);
                if self.longest && st.best.is_some_and(|b| tstart > b.0) {
                    continue;
                }
                let advance = match self.insts.get(pc as usize) {
                    Some(Inst::Match) => {
                        if self.longest {
                            let better = match st.best {
                                None => true,
                                Some((bs, be)) => tstart < bs || (tstart == bs && st.pos > be),
                            };
                            if better {
                                st.best = Some((tstart, st.pos));
                            }
                        } else {
                            st.best = Some((tstart, st.pos));
                        }
                        if st.earliest {
                            return Search::Found(st.best);
                        }
                        if self.longest {
                            continue;
                        }
                        break;
                    }
                    Some(Inst::Unit(u)) => *u == unit,
                    Some(Inst::Set(k)) => self.sets.get(*k as usize).is_some_and(|s| s.matches(unit, self.dialect)),
                    Some(Inst::Any) => unit <= 0x10_FFFF && unit != '\n' as u32,
                    _ => false,
                };
                if advance {
                    let limit = if self.longest { st.best.map(|b| b.0) } else { None };
                    let mut steps = cache.steps;
                    self.add(&mut cache.nlist, &mut cache.stack, pc + 1, tstart, next_pos, line, limit, &mut steps);
                    cache.steps = steps;
                }
            }
            if st.pos >= line.len() {
                cache.clist.len = 0;
                cache.nlist.len = 0;
                return Search::Found(st.best);
            }
            core::mem::swap(&mut cache.clist, &mut cache.nlist);
            cache.nlist.len = 0;
            st.pos = next_pos;
            if cache.steps.saturating_sub(spent_at_entry) >= budget {
                cache.state = Some(st);
                return Search::Paused;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add(&self, list: &mut Threads, stack: &mut Vec<u32>, pc0: u32, tstart: usize, at: usize, line: &[u8], limit: Option<usize>, steps: &mut u64) {
        if limit.is_some_and(|l| tstart > l) {
            return;
        }
        stack.clear();
        stack.push(pc0);
        while let Some(pc) = stack.pop() {
            *steps = steps.saturating_add(1);
            if list.contains(pc) {
                continue;
            }
            list.insert(pc, tstart);
            match self.insts.get(pc as usize) {
                Some(Inst::Jmp(t)) => stack.push(*t),
                Some(Inst::Split(a, b)) => {
                    stack.push(*b);
                    stack.push(*a);
                }
                Some(Inst::Look(look)) => {
                    if self.look(*look, line, at) {
                        stack.push(pc + 1);
                    }
                }
                _ => {}
            }
        }
    }

    fn look(&self, look: Look, line: &[u8], at: usize) -> bool {
        let utf8 = self.dialect.utf8();
        match look {
            Look::LineStart => return at == 0,
            Look::LineEnd => return at >= line.len(),
            _ => {}
        }
        let prev = prev_unit(line, at, utf8);
        let next = if at < line.len() { Some(decode(line, at, utf8).0) } else { None };
        let before = prev.is_some_and(|u| is_word_unit(u, self.dialect));
        let after = next.is_some_and(|u| is_word_unit(u, self.dialect));
        // Rust's `\B` and `-w` halves never match beside invalid UTF-8.
        let rust = self.dialect == Dialect::Rust;
        let invalid = |u: Option<u32>| rust && u.is_some_and(|u| u > 0x10_FFFF);
        match look {
            Look::WordBoundary => before != after,
            Look::NotWordBoundary => before == after && !invalid(prev) && !invalid(next),
            Look::WordStart => !before && after,
            Look::WordEnd => before && !after,
            Look::NotWordBefore => !before && !invalid(prev),
            Look::NotWordAfter => !after && !invalid(next),
            Look::LineStart | Look::LineEnd => false,
        }
    }
}

/// Length of the unit at `pos` (at least 1), for stepping past empty matches.
pub(crate) fn unit_len(line: &[u8], pos: usize, utf8: bool) -> usize {
    decode(line, pos, utf8).1.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_way_finder_agrees_with_naive_search() {
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for _ in 0..2000 {
            let hay: Vec<u8> = (0..(next() % 40)).map(|_| b"abAB"[(next() % 4) as usize]).collect();
            let needle: Vec<u8> = (0..(next() % 6)).map(|_| b"abAB"[(next() % 4) as usize]).collect();
            for ci in [false, true] {
                let f = |b: &u8| if ci { b.to_ascii_lowercase() } else { *b };
                let naive = (0..=hay.len()).find(|&i| hay.len() >= i + needle.len() && hay[i..i + needle.len()].iter().map(f).eq(needle.iter().map(f)));
                let naive = if needle.len() > hay.len() { None } else { naive };
                assert_eq!(Finder::new(&needle, ci).find(&hay), naive, "needle {:?} hay {:?} ci {}", needle, hay, ci);
            }
        }
    }
}
