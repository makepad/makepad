//! Glob matching; ignore rules live in `ignore.rs` and are re-exported here.
//!
//! [`Glob`] is an iterative DP matcher, O(P·S) time and O(S) memory, with no
//! recursion, resumable at any fuel boundary within a DP row, a chunk of
//! columns at a time ([`Glob::match_step`]); class lookups binary-search
//! sorted, merged ranges. Compiling is linear-bounded by a work cap. With `path_sep_aware` it follows ripgrep 15.2's
//! globset rules (`.gitignore`, `.ignore`, `.rgignore`, `rg -g`): it matches
//! bytes, `*` and `?` never match `/` (classes may), `**` spans directories
//! and `{a,b}` alternates, empty alternatives dropped; POSIX classes fall
//! back. Without it, it follows `fnmatch(3)` with no flags (`find -name/-path`,
//! `grep --include`).

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

pub use crate::ignore::{parse_ignore_file, parse_ignore_line, parse_ignore_line_bounded, IgnoreBudget, IgnoreMatch, IgnoreRule, IgnoreScope, IgnoreStack, Overrides, RuleScan, StackScan};
use crate::{charge, AccelFallback, MAX_PATTERN_BYTES};

/// Brace alternatives one glob may expand to.
const MAX_BRACE_ALTERNATIVES: usize = 1024;
/// Bytes all brace alternatives of one glob may expand to together.
const MAX_GLOB_EXPANDED_BYTES: usize = 64 * 1024;
/// Tokens (class ranges included) all alternatives of one glob may compile to together.
const MAX_GLOB_TOKS: usize = 8_192;
/// Chars one glob's compilation may scan or copy (brace expansion, class
/// scans, tokenizing): a malformed pattern stops here, not after O(P²) work.
const MAX_GLOB_COMPILE_WORK: usize = 131_072;
/// Columns of a match pass (or text units loaded) per unit of fuel.
const COLS_PER_FUEL: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlobOpts {
    pub path_sep_aware: bool,
    pub ascii_ci: bool,
    /// fnmatch text units are chars (UTF-8 locales) rather than bytes (C
    /// locale). Path-aware globs always match bytes, as globset does.
    pub utf8: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    Lit(u32),
    One,
    Star,
    /// `**/`: empty, or anything ending in `/`.
    AnyDirs,
    /// A whole-pattern `**` or a trailing `/**`: anything.
    AnyAll,
    Class { negated: bool, ranges: Vec<(u32, u32)> },
}

#[derive(Clone, Debug)]
pub struct Glob {
    alts: Vec<Vec<Tok>>,
    /// Alternative `k` is all literals: compared with the text, no DP.
    literal: Vec<bool>,
    opts: GlobOpts,
    /// Tokens plus class ranges over all alternatives.
    toks: usize,
}

/// Reusable buffers for [`Glob::is_match`].
#[derive(Default)]
pub struct GlobScratch {
    units: Vec<u32>,
    prev: Vec<bool>,
    cur: Vec<bool>,
}

impl GlobScratch {
    pub fn new() -> Self {
        Self::default()
    }
}

fn fb(reason: &'static str) -> AccelFallback {
    AccelFallback::new(reason)
}

/// One-shot match; `{a,b}` alternation is on exactly when `path_sep_aware` is.
pub fn glob_match(pattern: &str, text: &str, path_sep_aware: bool, ascii_ci: bool) -> Result<bool, AccelFallback> {
    let glob = compile_glob(pattern, GlobOpts { path_sep_aware, ascii_ci, utf8: true })?;
    Ok(glob.is_match(text, &mut GlobScratch::new()))
}

pub fn compile_glob(pattern: &str, opts: GlobOpts) -> Result<Glob, AccelFallback> {
    compile_glob_bounded(pattern, opts, MAX_GLOB_TOKS)
}

/// [`compile_glob`] whose [`Glob::token_count`] may not exceed `limit`, what is
/// left of an aggregate budget. Alternatives are counted as they are
/// tokenized, so at most one is held past the limit before it fails. All of
/// it stays within `MAX_GLOB_COMPILE_WORK`.
pub(crate) fn compile_glob_bounded(pattern: &str, opts: GlobOpts, limit: usize) -> Result<Glob, AccelFallback> {
    if pattern.len() > MAX_PATTERN_BYTES {
        return Err(fb("glob pattern exceeds MAX_PATTERN_BYTES"));
    }
    if (opts.ascii_ci || !(opts.utf8 || opts.path_sep_aware)) && !pattern.is_ascii() {
        return Err(fb("non-ASCII glob with ASCII-only matching"));
    }
    let mut work = MAX_GLOB_COMPILE_WORK;
    let alternatives = if opts.path_sep_aware { expand_braces(pattern, &mut work)? } else { vec![String::from(pattern)] };
    let mut alts = Vec::with_capacity(alternatives.len());
    let mut literal = Vec::with_capacity(alternatives.len());
    let mut toks = 0usize;
    for alt in alternatives.iter() {
        let t = tokenize(alt, opts, &mut work)?;
        toks += t.iter().map(|t| if let Tok::Class { ranges, .. } = t { 1 + ranges.len() } else { 1 }).sum::<usize>();
        if toks > MAX_GLOB_TOKS {
            return Err(fb("glob expands to too many tokens"));
        }
        if toks > limit {
            return Err(fb("glob tokens exceed MAX_IGNORE_TOKENS"));
        }
        literal.push(t.iter().all(|t| matches!(t, Tok::Lit(_))));
        alts.push(t);
    }
    Ok(Glob { alts, literal, opts, toks })
}

/// Charges `n` units of compile work.
fn spend(work: &mut usize, n: usize) -> Result<(), AccelFallback> {
    *work = work.checked_sub(n).ok_or(fb("glob compilation work cap"))?;
    Ok(())
}

/// The chars of `s` and the index of its last `]`, charged to `work`.
fn scan_chars(s: &str, work: &mut usize) -> Result<(Vec<char>, Option<usize>), AccelFallback> {
    spend(work, s.len())?;
    let chars: Vec<char> = s.chars().collect();
    let last_close = chars.iter().rposition(|&c| c == ']');
    Ok((chars, last_close))
}

/// Index of the `]` closing the class that opens at `open`, fnmatch/globset
/// style. With no `]` after `open` (`last_close` is the last one) it answers
/// at once; otherwise every char it visits is charged to `work`.
fn class_end(chars: &[char], open: usize, last_close: Option<usize>, work: &mut usize) -> Result<Option<usize>, AccelFallback> {
    if last_close.is_none_or(|l| l <= open) {
        return Ok(None);
    }
    let mut j = open + 1;
    if matches!(chars.get(j), Some('!') | Some('^')) {
        j += 1;
    }
    if chars.get(j) == Some(&']') {
        j += 1;
    }
    while let Some(&c) = chars.get(j) {
        spend(work, 1)?;
        match c {
            ']' => return Ok(Some(j)),
            '\\' => j += 2,
            '[' if chars.get(j + 1) == Some(&':') => {
                let mut k = j + 2;
                while chars.get(k).is_some_and(|c| c.is_ascii_lowercase()) {
                    k += 1;
                }
                spend(work, k - j)?;
                if chars.get(k) == Some(&':') && chars.get(k + 1) == Some(&']') {
                    j = k + 2;
                } else {
                    j += 1;
                }
            }
            _ => j += 1,
        }
    }
    Ok(None)
}

/// Expands `{a,b}` groups iteratively (globset: groups do not nest). Like
/// globset, empty alternatives are dropped; a group of only empty ones
/// vanishes. Every alternative's size is checked against the aggregate
/// budget before it is allocated, and every char scanned or copied is
/// charged to `work`.
fn expand_braces(pattern: &str, work: &mut usize) -> Result<Vec<String>, AccelFallback> {
    let mut queue = vec![String::from(pattern)];
    let mut done = Vec::new();
    let mut steps = 0usize;
    let mut total = pattern.len();
    while let Some(p) = queue.pop() {
        steps += 1;
        if steps > MAX_BRACE_ALTERNATIVES * 4 {
            return Err(fb("glob brace expansion too large"));
        }
        let (chars, last_close) = scan_chars(&p, work)?;
        let mut i = 0;
        let mut open: Option<usize> = None;
        let mut cuts: Vec<usize> = Vec::new();
        let mut group = None;
        while let Some(&c) = chars.get(i) {
            spend(work, 1)?;
            match c {
                '\\' => i += 1,
                '[' => {
                    if let Some(end) = class_end(&chars, i, last_close, work)? {
                        i = end;
                    }
                }
                '{' => {
                    if open.is_some() {
                        return Err(fb("nested glob alternation"));
                    }
                    open = Some(i);
                }
                ',' if open.is_some() => cuts.push(i),
                '}' => match open {
                    Some(o) => {
                        group = Some((o, i));
                        break;
                    }
                    None => return Err(fb("unopened glob alternation")),
                },
                _ => {}
            }
            i += 1;
        }
        let Some((o, close)) = group else {
            if open.is_some() {
                return Err(fb("unclosed glob alternation"));
            }
            done.push(p);
            if done.len() > MAX_BRACE_ALTERNATIVES {
                return Err(fb("glob brace expansion too large"));
            }
            continue;
        };
        let prefix: String = chars.get(..o).unwrap_or(&[]).iter().collect();
        let suffix: String = chars.get(close + 1..).unwrap_or(&[]).iter().collect();
        cuts.push(close);
        let mut spans = Vec::with_capacity(cuts.len());
        let mut start = o + 1;
        for &end in cuts.iter() {
            if end > start {
                spans.push((start, end));
            }
            start = end + 1;
        }
        if spans.is_empty() {
            spans.push((o + 1, o + 1));
        }
        if queue.len() + done.len() + spans.len() > MAX_BRACE_ALTERNATIVES {
            return Err(fb("glob brace expansion too large"));
        }
        total -= p.len();
        for &(start, end) in spans.iter() {
            let body = chars.get(start..end).unwrap_or(&[]);
            let len = prefix.len() + suffix.len() + body.iter().map(|c| c.len_utf8()).sum::<usize>();
            total += len;
            if total > MAX_GLOB_EXPANDED_BYTES {
                return Err(fb("glob brace expansion too large"));
            }
            spend(work, len)?;
            let mut alt = String::with_capacity(len);
            alt.push_str(&prefix);
            alt.extend(body.iter());
            alt.push_str(&suffix);
            queue.push(alt);
        }
    }
    Ok(done)
}

fn fold(c: u32, ci: bool) -> u32 {
    if ci && c < 0x80 {
        (c as u8).to_ascii_lowercase() as u32
    } else {
        c
    }
}

fn posix_ranges(name: &str) -> Option<&'static [(u32, u32)]> {
    Some(match name {
        "alpha" => &[(0x41, 0x5A), (0x61, 0x7A)],
        "digit" => &[(0x30, 0x39)],
        "alnum" => &[(0x30, 0x39), (0x41, 0x5A), (0x61, 0x7A)],
        "upper" => &[(0x41, 0x5A)],
        "lower" => &[(0x61, 0x7A)],
        "space" => &[(0x09, 0x0D), (0x20, 0x20)],
        "blank" => &[(0x09, 0x09), (0x20, 0x20)],
        "xdigit" => &[(0x30, 0x39), (0x41, 0x46), (0x61, 0x66)],
        "punct" => &[(0x21, 0x2F), (0x3A, 0x40), (0x5B, 0x60), (0x7B, 0x7E)],
        "cntrl" => &[(0x00, 0x1F), (0x7F, 0x7F)],
        "print" => &[(0x20, 0x7E)],
        "graph" => &[(0x21, 0x7E)],
        _ => return None,
    })
}

fn tokenize(pattern: &str, opts: GlobOpts, work: &mut usize) -> Result<Vec<Tok>, AccelFallback> {
    let (chars, last_close) = scan_chars(pattern, work)?;
    let mut toks = Vec::new();
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        spend(work, 1)?;
        match c {
            '\\' => match chars.get(i + 1) {
                Some(&e) => {
                    push_lit(&mut toks, e, opts);
                    i += 2;
                }
                None => {
                    toks.push(Tok::Lit('\\' as u32));
                    i += 1;
                }
            },
            '?' => {
                toks.push(Tok::One);
                i += 1;
            }
            '*' => {
                let double = chars.get(i + 1) == Some(&'*');
                if opts.path_sep_aware && double {
                    let at_seg_start = i == 0 || chars.get(i - 1) == Some(&'/');
                    match chars.get(i + 2) {
                        None if at_seg_start => {
                            toks.push(Tok::AnyAll);
                            i += 2;
                        }
                        Some('/') if at_seg_start => {
                            toks.push(Tok::AnyDirs);
                            i += 3;
                        }
                        _ => {
                            toks.push(Tok::Star);
                            i += 2;
                        }
                    }
                } else {
                    if toks.last() != Some(&Tok::Star) {
                        toks.push(Tok::Star);
                    }
                    i += 1;
                }
            }
            '[' => match class_end(&chars, i, last_close, work)? {
                Some(end) => {
                    toks.push(class_tok(&chars, i, end, opts, work)?);
                    i = end + 1;
                }
                None => {
                    if opts.path_sep_aware {
                        return Err(fb("unclosed glob class"));
                    }
                    toks.push(Tok::Lit('[' as u32));
                    i += 1;
                }
            },
            other => {
                push_lit(&mut toks, other, opts);
                i += 1;
            }
        }
    }
    toks.shrink_to_fit();
    Ok(toks)
}

/// A literal: one char unit, or its UTF-8 bytes when matching bytes.
fn push_lit(toks: &mut Vec<Tok>, c: char, opts: GlobOpts) {
    if opts.path_sep_aware && !c.is_ascii() {
        let mut buf = [0u8; 4];
        toks.extend(c.encode_utf8(&mut buf).bytes().map(|b| Tok::Lit(b as u32)));
    } else {
        toks.push(Tok::Lit(fold(c as u32, opts.ascii_ci)));
    }
}

/// The class `chars[open..=end]`, its ranges sorted and merged for binary search.
fn class_tok(chars: &[char], open: usize, end: usize, opts: GlobOpts, work: &mut usize) -> Result<Tok, AccelFallback> {
    spend(work, end - open)?;
    let mut j = open + 1;
    let negated = matches!(chars.get(j), Some('!') | Some('^'));
    if negated {
        j += 1;
    }
    let mut ranges = Vec::new();
    while j < end {
        let Some(&c) = chars.get(j) else { break };
        if c == '[' && chars.get(j + 1) == Some(&':') {
            let mut k = j + 2;
            while chars.get(k).is_some_and(|c| c.is_ascii_lowercase()) {
                k += 1;
            }
            if chars.get(k) == Some(&':') && chars.get(k + 1) == Some(&']') {
                // globset has no POSIX classes: `[[:digit:]]` is a class of `[:digt` then `]`.
                if opts.path_sep_aware {
                    return Err(fb("POSIX class in path glob"));
                }
                let name: String = chars.get(j + 2..k).unwrap_or(&[]).iter().collect();
                let Some(set) = posix_ranges(&name) else { return Err(fb("unknown POSIX class in glob")) };
                if opts.utf8 && !matches!(name.as_str(), "digit" | "xdigit") {
                    return Err(fb("locale-dependent POSIX class in glob"));
                }
                ranges.extend_from_slice(set);
                j = k + 2;
                continue;
            }
        }
        let (lo, next) = class_char(chars, j);
        j = next;
        if chars.get(j) == Some(&'-') && j + 1 < end {
            let (hi, next) = class_char(chars, j + 1);
            j = next;
            if opts.path_sep_aware && hi >= 0x80 {
                return Err(fb("non-ASCII class in a byte glob"));
            }
            if hi < lo {
                return Err(fb("reversed glob class range"));
            }
            ranges.push((lo, hi));
        } else {
            if opts.path_sep_aware && lo >= 0x80 {
                return Err(fb("non-ASCII class in a byte glob"));
            }
            ranges.push((lo, lo));
        }
    }
    spend(work, ranges.len())?;
    ranges.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::new();
    for (lo, hi) in ranges {
        match merged.last_mut() {
            Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
            _ => merged.push((lo, hi)),
        }
    }
    merged.shrink_to_fit();
    Ok(Tok::Class { negated, ranges: merged })
}

fn class_char(chars: &[char], j: usize) -> (u32, usize) {
    match chars.get(j) {
        Some('\\') if j + 1 < chars.len() => (chars.get(j + 1).map_or(0, |&c| c as u32), j + 2),
        Some(&c) => (c as u32, j + 1),
        None => (0, j + 1),
    }
}

/// What a resumable match is doing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Pass {
    /// Copying the text's units into the scratch; `col` is a byte offset.
    #[default]
    Load,
    /// Starting alternative `alt`.
    Start,
    /// Comparing an all-literal alternative with the text.
    Lit,
    /// Sizing and clearing the DP rows.
    Init,
    /// DP row `tok`: token `tok` over the whole text.
    Row,
}

/// Where a resumable [`Glob::match_step`] stands, down to the column.
#[derive(Clone, Copy, Debug, Default)]
pub struct GlobRun {
    alt: usize,
    tok: usize,
    pass: Pass,
    col: usize,
    /// The row's running value (`*`'s run, `**/`'s seen), carried across chunks.
    carry: bool,
    /// Whether any column of the row so far holds.
    any: bool,
}

impl Glob {
    /// Tokens plus class ranges over all alternatives: the compiled size that
    /// aggregate budgets count.
    pub fn token_count(&self) -> usize {
        self.toks
    }

    pub fn is_match(&self, text: &str, scratch: &mut GlobScratch) -> bool {
        let mut fuel = u64::MAX;
        self.match_step(text, &mut GlobRun::default(), scratch, &mut fuel).unwrap_or(false)
    }

    /// Advances a match of `text` by chunks of `COLS_PER_FUEL` columns, one
    /// fuel each: loading the text, then per alternative a literal comparison
    /// or DP rows (one token over the text). Returns the answer, or `None` once
    /// `fuel` ran out: call again with the same `text`, `run` and untouched
    /// `scratch` to resume. Every call makes progress, and the answer does not
    /// depend on where the calls paused.
    pub fn match_step(&self, text: &str, run: &mut GlobRun, scratch: &mut GlobScratch, fuel: &mut u64) -> Option<bool> {
        let GlobScratch { units, prev, cur } = scratch;
        let opts = self.opts;
        let mut progressed = false;
        loop {
            if progressed && *fuel == 0 {
                return None;
            }
            progressed = true;
            charge(fuel, 1);
            let n = units.len();
            let toks = self.alts.get(run.alt).map_or(&[][..], |t| t.as_slice());
            match run.pass {
                Pass::Load => {
                    if run.col == 0 {
                        units.clear();
                    }
                    if opts.utf8 && !opts.path_sep_aware {
                        for c in text.get(run.col..).unwrap_or("").chars().take(COLS_PER_FUEL) {
                            units.push(c as u32);
                            run.col += c.len_utf8();
                        }
                    } else {
                        let rest = text.as_bytes().get(run.col..).unwrap_or(&[]);
                        let chunk = rest.get(..rest.len().min(COLS_PER_FUEL)).unwrap_or(&[]);
                        units.extend(chunk.iter().map(|&b| b as u32));
                        run.col += chunk.len();
                    }
                    if run.col >= text.len() {
                        (run.pass, run.col) = (Pass::Start, 0);
                    }
                }
                Pass::Start if run.alt >= self.alts.len() => {
                    *run = GlobRun::default();
                    return Some(false);
                }
                Pass::Start if self.literal.get(run.alt).copied().unwrap_or(false) => {
                    if toks.len() == n {
                        (run.pass, run.col) = (Pass::Lit, 0);
                    } else {
                        run.alt += 1;
                    }
                }
                Pass::Start => {
                    prev.clear();
                    cur.clear();
                    (run.pass, run.col) = (Pass::Init, 0);
                }
                Pass::Lit => {
                    let end = (run.col + COLS_PER_FUEL).min(n);
                    let same = (run.col..end).all(|j| matches!((toks.get(j), units.get(j)), (Some(t), Some(&u)) if tok_eq(t, u, opts)));
                    run.col = end;
                    if !same {
                        (run.pass, run.alt) = (Pass::Start, run.alt + 1);
                    } else if end >= n {
                        *run = GlobRun::default();
                        return Some(true);
                    }
                }
                Pass::Init => {
                    let end = (run.col + COLS_PER_FUEL).min(n + 1);
                    prev.resize(end, false);
                    cur.resize(end, false);
                    run.col = end;
                    if end > n {
                        if let Some(p0) = prev.first_mut() {
                            *p0 = true;
                        }
                        (run.pass, run.tok, run.col, run.carry, run.any) = (Pass::Row, 0, 0, false, false);
                    }
                }
                Pass::Row => {
                    let Some(tok) = toks.get(run.tok) else {
                        if prev.get(n).copied().unwrap_or(false) {
                            *run = GlobRun::default();
                            return Some(true);
                        }
                        (run.pass, run.alt) = (Pass::Start, run.alt + 1);
                        continue;
                    };
                    let end = (run.col + COLS_PER_FUEL).min(n + 1);
                    dp_cols(tok, units, prev, cur, end, run, opts);
                    run.col = end;
                    if end > n {
                        core::mem::swap(prev, cur);
                        let alive = run.any;
                        (run.tok, run.col, run.carry, run.any) = (run.tok + 1, 0, false, false);
                        if !alive {
                            (run.pass, run.alt) = (Pass::Start, run.alt + 1);
                        }
                    }
                }
            }
        }
    }
}

fn tok_eq(tok: &Tok, unit: u32, opts: GlobOpts) -> bool {
    let sep = opts.path_sep_aware && unit == '/' as u32;
    match tok {
        Tok::Lit(c) => fold(unit, opts.ascii_ci) == *c,
        Tok::One => !sep,
        Tok::Class { negated, ranges } => {
            // Sorted, merged ranges: only the last one starting at or below `u` can hold it.
            let member = |u: u32| ranges.partition_point(|&(lo, _)| lo <= u).checked_sub(1).and_then(|i| ranges.get(i)).is_some_and(|&(_, hi)| u <= hi);
            let mut m = member(unit);
            if opts.ascii_ci && unit < 0x80 && (unit as u8).is_ascii_alphabetic() {
                m |= member((unit as u8 ^ 0x20) as u32);
            }
            // globset classes may match `/`.
            m != *negated
        }
        _ => false,
    }
}

/// Columns `run.col..to` of one DP row: `cur[j]` is whether the tokens up to
/// `tok` match `units[..j]`, given `prev` for the tokens before it. The row's
/// running value and whether any column held carry over in `run`.
fn dp_cols(tok: &Tok, units: &[u32], prev: &[bool], cur: &mut [bool], to: usize, run: &mut GlobRun, opts: GlobOpts) {
    let n = units.len();
    let is_sep = |j: usize| opts.path_sep_aware && units.get(j) == Some(&('/' as u32));
    let was = |j: usize| prev.get(j).copied().unwrap_or(false);
    for j in run.col..to {
        let v = match tok {
            Tok::Star => {
                run.carry = was(j) || (j > 0 && run.carry && !is_sep(j - 1));
                run.carry
            }
            Tok::AnyAll => {
                run.carry |= was(j);
                run.carry
            }
            Tok::AnyDirs => {
                let v = was(j) || (j > 0 && run.carry && is_sep(j - 1));
                if j < n {
                    run.carry |= was(j);
                }
                v
            }
            single => j > 0 && was(j - 1) && units.get(j - 1).is_some_and(|&u| tok_eq(single, u, opts)),
        };
        if let Some(c) = cur.get_mut(j) {
            *c = v;
        }
        run.any |= v;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    fn m(p: &str, t: &str) -> Result<bool, &'static str> {
        glob_match(p, t, true, false).map_err(|f| f.reason)
    }

    #[test]
    fn globset_bytes_classes_braces_and_caps() {
        // ripgrep 15.2: `?` is one byte, classes may match `/`, empty alternatives are dropped.
        for (p, t, want) in [
            ("?.rs", "é.rs", false),
            ("??.rs", "é.rs", true),
            ("é.rs", "é.rs", true),
            ("src[/]lib.rs", "src/lib.rs", true),
            ("b[!/]rs", "b.rs", true),
            ("{Other,}Cargo.toml", "Cargo.toml", false),
            ("{,Other}Cargo.toml", "OtherCargo.toml", true),
            ("{,}Cargo.toml", "Cargo.toml", true),
            ("{Cargo.toml}", "Cargo.toml", true),
        ] {
            assert_eq!(m(p, t), Ok(want), "`{p}` on `{t}`");
        }
        assert_eq!(m("[é].rs", "é.rs").err(), Some("non-ASCII class in a byte glob"));
        assert_eq!(m("[[:digit:]].rs", "5.rs").err(), Some("POSIX class in path glob"));
        assert_eq!(m("li[[:blank:]].rs", "li .rs").err(), Some("POSIX class in path glob"));
        assert_eq!(glob_match("[[:digit:]].rs", "5.rs", false, false), Ok(true), "fnmatch keeps POSIX classes");
        // Caps, checked before anything is allocated for them.
        assert_eq!(m(&"a".repeat(MAX_PATTERN_BYTES + 1), "a").err(), Some("glob pattern exceeds MAX_PATTERN_BYTES"));
        assert_eq!(m(&"{a,b}".repeat(11), "a").err(), Some("glob brace expansion too large"), "2,048 alternatives");
        let wide = format!("{}{{a,b,c,d,e,f,g,h,i}}", "y".repeat(8_000));
        assert_eq!(m(&wide, "a").err(), Some("glob brace expansion too large"), "72 KB of alternatives");

        // A class counts its ranges; an aggregate budget's remainder bounds a glob.
        let opts = GlobOpts { path_sep_aware: true, ascii_ci: false, utf8: true };
        assert_eq!(compile_glob_bounded("a[bd]", opts, 4).map(|g| g.token_count()).map_err(|f| f.reason), Ok(4));
        assert_eq!(compile_glob_bounded("a[bd]", opts, 3).err().map(|f| f.reason), Some("glob tokens exceed MAX_IGNORE_TOKENS"));

        // Resumable: at fuel 1 each call runs at most one chunk of one DP row.
        let glob = compile_glob(&"*a".repeat(200), opts).expect("glob");
        assert_eq!(glob.token_count(), 400);
        for (text, want) in [("a".repeat(300), true), ("a".repeat(199), false)] {
            let (got, calls) = stepwise(&glob, &text);
            assert_eq!(got, want, "{} a's", text.len());
            assert_eq!(glob.is_match(&text, &mut GlobScratch::new()), want, "in one go");
            assert!(calls >= 2 * text.len().min(200), "{calls} calls for {} a's: a row each at least", text.len());
        }
    }

    /// Runs a match at fuel 1: the answer and how many calls it took.
    fn stepwise(glob: &Glob, text: &str) -> (bool, usize) {
        let (mut run, mut scratch, mut calls) = (GlobRun::default(), GlobScratch::new(), 0);
        loop {
            let mut fuel = 1;
            calls += 1;
            if let Some(hit) = glob.match_step(text, &mut run, &mut scratch, &mut fuel) {
                return (hit, calls);
            }
        }
    }

    #[test]
    fn glob_compile_work_and_row_chunks_are_bounded() {
        let path = GlobOpts { path_sep_aware: true, ascii_ci: false, utf8: true };
        let fnm = GlobOpts { path_sep_aware: false, ascii_ci: false, utf8: true };
        let reason = |p: &str, o: GlobOpts| compile_glob(p, o).err().map(|f| f.reason);

        // Malformed patterns: no `]` at all answers each class scan at once; an
        // escaped or missing close stops at the compile work cap, not after O(P²).
        let open = "[".repeat(16_384);
        assert_eq!(reason(&open, path), Some("unclosed glob class"));
        assert_eq!(compile_glob(&open[..8_000], fnm).map(|g| g.token_count()).map_err(|f| f.reason), Ok(8_000), "fnmatch: literal `[`s");
        let escaped = "[\\]".repeat(5_461);
        let tail = format!("{}\\]", "[".repeat(8_000));
        for (p, o) in [(&escaped, path), (&escaped, fnm), (&tail, path), (&tail, fnm)] {
            assert_eq!(reason(p, o), Some("glob compilation work cap"), "{} bytes", p.len());
        }

        // Classes are sorted and merged, and looked up by binary search.
        assert_eq!(compile_glob("[c-ea-bx]", path).map(|g| g.token_count()).map_err(|f| f.reason), Ok(3), "a-e and x");
        for (t, want) in [("a", true), ("d", true), ("e", true), ("f", false), ("x", true), ("y", false), ("`", false)] {
            assert_eq!(m("[c-ea-bx]", t), Ok(want), "`{t}`");
        }
        assert_eq!(glob_match("[C-Ea-b]", "d", false, true), Ok(true), "ASCII case folding");

        // A 10 KB text against a 2,000-range class at fuel 1: each call runs one
        // chunk of columns, with the answer of one go.
        let class: String = (0..2_000u32).filter_map(|i| char::from_u32(0x4E00 + 2 * i)).collect();
        let glob = compile_glob(&format!("*[{class}]"), fnm).expect("glob");
        assert_eq!(glob.token_count(), 2 + 2_000, "2,000 separate ranges");
        let x = "x".repeat(10_000);
        for (last, want) in [('\u{4E00}', true), ('\u{5D9E}', true), ('\u{4E01}', false), ('y', false)] {
            let text = format!("{x}{last}");
            let (got, calls) = stepwise(&glob, &text);
            assert_eq!((got, glob.is_match(&text, &mut GlobScratch::new())), (want, want), "`{last}`");
            assert!(calls > 3 * 10_000 / COLS_PER_FUEL, "{calls} calls: a chunk of columns each");
        }
        // Loading bytes in chunks splits a UTF-8 char cleanly.
        let tail_e = compile_glob("*é", path).expect("glob");
        let text = format!("{}é", "x".repeat(COLS_PER_FUEL - 1));
        assert_eq!(stepwise(&tail_e, &text).0, true);

        // Merged overlapping ranges compact both token and range capacities.
        let dup_class = format!("[{}]", "a-z".repeat(4_000));
        let compacted = compile_glob(&dup_class, path).expect("compacted");
        assert_eq!(compacted.token_count(), 2);
        assert!(compacted.alts[0].capacity() <= 4, "toks capacity retained: {}", compacted.alts[0].capacity());
        if let Tok::Class { ranges, .. } = &compacted.alts[0][0] {
            assert_eq!(ranges.len(), 1);
            assert!(ranges.capacity() <= 4, "ranges capacity retained: {}", ranges.capacity());
        } else {
            panic!("expected Tok::Class");
        }
    }
}
