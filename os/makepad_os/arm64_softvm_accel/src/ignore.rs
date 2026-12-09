//! Ignore rules: `.gitignore`-style lines, `rg -g` overrides and the scoped
//! stack of a walk. Matching resumes at any fuel boundary (one glob DP row per
//! unit of work), and what is compiled is bounded in aggregate: each rule is
//! charged to an [`IgnoreBudget`] before it is kept.

use alloc::string::String;
use alloc::vec::Vec;

use crate::glob::{compile_glob_bounded, Glob, GlobOpts, GlobRun, GlobScratch};
use crate::{charge, AccelFallback, MAX_IGNORE_RULES, MAX_IGNORE_TOKENS};

fn fb(reason: &'static str) -> AccelFallback {
    AccelFallback::new(reason)
}

/// Rules, and glob tokens ([`Glob::token_count`]), that may still be kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IgnoreBudget {
    pub rules: usize,
    pub tokens: usize,
}

impl IgnoreBudget {
    pub const FULL: IgnoreBudget = IgnoreBudget { rules: MAX_IGNORE_RULES, tokens: MAX_IGNORE_TOKENS };
}

/// One `.gitignore`-style line (also an `rg -g` glob).
#[derive(Clone, Debug)]
pub struct IgnoreRule {
    pub glob: Glob,
    /// `!pattern`: a whitelist in ignore files, an exclusion in `rg -g`.
    pub negated: bool,
    pub dir_only: bool,
    /// No `/` in the pattern: it matches the base name at any depth.
    pub basename_only: bool,
}

/// Parses one ignore-file line the way ripgrep's `ignore` crate does.
pub fn parse_ignore_line(raw: &str) -> Result<Option<IgnoreRule>, AccelFallback> {
    let mut budget = IgnoreBudget::FULL;
    parse_ignore_line_bounded(raw, &mut budget)
}

/// [`parse_ignore_line`], charging `budget` for the rule it keeps. A rule the
/// budget cannot hold fails while its glob compiles, before it is kept.
pub fn parse_ignore_line_bounded(raw: &str, budget: &mut IgnoreBudget) -> Result<Option<IgnoreRule>, AccelFallback> {
    let mut line = raw.strip_suffix('\r').unwrap_or(raw);
    if line.starts_with('#') {
        return Ok(None);
    }
    if !line.ends_with("\\ ") {
        line = line.trim_end();
    }
    if line.is_empty() {
        return Ok(None);
    }
    let mut negated = false;
    let mut absolute = false;
    if line.starts_with("\\!") || line.starts_with("\\#") {
        line = line.get(1..).unwrap_or("");
        absolute = line.starts_with('/');
    } else {
        if let Some(rest) = line.strip_prefix('!') {
            negated = true;
            line = rest;
        }
        if let Some(rest) = line.strip_prefix('/') {
            line = rest;
            absolute = true;
        }
    }
    let mut dir_only = false;
    if let Some(rest) = line.strip_suffix('/') {
        dir_only = true;
        line = rest.strip_suffix('\\').unwrap_or(rest);
    }
    if budget.rules == 0 {
        return Err(fb("ignore rules exceed MAX_IGNORE_RULES"));
    }
    let opts = GlobOpts { path_sep_aware: true, ascii_ci: false, utf8: true };
    let basename_only = !absolute && !line.contains('/');
    let glob = if basename_only {
        compile_glob_bounded(line, opts, budget.tokens)?
    } else {
        let mut actual = String::from(line);
        if actual.ends_with("/**") {
            actual.push_str("/*");
        }
        compile_glob_bounded(&actual, opts, budget.tokens)?
    };
    budget.rules -= 1;
    budget.tokens -= glob.token_count();
    Ok(Some(IgnoreRule { glob, negated, dir_only, basename_only }))
}

/// Parses a whole ignore file within [`IgnoreBudget::FULL`]. Lines that are not
/// UTF-8 are read lossily. Walks parse incrementally instead (`tool_search.rs`).
pub fn parse_ignore_file(content: &[u8]) -> Result<Vec<IgnoreRule>, AccelFallback> {
    let mut budget = IgnoreBudget::FULL;
    let mut rules = Vec::new();
    for raw in content.split(|&b| b == b'\n') {
        if let Some(rule) = parse_ignore_line_bounded(&String::from_utf8_lossy(raw), &mut budget)? {
            rules.push(rule);
        }
    }
    Ok(rules)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IgnoreMatch {
    #[default]
    None,
    Ignore,
    Whitelist,
}

impl IgnoreMatch {
    fn or(self, other: IgnoreMatch) -> IgnoreMatch {
        if self == IgnoreMatch::None {
            other
        } else {
            self
        }
    }
}

/// Where a resumable scan of a rule list, from its last rule back, stands.
#[derive(Clone, Copy, Debug, Default)]
pub struct RuleScan {
    tried: usize,
    run: GlobRun,
}

/// The last rule matching (`rel`, `name`), or `None` once `fuel` ran out
/// (resume with the same `scan` and untouched `scratch`).
fn last_match_step(rules: &[IgnoreRule], rel: &str, name: &str, is_dir: bool, scan: &mut RuleScan, scratch: &mut GlobScratch, fuel: &mut u64) -> Option<IgnoreMatch> {
    loop {
        let Some(rule) = rules.len().checked_sub(scan.tried + 1).and_then(|i| rules.get(i)) else {
            *scan = RuleScan::default();
            return Some(IgnoreMatch::None);
        };
        let hit = if rule.dir_only && !is_dir {
            charge(fuel, 1);
            false
        } else {
            let text = if rule.basename_only { name } else { rel };
            rule.glob.match_step(text, &mut scan.run, scratch, fuel)?
        };
        if hit {
            *scan = RuleScan::default();
            return Some(if rule.negated { IgnoreMatch::Whitelist } else { IgnoreMatch::Ignore });
        }
        scan.tried += 1;
        if *fuel == 0 {
            return None;
        }
    }
}

/// `rg -g` globs: last match wins; any whitelist glob excludes unmatched files.
#[derive(Default)]
pub struct Overrides {
    rules: Vec<IgnoreRule>,
    whitelists: usize,
    tokens: usize,
}

impl Overrides {
    /// Adds one glob; all overrides together stay within [`IgnoreBudget::FULL`].
    pub fn add(&mut self, glob: &str) -> Result<(), AccelFallback> {
        let mut budget = IgnoreBudget { rules: MAX_IGNORE_RULES.saturating_sub(self.rules.len()), tokens: MAX_IGNORE_TOKENS.saturating_sub(self.tokens) };
        if let Some(rule) = parse_ignore_line_bounded(glob, &mut budget)? {
            if !rule.negated {
                self.whitelists += 1;
            }
            self.tokens += rule.glob.token_count();
            self.rules.push(rule);
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Glob tokens the overrides hold; a walk's ignore files get the rest.
    pub fn token_count(&self) -> usize {
        self.tokens
    }

    /// Any glob is anchored (contains `/`), so it depends on the path from the cwd.
    pub fn any_anchored(&self) -> bool {
        self.rules.iter().any(|r| !r.basename_only)
    }

    /// `path` relative to the cwd (no leading `./`); `None` once `fuel` ran out.
    pub fn matched_step(&self, path: &str, is_dir: bool, scan: &mut RuleScan, scratch: &mut GlobScratch, fuel: &mut u64) -> Option<IgnoreMatch> {
        if self.rules.is_empty() {
            return Some(IgnoreMatch::None);
        }
        let name = path.rsplit('/').next().unwrap_or(path);
        Some(match last_match_step(&self.rules, path, name, is_dir, scan, scratch, fuel)? {
            // An ignore file's plain glob ignores; an override's plain glob whitelists.
            IgnoreMatch::Ignore => IgnoreMatch::Whitelist,
            IgnoreMatch::Whitelist => IgnoreMatch::Ignore,
            IgnoreMatch::None if self.whitelists > 0 && !is_dir => IgnoreMatch::Ignore,
            IgnoreMatch::None => IgnoreMatch::None,
        })
    }
}

/// The ignore files of one directory. `base_len` is the byte length of that
/// directory's path (plus its `/`) within the full paths given to `matched`.
#[derive(Default)]
pub struct IgnoreScope {
    pub base_len: usize,
    pub has_git: bool,
    pub rgignore: Vec<IgnoreRule>,
    pub ignore: Vec<IgnoreRule>,
    pub gitignore: Vec<IgnoreRule>,
}

impl IgnoreScope {
    pub fn rule_count(&self) -> usize {
        self.rgignore.len() + self.ignore.len() + self.gitignore.len()
    }

    pub fn token_count(&self) -> usize {
        [&self.rgignore, &self.ignore, &self.gitignore].iter().flat_map(|l| l.iter()).map(|r| r.glob.token_count()).sum()
    }
}

/// Where a resumable [`IgnoreStack::matched_step`] stands: the scope (from the
/// deepest), its list (`.rgignore`, `.ignore`, `.gitignore`) and what each
/// kind of file decided so far.
#[derive(Clone, Copy, Debug, Default)]
pub struct StackScan {
    scope: usize,
    list: usize,
    scan: RuleScan,
    found: [IgnoreMatch; 3],
    saw_git: bool,
}

/// Scoped ignore rules along the current walk path, with ripgrep's precedence:
/// `.rgignore` over `.ignore` over `.gitignore`, each from the deepest directory
/// that has a matching rule, and `.gitignore` only up to the repository root.
#[derive(Default)]
pub struct IgnoreStack {
    scopes: Vec<IgnoreScope>,
    active: usize,
    tokens: usize,
    git_scopes: usize,
    /// Treat the tree as inside a git repository even without a `.git` scope
    /// (the parents could not all be read).
    pub assume_git: bool,
    scratch: GlobScratch,
}

impl IgnoreStack {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pushes a directory's rules; fails when the simultaneously active rules or
    /// their glob tokens would exceed `MAX_IGNORE_RULES` / `MAX_IGNORE_TOKENS`
    /// (popping scopes frees the quota).
    pub fn push_dir_scope(&mut self, scope: IgnoreScope) -> Result<(), AccelFallback> {
        let total = self.active + scope.rule_count();
        if total > MAX_IGNORE_RULES {
            return Err(fb("active ignore rules exceed MAX_IGNORE_RULES"));
        }
        let tokens = self.tokens + scope.token_count();
        if tokens > MAX_IGNORE_TOKENS {
            return Err(fb("glob tokens exceed MAX_IGNORE_TOKENS"));
        }
        self.active = total;
        self.tokens = tokens;
        self.git_scopes += scope.has_git as usize;
        self.scopes.push(scope);
        Ok(())
    }

    pub fn pop_dir_scope(&mut self) {
        if let Some(scope) = self.scopes.pop() {
            self.active -= scope.rule_count();
            self.tokens -= scope.token_count();
            self.git_scopes -= scope.has_git as usize;
        }
    }

    pub fn active_rules(&self) -> usize {
        self.active
    }

    /// What one more scope may still hold.
    pub fn budget(&self) -> IgnoreBudget {
        IgnoreBudget { rules: MAX_IGNORE_RULES.saturating_sub(self.active), tokens: MAX_IGNORE_TOKENS.saturating_sub(self.tokens) }
    }

    pub fn depth(&self) -> usize {
        self.scopes.len()
    }

    /// [`Self::matched_step`] run to its end, charging `fuel`.
    pub fn matched(&mut self, full: &str, is_dir: bool, fuel: &mut u64) -> IgnoreMatch {
        let mut st = StackScan::default();
        loop {
            if let Some(m) = self.matched_step(full, is_dir, &mut st, fuel) {
                return m;
            }
        }
    }

    /// Resumable precedence match of `full`: `None` once `fuel` ran out.
    pub fn matched_step(&mut self, full: &str, is_dir: bool, st: &mut StackScan, fuel: &mut u64) -> Option<IgnoreMatch> {
        let name = full.rsplit('/').next().unwrap_or(full);
        let any_git = self.assume_git || self.git_scopes > 0;
        let IgnoreStack { scopes, scratch, .. } = self;
        loop {
            let Some(scope) = scopes.len().checked_sub(st.scope + 1).and_then(|i| scopes.get(i)) else {
                let [rg, ig, gi] = st.found;
                *st = StackScan::default();
                return Some(rg.or(ig).or(gi));
            };
            let Some(rel) = full.get(scope.base_len..) else {
                st.scope += 1;
                st.list = 0;
                continue;
            };
            let undecided = st.found.get(st.list).is_some_and(|m| *m == IgnoreMatch::None);
            let rules = match st.list {
                0 if undecided => &scope.rgignore,
                1 if undecided => &scope.ignore,
                2 if undecided && any_git && !st.saw_git => &scope.gitignore,
                0..=2 => {
                    st.list += 1;
                    continue;
                }
                _ => {
                    st.saw_git |= scope.has_git;
                    st.scope += 1;
                    st.list = 0;
                    continue;
                }
            };
            let m = last_match_step(rules, rel, name, is_dir, &mut st.scan, scratch, fuel)?;
            if let Some(slot) = st.found.get_mut(st.list) {
                *slot = m;
            }
            st.list += 1;
            if *fuel == 0 {
                return None;
            }
        }
    }
}
